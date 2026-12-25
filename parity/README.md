# Upstream parity harness

Runs curated Bazel 9.3.2 samples against the `zel` binary (tracking issue #75).

- `parity/examples/<name>/` — a self-contained Bzlmod workspace modelled on the
  upstream `examples/<name>` tree, plus `cases.tsv` listing
  `expect<TAB>command<TAB>target<TAB>stdout-substring`.
- `parity/run.sh [--zel=PATH] [--filter=REGEX] [--list]` — copies each workspace
  to a temp dir, runs every case with an isolated output base, and reports.

Example workspaces: `shell`, `cpp`, `py` (rules_python), `java` (rules_java; JUnit-free tests), `starlark` (custom rule, toolchain and aspect; no external deps). Upstream shell integration tests live in `parity/shell/`.

Set `PARITY_SPAWN_STRATEGY=standalone` (or another strategy) to override the default spawn strategy.

## Upstream shell tests (`parity/shell/`)

`parity/shell/run.sh` runs individual test functions from Bazel's own
`src/test/shell/...` integration tests against zel. Upstream files are fetched
at the commit in `UPSTREAM_COMMIT`, verified against `upstream.lock`
(sha256) and cached in `~/.cache/zel-parity`. A shim runfiles tree
(`io_bazel/`, `_main`, `bazel_tools` runfiles.bash) makes `bazel` resolve to
zel. `cases.tsv` lists `expect<TAB>file<TAB>function` (`pass`, `fail`, `xfail`);
to add a test, add its file (and any new dependency) to `upstream.lock` with
its sha256 and a case row.

`--shard=I/N` runs shard I (1-based) of N: whole upstream test files are assigned to shards (greedy by case count, deterministic), so each file's cases keep their original order within one job and N parallel jobs cover the table exactly once. CI runs 8 shards (job `parity-shell-shard`) and an aggregator job keeps the `Upstream shell parity` check name.

The shell harness keeps its scratch directories under `~/.cache/zel-parity/work`
(override with `PARITY_WORK_ROOT`), not `/tmp`: the upstream test bazelrc passes
`--sandbox_tmpfs_path=/tmp`, and a sandbox below a tmpfs path cannot work (Bazel
rejects it too).

The harness preloads the Bash runfiles library via `BASH_ENV` (as Bazel's test runner does), so tests like `client_test.sh` that do not source it themselves work. Currently covered files: `info_test.sh`, `loading_phase_test.sh`, `startup_options_test.sh`, `client_test.sh`, `output_filter_test.sh`, `rc_options_test.sh`, `test_test.sh`, `run_test.sh`, `execution_phase_tests.sh`, `runfiles_test.sh`, `aquery_test.sh`, `configured_query_test.sh`, `target_compatible_with_test.sh`, `toolchain_test.sh`, `action_env_test.sh`, `stamping_test.sh`, `sandboxing_test.sh`, `build_event_stream_test.sh`, `discard_analysis_cache_test.sh`, `bazel_command_log_test.sh`, `exec_group_test.sh`, `cpp_test.sh`, `action_aspect_test.sh`, `aspect_test.sh`, `dump_test.sh`, `starlark_flag_test.sh`, `bazel_aquery_test.sh`, `bazel_query_test.sh`, `bazel_worker_test.sh`, `python_test.sh`, `bazel_test_test.sh`, `bazel_symlink_test.sh`, `local_repository_test.sh`, `cc_integration_test.sh` (the last four live under `src/test/shell/bazel/`; `bazel_java_test.sh` is not covered yet because it needs a javabase argument the runner does not pass). Each test runs under a per-test timeout (`PARITY_TEST_TIMEOUT`, default 900 seconds). Upstream files are downloaded once per commit into `~/.cache/zel-parity/upstream` (CI caches that directory); every run re-checks each file against `upstream.lock` and re-downloads any that differs, retrying for several minutes (`PARITY_FETCH_ATTEMPTS`) and falling back to a second GitHub host during outages. Known-diverging tests are `xfail`. Each `xfail` row that is not just a known gap should have a `# #NNN: cause` comment line directly above it pointing at the issue. Several upstream tests drive the `ed` line editor, so install it (`apt-get install ed`) before running the table locally; without it those rows fail on a developer machine even though they pass on CI runners.
