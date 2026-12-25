use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use zel_proto::command_server::RunRequest;
use zel_server::{ServerDirectories, ServerRuntime};
use zel_vfs::{FileSystem, LocalFileSystem, PathFragment};

mod common;

/// Strips Windows verbatim UNC prefixes (`\\?\`) produced by `std::fs::canonicalize` so paths
/// work uniformly in Starlark files, CLI flags, and `cmd.exe`.
fn strip_unc_prefix(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

/// Formats a filesystem path with forward slashes (and no Windows `\\?\` prefix) so it can be
/// safely interpolated into Starlark string literals without invalid backslash escapes.
fn starlark_path(p: &Path) -> String {
    let s = strip_unc_prefix(p.to_path_buf())
        .to_string_lossy()
        .into_owned();
    s.replace('\\', "/")
}

/// Formats an arbitrary string as a properly escaped Starlark double-quoted string literal.
fn starlark_str_lit(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Returns a cross-platform Starlark statement (indented for a 4-space function body) that
/// appends `line` to `path` via `{ctx_var}.execute(...)` and fails loudly on non-zero exit.
fn starlark_append_line_exec(ctx_var: &str, path: &Path, line: &str) -> String {
    #[cfg(windows)]
    {
        let win_path = strip_unc_prefix(path.to_path_buf())
            .to_string_lossy()
            .into_owned();
        // `ctx.rs` passes `raw_arg` when argv[0] == "cmd.exe"; `/s` strips the outer quotes so
        // paths containing spaces work without Rust's `\"` escaping interfering with cmd.exe.
        let cmd_raw = format!("\"echo {line}>>\"{win_path}\"\"");
        format!(
            "_res = {ctx_var}.execute([\"cmd.exe\", \"/d\", \"/s\", \"/c\", {}])\n    if _res.return_code != 0:\n        fail(\"append failed: \" + _res.stderr)",
            starlark_str_lit(&cmd_raw)
        )
    }
    #[cfg(not(windows))]
    {
        let sh_cmd = format!("echo {line} >> '{}'", starlark_path(path));
        format!(
            "_res = {ctx_var}.execute([\"/bin/sh\", \"-c\", {}])\n    if _res.return_code != 0:\n        fail(\"append failed: \" + _res.stderr)",
            starlark_str_lit(&sh_cmd)
        )
    }
}

/// Minimal loopback HTTP server that sleeps before replying, providing deterministic,
/// OS-independent fetch latency in repository rules without relying on `/bin/sh` or `sleep`.
struct SlowHttpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SlowHttpServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                if stop_bg.load(Ordering::SeqCst) || n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (delay_ms, body) = if first_line.contains("/slow250") {
                    (260u64, "hello\n")
                } else {
                    (210u64, "hello2\n")
                };
                std::thread::sleep(Duration::from_millis(delay_ms));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for SlowHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct Ws {
    ws: PathBuf,
    rt: ServerRuntime,
    root: PathBuf,
}

impl Ws {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "zel-srv-elapsed-cache-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let ws_dir = root.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let root = strip_unc_prefix(std::fs::canonicalize(&root).unwrap());
        let ws_dir = root.join("ws");
        std::fs::write(ws_dir.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        std::fs::write(ws_dir.join("BUILD"), "").unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
        let p = |s: &str| PathFragment::create(root.join(s).to_str().unwrap());
        let dirs = ServerDirectories {
            workspace_dir: PathFragment::create(ws_dir.to_str().unwrap()),
            output_base: p("ob"),
            install_base: p("ib"),
            output_user_root: p("ur"),
        };
        Self {
            ws: ws_dir,
            rt: ServerRuntime::new(dirs, fs, 1),
            root,
        }
    }

    /// Simulates a daemon restart: a fresh runtime over the same workspace and output base.
    fn restart(&mut self) {
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
        let p = |s: &str| PathFragment::create(self.root.join(s).to_str().unwrap());
        let dirs = ServerDirectories {
            workspace_dir: PathFragment::create(self.ws.to_str().unwrap()),
            output_base: p("ob"),
            install_base: p("ib"),
            output_user_root: p("ur"),
        };
        self.rt = ServerRuntime::new(dirs, fs, 1);
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.ws.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&p, content).unwrap();
    }

    fn run(&self, argv: &[&str]) -> (i32, String, String) {
        let mut args = vec![argv[0].to_string()];
        if matches!(argv[0], "build" | "query" | "aquery") {
            args.push(format!(
                "--registry={}",
                zel_bzlmod::file_url_for_path(common::local_registry())
            ));
        }
        args.extend(argv[1..].iter().map(std::string::ToString::to_string));
        let arg: Vec<Vec<u8>> = args.into_iter().map(String::into_bytes).collect();
        let req = RunRequest {
            cookie: "c".into(),
            arg,
            client_description: "t".into(),
            ..Default::default()
        };
        let r = self.rt.dispatch_command(&req, "r");
        (
            r.exit_code,
            String::from_utf8_lossy(&r.standard_output).into_owned(),
            String::from_utf8_lossy(&r.standard_error).into_owned(),
        )
    }

    fn bin_dir(&self) -> PathBuf {
        self.root.join(format!(
            "ob/execroot/_main/bazel-out/{}-fastbuild/bin",
            zel_analysis::build_options::auto_host_cpu()
        ))
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn parse_elapsed_secs(stderr: &str) -> Option<f64> {
    for line in stderr.lines() {
        if let Some(rest) = line.strip_prefix("INFO: Elapsed time: ") {
            let num = rest.split('s').next()?;
            return num.trim().parse::<f64>().ok();
        }
    }
    None
}

#[test]
fn elapsed_time_includes_bzlmod_and_loading_not_just_execution() {
    let w = Ws::new("elapsed-full");
    let srv = SlowHttpServer::start();
    w.write(
        "MODULE.bazel",
        r#"
module(name = "w")
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "slow_repo")
"#,
    );
    w.write(
        "ext.bzl",
        &format!(
            r#"
def _repo_impl(rctx):
    rctx.download(
        url = {url},
        output = "data.txt",
        sha256 = "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03",
    )
    rctx.file("BUILD.bazel", 'exports_files(["data.txt"])\n')

_slow_repo = repository_rule(
    implementation = _repo_impl,
    local = True,
)

def _ext_impl(mctx):
    _slow_repo(name = "slow_repo")

ext = module_extension(implementation = _ext_impl)
"#,
            url = starlark_str_lit(&srv.url("/slow250")),
        ),
    );
    w.write(
        "defs.bzl",
        r#"
def _copy_impl(ctx):
    out = ctx.actions.declare_file("out.txt")
    ctx.actions.expand_template(
        template = ctx.file.src,
        output = out,
        substitutions = {},
    )
    return [DefaultInfo(files = depset([out]))]

copy_file = rule(
    implementation = _copy_impl,
    attrs = {"src": attr.label(allow_single_file = True, mandatory = True)},
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load("//:defs.bzl", "copy_file")
copy_file(
    name = "fast",
    src = "@slow_repo//:data.txt",
)
"#,
    );

    let (code, _, err) = w.run(&[
        "build",
        "--lockfile_mode=off",
        "--repository_cache=",
        "//:fast",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        std::fs::read_to_string(w.bin_dir().join("out.txt"))
            .unwrap()
            .trim(),
        "hello"
    );
    let elapsed =
        parse_elapsed_secs(&err).unwrap_or_else(|| panic!("missing INFO: Elapsed time in:\n{err}"));
    assert!(
        elapsed >= 0.20,
        "expected INFO: Elapsed time to include the >=0.25s repo fetch before execution, got {elapsed:.3}s:\n{err}"
    );

    // Target pattern failure should also report real command elapsed time (not hardcoded 0.050s).
    w.write(
        "ext.bzl",
        &format!(
            r#"
def _repo_impl(rctx):
    rctx.download(
        url = {url},
        output = "data.txt",
        sha256 = "167112362adb3b2041c11f7337437872f9d821e57e8c3edd68d87a1d0babd0f5",
    )
    rctx.file("BUILD.bazel", 'exports_files(["data.txt"])\n')

_slow_repo = repository_rule(
    implementation = _repo_impl,
    local = True,
)

def _ext_impl(mctx):
    _slow_repo(name = "slow_repo")

ext = module_extension(implementation = _ext_impl)
"#,
            url = starlark_str_lit(&srv.url("/slow200")),
        ),
    );
    let (code_bad, _, err_bad) = w.run(&[
        "build",
        "--lockfile_mode=off",
        "--repository_cache=",
        "@slow_repo//:missing",
    ]);
    assert_ne!(code_bad, 0);
    let elapsed_bad = parse_elapsed_secs(&err_bad)
        .unwrap_or_else(|| panic!("missing INFO: Elapsed time in:\n{err_bad}"));
    assert!(
        elapsed_bad >= 0.15,
        "expected pattern failure elapsed time to include slow repo fetch (>=0.20s), got {elapsed_bad:.3}s:\n{err_bad}"
    );
}

#[test]
fn warm_build_reuses_bzlmod_and_analysis_and_invalidates_on_changes() {
    let w = Ws::new("warm-cache");
    let fetch_log = w.root.join("fetch_count.log");
    let ext_log = w.root.join("ext_count.log");

    w.write("watched.txt", "v1");
    w.write(
        "MODULE.bazel",
        r#"
module(name = "w")
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "local_data")
"#,
    );
    w.write(
        "ext.bzl",
        &format!(
            r#"
def _repo_impl(rctx):
    {append_fetch}
    val = rctx.read(Label("//:watched.txt")).strip()
    rctx.file("BUILD.bazel", 'exports_files(["val.txt"])\n')
    rctx.file("val.txt", "PREFIX:" + val + "\n")

_local_repo = repository_rule(
    implementation = _repo_impl,
    local = True,
)

def _ext_impl(mctx):
    {append_ext}
    _local_repo(name = "local_data")

ext = module_extension(implementation = _ext_impl)
"#,
            append_fetch = starlark_append_line_exec("rctx", &fetch_log, "fetch"),
            append_ext = starlark_append_line_exec("mctx", &ext_log, "ext"),
        ),
    );
    w.write(
        "defs.bzl",
        r#"
def _emit_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".out")
    inp = ctx.file.src
    ctx.actions.expand_template(
        template = inp,
        output = out,
        substitutions = {"PREFIX:": ctx.attr.tag + ":"},
    )
    return [DefaultInfo(files = depset([out]))]

emit = rule(
    implementation = _emit_impl,
    attrs = {
        "src": attr.label(allow_single_file = True),
        "tag": attr.string(),
    },
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load("//:defs.bzl", "emit")
exports_files(["watched.txt"])
emit(name = "app", src = "@local_data//:val.txt", tag = "t1")
"#,
    );

    let line_count = |p: &PathBuf| -> usize {
        std::fs::read_to_string(p)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };

    // 1. Cold build
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(line_count(&ext_log), 1, "extension should run once cold");
    assert_eq!(
        line_count(&fetch_log),
        1,
        "local repo should fetch once cold"
    );
    assert_eq!(
        std::fs::read_to_string(w.bin_dir().join("app.out"))
            .unwrap()
            .trim(),
        "t1:v1"
    );
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();

    // 2. Warm build immediately after (even inside the 2s racy window)
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        line_count(&ext_log),
        1,
        "warm build must reuse cached module extension"
    );
    assert_eq!(
        line_count(&fetch_log),
        1,
        "warm build must not re-fetch local = True repo when inputs are unchanged"
    );
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "warm build with unchanged inputs must reuse TargetResolver analysis cache"
    );

    // 3. Edit BUILD -> must re-analyze that package (even within racy window) and keep the Bzlmod
    //    cache; only the package and its dependents are forgotten, the resolver is kept (#825).
    w.write(
        "BUILD",
        r#"
load("//:defs.bzl", "emit")
exports_files(["watched.txt"])
emit(name = "app", src = "@local_data//:val.txt", tag = "t2")
"#,
    );
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "//:app"]);
    assert_eq!(code, 0, "{err}");
    let r3 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r2, &r3),
        "editing BUILD must only dirty the edited package, not drop the TargetResolver"
    );
    assert_eq!(
        line_count(&fetch_log),
        1,
        "editing BUILD must not needlessly re-fetch external repo"
    );
    assert_eq!(
        std::fs::read_to_string(w.bin_dir().join("app.out"))
            .unwrap()
            .trim(),
        "t2:v1"
    );

    // 4. Edit BUILD -> run `query` -> run `build`: intervening query must NOT hide the edit
    w.write(
        "BUILD",
        r#"
load("//:defs.bzl", "emit")
exports_files(["watched.txt"])
emit(name = "app", src = "@local_data//:val.txt", tag = "t3")
"#,
    );
    let (qcode, _, qerr) = w.run(&["query", "--lockfile_mode=off", "//:app"]);
    assert_eq!(qcode, 0, "{qerr}");
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        std::fs::read_to_string(w.bin_dir().join("app.out"))
            .unwrap()
            .trim(),
        "t3:v1"
    );

    // 5. Edit watched.txt -> must invalidate the local = True repo AND analysis cache
    w.write("watched.txt", "v2");
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        line_count(&fetch_log),
        2,
        "editing a file watched by a local repo rule must re-fetch it"
    );
    assert_eq!(
        std::fs::read_to_string(w.bin_dir().join("app.out"))
            .unwrap()
            .trim(),
        "t3:v2"
    );

    // 6. Edit defs.bzl -> must invalidate analysis cache
    w.write(
        "defs.bzl",
        r#"
def _emit_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".out")
    inp = ctx.file.src
    ctx.actions.expand_template(
        template = inp,
        output = out,
        substitutions = {"PREFIX:": "bzl2:" + ctx.attr.tag + ":"},
    )
    return [DefaultInfo(files = depset([out]))]

