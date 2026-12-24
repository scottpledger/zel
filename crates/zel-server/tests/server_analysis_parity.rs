use std::path::PathBuf;
use std::sync::Arc;
use zel_proto::command_server::{ExecRequest, RunRequest};
use zel_server::{ServerDirectories, ServerRuntime};
use zel_vfs::{FileSystem, LocalFileSystem, PathFragment};

mod common;

struct Ws {
    ws: PathBuf,
    rt: ServerRuntime,
    root: PathBuf,
}

impl Ws {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("zel-srv-parity-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws_dir = root.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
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

    fn write(&self, rel: &str, content: &str) {
        let p = self.ws.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&p, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if rel.ends_with(".sh") {
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
            }
        }
    }

    fn run(&self, argv: &[&str]) -> (i32, String, String, Option<ExecRequest>) {
        let mut args = vec![argv[0].to_string()];
        if matches!(
            argv[0],
            "build" | "query" | "aquery" | "run" | "test" | "coverage"
        ) {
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
            r.exec_request,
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

fn shell_flag() -> String {
    let shell = if cfg!(windows) {
        zel_exec::windows_env::resolve_bazel_sh(None, &Default::default())
    } else {
        "/bin/bash".to_string()
    };
    format!("--shell_executable={shell}")
}

#[test]
fn transitive_validation_and_explicit_default_outputs_are_built() {
    let w = Ws::new("validation-output-groups");
    w.write(
        "defs.bzl",
        r#"
def _leaf(ctx):
    normal = ctx.actions.declare_file("normal.txt")
    extra = ctx.actions.declare_file("extra.txt")
    validation = ctx.actions.declare_file("validation.txt")
    for f in [normal, extra, validation]:
        ctx.actions.write(f, f.basename)
    return [DefaultInfo(files = depset([normal])),
            OutputGroupInfo(default = depset([extra]), _validation = depset([validation]))]
leaf = rule(implementation = _leaf)
def _parent(ctx):
    return []
parent = rule(implementation = _parent, attrs = {"deps": attr.label_list()})
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "leaf", "parent")
leaf(name = "leaf")
parent(name = "parent", deps = [":leaf"])
"#,
    );
    let (code, _, err, _) = w.run(&["build", "--norun_validations", "//:parent"]);
    assert_eq!(code, 0, "{err}");
    assert!(!w.bin_dir().join("validation.txt").exists());
    let (code, _, err, _) = w.run(&["build", "//:parent"]);
    assert_eq!(code, 0, "{err}");
    assert!(w.bin_dir().join("validation.txt").exists());
    let (code, _, err, _) = w.run(&["build", "//:leaf"]);
    assert_eq!(code, 0, "{err}");
    assert!(w.bin_dir().join("normal.txt").exists());
    assert!(w.bin_dir().join("extra.txt").exists());
}

#[test]
fn action_listener_executes_extra_actions_and_writes_protobufs() {
    let w = Ws::new("extra-action");
    w.write(
        "defs.bzl",
        r#"
def _gen(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.run_shell(
        inputs = ctx.files.srcs,
        outputs = [out],
        command = "echo generated > " + out.path,
        mnemonic = "MyGen",
    )
    return [DefaultInfo(files = depset([out]))]
gen = rule(implementation = _gen, attrs = {
    "srcs": attr.label_list(allow_files = True),
    "deps": attr.label_list(),
})
"#,
    );
    w.write("source.txt", "input");
    w.write(
        "processor.sh",
        "PATH=\"${BASH%/*}:$PATH\"\ncp \"$1\" \"$2\"\n",
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "gen")
gen(name = "leaf", srcs = ["source.txt"])
gen(name = "root", deps = [":leaf"])
extra_action(
    name = "inspect",
    tools = ["processor.sh"],
    cmd = "source $(location :processor.sh) $(EXTRA_ACTION_FILE) $(output $(ACTION_ID).pb)",
    out_templates = ["$(ACTION_ID).pb"],
    requires_action_output = True,
)
action_listener(name = "listener", mnemonics = ["MyGen"], extra_actions = [":inspect"])
extra_action(name = "fail", cmd = "false")
action_listener(name = "bad", mnemonics = ["MyGen"], extra_actions = [":fail"])
"#,
    );
    let shell = shell_flag();
    let (code, _, _, _) = w.run(&[
        "build",
        &shell,
        "--action_env=PATH=",
        "--experimental_action_listener=//:bad",
        "//:root",
    ]);
    assert_ne!(code, 0, "a failing extra action must fail the build");
    let (code, _, err, _) = w.run(&[
        "build",
        &shell,
        "--action_env=PATH=",
        "--experimental_action_listener=//:listener",
        "--experimental_extra_action_top_level_only",
        "//:root",
    ]);
    assert_eq!(code, 0, "{err}");
    let dir = w.bin_dir().join("extra_actions/inspect");
    assert_eq!(
        std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "pb"))
            .count(),
        1
    );
    let (code, _, err, _) = w.run(&[
        "build",
        &shell,
        "--action_env=PATH=",
        "--experimental_action_listener=//:listener",
        "//:root",
    ]);
    assert_eq!(code, 0, "{err}");
    let files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    let protos: Vec<_> = files
        .iter()
        .filter(|p| p.extension().is_some_and(|x| x == "pb"))
        .collect();
    assert_eq!(protos.len(), 2);
    let mut owners = Vec::new();
    for path in protos {
        let bytes = std::fs::read(path).unwrap();
        let mut pos = 0;
        let mut mnemonic = String::new();
        let mut has_spawn = false;
        while pos < bytes.len() {
            let (field, wire_type) = zel_proto::wire::decode_tag(&bytes, &mut pos).unwrap();
            assert_eq!(wire_type, zel_proto::wire::WIRE_TYPE_LENGTH_DELIMITED);
            let value = zel_proto::wire::decode_bytes(&bytes, &mut pos).unwrap();
            match field {
                1 => owners.push(String::from_utf8(value.to_vec()).unwrap()),
                5 => mnemonic = String::from_utf8(value.to_vec()).unwrap(),
                1003 => has_spawn = !value.is_empty(),
                _ => {}
            }
        }
        assert_eq!(mnemonic, "MyGen");
        assert!(has_spawn);
    }
    owners.sort();
    assert_eq!(owners, ["//:leaf", "//:root"]);
    assert!(w.bin_dir().join("leaf.txt").exists());
    assert!(w.bin_dir().join("root.txt").exists());
}

#[test]
fn action_listener_shadows_top_level_aspect_actions() {
    let w = Ws::new("extra-action-aspect");
    w.write(
        "processor.sh",
        "PATH=\"${BASH%/*}:$PATH\"\ncp \"$1\" \"$2\"\n",
    );
    w.write(
        "defs.bzl",
        r#"
def _aspect(target, ctx):
    out = ctx.actions.declare_file(target.label.name + ".aspect.txt")
    ctx.actions.run_shell(outputs = [out], command = "echo aspect > " + out.path, mnemonic = "AspectGen")
    return [OutputGroupInfo(aspect_out = depset([out]))]
observe = aspect(implementation = _aspect)
"#,
    );
    w.write(
        "BUILD",
        r#"
exports_files(["defs.bzl"])
filegroup(name = "root")
extra_action(name = "aspect_inspect", tools = ["processor.sh"], cmd = "source $(location :processor.sh) $(EXTRA_ACTION_FILE) $(output $(ACTION_ID).pb)", out_templates = ["$(ACTION_ID).pb"])
action_listener(name = "aspect_listener", mnemonics = ["AspectGen"], extra_actions = [":aspect_inspect"])
"#,
    );
    let (code, _, err, _) = w.run(&[
        "build",
        &shell_flag(),
        "--action_env=PATH=",
        "--aspects=//:defs.bzl%observe",
        "--experimental_action_listener=//:aspect_listener",
        "//:root",
    ]);
    assert_eq!(code, 0, "{err}");
    let files: Vec<_> = std::fs::read_dir(w.bin_dir().join("extra_actions/aspect_inspect"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "pb"))
        .collect();
    assert_eq!(files.len(), 1, "top-level aspect action must be shadowed");
    let bytes = std::fs::read(&files[0]).unwrap();
    let mut pos = 0;
    let mut has_aspect = false;
    while pos < bytes.len() {
        let (field, _) = zel_proto::wire::decode_tag(&bytes, &mut pos).unwrap();
        let value = zel_proto::wire::decode_bytes(&bytes, &mut pos).unwrap();
        if field == 6 {
            has_aspect = !value.is_empty();
        }
    }
    assert!(has_aspect);
}

