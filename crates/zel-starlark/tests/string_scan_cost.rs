use zel_starlark::EvalContext;

fn run(src: &str) -> EvalContext {
    let mut c = EvalContext::default();
    c.eval_str(src).unwrap();
    c
}

/// Scanning a large string with `find` and slicing must not re-encode the whole string on
/// every call (a hand-written parser over a big requirements/lock file did that quadratically).
#[test]
fn scanning_a_large_ascii_string_by_find_and_slice() {
    let c = run(r#"
text = "abc=1\n" * 60000
pos = 0
n = 0
total = 0
for _ in range(60000):
    nl = text.find("\n", pos)
    if nl < 0:
        break
    line = text[pos:nl]
    total += len(line)
    n += 1
    pos = nl + 1
"#);
    assert_eq!(format!("{:?}", c.globals["n"]), "Int(60000)");
    assert_eq!(format!("{:?}", c.globals["total"]), "Int(300000)");
}

#[test]
fn ascii_and_non_ascii_slices_follow_utf16_offsets() {
    let c = run(r#"
h = "hello"
a = [h[1:4], h[-3:], h[::2], h[::-1], h[3:1], h[:100], h[-100:2], h[4:0:-2]]
s = "aé😀b"
b = [s[1:2], s[3:], s[-1:], s[:2]]
ra = repr(a)
rb = repr(b)
"#);
    assert_eq!(
        format!("{:?}", c.globals["ra"]),
        r#"String("[\"ell\", \"llo\", \"hlo\", \"olleh\", \"\", \"hello\", \"he\", \"ol\"]")"#
    );
    assert_eq!(
        format!("{:?}", c.globals["rb"]),
        "String(\"[\\\"é\\\", \\\"\u{fffd}b\\\", \\\"b\\\", \\\"aé\\\"]\")"
    );
}
