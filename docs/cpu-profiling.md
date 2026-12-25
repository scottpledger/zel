# CPU profiling

Zel has an opt-in sampling profiler for finding where a command spends CPU time. It samples
every thread's stack at 499 Hz of process CPU time (the `pprof` crate, SIGPROF), in the client
and in the server daemon, and writes folded stacks (`thread;outer;...;inner count`).

```sh
cargo build --bin zel --features zel-client/cpu-profile      # Unix; debug or release
# release builds: CARGO_PROFILE_RELEASE_DEBUG=line-tables-only keeps names for inlined frames
export ZEL_CPU_PROFILE_DIR=/tmp/cpd; mkdir -p $ZEL_CPU_PROFILE_DIR
zel build //x                       # the daemon inherits the environment
echo after-build > $ZEL_CPU_PROFILE_DIR/request     # writes cpu.<daemon pid>.0.after-build.folded
echo reset > $ZEL_CPU_PROFILE_DIR/request           # starts a new sampling window instead
```

A `request` file that already exists when a process starts is treated as left over from an earlier run and ignored, so write requests after the build has started (the usual case is after it returns).

A dump covers everything since the start (or the last `reset`), so to profile only a restart
(analysis from a cold server), start the server with the variable set, run the build, then
write the request. Symbolizing takes about a minute and the file is large (hundreds of MB for
a big build, because stacks are deep); take the daemon's file (the biggest one).

Reading a profile:

```sh
scripts/folded_top.py cpu.123.0.after-build.folded --top 30            # self and inclusive frames
scripts/folded_top.py FILE --thread zel-analy --under analyze_starlark_rule
```

`--under SUBSTR` keeps only samples below the first frame whose name contains SUBSTR, which
answers "what is inside this span". The folded format also feeds `flamegraph.pl` and
`inferno-flamegraph` directly. Allocation and hashing frames dominate the leaves of most
profiles, so also attribute leaves to their nearest `zel_*` caller (group by the last frame
whose name starts with `zel_` or `<zel_`).

The sampler adds a few percent of CPU while on; never compare timings of a profiling build with
a normal one.
