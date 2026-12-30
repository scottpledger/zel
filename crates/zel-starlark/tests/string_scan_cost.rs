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
        r#"String("[5, 5, 5, 3, True, True]")"#
    );
    assert_eq!(format!("{:?}", c.globals["b"]), "Int(2)");
}

#[test]
fn strings_are_utf8_byte_strings_like_bazel() {
    let c = run(r#"
s = "aé😀b"
r = repr([len("é"), len("😀"), len(s), s.find("b"), s.rfind("é"), s[1:3] == "é", len(s[1:]), s[0], s[-1], s.count("b"), s.endswith("b", 7)])
"#);
    assert_eq!(
        format!("{:?}", c.globals["r"]),
        r#"String("[2, 4, 8, 7, 1, True, 7, \"a\", \"b\", 1, True]")"#
    );
}

#[test]
fn find_and_slice_loop_over_a_large_non_ascii_string() {
    let c = run(r#"
text = ("é" * 2000 + "<a href>\n") * 1000
n = 0
cursor = 0
for _ in range(200000):
    a = text.find("<a ", cursor)
    if a < 0:
        break
    b = text.find(">", a)
    n += len(text[a:b])
    cursor = b + 1
"#);
    assert_eq!(format!("{:?}", c.globals["n"]), "Int(7000)");
}

#[test]
fn ord_of_a_split_byte_and_len_agree_with_offsets() {
    let c = run(r#"
s = "é"
r = repr([ord(s[0]), ord(s[1]), len(s[0]), len(s)])
"#);
    // The split bytes are 0xC3 and 0xA9; `len` is the UTF-8 byte length of the stored string.
    let r = format!("{:?}", c.globals["r"]);
    assert!(r.starts_with(r#"String("[195, 169, "#), "got {r}");
}

#[test]
fn find_with_a_range_inside_one_multibyte_character_does_not_panic() {
    let c = run(r#"
r = repr(["€".find("x", 1, 2), "😀".rfind("x", 1, 3), "€a".find("a", 1), "€a".find("a", 2, 3), "😀".find("x", 2)])
"#);
    assert_eq!(
        format!("{:?}", c.globals["r"]),
        r#"String("[-1, -1, 3, -1, -1]")"#
    );
}
