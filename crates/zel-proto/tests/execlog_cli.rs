use std::io::{BufReader, Cursor};
use std::process::Command;
use zel_proto::exec_log;

const BAZEL_LOG: &[u8] = include_bytes!("fixtures/bazel-9.3.2-execlog.binary");

#[test]
fn binary_conversion_sort_and_two_log_comparison() {
    let dir = std::env::temp_dir().join(format!("zel-execlog-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("bazel.log");
    let reversed = dir.join("reversed.log");
    let sorted = dir.join("sorted.log");
    let json = dir.join("out.json");
    let text1 = dir.join("first.txt");
    let text2 = dir.join("second.txt");
    std::fs::write(&log, BAZEL_LOG).unwrap();
    let golden = exec_log::read_binary(&mut BufReader::new(Cursor::new(BAZEL_LOG))).unwrap();
    assert_eq!(golden.len(), 2);
    assert_eq!(golden[0].get_str("target_label"), "//:first");
    assert_eq!(golden[1].get_str("target_label"), "//:second");

    let mut reversed_log = golden.clone();
    reversed_log.reverse();
    let mut bytes = Vec::new();
    exec_log::write_binary(&mut bytes, &reversed_log).unwrap();
    std::fs::write(&reversed, bytes).unwrap();

    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-converter"))
        .args([
            "--input",
            &format!("binary:{}", reversed.display()),
            "--output",
            &format!("binary:{}", sorted.display()),
            "--sort",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result =
        exec_log::read_binary(&mut BufReader::new(std::fs::File::open(&sorted).unwrap())).unwrap();
    assert_eq!(result, golden);

    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-converter"))
        .args([
            &format!("--input=binary:{}", log.display()),
            &format!("--output=json:{}", json.display()),
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let json = std::fs::read_to_string(json).unwrap();
    assert!(json.contains("\"targetLabel\": \"//:first\""));
    assert!(json.contains("\"targetLabel\": \"//:second\""));
    assert!(json.contains("\n}{\n"));

    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-parser"))
        .arg("--log_path")
        .arg(&log)
        .arg("--log_path")
        .arg(&reversed)
        .arg("--output_path")
        .arg(&text1)
        .arg("--output_path")
        .arg(&text2)
        .arg("--restrict_to_runner=darwin-sandbox")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let first = std::fs::read(&text1).unwrap();
    assert_eq!(first, std::fs::read(&text2).unwrap());
    assert!(String::from_utf8_lossy(&first).contains("target_label: \"//:first\""));

    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-converter"))
        .args(["--input=json:unsupported", "--output=binary:unused"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("not yet supported"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn malformed_binary_log_is_rejected() {
    assert!(exec_log::read_binary(&mut Cursor::new([2, 1])).is_err());
}
