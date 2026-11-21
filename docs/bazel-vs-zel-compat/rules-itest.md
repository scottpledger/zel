# Bazel vs Zel: `rules_itest`

## Metadata

| Field | Value |
| --- | --- |
| Repo | https://github.com/scottpledger/rules_itest.git |
| Tested commit | `6b94fd2e513d1a964d2bd0b1ff423cb6183cbb31` (`master`) |
| `.bazelversion` | `9.0.0` (root, `tests/`, and `examples/`) |
| Bazel | 9.3.2 via Bazelisk 1.30.0 (`USE_BAZEL_VERSION=9.3.2`), `--host_jvm_args=-Xmx1g` |
| Zel (refreshed) | release label `0.2.0` (`BAZEL_COMPAT_VERSION=9.3.2`), built from `main` at `56b028e4` (`ZEL_EMBED_LABEL=0.2.0 cargo build --release --bin zel`). Invoked with `USE_BAZEL_VERSION=9.3.2` so the binary runs in-process. |
| Zel (baseline) | release label `9.3.2`, built from `6297ed54b710bb023dfc7c7f275e3c2515d9761a` (`2026-11-20`) |
| OS / arch | Ubuntu 24.04.5 LTS, Linux 6.12.113+ x86_64 |
| Refreshed date | 2026-11-21 (sequential, uncontended run) |

