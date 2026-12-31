//! Loading-phase tests: typed rules, conflicts, package(), glob, macros, loads, lookup.

use super::*;
use crate::lookup::{EventKind, PackageLookup};
use zel_vfs::InMemoryFileSystem;

struct Ws {
    fs: Arc<InMemoryFileSystem>,
    root: PathFragment,
}

const SH_STUB: &str = r#"def _lib(ctx):
    return [DefaultInfo(files = depset(ctx.files.srcs), runfiles = ctx.runfiles(files = ctx.files.srcs + ctx.files.data))]

def _bin(ctx):
    exe = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.symlink(output = exe, target_file = ctx.files.srcs[0], is_executable = True)
    return [DefaultInfo(executable = exe, files = depset([exe]), runfiles = ctx.runfiles(files = ctx.files.srcs + ctx.files.data))]

_attrs = {
    "srcs": attr.label_list(allow_files = True),
    "deps": attr.label_list(),
    "data": attr.label_list(allow_files = True),
}

sh_library = rule(implementation = _lib, attrs = _attrs)
sh_binary = rule(implementation = _bin, executable = True, attrs = _attrs)
sh_test = rule(implementation = _bin, test = True, attrs = _attrs)
"#;

impl Ws {
    fn new(files: &[(&str, &str)]) -> Self {
        let fs = Arc::new(InMemoryFileSystem::default());
        let root = PathFragment::create("/ws");
        fs.create_directory_and_parents(&root).unwrap();
        let ws = Self { fs, root };
        for (p, c) in files {
            ws.write(p, c);
        }
        ws
    }

    fn write(&self, p: &str, c: &str) {
        let path = self.root.get_relative_str(p);
        if let Some(parent) = path.parent_directory() {
            self.fs.create_directory_and_parents(&parent).unwrap();
        }
        // Bazel 9 has no native `sh_*` rules; in-memory workspaces load a stand-in for `@rules_shell`
        // (on the BUILD file's first line, so that reported line numbers do not move).
        let names: Vec<&str> = ["sh_binary", "sh_library", "sh_test"]
            .into_iter()
            .filter(|n| c.contains(&format!("{n}(")))
            .collect();
        if (p == "BUILD" || p.ends_with("/BUILD")) && !names.is_empty() {
            let q: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
            let content = format!("load(\"//:sh_stub.bzl\", {}); {c}", q.join(", "));
            self.fs.write_file(&path, content.as_bytes()).unwrap();
            self.fs
                .write_file(
                    &self.root.get_relative_str("sh_stub.bzl"),
                    SH_STUB.as_bytes(),
                )
                .unwrap();
            return;
        }
        self.fs.write_file(&path, c.as_bytes()).unwrap();
    }

    fn loader(&self) -> Arc<PackageLoader> {
        self.loader_with(|_| {})
    }

    fn loader_with(&self, f: impl FnOnce(&mut LoaderConfig)) -> Arc<PackageLoader> {
        let mut cfg = LoaderConfig::new(
            self.fs.clone(),
            Arc::new(SimpleRepoResolver::new(self.root.clone())),
        );
        f(&mut cfg);
        PackageLoader::new(cfg)
    }

    fn load(&self, pkg: &str) -> Package {
        self.loader().load_package(&pid(pkg)).unwrap()
    }

    fn try_load(&self, pkg: &str) -> Result<Package, PackageLoadError> {
        self.loader().load_package(&pid(pkg))
    }
}

fn pid(p: &str) -> PackageIdentifier {
    PackageIdentifier::create_in_main_repo(p).unwrap()
}

fn errors(p: &Package) -> Vec<String> {
    p.events
        .iter()
        .filter(|e| e.kind == EventKind::Error)
        .map(super::lookup::PackageEvent::render)
        .collect()
}

/// Error lines of loading `pkg`: the package's error events, or, if loading failed outright
/// (a `.bzl` dependency that cannot be loaded), the failed load's events followed by
/// `ERROR: <message>`.
fn load_errors(ws: &Ws, pkg: &str) -> Vec<String> {
    match ws.try_load(pkg) {
        Ok(p) => errors(&p),
        Err(e) => e
            .events
            .iter()
            .filter(|ev| ev.kind == EventKind::Error)
            .map(super::lookup::PackageEvent::render)
            .chain(std::iter::once(format!("ERROR: {}", e.message)))
            .collect(),
    }
}

fn rule<'a>(p: &'a Package, n: &str) -> &'a RuleInstance {
    match p.targets.get(n) {
        Some(Target::Rule(r)) => r,
        other => panic!("{n} is not a rule: {other:?}"),
    }
}

