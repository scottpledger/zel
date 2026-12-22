//! Coverage: Bazel's `collect_coverage.sh` (verbatim) driven through `test-setup.sh`, the LCOV
//! merger (merge / filter / manifest / ordering) and `test.cache_status` round trips.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use zel_exec::test_runner::*;
use zel_exec::test_status::TestResultData;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zel-cov-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

fn merger(dir: &Path) -> PathBuf {
    let (_, m) = install_coverage_tools(dir).unwrap();
    m
}

fn lcov(
    sf: &str,
    da: &[(u32, u32)],
    fn_: &[(&str, u32, u32)],
    br: &[(u32, u32, u32, &str)],
) -> String {
    let mut s = format!("SF:{sf}\n");
    for (n, l, _) in fn_ {
        let _ = writeln!(s, "FN:{l},{n}");
    }
    for (n, _, c) in fn_ {
        let _ = writeln!(s, "FNDA:{c},{n}");
    }
    for (l, b, n, t) in br {
        let _ = writeln!(s, "BRDA:{l},{b},{n},{t}");
    }
    for (l, c) in da {
        let _ = writeln!(s, "DA:{l},{c}");
    }
    s.push_str("end_of_record\n");
    s
}

fn run_merger(m: &Path, args: &[String]) -> (i32, String, String) {
    // The merger script was just written by this test; a concurrently forking test thread can
    // briefly hold its write descriptor open in a child, which makes `exec` fail with ETXTBSY
    // ("Text file busy"). Retry until that child has exec'"'"'d.
    let mut attempts = 0;
    let o = loop {
        match std::process::Command::new(m).args(args).output() {
            Ok(o) => break o,
            Err(e) if e.raw_os_error() == Some(26) && attempts < 50 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => panic!("failed to run {}: {e}", m.display()),
        }
    };
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into(),
        String::from_utf8_lossy(&o.stderr).into(),
    )
}

#[test]
fn lcov_merger_merges_sums_sorts_and_prints_in_lcov_printer_order() {
    let d = tmp("merge");
    let m = merger(&d.join("tools"));
    let cd = d.join("covdir/nested");
    std::fs::create_dir_all(&cd).unwrap();
    std::fs::write(
        cd.join("a.dat"),
        lcov(
            "pkg/b.c",
            &[(1, 1), (2, 0)],
            &[("f", 1, 1)],
            &[(2, 0, 0, "1"), (2, 0, 1, "-")],
        ) + &lcov("pkg/a.c", &[(10, 2)], &[], &[]),
    )
    .unwrap();
    std::fs::write(
        d.join("covdir/b.dat"),
        lcov(
            "pkg/b.c",
            &[(1, 3), (2, 5), (4, 0)],
            &[("f", 1, 2), ("g", 7, 0)],
            &[(2, 0, 0, "2"), (2, 0, 1, "4")],
        ),
    )
    .unwrap();
    std::fs::write(d.join("covdir/ignored.txt"), "SF:nope\nend_of_record\n").unwrap();
    let out = d.join("out.dat");
    let (code, _, _) = run_merger(
        &m,
        &[
            format!("--coverage_dir={}", d.join("covdir").display()),
            format!("--output_file={}", out.display()),
        ],
    );
    assert_eq!(code, 0);
    let got = std::fs::read_to_string(&out).unwrap();
    let want = "SF:pkg/a.c\nFNF:0\nFNH:0\nDA:10,2\nLH:1\nLF:1\nend_of_record\n\
SF:pkg/b.c\nFN:1,f\nFN:7,g\nFNDA:3,f\nFNDA:0,g\nFNF:2\nFNH:1\nBRDA:2,0,0,3\nBRDA:2,0,1,4\nBRF:2\nBRH:2\n\
DA:1,4\nDA:2,5\nDA:4,0\nLH:2\nLF:3\nend_of_record\n";
    assert_eq!(got, want);
}

