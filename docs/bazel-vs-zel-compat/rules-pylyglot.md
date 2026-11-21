# Bazel vs Zel: `rules_pylyglot`

## Metadata

| Field | Value |
| --- | --- |
| Repo | https://github.com/scottpledger/rules_pylyglot.git |
| Tested commit | `fac6e0923c71916661c44785c286fb7798453470` (`main`) |
| `.bazelversion` | `9.2.0` (first line). Tested with Bazel **9.3.2**. |
| Bazel | 9.3.2 via Bazelisk v1.30.0 (`USE_BAZEL_VERSION=9.3.2`, `--host_jvm_args=-Xmx1g`) |
| Zel (refreshed) | release label `0.2.0` (`BAZEL_COMPAT_VERSION=9.3.2`), built from `main` at `56b028e4` (`ZEL_EMBED_LABEL=0.2.0 cargo build --release --bin zel`). Invoked with `USE_BAZEL_VERSION=9.3.2` so the binary runs in-process. |
| Zel (baseline) | release label `9.3.2`, built from `6297ed54b710bb023dfc7c7f275e3c2515d9761a` (`2026-11-20`) |
| OS / arch | Ubuntu 24.04.5 LTS, `x86_64`, Linux 6.12.113+ |
| Refreshed date | 2026-11-21 (sequential, uncontended run) |
| Workspaces | Root module `rules_pylyglot`. Nested Bzlmod workspace `e2e/smoke` (`local_path_override` of `rules_pylyglot` to `../..`). Root `.bazelignore` excludes `e2e/`. |

All servers were shut down after the runs.

### How the repo is meant to be built

CI (`.github/workflows/ci.yaml`) runs `bazel test //...` on folders `.` and `e2e/smoke` across Bazel `8.x` and `9.x`. Root `.bazelrc` imports `tools/preset.bazelrc` and sets `common --lockfile_mode=error` plus `--config=ruleset`. `e2e/smoke/.bazelrc` is empty.

## Executive verdict

**PARTIAL** (major progress from baseline: **`e2e/smoke` is 100% PASS** and **all `5/5` root tests PASS**!)

