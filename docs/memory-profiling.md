# Memory profiling

Zel's analysis state is large (one `ConfiguredTarget`, its actions and Starlark values per
analysed target), so memory is tracked separately from speed.

## Peak memory of a command

`scripts/mem_bench.sh <zel> <output_base> <label> <workspace> <args...>` runs one command and
reports the daemon's sampled peak RSS, `VmHWM` and final RSS. Run it twice on one output base
(`build //x`, then `build -c opt //x`) to check that a warm server frees its previous analysis
before building the next one: the second peak must stay near the first.

## Where the memory is: jemalloc heap profiles

```sh
cargo build --release --bin zel --features zel-client/heap-profile   # use CARGO_PROFILE_RELEASE_DEBUG=line-tables-only for symbols
export MALLOC_CONF=prof:true,prof_active:true,lg_prof_sample:18,prof_prefix:/tmp/hd/jeprof
# macOS: also export _RJEM_MALLOC_CONF with the same value (see below)
export ZEL_HEAP_DUMP_DIR=/tmp/hd
# start a build, then at the moment of interest:
echo analyzed > /tmp/hd/request        # writes /tmp/hd/heap.N.analyzed.heap
jeprof --collapsed target/release/zel /tmp/hd/heap.0.analyzed.heap   # jeprof ships in tikv-jemalloc-sys's build dir
jeprof --base=A.heap B.heap ...                                       # growth between two dumps
```

The profile attributes *live* bytes to allocation call sites, so it shows what an analysis
retains (not only what it allocates).

Each dump also writes `heap.<pid>.<n>.<name>.stats` with jemalloc's accounting at that moment:
`allocated` (what the program holds), `active` (rounded up to pages), `resident` (what the
allocator keeps mapped and touched), `mapped` and `retained`. A `resident` far above `allocated`
means the server's RSS is allocator overhead (fragmentation, dirty pages waiting to decay), not live
data, and the heap profile cannot explain it. On macOS the same feature builds jemalloc in for the
profiled binary only (normal macOS builds keep the system allocator). There jemalloc keeps its
`_rjem_` symbol prefix, so it reads `_RJEM_MALLOC_CONF` instead of `MALLOC_CONF`: export both.

## Regression check

`scripts/check_memory_budget.sh <zel>` analyses a 5,000-target synthetic graph of Starlark-rule
targets in a real daemon, then re-analyses it with `-c opt` on the same server. It fails when the
first analysis' peak RSS exceeds `BUDGET_MB` or the second analysis' peak exceeds
`SECOND_FACTOR` (1.25) times the first. Before the previous analysis was freed *and returned to
the allocator* (`discard_last_resolver`), the second peak was 1,366 MB against 746 MB.
