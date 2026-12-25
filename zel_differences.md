# Zel vs. Bazel: living parity document

This is the single source of truth for how Zel differs from Bazel. It replaces the earlier audit
(a 4k-line snapshot of a much earlier prototype), `zel_status.md` and `zel_parity_tracker.md`;
those remain available in git history.

**How to keep this file honest**

* Describe *behavior and gaps*, not sizes. Do not write "N lines", "N of M flags" or percentages here; they rot.
  Link to the code (`crates/...`) or to the harness that measures the number instead.
* Every remaining gap links to the GitHub issue that tracks it. If you fix a gap, remove or update its row in the
  same PR. If you find a new gap, file an issue and add a row.
* `scripts/check_parity_docs.sh` (run in CI) checks that links resolve and that the crate table in `README.md` matches the workspace.

## Spec and ground truth

* **Spec:** Bazel 9.3.2 source. **Ground truth:** the real 9.3.2 binary (never go through Bazelisk for comparisons, and
  unset `USE_BAZEL_VERSION` when running `zel`, which re-execs real Bazel when it is set).
* Reported version is `zel_util::BAZEL_COMPAT_VERSION`; the only intentional identity deviation is the product name `zel`.
* Method: a verifier compares an area against the source and the real binary with differential matrices, a fixer fixes
  only verifier-confirmed items, and an independent verifier re-checks. Fixer self-reports have been unreliable; trust
  verifier or harness numbers only.

### Harnesses (where the numbers live)

| Area | Harness / script |
|---|---|
| Flag acceptance and tables | `scripts/verify_flags_vs_bazel.sh`, `scripts/check_flag_tables.sh`, `scripts/sweep_flag_acceptance.py` |
| Help topics, `info`, `config` ids | `scripts/diff_help_topics.sh`, `scripts/diff_cmds6.sh`, `scripts/diff_config_ids.sh` |
| build / test / run / coverage | `scripts/build_harness`, `scripts/diff_build.sh` |
| query / cquery / aquery | `scripts/query_harness`, `scripts/cq_harness`, `scripts/diff_query.sh` |
| bzlmod / fetch / vendor / lockfile | `scripts/bzlmod_harness`, `scripts/diff_bzlmod.sh` |
| Native rule definitions | `scripts/check_rule_defs.sh`, `scripts/verify_rule_defs_vs_bazel.py` |
| Real-world rulesets | `docs/bazel-vs-zel-compat/` |

Whole-workspace tests: `scripts/heavy.sh cargo test --workspace --release --no-fail-fast -- --test-threads=2`
(memory-safe wrapper: global lock, shared target dir, server cleanup). Run every heavy cargo/harness command through it.

### Nondeterminism policy

Real Bazel is itself nondeterministic in a few places: query graph/minrank/maxrank, `--order_output=no`,
`//:all` with several broken targets (which error is first), `--notest_keep_going` skip counts, forced-sharding
failure shard, flag spellcheck ties, coverage report block order, BEP final progress ordering and history-dependent
lines. cquery/aquery ordering is deterministic in Bazel and must match exactly. The comparator
(`scripts/harness_common/compare.py`) is strict by default and only relaxes a case that has recorded evidence
(`scripts/<harness>/nondet/<case>.json`, produced by `scripts/harness_common/prove_nondet.py`). Platform-only facts
are in `scripts/harness_common/PLATFORM_FACTS.md`.

## What exists today (by crate)

See the crate table in [README.md](README.md). In short: a gRPC daemon and client (`zel-server`, `zel-client`, including
the built-in Bazelisk logic in `crates/zel-client/src/bazelisk.rs`), an options framework generated from the 9.3.2
sources (`zel-options`), a full Starlark interpreter with resolver, bigint, floats, type checker, debugger and profiler
(`zel-starlark`), loading and package evaluation (`zel-packages`), bzlmod with registries, downloads, archives,
`repository_ctx`/`module_ctx`, extensions and lockfile (`zel-bzlmod`), analysis and rule APIs (`zel-analysis`,
`zel-rules`, `zel-builtins`), execution, sandboxes and workers (`zel-exec`, `zel-sandbox`), a REAPI client
(`zel-remote`), incremental Skyframe (`zel-skyframe`), query/cquery/aquery (`zel-query`) and BEP/exec-log/profile
writers (`zel-events`, `zel-proto`).

C++, Java, Python and proto rules run as the vendored real Starlark (`third_party/bcr`, `third_party/bcr_modules`,
pins checked against the 9.3.2 `MODULE.bazel.lock`). Native `sh_*`/`cc_*`/`java_*`/`py_*` rules were removed because
Bazel 9 has none: BUILD files must `load()` them.

## Intentional deviations

* **JVM facts** in `info` (`java-runtime`, `java-vm`, heap and GC keys, `peak-heap-size`, `server_log` naming) are
  computed from Zel's own runtime by the same templates as Bazel's `InfoItem`s; see the table in [README.md](README.md).
