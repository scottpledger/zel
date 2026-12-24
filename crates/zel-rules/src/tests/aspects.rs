//! Aspect analysis tests.

use super::*;

#[test]
fn aspect_private_attribute_visibility_uses_aspect_definition_package() {
    let ws = Ws::new(&[
        (
            "base/defs.bzl",
            r#"
def _rule_impl(ctx):
    return []

base_rule = rule(implementation = _rule_impl)
"#,
        ),
        (
            "base/BUILD",
            "load(\":defs.bzl\", \"base_rule\")\nbase_rule(name = \"subject\")\n",
        ),
        (
            "aspect/defs.bzl",
            r#"
def _aspect_impl(target, ctx):
    return []

aspect_with_private_dep = aspect(
    implementation = _aspect_impl,
    attrs = {"_dep": attr.label(default = "//secret:dep")},
)
"#,
        ),
        ("aspect/BUILD", ""),
        (
            "secret/BUILD",
            "filegroup(name = \"dep\", srcs = [], visibility = [\"//aspect:__pkg__\"])\n",
        ),
    ]);
    let (resolver, cfg) = ws.resolver_with(
        BuildConfigurationKey::target("k8", "fastbuild"),
        AnalysisConfig::new(),
    );
    let aspect = resolver
        .loader()
        .load_bzl_export(
            &Label::parse_canonical("//aspect:defs.bzl").unwrap(),
            "aspect_with_private_dep",
        )
        .unwrap();
    resolver
        .analyze_with_aspects(
            &Label::parse_canonical("//base:subject").unwrap(),
            &cfg,
            &[aspect],
            &BTreeMap::new(),
        )
        .unwrap();
}

#[test]
fn required_base_aspect_private_attribute_uses_aspect_definition_package() {
    let ws = Ws::new(&[
        (
            "rule/defs.bzl",
            "def _impl(ctx):\n    return []\n\nbase_rule = rule(implementation = _impl)\n",
        ),
        (
            "rule/BUILD",
            "load(\":defs.bzl\", \"base_rule\")\nbase_rule(name = \"subject\")\n",
        ),
        (
            "aspect/defs.bzl",
            r#"
def _base_impl(target, ctx):
    return []

base_aspect = aspect(
    implementation = _base_impl,
    attrs = {"_dep": attr.label(default = "//secret:dep")},
)

def _outer_impl(target, ctx):
    return []

outer_aspect = aspect(implementation = _outer_impl, requires = [base_aspect])
"#,
        ),
        ("aspect/BUILD", ""),
        (
            "secret/BUILD",
            "filegroup(name = \"dep\", srcs = [], visibility = [\"//aspect:__pkg__\"])\n",
        ),
    ]);
    let (resolver, cfg) = ws.resolver_with(
        BuildConfigurationKey::target("k8", "fastbuild"),
        AnalysisConfig::new(),
    );
    let aspect = resolver
        .loader()
        .load_bzl_export(
            &Label::parse_canonical("//aspect:defs.bzl").unwrap(),
            "outer_aspect",
        )
        .unwrap();
    resolver
        .analyze_with_aspects(
            &Label::parse_canonical("//rule:subject").unwrap(),
            &cfg,
            &[aspect],
            &BTreeMap::new(),
        )
        .unwrap();
}

#[test]
fn aspect_propagates_along_attr_aspects_and_is_visible_to_the_rule() {
    let ws = Ws::new(&[
        ("defs.bzl", ASPECT_DEFS),
        (
            "BUILD",
            "load(\":defs.bzl\", \"lib\", \"top\")\nlib(name = \"a\")\nlib(name = \"b\", deps = [\":a\"])\nlib(name = \"c\", deps = [\":a\", \":b\"])\ntop(name = \"t\", deps = [\":c\"])\n",
        ),
    ]);
    let ct = ws.analyze("//:t").unwrap();
    let ActionKind::FileWrite { content, .. } = &ct.typed_actions[0].kind else {
        panic!()
    };
    // count(a)=1, count(b)=2, count(c)=1+1+2=4.
    assert_eq!(content.render(), b"4");
}

#[test]
fn aspect_required_providers_stops_propagation() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
Marker = provider(fields = [])
SeenInfo = provider(fields = ["label"])
def _asp(target, ctx):
    return [SeenInfo(label = str(target.label))]
asp = aspect(implementation = _asp, attr_aspects = ["deps"], required_providers = [Marker])
def _marked(ctx):
    return [Marker()]
marked = rule(implementation = _marked, attrs = {"deps": attr.label_list()}, provides = [Marker])
def _unadvertised(ctx):
    return [Marker()]
unadvertised = rule(implementation = _unadvertised, attrs = {"deps": attr.label_list()})
def _plain(ctx):
    return []
plain = rule(implementation = _plain, attrs = {"deps": attr.label_list()})
def _top(ctx):
    seen = []
    for d in ctx.attr.deps:
        seen.append(str(SeenInfo in d))
    out = ctx.actions.declare_file("o")
    ctx.actions.write(out, ",".join(seen))
    return [DefaultInfo(files = depset([out]))]
top = rule(implementation = _top, attrs = {"deps": attr.label_list(aspects = [asp])})
"#,
        ),
        (
            "BUILD",
            "load(\":defs.bzl\", \"marked\", \"plain\", \"top\", \"unadvertised\")\nmarked(name = \"m\")\nplain(name = \"p\")\nunadvertised(name = \"u\")\ntop(name = \"t\", deps = [\":m\", \":p\", \":u\"])\n",
        ),
    ]);
    let ct = ws.analyze("//:t").unwrap();
    let ActionKind::FileWrite { content, .. } = &ct.typed_actions[0].kind else {
        panic!()
    };
    // `required_providers` are matched against the rule class's advertised providers
    // (`provides`), so a rule that returns `Marker` without advertising it is skipped too.
    assert_eq!(content.render(), b"True,False,False");
}

#[test]
fn aspect_reads_aspect_hints_of_the_target_it_decorates() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
HintInfo = provider(fields = ["n"])
SeenInfo = provider(fields = ["n"])
def _hint(ctx):
    return [HintInfo(n = ctx.attr.n)]
hint = rule(implementation = _hint, attrs = {"n": attr.int()})
def _asp(target, ctx):
    total = 0
    for h in ctx.rule.attr.aspect_hints:
        total += h[HintInfo].n
    return [SeenInfo(n = total)]
asp = aspect(implementation = _asp, attr_aspects = ["deps"])
def _leaf(ctx):
    return []
leaf = rule(implementation = _leaf, attrs = {"deps": attr.label_list()})
def _top(ctx):
    out = ctx.actions.declare_file("o")
    ctx.actions.write(out, ",".join([str(d[SeenInfo].n) for d in ctx.attr.deps]))
    return [DefaultInfo(files = depset([out]))]
top = rule(implementation = _top, attrs = {"deps": attr.label_list(aspects = [asp])})
"#,
        ),
        (
            "BUILD",
            "load(\":defs.bzl\", \"hint\", \"leaf\", \"top\")\nhint(name = \"h1\", n = 2)\nhint(name = \"h2\", n = 20)\nleaf(name = \"a\", aspect_hints = [\":h1\", \":h2\"])\nleaf(name = \"b\")\ntop(name = \"t\", deps = [\":a\", \":b\"])\n",
        ),
    ]);
    let ct = ws.analyze("//:t").unwrap();
    let ActionKind::FileWrite { content, .. } = &ct.typed_actions[0].kind else {
        panic!()
    };
    assert_eq!(content.render(), b"22,0");
}

