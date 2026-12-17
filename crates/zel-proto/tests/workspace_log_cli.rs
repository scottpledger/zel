use std::process::Command;
use zel_proto::dynamic::Msg;
use zel_proto::wire::encode_varint;

#[test]
fn cli_parses_bazel_9_3_2_workspace_log() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/bazel-9.3.2-workspace-os.log"
    );
    let result = Command::new(env!("CARGO_BIN_EXE_zel-workspace-log-parser"))
        .arg("--log_path")
        .arg(path)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    // Text decoded by protoc from the actual Bazel event, plus Bazel's parser delimiter.
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        "location: \"<builtin>\"\ncontext: \"repository @@platforms+host_platform+host_platform\"\nos_event {\n}\n\n\n---------------------------------------------------------\n\n"
    );
}

fn event(context: &str, path: &str) -> Vec<u8> {
    let mut file = Msg::new("workspace_log.FileEvent");
    file.set_str("path", path);
    let mut event = Msg::new("workspace_log.WorkspaceEvent");
    event.set_str("context", context);
    event.set_msg("file_event", file);
    let body = event.encode_to_vec();
    let mut bytes = Vec::new();
    encode_varint(body.len() as u64, &mut bytes);
    bytes.extend(body);
    bytes
}

#[test]
fn cli_outputs_events_and_excludes_rules() {
    let dir = std::env::temp_dir().join(format!("zel-workspace-log-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("workspace.log");
    let output = dir.join("output.txt");
    let mut bytes = event("//external:one", "a.txt");
    bytes.extend(event("//external:two", "b.txt"));
    std::fs::write(&log, bytes).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zel-workspace-log-parser"))
        .arg("--log_path")
        .arg(&log)
        .arg("--output_path")
        .arg(&output)
        .args(["--exclude_rule=//external:one"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&output).unwrap(),
        "context: \"//external:two\"\nfile_event {\n  path: \"b.txt\"\n}\n\n\n---------------------------------------------------------\n\n"
    );

    std::fs::write(&log, [0x80]).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zel-workspace-log-parser"))
        .arg(format!("--log_path={}", log.display()))
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("truncated message length"));
    std::fs::write(&log, [0x05, 0x0a, 0x01]).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zel-workspace-log-parser"))
        .arg(format!("--log_path={}", log.display()))
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("truncated message"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn empty_output_path_writes_to_stdout() {
    let dir = std::env::temp_dir().join(format!("zel-workspace-log-stdout-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("workspace.log");
    std::fs::write(&log, event("//external:one", "a.txt")).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zel-workspace-log-parser"))
        .arg(format!("--log_path={}", log.display()))
        .arg("--output_path=")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("path: \"a.txt\""));
    std::fs::remove_dir_all(dir).unwrap();
}
