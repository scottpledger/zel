# Evaluation: crates for archive and compression handling (#334)

Part of #341. This is a desk evaluation; it adds no dependencies. Crate capabilities below are
from the crates' documented feature sets and should be re-checked against the exact versions when
a swap is actually attempted.

## What we have today

| Area | Location | Size | Notes |
| --- | --- | ---: | --- |
| inflate / inflate64 / gzip / zip / tar / ar+deb extraction | `zel-bzlmod/src/archive.rs` | 4.9k lines | Mirrors Bazel's `DecompressorValue`, `StripPrefixedPath`, `ZipDecompressor`, `CompressedTarFunction`; includes Bazel 9.3.2 gzip timestamp scaling and Java error texts. |
| bzip2 decoder | `zel-bzlmod/src/codecs/bz2.rs` | 0.5k | |
| LZMA / LZMA2 decoder | `.../codecs/lzma.rs` | 0.5k | |
| XZ container (LZMA2, BCJ and delta filters, CRC32/64, SHA-256) | `.../codecs/xz.rs` | 0.5k | |
| 7z extractor (copy, LZMA, LZMA2, BZip2, Deflate, Delta, BCJ x86/PPC/IA64/ARM/ARMT/SPARC) | `.../codecs/sevenz.rs` | 0.9k | Symlink entries become regular files, as in commons-compress. |
| deflate (fixed-Huffman compressor) / inflate / gzip | `zel-util/src/deflate.rs` | 0.5k | Used by the profile writer, the remote HTTP cache and jar tools. |
| zip reader and writer | `zel-util/src/zip.rs` | 1.1k | Port of Bazel's `com.google.devtools.build.zip`; used by `jar.rs`, `ijar.rs` and `singlejar.rs`. |

Only `ruzstd` is an external compression crate today.

## Candidates

