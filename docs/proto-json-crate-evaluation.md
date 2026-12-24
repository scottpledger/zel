# Protobuf and JSON crate evaluation (issue #336)

Part of #341. This evaluates `prost`, `prost-build`, `prost-types`, `prost-reflect` and
`serde`/`serde_json` as replacements for the hand-written code in `zel-proto` and the ad-hoc JSON
handling elsewhere. It is an evaluation only: no dependency was added or changed.

## Decision

**Keep the custom protobuf code. Defer any JSON swap until new third-party crates are approved.**

* `prost`, `prost-build`, `prost-types` and `prost-reflect` are not in the dependency tree
  (`Cargo.lock`) today. Adopting them is a policy decision about new third-party crates, which is
  not made here.
* `serde` and `serde_json` appear in `Cargo.lock` only as dev-dependencies of `criterion`. Using them in
  shipped crates would still add them to the release build and to `MODULE.bazel.lock` / `@rules_rs`.
* If new crates are approved later, the one swap that clearly pays off is the JSON layer (below).
  The protobuf layer should stay custom.

## What exists today

| Area | Code | Notes |
| --- | --- | --- |
| Wire encoding | `zel-proto/src/lib.rs` (varints, tags, hand-written message types) | Used for exec logs, REAPI, BEP, command server |
| Dynamic messages | `zel-proto/src/dynamic.rs` (binary, canonical JSON and text format) | Schema comes from `.proto` files embedded in `embedded.rs` and parsed at runtime by `schema.rs` |
| REAPI types | `zel-proto/src/reapi.rs` | Hand-written; digests depend on byte-exact output |
| Exec log | `exec_log*.rs` | Byte-exact with Bazel's Java protobuf, incl. compact format |
| JSON | `zel-proto/src/json.rs` (`Json` enum, parser, `escape`) | Shared by BEP, the profiler and `zel-remote` service config |
| Ad-hoc JSON | `zel-remote/src/credentials.rs` (`parse_json_obj`, `json_escape`, string `format!` of request bodies) | Separate from `json.rs` |

## Candidates

### prost / prost-build / prost-types

* Generates static Rust types from `.proto` files. Zel needs the opposite for most of its protos:
  it loads Bazel's descriptors at runtime (`--output=proto/jsonproto/textproto`, `--proto_*`
  flags, query output), so generated static types cover only a small part of the surface.
* Build-time generation needs `protoc` (or checked-in generated code, which then has to be
  regenerated and reviewed on every Bazel proto bump). `@rules_rs` would also need the generator
  wired in. The project goal is a build that needs no extra native tools.
* Encoding is not guaranteed to match Java's byte for byte in every case. Unknown fields, map
  ordering and packed/unpacked choices must be checked per message, and exec-log, BEP and REAPI
  action digests depend on this. The hand-written types encode exactly what Bazel does, in the
  order Bazel does it.
* Net: no gain for the dynamic paths, a regeneration cost for the static ones, and a risk to
  digest stability. **Keep custom.**

### prost-reflect

* Covers dynamic messages, canonical JSON and text format, which is what `dynamic.rs` does
  (about 1.2k lines plus `schema.rs`, about 0.9k).
* It needs `prost-types` descriptors, so `schema.rs` (our `.proto` parser) would still be
  needed, or be replaced by a `protoc` descriptor pass at build time.
* Its text format and JSON output are generic. Bazel's output has particular quirks that
  zel's tests pin (map key ordering, `Any` expansion, int64 as strings, float formatting,
  field order of `--output=textproto`). Each would need a compatibility test before a swap,
  and any difference changes user-visible command output, which has to stay identical.
* Net: partial overlap, similar size, new transitive tree (prost, prost-types, bytes, base64
  and others). **Keep custom.**

### serde + serde_json

* `zel-proto/src/json.rs` (about 450 lines) and the credentials parser in `zel-remote`
  (`parse_json_obj`, `json_escape`, hand-built request bodies) duplicate what `serde_json`
  does well and with far more review than a local parser.
* Benefit: one well-tested parser and writer, correct escaping for every string we embed in a
  request body (today built with `format!`), and typed structs for the credentials files via
  `serde`'s derive.
* Costs and constraints:
  * `Json::Int(i64)` keeps full integer precision and `Json::Obj` keeps insertion order, which
    BEP and profiler output rely on. `serde_json` needs the `preserve_order` and
    `arbitrary_precision` features (an extra `indexmap` dependency) to match this, or a thin
    wrapper.
  * Pretty-printing and number formatting must match byte for byte where output is compared
    against Bazel (BEP JSON, profiles). `serde_json` formats floats with `ryu`/`zmij`, which can
    differ from the current writer; this needs tests before swapping.
  * `serde_derive` pulls in `proc-macro2`, `quote` and `syn` for shipped crates, which adds compile
    time. Using only `serde_json::Value` avoids the derive but loses most of the benefit.
* Net: the strongest candidate. **If new crates are approved, swap `zel-remote`'s ad-hoc JSON first,
  then `json.rs`, as two small PRs with the existing tests kept green.** Until then, an
  inexpensive local improvement is to make `credentials.rs` use `zel_proto::json::{parse, escape}`
  instead of its own copies.

## Evaluation criteria

| Criterion | prost family | serde_json |
| --- | --- | --- |
| Pure Rust, no C toolchain | yes (build step needs `protoc` unless output is checked in) | yes |
| Windows / macOS / Linux | yes | yes |
| License | Apache-2.0 | MIT OR Apache-2.0 |
| Maintenance | active | very active, widely audited |
| New to the shipped dependency tree | yes (all) | yes (currently dev-only) |
| Byte-exact with Bazel output | needs per-message proof | needs per-format proof |
| Removes custom code | little (dynamic paths stay) | about 450 lines plus the credentials parser |

## Follow-ups

1. Done: `zel-remote/src/credentials.rs` now uses the shared `zel_proto::json` parser and
   `escape` instead of its own copies (no new crate). The JSON parser is now stricter about
   trailing characters.
2. If new third-party crates are approved, re-open the `serde_json` swap with golden tests for
   BEP JSON and profile output.
3. Re-evaluate `prost-reflect` only if `dynamic.rs` or `schema.rs` become a maintenance burden.
