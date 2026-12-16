# Bazel vs Zel compatibility: xml.bzl

## Metadata

| Field | Value |
| --- | --- |
| Repo | https://github.com/scottpledger/xml.bzl.git (`scottpledger/xml.bzl`) |
| Tested commit | `d666e8a1830746bc8a53fda5cb4df84a28f8cb0d` (`main`, 2026-03-11, "Merge pull request #2 from scottpledger/feat/de-gazelle") |
| `.bazelversion` | `7.5.0` (first line; rest is a comment). Not 9.3.2. |
| Bazel under test | 9.3.2 via Bazelisk 1.30.0 (`USE_BAZEL_VERSION=9.3.2`, `--host_jvm_args=-Xmx1g`) |
| Bazel pin check | 7.5.0 via the same Bazelisk |
| Zel (refreshed) | release label `0.2.0` (`BAZEL_COMPAT_VERSION=9.3.2`), built from `main` at `56b028e4` (`ZEL_EMBED_LABEL=0.2.0 cargo build --release --bin zel`). Invoked with `USE_BAZEL_VERSION=9.3.2` so the binary runs in-process. |
| Zel (baseline) | release label `9.3.2`, built from `6297ed54b710bb023dfc7c7f275e3c2515d9761a` (`2026-11-20`) |
| OS / arch | Ubuntu 24.04.5 LTS, Linux 6.12.113+ x86_64 |
| Refreshed date | 2026-11-21 (sequential, uncontended run) |
| Nested workspaces | none. One root `MODULE.bazel`. `.bazelignore` lists `e2e/`, but that directory is not in the tree. |

All output bases were shut down afterward.

## Executive verdict

**PASS** (Bazel 9.3.2 parity achieved; upgraded from `PARTIAL` on `6297ed54`)

