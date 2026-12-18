#!/usr/bin/env bash
# Copyright 2026 The Zel Authors. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Upstream parity harness: runs curated Bazel 9.3.2 example workspaces
# (parity/examples/<name>/) against a zel binary and checks the outcomes
# listed in each workspace's cases.tsv. See parity/README.md.
#
# Usage: parity/run.sh [--zel=PATH] [--filter=REGEX] [--list]
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
ZEL="${ZEL_BIN:-${ROOT}/target/debug/zel}"
FILTER=""
LIST=0
for arg in "$@"; do
  case "${arg}" in
    --zel=*) ZEL="${arg#--zel=}" ;;
    --filter=*) FILTER="${arg#--filter=}" ;;
    --list) LIST=1 ;;
    *) echo "unknown argument: ${arg}" >&2; exit 2 ;;
  esac
done
[[ "${LIST}" == 1 || -x "${ZEL}" ]] || { echo "zel binary not found: ${ZEL}" >&2; exit 2; }

# Isolate from any ambient Bazelisk/Zel configuration.
unset USE_ZEL_VERSION USE_BAZEL_VERSION ZEL_SKIP_WRAPPER BAZELISK_SKIP_WRAPPER

# Known gap: actions run through linux-sandbox cannot yet see the absolute
# execroot symlink targets used by sh_test/cc_test outputs, so default to
# the standalone strategy. Set PARITY_SPAWN_STRATEGY="" to use the default.
SPAWN="${PARITY_SPAWN_STRATEGY-standalone}"
SPAWN_FLAG=()
[[ -n "${SPAWN}" ]] && SPAWN_FLAG=("--spawn_strategy=${SPAWN}")

WORK="$(mktemp -d "${TMPDIR:-/tmp}/zel-parity.XXXXXX")"
cleanup() {
  for ob in "${WORK}"/*/ob; do
    [[ -d "${ob}" ]] && "${ZEL}" --output_base="${ob}" shutdown >/dev/null 2>&1
  done
  chmod -R u+w "${WORK}" 2>/dev/null
  rm -rf "${WORK}"
}
trap cleanup EXIT

pass=0
failed=0
xfail=0
for ws in "${SCRIPT_DIR}"/examples/*/; do
  name="$(basename "${ws}")"
  [[ -f "${ws}/cases.tsv" ]] || continue
  mkdir -p "${WORK}/${name}"
  cp -R "${ws}" "${WORK}/${name}/ws"
  while IFS=$'\t' read -r expect cmd target needle; do
    [[ -z "${expect}" || "${expect}" == \#* ]] && continue
    id="${name}: ${cmd} ${target}"
    if [[ -n "${FILTER}" && ! "${id}" =~ ${FILTER} ]]; then continue; fi
    if [[ "${LIST}" == 1 ]]; then echo "${id} (expect ${expect})"; continue; fi
    out="$(cd "${WORK}/${name}/ws" && "${ZEL}" --output_base="${WORK}/${name}/ob" \
      "${cmd}" ${SPAWN_FLAG[@]+"${SPAWN_FLAG[@]}"} "${target}" 2>&1)"
    rc=$?
    ok=1
    # xfail: a known divergence from Bazel. It must keep failing; an
    # unexpected pass is reported so the case can be promoted to `pass`.
    if [[ "${expect}" == xfail ]]; then
      if [[ ${rc} -ne 0 ]]; then
        echo "XFAIL: ${id}"; xfail=$((xfail + 1)); continue
      fi
      echo "XPASS: ${id} (now passes; change expect to pass)"
      failed=$((failed + 1)); continue
    fi
    if [[ "${expect}" == pass && ${rc} -ne 0 ]]; then ok=0; fi
    if [[ "${expect}" == fail && ${rc} -eq 0 ]]; then ok=0; fi
    if [[ -n "${needle}" && "${out}" != *"${needle}"* ]]; then ok=0; fi
    if [[ ${ok} -eq 1 ]]; then
      echo "PASS: ${id}"; pass=$((pass + 1))
    else
      echo "FAIL: ${id} (rc=${rc}, expected ${expect})"
      echo "${out}" | tail -20 | sed 's/^/    /'
      failed=$((failed + 1))
    fi
  done < "${ws}/cases.tsv"
done
[[ "${LIST}" == 1 ]] && exit 0
echo "parity: ${pass} passed, ${xfail} xfail, ${failed} failed"
[[ ${failed} -eq 0 ]]
