//! The standalone `zel-process-wrapper` on Windows: it starts the child suspended, assigns it to a
//! job object and resumes the primary thread (as Bazel's `WaitableProcess::Create` does).
#![cfg(windows)]

use std::process::Command;

fn pw() -> Command {
    Command::new(env!("CARGO_BIN_EXE_zel-process-wrapper"))
}

#[test]
fn propagates_exit_code() {
    let st = pw().args(["--", "cmd", "/c", "exit 5"]).status().unwrap();
    assert_eq!(st.code(), Some(5));
}

#[test]
fn parallel_starts_all_run_to_completion() {
    let threads: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..25 {
                    let st = pw().args(["--", "cmd", "/c", "exit 0"]).status().unwrap();
                    assert_eq!(st.code(), Some(0));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}
