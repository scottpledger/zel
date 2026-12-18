# Upstream parity harness

Runs curated Bazel 9.3.2 samples against the `zel` binary (tracking issue #75).

- `parity/examples/<name>/` — a self-contained Bzlmod workspace modelled on the
  upstream `examples/<name>` tree, plus `cases.tsv` listing
  `expect<TAB>command<TAB>target<TAB>stdout-substring`.
- `parity/run.sh [--zel=PATH] [--filter=REGEX] [--list]` — copies each workspace
  to a temp dir, runs every case with an isolated output base, and reports.

Example workspaces: `shell`, `cpp`, `py` (rules_python), `java` (rules_java; JUnit-free tests). Later increments add upstream shell integration tests (`src/test/shell/bazel`).

Known gap: runs use `--spawn_strategy=standalone` by default because the
linux-sandbox cannot yet resolve execroot-absolute symlink targets for
`sh_test`/`cc_test`; set `PARITY_SPAWN_STRATEGY=` to use the default.

## Upstream shell tests (`parity/shell/`)

`parity/shell/run.sh` runs individual test functions from Bazel's own
`src/test/shell/...` integration tests against zel. Upstream files are fetched
at the commit in `UPSTREAM_COMMIT`, verified against `upstream.lock`
(sha256) and cached in `~/.cache/zel-parity`. A shim runfiles tree
(`io_bazel/`, `_main`, `bazel_tools` runfiles.bash) makes `bazel` resolve to
zel. `cases.tsv` lists `expect<TAB>file<TAB>function` (`pass`, `fail`, `xfail`);
to add a test, add its file (and any new dependency) to `upstream.lock` with
its sha256 and a case row.