#[test]
fn lcov_merger_filters_manifest_replace_and_empty_cases() {
    let d = tmp("filter");
    let m = merger(&d.join("tools"));
    let rep = d.join("reports.txt");
    let t1 = d.join("t1.dat");
    std::fs::write(
        &t1,
        lcov("pkg/keep.c", &[(1, 1)], &[], &[])
            + &lcov("/usr/include/x.h", &[(1, 1)], &[], &[])
            + &lcov("pkg/gen.c", &[(3, 1)], &[], &[]),
    )
    .unwrap();
    std::fs::write(&rep, format!("{}\n", t1.display())).unwrap();
    let manifest = d.join("manifest");
    std::fs::write(&manifest, "pkg/keep.c\npkg/real.c\npkg/skip.gcno\n").unwrap();
    let replace = d.join("replace");
    std::fs::write(&replace, "pkg/gen.c:pkg/real.c\n").unwrap();
    let out = d.join("o.dat");
    let (code, _, _) = run_merger(
        &m,
        &[
            format!("--reports_file={}", rep.display()),
            format!("--output_file={}", out.display()),
            "--filter_sources=/usr/include.+".into(),
            format!("--source_file_manifest={}", manifest.display()),
            format!("--sources_to_replace_file={}", replace.display()),
        ],
    );
    assert_eq!(code, 0);
    let got = std::fs::read_to_string(&out).unwrap();
    assert!(
        got.contains("SF:pkg/keep.c") && got.contains("SF:pkg/real.c"),
        "{got}"
    );
    assert!(
        !got.contains("/usr/include") && !got.contains("gen.c"),
        "{got}"
    );
    // filter must match the whole path (Pattern.matches)
    let out2 = d.join("o2.dat");
    run_merger(
        &m,
        &[
            format!("--reports_file={}", rep.display()),
            format!("--output_file={}", out2.display()),
            "--filter_sources=pkg/k".into(),
        ],
    );
    assert!(std::fs::read_to_string(&out2)
        .unwrap()
        .contains("SF:pkg/keep.c"));
    // No coverage: empty output file, exit 0, warning on stderr.
    let out3 = d.join("o3.dat");
    let (code, _, err) = run_merger(
        &m,
        &[
            format!("--coverage_dir={}", d.join("empty").display()),
            format!("--output_file={}", out3.display()),
        ],
    );
    assert_eq!(code, 0);
    assert!(err.contains("There was no coverage found."));
    assert_eq!(std::fs::read_to_string(&out3).unwrap(), "");
    // Flag errors.
    assert_eq!(run_merger(&m, &["--coverage_dir=x".into()]).0, 1);
    assert_eq!(run_merger(&m, &["--bogus".into()]).0, 1);
}

fn coverage_spec(d: &Path, script_body: &str, shards: u32) -> TestSpec {
    let er = d.join("execroot/_main");
    std::fs::create_dir_all(er.join("pkg")).unwrap();
    let exe = er.join("bazel-out/bin/pkg/t");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, format!("#!/bin/sh\n{script_body}")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let rf = er.join("bazel-out/bin/pkg/t.runfiles");
    std::fs::create_dir_all(rf.join("_main/pkg")).unwrap();
    std::fs::write(rf.join("_main/pkg/t"), "").unwrap();
    let er_for_logs = er.clone();
    let tools = d.join("install/tools/test");
    let setup = tools.join("test-setup.sh");
    install_test_setup(&setup).unwrap();
    let (collect, lcov_merger) = install_coverage_tools(&tools).unwrap();
    let manifest = er.join("bazel-out/testlogs/pkg/t/coverage_manifest.txt");
    std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    std::fs::write(&manifest, "pkg/lib.c\n").unwrap();
    TestSpec {
        label: "//pkg:t".into(),
        exe_runfiles_path: exe.to_string_lossy().into_owned(),
        exe_path: exe,
        runfiles_dir: rf,
        exec_root: er,
        workspace_name: "_main".into(),
        test_log_dir: er_for_logs.join("bazel-out/testlogs/pkg/t"),
        size: "small".into(),
        timeout_secs: 60,
        shard_count: shards,
        runs_per_test: 1,
        flaky_attempts: 1,
        runs_per_test_detects_flakes: false,
        cancel_concurrent_tests: CancelConcurrentTests::Never,
        run_under: None,
        args: vec![],
        env: BTreeMap::new(),
        base_env: zel_exec::test_runner::TestBaseEnv {
            action_env: zel_util::action_env::EnvConfig::default().action_environment(false),
            ..Default::default()
        },
        test_filter: None,
        coverage: true,
        coverage_script: Some(collect),
        lcov_merger: Some(lcov_merger),
        coverage_manifest: Some(manifest),
        zip_undeclared_outputs: false,
        setup_script: setup,
        kill_delay_ms: None,
        test_tmpdir: None,
        check_sharding_support: false,
        test_runner_fail_fast: false,
        unresolved_symlink_inputs: Default::default(),
    }
}

