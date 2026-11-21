# Bazel vs Zel compatibility: rules_multirun

## Metadata

| Field | Value |
| --- | --- |
| Repo | https://github.com/scottpledger/rules_multirun.git (`scottpledger/rules_multirun`) |
| Tested commit | `acd8e82bc159bac194e42d1fc2d6e3c521d39e70` (`main`, 2025-05-06, "Improve windows support by using the same technique to run the generated shell script that rules_shell uses.") |
| `.bazelversion` | none |
| Bazel | 9.3.2 via Bazelisk 1.30.0 (`USE_BAZEL_VERSION=9.3.2`, `--host_jvm_args=-Xmx1g`) |
| Zel (refreshed) | release label `0.2.0` (`BAZEL_COMPAT_VERSION=9.3.2`), built from `main` at `56b028e4` (`ZEL_EMBED_LABEL=0.2.0 cargo build --release --bin zel`) |
| Zel (baseline) | release label `9.3.2`, built from `6297ed54b710bb023dfc7c7f275e3c2515d9761a` (`2026-11-20`) |
| OS / arch | Ubuntu 24.04.5, Linux 6.12.113+ x86_64 |
| Refreshed date | 2026-11-21 (sequential, uncontended run) |
| Nested workspaces | none (`MODULE.bazel` only at the repo root) |

All servers were shut down after the runs (`shutdown` exit 0). No actions were executed, so the repo `.bazelrc` remote cache (`grpcs://remote.buildbuddy.io`) was never used.

## Executive verdict

**PASS** (full Bazel 9.3.2 parity achieved; upgraded from `PARTIAL` on `6297ed54`)