#[test]
fn simple_rules_typed_and_defaults() {
    let ws = Ws::new(&[
        (
            "BUILD",
            r#"
filegroup(name = "fg", srcs = ["a.txt", ":other", "//x:y"], data = ["d.txt"])
genrule(name = "g", srcs = [":fg"], outs = ["out.txt"], cmd = "echo > $@")
sh_test(name = "t", srcs = ["t.sh"])
"#,
        ),
        ("a.txt", ""),
        ("d.txt", ""),
        ("t.sh", ""),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    let fg = rule(&p, "fg");
    assert_eq!(fg.srcs, vec!["//:a.txt", "//:other", "//x:y"]);
    assert_eq!(
        fg.extra.attr_values["srcs"],
        AttrValue::LabelList(vec![
            Label::parse_canonical("//:a.txt").unwrap(),
            Label::parse_canonical("//:other").unwrap(),
            Label::parse_canonical("//x:y").unwrap()
        ])
    );
    // Defaults come from the rule class, not stored explicitly.
    let t = rule(&p, "t");
    assert!(!t.extra.attr_values.contains_key("size"));
    assert_eq!(
        t.attr_or_default("size"),
        Some(AttrValue::Str("medium".into()))
    );
    assert_eq!(t.attr_or_default("shard_count"), Some(AttrValue::Int(-1)));
    assert!(t.executable && t.is_test_rule());
    // Outputs are targets.
    assert!(matches!(p.targets["out.txt"], Target::OutputFile { .. }));
    assert_eq!(rule(&p, "g").outs, vec!["out.txt"]);
    // Labels in source attributes create implicit input-file targets, including assumed files.
    assert!(matches!(p.targets["a.txt"], Target::InputFile { .. }));
    assert!(matches!(p.targets["d.txt"], Target::InputFile { .. }));
    assert!(matches!(p.targets["other"], Target::InputFile { .. }));
}

#[test]
fn attribute_type_errors_and_unknown() {
    let cases: Vec<(&str, &str)> = vec![
        (
            "genrule(name = 'g', outs = ['o'], cmd = 1)",
            "BUILD:1:8: expected value of type 'string' for attribute 'cmd' in 'genrule' rule, but got 1 (int)",
        ),
        (
            "genrule(name = 'g', outs = 'o')",
            "expected value of type 'list(output)' for attribute 'outs' in 'genrule' rule, but got \"o\" (string)",
        ),
        (
            "genrule(name = 'g', outs = ['o'], bogus = 1)",
            "no such attribute 'bogus' in 'genrule' rule",
        ),
        (
            "genrule(name = 'g')",
            "missing value for mandatory attribute 'outs' in 'genrule' rule",
        ),
        (
            "genrule(outs = ['o'])",
            "missing value for mandatory attribute 'name' in 'genrule' rule",
        ),
        (
            "filegroup(name = 1)",
            "expected value of type 'string' for attribute 'name' in 'filegroup' rule, but got 1 (int)",
        ),
        (
            "filegroup(name = 'a b/../c')",
            "invalid target name 'a b/../c'",
        ),
        (
            "filegroup(name = 'f', srcs = ['bad label:x y//z'])",
            "invalid label 'bad label:x y//z' in element 0 of attribute 'srcs' in 'filegroup' rule",
        ),
        (
            "filegroup(name = 'f', srcs = [1])",
            "expected value of type 'string' for element 0 of attribute 'srcs' in 'filegroup' rule, but got 1 (int)",
        ),
        (
            "genrule(name = 'g', outs = [], cmd = '')",
            "attribute must be non empty",
        ),
        (
            "genrule(name = 'g', outs = ['//other:x'], cmd = '')",
            "label '//other:x' is not in the current package",
        ),
        (
            "sh_test(name = 't', size = 'huge')",
            "In rule 't', size 'huge' is not a valid size.",
        ),
        (
            "sh_test(name = 't', timeout = 'forever')",
            "In rule 't', timeout 'forever' is not a valid timeout.",
        ),
        (
            "alias(name = 'a')",
            "missing value for mandatory attribute 'actual' in 'alias' rule",
        ),
        ("filegroup('x')", "filegroup() accepts no positional arguments"),
        (
            "filegroup(name='f', visibility=['//visibility:public', '//visibility:typo'])",
            "Invalid visibility label '//visibility:typo'; did you mean //visibility:public or //visibility:private?",
        ),
        (
            "filegroup(name='f', srcs=[':a', ':a'])",
            "Label '//:a' is duplicated in the 'srcs' attribute of rule 'f'",
        ),
    ];
    for (src, want) in cases {
        let ws = Ws::new(&[("BUILD", src)]);
        let p = ws.load("");
        let errs = errors(&p).join("\n");
        assert!(p.contains_errors, "no error for {src}");
        assert!(
            errs.contains(want),
            "for `{src}`:\n  got  {errs}\n  want {want}"
        );
        assert!(
            errs.starts_with("ERROR: /ws/BUILD:1:"),
            "location prefix: {errs}"
        );
    }
}

#[test]
fn duplicate_names_and_outputs() {
    let cases: Vec<(&str, &str)> = vec![
        (
            "filegroup(name = 'a')\nfilegroup(name = 'a')",
            "Error in filegroup: filegroup rule 'a' conflicts with existing filegroup rule, defined at /ws/BUILD:1:10",
        ),
        (
            "filegroup(name = 'o')\ngenrule(name = 'g', outs = ['o'], cmd = '')",
            "generated file 'o' in rule 'g' conflicts with existing filegroup rule, defined at /ws/BUILD:1:10",
        ),
        (
            "genrule(name = 'g', outs = ['o'], cmd = '')\nfilegroup(name = 'o')",
            "filegroup rule 'o' conflicts with existing generated file from rule 'g', defined at /ws/BUILD:1:8",
        ),
        (
            "genrule(name = 'g', outs = ['o', 'o'], cmd = '')",
            "rule 'g' has more than one generated file named 'o'",
        ),
        (
            "genrule(name = 'g1', outs = ['o'], cmd = '')\ngenrule(name = 'g2', outs = ['o'], cmd = '')",
            "generated file 'o' in rule 'g2' conflicts with existing generated file from rule 'g1', defined at /ws/BUILD:1:8",
        ),
        (
            "genrule(name = 'g1', outs = ['d/x'], cmd = '')\ngenrule(name = 'g2', outs = ['d'], cmd = '')",
            "output file 'd' of rule 'g2' conflicts with output file 'd/x' of rule 'g1'",
        ),
        (
            "genrule(name = 'g1', outs = ['d'], cmd = '')\ngenrule(name = 'g2', outs = ['d/x'], cmd = '')",
            "output file 'd/x' of rule 'g2' conflicts with output file 'd' of rule 'g1'",
        ),
        (
            "genrule(name = 'g', srcs = [':o'], outs = ['o'], cmd = '')",
            "rule 'g' has file 'o' as both an input and an output",
        ),
        (
            "exports_files(['a'])\nfilegroup(name = 'a')",
            "filegroup rule 'a' conflicts with existing source file, defined at /ws/BUILD:1:14",
        ),
        (
            "filegroup(name = 'a')\nexports_files(['a'])",
            "source file 'a' conflicts with existing filegroup rule, defined at /ws/BUILD:1:10",
        ),
    ];
    for (src, want) in cases {
        let ws = Ws::new(&[("BUILD", src)]);
        let p = ws.load("");
        let errs = errors(&p).join("\n");
        assert!(
            errs.contains(want),
            "for `{src}`:\n  got  {errs}\n  want {want}"
        );
    }
}

#[test]
fn evaluation_stops_at_fatal_error_but_keeps_earlier_targets() {
    let ws = Ws::new(&[(
        "BUILD",
        "filegroup(name = 'a')\nfilegroup(name = 'a')\nfilegroup(name = 'late')",
    )]);
    let p = ws.load("");
    assert!(p.contains_errors);
    assert!(p.targets.contains_key("a"));
    assert!(!p.targets.contains_key("late"));
}

#[test]
fn undefined_names_and_restricted_syntax() {
    let ws = Ws::new(&[("BUILD", "nonexistent_rule(name = 'x')")]);
    let p = ws.load("");
    assert_eq!(
        errors(&p),
        vec!["ERROR: /ws/BUILD:1:1: name 'nonexistent_rule' is not defined".to_string()]
    );
    let ws = Ws::new(&[("BUILD", "def f():\n  pass\n")]);
    let p = ws.load("");
    assert!(errors(&p)[0].contains(
        "functions may not be defined in BUILD files. You may move the function to a .bzl file and load it."
    ));
    let ws = Ws::new(&[("BUILD", "for x in [1]:\n  pass\n")]);
    assert!(errors(&ws.load(""))[0].contains("`for` statements are not allowed in BUILD files."));
    let ws = Ws::new(&[("BUILD", "if True:\n  pass\n")]);
    assert!(errors(&ws.load(""))[0].contains("`if` statements are not allowed in BUILD files."));
    let ws = Ws::new(&[("BUILD", "filegroup(name='a', **{'srcs': []})")]);
    assert!(errors(&ws.load(""))[0].contains("**kwargs arguments are not allowed in BUILD files."));
    // Typo gets a suggestion.
    let ws = Ws::new(&[("BUILD", "filegrop(name='a')")]);
    assert!(errors(&ws.load(""))[0]
        .contains("name 'filegrop' is not defined (did you mean 'filegroup'?)"));
}

#[test]
fn print_is_captured_once() {
    let ws = Ws::new(&[("BUILD", "print('hello', 1 << 70)\nfilegroup(name='a')")]);
    let p = ws.load("");
    let prints: Vec<_> = p
        .events
        .iter()
        .filter(|e| e.kind == EventKind::Debug)
        .collect();
    assert_eq!(prints.len(), 1, "{:?}", p.events);
    assert_eq!(
        prints[0].render(),
        "DEBUG: /ws/BUILD:1:6: hello 1180591620717411303424"
    );
}

#[test]
fn package_function() {
    let ws = Ws::new(&[(
        "BUILD",
        r#"
package(
    default_visibility = ["//visibility:public"],
    default_testonly = True,
    default_deprecation = "old",
    features = ["f1"],
    default_compatible_with = ["//x:env"],
)
filegroup(name = "a")
filegroup(name = "b", visibility = ["//vis:__pkg__"], testonly = False)
"#,
    )]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert_eq!(p.default_visibility, vec!["//visibility:public"]);
    let a = rule(&p, "a");
    assert_eq!(a.visibility, vec!["//visibility:public"]);
    assert!(!a.extra.visibility_explicit);
    assert!(a.testonly);
    assert_eq!(
        a.attr_or_default("deprecation"),
        Some(AttrValue::Str("old".into()))
    );
    assert_eq!(
        a.attr_or_default("features"),
        Some(AttrValue::StrList(vec!["f1".into()]))
    );
    let b = rule(&p, "b");
    assert!(b.extra.visibility_explicit);
    assert_eq!(b.visibility, vec!["//vis:__pkg__"]);
    assert!(!b.testonly);
    assert_eq!(
        b.attr_or_default("compatible_with"),
        Some(AttrValue::LabelList(vec![Label::parse_canonical(
            "//x:env"
        )
        .unwrap()]))
    );
}

#[test]
fn package_function_errors() {
    for (src, want) in [
        ("package(default_visibility=[])\npackage(default_visibility=[])", "'package' can only be used once per BUILD file"),
        ("package()", "at least one argument must be given to the 'package' function"),
        ("package(bogus=1)", "unexpected keyword argument: bogus"),
        ("package('x')", "package() accepts no positional arguments"),
        ("package(default_visibility=['//a:b', '//visibility:typo'])", "Invalid visibility label '//visibility:typo'"),
        ("package(default_compatible_with=['//a:b','//a:b'])", "duplicate label(s) in default_compatible_with: //a:b"),
        ("package(default_applicable_licenses=['//a:b'], default_package_metadata=['//a:c'])", "Can not set both default_package_metadata and default_applicable_licenses."),
        ("package(default_testonly='x')", "expected value of type 'bool' for attribute 'default_testonly' in 'package' rule, but got \"x\" (string)"),
    ] {
        let ws = Ws::new(&[("BUILD", src)]);
        let e = errors(&ws.load("")).join("\n");
        assert!(e.contains(want), "for `{src}`: {e}");
    }
}

#[test]
fn glob_semantics() {
    let ws = Ws::new(&[
        (
            "BUILD",
            r#"
filegroup(name = "all", srcs = glob(["**/*.txt"], exclude = ["skip/**"]))
filegroup(name = "dirs", srcs = glob(["*"], exclude_directories = 0))
filegroup(name = "files", srcs = glob(["*"]))
genrule(name = "subs", outs = ["subs.txt"], cmd = ",".join(subpackages(include = ["**"])))
"#,
        ),
        ("a.txt", ""),
        ("sub/b.txt", ""),
        ("skip/c.txt", ""),
        ("pkg/BUILD", ""),
        ("pkg/d.txt", ""),
        ("pkg/deeper/BUILD.bazel", ""),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert_eq!(rule(&p, "all").srcs, vec!["//:a.txt", "//:sub/b.txt"]);
    // Subpackage `pkg` is excluded, regular dir `sub` and `skip` are included with dirs.
    assert_eq!(
        rule(&p, "dirs").srcs,
        vec!["//:BUILD", "//:a.txt", "//:skip", "//:sub"]
    );
    assert_eq!(rule(&p, "files").srcs, vec!["//:BUILD", "//:a.txt"]);
    // Bazel 9.3.2 subpackages() stops at the first package boundary and does not descend into pkg/deeper.
    assert_eq!(rule(&p, "subs").cmd.as_deref(), Some("pkg"));
}

#[test]
fn glob_errors_and_allow_empty() {
    for (src, want) in [
        ("x = glob([''])", "pattern cannot be empty (in glob pattern '')"),
        ("x = glob(['/abs'])", "pattern cannot be absolute (in glob pattern '/abs')"),
        ("x = glob(['a//b'])", "empty segment not permitted (in glob pattern 'a//b')"),
        ("x = glob(['../a'])", "segment '..' not permitted (in glob pattern '../a')"),
        ("x = glob(['a**'])", "recursive wildcard must be its own segment (in glob pattern 'a**')"),
        ("x = glob(['*.zzz'], allow_empty = False)", "glob pattern '*.zzz' didn't match anything, but allow_empty is set to False (the default value of allow_empty can be set with --incompatible_disallow_empty_glob)."),
        ("x = glob(['BUILD'], exclude = ['BUILD'], allow_empty = False)", "all files in the glob have been excluded, but allow_empty is set to False"),
        ("x = glob(['a'], allow_empty = 1)", "expected boolean for argument `allow_empty`, got `1`"),
        ("x = glob(['a'], exclude_directories = True)", "parameter 'exclude_directories' got value of type 'bool', want 'int'"),
        ("x = glob('a')", "expected value of type 'list(string)' for 'glob' argument, but got \"a\" (string)"),
        ("x = glob(['a'], bogus = 1)", "glob() got unexpected keyword argument 'bogus'"),
        ("x = subpackages(include = ['*'], allow_empty = False)", "subpackages pattern '*' didn't match anything, but allow_empty is set to False (the default value)"),
    ] {
        let ws = Ws::new(&[("BUILD", src)]);
        let e = errors(&ws.load("")).join("\n");
        assert!(e.contains(want), "for `{src}`: {e}");
    }
    let ws = Ws::new(&[(
        "BUILD",
        "x = glob(['*.zzz'])\nfilegroup(name='a', srcs = x)",
    )]);
    assert!(!ws.load("").contains_errors);
    // Config default (--incompatible_disallow_empty_glob).
    let ws = Ws::new(&[("BUILD", "x = glob(['*.zzz'])")]);
    let p = ws
        .loader_with(|c| c.allow_empty_glob = false)
        .load_package(&pid(""))
        .unwrap();
    assert!(errors(&p)[0].contains("didn't match anything"));
}

#[test]
fn native_introspection_functions() {
    let ws = Ws::new(&[(
        "pkg/BUILD",
        r#"
filegroup(name = "a", srcs = ["x", ":y", "//other:z"], tags = ["t"])
n = package_name()
r = repository_name()
rn = repo_name()
lbl = package_relative_label(":foo")
rule_a = existing_rule("a")
rules = existing_rules()
missing = existing_rule("nope")
genrule(name = "info", outs = [n + "_out", rn + "r.txt"], cmd = r + " " + lbl.name + " " + rule_a["kind"] + " " + str(len(rules)) + " " + str(missing) + " " + str(rule_a["srcs"]) + str(rule_a["tags"]))
"#,
    )]);
    let p = ws.load("pkg");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    let g = rule(&p, "info");
    assert_eq!(g.outs, vec!["pkg_out", "r.txt"]);
    assert_eq!(
        g.cmd.as_deref(),
        Some("@ foo filegroup 1 None (\":x\", \":y\", \"//other:z\")(\"t\",)")
    );
}

#[test]
fn exports_files_and_visibility() {
    let ws = Ws::new(&[(
        "BUILD",
        "exports_files(['a.txt', 'b.txt'], visibility = ['//x:__pkg__'])\nexports_files(['c.txt'])\nexports_files(['b.txt'], visibility=['//y:__pkg__'])",
    )]);
    let p = ws.load("");
    assert!(errors(&p)[0].contains("visibility for exported file 'b.txt' declared twice"));
    let ws = Ws::new(&[(
        "BUILD",
        "exports_files(['a.txt'], visibility = ['//x:__pkg__'])\nexports_files(['c.txt'])",
    )]);
    let p = ws.load("");
    assert!(!p.contains_errors);
    assert_eq!(
        p.exported_files["a.txt"],
        vec![Label::parse_canonical("//x:__pkg__").unwrap()]
    );
    assert_eq!(
        p.exported_files["c.txt"],
        vec![Label::parse_canonical("//visibility:public").unwrap()]
    );
    assert!(matches!(p.targets["a.txt"], Target::InputFile { .. }));
    let ws = Ws::new(&[("BUILD", "exports_files(['bad//name'])")]);
    assert!(errors(&ws.load("")).len() == 1);
}

#[test]
fn package_group_declaration() {
    let ws = Ws::new(&[(
        "BUILD",
        "package_group(name='g', packages=['//a/...', '-//a/b', 'public'], includes=[':h', '//o:p'])\npackage_group(name='h')",
    )]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    match &p.targets["g"] {
        Target::PackageGroup { packages, .. } => {
            assert_eq!(packages, &vec!["//a/...", "-//a/b", "public"])
        }
        t => panic!("{t:?}"),
    }
    assert_eq!(
        p.group_includes["g"],
        vec![
            Label::parse_canonical("//:h").unwrap(),
            Label::parse_canonical("//o:p").unwrap()
        ]
    );
    for (src, want) in [
        (
            "package_group(name='g', packages=['foo'])",
            "invalid package name 'foo': must start with '//', '@', or be 'public' or 'private'",
        ),
        (
            "package_group(name='g', packages=['-private'])",
            "Cannot negate \"private\" package specification",
        ),
        (
            "package_group()",
            "package_group() missing 1 required named argument: name",
        ),
        (
            "filegroup(name='g')\npackage_group(name='g')",
            "package group 'g' conflicts with existing filegroup rule",
        ),
    ] {
        let ws = Ws::new(&[("BUILD", src)]);
        let e = errors(&ws.load("")).join("\n");
        assert!(e.contains(want), "for `{src}`: {e}");
    }
}

#[test]
fn environment_group_declaration() {
    let ws = Ws::new(&[(
        "BUILD",
        "environment(name='a')\nenvironment(name='b')\nenvironment_group(name='grp', environments=[':a', ':b'], defaults=[':a'])",
    )]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert_eq!(p.environment_groups["grp"].0.len(), 2);
    assert_eq!(p.environment_groups["grp"].1.len(), 1);
    let ws = Ws::new(&[(
        "BUILD",
        "environment_group(name='grp', environments=[':a'], defaults=[':z'])",
    )]);
    assert!(errors(&ws.load(""))[0]
        .contains("default environment '//:z' is not a member of environment group 'grp'"));
}

#[test]
fn environment_group_and_licenses_validation() {
    for (build, expected) in [
        (
            "environment_group(name='g', environments=[], defaults=[])",
            "requires at least one environment",
        ),
        (
            "environment_group(name='g', environments=[':a', '//:a'], defaults=[])",
            "duplicate environment '//:a'",
        ),
    ] {
        let ws = Ws::new(&[("BUILD", build)]);
        let actual = load_errors(&ws, "").join("\n");
        assert!(actual.contains(expected), "{actual}");
    }
    for (call, expected) in [
        (
            "native.environment_group(name=name, environments=[':a'], defaults=[])",
            "environment_group() cannot be used inside a symbolic macro",
        ),
        (
            "native.licenses(['notice'])",
            "licenses() cannot be used inside a symbolic macro",
        ),
    ] {
        let bzl =
            format!("def _impl(name, **kwargs):\n    {call}\nm = macro(implementation=_impl)\n");
        let ws = Ws::new(&[
            ("BUILD", "load(':m.bzl', 'm')\nm(name='x')"),
            ("m.bzl", &bzl),
        ]);
        let actual = load_errors(&ws, "").join("\n");
        assert!(actual.contains(expected), "{actual}");
    }
}

#[test]
fn provider_definition_validation() {
    for (definition, expected) in [
        (
            "provider(fields=['x', 'x'])",
            "duplicate provider field 'x'",
        ),
        (
            "provider(fields={1: 'doc'})",
            "fields dict keys must be strings",
        ),
        (
            "provider(fields={'x': 1})",
            "fields dict values must be strings",
        ),
        ("provider(init=1)", "init must be callable"),
    ] {
        let bzl = format!("p = {definition}\n");
        let ws = Ws::new(&[("BUILD", "load(':p.bzl', 'p')"), ("p.bzl", &bzl)]);
        let actual = load_errors(&ws, "").join("\n");
        assert!(actual.contains(expected), "{definition}: {actual}");
    }
    let ws = Ws::new(&[
        ("BUILD", "load(':p.bzl', 'p', 'q')"),
        ("p.bzl", "def _init(**kwargs):\n    return kwargs\np, _raw = provider(fields={'x': 'doc'}, init=_init)\nq = provider(fields=['x', 'y'])\n"),
    ]);
    assert!(load_errors(&ws, "").is_empty());
}

#[test]
fn starlark_rule_attribute_and_name_limits() {
    let attrs = (0..201)
        .map(|i| format!("'a{i}': attr.string()"))
        .collect::<Vec<_>>()
        .join(", ");
    let bzl = format!(
        "def _impl(ctx): pass\nmy_rule = rule(implementation = _impl, attrs = {{{attrs}}})\n"
    );
    let ws = Ws::new(&[
        ("BUILD", "load(':rules.bzl', 'my_rule')"),
        ("rules.bzl", &bzl),
    ]);
    let actual = load_errors(&ws, "").join("\n");
    assert!(actual.contains("more than 200 attributes"), "{actual}");

    let boundary_name = "a".repeat(128);
    let bzl = format!(
        "def _impl(ctx): pass\nmy_rule = rule(implementation = _impl, name = '{boundary_name}')\n"
    );
    let ws = Ws::new(&[
        ("BUILD", "load(':rules.bzl', 'my_rule')"),
        ("rules.bzl", &bzl),
    ]);
    let errors = load_errors(&ws, "");
    assert!(errors.is_empty(), "{errors:?}");

    let long_name = "a".repeat(129);
    let bzl = format!(
        "def _impl(ctx): pass\nmy_rule = rule(implementation = _impl, name = '{long_name}')\n"
    );
    let ws = Ws::new(&[
        ("BUILD", "load(':rules.bzl', 'my_rule')"),
        ("rules.bzl", &bzl),
    ]);
    let actual = load_errors(&ws, "").join("\n");
    assert!(actual.contains("128 UTF-16 code units"), "{actual}");

    let utf16_over_limit_name = "😀".repeat(65);
    let bzl = format!(
        "def _impl(ctx): pass\nmy_rule = rule(implementation = _impl, name = '{utf16_over_limit_name}')\n"
    );
    let ws = Ws::new(&[
        ("BUILD", "load(':rules.bzl', 'my_rule')"),
        ("rules.bzl", &bzl),
    ]);
    let actual = load_errors(&ws, "").join("\n");
    assert!(actual.contains("128 UTF-16 code units"), "{actual}");
}

#[test]
fn bzl_load_macros_helpers_and_constants() {
    let ws = Ws::new(&[
        (
            "BUILD",
            r#"
load("//lib:defs.bzl", "my_lib", "VERSION", mylib2 = "my_lib")
load(":local.bzl", "local_rule")
my_lib(name = "x", srcs = ["s.txt"])
mylib2(name = "y")
local_rule(name = "z" + VERSION)
"#,
        ),
        ("s.txt", ""),
        ("lib/BUILD", ""),
        (
            "lib/defs.bzl",
            r#"
load(":helpers.bzl", "mk")
VERSION = "1"
_private = "hidden"
def my_lib(name, srcs = []):
    # helper from the defining module, a transitive load and native.*
    native.filegroup(name = mk(name), srcs = srcs)
    native.genrule(name = name, srcs = [mk(name)], outs = [name + ".out"], cmd = _private)
"#,
        ),
        ("lib/helpers.bzl", "def mk(n):\n    return n + '_files'\n"),
        (
            "local.bzl",
            "def local_rule(name):\n    native.filegroup(name = name)\n",
        ),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    for n in ["x", "x_files", "y", "y_files", "z1"] {
        assert!(
            p.targets.contains_key(n),
            "{n} missing: {:?}",
            p.targets.keys()
        );
    }
    assert_eq!(rule(&p, "x").cmd.as_deref(), Some("hidden"));
    assert_eq!(rule(&p, "x_files").srcs, vec!["//:s.txt"]);
    assert_eq!(p.loads.len(), 2);
}

#[test]
fn bzl_load_errors() {
    // missing file
    let ws = Ws::new(&[("BUILD", "load(':nope.bzl', 'x')")]);
    let e = load_errors(&ws, "").join("\n");
    assert!(e.contains("cannot load '//:nope.bzl': no such file"), "{e}");
    // missing symbol (+ suggestion)
    let ws = Ws::new(&[
        ("BUILD", "load(':a.bzl', 'wrong')"),
        ("a.bzl", "right = 1\n"),
    ]);
    let e = load_errors(&ws, "").join("\n");
    assert!(
        e.contains("file '//:a.bzl' does not contain symbol 'wrong'"),
        "{e}"
    );
    // starlark error inside bzl surfaces with location
    let ws = Ws::new(&[
        ("BUILD", "load(':a.bzl', 'x')"),
        ("a.bzl", "x = undefined_thing\n"),
    ]);
    let e = load_errors(&ws, "").join("\n");
    assert!(
        e.contains("ERROR: /ws/a.bzl:1:5: name 'undefined_thing' is not defined"),
        "{e}"
    );
    assert!(e.contains("compilation of module 'a.bzl' failed"), "{e}");
    // cycles
    let ws = Ws::new(&[
        ("BUILD", "load(':a.bzl', 'x')"),
        ("a.bzl", "load(':b.bzl', 'y')\nx = 1\n"),
        ("b.bzl", "load(':a.bzl', 'x')\ny = 1\n"),
    ]);
    let e = load_errors(&ws, "").join("\n");
    assert!(
        e.contains(
            "cycle detected in extension files: \n    /BUILD\n.-> //:a.bzl\n|   //:b.bzl\n`-- //:a.bzl"
        ),
        "{e}"
    );
    // A label in a directory that is not a package, inside an enclosing package.
    let ws = Ws::new(&[
        ("BUILD", "load('//a/b:c.bzl', 'x')"),
        ("a/BUILD", ""),
        ("a/b/c.bzl", "x = 1\n"),
    ]);
    let e = load_errors(&ws, "").join("\n");
    assert!(
        e.contains(
            "Label '//a/b:c.bzl' is invalid because 'a/b' is not a package; perhaps you meant to put the colon here: '//a:b/c.bzl'?"
        ),
        "{e}"
    );
    // A label whose own package does not exist but whose file lives in a package below it.
    let ws = Ws::new(&[
        ("BUILD", "load('//x:y/z.bzl', 'v')"),
        ("x/y/BUILD", ""),
        ("x/y/z.bzl", "v = 1\n"),
    ]);
    let e = load_errors(&ws, "").join("\n");
    assert!(
        e.contains(
            "Label '//x:y/z.bzl' is invalid because 'x/y' is a subpackage; perhaps you meant to put the colon here: '//x/y:z.bzl'?"
        ),
        "{e}"
    );
    // A cycle reached through the prelude starts at the package's BUILD file, then the prelude.
    let ws = Ws::new(&[
        ("BUILD", ""),
        ("tools/build_rules/prelude_bazel", "load('//:a.bzl', 'x')\n"),
        ("a.bzl", "load(':b.bzl', 'y')\nx = 1\n"),
        ("b.bzl", "load(':a.bzl', 'x')\ny = 1\n"),
    ]);
    let e = load_errors(&ws, "").join("\n");
    assert!(
        e.contains(
            "cycle detected in extension files: \n    /BUILD\n    //tools/build_rules:prelude_bazel\n.-> //:a.bzl\n|   //:b.bzl\n`-- //:a.bzl"
        ),
        "{e}"
    );
    // A cached cycle failure is not replayed with another package's BUILD path.
    let ws = Ws::new(&[
        ("BUILD", "load(':a.bzl', 'x')"),
        ("p/BUILD", "load('//:a.bzl', 'x')"),
        ("a.bzl", "load(':b.bzl', 'y')\nx = 1\n"),
        ("b.bzl", "load(':a.bzl', 'x')\ny = 1\n"),
    ]);
    let e = load_errors(&ws, "p").join("\n");
    assert!(e.contains("    p/BUILD\n.-> //:a.bzl"), "{e}");
    // external repo that is not defined: surfaces, no scraper fallback
    let ws = Ws::new(&[(
        "BUILD",
        "load('@rules_foo//foo:defs.bzl', 'foo_library')\nfoo_library(name='x')",
    )]);
    let e = load_errors(&ws, "").join("\n");
    assert!(
        e.contains(
            "Unable to find package for @@[unknown repo 'rules_foo' requested from @@]//foo:defs.bzl: The repository '@@[unknown repo 'rules_foo' requested from @@]' could not be resolved"
        ),
        "{e}"
    );
    assert!(ws.try_load("").is_err());
    // bzl without a package
    let ws = Ws::new(&[
        ("BUILD", "load('//nopkg:a.bzl', 'x')"),
        ("nopkg/a.bzl", "x=1"),
    ]);
    // The root package encloses `nopkg`, so Bazel reports the label crossing a package boundary.
    let e = load_errors(&ws, "").join("\n");
    assert!(
        e.contains("Label '//nopkg:a.bzl' is invalid because 'nopkg' is not a package; perhaps you meant to put the colon here: '//:nopkg/a.bzl'?"),
        "{e}"
    );
    // With no enclosing package at all, the file simply has no package.
    let ws = Ws::new(&[
        ("p/BUILD", "load('//nopkg:a.bzl', 'x')"),
        ("nopkg/a.bzl", "x=1"),
    ]);
    let e = load_errors(&ws, "p").join("\n");
    assert!(e.contains("Every .bzl file must have a corresponding package, but '//nopkg:a.bzl' does not have one."), "{e}");
    // load crossing a package boundary
    let ws = Ws::new(&[
        ("BUILD", "load('//:sub/a.bzl', 'x')"),
        ("sub/BUILD", ""),
        ("sub/a.bzl", "x=1"),
    ]);
    let e = load_errors(&ws, "").join("\n");
    assert!(e.contains("Label '//:sub/a.bzl' is invalid because 'sub' is a subpackage; perhaps you meant to put the colon here: '//sub:a.bzl'?"), "{e}");
    // a relative label without ':' is a label in the loading file's package (protobuf's BUILD
    // files `load("test_plugin_injection.bzl", ...)`); an empty or malformed one is invalid.
    let ws = Ws::new(&[
        (
            "BUILD",
            "load('a.bzl', 'x')\nfilegroup(name = 'f' + str(x))",
        ),
        ("a.bzl", "x=1"),
    ]);
    assert!(
        ws.load("").targets.contains_key("f1"),
        "{:?}",
        load_errors(&ws, "")
    );
    let ws = Ws::new(&[("BUILD", "load('', 'x')"), ("a.bzl", "x=1")]);
    assert!(load_errors(&ws, "")[0].contains("is not a valid label"));
}

#[test]
fn bzl_function_defined_in_one_module_uses_own_globals() {
    // A name defined in the BUILD file must NOT leak into the bzl, and vice versa.
    let ws = Ws::new(&[
        (
            "BUILD",
            "load(':a.bzl', 'f')\nVALUE = 'build'\nf(name = 'n')",
        ),
        (
            "a.bzl",
            "def f(name):\n    native.filegroup(name = name + VALUE)\n",
        ),
    ]);
    let e = load_errors(&ws, "").join("\n");
    assert!(e.contains("name 'VALUE' is not defined"), "{e}");
}

#[test]
fn starlark_rules_are_typed() {
    let ws = Ws::new(&[
        (
            "BUILD",
            r#"
load(":r.bzl", "my_rule")
my_rule(name = "a", srcs = ["f.txt"], opt = "yes", count = 3, out = "a.o")
my_rule(name = "b", srcs = [], mode = "x")
"#,
        ),
        ("f.txt", ""),
        (
            "r.bzl",
            r#"
def _impl(ctx):
    return [DefaultInfo()]
my_rule = rule(
    implementation = _impl,
    attrs = {
        "srcs": attr.label_list(allow_files = True, mandatory = True),
        "opt": attr.string(default = "no"),
        "count": attr.int(default = 1),
        "mode": attr.string(values = ["a", "b"], default = "a"),
        "out": attr.output(),
        "_hidden": attr.label(default = Label("//:hidden")),
    },
    outputs = {"log": "%{name}.log"},
)
"#,
        ),
    ]);
    let p = ws.load("");
    // rule b has invalid enum value `x` => fatal error at b, but a is fine.
    let e = errors(&p).join("\n");
    assert!(
        e.contains("invalid value in 'mode' attribute: has to be one of 'a' or 'b' instead of 'x'"),
        "{e}"
    );
    let a = rule(&p, "a");
    assert_eq!(a.rule_class, "my_rule");
    assert_eq!(a.attr_or_default("opt"), Some(AttrValue::Str("yes".into())));
    assert_eq!(a.attr_or_default("count"), Some(AttrValue::Int(3)));
    assert_eq!(a.attr_or_default("mode"), Some(AttrValue::Str("a".into())));
    assert!(matches!(p.targets["a.o"], Target::OutputFile { .. }));
    assert!(matches!(p.targets["a.log"], Target::OutputFile { .. }));
    assert_eq!(
        a.attr_or_default("_hidden"),
        Some(AttrValue::Label(Some(
            Label::parse_canonical("//:hidden").unwrap()
        ))),
        "private attrs take their schema default"
    );
}

#[test]
fn starlark_rule_errors() {
    let bzl = "def _i(ctx): pass\nr = rule(implementation=_i, attrs={'x': attr.int(mandatory=True), 's': attr.string()})\n";
    for (call, want) in [
        (
            "r(name='a')",
            "missing value for mandatory attribute 'x' in 'r' rule",
        ),
        (
            "r(name='a', x='no')",
            "expected value of type 'int' for attribute 'x' in 'r' rule, but got \"no\" (string)",
        ),
        (
            "r(name='a', x=1, s=2)",
            "expected value of type 'string' for attribute 's' in 'r' rule, but got 2 (int)",
        ),
        (
            "r(name='a', x=1, nope=2)",
            "no such attribute 'nope' in 'r' rule",
        ),
        (
            "r(name='a', x=1, _x=2)",
            "no such attribute '_x' in 'r' rule",
        ),
    ] {
        let ws = Ws::new(&[
            ("BUILD", &format!("load(':r.bzl', 'r')\n{call}")),
            ("r.bzl", bzl),
        ]);
        let e = load_errors(&ws, "").join("\n");
        assert!(e.contains(want), "for `{call}`: {e}");
    }
    // rule() misuse
    let ws = Ws::new(&[
        ("BUILD", "load(':r.bzl', 'r')"),
        (
            "r.bzl",
            "def _i(ctx): pass\nr = rule(implementation=_i, attrs={'x': 1})",
        ),
    ]);
    assert!(load_errors(&ws, "")[0].contains("want Attribute"));
    let ws = Ws::new(&[("BUILD", "load(':r.bzl', 'r')"), ("r.bzl", "r = rule()")]);
    assert!(load_errors(&ws, "")[0]
        .contains("rule() missing 1 required positional argument: implementation"));
    // calling a rule during load
    let ws = Ws::new(&[
        ("BUILD", "load(':c.bzl', 'x')"),
        ("r.bzl", "def _i(ctx): pass\nr = rule(implementation=_i)"),
        ("c.bzl", "load(':r.bzl', 'r')\nr(name='x')\nx = 1"),
    ]);
    assert!(load_errors(&ws, "")
        .join("\n")
        .contains("can only be used while evaluating a BUILD file"));
    // an unexported rule
    let ws = Ws::new(&[
        ("BUILD", "load(':r.bzl', 'mk')\nmk()(name='x')"),
        (
            "r.bzl",
            "def _i(ctx): pass\ndef mk():\n    return rule(implementation=_i)",
        ),
    ]);
    assert!(load_errors(&ws, "")
        .join("\n")
        .contains("Invalid rule class hasn't been exported by a bzl file"));
}

#[test]
fn symbolic_macros() {
    let ws = Ws::new(&[
        (
            "BUILD",
            r#"
load(":m.bzl", "my_macro")
my_macro(name = "foo", srcs = ["a"], visibility = ["//vis:__pkg__"])
filegroup(name = "plain")
"#,
        ),
        (
            "m.bzl",
            r#"
def _impl(name, srcs, visibility, **kwargs):
    native.filegroup(name = name, srcs = srcs, visibility = visibility)
    native.genrule(name = name + "_gen", outs = [name + "_gen.txt"], cmd = "x", visibility = visibility)
    native.filegroup(name = "stray")
my_macro = macro(
    implementation = _impl,
    attrs = {"srcs": attr.label_list(mandatory = True)},
)
"#,
        ),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    let foo = rule(&p, "foo");
    assert_eq!(foo.extra.macro_instance.as_deref(), Some("foo"));
    assert_eq!(foo.extra.generator_name.as_deref(), Some("foo"));
    assert_eq!(foo.srcs, vec!["//:a"]);
    assert!(p.targets.contains_key("foo_gen"));
    assert!(p.targets.contains_key("foo_gen.txt"));
    // Macro namespace violations are recorded (enforced in analysis) but are not load errors.
    assert_eq!(
        p.macro_namespace_violating_targets
            .get("stray")
            .map(std::string::String::as_str),
        Some("foo")
    );
    assert!(!p.macro_namespace_violating_targets.contains_key("foo_gen"));
    assert!(rule(&p, "plain").extra.macro_instance.is_none());
    // Visibility of macro-created targets includes the defining package.
    assert!(foo
        .extra
        .effective_visibility
        .iter()
        .any(|l| l.canonical_form() == "//:__pkg__"));
}

#[test]
fn symbolic_macro_delegates_defaults_and_select_values_not_keys() {
    let ws = Ws::new(&[
        (
            "BUILD",
            r#"
load(":m.bzl", "m")
m(name = "defaults")
m(name = "selected", deps = select({":flag": [":chosen"], "//conditions:default": [":fallback"]}))
"#,
        ),
        (
            "m.bzl",
            r#"
def _impl(name, visibility, deps):
    native.filegroup(name = name, visibility = visibility)
m = macro(implementation = _impl, attrs = {"deps": attr.label_list(default = [Label("//:default_dep")])})
"#,
        ),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    let labels = |name| {
        rule(&p, name).extra.macro_visibility_chain[0]
            .delegated_labels
            .iter()
            .map(Label::canonical_form)
            .collect::<Vec<_>>()
    };
    assert_eq!(labels("defaults"), vec!["//:default_dep"]);
    assert_eq!(labels("selected"), vec!["//:chosen", "//:fallback"]);
}

#[test]
fn lazy_macro_expansion_loads_only_requested_package_pieces() {
    let ws = Ws::new(&[
        (
            "BUILD",
            r#"
load(":m.bzl", "make")
make(name = "wanted")
make(name = "unused", should_fail = True)
filegroup(name = "root", srcs = [":wanted_child"])
"#,
        ),
        (
            "m.bzl",
            r#"
def _impl(name, should_fail, visibility):
    if should_fail:
        fail("unrequested macro piece was expanded")
    native.filegroup(name = name + "_child", visibility = visibility)

make = macro(
    implementation = _impl,
    attrs = {"should_fail": attr.bool(default = False, configurable = False)},
)
"#,
        ),
    ]);
    let loader = ws.loader_with(|config| {
        config.lazy_macro_expansion_packages = vec!["*".into()];
    });
    let package = loader.load_package_for_target(&pid(""), "root").unwrap();
    assert!(!package.contains_errors, "{:?}", errors(&package));
    assert!(package.targets.contains_key("wanted_child"));
    assert!(!package.targets.contains_key("unused_child"));
    let outcome = PatternResolver::new(loader, PathFragment::empty())
        .resolve_patterns(&["//:root".to_string()]);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert!(outcome
        .targets
        .iter()
        .any(|target| target.label().canonical_form() == "//:root"));

    let eager = ws.load("");
    assert!(eager.contains_errors);
    assert!(errors(&eager)
        .join("\n")
        .contains("unrequested macro piece was expanded"));

    let unselected_loader = ws.loader_with(|config| {
        config.lazy_macro_expansion_packages = vec!["another_package".into()];
    });
    let unselected = unselected_loader
        .load_package_for_target(&pid(""), "root")
        .unwrap();
    assert!(unselected.contains_errors);
}

#[test]
fn symbolic_macro_errors() {
    let bzl = "def _i(name, **kw):\n    native.filegroup(name = name)\nm = macro(implementation=_i, attrs={'x': attr.int(mandatory=True)})\n";
    for (call, want) in [
        (
            "m(name='a')",
            "missing value for mandatory attribute 'x' in 'm' macro",
        ),
        (
            "m(name='a', x='s')",
            "expected value of type 'int' for attribute 'x' in 'm' macro, but got \"s\" (string)",
        ),
        (
            "m(name='a', x=1, y=1)",
            "no such attribute 'y' in 'm' macro",
        ),
        (
            "m(x=1)",
            "missing value for mandatory attribute 'name' in 'm' macro",
        ),
        (
            "filegroup(name='a')\nm(name='a', x=1)",
            "macro 'a' conflicts with an existing target.",
        ),
        (
            "m(name='a', x=1)\nm(name='a', x=1)",
            "macro 'a' conflicts with an existing macro",
        ),
        ("m('a')", "m() accepts no positional arguments"),
    ] {
        let ws = Ws::new(&[
            ("BUILD", &format!("load(':m.bzl', 'm')\n{call}")),
            ("m.bzl", bzl),
        ]);
        let e = load_errors(&ws, "").join("\n");
        assert!(e.contains(want), "for `{call}`: {e}");
    }
    let ws = Ws::new(&[
        ("BUILD", "load(':c.bzl', 'y')"),
        ("m.bzl", bzl),
        ("c.bzl", "load(':m.bzl', 'm')\nm(name='x', x=1)\ny = 1"),
    ]);
    assert!(load_errors(&ws, "")
        .join("\n")
        .contains("Cannot instantiate a macro when loading a .bzl file."));
}

#[test]
fn legacy_macro_function() {
    let ws = Ws::new(&[
        ("BUILD", "load(':m.bzl', 'mk')\nmk('a')\nmk('b')"),
        ("m.bzl", "def mk(n):\n    native.filegroup(name = n)\n    native.genrule(name = n + '_g', srcs = [':' + n], outs = [n + '.o'], cmd = '')\n"),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert_eq!(p.rules().count(), 4);
}

#[test]
fn input_file_and_subpackage_checks() {
    let ws = Ws::new(&[
        (
            "BUILD",
            "filegroup(name='a', srcs=['real.txt', 'missing.txt', 'sub/x.txt'])",
        ),
        ("real.txt", ""),
        ("sub/BUILD", ""),
        ("sub/x.txt", ""),
    ]);
    let p = ws.load("");
    let e = errors(&p).join("\n");
    assert!(e.contains("Label '//:sub/x.txt' is invalid because 'sub' is a subpackage; perhaps you meant to put the colon here: '//sub:x.txt'?"), "{e}");
    assert!(p.targets.contains_key("real.txt"));
    assert!(
        matches!(p.targets["missing.txt"], Target::InputFile { .. }),
        "referenced files become assumed input targets"
    );
}

#[test]
fn select_attributes() {
    let ws = Ws::new(&[(
        "BUILD",
        r#"
filegroup(name = "a", srcs = select({":cond": ["x"], "//conditions:default": ["y"]}) + ["z"])
genrule(name = "g", outs = select({"//conditions:default": ["o"]}), cmd = "")
"#,
    )]);
    let p = ws.load("");
    // outs is nonconfigurable
    assert!(
        errors(&p)
            .join("\n")
            .contains("attribute \"outs\" is not configurable"),
        "{:?}",
        errors(&p)
    );
    let a = rule(&p, "a");
    assert!(a.extra.attr_values["srcs"].is_select());
    assert_eq!(a.srcs, vec!["//:y", "//:z"]);
    let labels: Vec<String> = a.extra.attr_values["srcs"]
        .labels()
        .iter()
        .map(zel_cmdline::Label::canonical_form)
        .collect();
    let mut sorted = labels;
    sorted.sort();
    assert_eq!(sorted, vec!["//:cond", "//:x", "//:y", "//:z"]);
}

#[test]
fn package_lookup_rules() {
    let ws = Ws::new(&[
        ("dir_build/BUILD/keep", ""), // a *directory* named BUILD
        ("both/BUILD", "filegroup(name='from_build')"),
        ("both/BUILD.bazel", "filegroup(name='from_bazel')"),
        ("only_build/BUILD", "filegroup(name='x')"),
        ("ignored/BUILD", "filegroup(name='x')"),
        ("ignored/deep/BUILD", "filegroup(name='x')"),
        ("deleted/BUILD", "filegroup(name='x')"),
        (".bazelignore", "# comment\n\nignored\n"),
    ]);
    // directory named BUILD is not a BUILD file
    let e = ws.try_load("dir_build").unwrap_err();
    assert!(e.message.starts_with("no such package 'dir_build': BUILD file not found in any of the following directories. Add a BUILD file to a directory to mark it as a package.\n - dir_build"), "{}", e.message);
    // BUILD.bazel wins over BUILD
    let p = ws.load("both");
    assert!(p.targets.contains_key("from_bazel") && !p.targets.contains_key("from_build"));
    assert!(ws.load("only_build").targets.contains_key("x"));
    // .bazelignore (prefix match)
    for pkg in ["ignored", "ignored/deep"] {
        let e = ws.try_load(pkg).unwrap_err();
        assert!(
            e.message
                .contains("Package is considered deleted due to .bazelignore"),
            "{}",
            e.message
        );
    }
    // --deleted_packages
    let loader = ws.loader_with(|c| {
        c.lookup.deleted_packages.insert(pid("deleted"));
    });
    let e = loader.load_package(&pid("deleted")).unwrap_err();
    assert!(
        e.message
            .contains("Package is considered deleted due to --deleted_packages"),
        "{}",
        e.message
    );
    assert!(loader.load_package(&pid("only_build")).is_ok());
    // unknown repository
    let rid = PackageIdentifier::create(
        zel_cmdline::RepositoryName::create("nope").unwrap(),
        PathFragment::empty(),
    )
    .unwrap();
    let e = ws.loader().load_package(&rid).unwrap_err();
    // Bazel's wording for an unresolvable repo (RepositoryMapping.getOrCreate / PackageLookupFunction).
    assert!(
        e.message.contains(
            "The repository '@@[unknown repo 'nope' requested from @@]' could not be resolved"
        ),
        "{}",
        e.message
    );
    // lookup API
    let l = ws.loader();
    let cfg = &l.config().lookup;
    assert!(matches!(
        cfg.lookup(&pid("both")),
        PackageLookup::Found { .. }
    ));
}

#[test]
fn repo_bazel_ignore_directories_and_defaults() {
    let ws = Ws::new(&[
        ("REPO.bazel", "repo(default_visibility = ['//visibility:public'])\nignore_directories(['**/node_modules'])\n"),
        ("a/BUILD", "filegroup(name='x')"),
        ("a/node_modules/BUILD", "filegroup(name='x')"),
        ("node_modules/BUILD", ""),
    ]);
    let p = ws.load("a");
    assert_eq!(rule(&p, "x").visibility, vec!["//visibility:public"]);
    assert!(ws
        .try_load("a/node_modules")
        .unwrap_err()
        .message
        .contains("ignore_directories() in REPO.bazel"));
    assert!(ws.try_load("node_modules").is_err());

    // `repo()` after `ignore_directories()` must fail in Bazel 9.3.2.
    let bad = Ws::new(&[
        (
            "REPO.bazel",
            "ignore_directories(['x'])\nrepo(default_visibility = ['//visibility:public'])\n",
        ),
        ("a/BUILD", "filegroup(name='x')"),
    ]);
    assert!(bad
        .try_load("a")
        .unwrap_err()
        .message
        .contains("if repo() is called, it must be called before any other functions"));
}

#[test]
fn prelude_is_injected() {
    let ws = Ws::new(&[
        (
            "tools/build_rules/prelude_bazel",
            "def helper(n):\n    native.filegroup(name = n)\nPRELUDE_CONST = 'c'\n",
        ),
        ("tools/build_rules/BUILD", ""),
        (
            "BUILD",
            "helper('from_prelude')\nfilegroup(name = PRELUDE_CONST)",
        ),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert!(p.targets.contains_key("from_prelude") && p.targets.contains_key("c"));
}

#[test]
fn evaluate_build_file_wrapper() {
    let ws = Ws::new(&[("src/BUILD", "filegroup(name='a')")]);
    let pkg = Package::evaluate_build_file(
        pid("src"),
        &ws.root,
        ws.root.get_relative_str("src/BUILD"),
        "filegroup(name='a')\nfilegroup(name='b')",
        ws.fs.clone(),
    )
    .unwrap();
    assert_eq!(
        pkg.rules()
            .map(|r| r.label.name().to_string())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    let err = Package::evaluate_build_file(
        pid("src"),
        &ws.root,
        ws.root.get_relative_str("src/BUILD"),
        "bogus()",
        ws.fs.clone(),
    )
    .unwrap_err();
    assert!(err.contains("name 'bogus' is not defined"));
}

// ---------------------------------------------------------------------------------------------
// Target pattern resolution
// ---------------------------------------------------------------------------------------------

fn resolver(ws: &Ws, rel: &str) -> PatternResolver {
    PatternResolver::new(ws.loader(), PathFragment::create(rel))
}

fn labels(o: &ResolveOutcome) -> Vec<String> {
    o.targets
        .iter()
        .map(|t| t.label().canonical_form())
        .collect()
}

fn tree() -> Ws {
    Ws::new(&[
        (
            "BUILD",
            "filegroup(name = 'root')\nexports_files(['top.txt'])",
        ),
        ("top.txt", ""),
        (
            "a/BUILD",
            "filegroup(name = 'a1')\nfilegroup(name = 'a2', srcs = ['f.txt'])",
        ),
        ("a/f.txt", ""),
        (
            "a/b/BUILD",
            "filegroup(name = 'b1')\ngenrule(name = 'gen', outs = ['gen.out'], cmd = 'x')",
        ),
        ("a/b/c/BUILD", "filegroup(name = 'c1')"),
        ("ignored/BUILD", "filegroup(name = 'bad')"),
        ("a/ignored2/BUILD", "filegroup(name = 'bad2')"),
        ("noBuild/x.txt", ""),
        (".bazelignore", "ignored\na/ignored2\n"),
    ])
}

#[test]
fn resolve_single_and_package_wildcards() {
    let ws = tree();
    let r = resolver(&ws, "");
    let o = r.resolve_patterns(&["//a:a1".into(), "//a:all".into()]);
    assert!(o.errors.is_empty(), "{:?}", o.errors);
    assert_eq!(labels(&o), vec!["//a:a1", "//a:a2"]);
    // `:*` includes files (implicit inputs) and the package's BUILD file, which Bazel registers as an
    // input-file target of every package (loader.rs finish: `//pkg:BUILD`).
    let o = r.resolve_patterns(&["//a:*".into()]);
    assert_eq!(
        labels(&o),
        vec!["//a:BUILD", "//a:a1", "//a:a2", "//a:f.txt"]
    );
    let o = r.resolve_patterns(&["//a/b:all-targets".into()]);
    assert_eq!(
        labels(&o),
        vec!["//a/b:BUILD", "//a/b:b1", "//a/b:gen", "//a/b:gen.out"]
    );
    // shorthand
    let o = r.resolve_patterns(&["//a/b/c".into()]);
    assert!(o.targets.is_empty());
    assert_eq!(o.errors.len(), 1, "no target named `c` in //a/b/c");
    assert!(o.errors[0].message.starts_with("no such target '//a/b/c:c': target 'c' not declared in package 'a/b/c' defined by /ws/a/b/c/BUILD"), "{}", o.errors[0].message);
}

#[test]
fn resolve_recursive_patterns_respect_ignores() {
    let ws = tree();
    let r = resolver(&ws, "");
    let o = r.resolve_patterns(&["//...".into()]);
    assert!(o.errors.is_empty(), "{:?}", o.errors);
    let l = labels(&o);
    assert!(l.contains(&"//:root".to_string()));
    assert!(l.contains(&"//a/b/c:c1".to_string()));
    assert!(!l.iter().any(|x| x.contains("bad")), "{l:?}");
    // rules only: no files, no generated outputs
    assert!(!l.contains(&"//:top.txt".to_string()) && !l.contains(&"//a/b:gen.out".to_string()));
    let o = r.resolve_patterns(&["//a/...".into()]);
    assert_eq!(
        labels(&o),
        vec!["//a:a1", "//a:a2", "//a/b:b1", "//a/b:gen", "//a/b/c:c1"]
    );
    let o = r.resolve_patterns(&["//a/...:*".into()]);
    assert!(labels(&o).contains(&"//a/b:gen.out".to_string()));
    // no packages below a directory without BUILD files
    let o = r.resolve_patterns(&["//noBuild/...".into()]);
    assert_eq!(o.errors[0].message, "no targets found beneath 'noBuild'");
    let o = r.resolve_patterns(&["//doesnotexist/...".into()]);
    assert_eq!(
        o.errors[0].message,
        "no targets found beneath 'doesnotexist'"
    );
    // ignored package asked for directly
    let o = r.resolve_patterns(&["//ignored:bad".into()]);
    assert!(
        o.errors[0]
            .message
            .contains("Package is considered deleted due to .bazelignore"),
        "{:?}",
        o.errors
    );
}

#[test]
fn resolve_negative_patterns_subtract_in_order() {
    let ws = tree();
    let r = resolver(&ws, "");
    let o = r.resolve_patterns(&["//a/...".into(), "-//a/b/...".into()]);
    assert_eq!(labels(&o), vec!["//a:a1", "//a:a2"]);
    // A later positive pattern adds back what an earlier negative removed.
    let o = r.resolve_patterns(&["//a/...".into(), "-//a/b/...".into(), "//a/b:b1".into()]);
    assert_eq!(labels(&o), vec!["//a:a1", "//a:a2", "//a/b:b1"]);
    // Leading negative pattern has nothing to subtract from.
    let o = r.resolve_patterns(&["-//a/b/...".into(), "//a/b:b1".into()]);
    assert_eq!(labels(&o), vec!["//a/b:b1"]);
    let o = r.resolve_patterns(&["//a:a1".into(), "-//a:a1".into()]);
    assert!(o.targets.is_empty() && o.errors.is_empty());
}

#[test]
fn resolve_relative_to_client_directory() {
    let ws = tree();
    let r = resolver(&ws, "a");
    let o = r.resolve_patterns(&[":a1".into(), "b:b1".into()]);
    assert!(o.errors.is_empty(), "{:?}", o.errors);
    assert_eq!(labels(&o), vec!["//a:a1", "//a/b:b1"]);
    let o = r.resolve_patterns(&["...".into()]);
    assert_eq!(
        labels(&o),
        vec!["//a:a1", "//a:a2", "//a/b:b1", "//a/b:gen", "//a/b/c:c1"]
    );
    let o = r.resolve_patterns(&[":all".into()]);
    assert_eq!(labels(&o), vec!["//a:a1", "//a:a2"]);
    let o = r.resolve_patterns(&["b/...".into(), "-b/c/...".into()]);
    assert_eq!(labels(&o), vec!["//a/b:b1", "//a/b:gen"]);
    // Absolute patterns ignore the directory.
    let o = r.resolve_patterns(&["//:root".into()]);
    assert_eq!(labels(&o), vec!["//:root"]);
}

#[test]
fn resolve_path_as_target() {
    let ws = tree();
    let r = resolver(&ws, "");
    // File in package `a` (exists, referenced by a2).
    let o = r.resolve_patterns(&["a/f.txt".into()]);
    assert_eq!(labels(&o), vec!["//a:f.txt"], "{:?}", o.errors);
    // A directory that is a package itself resolves to the target named like the directory.
    let o = r.resolve_patterns(&["a".into()]);
    assert!(
        o.errors[0]
            .message
            .starts_with("no such target '//a:a': target 'a' not declared in package 'a'"),
        "{:?}",
        o.errors
    );
    // From within a/: `f.txt` relative to the client directory.
    let r2 = resolver(&ws, "a");
    assert_eq!(
        labels(&r2.resolve_patterns(&["f.txt".into()])),
        vec!["//a:f.txt"]
    );
    // No enclosing package at all (root has a BUILD here, so use a workspace without one).
    let ws2 = Ws::new(&[("x/y.txt", "")]);
    let o = resolver(&ws2, "").resolve_patterns(&["x/y.txt".into()]);
    assert_eq!(
        o.errors[0].message,
        "couldn't determine target from filename 'x/y.txt'"
    );
}

#[test]
fn resolve_error_messages() {
    let ws = tree();
    let r = resolver(&ws, "");
    let o = r.resolve_patterns(&["//:nonexistent".into()]);
    assert_eq!(
        o.errors[0].message,
        "no such target '//:nonexistent': target 'nonexistent' not declared in package '' defined by /ws/BUILD"
    );
    let o = r.resolve_patterns(&["//nope:x".into()]);
    assert_eq!(
        o.errors[0].message,
        "no such package 'nope': BUILD file not found in any of the following directories. Add a BUILD file to a directory to mark it as a package.\n - nope"
    );
    // A source file that exists but isn't exported.
    let ws3 = Ws::new(&[
        ("BUILD", "filegroup(name='x')"),
        ("secret.txt", ""),
        ("dir/f", ""),
    ]);
    let o = resolver(&ws3, "").resolve_patterns(&["//:secret.txt".into(), "//:dir".into()]);
    assert!(o.errors[0].message.ends_with("; however, a source file of this name exists.  (Perhaps add 'exports_files([\"secret.txt\"])' to BUILD?)"), "{}", o.errors[0].message);
    assert!(o.errors[1].message.ends_with("; however, a source directory of this name exists.  (Perhaps add 'exports_files([\"dir\"])' to BUILD, or define a filegroup?)"), "{}", o.errors[1].message);
    // Typos get suggestions.
    let ws4 = Ws::new(&[(
        "BUILD",
        "filegroup(name='server')\nfilegroup(name='client')",
    )]);
    let o = resolver(&ws4, "").resolve_patterns(&["//:sever".into()]);
    assert!(
        o.errors[0].message.ends_with(" (did you mean server?)"),
        "{}",
        o.errors[0].message
    );
    // Rule consuming a source of that name.
    // Referenced source labels participate in typo suggestions.
    let ws5 = Ws::new(&[
        ("BUILD", "filegroup(name='core_lib', srcs=['foo_bar.cc'])"),
        ("foo_bar.cc", ""),
    ]);
    let o = resolver(&ws5, "").resolve_patterns(&["//:foo_bar".into()]);
    assert!(
        o.errors[0].message.ends_with(" (did you mean foo_bar.cc?)"),
        "{}",
        o.errors[0].message
    );
    // Syntax errors.
    let o = r.resolve_patterns(&["//a//b".into()]);
    assert!(
        o.errors[0]
            .message
            .starts_with("invalid package name 'a//b'"),
        "{:?}",
        o.errors
    );
    // Package with errors: reported, with the package's own events.
    let ws6 = Ws::new(&[("BUILD", "bogus()\nfilegroup(name='ok')")]);
    let r6 = resolver(&ws6, "");
    let o = r6.resolve_patterns(&["//:all".into()]);
    assert_eq!(
        o.errors[0].message,
        "error loading package '': Package '' contains errors"
    );
    assert!(o
        .events
        .iter()
        .any(|e| e.render().contains("name 'bogus' is not defined")));
}

#[test]
fn resolve_external_repo_patterns() {
    let fs = Arc::new(InMemoryFileSystem::default());
    let root = PathFragment::create("/ws");
    let ext = PathFragment::create("/ob/external/rules_x+1");
    for (p, c) in [
        ("/ws/BUILD", "filegroup(name='m')"),
        ("/ob/external/rules_x+1/BUILD", "filegroup(name='root')"),
        (
            "/ob/external/rules_x+1/sub/BUILD",
            "filegroup(name='s')\nexports_files(['f'])",
        ),
        ("/ob/external/rules_x+1/sub/f", ""),
    ] {
        let path = PathFragment::create(p);
        fs.create_directory_and_parents(&path.parent_directory().unwrap())
            .unwrap();
        fs.write_file(&path, c.as_bytes()).unwrap();
    }
    let mut res = SimpleRepoResolver::new(root);
    res.external.insert("rules_x+1".into(), ext);
    res.apparent.insert(
        "rules_x".into(),
        zel_cmdline::RepositoryName::create("rules_x+1").unwrap(),
    );
    let loader = PackageLoader::new(LoaderConfig::new(fs, Arc::new(res)));
    let r = PatternResolver::new(loader, PathFragment::empty());
    let o = r.resolve_patterns(&["@rules_x//...".into()]);
    assert!(o.errors.is_empty(), "{:?}", o.errors);
    let l: Vec<String> = o
        .targets
        .iter()
        .map(|t| t.label().canonical_form())
        .collect();
    assert_eq!(l, vec!["@@rules_x+1//:root", "@@rules_x+1//sub:s"]);
    let o = r.resolve_patterns(&["@rules_x//sub:*".into(), "@@rules_x+1//:root".into()]);
    // sub: BUILD, f, s + root
    assert_eq!(o.targets.len(), 4, "{:?}", o.errors);
    // //... in the main repo does not include the external repo.
    let o = r.resolve_patterns(&["//...".into()]);
    assert_eq!(o.targets.len(), 1);
    let o = r.resolve_patterns(&["@nonexistent//...".into()]);
    assert!(o.errors[0].message.contains("The repository '@@[unknown repo 'nonexistent' requested from @@]' could not be resolved"), "{:?}", o.errors);
}

#[test]
fn generated_rule_class_schemas() {
    let rcs = crate::rule_class::native_rule_classes();
    // Declaration order comes from real Bazel (`Rule.getAttributes()`).
    let g = &rcs["genrule"];
    let pos = |n: &str| g.attr_order.iter().position(|x| x == n).unwrap();
    assert_eq!(g.attr_order[0], "name");
    assert!(
        pos("visibility") < pos("srcs") && pos("srcs") < pos("tools") && pos("tools") < pos("outs")
    );
    assert!(
        g.implicit.contains_key("$genrule_setup") && g.implicit.contains_key(":action_listener")
    );
    assert!(g.attr("exec_tools").is_none());
    assert_eq!(g.attr("stamp").unwrap().ty, crate::attr::AttrType::Tristate);
    assert!(g.attr("tools").unwrap().tool_dep == Some(true));
    assert!(g.attr("visibility").unwrap().order_independent && g.attr("visibility").unwrap().nodep);
    assert!(!g.attr("outs").unwrap().configurable);
    assert!(g.attr("outs").unwrap().mandatory);
    // test_suite is testonly by default and has the `$implicit_tests` magic attribute.
    let ts = &rcs["test_suite"];
    assert!(ts.implicit.contains_key("$implicit_tests"));
    assert_eq!(
        ts.attr("testonly").unwrap().default_value(),
        crate::attr::AttrValue::Bool(true)
    );
    // Starlark kinds.
    let t = crate::rule_class::starlark_rule_class(
        "t",
        vec![crate::attr::Attribute::new(
            "x",
            crate::attr::AttrType::String,
        )],
        false,
        true,
        vec![],
        false,
    );
    assert!(
        t.implicit.contains_key("$test_wrapper") && t.implicit.contains_key(":coverage_support")
    );
    assert_eq!(t.attr_order.last().unwrap(), "x");
    assert!(t.attr("size").is_some() && t.attr("env").is_none());
    let p = crate::rule_class::starlark_rule_class("p", vec![], false, false, vec![], false);
    assert!(p.implicit.is_empty() || !p.implicit.contains_key("$test_wrapper"));
    assert!(p.attr("expect_failure").is_some());
}

#[test]
fn order_independent_tags_and_implicit_tests() {
    let ws = Ws::new(&[(
        "BUILD",
        "sh_test(name='t1', srcs=['a.sh'], tags=['b', 'a'])\n\
         sh_test(name='t2', srcs=['a.sh'], tags=['manual'])\n\
         test_suite(name='all')\n\
         test_suite(name='sel', tags=['a'])\n",
    )]);
    let pkg = ws.load("");
    let rule = |n: &str| match &pkg.targets[n] {
        crate::Target::Rule(r) => r.clone(),
        _ => panic!(),
    };
    assert_eq!(
        rule("t1").extra.attr_values["tags"],
        crate::attr::AttrValue::StrList(vec!["a".into(), "b".into()])
    );
    let labels = |n: &str| -> Vec<String> {
        rule(n).extra.attr_values["$implicit_tests"]
            .labels()
            .iter()
            .map(zel_cmdline::Label::canonical_form)
            .collect()
    };
    assert_eq!(labels("all"), vec!["//:t1"]);
    assert_eq!(labels("sel"), vec!["//:t1"]);
}

// ---------------------------------------------------------------------------------------------
// Syntax errors and load failures surface like Bazel (verified against Bazel 9.3.2).

#[test]
fn build_syntax_errors_are_reported_like_bazel() {
    let ws = Ws::new(&[("BUILD", "this is not valid\n")]);
    let p = ws.load("");
    assert!(p.contains_errors);
    assert_eq!(
        errors(&p),
        vec![
            "ERROR: /ws/BUILD:1:6: 'is' not supported, use '==' instead".to_string(),
            "ERROR: /ws/BUILD:1:6: syntax error at 'is': expected newline".to_string(),
        ]
    );
    // BUILD-file restrictions end loading before name resolution would report anything.
    let ws = Ws::new(&[("BUILD", "def f(): pass\nundefined_thing()\n")]);
    assert_eq!(
        errors(&ws.load("")),
        vec!["ERROR: /ws/BUILD:1:1: functions may not be defined in BUILD files. You may move the function to a .bzl file and load it.".to_string()]
    );
    // Resolver errors come in traversal order: argument checks before the callee's name.
    let ws = Ws::new(&[("BUILD", "f(a = 1, 2)\n")]);
    assert_eq!(
        errors(&ws.load("")),
        vec![
            "ERROR: /ws/BUILD:1:10: positional argument may not follow keyword argument"
                .to_string(),
            "ERROR: /ws/BUILD:1:1: name 'f' is not defined".to_string(),
        ]
    );
}

#[test]
fn load_failures_abort_package_loading() {
    // Missing .bzl file: an exception, not a package with errors.
    let ws = Ws::new(&[("BUILD", "load(':nope.bzl', 'x')\n")]);
    let e = ws.try_load("").unwrap_err();
    assert_eq!(
        e.message,
        "error loading package '': cannot load '//:nope.bzl': no such file"
    );
    // Malformed labels are reported at the label, then loading fails.
    let ws = Ws::new(&[("BUILD", "load('a', 'x')\n")]);
    let e = ws.try_load("").unwrap_err();
    assert_eq!(
        e.message,
        "error loading package '': malformed load statements"
    );
    assert_eq!(
        e.events.iter().map(super::lookup::PackageEvent::render).collect::<Vec<_>>(),
        vec!["ERROR: /ws/BUILD:1:6: in load statement: The label must reference a file with extension \".bzl\" or \".scl\"".to_string()]
    );
    // Resolver errors (private symbol) are reported before any load is attempted.
    let ws = Ws::new(&[("BUILD", "load('//:missing.bzl', '_p')\n")]);
    let p = ws.load("");
    assert_eq!(
        errors(&p),
        vec!["ERROR: /ws/BUILD:1:25: symbol '_p' is private and cannot be imported".to_string()]
    );
    // A .bzl with static errors fails to *compile*; the BUILD's load is fatal.
    let ws = Ws::new(&[("BUILD", "load(':a.bzl', 'x')\n"), ("a.bzl", "x = (\n")]);
    let e = ws.try_load("").unwrap_err();
    assert_eq!(
        e.message,
        "error loading package '': compilation of module 'a.bzl' failed"
    );
    assert_eq!(
        e.events[0].render(),
        "ERROR: /ws/a.bzl:2:1: syntax error at 'newline': expected expression"
    );
}

#[test]
fn missing_symbol_is_an_evaluation_error_at_the_symbol() {
    let ws = Ws::new(&[
        ("BUILD", "load(':a.bzl', 'wrong')\n"),
        ("a.bzl", "right = 1\n"),
    ]);
    let p = ws.load("");
    let e = errors(&p).join("\n");
    // (The source line is only shown for files that exist on disk; this workspace is in memory.)
    assert!(
        e.contains("ERROR: Traceback (most recent call last):\n\tFile \"/ws/BUILD\", line 1, column 17, in <toplevel>\n"),
        "{e}"
    );
    assert!(
        e.contains("Error: file '//:a.bzl' does not contain symbol 'wrong'"),
        "{e}"
    );
}

#[test]
fn package_with_errors_is_a_pattern_error_with_details() {
    let ws = Ws::new(&[("BUILD", "filegroup(name = 'a')\nthis is not valid\n")]);
    let o = resolver(&ws, "").resolve_patterns(&["//:all".into()]);
    let pe = o.errors[0].package_errors.as_ref().expect("package errors");
    assert_eq!(pe.package.package_fragment().to_string(), "");
    assert!(!pe.include_files);
    assert_eq!(pe.first_error, "'is' not supported, use '==' instead");
}

// ---- round 6A: rule classes derived from the Bazel sources -----------------------------------

#[test]
fn generated_rule_defs_contain_no_probe_fixture_constants() {
    let src = include_str!("rule_defs_gen.rs");
    for bad in ["//:dummy", "//:cs\"", "//:tt\"", "//:p_genrule", "\"true\""] {
        assert!(
            !src.contains(bad),
            "probe constant {bad} leaked into rule_defs_gen.rs"
        );
    }
}

#[test]
fn native_rule_classes_follow_9_3_2_definitions() {
    let rcs = crate::rule_class::native_rule_classes();
    for k in [
        "extra_action",
        "action_listener",
        "starlark_doc_extract",
        "genquery",
        "label_flag",
        "label_setting",
        "alias",
    ] {
        assert!(rcs.contains_key(k), "{k} missing");
    }
    // `LabelBuildSettings` (9.3.2): no `on_leave_scope`; late-bound `:alias`.
    let lf = &rcs["label_flag"];
    assert!(!lf.attr_order.contains(&"on_leave_scope".to_string()));
    assert!(lf.attr_or_implicit(":alias").unwrap().default.is_none());
    // Mandatory attributes have no default (`alias.actual`, `genquery.scope`).
    assert!(rcs["alias"].attr("actual").unwrap().default.is_none());
    assert!(rcs["alias"].attr("actual").unwrap().mandatory);
    assert!(rcs["genquery"].attr("scope").unwrap().default.is_none());
    // `NativeBuildRule`: `licenses` is nonconfigurable; the exec-configured `:action_listener` is a tool dep.
    assert!(!rcs["filegroup"].attr("licenses").unwrap().configurable);
    assert_eq!(
        rcs["filegroup"]
            .attr_or_implicit(":action_listener")
            .unwrap()
            .tool_dep,
        Some(true)
    );
    // `exemptFromConstraintChecking` rules do not have `target_compatible_with`.
    assert!(rcs["constraint_value"]
        .attr("target_compatible_with")
        .is_none());
}

#[test]
fn package_defaults_are_recorded_as_not_explicit() {
    let ws = Ws::new(&[("p/BUILD", "package(default_testonly = True, features = ['f'])\nfilegroup(name = 'a')\nfilegroup(name = 'b', features = ['own'])\n")]);
    let p = ws.load("p");
    let rule = |n: &str| match &p.targets[n] {
        Target::Rule(r) => r.clone(),
        _ => panic!("not a rule"),
    };
    let a = rule("a");
    assert!(a.extra.pkg_default_attrs.contains(&"testonly".to_string()));
    assert!(a.extra.pkg_default_attrs.contains(&"features".to_string()));
    let b = rule("b");
    assert!(b.extra.pkg_default_attrs.contains(&"testonly".to_string()));
    assert!(!b.extra.pkg_default_attrs.contains(&"features".to_string()));
    assert!(b.extra.own_features.is_some());
}

#[test]
fn bazel_parity_packages_visibility_and_globals() {
    // 1. Visibility simplification (`public` overrides all, `private` dropped when mixed, empty -> `private`).
    let ws = Ws::new(&[(
        "BUILD",
        r#"
package(default_visibility = ["//visibility:private", "//x:g"])
filegroup(name = "a")
filegroup(name = "b", visibility = ["//visibility:public", "//x:g"])
filegroup(name = "c", visibility = [])
config_setting(name = "cs", values = {"compilation_mode": "opt"})
v = package_default_visibility()
genrule(name = "vis_out", outs = ["v.txt"], cmd = ",".join([str(x) for x in v]))
"#,
    )]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert_eq!(rule(&p, "a").visibility, vec!["//x:g"]);
    assert_eq!(rule(&p, "b").visibility, vec!["//visibility:public"]);
    assert_eq!(rule(&p, "c").visibility, vec!["//visibility:private"]);
    assert_eq!(rule(&p, "cs").visibility, vec!["//visibility:public"]);
    assert_eq!(
        rule(&p, "vis_out").cmd.as_deref(),
        Some("@@//x:g,@@//:__pkg__")
    );

    // 2. BUILD InputFile is pre-inserted so declaring a rule named `BUILD` conflicts.
    let ws = Ws::new(&[("BUILD", "filegroup(name = 'BUILD')")]);
    let p = ws.load("");
    assert!(p.contains_errors);
    assert!(errors(&p)[0].contains("conflicts with existing source file"));

    // 3. BUILD globals exclude `native`, `struct`, `Label`, `provider`.
    for bad in [
        "x = struct(a = 1)",
        "x = Label(':a')",
        "x = provider()",
        "native.filegroup(name = 'x')",
    ] {
        let ws = Ws::new(&[("BUILD", bad)]);
        assert!(ws.load("").contains_errors, "expected error for `{bad}`");
    }

    // 4. `javatests/` packages default `default_testonly = True`, and test rules ignore `default_testonly = False`.
    let ws = Ws::new(&[
        ("BUILD", ""),
        ("javatests/foo/BUILD", "filegroup(name = 'lib')"),
        ("pkg/BUILD", "package(default_testonly = False)\nsh_test(name = 'my_test', srcs = ['t.sh'], size = 'small')"),
    ]);
    let jt = ws.load("javatests/foo");
    assert!(rule(&jt, "lib").testonly);
    let pt = ws.load("pkg");
    let t = rule(&pt, "my_test");
    assert!(t.testonly);
    assert_eq!(
        t.attr_or_default("timeout"),
        Some(AttrValue::Str("short".into()))
    );
    assert_eq!(
        t.attr_or_default("name"),
        Some(AttrValue::Str("my_test".into()))
    );
    assert!(t.rule_tags().contains(&"small".to_string()));
    assert!(t.rule_tags().contains(&"short".to_string()));
}

#[test]
fn bazel_parity_select_attrs_and_implicit_outputs() {
    let ws = Ws::new(&[
        (
            "BUILD",
            r#"
load(":defs.bzl", "r_cb", "r_tmpls", "r_types")
r_cb(name = "sub/a", mode = "m1")
r_tmpls(name = "sub/b", srcs = ["foo.cc"], tag = select({"//conditions:default": "ok"}))
r_types(
    name = "t1",
    nums = [1, 2],
    slist = depset(["a", "b"]),
    sum_i = select({"//conditions:default": 2147483647}) + select({"//conditions:default": 1}),
    lbl = select({"//conditions:default": None}),
    d = {"x": "1", "y": "2"},
)
"#,
        ),
        (
            "defs.bzl",
            r#"
def _impl(ctx):
    pass

def _outs(mode):
    return {"out": "%{dirname}%{basename}." + mode}

r_cb = rule(
    implementation = _impl,
    attrs = {"mode": attr.string(default = "d", values = ["m1", "m2"])},
    outputs = _outs,
)

r_tmpls = rule(
    implementation = _impl,
    attrs = {
        "srcs": attr.label_list(allow_files = True),
        "tag": attr.string(),
    },
    outputs = {
        "gen": "%{dirname}%{basename}_%{srcs}_%{tag}.o",
        "dir_only": "%{dirname}fixed.txt",
    },
)

r_types = rule(
    implementation = _impl,
    attrs = {
        "nums": attr.int_list(),
        "slist": attr.string_list(),
        "sum_i": attr.int(),
        "lbl": attr.label(),
        "d": attr.label_keyed_string_dict(),
    },
)
"#,
        ),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert_eq!(rule(&p, "sub/a").outs, vec!["sub/a.m1"]);
    // Label stems and unconditional-simplified `tag`.
    assert_eq!(
        rule(&p, "sub/b").outs,
        vec!["sub/b_foo_ok.o", "sub/fixed.txt"]
    );
    let implicit_names: Vec<_> = rule(&p, "sub/b")
        .extra
        .implicit_outputs
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(implicit_names, ["gen", "dir_only"]);
    let t1 = rule(&p, "t1");
    // Unconditional select simplification + 32-bit wrap on int addition.
    assert_eq!(t1.extra.attr_values["sum_i"], AttrValue::Int(-2147483648));
    // `select({"//conditions:default": None})` on `label` leaves attribute unset.
    assert!(!t1.extra.attr_values.contains_key("lbl"));
    // `depset` accepted as `string_list`.
    assert_eq!(
        t1.extra.attr_values["slist"],
        AttrValue::StrList(vec!["a".into(), "b".into()])
    );

    // IntList rejects values outside signed 32-bit, LabelKeyedStringDict rejects duplicate labels,
    // allowed_values checks inside select() branches, and `.scl` restricts globals.
    let bad_int = Ws::new(&[
        (
            "BUILD",
            "load(':d.bzl', 'r')\nr(name='a', nums=[2147483648])",
        ),
        (
            "d.bzl",
            "def _i(ctx): pass\nr = rule(implementation=_i, attrs={'nums': attr.int_list()})",
        ),
    ]);
    assert!(errors(&bad_int.load(""))[0].contains("32-bit integer"));

    let dup_lkd = Ws::new(&[
        ("BUILD", "load(':d.bzl', 'r')\nr(name='a', d={'x': '1', ':x': '2'})"),
        ("d.bzl", "def _i(ctx): pass\nr = rule(implementation=_i, attrs={'d': attr.label_keyed_string_dict()})"),
    ]);
    assert!(errors(&dup_lkd.load(""))[0].contains("duplicate labels"));

    let bad_sel_val = Ws::new(&[
        ("BUILD", "load(':d.bzl', 'r')\nr(name='a', m=select({':c': 'bad', '//conditions:default': 'a'}))"),
        ("d.bzl", "def _i(ctx): pass\nr = rule(implementation=_i, attrs={'m': attr.string(values=['a', 'b', 'c'])})"),
    ]);
    assert!(errors(&bad_sel_val.load(""))[0]
        .contains("has to be one of 'a', 'b', or 'c' instead of 'bad'"));

    let scl_restricted = Ws::new(&[
        ("BUILD", "load(':c.scl', 'V')\nfilegroup(name='f' + str(V))"),
        ("c.scl", "x = select({'//conditions:default': 1})\nV = 1"),
    ]);
    assert!(load_errors(&scl_restricted, "")
        .join("\n")
        .contains("name 'select' is not defined"));
}

#[test]
fn computed_defaults_cover_select_branches_and_implicit_outputs() {
    let defs = r#"
def _impl(ctx):
    pass

def _default(mode, dep):
    if mode == "bad":
        fail("bad unselected branch")
    return [dep, Label(input = ":" + mode)]

def _outs(suffix):
    return {"generated": "%{dirname}%{basename}." + suffix}

r = rule(
    implementation = _impl,
    attrs = {
        "mode": attr.string(),
        "dep": attr.label(default = Label(":fixed")),
        "suffix": attr.string(default = "gen"),
        "_implicit": attr.label_list(default = _default),
    },
    outputs = _outs,
)
"#;
    let ws = Ws::new(&[
        ("defs.bzl", defs),
        (
            "BUILD",
            r#"
load(":defs.bzl", "r")
r(name = "dir/x", mode = select({"//:cond": "first", "//conditions:default": "second"}))
"#,
        ),
    ]);
    let pkg = ws.load("");
    assert!(!pkg.contains_errors, "{:?}", errors(&pkg));
    let r = rule(&pkg, "dir/x");
    let labels: Vec<String> = r
        .dependency_labels()
        .iter()
        .map(Label::canonical_form)
        .collect();
    assert!(labels.contains(&"//:fixed".to_string()));
    assert!(labels.contains(&"//:first".to_string()));
    assert!(labels.contains(&"//:second".to_string()));
    assert!(matches!(
        pkg.targets.get("first"),
        Some(Target::InputFile { .. })
    ));
    assert!(matches!(
        pkg.targets.get("second"),
        Some(Target::InputFile { .. })
    ));
    assert_eq!(r.extra.implicit_outputs[0].0, "generated");
    assert_eq!(r.extra.implicit_outputs[0].1[0].name(), "dir/x.gen");
    assert_eq!(r.extra.computed_defaults["_implicit"].len(), 2);

    let bad = Ws::new(&[
        ("defs.bzl", defs),
        (
            "BUILD",
            r#"
load(":defs.bzl", "r")
r(name = "x", mode = select({"//:cond": "bad", "//conditions:default": "good"}))
"#,
        ),
    ]);
    assert!(errors(&bad.load(""))
        .iter()
        .any(|e| e.contains("bad unselected branch")));
}

#[test]
fn computed_defaults_correlate_identical_selector_keys() {
    let defs = r#"
def _impl(ctx): pass
def _default(value):
    if value not in ["aA", "bB"]:
        fail("unreachable combination")
    return Label(":dep")
r = rule(implementation = _impl, attrs = {
    "value": attr.string(),
    "_dep": attr.label(default = _default),
})
"#;
    let ws = Ws::new(&[
        ("defs.bzl", defs),
        (
            "BUILD",
            r#"
load(":defs.bzl", "r")
r(name = "x", value = select({"//:cond": "a", "//conditions:default": "b"}) + select({"//conditions:default": "B", "//:cond": "A"}))
"#,
        ),
    ]);
    let pkg = ws.load("");
    assert!(!pkg.contains_errors, "{:?}", errors(&pkg));
    assert_eq!(rule(&pkg, "x").extra.computed_defaults["_dep"].len(), 2);

    let defs = r#"
def _impl(ctx): pass
def _default(value): return Label(":dep")
r = rule(implementation = _impl, attrs = {
    "value": attr.string(),
    "_dep": attr.label(default = _default),
})
"#;
    let choices = |prefix: &str| {
        (0..9)
            .map(|i| format!("'//:c{i}': '{prefix}{i}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let build = format!(
        "load(':defs.bzl', 'r')\nr(name='x', value=select({{{}}}) + select({{{}}}))",
        choices("a"),
        choices("b")
    );
    let ws = Ws::new(&[("defs.bzl", defs), ("BUILD", &build)]);
    let pkg = ws.load("");
    assert!(!pkg.contains_errors, "{:?}", errors(&pkg));
    assert_eq!(rule(&pkg, "x").extra.computed_defaults["_dep"].len(), 9);
}

#[test]
fn computed_defaults_reject_excess_combinations_and_invalid_outputs() {
    let defs = r#"
def _impl(ctx): pass
def _default(a, b): return Label(":dep")
r = rule(implementation = _impl, attrs = {
    "a": attr.string(), "b": attr.string(),
    "_dep": attr.label(default = _default),
})
"#;
    let choices = |n: usize| {
        (0..n)
            .map(|i| format!("'//:c{i}': '{i}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    for (count, should_fail) in [(8, false), (9, true)] {
        let build = format!(
            "load(':defs.bzl', 'r')\nr(name='x', a=select({{{}}}), b=select({{{}}}))",
            choices(count),
            choices(8),
        );
        let ws = Ws::new(&[("defs.bzl", defs), ("BUILD", &build)]);
        let pkg = ws.load("");
        assert_eq!(pkg.contains_errors, should_fail, "{:?}", errors(&pkg));
        if should_fail {
            assert!(errors(&pkg).iter().any(|e| e.contains("64 combinations")));
        }
    }

    let ws = Ws::new(&[
        (
            "BUILD",
            "load(':defs.bzl', 'r')\nr(name='x', names=['a', 'b'])",
        ),
        (
            "defs.bzl",
            r#"
def _impl(ctx): pass
r = rule(implementation = _impl, attrs = {"names": attr.string_list()},
         outputs = {"out": "%{name}_%{names}"})
"#,
        ),
    ]);
    assert!(errors(&ws.load(""))
        .iter()
        .any(|e| e.contains("Invalid placeholder")));

    for (definition, expected) in [
        (
            "bad = attr.int(default = _default)",
            "function defaults are not allowed",
        ),
        (
            "bad = rule(implementation = _impl, attrs = {'dep': attr.label(default = _default)})",
            "must be private",
        ),
        (
            "bad = aspect(implementation = _impl, attrs = {'_dep': attr.label(default = _default)})",
            "with computed default value is unsupported",
        ),
        (
            "bad = rule(implementation = _impl, attrs = {'late': attr.label(default = configuration_field(fragment = 'cpp', name = 'custom_malloc'))})",
            "must be private",
        ),
    ] {
        let bzl = format!("def _impl(ctx): pass\ndef _default(): return None\n{definition}\n");
        let ws = Ws::new(&[("defs.bzl", &bzl), ("BUILD", "load(':defs.bzl', 'bad')")]);
        let errors = load_errors(&ws, "");
        assert!(errors.iter().any(|e| e.contains(expected)), "{definition}: {errors:?}");
    }

    let ws = Ws::new(&[
        ("BUILD", "load(':defs.bzl', 'r')\nr(name='x')"),
        (
            "defs.bzl",
            r#"
def _impl(ctx): pass
def _default(): return ["not a Label"]
r = rule(implementation = _impl, attrs = {"_dep": attr.label_list(default = _default)})
"#,
        ),
    ]);
    assert!(errors(&ws.load(""))
        .iter()
        .any(|e| e.contains("expected a list of labels")));

    let ws = Ws::new(&[
        (
            "BUILD",
            "load(':defs.bzl', 'r_test')\nr_test(name='x', size='small')",
        ),
        (
            "defs.bzl",
            r#"
def _impl(ctx): pass
def _default(timeout): return Label(":dep")
r_test = rule(implementation = _impl, test = True, attrs = {"_dep": attr.label(default = _default)})
"#,
        ),
    ]);
    assert!(errors(&ws.load(""))
        .iter()
        .any(|e| e.contains("No such regular (non computed) attribute 'timeout'")));
}

#[test]
fn bazel_parity_macros_features_package_group_and_glob() {
    // 1. Symbolic macro namespace for submacros, main submacro allowed once, and assumed input files.
    let ws = Ws::new(&[
        (
            "BUILD",
            r#"
load(":m.bzl", "parent_m", "bad_sub_m")
parent_m(name = "top", top_src = "top_in.txt")
bad_sub_m(name = "bad")
"#,
        ),
        (
            "m.bzl",
            r#"
def _sub(name, **kw):
    native.filegroup(name = name, srcs = ["inside_only.txt"])

sub_m = macro(implementation = _sub)

def _parent(name, top_src, **kw):
    # Main submacro with same name as parent is allowed once.
    sub_m(name = name)
    sub_m(name = name + "_extra")

parent_m = macro(implementation = _parent, attrs = {"top_src": attr.label()})

def _bad_parent(name, **kw):
    sub_m(name = "illegal_submacro")

bad_sub_m = macro(implementation = _bad_parent)
"#,
        ),
    ]);
    let p = ws.load("");
    assert!(p.contains_errors);
    assert!(errors(&p)
        .join("\n")
        .contains("cannot declare submacro named 'illegal_submacro'"));
    // `top_in.txt` (top-level macro explicit attr) IS an assumed input file; `inside_only.txt`
    // (referenced only inside symbolic macro) is NOT.
    assert!(p.targets.contains_key("top_in.txt"));
    assert!(!p.targets.contains_key("inside_only.txt"));

    // 2. FeatureSet merge (`-f` wins over `f`, `no_layering_check` -> `-layering_check`) + transactional package().
    let ws = Ws::new(&[
        ("REPO.bazel", "repo(features = ['repo_on'])\n"),
        (
            "BUILD",
            r#"
package(features = ["a", "-a", "no_layering_check"])
filegroup(name = "f", features = ["a", "-repo_on"])
"#,
        ),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert_eq!(p.args.features, vec!["repo_on", "-a", "-layering_check"]);
    assert_eq!(
        rule(&p, "f").attr_or_default("features"),
        Some(AttrValue::StrList(
            vec!["a", "-layering_check", "-repo_on"]
                .into_iter()
                .map(String::from)
                .collect()
        ))
    );

    // 3. Invalid package_group spec records error event and STILL adds the group.
    let ws = Ws::new(&[(
        "BUILD",
        "package_group(name = 'g', packages = ['//ok:__pkg__', 'bad'])",
    )]);
    let p = ws.load("");
    assert!(p.contains_errors);
    assert!(
        matches!(p.targets.get("g"), Some(Target::PackageGroup { packages, .. }) if packages == &vec!["//ok:__pkg__".to_string()])
    );

    // 4. EnvironmentGroup cycle detection does not stack overflow.
    let ws = Ws::new(&[(
        "BUILD",
        "environment(name = 'e1', fulfills = [':e2'])\nenvironment(name = 'e2', fulfills = [':e1'])\nenvironment_group(name = 'eg', environments = [':e1', ':e2'], defaults = [':e1'])",
    )]);
    let p = ws.load("");
    assert!(p.contains_errors);
    assert!(errors(&p)
        .join("\n")
        .contains("cycle detected in environment_group 'eg'"));

    // 5. Glob `@` sorting (`:@` sorted before `;` since ':' (58) < ';' (59) < '@' (64)) & dotfiles:
    // `*.txt` skips `.hidden.txt`, while bare `*` matches dotfiles.
    let ws = Ws::new(&[
        (
            "BUILD",
            "filegroup(name = 'g', srcs = glob(['*.txt']))\nfilegroup(name = 'all', srcs = glob(['*'], exclude = ['BUILD']))",
        ),
        ("@at.txt", ""),
        (";semi.txt", ""),
        (".hidden.txt", ""),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert_eq!(rule(&p, "g").srcs, vec!["//:@at.txt", "//:;semi.txt"]);
    assert_eq!(
        rule(&p, "all").srcs,
        vec!["//:.hidden.txt", "//:@at.txt", "//:;semi.txt"]
    );
}

#[test]
fn starlark_config_rule_inheritance_and_symbolic_macro_finalizers() {
    // 1. `config.string_set`, `repeatable=True` validation, `config.exec(exec_group=...)` type check,
    // and mandatory `build_setting_default` on string/string_set settings.
    let bad_rep = Ws::new(&[
        ("BUILD", "load(':b.bzl', 's')"),
        (
            "b.bzl",
            "s = rule(implementation = lambda ctx: [], build_setting = config.string_list(repeatable = True))",
        ),
    ]);
    assert!(bad_rep.try_load("").unwrap_err().events.iter().any(|e| e
        .message
        .contains("'repeatable' can only be set for a setting with 'flag = True'")));

    let bad_exec = Ws::new(&[
        ("BUILD", "load(':b.bzl', 'r')"),
        (
            "b.bzl",
            "r = rule(implementation = lambda ctx: [], attrs = {'dep': attr.label(cfg = config.exec(exec_group = 123))})",
        ),
    ]);
    assert!(bad_exec
        .try_load("")
        .unwrap_err()
        .events
        .iter()
        .any(|e| e.message.contains("exec_group")));

    let bad_test_name = Ws::new(&[
        ("BUILD", "load(':b.bzl', 'not_suffixed')"),
        (
            "b.bzl",
            "not_suffixed = rule(implementation = lambda ctx: [], test = True)",
        ),
    ]);
    assert!(bad_test_name
        .try_load("")
        .unwrap_err()
        .message
        .contains("test rule class names must end with '_test'"));

    let ws_set = Ws::new(&[
        (
            "BUILD",
            "load(':b.bzl', 'ss_flag')\nss_flag(name = 'present', build_setting_default = ['b', 'a', 'b'])\nss_flag(name = 'missing')",
        ),
        (
            "b.bzl",
            "ss_flag = rule(implementation = lambda ctx: [], build_setting = config.string_set(flag = True, repeatable = True))",
        ),
    ]);
    let p_set = ws_set.load("");
    assert!(p_set.contains_errors);
    assert!(errors(&p_set)
        .join("\n")
        .contains("missing value for mandatory attribute 'build_setting_default'"));
    assert_eq!(
        rule(&p_set, "present").attr_or_default("build_setting_default"),
        Some(AttrValue::StrList(vec!["b".to_string(), "a".to_string()]))
    );
    assert!(
        rule(&p_set, "present")
            .extra
            .rule_class
            .as_ref()
            .unwrap()
            .starlark
            .as_ref()
            .unwrap()
            .build_setting_flag
    );

    // 2. `rule(parent = ..., extendable = ..., initializer = ...)`.
    let ws_ext = Ws::new(&[
        (
            "BUILD",
            "load(':r.bzl', 'child_rule')\nchild_rule(name = 'c', extra = 'hi')",
        ),
        (
            "r.bzl",
            r#"
def _base_init(name, base_val = "from_base", **kwargs):
    return {"base_val": base_val + "_init"}

base_rule = rule(
    implementation = lambda ctx: [],
    attrs = {"base_val": attr.string()},
    initializer = _base_init,
    extendable = True,
)

def _child_init(name, extra = "", **kwargs):
    return {"extra": extra + "!"}

child_rule = rule(
    implementation = lambda ctx: [],
    parent = base_rule,
    attrs = {"extra": attr.string()},
    initializer = _child_init,
)
"#,
        ),
    ]);
    let p_ext = ws_ext.load("");
    assert!(!p_ext.contains_errors, "{:?}", errors(&p_ext));
    let c = rule(&p_ext, "c");
    assert_eq!(
        c.attr_or_default("base_val"),
        Some(AttrValue::Str("from_base_init".to_string()))
    );
    assert_eq!(
        c.attr_or_default("extra"),
        Some(AttrValue::Str("hi!".to_string()))
    );

    // 2b. An initializer may set private (`_x`) attributes (rules_cc's `_alwayslink_explicitly_set`
    // in `objc_library`), which user-supplied keyword arguments may not.
    let ws_priv = Ws::new(&[
        (
            "BUILD",
            "load('//third_party/bazel_rules/rules_cc:r.bzl', 'r')\nr(name = 'with', alwayslink = True)\nr(name = 'without')",
        ),
        ("third_party/bazel_rules/rules_cc/BUILD", ""),
        (
            "third_party/bazel_rules/rules_cc/r.bzl",
            r#"
def _init(**kwargs):
    if "alwayslink" in kwargs:
        kwargs["_alwayslink_explicitly_set"] = True
    return kwargs

r = rule(
    implementation = lambda ctx: [],
    attrs = {
        "alwayslink": attr.bool(default = False),
        "_alwayslink_explicitly_set": attr.bool(default = False),
    },
    initializer = _init,
)
"#,
        ),
    ]);
    let p_priv = ws_priv.load("");
    assert!(!p_priv.contains_errors, "{:?}", errors(&p_priv));
    assert_eq!(
        rule(&p_priv, "with").attr_or_default("_alwayslink_explicitly_set"),
        Some(AttrValue::Bool(true))
    );
    assert_eq!(
        rule(&p_priv, "without").attr_or_default("_alwayslink_explicitly_set"),
        Some(AttrValue::Bool(false))
    );

    // The `dynamic_deps_initializer` shape from rules_cc's cc_shared_library: `kwargs | {...}`
    // introducing a private label_list attribute (llvm-project's `cc_binary`).
    let ws_priv_dyn = Ws::new(&[
        (
            "BUILD",
            "load('//third_party/bazel_rules/rules_cc:r.bzl', 'r')\nfilegroup(name = 'd')\nr(name = 'b', deps = [':d'], dyn = [':d'])",
        ),
        ("third_party/bazel_rules/rules_cc/BUILD", ""),
        (
            "third_party/bazel_rules/rules_cc/r.bzl",
            r#"
def _init(**kwargs):
    if "dyn" in kwargs:
        return kwargs | {"_analyzed": kwargs.get("deps", [])}
    return kwargs

r = rule(
    implementation = lambda ctx: [],
    attrs = {
        "deps": attr.label_list(),
        "dyn": attr.label_list(),
        "_analyzed": attr.label_list(),
    },
    initializer = _init,
)
"#,
        ),
    ]);
    let p_priv_dyn = ws_priv_dyn.load("");
    assert!(!p_priv_dyn.contains_errors, "{:?}", errors(&p_priv_dyn));
    assert!(
        matches!(
            rule(&p_priv_dyn, "b").attr_or_default("_analyzed"),
            Some(AttrValue::LabelList(l)) if l.len() == 1 && l[0].name() == "d"
        ),
        "the initializer's private `_analyzed` list should hold `:d`"
    );

    // A caller-supplied private attribute stays rejected even when the initializer echoes it.
    let ws_priv_user = Ws::new(&[
        (
            "BUILD",
            "load('//third_party/bazel_rules/rules_cc:r.bzl', 'r')\nr(name = 'a', _alwayslink_explicitly_set = True)",
        ),
        ("third_party/bazel_rules/rules_cc/BUILD", ""),
        (
            "third_party/bazel_rules/rules_cc/r.bzl",
            r#"
def _init(**kwargs):
    return kwargs

r = rule(
    implementation = lambda ctx: [],
    attrs = {"_alwayslink_explicitly_set": attr.bool(default = False)},
    initializer = _init,
)
"#,
        ),
    ]);
    let p_priv_user = ws_priv_user.load("");
    assert!(
        errors(&p_priv_user)
            .join("\n")
            .contains("no such attribute '_alwayslink_explicitly_set' in 'r' rule"),
        "{:?}",
        errors(&p_priv_user)
    );

    // Outside the allowlist (`ALLOWLIST_RULE_EXTENSION_API_EXPERIMENTAL`), an initializer may
    // not set private attributes.
    let ws_priv_denied = Ws::new(&[
        (
            "BUILD",
            "load(':r.bzl', 'r')\nr(name = 'a', alwayslink = True)",
        ),
        (
            "r.bzl",
            r#"
def _init(**kwargs):
    kwargs["_alwayslink_explicitly_set"] = True
    return kwargs

r = rule(
    implementation = lambda ctx: [],
    attrs = {
        "alwayslink": attr.bool(default = False),
        "_alwayslink_explicitly_set": attr.bool(default = False),
    },
    initializer = _init,
)
"#,
        ),
    ]);
    let p_priv_denied = ws_priv_denied.load("");
    assert!(
        errors(&p_priv_denied)
            .join("\n")
            .contains("cannot use private API"),
        "{:?}",
        errors(&p_priv_denied)
    );

    // The allowlist applies to the rule that declared the initializer, not to the child.
    let base_bzl = r#"
def _init(**kwargs):
    kwargs["_p"] = True
    return kwargs

base = rule(
    implementation = lambda ctx: [],
    attrs = {"_p": attr.bool(default = False)},
    initializer = _init,
    extendable = True,
)
"#;
    let child_bzl = r#"
load("%BASE%", "base")
child = rule(implementation = lambda ctx: [], parent = base)
"#;
    // Allowlisted parent, non-allowlisted child: allowed.
    let ws_inh_ok = Ws::new(&[
        ("BUILD", "load(':child.bzl', 'child')\nchild(name = 'c')"),
        ("third_party/bazel_rules/rules_cc/BUILD", ""),
        ("third_party/bazel_rules/rules_cc/base.bzl", base_bzl),
        (
            "child.bzl",
            &child_bzl.replace("%BASE%", "//third_party/bazel_rules/rules_cc:base.bzl"),
        ),
    ]);
    let p_inh_ok = ws_inh_ok.load("");
    assert!(!p_inh_ok.contains_errors, "{:?}", errors(&p_inh_ok));
    // Non-allowlisted parent, allowlisted child: denied.
    let ws_inh_bad = Ws::new(&[
        (
            "BUILD",
            "load('//third_party/bazel_rules/rules_cc:child.bzl', 'child')\nchild(name = 'c')",
        ),
        ("base.bzl", base_bzl),
        ("third_party/bazel_rules/rules_cc/BUILD", ""),
        (
            "third_party/bazel_rules/rules_cc/child.bzl",
            &child_bzl.replace("%BASE%", "//:base.bzl"),
        ),
    ]);
    let p_inh_bad = ws_inh_bad.load("");
    assert!(
        errors(&p_inh_bad)
            .join("\n")
            .contains("cannot use private API"),
        "{:?}",
        errors(&p_inh_bad)
    );

    // 3. Synchronous symbolic macros, `finalizer = True`, `existing_rules()`, recursion,
    // `inherit_attrs`, and macro-scoped default visibility.
    let ws_fin = Ws::new(&[
        (
            "BUILD",
            r#"
package(default_visibility = ["//visibility:public"])
load(":m.bzl", "gen_m", "fin_m")
fin_m(name = "fin")
gen_m(name = "early")
SEEN_IN_BUILD = list(existing_rules().keys())
filegroup(name = "seen_" + "_".join(SEEN_IN_BUILD))
"#,
        ),
        (
            "m.bzl",
            r#"
def _gen(name, visibility, **kwargs):
    native.filegroup(name = name, **kwargs)

gen_m = macro(
    implementation = _gen,
    inherit_attrs = native.filegroup,
)

def _fin(name, visibility):
    keys = sorted(native.existing_rules().keys())
    native.filegroup(name = name + "_" + "_".join(keys))

fin_m = macro(
    implementation = _fin,
    finalizer = True,
)
"#,
        ),
    ]);
    let p_fin = ws_fin.load("");
    assert!(!p_fin.contains_errors, "{:?}", errors(&p_fin));
    // `gen_m` expanded synchronously, so `existing_rules()` in BUILD saw `early` before `fin_m` ran!
    assert!(p_fin.targets.contains_key("seen_early"));
    // `fin_m` ran after BUILD finished, so it saw both `early` and `seen_early`.
    assert!(p_fin.targets.contains_key("fin_early_seen_early"));
    // `early` inside `gen_m` omitted `visibility`, so it defaults to macro definition package, not public.
    assert_eq!(
        rule(&p_fin, "early").visibility,
        vec!["//:__pkg__".to_string()]
    );

    // Non-finalizer macro calling `existing_rules()` and recursive macro both fail cleanly.
    let ws_bad_macro = Ws::new(&[
        (
            "BUILD",
            "load(':m.bzl', 'bad_er', 'rec_m')\nbad_er(name = 'a')\nrec_m(name = 'b')",
        ),
        (
            "m.bzl",
            r#"
def _bad_er(name, visibility):
    native.existing_rules()

bad_er = macro(implementation = _bad_er)

def _rec(name, visibility):
    rec_m(name = name + "_sub")

rec_m = macro(implementation = _rec)
"#,
        ),
    ]);
    let p_bad_m = ws_bad_macro.load("");
    assert!(p_bad_m.contains_errors);
    let joined = errors(&p_bad_m).join("\n");
    assert!(joined.contains(
        "existing_rules() can only be used while evaluating a BUILD file or a rule finalizer"
    ));
    assert!(joined.contains("recursive call of"), "{joined}");

    // 4. `test_suite` implicit tests match `timeout` (`short` from `size = 'small'`) and `flaky`.
    let ws_suite = Ws::new(&[
        (
            "BUILD",
            r#"
load(":t.bzl", "my_test")
my_test(name = "fast_test", size = "small")
my_test(name = "slow_test", size = "large")
test_suite(name = "short_only", tags = ["short", "noflaky", ""])
"#,
        ),
        (
            "t.bzl",
            "my_test = rule(implementation = lambda ctx: [], test = True)",
        ),
    ]);
    let p_suite = ws_suite.load("");
    assert!(!p_suite.contains_errors, "{:?}", errors(&p_suite));
    assert!(rule(&p_suite, "short_only").testonly);
    assert_eq!(
        rule(&p_suite, "short_only")
            .extra
            .attr_values
            .get("$implicit_tests"),
        Some(&AttrValue::LabelList(vec![Label::parse_canonical(
            "//:fast_test"
        )
        .unwrap()]))
    );

    // 5. `PackageSpec` pins `//visibility` and `//conditions` to main repo even inside external repo,
    // and `package(default_package_metadata = [], default_applicable_licenses = [...])` is rejected.
    let ext_repo = zel_cmdline::RepositoryName::create("ext+").unwrap();
    let spec = crate::pkg_spec::PackageSpec::parse(
        &zel_cmdline::RepositoryMapping::always_fallback(),
        &ext_repo,
        "//visibility:__pkg__",
    )
    .unwrap();
    assert_eq!(
        spec,
        crate::pkg_spec::PackageSpec::Single(
            PackageIdentifier::create_in_main_repo("visibility").unwrap()
        )
    );
    let dup_meta = Ws::new(&[(
        "BUILD",
        "package(default_package_metadata = [], default_applicable_licenses = ['//:lic'])",
    )]);
    assert!(dup_meta.load("").contains_errors);
}

#[test]
fn symbolic_macro_private_underscore_attrs_keep_underscore_and_avoid_collision() {
    let ws = Ws::new(&[
        (
            "BUILD",
            r#"
load(":m.bzl", "priv_m")
priv_m(name = "inst", foo = "public_val")
"#,
        ),
        (
            "m.bzl",
            r#"
def _impl(name, visibility, foo, _foo, _unset_priv):
    if _unset_priv != None:
        fail("_unset_priv should be None")
    native.genrule(
        name = name,
        outs = [name + ".out"],
        cmd = foo + ":" + str(_foo),
        visibility = visibility,
    )

priv_m = macro(
    implementation = _impl,
    attrs = {
        "foo": attr.string(mandatory = True, configurable = False),
        "_foo": attr.label(default = Label("//:helper_tool"), configurable = False),
        "_unset_priv": attr.label(configurable = False),
    },
)
"#,
        ),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert_eq!(
        rule(&p, "inst").extra.attr_values.get("cmd"),
        Some(&AttrValue::Str("public_val:@@//:helper_tool".into()))
    );

    let ws_bad_caller = Ws::new(&[
        (
            "BUILD",
            "load(':m.bzl', 'priv_m')\npriv_m(name = 'inst', foo = 'x', _foo = '//:other')\n",
        ),
        (
            "m.bzl",
            "def _impl(name, visibility, foo, _foo):\n    pass\npriv_m = macro(implementation = _impl, attrs = {'foo': attr.string(configurable = False), '_foo': attr.label(default = Label('//:t'), configurable = False)})\n",
        ),
    ]);
    let p_bad = ws_bad_caller.load("");
    assert!(p_bad.contains_errors);
    assert!(
        errors(&p_bad)
            .join("\n")
            .contains("cannot set non-public attribute '_foo' in 'priv_m' macro"),
        "{:?}",
        errors(&p_bad)
    );
}

#[test]
fn ignored_below_directory_warns_and_invalid_bazelignore_errors() {
    let ws = Ws::new(&[
        ("BUILD", "filegroup(name = 'root_fg')"),
        ("ignored/BUILD", "filegroup(name = 'bad')"),
        (
            "sub/BUILD",
            "sh_test(name = 't', srcs = ['t.sh'])\nfilegroup(name = 'fg')",
        ),
        ("sub/t.sh", ""),
        (".bazelignore", "ignored\n"),
    ]);
    let r = resolver(&ws, "");

    // `//ignored/...` warns and returns zero targets without error.
    let o = r.resolve_patterns(&["//ignored/...".into()]);
    assert!(o.errors.is_empty(), "unexpected errors: {:?}", o.errors);
    assert!(o.targets.is_empty());
    assert!(
        o.events.iter().any(|e| e
            .message
            .contains("Pattern '//ignored/...' was filtered out by ignored directory 'ignored'")),
        "expected ignored warning, got {:?}",
        o.events
    );

    // Subtracting the entire tree (`//sub/... -//sub/...`) yields empty targets without error.
    let o = r.resolve_patterns(&["//sub/...".into(), "-//sub/...".into()]);
    assert!(o.errors.is_empty(), "unexpected errors: {:?}", o.errors);
    assert!(o.targets.is_empty());

    // `FilteringPolicy::FilterTests` records excluded targets in `filtered_targets`.
    let o = r.resolve_patterns_with_policy(
        &["//sub:all".into()],
        &crate::resolve::FilteringPolicy::FilterTests,
    );
    assert_eq!(o.targets.len(), 1);
    assert_eq!(o.targets[0].label().name(), "t");
    assert_eq!(o.filtered_targets.len(), 1);
    assert_eq!(o.filtered_targets[0].label().name(), "fg");

    // Invalid absolute path in `.bazelignore` fails lookup instead of silently dropping `.bazelignore`.
    let bad_ws = Ws::new(&[
        ("BUILD", "filegroup(name = 'x')"),
        (".bazelignore", "/abs/path\n"),
    ]);
    let err = bad_ws.try_load("").unwrap_err();
    assert!(
        err.message.contains("cannot be an absolute path"),
        "got: {}",
        err.message
    );
}

#[test]
fn bzl_load_visibility_enforced_across_build_bzl_and_repos() {
    use crate::lookup::SimpleRepoResolver;
    use zel_vfs::InMemoryFileSystem;

    let fs = Arc::new(InMemoryFileSystem::new(zel_vfs::DigestHashFunction::Sha256));
    let write = |p: &str, c: &str| {
        let pf = PathFragment::create(p);
        if let Some(par) = pf.parent_directory() {
            fs.create_directory_and_parents(&par).unwrap();
        }
        fs.write_file(&pf, c.as_bytes()).unwrap();
    };
    // Embedded `@bazel_tools` style modules: `visibility("//tools/...")` and `visibility("private")`.
    write("/bt/MODULE.bazel", "");
    write("/bt/tools/BUILD", "");
    write(
        "/bt/tools/build_defs.bzl",
        "visibility(\"//tools/...\")\nX = 1\n",
    );
    write(
        "/bt/tools/sub/BUILD",
        "load(\"//tools:build_defs.bzl\", \"X\")\nfilegroup(name = \"ok\")\n",
    );
    write(
        "/bt/other/BUILD",
        "load(\"//tools:build_defs.bzl\", \"X\")\nfilegroup(name = \"bad\")\n",
    );
    write(
        "/bt/tools/test/BUILD",
        "load(\":default_test_toolchain.bzl\", \"T\")\nfilegroup(name = \"same_pkg\")\n",
    );
    write(
        "/bt/tools/test/default_test_toolchain.bzl",
        "visibility(\"private\")\nT = 2\n",
    );
    write(
        "/bt/tools/jdk/BUILD",
        "load(\"//tools/test:default_test_toolchain.bzl\", \"T\")\n",
    );

    // Main repo attempting to load `@bazel_tools//tools:build_defs.bzl`, plus local `.bzl` chains.
    write(
        "/ws/ext_bad/BUILD",
        "load(\"@bazel_tools//tools:build_defs.bzl\", \"X\")\n",
    );
    write("/ws/priv/BUILD", "");
    write("/ws/priv/secret.bzl", "visibility([])\nS = 1\n");
    write(
        "/ws/priv/call_in_fn.bzl",
        "def bad():\n    visibility(\"public\")\n",
    );
    write(
        "/ws/priv/dup.bzl",
        "visibility(\"private\")\nvisibility(\"public\")\n",
    );
    write("/ws/priv/neg.bzl", "visibility([\"-//foo\"])\n");
    write(
        "/ws/priv/top_fn.bzl",
        "def f():\n    visibility(\"private\")\nf()\n",
    );
    write("/ws/caller/BUILD", "load(\"//priv:secret.bzl\", \"S\")\n");
    write("/ws/caller2/BUILD", "load(\":mid.bzl\", \"M\")\n");
    write(
        "/ws/caller2/mid.bzl",
        "load(\"//priv:secret.bzl\", \"S\")\nM = S\n",
    );
    write(
        "/ws/caller3/BUILD",
        "load(\"//priv:call_in_fn.bzl\", \"bad\")\nbad()\n",
    );
    write("/ws/caller_dup/BUILD", "load(\"//priv:dup.bzl\", \"x\")\n");
    write("/ws/caller_neg/BUILD", "load(\"//priv:neg.bzl\", \"x\")\n");
    write(
        "/ws/caller_top_fn/BUILD",
        "load(\"//priv:top_fn.bzl\", \"f\")\n",
    );

    let mut res = SimpleRepoResolver::new(PathFragment::create("/ws"));
    res.external
        .insert("bazel_tools".into(), PathFragment::create("/bt"));
    res.apparent.insert(
        "bazel_tools".into(),
        zel_cmdline::RepositoryName::create_unvalidated("bazel_tools"),
    );
    let res = Arc::new(res);
    let loader = PackageLoader::new(LoaderConfig::new(
        Arc::clone(&fs) as Arc<dyn zel_vfs::FileSystem>,
        Arc::clone(&res) as Arc<dyn crate::lookup::RepoResolver>,
    ));

    let pkg_id = |repo: &str, pkg: &str| {
        PackageIdentifier::create(
            zel_cmdline::RepositoryName::create_unvalidated(repo),
            PathFragment::create(pkg),
        )
        .unwrap()
    };

    // Allowed: subpackage under `//tools/...` in `@bazel_tools` and same-package `private` load.
    assert!(loader
        .load_package(&pkg_id("bazel_tools", "tools/sub"))
        .is_ok());
    assert!(loader
        .load_package(&pkg_id("bazel_tools", "tools/test"))
        .is_ok());

    // Rejected: sibling package in `@bazel_tools`, main-repo package loading `@bazel_tools//tools:build_defs.bzl`,
    // and another `@bazel_tools` package loading `visibility("private")`.
    let e_other = loader
        .load_package(&pkg_id("bazel_tools", "other"))
        .unwrap_err();
    assert!(
        e_other
            .message
            .contains("contains .bzl load visibility violations"),
        "{}",
        e_other.message
    );
    assert!(
        e_other.events.iter().any(|ev| ev
            .message
            .contains("is not visible for loading from package @@bazel_tools//other")),
        "{:?}",
        e_other.events
    );

    let e_ext = loader.load_package(&pkg_id("", "ext_bad")).unwrap_err();
    assert!(e_ext
        .message
        .contains("file //ext_bad:BUILD contains .bzl load visibility violations"));

    let e_jdk = loader
        .load_package(&pkg_id("bazel_tools", "tools/jdk"))
        .unwrap_err();
    assert!(e_jdk
        .message
        .contains("contains .bzl load visibility violations"));

    // Transitive `.bzl` -> `.bzl` violation reports `module //caller2:mid.bzl contains .bzl load visibility violations`.
    let e_mid = loader.load_package(&pkg_id("", "caller2")).unwrap_err();
    assert!(
        e_mid
            .message
            .contains("module //caller2:mid.bzl contains .bzl load visibility violations"),
        "{}",
        e_mid.message
    );

    // Calling `visibility()` from a macro invoked by BUILD, inside a function, twice, or with negative pattern fails.
    let p_fn = loader.load_package(&pkg_id("", "caller3")).unwrap();
    assert!(p_fn.contains_errors);
    assert!(p_fn.events.iter().any(|e| e
        .message
        .contains("visibility() can only be used during .bzl initialization")));
    assert!(loader
        .load_package(&pkg_id("", "caller_dup"))
        .unwrap_err()
        .events
        .iter()
        .any(|e| e
            .message
            .contains("load visibility may not be set more than once")));
    assert!(loader
        .load_package(&pkg_id("", "caller_neg"))
        .unwrap_err()
        .events
        .iter()
        .any(|e| e
            .message
            .contains("Cannot use negative package patterns here")));
    assert!(loader
        .load_package(&pkg_id("", "caller_top_fn"))
        .unwrap_err()
        .events
        .iter()
        .any(|e| e
            .message
            .contains("load visibility may only be set at the top level")));

    // `--nocheck_bzl_visibility` demotes violations to warnings and allows loading.
    let mut warn_cfg = LoaderConfig::new(
        Arc::clone(&fs) as Arc<dyn zel_vfs::FileSystem>,
        Arc::clone(&res) as Arc<dyn crate::lookup::RepoResolver>,
    );
    warn_cfg.check_bzl_visibility = false;
    let warn_loader = PackageLoader::new(warn_cfg);
    let p_warn = warn_loader.load_package(&pkg_id("", "caller")).unwrap();
    assert!(!p_warn.contains_errors);
    assert!(p_warn.events.iter().any(|e| e
        .message
        .contains("Continuing because --nocheck_bzl_visibility is active")));

    // `--noexperimental_bzl_visibility` rejects `visibility(...)` calls outright.
    let mut dis_cfg = LoaderConfig::new(fs, res);
    dis_cfg.experimental_bzl_visibility = false;
    let dis_loader = PackageLoader::new(dis_cfg);
    assert!(dis_loader
        .load_package(&pkg_id("", "caller"))
        .unwrap_err()
        .events
        .iter()
        .any(|e| e
            .message
            .contains("requires `--experimental_bzl_visibility`")));
}

#[test]
fn native_bazel_version_in_bzl_files() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
TOP_LEVEL_VERSION = native.bazel_version
HAS_ATTR = hasattr(native, "bazel_version")
GET_ATTR = getattr(native, "bazel_version")
GET_ATTR_DEFAULT = getattr(native, "bazel_version", "fallback")
IN_DIR = "bazel_version" in dir(native)

def _bazel_version():
    return native.bazel_version

def emit_version(name):
    if not HAS_ATTR or not IN_DIR:
        fail("expected bazel_version on native")
    if GET_ATTR != TOP_LEVEL_VERSION or GET_ATTR_DEFAULT != TOP_LEVEL_VERSION:
        fail("getattr mismatch")
    native.genrule(
        name = name,
        outs = [name + ".txt"],
        cmd = "echo " + TOP_LEVEL_VERSION + "|" + _bazel_version() + "|" + str(HAS_ATTR) + "|" + str(IN_DIR),
    )
"#,
        ),
        (
            "BUILD",
            r#"
load(":defs.bzl", "emit_version")
emit_version(name = "check")
"#,
        ),
    ]);

    let default_ver = zel_util::default_bazel_version();
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));
    assert_eq!(
        rule(&p, "check").cmd.as_deref(),
        Some(format!("echo {default_ver}|{default_ver}|True|True").as_str())
    );

    // LoaderConfig::bazel_version overrides native.bazel_version.
    let custom_loader = ws.loader_with(|cfg| {
        cfg.bazel_version = "8.2.1".to_string();
    });
    let p_custom = custom_loader
        .load_package(&PackageIdentifier::create_in_main_repo("").unwrap())
        .unwrap();
    assert!(!p_custom.contains_errors, "{:?}", errors(&p_custom));
    assert_eq!(
        rule(&p_custom, "check").cmd.as_deref(),
        Some("echo 8.2.1|8.2.1|True|True")
    );

    // BUILD files still do not expose `native`.
    let ws_bad = Ws::new(&[("BUILD", "x = native.bazel_version\n")]);
    assert!(ws_bad.load("").contains_errors);
}

#[test]
fn nested_bzl_load_chain_preserves_missing_file_eval_and_compile_errors() {
    use crate::lookup::SimpleRepoResolver;
    use zel_vfs::InMemoryFileSystem;

    // 1. Nested missing `.bzl` preserves full `at <file>:<line>:<col>: ...` chain and leaf error.
    let ws = Ws::new(&[
        (
            "BUILD",
            "load(\":defs.bzl\", \"X\")\nfilegroup(name = \"t\")\n",
        ),
        ("defs.bzl", "load(\":multirun.bzl\", \"Y\")\nX = Y\n"),
        (
            "multirun.bzl",
            "load(\"//internal:runfiles_enabled.bzl\", \"Z\")\nY = Z\n",
        ),
        ("internal/BUILD", ""),
    ]);
    let e = ws.try_load("").unwrap_err();
    assert_eq!(
        e.message,
        "error loading package '': at /ws/defs.bzl:1:6: at /ws/multirun.bzl:1:6: cannot load '//internal:runfiles_enabled.bzl': no such file"
    );
    assert!(e.events.is_empty(), "unexpected events: {:?}", e.events);

    // 2. Nested `.bzl` evaluation error (`rule()` unexpected kwarg) preserves traceback event
    //    and `at <caller>: initialization of module '<leaf>' failed`.
    let ws_eval = Ws::new(&[
        (
            "load_eval/BUILD",
            "load(\":a.bzl\", \"my_rule\")\nmy_rule(name = \"t\")\n",
        ),
        (
            "load_eval/a.bzl",
            "load(\":b.bzl\", _r = \"my_rule\")\nmy_rule = _r\n",
        ),
        (
            "load_eval/b.bzl",
            "def _impl(ctx):\n    pass\n\nmy_rule = rule(\n    implementation = _impl,\n    incompatible_use_toolchain_transition = True,\n)\n",
        ),
    ]);
    let e_eval = ws_eval.try_load("load_eval").unwrap_err();
    assert_eq!(
        e_eval.message,
        "error loading package 'load_eval': at /ws/load_eval/a.bzl:1:6: initialization of module 'load_eval/b.bzl' failed"
    );
    let rendered = e_eval
        .events
        .iter()
        .map(super::lookup::PackageEvent::render)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains("ERROR: Traceback (most recent call last):"),
        "{rendered}"
    );
    assert!(
        rendered.contains("File \"/ws/load_eval/b.bzl\", line 4"),
        "{rendered}"
    );
    assert!(
        rendered.contains(
            "Error in rule: rule() got unexpected keyword argument 'incompatible_use_toolchain_transition'"
        ),
        "{rendered}"
    );

    // 3. Nested `.bzl` compile error preserves event and `at <caller>: compilation of module '<leaf>' failed`.
    let ws_syntax = Ws::new(&[
        (
            "load_syntax/BUILD",
            "load(\":a.bzl\", \"X\")\nfilegroup(name = \"t\")\n",
        ),
        ("load_syntax/a.bzl", "load(\":b.bzl\", \"Y\")\nX = Y\n"),
        ("load_syntax/b.bzl", "Y = undefined_symbol_here\n"),
    ]);
    let e_syn = ws_syntax.try_load("load_syntax").unwrap_err();
    assert_eq!(
        e_syn.message,
        "error loading package 'load_syntax': at /ws/load_syntax/a.bzl:1:6: compilation of module 'load_syntax/b.bzl' failed"
    );
    assert!(
        e_syn.events.iter().any(|ev| ev.render()
            == "ERROR: /ws/load_syntax/b.bzl:1:5: name 'undefined_symbol_here' is not defined"),
        "{:?}",
        e_syn.events
    );

    // 4. External repo root package error includes canonical repo name in `error loading package`.
    let fs = Arc::new(InMemoryFileSystem::new(zel_vfs::DigestHashFunction::Sha256));
    let write = |p: &str, c: &str| {
        let pf = PathFragment::create(p);
        if let Some(par) = pf.parent_directory() {
            fs.create_directory_and_parents(&par).unwrap();
        }
        fs.write_file(&pf, c.as_bytes()).unwrap();
    };
    write("/ws/BUILD", "");
    write(
        "/ext/BUILD",
        "load(\":defs.bzl\", \"resolved_toolchain\")\nresolved_toolchain(name = \"r\")\n",
    );
    write(
        "/ext/defs.bzl",
        "def _impl(ctx):\n    pass\nresolved_toolchain = rule(\n    implementation = _impl,\n    incompatible_use_toolchain_transition = True,\n)\n",
    );
    let mut res = SimpleRepoResolver::new(PathFragment::create("/ws"));
    res.external
        .insert("ext_tc".into(), PathFragment::create("/ext"));
    res.apparent.insert(
        "ext_tc".into(),
        zel_cmdline::RepositoryName::create_unvalidated("ext_tc"),
    );
    let loader = PackageLoader::new(LoaderConfig::new(
        fs as Arc<dyn zel_vfs::FileSystem>,
        Arc::new(res) as Arc<dyn crate::lookup::RepoResolver>,
    ));
    let ext_pkg = PackageIdentifier::create(
        zel_cmdline::RepositoryName::create_unvalidated("ext_tc"),
        PathFragment::empty(),
    )
    .unwrap();
    let e_ext = loader.load_package(&ext_pkg).unwrap_err();
    assert_eq!(
        e_ext.message,
        "error loading package '@@ext_tc//': initialization of module 'defs.bzl' failed"
    );
    assert!(
        e_ext.events.iter().any(|ev| ev.render().contains(
            "Error in rule: rule() got unexpected keyword argument 'incompatible_use_toolchain_transition'"
        )),
        "{:?}",
        e_ext.events
    );
}

#[test]
fn duplicate_canonical_labels_allowed_in_visibility_rejected_elsewhere() {
    use crate::lookup::SimpleRepoResolver;
    use zel_vfs::InMemoryFileSystem;

    let fs = Arc::new(InMemoryFileSystem::new(zel_vfs::DigestHashFunction::Sha256));
    let write = |p: &str, c: &str| {
        let pf = PathFragment::create(p);
        if let Some(par) = pf.parent_directory() {
            fs.create_directory_and_parents(&par).unwrap();
        }
        fs.write_file(&pf, c.as_bytes()).unwrap();
    };
    write(
        "/ws/dup_vis/BUILD",
        r#"
filegroup(
    name = "fg_canon_dup",
    srcs = [],
    visibility = ["//:__subpackages__", "@myrepo//:__subpackages__"],
)
filegroup(
    name = "fg_exact_dup",
    srcs = [],
    visibility = ["//:__subpackages__", "//:__subpackages__"],
)
"#,
    );
    write(
        "/ws/dup_default_vis/BUILD",
        r#"
package(default_visibility = ["//:__subpackages__", "@myrepo//:__subpackages__"])
filegroup(name = "fg", srcs = [])
"#,
    );
    write(
        "/ws/dup_exports/BUILD",
        r#"
exports_files(["a.txt"], visibility = ["//:__subpackages__", "@myrepo//:__subpackages__"])
"#,
    );
    write(
        "/ws/dup_pg/BUILD",
        r#"
package_group(name = "base", packages = ["//..."])
package_group(name = "pg", includes = [":base", "@myrepo//dup_pg:base"])
"#,
    );
    write(
        "/ws/dup_srcs/BUILD",
        r#"
filegroup(name = "fg", srcs = ["a.txt", "@myrepo//dup_srcs:a.txt"])
"#,
    );
    write(
        "/ws/dup_deps/defs.bzl",
        r#"
my_rule = rule(
    implementation = lambda ctx: [],
    attrs = {"deps": attr.label_list()},
)
"#,
    );
    write(
        "/ws/dup_deps/BUILD",
        r#"
load(":defs.bzl", "my_rule")
filegroup(name = "dep", srcs = [])
my_rule(name = "r", deps = [":dep", "@myrepo//dup_deps:dep"])
"#,
    );
    write(
        "/ws/dup_select/BUILD",
        r#"
filegroup(
    name = "fg",
    srcs = select({"//conditions:default": ["a.txt", "@myrepo//dup_select:a.txt"]}),
)
"#,
    );
    write(
        "/ws/dup_compat/BUILD",
        r#"
constraint_setting(name = "cs")
constraint_value(name = "cv", constraint_setting = ":cs")
filegroup(name = "fg", srcs = [], target_compatible_with = [":cv", "@myrepo//dup_compat:cv"])
"#,
    );

    let mut res = SimpleRepoResolver::new(PathFragment::create("/ws"));
    res.apparent
        .insert("myrepo".into(), zel_cmdline::RepositoryName::main());
    let loader = PackageLoader::new(LoaderConfig::new(
        fs as Arc<dyn zel_vfs::FileSystem>,
        Arc::new(res) as Arc<dyn crate::lookup::RepoResolver>,
    ));

    // Visibility attributes accept duplicate canonical and syntactic labels cleanly.
    for ok_pkg in ["dup_vis", "dup_default_vis", "dup_exports", "dup_pg"] {
        let p = loader.load_package(&pid(ok_pkg)).unwrap();
        assert!(
            !p.contains_errors,
            "package '{ok_pkg}' unexpectedly had errors: {:?}",
            errors(&p)
        );
    }
    let vis_pkg = loader.load_package(&pid("dup_vis")).unwrap();
    assert_eq!(
        rule(&vis_pkg, "fg_canon_dup").visibility,
        vec!["//:__subpackages__", "//:__subpackages__"]
    );

    // Non-visibility label_list attributes still reject duplicate canonical labels.
    for (bad_pkg, expected) in [
        (
            "dup_srcs",
            "Label '//dup_srcs:a.txt' is duplicated in the 'srcs' attribute of rule 'fg'",
        ),
        (
            "dup_deps",
            "Label '//dup_deps:dep' is duplicated in the 'deps' attribute of rule 'r'",
        ),
        (
            "dup_select",
            "Label '//dup_select:a.txt' is duplicated in the 'srcs' attribute of rule 'fg'",
        ),
        (
            "dup_compat",
            "Label '//dup_compat:cv' is duplicated in the 'target_compatible_with' attribute of rule 'fg'",
        ),
    ] {
        let p = loader.load_package(&pid(bad_pkg)).unwrap();
        assert!(
            p.contains_errors,
            "expected duplicate label error in '{bad_pkg}'"
        );
        let errs = errors(&p).join("\n");
        assert!(
            errs.contains(expected),
            "in '{bad_pkg}', expected '{expected}', got: {errs}"
        );
    }
}

#[test]
fn attr_mandatory_with_empty_default_allowed_and_stays_mandatory() {
    let defs = r#"
def _impl(ctx):
    pass

r = rule(
    implementation = _impl,
    attrs = {
        "sl": attr.string_list(default = [], mandatory = True),
        "il": attr.int_list(default = [], mandatory = True),
        "ll": attr.label_list(default = [], mandatory = True),
        "s": attr.string(default = "", mandatory = True),
        "i": attr.int(default = 0, mandatory = True),
        "b": attr.bool(default = False, mandatory = True),
        "sd": attr.string_dict(default = {}, mandatory = True),
        "sld": attr.string_list_dict(default = {}, mandatory = True),
        "lksd": attr.label_keyed_string_dict(default = {}, mandatory = True),
        "skld": attr.string_keyed_label_dict(default = {}, mandatory = True),
        "lld": attr.label_list_dict(default = {}, mandatory = True),
        "l": attr.label(default = None, mandatory = True),
    },
)
"#;

    // Providing all mandatory attributes succeeds.
    let ok_ws = Ws::new(&[
        ("defs.bzl", defs),
        (
            "BUILD",
            r#"
load("//:defs.bzl", "r")
filegroup(name = "dep")
r(
    name = "ok",
    sl = ["-O2"],
    il = [1],
    ll = [":dep"],
    s = "hi",
    i = 42,
    b = True,
    sd = {"k": "v"},
    sld = {"k": ["v"]},
    lksd = {":dep": "v"},
    skld = {"k": ":dep"},
    lld = {"k": [":dep"]},
    l = ":dep",
)
"#,
        ),
    ]);
    let ok_pkg = ok_ws.load("");
    assert!(
        !ok_pkg.contains_errors,
        "expected no errors when mandatory attrs with empty defaults are supplied, got: {:?}",
        errors(&ok_pkg)
    );

    // Omitting a mandatory attribute whose declaration specified an empty default must still fail.
    let missing_ws = Ws::new(&[
        ("defs.bzl", defs),
        (
            "BUILD",
            r#"
load("//:defs.bzl", "r")
filegroup(name = "dep")
r(
    name = "missing_sl",
    il = [],
    ll = [],
    s = "",
    i = 0,
    b = False,
    sd = {},
    sld = {},
    lksd = {},
    skld = {},
    lld = {},
    l = ":dep",
)
"#,
        ),
    ]);
    let missing_pkg = missing_ws.load("");
    assert!(
        missing_pkg.contains_errors,
        "expected missing mandatory attribute error for 'sl'"
    );
    let errs = errors(&missing_pkg).join("\n");
    assert!(
        errs.contains("missing value for mandatory attribute 'sl' in 'r' rule"),
        "unexpected error: {errs}"
    );
}

/// `Attribute.Builder` accepts `mandatory = True` together with a `default` (rules_ml_toolchain's
/// pywrap rule declares `attr.int(mandatory = True, default = 1)`): the definition loads, and
/// every rule instance must still set the attribute explicitly.
#[test]
fn attr_mandatory_with_non_empty_default_is_accepted_but_still_mandatory() {
    let cases = [
        (
            "sl",
            r#"attr.string_list(default = ["a"], mandatory = True)"#,
        ),
        ("il", r#"attr.int_list(default = [1], mandatory = True)"#),
        (
            "ll",
            r#"attr.label_list(default = ["//a:b"], mandatory = True)"#,
        ),
        ("s", r#"attr.string(default = "x", mandatory = True)"#),
        ("i", r#"attr.int(default = 1, mandatory = True)"#),
        ("b", r#"attr.bool(default = True, mandatory = True)"#),
        (
            "sd",
            r#"attr.string_dict(default = {"k": "v"}, mandatory = True)"#,
        ),
        (
            "sld",
            r#"attr.string_list_dict(default = {"k": ["v"]}, mandatory = True)"#,
        ),
        (
            "lksd",
            r#"attr.label_keyed_string_dict(default = {"//a:b": "v"}, mandatory = True)"#,
        ),
        (
            "skld",
            r#"attr.string_keyed_label_dict(default = {"k": "//a:b"}, mandatory = True)"#,
        ),
        (
            "lld",
            r#"attr.label_list_dict(default = {"k": ["//a:b"]}, mandatory = True)"#,
        ),
        ("l", r#"attr.label(default = "//a:b", mandatory = True)"#),
    ];

    for (attr_name, attr_expr) in cases {
        let bzl = format!(
            "def _impl(ctx): pass\nr = rule(implementation = _impl, attrs = {{'{attr_name}': {attr_expr}}})\n"
        );
        let ws = Ws::new(&[
            ("defs.bzl", &bzl),
            ("BUILD", "load('//:defs.bzl', 'r')\nr(name = 't')\n"),
        ]);
        let pkg = ws.load("");
        let errs = errors(&pkg).join("\n");
        assert!(
            errs.contains(&format!(
                "missing value for mandatory attribute '{attr_name}' in 'r' rule"
            )),
            "for '{attr_name}' ({attr_expr}), expected the attribute to stay mandatory, got: {errs}"
        );
        assert!(
            !errs.contains("a default value"),
            "for '{attr_name}' ({attr_expr}): {errs}"
        );
    }
}

#[test]
fn recursive_pattern_emits_leaf_bzl_compile_error_events_once_and_drains_failed_loads() {
    let ws = Ws::new(&[
        ("BUILD", ""),
        ("broken.bzl", "X = undefined_bzl_symbol\n"),
        (
            "bad1/BUILD",
            "load(\"//:broken.bzl\", \"X\")\nfilegroup(name = \"b1\")\n",
        ),
        (
            "bad2/BUILD",
            "load(\"//:broken.bzl\", \"X\")\nfilegroup(name = \"b2\")\n",
        ),
        ("good/BUILD", "filegroup(name = \"g1\")\n"),
    ]);

    let expected_leaf = "ERROR: /ws/broken.bzl:1:5: name 'undefined_bzl_symbol' is not defined";

    let make_resolver = || PatternResolver::new(ws.loader(), PathFragment::create(""));

    // Single-package wildcard emits the leaf `.bzl` diagnostic and marks the package reported so
    // `drain_new_events()` does not duplicate it.
    let r_single = make_resolver();
    let single = r_single.resolve_patterns(&["//bad1:all".to_string()]);
    let single_rendered: Vec<String> = single
        .events
        .iter()
        .map(super::lookup::PackageEvent::render)
        .collect();
    assert_eq!(
        single_rendered
            .iter()
            .filter(|l| l.as_str() == expected_leaf)
            .count(),
        1,
        "single-package wildcard must emit leaf error once: {single_rendered:?}"
    );
    assert!(
        r_single.drain_new_events().is_empty(),
        "drain_new_events must not re-emit already reported failed package events"
    );

    // Recursive `//...` without keep_going emits the leaf `.bzl` diagnostic once even when two
    // failing packages load the same broken `.bzl`.
    let r_rec = make_resolver();
    let rec = r_rec.resolve_patterns_with_options(&["//...".to_string()], false, false);
    assert!(!rec.errors.is_empty());
    let rec_rendered: Vec<String> = rec
        .events
        .iter()
        .map(super::lookup::PackageEvent::render)
        .collect();
    assert_eq!(
        rec_rendered
            .iter()
            .filter(|l| l.as_str() == expected_leaf)
            .count(),
        1,
        "recursive //... must emit leaf error once: {rec_rendered:?}"
    );
    assert!(r_rec.drain_new_events().is_empty());

    // Recursive `//...` with keep_going emits the leaf diagnostic once AND retains healthy targets.
    let r_kg = make_resolver();
    let kg = r_kg.resolve_patterns_with_options(&["//...".to_string()], false, true);
    assert_eq!(kg.errors.len(), 2, "{:?}", kg.errors);
    let kg_targets: Vec<String> = kg
        .targets
        .iter()
        .map(|t| t.label().canonical_form())
        .collect();
    assert_eq!(kg_targets, vec!["//good:g1"]);
    let kg_rendered: Vec<String> = kg
        .events
        .iter()
        .map(super::lookup::PackageEvent::render)
        .collect();
    assert_eq!(
        kg_rendered
            .iter()
            .filter(|l| l.as_str() == expected_leaf)
            .count(),
        1,
        "recursive //... --keep_going must emit leaf error once: {kg_rendered:?}"
    );
    assert!(r_kg.drain_new_events().is_empty());

    // Direct `package()` followed by `drain_new_events()` also drains failed package events once.
    let r_direct = make_resolver();
    assert!(r_direct.package(&pid("bad1")).is_err());
    assert!(r_direct.package(&pid("bad2")).is_err());
    let drained: Vec<String> = r_direct
        .drain_new_events()
        .iter()
        .map(super::lookup::PackageEvent::render)
        .collect();
    assert_eq!(
        drained
            .iter()
            .filter(|l| l.as_str() == expected_leaf)
            .count(),
        1,
        "drain_new_events must include failed load leaf events once: {drained:?}"
    );
    assert!(r_direct.drain_new_events().is_empty());
}

#[test]
fn bazelignore_parsing_matches_bazel() {
    use crate::lookup::parse_bazelignore;
    // Lines are not trimmed: an indented `#` is a path, whitespace-only lines are entries.
    let v = parse_bazelignore("# c\n  # not a comment\n\nfoo/..\n.\nbar/\n").unwrap();
    let s: Vec<_> = v.iter().map(|p| p.path_string().to_string()).collect();
    assert_eq!(s, ["  # not a comment", "", "", "bar"]);
    assert!(parse_bazelignore("/abs\n").is_err());
    assert!(parse_bazelignore("../up\n").is_err());
    assert!(crate::lookup::parse_bazelignore_bytes(&[0xff, 0xfe]).is_err());
}

mod utf8_enforcement {
    use super::*;
    use zel_starlark::Utf8EnforcementMode as Mode;

    const INVALID: &[u8] = b"# caf\xe9\nfilegroup(name = 'a')\n";

    fn ws_with(build: &[u8]) -> Ws {
        let ws = Ws::new(&[]);
        ws.fs
            .write_file(&ws.root.get_relative_str("BUILD"), build)
            .unwrap();
        ws
    }

    fn load(ws: &Ws, mode: Mode) -> Result<Package, PackageLoadError> {
        ws.loader_with(|c| c.semantics.incompatible_enforce_starlark_utf8 = mode)
            .load_package(&pid(""))
    }

    fn warnings(p: &Package) -> Vec<String> {
        p.events
            .iter()
            .filter(|e| e.kind == EventKind::Warning)
            .map(super::super::lookup::PackageEvent::render)
            .collect()
    }

    #[test]
    fn build_file_warning_mode_warns_and_loads() {
        let p = load(&ws_with(INVALID), Mode::Warning).unwrap();
        assert!(p.targets.contains_key("a"));
        let w = warnings(&p);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("not a valid UTF-8 encoded file"), "{w:?}");
    }

    #[test]
    fn build_file_off_mode_is_silent() {
        let p = load(&ws_with(INVALID), Mode::Off).unwrap();
        assert!(p.targets.contains_key("a"));
        assert!(warnings(&p).is_empty());
    }

    #[test]
    fn build_file_error_mode_fails_to_load() {
        let e = load(&ws_with(INVALID), Mode::Error).unwrap_err();
        assert!(
            e.message.contains("not a valid UTF-8 encoded file"),
            "{}",
            e.message
        );
        assert!(e.events[0]
            .message
            .contains("--incompatible_enforce_starlark_utf8"));
    }

    #[test]
    fn valid_utf8_is_never_reported() {
        let ws = ws_with("# café\nfilegroup(name = 'a')\n".as_bytes());
        for mode in [Mode::Off, Mode::Warning, Mode::Error] {
            let p = load(&ws, mode).unwrap();
            assert!(warnings(&p).is_empty());
        }
    }

    #[test]
    fn bzl_file_follows_the_mode() {
        let ws = ws_with(b"load(':x.bzl', 'v')\nfilegroup(name = 'a')\n");
        ws.fs
            .write_file(&ws.root.get_relative_str("x.bzl"), b"# caf\xe9\nv = 1\n")
            .unwrap();
        let p = load(&ws, Mode::Warning).unwrap();
        assert_eq!(warnings(&p).len(), 1, "{:?}", p.events);
        assert!(load(&ws, Mode::Off)
            .map(|p| warnings(&p).is_empty())
            .unwrap());
        let err = load(&ws, Mode::Error);
        let msg = match err {
            Ok(p) => errors(&p).join("\n"),
            Err(e) => e.message,
        };
        assert!(msg.contains("not a valid UTF-8 encoded file"), "{msg}");
    }

    #[test]
    fn repo_file_follows_the_mode() {
        let ws = ws_with(b"filegroup(name = 'a')\n");
        ws.fs
            .write_file(&ws.root.get_relative_str("REPO.bazel"), b"# caf\xe9\n")
            .unwrap();
        let p = load(&ws, Mode::Warning).unwrap();
        assert_eq!(warnings(&p).len(), 1, "{:?}", p.events);
        assert!(load(&ws, Mode::Error).is_err());
    }

    #[test]
    fn mode_parsing() {
        assert_eq!(Mode::parse("OFF"), Some(Mode::Off));
        assert_eq!(Mode::parse("warning"), Some(Mode::Warning));
        assert_eq!(Mode::parse("Error"), Some(Mode::Error));
        assert_eq!(Mode::parse("true"), Some(Mode::Error));
        assert_eq!(Mode::parse("0"), Some(Mode::Off));
        assert_eq!(Mode::parse("bogus"), None);
    }
}

/// The package load listener is process-wide: tests that install one run one at a time.
static METRICS_LISTENER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn package_load_metrics_report_targets_steps_and_transitive_loads() {
    let _guard = METRICS_LISTENER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ws = Ws::new(&[
        ("BUILD", ""),
        ("c.bzl", "C = 1\n"),
        ("b.bzl", "load(\"//:c.bzl\", \"C\")\nB = C\n"),
        ("a.bzl", "load(\"//:b.bzl\", \"B\")\nA = B\n"),
        (
            "metrics_pkg/BUILD",
            "load(\"//:a.bzl\", \"A\")\nfilegroup(name = \"one\")\nfilegroup(name = \"two\")\n",
        ),
    ]);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    crate::metrics::set_listener(Some(Arc::new(move |m| {
        if m.name == "//metrics_pkg" {
            sink.lock().unwrap().push(m.clone());
        }
    })));
    let pkg = ws.load("metrics_pkg");
    crate::metrics::set_listener(None);
    assert!(!pkg.contains_errors, "{:?}", errors(&pkg));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let m = &seen[0];
    // Three bzl files are loaded transitively (a -> b -> c).
    assert_eq!(m.num_transitive_loads, 3);
    assert!(m.num_targets >= 2, "{m:?}");
    assert!(m.computation_steps > 0, "{m:?}");
}

#[test]
fn package_load_metrics_report_unique_glob_filesystem_operation_cost() {
    let _guard = METRICS_LISTENER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ws = Ws::new(&[
        ("BUILD", ""),
        (
            "glob_cost_pkg/BUILD",
            "filegroup(name = \"a\", srcs = glob([\"*.txt\"]))\n\
             filegroup(name = \"b\", srcs = glob([\"*.txt\"]))\n\
             filegroup(name = \"c\", srcs = glob([\"x.txt\"]))\n",
        ),
        ("glob_cost_pkg/x.txt", ""),
        ("glob_cost_pkg/y.txt", ""),
    ]);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    crate::metrics::set_listener(Some(Arc::new(move |m| {
        if m.name == "//glob_cost_pkg" {
            sink.lock().unwrap().push(m.clone());
        }
    })));
    let pkg = ws.load("glob_cost_pkg");
    crate::metrics::set_listener(None);
    assert!(!pkg.contains_errors, "{:?}", errors(&pkg));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    // The `stat` of the package directory costs 1; one `readdir` of the 3 entries (BUILD, x.txt,
    // y.txt) costs 1 + 3; repeating either is free; the `stat` of `x.txt` costs 1.
    assert_eq!(seen[0].glob_filesystem_operation_cost, 6, "{:?}", seen[0]);
    assert_eq!(seen[0].package_overhead, None);
}

#[test]
fn package_load_metrics_skip_partial_lazy_pieces_but_report_full_loads() {
    let _guard = METRICS_LISTENER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ws = Ws::new(&[
        (
            "lazy_metrics_pkg/BUILD",
            r#"
load(":m.bzl", "make")
make(name = "wanted")
make(name = "unused")
filegroup(name = "root", srcs = [":wanted_child"])
"#,
        ),
        (
            "lazy_metrics_pkg/m.bzl",
            "def _impl(name, visibility):\n    native.filegroup(name = name + \"_child\", visibility = visibility)\n\nmake = macro(implementation = _impl)\n",
        ),
        ("BUILD", ""),
    ]);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    crate::metrics::set_listener(Some(Arc::new(move |m| {
        if m.name == "//lazy_metrics_pkg" {
            sink.lock().unwrap().push(m.num_targets);
        }
    })));
    let loader = ws.loader_with(|config| {
        config.lazy_macro_expansion_packages = vec!["*".into()];
    });
    let piece = loader
        .load_package_for_target(&pid("lazy_metrics_pkg"), "root")
        .unwrap();
    assert!(!piece.targets.contains_key("unused_child"));
    assert!(seen.lock().unwrap().is_empty(), "partial piece reported");
    let full = ws.loader().load_package(&pid("lazy_metrics_pkg")).unwrap();
    crate::metrics::set_listener(None);
    assert!(full.targets.contains_key("unused_child"));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// `RuleClass.Builder.build`: a Starlark rule that does not set `extendable` is extendable by
/// default; `extendable = False` opts out, and rules that cannot be extended (build settings)
/// are rejected as parents.
#[test]
fn rule_without_extendable_can_be_a_parent_by_default() {
    let ws = Ws::new(&[
        (
            "BUILD",
            "load(':r.bzl', 'child_rule')\nchild_rule(name = 'c')",
        ),
        (
            "r.bzl",
            r#"
base_rule = rule(implementation = lambda ctx: [])
child_rule = rule(implementation = lambda ctx: [], parent = base_rule)
"#,
        ),
    ]);
    let p = ws.load("");
    assert!(!p.contains_errors, "{:?}", errors(&p));

    let closed = Ws::new(&[
        ("BUILD", "load(':r.bzl', 'child_rule')"),
        (
            "r.bzl",
            r#"
base_rule = rule(implementation = lambda ctx: [], extendable = False)
child_rule = rule(implementation = lambda ctx: [], parent = base_rule)
"#,
        ),
    ]);
    let e = load_errors(&closed, "").join("\n");
    assert!(e.contains("is not extendable"), "{e}");

    let setting = Ws::new(&[
        ("BUILD", "load(':r.bzl', 'child_rule')"),
        (
            "r.bzl",
            r#"
base_rule = rule(implementation = lambda ctx: [], build_setting = config.string())
child_rule = rule(implementation = lambda ctx: [], parent = base_rule)
"#,
        ),
    ]);
    let e = load_errors(&setting, "").join("\n");
    assert!(e.contains("is not extendable"), "{e}");
}

#[test]
fn dependency_labels_dedups_in_first_seen_order_and_scales() {
    // 60k srcs (and a label repeated across attributes) must not take quadratic time (`Vec::contains` dedup).
    let build = "filegroup(name = 'all', srcs = ['z.txt', 'a.txt'] + ['f%d.txt' % i for i in range(60000)], data = ['a.txt'])\n";
    let ws = Ws::new(&[("BUILD", build)]);
    let pkg = ws.load("");
    assert!(!pkg.contains_errors, "{:?}", errors(&pkg));
    let start = std::time::Instant::now();
    let labels: Vec<String> = rule(&pkg, "all")
        .dependency_labels()
        .iter()
        .map(Label::canonical_form)
        .collect();
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(labels.len(), 60002);
    assert_eq!(&labels[..3], ["//:a.txt", "//:z.txt", "//:f0.txt"]);
}

#[test]
fn transitive_closure_walk_is_unchanged_by_batched_loading() {
    // The closure is loaded level by level before the depth-first walk: the walk's order and
    // errors stay as they were, and packages outside the closure are never loaded.
    let ws = Ws::new(&[
        (
            "BUILD",
            "filegroup(name = 'root', srcs = ['//a:a', '//b:b'])",
        ),
        ("a/BUILD", "filegroup(name = 'a', srcs = ['//c:c'])"),
        (
            "b/BUILD",
            "filegroup(name = 'b', srcs = ['//c:c', '//missing:x'])",
        ),
        ("c/BUILD", "filegroup(name = 'c')"),
        ("unused/BUILD", "this is not valid starlark"),
    ]);
    let r = resolver(&ws, "");
    let outcome = r.resolve_patterns(&["//:root".to_string()]);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let (order, errors) = r.load_transitive_closure(&outcome.targets);
    let order: Vec<String> = order.iter().map(|t| t.label().canonical_form()).collect();
    assert_eq!(order, ["//c:c", "//a:a", "//b:b", "//:root"]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].0.canonical_form(), "//b:b");
    assert_eq!(errors[0].1.canonical_form(), "//missing:x");
    assert!(
        r.drain_new_events()
            .iter()
            .all(|e| !e.render().contains("unused")),
        "a package outside the closure was loaded"
    );
}

#[test]
fn closure_outside_select_branches_loads_only_what_every_configuration_needs() {
    // A `select()` names a package per branch: the walk that skips branch values loads the
    // plain dependency and the condition, not the platform-specific packages, and an error in an
    // unselected branch is not reported.
    let ws = Ws::new(&[
        (
            "BUILD",
            "config_setting(name = 'linux', values = {'cpu': 'k8'})\n\
             filegroup(name = 'root', srcs = ['//plain:p'] + select({':linux': ['//linux:l'], '//conditions:default': ['//broken:b']}))",
        ),
        ("plain/BUILD", "filegroup(name = 'p')"),
        ("linux/BUILD", "filegroup(name = 'l')"),
        ("broken/BUILD", "this is not valid starlark"),
    ]);
    let r = resolver(&ws, "");
    let outcome = r.resolve_patterns(&["//:root".to_string()]);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let (order, errors) = r.load_closure_outside_select_branches(&outcome.targets);
    let order: Vec<String> = order.iter().map(|t| t.label().canonical_form()).collect();
    assert!(order.contains(&"//plain:p".to_string()), "{order:?}");
    assert!(order.contains(&"//:linux".to_string()), "{order:?}");
    assert!(!order.contains(&"//linux:l".to_string()), "{order:?}");
    assert!(errors.is_empty(), "{errors:?}");
    assert!(
        r.drain_new_events()
            .iter()
            .all(|e| !e.render().contains("broken")),
        "a package that only an unselected branch names was loaded"
    );
    // A select with only the default branch always picks it, so its dependencies are loaded.
    let ws2 = Ws::new(&[
        (
            "BUILD",
            "filegroup(name = 'root', srcs = select({'//conditions:default': ['//d:d']}))",
        ),
        ("d/BUILD", "filegroup(name = 'd')"),
    ]);
    let r2 = resolver(&ws2, "");
    let outcome2 = r2.resolve_patterns(&["//:root".to_string()]);
    let (order2, _) = r2.load_closure_outside_select_branches(&outcome2.targets);
    let order2: Vec<String> = order2.iter().map(|t| t.label().canonical_form()).collect();
    assert!(order2.contains(&"//d:d".to_string()), "{order2:?}");
    // The full walk still follows every branch.
    let (order, _) = r.load_transitive_closure(&outcome.targets);
    let order: Vec<String> = order.iter().map(|t| t.label().canonical_form()).collect();
    assert!(order.contains(&"//linux:l".to_string()), "{order:?}");
}

/// Resolver whose `prefetch_repo` only returns once two fetches are running at the same time.
struct ConcurrentPrefetchResolver {
    inner: crate::lookup::SimpleRepoResolver,
    fetching: std::sync::atomic::AtomicUsize,
    overlapped: std::sync::atomic::AtomicUsize,
    allow_concurrent: bool,
}

impl crate::lookup::RepoResolver for ConcurrentPrefetchResolver {
    fn repo_root(&self, repo: &zel_cmdline::RepositoryName) -> Option<PathFragment> {
        self.inner.repo_root(repo)
    }

    fn can_prefetch_concurrently(&self) -> bool {
        self.allow_concurrent
    }

    fn prefetch_repo(&self, _repo: &zel_cmdline::RepositoryName) {
        use std::sync::atomic::Ordering::SeqCst;
        self.fetching.fetch_add(1, SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while self.fetching.load(SeqCst) < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if self.fetching.load(SeqCst) >= 2 {
            self.overlapped.fetch_add(1, SeqCst);
        }
    }

    fn mapping(&self, owner: &zel_cmdline::RepositoryName) -> zel_cmdline::RepositoryMapping {
        self.inner.mapping(owner)
    }
}

#[test]
fn loads_from_distinct_repositories_fetch_them_concurrently() {
    prefetch_load_repos_case(true);
}

#[test]
fn loads_do_not_prefetch_concurrently_when_the_resolver_forbids_it() {
    prefetch_load_repos_case(false);
}

fn prefetch_load_repos_case(allow_concurrent: bool) {
    let fs = Arc::new(InMemoryFileSystem::default());
    let mut res = SimpleRepoResolver::new(PathFragment::create("/ws"));
    for (p, c) in [
        (
            "/ws/BUILD",
            "load('@r1//:a.bzl', 'a')\nload('@r2//:b.bzl', 'b')\nfilegroup(name='m')",
        ),
        ("/ob/r1/BUILD", ""),
        ("/ob/r1/a.bzl", "a = 1"),
        ("/ob/r2/BUILD", ""),
        ("/ob/r2/b.bzl", "b = 2"),
    ] {
        let path = PathFragment::create(p);
        fs.create_directory_and_parents(&path.parent_directory().unwrap())
            .unwrap();
        fs.write_file(&path, c.as_bytes()).unwrap();
    }
    for r in ["r1", "r2"] {
        res.external
            .insert(r.into(), PathFragment::create(&format!("/ob/{r}")));
        res.apparent
            .insert(r.into(), zel_cmdline::RepositoryName::create(r).unwrap());
    }
    let resolver = Arc::new(ConcurrentPrefetchResolver {
        inner: res,
        fetching: Default::default(),
        overlapped: Default::default(),
        allow_concurrent,
    });
    let loader = PackageLoader::new(LoaderConfig::new(fs, resolver.clone()));
    let pkg = loader.load_package(&PackageIdentifier::create_unvalidated(
        zel_cmdline::RepositoryName::main(),
        PathFragment::empty(),
    ));
    assert!(pkg.is_ok(), "{:?}", pkg.err().map(|e| e.message));
    let overlapped = resolver
        .overlapped
        .load(std::sync::atomic::Ordering::SeqCst);
    if allow_concurrent {
        assert_eq!(
            overlapped, 2,
            "both repositories were fetched at the same time"
        );
    } else {
        assert_eq!(overlapped, 0, "no repository was prefetched");
    }
}

#[test]
fn glob_patterns_share_ignore_and_subpackage_lookups() {
    // Several patterns (and several glob calls) must each see `.bazelignore`, `REPO.bazel`
    // `ignore_directories()`, and subpackage boundaries exactly as a single walk does.
    let ws = Ws::new(&[
        (".bazelignore", "pkg/ignored\n"),
        ("REPO.bazel", "ignore_directories([\"**/node_modules\"])\n"),
        (
            "pkg/BUILD",
            "filegroup(name = \"a\", srcs = glob([\"**/*.txt\"]))\n\
             filegroup(name = \"b\", srcs = glob([\"**/*.h\", \"**/*.txt\"]))\n",
        ),
        ("pkg/x.txt", ""),
        ("pkg/d/y.txt", ""),
        ("pkg/d/y.h", ""),
        ("pkg/ignored/z.txt", ""),
        ("pkg/d/node_modules/n.txt", ""),
        ("pkg/sub/BUILD", ""),
        ("pkg/sub/s.txt", ""),
    ]);
    let pkg = ws.load("pkg");
    assert!(!pkg.contains_errors, "{:?}", errors(&pkg));
    let srcs = |name: &str| format!("{:?}", pkg.targets[name]);
    for name in ["a", "b"] {
        let t = srcs(name);
        assert!(t.contains("pkg:x.txt") && t.contains("pkg:d/y.txt"), "{t}");
        for bad in ["z.txt", "n.txt", "s.txt"] {
            assert!(!t.contains(bad), "{name} unexpectedly matched {bad}: {t}");
        }
    }
    assert!(srcs("b").contains("pkg:d/y.h"));
}

#[test]
fn concurrent_loads_evaluate_a_shared_bzl_once() {
    let mut files: Vec<(String, String)> = vec![
        ("lib/BUILD".into(), String::new()),
        ("lib/a.bzl".into(), "load(':b.bzl', 'b')\na = b + 1".into()),
        ("lib/b.bzl".into(), "b = 1".into()),
    ];
    for i in 0..16 {
        files.push((
            format!("p{i}/BUILD"),
            "load('//lib:a.bzl', 'a')\nfilegroup(name = 'f')".into(),
        ));
    }
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let ws = Ws::new(&refs);
    let loader = ws.loader();
    let barrier = Arc::new(std::sync::Barrier::new(16));
    std::thread::scope(|s| {
        for i in 0..16 {
            let (loader, barrier) = (Arc::clone(&loader), Arc::clone(&barrier));
            s.spawn(move || {
                barrier.wait();
                let p = loader.load_package(&pid(&format!("p{i}"))).unwrap();
                assert!(!p.contains_errors, "{:?}", errors(&p));
            });
        }
    });
    // Without single-flight every racing thread evaluated the shared modules again.
    let single = ws.loader();
    single.load_package(&pid("p0")).unwrap();
    assert_eq!(loader.bzl_evaluations(), single.bzl_evaluations());
}

/// Package cache that records the batches the resolver asks to prefetch.
struct BatchRecordingCache {
    batches: std::sync::Mutex<Vec<usize>>,
}

impl crate::loader::PackageCache for BatchRecordingCache {
    fn load(
        &self,
        loader: &Arc<PackageLoader>,
        id: &PackageIdentifier,
    ) -> Result<Package, PackageLoadError> {
        loader.load_package_uncached(id)
    }

    fn prefetch(&self, _loader: &Arc<PackageLoader>, ids: &[PackageIdentifier]) {
        self.batches.lock().unwrap().push(ids.len());
    }
}

#[test]
fn recursive_pattern_prefetches_all_packages_as_one_batch() {
    let ws = Ws::new(&[
        ("a/BUILD", "filegroup(name='a')"),
        ("a/b/BUILD", "filegroup(name='b')"),
        ("c/BUILD", "filegroup(name='c')"),
        ("c/d/BUILD", "filegroup(name='d')"),
    ]);
    let cache = Arc::new(BatchRecordingCache {
        batches: Default::default(),
    });
    let loader = ws.loader_with(|c| c.package_cache = Some(cache.clone()));
    let r = PatternResolver::new(loader, PathFragment::empty());
    let outcome = r.resolve_patterns(&["//...".to_string()]);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    let targets = outcome.targets;
    assert_eq!(targets.len(), 4);
    assert_eq!(*cache.batches.lock().unwrap(), vec![4]);
}

#[test]
fn concurrent_cold_loads_with_builtins_and_shared_bzl_do_not_deadlock() {
    // Threads racing on builtin initialization and on shared `.bzl` modules must neither hang
    // (a wait cycle between the two) nor evaluate a package without the builtins.
    let mut files: Vec<(String, String)> = vec![
        ("lib/BUILD".into(), String::new()),
        ("lib/a.bzl".into(), "load(':b.bzl', 'b')\na = b + 1".into()),
        ("lib/b.bzl".into(), "b = 1".into()),
    ];
    for i in 0..24 {
        files.push((
            format!("p{i}/BUILD"),
            "load('//lib:a.bzl', 'a')\nfilegroup(name = 'f')".into(),
        ));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        for _ in 0..5 {
            let ws = Ws::new(&refs);
            let loader = ws.loader_with(|c| {
                c.semantics.experimental_builtins_bzl_path = "%bundled%".into();
            });
            let barrier = Arc::new(std::sync::Barrier::new(8));
            std::thread::scope(|s| {
                for t in 0..8 {
                    let (loader, barrier) = (Arc::clone(&loader), Arc::clone(&barrier));
                    s.spawn(move || {
                        barrier.wait();
                        for i in (t..24).step_by(8) {
                            let p = loader.load_package(&pid(&format!("p{i}"))).unwrap();
                            assert!(!p.contains_errors, "{:?}", errors(&p));
                        }
                    });
                }
            });
        }
        let _ = tx.send(());
    });
    rx.recv_timeout(std::time::Duration::from_secs(120))
        .expect("concurrent cold loads hung or panicked");
}

#[test]
fn evaluations_that_skipped_a_cyclic_builtins_wait_are_not_cached() {
    let ws = Ws::new(&[
        ("lib/BUILD", ""),
        ("lib/a.bzl", "a = 1"),
        ("p/BUILD", "load('//lib:a.bzl', 'a')\nfilegroup(name = 'f')"),
    ]);
    let loader = ws.loader_with(|c| {
        c.semantics.experimental_builtins_bzl_path = "%bundled%".into();
    });
    let other = std::thread::spawn(|| std::thread::current().id())
        .join()
        .unwrap();
    loader.simulate_builtins_wait_cycle(other);
    let p = loader.load_package(&pid("p")).unwrap();
    assert!(!p.contains_errors, "{:?}", errors(&p));
    let first = loader.bzl_evaluations();
    assert!(first > 0);
    // The module was evaluated without the builtins it should have had, so it was not cached:
    // loading again evaluates it again.
    loader.load_package(&pid("p")).unwrap();
    assert!(loader.bzl_evaluations() > first);
}

/// Bazel's `JavaConfiguration` exposes `proguard_top` as a `@StarlarkConfigurationField`
/// (rules_android reads it with `configuration_field("java", "proguard_top")`).
#[test]
fn configuration_field_java_proguard_top_is_valid() {
    let ws = Ws::new(&[
        ("BUILD", "load(':defs.bzl', 'r')\nr(name='x')"),
        (
            "defs.bzl",
            r#"
def _impl(ctx): pass
r = rule(implementation = _impl, attrs = {"_proguard": attr.label(default = configuration_field(fragment = "java", name = "proguard_top"))}, fragments = ["java"])
"#,
        ),
    ]);
    assert!(
        errors(&ws.load("")).is_empty(),
        "{:?}",
        errors(&ws.load(""))
    );
}
