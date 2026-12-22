# Evaluation: h2, hyper and tonic for the gRPC, HTTP/2 and HTTP cache clients (#337)

Part of #341. This is a desk evaluation; it adds no dependencies. Crate capabilities below are
from the crates' documented feature sets and should be re-checked against the exact versions when
a swap is actually attempted.

## What we have today

All in `crates/zel-remote/src`:

| Area | File | Size | Notes |
| --- | --- | ---: | --- |
| HPACK (RFC 7541) | `hpack.rs` | 0.6k | Static and dynamic tables, Huffman coding, RFC test vectors. |
| HTTP/2 (RFC 9113) | `http2.rs` | 1.4k | Frame codec, SETTINGS, multiplexing, flow control both ways, PING, GOAWAY, RST_STREAM. Client or server over any `Read`/`Write`. |
| gRPC channel | `grpc.rs` | 2.0k | Connection pool, deadlines, dynamic call credentials, `grpc-status-details-bin`, unary/streaming/bidi calls, Bazel `RemoteRetrier`. |
| Byte transports | `transport.rs` | 2.3k | Plaintext TCP, `rustls` TLS/mTLS (`--tls_*`), Unix sockets, in-memory duplex pipe, `--grpc_tcp_keepalive*`. |
| HTTP cache client | `http_cache.rs` | 1.7k | HTTP/1.1 and HTTPS REST cache mirroring Bazel's `HttpCacheClient`. |
| Credentials | `credentials.rs` | 2.8k | Credential helpers, Google OAuth2 (refresh token and service-account JWT), `.netrc`. |

The whole stack is synchronous and thread-based. TLS is already `rustls`; HTTP downloads in
`zel-bzlmod` and `zel-client` use `ureq`.

## Candidates

| Need | Candidate | Pure Rust | Fit |
| --- | --- | --- | --- |
| HTTP/2 framing, flow control | `h2` | yes | Mature and widely deployed, but async-only (tokio `AsyncRead`/`AsyncWrite`). It does not expose HPACK separately. |
| HTTP client/server | `hyper` + `hyper-util` | yes | Async. Gives HTTP/1.1 and HTTP/2, pooling and keep-alive. |
| gRPC | `tonic` (+ `tower`, `prost`) | yes | Async channel, interceptors, retries via `tower`. Pulls in `h2`, `hyper`, `tokio`, `tower`, `tracing`-adjacent crates. |
| Standalone HPACK | `hpack` | yes | Small, but unmaintained for years; ours is already tested against the RFC vectors. |
| HTTP cache client | `ureq` (already used) | yes | Synchronous, so it matches the current threading model. |
| HTTP cache client | `reqwest` | yes (with `rustls`) | Async by default, blocking wrapper available. Heavier than `ureq`. |
| Google credentials | `gcp_auth`, `oauth2` | yes | Async-first. Would have to reproduce Bazel's 1-second refresh throttle, scopes and error texts. |
| `.netrc` | `netrc` crates | yes | Tiny. Our parser reproduces `URI.getHost()` normalization and column-0 `#` comment handling, which no crate promises. |

## Criteria

* **Pure Rust.** All candidates qualify. Adopting `tokio`, `hyper`, `h2`, `tower` and `tonic` is
  still a large policy shift from a dependency set of about ten external crates, and an equally
  large supply-chain surface (`cargo-deny` / `cargo-vet`, tracked under #342).
* **Platforms and licenses.** All build on Linux, macOS and Windows and are MIT or Apache-2.0.
* **Bazel builds.** Each crate has to resolve through `@rules_rs` and appear in
  `MODULE.bazel.lock`, with matching feature flags in Cargo and Bazel. The async stack adds many
  transitive crates, which makes that lock file and the `@rules_rs` build noticeably larger.
* **Behaviour to keep.** Connection pooling, retries and the circuit breaker (#64), deadlines,
  cancellation, keep-alive and the exact `--grpc_*`/`--tls_*`/`--remote_*` option semantics.
* **Compile time and binary size.** `tonic` + `hyper` + `tokio` is a large increase for a client
  that currently dials a handful of long-lived connections.

## Findings per area

1. **Architecture is the deciding factor.** `h2`, `hyper` and `tonic` are async. Adopting them
   means either an async runtime owned by `zel-remote` behind the existing synchronous API
   (a dedicated runtime handle with `block_on` at the edges), or converting callers. The first
   keeps callers unchanged but runs two concurrency models in one process and makes cancellation
   and thread-affine behaviour harder to reason about. The second is a project-wide rewrite.
2. **`hpack.rs` + `http2.rs` + `grpc.rs`: keep custom for now.** Replacing them with `tonic`
   would delete about 4k lines, but it moves the transport behind an async runtime, adds the
   dependencies above, and has to reproduce `RemoteRetrier`, per-call dynamic credentials,
   `grpc-status-details-bin` handling and the pooled-connection semantics. The in-process fake
   REAPI server (`fake_server.rs`) and the in-memory duplex transport are built on our own
   `Read`/`Write` HTTP/2, so those tests would be rewritten too. The benefit is maintenance
   burden, not behaviour, so the cost does not pay off while the milestone's guardrail is
   byte-identical wire behaviour and artifacts.
3. **`hpack.rs` alone: keep custom.** No maintained standalone HPACK crate exists; `h2` keeps
   its codec private.
4. **`transport.rs`: partly reusable already.** TLS is `rustls`. The Unix socket, keep-alive and
   duplex pieces are thin wrappers over `std` and `rustls` and have no crate to replace them.
5. **`http_cache.rs`: viable swap, synchronous.** `ureq` is already in the workspace and is
   blocking, so it fits the threading model. It would replace the HTTP/1.1 request, response and
   chunked-body code, but the cache client's Bazel-specific parts stay (authentication headers,
   retry rules, `--remote_header`, `--remote_http_cache` URL handling, error texts). Proxy and
   connection-reuse behaviour must be compared against the current code first. Expected saving is
   several hundred lines at moderate risk.
6. **`credentials.rs`: keep custom.** The Google flow, credential-helper scoping and
   `expires` handling mirror Bazel's `authandtls` closely. `gcp_auth`/`oauth2` are async and do
   not promise Bazel's throttle, scopes or error text.

## Recommendation

Outcome of this issue: **keep custom** for HTTP/2, gRPC, HPACK and credentials, with the reasons
in the findings above. One follow-up is worth filing: move `http_cache.rs`'s HTTP/1.1 plumbing to
`ureq`, as its own small PR with the existing `http_cache` tests unchanged. Revisit `tonic` only
if the project decides to adopt an async runtime elsewhere (a decision for #341, not for this
issue).
