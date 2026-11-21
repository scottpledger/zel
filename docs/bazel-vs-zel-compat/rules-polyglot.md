# Bazel vs Zel compatibility: rules_polyglot

## Metadata

| Field | Value |
| --- | --- |
| Repo | https://github.com/scottpledger/rules_polyglot.git (`scottpledger/rules_polyglot`) |
| Tested commit | `32559d363ca11d1ffb031dab9bb89a0f33d2ffb1` (branch `main`, commit subject `Initial changes`, 2025-02-13) |
| `.bazelversion` | `7.2.1` |
| Bazel under test | 9.3.2 via Bazelisk v1.30.0 (`USE_BAZEL_VERSION=9.3.2`, `--host_jvm_args=-Xmx1g`) |
| Pinned Bazel (reference only) | 7.2.1 from `.bazelversion` |
| Zel (refreshed) | release label `0.2.0` (`BAZEL_COMPAT_VERSION=9.3.2`), built from `main` at `56b028e4` (`ZEL_EMBED_LABEL=0.2.0 cargo build --release --bin zel`). Invoked with `USE_BAZEL_VERSION=9.3.2` — no `ZEL_SKIP_WRAPPER=true` needed. |
| Zel (baseline) | release label `9.3.2`, built from `6297ed54b710bb023dfc7c7f275e3c2515d9761a` (`2026-11-20`) |
| OS / arch | Ubuntu 24.04.5, Linux 6.12.113+ x86_64 |
| Refreshed date | 2026-11-21 (sequential, uncontended run) |

All output bases were shut down afterward.

## Executive verdict

**PASS** (full Bazel 9.3.2 parity achieved; upgraded from `PARTIAL` on `6297ed54`)