#[test]
fn aspect_default_info_files_join_the_targets_files() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
def _asp(target, ctx):
    f = ctx.actions.declare_file("from_aspect_" + target.label.name)
    ctx.actions.write(f, "hi")
    return [DefaultInfo(files = depset([f]))]
asp = aspect(implementation = _asp)
def _leaf(ctx):
    f = ctx.actions.declare_file("from_rule_" + ctx.label.name)
    ctx.actions.write(f, "hi")
    return [DefaultInfo(files = depset([f]))]
leaf = rule(implementation = _leaf)
def _top(ctx):
    out = ctx.actions.declare_file("o")
    names = sorted([f.basename for f in ctx.attr.dep[DefaultInfo].files.to_list()])
    ctx.actions.write(out, ",".join(names))
    return [DefaultInfo(files = depset([out]))]
top = rule(implementation = _top, attrs = {"dep": attr.label(aspects = [asp])})
"#,
        ),
        (
            "BUILD",
            "load(\":defs.bzl\", \"leaf\", \"top\")\nleaf(name = \"a\")\ntop(name = \"t\", dep = \":a\")\n",
        ),
    ]);
    let ct = ws.analyze("//:t").unwrap();
    let ActionKind::FileWrite { content, .. } = &ct.typed_actions[0].kind else {
        panic!()
    };
    assert_eq!(content.render(), b"from_aspect_a,from_rule_a");
}

#[test]
fn aspect_default_info_files_reach_the_alias_files() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
def _asp(target, ctx):
    f = ctx.actions.declare_file("from_aspect_" + target.label.name)
    ctx.actions.write(f, "hi")
    return [DefaultInfo(files = depset([f]))]
asp = aspect(implementation = _asp)
def _leaf(ctx):
    f = ctx.actions.declare_file("from_rule_" + ctx.label.name)
    ctx.actions.write(f, "hi")
    return [DefaultInfo(files = depset([f]))]
leaf = rule(implementation = _leaf)
def _top(ctx):
    out = ctx.actions.declare_file("o")
    ctx.actions.write(out, ",".join(sorted([f.basename for f in ctx.files.dep])))
    return [DefaultInfo(files = depset([out]))]
top = rule(implementation = _top, attrs = {"dep": attr.label(aspects = [asp])})
"#,
        ),
        (
            "BUILD",
            "load(\":defs.bzl\", \"leaf\", \"top\")\nleaf(name = \"a\")\nalias(name = \"al\", actual = \":a\")\ntop(name = \"t\", dep = \":al\")\n",
        ),
    ]);
    let ct = ws.analyze("//:t").unwrap();
    let ActionKind::FileWrite { content, .. } = &ct.typed_actions[0].kind else {
        panic!()
    };
    assert_eq!(content.render(), b"from_aspect_a,from_rule_a");
}

#[test]
fn top_level_aspect_with_actions_output_groups_and_parameters() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
def _asp(target, ctx):
    out = ctx.actions.declare_file(ctx.label.name + "." + ctx.attr.suffix)
    ctx.actions.write(out, ctx.rule.kind + ":" + ",".join([f.basename for f in ctx.rule.files.srcs]) + ":" + ",".join(ctx.aspect_ids))
    return [OutputGroupInfo(report = depset([out]))]
asp = aspect(
    implementation = _asp,
    attrs = {"suffix": attr.string(values = ["txt", "log"], default = "txt")},
)
"#,
        ),
        (
            "BUILD",
            "filegroup(name = \"fg\", srcs = [\"a.txt\", \"b.txt\"])\n",
        ),
        ("a.txt", ""),
        ("b.txt", ""),
    ]);
    let r = ws.resolver();
    let asp = r
        .loader()
        .load_bzl_export(&Label::parse_canonical("//:defs.bzl").unwrap(), "asp")
        .unwrap();
    let cfg = BuildConfigurationKey::target("k8", "fastbuild");
    let l = Label::parse_canonical("//:fg").unwrap();
    let ct = r
        .analyze_with_aspects(&l, &cfg, std::slice::from_ref(&asp), &Default::default())
        .unwrap();
    let report = &ct.output_groups.groups["report"];
    assert_eq!(report.len(), 1);
    assert_eq!(
        report[0].exec_path.to_string(),
        "bazel-out/k8-fastbuild/bin/fg.txt"
    );
    let a = ct.typed_actions.last().unwrap();
    let ActionKind::FileWrite { content, .. } = &a.kind else {
        panic!()
    };
    assert_eq!(content.render(), b"filegroup:a.txt,b.txt://:defs.bzl%asp");
    // Parameters from --aspects_parameters.
    let mut params = std::collections::BTreeMap::new();
    params.insert("suffix".to_string(), "log".to_string());
    let r2 = ws.resolver();
    let asp2 = r2
        .loader()
        .load_bzl_export(&Label::parse_canonical("//:defs.bzl").unwrap(), "asp")
        .unwrap();
    let ct = r2
        .analyze_with_aspects(&l, &cfg, std::slice::from_ref(&asp2), &params)
        .unwrap();
    assert!(ct.output_groups.groups["report"][0]
        .exec_path
        .to_string()
        .ends_with("fg.log"));
    params.insert("suffix".to_string(), "bad".to_string());
    let r3 = ws.resolver();
    let asp3 = r3
        .loader()
        .load_bzl_export(&Label::parse_canonical("//:defs.bzl").unwrap(), "asp")
        .unwrap();
    let e = r3
        .analyze_with_aspects(&l, &cfg, std::slice::from_ref(&asp3), &params)
        .unwrap_err();
    assert!(
        e.contains("has to be one of 'txt', 'log' instead of 'bad'"),
        "{e}"
    );
}

#[test]
fn command_line_aspect_parameters_reach_required_aspects() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
BaseInfo = provider(fields = ["p"])
def _base(target, ctx):
    return [BaseInfo(p = ctx.attr.p)]
base = aspect(implementation = _base, attrs = {"p": attr.int(values = [3, 4])})
def _top(target, ctx):
    out = ctx.actions.declare_file("result")
    ctx.actions.write(out, "p=" + str(target[BaseInfo].p))
    return [OutputGroupInfo(report = depset([out]))]
top = aspect(implementation = _top, requires = [base])
def _r(ctx):
    return []
r = rule(implementation = _r)
"#,
        ),
        ("BUILD", "load(':defs.bzl', 'r')\nr(name = 'r')\n"),
    ]);
    let r = ws.resolver();
    let asp = r
        .loader()
        .load_bzl_export(&Label::parse_canonical("//:defs.bzl").unwrap(), "top")
        .unwrap();
    let cfg = BuildConfigurationKey::target("k8", "fastbuild");
    let label = Label::parse_canonical("//:r").unwrap();
    // The parameter belongs to the required aspect, not to the one named on the command line.
    let params = [("p".to_string(), "4".to_string())].into_iter().collect();
    let ct = r
        .analyze_with_aspects(&label, &cfg, std::slice::from_ref(&asp), &params)
        .unwrap();
    let ActionKind::FileWrite { content, .. } = &ct.typed_actions.last().unwrap().kind else {
        panic!()
    };
    assert_eq!(content.render(), b"p=4");
}