#[test]
fn collect_coverage_sh_runs_the_test_and_merges_with_manifest_filter() {
    let d = tmp("run");
    // The "instrumented" test writes tracefiles into COVERAGE_DIR and checks the coverage env.
    let body = r#"
set -e
test -n "$COVERAGE_DIR" && test -n "$COVERAGE_MANIFEST" && test -n "$LCOV_MERGER" && test -n "$COVERAGE_OUTPUT_FILE"
test "$RUNTEST_PRESERVE_CWD" = 1 && test "$IS_COVERAGE_SPAWN" = 0 && test "$SPLIT_COVERAGE_POST_PROCESSING" = 0
test -f "$COVERAGE_MANIFEST"
mkdir -p "$COVERAGE_DIR"
printf 'SF:pkg/lib.c\nDA:1,1\nDA:2,0\nend_of_record\nSF:pkg/not_in_manifest.c\nDA:1,1\nend_of_record\n' > "$COVERAGE_DIR/t1.dat"
printf 'SF:pkg/lib.c\nDA:2,4\nDA:3,1\nend_of_record\n' > "$COVERAGE_DIR/t2.dat"
"#;
    let spec = coverage_spec(&d, body, 0);
    let r = run_test(&spec).unwrap();
    assert!(
        r.status.is_passed(),
        "{}",
        String::from_utf8_lossy(&std::fs::read(&r.log_path).unwrap())
    );
    assert!(r.has_coverage);
    let cov = std::fs::read_to_string(spec.test_log_dir.join("coverage.dat")).unwrap();
    assert_eq!(
        cov,
        "SF:pkg/lib.c\nFNF:0\nFNH:0\nDA:1,1\nDA:2,4\nDA:3,1\nLH:3\nLF:3\nend_of_record\n"
    );
    // Failing tests do not collect coverage ("Coverage runner: Not collecting coverage").
    let d2 = tmp("fail");
    let spec = coverage_spec(&d2, "echo nope; exit 3\n", 0);
    let r = run_test(&spec).unwrap();
    assert!(!r.status.is_passed());
    let log = std::fs::read_to_string(&r.log_path).unwrap();
    assert!(
        log.contains("Coverage runner: Not collecting coverage for failed test."),
        "{log}"
    );
}

#[test]
fn sharded_coverage_is_merged_across_shards() {
    let d = tmp("shards");
    let body = r#"
mkdir -p "$COVERAGE_DIR"
printf "SF:pkg/lib.c\nDA:$((TEST_SHARD_INDEX+1)),1\nend_of_record\n" > "$COVERAGE_DIR/s.dat"
"#;
    let spec = coverage_spec(&d, body, 3);
    let r = run_test(&spec).unwrap();
    assert!(r.status.is_passed());
    let cov = std::fs::read_to_string(spec.test_log_dir.join("coverage.dat")).unwrap();
    assert!(
        cov.contains("DA:1,1\nDA:2,1\nDA:3,1\n") && cov.contains("LF:3"),
        "{cov}"
    );
}

#[test]
fn test_cache_status_is_testresultdata_proto_with_parsed_xml() {
    let d = tmp("cs");
    let spec = {
        let mut s = coverage_spec(&d, "echo hi\n", 0);
        s.coverage = false;
        s
    };
    std::fs::create_dir_all(&spec.test_log_dir).unwrap();
    // A test that writes its own JUnit XML.
    let body = r#"
cat > "$XML_OUTPUT_FILE" <<'EOF'
<testsuites><testsuite name="S" time="0.5"><testcase name="a" classname="C" time="0.1"/><testcase name="b"><failure/></testcase></testsuite></testsuites>
EOF
exit 0
"#;
    std::fs::write(&spec.exe_path, format!("#!/bin/sh\n{body}")).unwrap();
    let r = run_test(&spec).unwrap();
    assert!(r.status.is_passed());
    let bytes = std::fs::read(spec.test_log_dir.join("test.cache_status")).unwrap();
    let data = TestResultData::decode(&bytes).unwrap();
    assert_eq!(data.cachable, Some(true));
    assert_eq!(data.test_passed, Some(true));
    assert_eq!(data.status, Some(1));
    assert_eq!(data.exit_code, Some(0));
    assert_eq!(data.has_coverage, Some(false));
    assert!(data
        .passed_log
        .as_deref()
        .unwrap()
        .ends_with("testlogs/pkg/t/test.log"));
    assert_eq!(data.test_times.len(), 1);
    assert_eq!(data.test_times, data.test_process_times);
    assert!(data.start_time_millis_epoch.unwrap() > 1_600_000_000_000);
    // Round trip through the cache reader.
    let cached = read_cache_status(&spec.test_log_dir).unwrap();
    assert!(cached.cached);
    assert_eq!(cached.status, r.status);
    assert_eq!(cached.exit_code, 0);
}

