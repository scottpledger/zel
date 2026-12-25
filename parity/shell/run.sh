#!/usr/bin/env bash
# Copyright 2026 The Zel Authors. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Runs curated upstream Bazel 9.3.2 shell integration tests
# (src/test/shell/...) against a zel binary. Upstream files are fetched at the
# commit in UPSTREAM_COMMIT, verified against upstream.lock, and cached.
# A shim runfiles tree maps `io_bazel/src/bazel` to zel.
#
# Usage: parity/shell/run.sh [--zel=PATH] [--filter=REGEX] [--shard=I/N] [--list]
#
# --shard=I/N runs shard I (1-based) of N. Whole upstream test files are assigned to shards
# (greedy by case count, so the split is deterministic and balanced), which keeps each
# file's cases in their original order within one job. N CI jobs together cover the table
# exactly once.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${HERE}/../.." && pwd)"
ZEL="${ZEL_BIN:-${ROOT}/target/debug/zel}"
FILTER=""
LIST=0
SHARD_INDEX=1
SHARD_COUNT=1
for arg in "$@"; do
  case "${arg}" in
    --zel=*) ZEL="${arg#--zel=}" ;;
    --filter=*) FILTER="${arg#--filter=}" ;;
    --shard=*)
      spec="${arg#--shard=}"
      # Exactly one slash, digits on both sides (so 3, 1/2/3 and 1/ are all rejected).
      if ! [[ "${spec}" =~ ^([0-9]+)/([0-9]+)$ ]]; then
        echo "invalid --shard (want I/N with 1 <= I <= N): ${spec}" >&2; exit 2
      fi
      SHARD_INDEX="${BASH_REMATCH[1]}"
      SHARD_COUNT="${BASH_REMATCH[2]}"
      # Force base 10 so a padded value such as 07 is not read as octal, and keep the
      # canonical form for the string comparisons below.
      SHARD_INDEX=$((10#${SHARD_INDEX}))
      SHARD_COUNT=$((10#${SHARD_COUNT}))
      if (( SHARD_COUNT < 1 || SHARD_INDEX < 1 || SHARD_INDEX > SHARD_COUNT )); then
        echo "invalid --shard (want I/N with 1 <= I <= N): ${spec}" >&2; exit 2
      fi ;;
    --list) LIST=1 ;;
    *) echo "unknown argument: ${arg}" >&2; exit 2 ;;
  esac
done
COMMIT="$(tr -d '[:space:]' < "${HERE}/UPSTREAM_COMMIT")"
CACHE="${PARITY_UPSTREAM_CACHE:-${HOME}/.cache/zel-parity/upstream/${COMMIT}}"

# Prints "<test file><TAB><shard>" for every file in cases.tsv. Files are placed largest
# first (ties by name) on the currently lightest shard, which balances the case counts.
shard_map() {
  grep -v '^#' "${HERE}/cases.tsv" | awk -F'\t' -v n="${SHARD_COUNT}" '
    NF>=3 { count[$2]++ }
    END {
      for (f in count) printf "%d\t%s\n", count[f], f | "sort -k1,1nr -k2,2"
      close("sort -k1,1nr -k2,2")
    }' | awk -F'\t' -v n="${SHARD_COUNT}" '
      { best = 1
        for (k = 2; k <= n; k++) if (load[k] < load[best]) best = k
        load[best] += $1; print $2 "\t" best }'
}

sha256_of() { if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }

# Downloads one upstream file. GitHub answers 503 for minutes during an outage, so this retries
# for several minutes and tries a second host for the same commit before giving up. The caller
# checks the sha256 against upstream.lock, so a mirror cannot substitute different content.
download_upstream() {
  local path="$1" out="$2" attempt max="${PARITY_FETCH_ATTEMPTS:-8}" url
  for ((attempt = 1; attempt <= max; attempt++)); do
    for url in "https://raw.githubusercontent.com/bazelbuild/bazel/${COMMIT}/${path}" \
               "https://github.com/bazelbuild/bazel/raw/${COMMIT}/${path}"; do
      if curl -fsSL --retry 3 --retry-all-errors --connect-timeout 20 --max-time 180 -o "${out}" "${url}"; then
        return 0
      fi
    done
    [[ ${attempt} -lt ${max} ]] && { echo "fetch of ${path} failed (attempt ${attempt}/${max}); retrying" >&2; sleep $((attempt * 15)); }
  done
  return 1
}

fetch_upstream() {
  mkdir -p "${CACHE}"
  while read -r sum path; do
    [[ -z "${sum}" || "${sum}" == \#* ]] && continue
    local dest="${CACHE}/${path}"
    if [[ ! -f "${dest}" || "$(sha256_of "${dest}")" != "${sum}" ]]; then
      mkdir -p "$(dirname "${dest}")"
      download_upstream "${path}" "${dest}.tmp" || { echo "failed to fetch ${path}" >&2; exit 2; }
      mv "${dest}.tmp" "${dest}"
      [[ "$(sha256_of "${dest}")" == "${sum}" ]] \
        || { echo "checksum mismatch for ${path}" >&2; rm -f "${dest}"; exit 2; }
    fi
  done < "${HERE}/upstream.lock"
}

if [[ "${LIST}" == 1 ]]; then
  MAP_FILE="$(mktemp)"; shard_map > "${MAP_FILE}"
  grep -v '^#' "${HERE}/cases.tsv" | awk -F'\t' -v n="${SHARD_COUNT}" -v i="${SHARD_INDEX}" \
    -v map_file="${MAP_FILE}" '
      BEGIN { while ((getline line < map_file) > 0) { split(line, kv, "\t"); shard[kv[1]] = kv[2] } }
      NF>=3 && shard[$2] == i { print $2" "$3" (expect "$1")" }'
  rm -f "${MAP_FILE}"
  exit 0
fi
# The wrapper runs from temp directories, so the binary path must be absolute.
[[ "${ZEL}" == /* ]] || ZEL="$(cd "$(dirname "${ZEL}")" 2>/dev/null && pwd)/$(basename "${ZEL}")"
[[ -x "${ZEL}" ]] || { echo "zel binary not found: ${ZEL}" >&2; exit 2; }
fetch_upstream

# `linux-sandbox` needs unprivileged user namespaces with mounts. Recent Ubuntu images (the
# GitHub `ubuntu-latest` runner) restrict them through AppArmor, which makes zel (like Bazel)
# stop registering the `linux-sandbox` strategy and fails the upstream sandboxing tests that
# need it. Lift the restriction when it is the cause and passwordless sudo is available.
enable_unprivileged_userns() {
  [[ "$(uname -s)" == Linux ]] || return 0
  command -v unshare >/dev/null || return 0
  unshare -Urm true 2>/dev/null && return 0
  local knob=kernel.apparmor_restrict_unprivileged_userns
  # `sysctl` lives in /sbin, which is not on every user's PATH; sudo's secure_path has it.
  if sudo -n sysctl -n "${knob}" >/dev/null 2>&1; then
    echo "unprivileged user namespaces are restricted; setting ${knob}=0" >&2
    sudo -n sysctl -w "${knob}=0" >&2 || true
  fi
  if unshare -Urm true 2>/dev/null; then
    echo "unprivileged user namespaces: available" >&2
  else
    echo "WARNING: unprivileged user namespaces are unavailable; linux-sandbox tests will fail" >&2
  fi
}
enable_unprivileged_userns

# Locate the Bash runfiles library vendored with rules_shell.
RUNFILES_BASH="$(ls "${ROOT}"/third_party/bcr/rules_shell/*/shell/runfiles/runfiles.bash | tail -1)"
unset USE_ZEL_VERSION USE_BAZEL_VERSION ZEL_SKIP_WRAPPER BAZELISK_SKIP_WRAPPER

# Not under /tmp: the upstream test bazelrc passes --sandbox_tmpfs_path=/tmp, and
# (like Bazel) a sandbox below a tmpfs path cannot work.
WORK_ROOT="${PARITY_WORK_ROOT:-${HOME}/.cache/zel-parity/work}"
mkdir -p "${WORK_ROOT}"
WORK="$(mktemp -d "${WORK_ROOT}/run.XXXXXX")"
cleanup() {
  chmod -R u+w "${WORK}" 2>/dev/null
  rm -rf "${WORK}"
}
trap cleanup EXIT

# Shim runfiles tree: io_bazel/ (upstream layout), _main -> io_bazel, bazel_tools runfiles.
SRC="${WORK}/runfiles"
mkdir -p "${SRC}/io_bazel/src" "${SRC}/bazel_tools/tools/bash/runfiles" "${SRC}/io_bazel/tools"
cp -R "${CACHE}/src/test" "${SRC}/io_bazel/src/test"
cp "${RUNFILES_BASH}" "${SRC}/bazel_tools/tools/bash/runfiles/runfiles.bash"
ln -s io_bazel "${SRC}/_main"
touch "${SRC}/io_bazel/tools/BUILD" "${SRC}/io_bazel/WORKSPACE"
cat > "${SRC}/io_bazel/src/bazel" <<EOS
#!/usr/bin/env bash
exec "${ZEL}" "\$@"
EOS
# Some tests (e.g. client_test.sh) rely on the Bash runfiles library being
# preloaded by the Bazel test runner; preload it for every test via BASH_ENV.
cat > "${SRC}/preload.bash" <<EOS
export RUNFILES_DIR="${SRC}"
source "${SRC}/bazel_tools/tools/bash/runfiles/runfiles.bash"
EOS
chmod +x "${SRC}/io_bazel/src/bazel" "${SRC}/io_bazel/src/test/shell/bin/bazel"

# testenv.sh `copy_examples` resolves io_bazel/examples/cpp/BUILD and copies its grandparent. When
# the runfile is missing it expands to `cp -RL / .`, which copies the whole filesystem. Provide an
# empty examples tree so those tests fail quickly instead.
mkdir -p "${SRC}/io_bazel/examples/cpp" && : > "${SRC}/io_bazel/examples/cpp/BUILD"

# A test that hangs (rc=124 after PARITY_TEST_TIMEOUT seconds) counts as failed, so it can be an xfail
# instead of stalling the whole run. Skipped where `timeout` is missing (stock macOS).
TIMEOUT_CMD=(); SHUTDOWN_TIMEOUT_CMD=()
if command -v timeout >/dev/null; then
  TIMEOUT_CMD=(timeout -k 10 "${PARITY_TEST_TIMEOUT:-900}")
  SHUTDOWN_TIMEOUT_CMD=(timeout -k 5 120)
fi

pass=0; xfail=0; failed=0
SHARD_MAP="$(shard_map)"
# The table is read on fd 3 and every child gets /dev/null as stdin: a test (or zel) that reads
# stdin would otherwise swallow the rest of cases.tsv and silently end the loop early.
rows_seen=0
while IFS=$'\t' read -r expect path func <&3; do
  [[ -z "${expect}" || "${expect}" == \#* ]] && continue
  rows_seen=$((rows_seen + 1))
  id="${path##*/}: ${func}"
  # Shards own whole test files (see shard_map), decided before --filter so the split is the
  # same for every shard whatever the filter.
  [[ "$(awk -F'\t' -v f="${path}" '$1 == f { print $2 }' <<<"${SHARD_MAP}")" == "${SHARD_INDEX}" ]] || continue
  if [[ -n "${FILTER}" && ! "${id}" =~ ${FILTER} ]]; then continue; fi
  tdir="${WORK}/run-${pass}-${xfail}-${failed}"
  mkdir -p "${tdir}/tmp" "${tdir}/undeclared"
  out="$(cd "${tdir}" && env \
    RUNFILES_DIR="${SRC}" TEST_SRCDIR="${SRC}" TEST_TMPDIR="${tdir}/tmp" \
    TEST_UNDECLARED_OUTPUTS_DIR="${tdir}/undeclared" TEST_WORKSPACE=_main \
    TESTBRIDGE_TEST_ONLY="${func}" PRODUCT_NAME=bazel BASH_ENV="${SRC}/preload.bash" \
    ${TIMEOUT_CMD[@]+"${TIMEOUT_CMD[@]}"} bash "${SRC}/io_bazel/${path}" </dev/null 2>&1)"
  rc=$?
  if [[ "${expect}" == xfail ]]; then
    if [[ ${rc} -ne 0 ]]; then echo "XFAIL: ${id}"; xfail=$((xfail + 1))
    else echo "XPASS: ${id} (now passes; change expect to pass)"; failed=$((failed + 1)); fi
  elif [[ "${expect}" == fail && ${rc} -ne 0 ]]; then
    echo "PASS: ${id} (failed as expected)"; pass=$((pass + 1))
  elif [[ "${expect}" == pass && ${rc} -eq 0 ]]; then
    echo "PASS: ${id}"; pass=$((pass + 1))
  else
    echo "FAIL: ${id} (rc=${rc})"; echo "${out}" | tail -25 | sed 's/^/    /'
    failed=$((failed + 1))
  fi
  # Stop the server the test started (workspace and startup flags come from the test's bazelrc).
  if [[ -d "${tdir}/tmp/workspace" ]]; then
    (cd "${tdir}/tmp/workspace" && TEST_TMPDIR="${tdir}/tmp" ${SHUTDOWN_TIMEOUT_CMD[@]+"${SHUTDOWN_TIMEOUT_CMD[@]}"} "${ZEL}" --nohome_rc --nosystem_rc \
      --bazelrc="${tdir}/tmp/bazelrc" shutdown </dev/null >/dev/null 2>&1) || true
  fi
done 3< "${HERE}/cases.tsv"
rows_total="$(grep -v '^#' "${HERE}/cases.tsv" | awk -F'\t' 'NF>=3' | wc -l | tr -d ' ')"
if [[ "${rows_seen}" != "${rows_total}" ]]; then
  echo "upstream shell parity: read ${rows_seen} of ${rows_total} table rows (the table was cut short)" >&2
  exit 3
fi
echo "upstream shell parity: ${pass} passed, ${xfail} xfail, ${failed} failed"
[[ ${failed} -eq 0 ]]