emit = rule(
    implementation = _emit_impl,
    attrs = {
        "src": attr.label(allow_single_file = True),
        "tag": attr.string(),
    },
)
"#,
    );
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        std::fs::read_to_string(w.bin_dir().join("app.out"))
            .unwrap()
            .trim(),
        "bzl2:t3:v2"
    );

    // 7. Change build configuration flags -> must invalidate analysis cache
    let r_before_flag = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "--define=FOO=bar", "//:app"]);
    assert_eq!(code, 0, "{err}");
    let r_after_flag = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        !Arc::ptr_eq(&r_before_flag, &r_after_flag),
        "changing --define must invalidate cached TargetResolver"
    );

    // 8. Edit MODULE.bazel -> must reopen Bzlmod session and invalidate analysis cache
    w.write(
        "MODULE.bazel",
        r#"
module(name = "w", version = "0.0.1")
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "local_data")
"#,
    );
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "--define=FOO=bar", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        line_count(&ext_log),
        2,
        "editing MODULE.bazel must invalidate cached Bzlmod session and re-run extension"
    );
    assert_eq!(
        line_count(&fetch_log),
        3,
        "reopened Bzlmod session must re-fetch local = True repo"
    );

    // 9. --nokeep_state_after_build -> clears both Bzlmod and analysis caches for the next build
    let (code, _, err) = w.run(&[
        "build",
        "--lockfile_mode=off",
        "--define=FOO=bar",
        "--nokeep_state_after_build",
        "//:app",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(w.rt.last_resolver.lock().unwrap().is_none());
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "--define=FOO=bar", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        line_count(&ext_log),
        3,
        "build after --nokeep_state_after_build must reopen Bzlmod session"
    );
    assert_eq!(
        line_count(&fetch_log),
        4,
        "build after --nokeep_state_after_build must re-fetch local = True repo"
    );

    // 10. clean -> clears both Bzlmod and analysis caches
    let (ccode, _, cerr) = w.run(&["clean"]);
    assert_eq!(ccode, 0, "{cerr}");
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "--define=FOO=bar", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        line_count(&ext_log),
        4,
        "build after clean must reopen Bzlmod session"
    );
    assert_eq!(
        line_count(&fetch_log),
        5,
        "build after clean must re-fetch local = True repo"
    );
}

#[test]
fn first_warm_build_after_lockfile_writing_cold_build_reuses_cached_extensions() {
    first_warm_build_after_cold_build_scenario("warm-after-lockfile-write", None);
}

/// A workspace whose checked-in lockfile predates the current lockfile version: the cold build
/// upgrades it, and the first warm build afterwards must still hit the warm cache.
#[test]
fn first_warm_build_after_lockfile_upgrade_reuses_cached_extensions() {
    first_warm_build_after_cold_build_scenario(
        "warm-after-lockfile-upgrade",
        Some(
            "{\n  \"lockFileVersion\": 26,\n  \"registryFileHashes\": {},\n  \"selectedYankedVersions\": {},\n  \"moduleExtensions\": {}\n}\n",
        ),
    );
}

fn first_warm_build_after_cold_build_scenario(name: &str, seed_lockfile: Option<&str>) {
    let w = Ws::new(name);
    if let Some(lock) = seed_lockfile {
        w.write("MODULE.bazel.lock", lock);
    }
    let fetch_log = w.root.join("fetch_count.log");
    let ext_log = w.root.join("ext_count.log");

    w.write("watched.txt", "v1");
    w.write(
        "MODULE.bazel",
        r#"
module(name = "w")
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "local_data")
"#,
    );
    w.write(
        "ext.bzl",
        &format!(
            r#"
def _repo_impl(rctx):
    {append_fetch}
    val = rctx.read(Label("//:watched.txt")).strip()
    rctx.file("BUILD.bazel", 'exports_files(["val.txt"])\n')
    rctx.file("val.txt", "PREFIX:" + val + "\n")

_local_repo = repository_rule(
    implementation = _repo_impl,
    local = True,
)

def _ext_impl(mctx):
    {append_ext}
    _local_repo(name = "local_data")

ext = module_extension(implementation = _ext_impl)
"#,
            append_fetch = starlark_append_line_exec("rctx", &fetch_log, "fetch"),
            append_ext = starlark_append_line_exec("mctx", &ext_log, "ext"),
        ),
    );
    w.write(
        "defs.bzl",
        r#"
def _emit_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".out")
    inp = ctx.file.src
    ctx.actions.expand_template(
        template = inp,
        output = out,
        substitutions = {"PREFIX:": ctx.attr.tag + ":"},
    )
    return [DefaultInfo(files = depset([out]))]

