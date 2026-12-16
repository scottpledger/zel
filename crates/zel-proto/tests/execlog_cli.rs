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

    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-converter"))
        .args([
            &format!("--input=json:{}", dir.join("out.json").display()),
            &format!(
                "--output=binary:{}",
                dir.join("json-roundtrip.log").display()
            ),
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        exec_log::read_binary(&mut BufReader::new(
            std::fs::File::open(dir.join("json-roundtrip.log")).unwrap()
        ))
        .unwrap(),
        golden
    );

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
        .set_str("target_label", "//:target")
        .set_str("args", "tool")
        .set_int("input_set_id", 6)
        .set_int("tool_set_id", 2)
        .set_msg("outputs", output)
        .set_msg("outputs", missing);
    add(0, "spawn", spawn);
    let compressed =
        ruzstd::encoding::compress_to_vec(&raw[..], ruzstd::encoding::CompressionLevel::Fastest);
    let records = exec_log::read_compact(&mut Cursor::new(&compressed[..])).unwrap();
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

    let dir = std::env::temp_dir().join(format!("zel-compact-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let compact = dir.join("compact.log");
    let binary = dir.join("binary.log");
    std::fs::write(&compact, &compressed).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-converter"))
        .args([
            &format!("--input=compact:{}", compact.display()),
            &format!("--output=binary:{}", binary.display()),
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        exec_log::read_binary(&mut BufReader::new(std::fs::File::open(&binary).unwrap())).unwrap(),
        records
    );
    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-parser"))
        .arg("--log_path")
        .arg(&compact)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("target_label: \"//:target\""));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn compact_runfiles_reconstructs_collisions_empty_files_and_sibling_paths() {
    use zel_proto::dynamic::{Msg, Value};

    fn add(raw: &mut Vec<u8>, id: i64, kind: &str, payload: Msg) {
        let mut entry = Msg::new("tools.protos.ExecLogEntry");
        entry.set_int("id", id).set_msg(kind, payload);
        zel_proto::delimited::write(raw, &entry.encode_to_vec()).unwrap();
    }

    fn file(id: &str, path: &str) -> Msg {
        let mut digest = Msg::new("tools.protos.Digest");
        digest.set_str("hash", id).set_int("size_bytes", 1);
        let mut file = Msg::new("tools.protos.ExecLogEntry.File");
        file.set_str("path", path).set_msg("digest", digest);
        file
    }

    let mut raw = Vec::new();
    let mut invocation = Msg::new("tools.protos.ExecLogEntry.Invocation");
    invocation
        .set_str("hash_function_name", "SHA-256")
        .set_str("workspace_runfiles_directory", "_main")
        .set_bool("sibling_repository_layout", true);
    add(&mut raw, 0, "invocation", invocation);

    add(
        &mut raw,
        1,
        "file",
        file("canonical", "bazel-out/k8-fastbuild/bin/app/data.txt"),
    );
    add(&mut raw, 2, "file", file("symlink", "payload"));
    add(&mut raw, 3, "file", file("external", "../repo+/source.txt"));
    add(
        &mut raw,
        4,
        "file",
        file(
            "generated",
            "bazel-out/repo+/k8-fastbuild/bin/generated.txt",
        ),
    );

    let mut input_set = Msg::new("tools.protos.ExecLogEntry.InputSet");
    input_set.set_int("input_ids", 1);
    add(&mut raw, 10, "input_set", input_set);
    let mut input_set = Msg::new("tools.protos.ExecLogEntry.InputSet");
    input_set
        .set_int("transitive_set_ids", 10)
        .set_int("input_ids", 3)
        .set_int("input_ids", 4);
    add(&mut raw, 11, "input_set", input_set);

    let mut symlinks = Msg::new("tools.protos.ExecLogEntry.SymlinkEntrySet");
    symlinks.put_map(
        "direct_entries",
        Value::Str("app/data.txt".into()),
        Value::UInt(2),
    );
    add(&mut raw, 20, "symlink_entry_set", symlinks);
    let mut symlinks = Msg::new("tools.protos.ExecLogEntry.SymlinkEntrySet");
    symlinks.set_int("transitive_set_ids", 20);
    add(&mut raw, 21, "symlink_entry_set", symlinks);
    let mut root_symlinks = Msg::new("tools.protos.ExecLogEntry.SymlinkEntrySet");
    root_symlinks.put_map(
        "direct_entries",
        Value::Str("root.txt".into()),
        Value::UInt(2),
    );
    add(&mut raw, 22, "symlink_entry_set", root_symlinks);

    let mut manifest = Msg::new("tools.protos.ExecLogEntry.File");
    let mut digest = Msg::new("tools.protos.Digest");
    digest
        .set_str("hash", "repo-mapping")
        .set_int("size_bytes", 1);
    manifest.set_msg("digest", digest);
    let mut runfiles = Msg::new("tools.protos.ExecLogEntry.RunfilesTree");
    runfiles
        .set_str("path", "bazel-out/k8-fastbuild/bin/app.runfiles")
        .set_int("input_set_id", 11)
        .set_int("symlinks_id", 21)
        .set_int("root_symlinks_id", 22)
        .set_str("empty_files", "app/empty.txt")
        .set_msg("repo_mapping_manifest", manifest);
    add(&mut raw, 30, "runfiles_tree", runfiles);

    let mut empty_runfiles = Msg::new("tools.protos.ExecLogEntry.RunfilesTree");
    empty_runfiles
        .set_str("path", "bazel-out/k8-fastbuild/bin/empty.runfiles")
        .set_str("empty_files", "empty.txt");
    add(&mut raw, 31, "runfiles_tree", empty_runfiles);
    let mut input_set = Msg::new("tools.protos.ExecLogEntry.InputSet");
    input_set.set_int("input_ids", 30).set_int("input_ids", 31);
    add(&mut raw, 32, "input_set", input_set);

    let mut spawn = Msg::new("tools.protos.ExecLogEntry.Spawn");
    spawn.set_int("input_set_id", 32);
    add(&mut raw, 0, "spawn", spawn);

    let compressed =
        ruzstd::encoding::compress_to_vec(&raw[..], ruzstd::encoding::CompressionLevel::Fastest);
    let records = exec_log::read_compact(&mut Cursor::new(compressed)).unwrap();
    let inputs = records[0].get_msgs("inputs");
    let files: std::collections::HashMap<_, _> = inputs
        .iter()
        .map(|file| (file.get_str("path"), file))
        .collect();
    let canonical = files
        .get("bazel-out/k8-fastbuild/bin/app.runfiles/_main/app/data.txt")
        .unwrap();
    assert_eq!(
        canonical.get_msg("digest").unwrap().get_str("hash"),
        "canonical"
    );
    assert!(files.contains_key("bazel-out/k8-fastbuild/bin/app.runfiles/repo+/source.txt"));
    assert!(files.contains_key("bazel-out/k8-fastbuild/bin/app.runfiles/repo+/generated.txt"));
    assert!(files.contains_key("bazel-out/k8-fastbuild/bin/app.runfiles/_main/app/empty.txt"));
    assert!(files.contains_key("bazel-out/k8-fastbuild/bin/app.runfiles/root.txt"));
    assert!(files.contains_key("bazel-out/k8-fastbuild/bin/app.runfiles/_repo_mapping"));
    assert!(files.contains_key("bazel-out/k8-fastbuild/bin/empty.runfiles/_main/empty.txt"));
    // Bazel still emits `<workspace>/.runfile` for an empty-files-only tree.
    assert!(files.contains_key("bazel-out/k8-fastbuild/bin/empty.runfiles/_main/.runfile"));
}

#[test]
fn parser_reads_binary_log_whose_first_byte_is_an_open_brace() {
    use zel_proto::dynamic::Msg;
    let mut spawn = Msg::new("tools.protos.SpawnExec");
    // A 121-byte argument makes the delimited payload 123 bytes (0x7b == '{').
    spawn.set_str("target_label", "//:brace");
    spawn.set_str("mnemonic", "m");
    let mut records = Vec::new();
    for pad in 0..200 {
        let mut s = spawn.clone();
        s.set_str("runner", "x".repeat(pad));
        let mut bytes = Vec::new();
        exec_log::write_binary(&mut bytes, std::slice::from_ref(&s)).unwrap();
        if bytes[0] == b'{' {
            records.push((s, bytes));
            break;
        }
    }
    let (_, bytes) = records.pop().expect("found a payload starting with 0x7b");
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!(".execlog-brace-{}", std::process::id()));
    std::fs::write(&path, &bytes).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-parser"))
        .arg(format!("--log_path={}", path.display()))
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("//:brace"));
}

#[test]
fn converter_can_rewrite_its_input_in_place_and_keeps_output_on_failure() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!(".execlog-inplace-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("bazel.log");
    std::fs::write(&log, BAZEL_LOG).unwrap();
    let run = |input: &std::path::Path, output: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_zel-execlog-converter"))
            .args([
                format!("--input=binary:{}", input.display()),
                format!("--output=binary:{}", output.display()),
            ])
            .output()
            .unwrap()
    };
    assert!(run(&log, &log).status.success());
    assert_eq!(std::fs::read(&log).unwrap(), BAZEL_LOG);

    let bad = dir.join("bad.log");
    std::fs::write(&bad, [0xffu8; 8]).unwrap();
    assert!(!run(&bad, &log).status.success());
    assert_eq!(std::fs::read(&log).unwrap(), BAZEL_LOG);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn converter_output_preserves_symlink_and_mode() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!(".execlog-symlink-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("in.log");
    let target = dir.join("target.json");
    let link = dir.join("link.json");
    std::fs::write(&input, BAZEL_LOG).unwrap();
    std::fs::write(&target, "stale").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&target, &link).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-converter"))
        .args([
            format!("--input=binary:{}", input.display()),
            format!("--output=json:{}", link.display()),
        ])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_ne!(std::fs::read_to_string(&target).unwrap(), "stale");
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compact_tools_listed_only_in_tool_set_are_still_inputs() {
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
    let mut file = Msg::new("tools.protos.ExecLogEntry.File");
    file.set_str("path", "tool");
    add(1, "file", file);
    let mut file = Msg::new("tools.protos.ExecLogEntry.File");
    file.set_str("path", "src");
    add(2, "file", file);
    let mut set = Msg::new("tools.protos.ExecLogEntry.InputSet");
    set.set_int("input_ids", 1);
    add(3, "input_set", set);
    let mut set = Msg::new("tools.protos.ExecLogEntry.InputSet");
    set.set_int("input_ids", 2);
    add(4, "input_set", set);
    let mut spawn = Msg::new("tools.protos.ExecLogEntry.Spawn");
    spawn
        .set_str("target_label", "//:t")
        .set_int("input_set_id", 4)
        .set_int("tool_set_id", 3);
    add(0, "spawn", spawn);
    let compressed =
        ruzstd::encoding::compress_to_vec(&raw[..], ruzstd::encoding::CompressionLevel::Fastest);
    let records = exec_log::read_compact(&mut Cursor::new(&compressed[..])).unwrap();
    let inputs = records[0].get_msgs("inputs");
    let find = |p: &str| inputs.iter().find(|f| f.get_str("path") == p).unwrap();
    assert!(find("tool").get_bool("is_tool"));
    assert!(!find("src").get_bool("is_tool"));
}

#[cfg(unix)]
#[test]
fn converter_follows_dangling_output_symlink() {
    use std::os::unix::fs::symlink;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!(".execlog-dangling-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("in.log");
    std::fs::write(&input, BAZEL_LOG).unwrap();
    let target = dir.join("made-later.json");
    let link = dir.join("link.json");
    symlink("made-later.json", &link).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-converter"))
        .args([
            format!("--input=binary:{}", input.display()),
            format!("--output=json:{}", link.display()),
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(target.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn converter_rejects_cyclic_output_symlink_and_leaves_it_alone() {
    use std::os::unix::fs::symlink;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!(".execlog-cycle-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("in.log");
    std::fs::write(&input, BAZEL_LOG).unwrap();
    let link = dir.join("out");
    symlink("out", &link).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_zel-execlog-converter"))
        .args([
            format!("--input=binary:{}", input.display()),
            format!("--output=json:{}", link.display()),
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    let _ = std::fs::remove_dir_all(&dir);
}
