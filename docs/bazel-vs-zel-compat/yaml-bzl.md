# Bazel vs Zel compatibility: yaml.bzl

## Metadata

| Field | Value |
| --- | --- |
| Repo | https://github.com/scottpledger/yaml.bzl.git (`scottpledger/yaml.bzl`) |
| Tested commit | `5c99625b87ba0ffa24c77eef5b6d1ef28b020d1d` (`main`, 2026-04-17, "Merge pull request #3 from scottpledger/fix/force-bump") |
| `.bazelversion` | `7.5.0` (first line; the rest of the file is comments). Bazel was still invoked as 9.3.2. Bazel 7.5.0 was not re-run: 9.3.2 builds the repo, and the only Bazel test failure is the preset diff CI already excludes on non-canonical versions. |
| Bazel | 9.3.2 via Bazelisk 1.30.0 (`USE_BAZEL_VERSION=9.3.2`, `--host_jvm_args=-Xmx1g`) |
| Zel (refreshed) | release label `0.2.0` (`BAZEL_COMPAT_VERSION=9.3.2`), built from `main` at `56b028e4` (`ZEL_EMBED_LABEL=0.2.0 cargo build --release --bin zel`). Invoked with `USE_BAZEL_VERSION=9.3.2` so the binary runs in-process rather than delegating to `.bazelversion` `7.5.0`. |
| Zel (baseline) | release label `9.3.2`, built from `6297ed54b710bb023dfc7c7f275e3c2515d9761a` (`2026-11-20`) |
| OS / arch | Ubuntu 24.04.5, Linux 6.12.113+ x86_64 |
| Refreshed date | 2026-11-21 (sequential, uncontended run) |
| Nested workspaces | none. Only root `MODULE.bazel` and `WORKSPACE.bazel`. `.bazelignore` lists `e2e/`, and that directory is not in the tree. |

All output bases were shut down afterward (`shutdown` exit 0). `build` and `test` were passed `--keep_going` so every analysis error was collected. `test` also used `--test_output=errors`.

## Executive verdict