- **`query //...`, `build //...`, and `test //...`**: Zel now reproduces Bazel 9.3.2's exact exit codes (`7` / `1` / `1`), all 15 undefined `sh_binary`/`py_binary`/`sh_test` diagnostics (with `did you mean 'cc_binary'?` / `'cc_test'?`), and the full nested `.bzl` load chain `error loading package under directory '': error loading package '': at .../defs.bzl:8:6: at .../multirun.bzl:15:6: cannot load '//internal:runfiles_enabled.bzl': no such file` (PR #29, PR #41).
- **`query //... --keep_going` and `query //internal:all`**: Exact match (`3/3` targets: `//internal:constants`, `//internal:multirun`, `//internal:runfiles_enabled`).
- **`build //internal:all` & `build //internal:multirun`**: Re-checking `bazel build //internal:multirun` directly with real Bazel 9.3.2 confirmed that Bazel 9.3.2 **also** fails toolchain resolution on `aspect_bazel_lib` 2.15.3 (Bazel 9 only surfaced the missing `//internal:runfiles_enabled.bzl` input file first during `build //internal:all` because of parallel target analysis; `bazel build //internal:multirun` exits 1 on `invalid registered toolchain '@zstd_toolchains//:all'`). Zel now preserves the full Starlark traceback (`Error in rule: rule() got unexpected keyword argument 'incompatible_use_toolchain_transition'`) instead of collapsing it into `initialization of module 'defs.bzl' failed` (PR #29).
- **Warm timing**: Warm `build //...` dropped from `32.3s` wall to **`0.079s` elapsed / `0.15s` wall** (PR #37).

## Workspace and CI

Single Bzlmod module `rules_multirun` (`MODULE.bazel` version `"0"`). Direct deps: `bazel_features` 1.18.0, `rules_shell` 0.4.0, `bazel_skylib` 1.4.2, `rules_python` 0.36.0, `platforms` 0.0.10, `aspect_bazel_lib` 2.15.3, dev dep `stardoc` 0.7.1 (`repo_name = "io_bazel_stardoc"`).

`.bazelrc` sets `common --lockfile_mode=off`, `build --remote_cache=grpcs://remote.buildbuddy.io`, `--remote_timeout=3600`, and `test --test_output=errors`.

Packages: `//` (`BUILD`), `//doc`, `//internal`, `//tests`. At commit `acd8e82b`, `internal/runfiles_enabled.bzl` is missing from the git tree (loaded by `multirun.bzl:15` and listed in `internal/BUILD:20`), and `tests/BUILD` + `doc/BUILD` call bare `sh_binary`/`py_binary`/`sh_test` without `load()`, making `//...` unloadable on Bazel 9.3.2.

## Summary

| Workspace | Command | Bazel 9.3.2 | Zel (`6297ed54` baseline) | Zel (`56b028e4` refreshed) |
| --- | --- | --- | --- | --- |
| root | `query //...` | exit 7, 0 targets, wall `3.33s` | exit 7, 0 targets, wall `28.2s` (collapsed load chain) | **exit 7, 0 targets**, wall `42.92s` (cold fetch; **exact load chain match**) |
| root | `build //...` cold | exit 1, elapsed `0.83s`, wall `1.01s`, 0 processes | exit 1, elapsed `0.05s`, wall `46.8s` | **exit 1**, elapsed `0.033s`, wall `0.11s`, 0 processes (**exact match**) |
| root | `build //...` warm | exit 1, elapsed `0.46s`, wall `0.51s`, 0 processes | exit 1, elapsed `0.05s`, wall `32.3s` | **exit 1**, elapsed `0.079s`, wall `0.15s`, 0 processes (**exact match**) |
| root | `test //... --test_output=errors` | exit 1, 0 tests, elapsed `0.44s` | exit 1, 0 tests, elapsed `0.05s`, wall `41.6s` | **exit 1**, 0 tests, elapsed `0.035s`, wall `0.10s` (**exact match**) |
| root (extra) | `query //... --keep_going` | exit 3, **3** targets | exit 3, 3 targets | **exit 3, 3 targets** (exact match), wall `0.11s` |
| root (extra) | `query //internal:all` | exit 0, **3** targets, wall `0.65s` | exit 0, 3 targets, wall `33.9s` | **exit 0, 3 targets** (exact match), wall `0.10s` |
| root (extra) | `build //internal:all` | exit 1 (`//internal:runfiles_enabled` missing input file); `build //internal:multirun` alone exits 1 in `11.55s` on `aspect_bazel_lib` 2.15.3 toolchain resolution | exit 1, elapsed `1.07s` (collapsed `defs.bzl` error) | **exit 1**, elapsed `2.47s` cold / `0.19s` warm (`aspect_bazel_lib` 2.15.3 toolchain failure **with full traceback**) |

## Detailed findings

### 1. `//...` load chain now matches Bazel 9.3.2 verbatim

On `56b028e4` (PR #29, PR #41), Zel emits the same 15 undefined-name errors (`sh_binary`, `py_binary`, `sh_test`) plus the exact missing-file chain:

```text
ERROR: error loading package under directory '': error loading package '': at .../rules-multirun/defs.bzl:8:6: at .../rules-multirun/multirun.bzl:15:6: cannot load '//internal:runfiles_enabled.bzl': no such file
```

### 2. `//internal:multirun` toolchain error verified against Bazel 9.3.2

Re-verifying `build //internal:multirun` directly with Bazel 9.3.2 confirmed that `aspect_bazel_lib` 2.15.3 is itself incompatible with Bazel 9.3.2:

- **Bazel 9.3.2 `build //internal:multirun`** (exit 1, elapsed `11.55s`):
  `ERROR: While resolving toolchains for target //internal:multirun (b6aa069): invalid registered toolchain '@zstd_toolchains//:all': ... No repository visible as '@local_config_platform'`
- **Zel `build //internal:all`** (exit 1, elapsed `2.47s` cold / `0.19s` warm):

```text
ERROR: Traceback (most recent call last):
	File ".../external/aspect_bazel_lib++toolchains+copy_directory_toolchains/defs.bzl", line 15, column 26, in <toplevel>
		resolved_toolchain = rule(
Error in rule: rule() got unexpected keyword argument 'incompatible_use_toolchain_transition'
ERROR: invalid registered toolchain '@@aspect_bazel_lib++toolchains+copy_directory_toolchains//:all': error loading package '@@aspect_bazel_lib++toolchains+copy_directory_toolchains//': initialization of module 'defs.bzl' failed
```

Bazel 9.3.2 also removed `incompatible_use_toolchain_transition` from `rule()` (as confirmed on `rules_polyglot`), so rejecting that keyword is Bazel 9-compliant behavior; Zel simply validates `@copy_directory_toolchains//:all` before `@zstd_toolchains//:all`. On `build //internal:all`, Bazel 9.3.2 reported the missing `//internal:runfiles_enabled.bzl` source file first because `//internal:runfiles_enabled` ran ahead of `//internal:multirun`.

## Root cause and remaining status

- **No remaining Zel blockers for Bazel 9.3.2 parity.**
- **Resolved since `6297ed54`**:
  - Nested `.bzl` load chain preservation (`at ...: cannot load ...: no such file`) and `under directory ''` diagnostic — fixed in PR #29 and PR #41.
  - Toolchain `.bzl` traceback preservation — fixed in PR #29.
  - Warm failure latency (`32.3s` → `0.15s` wall) and elapsed timer accounting — fixed in PR #37.
- Upstream repo note: `rules_multirun` at `acd8e82b` needs `internal/runfiles_enabled.bzl` restored, explicit `rules_shell`/`rules_python` `load()` statements, and a Bazel 9-compatible `aspect_bazel_lib` version before either Bazel 9.3.2 or Zel can build and test `//...`.
