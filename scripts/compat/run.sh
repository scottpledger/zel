#!/usr/bin/env bash
# Copyright 2026 The Zel Authors. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Runs the real-world ruleset compatibility smoke checks listed in manifest.tsv against a
# zel binary and prints a markdown report. Exits non-zero only when a row's observed
# outcome contradicts its `expect` column (`any` rows are informational).
#
# Usage: scripts/compat/run.sh --zel=PATH [--manifest=FILE] [--only=NAME[,NAME...]]
#                              [--workdir=DIR] [--report=FILE]

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MANIFEST="${SCRIPT_DIR}/manifest.tsv"
ZEL=""
ONLY=""
WORK=""
REPORT=""

for arg in "$@"; do
  case "$arg" in
    --zel=*) ZEL="${arg#*=}" ;;
    --manifest=*) MANIFEST="${arg#*=}" ;;
    --only=*) ONLY="${arg#*=}" ;;
    --workdir=*) WORK="${arg#*=}" ;;
    --report=*) REPORT="${arg#*=}" ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done
[[ -x "$ZEL" ]] || { echo "--zel=PATH must point at an executable zel binary" >&2; exit 2; }
ZEL="$(cd "$(dirname "$ZEL")" && pwd)/$(basename "$ZEL")"

OWN_WORK=0
if [[ -z "$WORK" ]]; then
  WORK="$(mktemp -d "${TMPDIR:-/tmp}/zel-compat.XXXXXX")"
  OWN_WORK=1
fi
mkdir -p "$WORK"
WORK="$(cd "$WORK" && pwd)"
declare -a OUTPUT_BASES=()

cleanup() {
  local ob
  for ob in "${OUTPUT_BASES[@]:-}"; do
    [[ -n "$ob" ]] && "$ZEL" --output_base="$ob" shutdown >/dev/null 2>&1
  done
  if [[ "$OWN_WORK" == 1 ]]; then
    chmod -R u+w "$WORK" 2>/dev/null
    rm -rf "$WORK"
  fi
}
trap cleanup EXIT

wanted() {
  [[ -z "$ONLY" ]] && return 0
  [[ ",$ONLY," == *",$1,"* ]]
}

fetch() { # name repo sha -> checkout dir on stdout
  local dir="$WORK/src/$1"
  if [[ ! -d "$dir/.git" ]]; then
    mkdir -p "$dir"
    git -C "$dir" init -q &&
      git -C "$dir" remote add origin "https://github.com/$2.git" &&
      git -C "$dir" fetch -q --depth 1 origin "$3" &&
      git -C "$dir" checkout -q FETCH_HEAD || return 1
  fi
  printf '%s\n' "$dir"
}

LOG="$WORK/logs"
mkdir -p "$LOG"
rows=""
mismatches=0

while IFS=$'\t' read -r name repo sha workdir expect tmo args; do
  [[ -z "${name// /}" || "$name" == \#* ]] && continue
  wanted "$name" || continue

  if ! src="$(fetch "$name" "$repo" "$sha" 2>"$LOG/$name.fetch.log")"; then
    status="fetch-failed"; secs=0
  else
    ob="$WORK/ob/$name"
    mkdir -p "$ob"
    OUTPUT_BASES+=("$ob")
    # shellcheck disable=SC2086 # `args` is a whitespace separated zel command line.
    start=$SECONDS
    (cd "$src/$workdir" && timeout "$tmo" "$ZEL" --output_base="$ob" $args) \
      >"$LOG/$name.log" 2>&1
    rc=$?
    secs=$((SECONDS - start))
    if [[ $rc -eq 0 ]]; then status="pass"
    elif [[ $rc -eq 124 ]]; then status="timeout"
    else status="fail($rc)"; fi
  fi

  verdict="ok"
  case "$expect" in
    pass) [[ "$status" == pass ]] || verdict="MISMATCH" ;;
    fail) [[ "$status" == fail* ]] || verdict="MISMATCH" ;;
    any) verdict="info" ;;
    *) verdict="BAD-EXPECT" ;;
  esac
  [[ "$verdict" == MISMATCH || "$verdict" == BAD-EXPECT ]] && mismatches=$((mismatches + 1))
  rows+="| \`$name\` | \`${repo}@${sha:0:10}\` | \`zel $args\` | $expect | $status | ${secs}s | $verdict |"$'\n'
  if [[ "$verdict" == MISMATCH ]]; then
    echo "::group::$name log tail"; tail -n 40 "$LOG/$name.log" 2>/dev/null; echo "::endgroup::"
  fi
done <"$MANIFEST"

report="## Real-world ruleset compatibility

| Name | Pin | Command | Expect | Result | Time | Verdict |
| --- | --- | --- | --- | --- | --- | --- |
${rows}"
printf '%s\n' "$report"
[[ -n "$REPORT" ]] && printf '%s\n' "$report" >"$REPORT"

if [[ -n "${KEEP_LOGS:-}" ]]; then
  mkdir -p "$KEEP_LOGS" && cp -r "$LOG"/. "$KEEP_LOGS"/
fi
[[ $mismatches -eq 0 ]]
