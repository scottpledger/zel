# Evaluation: starlark-rust, num-bigint and a wasm runtime (#338)

Part of #341. This is a desk evaluation; it adds no dependencies and runs no spike. Crate
capabilities below are from the crates' documented feature sets and should be re-checked against
the exact versions if a swap is attempted. The issue asks for a go/no-go; a real spike with a
conformance pass rate is listed as follow-up work, not done here.

## What we have today

| Area | Location | Size | Notes |
| --- | --- | ---: | --- |
| Starlark lexer, parser, resolver, evaluator, type checker, debugger, profiler, GC, serialization | `crates/zel-starlark` | 30k lines | Targets Bazel's dialect, flag-gated semantics (`semantics.rs`), `BUILD` vs `.bzl` file kinds, frozen values, Java-compatible error text and locations. A debugger server and a profiler hook into the evaluator. |
| Arbitrary-precision integers | `zel-starlark/src/bigint.rs` | 1.1k | Exact arithmetic, two's-complement bitwise ops and floored division/modulo matching Starlark and Python. |
| WebAssembly MVP parser and interpreter | `zel-bzlmod/src/wasm.rs` | 2.5k | Used by `load_wasm` / `execute_wasm`; linear memory, tables, globals, WASI preview1 host functions. |

Tests that guard behaviour: the `zel-starlark` conformance, core-language/runtime parity,
debugger and bigint suites, plus the `parity/` harness against upstream Bazel.

## Candidates

| Need | Candidate | Pure Rust | Fit |
| --- | --- | --- | --- |
| Starlark language | `starlark` (starlark-rust, used by Buck2) | yes | Complete implementation with its own value model, heap, freezing and typechecker. Dialect is configurable, but Bazel's flag-gated features, error texts and provider/struct behaviour are not what it targets. |
| Starlark syntax only | `starlark_syntax` | yes | Parser and AST without the evaluator. |
| Big integers | `num-bigint` | yes | Mature. Provides signed arithmetic, bit operations on two's-complement semantics (through `BigInt`'s `BitAnd`/`BitOr`/`BitXor`/`Shl`/`Shr`) and `div_floor`/`mod_floor` (through `num-integer`'s `Integer`). |
| Wasm interpreter | `wasmi` | yes | Interpreter with WASI support (`wasmi_wasi`), MVP plus later proposals, active upstream. |
| Wasm JIT | `wasmtime` | no (Cranelift JIT) | Far heavier and not suitable for a pure-Rust, small-dependency policy. |

## Criteria

* **Pure Rust.** `starlark`, `num-bigint` and `wasmi` all qualify, but the first brings a large
  transitive tree (derive macros, `allocative`, `dupe`, `gazebo`-family crates) and a proc-macro
  build dependency, which is a bigger policy shift than the leaf crates evaluated under #341.
* **Platforms and licenses.** All build on Linux, macOS and Windows and are Apache-2.0 / MIT.
* **Bazel builds.** Each crate has to resolve through `@rules_rs` and `MODULE.bazel.lock`.
  `starlark` additionally pulls proc macros and a nightly-leaning history (check the MSRV and
  feature requirements for the version in use before relying on it).
* **Byte-identical behaviour.** The milestone guardrail covers action outputs, digests and
  protos. Starlark semantics determine what rules produce, so any evaluator change is covered by
  it indirectly through the parity suite.
* **Compile time and binary size.** `starlark` is a large dependency; `num-bigint` and `wasmi`
  are modest.

## Findings per area

1. **Evaluator, parser, resolver, typechecker, debugger, profiler: keep custom.** This is the
   highest-risk item in the issue and the evidence favours no-go. Our implementation encodes
   Bazel-specific behaviour that starlark-rust does not target: Java-style error messages and
   source locations, flag-gated language features, `BUILD`/`.bzl` dialect differences, Bazel's
   provider and struct semantics, and `native`/`attr` host objects integrated through our own
   value model. Adopting starlark-rust would replace a 30k-line evaluator with an adapter layer
   that must re-create those semantics on top of a different value and heap model, and our
   debugger server and profiler hooks have no equivalent. The cost is a near-rewrite of
   `zel-starlark` and its callers (`zel-analysis`, `zel-packages`, `zel-bzlmod`) with a long
   period of reduced parity.
2. **`starlark_syntax` for the lexer and parser only: not recommended.** The ASTs differ, our
   resolver and error reporting depend on our spans and node shapes, and error text would
   change. The saving does not justify an AST translation layer.
3. **`bigint.rs` → `num-bigint`: good candidate.** It would delete about 1.1k lines of
   hand-written arithmetic. It is the only part of the issue that is a self-contained leaf with
   a documented, mature replacement. The things to verify are floored division and modulo signs,
   shifts of negative numbers and by large counts (our `bigint_shift` tests cover these), bitwise
   operations on negative values, `int`/`str` conversion in all bases, and `hash`. Parsing and
   formatting must keep Starlark's exact rules. Performance on large factorial-style loops
   should be compared before and after.
4. **`wasm.rs` → `wasmi`: viable, with conditions.** It would delete about 2.5k lines. Behaviour
   to confirm before swapping: the exact set of WASI preview1 functions and their errno values
   used by `execute_wasm`, how traps and out-of-fuel are reported (Bazel's error texts come from
   its Java runtime), memory limits, and whether Bazel 9.3.2's accepted modules (MVP only?)
   still instantiate. `wasmi` runs more than MVP, so the swap must keep our validation if
   Bazel rejects post-MVP features.

## Recommendation

Outcome: **keep custom** for the Starlark evaluator and syntax, with the reasons in finding 1.
Two follow-ups are worth filing as separate small PRs, each deleting custom code and keeping the
existing tests green: `num-bigint` for `bigint.rs`, and `wasmi` for `wasm.rs`. Neither should
land without comparing the existing `bigint*` tests and the `load_wasm`/`execute_wasm`
parity cases first.
