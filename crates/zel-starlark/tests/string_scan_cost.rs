use zel_starlark::EvalContext;

fn run(src: &str) -> EvalContext {
    let mut c = EvalContext::default();
    c.eval_str(src).unwrap();
    c
}
/// `s.find(...)` on a variable must not copy the string: scanning a multi-megabyte string
/// line by line used to clone it for every call.
#[test]
fn find_loop_over_a_multi_megabyte_string() {
    let c = run(r#"
text = "abcdefgh=1\n" * 100000
pos = 0
n = 0
for _ in range(100000):
    nl = text.find("\n", pos)
    if nl < 0:
        break
    n += 1
    pos = nl + 1
    if text.startswith("abc", pos) == False and pos < len(text):
        fail("unexpected")
"#);
    assert_eq!(format!("{:?}", c.globals["n"]), "Int(100000)");
}

#[test]
fn string_methods_on_variables_keep_their_semantics() {
    let c = run(r#"
s = "héllo wörld"
a = [s.find("o"), s.find("o", 5), s.rfind("o"), s.count("l"), s.startswith("hé"), s.endswith("ld")]
t = "abc"
def f(x):
    return x.find("c")
b = f(t)
r = repr(a)
"#);
    assert_eq!(
        format!("{:?}", c.globals["r"]),
        r#"String("[4, -1, 4, 3, True, True]")"#
    );
    assert_eq!(format!("{:?}", c.globals["b"]), "Int(2)");
}