#[test]
fn command_line_aspect_parameter_shared_with_a_required_aspect_must_agree() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
def _base(target, ctx):
    return []
base = aspect(implementation = _base, attrs = {"p": attr.int(values = [3, 4])})
def _top(target, ctx):
    return []
top = aspect(implementation = _top, requires = [base], attrs = {"p": attr.string()})
def _bad(target, ctx):
    return []
bad = aspect(implementation = _bad, requires = [base])
def _r(ctx):
    return []
r = rule(implementation = _r)
"#,
        ),
        ("BUILD", "load(':defs.bzl', 'r')\nr(name = 'r')\n"),
    ]);
    let cfg = BuildConfigurationKey::target("k8", "fastbuild");
    let label = Label::parse_canonical("//:r").unwrap();
    let analyze = |aspect: &str, value: &str| {
        let r = ws.resolver();
        let asp = r
            .loader()
            .load_bzl_export(&Label::parse_canonical("//:defs.bzl").unwrap(), aspect)
            .unwrap();
        let params = [("p".to_string(), value.to_string())].into_iter().collect();
        r.analyze_with_aspects(&label, &cfg, std::slice::from_ref(&asp), &params)
    };
    // `top` declares `p` as a string and the required `base` as an integer: the value cannot be
    // typed both ways.
    let e = analyze("top", "4").unwrap_err();
    assert!(
        e.contains("aspect parameter 'p' is declared with different types"),
        "{e}"
    );
    // A value the required aspect rejects is an error even though nothing else declares `p`.
    let e = analyze("bad", "9").unwrap_err();
    assert!(e.contains("has to be one of"), "{e}");
}

#[test]
fn aspect_parameters_use_starlark_integer_and_boolean_syntax() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
def _a(target, ctx):
    out = ctx.actions.declare_file("result")
    ctx.actions.write(out, str(ctx.attr.n) + ":" + str(ctx.attr.b))
    return [OutputGroupInfo(report = depset([out]))]
a = aspect(implementation = _a, attrs = {
    "n": attr.int(default = 0),
    "b": attr.bool(default = False),
})
def _r(ctx):
    return []
r = rule(implementation = _r)
"#,
        ),
        ("BUILD", "load(':defs.bzl', 'r')\nr(name = 'r')\n"),
    ]);
    let r = ws.resolver();
    let asp = r
        .loader()
        .load_bzl_export(&Label::parse_canonical("//:defs.bzl").unwrap(), "a")
        .unwrap();
    let cfg = BuildConfigurationKey::target("k8", "fastbuild");
    let label = Label::parse_canonical("//:r").unwrap();
    for (number, expected) in [
        ("0x10", "16"),
        ("0o10", "8"),
        ("0b10", "2"),
        ("9223372036854775808", "9223372036854775808"),
    ] {
        let params = [("n".into(), number.into()), ("b".into(), "YeS".into())]
            .into_iter()
            .collect();
        let ct = r
            .analyze_with_aspects(&label, &cfg, std::slice::from_ref(&asp), &params)
            .unwrap();
        let ActionKind::FileWrite { content, .. } = &ct.typed_actions.last().unwrap().kind else {
            panic!()
        };
        assert_eq!(content.render(), format!("{expected}:True").as_bytes());
    }
    for number in ["010", "1_0", "0x"] {
        let params = [("n".into(), number.into())].into_iter().collect();
        assert!(
            r.analyze_with_aspects(&label, &cfg, std::slice::from_ref(&asp), &params)
                .is_err(),
            "{number}"
        );
    }
}

#[test]
fn repeated_aspects_reject_inconsistent_intervening_order() {
    let ws = Ws::new(&[
        ("defs.bzl", r#"
Q = provider()
def _b(target, ctx):
    return [Q()]
b = aspect(implementation = _b, provides = [Q])
def _a(target, ctx):
    return []
a = aspect(implementation = _a, attr_aspects = ["dep"], required_aspect_providers = [Q])
plain = aspect(implementation = _a, attr_aspects = ["dep"])
def _r(ctx):
    return []
r = rule(implementation = _r, attrs = {"dep": attr.label(aspects = [a, b])})
ok = rule(implementation = _r, attrs = {"dep": attr.label(aspects = [plain, b])})
"#),
        ("BUILD", "load(':defs.bzl', 'r', 'ok')\nfilegroup(name = 'leaf')\nr(name = 'bad', dep = ':leaf')\nok(name = 'good', dep = ':leaf')\n"),
    ]);
    let cfg = BuildConfigurationKey::target("k8", "fastbuild");
    let r = ws.resolver();
    let file = Label::parse_canonical("//:defs.bzl").unwrap();
    let a = r.loader().load_bzl_export(&file, "a").unwrap();
    let error = r
        .analyze_with_aspects(
            &Label::parse_canonical("//:bad").unwrap(),
            &cfg,
            &[a],
            &Default::default(),
        )
        .unwrap_err();
    assert!(
        error.contains("is applied twice, both before and after aspect"),
        "{error}"
    );
    let plain = r.loader().load_bzl_export(&file, "plain").unwrap();
    r.analyze_with_aspects(
        &Label::parse_canonical("//:good").unwrap(),
        &cfg,
        &[plain],
        &Default::default(),
    )
    .unwrap();
}

#[test]
fn aspect_applies_to_generating_rule_but_preserves_output_file() {
    let ws = Ws::new(&[
        ("defs.bzl", r#"
P = provider(fields = ["label"])
def _a(target, ctx):
    return [P(label = str(target.label))]
a = aspect(implementation = _a, apply_to_generating_rules = True)
ordinary = aspect(implementation = _a)
def _consumer(ctx):
    out = ctx.actions.declare_file("result")
    ctx.actions.write(out, str(ctx.attr.dep.label) + ":" + ctx.attr.dep[P].label)
    return [DefaultInfo(files = depset([out]))]
consumer = rule(implementation = _consumer, attrs = {
    "dep": attr.label(allow_single_file = True, aspects = [a]),
})
"#),
        ("BUILD", "load(':defs.bzl', 'consumer')\ngenrule(name = 'gen', outs = ['out.txt'], cmd = 'touch $@')\nconsumer(name = 'c', dep = ':out.txt')\n"),
        ("source.txt", ""),
    ]);
    let ct = ws.analyze("//:c").unwrap();
    let ActionKind::FileWrite { content, .. } = &ct.typed_actions[0].kind else {
        panic!()
    };
    let result = String::from_utf8(content.render()).unwrap();
    assert!(result.contains("//:out.txt"), "{result}");
    assert!(result.contains("//:gen"), "{result}");
    let r = ws.resolver();
    let file = Label::parse_canonical("//:defs.bzl").unwrap();
    let cfg = BuildConfigurationKey::target("k8", "fastbuild");
    let asp = r.loader().load_bzl_export(&file, "a").unwrap();
    let ordinary = r.loader().load_bzl_export(&file, "ordinary").unwrap();
    let output = Label::parse_canonical("//:out.txt").unwrap();
    let decorated = r
        .analyze_with_aspects(
            &output,
            &cfg,
            std::slice::from_ref(&asp),
            &Default::default(),
        )
        .unwrap();
    assert_eq!(decorated.label, output);
    assert!(decorated.aspect_name.is_some());
    let untouched = r
        .analyze_with_aspects(&output, &cfg, &[ordinary], &Default::default())
        .unwrap();
    assert!(untouched.aspect_name.is_none());
    let source = r
        .analyze_with_aspects(
            &Label::parse_canonical("//:source.txt").unwrap(),
            &cfg,
            &[asp],
            &Default::default(),
        )
        .unwrap();
    assert!(source.aspect_name.is_none());
}

#[test]
fn aspect_private_attributes_may_have_any_type() {
    // Bazel's `aspect()` only restricts the types of public (parameter) attributes; implicit
    // underscore attributes may be any type that has a default (jax uses `_extensions = list(string)`).
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
def _a(target, ctx):
    got = ",".join(ctx.attr._extensions) + "|" + str(ctx.attr._level) + "|" + ctx.attr._tag
    if got != ".cc,.h|3|t":
        fail("unexpected private attribute values: " + got)
    out = ctx.actions.declare_file(ctx.label.name + ".ext")
    ctx.actions.write(out, got)
    return [OutputGroupInfo(ext = depset([out]))]
a = aspect(implementation = _a, attrs = {
    "_extensions": attr.string_list(default = [".cc", ".h"]),
    "_level": attr.int(default = 3),
    "_tag": attr.string(default = "t"),
})
def _r(ctx):
    return []
r = rule(implementation = _r, attrs = {"dep": attr.label(aspects = [a])})
def _p(ctx):
    return []
p = rule(implementation = _p)
"#,
        ),
        (
            "BUILD",
            "load(':defs.bzl', 'p', 'r')\np(name = 'd')\nr(name = 'x', dep = ':d')\n",
        ),
    ]);
    ws.analyze("//:x").unwrap();
}

