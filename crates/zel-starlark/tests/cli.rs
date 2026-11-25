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