**PARTIAL** (improved from baseline; all 83 tests now run and match Bazel 9.3.2's exact 82-pass / 1-preset-diff-fail outcome)

- `query //...` matches exactly (`98/98` rules).
- Both baseline blockers are **resolved** on `56b028e4`:
  - `ctx.build_file_path` default (PR #32): `//tools:preset.update_test` now analyzes and executes by default without any flags, failing with the exact same `tools/_preset.bazelrc` vs `tools/preset.bazelrc` diff as Bazel 9.3.2.
  - `rules_go` non-split transition `ctx.attr.dep[0]` (PR #34): `@@rules_go++go_sdk+go_default_sdk//:builder_reset` now analyzes cleanly.
  - Server elapsed time and warm caching (PR #37): warm `build //...` dropped from `81–153s` wall to `1.57s` elapsed / `1.65s` wall, and `INFO: Elapsed time` matches wall clock.
- **One newly uncovered Zel bug** still blocks the two non-manual Gazelle targets (`//tools/gazelle:gazelle-runner`, `//tools/gazelle:gazelle_bin`): `type(provider_instance)` returns `"ProviderInstance"` instead of `"struct"`, causing `rules_go+/go/private/providers.bzl:73:15` to fail with `type 'ProviderInstance' is not indexable with 'Provider'`.

## Workspace and CI

Single Bzlmod module `yaml.bzl` (`version = ""`). Direct deps: `bazel_lib` 3.0.0, `bazel_skylib` 1.8.2, `package_metadata` 0.0.6, `bazelrc-preset.bzl` 1.6.0. Dev deps: `gazelle` 0.50.0 (`repo_name = "bazel_gazelle"`), `bazel_skylib_gazelle_plugin` 1.8.2, `buildifier_prebuilt` 8.2.1.

Packages: `//` (`bzl_library` + package metadata), `//private`, `//tests` (three `unittest` suites), `//tools` (`bazelrc_preset`), `//tools/gazelle` (`gazelle` / `gazelle_binary`), `//.github/workflows` (`buildifier`).

`.bazelrc` imports `tools/preset.bazelrc`, then sets `common --config=ruleset`, `common --enable_bzlmod`, and `common --lockfile_mode=update`.

`.github/workflows/ci.yaml` calls `bazel-contrib/.github` `bazel.yaml@v7.4.0` with `bazel_versions: ["9.x", "8.x", "7.x"]`, folder `.`, and:

```text
bazel test //... -- -//tools:preset.update_test
```

A separate job runs `bazel test //tools:preset.update_test` with Bazelisk and `.bazelversion` (`7.5.0`).

Launcher note: with PR #38/#39, `ZEL_EMBED_LABEL=0.2.0` decouples Zel's release version (`0.2.0`) from `BAZEL_COMPAT_VERSION` (`9.3.2`), so `USE_BAZEL_VERSION=9.3.2` runs Zel `0.2.0` in-process directly. Without `USE_BAZEL_VERSION`, Zel's Bazelisk layer honors `.bazelversion` (`7.5.0`) and delegates to a cached/downloaded Bazel 7.5.0 binary (or reports the updated Bazel compatibility error if unavailable).

## Summary

`query //...` returns 98 rules. `build` / `test //...` analyze 94: Bazel omits the three `test_suite` rules (`//tests:yaml_{parser,serializer,error}_test`) and the `manual`-tagged `//tools/gazelle:gazelle`. Zel reports the same 94-target pattern.

| Workspace | Command | Bazel 9.3.2 | Zel (`6297ed54` baseline) | Zel (`56b028e4` refreshed) |
| --- | --- | --- | --- | --- |
| root | `query //...` | exit 0, **98** targets, ~3.7s | exit 0, 98 targets, wall 17.6s | exit 0, **98** targets (exact match), wall `24.10s` |
| root | `build //... --keep_going` cold | exit 0, 94 analyzed, 418 actions, elapsed `63.8s`, wall `64.0s` | exit 1, 91/94 configured, 340 internal, elapsed `0.078s`, wall `172s` | exit 1, **92/94** configured, 345 internal actions, elapsed `107.45s`, wall `107.64s` |
| root | `build //... --keep_going` warm | exit 0, 1 internal action, elapsed `2.85s`, wall `2.95s` | exit 1, elapsed `0.08s`, wall `81s–153s` | exit 1, 1 internal action, elapsed `1.57s`, wall `1.65s` |
| root | `test //... --test_output=errors --keep_going` | exit 3, **83** run, **82 pass, 1 fail** (`preset.update_test`), elapsed `2.48s`, wall `2.66s` | exit 1, 82 run, 82 pass, `preset.update_test` aborted in analysis, elapsed `4.14s`, wall `167s` | exit 1, **83** run, **82 pass, 1 fail** (`preset.update_test` matches Bazel diff), elapsed `2.94s`, wall `3.05s` |
| root | `test //tests/... --test_output=errors` (warm) | — | — | exit 0, **82/82 pass** (cached), elapsed `0.70s`, wall `0.77s` |

Zel test summary on `56b028e4`: `Found 9 targets and 83 test targets`, `Build succeeded for only 92 of 94 top-level targets`, `Executed 83 out of 83 tests: 82 tests pass and 1 fails locally`. The only two missing targets are the non-test Gazelle targets below.

## Detailed findings

### 1. Query parity & all 83 tests match Bazel 9.3.2

Sorted `query //...` labels are identical (`98/98`). All 82 skylib `unittest` targets (`//tests:yaml_parser_test_test_{0..38}`, `yaml_error_test_test_{0..25}`, `yaml_serializer_test_test_{0..16}`) pass on both Bazel 9.3.2 and Zel.

With PR #32 fixing the `incompatible_stop_exporting_build_file_path` default to `false`, `//tools:preset.update_test` now analyzes and executes out of the box and produces the exact same preset diff failure as Bazel 9.3.2:

```text
FAIL: files "tools/_preset.bazelrc" and "tools/preset.bazelrc" differ. The bazelrc preset has changed. Run 'bazel run //tools:preset.update' to update it.
```

As documented in CI, this diff is expected when running Bazel 9.3.2 against a preset committed for `.bazelversion` `7.5.0`.

### 2. Newly uncovered Zel bug: `type(provider_instance)` breaks `rules_go` (`providers.bzl:73`)

With PR #34 fixing `ctx.attr.dep[0]` on `non_go_reset_target`, analysis of `//tools/gazelle:gazelle-runner` and `//tools/gazelle:gazelle_bin` now progresses into `go_tool_library` and fails in `rules_go+/go/private/providers.bzl:73`:

```text
ERROR: .../external/rules_go+/go/tools/bzltestutil/BUILD.bazel:3:16:
  in go_tool_library rule @@rules_go+//go/tools/bzltestutil:bzltestutil:
  .../external/rules_go+/go/private/providers.bzl:73:15:
  type 'ProviderInstance' is not indexable with 'Provider'
ERROR: Analysis of target '@@rules_go+//go/tools/bzltestutil:bzltestutil' (config: cc4b0de) failed
WARNING: errors encountered while analyzing target '//tools/gazelle:gazelle-runner', it will not be built.
WARNING: errors encountered while analyzing target '//tools/gazelle:gazelle_bin', it will not be built.
```

Lines 70–73 of `rules_go+/go/private/providers.bzl`:

```starlark
def get_source(dep):
    if type(dep) == "struct":
        return dep
    return dep[GoInfo]
```

In Bazel Starlark, `type()` on a Starlark provider instance returns `"struct"`, so `get_source` returns `dep` directly when passed a `GoInfo` provider instance. In Zel, `Value::type_name` in `crates/zel-starlark/src/types/value.rs:177` returns `"ProviderInstance"`, causing `type(dep) == "struct"` to evaluate `False` and fall through to `dep[GoInfo]`.

### 3. Timing & telemetry (resolved)

PR #37 fixed Zel's elapsed timer accounting and warm-build invalidation. Cold `build //...` elapsed (`107.45s`) matches wall clock (`107.64s`), and warm `build //...` dropped from `81–153s` wall to `1.57s` elapsed / `1.65s` wall.

## Root cause and next fixes

1. **Return `"struct"` for `Value::ProviderInstance` in `Value::type_name` (`crates/zel-starlark/src/types/value.rs:177`).** Align `type(provider_instance)` with Bazel Starlark (`"struct"` instead of `"ProviderInstance"`). This unblocks `rules_go`'s `get_source` / `get_archive` helpers (`providers.bzl:70-78`) and allows `//tools/gazelle:gazelle_bin` and `//tools/gazelle:gazelle-runner` to analyze and compile.

### Resolved since `6297ed54`

- `incompatible_stop_exporting_build_file_path` default (`false`) — fixed in PR #32.
- Non-split Starlark transition `ctx.attr.<label>` list wrapping — fixed in PR #34.
- Server elapsed time accounting and warm caching — fixed in PR #37.
- Release label `0.2.0` vs `BAZEL_COMPAT_VERSION=9.3.2` — fixed in PR #38/#39.