#[test]
fn aspect_errors_have_bazel_format() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
def _asp(target, ctx):
    return "nope"
asp = aspect(implementation = _asp)
def _lib(ctx):
    return []
lib = rule(implementation = _lib, attrs = {"dep": attr.label(aspects = [asp])})
def _p(ctx):
    return []
p = rule(implementation = _p)
"#,
        ),
        ("BUILD", "load(\":defs.bzl\", \"lib\", \"p\")\np(name = \"d\")\nlib(name = \"l\", dep = \":d\")\n"),
    ]);
    let e = ws.analyze("//:l").unwrap_err();
    assert!(
        e.contains("in //:defs.bzl%asp aspect on p rule //:d: Aspect implementation should return a list, or a provider instance, but got string"),
        "{e}"
    );
    let ws = Ws::new(&[
        ("defs.bzl", "def _a(target, ctx):\n    return []\nbad = aspect(implementation = _a, attrs = {\"x\": attr.label()})\n"),
        ("BUILD", "load(\":defs.bzl\", \"bad\")\n"),
    ]);
    let e = ws.analyze("//:nothing").unwrap_err();
    assert!(e.contains("Aspect parameter attribute 'x' must have type 'bool', 'int' or 'string' and use the 'values' restriction."), "{e}");
    // The implicit defaults ("", 0) of `attr.string` / `attr.int` are not checked against `values`
    // (`hasDefault` in `StarlarkRuleClassFunctions.aspect`); an explicit default still is.
    let ws = Ws::new(&[
        (
            "defs.bzl",
            "def _a(target, ctx):\n    return []\nok = aspect(implementation = _a, attrs = {\"s\": attr.string(values = [\"a\", \"b\"]), \"i\": attr.int(values = [3, 4])})\n",
        ),
        ("BUILD", "load(':defs.bzl', 'ok')\nfilegroup(name = 'nothing')\n"),
    ]);
    ws.analyze("//:nothing").unwrap();
    let ws = Ws::new(&[
        (
            "defs.bzl",
            "def _a(target, ctx):\n    return []\nbad = aspect(implementation = _a, attrs = {\"s\": attr.string(default = \"c\", values = [\"a\", \"b\"])})\n",
        ),
        ("BUILD", "load(':defs.bzl', 'bad')\n"),
    ]);
    let e = ws.analyze("//:nothing").unwrap_err();
    assert!(e.contains("Aspect parameter attribute 's' has a bad default value: has to be one of 'a', 'b' instead of 'c'"), "{e}");
    let ws = Ws::new(&[
        ("defs.bzl", "P = provider()\ndef _a(target, ctx):\n    return []\nbad = aspect(implementation = _a, apply_to_generating_rules = True, required_providers = [P])\n"),
        ("BUILD", "load(':defs.bzl', 'bad')\n"),
    ]);
    let e = ws.analyze("//:nothing").unwrap_err();
    assert!(
        e.contains("cannot simultaneously have required providers and apply to generating rules"),
        "{e}"
    );
}

