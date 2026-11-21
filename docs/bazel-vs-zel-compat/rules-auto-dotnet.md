# Bazel vs Zel compatibility: `rules_auto_dotnet`

## Metadata

| Field | Value |
| --- | --- |
| Repo | https://github.com/scottpledger/rules_auto_dotnet.git |
| Tested commit | `3d8b235147c538dc6524f9769e3ed9b6e25a6933` (`main`, 2026-03-17, "Merge pull request #8 from scottpledger/fix/bcr-failure") |
| `.bazelversion` | `8.5.0` (first line; comments follow). `MODULE.bazel` sets `bazel_compatibility = [">=8.0.0"]`. |
| Bazel | 9.3.2 via Bazelisk 1.30.0 (`USE_BAZEL_VERSION=9.3.2`, `--host_jvm_args=-Xmx1g`) |
| Zel (refreshed) | release label `0.2.0` (`BAZEL_COMPAT_VERSION=9.3.2`), built from `main` at `56b028e4` (`ZEL_EMBED_LABEL=0.2.0 cargo build --release --bin zel`). Invoked with `USE_BAZEL_VERSION=9.3.2` so the binary runs in-process. |
| Zel (baseline) | release label `9.3.2`, built from `6297ed54b710bb023dfc7c7f275e3c2515d9761a` (`2026-11-20`) |
| OS / arch | Ubuntu 24.04.5 LTS, Linux 6.12.113+ x86_64 |
| Refreshed date | 2026-11-21 (sequential, uncontended run) |
| Servers | `shutdown` was run on every output base when finished. |

## Executive verdict

**PASS** (full Bazel 9.3.2 parity across all three workspaces; upgraded from `PARTIAL` on `6297ed54`)

Every workspace and CI check now matches Bazel 9.3.2:

- **Root module**: strict lockfile check matches (exit 48); with `--lockfile_mode=off`, `query //...` matches (`79/79`), cold `build //...` succeeds (`73` targets, **`236/236` actions** — exact action-count match with Bazel 9.3.2), warm `build //...` succeeds (`3.65s`), and **`test //...` passes `52/52` tests** (including `//tools:preset.update_test`, `//tools:buildifier.test`, and `//tools:sync_paket_references_test`).
- **`e2e/smoke`**: `query //...` (`13/13`), cold `build //...` (`5` targets, `42/42` actions), warm `build //...` (`0.36s` once lockfile settled), and **`test //...` (`3/3` pass)** all succeed.
- **`e2e/strict_failure`**: `query`/`build`/`test //...` match, and **`build @dotnet_projects//:diagnostics.json` now fetches `dotnet_projects_repo` and emits all three expected strict-mode diagnostic strings verbatim**.

## What was compared

Workspaces (`.bazelignore` excludes `e2e/`):

- Root module `rules_auto_dotnet` (`MODULE.bazel`, `.bazelrc` imports `tools/preset.bazelrc`, `common --enable_bzlmod`, `common --lockfile_mode=error`, `common --config=ruleset`).
- `e2e/smoke` — BCR presubmit module (`bcr_test_module.module_path`), own `MODULE.bazel` + empty `.bazelrc`, `local_path_override` of `rules_auto_dotnet`.
- `e2e/strict_failure` — no `BUILD` file. CI runs `e2e/strict_failure/verify_strict_failure.sh`, which runs `bazel build @dotnet_projects//:diagnostics.json` and checks for exit != 0 plus three strict diagnostic strings.

## Summary

| Workspace | Command | Bazel 9.3.2 | Zel (`6297ed54` baseline) | Zel (`56b028e4` refreshed) | Match |
| --- | --- | --- | --- | --- | --- |
| Root, repo rc (`--lockfile_mode=error`) | `query //...` | exit 48, 0 targets, `1.60s` | exit 48, `0.13s` | exit 48, `0.13s` (same error) | **Yes** |
| Root, `--lockfile_mode=off` | `query //...` | exit 0, **79** targets, `5.40s` | exit 0, 79 targets, `29.04s` | exit 0, **79** targets, `28.86s` | **Yes** |
| Root, `--lockfile_mode=off` | `build //...` cold | exit 0, `21.46s`, **73** targets, **236 actions** | exit 1, `79.4s` (`ctx.build_file_path`) | **exit 0**, elapsed `103.69s` / wall `104.11s`, **73** targets, **236 actions** | **Yes** |
| Root, `--lockfile_mode=off` | `build //...` warm | exit 0, `2.12s`, 1 action | exit 1, `59.1s` | **exit 0**, elapsed `3.65s` / wall `3.92s`, 1 action | **Yes** |
| Root, `--lockfile_mode=off --test_output=errors` | `test //...` | exit 0, `0.95s`, **52/52 passed** | exit 1, 0 tests | **exit 0**, elapsed `18.78s` / wall `19.11s`, **52/52 passed** | **Yes** |
| `e2e/smoke` | `query //...` | exit 0, **13** targets, `4.92s` | exit 0, 13 targets, `0.59s` | exit 0, **13** targets, `32.75s` (cold fetch) | **Yes** |
| `e2e/smoke` | `build //...` cold | exit 0, `5.71s`, **5** targets, **42 actions** (`linux-sandbox`) | exit 0, `35.25s` (elapsed `1.79s`), 42 actions | **exit 0**, elapsed `92.84s` / wall `93.10s`, **5** targets, **42 actions** (`processwrapper-sandbox`) | **Yes** |
| `e2e/smoke` | `build //...` warm | exit 0, `1.19s`, 1 action | exit 0, `23.05s` (elapsed `1.15s`), 1 action | **exit 0**, elapsed `0.36s` / wall `0.42s`, 1 action (first post-cold warm `32.14s`; see note) | **Yes** |
| `e2e/smoke --test_output=errors` | `test //...` | exit 0, `6.59s`, **3/3 passed** | exit 0, `25.10s` (elapsed `3.60s`), 3/3 passed | **exit 0**, elapsed `2.20s` / wall `2.37s`, **3/3 passed** | **Yes** |
| `e2e/strict_failure` | `query` / `build` / `test //...` | exit 7 / 1 / 1 (`no targets found beneath ''`) | exit 7 / 1 / 1 | exit 7 (`25.91s`) / 1 (`0.08s`) / 1 (`0.10s`), exact match | **Yes** |
| `e2e/strict_failure` | `build @dotnet_projects//:diagnostics.json` | exit 1, `1.20s`, fails in `dotnet_projects_repo` with all 3 diagnostics | exit 1, `0.82s`, `No repository visible` (missing diagnostics) | **exit 1**, elapsed `0.38s` / wall `0.43s`, **fails in `dotnet_projects_repo` with all 3 diagnostics** | **Yes** |