emit = rule(
    implementation = _emit_impl,
    attrs = {
        "src": attr.label(allow_single_file = True),
        "tag": attr.string(),
    },
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load("//:defs.bzl", "emit")
exports_files(["watched.txt"])
emit(name = "app", src = "@local_data//:val.txt", tag = "t1")
"#,
    );

    let line_count = |p: &PathBuf| -> usize {
        std::fs::read_to_string(p)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };

    // 1. Cold build under the default `--lockfile_mode=update` writes MODULE.bazel.lock.
    let (code, _, err) = w.run(&["build", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        w.ws.join("MODULE.bazel.lock").exists(),
        "cold build must write MODULE.bazel.lock: {err}"
    );
    assert_eq!(line_count(&ext_log), 1, "extension should run once cold");
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();

    // 2. The first warm build must not re-evaluate the extension or drop the analysis cache
    //    because of the lockfile the previous command wrote itself.
    let (code, _, err) = w.run(&["build", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !w.rt.repo_resolver.was_invalidated_this_command(),
        "first warm build must reuse the cached Bzlmod session"
    );
    assert_eq!(
        line_count(&ext_log),
        1,
        "first warm build must not re-evaluate module extensions"
    );
    assert_eq!(
        line_count(&fetch_log),
        1,
        "no re-fetch on the first warm build"
    );
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "first warm build must reuse the TargetResolver analysis cache"
    );
}

#[test]
fn warm_reused_resolver_scopes_action_conflicts_to_requested_roots() {
    let w = Ws::new("scoped-conflicts");
    w.write(
        "defs.bzl",
        r#"
def _dup_impl(ctx):
    out = ctx.actions.declare_file("shared.txt")
    ctx.actions.write(output = out, content = ctx.attr.text + "\n")
    return [DefaultInfo(files = depset([out]))]

dup = rule(
    implementation = _dup_impl,
    attrs = {"text": attr.string()},
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load("//:defs.bzl", "dup")
dup(name = "a", text = "from_a")
dup(name = "b", text = "from_b")
"#,
    );

    let (code1, _, err1) = w.run(&["build", "//:a"]);
    assert_eq!(code1, 0, "{err1}");
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();

    // Building //:b separately while reusing TargetResolver must NOT conflict with //:a.
    let (code2, _, err2) = w.run(&["build", "//:b"]);
    assert_eq!(code2, 0, "{err2}");
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&r1, &r2));

    // Building BOTH //:a and //:b together MUST still report the action conflict.
    let (code3, _, err3) = w.run(&["build", "//:a", "//:b"]);
    assert_ne!(code3, 0);
    assert!(
        err3.contains("is generated by these conflicting actions"),
        "{err3}"
    );
}

#[test]
fn warm_cached_action_conflict_check_still_reports_new_conflicts() {
    let w = Ws::new("cached-conflict-check");
    w.write(
        "defs.bzl",
        r#"
def _dup_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.out)
    ctx.actions.write(output = out, content = ctx.attr.text + "\n")
    return [DefaultInfo(files = depset([out]))]

dup = rule(
    implementation = _dup_impl,
    attrs = {"text": attr.string(), "out": attr.string()},
)
"#,
    );
    let build = |c_out: &str| {
        format!(
            "load(\"//:defs.bzl\", \"dup\")\n\
             dup(name = \"a\", text = \"a\", out = \"x.txt\")\n\
             dup(name = \"c\", text = \"c\", out = \"{c_out}\")\n"
        )
    };
    w.write("BUILD", &build("y.txt"));
    // No conflict: the second identical build is served by the cached conflict check.
    for _ in 0..3 {
        let (code, _, err) = w.run(&["build", "//:a", "//:c"]);
        assert_eq!(code, 0, "{err}");
    }
    // A changed target now collides with //:a: the check must run again and fail.
    w.write("BUILD", &build("x.txt"));
    for _ in 0..2 {
        let (code, _, err) = w.run(&["build", "//:a", "//:c"]);
        assert_ne!(code, 0, "stale cached conflict check hid a conflict");
        assert!(
            err.contains("is generated by these conflicting actions"),
            "{err}"
        );
    }
    // A different set of requested targets that avoids the conflict still builds, and asking for
    // both again still reports it.
    let (code, _, err) = w.run(&["build", "//:a"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = w.run(&["build", "//:a", "//:c"]);
    assert_ne!(code, 0);
    assert!(
        err.contains("is generated by these conflicting actions"),
        "{err}"
    );
}

#[test]
fn analysis_config_flags_invalidate_reused_target_resolver() {
    let w = Ws::new("acfg-invalidation");
    w.write(
        "tc.bzl",
        r#"
MyTcInfo = provider(fields = ["tag"])

def _tc_impl(ctx):
    return [platform_common.ToolchainInfo(info = MyTcInfo(tag = ctx.attr.tag))]

my_tc = rule(
    implementation = _tc_impl,
    attrs = {"tag": attr.string(mandatory = True)},
)

def _consumer_impl(ctx):
    tc = ctx.toolchains["//:tc_type"]
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(output = out, content = tc.info.tag + "\n")
    return [DefaultInfo(files = depset([out]))]

consumer = rule(
    implementation = _consumer_impl,
    toolchains = ["//:tc_type"],
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load("//:tc.bzl", "my_tc", "consumer")

toolchain_type(name = "tc_type")

my_tc(name = "impl_a", tag = "from_a")
my_tc(name = "impl_b", tag = "from_b")

toolchain(
    name = "tc_a",
    toolchain_type = ":tc_type",
    toolchain = ":impl_a",
)

toolchain(
    name = "tc_b",
    toolchain_type = ":tc_type",
    toolchain = ":impl_b",
)

platform(name = "exec_a")
platform(name = "exec_b")

consumer(name = "out")
"#,
    );

    let out_file = || {
        let bin =
            w.rt.dirs
                .bazel_bin(zel_analysis::build_options::auto_host_cpu(), "fastbuild");
        std::fs::read_to_string(PathBuf::from(bin.path_string()).join("out.txt")).unwrap()
    };

    // 1. Cold build with --extra_toolchains=//:tc_a
    let (code, _, err) = w.run(&["build", "--extra_toolchains=//:tc_a", "//:out"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out_file().trim(), "from_a");
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();

    // 2. Identical warm build reuses TargetResolver.
    let (code, _, err) = w.run(&["build", "--extra_toolchains=//:tc_a", "//:out"]);
    assert_eq!(code, 0, "{err}");
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "identical --extra_toolchains must reuse resolver"
    );

    // 3. Changing --extra_toolchains MUST invalidate TargetResolver and pick up tc_b.
    let (code, _, err) = w.run(&["build", "--extra_toolchains=//:tc_b", "//:out"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out_file().trim(), "from_b");
    let r3 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        !Arc::ptr_eq(&r2, &r3),
        "changing --extra_toolchains must invalidate resolver"
    );

    // 4. Changing --extra_execution_platforms MUST invalidate TargetResolver.
    let (code, _, err) = w.run(&[
        "build",
        "--extra_toolchains=//:tc_b",
        "--extra_execution_platforms=//:exec_a",
        "//:out",
    ]);
    assert_eq!(code, 0, "{err}");
    let r4 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        !Arc::ptr_eq(&r3, &r4),
        "changing --extra_execution_platforms must invalidate resolver"
    );

    // 5. Identical warm build with --extra_execution_platforms reuses TargetResolver again.
    let (code, _, err) = w.run(&[
        "build",
        "--extra_toolchains=//:tc_b",
        "--extra_execution_platforms=//:exec_a",
        "//:out",
    ]);
    assert_eq!(code, 0, "{err}");
    let r5 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r4, &r5),
        "identical warm build with --extra_execution_platforms must reuse resolver"
    );

    // 6. Switching --extra_execution_platforms to a different platform MUST invalidate.
    let (code, _, err) = w.run(&[
        "build",
        "--extra_toolchains=//:tc_b",
        "--extra_execution_platforms=//:exec_b",
        "//:out",
    ]);
    assert_eq!(code, 0, "{err}");
    let r6 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        !Arc::ptr_eq(&r5, &r6),
        "switching --extra_execution_platforms must invalidate resolver"
    );

    // 7. Toggling --nocheck_visibility MUST invalidate TargetResolver.
    let (code, _, err) = w.run(&[
        "build",
        "--extra_toolchains=//:tc_b",
        "--extra_execution_platforms=//:exec_b",
        "--nocheck_visibility",
        "//:out",
    ]);
    assert_eq!(code, 0, "{err}");
    let r7 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        !Arc::ptr_eq(&r6, &r7),
        "toggling --nocheck_visibility must invalidate resolver"
    );
}

