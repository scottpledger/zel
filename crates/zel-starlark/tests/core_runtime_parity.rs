#![allow(clippy::field_reassign_with_default)]

//! Core runtime parity with Bazel: float/int overflow, json.decode, str.format,
//! recursion detection, fail()/print()/set flags, ASCII string rules, parser edges.

use zel_starlark::{EvalContext, StarlarkSemantics, Value};

fn ctx() -> EvalContext {
    let mut c = EvalContext::default();
    c.strict_names = true;
    c
}

fn ok(src: &str) {
    ctx()
        .eval_str(src)
        .unwrap_or_else(|e| panic!("{src}: {}", e.0));
}

fn err(src: &str) -> String {
    ctx().eval_str(src).expect_err(src).0
}

#[test]
fn float_rejects_invalid_strings_and_overflow() {
    for s in ["infinity", "1e309", "nan(1)", "0x10", "1_0", ""] {
        let e = err(&format!("x = float({s:?})\n"));
        assert!(
            e.contains("invalid float literal")
                || e.contains("floating-point number too large")
                || e.contains("empty string"),
            "{s}: {e}"
        );
    }
    ok("assert_ = float('inf') > 1e308 and float('-inf') < 0 and float('1e308') > 0\nx = float('NaN')\n");
    ok("assert_ = float('INF') > 1e308 and float('-Infinity') < 0 and float(' 1 ') == 1.0\nx = float('nAn')\n");
    ok("x = float('.5') + float('5.') + float('1E3') + float('-1e-2')\n");
}

#[test]
fn int_to_float_overflow_fails() {
    for e in [
        "float(B)",
        "B + 1.0",
        "1.0 - B",
        "1.0 * B",
        "B / 2",
        "1.5 // B",
        "1.5 % B",
        "'%f' % (B)",
    ] {
        let m = err(&format!(
            "B = 1 << 30\nB = B * B\nB = B * B\nB = B * B\nB = B * B\nB = B * B\nB = B * B\nx = {e}\n"
        ));
        assert!(m.contains("int too large to convert to float"), "{e}: {m}");
    }
    ok("B = 1 << 30\nB = B * B\nB = B * B\nB = B * B\nB = B * B\nx = float(B)\n");
}

#[test]
fn json_decode_rfc8259() {
    for bad in [
        "\\u00a01", "00", "0123", "-01", "5.", "5.e1", "-", "1e", "1e+", ".5",
    ] {
        let src = format!("x = json.decode('{bad}')\n");
        // Unicode escapes in Starlark source are not supported; use chr() for NBSP.
        if bad.starts_with("\\u") {
            let e = err("x = json.decode(chr(160) + '1')\n");
            assert!(!e.is_empty());
            continue;
        }
        assert!(!err(&src).is_empty(), "{bad}");
    }
    assert!(!err("x = json.decode('\"a' + chr(1) + '\"')\n").is_empty());
    assert!(!err("x = json.decode('\"a' + chr(10) + '\"')\n").is_empty());
    ok("x = json.decode(' \\t\\r\\n[1, -0.5e3, 0, -0, 1E+2, {\"a\": null}] ')\n");
    ok("x = json.decode('[' * 100 + ']' * 100)\n");
    let e = err("x = json.decode('[' * 5000 + ']' * 5000)\n");
    assert!(e.contains("nesting"), "{e}");
    let e = err("x = json.decode('{\"a\":' * 5000 + '1' + '}' * 5000)\n");
    assert!(e.contains("nesting"), "{e}");
}

#[test]
fn str_format_fields_and_indices() {
    ok("x = '{a b}'.format(**{'a b': 2})\n");
    for f in ["{a.b}", "{a[0]}", "{a,b}", "{a]}"] {
        let e = err(&format!("x = {f:?}.format(a = 1)\n"));
        assert!(e.contains("Invalid character"), "{f}: {e}");
    }
    let e = err("x = '{} {0}'.format(1)\n");
    assert!(e.contains("Cannot mix manual and automatic"), "{e}");
    // Mixing is reported before the negative index check.
    let e = err("x = '{} {-1}'.format(1)\n");
    assert!(e.contains("Cannot mix manual and automatic"), "{e}");
    let e = err("x = '{-1}'.format(1)\n");
    assert!(e.contains("No replacement found for index -1"), "{e}");
    // Beyond i32 the field is a (missing) named argument.
    let e = err("x = '{99999999999}'.format(1)\n");
    assert!(e.contains("Missing argument"), "{e}");
}

