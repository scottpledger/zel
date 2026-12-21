# Fuzzing

`cargo-fuzz` targets for parsers of untrusted input (see #350). Needs nightly.

    cargo install cargo-fuzz --locked
    cd fuzz && cargo +nightly fuzz run archive_extract -- -max_len=65536 -rss_limit_mb=2048

| Target | Covers |
| --- | --- |
| `archive_extract` | zip, tar(.gz/.xz/.zst/.bz2), gz, xz, zst, bz2, ar/deb, 7z extraction; asserts nothing is written outside the destination |
| `codecs` | inflate/inflate64, gzip, xz, bzip2, zstd decoders |
| `netrc` | netrc parser |

CI runs these weekly (`.github/workflows/fuzz.yml`), not on every PR. Further targets
(HTTP/2 + HPACK, protobuf, WASM, Starlark parser, Java regex) follow in later PRs.
