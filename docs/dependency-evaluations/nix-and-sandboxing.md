# Evaluation: `nix` crate, hakoniwa and Nix-store sandboxing (#4)

**Decision: keep the direct port of `linux-sandbox` and the `sandbox-exec` runner. Do not adopt
Nix-store sandboxing. Optionally adopt the `nix` crate later as a safer syscall-wrapper layer.**

## Linux (`zel-sandbox/src/linux_sandbox.rs`)

The Rust port follows `linux-sandbox.cc`, `linux-sandbox-options.cc` and `linux-sandbox-pid1.cc`
one to one: option parsing for every `LinuxSandboxCommandLineBuilder` flag, then `unshare`,
`mount`, `pivot_root`/`chroot`, `prctl`, the loopback bring-up, the hermetic `/dev` and the pid1
reaper loop, via a small `extern "C"` block over libc. It is the only place where the exact
Bazel flag semantics, `stats.out` (`ExecutionStatistics`) and the `--sandbox_debug` shell
commands are produced.

| Option | Compatible with every flag and `stats.out`? | Notes |
| --- | --- | --- |
| Keep the port (current) | yes, by construction | ~30 `unsafe` sites for libc calls, covered by the ASan job added in #350 |
| `nix` crate for the syscalls | yes, same flags and logic | Typed wrappers (`unshare`, `mount`, `prctl`, `pivot_root`) would remove most raw `extern "C"` declarations and `c_int` flag handling. Pure behavior-neutral refactor. Worth doing only as part of the `unsafe` reduction work, one function at a time. Adds one dependency (plus `bitflags`, `cfg-if`) |
| hakoniwa | not demonstrated | A higher-level container runtime with its own policy model (rootfs, mounts, limits). Not verified against its source here; as documented it does not expose Bazel's `-M/-m` bind lists, `-W` working dir, `-T` timeout/`-t` kill delay, `-D` debug or `-S` stats file as such, so the flags would have to be re-implemented on top, and it would own `pivot_root` and mount ordering, where Bazel's order is observable (what is visible at which path) |
| Nix-store sandbox | no | Nix's sandbox isolates *derivation builds* against a store, with fixed layout (`/build`, `/nix/store`) and its own network and filesystem rules. Bazel's contract is different: bind-mount arbitrary input/output paths per action. It also needs the Nix daemon/store on the build machine, which breaks the "single static binary" goal |

Conclusion for Linux: the compatibility target is exactly the code Bazel ships, so replacing it
buys nothing and risks behavior drift. The `nix` crate is the only candidate worth revisiting, as
a mechanical `unsafe`-reduction PR with the existing tests unchanged.

## macOS (`zel-sandbox/src/sandbox.rs`, `/usr/bin/sandbox-exec`)

macOS has no namespaces or `pivot_root`; Bazel uses `sandbox-exec` with a generated SBPL profile,
and zel does the same (`SANDBOX_EXEC`, SBPL string escaping, path canonicalization for
`(subpath ...)` rules). There is nothing to share with the Linux implementation beyond option
parsing and the symlink-tree staging, which already live in common code. Nix on macOS also uses
`sandbox-exec` with its own profile, so it would add a store dependency and a different profile
for no isolation gain. Keep as is.

## Follow-ups worth filing (not part of this evaluation)

- Replace the raw libc `extern "C"` block in `linux_sandbox.rs` with the `nix` crate, per function.
- Keep the ASan CI job (`.github/workflows/verify.yml`) on `zel-sandbox` as the safety net.
