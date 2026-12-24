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
export ZEL_HEAP_DUMP_DIR=/tmp/hd
# start a build, then at the moment of interest:
echo analyzed > /tmp/hd/request        # writes /tmp/hd/heap.N.analyzed.heap
jeprof --collapsed target/release/zel /tmp/hd/heap.0.analyzed.heap   # jeprof ships in tikv-jemalloc-sys's build dir
jeprof --base=A.heap B.heap ...                                       # growth between two dumps
```

The profile attributes *live* bytes to allocation call sites, so it shows what an analysis
retains (not only what it allocates).
