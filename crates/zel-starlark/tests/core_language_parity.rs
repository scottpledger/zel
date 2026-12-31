#![allow(clippy::field_reassign_with_default)]

use std::collections::BTreeMap;
use std::sync::Arc;
use zel_starlark::{
    dotted_version_cmp, parse_dotted_version, start_cpu_profile, stop_cpu_profile, EvalContext,
    Location, StarlarkError, Value,
};

fn eval_ok(src: &str) -> EvalContext {
    let mut ctx = EvalContext::default();
    ctx.strict_names = true;
    ctx.globals.insert(
        "struct".to_string(),
        Value::BuiltinFunction("struct".into()),
    );
    ctx.eval_str(src)
        .expect("expected Starlark eval to succeed");
    ctx
}

fn eval_err(src: &str) -> String {
    let mut ctx = EvalContext::default();
    ctx.strict_names = true;
    ctx.globals.insert(
        "struct".to_string(),
        Value::BuiltinFunction("struct".into()),
    );
    ctx.eval_str(src)
        .expect_err("expected Starlark eval error")
        .0
}

#[test]
fn native_provider_defaults_and_test_environment_identity() {
    let mut ctx = EvalContext::default();
    ctx.globals.insert(
        "DefaultInfo".into(),
        Value::Provider {
            name: "DefaultInfo".into(),
        },
    );
    ctx.globals.insert(
        "TestEnvironment".into(),
        Value::Provider {
            name: "TestEnvironment".into(),
        },
    );
    ctx.eval_str(
        r#"
empty = DefaultInfo()
explicit = DefaultInfo(files = None, data_runfiles = None, default_runfiles = None)
a = empty.files
b = empty.files_to_run
c = empty.data_runfiles
d = empty.default_runfiles
e = explicit.files
env = TestEnvironment({"FOO": "bar"})
"#,
    )
    .unwrap();
    for name in ["a", "b", "c", "d", "e"] {
        assert_eq!(ctx.globals.get(name), Some(&Value::None), "{name}");
    }
    assert!(
        matches!(ctx.globals.get("env"), Some(Value::ProviderInstance { provider_name, .. }) if provider_name == "RunEnvironmentInfo")
    );
}

#[test]
fn non_associative_comparisons_rejected_unless_parenthesized() {
    let err = eval_err("x = 1 < 2 < 3");
    assert!(err.contains("not associative"), "got: {err}");
    let ctx = eval_ok("x = (1 < 2) == True\ny = (1 < 2) and (2 < 3)");
    assert_eq!(ctx.globals.get("x"), Some(&Value::Bool(true)));
    assert_eq!(ctx.globals.get("y"), Some(&Value::Bool(true)));
}

