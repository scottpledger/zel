# Zel

**Zel** is a fast, self-contained, single-binary Rust implementation of [Bazel](https://bazel.build) with zero JVM startup overhead and 1:1 drop-in compatibility with existing `MODULE.bazel`, `BUILD`, `.bzl`, and `bazelisk` workflows.

## Architecture

Zel is organized as a Rust workspace under `crates/` (one crate per row below). For how Zel differs from Bazel today, see [zel_differences.md](zel_differences.md).

| Crate | Responsibility |
| :--- | :--- |
| `zel-proto` | Protobuf wire codecs (`CommandServer`, `FailureDetails`, BEP, REAPI v2, exec log) and gRPC framing |
| `zel-util` | Hashing, exit codes, platform utilities, JSON, archive/jar/class-file helpers |
| `zel-vfs` | `PathFragment`, `RootedPath`, `ExecPath`, `RootRelativePath`, `FileSystem` trait and implementations, digest utilities |
| `zel-events` | `Reporter`/`EventBus`, terminal UI, Build Event Protocol, exec-log writers and profiler events |
| `zel-cmdline` | `RepositoryName`, `PackageIdentifier`, `Label`, repository mapping and `TargetPattern` parsing |
| `zel-options` | Startup and command option framework (flag tables generated from Bazel 9.3.2), `.bazelrc` processing, canonicalization, invocation policy |
| `zel-starlark` | Starlark interpreter (resolver, bigint, floats, type checker, debugger, profiler) and the Bazel dialect |
| `zel-builtins` | Native side of the language-rule builtins (`cc_common` internals and Java/Python/proto siblings) used by the vendored Starlark rules |
| `zel-packages` | `BUILD` evaluation, macros, `Package`/`Target` graph, glob, attributes and providers |
| `zel-bazel-tools` | The embedded `@bazel_tools` repository |
| `zel-bzlmod` | `MODULE.bazel`, registries, version selection, lockfile, module extensions, repository rules, and `mod`/`fetch`/`vendor` |
| `zel-query` | `query`, `cquery` and `aquery` engines and output formatters |
| `zel-analysis` | Build configuration, configured targets, `RuleContext`, providers, actions and conflict detection |
| `zel-rules` | Target analysis dispatch: Starlark rule implementations, native rules, toolchain and platform resolution |
| `zel-sandbox` | Spawn runners, `darwin-sandbox`/`linux-sandbox`/`process-wrapper`, and persistent workers |
| `zel-remote` | REAPI v2 client (own HTTP/2 + gRPC), HTTP and disk caches |
| `zel-exec` | Action execution, action cache, symlink forest, input expansion, and test runner |
| `zel-skyframe` | Incremental evaluation graph: evaluator, dirty tracking, cycle detection, file watching |
| `zel-server` | Persistent daemon, command dispatcher and the non-build commands |
| `zel-client` | The `zel` CLI client: workspace discovery, server lifecycle, built-in Bazelisk launcher |
| `zel-sys` | Native system helpers (sleep prevention, system monitors, POSIX file services) for `zel-server`, plus a few C-ABI helpers over `zel-vfs`, `zel-cmdline` and `zel-util` |

## Installing a release

Both installers download the release binary for your platform and refuse to install it unless its published SHA-256 matches.

```sh
# Linux and macOS (installs to ~/.local/bin; set ZEL_VERSION, ZEL_INSTALL_DIR, ZEL_INSTALL_BAZEL=1 to customize)
curl -fsSL https://raw.githubusercontent.com/scottpledger/zel/main/scripts/install/install.sh | sh
```

```powershell
# Windows (installs to %LOCALAPPDATA%\zel\bin)
irm https://raw.githubusercontent.com/scottpledger/zel/main/scripts/install/install.ps1 | iex
```

## Building & Testing

### With Cargo

```bash
# Build release binary
cargo build --release --bin zel

# Run all unit and integration tests
cargo test --workspace

# Run compatibility and self-hosting tests
./scripts/zel_compat_test.sh
```

The experimental standalone Starlark interpreter is available with
`cargo run -p zel-starlark --features cli --bin zel-starlark`. Pass `-- -c 'print(1)'`
to execute a command, a file path to execute a file, or omit both for the REPL. The REPL
accepts multiline input (open brackets, triple-quoted strings, `\` continuations); compound
statements such as `def` and `for` are terminated by a blank line.

Pass `--debug_port=PORT` (`0` picks a free port) to start the Starlark debugger server: the
interpreter waits for a client speaking Bazel's length-delimited `starlark_debugging.proto`
(breakpoints with optional conditions, stepping, pause, frame listing, value inspection and
expression evaluation) to connect and send `StartDebugging`. The hook is the
`zel_starlark::debug` module (`DebugServer`, `Debugger`). `zel build --experimental_skylark_debug`
opens the same server on `--experimental_skylark_debug_server_port` (default 7300), waits for a
debugger to attach before running the build, and with `--experimental_skylark_debug_reset_analysis`
discards the analysis cache first so rules re-evaluate under the debugger;
`--experimental_skylark_debug_verbose_logging` logs requests to stderr.

### With Bazel (`@rules_rs`) or Zel (Self-Hosted)

```bash
# Build and test with Bazel
bazel build //:zel
bazel test //crates/...

# Self-hosted build using Zel itself
./target/release/zel --output_base=/tmp/zel-ob build //crates:zel
```

### Dependencies

Zel compiles into a single self-contained native binary with no required runtime CLI tools for TLS (`rustls` + `rustls-rustcrypto`), HTTP/HTTPS downloads (`ureq`), or zstd execution log compression (`ruzstd`). System root CA certificates are loaded via `rustls-native-certs` with a built-in `webpki-roots` fallback for minimal containers.

### Development Helper (`scripts/zel_dev.sh`)

For local offline development and test fixtures relying on the vendored registry at `third_party/bcr`, use the documented helper script:
```bash
./scripts/zel_dev.sh build //...
```
This automatically supplies `--registry=file://<repo>/third_party/bcr` when no explicit `--registry` option is passed, preserving Bazel's default `https://bcr.bazel.build` network behavior when running `zel` directly.

### Workspace log parser

Build `cargo build -p zel-proto --bin zel-workspace-log-parser` and run
`zel-workspace-log-parser --log_path=workspace.log` to inspect a Bazel workspace
rule event log. Use `--output_path` to write the protobuf text to a file and
repeat `--exclude_rule` to omit matching event contexts. Release packages include
the parser as a separate executable. An empty `--output_path` writes to standard
output. Zel does not yet emit workspace rule logs.

The `zel-proto` package also provides `zel-execlog-parser` for reading binary,
JSON, and compact Bazel execution logs, and `zel-execlog-converter` for converting
binary, JSON, or compact input to binary or JSON output. Release packages include
both tools with SHA-256 sidecars.

## Version Enforcement & Bazelisk Compatibility

`zel` includes a built-in Bazelisk-compatible version manager and launcher:

- **Version Resolution Order:**
  1. `USE_ZEL_VERSION` or `USE_BAZEL_VERSION` environment variable (supports version strings, `latest`, `<owner>/<repo>/<version>`, or direct executable paths)
  2. `.zelversion` or `.bazelversion` file in the workspace root
  3. `USE_ZEL_FALLBACK_VERSION` or `USE_BAZEL_FALLBACK_VERSION` (`error`, `warn:<version>`, `silent:<version>`, or `<version>`)
- **Resolution & Auto-Download:** When the required version differs from the running `zel` binary, `zel` searches sibling binaries (`zel-<version>-<os>-<arch>`), the local cache (`$ZEL_HOME` / `$BAZELISK_HOME`), or automatically downloads and SHA-256 verifies the requested release from `$ZEL_BASE_URL` / `$BAZELISK_BASE_URL` (defaulting to GitHub Releases). Set `ZEL_NO_DOWNLOAD=1` (or `BAZELISK_NO_DOWNLOAD=1`) to enforce strict offline version checking.
- **Workspace Wrapper Delegation:** Automatically delegates to `tools/zel` or `tools/bazel` (or `$ZEL_WRAPPER` / `$BAZEL_WRAPPER`) with `ZEL_REAL` and `BAZEL_REAL` pointing to the resolved binary.

### Using with External Bazelisk

Use a published release directly via `bazelisk`:

```bash
BAZELISK_BASE_URL=https://github.com/scottpledger/zel/releases/download \
  USE_BAZEL_VERSION=0.0.1 \
  bazel info release
```

Or package Zel locally into Bazelisk-compatible release binaries (`zel-<version>-<os>-<arch>` and `bazel-<version>-<os>-<arch>`):

```bash
./scripts/package_zel.sh --version 0.0.1 --output-dir dist/release
USE_BAZEL_VERSION=$PWD/dist/release/bazel-0.0.1-$(uname -s | tr '[:upper:]' '[:lower:]')-$(uname -m) bazel info release
```

On Windows, the embedded launcher executables materialized by Zel require the
matching Microsoft Visual C++ Redistributable on the execution machine. Zel does
not bundle the Visual C++ runtime DLLs.

## Deviations from Bazel (native implementation)

Zel is a native executable, not a JVM server. The following `bazel info` items cannot report JVM facts; they are
*computed* by the same templates as Bazel's `InfoItem`s from Zel's own runtime properties (never copied from a real
Bazel run):

| key | Bazel (`InfoItem`) | Zel |
|---|---|---|
| `java-runtime` | `java.runtime.name (build java.runtime.version) by java.vendor` | `Zel native runtime (build <crate version>) by The Zel Authors` |
| `java-vm` | `java.vm.name (build java.vm.version, java.vm.info) by java.vm.vendor` | `Zel native code (build <crate version>, <os>-<arch> compiled) by The Zel Authors` |
| `character-encoding` | `file.encoding`, `Charset.defaultCharset()`, `sun.jnu.encoding` | `UTF-8` (Rust strings), `UTF-8`, and the file-name encoding derived from `LC_ALL`/`LC_CTYPE`/`LANG` |
| `starlark-semantics` | `StarlarkSemantics.toString()` (non-default keys) | the same, generated from `BuildLanguageOptions.setFlags` (`scripts/extract_semantics_keys.py`) and the effective flags |
| `worker_metrics` | live persistent workers (`WorkerMetricsInfoItem`) | the live workers of Zel's own worker pool (`No persistent workers active.` when there are none; no per-worker memory stats) |
| `peak-heap-size` | peak post-GC heap, `unknown` if no full GC ran | always `unknown` (there is no garbage collector, so no full GC ever runs) |
| `gc-count` / `gc-time` | JVM GC counters | `0` / `0ms` (no garbage collector) |
| `used-heap-size`, `committed-heap-size`, `max-heap-size` | JVM heap | process resident memory; `max-heap-size` is the host RAM (the process has no `-Xmx`) |
| `server_log` | `java.log.<host>.<user>.log.java.<ts>.<pid>` (target of the `java.log` link) | the same naming scheme for the daemon's own log file |

Option parsing differences that are inherent to the implementation language:

* `SpellChecker` suggestions walk `OptionsParserImpl.getAllValidArgs()` in `OptionsData` order. Bazel builds that
  order from a `HashSet<Class<? extends OptionsBase>>` (`BlazeCommandUtils.getOptions`), i.e. it depends on the identity
  hash codes of the option classes in the running JVM; ties between equally distant candidates (`--nobogus` ->
  `--noemacs` in Bazel 9.3.2) therefore cannot be reproduced. Zel iterates in declaration order.
* `HttpConnector` retries (8 attempts, `100ms << n` jittered back-off, 1s..10s connect timeouts) are implemented natively
  in-process using `ureq` + `rustls` rather than Java's `HttpURLConnection`.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