#[test]
fn aspects_propagate_to_resolved_toolchains() {
    let ws = Ws::new(&[
        ("defs.bzl", r#"
P = provider(fields = ["label"])
def _tc(ctx):
    return [platform_common.ToolchainInfo(name = "tc")]
tc = rule(implementation = _tc)
def _r(ctx):
    return []
r = rule(implementation = _r, toolchains = ["//:tt"],
         exec_groups = {"g": exec_group(toolchains = ["//:tt"])})
def _a(target, ctx):
    if str(target.label).endswith(":r"):
        out = ctx.actions.declare_file("result")
        ctx.actions.write(out, ctx.rule.toolchains["//:tt"][P].label + ":" +
                          ctx.rule.exec_groups["g"].toolchains["//:tt"][P].label)
        return [P(label = str(target.label)), OutputGroupInfo(report = depset([out]))]
    return [P(label = str(target.label))]
def _types(ctx):
    return [Label("//:tt")]
static = aspect(implementation = _a, toolchains_aspects = ["//:tt"])
dynamic = aspect(implementation = _a, toolchains_aspects = _types)
wildcard = aspect(implementation = _a, toolchains_aspects = ["*"])
def _bad_types(ctx):
    return ["//:tt"]
bad = aspect(implementation = _a, toolchains_aspects = _bad_types)
"#),
        ("BUILD", "load(':defs.bzl', 'r', 'tc')\ntoolchain_type(name = 'tt')\ntc(name = 'impl')\ntoolchain(name = 'reg', toolchain_type = ':tt', toolchain = ':impl')\nr(name = 'r')\n"),
    ]);
    let mut acfg = AnalysisConfig::new();
    acfg.registered_toolchains = vec![Label::parse_canonical("//:reg").unwrap()];
    for name in ["static", "dynamic", "wildcard"] {
        let (r, cfg) = ws.resolver_with(
            BuildConfigurationKey::target("k8", "fastbuild"),
            acfg.clone(),
        );
        let asp = r
            .loader()
            .load_bzl_export(&Label::parse_canonical("//:defs.bzl").unwrap(), name)
            .unwrap();
        let ct = r
            .analyze_with_aspects(
                &Label::parse_canonical("//:r").unwrap(),
                &cfg,
                &[asp],
                &Default::default(),
            )
            .unwrap();
        let ActionKind::FileWrite { content, .. } = &ct.typed_actions.last().unwrap().kind else {
            panic!()
        };
        let result = String::from_utf8(content.render()).unwrap();
        assert_eq!(result.matches("//:impl").count(), 2, "{result}");
    }
    let (r, cfg) = ws.resolver_with(BuildConfigurationKey::target("k8", "fastbuild"), acfg);
    let asp = r
        .loader()
        .load_bzl_export(&Label::parse_canonical("//:defs.bzl").unwrap(), "bad")
        .unwrap();
    let error = r
        .analyze_with_aspects(
            &Label::parse_canonical("//:r").unwrap(),
            &cfg,
            &[asp],
            &Default::default(),
        )
        .unwrap_err();
    assert!(
        error.contains("got element of type string, want Label"),
        "{error}"
    );
}

#[test]
fn aspect_requires_propagation_and_action_conflict() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
BaseInfo = provider(fields = ["n"])
OuterInfo = provider(fields = ["vals"])

def _base_impl(target, ctx):
    n = 1
    for d in ctx.rule.attr.deps:
        if BaseInfo in d:
            n += d[BaseInfo].n
    return [BaseInfo(n = n)]

# Note: base_asp has empty attr_aspects, yet must propagate along outer_asp's attr_aspects.
base_asp = aspect(implementation = _base_impl)

def _outer_impl(target, ctx):
    vals = [target[BaseInfo].n]
    for d in ctx.rule.attr.deps:
        vals.append(d[BaseInfo].n)
        vals.extend(d[OuterInfo].vals)
    return [OuterInfo(vals = vals)]

outer_asp = aspect(implementation = _outer_impl, attr_aspects = ["deps"], requires = [base_asp])

def _lib(ctx):
    return [DefaultInfo()]
lib = rule(implementation = _lib, attrs = {"deps": attr.label_list()})

def _top(ctx):
    out = ctx.actions.declare_file("out.txt")
    vals = []
    for d in ctx.attr.deps:
        vals.extend(d[OuterInfo].vals)
    ctx.actions.write(out, ",".join([str(v) for v in vals]))
    return [DefaultInfo(files = depset([out]))]
top = rule(implementation = _top, attrs = {"deps": attr.label_list(aspects = [outer_asp])})

def _conflict_rule(ctx):
    f = ctx.actions.declare_file("shared.txt")
    ctx.actions.write(f, "from_rule")
    return [DefaultInfo(files = depset([f]))]
c_rule = rule(implementation = _conflict_rule)

def _conflict_asp(target, ctx):
    f = ctx.actions.declare_file("shared.txt")
    ctx.actions.write(f, "from_asp")
    return []
c_asp = aspect(implementation = _conflict_asp)
c_top = rule(implementation = _top, attrs = {"deps": attr.label_list(aspects = [c_asp])})
"#,
        ),
        (
            "BUILD",
            r#"
load(":defs.bzl", "lib", "top", "c_rule", "c_top")
lib(name = "a")
lib(name = "b", deps = [":a"])
top(name = "t", deps = [":b"])
c_rule(name = "cr")
c_top(name = "ct", deps = [":cr"])
"#,
        ),
    ]);
    let ct = ws.analyze("//:t").unwrap();
    let ActionKind::FileWrite { content, .. } = &ct.typed_actions[0].kind else {
        panic!()
    };
    assert_eq!(String::from_utf8(content.render()).unwrap(), "1,1,1");

    let e_conflict = ws.analyze("//:ct").unwrap_err();
    assert!(e_conflict.contains("conflicting actions"), "{e_conflict}");
}

#[test]
fn required_aspect_with_provides_and_required_providers_is_visible_to_the_requiring_aspect() {
    // protobuf's upb C aspect `requires` the minitable aspect, lists its provider in
    // `required_aspect_providers` and reads `target[MinitableInfo]` and `dep[MinitableInfo]`;
    // both aspects declare `provides` and `required_providers`.
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
PInfo = provider(fields = ["n"])
MiniInfo = provider(fields = ["n"])
WrapInfo = provider(fields = ["vals"])

def _mini_impl(target, ctx):
    n = 1
    for d in ctx.rule.attr.deps:
        n += d[MiniInfo].n
    return [MiniInfo(n = n)]

mini_asp = aspect(
    implementation = _mini_impl,
    provides = [MiniInfo],
    attr_aspects = ["deps"],
    required_providers = [PInfo],
)

def _wrap_impl(target, ctx):
    vals = [target[MiniInfo].n]
    for d in ctx.rule.attr.deps:
        vals.append(d[MiniInfo].n)
        vals.extend(d[WrapInfo].vals)
    return [WrapInfo(vals = vals)]

wrap_asp = aspect(
    implementation = _wrap_impl,
    requires = [mini_asp],
    required_aspect_providers = [MiniInfo],
    provides = [WrapInfo],
    attr_aspects = ["deps"],
    required_providers = [PInfo],
)

def _proto(ctx):
    return [DefaultInfo(), PInfo(n = 0)]
proto = rule(implementation = _proto, attrs = {"deps": attr.label_list(providers = [PInfo])}, provides = [PInfo])

def _top(ctx):
    out = ctx.actions.declare_file("out.txt")
    vals = []
    for d in ctx.attr.deps:
        vals.extend(d[WrapInfo].vals)
    ctx.actions.write(out, ",".join([str(v) for v in vals]))
    return [DefaultInfo(files = depset([out]))]
top = rule(
    implementation = _top,
    attrs = {"deps": attr.label_list(aspects = [wrap_asp], allow_rules = ["proto"], providers = [PInfo])},
)

def _both(ctx):
    return [DefaultInfo()]
both = rule(
    implementation = _both,
    attrs = {
        "mini": attr.label_list(aspects = [mini_asp], providers = [PInfo]),
        "wrap": attr.label_list(aspects = [wrap_asp], providers = [PInfo]),
        "a_wrap": attr.label_list(aspects = [wrap_asp], providers = [PInfo]),
        "z_mini": attr.label_list(aspects = [mini_asp], providers = [PInfo]),
        "z_both": attr.label_list(aspects = [mini_asp, wrap_asp], providers = [PInfo]),
    },
)
"#,
        ),
        (
            "BUILD",
            r#"
load(":defs.bzl", "both", "proto", "top")
proto(name = "a")
proto(name = "b", deps = [":a"])
top(name = "t", deps = [":b", ":a"])
both(name = "both", mini = [":b"], wrap = [":b"], a_wrap = [":b", ":a"], z_mini = [":a"], z_both = [":b"])
"#,
        ),
    ]);
    let ct = ws.analyze("//:t").unwrap();
    let ActionKind::FileWrite { content, .. } = &ct.typed_actions[0].kind else {
        panic!()
    };
    assert_eq!(String::from_utf8(content.render()).unwrap(), "2,1,1,1");
    // `aspects = [mini_asp, wrap_asp]` on one attribute applies the required aspect first, so
    // the requiring aspect must still propagate it to the dependencies; and the same targets are
    // reached through each aspect alone and through both.
    ws.analyze("//:both").unwrap();
}

#[test]
fn aspect_rule_attr_params_none_rejection_and_coverage_merge() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
ParamInfo = provider(fields = ["summary"])

def _param_asp_impl(target, ctx):
    cov = coverage_common.instrumented_files_info(
        ctx,
        source_attributes = ["srcs"],
        extensions = [],
    )
    return [
        ParamInfo(summary = ctx.attr.mode + ":" + str(ctx.attr.count)),
        cov,
    ]