#[test]
fn lcov_merger_supports_split_flags_gcov_gcov_json_symlinks_and_profdata() {
    let d = tmp("gcov-profdata");
    let m = merger(&d.join("tools"));

    // 1. Space-separated flags, symlinked .dat, .gcov intermediate text, and .gcov.json.gz.
    let cd1 = d.join("cov1");
    std::fs::create_dir_all(&cd1).unwrap();
    std::fs::write(cd1.join("base.dat"), lcov("src/s.c", &[(1, 2)], &[], &[])).unwrap();
    std::os::unix::fs::symlink(cd1.join("base.dat"), cd1.join("link.dat")).unwrap();

    let gcov_text = "\
version: 11.2
cwd: /work
file:src/tmp.cpp
function:10,20,3,_Z3foov
function:30,0,_Z3barv
lcount:10,3,0
lcount:11,2
branch:10,taken
branch:10,nottaken
branch:11,notexec
";
    std::fs::write(cd1.join("tmp.cpp.gcov"), gcov_text).unwrap();

    let json_doc = r#"{
  "format_version": "2",
  "files": [
    {
      "file": "src/baz.cc",
      "functions": [
        {"name": "main", "demangled_name": "main", "start_line": 4, "execution_count": 2}
      ],
      "lines": [
        {"line_number": 4, "count": 3, "branches": []},
        {
          "line_number": 5,
          "count": 3,
          "branches": [
            {"count": 1, "fallthrough": true, "throw": false},
            {"count": 2, "fallthrough": false, "throw": false}
          ]
        }
      ]
    }
  ]
}"#;
    let json_raw = d.join("baz.cc.gcov.json");
    std::fs::write(&json_raw, json_doc).unwrap();
    let gz_status = std::process::Command::new("gzip")
        .args(["-c", json_raw.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(gz_status.status.success());
    std::fs::write(cd1.join("baz.cc.gcov.json.gz"), &gz_status.stdout).unwrap();

    let out1 = d.join("merged1.dat");
    let (code1, _, err1) = run_merger(
        &m,
        &[
            "--coverage_dir".into(),
            cd1.display().to_string(),
            "--output_file".into(),
            out1.display().to_string(),
        ],
    );
    assert_eq!(code1, 0, "{err1}");
    let got1 = std::fs::read_to_string(&out1).unwrap();
    // Symlinked .dat doubled line 1 count (2 + 2 = 4).
    assert!(
        got1.contains("SF:src/s.c\nFNF:0\nFNH:0\nDA:1,4\n"),
        "{got1}"
    );
    // .gcov intermediate text parsed functions, lines, and branches.
    assert!(
        got1.contains("SF:src/tmp.cpp\nFN:30,_Z3barv\nFN:10,_Z3foov\nFNDA:0,_Z3barv\nFNDA:3,_Z3foov\nFNF:2\nFNH:1\nBRDA:10,0,0,1\nBRDA:10,0,1,0\nBRDA:11,0,0,-\nBRF:3\nBRH:1\nDA:10,3\nDA:11,2\n"),
        "{got1}"
    );
    // .gcov.json.gz parsed functions, lines, and branches.
    assert!(
        got1.contains("SF:src/baz.cc\nFN:4,main\nFNDA:2,main\nFNF:1\nFNH:1\nBRDA:5,0,0,1\nBRDA:5,0,1,2\nBRF:2\nBRH:2\nDA:4,3\nDA:5,3\n"),
        "{got1}"
    );

    // 2. Lone .profdata is copied verbatim over output_file.
    let cd_prof = d.join("cov_prof_only");
    std::fs::create_dir_all(&cd_prof).unwrap();
    std::fs::write(cd_prof.join("test.profdata"), b"\xfflprofd\x00rawbytes").unwrap();
    let out_prof = d.join("out.profdata");
    let (cp_code, _, cp_err) = run_merger(
        &m,
        &[
            "--coverage_dir".into(),
            cd_prof.display().to_string(),
            "--output_file".into(),
            out_prof.display().to_string(),
        ],
    );
    assert_eq!(cp_code, 0, "{cp_err}");
    assert_eq!(std::fs::read(&out_prof).unwrap(), b"\xfflprofd\x00rawbytes");

    // 3. .profdata + LCOV logs warning and exits 0 without writing output_file.
    std::fs::write(
        cd_prof.join("extra.dat"),
        lcov("src/s.c", &[(1, 1)], &[], &[]),
    )
    .unwrap();
    let out_mixed = d.join("out_mixed.dat");
    let (mix_code, _, mix_err) = run_merger(
        &m,
        &[
            format!("--coverage_dir={}", cd_prof.display()),
            format!("--output_file={}", out_mixed.display()),
        ],
    );
    assert_eq!(mix_code, 0);
    assert!(
        mix_err.contains("doesn't support LLVM profdata coverage amongst other coverage formats"),
        "{mix_err}"
    );
    assert!(!out_mixed.exists());

    // 4. Multiple .profdata files log SEVERE (.profadata) and fall back to LCOV / empty output.
    std::fs::write(cd_prof.join("second.profdata"), b"prof-second").unwrap();
    let out_multi = d.join("out_multi.dat");
    let (mul_code, _, mul_err) = run_merger(
        &m,
        &[
            format!("--coverage_dir={}", cd_prof.display()),
            format!("--output_file={}", out_multi.display()),
        ],
    );
    assert_eq!(mul_code, 0);
    assert!(
        mul_err.contains("2 .profadata files were found instead."),
        "{mul_err}"
    );
    assert!(std::fs::read_to_string(&out_multi)
        .unwrap()
        .contains("SF:src/s.c"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn collect_coverage_java_classpath_prefix_xml_encoding_and_undeclared_outputs_stat() {
    // 1. `synthesize_xml_bytes`: whole seconds + illegal XML/UTF-8 -> '?' + `]]>` CDATA split.
    let raw_log = b"ok f\xc3\xbcbar\x00\x07\xff\xed\xa0\x80\xef\xbf\xbf end ]]> tail\n";
    let xml = synthesize_xml_bytes("//pkg:my_test", 0, false, 3_750, raw_log);
    assert!(
        xml.contains("duration=\"3\" time=\"3\""),
        "expected whole seconds duration/time in XML:\n{xml}"
    );
    assert!(
        xml.contains("<![CDATA[ok fübar????????? end ]]>]]<![CDATA[> tail]]>"),
        "unexpected CDATA encoding:\n{xml}"
    );
    assert!(!xml.contains('\u{fffd}'), "{xml}");

    // 2. `collect_coverage.sh` prefixes `$TEST_SRCDIR/` (not `$TEST_SRCDIR/$TEST_WORKSPACE/`)
    // for `JAVA_RUNTIME_CLASSPATH_FOR_COVERAGE`, and `test-setup.sh` stats undeclared outputs
    // individually (including filenames with spaces/quotes).
    let d = tmp("java-cp-and-undecl");
    let mut spec = coverage_spec(
        &d,
        r#"
mkdir -p "$TEST_UNDECLARED_OUTPUTS_DIR"
printf 'hello1234' > "$TEST_UNDECLARED_OUTPUTS_DIR/weird 'name'.txt"
printf 'SF:pkg/lib.c\nDA:1,1\nend_of_record\n' > "$COVERAGE_DIR/c.dat"
"#,
        0,
    );
    std::fs::write(
        spec.exec_root.join("java_cp.txt"),
        "_main/pkg/app.jar\nrules_java+/toolchains/rt.jar\n",
    )
    .unwrap();
    let fake_singlejar = spec.exec_root.join("fake_singlejar.sh");
    let captured_params = d.join("captured_params.txt");
    std::fs::write(
        &fake_singlejar,
        format!(
            "#!/bin/sh\ncp \"${{1#@}}\" '{}'\n",
            captured_params.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_singlejar, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    spec.env.insert(
        "JAVA_RUNTIME_CLASSPATH_FOR_COVERAGE".into(),
        "java_cp.txt".into(),
    );
    spec.env
        .insert("SINGLE_JAR_TOOL".into(), "fake_singlejar.sh".into());

    let r = run_test(&spec).unwrap();
    assert!(
        r.status.is_passed(),
        "{}",
        String::from_utf8_lossy(&std::fs::read(&r.log_path).unwrap())
    );
    let params = std::fs::read_to_string(&captured_params).unwrap();
    let expected_prefix = format!("{}/", spec.runfiles_dir.display());
    assert!(
        params.contains(&format!("{expected_prefix}_main/pkg/app.jar\n")),
        "expected $TEST_SRCDIR/ prefix without extra $TEST_WORKSPACE/, got:\n{params}"
    );
    assert!(
        params.contains(&format!("{expected_prefix}rules_java+/toolchains/rt.jar\n")),
        "{params}"
    );

    let manifest_text =
        std::fs::read_to_string(spec.test_log_dir.join("test.outputs_manifest/MANIFEST")).unwrap();
    assert!(
        manifest_text.starts_with("weird 'name'.txt\t9\t"),
        "unexpected undeclared outputs manifest:\n{manifest_text}"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn lcov_merger_parity_fn_ba_crlf_replace_manifest_and_errors() {
    let d = tmp("parity");
    let m = merger(&d.join("tools"));
    let a = d.join("a.dat");
    std::fs::write(
        &a,
        "SF:a.c\nFN:3,foo\nFN:4,9,bar\nFN:5,foo\nFNDA:2,bar\nBRDA:5,0,0,-\nBRDA:5,0,1,1\n\
         BRDA:6,0,0,-\nDA:1,1\nend_of_record\n",
    )
    .unwrap();
    let b = d.join("b.dat");
    std::fs::write(
        &b,
        "SF:a.c\r\nBRDA:5,0,0,2\r\nDA:1,1\r\nend_of_record\r\nSF:old.c\nBA:7,2\nBA:7,1\nBA:8,0\n\
         DA:1,1\nend_of_record\n",
    )
    .unwrap();
    let rep = d.join("reports.txt");
    std::fs::write(&rep, format!("{}\n{}\n", a.display(), b.display())).unwrap();
    let out = d.join("o.dat");
    let base = |extra: &[String]| {
        let mut v = vec![
            format!("--reports_file={}", rep.display()),
            format!("--output_file={}", out.display()),
        ];
        v.extend_from_slice(extra);
        v
    };
    let replace = d.join("replace");
    std::fs::write(&replace, "old.c:new.c\n").unwrap();
    let (code, _, _) = run_merger(
        &m,
        &base(&[format!("--sources_to_replace_file={}", replace.display())]),
    );
    assert_eq!(code, 0);
    let got = std::fs::read_to_string(&out).unwrap();
    // Last FN wins, the 3-field FN uses the name, and no FNDA:0 is invented for `foo`.
    assert!(
        got.contains("FN:4,bar\nFN:5,foo\nFNDA:2,bar\nFNF:1\nFNH:1\n"),
        "{got}"
    );
    // `evaluated` is sticky per source line.
    assert!(
        got.contains("BRDA:5,0,0,2\nBRDA:5,0,1,1\nBRDA:6,0,0,-\n"),
        "{got}"
    );
    assert!(got.contains("DA:1,2\n"), "{got}");
    // BA records are parsed (branch number counts per line) and renamed.
    assert!(
        got.contains("SF:new.c\n") && got.contains("BRDA:7,0,0,1\nBRDA:7,0,1,0\nBRDA:8,0,0,-\n"),
        "{got}"
    );
    // --legacy_branches prints BA records.
    let (code, _, _) = run_merger(
        &m,
        &base(&[
            "--legacy_branches".into(),
            format!("--sources_to_replace_file={}", replace.display()),
        ]),
    );
    assert_eq!(code, 0);
    let got = std::fs::read_to_string(&out).unwrap();
    assert!(
        got.contains("BA:7,2\nBA:7,1\nBA:8,0\n") && !got.contains("BRDA:"),
        "{got}"
    );
    // A missing --source_file_manifest is an empty allow-list.
    let (code, _, err) = run_merger(
        &m,
        &base(&[format!(
            "--source_file_manifest={}",
            d.join("nope").display()
        )]),
    );
    assert_eq!(code, 0);
    assert!(err.contains("There was no coverage found."), "{err}");
    // Duplicate replacement keys are fatal.
    let dup = d.join("dup");
    std::fs::write(&dup, "a:b\na:c\n").unwrap();
    assert_eq!(
        run_merger(
            &m,
            &base(&[format!("--sources_to_replace_file={}", dup.display())])
        )
        .0,
        1
    );
    // An unreadable tracefile exits 1.
    std::fs::write(&rep, format!("{}\n", d.join("missing.dat").display())).unwrap();
    assert_eq!(run_merger(&m, &base(&[])).0, 1);
}
