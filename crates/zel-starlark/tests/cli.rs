#![cfg(feature = "cli")]

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn command_executes_and_reports_errors() {
    let binary = env!("CARGO_BIN_EXE_zel-starlark");
    let output = Command::new(binary)
        .args(["-c", "print(1 + 2)"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains('3'));

    let output = Command::new(binary)
        .args(["-c", "fail('bad')"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("bad"));

    let output = Command::new(binary).arg("-c").output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage:"));
}

#[test]
fn repl_preserves_bindings_and_recovers_from_errors() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_zel-starlark"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"x = 3\nx + 4\nfail('bad')\nx\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "7\n3\n");
    assert!(String::from_utf8_lossy(&output.stderr).contains("bad"));
}

#[test]
fn repl_accepts_function_definitions() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_zel-starlark"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"def twice(x):\n    return x * 2\n\ntwice(5)\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "10\n");
    assert!(output.stderr.is_empty());
}

fn run_repl(input: &[u8]) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_zel-starlark"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn repl_accepts_multiline_brackets_strings_and_continuations() {
    let output = run_repl(
        b"x = [1,\n  2,\n  3]\nlen(x)\ns = \"\"\"a\nb\"\"\"\nlen(s)\ny = 1 + \\\n  2\ny\nd = {\n  'k': 4,\n}\nd['k']\n",
    );
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "3\n3\n3\n4\n");
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

#[test]
fn repl_accepts_compound_statements() {
    let output = run_repl(
        b"def f(n):\n    t = 0\n    for i in range(n):\n        if i % 2:\n            t += i\n    return t\n\nf(6)\nfor i in range(2):\n    print(i)\n\n",
    );
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "9\n");
}

#[test]
fn file_argument_is_executed() {
    let dir = std::env::temp_dir().join(format!("zel-starlark-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.star");
    std::fs::write(&path, "x = 40\nprint(x + 2)\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_zel-starlark"))
        .arg(&path)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("42"));
    std::fs::remove_dir_all(dir).unwrap();
}