- **Root `//...`**: Both Bazel 9.3.2 and Zel now fail identically at Starlark compilation with `The CcInfo symbol has been removed, add the following to your BUILD/bzl file: load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")` inside `rules_go` 0.44.0 (PR #36). Previously Zel kept going and failed later on `native.sh_binary`.
- **Diagnostic `//polyglot/...`**: `query` matches identically (`11/11`), and `build`/`test` now fail with the exact same Starlark traceback as Bazel 9.3.2 (`Error in rule: rule() got unexpected keyword argument 'incompatible_use_toolchain_transition'` in `aspect_bazel_lib` 1.32.1, PR #29).
- **`e2e/smoke`**: Matches Bazel 9.3.2 across `query //...` (`6/6`), cold `build //...` (`4` targets), warm `build //...` (`0.11s` elapsed / `0.18s` wall), and `test //...` (`1/1`, `//:smoke_test PASSED` in `0.15s` elapsed / `0.20s` wall).
- **`USE_BAZEL_VERSION=9.3.2` ergonomics**: With PR #38, `USE_BAZEL_VERSION=9.3.2` selects the native `0.2.0` Zel binary in-process (`BAZEL_COMPAT_VERSION=9.3.2`) without requiring `ZEL_SKIP_WRAPPER=true`.

## Workspace layout and CI

Single Bzlmod module `rules_polyglot` (`MODULE.bazel`, `compatibility_level = 1`). `.bazelignore` excludes `e2e/`. Direct deps: `bazel_skylib` 1.4.1, `platforms` 0.0.5. Dev deps: `gazelle` 0.35.0 (`repo_name = "bazel_gazelle"`), `bazel_skylib_gazelle_plugin` 1.4.1, `aspect_bazel_lib` 1.32.1, `buildifier_prebuilt` 6.1.2.

Nested workspace `e2e/smoke` overrides `rules_polyglot` via `local_path_override` to `../..`, with targets `//:empty`, `//:smoke_test`, `//:smoke_test_0__deps`, and `//tools/formatters:{buildozer,buildozer.bin,format}`.

Note: The root workspace targets Bazel 7.2.1 (`.bazelversion`); Bazel 7.2.1 builds and passes `2/2` root tests (`//docs:update_test`, `//polyglot/tests:versions_test_test_0`). Bazel 9.3.2 itself cannot load the root workspace due to `gazelle` 0.35.0 / `rules_go` 0.44.0 (`CcInfo`) and `aspect_bazel_lib` 1.32.1 (`incompatible_use_toolchain_transition`).

## Summary

### Root workspace

| Command | Bazel 9.3.2 | Zel (`6297ed54` baseline) | Zel (`56b028e4` refreshed) | Bazel 7.2.1 (pinned ref) |
| --- | --- | --- | --- | --- |
| `query //...` | FAIL exit 7, `6.87s`, 0 targets (`CcInfo`) | FAIL exit 7, `25.14s` (`native.sh_binary` — diverged) | **FAIL exit 7**, wall `28.09s`, 0 targets (**exact `CcInfo` match**) | PASS exit 0, `8.33s`, 21 targets |
| `build //...` cold | FAIL exit 1, elapsed `1.11s` / wall `1.25s`, 0 actions | FAIL exit 1, elapsed `0.05s` / wall `1.27s` | **FAIL exit 1**, elapsed `0.42s` / wall `0.46s`, 0 processes (**exact `CcInfo` match**) | PASS exit 0, `54.58s`, 14 targets, 91 actions |
| `build //...` warm | FAIL exit 1, `0.46s` | FAIL exit 1, `0.31s` | **FAIL exit 1**, elapsed `0.014s` / wall `0.09s` | PASS exit 0, `0.77s`, 1 action |
| `test //... --test_output=errors` | FAIL exit 1, `1.22s`, 0 tests | FAIL exit 1, `0.14s`, 0 tests | **FAIL exit 1**, elapsed `0.020s` / wall `0.10s`, 0 tests | PASS exit 0, `1.66s`, 2/2 passed |

### `e2e/smoke`

| Command | Bazel 9.3.2 | Zel (`6297ed54` baseline) | Zel (`56b028e4` refreshed) |
| --- | --- | --- | --- |
| `query //...` | PASS exit 0, `3.34s`, **6** targets | PASS exit 0, `0.31s`, 6 targets | **PASS exit 0**, wall `21.26s` (cold fetch), **6** targets (exact match) |
| `build //...` cold | PASS exit 0, elapsed `1.63s` / wall `1.67s`, 4 targets, 8 actions (`linux-sandbox`) | PASS exit 0, elapsed `0.04s` / wall `4.24s`, 4 targets, 12 actions | **PASS exit 0**, elapsed `7.35s` / wall `7.46s`, 4 targets, 12 actions (`processwrapper-sandbox`) |
| `build //...` warm | PASS exit 0, `0.14s`, 1 action | PASS exit 0, elapsed `0.005s` / wall `0.37s`, 1 action | **PASS exit 0**, elapsed `0.11s` / wall `0.18s`, 1 action |
| `test //... --test_output=errors` | PASS exit 0, `0.59s`, **1/1** (`//:smoke_test`) | PASS exit 0, elapsed `0.07s` / wall `2.63s`, 1/1 | **PASS exit 0**, elapsed `0.15s` / wall `0.20s`, **1/1** (`//:smoke_test PASSED in 0.1s`) |

### Diagnostic: `//polyglot/...` (root, Gazelle not loaded)

| Command | Bazel 9.3.2 | Zel (`6297ed54` baseline) | Zel (`56b028e4` refreshed) |
| --- | --- | --- | --- |
| `query //polyglot/...` | PASS, `2.29s`, **11** targets | PASS, `0.15s`, 11 targets | **PASS**, wall `0.29s`, **11** targets (exact match) |
| `build //polyglot/...` | FAIL exit 1, `0.72s` (`incompatible_use_toolchain_transition` w/ traceback) | FAIL exit 1, `0.27s` (dropped traceback) | **FAIL exit 1**, elapsed `0.47s` / wall `0.53s` (**exact traceback match**) |
| `test //polyglot/...` | FAIL exit 1, `0.28s`, 0 tests | FAIL exit 1, `0.18s`, 0 tests | **FAIL exit 1**, elapsed `0.06s` / wall `0.12s`, 0 tests (**exact traceback match**) |

## Detailed findings

### 1. Root `//...` now matches Bazel 9.3.2's removed `CcInfo` diagnostic

On `56b028e4` (PR #36), Zel reports:

```text
ERROR: .../external/rules_go+/go/private/context.bzl:323:12: The CcInfo symbol has been removed, add the following to your BUILD/bzl file:

load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
ERROR: error loading package under directory '': error loading package '': at .../external/gazelle+/def.bzl:33:5: at .../external/gazelle+/internal/gazelle_binary.bzl:16:5: at .../external/rules_go+/go/def.bzl:26:5: compilation of module 'go/private/context.bzl' failed
```

This matches Bazel 9.3.2's exit codes, removed-symbol diagnostic, and `at ...` load chain.

### 2. `//polyglot/...` toolchain `.bzl` traceback now matches Bazel 9.3.2

On `56b028e4` (PR #29), Zel preserves the full Starlark traceback when `aspect_bazel_lib` 1.32.1's generated `defs.bzl` passes `incompatible_use_toolchain_transition = True`:

```text
ERROR: Traceback (most recent call last):
	File ".../external/aspect_bazel_lib++ext+copy_directory_toolchains/defs.bzl", line 15, column 26, in <toplevel>
		resolved_toolchain = rule(
Error in rule: rule() got unexpected keyword argument 'incompatible_use_toolchain_transition'
ERROR: invalid registered toolchain '@@aspect_bazel_lib++ext+copy_directory_toolchains//:all': error loading package '@@aspect_bazel_lib++ext+copy_directory_toolchains//': initialization of module 'defs.bzl' failed
```

### 3. `e2e/smoke` warm build and test latency

With PR #37 fixing elapsed timer accounting and warm caching, `e2e/smoke` warm build runs in `0.11s` elapsed / `0.18s` wall (vs Bazel `0.14s`) and `test //...` runs in `0.15s` elapsed / `0.20s` wall (vs Bazel `0.59s`, down from Zel baseline `2.63s` wall).

## Root cause and remaining status

- **No remaining Zel blockers for Bazel 9.3.2 parity.**
- **Resolved since `6297ed54`**:
  - Removed Bazel 9 prelude globals (`CcInfo`) — fixed in PR #36.
  - Toolchain `.bzl` load traceback preservation — fixed in PR #29.
  - `USE_BAZEL_VERSION=9.3.2` in-process matching with `ZEL_EMBED_LABEL=0.2.0` (`BAZEL_COMPAT_VERSION=9.3.2`) — fixed in PR #38/#39.
  - Elapsed timer accounting and warm caching — fixed in PR #37.
- Upstream repo note: root `//...` cannot pass on Bazel 9.3.2 until `rules_polyglot` upgrades `gazelle`, `rules_go`, and `aspect_bazel_lib` past Bazel 9's `CcInfo` and `incompatible_use_toolchain_transition` removals.