#[test]
fn action_listener_keeps_healthy_roots_after_action_conflicts() {
    let w = Ws::new("extra-action-conflicts");
    w.write(
        "defs.bzl",
        r#"
def _impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.path)
    ctx.actions.run_shell(outputs = [out], command = "echo " + ctx.label.name + " > " + out.path, mnemonic = "MyGen")
    return [DefaultInfo(files = depset([out]))]
gen = rule(implementation = _impl, attrs = {"path": attr.string()})
"#,
    );
    w.write(
        "processor.sh",
        "PATH=\"${BASH%/*}:$PATH\"\ncp \"$1\" \"$2\"\n",
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "gen")
gen(name = "a", path = "shared.txt")
gen(name = "b", path = "shared.txt")
gen(name = "healthy", path = "healthy.txt")
extra_action(name = "inspect", tools = ["processor.sh"], cmd = "source $(location :processor.sh) $(EXTRA_ACTION_FILE) $(output $(ACTION_ID).pb)", out_templates = ["$(ACTION_ID).pb"])
action_listener(name = "listener", mnemonics = ["MyGen"], extra_actions = [":inspect"])
"#,
    );
    let (code, _, err, _) = w.run(&[
        "build",
        &shell_flag(),
        "--action_env=PATH=",
        "--keep_going",
        "--experimental_action_listener=//:listener",
        "//:a",
        "//:b",
        "//:healthy",
    ]);
    assert_ne!(code, 0);
    assert!(err.contains("conflicting actions"), "{err}");
    assert!(w.bin_dir().join("healthy.txt").exists(), "{err}");
    let has_healthy_proto = std::fs::read_dir(w.bin_dir().join("extra_actions/inspect"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pb"))
        .any(|path| {
            let bytes = std::fs::read(path).unwrap();
            let mut pos = 0;
            while pos < bytes.len() {
                let (field, _) = zel_proto::wire::decode_tag(&bytes, &mut pos).unwrap();
                let value = zel_proto::wire::decode_bytes(&bytes, &mut pos).unwrap();
                if field == 1 && value == b"//:healthy" {
                    return true;
                }
            }
            false
        });
    assert!(has_healthy_proto, "healthy root's listener did not run");
}

#[test]
fn select_unset_error_refinement_debug_and_visibility() {
    let w = Ws::new("select-parity");
    w.write(
        "defs.bzl",
        r#"
def _impl(ctx):
    if ctx.attr.expected != ctx.attr.x:
        fail("expected " + ctx.attr.expected + " got " + ctx.attr.x)
r = rule(implementation = _impl, attrs = {
    "x": attr.string(default = "fallback"),
    "expected": attr.string(),
})
nested = rule(implementation = _impl, attrs = {
    "x": attr.string(default = select({"//:on": "nested", "//conditions:default": "other"})),
    "expected": attr.string(),
})
nested_none = rule(implementation = _impl, attrs = {
    "x": attr.string(default = select({"//:on": None, "//conditions:default": "other"}) + "-default"),
    "expected": attr.string(),
})
required = rule(implementation = _impl, attrs = {
    "x": attr.string(mandatory = True),
    "expected": attr.string(),
})
def _computed(mode):
    return Label("//:a") if mode in ["", "a", "a-suffix"] else Label("//:other")
def _computed_impl(ctx):
    if ctx.attr._x.label != Label("//:a"):
        fail("wrong computed default")
computed = rule(implementation = _computed_impl, attrs = {
    "_x": attr.label(default = _computed),
    "mode": attr.string(default = "a"),
})
"#,
    );
    w.write("BUILD", r#"
load(":defs.bzl", "r", "nested", "nested_none", "required", "computed")
config_setting(name = "on", values = {"define": "a=b"})
config_setting(name = "refined", define_values = {"a": "b", "c": "d"})
r(name = "unset", x = select({":on": None, "//conditions:default": "wrong"}), expected = "fallback")
r(name = "concat_unset", x = select({"//conditions:default": "wrong", ":on": None}) + "-suffix", expected = "fallback-suffix")
r(name = "both_unset", x = select({":on": None, "//conditions:default": "wrong"}) + select({":on": None, "//conditions:default": "wrong"}), expected = "fallbackfallback")
nested(name = "nested_default", expected = "nested")
nested(name = "nested_unset", x = select({":on": None, "//conditions:default": "wrong"}), expected = "nested")
nested(name = "nested_concat_unset", x = select({":on": None, "//conditions:default": "wrong"}) + "-suffix", expected = "nested-suffix")
nested_none(name = "nested_default_none", expected = "-default")
nested_none(name = "nested_unset_none", x = select({":on": None, "//conditions:default": "wrong"}), expected = "-default")
nested_none(name = "nested_concat_none", x = select({":on": None, "//conditions:default": "wrong"}) + "-suffix", expected = "-default-suffix")
filegroup(name = "a")
filegroup(name = "other")
# Bazel 9.3.2 precomputes this unset input as "" but resolves it to "a",
# then crashes because the "a" case is missing.
computed(name = "input_unset", mode = select({"//conditions:default": "other", ":on": None}))
computed(name = "input_concat_unset", mode = select({"//conditions:default": "other", ":on": None}) + "-suffix")
required(name = "required", x = select({":on": None, "//conditions:default": "ok"}), expected = "ok")
required(name = "required_concat", x = select({":on": None, "//conditions:default": "ok"}) + "-suffix", expected = "-suffix")
r(name = "refine", x = select({":on": "wrong", ":refined": "right"}), expected = "right")
r(name = "missing", x = select({":on": "wrong"}, no_match_error = "custom select failure"))
r(name = "debug", x = select({":on": "wrong"}), expected = "")
"#);
    w.write(
        "other/BUILD",
        r#"
load("//:defs.bzl", "r")
r(name = "uses", x = select({"//:on": "yes", "//conditions:default": "no"}), expected = "yes")
"#,
    );
    for (target, flags) in [
        ("//:unset", vec!["--define=a=b"]),
        ("//:concat_unset", vec!["--define=a=b"]),
        ("//:both_unset", vec!["--define=a=b"]),
        ("//:nested_default", vec!["--define=a=b"]),
        ("//:nested_unset", vec!["--define=a=b"]),
        ("//:nested_concat_unset", vec!["--define=a=b"]),
        ("//:nested_default_none", vec!["--define=a=b"]),
        ("//:nested_unset_none", vec!["--define=a=b"]),
        ("//:nested_concat_none", vec!["--define=a=b"]),
        ("//:input_unset", vec!["--define=a=b"]),
        ("//:input_concat_unset", vec!["--define=a=b"]),
        ("//:refine", vec!["--define=a=b", "--define=c=d"]),
        (
            "//:debug",
            vec!["--experimental_debug_selects_always_succeed"],
        ),
        ("//other:uses", vec!["--define=a=b"]),
        (
            "//other:uses",
            vec![
                "--define=a=b",
                "--incompatible_config_setting_private_default_visibility",
                "--noincompatible_enforce_config_setting_visibility",
            ],
        ),
    ] {
        let mut args = vec!["build", target];
        args.extend(flags);
        let (code, _, err, _) = w.run(&args);
        assert_eq!(code, 0, "{target}: {err}");
    }
    let (code, _, err, _) = w.run(&["build", "//:missing"]);
    assert_ne!(code, 0);
    assert!(err.contains("custom select failure"), "{err}");
    for target in ["//:required", "//:required_concat"] {
        let (code, _, err, _) = w.run(&["build", target, "--define=a=b"]);
        assert_ne!(code, 0, "{err}");
        assert!(err.contains("mandatory"), "{err}");
    }
    let (code, _, err, _) = w.run(&[
        "build",
        "//other:uses",
        "--define=a=b",
        "--incompatible_config_setting_private_default_visibility",
    ]);
    assert_ne!(code, 0, "{err}");
    assert!(err.contains("visibility"), "{err}");
}

#[test]
fn extra_toolchains_subtract_in_command_line_order() {
    let w = Ws::new("toolchain-subtraction");
    w.write(
        "defs.bzl",
        r#"
def _impl(ctx):
    return [platform_common.ToolchainInfo(value = ctx.attr.value)]
tc_impl = rule(implementation = _impl, attrs = {"value": attr.string()})
def _use(ctx):
    out = ctx.actions.declare_file("selected.txt")
    ctx.actions.write(out, ctx.toolchains["//:tt"].value)
    return [DefaultInfo(files = depset([out]))]
use = rule(implementation = _use, toolchains = ["//:tt"])
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "tc_impl", "use")
toolchain_type(name = "tt", no_match_error = "install the test toolchain")
tc_impl(name = "bad_impl", value = "bad")
tc_impl(name = "good_impl", value = "good")
toolchain(name = "bad", toolchain_type = ":tt", toolchain = ":bad_impl")
toolchain(name = "good", toolchain_type = ":tt", toolchain = ":good_impl")
alias(name = "good_alias", actual = ":good")
use(name = "use")
"#,
    );
    for (patterns, expected) in [
        ("//:all,-//:bad,-//:good_alias", "good"),
        ("-//:bad,//:bad", "bad"),
    ] {
        let (code, _, error, _) =
            w.run(&["build", &format!("--extra_toolchains={patterns}"), "//:use"]);
        assert_eq!(code, 0, "{patterns}: {error}");
        assert_eq!(
            std::fs::read_to_string(w.bin_dir().join("selected.txt")).unwrap(),
            expected
        );
    }
    let (code, _, error, _) = w.run(&["build", "--extra_toolchains=//:bad,-//:bad", "//:use"]);
    assert_ne!(code, 0);
    assert!(error.contains("install the test toolchain"), "{error}");
}

#[test]
fn platform_mappings_apply_to_initial_and_transitioned_configurations() {
    let w = Ws::new("platform-mapping");
    let registry = w.root.join("registry");
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/make_vendored_registry.py");
    assert!(std::process::Command::new("python3")
        .arg(script)
        .arg(&registry)
        .status()
        .unwrap()
        .success());
    let registry = format!("--registry={}", zel_bzlmod::file_url_for_path(&registry));
    w.write(
        "defs.bzl",
        r#"
Info = provider(fields = ["value"])
def _flag(ctx):
    return [Info(value = ctx.build_setting_value)]
flag = rule(implementation = _flag, build_setting = config.string(flag = True))
multi = rule(implementation = _flag, build_setting = config.string(flag = True, allow_multiple = True))
def _typed_probe(ctx):
    values = ctx.attr._multi[Info].value
    out = ctx.actions.declare_file("typed.txt")
    ctx.actions.write(out, values[0] + ":" + values[1])
    return [DefaultInfo(files = depset([out]))]
typed_probe = rule(implementation = _typed_probe, attrs = {"_multi": attr.label(default = "//:multi")})
def _probe(ctx):
    value = ctx.attr.cpu + ":" + ctx.attr.status + ":" + ctx.attr._flag[Info].value
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, value)
    return [Info(value = value), DefaultInfo(files = depset([out]))]
probe = rule(implementation = _probe, attrs = {
    "status": attr.string(),
    "cpu": attr.string(),
    "_flag": attr.label(default = "//:flag"),
})
def _transition(settings, attr):
    return {"//command_line_option:platforms": ["//:p"]}
to_p = transition(implementation = _transition, inputs = [], outputs = ["//command_line_option:platforms"])
def _flags_transition(settings, attr):
    return {"//command_line_option:platforms": ["//:p_flags"]}
to_p_flags = transition(implementation = _flags_transition, inputs = [], outputs = ["//command_line_option:platforms"])
def _parent(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, ctx.attr.dep[0][Info].value)
    return [DefaultInfo(files = depset([out]))]
parent = rule(implementation = _parent, attrs = {
    "dep": attr.label(cfg = to_p),
    "_allowlist_function_transition": attr.label(default = "@bazel_tools//tools/allowlists/function_transition_allowlist"),
})
parent_flags = rule(implementation = _parent, attrs = {
    "dep": attr.label(cfg = to_p_flags),
    "_allowlist_function_transition": attr.label(default = "@bazel_tools//tools/allowlists/function_transition_allowlist"),
})
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "flag", "multi", "typed_probe", "probe", "parent", "parent_flags")
constraint_setting(name = "os")
constraint_value(name = "special", constraint_setting = ":os")
platform(name = "p", constraint_values = [":special"])
platform(name = "p_flags", constraint_values = [":special"], flags = ["--cpu=platform", "--//:flag=from_platform", "--//:multi=one,two", "--//:multi=three"])
config_setting(name = "on_p", constraint_values = [":special"])
config_setting(name = "mapped_cpu", values = {"cpu": "mapped"})
config_setting(name = "trigger_cpu", values = {"cpu": "trigger"})
config_setting(name = "platform_cpu", values = {"cpu": "platform"})
flag(name = "flag", build_setting_default = "default")
multi(name = "multi", build_setting_default = "")
typed_probe(name = "typed")
probe(name = "probe", cpu = select({":mapped_cpu": "mapped", ":trigger_cpu": "trigger", ":platform_cpu": "platform", "//conditions:default": "other"}), status = select({":on_p": "yes", "//conditions:default": "no"}))
parent(name = "parent", dep = ":probe")
parent_flags(name = "parent_flags", dep = ":probe")
"#,
    );
    w.write(
        "platform_mappings",
        "platforms:\n  //:p\n    --cpu=mapped\n    --//:flag=from_mapping\n  //:p_flags\n    --cpu=mapped\n    --//:flag=from_mapping\nflags:\n  --cpu=trigger\n  //:p\n",
    );
    let read = |cpu: &str, name: &str| {
        std::fs::read_to_string(w.root.join(format!(
            "ob/execroot/_main/bazel-out/{cpu}-fastbuild/bin/{name}.txt"
        )))
        .unwrap()
    };
    let (code, _, err, _) = w.run(&[
        "build",
        &registry,
        "--platforms=//:p",
        "--cpu=command",
        "//:probe",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(read("mapped", "probe"), "mapped:yes:from_mapping");

    let (code, _, err, _) = w.run(&["build", &registry, "--cpu=trigger", "//:probe"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(read("mapped", "probe"), "mapped:yes:from_mapping");

    let (code, _, err, _) = w.run(&["build", &registry, "--cpu=other", "//:parent"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(read("other", "parent"), "mapped:yes:from_mapping");

    let (code, _, err, _) = w.run(&[
        "build",
        &registry,
        "--platforms=//:p_flags",
        "--cpu=command",
        "--//:flag=command",
        "//:probe",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(read("platform", "probe"), "platform:yes:from_platform");
    let (code, _, err, _) = w.run(&[
        "build",
        &registry,
        "--platforms=//:p_flags",
        "--//:multi=command",
        "//:typed",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(read("platform", "typed"), "one,two:three");

    let (code, _, err, _) = w.run(&["build", &registry, "--cpu=other", "//:parent_flags"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(read("other", "parent_flags"), "platform:yes:from_platform");

    w.write(
        "alternate_mappings",
        "flags:\n  --//:flag=default\n  //:p\n",
    );
    let (code, _, err, _) = w.run(&[
        "build",
        &registry,
        "--platform_mappings=alternate_mappings",
        "--cpu=other",
        "//:probe",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(read("other", "probe"), "other:yes:default");

    let (code, _, err, _) = w.run(&[
        "build",
        &registry,
        "--platform_mappings=missing_mappings",
        "//:probe",
    ]);
    assert_ne!(code, 0);
    assert!(err.contains("missing_mappings"), "{err}");
}

#[test]
fn project_scope_changes_invalidate_analysis() {
    let w = Ws::new("project-scope-invalidation");
    let registry = w.root.join("registry");
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/make_vendored_registry.py");
    assert!(std::process::Command::new("python3")
        .arg(script)
        .arg(&registry)
        .status()
        .unwrap()
        .success());
    let registry = format!("--registry={}", zel_bzlmod::file_url_for_path(&registry));
    w.write(
        "defs.bzl",
        r#"
Info = provider(fields = ["value"])
def _flag(ctx):
    return [Info(value = ctx.build_setting_value)]
flag = rule(implementation = _flag, build_setting = config.string(flag = True), attrs = {"scope": attr.string()})
def _probe(ctx):
    return [Info(value = ctx.attr._flag[Info].value)]
probe = rule(implementation = _probe, attrs = {"_flag": attr.label(default = "//proj:flag")})
def _transition(settings, attr):
    return {"//proj:flag": "changed"}
trans = transition(implementation = _transition, inputs = [], outputs = ["//proj:flag"])
def _parent(ctx):
    out = ctx.actions.declare_file("result.txt")
    ctx.actions.write(out, ctx.attr.dep[0][Info].value)
    return [DefaultInfo(files = depset([out]))]
parent = rule(implementation = _parent, attrs = {
    "dep": attr.label(cfg = trans),
    "_allowlist_function_transition": attr.label(default = "@bazel_tools//tools/allowlists/function_transition_allowlist"),
})
"#,
    );
    w.write(
        "proj/BUILD",
        "load('//:defs.bzl', 'flag', 'parent')\npackage(default_visibility = ['//visibility:public'])\nflag(name = 'flag', scope = 'project', build_setting_default = 'default')\nparent(name = 'parent', dep = '//outside:probe')\n",
    );
    w.write(
        "outside/BUILD",
        "load('//:defs.bzl', 'probe')\npackage(default_visibility = ['//visibility:public'])\nprobe(name = 'probe')\n",
    );
    w.write(
        "proj/PROJECT.scl",
        "project = {'active_directories': ['//proj']}\n",
    );
    let args = [
        "build",
        &registry,
        "--//proj:flag=baseline",
        "//proj:parent",
    ];
    let (code, _, err, _) = w.run(&args);
    assert_eq!(code, 0, "{err}");
    let output = w.bin_dir().join("proj/result.txt");
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "baseline");

    w.write(
        "proj/PROJECT.scl",
        "project = {'active_directories': ['//proj', '//outside']}\n",
    );
    let (code, _, err, _) = w.run(&args);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "changed");

    std::fs::remove_file(w.ws.join("proj/PROJECT.scl")).unwrap();
    let (code, _, err, _) = w.run(&args);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "baseline");

    w.write(
        "proj/PROJECT.scl",
        "project = {'actual': '//:PROJECT.scl'}\n",
    );
    w.write(
        "PROJECT.scl",
        "project = {'active_directories': ['//proj', '//outside']}\n",
    );
    let (code, _, err, _) = w.run(&args);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "changed");

    w.write(
        "PROJECT.scl",
        "project = {'active_directories': ['//proj']}\n",
    );
    let (code, _, err, _) = w.run(&args);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "baseline");

    w.write("project_data.scl", "dirs = ['//proj', '//outside']\n");
    w.write(
        "PROJECT.scl",
        "load('//:project_data.scl', 'dirs')\nproject = {'active_directories': dirs}\n",
    );
    let (code, _, err, _) = w.run(&args);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "changed");
    w.write("project_data.scl", "dirs = ['//proj']\n");
    let (code, _, err, _) = w.run(&args);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "baseline");

    let query_args = [
        "aquery",
        &registry,
        "--//proj:flag=baseline",
        "//proj:parent",
    ];
    let (code, before, err, _) = w.run(&query_args);
    assert_eq!(code, 0, "{err}");
    w.write("project_data.scl", "dirs = ['//proj', '//outside']\n");
    let (code, after, err, _) = w.run(&query_args);
    assert_eq!(code, 0, "{err}");
    assert_ne!(
        before, after,
        "aquery reused stale project scopes: {before}"
    );
}

#[test]
fn target_compatible_with_wildcard_skip_and_explicit_fail_and_flag_override() {
    let w = Ws::new("tcw");
    w.write(
        "BUILD",
        r#"
constraint_setting(name = "cs")
constraint_value(name = "cv", constraint_setting = ":cs")
filegroup(name = "good", srcs = [])
filegroup(name = "bad", srcs = [], target_compatible_with = [":cv"])
"#,
    );

    let (code, _, err, _) = w.run(&["build", "//:all"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("Target //:bad was skipped"), "{err}");

    let (code2, _, err2, _) = w.run(&["build", "//:bad"]);
    assert_ne!(code2, 0);
    assert!(
        err2.contains(
            "Target //:bad is incompatible and cannot be built, but was explicitly requested"
        ),
        "{err2}"
    );

    let (code3, _, err3, _) = w.run(&["build", "--skip_incompatible_explicit_targets", "//:bad"]);
    assert_eq!(code3, 0, "{err3}");
    assert!(err3.contains("Target //:bad was skipped"), "{err3}");
}

#[test]
fn warm_cached_platform_check_notices_targets_that_become_incompatible() {
    let w = Ws::new("tcw-warm");
    let build = |maybe_attrs: &str| {
        format!(
            "constraint_setting(name = \"cs\")\n\
             constraint_value(name = \"cv\", constraint_setting = \":cs\")\n\
             filegroup(name = \"good\", srcs = [])\n\
             filegroup(name = \"maybe\", srcs = []{maybe_attrs})\n"
        )
    };
    w.write("BUILD", &build(""));
    // Compatible: repeated identical builds (the later ones reuse the cached check) skip nothing.
    for _ in 0..3 {
        let (code, _, err, _) = w.run(&["build", "//:all"]);
        assert_eq!(code, 0, "{err}");
        assert!(!err.contains("was skipped"), "{err}");
    }
    // An edit makes //:maybe incompatible: the check must run again.
    w.write("BUILD", &build(", target_compatible_with = [\":cv\"]"));
    for _ in 0..2 {
        let (code, _, err, _) = w.run(&["build", "//:all"]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("Target //:maybe was skipped"), "{err}");
    }
    let (code, _, err, _) = w.run(&["build", "//:maybe"]);
    assert_ne!(code, 0);
    assert!(
        err.contains(
            "Target //:maybe is incompatible and cannot be built, but was explicitly requested"
        ),
        "{err}"
    );
    // And back: the stale "incompatible" answer must not stick.
    w.write("BUILD", &build(""));
    let (code, _, err, _) = w.run(&["build", "//:all"]);
    assert_eq!(code, 0, "{err}");
    assert!(!err.contains("was skipped"), "{err}");
}

#[test]
fn target_compatible_with_select_constraint_value_and_alias() {
    let w = Ws::new("tcw-select-cv");
    w.write(
        "BUILD",
        r#"
constraint_setting(name = "os")
constraint_value(name = "linux", constraint_setting = ":os")
constraint_value(name = "windows", constraint_setting = ":os")
platform(name = "linux_platform", constraint_values = [":linux"])
platform(name = "windows_platform", constraint_values = [":windows"])

filegroup(
    name = "native",
    srcs = [],
    target_compatible_with = select({
        ":linux": [],
        "//conditions:default": [":linux"],
    }),
)
alias(name = "native_alias", actual = ":native")
filegroup(name = "plain", srcs = [])
alias(
    name = "select_alias",
    actual = ":plain",
    target_compatible_with = select({
        ":linux": [],
        "//conditions:default": [":linux"],
    }),
)
"#,
    );

    for target in ["//:native", "//:native_alias", "//:select_alias"] {
        let (code, _, err, _) = w.run(&["build", "--platforms=//:linux_platform", target]);
        assert_eq!(code, 0, "{target}: {err}");
        let (code, _, err, _) = w.run(&["build", "--platforms=//:windows_platform", target]);
        assert_ne!(code, 0, "{target}: {err}");
        assert!(err.contains("incompatible"), "{target}: {err}");
    }
}

#[test]
fn select_prefers_a_config_setting_over_a_bare_constraint_value_key() {
    // Bazel's `ConstraintValueInfo.configMatchingProvider` has no settings of its own, so any
    // config_setting that matches too refines it (protobuf selects on both
    // `@platforms//os:windows` and a compiler config_setting_group).
    let w = Ws::new("select-constraint-value-refined");
    w.write(
        "BUILD",
        r#"
constraint_setting(name = "os")
constraint_value(name = "windows", constraint_setting = ":os")
platform(name = "windows_platform", constraint_values = [":windows"])
config_setting(name = "flagged", values = {"define": "a=b"})
genrule(
    name = "g",
    outs = ["which.txt"],
    cmd = select({
        ":windows": "echo constraint > $@",
        ":flagged": "echo setting > $@",
    }),
)
"#,
    );
    let shell = shell_flag();
    let which = || {
        std::fs::read_to_string(w.bin_dir().join("which.txt"))
            .unwrap()
            .trim()
            .to_string()
    };
    let (code, _, err, _) = w.run(&["build", &shell, "--platforms=//:windows_platform", "//:g"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(which(), "constraint");
    let (code, _, err, _) = w.run(&[
        "build",
        &shell,
        "--platforms=//:windows_platform",
        "--define=a=b",
        "//:g",
    ]);
    assert_eq!(
        code, 0,
        "both keys match, the config_setting is more specific: {err}"
    );
    assert_eq!(which(), "setting");
}

#[test]
fn target_compatible_with_uses_transitioned_target_platform() {
    let w = Ws::new("tcw-transitioned-platform");
    w.write(
        "defs.bzl",
        r#"
def _to_windows_impl(settings, attr):
    return {"//command_line_option:platforms": ["//:windows_platform"]}

_to_windows = transition(
    implementation = _to_windows_impl,
    inputs = [],
    outputs = ["//command_line_option:platforms"],
)

def _wrap_impl(ctx):
    return [DefaultInfo(files = depset(ctx.files.dep))]

wrap = rule(
    implementation = _wrap_impl,
    attrs = {"dep": attr.label(cfg = _to_windows)},
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "wrap")
constraint_setting(name = "os")
constraint_value(name = "linux", constraint_setting = ":os")
constraint_value(name = "windows", constraint_setting = ":os")
platform(name = "linux_platform", constraint_values = [":linux"])
platform(name = "windows_platform", constraint_values = [":windows"])

filegroup(
    name = "native",
    srcs = [],
    target_compatible_with = select({
        ":windows": [":windows"],
        "//conditions:default": [":linux"],
    }),
)
alias(
    name = "native_alias",
    actual = ":native",
    target_compatible_with = select({
        ":windows": [":windows"],
        "//conditions:default": [":linux"],
    }),
)
wrap(name = "wrapped", dep = ":native_alias")
"#,
    );

    let (code, _, err, _) = w.run(&["build", "--platforms=//:linux_platform", "//:wrapped"]);
    assert_eq!(code, 0, "{err}");
}

#[test]
fn starlark_flag_alias_chain_and_compile_one_dependency() {
    let w = Ws::new("star-alias");
    w.write(
        "defs.bzl",
        r#"
BSI = provider(fields = ["value"])
def _f(ctx): return [BSI(value = ctx.build_setting_value)]
str_flag = rule(implementation = _f, build_setting = config.string(flag = True))
def _r(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, ctx.attr._f[BSI].value)
    return [DefaultInfo(files = depset([out]))]
my_rule = rule(implementation = _r, attrs = {"srcs": attr.label_list(allow_files = True), "_f": attr.label(default = "//:real_flag")})
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "str_flag", "my_rule")
str_flag(name = "real_flag", build_setting_default = "def")
alias(name = "flag_alias", actual = ":real_flag")
my_rule(name = "r", srcs = ["a.src"])
"#,
    );
    w.write("a.src", "hi");

    let (code, _, err, _) = w.run(&[
        "build",
        "--//:flag_alias=via_alias",
        "--compile_one_dependency",
        "a.src",
    ]);
    assert_eq!(code, 0, "{err}");
    let out_txt = std::fs::read_to_string(w.root.join(format!(
        "ob/execroot/_main/bazel-out/{}-fastbuild/bin/r.txt",
        zel_analysis::build_options::auto_host_cpu()
    )))
    .unwrap();
    assert_eq!(out_txt, "via_alias");
}

#[test]
fn run_alias_expands_args_location_and_missing_runfiles_fails_build() {
    let w = Ws::new("run-alias");
    w.write(
        "defs.bzl",
        r#"
def _bin(ctx):
    exe = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.symlink(output = exe, target_file = ctx.files.srcs[0], is_executable = True)
    return [DefaultInfo(executable = exe, files = depset([exe]), runfiles = ctx.runfiles(files = ctx.files.data))]
sh_bin = rule(
    implementation = _bin,
    executable = True,
    attrs = {
        "srcs": attr.label_list(allow_files = True),
        "data": attr.label_list(allow_files = True),
        "args": attr.string_list(),
    },
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "sh_bin")
sh_bin(name = "b", srcs = ["b.sh"], data = ["d.txt"], args = ["$(location :d.txt)"])
alias(name = "b_alias", actual = ":b")
sh_bin(name = "missing_data", srcs = ["b.sh"], data = ["nope.txt"])
"#,
    );
    w.write("b.sh", "#!/bin/sh\necho $@\n");
    w.write("d.txt", "data");

    let (code, _, err, req) = w.run(&["run", "//:b_alias"]);
    assert_eq!(code, 0, "{err}");
    let req = req.unwrap();
    let argv: Vec<String> = req
        .argv
        .iter()
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    assert!(argv.iter().any(|a| a == "./d.txt"), "{argv:?}");

    let (code2, _, err2, _) = w.run(&["build", "//:missing_data"]);
    assert_ne!(code2, 0);
    assert!(
        err2.contains("//:missing_data: missing input file '//:nope.txt'"),
        "{err2}"
    );
}

#[test]
fn config_options_accepts_java_language_version_and_test_suite_negative_subtraction() {
    let w = Ws::new("ts-neg");
    w.write(
        "defs.bzl",
        r##"
def _t(ctx):
    exe = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(exe, "#!/bin/sh\nexit 0\n", is_executable = True)
    return [DefaultInfo(executable = exe, files = depset([exe]))]
my_test = rule(implementation = _t, test = True)
"##,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "my_test")
my_test(name = "t1")
my_test(name = "t2")
test_suite(name = "ts", tests = [":t1", ":t2"])
config_setting(name = "j17", values = {"java_language_version": "17"})
filegroup(name = "sel", srcs = select({":j17": ["a.txt"], "//conditions:default": []}))
"#,
    );
    w.write("a.txt", "17");

    let (code, _, err, _) = w.run(&["build", "--java_language_version=17", "//:sel"]);
    assert_eq!(code, 0, "{err}");

    let (code2, _, err2, _) = w.run(&["test", "--", "//:ts", "-//:t1", "-//:t2"]);
    assert_eq!(code2, 4, "{err2}");
    assert!(
        err2.contains("All specified test targets were excluded by filters"),
        "{err2}"
    );
}

#[test]
fn build_info_translation_reads_execution_time_status_and_preserves_constant_metadata() {
    let w = Ws::new("build-info");
    let status_script = if cfg!(windows) {
        w.write(
            "status.bat",
            "@echo off\r\necho STABLE_CUSTOM v1.2.3 with spaces\r\necho BUILD_SCM_REVISION deadbeef\r\necho BUILD_SCM_STATUS clean\r\n",
        );
        "status.bat"
    } else {
        w.write(
            "status.sh",
            "#!/bin/sh\necho 'STABLE_CUSTOM v1.2.3 with spaces'\necho 'BUILD_SCM_REVISION deadbeef'\necho 'BUILD_SCM_STATUS clean'\n",
        );
        "status.sh"
    };
    w.write("tmpl_v.txt", "ts={TS};date={DATE};rev={REV}\n");
    w.write("tmpl_s.txt", "label={LBL};custom={CUSTOM}\n");
    let combine_snippet = if cfg!(windows) {
        let comspec = std::env::var("ComSpec")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".to_string())
            .replace('\\', "/");
        format!(
            r#"    ctx.actions.run(
        executable = "{comspec}",
        arguments = ["/d", "/s", "/c", "copy /y /b %s+%s %s >nul" % (vf.path.replace("/", "\\"), sf.path.replace("/", "\\"), combined.path.replace("/", "\\"))],
        inputs = [vf, sf],
        outputs = [combined],
        mnemonic = "CombineBuildInfo",
    )"#
        )
    } else {
        r#"    ctx.actions.run_shell(
        inputs = [vf, sf],
        outputs = [combined],
        command = "cat '%s' '%s' > '%s'" % (vf.path, sf.path, combined.path),
        mnemonic = "CombineBuildInfo",
    )"#
        .to_string()
    };
    w.write(
        "defs.bzl",
        &format!(
            r#"
def _tr_v(d):
    return {{
        "{{TS}}": d.get("BUILD_TIMESTAMP", "?"),
        "{{DATE}}": d.get("FORMATTED_DATE", "?"),
        "{{REV}}": d.get("BUILD_SCM_REVISION", "?"),
    }}

def _tr_s(d):
    return {{
        "{{LBL}}": d.get("BUILD_EMBED_LABEL", "?"),
        "{{CUSTOM}}": d.get("STABLE_CUSTOM", "?"),
    }}

def _impl(ctx):
    vf = ctx.actions.transform_version_file(
        transform_func = _tr_v,
        template = ctx.file.tv,
        output_file_name = "volatile_out.txt",
    )
    sf = ctx.actions.transform_info_file(
        transform_func = _tr_s,
        template = ctx.file.ts,
        output_file_name = "stable_out.txt",
    )
    combined = ctx.actions.declare_file("combined.txt")
{combine_snippet}
    return [DefaultInfo(files = depset([vf, sf, combined]))]

stamp_probe = rule(
    implementation = _impl,
    attrs = {{
        "tv": attr.label(default = ":tmpl_v.txt", allow_single_file = True),
        "ts": attr.label(default = ":tmpl_s.txt", allow_single_file = True),
    }},
)

def _cc_java_probe_impl(ctx):
    cc_p = ctx.attr.cc_bi[OutputGroupInfo]
    java_p = ctx.attr.java_bi[OutputGroupInfo]
    files = depset(transitive = [cc_p.non_redacted_build_info_files, java_p.non_redacted_build_info_files])
    return [DefaultInfo(files = files)]

cc_java_probe = rule(
    implementation = _cc_java_probe_impl,
    attrs = {{
        "cc_bi": attr.label(default = "@bazel_tools//tools/build_defs/build_info:cc_build_info"),
        "java_bi": attr.label(default = "@bazel_tools//tools/build_defs/build_info:java_build_info"),
    }},
)
"#
        ),
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "stamp_probe", "cc_java_probe")
stamp_probe(name = "probe")
cc_java_probe(name = "builtin_bi")
"#,
    );

    let status_flag = format!(
        "--workspace_status_command={}",
        PathFragment::create(w.ws.join(status_script).to_str().unwrap())
    );

    let (code1, _, err1, _) = w.run(&[
        "build",
        "--stamp",
        "--embed_label=rel-9.3.2",
        "--client_env=SOURCE_DATE_EPOCH=1700000000",
        &status_flag,
        "//:probe",
        "//:builtin_bi",
    ]);
    assert_eq!(code1, 0, "{err1}");

    let execroot = w.rt.dirs.execroot();
    let find_out = |name: &str| -> PathBuf {
        fn walk(dir: &std::path::Path, name: &str) -> Option<PathBuf> {
            for entry in std::fs::read_dir(dir).ok()?.flatten() {
                let p = entry.path();
                if p.file_name().is_some_and(|n| n == name) && p.is_file() {
                    return Some(p);
                }
                if p.is_dir() {
                    if let Some(found) = walk(&p, name) {
                        return Some(found);
                    }
                }
            }
            None
        }
        walk(std::path::Path::new(execroot.path_string()), name)
            .unwrap_or_else(|| panic!("missing output {name}"))
    };

    let v1 = std::fs::read_to_string(find_out("volatile_out.txt")).unwrap();
    let s1 = std::fs::read_to_string(find_out("stable_out.txt")).unwrap();
    let c1 = std::fs::read_to_string(find_out("combined.txt")).unwrap();
    assert_eq!(
        v1,
        "ts=1700000000;date=2023 Nov 14 22 13 20 Tue;rev=deadbeef\n"
    );
    assert_eq!(s1, "label=rel-9.3.2;custom=v1.2.3 with spaces\n");
    assert_eq!(c1, format!("{v1}{s1}"));

    let java_bi_props = std::fs::read_to_string(find_out("non_volatile_file.properties")).unwrap();
    assert!(
        java_bi_props.contains("build.label=rel-9.3.2"),
        "{java_bi_props}"
    );
    let cc_vol_hdr = std::fs::read_to_string(find_out("volatile_file.h")).unwrap();
    assert!(cc_vol_hdr.contains("1700000000"), "{cc_vol_hdr}");
    assert!(cc_vol_hdr.contains("deadbeef"), "{cc_vol_hdr}");

    // Rebuild with only volatile timestamp changed: `volatile_out.txt` updates unconditionally,
    // while `CombineBuildInfo` stays cached because `volatile_out.txt` has constant metadata.
    let explain_path = PathBuf::from(
        PathFragment::create(w.root.join("explain2.txt").to_str().unwrap()).path_string(),
    );
    let explain_flag = format!("--explain={}", explain_path.display());
    let (code2, _, err2, _) = w.run(&[
        "build",
        "--stamp",
        "--embed_label=rel-9.3.2",
        "--client_env=SOURCE_DATE_EPOCH=1700000500",
        &status_flag,
        &explain_flag,
        "//:probe",
    ]);
    assert_eq!(code2, 0, "{err2}");
    let v2 = std::fs::read_to_string(find_out("volatile_out.txt")).unwrap();
    let c2 = std::fs::read_to_string(find_out("combined.txt")).unwrap();
    assert!(v2.contains("ts=1700000500;"), "{v2}");
    assert!(
        c2.contains("ts=1700000000;"),
        "downstream action must not be invalidated solely by volatile constant-metadata change: {c2}"
    );
    let explain2 = std::fs::read_to_string(&explain_path).unwrap_or_default();
    assert!(!explain2.contains("CombineBuildInfo"), "{explain2}");

    // Rebuild with stable `--embed_label` changed (also exercising `~/` expansion via `--client_env=HOME`):
    // stable file changes, invalidating `CombineBuildInfo`, which then consumes both the new stable
    // output and the updated volatile output.
    let home_root_flag = format!(
        "--client_env=HOME={}",
        PathFragment::create(w.root.to_str().unwrap()).path_string()
    );
    let tilde_status_flag = format!("--workspace_status_command=~/ws/{status_script}");
    let (code3, _, err3, _) = w.run(&[
        "build",
        "--stamp",
        "--embed_label=rel-9.3.3",
        "--client_env=SOURCE_DATE_EPOCH=1700000900",
        &home_root_flag,
        &tilde_status_flag,
        "//:probe",
    ]);
    assert_eq!(code3, 0, "{err3}");
    let c3 = std::fs::read_to_string(find_out("combined.txt")).unwrap();
    assert!(c3.contains("ts=1700000900;"), "{c3}");
    assert!(c3.contains("label=rel-9.3.3;"), "{c3}");
}

#[test]
fn launcher_flag_alias_forwards_cc_and_default_providers_for_target_and_exec() {
    let w = Ws::new("java-launcher-alias");
    let rc_dir = w.root.join("rules_cc");
    std::fs::create_dir_all(rc_dir.join("cc/common")).unwrap();
    std::fs::write(
        rc_dir.join("MODULE.bazel"),
        "module(name = \"rules_cc\", version = \"0.2.25\")\n",
    )
    .unwrap();
    std::fs::write(rc_dir.join("cc/common/BUILD"), "").unwrap();
    std::fs::write(
        rc_dir.join("cc/common/cc_info.bzl"),
        "CcInfo = provider(fields = [\"tag\"])\n",
    )
    .unwrap();
    std::fs::write(
        rc_dir.join("cc/common/cc_common.bzl"),
        "CcLauncherInfo = provider(fields = [\"tag\"])\ncc_common = struct(launcher_provider = CcLauncherInfo)\n",
    )
    .unwrap();
    let rc_dir_starlark = PathFragment::create(rc_dir.to_str().unwrap())
        .path_string()
        .to_string();
    w.write(
        "MODULE.bazel",
        &format!(
            "module(name = \"w\")\nbazel_dep(name = \"rules_cc\", version = \"0.2.25\")\nlocal_path_override(module_name = \"rules_cc\", path = \"{rc_dir_starlark}\")\n"
        ),
    );
    w.write("data_t.txt", "target-data\n");
    w.write("data_h.txt", "host-data\n");
    w.write(
        "defs.bzl",
        r#"
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

CcLauncherInfo = cc_common.launcher_provider

def _fake_launcher_impl(ctx):
    exe = ctx.actions.declare_file(ctx.label.name + ".bin")
    ctx.actions.write(exe, ctx.attr.tag, is_executable = True)
    rf = ctx.runfiles(files = ctx.files.data)
    return [
        DefaultInfo(executable = exe, files = depset([exe]), runfiles = rf),
        CcInfo(tag = ctx.attr.tag),
        CcLauncherInfo(tag = ctx.attr.tag + "_LI"),
    ]

fake_launcher = rule(
    implementation = _fake_launcher_impl,
    executable = True,
    attrs = {
        "tag": attr.string(mandatory = True),
        "data": attr.label_list(allow_files = True),
    },
)

def _consumer_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".summary")
    t_has_cc = CcInfo in ctx.attr.target_alias
    t_has_li = CcLauncherInfo in ctx.attr.target_alias
    h_has_cc = CcInfo in ctx.attr.exec_alias
    h_has_li = CcLauncherInfo in ctx.attr.exec_alias
    t_tag = ctx.attr.target_alias[CcInfo].tag if t_has_cc else ""
    t_li = ctx.attr.target_alias[CcLauncherInfo].tag if t_has_li else ""
    h_tag = ctx.attr.exec_alias[CcInfo].tag if h_has_cc else ""
    h_li = ctx.attr.exec_alias[CcLauncherInfo].tag if h_has_li else ""
    t_files = [f.basename for f in ctx.attr.target_alias[DefaultInfo].files.to_list()]
    h_files = [f.basename for f in ctx.attr.exec_alias[DefaultInfo].files.to_list()]
    t_rf = [f.basename for f in ctx.attr.target_alias[DefaultInfo].default_runfiles.files.to_list()]
    h_rf = [f.basename for f in ctx.attr.exec_alias[DefaultInfo].default_runfiles.files.to_list()]
    ctx.actions.write(
        out,
        "t=%s,%s,%s,%s,%s,%s\nh=%s,%s,%s,%s,%s,%s\n" % (
            t_has_cc, t_has_li, t_tag, t_li, t_files, t_rf,
            h_has_cc, h_has_li, h_tag, h_li, h_files, h_rf,
        ),
    )
    return [DefaultInfo(files = depset([out]))]

consumer = rule(
    implementation = _consumer_impl,
    attrs = {
        "target_alias": attr.label(default = ":alias"),
        "exec_alias": attr.label(default = ":alias", cfg = "exec"),
    },
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load("@bazel_tools//tools/jdk:launcher_flag_alias.bzl", "launcher_flag_alias")
load(":defs.bzl", "fake_launcher", "consumer")
launcher_flag_alias(name = "alias")
fake_launcher(name = "tgt_launcher", tag = "TGT_L", data = ["data_t.txt"])
fake_launcher(name = "exec_launcher", tag = "EXEC_L", data = ["data_h.txt"])
consumer(name = "check")
"#,
    );

    // 1. Unset flags: `launcher_flag_alias` returns empty DefaultInfo without CcInfo/CcLauncherInfo.
    let (code0, _, err0, _) = w.run(&["build", "//:check"]);
    assert_eq!(code0, 0, "{err0}");

    let execroot = w.rt.dirs.execroot();
    let find_summary = || -> String {
        fn walk(dir: &std::path::Path) -> Option<PathBuf> {
            for entry in std::fs::read_dir(dir).ok()?.flatten() {
                let p = entry.path();
                if p.file_name().is_some_and(|n| n == "check.summary") && p.is_file() {
                    return Some(p);
                }
                if p.is_dir() {
                    if let Some(found) = walk(&p) {
                        return Some(found);
                    }
                }
            }
            None
        }
        let p = walk(std::path::Path::new(execroot.path_string())).expect("check.summary");
        std::fs::read_to_string(p).unwrap()
    };
    let s0 = find_summary();
    assert_eq!(s0, "t=False,False,,,[],[]\nh=False,False,,,[],[]\n");

    // 2. `--java_launcher` (relative `:tgt_launcher`) and `--host_java_launcher` (`//:exec_launcher`):
    // target alias forwards `tgt_launcher`, exec alias forwards `exec_launcher`.
    let (code1, _, err1, _) = w.run(&[
        "build",
        "--java_launcher=:tgt_launcher",
        "--host_java_launcher=//:exec_launcher",
        "//:check",
    ]);
    assert_eq!(code1, 0, "{err1}");
    let s1 = find_summary();
    assert_eq!(
        s1,
        "t=True,True,TGT_L,TGT_L_LI,[\"tgt_launcher.bin\"],[\"tgt_launcher.bin\", \"data_t.txt\"]\nh=True,True,EXEC_L,EXEC_L_LI,[\"exec_launcher.bin\"],[\"exec_launcher.bin\", \"data_h.txt\"]\n"
    );
}

#[test]
fn wave5_coverage_build_tags_invocation_id_bep_residue_and_workspace_status() {
    let w = Ws::new("w5b");
    let bin_dir = w.root.join(format!(
        "ob/execroot/_main/bazel-out/{}-fastbuild/bin",
        zel_analysis::build_options::auto_host_cpu()
    ));
    w.write(
        "defs.bzl",
        r##"
def _cov_check(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".info")
    # Also verify allow_unresolved_symlinks defaults to True on attr.label_list:
    ctx.actions.write(
        out,
        "cov=%s\n" % ctx.coverage_instrumented(),
    )
    return [DefaultInfo(files = depset([out]))]

cov_rule = rule(
    implementation = _cov_check,
    attrs = {"deps": attr.label_list(allow_files = True)},
)

def _sym(ctx):
    lnk = ctx.actions.declare_symlink(ctx.label.name + ".lnk")
    ctx.actions.symlink(output = lnk, target_path = "dangling/target")
    return [DefaultInfo(files = depset([lnk]))]

sym_rule = rule(implementation = _sym)

def _write_out(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".out")
    ctx.actions.write(out, ctx.attr.val + "\n")
    return [DefaultInfo(files = depset([out]))]

write_rule = rule(
    implementation = _write_out,
    attrs = {"val": attr.string(default = "x")},
)

def _bin(ctx):
    exe = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(exe, "#!/bin/sh\nexit 0\n", is_executable = True)
    rf = ctx.runfiles(files = ctx.files.data)
    return [DefaultInfo(executable = exe, files = depset([exe]), runfiles = rf)]

my_bin = rule(implementation = _bin, executable = True, attrs = {"data": attr.label_list(allow_files = True)})
my_test = rule(implementation = _bin, test = True, attrs = {"data": attr.label_list(allow_files = True)})
"##,
    );
    w.write(
        "pkg/BUILD",
        r#"
load("//:defs.bzl", "cov_rule", "sym_rule", "write_rule", "my_bin", "my_test")
sym_rule(name = "unresolved")
cov_rule(name = "c", deps = [":unresolved"])
write_rule(name = "g_a", val = "a", tags = ["alpha"])
my_test(name = "g_b", local = True)
my_bin(name = "runner")
my_test(name = "my_sh_test", data = ["d.txt"])
"#,
    );
    w.write("pkg/runner.sh", "#!/bin/sh\nexit 0\n");
    w.write("pkg/d.txt", "hello");
    w.write("status.sh", "#!/bin/sh\necho STABLE_FOO $MY_STATUS_VAR\n");

    // 1. allow_unresolved_symlinks defaults to True + coverage_instrumented honors default filter.
    let (code, _, err, _) = w.run(&["coverage", "//pkg:c"]);
    assert_eq!(code, 4, "{err}");
    assert!(
        err.contains("Using default value for --instrumentation_filter: \"^//pkg[/:]\"."),
        "{err}"
    );
    let cov_txt = std::fs::read_to_string(bin_dir.join("pkg/c.info")).unwrap();
    assert_eq!(cov_txt.trim(), "cov=True");

    // 2. --build_tag_filters uses OR for positive filters and recognizes `local = True`/`1` as `local` tag.
    let (code, _, err, _) = w.run(&[
        "build",
        "--build_tag_filters=alpha,local",
        "//pkg:g_a",
        "//pkg:g_b",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(bin_dir.join("pkg/g_a.out").exists());
    assert!(bin_dir.join("pkg/g_b").exists());

    // 3. --invocation_id honored in BEP & command-<uuid>.profile.gz symlinked by command.profile.gz,
    //    and `bazel build` materializes .runfiles for sh_test when --build_runfile_links=true.
    let bep_json = w.root.join("run_bep.json");
    let custom_inv = "11111111-2222-4333-8444-555555555555";
    let (code, _, err, _) = w.run(&[
        "build",
        &format!("--invocation_id={custom_inv}"),
        "//pkg:my_sh_test",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(
        w.root
            .join(format!("ob/command-{custom_inv}.profile.gz"))
            .exists(),
        "per-invocation profile should exist"
    );
    assert!(w.root.join("ob/command.profile.gz").exists());
    assert!(
        bin_dir.join("pkg/my_sh_test.runfiles").is_dir(),
        "bazel build should materialize test runfiles tree"
    );

    // 4. `bazel run` BEP redacts post-`--` arguments to REDACTED by default.
    let (code, _, err, req) = w.run(&[
        "run",
        &format!("--build_event_json_file={}", bep_json.display()),
        "//pkg:runner",
        "--",
        "--secret_token=xyz",
        "arg2",
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(req.is_some());
    let bep_str = std::fs::read_to_string(&bep_json).unwrap();
    assert!(bep_str.contains("REDACTED"), "{bep_str}");
    assert!(!bep_str.contains("secret_token"), "{bep_str}");

    // 5. workspace_status_command receives --client_env and honors SOURCE_DATE_EPOCH without
    //    clobbering unchanged stable-status.txt (including absolute paths containing spaces and
    //    platform separators).
    w.write(
        "status dir/status.sh",
        "#!/bin/sh\necho STABLE_FOO $MY_STATUS_VAR\n",
    );
    let status_cmd = if cfg!(windows) {
        w.write(
            "status dir/status.bat",
            "@echo off\r\necho STABLE_FOO %MY_STATUS_VAR%\r\n",
        );
        w.ws.join("status dir")
            .join("status.bat")
            .display()
            .to_string()
    } else {
        w.ws.join("status dir")
            .join("status.sh")
            .display()
            .to_string()
    };
    let (code, _, err, _) = w.run(&[
        "build",
        "--stamp",
        &format!("--workspace_status_command={status_cmd}"),
        "--client_env=MY_STATUS_VAR=from_client",
        "--client_env=SOURCE_DATE_EPOCH=1700000000",
        "//pkg:g_a",
    ]);
    assert_eq!(code, 0, "{err}");
    let stable =
        std::fs::read_to_string(w.root.join("ob/execroot/_main/bazel-out/stable-status.txt"))
            .unwrap();
    assert!(stable.contains("STABLE_FOO from_client"), "{stable}");
    let volatile = std::fs::read_to_string(
        w.root
            .join("ob/execroot/_main/bazel-out/volatile-status.txt"),
    )
    .unwrap();
    assert!(
        volatile.contains("BUILD_TIMESTAMP 1700000000"),
        "{volatile}"
    );

    #[cfg(windows)]
    {
        let has_git_bash = [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
            r"C:\msys64\usr\bin\bash.exe",
        ]
        .iter()
        .any(|p| std::path::Path::new(p).is_file());
        if has_git_bash {
            let win_sh_cmd =
                w.ws.join("status dir")
                    .join("status.sh")
                    .display()
                    .to_string();
            let (code_sh, _, err_sh, _) = w.run(&[
                "build",
                "--stamp",
                &format!("--workspace_status_command={win_sh_cmd}"),
                "--client_env=MY_STATUS_VAR=from_win_sh",
                "--client_env=SOURCE_DATE_EPOCH=1700000000",
                "//pkg:g_a",
            ]);
            assert_eq!(code_sh, 0, "{err_sh}");
            let stable_sh = std::fs::read_to_string(
                w.root.join("ob/execroot/_main/bazel-out/stable-status.txt"),
            )
            .unwrap();
            assert!(stable_sh.contains("STABLE_FOO from_win_sh"), "{stable_sh}");
        }
    }

    // 6. --query_file decodes ISO-8859-1 bytes cleanly.
    let qfile = w.root.join("latin1.q");
    std::fs::write(&qfile, b"//pkg:g_a\n").unwrap();
    let (code, out, err, _) = w.run(&["query", &format!("--query_file={}", qfile.display())]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "//pkg:g_a");
}

#[test]
fn actions_write_expands_tree_artifact_args_via_in_memory_fs() {
    use zel_analysis::BuildConfigurationKey;
    use zel_cmdline::Label;
    use zel_events::Reporter;
    use zel_exec::{execute_action_with, CompactPersistentActionCache, ExecOptions};
    use zel_packages::{LoaderConfig, PackageLoader, SimpleRepoResolver};
    use zel_rules::{AnalysisConfig, TargetResolver};
    use zel_vfs::InMemoryFileSystem;

    let fs = Arc::new(InMemoryFileSystem::default());
    let ws = PathFragment::create("/virtual/ws");
    fs.create_directory_and_parents(&ws).unwrap();
    fs.write_file(
        &ws.get_relative_str("MODULE.bazel"),
        b"module(name = \"m\")\n",
    )
    .unwrap();
    fs.write_file(
        &ws.get_relative_str("defs.bzl"),
        br#"
def _impl(ctx):
    tree = ctx.actions.declare_directory(ctx.label.name + "_tree")
    ctx.actions.run_shell(
        outputs = [tree],
        command = "mkdir -p %s" % tree.path,
    )
    out_shell = ctx.actions.declare_file(ctx.label.name + ".shell.params")
    a1 = ctx.actions.args()
    a1.add_all([tree])
    ctx.actions.write(out_shell, a1)

    out_flags = ctx.actions.declare_file(ctx.label.name + ".flags.params")
    a2 = ctx.actions.args()
    a2.set_param_file_format("flag_per_line")
    a2.add_all("--srcs", [tree])
    ctx.actions.write(out_flags, a2)
    return [DefaultInfo(files = depset([out_shell, out_flags]))]

tree_writer = rule(implementation = _impl)
"#,
    )
    .unwrap();
    fs.write_file(
        &ws.get_relative_str("BUILD"),
        b"load(\":defs.bzl\", \"tree_writer\")\ntree_writer(name = \"tw\")\n",
    )
    .unwrap();

    let lc = LoaderConfig::new(
        fs as Arc<dyn FileSystem>,
        Arc::new(SimpleRepoResolver::new(ws)),
    );
    let resolver = TargetResolver::new(PackageLoader::new(lc), AnalysisConfig::new());
    let cfg = BuildConfigurationKey::target("k8", "fastbuild");
    let ct = resolver
        .analyze(&Label::parse_canonical("//:tw").unwrap(), &cfg)
        .unwrap();

    // Populate the tree artifact strictly inside `exec_fs` (never touching host disk).
    let exec_fs = InMemoryFileSystem::default();
    let execroot = PathFragment::create("/virtual/execroot/_main");
    let tree_art = ct
        .typed_actions
        .iter()
        .flat_map(|a| a.outputs.iter())
        .find(|o| o.is_tree_artifact)
        .unwrap()
        .clone();
    let tree_dir = execroot.get_relative(&tree_art.exec_path);
    exec_fs
        .create_directory_and_parents(&tree_dir.get_relative_str("sub"))
        .unwrap();
    exec_fs
        .write_file(&tree_dir.get_relative_str("z.cc"), b"int z;")
        .unwrap();
    exec_fs
        .write_file(&tree_dir.get_relative_str("sub/a space.cc"), b"int a;")
        .unwrap();

    let cache = CompactPersistentActionCache::new();
    let reporter = Reporter::new();
    let opts = ExecOptions::default();
    for act in &ct.actions {
        if act.mnemonic() == "FileWrite" {
            let res =
                execute_action_with(act, &execroot, &exec_fs, &cache, &reporter, &opts).unwrap();
            assert!(res.succeeded(), "{:?}", res.failure);
        }
    }

    let tree_prefix = tree_art.exec_path.path_string();
    let shell_out = ct
        .default_info
        .files
        .iter()
        .find(|f| f.exec_path.path_string().ends_with(".shell.params"))
        .unwrap();
    let flags_out = ct
        .default_info
        .files
        .iter()
        .find(|f| f.exec_path.path_string().ends_with(".flags.params"))
        .unwrap();

    let shell_text = String::from_utf8(
        exec_fs
            .read_file(&execroot.get_relative(&shell_out.exec_path))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        shell_text,
        format!("'{tree_prefix}/sub/a space.cc'\n{tree_prefix}/z.cc\n")
    );

    let flags_text = String::from_utf8(
        exec_fs
            .read_file(&execroot.get_relative(&flags_out.exec_path))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        flags_text,
        format!("--srcs={tree_prefix}/sub/a space.cc {tree_prefix}/z.cc\n")
    );
}

#[test]
fn flag_per_line_spilled_param_file_expands_tree_artifacts_end_to_end() {
    use zel_analysis::BuildConfigurationKey;
    use zel_cmdline::Label;
    use zel_events::Reporter;
    use zel_exec::{execute_action_with, CompactPersistentActionCache, ExecOptions};
    use zel_packages::{LoaderConfig, PackageLoader, SimpleRepoResolver};
    use zel_rules::{AnalysisConfig, TargetResolver};
    use zel_vfs::InMemoryFileSystem;

    let fs = Arc::new(InMemoryFileSystem::default());
    let ws = PathFragment::create("/virtual/ws");
    fs.create_directory_and_parents(&ws).unwrap();
    fs.write_file(
        &ws.get_relative_str("MODULE.bazel"),
        b"module(name = \"m\")\n",
    )
    .unwrap();
    fs.write_file(
        &ws.get_relative_str("defs.bzl"),
        br##"
def _impl(ctx):
    tree_before = ctx.actions.declare_directory("tree_before")
    tree_fmt = ctx.actions.declare_directory("tree_fmt")
    tree_pos_single = ctx.actions.declare_directory("tree_pos_single")
    tree_pos_multi = ctx.actions.declare_directory("tree_pos_multi")
    for d in [tree_before, tree_fmt, tree_pos_single, tree_pos_multi]:
        ctx.actions.run_shell(outputs = [d], command = "mkdir -p " + d.path)

    tool = ctx.actions.declare_file("tool.sh")
    ctx.actions.write(tool, "#!/bin/sh\n", is_executable = True)
    out = ctx.actions.declare_file("result.out")

    args = ctx.actions.args()
    args.set_param_file_format("flag_per_line")
    args.use_param_file("@%s", use_always = True)
    args.add("--header", "val")
    args.add("static_pos")
    args.add_all([tree_before], before_each = "--input")
    args.add_all([tree_fmt], format_each = "--input=%s")
    args.add_all([tree_pos_single])
    args.add_all([tree_pos_multi])

    ctx.actions.run(
        executable = tool,
        inputs = [tree_before, tree_fmt, tree_pos_single, tree_pos_multi],
        outputs = [out],
        arguments = [args],
    )
    return [DefaultInfo(files = depset([out]))]

tree_flag_rule = rule(implementation = _impl)
"##,
    )
    .unwrap();
    fs.write_file(
        &ws.get_relative_str("BUILD"),
        b"load(\":defs.bzl\", \"tree_flag_rule\")\ntree_flag_rule(name = \"tf\")\n",
    )
    .unwrap();

    let lc = LoaderConfig::new(
        fs as Arc<dyn FileSystem>,
        Arc::new(SimpleRepoResolver::new(ws)),
    );
    let resolver = TargetResolver::new(PackageLoader::new(lc), AnalysisConfig::new());
    let cfg = BuildConfigurationKey::target("k8", "fastbuild");
    let ct = resolver
        .analyze(&Label::parse_canonical("//:tf").unwrap(), &cfg)
        .unwrap();

    let exec_fs = InMemoryFileSystem::default();
    let execroot = PathFragment::create("/virtual/execroot/_main");
    let find_tree = |suffix: &str| {
        ct.typed_actions
            .iter()
            .flat_map(|a| a.outputs.iter())
            .find(|o| o.is_tree_artifact && o.exec_path.path_string().ends_with(suffix))
            .unwrap()
            .exec_path
            .clone()
    };
    let tb = find_tree("/tree_before");
    let tf = find_tree("/tree_fmt");
    let tps = find_tree("/tree_pos_single");
    let tpm = find_tree("/tree_pos_multi");
    for t in [&tb, &tf, &tps, &tpm] {
        exec_fs
            .create_directory_and_parents(&execroot.get_relative(t))
            .unwrap();
    }

    exec_fs
        .write_file(&execroot.get_relative(&tb).get_relative_str("a.in"), b"a")
        .unwrap();
    exec_fs
        .write_file(&execroot.get_relative(&tb).get_relative_str("b.in"), b"b")
        .unwrap();
    exec_fs
        .write_file(&execroot.get_relative(&tf).get_relative_str("c.in"), b"c")
        .unwrap();
    exec_fs
        .write_file(&execroot.get_relative(&tf).get_relative_str("d.in"), b"d")
        .unwrap();
    exec_fs
        .write_file(
            &execroot.get_relative(&tps).get_relative_str("only.in"),
            b"o",
        )
        .unwrap();
    exec_fs
        .write_file(
            &execroot.get_relative(&tpm).get_relative_str("first.in"),
            b"1",
        )
        .unwrap();
    exec_fs
        .write_file(
            &execroot.get_relative(&tpm).get_relative_str("second.in"),
            b"2",
        )
        .unwrap();

    let cache = CompactPersistentActionCache::new();
    let reporter = Reporter::new();
    let opts = ExecOptions::default();
    let spawn = ct
        .typed_actions
        .iter()
        .find(|a| {
            a.outputs
                .iter()
                .any(|o| o.exec_path.path_string().ends_with("/result.out"))
        })
        .expect("spawn action for result.out");
    let expanded = spawn
        .expand_command_line(&|dir| {
            let root = execroot.get_relative(&PathFragment::create(dir));
            let mut entries: Vec<String> = exec_fs
                .readdir(&root)
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|d| d.name)
                .collect();
            entries.sort();
            Ok(entries
                .into_iter()
                .map(|name| format!("{dir}/{name}"))
                .collect())
        })
        .unwrap();
    let lowered = expanded.lower();
    for act in &lowered {
        if act.mnemonic() == "FileWrite" {
            let res =
                execute_action_with(act, &execroot, &exec_fs, &cache, &reporter, &opts).unwrap();
            assert!(res.succeeded(), "{:?}", res.failure);
        }
    }

    let out_art = ct
        .default_info
        .files
        .iter()
        .find(|f| f.exec_path.path_string().ends_with("/result.out"))
        .unwrap();
    let params_rel = PathFragment::create(&format!("{}-0.params", out_art.exec_path.path_string()));
    let params_text = String::from_utf8(
        exec_fs
            .read_file(&execroot.get_relative(&params_rel))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        params_text,
        format!(
            "--header=val\n--input={tb}/a.in --input {tb}/b.in\n--input={tf}/c.in=--input={tf}/d.in\n",
            tb = tb.path_string(),
            tf = tf.path_string(),
        )
    );

    let spawn_meta = lowered
        .iter()
        .find(|a| {
            a.outputs()
                .iter()
                .any(|o| o.exec_path.path_string().ends_with("/result.out"))
        })
        .expect("spawn action for result.out");
    let zel_analysis::ActionAnalysisMetadata::SpawnAction { ref argv, .. } = *spawn_meta else {
        panic!("expected SpawnAction");
    };
    assert_eq!(
        &argv[1..],
        &[
            format!("@{}", params_rel.path_string()),
            "static_pos".to_string(),
            format!("{}/only.in", tps.path_string()),
            format!("{tpm}/first.in={tpm}/second.in", tpm = tpm.path_string()),
        ]
    );

    #[cfg(unix)]
    {
        let w = Ws::new("flag-per-line-trees");
        w.write(
            "defs.bzl",
            r##"
def _impl(ctx):
    tree_before = ctx.actions.declare_directory("tree_before")
    tree_fmt = ctx.actions.declare_directory("tree_fmt")
    tree_pos = ctx.actions.declare_directory("tree_pos")
    ctx.actions.run_shell(
        outputs = [tree_before, tree_fmt, tree_pos],
        command = (
            "mkdir -p {tb} {tf} {tp} && "
            + ": > {tb}/a.in && : > {tb}/b.in && "
            + ": > {tf}/c.in && : > {tp}/only.in"
        ).format(tb = tree_before.path, tf = tree_fmt.path, tp = tree_pos.path),
    )

    tool = ctx.actions.declare_file("capture.sh")
    out = ctx.actions.declare_file("captured.txt")
    ctx.actions.write(
        tool,
        "#!/bin/sh\nset -eu\npfile=\"${1#@}\"\n{\n  printf 'ARGV:'\n  printf ' <%s>' \"$@\"\n  printf '\\nPARAMS:\\n'\n  cat \"$pfile\"\n} > " + out.path + "\n",
        is_executable = True,
    )

    args = ctx.actions.args()
    args.set_param_file_format("flag_per_line")
    args.use_param_file("@%s", use_always = True)
    args.add_all([tree_before], before_each = "--input")
    args.add_all([tree_fmt], format_each = "--input=%s")
    args.add_all([tree_pos])

    ctx.actions.run(
        executable = tool,
        inputs = [tree_before, tree_fmt, tree_pos],
        outputs = [out],
        arguments = [args],
    )
    return [DefaultInfo(files = depset([out]))]

capture_rule = rule(implementation = _impl)
"##,
        );
        w.write(
            "BUILD",
            "load(':defs.bzl', 'capture_rule')\ncapture_rule(name = 'cap')\n",
        );
        let (code, _stdout, stderr, _) = w.run(&["build", "//:cap"]);
        assert_eq!(code, 0, "build failed: {stderr}");
        let captured_path = w.ws.join("bazel-bin/captured.txt");
        let captured = std::fs::read_to_string(&captured_path).unwrap();
        assert!(
            captured.contains("/tree_pos/only.in>\nPARAMS:\n"),
            "positional tree path missing from argv: {captured}"
        );
        assert!(
            captured.contains("--input=")
                && captured.contains("/tree_before/a.in --input ")
                && captured.contains("/tree_before/b.in\n"),
            "before_each tree values missing from param file: {captured}"
        );
        assert!(
            captured.contains("/tree_fmt/c.in\n"),
            "format_each tree value missing from param file: {captured}"
        );
    }
}

#[test]
fn map_directory_executes_expanded_subactions_end_to_end() {
    let w = Ws::new("map-dir-e2e");

    // Compile two small cross-platform helper binaries via `rustc` so this test works on
    // Linux, macOS (`darwin-sandbox`), and Windows (`windows-latest`) without `/bin/sh`.
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    let make_tree_name = format!("make_tree{exe_suffix}");
    let map_tool_name = format!("map_tool{exe_suffix}");

    let make_tree_src = w.root.join("make_tree.rs");
    std::fs::write(
        &make_tree_src,
        r#"
fn main() {
    let out_dir = std::env::args().nth(1).expect("out_dir");
    let root = std::path::Path::new(&out_dir);
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("alpha.txt"), "alpha-body").unwrap();
    std::fs::write(root.join("sub").join("beta.txt"), "beta-body").unwrap();
}
"#,
    )
    .unwrap();
    let status =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg(&make_tree_src)
            .arg("-o")
            .arg(w.ws.join(&make_tree_name))
            .status()
            .expect("rustc must be available");
    assert!(status.success(), "compiling make_tree helper failed");

    let map_tool_src = w.root.join("map_tool.rs");
    std::fs::write(
        &map_tool_src,
        r#"
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let in_file = &args[1];
    let hdr_file = &args[2];
    let out_file = &args[3];
    let rel = &args[4];
    let prefix = &args[5];
    let stage = std::env::var("MAP_STAGE").unwrap_or_else(|_| "missing".to_string());
    let body = std::fs::read_to_string(in_file).unwrap();
    let hdr = std::fs::read_to_string(hdr_file).unwrap();
    std::fs::write(
        out_file,
        format!("{prefix}:{stage}:{}:{rel}:{body}", hdr.trim()),
    )
    .unwrap();
}
"#,
    )
    .unwrap();
    let status =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg(&map_tool_src)
            .arg("-o")
            .arg(w.ws.join(&map_tool_name))
            .status()
            .expect("rustc must be available");
    assert!(status.success(), "compiling map_tool helper failed");

    w.write("hdr.txt", "v1\n");
    w.write(
        "defs.bzl",
        r#"
def _expand_stage(template_ctx, *, input_directories, output_directories, additional_inputs, tools, additional_params):
    src = input_directories["src"]
    dst = output_directories["dst"]
    hdr = additional_inputs["hdr"]
    mapper = tools["mapper"]
    prefix = additional_params["prefix"]
    for child in src.children:
        rel = child.tree_relative_path
        out = template_ctx.declare_file(rel + ".mapped", directory = dst)
        args = template_ctx.args()
        args.add(child)
        args.add(hdr)
        args.add(out)
        args.add(rel)
        args.add(prefix)
        template_ctx.run(
            outputs = [out],
            inputs = [child, hdr],
            executable = mapper.executable,
            tools = [mapper],
            arguments = [args],
            progress_message = "Mapping " + rel,
        )

def _bad_return_expand(template_ctx, *, input_directories, output_directories, additional_inputs, tools, additional_params):
    return "unexpected"

def _pipeline_impl(ctx):
    raw_dir = ctx.actions.declare_directory(ctx.label.name + "_raw")
    mk_args = ctx.actions.args()
    mk_args.add(raw_dir.path)
    ctx.actions.run(
        outputs = [raw_dir],
        executable = ctx.executable.make_tree,
        arguments = [mk_args],
    )
    if ctx.attr.bad_return:
        bad_dir = ctx.actions.declare_directory(ctx.label.name + "_bad")
        ctx.actions.map_directory(
            input_directories = {"src": raw_dir},
            output_directories = {"dst": bad_dir},
            implementation = _bad_return_expand,
        )
        return [DefaultInfo(files = depset([bad_dir]))]

    stage1_dir = ctx.actions.declare_directory(ctx.label.name + "_stage1")
    ctx.actions.map_directory(
        input_directories = {"src": raw_dir},
        output_directories = {"dst": stage1_dir},
        additional_inputs = {"hdr": ctx.file.hdr},
        tools = {"mapper": ctx.attr.map_tool.files_to_run},
        additional_params = {"prefix": "S1", "version": 1, "active": True},
        env = {"MAP_STAGE": "one"},
        mnemonic = "MapStageOne",
        execution_requirements = {"no-remote": "1"},
        implementation = _expand_stage,
    )

    stage2_dir = ctx.actions.declare_directory(ctx.label.name + "_stage2")
    ctx.actions.map_directory(
        input_directories = {"src": stage1_dir},
        output_directories = {"dst": stage2_dir},
        additional_inputs = {"hdr": ctx.file.hdr},
        tools = {"mapper": ctx.attr.map_tool.files_to_run},
        additional_params = {"prefix": "S2"},
        env = {"MAP_STAGE": "two"},
        mnemonic = "MapStageTwo",
        implementation = _expand_stage,
    )
    return [DefaultInfo(files = depset([stage2_dir]))]

pipeline = rule(
    implementation = _pipeline_impl,
    attrs = {
        "make_tree": attr.label(executable = True, cfg = "exec", allow_single_file = True, mandatory = True),
        "map_tool": attr.label(executable = True, cfg = "exec", allow_single_file = True, mandatory = True),
        "hdr": attr.label(allow_single_file = True, mandatory = True),
        "bad_return": attr.bool(default = False),
    },
)
"#,
    );
    w.write(
        "BUILD",
        &format!(
            r#"
load(":defs.bzl", "pipeline")
exports_files(["{make_tree_name}", "{map_tool_name}", "hdr.txt"])
pipeline(
    name = "mapped",
    make_tree = ":{make_tree_name}",
    map_tool = ":{map_tool_name}",
    hdr = ":hdr.txt",
)
pipeline(
    name = "bad_ret",
    make_tree = ":{make_tree_name}",
    map_tool = ":{map_tool_name}",
    hdr = ":hdr.txt",
    bad_return = True,
)
"#
        ),
    );

    let (code, _, err, _) = w.run(&["build", "//:mapped"]);
    assert_eq!(code, 0, "map_directory build failed: {err}");

    let bin_dir = w.bin_dir().join("mapped_stage2");
    #[cfg(unix)]
    assert!(
        w.ws.join("bazel-bin")
            .join("mapped_stage2")
            .join("alpha.txt.mapped.mapped")
            .exists(),
        "expected bazel-bin convenience symlink on unix"
    );
    let alpha_out =
        std::fs::read_to_string(bin_dir.join("alpha.txt.mapped.mapped")).expect("alpha output");
    let beta_out = std::fs::read_to_string(bin_dir.join("sub").join("beta.txt.mapped.mapped"))
        .expect("nested beta output");
    assert_eq!(
        alpha_out,
        "S2:two:v1:alpha.txt.mapped:S1:one:v1:alpha.txt:alpha-body"
    );
    assert_eq!(
        beta_out,
        "S2:two:v1:sub/beta.txt.mapped:S1:one:v1:sub/beta.txt:beta-body"
    );

    // Modify `hdr.txt` and rebuild to verify incremental invalidation of `map_directory`.
    w.write("hdr.txt", "v2\n");
    let (code2, _, err2, _) = w.run(&["build", "//:mapped"]);
    assert_eq!(code2, 0, "incremental map_directory build failed: {err2}");
    let alpha_v2 =
        std::fs::read_to_string(bin_dir.join("alpha.txt.mapped.mapped")).expect("alpha v2 output");
    assert_eq!(
        alpha_v2,
        "S2:two:v2:alpha.txt.mapped:S1:one:v2:alpha.txt:alpha-body"
    );

    // Non-None return value from `map_directory` implementation fails execution cleanly.
    let (code3, _, err3, _) = w.run(&["build", "//:bad_ret"]);
    assert_ne!(code3, 0, "expected non-None return to fail execution");
    assert!(
        err3.contains("may not return a non-None value"),
        "unexpected error: {err3}"
    );
}

#[test]
fn darwin_unix_cc_toolchain_config_and_bazel_tools_osx_analyze_on_all_hosts() {
    let w = Ws::new("darwin-cc-tc");
    w.write(
        "MODULE.bazel",
        "module(name = \"w\")\nbazel_dep(name = \"rules_cc\", version = \"0.2.17\")\n",
    );
    w.write(
        "BUILD",
        r#"
load("@bazel_tools//tools/cpp:unix_cc_toolchain_config.bzl", "cc_toolchain_config")

[
    cc_toolchain_config(
        name = "cfg_" + cpu,
        cpu = cpu,
        compiler = "clang",
        toolchain_identifier = "local_" + cpu,
        host_system_name = "local",
        target_system_name = "apple-macosx",
        target_libc = "macosx",
        abi_version = cpu,
        abi_libc_version = cpu,
        tool_paths = {
            "ar": "/usr/bin/libtool",
            "cpp": "/usr/bin/cpp",
            "gcc": "/usr/bin/clang",
            "gcov": "/usr/bin/gcov",
            "ld": "/usr/bin/ld",
            "nm": "/usr/bin/nm",
            "objdump": "/usr/bin/objdump",
            "strip": "/usr/bin/strip",
        },
    )
    for cpu in ["darwin_x86_64", "darwin_arm64"]
]
"#,
    );

    let (code, _, err, _) = w.run(&[
        "build",
        "--nobuild",
        "--cpu=darwin_arm64",
        "//:cfg_darwin_x86_64",
        "//:cfg_darwin_arm64",
        "@bazel_tools//tools/osx:xcode_version_flag",
        "@bazel_tools//tools/osx:macos_sdk_version_flag",
    ]);
    assert_eq!(code, 0, "darwin cc_toolchain_config analysis failed: {err}");
}

#[test]
fn allow_analysis_failures_cli_flag_returns_analysis_failure_info_end_to_end() {
    let w = Ws::new("allow-analysis-failures-e2e");
    w.write("MODULE.bazel", "module(name = \"w\")\n");
    w.write(
        "defs.bzl",
        r#"
def _bad_impl(ctx):
    fail("deliberate starlark rule failure")

bad_rule = rule(implementation = _bad_impl)

def _dep_wrap_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, "unreachable")
    return [DefaultInfo(files = depset([out]))]

dep_wrap = rule(
    implementation = _dep_wrap_impl,
    attrs = {"dep": attr.label()},
)

def _inspector_impl(ctx):
    tut = ctx.attr.target_under_test
    has_info = AnalysisFailureInfo in tut
    causes = tut[AnalysisFailureInfo].causes.to_list() if has_info else []
    msg = ";".join([str(c.label) + ":" + c.message for c in causes])
    ok = has_info and len(causes) == 1 and "deliberate starlark rule failure" in msg
    return [AnalysisTestResultInfo(success = ok, message = msg)]

inspector_test = rule(
    implementation = _inspector_impl,
    analysis_test = True,
    attrs = {"target_under_test": attr.label()},
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "bad_rule", "dep_wrap", "inspector_test")

bad_rule(name = "bad")
dep_wrap(name = "wrapped", dep = ":bad")
inspector_test(name = "inspect_wrapped", target_under_test = ":wrapped")
"#,
    );

    // Without `--allow_analysis_failures`, `:wrapped` fails analysis.
    let (fail_code, _, fail_err, _) = w.run(&["build", "//:wrapped"]);
    assert_ne!(
        fail_code, 0,
        "expected build without --allow_analysis_failures to fail"
    );
    assert!(
        fail_err.contains("deliberate starlark rule failure"),
        "unexpected error: {fail_err}"
    );

    // With `--allow_analysis_failures`, both `:wrapped` and `analysis_test` `:inspect_wrapped`
    // build cleanly and record `AnalysisFailureInfo` from `:bad` on every platform!
    let (build_code, _, build_err, _) = w.run(&[
        "build",
        "--allow_analysis_failures",
        "//:wrapped",
        "//:inspect_wrapped",
    ]);
    assert_eq!(
        build_code, 0,
        "expected --allow_analysis_failures build to succeed: {build_err}"
    );
    let test_script = std::fs::read_to_string(w.bin_dir().join(if cfg!(windows) {
        "inspect_wrapped.cmd"
    } else {
        "inspect_wrapped"
    }))
    .expect("inspect_wrapped analysis_test script");
    assert!(
        test_script.contains(if cfg!(windows) { "exit /b 0" } else { "exit 0" }),
        "expected AnalysisTestResultInfo(success = True) script, got: {test_script}"
    );

    #[cfg(unix)]
    {
        let (ok_code, _, ok_err, _) =
            w.run(&["test", "--allow_analysis_failures", "//:inspect_wrapped"]);
        assert_eq!(
            ok_code, 0,
            "expected --allow_analysis_failures test to pass: {ok_err}"
        );
    }
}

#[test]
fn unused_inputs_list_prunes_dependencies_and_validates_end_to_end() {
    let w = Ws::new("unused-inputs-list-e2e");
    w.write("MODULE.bazel", "module(name = \"w\")\n");

    // Cross-platform helper binary compiled via `rustc` so this test runs on Linux, macOS, and
    // Windows without `/bin/sh`.
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    let cat_unused_name = format!("cat_unused{exe_suffix}");
    let run_log = w.root.join("cat_unused_runs.log");
    let cat_unused_src = w.root.join("cat_unused.rs");
    std::fs::write(
        &cat_unused_src,
        r#"
use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let run_log = &args[1];
    let out_path = &args[2];
    let unused_path = &args[3];
    let inputs = &args[4..];

    let mut log_f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(run_log)
        .unwrap();
    writeln!(log_f, "run").unwrap();

    let mut used_parts = Vec::new();
    let mut unused_lines = String::new();
    let mut skip_unused_file = false;

    for inp in inputs {
        let content = std::fs::read_to_string(inp).unwrap();
        let trimmed = content.trim();
        if trimmed == "skipUnusedFile" {
            skip_unused_file = true;
        } else if trimmed == "invalidUnused" {
            unused_lines.push_str(inp);
            unused_lines.push_str("_invalid\n");
        } else if trimmed == "unused" {
            unused_lines.push_str(inp);
            unused_lines.push('\n');
        } else {
            used_parts.push(trimmed.to_string());
        }
    }

    std::fs::write(out_path, used_parts.join(" ")).unwrap();
    if !skip_unused_file {
        std::fs::write(unused_path, unused_lines).unwrap();
    }
}
"#,
    )
    .unwrap();
    std::fs::create_dir_all(w.ws.join("pkg")).unwrap();
    let status =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg(&cat_unused_src)
            .arg("-o")
            .arg(w.ws.join("pkg").join(&cat_unused_name))
            .status()
            .expect("rustc must be available");
    assert!(status.success(), "compiling cat_unused helper failed");

    let run_log_starlark = run_log.to_string_lossy().replace('\\', "/");
    w.write(
        "pkg/pruning.bzl",
        &format!(
            r#"
def _build_impl(ctx):
    inputs = ctx.files.inputs
    output = ctx.actions.declare_file(ctx.label.name + ".out")
    unused_file = ctx.actions.declare_file(ctx.label.name + ".unused")
    args = ctx.actions.args()
    args.add("{run_log_starlark}")
    args.add(output)
    args.add(unused_file)
    args.add_all(inputs)
    ctx.actions.run(
        inputs = inputs,
        outputs = [output, unused_file],
        arguments = [args],
        executable = ctx.executable.filler,
        unused_inputs_list = unused_file,
        execution_requirements = {{"no-sandbox": "1", "local": "1"}},
    )
    return DefaultInfo(files = depset([output]))

build_rule = rule(
    attrs = {{
        "inputs": attr.label_list(allow_files = True),
        "filler": attr.label(cfg = "exec", executable = True, allow_files = True),
    }},
    implementation = _build_impl,
)
"#
        ),
    );
    w.write(
        "pkg/BUILD",
        &format!(
            r#"
load(":pruning.bzl", "build_rule")
exports_files(["{cat_unused_name}"])
build_rule(
    name = "output",
    inputs = ["a.input", "b.input", "c.input"],
    filler = ":{cat_unused_name}",
)
"#
        ),
    );
    w.write("pkg/a.input", "contentA\n");
    w.write("pkg/b.input", "contentB\n");
    w.write("pkg/c.input", "contentC\n");

    let run_count = || -> usize {
        std::fs::read_to_string(&run_log)
            .unwrap_or_default()
            .lines()
            .count()
    };

    // 1. Initial build: all three inputs used.
    let (code, _, err, _) = w.run(&["build", "//pkg:output"]);
    assert_eq!(code, 0, "initial build failed: {err}");
    let out_file = w.bin_dir().join("pkg").join("output.out");
    let unused_file = w.bin_dir().join("pkg").join("output.unused");
    assert_eq!(
        std::fs::read_to_string(&out_file).unwrap(),
        "contentA contentB contentC"
    );
    assert_eq!(std::fs::read_to_string(&unused_file).unwrap(), "");
    assert_eq!(run_count(), 1);

    // 2. Mark `b.input` as unused: action re-runs and records `pkg/b.input` in `output.unused`.
    w.write("pkg/b.input", "unused\n");
    let (code, _, err, _) = w.run(&["build", "//pkg:output"]);
    assert_eq!(code, 0, "prune build failed: {err}");
    assert_eq!(
        std::fs::read_to_string(&out_file).unwrap(),
        "contentA contentC"
    );
    assert_eq!(
        std::fs::read_to_string(&unused_file).unwrap(),
        "pkg/b.input\n"
    );
    assert_eq!(run_count(), 2);

    // 3. Modify pruned `b.input`: action cache must HIT without re-running the spawn!
    w.write("pkg/b.input", "newContentB\n");
    let (code, _, err, _) = w.run(&["build", "//pkg:output"]);
    assert_eq!(
        code, 0,
        "cached build after editing unused input failed: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(&out_file).unwrap(),
        "contentA contentC"
    );
    assert_eq!(
        run_count(),
        2,
        "editing an input listed in unused_inputs_list must hit the action cache"
    );

    // 4. `aquery` `--include_pruned_inputs` (default) vs `--noinclude_pruned_inputs`.
    let (aq_code, aq_with, aq_err, _) = w.run(&["aquery", "//pkg:output"]);
    assert_eq!(aq_code, 0, "aquery default failed: {aq_err}");
    let inputs_line_with = aq_with
        .lines()
        .find(|l| l.trim_start().starts_with("Inputs:"))
        .expect("Inputs: line in default aquery");
    assert!(
        inputs_line_with.contains("pkg/b.input"),
        "default aquery Inputs: should include pruned input: {inputs_line_with}"
    );
    assert!(
        aq_with.contains("internal-inline-outputs: "),
        "ExecutionInfo should carry internal-inline-outputs for unused_inputs_list: {aq_with}"
    );
    let (aq_code2, aq_without, aq_err2, _) =
        w.run(&["aquery", "--noinclude_pruned_inputs", "//pkg:output"]);
    assert_eq!(
        aq_code2, 0,
        "aquery --noinclude_pruned_inputs failed: {aq_err2}"
    );
    let inputs_line_without = aq_without
        .lines()
        .find(|l| l.trim_start().starts_with("Inputs:"))
        .expect("Inputs: line in --noinclude_pruned_inputs aquery");
    assert!(
        inputs_line_without.contains("pkg/a.input") && inputs_line_without.contains("pkg/c.input"),
        "aquery --noinclude_pruned_inputs Inputs: should keep used inputs: {inputs_line_without}"
    );
    assert!(
        !inputs_line_without.contains("pkg/b.input"),
        "aquery --noinclude_pruned_inputs Inputs: should omit pruned input: {inputs_line_without}"
    );
    let (aq_code3, aq_filter, aq_err3, _) = w.run(&[
        "aquery",
        "--noinclude_pruned_inputs",
        "inputs('.*b.input', //pkg:output)",
    ]);
    assert_eq!(
        aq_code3, 0,
        "aquery inputs() with --noinclude_pruned_inputs failed: {aq_err3}"
    );
    assert!(
        !aq_filter.contains("pkg/output.out"),
        "aquery inputs('.*b.input', ...) with --noinclude_pruned_inputs must not match pruned action: {aq_filter}"
    );

    // 5. Modify used `c.input`: action cache misses and re-runs with ALL original inputs
    // (`StarlarkAction.discoverInputs`), picking up `newContentB` from `b.input`.
    w.write("pkg/c.input", "unused\n");
    let (code, _, err, _) = w.run(&["build", "//pkg:output"]);
    assert_eq!(code, 0, "rebuild after used input change failed: {err}");
    assert_eq!(
        std::fs::read_to_string(&out_file).unwrap(),
        "contentA newContentB"
    );
    assert_eq!(
        std::fs::read_to_string(&unused_file).unwrap(),
        "pkg/c.input\n"
    );
    assert_eq!(run_count(), 3);

    // 6. Unknown paths in `unused_inputs_list` are ignored without failing (`test_invalid_unused`).
    w.write("pkg/a.input", "invalidUnused\n");
    let (code, _, err, _) = w.run(&["build", "//pkg:output"]);
    assert_eq!(code, 0, "invalid unused entry should be ignored: {err}");
    assert_eq!(run_count(), 4);

    // 7. Missing `unused_inputs_list` file after exit 0 fails with Bazel's diagnostic
    // (`StarlarkAction.EnhancedStarlarkAction.afterExecute`).
    w.write("pkg/a.input", "skipUnusedFile\n");
    let (fail_code, _, fail_err, _) = w.run(&["build", "//pkg:output"]);
    assert_ne!(
        fail_code, 0,
        "missing unused_inputs_list output file must fail the action"
    );
    assert!(
        fail_err.contains("Action did not create expected output file listing unused inputs:"),
        "expected Bazel unused_inputs_list diagnostic, got: {fail_err}"
    );
}

#[test]
fn map_directory_cache_invalidates_on_expander_body_and_dict_key_changes() {
    let w = Ws::new("map-dir-cache-key-e2e");
    w.write("MODULE.bazel", "module(name = \"w\")\n");

    let exe_suffix = std::env::consts::EXE_SUFFIX;
    let make_trees_name = format!("make_trees{exe_suffix}");
    let copy_tag_name = format!("copy_tag{exe_suffix}");

    let make_trees_src = w.root.join("make_trees.rs");
    std::fs::write(
        &make_trees_src,
        r#"
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir_a = std::path::Path::new(&args[1]);
    let dir_b = std::path::Path::new(&args[2]);
    std::fs::create_dir_all(dir_a).unwrap();
    std::fs::create_dir_all(dir_b).unwrap();
    std::fs::write(dir_a.join("item.txt"), "FROM_A").unwrap();
    std::fs::write(dir_b.join("item.txt"), "FROM_B").unwrap();
}
"#,
    )
    .unwrap();
    let status =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg(&make_trees_src)
            .arg("-o")
            .arg(w.ws.join(&make_trees_name))
            .status()
            .expect("rustc must be available");
    assert!(status.success(), "compiling make_trees helper failed");

    let copy_tag_src = w.root.join("copy_tag.rs");
    std::fs::write(
        &copy_tag_src,
        r#"
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let in_file = &args[1];
    let out_file = &args[2];
    let tag = &args[3];
    let body = std::fs::read_to_string(in_file).unwrap();
    std::fs::write(out_file, format!("{tag}:{body}")).unwrap();
}
"#,
    )
    .unwrap();
    let status =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg(&copy_tag_src)
            .arg("-o")
            .arg(w.ws.join(&copy_tag_name))
            .status()
            .expect("rustc must be available");
    assert!(status.success(), "compiling copy_tag helper failed");

    let write_defs = |helper_prefix: &str,
                      inline_tag: &str,
                      in_dict_expr: &str,
                      out_dict_expr: &str| {
        format!(
            r#"HELPER_PREFIX = "{helper_prefix}"

def _expand(template_ctx, *, input_directories, output_directories, additional_inputs, tools, additional_params):
    src = input_directories["chosen"]
    dst = output_directories["primary"]
    other = output_directories["secondary"]
    tool = tools["copier"]
    for child in src.children:
        out = template_ctx.declare_file(child.tree_relative_path, directory = dst)
        args = template_ctx.args()
        args.add(child)
        args.add(out)
        args.add(HELPER_PREFIX + ":{inline_tag}")
        template_ctx.run(
            outputs = [out],
            inputs = [child],
            executable = tool.executable,
            tools = [tool],
            arguments = [args],
        )
    marker = template_ctx.declare_file("unused.txt", directory = other)
    m_args = template_ctx.args()
    m_args.add(src.children[0])
    m_args.add(marker)
    m_args.add("SECONDARY")
    template_ctx.run(
        outputs = [marker],
        inputs = [src.children[0]],
        executable = tool.executable,
        tools = [tool],
        arguments = [m_args],
    )

def _rule_impl(ctx):
    dir_a = ctx.actions.declare_directory(ctx.label.name + "_in_a")
    dir_b = ctx.actions.declare_directory(ctx.label.name + "_in_b")
    mk_args = ctx.actions.args()
    mk_args.add(dir_a.path)
    mk_args.add(dir_b.path)
    ctx.actions.run(
        outputs = [dir_a, dir_b],
        executable = ctx.executable.make_trees,
        arguments = [mk_args],
    )
    out_x = ctx.actions.declare_directory(ctx.label.name + "_out_x")
    out_y = ctx.actions.declare_directory(ctx.label.name + "_out_y")
    ctx.actions.map_directory(
        input_directories = {in_dict_expr},
        output_directories = {out_dict_expr},
        tools = {{"copier": ctx.attr.copy_tag.files_to_run}},
        implementation = _expand,
    )
    return [DefaultInfo(files = depset([out_x, out_y]))]

mapped_dirs = rule(
    implementation = _rule_impl,
    attrs = {{
        "make_trees": attr.label(executable = True, cfg = "exec", allow_single_file = True, mandatory = True),
        "copy_tag": attr.label(executable = True, cfg = "exec", allow_single_file = True, mandatory = True),
    }},
)
"#
        )
    };

    w.write(
        "defs.bzl",
        &write_defs(
            "H1",
            "BODY1",
            r#"{"chosen": dir_a, "ignored": dir_b}"#,
            r#"{"primary": out_x, "secondary": out_y}"#,
        ),
    );
    w.write(
        "BUILD",
        &format!(
            r#"
load(":defs.bzl", "mapped_dirs")
exports_files(["{make_trees_name}", "{copy_tag_name}"])
mapped_dirs(
    name = "t",
    make_trees = ":{make_trees_name}",
    copy_tag = ":{copy_tag_name}",
)
"#
        ),
    );

    let out_x = w.bin_dir().join("t_out_x");
    let out_y = w.bin_dir().join("t_out_y");

    // 1. Initial build.
    let (code, _, err, _) = w.run(&["build", "//:t"]);
    assert_eq!(code, 0, "initial map_directory build failed: {err}");
    assert_eq!(
        std::fs::read_to_string(out_x.join("item.txt")).unwrap(),
        "H1:BODY1:FROM_A"
    );

    // 2. Edit `_expand` function body in place (same function name & exact same line/col!).
    w.write(
        "defs.bzl",
        &write_defs(
            "H1",
            "BODY2",
            r#"{"chosen": dir_a, "ignored": dir_b}"#,
            r#"{"primary": out_x, "secondary": out_y}"#,
        ),
    );
    let (code, _, err, _) = w.run(&["build", "//:t"]);
    assert_eq!(code, 0, "rebuild after _expand body edit failed: {err}");
    assert_eq!(
        std::fs::read_to_string(out_x.join("item.txt")).unwrap(),
        "H1:BODY2:FROM_A"
    );

    // 3. Edit module-level constant `HELPER_PREFIX` in `defs.bzl` without touching `_expand` body.
    w.write(
        "defs.bzl",
        &write_defs(
            "H2",
            "BODY2",
            r#"{"chosen": dir_a, "ignored": dir_b}"#,
            r#"{"primary": out_x, "secondary": out_y}"#,
        ),
    );
    let (code, _, err, _) = w.run(&["build", "//:t"]);
    assert_eq!(code, 0, "rebuild after module global edit failed: {err}");
    assert_eq!(
        std::fs::read_to_string(out_x.join("item.txt")).unwrap(),
        "H2:BODY2:FROM_A"
    );

    // 4. Swap `input_directories` dict keys onto the exact same `[dir_a, dir_b]` input trees!
    w.write(
        "defs.bzl",
        &write_defs(
            "H2",
            "BODY2",
            r#"{"chosen": dir_b, "ignored": dir_a}"#,
            r#"{"primary": out_x, "secondary": out_y}"#,
        ),
    );
    let (code, _, err, _) = w.run(&["build", "//:t"]);
    assert_eq!(
        code, 0,
        "rebuild after input_directories key swap failed: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(out_x.join("item.txt")).unwrap(),
        "H2:BODY2:FROM_B"
    );

    // 5. Swap `output_directories` dict keys onto the exact same `[out_x, out_y]` output trees!
    w.write(
        "defs.bzl",
        &write_defs(
            "H2",
            "BODY2",
            r#"{"chosen": dir_b, "ignored": dir_a}"#,
            r#"{"primary": out_y, "secondary": out_x}"#,
        ),
    );
    let (code, _, err, _) = w.run(&["build", "//:t"]);
    assert_eq!(
        code, 0,
        "rebuild after output_directories key swap failed: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(out_y.join("item.txt")).unwrap(),
        "H2:BODY2:FROM_B"
    );
    assert!(
        !out_x.join("item.txt").exists(),
        "stale item.txt in former primary output directory out_x must be cleaned on rebuild"
    );
}

#[test]
fn ctx_build_file_path_default_and_incompatible_flag() {
    let w = Ws::new("ctx-build-file-path");
    w.write(
        "defs.bzl",
        r#"
BfpInfo = provider(fields = ["path"])

def _bfp_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, ctx.build_file_path)
    return [DefaultInfo(files = depset([out])), BfpInfo(path = ctx.build_file_path)]

bfp = rule(implementation = _bfp_impl)

def _exec_consumer_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, ctx.attr.tool[BfpInfo].path)
    return [DefaultInfo(files = depset([out]))]

exec_consumer = rule(
    implementation = _exec_consumer_impl,
    attrs = {"tool": attr.label(cfg = "exec")},
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "bfp", "exec_consumer")
bfp(name = "root")
exec_consumer(name = "exec_check", tool = "//pkg_bazel:b")
"#,
    );
    w.write(
        "pkg/BUILD",
        r#"
load("//:defs.bzl", "bfp")
bfp(name = "a")
"#,
    );
    w.write(
        "pkg_bazel/BUILD.bazel",
        r#"
load("//:defs.bzl", "bfp")
bfp(name = "b", visibility = ["//visibility:public"])
"#,
    );

    // 1. Default (Bazel 9.3.2): `--incompatible_stop_exporting_build_file_path=false`, so
    // `ctx.build_file_path` is exported and returns the package's real BUILD filename.
    let (code, _, err, _) = w.run(&[
        "build",
        "//:root",
        "//pkg:a",
        "//pkg_bazel:b",
        "//:exec_check",
    ]);
    assert_eq!(code, 0, "default build failed: {err}");
    let bin = w.bin_dir();
    assert_eq!(
        std::fs::read_to_string(bin.join("root.txt")).unwrap(),
        "BUILD"
    );
    assert_eq!(
        std::fs::read_to_string(bin.join("pkg/a.txt")).unwrap(),
        "pkg/BUILD"
    );
    assert_eq!(
        std::fs::read_to_string(bin.join("pkg_bazel/b.txt")).unwrap(),
        "pkg_bazel/BUILD.bazel"
    );
    assert_eq!(
        std::fs::read_to_string(bin.join("exec_check.txt")).unwrap(),
        "pkg_bazel/BUILD.bazel"
    );

    // 2. `info starlark-semantics` matches Bazel 9.3.2 for default, true, and false.
    let (code, out, err, _) = w.run(&["info", "starlark-semantics"]);
    assert_eq!(code, 0, "info default failed: {err}");
    assert_eq!(
        out.trim(),
        "StarlarkSemantics{internal_bazel_only_utf_8_byte_strings=true}"
    );
    let (code, out, err, _) = w.run(&[
        "info",
        "--incompatible_stop_exporting_build_file_path",
        "starlark-semantics",
    ]);
    assert_eq!(code, 0, "info strict failed: {err}");
    assert_eq!(
        out.trim(),
        "StarlarkSemantics{incompatible_stop_exporting_build_file_path=true, internal_bazel_only_utf_8_byte_strings=true}"
    );
    let (code, out, err, _) = w.run(&[
        "info",
        "--noincompatible_stop_exporting_build_file_path",
        "starlark-semantics",
    ]);
    assert_eq!(code, 0, "info noflag failed: {err}");
    assert_eq!(
        out.trim(),
        "StarlarkSemantics{internal_bazel_only_utf_8_byte_strings=true}"
    );

    // 3. `--incompatible_stop_exporting_build_file_path` rejects `ctx.build_file_path` in both
    // target and exec configurations with the Bazel error message.
    for target in ["//:root", "//:exec_check"] {
        let (code, _, err, _) = w.run(&[
            "build",
            "--incompatible_stop_exporting_build_file_path",
            target,
        ]);
        assert_ne!(code, 0, "strict build of {target} should fail");
        assert!(
            err.contains("Use ctx.label.package + '/BUILD' instead of ctx.build_file_path."),
            "missing deprecation message for {target}: {err}"
        );
        assert!(
            err.contains(
                "Use --incompatible_stop_exporting_build_file_path=false to temporarily disable this check."
            ),
            "missing flag hint for {target}: {err}"
        );
    }

    // 4. `--noincompatible_stop_exporting_build_file_path` and `=false` keep it enabled.
    for flag in [
        "--noincompatible_stop_exporting_build_file_path",
        "--incompatible_stop_exporting_build_file_path=false",
    ] {
        let (code, _, err, _) = w.run(&["build", flag, "//:root", "//:exec_check"]);
        assert_eq!(code, 0, "build with {flag} failed: {err}");
    }
}

#[test]
fn scl_config_applies_project_buildable_unit_flags() {
    let w = Ws::new("scl-config-flags");
    w.write(
        "BUILD",
        "genrule(name = 'g', outs = ['mode.txt'], cmd = 'echo $(COMPILATION_MODE) > $@')\n",
    );
    w.write(
        "PROJECT.scl",
        "project = {'default_config': 'dbg', 'configs': {'dbg': ['--compilation_mode=dbg'], 'opt': ['--compilation_mode=opt']}}\n",
    );
    let mode = |dir: &str| {
        let bin = w
            .bin_dir()
            .to_string_lossy()
            .replace("-fastbuild", &format!("-{dir}"));
        std::fs::read_to_string(std::path::Path::new(&bin).join("mode.txt"))
            .unwrap()
            .trim()
            .to_string()
    };
    let shell = shell_flag();
    let (code, _, err, _) = w.run(&["build", &shell, "//:g"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(mode("dbg"), "dbg");
    assert!(
        err.contains("Applying flags from the config 'dbg'"),
        "{err}"
    );

    let (code, _, err, _) = w.run(&["build", &shell, "--scl_config=opt", "//:g"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(mode("opt"), "opt");

    let (code, _, err, _) = w.run(&["build", &shell, "--scl_config=nope", "//:g"]);
    assert_ne!(code, 0);
    assert!(
        err.contains("--scl_config=nope is not a valid configuration for this project."),
        "{err}"
    );

    let (code, _, err, _) = w.run(&[
        "build",
        &shell,
        "--noenforce_project_configs",
        "--scl_config=opt",
        "//:g",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(mode("fastbuild"), "fastbuild");
    assert!(
        err.contains("Ignoring --scl_config=opt because --enforce_project_configs is not set"),
        "{err}"
    );
}

const MATERIALIZER_DEFS: &str = r#"
ComponentInfo = provider(fields = ["output"])

def _component_impl(ctx):
    f = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(f, ctx.label.name)
    return ComponentInfo(output = f)

component = rule(implementation = _component_impl, provides = [ComponentInfo])

def _selector_impl(ctx):
    selected = []
    for c in ctx.attr.all_components:
        if "yes" in str(c.label):
            selected.append(c)
    return MaterializedDepsInfo(deps = selected)

selector = materializer_rule(
    implementation = _selector_impl,
    attrs = {"all_components": attr.dormant_label_list()},
)

def _bad_impl(ctx):
    return DefaultInfo()

bad_selector = materializer_rule(
    implementation = _bad_impl,
    attrs = {"all_components": attr.dormant_label_list()},
)

def _chain_impl(ctx):
    return MaterializedDepsInfo(deps = ctx.attr.next)

chain_selector = materializer_rule(
    implementation = _chain_impl,
    attrs = {"next": attr.dormant_label_list()},
)

def _binary_impl(ctx):
    files = [dep[ComponentInfo].output for dep in ctx.attr.deps]
    return DefaultInfo(files = depset(direct = files))

binary = rule(implementation = _binary_impl, attrs = {"deps": attr.label_list(providers = [ComponentInfo])})

def _single_impl(ctx):
    return DefaultInfo()

single = rule(implementation = _single_impl, attrs = {"dep": attr.label()})
"#;

#[test]
fn materializer_rules_replace_themselves_with_their_dormant_deps() {
    let w = Ws::new("materializer-rules");
    w.write("defs.bzl", MATERIALIZER_DEFS);
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "component", "selector", "bad_selector", "chain_selector", "binary", "single")
binary(name = "bin", deps = [":aaa", ":sel", ":zzz"])
selector(name = "sel", all_components = [":a_yes", ":b_yes", ":a_no", ":b_no"])
component(name = "aaa")
component(name = "a_yes")
component(name = "b_yes")
component(name = "a_no")
component(name = "b_no")
component(name = "zzz")
single(name = "one", dep = ":sel")
binary(name = "bad_bin", deps = [":bad"])
bad_selector(name = "bad", all_components = [":a_yes"])
binary(name = "chain_bin", deps = [":chain"])
chain_selector(name = "chain", next = [":sel"])
"#,
    );
    let shell = shell_flag();
    let flag = "--experimental_dormant_deps";
    let (code, _, err, _) = w.run(&["build", &shell, flag, "//:bin"]);
    assert_eq!(code, 0, "{err}");
    let bin = w.bin_dir();
    for f in ["aaa.txt", "a_yes.txt", "b_yes.txt", "zzz.txt"] {
        assert!(bin.join(f).exists(), "{f} missing: {err}");
    }
    // Dormant dependencies are not analyzed unless a materializer returns them.
    for f in ["a_no.txt", "b_no.txt"] {
        assert!(!bin.join(f).exists(), "{f} should not be built");
    }

    let (code, _, err, _) = w.run(&["build", &shell, flag, "//:one"]);
    assert_ne!(code, 0);
    assert!(
        err.contains("Target //:sel is a materializer target but attribute 'dep' is a label, not a label list"),
        "{err}"
    );

    let (code, _, err, _) = w.run(&["build", &shell, flag, "//:bad_bin"]);
    assert_ne!(code, 0);
    assert!(
        err.contains("Materializer rules must return exactly one MaterializedDepsInfo provider, but got [DefaultInfo]"),
        "{err}"
    );

    let (code, _, err, _) = w.run(&["build", &shell, flag, "//:chain_bin"]);
    assert_ne!(code, 0);
    assert!(
        err.contains("Materializer target //:chain depends on another materializer target //:sel, which is not supported."),
        "{err}"
    );

    // Without the flag the API does not exist.
    let (code, _, _, _) = w.run(&["build", &shell, "//:bin"]);
    assert_ne!(code, 0);
}

/// Builds a one-rule workspace whose `rule()` definition is `rule_def` and returns the error output.
fn dormant_rule_definition_error(name: &str, rule_def: &str) -> String {
    let w = Ws::new(name);
    w.write(
        "defs.bzl",
        &format!("def _impl(ctx):\n    return [DefaultInfo()]\n\ndef _mat(*args, **kwargs):\n    return []\n\n{rule_def}\n"),
    );
    w.write("BUILD", "load(\":defs.bzl\", \"r\")\nr(name = \"r\")\n");
    let (code, _, err, _) = w.run(&[
        "build",
        &shell_flag(),
        "--experimental_dormant_deps",
        "//:r",
    ]);
    assert_ne!(code, 0, "{err}");
    err
}

#[test]
fn dormant_dependency_rule_definition_checks() {
    let err = dormant_rule_definition_error(
        "dormant-unmarked",
        "r = rule(implementation = _impl, attrs = {\"dep\": attr.dormant_label()})",
    );
    assert!(
        err.contains(
            "Has dormant attributes ('dep') but is not marked as allowed in materializers"
        ),
        "{err}"
    );

    let err = dormant_rule_definition_error(
        "dormant-not-for-resolution",
        "r = rule(implementation = _impl, dependency_resolution_rule = True, attrs = {\"dep\": attr.label(for_dependency_resolution = False)})",
    );
    assert!(
        err.contains("attribute 'dep' is explicitly marked as not for dependency resolution, which is disallowed on rules for dependency resolution"),
        "{err}"
    );

    let err = dormant_rule_definition_error(
        "dormant-materializer-public",
        "r = rule(implementation = _impl, attrs = {\"materialized\": attr.label(materializer = _mat)})",
    );
    assert!(err.contains("attribute must be private"), "{err}");

    for (name, extra) in [
        ("default", "default = Label(\"//:x\")"),
        ("mandatory", "mandatory = True"),
    ] {
        let err = dormant_rule_definition_error(
            &format!("dormant-materializer-{name}"),
            &format!("r = rule(implementation = _impl, attrs = {{\"_m\": attr.label(materializer = _mat, {extra})}})"),
        );
        assert!(
            err.contains(&format!(
                "The 'materializer' and '{name}' parameters are incompatible"
            )),
            "{err}"
        );
    }

    let err = dormant_rule_definition_error(
        "dormant-resolution-materializer",
        "r = rule(implementation = _impl, dependency_resolution_rule = True, attrs = {\"_m\": attr.label(materializer = _mat)})",
    );
    assert!(
        err.contains("attribute '_m' has a materializer which is not allowed on rules for dependency resolution"),
        "{err}"
    );

    // `attr.label` defaults to `None`, so an empty-list default is still a default.
    let err = dormant_rule_definition_error(
        "dormant-materializer-empty-default",
        "r = rule(implementation = _impl, attrs = {\"_m\": attr.label(materializer = _mat, default = [])})",
    );
    assert!(
        err.contains("The 'materializer' and 'default' parameters are incompatible"),
        "{err}"
    );

    // Without the flag these parameters are still accepted and ignored.
    let w = Ws::new("dormant-flag-off");
    w.write(
        "defs.bzl",
        "def _impl(ctx):\n    return [DefaultInfo()]\n\ndef _mat(*args, **kwargs):\n    return []\n\nr = rule(implementation = _impl, dependency_resolution_rule = True, attrs = {\"dep\": attr.label(for_dependency_resolution = False), \"materialized\": attr.label(materializer = _mat)})\n",
    );
    w.write("BUILD", "load(\":defs.bzl\", \"r\")\nr(name = \"r\")\n");
    let (code, _, err, _) = w.run(&["build", &shell_flag(), "//:r"]);
    assert_eq!(code, 0, "{err}");
}

#[test]
fn attribute_materializers_compute_dependencies_from_dependency_resolution_attrs() {
    let w = Ws::new("attr-materializer");
    w.write(
        "defs.bzl",
        r#"
ChoicesInfo = provider(fields = ["choices"])
ComponentInfo = provider(fields = ["output"])

def _component_impl(ctx):
    f = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(f, ctx.label.name)
    return ComponentInfo(output = f)

component = rule(implementation = _component_impl, provides = [ComponentInfo])

def _choices_impl(ctx):
    return [ChoicesInfo(choices = ctx.attr.options)]

choices = rule(
    implementation = _choices_impl,
    dependency_resolution_rule = True,
    attrs = {"options": attr.dormant_label_list()},
)

def _materializer(ctx):
    print("materializing for " + str(ctx.label))
    return [c for c in ctx.attr.choices[ChoicesInfo].choices if "yes" in str(c.label)]

def _binary_impl(ctx):
    files = [dep[ComponentInfo].output for dep in ctx.attr._impls]
    return DefaultInfo(files = depset(direct = files))

binary = rule(
    implementation = _binary_impl,
    attrs = {
        "choices": attr.label(for_dependency_resolution = True),
        "_impls": attr.label_list(materializer = _materializer),
    },
)
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "binary", "choices", "component")
binary(name = "bin", choices = ":ch")
choices(name = "ch", options = [":a_yes", ":b_no", ":c_yes"])
component(name = "a_yes")
component(name = "b_no")
component(name = "c_yes")
"#,
    );
    let (code, _, err, _) = w.run(&[
        "build",
        &shell_flag(),
        "--experimental_dormant_deps",
        "//:bin",
    ]);
    assert_eq!(code, 0, "{err}");
    let bin = w.bin_dir();
    for f in ["a_yes.txt", "c_yes.txt"] {
        assert!(bin.join(f).exists(), "{f} missing: {err}");
    }
    assert!(!bin.join("b_no.txt").exists(), "b_no must stay dormant");
}

#[test]
fn materializer_dependency_resolution_rule_checks() {
    let w = Ws::new("materializer-dr-checks");
    w.write(
        "defs.bzl",
        r#"
def _noop(ctx):
    return DefaultInfo()

plain = rule(implementation = _noop, attrs = {"deps": attr.label_list()})
resolved = rule(implementation = _noop, dependency_resolution_rule = True, attrs = {"deps": attr.label_list()})
needs_dr = rule(implementation = _noop, attrs = {"dep": attr.label(for_dependency_resolution = True)})

def _mat(ctx):
    return MaterializedDepsInfo(deps = [])

real = materializer_rule(implementation = _mat, attrs = {"dep": attr.label()})
real_ok = materializer_rule(implementation = _mat, allow_real_deps = True, attrs = {"dep": attr.label()})
"#,
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "plain", "resolved", "needs_dr", "real", "real_ok")
plain(name = "p")
resolved(name = "r")
needs_dr(name = "good", dep = ":r")
needs_dr(name = "bad", dep = ":p")
real(name = "mat_bad", dep = ":p")
real(name = "mat_good", dep = ":r")
real_ok(name = "mat_real_ok", dep = ":p")
"#,
    );
    let shell = shell_flag();
    let flag = "--experimental_dormant_deps";
    for t in ["//:good", "//:mat_good", "//:mat_real_ok"] {
        let (code, _, err, _) = w.run(&["build", &shell, flag, t]);
        assert_eq!(code, 0, "{t}: {err}");
    }
    let (code, _, err, _) = w.run(&["build", &shell, flag, "//:bad"]);
    assert_ne!(code, 0);
    assert!(
        err.contains("attribute marked as available in materializers but prerequisite"),
        "{err}"
    );
    let (code, _, err, _) = w.run(&["build", &shell, flag, "//:mat_bad"]);
    assert_ne!(code, 0);
    assert!(
        err.contains("materializer rules can depend on only dependency resolution rules via non-dormant attributes; dep is a non-dormant attribute, and //:p is not a dependency resolution rule"),
        "{err}"
    );
}

#[test]
fn aspects_applied_through_an_alias_run_on_the_aliased_target() {
    // `AspectFunction.createAliasAspect`: the aspect is computed on the real target (so
    // `ctx.label` is the real label and its files live in the real package) and the rule that
    // depends on the alias sees the aspect's providers (protobuf's `cc_proto_aspect` reaches
    // `proto_library` deps through `alias` targets).
    let w = Ws::new("aspect-through-alias");
    w.write(
        "defs.bzl",
        r#"
PInfo = provider(fields = ["v"])
CInfo = provider(fields = ["v"])
DInfo = provider(fields = ["v"])

def _prov_impl(ctx):
    return [PInfo(v = ctx.label.name)]
prov = rule(implementation = _prov_impl, provides = [PInfo])

def _asp_impl(target, ctx):
    return [CInfo(v = [ctx.label.package + ":" + ctx.label.name])]
asp = aspect(implementation = _asp_impl, attr_aspects = ["deps"], required_providers = [PInfo], provides = [CInfo])

def _asp2_impl(target, ctx):
    return [DInfo(v = target[CInfo].v + ["second"])]
asp2 = aspect(implementation = _asp2_impl, attr_aspects = ["deps"], requires = [asp], required_aspect_providers = [[CInfo]], provides = [DInfo])

def _lib_impl(ctx):
    out = []
    for d in ctx.attr.deps:
        out += d[DInfo].v if DInfo in d else ["MISSING:" + str(d.label)]
    f = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(f, "\n".join(out))
    return [DefaultInfo(files = depset([f]))]
lib = rule(implementation = _lib_impl, attrs = {"deps": attr.label_list(aspects = [asp, asp2])})
"#,
    );
    w.write(
        "real/BUILD",
        "load(\"//:defs.bzl\", \"prov\")\nprov(name = \"real\", visibility = [\"//visibility:public\"])\n",
    );
    w.write(
        "BUILD",
        r#"
load(":defs.bzl", "lib")
alias(name = "al", actual = "//real:real")
lib(name = "c", deps = [":al"])
"#,
    );
    let (code, _, err, _) = w.run(&["build", "//:c"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        std::fs::read_to_string(w.bin_dir().join("c.txt")).unwrap(),
        "real:real\nsecond"
    );
}