#[test]
fn bzlmod_option_changes_invalidate_cached_session() {
    let w = Ws::new("bzlmod-opts-invalidation");
    let ext_log = w.root.join("ext.log");

    // Two alternative local modules for testing --override_module invalidation.
    let mod_v1 = w.root.join("dep_v1");
    let mod_v2 = w.root.join("dep_v2");
    for (dir, val) in [(&mod_v1, "from_v1"), (&mod_v2, "from_v2")] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("MODULE.bazel"),
            "module(name = \"dep_mod\", version = \"1.0.0\")\n",
        )
        .unwrap();
        std::fs::write(dir.join("val.txt"), format!("{val}\n")).unwrap();
        std::fs::write(dir.join("BUILD"), "exports_files([\"val.txt\"])\n").unwrap();
    }

    w.write(
        "ext.bzl",
        &format!(
            r#"
def _repo_impl(rctx):
    rctx.file("BUILD", 'exports_files(["tag.txt"])\n')
    rctx.file("tag.txt", rctx.attr.tag + "\n")

_repo = repository_rule(
    implementation = _repo_impl,
    attrs = {{"tag": attr.string(mandatory = True)}},
)

def _ext_impl(mctx):
    # Append one line per extension evaluation so tests can detect session reuse vs reopen.
    for mod in mctx.modules:
        pass
    _repo(name = "dev_only_repo", tag = "dev_present")

ext = module_extension(implementation = _ext_impl)

def _counted_impl(rctx):
    {append_run}
    rctx.file("BUILD", 'exports_files(["marker.txt"])\n')
    rctx.file("marker.txt", "ok\n")

counted_repo = repository_rule(implementation = _counted_impl, local = True)

def _counted_ext_impl(mctx):
    counted_repo(name = "counted")

counted_ext = module_extension(implementation = _counted_ext_impl)
"#,
            append_run = starlark_append_line_exec("rctx", &ext_log, "run"),
        ),
    );
    w.write(
        "MODULE.bazel",
        &format!(
            r#"
module(name = "opts_ws", version = "1.0.0")
bazel_dep(name = "dep_mod", version = "1.0.0")
local_path_override(
    module_name = "dep_mod",
    path = {mod_v1},
)
ext = use_extension("//:ext.bzl", "ext", dev_dependency = True)
use_repo(ext, "dev_only_repo")
cext = use_extension("//:ext.bzl", "counted_ext")
use_repo(cext, "counted")
"#,
            mod_v1 = starlark_str_lit(&starlark_path(&mod_v1)),
        ),
    );
    w.write(
        "defs.bzl",
        r#"
def _copy_app_impl(ctx):
    out = ctx.actions.declare_file("app.txt")
    # Reference marker so `@counted` is loaded and fetched.
    _marker = ctx.file.marker
    ctx.actions.expand_template(
        template = ctx.file.src,
        output = out,
        substitutions = {},
    )
    return [DefaultInfo(files = depset([out]))]

copy_app = rule(
    implementation = _copy_app_impl,
    attrs = {
        "src": attr.label(allow_single_file = True, mandatory = True),
        "marker": attr.label(allow_single_file = True, mandatory = True),
    },
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load("//:defs.bzl", "copy_app")
copy_app(
    name = "app",
    src = "@dep_mod//:val.txt",
    marker = "@counted//:marker.txt",
)
"#,
    );

    let line_count = |p: &std::path::Path| -> usize {
        std::fs::read_to_string(p)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };
    let app_out = || {
        let bin =
            w.rt.dirs
                .bazel_bin(zel_analysis::build_options::auto_host_cpu(), "fastbuild");
        std::fs::read_to_string(PathBuf::from(bin.path_string()).join("app.txt")).unwrap()
    };

    // 1. Cold build with --lockfile_mode=off (no MODULE.bazel.lock written).
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(app_out().trim(), "from_v1");
    assert_eq!(line_count(&ext_log), 1);
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();

    // 2. Identical warm build reuses BOTH Bzlmod Session and TargetResolver.
    let (code, _, err) = w.run(&["build", "--lockfile_mode=off", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !w.rt.repo_resolver.was_invalidated_this_command(),
        "identical warm build must reuse cached Bzlmod session"
    );
    assert_eq!(line_count(&ext_log), 1);
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "identical warm build must reuse TargetResolver"
    );

    // 3. Switching --lockfile_mode=off -> --lockfile_mode=error MUST invalidate cached Session
    //    and report the missing/out-of-date lockfile error.
    let (code, _, err) = w.run(&["build", "--lockfile_mode=error", "//:app"]);
    assert!(
        w.rt.repo_resolver.was_invalidated_this_command(),
        "changing --lockfile_mode must invalidate cached Bzlmod session"
    );
    assert_ne!(
        code, 0,
        "expected --lockfile_mode=error failure when lockfile is missing: {err}"
    );
    assert!(
        err.contains("--lockfile_mode=error")
            || err.contains("MODULE.bazel.lock")
            || err.contains("does not exist in the lockfile"),
        "expected lockfile error message, got: {err}"
    );

    // 4. Build with --lockfile_mode=update -> succeeds and caches session.
    let (code, _, err) = w.run(&["build", "--lockfile_mode=update", "//:app"]);
    assert_eq!(code, 0, "{err}");
    let r_upd = w.rt.last_resolver.lock().unwrap().clone().unwrap();

    // Warm repeat with --lockfile_mode=update reuses both Session and TargetResolver.
    let (code, _, err) = w.run(&["build", "--lockfile_mode=update", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !w.rt.repo_resolver.was_invalidated_this_command(),
        "warm --lockfile_mode=update must reuse cached Bzlmod session"
    );
    let r_upd2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&r_upd, &r_upd2));

    // 5. Changing --ignore_dev_dependency MUST invalidate the cached Bzlmod session. The flag
    //    also drops the root module's own `local_path_override` (as in Bazel), so the dep is
    //    pointed at v1 from the command line, which stays in effect.
    let ov_v1_flag = format!("--override_module=dep_mod={}", mod_v1.to_string_lossy());
    let (code, _, err) = w.run(&[
        "build",
        "--lockfile_mode=off",
        "--ignore_dev_dependency",
        &ov_v1_flag,
        "//:app",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(
        w.rt.repo_resolver.was_invalidated_this_command(),
        "enabling --ignore_dev_dependency must invalidate cached Bzlmod session"
    );
    let r_dev = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(!Arc::ptr_eq(&r_upd2, &r_dev));

    // Warm repeat with --ignore_dev_dependency reuses again.
    let (code, _, err) = w.run(&[
        "build",
        "--lockfile_mode=off",
        "--ignore_dev_dependency",
        &ov_v1_flag,
        "//:app",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !w.rt.repo_resolver.was_invalidated_this_command(),
        "warm build with unchanged --ignore_dev_dependency must reuse cached Bzlmod session"
    );

    // 6. Adding --override_module=dep_mod=<mod_v2> MUST invalidate the cached Bzlmod session
    //    and pick up dep_v2's contents.
    let ov_flag = format!("--override_module=dep_mod={}", mod_v2.to_string_lossy());
    let (code, _, err) = w.run(&[
        "build",
        "--lockfile_mode=off",
        "--ignore_dev_dependency",
        &ov_flag,
        "//:app",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(
        w.rt.repo_resolver.was_invalidated_this_command(),
        "adding --override_module must invalidate cached Bzlmod session"
    );
    assert_eq!(app_out().trim(), "from_v2");

    // Warm repeat with --override_module reuses BOTH Session and TargetResolver.
    let r_ov1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    let (code, _, err) = w.run(&[
        "build",
        "--lockfile_mode=off",
        "--ignore_dev_dependency",
        &ov_flag,
        "//:app",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !w.rt.repo_resolver.was_invalidated_this_command(),
        "identical warm build with --override_module must reuse cached Bzlmod session"
    );
    let r_ov2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r_ov1, &r_ov2),
        "identical warm build with --override_module must reuse TargetResolver"
    );
}

#[test]
fn cli_aspects_deps_are_reachable_and_do_not_leak_to_warm_builds() {
    let w = Ws::new("cli-aspects-reachability-and-isolation");
    w.write(
        "dep/BUILD",
        r#"
load("//:defs.bzl", "write_file_rule")

write_file_rule(
    name = "old",
    out_name = "old.txt",
    content = "from_aspect_extra\n",
    deprecation = "old aspect helper is deprecated",
    visibility = ["//visibility:public"],
)
"#,
    );
    w.write(
        "extra/BUILD",
        r#"
load("//:defs.bzl", "copy_file_rule")

copy_file_rule(
    name = "aspect_extra",
    src = "//dep:old",
    out_name = "aspect_extra.txt",
    visibility = ["//visibility:public"],
)
"#,
    );
    w.write(
        "defs.bzl",
        r#"
def _write_file_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.out_name)
    ctx.actions.write(output = out, content = ctx.attr.content)
    return [DefaultInfo(files = depset([out]))]

write_file_rule = rule(
    implementation = _write_file_impl,
    attrs = {
        "out_name": attr.string(mandatory = True),
        "content": attr.string(mandatory = True),
    },
)

def _copy_file_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.out_name)
    src_file = ctx.attr.src[DefaultInfo].files.to_list()[0]
    ctx.actions.expand_template(
        template = src_file,
        output = out,
        substitutions = {},
    )
    return [DefaultInfo(files = depset([out]))]

copy_file_rule = rule(
    implementation = _copy_file_impl,
    attrs = {
        "src": attr.label(mandatory = True),
        "out_name": attr.string(mandatory = True),
    },
)

def _leaf_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".leaf.txt")
    ctx.actions.write(out, "leaf\n")
    return [DefaultInfo(files = depset([out]))]

leaf_rule = rule(implementation = _leaf_impl)

def _parent_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".parent.txt")
    ctx.actions.write(out, "parent\n")
    return [DefaultInfo(files = depset([out]))]

parent_rule = rule(
    implementation = _parent_impl,
    attrs = {"deps": attr.label_list()},
)

def _my_aspect_impl(target, ctx):
    extra_files = ctx.attr._extra[DefaultInfo].files.to_list()
    out = ctx.actions.declare_file(target.label.name + ".aspect.txt")
    ctx.actions.expand_template(
        template = extra_files[0],
        output = out,
        substitutions = {},
    )
    transitive = [out]
    for d in getattr(ctx.rule.attr, "deps", []):
        if OutputGroupInfo in d and hasattr(d[OutputGroupInfo], "aspect_out"):
            transitive.extend(d[OutputGroupInfo].aspect_out.to_list())
    return [OutputGroupInfo(aspect_out = depset(transitive))]

my_aspect = aspect(
    implementation = _my_aspect_impl,
    attr_aspects = ["deps"],
    attrs = {
        "_extra": attr.label(default = "//extra:aspect_extra"),
    },
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "leaf_rule", "parent_rule")

exports_files(["defs.bzl"])

leaf_rule(name = "leaf")
parent_rule(name = "parent", deps = [":leaf"])
"#,
    );

    // 1. Build with CLI `--aspects`: the aspect's extra attribute dep (`//extra:aspect_extra`)
    //    must be included in `reachable_targets` so its generating action executes and feeds
    //    both `parent.aspect.txt` and propagated `leaf.aspect.txt`.
    let (code, _, err) = w.run(&[
        "build",
        "--aspects=//:defs.bzl%my_aspect",
        "--output_groups=+aspect_out",
        "//:parent",
    ]);
    assert_eq!(code, 0, "build with --aspects failed:\n{err}");
    let extra_out = w.bin_dir().join("extra/aspect_extra.txt");
    let parent_aspect_out = w.bin_dir().join("parent.aspect.txt");
    let leaf_aspect_out = w.bin_dir().join("leaf.aspect.txt");
    assert_eq!(
        std::fs::read_to_string(&extra_out).unwrap().trim(),
        "from_aspect_extra",
        "aspect extra attribute dep action must execute"
    );
    assert_eq!(
        std::fs::read_to_string(&parent_aspect_out).unwrap().trim(),
        "from_aspect_extra"
    );
    assert_eq!(
        std::fs::read_to_string(&leaf_aspect_out).unwrap().trim(),
        "from_aspect_extra"
    );
    assert!(
        err.contains("old aspect helper is deprecated"),
        "deprecation warning on aspect-pulled dep must be reported:\n{err}"
    );
    let r_aspect = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        r_aspect.has_cli_aspects(),
        "resolver used with CLI --aspects must be flagged"
    );

    // Remove the aspect-generated outputs so we can prove a follow-up build without `--aspects`
    // does not re-run or re-emit any aspect actions/outputs from the earlier command.
    std::fs::remove_file(&extra_out).unwrap();
    std::fs::remove_file(&parent_aspect_out).unwrap();
    std::fs::remove_file(&leaf_aspect_out).unwrap();

    // 2. Follow-up warm build WITHOUT `--aspects` (even requesting `--output_groups=+aspect_out`):
    //    must NOT reuse the CLI-aspect-polluted resolver and must NOT emit aspect outputs.
    let (code, _, err) = w.run(&["build", "--output_groups=+aspect_out", "//:parent"]);
    assert_eq!(code, 0, "follow-up build without --aspects failed:\n{err}");
    let r_clean = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        !Arc::ptr_eq(&r_aspect, &r_clean),
        "warm build without --aspects must not reuse a resolver that ran CLI aspects"
    );
    assert!(!r_clean.has_cli_aspects());
    assert!(
        !parent_aspect_out.exists() && !leaf_aspect_out.exists() && !extra_out.exists(),
        "CLI aspect outputs must not leak into subsequent builds without --aspects"
    );
    assert!(
        !err.contains("old aspect helper is deprecated"),
        "deprecation warnings from aspect-only deps must not leak into warm builds without --aspects:\n{err}"
    );

    // 3. Subsequent identical warm build without `--aspects` DOES reuse the clean resolver.
    let (code, _, err) = w.run(&["build", "--output_groups=+aspect_out", "//:parent"]);
    assert_eq!(code, 0, "{err}");
    let r_clean2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r_clean, &r_clean2),
        "clean warm build without --aspects should reuse the clean resolver"
    );

    // 4. `aquery` after a `--aspects` build must also not leak aspect actions unless `--aspects`
    //    or `--skyframe_state` is requested.
    let (code, _, err) = w.run(&[
        "build",
        "--nobuild",
        "--aspects=//:defs.bzl%my_aspect",
        "//:parent",
    ]);
    assert_eq!(code, 0, "{err}");
    let (code, out, err) = w.run(&["aquery", "//:parent"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !out.contains("parent.aspect.txt"),
        "plain aquery must not leak CLI aspect actions from previous build:\n{out}"
    );
}