param_asp = aspect(
    implementation = _param_asp_impl,
    attrs = {
        "mode": attr.string(default = "slow", values = ["slow", "fast"]),
        "count": attr.int(default = 1, values = [1, 2]),
    },
)

def _none_asp_impl(target, ctx):
    pass

none_asp = aspect(implementation = _none_asp_impl)

def _lib(ctx):
    cov = coverage_common.instrumented_files_info(
        ctx,
        source_attributes = ["srcs"],
        extensions = [],
    )
    return [cov]

lib = rule(implementation = _lib, attrs = {"srcs": attr.label_list(allow_files = True)})

def _consumer(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, ctx.attr.dep[ParamInfo].summary)
    return [DefaultInfo(files = depset([out]))]

consumer = rule(
    implementation = _consumer,
    attrs = {
        "dep": attr.label(aspects = [param_asp]),
        "mode": attr.string(default = "fast"),
        "count": attr.int(default = 2),
    },
)

bad_consumer = rule(
    implementation = _consumer,
    attrs = {"dep": attr.label(aspects = [none_asp])},
)
"#,
        ),
        ("a.cc", "int x = 0;\n"),
        (
            "BUILD",
            r#"
load(":defs.bzl", "lib", "consumer", "bad_consumer")
lib(name = "l", srcs = ["a.cc"])
consumer(name = "c", dep = ":l")
consumer(name = "bad_val", dep = ":l", count = 99)
bad_consumer(name = "bad_none", dep = ":l")
"#,
        ),
    ]);
    let mut cov_cfg = BuildConfigurationKey::target("k8", "fastbuild");
    cov_cfg
        .options
        .insert("collect_code_coverage".into(), "true".into());
    let ct = ws
        .resolver()
        .analyze(&Label::parse_canonical("//:c").unwrap(), &cov_cfg)
        .unwrap();
    let zel_analysis::ActionAnalysisMetadata::FileWriteAction { content, .. } = &ct.actions[0]
    else {
        panic!("expected FileWriteAction");
    };
    assert_eq!(std::str::from_utf8(content).unwrap(), "fast:2");

    let l_ct = ws
        .resolver()
        .analyze(&Label::parse_canonical("//:l").unwrap(), &cov_cfg)
        .unwrap();
    assert!(
        l_ct.instrumented_files
            .as_ref()
            .unwrap()
            .instrumented_files
            .is_empty(),
        "empty extensions = [] must match zero source files"
    );

    let bad_val = ws.analyze("//:bad_val").unwrap_err();
    assert!(bad_val.contains("has to be one of"), "{bad_val}");

    let bad_none = ws.analyze("//:bad_none").unwrap_err();
    assert!(
        bad_none.contains(
            "Aspect implementation should return a list, or a provider instance, but got NoneType"
        ),
        "{bad_none}"
    );
}

#[test]
fn aspect_propagation_predicate_and_dynamic_attr_aspects() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
SeenInfo = provider(fields = ["labels"])

def _pred(ctx):
    return ctx.rule.qualified_kind.rule_name == "node" and ctx.rule.attr.tag.value != "skip"

def _dyn_attrs(ctx):
    if ctx.attr.follow_extra == "yes":
        return ["deps", "extra"]
    return ["deps"]

def _asp_impl(target, ctx):
    acc = [str(target.label)]
    for d in getattr(ctx.rule.attr, "deps", []):
        if SeenInfo in d:
            acc.extend(d[SeenInfo].labels)
    for d in getattr(ctx.rule.attr, "extra", []):
        if SeenInfo in d:
            acc.extend(d[SeenInfo].labels)
    return [SeenInfo(labels = acc)]

dyn_aspect = aspect(
    implementation = _asp_impl,
    attr_aspects = _dyn_attrs,
    propagation_predicate = _pred,
    attrs = {"follow_extra": attr.string(default = "yes")},
)

def _node_impl(ctx):
    return [DefaultInfo()]

node = rule(
    implementation = _node_impl,
    attrs = {
        "deps": attr.label_list(),
        "extra": attr.label_list(),
        "tag": attr.string(default = ""),
    },
)

def _collect_impl(ctx):
    seen = ctx.attr.root[SeenInfo].labels
    out = ctx.actions.declare_file("seen.txt")
    ctx.actions.write(out, ",".join(seen))
    return [DefaultInfo(files = depset([out]))]

collector = rule(
    implementation = _collect_impl,
    attrs = {"root": attr.label(aspects = [dyn_aspect])},
)
"#,
        ),
        (
            "BUILD",
            r#"
load(":defs.bzl", "node", "collector")
node(name = "skipped", tag = "skip")
node(name = "extra_leaf")
node(name = "root", deps = [":skipped"], extra = [":extra_leaf"])
collector(name = "c", root = ":root")
"#,
        ),
    ]);
    let ct = ws.analyze("//:c").unwrap();
    let ActionKind::FileWrite { content, .. } = &ct.typed_actions[0].kind else {
        panic!("expected FileWrite");
    };
    let rendered = String::from_utf8(content.render()).unwrap();
    assert!(rendered.contains("//:root"), "{rendered}");
    assert!(rendered.contains("//:extra_leaf"), "{rendered}");
    assert!(!rendered.contains("skipped"), "{rendered}");
}

#[test]
fn aspect_exec_groups_rule_exec_groups_and_exec_transitions_are_isolated() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
AspectReport = provider(fields = ["text"])
ToolPlat = provider(fields = ["plat", "copt"])

def _tc_impl(ctx):
    return [
        platform_common.ToolchainInfo(tag = ctx.attr.tag),
        platform_common.TemplateVariableInfo({ctx.attr.var_key: ctx.attr.tag}),
    ]

tag_tc = rule(
    implementation = _tc_impl,
    attrs = {
        "tag": attr.string(),
        "var_key": attr.string(),
    },
)

def _patch_impl(settings, attr):
    return {"//command_line_option:copt": ["-DASP_COMPOSED"]}

asp_patch = transition(
    implementation = _patch_impl,
    inputs = [],
    outputs = ["//command_line_option:copt"],
)

def _leaf_impl(ctx):
    return [ToolPlat(
        plat = str(ctx.fragments.platform.platform),
        copt = ",".join(ctx.fragments.cpp.copts),
    )]

tool_leaf = rule(
    implementation = _leaf_impl,
    fragments = ["platform", "cpp"],
)

