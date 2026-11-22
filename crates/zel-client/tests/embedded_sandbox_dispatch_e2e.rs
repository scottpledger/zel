//! End-to-end tests for self-contained multi-call dispatch of `linux-sandbox` and
//! `process-wrapper` inside the single `zel` binary.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn zel_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_zel"))
}

fn local_registry() -> PathBuf {
    static REG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    REG.get_or_init(|| {
        let root = env!("CARGO_MANIFEST_DIR")
            .strip_suffix("/crates/zel-client")
            .expect("CARGO_MANIFEST_DIR ends with /crates/zel-client");
        let dir =
            std::env::temp_dir().join(format!("zel-dispatch-registry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Command::new("python3")
            .arg(format!("{root}/scripts/make_vendored_registry.py"))
            .arg(&dir)
            .status()
            .expect("python3 is required to build the local test registry");
        assert!(st.success());
        dir
    })
    .clone()
}

fn tmp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("zel-dispatch-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

fn run_zel(
    exe: &Path,
    ws: &Path,
    ob: &Path,
    home: &Path,
    startup: &[&str],
    args: &[&str],
) -> (i32, String) {
    let mut cmd = Command::new(exe);
    for var in [
        "USE_ZEL_VERSION",
        "USE_BAZEL_VERSION",
        "USE_ZEL_FALLBACK_VERSION",
        "USE_BAZEL_FALLBACK_VERSION",
        "ZEL_SKIP_WRAPPER",
        "BAZELISK_SKIP_WRAPPER",
        "ZEL_WRAPPER",
        "BAZEL_WRAPPER",
        "ZEL_HOME",
        "BAZELISK_HOME",
        "ZEL_BASE_URL",
        "BAZELISK_BASE_URL",
        "ZEL_NO_DOWNLOAD",
        "BAZELISK_NO_DOWNLOAD",
        "ZEL_VERIFY_SHA256",
        "BAZELISK_VERIFY_SHA256",
        "ZEL_PRODUCT_PREFIX",
        "ZEL_EMBED_LABEL",
        "BAZEL_EMBED_LABEL",
        "ZEL_LINUX_SANDBOX",
        "ZEL_PROCESS_WRAPPER",
        "XDG_CACHE_HOME",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("HOME", home);
    cmd.env("ZEL_NO_DOWNLOAD", "1");
    cmd.current_dir(ws)
        .arg(format!("--output_base={}", ob.display()))
        .args(startup)
        .args(args);
    if matches!(
        args.first().copied(),
        Some("build" | "test" | "run" | "coverage" | "query" | "cquery" | "aquery" | "fetch")
    ) {
        cmd.arg(format!("--registry=file://{}", local_registry().display()));
    }
    let out = cmd.output().expect("spawn zel");
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), combined)
}

#[test]
fn zel_multicall_dispatches_process_wrapper_via_argv0_symlink() {
    let dir = tmp_dir("pw");
    let zel = zel_bin();

    for name in ["process-wrapper", "zel-process-wrapper"] {
        let link = dir.join(name);
        std::os::unix::fs::symlink(&zel, &link).unwrap();

        let stats = dir.join(format!("{name}.stats.pb"));
        let stdout_file = dir.join(format!("{name}.out"));
        let started = Instant::now();
        let out = Command::new(&link)
            .args([
                "-s",
                stats.to_str().unwrap(),
                "-o",
                stdout_file.to_str().unwrap(),
                "--",
                "/bin/sh",
                "-c",
                "(sleep 30 >/dev/null 2>&1 &) ; echo hello_from_pw ; exit 0",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{name} failed: {:?} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&stdout_file).unwrap(),
            "hello_from_pw\n"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(stats.exists());
        let decoded = zel_sandbox::process_wrapper::ResourceUsage::decode_execution_statistics(
            &std::fs::read(&stats).unwrap(),
        );
        assert!(
            decoded.is_ok(),
            "stats protobuf must decode cleanly: {decoded:?}"
        );

        // Exit code propagation.
        let nz = Command::new(&link)
            .args(["--", "/bin/sh", "-c", "exit 7"])
            .output()
            .unwrap();
        assert_eq!(nz.status.code(), Some(7));

        // Usage error must come from process-wrapper (not Zel CLI).
        let usage = Command::new(&link).output().unwrap();
        assert_eq!(usage.status.code(), Some(1));
        let err = String::from_utf8_lossy(&usage.stderr);
        assert!(err.contains("Usage:"), "{err}");
    }

    // Graceful SIGTERM (-g) re-raises SIGTERM when dispatched via `zel`.
    let link = dir.join("process-wrapper");
    let ready = dir.join("ready");
    let mut child = Command::new(&link)
        .args([
            "-g",
            "-k",
            "5",
            "--",
            "/bin/sh",
            "-c",
            &format!(
                "trap 'exit 0' TERM; echo ok > {}; while :; do sleep 0.05; done",
                ready.display()
            ),
        ])
        .spawn()
        .unwrap();
    let wait_ready = Instant::now();
    while !ready.exists() && wait_ready.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready.exists());
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe {
        let _ = kill(child.id() as i32, 15);
    }
    let st = child.wait().unwrap();
    assert_eq!(st.signal(), Some(15), "expected SIGTERM: {st:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn zel_multicall_dispatches_linux_sandbox_via_argv0_symlink() {
    let dir = tmp_dir("ls");
    let zel = zel_bin();
    let work = dir.join("work");
    let ro_dir = dir.join("ro_dir");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&ro_dir).unwrap();

    let host_supports_userns = Command::new("unshare")
        .args(["-Urpf", "/bin/true"])
        .status()
        .is_ok_and(|s| s.success());

    for name in ["linux-sandbox", "zel-linux-sandbox"] {
        let link = dir.join(name);
        std::os::unix::fs::symlink(&zel, &link).unwrap();

        // Usage error must come from linux-sandbox (not Zel CLI).
        let usage = Command::new(&link).output().unwrap();
        assert_eq!(usage.status.code(), Some(1));
        let err = String::from_utf8_lossy(&usage.stderr);
        assert!(err.contains("Usage:"), "{err}");

        if let Err(probe_err) =
            zel_sandbox::linux::probe_linux_sandbox(link.to_str().unwrap(), Some(&dir), 5)
        {
            assert!(
                !host_supports_userns,
                "host supports unprivileged userns, so probe via {name} must succeed, got: {probe_err}"
            );
            continue;
        }

        let out_file = dir.join(format!("{name}.stdout"));
        let stats_file = dir.join(format!("{name}.stats.pb"));
        let ro_probe = ro_dir.join(format!("{name}.forbidden"));
        let st = Command::new(&link)
            .args([
                "-W",
                work.to_str().unwrap(),
                "-T",
                "10",
                "-t",
                "2",
                "-l",
                out_file.to_str().unwrap(),
                "-S",
                stats_file.to_str().unwrap(),
                "-H",
                "-N",
                "-U",
                "--",
                "/bin/sh",
                "-c",
                &format!(
                    "echo host=$(hostname) uid=$(id -u); echo bad > {} 2>/dev/null || echo ro_enforced",
                    ro_probe.display()
                ),
            ])
            .status()
            .unwrap();
        assert!(st.success(), "{name} failed: {st:?}");
        let captured = std::fs::read_to_string(&out_file).unwrap();
        assert!(captured.contains("host=localhost"), "{captured}");
        assert!(captured.contains("uid=65534"), "{captured}");
        assert!(captured.contains("ro_enforced"), "{captured}");
        assert!(
            !ro_probe.exists(),
            "sandbox must block writes outside -W/-w"
        );
        assert!(stats_file.exists());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn standalone_single_file_zel_build_uses_embedded_sandbox_dispatch() {
    let root = tmp_dir("standalone-build");
    let bin_dir = root.join("standalone_bin");
    let ws = root.join("ws");
    let ob = root.join("ob");
    let home = root.join("empty_home");
    let forbidden_dir = root.join("host_forbidden");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(ws.join("pkg")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&forbidden_dir).unwrap();

    // Copy ONLY the `zel` binary into an isolated directory with no sibling sandbox tools and an
    // empty HOME (no `~/.cache/bazel`).
    let standalone_zel = bin_dir.join("zel");
    std::fs::copy(zel_bin(), &standalone_zel).unwrap();
    std::fs::set_permissions(&standalone_zel, std::fs::Permissions::from_mode(0o755)).unwrap();
    let standalone_zel_canon = std::fs::canonicalize(&standalone_zel).unwrap();

    let forbidden_file = forbidden_dir.join("escaped.txt");
    std::fs::write(ws.join("MODULE.bazel"), "module(name = \"dispatch_e2e\")\n").unwrap();
    std::fs::write(ws.join("pkg/in.txt"), "hello_sandbox\n").unwrap();
    std::fs::write(
        ws.join("pkg/BUILD"),
        format!(
            r#"
genrule(
    name = "check_ro",
    srcs = ["in.txt"],
    outs = ["check_ro.out"],
    cmd = "cat $(location in.txt) > $@; (echo escaped > {forbidden} 2>/dev/null && echo WROTE >> $@) || echo BLOCKED >> $@",
)
genrule(
    name = "check_pw",
    srcs = ["in.txt"],
    outs = ["check_pw.out"],
    cmd = "cat $(location in.txt) > $@",
)
genrule(
    name = "fail_dbg",
    outs = ["fail_dbg.out"],
    cmd = "echo boom >&2; exit 2",
)
"#,
            forbidden = forbidden_file.display()
        ),
    )
    .unwrap();

    // Run in daemon mode (default) and verify embedded sandbox tool symlinks are created inside
    // `<output_base>/install/`.
    let (code, out) = run_zel(
        &standalone_zel,
        &ws,
        &ob,
        &home,
        &[],
        &["build", "//pkg:check_ro"],
    );
    assert_eq!(code, 0, "zel build failed:\n{out}");

    let install_ls = ob.join("install/linux-sandbox");
    let install_pw = ob.join("install/process-wrapper");
    assert_eq!(
        std::fs::read_link(&install_ls).unwrap(),
        standalone_zel_canon,
        "install/linux-sandbox must symlink to the standalone zel binary"
    );
    assert_eq!(
        std::fs::read_link(&install_pw).unwrap(),
        standalone_zel_canon,
        "install/process-wrapper must symlink to the standalone zel binary"
    );

    #[cfg(target_os = "linux")]
    {
        let host_supports_userns = Command::new("unshare")
            .args(["-Urpf", "/bin/true"])
            .status()
            .is_ok_and(|s| s.success());
        if host_supports_userns {
            assert!(
                out.contains("linux-sandbox"),
                "expected linux-sandbox to be used on Linux with userns support:\n{out}"
            );
            let result_text =
                std::fs::read_to_string(ws.join("bazel-bin/pkg/check_ro.out")).unwrap();
            assert_eq!(
                result_text, "hello_sandbox\nBLOCKED\n",
                "linux-sandbox must prevent writes to host paths outside the sandbox"
            );
            assert!(
                !forbidden_file.exists(),
                "forbidden host file must not have been created"
            );

            // Verify `--sandbox_debug` prints the clean `install/linux-sandbox` invocation and
            // retains the sandbox root until a non-debug build cleans it.
            let (fail_code, dbg_out) = run_zel(
                &standalone_zel,
                &ws,
                &ob,
                &home,
                &[],
                &["build", "//pkg:fail_dbg", "--sandbox_debug"],
            );
            assert_eq!(fail_code, 1, "{dbg_out}");
            assert!(
                dbg_out.contains("install/linux-sandbox"),
                "expected --sandbox_debug to reference install/linux-sandbox:\n{dbg_out}"
            );
            assert!(ob.join("sandbox/linux-sandbox").exists());
        }
    }

    // Verify `processwrapper-sandbox` also works cleanly via embedded `install/process-wrapper`
    // in `--batch` mode (and cleans up prior debug sandboxes).
    let (pw_code, pw_out) = run_zel(
        &standalone_zel,
        &ws,
        &ob,
        &home,
        &["--batch"],
        &[
            "build",
            "//pkg:check_pw",
            "--spawn_strategy=processwrapper-sandbox",
            "--nosandbox_debug",
        ],
    );
    assert_eq!(pw_code, 0, "processwrapper-sandbox build failed:\n{pw_out}");
    assert!(
        pw_out.contains("processwrapper-sandbox"),
        "expected processwrapper-sandbox strategy:\n{pw_out}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("bazel-bin/pkg/check_pw.out")).unwrap(),
        "hello_sandbox\n"
    );

    let _ = run_zel(&standalone_zel, &ws, &ob, &home, &[], &["shutdown"]);
    let _ = std::fs::remove_dir_all(&root);
}