| Need | Candidate | Pure Rust | Fit |
| --- | --- | --- | --- |
| deflate / gzip decode | `flate2` (default `miniz_oxide` backend) | yes | Drop-in for `inflate` and `gunzip`. The gzip header is exposed (`GzDecoder::header`), but the timestamp-scaling and error-text behaviour in `archive.rs` would stay in our code. |
| deflate / gzip encode | `flate2` (`miniz_oxide` or `zlib-rs`) | yes | Better ratio and speed than our fixed-Huffman encoder. Output bytes differ from ours and from Java's zlib, so it is only safe where the bytes are not compared against Bazel. |
| Deflate64 (zip method 9) | `deflate64` (also behind the `zip` crate's `deflate64` feature) | yes | We currently carry `inflate64` for this. |
| zip read | `zip` | yes (with `flate2`/`bzip2` backends) | Handles zip64 and Deflate64. Does not give us Bazel's exact entry-order, extra-field, unix-mode and error semantics. |
| zip write | `zip` | yes | Not byte-identical to Bazel's writer (timestamps, extra fields, ordering). |
| tar | `tar` | yes | Reads ustar, pax and GNU long names. Needs wrappers for `strip_prefix`, symlink escaping rules and Bazel's per-entry error texts. |
| bzip2 decode | `bzip2-rs`, or `libbz2-rs-sys` through the `bzip2` crate | yes | Straight leaf-codec replacement. |
| LZMA / XZ decode | `lzma-rs` | yes | Does not cover the BCJ and delta filters in our XZ decoder, and is slower. `lzma-rust2` (used by `sevenz-rust2`) is the more complete pure-Rust option. `liblzma`/`xz2` bind C and break the pure-Rust policy. |
| 7z | `sevenz-rust2` | yes | Covers the same coders. Symlink and attribute handling would have to be verified against commons-compress behaviour. |

## Criteria

* **Pure Rust.** The current dependency set is almost entirely pure Rust (about ten external
  crates). Everything above except `liblzma`/`xz2` qualifies, but adopting any of them is still a
  policy shift toward a larger dependency tree and a bigger supply-chain surface (`cargo-deny` /
  `cargo-vet`, tracked under #342).
* **Platforms and licenses.** All listed crates build on Linux, macOS and Windows and are
  MIT / Apache-2.0 (or zlib for `libbz2-rs-sys`).
* **Bazel builds.** Each new crate has to be resolvable through `@rules_rs` and appear in
  `MODULE.bazel.lock`, and its feature flags have to match between Cargo and Bazel.
* **Byte-identical artifacts.** The guardrail of this milestone. Anything that writes bytes which
  are compared with Bazel (jars from `singlejar`/`ijar`, zip outputs, digests, remote-cache
  payloads) cannot change encoder.

## Findings per area

1. **Zip writer, `jar.rs`, `ijar.rs`, `singlejar.rs`: keep custom.** These are ports of Bazel's own
   zip library and exist precisely to reproduce its bytes. No crate promises that.
2. **deflate/gzip decode: good candidate.** `flate2` would delete roughly 0.7k lines
   (`inflate`, `gunzip` in `archive.rs` and `deflate.rs`) with low risk, provided the gzip header
   fields we use are read through `GzDecoder::header`. The Bazel-specific timestamp and error
   handling stays in `archive.rs`. Deflate64 needs `deflate64` or the `zip` crate.
3. **deflate/gzip encode: candidate where bytes are not compared.** The profile writer and the
   HTTP cache upload path do not need Bazel-identical bytes. Switching them to `flate2` improves
   compression, but the profile file would no longer be byte-stable across versions, so it needs a
   test update and a one-line note.
4. **bzip2: good candidate.** A leaf codec with a clear byte-stream interface and an existing test
   corpus.
5. **XZ, LZMA, 7z: keep custom for now.** The custom code implements BCJ/delta filters and
   commons-compress's symlink and attribute behaviour. `lzma-rs` does not cover the filters;
   `lzma-rust2` / `sevenz-rust2` might, but only an experiment that runs the existing archive
   corpus against them can show it.
6. **tar and zip extraction: keep the extraction layer, consider swapping header parsing.** The
   value in `archive.rs` is the Bazel-specific layer (prefix stripping, symlink-escape rules, error
   text, permission and mtime handling), not the format parsing. A swap would keep that layer and
   replace only the parser, which saves little code and carries the most behavioural risk.

## Recommendation

* Keep custom: zip writer and jar tools, XZ/LZMA/7z decoders, the extraction layer.
* Follow-up swaps, each a small PR that deletes custom code and keeps the existing tests
  unchanged: (a) `flate2` for inflate/gunzip decode (plus `deflate64` for `inflate64`),
  (b) a pure-Rust bzip2 decoder for `bz2.rs`.
* Revisit `lzma-rust2` / `sevenz-rust2` once there is an archive corpus that exercises the BCJ,
  delta and symlink cases, so the swap is provable.
* Before any swap: confirm the crate resolves under `@rules_rs`, record the binary-size and
  compile-time delta, and run `cargo-deny` once #342 adds it.

## Follow-up results (after trying the swaps)

* **zel-util deflate/gzip decode: done (#674).** `miniz_oxide` replaces the custom inflate.
  A differential run of old against new over about 2,700 valid streams produced identical output
  and identical consumed-byte counts. The streams were `gzip -1/-6/-9` output and our own compressor.
* **bzip2 (`zel-bzlmod/src/codecs/bz2.rs`): not swapped.** The decoder emulates commons-compress
  behaviour that the Bazel-parity tests depend on, and the crates do not expose it:
  * `archive.rs` maps individual internal errors to commons-compress messages, for example
    "Ran out of selectors during run" to "Unexpected end of stream" and "Huffman length out of
    range" to "Corrupted input, zvec value negative". libbz2 and the pure-Rust ports report
    every malformed stream as one generic data error, so these messages cannot be reproduced.
  * Bad block CRCs must emit the block's bytes before failing, and `tar_stream_or_error` reads
    that partial output to decide what Bazel's tar reader would have seen. Whole-block output
    ordering in libbz2 is not the same contract.
  Swapping would be provable for valid input but would regress error parity, so it stays custom.
* **zel-bzlmod `inflate`/`inflate64`: not swapped.** The same engine serves Deflate and Deflate64,
  `inflate_limit` enforces Bazel's size limit, and `archive.rs` maps its error strings. Only the
  Deflate half could move to `miniz_oxide`, which would leave two decoders instead of one.