def _probe_aspect_impl(target, ctx):
    out = ctx.actions.declare_file(target.label.name + ".aspect_report")
    lines = [
        "asp_has_asp_eg=" + str("asp_eg" in ctx.exec_groups),
        "asp_has_asp_copy=" + str("asp_copy" in ctx.exec_groups),
        "asp_has_parent=" + str("parent_only" in ctx.exec_groups),
        "asp_has_child=" + str("child_only" in ctx.exec_groups),
        "asp_eg_plat=" + str(ctx.exec_groups["asp_eg"].exec_platform),
        "asp_eg_tc=" + ctx.exec_groups["asp_eg"].toolchains["//:tt_asp_eg"].tag,
        "asp_copy_plat=" + str(ctx.exec_groups["asp_copy"].exec_platform),
        "asp_default_tc=" + ctx.toolchains["//:tt_asp_default"].tag,
        "asp_var=" + ctx.var.get("ASP_VAR", "missing") + "|" + ctx.var.get("PARENT_VAR", "none"),
        "rule_has_child=" + str("child_only" in ctx.rule.exec_groups),
        "rule_has_parent=" + str("parent_only" in ctx.rule.exec_groups),
        "rule_has_asp=" + str("asp_eg" in ctx.rule.exec_groups),
        "rule_child_plat=" + str(ctx.rule.exec_groups["child_only"].exec_platform),
        "rule_child_eg_tc=" + ctx.rule.exec_groups["child_only"].toolchains["//:tt_child_eg"].tag,
        "rule_default_tc=" + ctx.rule.toolchains["//:tt_child_default"].tag,
        "rule_var=" + ctx.rule.var.get("CHILD_VAR", "missing") + "|" + ctx.rule.var.get("PARENT_VAR", "none"),
        "tool_default=" + ctx.attr._tool_default[ToolPlat].plat,
        "tool_eg=" + ctx.attr._tool_eg[ToolPlat].plat,
        "tool_composed=" + ctx.attr._tool_composed[0][ToolPlat].plat + "|" + ctx.attr._tool_composed[0][ToolPlat].copt,
    ]
    text = "\n".join(lines)
    ctx.actions.write(out, text)
    return [
        AspectReport(text = text),
        OutputGroupInfo(report = depset([out])),
    ]

probe_aspect = aspect(
    implementation = _probe_aspect_impl,
    toolchains = ["//:tt_asp_default"],
    exec_groups = {
        "asp_eg": exec_group(toolchains = ["//:tt_asp_eg"]),
        "asp_copy": exec_group(copy_from_rule = True),
    },
    attrs = {
        "_tool_default": attr.label(
            default = "//:leaf",
            cfg = config.exec(),
        ),
        "_tool_eg": attr.label(
            default = "//:leaf",
            cfg = config.exec(exec_group = "asp_eg"),
        ),
        "_tool_composed": attr.label(
            default = "//:leaf",
            cfg = config.exec(exec_group = "asp_eg").and_then(asp_patch),
        ),
    },
)

def _child_impl(ctx):
    return []

child_rule = rule(
    implementation = _child_impl,
    toolchains = ["//:tt_child_default"],
    exec_groups = {
        "child_only": exec_group(toolchains = ["//:tt_child_eg"]),
    },
)

def _parent_impl(ctx):
    out = ctx.actions.declare_file("parent_report.txt")
    ctx.actions.write(out, ctx.attr.dep[AspectReport].text)
    return [DefaultInfo(files = depset([out]))]

parent_rule = rule(
    implementation = _parent_impl,
    toolchains = ["//:tt_parent"],
    exec_groups = {
        "parent_only": exec_group(toolchains = ["//:tt_parent"]),
    },
    attrs = {
        "dep": attr.label(aspects = [probe_aspect]),
    },
)
"#,
        ),
        (
            "BUILD",
            r#"
load(":defs.bzl", "child_rule", "parent_rule", "tag_tc", "tool_leaf")

constraint_setting(name = "role")
constraint_value(name = "c_parent", constraint_setting = ":role")
constraint_value(name = "c_child_default", constraint_setting = ":role")
constraint_value(name = "c_child_eg", constraint_setting = ":role")
constraint_value(name = "c_asp_default", constraint_setting = ":role")
constraint_value(name = "c_asp_eg", constraint_setting = ":role")

platform(name = "ep_parent", constraint_values = [":c_parent"])
platform(name = "ep_child_default", constraint_values = [":c_child_default"])
platform(name = "ep_child_eg", constraint_values = [":c_child_eg"])
platform(name = "ep_asp_default", constraint_values = [":c_asp_default"])
platform(name = "ep_asp_eg", constraint_values = [":c_asp_eg"])

toolchain_type(name = "tt_parent")
toolchain_type(name = "tt_child_default")
toolchain_type(name = "tt_child_eg")
toolchain_type(name = "tt_asp_default")
toolchain_type(name = "tt_asp_eg")

tag_tc(name = "tc_parent_impl", tag = "parent_tc", var_key = "PARENT_VAR")
tag_tc(name = "tc_child_default_impl", tag = "child_default_tc", var_key = "CHILD_VAR")
tag_tc(name = "tc_child_eg_impl", tag = "child_eg_tc", var_key = "CHILD_EG_VAR")
tag_tc(name = "tc_asp_default_impl", tag = "asp_default_tc", var_key = "ASP_VAR")
tag_tc(name = "tc_asp_eg_impl", tag = "asp_eg_tc", var_key = "ASP_EG_VAR")

toolchain(
    name = "tc_parent",
    toolchain_type = ":tt_parent",
    toolchain = ":tc_parent_impl",
    exec_compatible_with = [":c_parent"],
)
toolchain(
    name = "tc_child_default",
    toolchain_type = ":tt_child_default",
    toolchain = ":tc_child_default_impl",
    exec_compatible_with = [":c_child_default"],
)
toolchain(
    name = "tc_child_eg",
    toolchain_type = ":tt_child_eg",
    toolchain = ":tc_child_eg_impl",
    exec_compatible_with = [":c_child_eg"],
)
toolchain(
    name = "tc_asp_default",
    toolchain_type = ":tt_asp_default",
    toolchain = ":tc_asp_default_impl",
    exec_compatible_with = [":c_asp_default"],
)
toolchain(
    name = "tc_asp_eg",
    toolchain_type = ":tt_asp_eg",
    toolchain = ":tc_asp_eg_impl",
    exec_compatible_with = [":c_asp_eg"],
)

tool_leaf(name = "leaf")
child_rule(name = "child")
parent_rule(name = "parent", dep = ":child")
"#,
        ),
    ]);

    let make_acfg = || {
        let mut acfg = AnalysisConfig::new();
        acfg.toolchain_patterns = vec![
            "//:tc_parent".to_string(),
            "//:tc_child_default".to_string(),
            "//:tc_child_eg".to_string(),
            "//:tc_asp_default".to_string(),
            "//:tc_asp_eg".to_string(),
        ];
        acfg.execution_platform_patterns = vec![
            "//:ep_parent".to_string(),
            "//:ep_child_default".to_string(),
            "//:ep_child_eg".to_string(),
            "//:ep_asp_default".to_string(),
            "//:ep_asp_eg".to_string(),
        ];
        acfg
    };

    let expected_report = concat!(
        "asp_has_asp_eg=True\n",
        "asp_has_asp_copy=True\n",
        "asp_has_parent=False\n",
        "asp_has_child=False\n",
        "asp_eg_plat=//:ep_asp_eg\n",
        "asp_eg_tc=asp_eg_tc\n",
        "asp_copy_plat=//:ep_asp_default\n",
        "asp_default_tc=asp_default_tc\n",
        "asp_var=asp_default_tc|none\n",
        "rule_has_child=True\n",
        "rule_has_parent=False\n",
        "rule_has_asp=False\n",
        "rule_child_plat=//:ep_child_eg\n",
        "rule_child_eg_tc=child_eg_tc\n",
        "rule_default_tc=child_default_tc\n",
        "rule_var=child_default_tc|none\n",
        "tool_default=@@//:ep_asp_default\n",
        "tool_eg=@@//:ep_asp_eg\n",
        "tool_composed=@@//:ep_asp_eg|-DASP_COMPOSED",
    );

    // 1. Propagated aspect via `parent_rule.dep`: neither `ctx.exec_groups` nor `ctx.rule.*`
    //    nor aspect `config.exec(...)` attributes leak `parent_rule`'s `parent_only` / `ep_parent`.
    let (r, cfg) = ws.resolver_with(
        BuildConfigurationKey::target("k8", "fastbuild"),
        make_acfg(),
    );
    let ct_parent = r
        .analyze(&Label::parse_canonical("//:parent").unwrap(), &cfg)
        .unwrap();
    let ActionKind::FileWrite { content, .. } = &ct_parent.typed_actions[0].kind else {
        panic!("expected FileWrite");
    };
    assert_eq!(
        String::from_utf8(content.render()).unwrap(),
        expected_report
    );

    // 2. Top-level aspect via `analyze_with_aspects` (where caller inputs are empty) resolves
    //    identical `ctx.exec_groups`, `ctx.rule.exec_groups`, and `config.exec(...)` platforms.
    let (r_top, cfg_top) = ws.resolver_with(
        BuildConfigurationKey::target("k8", "fastbuild"),
        make_acfg(),
    );
    let asp = r_top
        .loader()
        .load_bzl_export(
            &Label::parse_canonical("//:defs.bzl").unwrap(),
            "probe_aspect",
        )
        .unwrap();
    let ct_top = r_top
        .analyze_with_aspects(
            &Label::parse_canonical("//:child").unwrap(),
            &cfg_top,
            std::slice::from_ref(&asp),
            &Default::default(),
        )
        .unwrap();
    let ActionKind::FileWrite {
        content: top_content,
        ..
    } = &ct_top.typed_actions.last().unwrap().kind
    else {
        panic!("expected FileWrite");
    };
    assert_eq!(
        String::from_utf8(top_content.render()).unwrap(),
        expected_report
    );

    // 3. Aspect attribute referencing a target/parent exec group not declared on the aspect fails.
    let bad_asp_ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
