// Copyright 2026 The Bazel Authors. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! End-to-end tests of the non-build commands and startup options, through the real `zel`
//! binary and its persistent server (plus `--batch` for the in-process path).

use std::fs;
#[cfg(unix)]
use std::io::Read;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Stdio;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

struct Env {
    root: PathBuf,
    ws: PathBuf,
    ob: PathBuf,
}

impl Env {
    fn new(name: &str) -> Env {
        let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        #[cfg(windows)]
        let base =
            PathBuf::from(zel_vfs::strip_windows_nt_prefix(&base.to_string_lossy()).into_owned());
        let root = base.join(format!("zel-cmd-e2e-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ws = root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("MODULE.bazel"), "module(name = \"t\")\n").unwrap();
        let ob = root.join("ob");
        Env { root, ws, ob }
    }

    fn cmd(&self, startup: &[&str], args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_zel"));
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
            "BAZEL_DEV_VERSION_OVERRIDE",
            "XDG_CACHE_HOME",
        ] {
            c.env_remove(var);
        }
        c.current_dir(&self.ws)
            .env("HOME", &self.root)
            .env(
                "ZEL_INSTALL_MD5_OVERRIDE",
                "cmdtestinstallmd50000000000000000",
            )
            .arg(format!("--output_base={}", self.ob.display()))
            .arg(format!(
                "--install_base={}",
                self.root.join("install").display()
            ))
            .args(startup)
            .args(args);
        c
    }

    fn run(&self, startup: &[&str], args: &[&str]) -> Output {
        self.cmd(startup, args).output().unwrap()
    }

    fn pid(&self) -> Option<i32> {
        fs::read_to_string(self.ob.join("server/server.pid.txt"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(p) = self.pid() {
            let _ = zel_server::sys::send_signal(p, zel_server::sys::SIGKILL);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn s(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn alive(pid: i32) -> bool {
    zel_server::sys::process_alive(pid)
}

#[cfg(any(unix, windows))]
fn wait_gone(p: &std::path::Path, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while p.exists() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

fn wait_dead(pid: i32, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[cfg(unix)]
#[test]
fn computed_default_dependencies_and_implicit_outputs() {
    let e = Env::new("computed-outputs");
    let registry = format!("--registry=file://{}", local_registry().display());
    fs::write(
        e.ws.join("defs.bzl"),
        r#"
def _impl(ctx):
    ctx.actions.write(ctx.outputs.out, ctx.attr._computed[0].label.name)

def _computed(mode):
    if mode in ["ab", "ba"]:
        fail("unreachable selector pairing")
    return [Label(":" + mode)]

def _outputs(suffix):
    return {"out": "%{dirname}%{basename}." + suffix}

r = rule(implementation = _impl, attrs = {
    "mode": attr.string(),
    "suffix": attr.string(default = "gen"),
    "_computed": attr.label_list(default = _computed),
}, outputs = _outputs)

def _static_impl(ctx):
    ctx.actions.write(ctx.outputs.out, "static")

static = rule(implementation = _static_impl, attrs = {
    "src": attr.label(default = Label(":thing.cc"), allow_single_file = True),
}, outputs = {"out": "%{dirname}%{basename}_%{src}.txt"})
"#,
    )
    .unwrap();
    fs::write(
        e.ws.join("BUILD"),
        r#"
load(":defs.bzl", "r", "static")
r(name = "sub/x", mode = select({"//:opt": "a", "//conditions:default": "b"}))
r(name = "sub/z", mode = select({"//:opt": "a", "//conditions:default": "b"}) + select({"//conditions:default": "b", "//:opt": "a"}))
static(name = "sub/y")
config_setting(name = "opt", values = {"compilation_mode": "opt"})
filegroup(name = "a")
filegroup(name = "b")
filegroup(name = "aa")
filegroup(name = "bb")
"#,
    )
    .unwrap();
    fs::write(e.ws.join("thing.cc"), "").unwrap();
    let query = e.run(&["--batch"], &["query", &registry, "deps(//:sub/x)"]);
    assert!(query.status.success(), "{}", s(&query.stderr));
    let labels: Vec<_> = s(&query.stdout).lines().map(str::to_owned).collect();
    for label in ["//:a", "//:b", "//:opt", "//:sub/x"] {
        assert!(labels.contains(&label.to_owned()), "{labels:?}");
    }
    let query = e.run(
        &["--batch"],
        &["query", &registry, "labels('$computed', //:sub/x)"],
    );
    assert!(query.status.success(), "{}", s(&query.stderr));
    let labels: Vec<_> = s(&query.stdout).lines().map(str::to_owned).collect();
    assert!(labels.contains(&"//:a".to_owned()), "{labels:?}");
    assert!(labels.contains(&"//:b".to_owned()), "{labels:?}");
    let filtered = e.run(
        &["--batch"],
        &["query", &registry, "--noimplicit_deps", "deps(//:sub/x)"],
    );
    assert!(filtered.status.success(), "{}", s(&filtered.stderr));
    assert!(!s(&filtered.stdout).contains("//:a"));
    assert!(!s(&filtered.stdout).contains("//:b"));

    for (options, expected) in [(vec![], "b"), (vec!["-c", "opt"], "a")] {
        let mut args = vec!["build", &registry, "//:sub/x", "//:sub/y", "//:sub/z"];
        args.extend(options);
        let build = e.run(&["--batch"], &args);
        assert!(build.status.success(), "{}", s(&build.stderr));
        assert_eq!(
            fs::read_to_string(e.ws.join("bazel-bin/sub/x.gen")).unwrap(),
            expected
        );
        assert_eq!(
            fs::read_to_string(e.ws.join("bazel-bin/sub/y_thing.txt")).unwrap(),
            "static"
        );
        assert_eq!(
            fs::read_to_string(e.ws.join("bazel-bin/sub/z.gen")).unwrap(),
            expected.repeat(2)
        );
    }
}

#[cfg(unix)]
#[test]
fn implicit_output_default_files_preserve_declaration_order() {
    let e = Env::new("implicit-output-order");
    let registry = format!("--registry=file://{}", local_registry().display());
    fs::write(
        e.ws.join("defs.bzl"),
        r#"
def _impl(ctx):
    ctx.actions.write(ctx.outputs.z_first, "first")
    ctx.actions.write(ctx.outputs.a_second, "second")

def _outputs(name):
    return {"z_first": name + ".first", "a_second": name + ".second"}

static = rule(implementation = _impl, outputs = {
    "z_first": "%{name}.first",
    "a_second": "%{name}.second",
})
callback = rule(implementation = _impl, outputs = _outputs)

def _override_impl(ctx):
    _impl(ctx)
    return [DefaultInfo(files = depset([ctx.outputs.a_second, ctx.outputs.z_first]))]

override = rule(implementation = _override_impl, outputs = _outputs)

def _inspect_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, "\n".join([f.basename for f in ctx.attr.src[DefaultInfo].files.to_list()]))
    return [DefaultInfo(files = depset([out]))]

inspect = rule(implementation = _inspect_impl, attrs = {"src": attr.label()})
"#,
    )
    .unwrap();
    fs::write(
        e.ws.join("BUILD"),
        r#"
load(":defs.bzl", "static", "callback", "override", "inspect")
static(name = "static")
callback(name = "callback")
override(name = "override")
inspect(name = "static_order", src = ":static")
inspect(name = "callback_order", src = ":callback")
inspect(name = "override_order", src = ":override")
"#,
    )
    .unwrap();
    let build = e.run(
        &["--batch"],
        &[
            "build",
            &registry,
            "//:static_order",
            "//:callback_order",
            "//:override_order",
        ],
    );
    assert!(build.status.success(), "{}", s(&build.stderr));
    for name in ["static", "callback"] {
        assert_eq!(
            fs::read_to_string(e.ws.join(format!("bazel-bin/{name}_order.txt"))).unwrap(),
            format!("{name}.first\n{name}.second")
        );
    }
    assert_eq!(
        fs::read_to_string(e.ws.join("bazel-bin/override_order.txt")).unwrap(),
        "override.second\noverride.first"
    );
}

#[test]
fn dump_rules_lists_aspect_table_after_an_aspect_build() {
    let e = Env::new("dump-rules-aspects");
    fs::write(
        e.ws.join("defs.bzl"),
        "def _impl(target, ctx):\n    return []\n\nmy_aspect = aspect(implementation = _impl)\n",
    )
    .unwrap();
    fs::write(
        e.ws.join("BUILD"),
        "exports_files([\"defs.bzl\"])\nfilegroup(name = \"t\", srcs = [\"a.txt\"])\n",
    )
    .unwrap();
    fs::write(e.ws.join("a.txt"), "").unwrap();
    let b = e.run(&[], &["build", "--aspects=//:defs.bzl%my_aspect", "//:t"]);
    assert!(b.status.success(), "{}", s(&b.stderr));
    let d = e.run(&[], &["dump", "--rules"]);
    let out = s(&d.stdout);
    let _ = e.run(&[], &["shutdown"]);
    assert!(d.status.success(), "{}", s(&d.stderr));
    assert!(out.starts_with("RULE"), "{out}");
    let aspects = out.split("\n\n").nth(1).unwrap_or_default();
    assert!(aspects.starts_with("ASPECT"), "{out}");
    assert!(
        aspects
            .lines()
            .nth(1)
            .is_some_and(|l| l.starts_with("my_aspect")),
        "{out}"
    );
}

#[test]
fn dump_rules_forgets_actions_of_deleted_targets() {
    let e = Env::new("dump-rules-deleted");
    let rule =
        |n: &str| format!("genrule(name = \"{n}\", outs = [\"{n}.txt\"], cmd = \"echo > $@\")\n");
    fs::write(e.ws.join("BUILD"), format!("{}{}", rule("a"), rule("b"))).unwrap();
    let b = e.run(&[], &["build", "//:a", "//:b"]);
    assert!(b.status.success(), "{}", s(&b.stderr));
    let genrule_row = |out: &str| {
        out.lines()
            .find(|l| l.starts_with("genrule"))
            .map(|l| l.split_whitespace().skip(1).collect::<Vec<_>>().join(" "))
            .unwrap_or_default()
    };
    let before = s(&e.run(&[], &["dump", "--rules"]).stdout);
    assert_eq!(genrule_row(&before), "2 2", "{before}");
    fs::write(e.ws.join("BUILD"), rule("a")).unwrap();
    let b = e.run(&[], &["build", "//:a"]);
    assert!(b.status.success(), "{}", s(&b.stderr));
    let after = s(&e.run(&[], &["dump", "--rules"]).stdout);
    let _ = e.run(&[], &["shutdown"]);
    assert_eq!(genrule_row(&after), "1 1", "{after}");
}

#[test]
fn dump_packages_lists_rule_attributes_and_only_file_targets() {
    let e = Env::new("dump-packages");
    fs::create_dir_all(e.ws.join("foo/bar")).unwrap();
    fs::write(
        e.ws.join("foo/bar/BUILD"),
        "filegroup(name = \"g\", srcs = [\"a.txt\", \"b.txt\"])\npackage_group(name = \"pg\", packages = [\"//...\"])\n",
    )
    .unwrap();
    fs::write(e.ws.join("foo/bar/a.txt"), "").unwrap();
    fs::write(e.ws.join("foo/bar/b.txt"), "").unwrap();
    let b = e.run(&[], &["build", "//foo/bar:g"]);
    assert!(b.status.success(), "{}", s(&b.stderr));
    let d = e.run(&[], &["dump", "--packages"]);
    let out = s(&d.stdout);
    let _ = e.run(&[], &["shutdown"]);
    assert!(d.status.success(), "{}", s(&d.stderr));
    assert!(out.contains("  Package foo/bar ("), "{out}");
    let out = &out[out.find("  Package foo/bar (").unwrap()..];
    assert!(out.contains("      filegroup rule //foo/bar:g\n"), "{out}");
    assert!(
        out.contains("        srcs = [//foo/bar:a.txt, //foo/bar:b.txt]\n"),
        "{out}"
    );
    assert!(out.contains("        name = g\n"), "{out}");
    let files = out.split("    Files\n").nth(1).unwrap_or_default();
    let files = files.split("\n  Package ").next().unwrap_or_default();
    assert!(
        files.contains("      source file //foo/bar:a.txt\n"),
        "{out}"
    );
    assert!(!files.contains("package group"), "{out}");
    assert!(!files.contains("filegroup rule"), "{out}");
}

#[test]
fn version_prints_all_build_data_fields_and_gnu_format() {
    let e = Env::new("version");
    let o = e.run(&["--batch"], &["version"]);
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    let out = s(&o.stdout);
    let keys: Vec<&str> = out.lines().map(|l| l.split(": ").next().unwrap()).collect();
    assert_eq!(
        keys,
        [
            "Build label",
            "Build target",
            "Build time",
            "Build timestamp",
            "Build timestamp as int"
        ],
        "{out}"
    );
    let ts_line = out
        .lines()
        .find(|l| l.starts_with("Build timestamp as int: "))
        .unwrap();
    let ts: i64 = ts_line.rsplit(": ").next().unwrap().parse().unwrap();
    assert!(
        out.contains(&format!("({ts})")),
        "Build time carries the timestamp: {out}"
    );
    let g = e.run(&["--batch"], &["version", "--gnu_format"]);
    assert_eq!(g.status.code(), Some(0));
    let gs = s(&g.stdout);
    assert!(gs == "bazel 9.3.2\n" || gs == "zel 9.3.2\n", "{gs}");
    let bad = e.run(&["--batch"], &["version", "extra"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(s(&bad.stderr).contains("Unrecognized arguments: extra"));
}

#[test]
fn info_keys_ordering_hidden_keys_and_errors() {
    let e = Env::new("info");
    let o = e.run(&[], &["info"]);
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    let out = s(&o.stdout);
    let keys: Vec<&str> = out.lines().map(|l| l.split(": ").next().unwrap()).collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted, "info keys are printed sorted: {out}");
    for k in [
        "bazel-bin",
        "bazel-genfiles",
        "bazel-testlogs",
        "character-encoding",
        "command_log",
        "execution_root",
        "install_base",
        "output_base",
        "output_path",
        "package_path",
        "release",
        "repository_cache",
        "server_log",
        "server_pid",
        "workspace",
        "local_resources",
        "java-home",
    ] {
        assert!(keys.contains(&k), "missing key {k}: {out}");
    }
    for hidden in [
        "build-language",
        "client-env",
        "install_md5",
        "worker_metrics",
        "starlark-semantics",
        "peak-heap-size",
    ] {
        assert!(!keys.contains(&hidden), "hidden key {hidden} listed");
    }
    // Single key: value only; several keys: `key: value`.
    let one = e.run(&[], &["info", "output_base"]);
    assert_eq!(
        s(&one.stdout).trim().replace('\\', "/"),
        e.ob.to_string_lossy().replace('\\', "/")
    );
    let two = e.run(&[], &["info", "release", "workspace"]);
    let t = s(&two.stdout);
    let ws_norm = e.ws.to_string_lossy().replace('\\', "/");
    assert!(
        t.contains("release: release 9.3.2")
            && t.replace('\\', "/")
                .contains(&format!("workspace: {ws_norm}\n")),
        "{t}"
    );
    // Hidden keys can be asked for explicitly.
    let hid = e.run(&[], &["info", "worker_metrics"]);
    assert_eq!(s(&hid.stdout), "No persistent workers active.\n");
    let md5 = e.run(&[], &["info", "install_md5"]);
    assert_eq!(s(&md5.stdout).trim(), "cmdtestinstallmd50000000000000000");
    // Unknown key.
    let bad = e.run(&[], &["info", "nokey", "release"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        s(&bad.stderr).contains("ERROR: unknown key(s): 'nokey'"),
        "{}",
        s(&bad.stderr)
    );
    let pid = e.run(&[], &["info", "server_pid"]);
    assert_eq!(s(&pid.stdout).trim(), e.pid().unwrap().to_string());
}

/// Bazel issue 24671: `info --registry=<invalid URL>` fails with `Invalid registry URL`.
#[test]
fn info_rejects_invalid_registry_url() {
    let e = Env::new("info-registry");
    let bad = e.run(&[], &["info", "--registry=foobarbaz"]);
    assert_eq!(bad.status.code(), Some(2), "{}", s(&bad.stderr));
    let err = s(&bad.stderr);
    assert!(err.contains("Invalid registry URL: foobarbaz"), "{err}");
    assert!(!err.contains("crashed due to an internal error"), "{err}");
    let ok = e.run(
        &[],
        &["info", "release", "--registry=https://bcr.bazel.build"],
    );
    assert_eq!(ok.status.code(), Some(0), "{}", s(&ok.stderr));
}

#[test]
fn info_and_commands_outside_a_workspace() {
    let e = Env::new("nows");
    let nows = e.root.join("nows");
    fs::create_dir_all(&nows).unwrap();
    let run = |args: &[&str]| {
        let mut c = e.cmd(&["--batch"], args);
        c.current_dir(&nows);
        c.output().unwrap()
    };
    let b = run(&["build", "//x"]);
    assert_eq!(b.status.code(), Some(2));
    let err = s(&b.stderr);
    assert!(
        err.starts_with("ERROR: Bazel 'build' must be invoked from within a workspace (below a directory having a MODULE.bazel file).\nSee documentation at https://bazel.build/concepts/build-ref#workspace"),
        "{err}"
    );
    let i = run(&["info", "workspace"]);
    assert_eq!(i.status.code(), Some(2));
    assert!(
        s(&i.stderr).contains("must be invoked from within a workspace"),
        "{}",
        s(&i.stderr)
    );
    let all = run(&["info"]);
    assert_eq!(all.status.code(), Some(2));
    assert!(
        s(&all.stderr).contains("must be invoked from within a workspace"),
        "{}",
        s(&all.stderr)
    );
    let v = run(&["version"]);
    assert_eq!(v.status.code(), Some(0));
}

#[test]
fn unknown_and_removed_commands_and_help_aliases() {
    let e = Env::new("unknown");
    for cmd in ["frobnicate", "sync", "b", "analyze-profile"] {
        let o = e.run(&["--batch"], &[cmd]);
        assert_eq!(o.status.code(), Some(2), "{cmd}");
        assert_eq!(
            s(&o.stderr),
            format!("Command '{cmd}' not found. Try 'bazel help'.\n"),
            "{cmd}"
        );
    }
    let plain = e.run(&["--batch"], &["help"]);
    for alias in ["-h", "--help"] {
        let o = e.run(&["--batch"], &[alias]);
        assert_eq!(s(&o.stdout), s(&plain.stdout), "{alias}");
    }
}

#[test]
fn help_topics() {
    let e = Env::new("help");
    let h = s(&e.run(&["--batch"], &["help"]).stdout);
    assert!(
        h.lines().next().unwrap().ends_with("[bazel release 9.3.2]"),
        "{h}"
    );
    assert_eq!(h.lines().next().unwrap().len(), 80);
    assert!(h.contains("Usage: bazel <command> <options> ...\n\nAvailable commands:\n"));
    assert!(h.contains("  build               Builds the specified targets.\n"));
    assert!(!h.contains("  config "), "hidden commands are not listed");
    assert!(h.contains("Getting more help:\n  bazel help <command>\n"));

    let b = e.run(&["--batch"], &["help", "build"]);
    let bs = s(&b.stdout);
    assert!(
        bs.contains("Usage: bazel build <options> <targets>"),
        "{bs}"
    );
    assert!(
        bs.contains("(Use 'help --long' for full details or --short to just enumerate options.)")
    );
    assert!(
        bs.contains("  --[no]keep_going [-k] (a boolean; default: \"false\")"),
        "{bs}"
    );
    assert!(
        !bs.contains("    Continue as much as possible"),
        "medium verbosity has no descriptions"
    );
    let long = s(&e.run(&["--batch"], &["help", "build", "--long"]).stdout);
    assert!(
        long.contains("    Continue as much as possible after an error."),
        "{long}"
    );
    assert!(long.contains("Tags: "), "long help lists tags");
    let short = s(&e.run(&["--batch"], &["help", "build", "--short"]).stdout);
    assert!(short.contains("\n  --[no]keep_going\n"), "{short}");

    let hd = s(&e.run(&["--batch"], &["help", "dump"]).stdout);
    assert!(hd.contains("Usage: bazel dump <options>"), "{hd}");
    assert!(hd.contains("--[no]packages"), "{hd}");
    assert!(hd.contains("--[no]action_cache"), "{hd}");

    let cl_long = s(&e.run(&["--batch"], &["help", "clean", "--long"]).stdout);
    assert!(
        cl_long.contains("If specified, clean asynchronously removes the entire working tree"),
        "{cl_long}"
    );

    let so = s(&e.run(&["--batch"], &["help", "startup_options"]).stdout);
    assert!(so.contains("Startup options\n===============\n"), "{so}");
    assert!(so.contains("--output_base"), "{so}");
    let ts = s(&e.run(&["--batch"], &["help", "target-syntax"]).stdout);
    assert!(ts.contains("Target pattern syntax\n=====================\n"));
    let ik = s(&e.run(&["--batch"], &["help", "info-keys"]).stdout);
    assert!(
        ik.contains("bazel-bin               Configuration dependent directory for binaries.\n"),
        "{ik}"
    );
    let comp = s(&e.run(&["--batch"], &["help", "completion"]).stdout);
    assert!(comp.starts_with("BAZEL_COMMAND_LIST=\""), "{comp}");
    let compb = s(&e.run(&["--batch"], &["help", "completion", "bash"]).stdout);
    assert!(compb.contains("BAZEL_COMMAND_BUILD_FLAGS=\""));
    let compf = s(&e.run(&["--batch"], &["help", "completion", "fish"]).stdout);
    assert!(compf.contains("complete -c zel"));
    assert!(compf.contains("complete -c bazel"));
    let compz = s(&e.run(&["--batch"], &["help", "completion", "zsh"]).stdout);
    assert!(compz.starts_with("#compdef zel bazel"));
    assert!(compz.contains("query --output=label //..."));
    let bad = e.run(&["--batch"], &["help", "completion", "fishy"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(s(&bad.stderr).contains(
        "The completion command only supports 'bash', 'fish', or 'zsh' as an argument, got 'fishy'"
    ));
    let nc = e.run(&["--batch"], &["help", "nosuch"]);
    assert_eq!(nc.status.code(), Some(2));
    assert!(s(&nc.stderr).contains("ERROR: 'nosuch' is not a known command"));
    let two = e.run(&["--batch"], &["help", "build", "test"]);
    assert_eq!(two.status.code(), Some(2));
    assert!(s(&two.stderr).contains("You must specify exactly one command"));
    let proto = s(&e.run(&["--batch"], &["help", "flags-as-proto"]).stdout);
    assert!(
        proto.len() > 1000
            && proto
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
    );
    let html = s(&e.run(&["--batch"], &["help", "everything-as-html"]).stdout);
    assert!(
        html.starts_with("<h2>Commands</h2>\n<table>\n"),
        "{}",
        &html[..80]
    );
    assert!(html.contains("<h3>Option Metadata Tags</h3>"));
}

#[test]
fn clean_removes_outputs_symlinks_and_expunge_stops_server() {
    let e = Env::new("clean");
    // Populate the output base like a build would.
    let mk = |e: &Env| {
        e.run(&[], &["version"]);
        let ex = e.ob.join("execroot/_main/bazel-out/k8-fastbuild/bin/pkg");
        fs::create_dir_all(&ex).unwrap();
        fs::write(ex.join("out.txt"), "x").unwrap();
        // Read-only artifacts must not prevent cleaning.
        let mut perm = fs::metadata(ex.join("out.txt")).unwrap().permissions();
        #[cfg(unix)]
        {
            std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o444);
        }
        #[cfg(not(unix))]
        {
            perm.set_readonly(true);
        }
        fs::set_permissions(ex.join("out.txt"), perm).unwrap();
        #[cfg(unix)]
        {
            for (l, t) in [
                ("bazel-ws", "execroot/_main"),
                ("bazel-out", "execroot/_main/bazel-out"),
                ("bazel-bin", "execroot/_main/bazel-out/k8-fastbuild/bin"),
            ] {
                let _ = std::os::unix::fs::symlink(e.ob.join(t), e.ws.join(l));
            }
            let _ = std::os::unix::fs::symlink(
                e.ob.join("execroot"),
                e.ws.join(format!(
                    "bazel-{}",
                    e.ws.file_name().unwrap().to_string_lossy()
                )),
            );
        }
        ex
    };
    let ex = mk(&e);
    let pid = e.pid().unwrap();
    let o = e.run(&[], &["clean"]);
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    assert!(
        s(&o.stderr).contains("INFO: Starting clean"),
        "{}",
        s(&o.stderr)
    );
    assert!(!ex.exists(), "execroot content removed");
    assert!(e.ob.join("execroot").exists(), "execroot dir itself stays");
    #[cfg(unix)]
    {
        assert!(
            fs::symlink_metadata(e.ws.join("bazel-out")).is_err(),
            "convenience symlinks removed"
        );
        assert!(fs::symlink_metadata(e.ws.join("bazel-bin")).is_err());
    }
    assert_eq!(e.pid(), Some(pid), "plain clean keeps the server");
    assert!(alive(pid));

    // --async moves the tree away and deletes in the background.
    let ex = mk(&e);
    let o = e.run(&[], &["clean", "--async"]);
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    let err = s(&o.stderr);
    #[cfg(any(unix, windows))]
    assert!(
        err.contains("INFO: Starting clean.\n")
            && err.contains("INFO: Output tree moved to ")
            && err.contains("for deletion"),
        "{err}"
    );
    #[cfg(not(any(unix, windows)))]
    assert!(
        err.contains("INFO: --async cannot be used on non-Linux platforms"),
        "{err}"
    );
    assert!(!ex.exists());

    // --expunge deletes the whole output base and stops the server.
    mk(&e);
    let o = e.run(&[], &["clean", "--expunge"]);
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    assert!(wait_dead(pid, 10), "server exits after clean --expunge");
    #[cfg(unix)]
    assert!(!e.ob.exists(), "output base deleted");

    // --expunge_async.
    let e2 = Env::new("clean2");
    e2.run(&[], &["version"]);
    let pid2 = e2.pid().unwrap();
    let o = e2.run(&[], &["clean", "--expunge_async"]);
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    #[cfg(any(unix, windows))]
    assert!(
        s(&o.stderr).contains("INFO: Output base moved to "),
        "{}",
        s(&o.stderr)
    );
    assert!(wait_dead(pid2, 10));
    // On Windows the server's and client's own files stay until they exit; a detached helper
    // removes them right after.
    #[cfg(any(unix, windows))]
    assert!(wait_gone(&e2.ob, 10), "output base deleted");

    let bad = e2.run(&["--batch"], &["clean", "foo"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(s(&bad.stderr).contains("Unrecognized arguments: foo"));
}

#[test]
fn shutdown_iff_heap_size_and_plain() {
    let e = Env::new("shutdown");
    e.run(&[], &["version"]);
    let pid = e.pid().unwrap();
    // A huge threshold keeps the server alive.
    let o = e.run(&[], &["shutdown", "--iff_heap_size_greater_than=900000000"]);
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    assert!(alive(pid));
    let o = e.run(&[], &["shutdown"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(wait_dead(pid, 10));
    // No server is running: the client returns before parsing the command (blaze.cc), exit 0.
    let extra = e.run(&["--batch"], &["shutdown", "extra"]);
    assert_eq!(extra.status.code(), Some(0));
}

#[test]
fn canonicalize_flags_and_license_and_dump() {
    let e = Env::new("misc");
    let c = e.run(
        &["--batch"],
        &["canonicalize-flags", "--", "-c", "opt", "--keep_going"],
    );
    assert_eq!(c.status.code(), Some(0), "{}", s(&c.stderr));
    let out = s(&c.stdout);
    assert!(
        out.contains("--compilation_mode=opt\n") && out.contains("--keep_going=1\n"),
        "{out}"
    );
    let bad = e.run(
        &["--batch"],
        &["canonicalize-flags", "--for_command=nosuch"],
    );
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        s(&bad.stderr)
            .contains("Not a valid command: 'nosuch' (should be one of mobile-install, fetch,")
            || s(&bad.stderr)
                .contains("Not a valid command: 'nosuch' (should be one of aquery, build,"),
        "{}",
        s(&bad.stderr)
    );
    let l = e.run(&["--batch"], &["license"]);
    assert_eq!(l.status.code(), Some(0));
    assert!(
        s(&l.stdout).starts_with("Licenses of all components included in this binary:\n\n"),
        "{}",
        s(&l.stdout)
    );
    assert!(s(&l.stdout).contains("Apache License"));
    // dump without output flags prints its usage and fails with exit code 7.
    let d = e.run(&["--batch"], &["dump"]);
    assert_eq!(d.status.code(), Some(7));
    assert!(
        s(&d.stderr).contains("Usage: bazel dump <options>"),
        "{}",
        s(&d.stderr)
    );
    assert!(s(&d.stderr).contains("--[no]packages"), "{}", s(&d.stderr));
    assert!(
        s(&d.stderr).contains("--[no]action_cache"),
        "{}",
        s(&d.stderr)
    );
    assert!(
        s(&d.stderr).contains("--[no]rule_classes"),
        "{}",
        s(&d.stderr)
    );
    let rc = e.run(&["--batch"], &["dump", "--rule_classes"]);
    assert_eq!(rc.status.code(), Some(0));
    assert!(s(&rc.stderr)
        .contains("WARNING: This information is intended for consumption by developers only"));
    assert!(
        s(&rc.stdout).contains("\nfilegroup(") || s(&rc.stdout).starts_with("filegroup("),
        "{}",
        s(&rc.stdout)
    );
    let sk = e.run(&["--batch"], &["dump", "--skyframe=summary"]);
    assert!(
        s(&sk.stdout).starts_with("Node count: "),
        "{}",
        s(&sk.stdout)
    );
    let ac = e.run(&["--batch"], &["dump", "--action_cache"]);
    assert!(
        s(&ac.stdout).starts_with("Action cache (0 records):"),
        "{}",
        s(&ac.stdout)
    );
    let cfg = e.run(&["--batch"], &["config"]);
    assert_eq!(cfg.status.code(), Some(2));
    assert!(s(&cfg.stderr).contains("No configurations found."));
}

#[test]
fn startup_options_failure_detail_out_command_port_and_friends() {
    let e = Env::new("startup");
    // --failure_detail_out: serialized FailureDetail of a failed command.
    let fd = e.root.join("failure_detail.rawproto");
    let o = e.run(
        &[&format!("--failure_detail_out={}", fd.display())],
        &["frobnicate"],
    );
    assert_eq!(o.status.code(), Some(2));
    let bytes = fs::read(&fd).expect("failure detail written");
    assert!(
        !bytes.is_empty()
            && String::from_utf8_lossy(&bytes).contains("Command 'frobnicate' not found.")
    );
    // --server_jvm_out: where the daemon's stdout/stderr goes.
    let jvm = e.root.join("my-jvm.out");
    e.run(
        &[&format!("--server_jvm_out={}", jvm.display())],
        &["version"],
    );
    assert!(jvm.exists(), "--server_jvm_out file created");
    // --command_port: bind to a fixed loopback port (restart because the option changed).
    let port = {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        l.local_addr().unwrap().port()
    };
    let o = e.run(
        &[
            &format!("--server_jvm_out={}", jvm.display()),
            &format!("--command_port={port}"),
        ],
        &["info", "server_pid"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    let addr = fs::read_to_string(e.ob.join("server/command_port")).unwrap();
    assert!(
        addr.trim() == format!("127.0.0.1:{port}") || addr.trim() == format!("[::1]:{port}"),
        "{addr}"
    );
    // --client_debug prints connection details; --preemptible / --unlimit_coredumps accepted.
    let o = e.run(
        &[
            &format!("--server_jvm_out={}", jvm.display()),
            &format!("--command_port={port}"),
            "--client_debug",
            "--preemptible",
        ],
        &["version"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    assert!(
        s(&o.stderr).contains("INFO: connected to server pid="),
        "{}",
        s(&o.stderr)
    );
    // Volatile options (--client_debug, --preemptible) did not restart the server.
    // The startup `--nowrite_command_log` is ignored and command.log is not written by default.
    let _ = fs::remove_file(e.ob.join("command.log"));
    let o = e.run(
        &[
            &format!("--server_jvm_out={}", jvm.display()),
            &format!("--command_port={port}"),
            "--nowrite_command_log",
        ],
        &["version"],
    );
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    assert!(!e.ob.join("command.log").exists(), "--nowrite_command_log");

    // --bazelrc with nonexistent file fails with code 2
    let bad_rc = e.run(&["--bazelrc=/nonexistent/path/file"], &["version"]);
    assert_eq!(bad_rc.status.code(), Some(2));
    assert!(
        s(&bad_rc.stderr).contains("Unable to read .bazelrc file '/nonexistent/path/file'"),
        "{}",
        s(&bad_rc.stderr)
    );

    // --ignore_all_rc_files warns about --bazelrc and ignores it
    let ign_rc = e.run(
        &["--ignore_all_rc_files", "--bazelrc=/nonexistent/path/file"],
        &["version"],
    );
    assert_eq!(ign_rc.status.code(), Some(0), "{}", s(&ign_rc.stderr));
    assert!(
        s(&ign_rc.stderr)
            .contains("WARNING: Value of --bazelrc is ignored, since --ignore_all_rc_files is on."),
        "{}",
        s(&ign_rc.stderr)
    );
}

#[test]
fn unlimit_coredumps_and_shutdown() {
    // `--delete_output_base_on_shutdown` only exists in Bazel HEAD; 9.3.2 rejects it as an unknown startup option.
    let e = Env::new("delob");
    let bad = e.run(&["--delete_output_base_on_shutdown"], &["version"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        s(&bad.stderr).contains("Unknown startup option: '--delete_output_base_on_shutdown'."),
        "{}",
        s(&bad.stderr)
    );
    let o = e.run(&["--unlimit_coredumps"], &["version"]);
    assert_eq!(o.status.code(), Some(0), "{}", s(&o.stderr));
    let pid = e.pid().unwrap();
    let o = e.run(&["--unlimit_coredumps"], &["shutdown"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(wait_dead(pid, 10));
}

#[cfg(unix)]
fn local_registry() -> PathBuf {
    static REG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    REG.get_or_init(|| {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(std::path::Path::parent)
            .expect("workspace root");
        let dir = std::env::temp_dir().join(format!("zel-cmd-e2e-registry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let st = Command::new("python3")
            .arg(repo_root.join("scripts/make_vendored_registry.py"))
            .arg(&dir)
            .status()
            .expect("python3 is required to build the local test registry");
        assert!(st.success(), "make_vendored_registry.py failed");
        dir
    })
    .clone()
}

#[cfg(unix)]
fn slow_workspace(e: &Env) {
    fs::write(
        e.ws.join("BUILD"),
        "genrule(name = \"slow\", outs = [\"slow.txt\"], cmd = \"sleep 120; echo done > $@\")\n",
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn live_output_streaming_and_sigint_cancel() {
    let e = Env::new("stream");
    slow_workspace(&e);
    e.run(&[], &["version"]);
    let registry_flag = format!("--registry=file://{}", local_registry().display());
    let mut child = e
        .cmd(&[], &["build", &registry_flag, "//:slow"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().unwrap();
    // Output must arrive while the 30s action is still running.
    let start = Instant::now();
    let mut seen = String::new();
    let mut buf = [0u8; 1024];
    while !seen.contains("Analyzed target //:slow") {
        let n = stderr.read(&mut buf).unwrap();
        assert!(n > 0, "stream closed early: {seen}");
        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        assert!(
            start.elapsed() < Duration::from_secs(100),
            "no live output: {seen}"
        );
    }
    assert!(
        child.try_wait().unwrap().is_none(),
        "command still running when its output was seen"
    );
    // Ctrl-C: the client sends a CancelRequest and exits with INTERRUPTED (8).
    std::thread::sleep(Duration::from_millis(500));
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let t = Instant::now();
    let st = child.wait().unwrap();
    let mut rest = String::new();
    let _ = stderr.read_to_string(&mut rest);
    assert_eq!(
        st.code(),
        Some(8),
        "interrupted exit code; seen={seen}\nrest={rest}"
    );
    assert!(
        t.elapsed() < Duration::from_secs(20),
        "cancel did not wait for the action"
    );
    assert!(
        rest.contains("ERROR: build interrupted") || seen.contains("ERROR: build interrupted"),
        "{rest}"
    );
}

/// Starts `build //:slow` (optionally `--preemptible`) and waits until its analysis is done, i.e.
/// the daemon holds the command lock while the 120s action runs.
#[cfg(unix)]
fn start_slow_build(e: &Env, startup: &[&str], extra: &[&str]) -> std::process::Child {
    let registry_flag = format!("--registry=file://{}", local_registry().display());
    let mut args = vec!["build", registry_flag.as_str()];
    args.extend_from_slice(extra);
    args.push("//:slow");
    let mut child = e
        .cmd(startup, &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().unwrap();
    // Read on a helper thread so a stalled daemon cannot hang the test: bounded wait, then kill.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                }
            }
        }
    });
    let start = Instant::now();
    let mut seen = String::new();
    while !seen.contains("Analyzed target //:slow") {
        let left = Duration::from_secs(100).saturating_sub(start.elapsed());
        match rx.recv_timeout(left) {
            Ok(chunk) => seen.push_str(&chunk),
            Err(_) => {
                let _ = child.kill();
                panic!("no analysis output (timed out or stream closed): {seen}");
            }
        }
    }
    child
}

#[cfg(unix)]
#[test]
fn blocking_command_preempts_a_preemptible_one() {
    let e = Env::new("preempt");
    slow_workspace(&e);
    e.run(&[], &["version"]);
    let mut first = start_slow_build(&e, &["--preemptible"], &[]);
    // A second (default, blocking) command preempts the preemptible build and then runs.
    let t = Instant::now();
    let second = e.run(&[], &["info", "release"]);
    assert_eq!(second.status.code(), Some(0), "{}", s(&second.stderr));
    assert!(
        t.elapsed() < Duration::from_secs(60),
        "second command waited for the preemptible one"
    );
    assert_eq!(
        first.wait().unwrap().code(),
        Some(8),
        "preempted build exits INTERRUPTED"
    );
}

#[cfg(unix)]
#[test]
fn abandoned_waiter_does_not_disturb_the_running_command() {
    let e = Env::new("abandon");
    slow_workspace(&e);
    e.run(&[], &["version"]);
    let mut first = start_slow_build(&e, &[], &[]);
    // A waiter (non-preemptible holder) gives up: the holder must keep running.
    let mut waiter = e.cmd(&[], &["info", "release"]).spawn().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    waiter.kill().unwrap();
    let _ = waiter.wait();
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        first.try_wait().unwrap().is_none(),
        "the running command was disturbed by an abandoned waiter"
    );
    Command::new("kill")
        .args(["-INT", &first.id().to_string()])
        .status()
        .unwrap();
    assert_eq!(first.wait().unwrap().code(), Some(8));
}

#[test]
fn test_print_action_and_mobile_install_parity() {
    let e = Env::new("pami");
    let pa = e.run(&["--batch"], &["print_action"]);
    assert_eq!(pa.status.code(), Some(1));
    assert!(s(&pa.stderr).contains("ERROR: no actions to print were found"));

    let mi = e.run(&["--batch"], &["mobile-install"]);
    assert_eq!(mi.status.code(), Some(2));
    assert!(s(&mi.stderr).contains("ERROR: Must specify a target to run"));

    let mi_multi = e.run(&["--batch"], &["mobile-install", "//a:a", "//b:b"]);
    // Only the first residue is the target (the rest are deployer arguments): the build of `//a:a` runs.
    assert_eq!(mi_multi.status.code(), Some(1));
    assert!(
        s(&mi_multi.stderr).contains("Not running mobile-install on target"),
        "{}",
        s(&mi_multi.stderr)
    );

    let pa_nonexistent = e.run(&["--batch"], &["print_action", "//nonexistent:target"]);
    assert_eq!(pa_nonexistent.status.code(), Some(1));
    assert!(
        s(&pa_nonexistent.stderr).contains("Build failed when printing actions"),
        "{}",
        s(&pa_nonexistent.stderr)
    );

    let mi_nonexistent = e.run(&["--batch"], &["mobile-install", "//nonexistent:target"]);
    assert_eq!(mi_nonexistent.status.code(), Some(1));
    assert!(
        s(&mi_nonexistent.stderr).contains("Build failed. Not running mobile-install on target."),
        "{}",
        s(&mi_nonexistent.stderr)
    );
}

#[test]
fn test_zel_embed_label_does_not_affect_bazel_compatibility_or_rc_version() {
    let e = Env::new("zel_embed_label_compat");
    fs::write(
        e.ws.join("MODULE.bazel"),
        "module(name = \"t\", bazel_compatibility = [\">=6.5.0\"])\n",
    )
    .unwrap();
    fs::write(
        e.ws.join("defs.bzl"),
        format!(
            "if native.bazel_version != \"{}\":\n    fail(\"unexpected native.bazel_version: \" + native.bazel_version)\nOK = \"ok\"\n",
            zel_util::BAZEL_COMPAT_VERSION
        ),
    )
    .unwrap();
    fs::write(
        e.ws.join("BUILD"),
        "load(\"//:defs.bzl\", \"OK\")\nfilegroup(name = OK, srcs = [])\n",
    )
    .unwrap();
    fs::write(
        e.ws.join(".bazelrc"),
        "try-import-if-bazel-version >=8.0.0 %workspace%/v8plus.bazelrc\n",
    )
    .unwrap();
    fs::write(e.ws.join("v8plus.bazelrc"), "query --output=label_kind\n").unwrap();

    // Release label (`ZEL_EMBED_LABEL=0.2.0`) still stamps `zel version` and `info release`.
    let ver = e
        .cmd(&["--batch"], &["version", "--gnu_format"])
        .env("ZEL_EMBED_LABEL", "0.2.0")
        .output()
        .unwrap();
    assert_eq!(ver.status.code(), Some(0), "{}", s(&ver.stderr));
    assert_eq!(s(&ver.stdout).trim(), "zel 0.2.0");

    let rel = e
        .cmd(&["--batch"], &["info", "release"])
        .env("ZEL_EMBED_LABEL", "0.2.0")
        .output()
        .unwrap();
    assert_eq!(rel.status.code(), Some(0), "{}", s(&rel.stderr));
    assert_eq!(s(&rel.stdout).trim(), "release 0.2.0");

    // Bzlmod `bazel_compatibility`, `native.bazel_version`, and `.bazelrc` version conditionals
    // must still evaluate against BAZEL_COMPAT_VERSION (9.3.2), not Zel's release label (0.2.0).
    let q = e
        .cmd(&["--batch"], &["query", "//..."])
        .env("ZEL_EMBED_LABEL", "0.2.0")
        .output()
        .unwrap();
    assert_eq!(
        q.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        s(&q.stdout),
        s(&q.stderr)
    );
    assert!(
        s(&q.stdout).contains("filegroup rule //:ok"),
        "expected try-import-if-bazel-version >=8.0.0 to apply; stdout={}\nstderr={}",
        s(&q.stdout),
        s(&q.stderr)
    );

    // Runtime environment variables must NOT override the in-repo Bazel compatibility version.
    let q_env = e
        .cmd(&["--batch"], &["query", "//..."])
        .env("ZEL_EMBED_LABEL", "0.2.0")
        .env("BAZEL_EMBED_LABEL", "5.0.0")
        .env("BAZEL_DEV_VERSION_OVERRIDE", "5.0.0")
        .output()
        .unwrap();
    assert_eq!(
        q_env.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        s(&q_env.stdout),
        s(&q_env.stderr)
    );
    assert!(
        s(&q_env.stdout).contains("filegroup rule //:ok"),
        "expected env vars not to override BAZEL_COMPAT_VERSION; stdout={}\nstderr={}",
        s(&q_env.stdout),
        s(&q_env.stderr)
    );
}

#[test]
fn dump_memory_follows_bazel_output_formats() {
    let e = Env::new("dump-memory");
    fs::create_dir_all(e.ws.join("a")).unwrap();
    fs::create_dir_all(e.ws.join("b")).unwrap();
    fs::write(
        e.ws.join("a/BUILD"),
        "filegroup(name=\"a\", srcs=[\"//b:b\"])\n",
    )
    .unwrap();
    fs::write(e.ws.join("b/BUILD"), "filegroup(name=\"b\")\n").unwrap();
    let q = e.run(&[], &["query", "deps(//a:a)"]);
    assert!(q.status.success(), "{}", s(&q.stderr));
    let dump = |mode: &str| e.run(&[], &["dump", &format!("--memory={mode}")]);

    // `test_memory_summary`: `N objects, M bytes retained`.
    let o = dump("deep,summary:package://a");
    assert!(o.status.success(), "{}", s(&o.stderr));
    let out = s(&o.stdout);
    assert!(
        out.contains(" objects, ") && out.trim_end().ends_with(" bytes retained"),
        "{out}"
    );

    // `test_memory_full`: per-node results keyed by canonical node names.
    let o = dump("full,summary");
    let out = s(&o.stdout);
    assert!(out.contains("\"PACKAGE:a\":"), "{out}");
    assert!(out.contains("\"PACKAGE:b\":"), "{out}");
    assert!(out.contains("{ \"objects\": "), "{out}");
    let o = dump("full,count");
    let out = s(&o.stdout);
    assert_eq!(
        out.matches("\"com.google.devtools.build.lib.skyframe.PackageValue\": 1")
            .count(),
        2,
        "{out}"
    );

    // `test_memory_needle`: a reached needle prints its path.
    let o = dump("shallow,count,needle=com.google.devtools.build.lib.packages.Package:package://a");
    assert!(
        s(&o.stderr).contains("Needle reached by path:"),
        "{}",
        s(&o.stderr)
    );
    let o = dump("shallow,count,needle=com.google.devtools.build.lib.packages.Nope:package://a");
    assert!(!s(&o.stderr).contains("Needle reached by path:"));

    // A node that is not in the graph fails the dump.
    let o = dump("shallow,count:package://nope");
    assert_eq!(o.status.code(), Some(7), "{}", s(&o.stderr));
    assert!(
        s(&o.stderr).contains("The requested node is not present"),
        "{}",
        s(&o.stderr)
    );
    let _ = e.run(&[], &["shutdown"]);
}