* **Spellcheck ties** (`--nobogus` suggestions) depend on JVM identity hash codes in Bazel and cannot be reproduced.
* **HTTP downloader** retries and timeouts follow `HttpConnector` but run natively on `ureq` + `rustls`.
* **`.zelrc`** is not read; only `.bazelrc` is, as in Bazel. `.zelversion`/`USE_ZEL_VERSION` are supported in addition to the Bazelisk names.
* **`ArchivedTreeArtifact` / `--archived_tree_artifact_mnemonics_filter`** are accepted (default `-.*`) but no archive is
  produced or tracked. In Bazel's open-source tree nothing generates the `:archived_tree_artifacts/**.zip` file: the flag
  only gates `ActionOutputMetadataStore` / `ActionCacheChecker` bookkeeping for an archive that a custom action would have
  to write, so a default build behaves identically.
* **`--experimental_cpu_load_scheduling`** samples host CPU load from `/proc/stat` on Linux only; elsewhere the load term is
  0 and only the per-window estimate and the `3 * cpu` running-action ceiling apply.
* **9.3.2 vs. Bazel HEAD** skew (rules_java, rules_cc, platform fingerprints) is documented by evidence in
  `scripts/harness_common/PLATFORM_FACTS.md`, not by allowlists.

## Open gaps by area

Rows link to the tracking issue; closed issues are removed from this list when their PR lands.