leaf = rule(implementation = lambda ctx: [])
bad_aspect = aspect(
    implementation = lambda target, ctx: [],
    attrs = {
        "_bad": attr.label(
            default = "//:leaf",
            cfg = config.exec(exec_group = "parent_or_target_group"),
        ),
    },
)
child = rule(
    implementation = lambda ctx: [],
    exec_groups = {"parent_or_target_group": exec_group()},
)
parent = rule(
    implementation = lambda ctx: [],
    exec_groups = {"parent_or_target_group": exec_group()},
    attrs = {"dep": attr.label(aspects = [bad_aspect])},
)
"#,
        ),
        (
            "BUILD",
            "load(\":defs.bzl\", \"child\", \"leaf\", \"parent\")\nleaf(name = \"leaf\")\nchild(name = \"c\")\nparent(name = \"p\", dep = \":c\")\n",
        ),
    ]);
    let err = bad_asp_ws.analyze("//:p").unwrap_err();
    assert!(
        err.contains(
            "Attr '_bad' declares a transition for non-existent exec group 'parent_or_target_group'"
        ),
        "expected missing aspect exec_group error, got: {err}"
    );

    // 4. Invalid exec group name on `aspect(exec_groups = ...)` is rejected at definition time.
    let invalid_name_ws = Ws::new(&[
        (
            "defs.bzl",
            "bad = aspect(implementation = lambda t, ctx: [], exec_groups = {\"bad name\": exec_group()})\n",
        ),
        ("BUILD", "load(\":defs.bzl\", \"bad\")\n"),
    ]);
    let err = invalid_name_ws.analyze("//:missing").unwrap_err();
    assert!(
        err.contains("Exec group name 'bad name' is not a valid name"),
        "expected invalid exec group name error, got: {err}"
    );
}

#[test]
fn analysis_test_expect_failure_with_aspect_and_mandatory_dep_providers() {
    let ws = Ws::new(&[
        (
            "defs.bzl",
            r#"
MyInfo = provider(fields = ["val"])
ActionsInfo = provider(fields = ["actions"])

def _bad_dep_impl(ctx):
    fail("Non-deferred itest_service cannot depend on deferred itest_service")

bad_dep = rule(implementation = _bad_dep_impl)

def _no_provider_impl(ctx):
    return [DefaultInfo()]

no_provider = rule(implementation = _no_provider_impl)

def _mid_impl(ctx):
    return [MyInfo(val = ctx.attr.dep[MyInfo].val)]

mid_rule = rule(
    implementation = _mid_impl,
    attrs = {"dep": attr.label(providers = [MyInfo], mandatory = True)},
)

def _action_retrieving_aspect_impl(target, ctx):
    if ctx.rule.attr.dep:
        pass
    return [ActionsInfo(actions = target.actions)]

_action_retrieving_aspect = aspect(
    implementation = _action_retrieving_aspect_impl,
    attr_aspects = ["*"],
)

def _failure_test_impl(ctx):
    tut = ctx.attr.target_under_test[0]
    ok = AnalysisFailureInfo in tut
    causes = tut[AnalysisFailureInfo].causes.to_list() if ok else []
    msg = causes[0].message if len(causes) == 1 else "unexpected causes: " + str(len(causes))
    matched = ok and "Non-deferred itest_service cannot depend on deferred itest_service" in msg
    return [AnalysisTestResultInfo(success = matched, message = msg)]

failure_test = rule(
    implementation = _failure_test_impl,
    analysis_test = True,
    attrs = {
        "target_under_test": attr.label(
            cfg = analysis_test_transition(
                settings = {"//command_line_option:allow_analysis_failures": "true"},
            ),
            aspects = [_action_retrieving_aspect],
        ),
    },
)
"#,
        ),
        (
            "BUILD",
            r#"
load(":defs.bzl", "bad_dep", "no_provider", "mid_rule", "failure_test")
bad_dep(name = "deferred_fail")
no_provider(name = "missing_p")
mid_rule(name = "depends_on_failing", dep = ":deferred_fail")
mid_rule(name = "depends_on_missing", dep = ":missing_p")
failure_test(name = "test_direct_fail", target_under_test = ":deferred_fail")
failure_test(name = "test_transitive_fail", target_under_test = ":depends_on_failing")
"#,
        ),
    ]);

    // Both direct failure and transitive failure through mandatory provider attr must succeed
    // with the aspect attached and preserve the original failure cause message.
    for test_target in ["//:test_direct_fail", "//:test_transitive_fail"] {
        let ct = ws.analyze(test_target).unwrap();
        let ActionKind::FileWrite { content, .. } = &ct.typed_actions[0].kind else {
            panic!("expected FileWrite script for {test_target}");
        };
        let script = String::from_utf8(content.render()).unwrap();
        assert!(
            script.contains(if cfg!(windows) { "exit /b 0" } else { "exit 0" }),
            "{test_target}:\n{script}"
        );
    }

    // Without allow_analysis_failures, mandatory provider validation still rejects missing providers.
    let err = ws.analyze("//:depends_on_missing").unwrap_err();
    assert!(
        err.contains("does not have mandatory providers: 'MyInfo'"),
        "{err}"
    );
}