#[test]
fn no_module_workspace_is_incremental_and_aquery_skyframe_state_works() {
    let w = Ws::new("no-module-incremental-and-aquery");
    // Remove MODULE.bazel so this exercises the plain (no-MODULE.bazel) workspace path
    // regardless of whether `/workspace/MODULE.bazel` exists on the test host.
    std::fs::remove_file(w.ws.join("MODULE.bazel")).unwrap();
    w.write(
        "lib/BUILD",
        "genrule(name = 'l', outs = ['l.out'], cmd = 'echo l > $@', visibility = ['//visibility:public'])\n",
    );
    w.write(
        "app/BUILD",
        "genrule(name = 'other', outs = ['o.out'], cmd = 'echo o > $@')\n",
    );

    let (code, _, err) = w.run(&["build", "--nobuild", "//lib:l", "//app:other"]);
    assert_eq!(code, 0, "{err}");
    let loads_after_first = w.rt.skyframe.package_loads();
    assert!(loads_after_first >= 2);
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();

    // Warm repeat in a no-MODULE.bazel workspace must keep cached synthetic Bzlmod session,
    // avoid re-evaluating packages, and reuse TargetResolver.
    let (code, _, err) = w.run(&["build", "--nobuild", "//lib:l", "//app:other"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !w.rt.repo_resolver.was_invalidated_this_command(),
        "warm build without MODULE.bazel must not invalidate synthetic Bzlmod session"
    );
    assert_eq!(
        w.rt.skyframe.package_loads(),
        loads_after_first,
        "no package should be re-evaluated on warm build without MODULE.bazel"
    );
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&r1, &r2));

    // `aquery --skyframe_state` immediately after the build must dump the Genrule actions.
    let (code, out, err) = w.run(&["aquery", "--skyframe_state", "--output=textproto"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("mnemonic: \"Genrule\""),
        "aquery --skyframe_state must dump actions from last build:\n{out}"
    );

    // Creating MODULE.bazel must invalidate the cached synthetic session.
    w.write("MODULE.bazel", "module(name = \"added\")\n");
    let (code, _, err) = w.run(&["build", "--nobuild", "//lib:l"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        w.rt.repo_resolver.was_invalidated_this_command(),
        "creating MODULE.bazel must invalidate cached no-module session"
    );
    let r3 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(!Arc::ptr_eq(&r2, &r3));
}

#[test]
fn toolchain_tool_with_incoming_transition_is_reachable_and_built_cold_and_warm() {
    let w = Ws::new("tc-transition-reachability");
    w.write(
        "defs.bzl",
        r#"
ToolFlagInfo = provider(fields = ["val"])

def _flag_impl(ctx):
    return [ToolFlagInfo(val = ctx.build_setting_value)]

string_flag = rule(
    implementation = _flag_impl,
    build_setting = config.string(flag = True),
)

def _leaf_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".leaf")
    ctx.actions.write(
        output = out,
        content = "leaf=" + ctx.attr._flag[ToolFlagInfo].val + "\n",
    )
    return [DefaultInfo(files = depset([out]))]

leaf_rule = rule(
    implementation = _leaf_impl,
    attrs = {"_flag": attr.label(default = "//:tool_flag")},
)

def _tool_transition_impl(settings, attr):
    return {"//:tool_flag": "transitioned"}

_tool_transition = transition(
    implementation = _tool_transition_impl,
    inputs = [],
    outputs = ["//:tool_flag"],
)

def _tool_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".tmpl")
    leaf_file = ctx.attr.leaf[DefaultInfo].files.to_list()[0]
    ctx.actions.expand_template(
        template = leaf_file,
        output = out,
        substitutions = {"leaf=": "tool(" + ctx.attr._flag[ToolFlagInfo].val + "):"},
    )
    return [DefaultInfo(files = depset([out]))]

tool_with_transition = rule(
    implementation = _tool_impl,
    cfg = _tool_transition,
    attrs = {
        "leaf": attr.label(mandatory = True),
        "_flag": attr.label(default = "//:tool_flag"),
    },
)

MyTcInfo = provider(fields = ["tool_file"])

def _tc_impl(ctx):
    tool_file = ctx.attr.tool[DefaultInfo].files.to_list()[0]
    return [platform_common.ToolchainInfo(info = MyTcInfo(tool_file = tool_file))]

my_tc = rule(
    implementation = _tc_impl,
    attrs = {
        "tool": attr.label(cfg = "exec", mandatory = True),
    },
)

def _consumer_impl(ctx):
    tc = ctx.toolchains["//:tc_type"]
    out = ctx.actions.declare_file(ctx.label.name + ".out")
    ctx.actions.expand_template(
        template = tc.info.tool_file,
        output = out,
        substitutions = {"transitioned": "BUILT_OK"},
    )
    return [DefaultInfo(files = depset([out]))]

consumer = rule(
    implementation = _consumer_impl,
    toolchains = ["//:tc_type"],
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load(
    "//:defs.bzl",
    "string_flag",
    "leaf_rule",
    "tool_with_transition",
    "my_tc",
    "consumer",
)

string_flag(name = "tool_flag", build_setting_default = "default")
toolchain_type(name = "tc_type")
leaf_rule(name = "tool_leaf")
tool_with_transition(name = "process_wrapper_like", leaf = ":tool_leaf")
my_tc(name = "tc_impl", tool = ":process_wrapper_like")
toolchain(
    name = "tc",
    toolchain_type = ":tc_type",
    toolchain = ":tc_impl",
)
consumer(name = "app")
"#,
    );

    // Cold build: the toolchain's incoming-transitioned tool AND its transitive leaf dependency
    // must both be in `reachable_targets` and execute before `//:app`'s ExpandTemplate action.
    let (code1, _, err1) = w.run(&["build", "--extra_toolchains=//:tc", "//:app"]);
    assert_eq!(code1, 0, "cold build failed:\n{err1}");
    let out_path = PathBuf::from(
        w.rt.dirs
            .bazel_bin(zel_analysis::build_options::auto_host_cpu(), "fastbuild")
            .path_string(),
    )
    .join("app.out");
    assert_eq!(
        std::fs::read_to_string(&out_path).unwrap(),
        "tool(BUILT_OK):BUILT_OK\n"
    );
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();

    // Warm build: reuses TargetResolver and still succeeds cleanly.
    let (code2, _, err2) = w.run(&["build", "--extra_toolchains=//:tc", "//:app"]);
    assert_eq!(code2, 0, "warm build failed:\n{err2}");
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&r1, &r2));

    // Also build the incoming-transitioned target directly as a root so `actual_k -> k`
    // reachability to its child dep (`//:tool_leaf`) is exercised too.
    let (code3, _, err3) = w.run(&[
        "build",
        "--extra_toolchains=//:tc",
        "//:process_wrapper_like",
    ]);
    assert_eq!(code3, 0, "direct root build failed:\n{err3}");
}