All servers were shut down afterward — stock `zel shutdown` now succeeds without `--noworkspace_rc` (PR #25).

## Executive verdict

**PARTIAL** (upgraded from `FAIL` on `6297ed54`; all 5 baseline blockers resolved and all 3 workspaces now pass `query //...` with stock `.bazelrc`)

- **All five previous loading/Bzlmod blockers are fixed on `56b028e4`**:
  - Starlark flags in `common` (`common --@rules_go//go/config:pure`) accepted on `query` and `shutdown` (PR #25) → **`query //...` now passes with exact target parity across all 3 workspaces with stock `.bazelrc`** (root `24/24`, `tests/` `143/143`, `examples/` `32/32`)!
  - `native.bazel_version` exposed in `zel-packages` (PR #24) → `aspect_tools_telemetry` / `aspect_rules_js` (`//js_binary`) now load cleanly!
  - Nested `module_extension()` allowed during `.bzl` initialization (PR #26) → `gazelle` `go_deps` and `llvm`/`tar.bzl` fetch and load cleanly!
  - `--incompatible_autoload_externally=+@rules_cc` honored (PR #36) → `redis` and `sqlite4java` `cc_*` targets load without removed-rule stubs!
  - Gazelle duplicate self-repo visibility allowed (PR #29) → all 62 duplicate visibility errors in `examples/` are gone!
  - In `examples/`, Zel now gets all the way into action execution (36 actions, including running MySQL 8.4 DB initialization in the sandbox!).
- **Three newly uncovered genuine Zel bugs** now block full build/test completion:
  1. `type(provider_instance)` returns `"ProviderInstance"` instead of `"struct"` (`crates/zel-starlark/src/types/value.rs:177`), breaking `rules_go+/go/private/providers.bzl:73:15` on every Go library/binary and every `itest_service` target (which depends on Go `//cmd/svcinit`).
  2. `check_platform_incompatibility` (`crates/zel-server/src/analysis_phase.rs:2124-2167`) re-implements `select()` evaluation on `target_compatible_with` and only checks `ConfigMatchingProvider`, ignoring `ConstraintValueInfo` (`@platforms//os:linux`), causing `@@llvm+//runtimes:crt_objects_directory` to fall through to `"//conditions:default": ["@platforms//:incompatible"]` and falsely skip `//:exit0`, `//:exit0_test`, and all LLVM-backed C++ targets!
  3. Server RSS memory growth under repeated failed analysis in `tests/` (OOM-killed at `12.6 GiB` anon-rss on the 3rd consecutive invocation in the same server; completes in a fresh daemon).

## What was tested

CI (`.github/workflows/run-tests.yml`) runs `bazel test //...` in `tests/`. Workspaces (each with its own `MODULE.bazel`):

- **Root** `rules_itest` — rules, Go libraries/binaries (`svcinit`, `runner`, `svcctl`, `svclib`), C++ `//:exit0` / `//:exit0_test`, dev deps on Stardoc, Gazelle, and `llvm`.
- **`tests/`** — integration suite (`local_path_override` of parent), adding `aspect_rules_js`, `rules_go`, `rules_shell`.
- **`examples/`** — Redis, MySQL 8.4, DynamoDB local, and OpenTelemetry collector (`rules_java`, `rules_jvm_external`, large `go_deps`).

Shared `.bazelrc` sets `--enable_bzlmod`, `--watchfs`, `--nolegacy_external_runfiles`, `--incompatible_autoload_externally=` then `+@rules_cc`, `--@rules_go//go/config:pure`, and `BAZEL_DO_NOT_DETECT_CPP_TOOLCHAIN`.

## Summary

| Workspace | Command | Bazel 9.3.2 | Zel (`6297ed54` baseline) | Zel (`56b028e4` refreshed) |
| --- | --- | --- | --- | --- |
| root | `query //...` (stock `.bazelrc`) | exit 0, **24** targets, `~5s` | exit 2 (`Unrecognized option: --@rules_go//go/config:pure`) | **PASS exit 0, 24 targets** (exact match), wall `34.48s` |
| root | `build //... --keep_going` cold | exit 0, **23** targets, 580 actions, `118.6s` | exit 1, `4.4s` (Gazelle `module_extension()`) | exit 1, elapsed `280.47s` / wall `280.66s`, 18 analyzed (5 skipped via LLVM), 10 configured, 2 internal actions |
| root | `build //... --keep_going` warm | exit 0, `4.2s` | exit 1, `35.0s` (`tar.bzl` `module_extension()`) | exit 1, elapsed `7.55s` / wall `7.63s`, 1 action |
| root | `test //... --test_output=errors --keep_going` | exit 0, **1/1** (`//:exit0_test`), `2.2s` | exit 1, `0.2s` (LLVM toolchain abort) | exit 1, elapsed `9.28s` / wall `9.46s`, `0/1` (`//:exit0_test NO STATUS`, falsely marked incompatible) |
| root | `shutdown` (stock `.bazelrc`) | exit 0 | exit 2 (required `--noworkspace_rc`) | **PASS exit 0**, `0.22s` |
| `tests/` | `query //...` (stock `.bazelrc`) | exit 0, **143** targets, `10.3s` | exit 2 / exit 7 (`native.bazel_version` missing) | **PASS exit 0, 143 targets** (exact match), wall `21.58s` |
| `tests/` | `build //... --keep_going` cold | exit 0, **107** targets, 1135 actions, `94.0s` | exit 1, `0.7s` (`js_binary` load failure) | exit 1, elapsed `284.89s` / wall `285.00s`, 103 analyzed (4 skipped via LLVM), 30 configured, 28 processes |
| `tests/` | `build //... --keep_going` warm | exit 0, `1.6s` | exit 1, `0.5s` | exit 1, elapsed `10.35s` / wall `10.42s`, 1 process |
| `tests/` | `test //... --test_output=errors --keep_going` | exit 0, **42/42**, `4.5s` | exit 1, `0.8s`, 0 tests | exit 37 (OOM at `12.6 GiB` RSS on 3rd run in same daemon); fresh daemon exit 1, elapsed `258.72s` / wall `258.90s`, `0/1` (`//deferred:... NO STATUS`) |
| `examples/` | `query //...` (stock `.bazelrc`) | exit 0, **32** targets, `4.4s` | exit 2 (`Unrecognized option`) | **PASS exit 0, 32 targets** (exact match), wall `18.75s` |
| `examples/` | `build //... --keep_going` cold | exit 0, **31** targets, 3782 actions, `556s` | exit 1, `254s` (`cc_*` autoload + 62 duplicate visibility + `tar.bzl`) | exit 1, elapsed `288.92s` / wall `289.18s`, 26 analyzed (5 skipped via LLVM), 12 configured, **36 processes** (ran MySQL 8.4 DB init!) |
| `examples/` | `build //... --keep_going` warm | exit 0, `1.4s` | exit 1, `203s` | exit 1, elapsed `25.37s` / wall `25.48s`, 1 action |
| `examples/` | `test //... --test_output=errors --keep_going` | **6/6** (with `libaio1t64` + `libncurses6`) | exit 1, `0.8s`, 0 tests | exit 1, elapsed `23.88s` / wall `24.00s`, 0 test targets (Go `svcinit` blocked) |

## Detailed findings

### 1. Newly uncovered Zel bug: `type(provider_instance)` breaks `rules_go` (`providers.bzl:73`)

Every Go target across root (`//cmd/get_assigned_port`, `//cmd/svcinit`, `//gazelle/...`, `//runner:runner`, `//svcctl:svcctl`, `//svclib:svclib`), `tests/` (`//go_service/...` and every `itest_service` depending on `svcinit`), and `examples/` (`//dynamodb/...`, `//mysql/...`, `//otel_collector/...`, `//redis/...`, `//service_group/...`) fails with the exact same error:

```text
ERROR: .../external/rules_go+/go/tools/bzltestutil/BUILD.bazel:3:16:
  in go_tool_library rule @@rules_go+//go/tools/bzltestutil:bzltestutil:
  .../external/rules_go+/go/private/providers.bzl:73:15:
  type 'ProviderInstance' is not indexable with 'Provider'
```

`rules_go`'s `get_source(dep)` (`providers.bzl:70-73`) checks `if type(dep) == "struct": return dep` before indexing `dep[GoInfo]`. `Value::type_name` in `crates/zel-starlark/src/types/value.rs:177` returns `"ProviderInstance"` instead of Bazel Starlark's `"struct"`.

### 2. Newly uncovered Zel bug: `check_platform_incompatibility` ignores `ConstraintValueInfo` in `select()`

Explicitly running `zel test //:exit0_test` in the root workspace produces:

```text
ERROR: Target //:exit0_test is incompatible and cannot be built, but was explicitly requested.
Dependency chain:
    //:exit0_test (5a5d24)
    @@llvm+//toolchain:linux_x86_64_cc_toolchain (f874cb)
    @@llvm+//runtimes:dynamic_runtime_lib (f874cb)
    @@llvm+//runtimes/cxxstdlib:dynamic_runtime_lib (f874cb)
    @@llvm++llvm+llvm-project//libcxx:libcxx.shared (f874cb)
    @@llvm++llvm+llvm-project//libcxx:libcxx.shared_with_cfg (f874cb)
    @@llvm++llvm+llvm-project//libcxx:libcxx.shared_/libcxx.shared (aeb203)
    @@llvm+//toolchain:linux_x86_64_cc_toolchain (aeb203)
    @@llvm+//toolchain/runtimes:toolchain_args (aeb203)
    @@llvm+//toolchain/runtimes:default_startfiles (aeb203)
    @@llvm+//toolchain:default_startfiles (aeb203)
    @@llvm+//toolchain/args:crt_search_directory (aeb203)
    @@llvm+//runtimes:crt_objects_directory (aeb203)   <-- target platform (@@bazel_tools//tools:host_platform) didn't satisfy constraint @@platforms//:incompatible
```

In `@@llvm+//runtimes/BUILD.bazel:157-169`, `crt_objects_directory` is:

```starlark
alias(
    name = "crt_objects_directory",
    actual = select({
        "@platforms//os:linux": ":crt_objects_directory_linux",
        "@platforms//os:windows": ":crt_objects_directory_windows",
    }),
    target_compatible_with = select({
        "@platforms//os:linux": [],
        "@platforms//os:windows": [],
        "//conditions:default": ["@platforms//:incompatible"],
    }),
)
```

In `crates/zel-server/src/analysis_phase.rs:2124-2167`, `check_platform_incompatibility` manually evaluates `AttrValue::Select` branches and **only** checks `cond_ct.providers.get("ConfigMatchingProvider")`. Because `@platforms//os:linux` provides `ConstraintValueInfo` (not `ConfigMatchingProvider`), it never matches, so every constraint-based `select()` in `target_compatible_with` falls through to `"//conditions:default": ["@platforms//:incompatible"]`. (It also checks against the top-level `target_plat` instead of `ct.configuration`'s platform.)

This skips 5 targets in root (`23 → 18`, including `//:exit0` and `//:exit0_test`), 4 targets in `tests/` (`107 → 103`), and 5 targets in `examples/` (`31 → 26`, the four `//dynamodb:gen_libsqlite4java-*` targets plus `//dynamodb:bin`).

### 3. Newly uncovered Zel bug: Server RSS memory growth under repeated analysis (`tests/`)

In `rules_itest/tests`, after running `query //...`, cold `build //...`, and warm `build //...` in one Zel daemon, the subsequent `test //... --keep_going` invocation in the same server grew to **`12.6 GiB` anon-rss** (`12599664kB` in `dmesg`) and was killed by the Linux OOM killer (`exit 37`, `Server terminated abruptly (error code: 14, error message: 'transport error: failed to fill whole buffer')`). Retrying `test //... --keep_going` in a fresh daemon completed without OOM (`258.72s` elapsed).

### 4. Progress in `examples/`

With PR #26 (nested `module_extension`), PR #29 (duplicate self-repo visibility), and PR #36 (`+@rules_cc`), `examples/` loaded `1,108` packages cleanly with zero load errors, zero visibility errors, and zero removed-rule stub errors, and executed 36 build actions including `MySQL Server Initialization - end` (mysqld 8.4.0) inside `processwrapper-sandbox`.

## Root cause and next fixes

1. **Return `"struct"` for `Value::ProviderInstance` in `Value::type_name` (`crates/zel-starlark/src/types/value.rs:177`).** Unblocks `rules_go` (`providers.bzl:73`) and every Go / `itest_service` target across root, `tests/`, and `examples/`.
2. **Support `ConstraintValueInfo` keys (and per-configuration target platform) in `check_platform_incompatibility`'s `select()` evaluation (`crates/zel-server/src/analysis_phase.rs:2124-2190`), or delegate directly to `zel_analysis::select::resolve_select`.** Unblocks `@@llvm+//runtimes:crt_objects_directory` and all LLVM-backed C++ targets (`//:exit0`, `//:exit0_test`, `//dynamodb:bin`, etc.).
3. **Investigate and cap server RSS memory retention across repeated failed analyses (`crates/zel-server/src/analysis_phase.rs`, `crates/zel-skyframe`).** Prevents `12.6 GiB` RSS blowup on consecutive `build`/`test` invocations in `rules_itest/tests`.

### Resolved since `6297ed54`

- Starlark flags in `common` on `query` / `shutdown` — fixed in PR #25.
- `native.bazel_version` in `zel-packages` — fixed in PR #24.
- Nested `module_extension()` while an extension is active — fixed in PR #26.
- `--incompatible_autoload_externally=+@rules_cc` autoloading — fixed in PR #36.
- Gazelle duplicate self-repo visibility — fixed in PR #29.
- Release label `0.2.0` vs `BAZEL_COMPAT_VERSION=9.3.2` — fixed in PR #38/#39.