- **Workspace-wide `//...` now matches Bazel 9.3.2**: With PR #36 removing the Bazel 9-removed `CcInfo` prelude global and emitting Bazel 9's removal diagnostic, Zel `query //...` (exit 7), `build //...` (exit 1), and `test //...` (exit 1) now fail identically to Bazel 9.3.2 on `rules_go` 0.53.0's bare `CcInfo` reference inside `//tools/gazelle` (instead of silently loading a Bazel 7 graph and aborting later in `diff_test`).
- **All Bazel-9-compatible targets match and pass**: Non-gazelle `query` matches identically (`158/158`), `kind(test, //tests/...)` matches (`144/144`), `build //:all //private/...` succeeds on both (and now produces `bazel-bin/xml.doc_extract.binaryproto` via PR #43's `starlark_doc_extract`), and `test //tests/...` passes **`136/136`** tests with `681` actions (exact action-count match with Bazel 9.3.2 `--ignore_dev_dependency`).

## Workspace and CI

Root module `xml.bzl` (`MODULE.bazel`, `version = ""`). Direct deps: `bazel_lib` 3.0.0, `bazel_skylib` 1.8.2, `package_metadata` 0.0.6, `bazelrc-preset.bzl` 1.6.0. Dev deps: `gazelle` 0.47.0 (`repo_name = "bazel_gazelle"`), `bazel_skylib_gazelle_plugin` 1.8.2, `buildifier_prebuilt` 8.2.1.

`gazelle` 0.47.0 pulls `rules_go` 0.53.0, which still references the removed native `CcInfo` symbol in `go/private/rules/{cross,binary,cgo}.bzl`. `.bcr/presubmit.yml` tests Bazel `7.x` and `8.x` (excluding `//tools:preset.update_test`); Bazel 9 is not yet supported by the repo's pinned dev deps. Pinned Bazel 7.5.0 passes `query //...` (`161` targets) and `test //...` (`137/137` tests).

`.bazelrc` imports `%workspace%/tools/preset.bazelrc` and sets `common --config=ruleset`, `common --enable_bzlmod`, and `common --lockfile_mode=update`.

## Summary

| Workspace | Command | Bazel 9.3.2 | Zel (`6297ed54` baseline) | Zel (`56b028e4` refreshed) |
| --- | --- | --- | --- | --- |
| root | `query //...` | exit 7, 0 targets, wall `4.61s` (`CcInfo` removed in `tools/gazelle`) | exit 0, 161 targets (diverged), wall `37.39s` | **exit 7, 0 targets**, wall `21.85s` (**exact `CcInfo` match**) |
| root | `build //...` cold | exit 1, elapsed `1.24s`, wall `1.40s`, 0 processes (`CcInfo`) | exit 1, elapsed `44.68s` (wrong error: `ctx.build_file_path`) | **exit 1**, elapsed `0.58s`, wall `0.64s`, 0 processes (**exact `CcInfo` match**) |
| root | `build //...` warm | exit 1, elapsed `0.41s`, wall `0.44s` | exit 1, elapsed `2.82s` | **exit 1**, elapsed `0.04s`, wall `0.10s` (**exact `CcInfo` match**) |
| root | `test //... --test_output=errors` | exit 1, elapsed `0.95s`, wall `1.04s`, 0 tests | exit 1, elapsed `6.83s`, 0 tests | **exit 1**, elapsed `0.03s`, wall `0.08s`, 0 tests (**exact `CcInfo` match**) |
| root (extra) | `query //:all + //private/... + //tests/... + //tools:all + //.github/...` | exit 0, **158** targets, wall `1.30s` | exit 0, 158 targets | exit 0, **158** targets (exact match), wall `0.58s` |
| root (extra) | `query 'kind(test, //tests/...)'` | exit 0, **144** targets, wall `0.28s` | exit 0, 144 targets, wall `0.14s` | exit 0, **144** targets (exact match), wall `0.08s` |
| root (extra) | `build //:all //private/...` cold | exit 0, 10 targets, elapsed `0.54s`, wall `0.59s` | exit 0, 10 targets, elapsed `0.02s`, wall `0.35s` | exit 0, **10 targets**, 4 actions (builds `xml.doc_extract.binaryproto`), elapsed `0.58s`, wall `0.65s` |
| root (extra) | `build //:all //private/...` warm | exit 0, elapsed `0.54s`, wall `0.59s`, 1 action | exit 0, elapsed `0.01s`, wall `0.32s`, 1 action | exit 0, 1 action, elapsed `0.05s`, wall `0.14s` |
| root (extra) | `test //tests/... --test_output=errors` | exit 1 (eager `@go_toolchains//:all` load hits `CcInfo`) | exit 0, 136/136, elapsed `2.32s`, wall `6.92s`, 681 actions | exit 0, **136/136 pass**, **681 actions**, elapsed `4.01s`, wall `4.13s` |
| root (extra) | `test --ignore_dev_dependency //tests/...` | exit 0, **136/136**, elapsed `5.49s`, wall `5.60s`, **681 actions** | not required | exit 0, **136/136 pass** (cached), elapsed `2.46s` cold / `0.38s` warm (`0.45s` wall) |
| pin 7.5.0 | `query //...` / `test //...` | exit 0, 161 targets; **137/137** tests (`114.4s`) | — | — |

## Detailed findings

### 1. `query //...`, `build //...`, and `test //...` now match Bazel 9.3.2

On `56b028e4` (with PR #36), Zel rejects bare `CcInfo` during Starlark compilation with Bazel 9's exact message and full load chain:

```text
ERROR: .../external/rules_go+/go/private/rules/binary.bzl:71:12: The CcInfo symbol has been removed, add the following to your BUILD/bzl file:

load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
ERROR: error loading package under directory '': error loading package 'tools/gazelle': at .../external/gazelle+/def.bzl:36:5: at .../external/gazelle+/internal/gazelle_binary.bzl:16:5: at .../external/rules_go+/go/def.bzl:26:5: at .../external/rules_go+/extras/gomock.bzl:29:6: at .../external/rules_go+/go/private/rules/wrappers.bzl:23:5: compilation of module 'go/private/rules/binary.bzl' failed
```

Exit codes match Bazel 9.3.2 (`7` for `query`, `1` for `build` and `test`), and warm failure latency is `0.04s` elapsed / `0.10s` wall.

### 2. Library builds and `starlark_doc_extract`

`build //:all //private/...` builds all 10 targets cleanly, including `//:xml.doc_extract` and `//:xml.docs-as-proto` producing `bazel-bin/xml.doc_extract.binaryproto` via PR #43's native `starlark_doc_extract` implementation (4 internal actions cold in `0.58s`, 1 action warm in `0.05s`).

### 3. All 136 XML unit tests pass (with a minor toolchain-validation nuance)

`zel test //tests/... --test_output=errors` passes **`136/136`** tests in `4.01s` elapsed / `4.13s` wall with `681` total actions (identical to Bazel 9.3.2's `681` actions under `--ignore_dev_dependency`), and now prints the full `Executed 136 out of 136 tests: 136 tests pass.` summary line.

Resolved difference: Bazel 9.3.2 fails `test //tests/...` unless `--ignore_dev_dependency` is passed because Bazel eagerly loads every registered toolchain pattern (including `@go_toolchains//:all` from the `gazelle` dev dependency, hitting `cgo.bzl`'s removed `CcInfo`) as soon as any target needs a toolchain. Zel now expands all registered toolchain patterns on first toolchain resolution too (`RegisteredToolchainsFunction`), so it fails the same way and passes with `--ignore_dev_dependency`.

## Root cause and remaining status

- **No remaining Zel blockers for Bazel 9.3.2 parity.**
- **Resolved since `6297ed54`**:
  - Removed Bazel 9 prelude globals (`CcInfo`, etc.) and diagnostic hint — fixed in PR #36.
  - `ctx.build_file_path` default (`false`) — fixed in PR #32.
  - Native `starlark_doc_extract` rule — implemented in PR #43.
  - Elapsed time accounting and warm caching — fixed in PR #37.
  - `ZEL_EMBED_LABEL=0.2.0` vs `BAZEL_COMPAT_VERSION=9.3.2` — fixed in PR #38/#39.
- Upstream repo note (not a Zel issue): `xml.bzl` needs newer `gazelle` / `rules_go` deps to pass default `//...` on Bazel 9.3.2.
