#!/bin/bash
# Memory regression check: analyses a synthetic layered graph of Starlark-rule targets in a real
# daemon, then re-analyses it under another configuration on the same server, and fails when
#   * the daemon's peak RSS after the first analysis exceeds BUDGET_MB, or
#   * the second analysis pushes the peak above SECOND_FACTOR x the first (the previous analysis
#     state is still alive while the new one is built).
#
#   scripts/check_memory_budget.sh <zel-binary>      (PACKAGES, TARGETS, BUDGET_MB, SECOND_FACTOR override)
#
# Unix only. See docs/memory-profiling.md for finding out *why* a budget was exceeded.
set -euo pipefail
ZEL=$(realpath "$1")
PACKAGES=${PACKAGES:-20}
TARGETS=${TARGETS:-250}
BUDGET_MB=${BUDGET_MB:-1000}
SECOND_FACTOR=${SECOND_FACTOR:-1.25}
ROOT=$(mktemp -d)
trap '"$ZEL" --output_base="$ROOT/ob" shutdown >/dev/null 2>&1 || true; rm -rf "$ROOT"' EXIT
WS=$ROOT/ws; mkdir -p "$WS"
echo 'module(name = "membudget")' > "$WS/MODULE.bazel"
: > "$WS/BUILD"
cat > "$WS/defs.bzl" <<'EOF'
MyInfo = provider(fields = ["files", "name", "labels"])

def _impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".out")
    inputs = depset(direct = [out], transitive = [d[MyInfo].files for d in ctx.attr.deps])
    args = ctx.actions.args()
    args.add_all(inputs)
    ctx.actions.run_shell(outputs = [out], inputs = inputs, command = "echo $@ > " + out.path, arguments = [args])
    return [DefaultInfo(files = depset([out])), MyInfo(files = inputs, name = ctx.label.name, labels = [str(d.label) for d in ctx.attr.deps])]

my_rule = rule(implementation = _impl, attrs = {"deps": attr.label_list(providers = [MyInfo])})
EOF
for ((p = 0; p < PACKAGES; p++)); do
  mkdir -p "$WS/p$p"
  {
    echo 'load("//:defs.bzl", "my_rule")'
    for ((t = 0; t < TARGETS; t++)); do
      if ((p == 0)); then deps=""; else deps="\"//p$((p - 1)):t$t\", \"//p$((p - 1)):t$(((t + 1) % TARGETS))\""; fi
      echo "my_rule(name = \"t$t\", deps = [$deps], visibility = [\"//visibility:public\"])"
    done
  } > "$WS/p$p/BUILD"
done
daemon_hwm_mb() {
  local pid; pid=$(pgrep -f "internal_server_daemon.*output_base=$ROOT/ob" | head -1)
  awk '/VmHWM/{print int($2/1024)}' "/proc/$pid/status"
}
cd "$WS"
"$ZEL" --output_base="$ROOT/ob" build --nobuild //... >/dev/null 2>"$ROOT/first.log" || { cat "$ROOT/first.log"; exit 1; }
FIRST=$(daemon_hwm_mb)
"$ZEL" --output_base="$ROOT/ob" build --nobuild -c opt //... >/dev/null 2>"$ROOT/second.log" || { cat "$ROOT/second.log"; exit 1; }
SECOND=$(daemon_hwm_mb)
echo "targets=$((PACKAGES * TARGETS)) first_peak=${FIRST}MB second_peak=${SECOND}MB (budget ${BUDGET_MB}MB, second <= ${SECOND_FACTOR}x first)"
fail=0
((FIRST > BUDGET_MB)) && { echo "FAIL: first analysis peak ${FIRST}MB exceeds ${BUDGET_MB}MB"; fail=1; }
awk -v s="$SECOND" -v f="$FIRST" -v k="$SECOND_FACTOR" 'BEGIN{exit !(s > f*k)}' && { echo "FAIL: re-analysis peak ${SECOND}MB > ${SECOND_FACTOR} x ${FIRST}MB: old analysis state is still alive"; fail=1; }
exit $fail