## Detailed findings

### 1. Root build & test (52/52 passed; exact 236-action match)

With PR #32 fixing the `incompatible_stop_exporting_build_file_path` default to `false` and PR #43 implementing native `starlark_doc_extract`, root `build //... --lockfile_mode=off` completes with exit 0, **73 targets**, and **236 actions** — eliminating both the `//tools:preset.update_test` analysis abort and the previous 2-action drift (`234` vs `236`).

`test //... --lockfile_mode=off --test_output=errors` executes and passes all **52/52 tests** (`Executed 52 out of 52 tests: 52 tests pass.`), including `//tools:preset.update_test` (`1.0s`), `//tools:buildifier.test` (`0.8s`), `//tools:sync_paket_references_test` (`1.9s`), and all 49 `//auto_dotnet/tests:*` unit tests.

### 2. `e2e/strict_failure` CLI extension repo fetch (resolved)

With PR #35 fixing command-line fetching of `use_repo` extension repositories in workspaces without root packages, `zel build @dotnet_projects//:diagnostics.json` now enters `dotnet_projects_repo` (`auto_dotnet/private/dotnet_projects_repo.bzl:904`) and prints all three required diagnostics verbatim:

```text
ERROR: .../auto_dotnet/private/dotnet_projects_repo.bzl:904:13: An error occurred during the fetch of repository 'rules_auto_dotnet++auto_dotnet+dotnet_projects':
...
Error in fail: Diagnostics strict mode failures:

Paket diagnostic: Project imports Paket restore targets but no paket.references was found.

Paket strict mode diagnostic: Workspace uses Paket projects but paket.dependencies is set-to-strict-without-bang and must include `references: strict!`.

InternalsVisibleTo diagnostic: Project is referenced by src/tests/CoreTests.csproj but does not explicitly declare InternalsVisibleTo for assembly CoreTests.
```

### 3. `e2e/smoke` warm-build cache invalidation note

On `e2e/smoke`, the cold build (under default `--lockfile_mode=update`) rewrote `e2e/smoke/MODULE.bazel.lock` from version 26 to 28. The immediately following warm `build //...` re-evaluated `dotnet_projects_repo` once (re-emitting the 3 `DEBUG: WARNING:` lines, taking `32.14s` elapsed / `32.27s` wall). Once `MODULE.bazel.lock` stabilized, subsequent warm builds completed in **`0.36s` elapsed / `0.42s` wall** (faster than Bazel 9.3.2's `1.19s`), and `test //...` passed `3/3` in `2.20s` elapsed / `2.37s` wall.

### 4. Version gate & `BAZEL_COMPAT_VERSION`

With PR #38/#39, `USE_BAZEL_VERSION=9.3.2` runs the `0.2.0` Zel binary in-process (`BAZEL_COMPAT_VERSION=9.3.2`). When an unavailable Bazel version is requested (e.g., `USE_BAZEL_VERSION=8.9.9` with no local cache), Zel now reports:

```text
ERROR: The project requires Bazel version '8.9.9' (specified in $USE_BAZEL_VERSION), but the running Zel binary is version '0.2.0' (Bazel 9.3.2 compatibility) and version '8.9.9' could not be found locally or downloaded from ...
```

## Root-cause assessment / remaining notes

- **No remaining functional blockers.** Every CI target, test, and strict-diagnostics check matches Bazel 9.3.2.
- **Resolved since `6297ed54`**:
  - `incompatible_stop_exporting_build_file_path` default (`false`) — fixed in PR #32.
  - CLI `use_repo` module-extension repository fetch — fixed in PR #35.
  - `234` vs `236` action-count drift (`starlark_doc_extract`) — fixed in PR #43.
  - Server elapsed timer accounting and warm caching — fixed in PR #37.
  - Release label `0.2.0` vs `BAZEL_COMPAT_VERSION=9.3.2` and Bazelisk diagnostic message — fixed in PR #38/#39.
- **Minor non-blocking observations**:
  - One-time warm-build extension re-evaluation immediately after a cold build updates `MODULE.bazel.lock` (`crates/zel-bzlmod/src/resolver.rs:562-578`).
  - Sandbox strategy remains `processwrapper-sandbox` where Bazel 9 uses `linux-sandbox` (did not affect any test result).
