#!/usr/bin/env bash
set -euo pipefail
f=bazel_tools/tools/bash/runfiles/runfiles.bash
source "${RUNFILES_DIR:-/dev/null}/$f" 2>/dev/null || \
  source "$(grep -sm1 "^$f " "${RUNFILES_MANIFEST_FILE:-/dev/null}" | cut -f2- -d' ')" 2>/dev/null || \
  source "$0.runfiles/$f" 2>/dev/null || { echo>&2 "ERROR: cannot find $f"; exit 1; }
source "$(rlocation io_bazel/examples/shell/lib.sh)"
OUTPUT=$(showfile)
EXPECTED=$(cat "$(rlocation io_bazel/examples/shell/data/test_file.txt)")
[ "${OUTPUT}" == "${EXPECTED}" ] || { echo "mismatch"; exit 1; }
