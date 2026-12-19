# Zel Codebase Guide for AI Agents

Welcome to the **Zel** repository — a native Rust implementation of Bazel.

## Building & Testing

* **Fast Cargo Build:** `cargo build --bin zel`
* **Release Build:** `cargo build --release --bin zel`
* **Run All Workspace Tests:** `cargo test --workspace`
* **Run Packaging & Bazelisk Compatibility Test:** `./scripts/zel_compat_test.sh`
* **Bazel Build (`@rules_rs`):** `bazel build //:zel`
* **Bazel Test (`@rules_rs`):** `bazel test //crates/...`

## Iterative Self-Hosting Workflow

When running `zel` against this workspace, always specify an isolated `--output_base`:

```bash
./target/debug/zel --output_base=/tmp/zel-ob build //crates:zel
```

## Repository Structure

All Rust crates live in `crates/zel-*` and are wired into both `Cargo.toml` and `crates/BUILD.bazel`; the crate table in `README.md` must list every workspace member (checked by `scripts/check_parity_docs.sh`).

## Parity docs

`zel_differences.md` is the single living parity document: every known gap links to its GitHub issue. Update it in the same PR as the code change that closes or opens a gap. Do not hard-code line counts or percentages in docs; link to code or to the harness that measures them. `AGENT_NOTES.md` is a historical log, not a source of truth.