#[test]
fn string_concat_constant_folding_and_utf8_byte_indexing_slicing() {
    let ctx = eval_ok(
        r#"
s = "a" + "b" + "c"
emoji = "😀"
n = len(emoji)
elems = emoji.elems()
sub = ("x" + emoji + "y")[1:5]
pos = ("a" + emoji + "z").find("z")
h = hash(emoji)
t = "a1b_c".title()
"#,
    );
    assert_eq!(ctx.globals.get("s"), Some(&Value::String("abc".into())));
    assert_eq!(
        ctx.globals.get("n"),
        Some(&Value::Int(zel_starlark::BigInt::from_i64(4)))
    );
    assert_eq!(ctx.globals.get("sub"), Some(&Value::String("😀".into())));
    assert_eq!(
        ctx.globals.get("pos"),
        Some(&Value::Int(zel_starlark::BigInt::from_i64(5)))
    );
    assert_eq!(ctx.globals.get("t"), Some(&Value::String("A1B_C".into())));
    assert!(eval_err(r#""abc".index("z")"#).contains("substring not found"));
    assert!(eval_err(r#""abc".startswith(("a", 1))"#).contains("at index 1 of sub"));
    assert!(eval_err(r#""abc".replace("a", "b", maxsplit = 1)"#).contains("unexpected keyword"));
}

#[test]
fn strings_are_not_iterable_in_loops_or_collection_builtins() {
    assert!(eval_err("x = list('abc')").contains("want 'iterable'"));
    assert!(eval_err("x = tuple('abc')").contains("want 'iterable'"));
    assert!(eval_err("x = set('abc')").contains("want 'iterable'"));
    assert!(eval_err("for c in 'abc':\n    pass").contains("not iterable"));
    assert!(eval_err("x = reversed({1: 2})").contains("want 'sequence'"));
}

#[test]
fn nested_unpacking_targets_and_toplevel_redeclaration() {
    let ctx = eval_ok(
        r#"
arr = [0, 0]
d = {}
[arr[0], d["k"]] = [10, 20]
(single,) = [99]
for arr[1] in [42]:
    pass
"#,
    );
    assert_eq!(
        ctx.globals.get("single"),
        Some(&Value::Int(zel_starlark::BigInt::from_i64(99)))
    );
    let mut bzl = EvalContext::default();
    bzl.file_name = "pkg/defs.bzl".to_string();
    let err = bzl.eval_str("a, a = 1, 2").unwrap_err().0;
    assert!(err.contains("redeclared at top level"), "got: {err}");
}

#[test]
fn private_symbol_load_rejected_outside_builtins() {
    let mut bzl = EvalContext::default();
    bzl.file_name = "pkg/defs.bzl".to_string();
    bzl.static_names = true;
    let errs = bzl
        .eval_file_checked(r#"load("//pkg:helper.bzl", "_secret")"#, None)
        .unwrap_err();
    assert!(
        errs.iter()
            .any(|e| e.contains("symbol '_secret' is private")),
        "got: {errs:?}"
    );
}

#[test]
fn range_sequence_equality_slicing_and_lazy_all_any() {
    let ctx = eval_ok(
        r#"
eq1 = range(0, 4, 2) == range(0, 3, 2)
eq2 = range(5, 0) == range(10, 10)
sl = range(0, 10, 2)[1:4]
t = type(sl)
sl_list = list(sl)
a = any(range(1000000000))
b = all(range(1, 100))
c = all(range(0, 1000000000))
"#,
    );
    assert_eq!(ctx.globals.get("eq1"), Some(&Value::Bool(true)));
    assert_eq!(ctx.globals.get("eq2"), Some(&Value::Bool(true)));
    assert_eq!(ctx.globals.get("t"), Some(&Value::String("range".into())));
    assert_eq!(ctx.globals.get("a"), Some(&Value::Bool(true)));
    assert_eq!(ctx.globals.get("b"), Some(&Value::Bool(true)));
    assert_eq!(ctx.globals.get("c"), Some(&Value::Bool(false)));
}

#[test]
fn dict_list_set_parity_and_unhashable_key_errors() {
    let ctx = eval_ok(
        r#"
d = dict(set([("a", 1), ("b", 2)]), c = 3)
first = d.popitem()
s = set([10, 20, 30])
sp = s.pop()
def fn_key():
    return 1
hs = {fn_key: "ok"}[fn_key]
g = getattr(struct(a = 1), "missing", None)
s_sorted = sorted([3, 1, 2], lambda x: -x, False)
"#,
    );
    assert_eq!(
        ctx.globals.get("sp"),
        Some(&Value::Int(zel_starlark::BigInt::from_i64(10)))
    );
    assert_eq!(ctx.globals.get("hs"), Some(&Value::String("ok".into())));
    assert_eq!(ctx.globals.get("g"), Some(&Value::None));
    assert!(eval_err("x = {}[[1]]").contains("unhashable"));
    assert!(eval_err("x = [1] in {}").contains("unhashable"));
    assert!(eval_err("x = [1] in set()").contains("unhashable"));
    assert!(eval_err("{}.popitem()").contains("popitem: empty dictionary"));
}

#[test]
fn percent_formatting_twos_complement_and_float_specifiers() {
    let ctx = eval_ok(
        r#"
hx = "%x %X %o" % (-1, -16, -8)
fl = "%f %e %E %g" % (3.5, 0.1, 1200.0, 2.5)
"#,
    );
    assert_eq!(
        ctx.globals.get("hx"),
        Some(&Value::String("ffffffff FFFFFFF0 37777777770".into()))
    );
    assert_eq!(
        ctx.globals.get("fl"),
        Some(&Value::String(
            "3.500000 1.000000e-01 1.200000E+03 2.5".into()
        ))
    );
    assert!(eval_err("x = 1.0 / 0.0").contains("division by zero"));
    assert!(eval_err("x = 1 % 0.0").contains("modulo by zero"));
    assert!(eval_err("x = int(float('inf'))").contains("can't convert float +inf to int"));
    assert!(eval_err("x = '%d' % float('inf')").contains("can't convert float +inf to int"));
    assert!(eval_err("x = int(' 10 ')").contains("invalid base-10 literal"));
    assert!(eval_err("x = int('010', 0)").contains("cannot infer base"));
}

#[test]
fn call_evaluation_order_and_kwargs_insertion_order() {
    let ctx = eval_ok(
        r#"
order = []
def rec(tag, val):
    order.append(tag)
    return val

def target(a, b = 0, **kw):
    return list(kw.keys())

keys = target(
    rec("pos", 1),
    z = rec("kw_z", 2),
    *rec("star", []),
    **rec("dstar", {"m": 3, "c": 4}),
)
"#,
    );
    assert_eq!(
        ctx.globals.get("order").unwrap().repr(),
        r#"["pos", "kw_z", "star", "dstar"]"#
    );
    assert_eq!(
        ctx.globals.get("keys").unwrap().repr(),
        r#"["z", "m", "c"]"#
    );
}

#[test]
fn json_validation_and_dotted_version_semantics() {
    let ctx = eval_ok(
        r#"
fallback = json.decode("{bad", None)
ind = json.indent('{"a":1}', prefix = "", indent = "  ")
"#,
    );
    assert_eq!(ctx.globals.get("fallback"), Some(&Value::None));
    assert!(eval_err("json.indent('{bad')").contains("JSON"));

    assert!(parse_dotted_version("1.2beta3").is_ok());
    assert!(parse_dotted_version("").is_err());
    assert!(parse_dotted_version(".1").is_err());
    assert!(parse_dotted_version("1..2").is_err());
    assert_eq!(
        dotted_version_cmp("1.2", "1.2.0"),
        std::cmp::Ordering::Equal
    );
    assert_eq!(
        dotted_version_cmp("10.10.simulator", "10.10"),
        std::cmp::Ordering::Equal
    );
    assert_eq!(
        dotted_version_cmp("1.2beta2", "1.2beta10"),
        std::cmp::Ordering::Less
    );
    assert_eq!(
        dotted_version_cmp("1.2alpha", "1.2"),
        std::cmp::Ordering::Less
    );
    let dv1 = Value::Host("dotted_version".into(), "1.2".into());
    let dv2 = Value::Host("dotted_version".into(), "1.2.0".into());
    assert_eq!(dv1, dv2);
}

#[test]
fn step_limit_doc_comments_raw_bytes_and_cpu_profiler() {
    let mut ctx = EvalContext::default();
    ctx.thread.step_limit = 20;
    let err = ctx
        .eval_str("x = 0\nfor i in range(100):\n    x += i\n")
        .unwrap_err()
        .0;
    assert!(err.contains("too many steps"), "got: {err}");

    let mut doc_ctx = EvalContext::default();
    doc_ctx.file_name = "pkg/doc.bzl".to_string();
    doc_ctx
        .eval_str("# Leading module doc\n\n#: Doc for MY_CONST\n#: second line\nMY_CONST = 1\n")
        .unwrap();
    let docs = doc_ctx.module_env.doc_comments.lock().unwrap();
    let my_doc = docs
        .iter()
        .find(|(k, _)| k == "MY_CONST")
        .expect("doc comment for MY_CONST");
    assert_eq!(my_doc.1.text(), "Doc for MY_CONST\nsecond line");

    let mut byte_ctx = EvalContext::default();
    byte_ctx.file_name = "pkg/latin1.bzl".to_string();
    byte_ctx
        .eval_bytes_checked(b"RAW = \"\xff\"\nN = len(RAW)\n", None)
        .unwrap();
    // A non-UTF-8 source file is decoded as Latin-1, so `\xff` is U+00FF: two UTF-8 bytes.
    assert_eq!(
        byte_ctx.globals.get("N"),
        Some(&Value::Int(zel_starlark::BigInt::from_i64(2)))
    );

    assert_eq!(Location::builtin().to_string(), "<builtin>");
    assert_eq!(Location::from_file("pkg/BUILD").to_string(), "pkg/BUILD");

    let tmp = std::env::temp_dir().join("zel_starlark_profile_test.pprof.gz");
    assert!(start_cpu_profile(&tmp, std::time::Duration::ZERO));
    let _ = eval_ok("acc = 0\nfor i in range(20):\n    acc += i\n");
    stop_cpu_profile().unwrap();
    let gz = std::fs::read(&tmp).unwrap();
    let _ = std::fs::remove_file(&tmp);
    assert!(gz.len() > 20 && gz[0] == 0x1f && gz[1] == 0x8b);

    let mut hook_ctx = EvalContext::default();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_cl = Arc::clone(&seen);
    hook_ctx.post_assign_hook = Some(Arc::new(
        move |_ctx, name: &str, _val: &Value| -> Result<(), StarlarkError> {
            seen_cl.lock().unwrap().push(name.to_string());
            Ok(())
        },
    ));
    hook_ctx
        .eval_str("A = 1\nif True:\n    B = 2\nC = 3\n")
        .unwrap();
    assert_eq!(
        &*seen.lock().unwrap(),
        &vec!["A".to_string(), "C".to_string()]
    );
    let _ = BTreeMap::<String, Value>::new();
}

#[test]
fn find_family_offsets_are_utf8_bytes_and_scale_linearly() {
    let ctx = eval_ok(
        r#"
e = "😀"
a = "abcabc"
u = "x" + e + "yz" + e + "yz"
r = [
    a.find("c"), a.find("c", 3), a.find("c", -2), a.find("c", 0, 2), a.find("", 6), a.find("", 7),
    a.rfind("a"), a.rfind("a", 0, 3), a.rfind(""), a.index("b", 2), a.rindex("b", 0, 4),
    u.find("y"), u.find("y", 4), u.rfind("y"), u.rfind("y", 0, 4), u.find(e, 2), u.find("yz", -4),
    u.rfind(e), u.index("z", 6),
    u.find("", 2), u.rfind("", 0, 2), u.find("", 9),
]
# A scan over a large (non-ASCII) string must not re-encode the whole string per call.
big = ("é" * 1000 + "\n") * 200
count = 0
pos = 0
for _ in range(100000):
    i = big.find("\n", pos)
    if i < 0:
        break
    count += 1
    pos = i + 1
"#,
    );
    let ints = |name: &str| -> Vec<i64> {
        let Some(Value::List(l)) = ctx.globals.get(name) else {
            panic!("{name} is not a list")
        };
        l.lock()
            .unwrap()
            .elements
            .iter()
            .map(|v| match v {
                Value::Int(i) => i.to_i64().unwrap(),
                other => panic!("{other:?}"),
            })
            .collect()
    };
    assert_eq!(
        ints("r"),
        vec![2, 5, 5, -1, 6, 6, 3, 0, 6, 4, 1, 5, 5, 11, -1, 7, 11, 7, 6, 2, 2, 9]
    );
    assert_eq!(
        ctx.globals.get("count"),
        Some(&Value::Int(zel_starlark::BigInt::from_i64(200)))
    );
}

#[test]
fn string_elems_yield_utf8_bytes_so_ord_stays_below_256() {
    let ctx = eval_ok("b = [ord(c) for c in '\u{2013}a'.elems()]\n");
    let Some(Value::List(l)) = ctx.globals.get("b") else {
        panic!("b is not a list");
    };
    let got: Vec<String> = l
        .lock()
        .unwrap()
        .elements
        .iter()
        .map(|v| format!("{v:?}"))
        .collect();
    assert_eq!(got, ["Int(226)", "Int(128)", "Int(147)", "Int(97)"]);
}

#[test]
fn string_elems_map_raw_byte_markers_to_the_original_byte() {
    let ctx = eval_ok("b = [ord(c) for c in '\u{f7ff}a'.elems()]\n");
    let Some(Value::List(l)) = ctx.globals.get("b") else {
        panic!("b is not a list");
    };
    let got: Vec<String> = l
        .lock()
        .unwrap()
        .elements
        .iter()
        .map(|v| format!("{v:?}"))
        .collect();
    assert_eq!(got, ["Int(255)", "Int(97)"]);
}

#[test]
fn for_statement_accepts_unparenthesised_tuple_iterable() {
    let ctx = eval_ok(
        "out = []\nfor key in \"GONOPROXY\", \"GONOSUMDB\":\n    out.append(key)\nfor a, b in (1, 2), (3, 4):\n    out.append(a + b)\n",
    );
    assert!(format!("{:?}", ctx.globals.get("out").unwrap()).contains("GONOSUMDB"));
}
