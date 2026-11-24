use std::io::{BufReader, Cursor};
use std::process::Command;
use zel_proto::exec_log;

const BAZEL_LOG: &[u8] = include_bytes!("fixtures/bazel-9.3.2-execlog.binary");

#[test]
fn binary_conversion_sort_and_two_log_comparison() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!(".execlog-test-{}", std::process::id()));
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
    assert!(String::from_utf8_lossy(&result.stderr).contains("unsupported"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn malformed_binary_log_is_rejected() {
    assert!(exec_log::read_binary(&mut Cursor::new([2, 1])).is_err());
}

#[test]
fn json_roundtrip_retains_metrics_and_prints_implicit_defaults() {
    let json = br#"{
      "commandArgs": ["tool", "quoted \"value\""],
      "timeoutMillis": "9223372036854775807",
      "metrics": {"executionWallTime": "1.000000001s", "startTime": "2026-11-24T22:00:00.001Z"}
    }{}"#;
    let records = exec_log::read_json(&mut Cursor::new(json)).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].get_i64("timeout_millis"), i64::MAX);
    let mut output = Vec::new();
    exec_log::write_json(&mut output, &records).unwrap();
    let text = String::from_utf8(output.clone()).unwrap();
    assert!(text.contains("\"cacheHit\": false"));
    assert!(text.contains("\"actualOutputs\": []"));
    assert_eq!(
        exec_log::read_json(&mut Cursor::new(output)).unwrap(),
        records
    );
    for invalid in [
        r#"{"exitCode":2147483648}"#,
        r#"{"timeoutMillis":"9223372036854775808"}"#,
        r#"{"metrics":{"startTime":"2026-02-30T00:00:00Z"}}"#,
        r#"{"runner":"one","runner":"two"}"#,
        r#"{"unknownField":true}"#,
    ] {
        assert!(
            exec_log::read_json(&mut Cursor::new(invalid)).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn compact_reconstructs_transitive_tools_directories_and_invalid_outputs() {
    use zel_proto::dynamic::Msg;

    let mut raw = Vec::new();
    let mut add = |id, kind: &str, payload: Msg| {
        let mut entry = Msg::new("tools.protos.ExecLogEntry");
        entry.set_int("id", id).set_msg(kind, payload);
        zel_proto::delimited::write(&mut raw, &entry.encode_to_vec()).unwrap();
    };
    let mut invocation = Msg::new("tools.protos.ExecLogEntry.Invocation");
    invocation
        .set_str("hash_function_name", "SHA-256")
        .set_str("workspace_runfiles_directory", "_main");
    add(0, "invocation", invocation);
    let mut digest = Msg::new("tools.protos.Digest");
    digest.set_str("hash", "abc").set_int("size_bytes", 3);
    let mut file = Msg::new("tools.protos.ExecLogEntry.File");
    file.set_str("path", "tool").set_msg("digest", digest);
    add(4, "file", file);
    let mut set = Msg::new("tools.protos.ExecLogEntry.InputSet");
    set.set_int("input_ids", 4);
    add(2, "input_set", set);
    let mut set = Msg::new("tools.protos.ExecLogEntry.InputSet");
    set.set_int("transitive_set_ids", 2);
    add(6, "input_set", set);
    let mut child = Msg::new("tools.protos.ExecLogEntry.File");
    child.set_str("path", "child");
    let mut directory = Msg::new("tools.protos.ExecLogEntry.Directory");
    directory.set_str("path", "tree").set_msg("files", child);
    add(9, "directory", directory);
    let mut output = Msg::new("tools.protos.ExecLogEntry.Output");
    output.set_int("output_id", 9);
    let mut missing = Msg::new("tools.protos.ExecLogEntry.Output");
    missing.set_str("invalid_output_path", "missing");
    let mut spawn = Msg::new("tools.protos.ExecLogEntry.Spawn");
    spawn
        .set_int("input_set_id", 6)
        .set_int("tool_set_id", 2)
        .set_msg("outputs", output)
        .set_msg("outputs", missing);
    add(0, "spawn", spawn);
    let compressed =
        ruzstd::encoding::compress_to_vec(&raw[..], ruzstd::encoding::CompressionLevel::Fastest);
    let records = exec_log::read_compact(&mut Cursor::new(compressed)).unwrap();
    assert_eq!(records.len(), 1);
    let input = records[0].get_msgs("inputs")[0];
    assert_eq!(input.get_str("path"), "tool");
    assert!(input.get_bool("is_tool"));
    assert_eq!(
        input
            .get_msg("digest")
            .unwrap()
            .get_str("hash_function_name"),
        "SHA-256"
    );
    assert_eq!(
        records[0].get_msgs("actual_outputs")[0].get_str("path"),
        "tree/child"
    );
    assert_eq!(records[0].values("listed_outputs").len(), 2);
    assert!(exec_log::read_compact(&mut Cursor::new(b"not zstd")).is_err());
}
