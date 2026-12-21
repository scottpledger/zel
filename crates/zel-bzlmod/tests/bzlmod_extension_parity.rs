use std::collections::BTreeMap;
use std::sync::Arc;
use zel_bzlmod::netrc::{resolve_auth_headers, resolve_netrc_headers};
use zel_bzlmod::resolve::{resolve, CheckMode, ResolveOptions};
use zel_bzlmod::rt::{ExternalOptions, Rt};

#[test]
fn single_version_override_patches_registry_module_and_invalidates_warm_resolution() {
    let root = std::env::temp_dir().join(format!("zel-svo-module-{}", std::process::id()));
    let ws = root.join("ws");
    let reg = root.join("reg");
    let write = |path: &std::path::Path, content: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write(&reg.join("bazel_registry.json"), "{}");
    let tools = zel_bzlmod::module_file::eval_module_file(
        std::str::from_utf8(zel_bazel_tools::read("MODULE.bazel").unwrap()).unwrap(),
        zel_bzlmod::module_file::ModuleFileOptions {
            key: zel_bzlmod::model::ModuleKey::new(
                "bazel_tools",
                zel_bzlmod::version::Version::empty(),
            ),
            ignore_dev_deps: true,
            isolated_extension_usages: false,
            single_package_toolchain_binding: false,
            registry_url: None,
            file_name: "<bazel_tools>/MODULE.bazel".into(),
            include_reader: None,
            builtin_modules: zel_bzlmod::resolve::builtin_modules(),
        },
    )
    .unwrap();
    for (_, key) in tools.module.deps {
        let dir = reg.join(format!("modules/{}/{}", key.name, key.version));
        write(
            &dir.join("MODULE.bazel"),
            &format!("module(name='{}', version='{}')\n", key.name, key.version),
        );
        write(
            &dir.join("source.json"),
            r#"{"type":"local_path","path":"/nonexistent"}"#,
        );
    }
    for name in ["a", "b", "c"] {
        let dir = reg.join(format!("modules/{name}/1.0"));
        let body = if name == "a" {
            "bazel_dep(name='missing', version='1.0')\n".to_string()
        } else {
            format!("register_toolchains('//:{name}_toolchain')\n")
        };
        write(
            &dir.join("MODULE.bazel"),
            &format!("module(name='{name}', version='1.0')\n{body}"),
        );
        write(
            &dir.join("source.json"),
            r#"{"type":"local_path","path":"/nonexistent"}"#,
        );
    }
    write(
        &ws.join("MODULE.bazel"),
        "module(name='root')\nbazel_dep(name='a', version='1.0')\nsingle_version_override(module_name='a', patches=['//patches:first.patch', '//patches:second.patch'], patch_strip=1)\n",
    );
    write(&ws.join("patches/BUILD.bazel"), "");
    write(
        &ws.join("patches/first.patch"),
        "--- a/MODULE.bazel\n+++ b/MODULE.bazel\n@@ -2 +2 @@\n-bazel_dep(name='missing', version='1.0')\n+bazel_dep(name='intermediate', version='1.0')\n--- a/src.cc\n+++ b/src.cc\n@@ -1 +1 @@\n-old source\n+new source\n",
    );
    let second = |dep: &str| {
        format!("--- a/MODULE.bazel\n+++ b/MODULE.bazel\n@@ -2 +2 @@\n-bazel_dep(name='intermediate', version='1.0')\n+bazel_dep(name='{dep}', version='1.0')\n")
    };
    write(&ws.join("patches/second.patch"), &second("b"));
    let mut opts = ResolveOptions::new(&ws);
    opts.registries = vec![zel_bzlmod::file_url_for_path(&reg)];
    let graph = resolve(&opts).unwrap();
    assert!(graph.dep_graph.keys.iter().any(|k| k.name == "b"));
    assert!(!graph.dep_graph.keys.iter().any(|k| k.name == "missing"));
    assert!(graph
        .root_module_file_paths
        .contains(&ws.join("patches/second.patch")));
    assert_eq!(
        std::fs::read_to_string(reg.join("modules/a/1.0/MODULE.bazel")).unwrap(),
        "module(name='a', version='1.0')\nbazel_dep(name='missing', version='1.0')\n"
    );

    let resolver = zel_bzlmod::resolver::CommandResolver::new();
    let args = vec![
        format!("--registry={}", zel_bzlmod::file_url_for_path(&reg)),
        "--lockfile_mode=off".into(),
    ];
    let ob = root.join("ob");
    resolver.install_for_command("build", &args, &ws, &ob);
    assert!(resolver
        .registrations()
        .unwrap()
        .toolchains
        .contains(&"@@b+//:b_toolchain".into()));
    resolver.finish();
    resolver.install_for_command("build", &args, &ws, &ob);
    assert!(!resolver.was_invalidated_this_command());
    resolver.finish();
    write(&ws.join("patches/second.patch"), &second("c"));
    resolver.install_for_command("build", &args, &ws, &ob);
    assert!(resolver.was_invalidated_this_command());
    let toolchains = resolver.registrations().unwrap().toolchains;
    assert!(toolchains.contains(&"@@c+//:c_toolchain".into()));
    assert!(!toolchains.contains(&"@@b+//:b_toolchain".into()));
    resolver.finish();

    write(
        &ws.join("patches/second.patch"),
        "--- a/MODULE.bazel\n+++ b/MODULE.bazel\n@@ -2 +2 @@\n-this line does not exist\n+invalid\n",
    );
    let error = resolve(&opts).unwrap_err().message;
    assert!(
        error.contains("Error applying patch @@//patches:second.patch"),
        "{error}"
    );
    assert!(
        error.contains("error applying change near line 2"),
        "{error}"
    );
    std::fs::remove_file(ws.join("patches/second.patch")).unwrap();
    let error = resolve(&opts).unwrap_err().message;
    assert!(
        error.contains("Cannot read patch @@//patches:second.patch"),
        "{error}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn non_root_module_extension_labels_bind_to_own_repo_and_rule_allowed_at_load() {
    let root = std::env::temp_dir().join(format!("zel-bzlmod-ext-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let ws = root.join("ws");
    let dep = root.join("dep");
    let reg = root.join("reg");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(dep.join("incredible")).unwrap();
    let manifest_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let script = manifest_root.join("scripts/make_vendored_registry.py");
    let ok = ["python3", "python"].iter().any(|py| {
        std::process::Command::new(py)
            .arg(&script)
            .arg(&reg)
            .status()
            .is_ok_and(|s| s.success())
    });
    assert!(
        ok,
        "python3 or python is required to build vendored test registry"
    );
    std::fs::create_dir_all(reg.join("modules/dep/1.0")).unwrap();

    std::fs::write(
        ws.join("MODULE.bazel"),
        "module(name = \"root\")\nbazel_dep(name = \"dep\", version = \"1.0\")\n",
    )
    .unwrap();
    std::fs::write(
        dep.join("MODULE.bazel"),
        "module(name = \"dep\", version = \"1.0\")\next = use_extension(\"//:defs.bzl\", \"myext\")\next2 = use_extension(\"//incredible:conflict.bzl\", \"myext2\")\nuse_repo(ext, \"r1\")\nuse_repo(ext2, \"r2\")\n",
    )
    .unwrap();
    std::fs::write(dep.join("BUILD"), "").unwrap();
    std::fs::write(
        dep.join("defs.bzl"),
        "my_rule = rule(implementation = lambda ctx: [])\ndef init_rule():\n    my_rule(name = 'x')\ndef _ext(ctx):\n    init_rule()\nmyext = module_extension(implementation = _ext)\n",
    )
    .unwrap();
    std::fs::write(
        dep.join("incredible/conflict.bzl"),
        "def _ext(ctx): pass\nmyext2 = module_extension(implementation = _ext)\n",
    )
    .unwrap();

    std::fs::write(
        reg.join("modules/dep/1.0/MODULE.bazel"),
        "module(name = \"dep\", version = \"1.0\")\next = use_extension(\"//:defs.bzl\", \"myext\")\next2 = use_extension(\"//incredible:conflict.bzl\", \"myext2\")\nuse_repo(ext, \"r1\")\nuse_repo(ext2, \"r2\")\n",
    )
    .unwrap();
    std::fs::write(
        reg.join("modules/dep/1.0/source.json"),
        format!(
            "{{\"type\": \"local_path\", \"path\": \"{}\"}}",
            dep.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    let dep_path = dep;
    let mut opts = ResolveOptions::new(ws.clone());
    opts.registries = vec![zel_bzlmod::file_url_for_path(&reg)];
    opts.check_direct_dependencies = CheckMode::Off;
    opts.bazel_compatibility_mode = CheckMode::Off;
    opts.repo_fetcher = Some(Arc::new(move |_, _| Ok(dep_path.clone())));
    let graph = resolve(&opts).unwrap();
    let ids: Vec<(String, String)> = graph
        .extension_usages
        .iter()
        .map(|(id, _, _)| (id.bzl_file.clone(), id.name.clone()))
        .collect();
    assert!(
        ids.iter()
            .any(|(f, n)| f == "@@dep+//:defs.bzl" && n == "myext"),
        "{ids:?}"
    );
    assert!(
        ids.iter()
            .any(|(f, n)| f == "@@dep+//incredible:conflict.bzl" && n == "myext2"),
        "{ids:?}"
    );

    // `rule()` is allowed when loading defs.bzl, and errors only when invoked inside the extension.
    let ext_id = graph
        .extension_usages
        .iter()
        .find(|(id, _, _)| id.name == "myext")
        .unwrap()
        .0
        .clone();
    let ext_opts = ExternalOptions {
        output_base: root.join("ob"),
        workspace_root: ws,
        ..Default::default()
    };
    let rt = Rt::new(ext_opts, Arc::new(graph));
    let err = rt.eval_extension(&ext_id).unwrap_err();
    assert!(
        err.contains("a rule can only be instantiated while evaluating a BUILD file or a legacy or symbolic macro"),
        "{err}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn netrc_and_credential_helper_auth_headers() {
    if std::env::var_os("ZEL_NETRC_AUTH_CHILD").is_some() {
        let empty_env = BTreeMap::new();
        let from_proc_netrc =
            resolve_netrc_headers("https://example.com/modules/a/1.0/MODULE.bazel", &empty_env);
        let from_proc_auth = resolve_auth_headers(
            "https://example.com/modules/a/1.0/MODULE.bazel",
            &[],
            &empty_env,
        )
        .unwrap();
        assert!(from_proc_netrc.is_empty(), "{from_proc_netrc:?}");
        assert!(from_proc_auth.is_empty(), "{from_proc_auth:?}");
        println!("ZEL_NETRC_AUTH_CHILD_OK");
        return;
    }

    let dir = std::env::temp_dir().join(format!("zel-netrc-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let netrc = dir.join(".netrc");
    std::fs::write(&netrc, "machine example.com login foo password bar\n").unwrap();

    // Server process NETRC/HOME/USERPROFILE must be ignored when absent from `client_env`;
    // verify in an isolated child process so the multi-threaded test runner's env stays untouched.
    let child_out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "netrc_and_credential_helper_auth_headers",
            "--nocapture",
        ])
        .env_remove("TESTBRIDGE_TEST_ONLY")
        .env("ZEL_NETRC_AUTH_CHILD", "1")
        .env("NETRC", &netrc)
        .env("HOME", &dir)
        .env("USERPROFILE", &dir)
        .output()
        .unwrap();
    let child_stdout = String::from_utf8_lossy(&child_out.stdout);
    let child_stderr = String::from_utf8_lossy(&child_out.stderr);
    assert!(
        child_out.status.success() && child_stdout.contains("ZEL_NETRC_AUTH_CHILD_OK"),
        "isolated auth child failed:\nstdout:\n{child_stdout}\nstderr:\n{child_stderr}"
    );

    let mut env = BTreeMap::new();
    env.insert("NETRC".to_string(), netrc.to_string_lossy().into_owned());

    let hdrs =
        resolve_auth_headers("https://example.com/modules/a/1.0/MODULE.bazel", &[], &env).unwrap();
    assert_eq!(
        hdrs,
        vec![(
            "Authorization".to_string(),
            "Basic Zm9vOmJhcg==".to_string()
        )]
    );

    #[cfg(unix)]
    {
        let helper = dir.join("helper.sh");
        write_executable_script(
            &helper,
            b"#!/bin/sh\necho '{\"headers\":{\"Authorization\":[\"Bearer TOKEN\"]}}'\n",
        );
        let hdrs2 = resolve_auth_headers(
            "https://example.com/modules/a/1.0/MODULE.bazel",
            &[("example.com".to_string(), helper)],
            &env,
        )
        .unwrap();
        assert_eq!(
            hdrs2,
            vec![("Authorization".to_string(), "Bearer TOKEN".to_string())]
        );

        let empty_helper = dir.join("empty_helper.sh");
        write_executable_script(&empty_helper, b"#!/bin/sh\ncat >/dev/null\necho '{}'\n");
        let hdrs_empty = resolve_auth_headers(
            "https://example.com/modules/a/1.0/MODULE.bazel",
            &[("example.com".to_string(), empty_helper)],
            &env,
        )
        .unwrap();
        assert!(
            hdrs_empty.is_empty(),
            "matching helper returning empty headers must not fall back to .netrc: {hdrs_empty:?}"
        );

        let fail_helper = dir.join("fail_helper.sh");
        write_executable_script(
            &fail_helper,
            b"#!/bin/sh\ncat >/dev/null\necho 'denied' >&2\nexit 1\n",
        );
        let err = resolve_auth_headers(
            "https://example.com/modules/a/1.0/MODULE.bazel",
            &[("example.com".to_string(), fail_helper)],
            &env,
        )
        .unwrap_err();
        assert!(err.contains("denied"), "{err}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bzlmod_extension_label_helpers_visibility_and_sibling_layout() {
    let root = std::env::temp_dir().join(format!("zel-bzlmod-lbl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let ws = root.join("ws");
    let helper = root.join("helper");
    let leaf = root.join("leaf");
    let reg = root.join("reg");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&helper).unwrap();
    std::fs::create_dir_all(&leaf).unwrap();
    let manifest_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let st = std::process::Command::new("python3")
        .arg(manifest_root.join("scripts/make_vendored_registry.py"))
        .arg(&reg)
        .status()
        .unwrap();
    assert!(st.success());
    std::fs::create_dir_all(reg.join("modules/helper/1.0")).unwrap();
    std::fs::create_dir_all(reg.join("modules/leaf/2.0")).unwrap();

    let helper_mod = "module(name = \"helper\", version = \"1.0\")\nbazel_dep(name = \"leaf\", version = \"2.0\", repo_name = \"my_leaf\")\n";
    let leaf_mod = "module(name = \"leaf\", version = \"2.0\")\n";
    std::fs::write(helper.join("MODULE.bazel"), helper_mod).unwrap();
    std::fs::write(helper.join("BUILD"), "").unwrap();
    std::fs::write(
        helper.join("blazel_utils.bzl"),
        r#"
def _to_label(repo_name):
    if not repo_name.startswith("@"):
        repo_name = "@" + repo_name
    return Label(repo_name + "//:unused")

def get_canonical_repo_name(apparent_repo_name):
    return _to_label(apparent_repo_name).workspace_name

def get_repo_root(apparent_repo_name):
    return _to_label(apparent_repo_name).workspace_root
"#,
    )
    .unwrap();
    std::fs::write(leaf.join("MODULE.bazel"), leaf_mod).unwrap();
    std::fs::write(leaf.join("BUILD"), "").unwrap();

    std::fs::write(reg.join("modules/helper/1.0/MODULE.bazel"), helper_mod).unwrap();
    std::fs::write(
        reg.join("modules/helper/1.0/source.json"),
        format!(
            "{{\"type\": \"local_path\", \"path\": \"{}\"}}",
            helper.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    std::fs::write(reg.join("modules/leaf/2.0/MODULE.bazel"), leaf_mod).unwrap();
    std::fs::write(
        reg.join("modules/leaf/2.0/source.json"),
        format!(
            "{{\"type\": \"local_path\", \"path\": \"{}\"}}",
            leaf.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    std::fs::write(
        ws.join("MODULE.bazel"),
        "module(name = \"root\")\nbazel_dep(name = \"helper\", version = \"1.0\")\next = use_extension(\"//:ext.bzl\", \"ext\")\nuse_repo(ext, \"generated\")\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "").unwrap();
    std::fs::write(
        ws.join("ext.bzl"),
        r#"
load("@helper//:blazel_utils.bzl", "get_canonical_repo_name", "get_repo_root")

def _repo_impl(rctx):
    rctx.file("BUILD", "")
    rctx.file("info.txt", rctx.attr.info)

_repo = repository_rule(
    implementation = _repo_impl,
    attrs = {"info": attr.string()},
)

def _ext_impl(mctx):
    info = "|".join([
        get_canonical_repo_name("my_leaf"),
        get_repo_root("my_leaf"),
        Label("@helper//:unused").workspace_root,
        Label("//:unused").workspace_root,
    ])
    _repo(name = "generated", info = info)

ext = module_extension(implementation = _ext_impl)
"#,
    )
    .unwrap();

    let mut ropts = ResolveOptions::new(ws.clone());
    ropts.registries = vec![zel_bzlmod::file_url_for_path(&reg)];
    ropts.check_direct_dependencies = CheckMode::Off;
    ropts.bazel_compatibility_mode = CheckMode::Off;
    let graph = Arc::new(resolve(&ropts).unwrap());

    // Default layout: external/<canonical>.
    let ob1 = root.join("ob1");
    let rt1 = Rt::new(
        ExternalOptions {
            output_base: ob1,
            workspace_root: ws.clone(),
            ..Default::default()
        },
        Arc::clone(&graph),
    );
    let gen_dir1 = rt1.fetch_repo("+ext+generated").unwrap();
    assert_eq!(
        std::fs::read_to_string(gen_dir1.join("info.txt")).unwrap(),
        "leaf+|external/leaf+|external/helper+|"
    );

    // Sibling layout: ../<canonical>.
    let ob2 = root.join("ob2");
    let rt2 = Rt::new(
        ExternalOptions {
            output_base: ob2,
            workspace_root: ws.clone(),
            experimental_sibling_repository_layout: true,
            experimental_repo_remote_exec: false,
            ..Default::default()
        },
        Arc::clone(&graph),
    );
    let gen_dir2 = rt2.fetch_repo("+ext+generated").unwrap();
    assert_eq!(
        std::fs::read_to_string(gen_dir2.join("info.txt")).unwrap(),
        "leaf+|../leaf+|../helper+|"
    );

    // Unmapped `platforms` and typo `my_leef` in `helper+` fail with invalid Label error.
    for (expr, want) in [
        (
            "get_canonical_repo_name('platforms')",
            "'workspace_name' is not allowed on invalid Label @@[unknown repo 'platforms' requested from @@helper+]//:unused",
        ),
        (
            "get_repo_root('my_leef')",
            "'workspace_root' is not allowed on invalid Label @@[unknown repo 'my_leef' requested from @@helper+ (did you mean 'my_leaf'?)]//:unused",
        ),
    ] {
        std::fs::write(
            ws.join("ext.bzl"),
            format!(
                "load('@helper//:blazel_utils.bzl', 'get_canonical_repo_name', 'get_repo_root')\ndef _ext_impl(mctx):\n    _ = {expr}\next = module_extension(implementation = _ext_impl)\n"
            ),
        )
        .unwrap();
        let ob_bad = root.join("ob_bad");
        let _ = std::fs::remove_dir_all(&ob_bad);
        let rt_bad = Rt::new(
            ExternalOptions {
                output_base: ob_bad,
                workspace_root: ws.clone(),
                ..Default::default()
            },
            Arc::clone(&graph),
        );
        let ext_id = graph
            .extension_usages
            .iter()
            .find(|(id, _, _)| id.name == "ext")
            .unwrap()
            .0
            .clone();
        let err = rt_bad.eval_extension(&ext_id).unwrap_err();
        assert!(err.contains(want), "for {expr}: {err}");
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
fn write_executable_script(path: &std::path::Path, content: &[u8]) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn concurrent_credential_helper_creation_and_subprocess_spawning() {
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Barrier;

    let dir = std::env::temp_dir().join(format!("zel-netrc-concurrent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let worker_threads = 4usize;
    let forker_threads = 4usize;
    let barrier = Arc::new(Barrier::new(worker_threads + forker_threads));
    let mut handles = Vec::new();

    // Background threads using `pre_exec` force `fork()` + `execve()` (rather than `posix_spawn`),
    // reproducing the exact Linux multi-threaded write-fd inheritance race that triggers `ETXTBSY`.
    for _ in 0..forker_threads {
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let mut cmd = std::process::Command::new("/bin/sh");
                cmd.args(["-c", ":"]);
                // SAFETY: no-op `pre_exec` closure is async-signal-safe; used solely to force `fork()`.
                unsafe {
                    cmd.pre_exec(|| Ok(()));
                }
                let status = cmd.status().unwrap();
                assert!(
                    status.success(),
                    "`/bin/sh -c :` failed under concurrent fork+exec: {status:?} (exit code {:?}, signal {:?})",
                    status.code(),
                    std::os::unix::process::ExitStatusExt::signal(&status),
                );
            }
        }));
    }

    for tid in 0..worker_threads {
        let dir = dir.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let env = BTreeMap::new();
            for iter in 0..20usize {
                let helper = dir.join(format!("helper-{tid}-{iter}.sh"));
                let expected = format!("Bearer TOK_{tid}_{iter}");
                let script = format!(
                    "#!/bin/sh\necho '{{\"headers\":{{\"Authorization\":[\"{expected}\"]}}}}'\n"
                );
                write_executable_script(&helper, script.as_bytes());
                let hdrs = resolve_auth_headers(
                    "https://example.com/modules/a/1.0/MODULE.bazel",
                    &[("example.com".to_string(), helper)],
                    &env,
                )
                .unwrap();
                assert_eq!(hdrs, vec![("Authorization".to_string(), expected)]);
            }
        }));
    }

    for h in handles.drain(forker_threads..) {
        h.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn helper_bzl_loaded_by_module_extension_reads_native_bazel_version() {
    let root = std::env::temp_dir().join(format!("zel-bzlmod-native-ver-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let ws = root.join("ws");
    let ob = root.join("ob");
    std::fs::create_dir_all(ws.join("collectors")).unwrap();

    std::fs::write(
        ws.join("MODULE.bazel"),
        "module(name = \"root\")\next = use_extension(\"//:ext.bzl\", \"ext\")\nuse_repo(ext, \"report\")\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "").unwrap();
    std::fs::write(ws.join("collectors/BUILD"), "").unwrap();
    // Plain helper .bzl (no repository_rule/module_extension): evaluated via zel-packages' PackageLoader.
    std::fs::write(
        ws.join("collectors/bazel.bzl"),
        "TOP = native.bazel_version\ndef _bazel_version():\n    return native.bazel_version\ncollect_version = _bazel_version\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("ext.bzl"),
        r#"
load("//collectors:bazel.bzl", "TOP", "collect_version")

def _repo_impl(rctx):
    rctx.file("BUILD.bazel", "")
    rctx.file("version.txt", TOP + "|" + collect_version() + "|" + str(hasattr(native, "bazel_version")))

_report_repo = repository_rule(implementation = _repo_impl)

def _ext_impl(mctx):
    _report_repo(name = "report")

ext = module_extension(implementation = _ext_impl)
"#,
    )
    .unwrap();

    let mut opts = ResolveOptions::new(ws.clone());
    opts.check_direct_dependencies = CheckMode::Off;
    opts.bazel_compatibility_mode = CheckMode::Off;
    let graph = Arc::new(resolve(&opts).unwrap());

    let rt = Rt::new(
        ExternalOptions {
            output_base: ob,
            workspace_root: ws,
            ..Default::default()
        },
        Arc::clone(&graph),
    );
    let gen_dir = rt.fetch_repo("+ext+report").unwrap();
    let expected = zel_bzlmod::resolve::default_bazel_version();
    assert_eq!(
        std::fs::read_to_string(gen_dir.join("version.txt")).unwrap(),
        format!("{expected}|{expected}|True")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn config_common_toolchain_type_is_available_to_bzl_loaded_by_module_extensions() {
    // rules_rs 0.2.7's `rules_rust_bindgen` extension loads rules_cc `use_cc_toolchain.bzl`,
    // which calls `config_common.toolchain_type(...)` at load time.
    let root = std::env::temp_dir().join(format!("zel-bzlmod-tt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let ws = root.join("ws");
    let reg = root.join("reg");
    std::fs::create_dir_all(&ws).unwrap();
    let manifest_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let st = std::process::Command::new("python3")
        .arg(manifest_root.join("scripts/make_vendored_registry.py"))
        .arg(&reg)
        .status()
        .unwrap();
    assert!(st.success());

    std::fs::write(
        ws.join("MODULE.bazel"),
        "module(name = \"root\")\nbazel_dep(name = \"rules_cc\", version = \"0.2.17\")\next = use_extension(\"//:ext.bzl\", \"ext\")\nuse_repo(ext, \"generated\")\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "").unwrap();
    std::fs::write(
        ws.join("ext.bzl"),
        r#"
load("@rules_cc//cc:find_cc_toolchain.bzl", "use_cc_toolchain")

TT = use_cc_toolchain(mandatory = False)[0]
DEFAULT = use_cc_toolchain()[0]

def _repo_impl(rctx):
    rctx.file("BUILD", "")
    rctx.file("info.txt", rctx.attr.info)

_repo = repository_rule(
    implementation = _repo_impl,
    attrs = {"info": attr.string()},
)

def _ext_impl(mctx):
    info = "|".join([
        str(TT.toolchain_type),
        str(TT.mandatory),
        str(DEFAULT.toolchain_type),
        str(DEFAULT.mandatory),
    ])
    _repo(name = "generated", info = info)

ext = module_extension(implementation = _ext_impl)
"#,
    )
    .unwrap();

    let mut ropts = ResolveOptions::new(ws.clone());
    ropts.registries = vec![zel_bzlmod::file_url_for_path(&reg)];
    ropts.check_direct_dependencies = CheckMode::Off;
    ropts.bazel_compatibility_mode = CheckMode::Off;
    let graph = Arc::new(resolve(&ropts).unwrap());
    let rt = Rt::new(
        ExternalOptions {
            output_base: root.join("ob"),
            workspace_root: ws,
            ..Default::default()
        },
        Arc::clone(&graph),
    );
    let gen_dir = rt.fetch_repo("+ext+generated").unwrap();
    assert_eq!(
        std::fs::read_to_string(gen_dir.join("info.txt")).unwrap(),
        "@@bazel_tools//tools/cpp:toolchain_type|False|@@bazel_tools//tools/cpp:toolchain_type|True"
    );
    let _ = std::fs::remove_dir_all(&root);
}
