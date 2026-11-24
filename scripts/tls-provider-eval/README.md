# Preliminary TLS provider experiment

This standalone experiment is incomplete; it does not exercise Zel, CAS, gRPC,
cross-target builds, or Bazel. It is not evidence that any provider is safe for
production. Do not select a provider or close the evaluation based on it.

On an Apple M2, macOS 25.5.0, Rust 1.93.1, the release build measured a
loopback HTTP/1.1 download using a ring server and each provider as client.
All negotiated TLS 1.3, AES-128-GCM and X25519. Session resumption was disabled;
the handshake samples followed 10 warmups. Each transfer downloaded 64 MiB
of synthetic bytes, with integrity checked. These are one sequential run and
the transfer numbers are noisy; they are not general performance guarantees.

| Client provider | Handshake median / p95, 100 samples (ms) | Three downloads (MiB/s) |
| --- | --- | --- |
| rustls-rustcrypto 0.0.2-alpha | 0.932 / 1.418 | 111.8, 118.3, 154.5 |
| ring 0.17.14 | 0.242 / 0.272 | 1108.5, 1624.2, 1658.1 |
| aws-lc-rs 1.19.0, non-FIPS | 0.221 / 0.233 | 1770.0, 1746.9, 748.7 |

The server always uses ring, so these results include server, loopback,
buffering, and integrity-check costs rather than isolating client crypto. The
benchmark lockfile captures dependencies separately from Zel's lockfile.

## Reproduce locally

Use OpenSSL 3 and a Rust toolchain compatible with the lockfile. Generate
disposable local keys in a scratch directory, never in the repository. Set
`BENCH_MANIFEST` to the absolute path of this directory's `Cargo.toml`, then:

```sh
mkdir tls-provider-eval-scratch
cd tls-provider-eval-scratch
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout ca-key.pem -out ca.pem -days 2 -subj '/CN=Local benchmark CA'
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout server-key.pem -out server.csr -subj '/CN=localhost'
printf 'subjectAltName=DNS:localhost\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\n' > server.ext
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca-key.pem -CAcreateserial -out server.pem -days 2 -extfile server.ext
openssl x509 -in server.pem -outform DER -out server.der
openssl x509 -in ca.pem -outform DER -out ca.der
openssl pkcs8 -topk8 -nocrypt -in server-key.pem -outform DER -out server-key.der
cargo run --manifest-path "$BENCH_MANIFEST" --release --locked -j 2
```

The CA and server certificates are trusted only by the benchmark client. Never
reuse or commit the generated private keys. Both endpoints bind only to
`127.0.0.1`; no credentials or repository contents are transmitted.
