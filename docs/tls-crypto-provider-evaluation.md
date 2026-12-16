# TLS crypto provider evaluation (issue #59)

Zel uses `rustls` with `rustls-rustcrypto` `0.0.2-alpha` as its `CryptoProvider` (adopted in
#51) in `zel-remote` (`transport::tls_crypto_provider`) and `zel-bzlmod`
(`download::tls_crypto_provider`, also handed to `ureq`). The goal of #51 was a TLS stack that
needs no C compiler, so `cargo` and the hermetic Bazel `@rules_rs` build work on every release
target without a C toolchain. This document evaluates alternatives against that goal.

## Decision

**Keep `rustls-rustcrypto` for now, and revisit on the milestones below.** No provider that is
both audited and C-free exists for all six release targets today. The provider choice stays
behind the two `tls_crypto_provider()` functions, so a later switch is a two-function change plus
the dependency swap.

## Candidates

| Provider | C / asm toolchain | Audit status | All 6 release targets |
| --- | --- | --- | --- |
| `rustls-rustcrypto` 0.0.2-alpha (current) | none | self-described alpha, unaudited | yes |
| `rustls-rustcrypto` 0.1.0-pre.0 (2026-11) | none | pre-release, unaudited | yes (same crates) |
| `rustls-graviola` 0.4.6 | none (Rust + inline asm) | not audited; uses formally verified s2n-bignum asm for P-256/P-384/X25519 | compiles on all 6, but upstream only supports x86_64 and aarch64 with specific CPU features (`aes`, `avx2`, `adx`, `bmi2`, `pclmulqdq` on x86_64; `aes`, `sha2`, `pmull` on aarch64). Older CPUs (e.g. Raspberry Pi 4) are unsupported |
| `ring` 0.17.14 | C compiler plus assembler (`cc`, `build.rs`) | widely deployed; `ring` itself is not formally audited, but is the most battle-tested | yes, with a C toolchain per target |
| `aws-lc-rs` 1.20 | C compiler, often `cmake`/NASM | FIPS-validated lineage (AWS-LC), widely audited | yes, with a heavier toolchain per target |

## Performance

Loopback micro-benchmark (single thread, release build, TLS 1.3, self-signed ECDSA P-256
certificate, 200 full handshakes, 256 MiB bulk transfer in 16 KiB writes), run on a 4-vCPU
2.1 GHz Xeon. Numbers are relative; absolute values vary by machine.

| Provider | Handshake (ms) | Bulk (MiB/s) |
| --- | --- | --- |
| `rustls-rustcrypto` 0.0.2-alpha | ~2.6-3.6 | ~520-560 |
| `rustls-rustcrypto` 0.1.0-pre.0 | ~3.5 | ~850 |
| `rustls-graviola` 0.4.6 | ~0.22 | ~3200 |
| `ring` 0.17.14 | ~1.4 | ~2600 |
| `aws-lc-rs` 1.20 | ~0.6 | ~2200 |

Takeaways: the pure-Rust RustCrypto provider is roughly 4-6x slower than the assembly-backed
providers on bulk transfer and 5-10x slower on handshakes. In practice Zel opens few TLS
connections (long-lived gRPC channels, cached downloads) and a ~500 MiB/s ceiling is above what
typical remote caches serve over a WAN, so it is acceptable today but would show up on a fast
LAN to a CAS. `0.1.0-pre.0` already improves bulk throughput by ~1.6x.

## Build and cross-compilation portability

`cargo check --release --target <t>` of `rustls` plus each provider (no other dependencies)
succeeded for all six targets in `.github/workflows/release.yml`:
`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`,
`aarch64-apple-darwin`, `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`, for both
`rustls-rustcrypto` and `rustls-graviola`. `ring` and `aws-lc-rs` need a working C toolchain for
the target; `ring`'s `build.rs` fails for every non-host target in this container without one,
which is exactly the cross-compilation cost #51 removed. Under Bazel `@rules_rs`, both C-backed
providers would additionally need their `build.rs` outputs and a hermetic C toolchain wired in,
whereas the pure-Rust providers build as ordinary crates (`bazel test //crates/...` needs no
extra toolchain registration).

Graviola's compile success does not imply runtime support: on CPUs without the listed features
it provides only a reduced-assurance fallback, which is a regression risk for a CLI shipped to
arbitrary developer machines and CI runners.

## Upgrade milestones for `rustls-rustcrypto`

1. **Move to `0.1.0-pre.0` or later once the `rustls` 0.23 API surface Zel uses is unchanged**
   (`provider()`, `ClientConfig`/`ServerConfig::builder_with_provider`). Verify with
   `cargo test -p zel-remote -p zel-bzlmod` and `bazel test //crates/...`, and refresh the
   `@crates` lockfile. Gains ~1.6x bulk throughput.
2. **Adopt the first stable (non-pre-release) `rustls-rustcrypto`** and pin it exactly.
3. **Re-run this benchmark when either of these happens, and switch provider if a candidate
   meets all three criteria** (audited or formally verified primitives, no C toolchain, all six
   targets with no CPU-feature gate): a stable `rustls-rustcrypto` is still unaudited, or
   `graviola` drops its CPU-feature requirement or gains an independent audit.
4. **Escape hatch if the TLS throughput matters before then**: gate an optional `ring` or
   `aws-lc-rs` provider behind a non-default Cargo feature for builds that have a C toolchain,
   keeping the default release build C-free.

## Reproducing

The benchmark is a ~70-line loopback harness: an in-memory `rustls` client/server pair driven by
`write_tls`/`read_tls`, parameterised by provider via Cargo features.