| Area | Gap | Issue |
|---|---|---|
| Client / daemon | remaining native client startup flag and daemon lifecycle edge cases | [#135](https://github.com/scottpledger/zel/issues/135) |
| Windows | full native Windows parity | [#3](https://github.com/scottpledger/zel/issues/3) |
| Commands | `mobile-install`, `print_action`, `dump`, `license`, `canonicalize-flags`, `config`, `version`, negative `fetch` patterns | [#134](https://github.com/scottpledger/zel/issues/134) |
| Commands | shell completion, `help`/`info` metadata (`info-keys`, `defaults-package`, `--info_output_type`, `worker_metrics`) | [#133](https://github.com/scottpledger/zel/issues/133) |
| Options | unhonored flags and `docs/bazel-code-differences/` re-audit | [#66](https://github.com/scottpledger/zel/issues/66) |
| Starlark build API | non-callable providers, builtin type names, `ctx` freezing, `exec_groups["default"]`, flag guards | [#129](https://github.com/scottpledger/zel/issues/129) |
| Rules | C++/Java/Python rule-helper parity (`cc_native`, `java_native`, `py_native`) | [#132](https://github.com/scottpledger/zel/issues/132) |
| Rules | C++ and SWIG include scanning | [#160](https://github.com/scottpledger/zel/issues/160) |
| Rules | Java header compilation (Turbine) and persistent JavaBuilder | [#72](https://github.com/scottpledger/zel/issues/72) |
| Analysis | exec transition, output directory naming, `--allowed_cpu_values` | [#119](https://github.com/scottpledger/zel/issues/119) |
| Analysis | allowlist checkers, transitive visibility, `check_private_api` | [#120](https://github.com/scottpledger/zel/issues/120) |
| Analysis | dormant dependencies and materializer rules (`materializer_rule`, `MaterializedDepsInfo`, `attr.dormant_label*` work for the basic flow, and `attr.label(materializer=...)` is evaluated after the `for_dependency_resolution` attributes (`ctx.attr` there sees only those and non-label attributes, and only `target[Provider]` indexing is supported on analyzed targets; split transitions, aliases and aspects through materializers are not handled), the `rule(dependency_resolution_rule=...)` definition checks stop short of the action restrictions, the materializer-rule allowlists and materializers through `alias()`, split transitions and aspects, and query traversal are missing); `--scl_config` / `--enforce_project_configs` are applied for build, test, run and coverage, but `--config` inside project flags always errors (no global rc definitions), user-flag tracking ignores `--config` provenance, targets are matched by package for wildcard patterns, and cquery/aquery/etc. do not apply project flags | [#118](https://github.com/scottpledger/zel/issues/118) |
| Analysis / execution | true Skymeld (overlapped analysis and execution) | [#71](https://github.com/scottpledger/zel/issues/71) |
| Analysis / execution | Skymeld overlap now covers remote cache, remote executor and disk cache builds (top-level downloads happen after the streamed run, lost outputs fall back to the batch scheduler). Still sequential: `--run_under`, workspace status commands, subcommands, action listeners, and remote analysis cache; a conflict (one involving a prefix path or an already streamed action, or any without `--keep_going`) and an analysis failure still drop the streamed run and redo it sequentially under `--keep_going`; without it the running actions finish, queued ones do not start, and the build fails | [#655](https://github.com/scottpledger/zel/issues/655) |
| Loading / diagnostics | `--toolchain_resolution_debug` | [#123](https://github.com/scottpledger/zel/issues/123) |
| Loading / diagnostics | toolchain/Bzlmod cycle reporters, prelude/autoload load-cycle paths, dependency deprecation warnings across configured edges, `is not a package` label errors | [#567](https://github.com/scottpledger/zel/issues/567) |
| Query | remaining query/cquery/aquery fidelity gaps | [#105](https://github.com/scottpledger/zel/issues/105) |
| Query | closure walks (`deps`, `rdeps`, `allpaths`) evaluate on one thread; each level's packages are prefetched as one parallel batch (Bazel's graphless environment preloads the whole transitive closure before walking), but the root's own dependencies still load one at a time, and the `--loading_phase_threads` flag is not yet applied to the batch ([#847](https://github.com/scottpledger/zel/issues/847), [#848](https://github.com/scottpledger/zel/issues/848)) | [#907](https://github.com/scottpledger/zel/issues/907) |
| bzlmod / archives | remaining host CLI subprocess fallbacks | [#60](https://github.com/scottpledger/zel/issues/60) |
| Execution / test | test strategy, sharding, `--run_under` quoting, `analysis_test` | [#102](https://github.com/scottpledger/zel/issues/102) |
| Execution | dynamic local cache bypass, local exec flags, action progress phases, BES command coverage | [#142](https://github.com/scottpledger/zel/issues/142) |
| Sandbox | cgroups, async tree deletion, sandbox base and network | [#140](https://github.com/scottpledger/zel/issues/140) |
| Sandbox | `process-wrapper` and `linux-sandbox` CLI parsing, mount order | [#138](https://github.com/scottpledger/zel/issues/138) |
| Sandbox | `--reuse_sandbox_directories`, hermetic Linux sandbox | [#65](https://github.com/scottpledger/zel/issues/65) |
| Sandbox | Docker sandbox strategy | [#116](https://github.com/scottpledger/zel/issues/116) |
| Workers | allowlist, in-memory tracking, lifecycle eviction, hardened sandboxing | [#139](https://github.com/scottpledger/zel/issues/139) |
| Parallelism | `--legacy_globbing_threads` and `--experimental_parallel_aquery_output` are parsed but not read (globs and query output are single-threaded); the evaluator thread pool default still ignores `--loading_phase_threads` (package loads honor it; each package load spawns that many workers per evaluation). `--loading_phase_threads` (also the number of threads that analyze independent dependencies at once), `--experimental_fsvc_threads` (stat mode only) and `--http_max_parallel_downloads` are honored | [#847](https://github.com/scottpledger/zel/issues/847), [#848](https://github.com/scottpledger/zel/issues/848), [#850](https://github.com/scottpledger/zel/issues/850) |
| Remote | REAPI client, cache, transport gaps | [#141](https://github.com/scottpledger/zel/issues/141) |
| Remote | persisted lease expiry is refreshed on the next action check rather than at each extension; remote repo contents cache downloads eagerly and has no recorded-inputs entry chain | [#64](https://github.com/scottpledger/zel/issues/64) |
| Events / BEP | BuildToolLogs, OptionsParsed, TestSummary, NamedSetOfFiles and related event fidelity | [#99](https://github.com/scottpledger/zel/issues/99) |
| Events / UI | terminal UI progress/title/flags, BEP file transport edge cases | [#152](https://github.com/scottpledger/zel/issues/152) |
| Profiler / metrics | JSON trace profiler schema and collectors | [#151](https://github.com/scottpledger/zel/issues/151) |
| Profiler / metrics | `BuildMetrics`, critical path, `--progress_report_interval` | [#125](https://github.com/scottpledger/zel/issues/125) |
| Execution log | compact and expanded exec-log fidelity | [#124](https://github.com/scottpledger/zel/issues/124) |
| Test infrastructure | upstream shell integration tests and examples as a harness | [#75](https://github.com/scottpledger/zel/issues/75) |

Performance and robustness issues that are not parity gaps: [#54](https://github.com/scottpledger/zel/issues/54) (daemon memory growth),
[#57](https://github.com/scottpledger/zel/issues/57) (cold-build time), [#366](https://github.com/scottpledger/zel/issues/366) (warm no-op time).

## Related documents

* [README.md](README.md): crate table, build and test instructions, `info` deviations.
* [AGENTS.md](AGENTS.md) and [CONTRIBUTING.md](CONTRIBUTING.md): workflow for agents and contributors.
* [AGENT_NOTES.md](AGENT_NOTES.md): chronological log of per-round fixes. Historical; do not use it to pick parity work.
* [docs/bazel-code-differences/](docs/bazel-code-differences/README.md): per-file source review, a dated snapshot; re-audit tracked in #66.
* [docs/bazel-vs-zel-compat/](docs/bazel-vs-zel-compat/README.md): real-world ruleset compatibility results.
