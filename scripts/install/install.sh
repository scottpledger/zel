#!/usr/bin/env sh
# Copyright 2026 The Zel Authors. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Installs a released `zel` binary after verifying its SHA-256 checksum.
#
#   curl -fsSL https://raw.githubusercontent.com/scottpledger/zel/main/scripts/install/install.sh | sh
#   ZEL_VERSION=9.3.2 ZEL_INSTALL_DIR=$HOME/bin sh install.sh
#
# Environment:
#   ZEL_VERSION          release tag to install (default: latest GitHub release)
#   ZEL_INSTALL_DIR      destination directory (default: $HOME/.local/bin)
#   ZEL_INSTALL_BAZEL    set to 1 to also install the drop-in name `bazel`
#   ZEL_RELEASE_BASE_URL override the download base (default: GitHub releases of scottpledger/zel)

set -eu

REPO="scottpledger/zel"
BASE="${ZEL_RELEASE_BASE_URL:-https://github.com/${REPO}/releases}"
DEST="${ZEL_INSTALL_DIR:-${HOME}/.local/bin}"

die() { echo "install.sh: $*" >&2; exit 1; }

case "$(uname -s)" in
  Linux) OS=linux ;;
  Darwin) OS=darwin ;;
  *) die "unsupported OS $(uname -s); use install.ps1 on Windows" ;;
esac
case "$(uname -m)" in
  x86_64|amd64) ARCH=x86_64 ;;
  aarch64|arm64) ARCH=arm64 ;;
  *) die "unsupported architecture $(uname -m)" ;;
esac

command -v curl >/dev/null 2>&1 || command -v wget >/dev/null 2>&1 || die "need curl or wget"

fetch() { # url dest
  if command -v curl >/dev/null 2>&1; then curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then wget -q "$1" -O "$2"
  else die "need curl or wget"; fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | awk '{print $1}'
  elif command -v openssl >/dev/null 2>&1; then openssl dgst -sha256 -r "$1" | awk '{print $1}'
  else die "need sha256sum, shasum or openssl to verify the download"; fi
}

TMP="$(mktemp -d "${TMPDIR:-/tmp}/zel-install.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT INT TERM

VERSION="${ZEL_VERSION:-}"
if [ -z "$VERSION" ]; then
  fetch "https://api.github.com/repos/${REPO}/releases/latest" "$TMP/latest.json"
  VERSION="$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$TMP/latest.json" | head -n 1)"
  [ -n "$VERSION" ] || die "could not determine the latest release; set ZEL_VERSION"
fi
NUM="${VERSION#v}"

ASSET="zel-${NUM}-${OS}-${ARCH}"
# Release tags may or may not carry a leading "v"; GitHub does not redirect between them.
TAG=""
for candidate in "$VERSION" "$NUM" "v${NUM}"; do
  if fetch "${BASE}/download/${candidate}/${ASSET}.sha256" "$TMP/${ASSET}.sha256" 2>/dev/null; then
    TAG="$candidate"
    break
  fi
done
[ -n "$TAG" ] || die "no release asset ${ASSET} found for ${VERSION}"
echo "Downloading ${ASSET} (${TAG})..."
fetch "${BASE}/download/${TAG}/${ASSET}" "$TMP/${ASSET}"

WANT="$(awk '{print $1}' "$TMP/${ASSET}.sha256" | tr -d '\r' | tr 'A-F' 'a-f')"
GOT="$(sha256_of "$TMP/${ASSET}")"
case "$WANT" in
  [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]*) ;;
  *) die "malformed checksum file for ${ASSET}" ;;
esac
[ "${#WANT}" -eq 64 ] || die "malformed checksum file for ${ASSET}"
[ "$WANT" = "$GOT" ] || die "SHA-256 mismatch for ${ASSET}: expected ${WANT}, got ${GOT}"

mkdir -p "$DEST"
install -m 0755 "$TMP/${ASSET}" "$DEST/zel"
if [ "${ZEL_INSTALL_BAZEL:-0}" = "1" ]; then
  install -m 0755 "$TMP/${ASSET}" "$DEST/bazel"
fi
echo "Installed zel ${NUM} to ${DEST}/zel (SHA-256 verified)."
case ":${PATH}:" in
  *":${DEST}:"*) ;;
  *) echo "Note: ${DEST} is not on your PATH." ;;
esac