#[test]
fn first_build_after_daemon_restart_reuses_extension_results_from_lockfile() {
    let mut w = Ws::new("restart-after-lockfile-write");
    let ext_log = w.root.join("ext_count.log");
    w.write("watched.txt", "v1");
    w.write(
        "MODULE.bazel",
        r#"
module(name = "w")
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "local_data")
"#,
    );
    w.write(
        "ext.bzl",
        &format!(
            r#"
def _repo_impl(rctx):
    val = rctx.read(Label("//:watched.txt")).strip()
    rctx.file("BUILD.bazel", 'exports_files(["val.txt"])\n')
    rctx.file("val.txt", "PREFIX:" + val + "\n")

_local_repo = repository_rule(implementation = _repo_impl, local = True)

def _ext_impl(mctx):
    {append_ext}
    _local_repo(name = "local_data")

ext = module_extension(implementation = _ext_impl)
"#,
            append_ext = starlark_append_line_exec("mctx", &ext_log, "ext"),
        ),
    );
    w.write("BUILD", "exports_files([\"x\"])\n");
    let line_count = |p: &PathBuf| -> usize {
        std::fs::read_to_string(p)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };
    let (code, _, err) = w.run(&["build", "@local_data//:val.txt"]);
    assert_eq!(code, 0, "{err}");
    assert!(w.ws.join("MODULE.bazel.lock").exists());
    assert_eq!(line_count(&ext_log), 1);
    w.restart();
    let (code, _, err) = w.run(&["build", "@local_data//:val.txt"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        line_count(&ext_log),
        1,
        "a restarted daemon must take the extension result from MODULE.bazel.lock"
    );
}

#[test]
fn fetch_target_patterns_fetch_toolchain_only_repositories() {
    let w = Ws::new("fetch-toolchain-repo");
    let fetch_log = w.root.join("tc_fetch.log");
    w.write(
        "MODULE.bazel",
        r#"
module(name = "w")
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "tc_repo")
register_toolchains("@tc_repo//:tc")
"#,
    );
    w.write(
        "ext.bzl",
        &format!(
            r#"
def _repo_impl(rctx):
    {append_fetch}
    rctx.file("BUILD.bazel", """
toolchain(
    name = "tc",
    toolchain_type = "@@//:tt",
    toolchain = "@@//:impl",
)
""")

_tc_repo = repository_rule(implementation = _repo_impl)

def _ext_impl(mctx):
    _tc_repo(name = "tc_repo")

ext = module_extension(implementation = _ext_impl)
"#,
            append_fetch = starlark_append_line_exec("rctx", &fetch_log, "tc_repo"),
        ),
    );
    w.write(
        "defs.bzl",
        r#"
def _impl_impl(ctx):
    return [platform_common.ToolchainInfo()]
tc_impl = rule(implementation = _impl_impl)

def _use_impl(ctx):
    _ = ctx.toolchains["//:tt"]
    return []
use_tc = rule(implementation = _use_impl, toolchains = ["//:tt"])
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "tc_impl", "use_tc")
package(default_visibility = ["//visibility:public"])
toolchain_type(name = "tt")
tc_impl(name = "impl")
use_tc(name = "app")
"#,
    );
    let line_count = |p: &PathBuf| -> usize {
        std::fs::read_to_string(p)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };
    // `//:app` does not mention `@tc_repo` anywhere; only toolchain resolution reaches it.
    let (code, _, err) = w.run(&["fetch", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        line_count(&fetch_log),
        1,
        "fetch //:app must fetch the repository that only provides the resolved toolchain: {err}"
    );
    assert!(
        err.contains("All external dependencies for the requested targets fetched successfully."),
        "{err}"
    );
}

