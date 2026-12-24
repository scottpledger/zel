#!/bin/bash
# Measures the peak resident memory of the zel server daemon across one command.
#
#   scripts/mem_bench.sh <zel-binary> <output_base> <label> <workspace> <zel args...>
#
# Run it twice on the same output base (e.g. `build //x` then `build -c opt //x`) to see what a
# warm server holds while it re-analyzes. Prints one line:
#   <label>: wall=..s sampled_peak=..MB daemon_hwm=..MB final_rss=..MB
# Set DUMP_AT_MB=<n> with a `--features zel-client/heap-profile` binary (see
# docs/memory-profiling.md) to request a jemalloc heap dump once the daemon passes n MB.
# usage: mb.sh <zel-binary> <output_base> <label> <zel build args...>
# Runs one zel command in gvisor and prints daemon peak/final RSS afterwards.
Z=$1; OB=$2; L=$3; WS=$4; shift 4
cd "$WS" || exit 1
start=$(date +%s)
timeout 3000 $Z --output_base=$OB "$@" > /tmp/mb-$L.log 2>&1 &
CP=$!
peak=0; dumped=0
while kill -0 $CP 2>/dev/null; do
  D=$(pgrep -f "internal_server_daemon.*output_base=$OB" | head -1)
  if [ -n "$D" ]; then r=$(awk '/VmRSS/{print $2}' /proc/$D/status 2>/dev/null); [ -n "$r" ] && [ "$r" -gt "$peak" ] && peak=$r; fi; echo "$(date +%s) $r" >> /tmp/mb-rss-$L.log
  [ -n "$DUMP_AT_MB" ] && [ $dumped = 0 ] && [ $((peak/1024)) -gt $DUMP_AT_MB ] && { echo $L > /tmp/hd/request; dumped=1; }
  sleep 2
done
D=$(pgrep -f "internal_server_daemon.*output_base=$OB" | head -1)
hwm=$(awk '/VmHWM/{print $2}' /proc/$D/status 2>/dev/null); rss=$(awk '/VmRSS/{print $2}' /proc/$D/status 2>/dev/null)
echo "$L: wall=$(( $(date +%s)-start ))s sampled_peak=$((peak/1024))MB daemon_hwm=$((hwm/1024))MB final_rss=$((rss/1024))MB"
grep -m1 -E "Analyzed|ERROR:" /tmp/mb-$L.log | cut -c1-160