#[test]
fn recursion_is_keyed_by_function_definition() {
    let e = err(
        "def mk(box):\n  def inner(n):\n    if n == 0:\n      return 0\n    return box[0](n - 1)\n  return inner\nbox = [None]\na = mk(box)\nb = mk(box)\nbox[0] = b\nx = a(1)\n",
    );
    assert!(e.contains("called recursively"), "{e}");
    // Binding errors are reported before the recursion check.
    let e = err("def f(a):\n  return f()\nx = f(1)\n");
    assert!(e.contains("missing 1 required positional argument"), "{e}");
}

#[test]
fn fail_print_and_set_flags() {
    let e = err("fail('a', 'b', sep = '-', attr = 'x')\n");
    assert!(e.contains("Error in fail: attribute x:-a-b"), "{e}");
    let e = err("def f():\n  fail('boom', stack_trace = False)\nf()\n");
    assert!(!e.contains("Traceback"), "{e}");
    assert!(e.contains("Error in fail: boom"), "{e}");
    let e = err("def f():\n  fail('boom')\nf()\n");
    assert!(e.contains("Traceback"), "{e}");
    let mut c = ctx();
    c.semantics.force_starlark_stack_trace = true;
    let e = c
        .eval_str("def f():\n  fail('boom', stack_trace = False)\nf()\n")
        .unwrap_err()
        .0;
    assert!(e.contains("Traceback"), "{e}");
    let e = err("print('a', sep = 1)\n");
    assert!(e.contains("parameter 'sep'"), "{e}");

    let mut c = ctx();
    c.semantics = StarlarkSemantics {
        experimental_enable_starlark_set: false,
        ..StarlarkSemantics::default()
    };
    let e = c.eval_str("x = set([1])\n").unwrap_err().0;
    assert!(
        e.contains("Use of set() requires --experimental_enable_starlark_set"),
        "{e}"
    );
    ok("x = set([1])\n");
}

#[test]
fn string_ascii_rules_and_frozen_elems() {
    ok("x = 'ÀB'.lower()\nassert_ = x == 'Àb'\n");
    let mut c = ctx();
    c.eval_str("a = 'ÀÉ'.isalpha()\nb = 'Àb'.islower()\nc = 'ÀB'.isupper()\nd = 'Éa'.istitle()\ne = 'é'.upper()\n")
        .unwrap();
    let e = err("x = 'ab'.elems()\nx.append('c')\n");
    assert!(e.contains("frozen"), "{e}");
    ok("nb = chr(160)\nassert_ = (nb + 'x' + nb).strip() == nb + 'x' + nb\nassert2 = (chr(28) + 'x').strip() == 'x'\n");
}

#[test]
fn elems_of_non_ascii_string_yields_utf8_bytes_as_latin1_chars() {
    let mut c = ctx();
    c.eval_str("a = [c for c in 'a–'.elems()]\nn = len(a)\nlast = a[3]\n")
        .unwrap();
    assert_eq!(
        c.globals.get("n"),
        Some(&Value::Int(zel_starlark::BigInt::from_i64(4)))
    );
    assert_eq!(c.globals.get("last"), Some(&Value::String("\u{93}".into())));
}

#[test]
fn parser_edges() {
    ok("def f():\n  a = [0]\n  for a[0] in [1, 2]:\n    pass\n  return a\nx = f()\n");
    assert!(!err("def f(*a = 1):\n  pass\n").is_empty());
    assert!(!err("def f(**a = 1):\n  pass\n").is_empty());
    ok("x = 0xfffffffffffffffffffffffffffffffffffffffff\n");
    ok("l = []\nt = (l,)\nl.append(t)\ny = repr(t)\n");
}