#[test]
fn fetch_target_patterns_inject_nobuild_but_explicit_build_overrides() {
    let w = Ws::new("fetch-nobuild-override");
    w.write("MODULE.bazel", "module(name = \"w\")\n");
    w.write(
        "BUILD",
        r#"
genrule(name = "gen", outs = ["gen.txt"], cmd = "echo hi > $@")
"#,
    );
    let (code, _, err) = w.run(&["fetch", "//:gen"]);
    assert_eq!(code, 0, "{err}");
    let produced = || w.bin_dir().join("gen.txt").exists();
    assert!(
        !produced(),
        "fetch //:gen runs with --nobuild and must not execute the genrule: {err}"
    );
    let (code, _, err) = w.run(&["fetch", "--build", "//:gen"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        produced(),
        "an explicit --build must override the injected --nobuild: {err}"
    );
}

fn bep_cache_hits_and_misses(bep: &Path) -> (i64, i64) {
    let text = std::fs::read_to_string(bep).unwrap();
    let field = |name: &str| -> i64 {
        let needle = format!("\"{name}\":\"");
        text.find(&needle)
            .map(|i| {
                let rest = &text[i + needle.len()..];
                rest[..rest.find('"').unwrap()].parse().unwrap()
            })
            .unwrap_or(0)
    };
    (field("cacheHits"), field("cacheMisses"))
}

/// `--experimental_remote_analysis_cache_mode=upload` in one workspace and `download` in
/// another workspace (different path, fresh server) restores analysis from the store; editing a
/// file the analysis depended on makes the affected nodes miss.
#[test]
fn remote_analysis_cache_upload_then_download_restores_and_invalidates() {
    let cache = std::env::temp_dir().join(format!("zel-skycache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache);
    let setup = |name: &str| {
        let w = Ws::new(name);
        w.write(
            "a/BUILD",
            "filegroup(name = 'a', srcs = ['x.txt'], visibility = ['//visibility:public'])\n",
        );
        w.write("a/x.txt", "hello\n");
        w.write("b/BUILD", "filegroup(name = 'b', srcs = ['//a:a'])\n");
        w
    };
    let cache_flag = format!("--experimental_remote_analysis_cache={}", cache.display());

    let up = setup("skycache-upload");
    let (code, _, err) = up.run(&[
        "build",
        "--nobuild",
        "//b:b",
        &cache_flag,
        "--experimental_remote_analysis_cache_mode=upload",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("Remote analysis cache: uploaded 5") || err.contains("uploaded 7"),
        "{err}"
    );

    let down = setup("skycache-download");
    let bep = down.ws.join("bep1.json");
    let bep_flag = format!("--build_event_json_file={}", bep.display());
    let (code, _, err) = down.run(&[
        "build",
        "--nobuild",
        "//b:b",
        &cache_flag,
        "--experimental_remote_analysis_cache_mode=download",
        &bep_flag,
    ]);
    assert_eq!(code, 0, "{err}");
    let (hits, _) = bep_cache_hits_and_misses(&bep);
    assert!(
        hits >= 1,
        "expected analysis cache hits in BEP: {err}\n{}",
        std::fs::read_to_string(&bep)
            .unwrap()
            .lines()
            .filter(|l| l.contains("emoteAnalysis"))
            .collect::<String>()
    );

    // A different input invalidates the entries that depend on it.
    let changed = setup("skycache-changed");
    changed.write(
        "a/BUILD",
        "filegroup(name = 'a', srcs = ['x.txt', 'y.txt'], visibility = ['//visibility:public'])\n",
    );
    changed.write("a/y.txt", "y\n");
    let bep2 = changed.ws.join("bep2.json");
    let bep2_flag = format!("--build_event_json_file={}", bep2.display());
    let (code, _, err) = changed.run(&[
        "build",
        "--nobuild",
        "//b:b",
        &cache_flag,
        "--experimental_remote_analysis_cache_mode=download",
        &bep2_flag,
    ]);
    assert_eq!(code, 0, "{err}");
    let (_, misses) = bep_cache_hits_and_misses(&bep2);
    assert!(misses >= 1, "edited package must miss: {err}");
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn fetch_with_nofetch_or_empty_pattern_file_keeps_classic_behavior() {
    let w = Ws::new("fetch-nofetch-empty-patterns");
    w.write("MODULE.bazel", "module(name = \"w\")\n");
    w.write("BUILD", "exports_files([\"x\"])\n");
    w.write("patterns.txt", "# only a comment\n\n");
    let (code, _, err) = w.run(&["fetch", "--nofetch", "//:x"]);
    assert_ne!(code, 0, "{err}");
    assert!(
        err.contains("You cannot run fetch with --nofetch"),
        "target fetch must still reject --nofetch: {err}"
    );
    let pf = format!(
        "--target_pattern_file={}",
        w.root.join("patterns.txt").display()
    );
    let (code, _, err) = w.run(&["fetch", &pf]);
    assert!(
        !err.contains("requested targets fetched successfully"),
        "an empty pattern file must not take the target-fetch path: {err} (code {code})"
    );
}

#[test]
fn fetch_target_patterns_fetch_aspect_only_repositories() {
    let w = Ws::new("fetch-aspect-repo");
    let fetch_log = w.root.join("aspect_fetch.log");
    w.write(
        "MODULE.bazel",
        r#"
module(name = "w")
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "asp_repo")
"#,
    );
    w.write(
        "ext.bzl",
        &format!(
            r#"
def _repo_impl(rctx):
    {append_fetch}
    rctx.file("BUILD.bazel", "")
    rctx.file("lib.bzl", "def helper():\n    return 1\n")

_asp_repo = repository_rule(implementation = _repo_impl)

def _ext_impl(mctx):
    _asp_repo(name = "asp_repo")

ext = module_extension(implementation = _ext_impl)
"#,
            append_fetch = starlark_append_line_exec("rctx", &fetch_log, "asp_repo"),
        ),
    );
    w.write(
        "asp.bzl",
        r#"
load("@asp_repo//:lib.bzl", "helper")

def _asp_impl(target, ctx):
    _ = helper()
    return []

asp = aspect(implementation = _asp_impl)
"#,
    );
    w.write(
        "defs.bzl",
        r#"
def _lib_impl(ctx):
    return []
lib = rule(implementation = _lib_impl)
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "lib")
exports_files(["asp.bzl"])
lib(name = "app")
"#,
    );
    // `@asp_repo` is only reachable through the aspect's `load()`; nothing in the target
    // patterns or the target graph names it.
    let (code, _, err) = w.run(&["fetch", "--aspects=//:asp.bzl%asp", "//:app"]);
    assert_eq!(code, 0, "{err}");
    let n = std::fs::read_to_string(&fetch_log)
        .map(|s| s.lines().count())
        .unwrap_or(0);
    assert_eq!(n, 1, "aspect-only repository must be fetched: {err}");
}

/// `PlatformOptions.getNormalized`: only the first `--platforms` entry is part of the
/// configuration, so changing trailing entries must not discard the analysis cache.
#[test]
fn trailing_platforms_entries_do_not_discard_the_analysis_cache() {
    let w = Ws::new("trailing-platforms");
    w.write(
        "BUILD",
        r#"
platform(name = "a")
platform(name = "b")
platform(name = "c")
filegroup(name = "t")
"#,
    );
    let discards = |err: &str| err.contains("discarding analysis cache");
    let (code, _, err) = w.run(&["build", "--platforms=//:a,//:b", "//:t"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = w.run(&["build", "--platforms=//:a,//:c", "//:t"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !discards(&err),
        "changing only trailing --platforms entries must keep the analysis cache: {err}"
    );
    let (code, _, err) = w.run(&["build", "--platforms=//:b,//:c", "//:t"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        discards(&err),
        "changing the effective (first) target platform must discard the analysis cache: {err}"
    );
}

#[test]
fn convenience_symlinks_created_by_cold_build_do_not_invalidate_root_dirents_repo() {
    let w = Ws::new("warm-root-dirents");
    let fetch_log = w.root.join("fetch_count.log");

    w.write(
        "MODULE.bazel",
        r#"
module(name = "w")
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "scan")
"#,
    );
    // Like `rules_auto_dotnet`'s `dotnet_projects`: a repository rule that lists the workspace root.
    w.write(
        "ext.bzl",
        &format!(
            r#"
def _repo_impl(rctx):
    {append_fetch}
    root = rctx.path(Label("//:BUILD")).dirname
    names = [p.basename for p in root.readdir(watch = "yes")]
    rctx.file("BUILD.bazel", 'exports_files(["names.txt"])\n')
    rctx.file("names.txt", "\n".join(sorted(names)) + "\n")

_scan_repo = repository_rule(implementation = _repo_impl)

def _ext_impl(mctx):
    _scan_repo(name = "scan")

ext = module_extension(implementation = _ext_impl)
"#,
            append_fetch = starlark_append_line_exec("rctx", &fetch_log, "fetch"),
        ),
    );
    // No shell action: the test must also run on Windows runners without `cat`.
    w.write(
        "defs.bzl",
        r#"
def _emit_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".out")
    ctx.actions.expand_template(template = ctx.file.src, output = out, substitutions = {})
    return [DefaultInfo(files = depset([out]))]

emit = rule(implementation = _emit_impl, attrs = {"src": attr.label(allow_single_file = True)})
"#,
    );
    w.write(
        "BUILD",
        r#"
load("//:defs.bzl", "emit")
emit(name = "app", src = "@scan//:names.txt")
"#,
    );

    let line_count = |p: &PathBuf| -> usize {
        std::fs::read_to_string(p)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };

    // Seed MODULE.bazel.lock (and then drop the repo and convenience symlinks again), as in a
    // checked-in workspace: only the symlinks appear between the cold build and the warm one.
    let (code, _, err) = w.run(&["build", "//:app"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = w.run(&["clean", "--expunge"]);
    assert_eq!(code, 0, "{err}");
    std::fs::write(&fetch_log, "").unwrap();

    let (code, _, err) = w.run(&["build", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(line_count(&fetch_log), 1, "repo fetched once cold");
    let has_convenience_link = std::fs::read_dir(&w.ws)
        .unwrap()
        .filter_map(std::result::Result::ok)
        .any(|e| {
            e.file_name().to_string_lossy().starts_with("bazel-")
                && e.file_type().map(|t| t.is_symlink()).unwrap_or(false)
        });
    assert!(
        has_convenience_link,
        "cold build must create bazel-* convenience symlinks in the workspace root"
    );

    let (code, _, err) = w.run(&["build", "//:app"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        line_count(&fetch_log),
        1,
        "first warm build must not re-fetch a repo whose DIRENTS input is the workspace root"
    );
}

/// #825: editing one package's `BUILD` file forgets only that package and its dependents; the
/// resolver and the analysis of unrelated packages are kept.
#[test]
fn editing_a_build_file_reanalyzes_only_dependent_targets() {
    let w = Ws::new("build-edit-partial");
    let p1 = |cmd: &str| {
        format!(
            "genrule(name = \"a\", visibility = [\"//visibility:public\"], outs = [\"a.txt\"], cmd = \"echo {cmd} > $@\")\n"
        )
    };
    let p2 = |cmd: &str| {
        format!(
            "genrule(name = \"b\", srcs = [\"//p1:a\"], outs = [\"b.txt\"], cmd = \"echo b > $@\")\ngenrule(name = \"c\", outs = [\"c.txt\"], cmd = \"echo {cmd} > $@\")\n"
        )
    };
    w.write("p1/BUILD", &p1("one"));
    w.write("p2/BUILD", &p2("c"));
    // Analysis only: executing genrules needs a POSIX toolbox on Windows.
    let argv = ["build", "--nobuild", "//p2:b", "//p2:c"];
    let named = |r: &Arc<zel_rules::TargetResolver>, name: &str| {
        r.analyzed_targets()
            .into_iter()
            .filter(|ct| ct.label.name() == name)
            .collect::<Vec<_>>()
    };
    let same = |a: &[Arc<zel_analysis::ConfiguredTarget>],
                b: &[Arc<zel_analysis::ConfiguredTarget>]| {
        !a.is_empty() && a.len() == b.len() && a.iter().all(|x| b.iter().any(|y| Arc::ptr_eq(x, y)))
    };
    let disjoint = |a: &[Arc<zel_analysis::ConfiguredTarget>],
                    b: &[Arc<zel_analysis::ConfiguredTarget>]| {
        !b.is_empty() && a.iter().all(|x| !b.iter().any(|y| Arc::ptr_eq(x, y)))
    };

    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    let (a1, b1, c1) = (named(&r1, "a"), named(&r1, "b"), named(&r1, "c"));
    assert!(format!("{:?}", a1[0].actions).contains("echo one"));

    // Changing p1's action re-analyzes //p1:a and its dependent //p2:b, but keeps the resolver
    // and the unrelated //p2:c.
    w.write("p1/BUILD", &p1("two"));
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "a BUILD-only edit must keep the resolver"
    );
    let (a2, b2, c2) = (named(&r2, "a"), named(&r2, "b"), named(&r2, "c"));
    assert!(disjoint(&a1, &a2), "edited target must be re-analyzed");
    assert!(disjoint(&b1, &b2), "dependent must be re-analyzed");
    assert!(same(&c1, &c2), "unrelated target must stay cached");
    assert!(format!("{:?}", a2[0].actions).contains("echo two"));

    // Editing a package nothing else depends on leaves //p1 alone.
    w.write("p2/BUILD", &p2("c2"));
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r3 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&r1, &r3));
    let (a3, c3) = (named(&r3, "a"), named(&r3, "c"));
    assert!(same(&a2, &a3), "//p1:a must stay cached");
    assert!(disjoint(&c2, &c3));
    assert!(format!("{:?}", c3[0].actions).contains("echo c2"));

    // A package that gains something consumed without a dependency edge (toolchain machinery,
    // aliases, environments, package groups) is never invalidated precisely.
    w.write(
        "p2/BUILD",
        &format!(
            "{}package_group(name = \"pg\", packages = [\"//...\"])\n",
            p2("c2")
        ),
    );
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r5 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        !Arc::ptr_eq(&r1, &r5),
        "adding a package_group must drop the whole resolver"
    );
    let r1 = r5;
    w.write(
        "p2/BUILD",
        &format!("{}toolchain_type(name = \"tt\")\n", p2("c2")),
    );
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r4 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        !Arc::ptr_eq(&r1, &r4),
        "adding a toolchain_type must drop the whole resolver"
    );
}

/// #825: the convenience symlinks a cold build creates in the workspace root change the root
/// directory listing; the second build must keep the resolver and keep unrelated packages.
#[test]
fn root_listing_change_after_cold_build_keeps_the_resolver() {
    let w = Ws::new("root-listing");
    w.write("x.txt", "x");
    w.write(
        "BUILD",
        "filegroup(name = \"g\", srcs = glob([\"*.txt\"]))\n",
    );
    w.write(
        "sub/BUILD",
        "genrule(name = \"s\", outs = [\"s.out\"], cmd = \"echo s > $@\")\n",
    );
    let argv = ["build", "--nobuild", "//...", "--lockfile_mode=off"];
    let named = |r: &Arc<zel_rules::TargetResolver>, name: &str| {
        r.analyzed_targets()
            .into_iter()
            .filter(|ct| ct.label.name() == name)
            .collect::<Vec<_>>()
    };
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    let s1 = named(&r1, "s");
    // A new file in the workspace root changes its listing (like bazel-* convenience symlinks)
    // and the glob result.
    w.write("y.txt", "y");
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "a root listing change must not drop the resolver"
    );
    // A listing change that leaves the package's evaluated contents identical dirties nothing.
    let s2 = named(&r2, "s");
    assert!(
        !s1.is_empty()
            && s1.len() == s2.len()
            && s1.iter().all(|x| s2.iter().any(|y| Arc::ptr_eq(x, y))),
        "//sub:s must stay cached"
    );
}

/// #825: a directory listing change that the root package's glob does not observe re-evaluates
/// the package to identical contents, so nothing is re-analyzed even though the package defines
/// rules consumed without dependency edges (gvisor's root BUILD defines such rules).
#[test]
fn unobserved_root_listing_change_dirties_nothing() {
    let w = Ws::new("root-listing-pruned");
    w.write(
        "BUILD",
        "package_group(name = \"pg\", packages = [\"//...\"])\nfilegroup(name = \"g\", srcs = [\"a.txt\"] + glob([\"*.nothing\"], allow_empty = True), visibility = [\"//visibility:public\"])\n",
    );
    w.write("a.txt", "a");
    let argv = ["build", "--nobuild", "//:g", "--lockfile_mode=off"];
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    let g1: Vec<_> = r1
        .analyzed_targets()
        .into_iter()
        .filter(|ct| ct.label.name() == "g")
        .collect();
    w.write("unrelated.txt", "u");
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&r1, &r2));
    let g2: Vec<_> = r2
        .analyzed_targets()
        .into_iter()
        .filter(|ct| ct.label.name() == "g")
        .collect();
    assert!(
        !g1.is_empty()
            && g1.len() == g2.len()
            && g1.iter().all(|x| g2.iter().any(|y| Arc::ptr_eq(x, y))),
        "//:g must stay cached"
    );
}

/// #825 (MacBook gvisor): the `MODULE.bazel.lock` a cold build writes into the workspace root
/// changes the root directory listing; the second, unchanged build must keep the resolver even
/// though the root package defines rules consumed without dependency edges.
#[test]
fn lockfile_written_by_cold_build_does_not_drop_the_analysis() {
    let w = Ws::new("cold-lockfile");
    assert!(!w.ws.join("MODULE.bazel.lock").exists());
    w.write("watched.txt", "v1");
    w.write(
        "MODULE.bazel",
        r#"
module(name = "w")
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "local_data")
"#,
    );
    w.write(
        "ext.bzl",
        r#"
def _repo_impl(rctx):
    rctx.file("BUILD.bazel", 'exports_files(["val.txt"])\n')
    rctx.file("val.txt", "v\n")

_local_repo = repository_rule(implementation = _repo_impl, local = True)

def _ext_impl(mctx):
    _local_repo(name = "local_data")

ext = module_extension(implementation = _ext_impl)
"#,
    );
    w.write(
        "BUILD",
        "package_group(name = \"pg\", packages = [\"//...\"])\nfilegroup(name = \"g\", srcs = [\"@local_data//:val.txt\"] + glob([\"*.nothing\"], allow_empty = True), visibility = [\"//visibility:public\"])\n",
    );
    let argv = ["build", "--nobuild", "//:g"];
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    assert!(
        w.ws.join("MODULE.bazel.lock").exists(),
        "the cold build must write the lockfile: {err}"
    );
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "the lockfile written by the cold build must not drop the analysis"
    );
}