- **All four baseline blockers are resolved on `56b028e4`**:
  - `rules_python` venv relative `python3` symlink preservation in runfiles (PR #33): every `pylyglot_*` bundle action (`multiplat`, `posix_first`, `windows_first`, `smoke_bundle`) now succeeds!
  - One-node `smoke_build_test.sh.runfiles_manifest` action-graph cycle (PR #33): resolved; `e2e/smoke` builds and passes `2/2` tests!
  - `ctx.build_file_path` default (PR #32): `//tools:preset.update_test` now analyzes and passes!
  - `rules_go` non-split transition `ctx.attr.dep[0]` (PR #34): `non_go_reset_target` now analyzes cleanly!
- **One newly uncovered Zel bug** blocks the 3 non-test Gazelle targets in the root workspace (`//:gazelle`, `//tools:gazelle-runner`, `//tools:gazelle_bin`): `type(provider_instance)` returns `"ProviderInstance"` instead of `"struct"` (`crates/zel-starlark/src/types/value.rs:177`), causing `rules_go+/go/private/providers.bzl:73:15` to fail with `type 'ProviderInstance' is not indexable with 'Provider'`.

## Summary

Root builds used `--keep_going`. Root functional runs used `--lockfile_mode=update` for the cold build (required for Bazel 9.3.2 against the 9.2.0 lockfile) and `--lockfile_mode=error` for the warm build and tests afterward.

| Workspace | Command | Bazel 9.3.2 | Zel (`6297ed54` baseline) | Zel (`56b028e4` refreshed) | Match |
| --- | --- | --- | --- | --- | --- |
| root | `query //...` (`--lockfile_mode=error`) | exit 48, `3s`, 0 targets | exit 48, `~0s` | exit 48, `0.22s`, 0 targets (same missing checksum) | **Yes** |
| root | `query //... --lockfile_mode=update` | exit 0, `5s`, **30** targets | exit 0, `2s`, 30 targets | exit 0, `3.37s`, **30** targets (identical) | **Yes** |
| root | `build //...` cold (`--lockfile_mode=update --keep_going`) | exit 0, elapsed `73.1s`, 145 actions, **26** targets | exit 1, elapsed `4.3s` / wall `337s`, 18/30 succeeded | exit 1, elapsed `167.05s` / wall `167.33s`, **23/26** succeeded, 81 processes (all bundlers pass; only 3 Gazelle targets fail) | No (`rules_go`) |
| root | `build //...` warm (`--lockfile_mode=error --keep_going`) | exit 0, elapsed `0.94s` | exit 1, elapsed `3.5s` / wall `160s` | exit 1, elapsed `135.07s` / wall `135.65s` (cache invalidated by `--lockfile_mode` flag switch; subsequent `test` ran in `10.63s`) | No (`rules_go`) |
| root | `test //... --test_output=errors --keep_going` | exit 0, `1s`, **5/5 passed** | exit 1, `139s`, 3 passed, 1 failed to build, 1 analysis abort | exit 1 (3 Gazelle non-test targets), elapsed `10.63s` / wall `10.93s`, **5/5 tests passed** | **Tests: Yes** |
| `e2e/smoke` | `query //...` | exit 0, `3s`, **5** targets | exit 0, `1s`, 5 targets | **exit 0**, `2.00s`, **5** targets (identical) | **Yes** |
| `e2e/smoke` | `build //...` cold | exit 0, elapsed `3.4s`, 4 targets, 35 actions | exit 1, elapsed `1.3s` / wall `34s` | **exit 0**, elapsed `37.32s` / wall `37.46s`, **4** targets, 37 actions | **Yes** |
| `e2e/smoke` | `build //...` warm | exit 0, elapsed `0.36s` | exit 1, elapsed `1.5s` / wall `30s` | **exit 0**, elapsed `0.48s` / wall `0.53s` once settled (first post-cold warm `26.00s`; see note) | **Yes** |
| `e2e/smoke` | `test //... --test_output=errors` | exit 0, `1s`, **2/2 passed** | exit 1, `29s`, 0/2 failed to build | **exit 0**, elapsed `3.92s` / wall `4.06s`, **2/2 passed** | **Yes** |

Root tests (all **5/5 passed** on Zel `56b028e4`):
- `//pylyglot/tests:bundle_test` PASSED (`1.8s`)
- `//pylyglot/tests:duplicate_modules_test` PASSED (`0.7s`)
- `//pylyglot/tests:namespace_package_test` PASSED (`0.5s`)
- `//pylyglot/tests:source_less_bundle_test` PASSED (`0.7s`)
- `//tools:preset.update_test` PASSED (`0.3s`)

`e2e/smoke` tests (both **2/2 passed** on Zel `56b028e4`):
- `//:smoke_build_test` PASSED (`0.1s`)
- `//:smoke_test` PASSED (`0.7s`)

## Detailed findings

### 1. All bundler actions, root tests, and `e2e/smoke` are green

With PR #33 preserving relative `rules_python` venv symlinks inside runfiles trees and fixing the `smoke_build_test.sh.runfiles_manifest` self-cycle, plus PR #32 fixing `ctx.build_file_path`, every `pylyglot_*` target and test executes cleanly:

- Root `test //...` runs and passes all `5/5` tests (`Executed 5 out of 5 tests: 5 tests pass. All tests passed but there were other errors during the build.`).
- `e2e/smoke` passes `query`, cold `build`, warm `build`, and `test //...` (`2/2` passed).

### 2. Newly uncovered Zel bug: `type(provider_instance)` breaks `rules_go` (`providers.bzl:73`)

With PR #34 fixing `ctx.attr.dep[0]` on `non_go_reset_target`, the three Gazelle targets (`//:gazelle`, `//tools:gazelle-runner`, `//tools:gazelle_bin`) now advance into `go_tool_library` and hit:

```text
ERROR: .../external/rules_go+/go/tools/bzltestutil/BUILD.bazel:3:16:
  in go_tool_library rule @@rules_go+//go/tools/bzltestutil:bzltestutil:
  .../external/rules_go+/go/private/providers.bzl:73:15:
  type 'ProviderInstance' is not indexable with 'Provider'
WARNING: errors encountered while analyzing target '//:gazelle', it will not be built.
WARNING: errors encountered while analyzing target '//tools:gazelle-runner', it will not be built.
WARNING: errors encountered while analyzing target '//tools:gazelle_bin', it will not be built.
```

`providers.bzl:70-73` checks `if type(dep) == "struct": return dep` before indexing `dep[GoInfo]`. Zel's `Value::type_name` (`crates/zel-starlark/src/types/value.rs:177`) returns `"ProviderInstance"` instead of Bazel's `"struct"`.

### 3. Warm-build cache note after lockfile updates

On `e2e/smoke`, the first warm `build //...` immediately after the cold build (which updated `e2e/smoke/MODULE.bazel.lock`) took `26.00s` elapsed / `26.15s` wall. Once `MODULE.bazel.lock` settled, a subsequent warm build completed in **`0.48s` elapsed / `0.53s` wall** (matching Bazel's `0.36s`). On the root workspace, switching from `--lockfile_mode=update` on cold build to `--lockfile_mode=error` on warm build similarly caused a one-time cache invalidation (`135.07s`), after which `test //...` ran in `10.63s`.

## Root cause and next fixes in Zel

1. **Return `"struct"` for `Value::ProviderInstance` in `Value::type_name` (`crates/zel-starlark/src/types/value.rs:177`).** Once `type(provider_instance) == "struct"`, `rules_go` / Gazelle targets (`//:gazelle`, `//tools:gazelle-runner`, `//tools:gazelle_bin`) will analyze cleanly, making `rules_pylyglot` a 100% full pass.
2. **Avoid one-time warm-build extension re-evaluation after a cold build writes `MODULE.bazel.lock` (`crates/zel-bzlmod/src/resolver.rs:562-578`).**

### Resolved since `6297ed54`

- `rules_python` venv relative `python3` symlinks in runfiles — fixed in PR #33.
- One-node `smoke_build_test.sh.runfiles_manifest` action cycle — fixed in PR #33.
- `incompatible_stop_exporting_build_file_path` default (`false`) — fixed in PR #32.
- Non-split Starlark transition `ctx.attr.<label>` list wrapping — fixed in PR #34.
- Elapsed timer accounting and warm caching — fixed in PR #37.
- Release label `0.2.0` vs `BAZEL_COMPAT_VERSION=9.3.2` — fixed in PR #38/#39.