/// #825 (MacBook gvisor): the `bazel-*` convenience symlinks a cold build creates in the workspace
/// root change its listing; the second, unchanged build must keep the resolver even though the
/// root package defines rules consumed without dependency edges.
#[test]
fn convenience_symlinks_created_by_cold_build_do_not_drop_the_analysis() {
    let w = Ws::new("cold-symlinks");
    w.write("in.txt", "in");
    // No shell action: the test must also run on Windows runners without `cat`.
    w.write(
        "defs.bzl",
        r#"
def _emit_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".out")
    ctx.actions.expand_template(template = ctx.file.src, output = out, substitutions = {})
    return [DefaultInfo(files = depset([out]))]

emit = rule(implementation = _emit_impl, attrs = {"src": attr.label(allow_single_file = True)})
"#,
    );
    w.write(
        "BUILD",
        "load(\"//:defs.bzl\", \"emit\")\npackage_group(name = \"pg\", packages = [\"//...\"])\nemit(name = \"app\", src = \"in.txt\")\n",
    );
    let argv = ["build", "//:app", "--lockfile_mode=off"];
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let has_link = std::fs::read_dir(&w.ws)
        .unwrap()
        .filter_map(std::result::Result::ok)
        .any(|e| {
            e.file_name().to_string_lossy().starts_with("bazel-")
                && e.file_type().map(|t| t.is_symlink()).unwrap_or(false)
        });
    assert!(has_link, "cold build must create bazel-* symlinks");
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    let (code, _, err) = w.run(&argv);
    assert_eq!(code, 0, "{err}");
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "the bazel-* symlinks created by the cold build must not drop the analysis"
    );
}

/// #825: like Bazel, the client environment as a whole never drops the analysis; only a variable a
/// repository rule actually read (`getenv`) makes it run again.
#[test]
fn unrelated_environment_change_keeps_analysis_and_read_variable_refetches() {
    let w = Ws::new("env-tracking");
    let fetch_log = w.root.join("fetch_count.log");
    w.write(
        "MODULE.bazel",
        r#"
module(name = "w")
ext = use_extension("//:ext.bzl", "ext")
use_repo(ext, "envrepo")
"#,
    );
    w.write(
        "ext.bzl",
        &format!(
            r#"
def _repo_impl(rctx):
    {append_fetch}
    v = rctx.getenv("ZEL_ENV_TRACKED_VAR", "unset")
    rctx.file("BUILD.bazel", 'exports_files(["val.txt"])\n')
    rctx.file("val.txt", v + "\n")

_env_repo = repository_rule(implementation = _repo_impl)

def _ext_impl(mctx):
    _env_repo(name = "envrepo")

ext = module_extension(implementation = _ext_impl)
"#,
            append_fetch = starlark_append_line_exec("rctx", &fetch_log, "fetch"),
        ),
    );
    w.write(
        "BUILD",
        "package_group(name = \"pg\", packages = [\"//...\"])\nfilegroup(name = \"g\", srcs = [\"@envrepo//:val.txt\"])\n",
    );
    let line_count = || -> usize {
        std::fs::read_to_string(&fetch_log)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };
    let run = |tracked: &str, other: &str| {
        let a = format!("--client_env=ZEL_ENV_TRACKED_VAR={tracked}");
        let b = format!("--client_env=UNRELATED_ENV_VAR={other}");
        let (code, _, err) = w.run(&["build", "--nobuild", "--lockfile_mode=off", &a, &b, "//:g"]);
        assert_eq!(code, 0, "{err}");
    };

    run("1", "x");
    assert_eq!(line_count(), 1);
    let r1 = w.rt.last_resolver.lock().unwrap().clone().unwrap();

    run("1", "y");
    assert_eq!(line_count(), 1, "unrelated variable must not refetch");
    let r2 = w.rt.last_resolver.lock().unwrap().clone().unwrap();
    assert!(
        Arc::ptr_eq(&r1, &r2),
        "unrelated variable must not drop the analysis"
    );

    run("2", "y");
    assert_eq!(
        line_count(),
        2,
        "the variable the repository read must refetch"
    );
}
