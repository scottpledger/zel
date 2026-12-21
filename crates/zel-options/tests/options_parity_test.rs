// Copyright 2026 The Bazel Authors. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::HashSet;
use std::time::Duration;
use zel_options::*;
use zel_vfs::{FileSystem, InMemoryFileSystem, PathFragment};

#[test]
fn test_all_flag_tables_populated() {
    assert!(ALL_COMMAND_OPTIONS.len() >= 1000);
    assert_eq!(ALL_STARTUP_OPTIONS.len(), 45);

    let cmd_map = get_command_options_map();
    assert!(cmd_map.contains_key("compilation_mode"));
    assert!(cmd_map.contains_key("subcommands"));
    assert!(cmd_map.contains_key("jobs"));
    assert!(cmd_map.contains_key("keep_going"));
    assert!(cmd_map.contains_key("define"));
    assert!(cmd_map.contains_key("config"));
    assert!(cmd_map.contains_key("copt"));
    assert!(cmd_map.contains_key("javacopt"));
    assert!(cmd_map.contains_key("remote_cache"));
    assert!(cmd_map.contains_key("sandbox_base"));

    let startup_map = get_startup_options_map();
    assert!(startup_map.contains_key("batch"));
    assert!(startup_map.contains_key("output_base"));
    assert!(startup_map.contains_key("output_user_root"));
    assert!(startup_map.contains_key("install_base"));
    assert!(startup_map.contains_key("connect_timeout_secs"));
    assert!(startup_map.contains_key("max_idle_secs"));
    assert!(startup_map.contains_key("ignore_all_rc_files"));
    assert!(startup_map.contains_key("bazelrc"));
}

#[test]
fn test_typed_converters_full_suite() {
    // Boolean
    assert!(convert_boolean("true").unwrap());
    assert!(convert_boolean("1").unwrap());
    assert!(convert_boolean("yes").unwrap());
    assert!(convert_boolean("t").unwrap());
    assert!(convert_boolean("y").unwrap());
    assert!(!convert_boolean("false").unwrap());
    assert!(!convert_boolean("0").unwrap());
    assert!(!convert_boolean("no").unwrap());
    assert!(!convert_boolean("f").unwrap());
    assert!(!convert_boolean("n").unwrap());
    assert_eq!(
        convert_boolean("invalid").unwrap_err().message,
        "'invalid' is not a boolean"
    );

    // TriState
    assert_eq!(convert_tristate("auto").unwrap(), TriState::Auto);
    assert_eq!(convert_tristate("true").unwrap(), TriState::Yes);
    assert_eq!(convert_tristate("no").unwrap(), TriState::No);

    // Integers / Long / Double
    assert_eq!(convert_int("42").unwrap(), 42);
    assert_eq!(convert_long("10000000000").unwrap(), 10000000000);
    assert_eq!(convert_double("2.5").unwrap(), 2.5);

    // Duration
    assert_eq!(convert_duration("0").unwrap(), Duration::ZERO);
    assert_eq!(convert_duration("45s").unwrap(), Duration::from_secs(45));
    assert_eq!(convert_duration("10m").unwrap(), Duration::from_secs(600));
    assert_eq!(convert_duration("2h").unwrap(), Duration::from_secs(7200));
    assert_eq!(convert_duration("1d").unwrap(), Duration::from_secs(86400));
    assert_eq!(
        convert_duration("250ms").unwrap(),
        Duration::from_millis(250)
    );
    assert_eq!(
        convert_duration("100ns").unwrap(),
        Duration::from_nanos(100)
    );
    // Unlike RemoteDurationConverter, `DurationConverter` requires a unit (except for `0`).
    assert_eq!(
        convert_duration("120").unwrap_err().message,
        "Illegal duration '120'."
    );
    assert!(convert_duration("xyz").is_err());

    // ByteSize
    assert_eq!(convert_bytesize("2048").unwrap(), 2048);
    assert_eq!(convert_bytesize("16K").unwrap(), 16 * 1024);
    assert_eq!(convert_bytesize("64M").unwrap(), 64 * 1024 * 1024);
    assert_eq!(convert_bytesize("2G").unwrap(), 2 * 1024 * 1024 * 1024);
    assert_eq!(convert_bytesize("1T").unwrap(), 1024 * 1024 * 1024 * 1024);

    // Assignments
    let (k, v) = convert_assignment("CC=clang").unwrap();
    assert_eq!(k, "CC");
    assert_eq!(v, "clang");

    // Compilation Mode
    assert_eq!(convert_compilation_mode("opt").unwrap(), "opt");
    assert_eq!(convert_compilation_mode("dbg").unwrap(), "dbg");
    assert_eq!(convert_compilation_mode("fastbuild").unwrap(), "fastbuild");
    assert!(convert_compilation_mode("custom").is_err());
}

#[test]
fn test_unknown_option_error_and_spelling_suggestion() {
    let args = vec!["--compilation_mod=opt".to_string()];
    let err = ParsedCommandOptions::parse_for_command("build", &args).unwrap_err();
    assert_eq!(
        err.format_bazel_error(),
        "ERROR: --compilation_mod=opt :: Unrecognized option: --compilation_mod=opt (did you mean '--compilation_mode'?)"
    );

    let bogus_args = vec!["--completely_unknown_flag_123".to_string()];
    let bogus_err = ParsedCommandOptions::parse_for_command("build", &bogus_args).unwrap_err();
    assert_eq!(
        bogus_err.format_bazel_error(),
        "ERROR: --completely_unknown_flag_123 :: Unrecognized option: --completely_unknown_flag_123"
    );
}

#[test]
fn test_residue_and_target_loss_fix() {
    // Ensure `zel build -- //foo:bar //baz:qux` keeps targets
    let args = vec![
        "-c".to_string(),
        "opt".to_string(),
        "--".to_string(),
        "//foo:bar".to_string(),
        "//baz:qux".to_string(),
    ];
    let parsed = ParsedCommandOptions::parse_for_command("build", &args).unwrap();
    assert_eq!(parsed.compilation_mode, "opt");
    assert_eq!(parsed.targets, vec!["//foo:bar", "//baz:qux"]);
    assert!(parsed.passthrough_args.is_empty());

    // Ensure `zel run //binary -- arg1 arg2` separates target and passthrough args
    let run_args = vec![
        "//cmd:binary".to_string(),
        "--".to_string(),
        "--custom_binary_flag".to_string(),
        "pos_arg".to_string(),
    ];
    let run_parsed = ParsedCommandOptions::parse_for_command("run", &run_args).unwrap();
    assert_eq!(run_parsed.targets, vec!["//cmd:binary"]);
    assert_eq!(
        run_parsed.passthrough_args,
        vec!["--custom_binary_flag", "pos_arg"]
    );
}

#[test]
fn test_boolean_flag_syntax_variety() {
    // --flag
    let p1 =
        ParsedCommandOptions::parse_for_command("build", &["--subcommands".to_string()]).unwrap();
    assert!(p1.subcommands);

    // --noflag
    let p2 =
        ParsedCommandOptions::parse_for_command("build", &["--nosubcommands".to_string()]).unwrap();
    assert!(!p2.subcommands);

    // --flag=true / 1 / yes
    let p3 = ParsedCommandOptions::parse_for_command("build", &["--subcommands=true".to_string()])
        .unwrap();
    assert!(p3.subcommands);
    let p4 =
        ParsedCommandOptions::parse_for_command("build", &["--subcommands=1".to_string()]).unwrap();
    assert!(p4.subcommands);
    let p5 = ParsedCommandOptions::parse_for_command("build", &["--subcommands=yes".to_string()])
        .unwrap();
    assert!(p5.subcommands);

    // --flag=false / 0 / no
    let p6 = ParsedCommandOptions::parse_for_command("build", &["--subcommands=false".to_string()])
        .unwrap();
    assert!(!p6.subcommands);
    let p7 =
        ParsedCommandOptions::parse_for_command("build", &["--subcommands=0".to_string()]).unwrap();
    assert!(!p7.subcommands);
    let p8 = ParsedCommandOptions::parse_for_command("build", &["--subcommands=no".to_string()])
        .unwrap();
    assert!(!p8.subcommands);

    // Short flag -k and -k-
    let p9 = ParsedCommandOptions::parse_for_command("build", &["-k".to_string()]).unwrap();
    assert!(p9.keep_going);
    let p10 = ParsedCommandOptions::parse_for_command("build", &["-k-".to_string()]).unwrap();
    assert!(!p10.keep_going);
}

#[test]
fn test_starlark_flags_and_aliasing() {
    let args = vec![
        "--//tools/build:custom_flag=opt_value".to_string(),
        "--@rules_cc//cc:linkstatic".to_string(),
        "--no//settings:debug_mode".to_string(),
        "--flag_alias=myalias=//pkg:target_setting".to_string(),
        "--myalias=aliased_val".to_string(),
    ];
    let parsed = ParsedCommandOptions::parse_for_command("build", &args).unwrap();
    assert_eq!(
        parsed
            .starlark_options
            .get("//tools/build:custom_flag")
            .unwrap(),
        "opt_value"
    );
    assert_eq!(
        parsed
            .starlark_options
            .get("@rules_cc//cc:linkstatic")
            .unwrap(),
        "true"
    );
    assert_eq!(
        parsed
            .starlark_options
            .get("//settings:debug_mode")
            .unwrap(),
        "false"
    );
    assert_eq!(
        parsed.starlark_options.get("//pkg:target_setting").unwrap(),
        "aliased_val"
    );
}

#[test]
fn test_rc_command_inheritance() {
    let mut rc = BazelrcConfig::default();
    rc.sections.insert(
        "common".to_string(),
        vec![("--verbose_failures".to_string(), "rc".to_string())],
    );
    rc.sections.insert(
        "build".to_string(),
        vec![
            ("-c".to_string(), "rc".to_string()),
            ("opt".to_string(), "rc".to_string()),
        ],
    );
    rc.sections.insert(
        "test".to_string(),
        vec![("--test_output=all".to_string(), "rc".to_string())],
    );

    // When running `test`, it inherits `common` and `build`
    let (expanded, _) = expand_command_args(&rc, "test", &["//test:t1".to_string()]).unwrap();
    assert_eq!(
        expanded,
        vec![
            "--verbose_failures",
            "-c",
            "opt",
            "--test_output=all",
            "//test:t1"
        ]
    );

    let parsed = ParsedCommandOptions::parse_for_command("test", &expanded).unwrap();
    assert!(parsed.verbose_failures);
    assert_eq!(parsed.compilation_mode, "opt");
    assert_eq!(parsed.test_output, "all");
    assert_eq!(parsed.targets, vec!["//test:t1"]);
}

#[test]
fn test_config_expansion_diamond_and_cycles() {
    let mut rc = BazelrcConfig::default();
    rc.sections.insert(
        "common:shared".to_string(),
        vec![("--jobs=32".to_string(), "rc".to_string())],
    );
    rc.sections.insert(
        "build:confA".to_string(),
        vec![
            ("--config=shared".to_string(), "rc".to_string()),
            ("-c".to_string(), "rc".to_string()),
            ("opt".to_string(), "rc".to_string()),
        ],
    );
    rc.sections.insert(
        "build:confB".to_string(),
        vec![
            ("--config=shared".to_string(), "rc".to_string()),
            ("--subcommands".to_string(), "rc".to_string()),
        ],
    );
    rc.sections.insert(
        "build:diamond".to_string(),
        vec![
            ("--config=confA".to_string(), "rc".to_string()),
            ("--config=confB".to_string(), "rc".to_string()),
        ],
    );

    let (expanded, _) =
        expand_command_args(&rc, "build", &["--config=diamond".to_string()]).unwrap();
    assert_eq!(
        expanded,
        vec!["--jobs=32", "-c", "opt", "--jobs=32", "--subcommands"]
    );

    // Cycle detection
    rc.sections.insert(
        "build:cycle1".to_string(),
        vec![("--config=cycle2".to_string(), "rc".to_string())],
    );
    rc.sections.insert(
        "build:cycle2".to_string(),
        vec![("--config=cycle1".to_string(), "rc".to_string())],
    );

    let err = expand_command_args(&rc, "build", &["--config=cycle1".to_string()]).unwrap_err();
    assert!(err.message.contains("Config expansion has a cycle"));
}

#[test]
fn test_rc_imports_and_loop_detection() {
    let fs = InMemoryFileSystem::default();
    let ws = PathFragment::create("/workspace");
    fs.create_directory_and_parents(&ws).unwrap();

    let root_rc = ws.get_relative_str(".bazelrc");
    fs.write_file(
        &root_rc,
        b"import %workspace%/configs/base.bazelrc\nbuild -c opt\n",
    )
    .unwrap();

    let configs_dir = ws.get_relative_str("configs");
    fs.create_directory_and_parents(&configs_dir).unwrap();

    fs.write_file(
        &configs_dir.get_relative_str("base.bazelrc"),
        b"import nested.bazelrc\ncommon --jobs=16\n",
    )
    .unwrap();

    // Non-`%workspace%/` relative imports resolve literally against `cwd` (`/workspace`), not `configs/`.
    fs.write_file(
        &ws.get_relative_str("nested.bazelrc"),
        b"common --subcommands\n",
    )
    .unwrap();

    let mut config = BazelrcConfig::default();
    config
        .parse_file(&root_rc, Some(&ws), &fs, "7.0.0")
        .unwrap();

    let (expanded, _) = expand_command_args(&config, "build", &[]).unwrap();
    assert_eq!(expanded, vec!["--subcommands", "--jobs=16", "-c", "opt"]);

    // Test loop detection
    fs.write_file(
        &ws.get_relative_str("loop1.bazelrc"),
        b"import %workspace%/loop2.bazelrc\n",
    )
    .unwrap();
    fs.write_file(
        &ws.get_relative_str("loop2.bazelrc"),
        b"import %workspace%/loop1.bazelrc\n",
    )
    .unwrap();

    let mut loop_config = BazelrcConfig::default();
    let err = loop_config
        .parse_file(
            &ws.get_relative_str("loop1.bazelrc"),
            Some(&ws),
            &fs,
            "7.0.0",
        )
        .unwrap_err();
    assert!(err.message.contains("Import loop detected:"));
}

#[test]
fn test_rc_try_import_and_version_conditional() {
    let fs = InMemoryFileSystem::default();
    let ws = PathFragment::create("/workspace");
    fs.create_directory_and_parents(&ws).unwrap();

    fs.write_file(&ws.get_relative_str("extra.bazelrc"), b"build --jobs=64\n")
        .unwrap();

    let rc_content = "\
try-import %workspace%/does_not_exist.bazelrc
try-import-if-bazel-version >=7.0.0 %workspace%/extra.bazelrc
try-import-if-bazel-version <6.0.0 %workspace%/old.bazelrc
build -c opt
";
    let mut config = BazelrcConfig::default();
    config
        .parse_str(
            rc_content,
            "/workspace/.bazelrc",
            &ws,
            &fs,
            &mut HashSet::new(),
        )
        .unwrap();

    let (expanded, _) = expand_command_args(&config, "build", &[]).unwrap();
    assert_eq!(expanded, vec!["--jobs=64", "-c", "opt"]);
}

#[test]
fn test_rc_discovery_order_and_ignore_all_rc() {
    let fs = InMemoryFileSystem::default();
    let ws = PathFragment::create("/workspace");
    fs.create_directory_and_parents(&ws).unwrap();

    fs.write_file(&ws.get_relative_str(".bazelrc"), b"build --jobs=8\n")
        .unwrap();
    fs.write_file(&ws.get_relative_str("custom.bazelrc"), b"build --jobs=16\n")
        .unwrap();

    let mut startup = StartupOptions::default();
    startup
        .bazelrc_files
        .push("/workspace/custom.bazelrc".to_string());

    let cwd = PathFragment::create("/workspace");
    let cfg =
        discover_and_load_rc_files(&mut startup, Some(&ws), None, &cwd, &fs, "7.0.0").unwrap();

    let (expanded, _) = expand_command_args(&cfg, "build", &[]).unwrap();
    assert_eq!(expanded, vec!["--jobs=8", "--jobs=16"]);

    // Test --ignore_all_rc_files ignores all rc files (including --bazelrc) matching Bazel
    let mut ignore_startup = StartupOptions {
        ignore_all_rc_files: true,
        bazelrc_files: vec!["/workspace/custom.bazelrc".to_string()],
        ..Default::default()
    };

    let ignore_cfg =
        discover_and_load_rc_files(&mut ignore_startup, Some(&ws), None, &cwd, &fs, "7.0.0")
            .unwrap();
    let (ignore_expanded, _) = expand_command_args(&ignore_cfg, "build", &[]).unwrap();
    assert_eq!(ignore_expanded, Vec::<String>::new());
}

#[test]
fn test_invocation_policy_enforcement() {
    let text_policy = r#"
flag_policies {
  flag_name: "test_output"
  commands: "test"
  set_value {
    flag_value: "all"
    behavior: FINAL_VALUE_IGNORE_OVERRIDES
  }
}
flag_policies {
  flag_name: "compilation_mode"
  commands: "build"
  disallow_values {
    disallowed_values: "dbg"
    new_value: "opt"
  }
}
"#;
    let policy = InvocationPolicy::parse(text_policy).unwrap();

    let mut parsed = ParsedCommandOptions::parse_for_command(
        "test",
        &[
            "--test_output=summary".to_string(),
            "-c".to_string(),
            "dbg".to_string(),
        ],
    )
    .unwrap();

    parsed.apply_invocation_policy(&policy, "test").unwrap();

    // FINAL_VALUE_IGNORE_OVERRIDES forced test_output to "all"
    assert_eq!(parsed.test_output, "all");
    // Disallowed "dbg" replaced by "opt"
    assert_eq!(parsed.compilation_mode, "opt");
}

#[test]
fn test_invocation_policy_throw_on_override() {
    let text_policy = r#"
flag_policies {
  flag_name: "subcommands"
  commands: "build"
  set_value {
    flag_value: "false"
    behavior: FINAL_VALUE_THROW_ON_OVERRIDE
  }
  custom_error_message: "Subcommands are strictly disallowed by company policy"
}
"#;
    let policy = InvocationPolicy::parse(text_policy).unwrap();

    let mut parsed =
        ParsedCommandOptions::parse_for_command("build", &["--subcommands".to_string()]).unwrap();

    let err = parsed
        .apply_invocation_policy(&policy, "build")
        .unwrap_err();
    assert_eq!(
        err.message,
        "User set a value for option '--subcommands' which is not permitted by the invocation policy. This flag value will always be overridden to [false]. Subcommands are strictly disallowed by company policy"
    );
}

#[test]
fn test_canonicalize_flags_command() {
    let args = vec![
        "--for_command=build".to_string(),
        "--".to_string(),
        "-c".to_string(),
        "opt".to_string(),
        "--subcommands=true".to_string(),
        "-k".to_string(),
    ];
    let canon = canonicalize_flags(&args).unwrap();
    assert!(canon.contains(&"--compilation_mode=opt".to_string()));
    // `subcommands` is a BoolOrEnum (not a `boolean`), so Bazel keeps `--subcommands=<value>`.
    assert!(canon.contains(&"--subcommands=true".to_string()));
    assert!(canon.contains(&"--keep_going=1".to_string()));
}

#[test]
fn test_rc_relative_bazelrc_against_cwd() {
    let fs = InMemoryFileSystem::default();
    let ws = PathFragment::create("/workspace");
    let cwd = PathFragment::create("/workspace/sub");
    fs.create_directory_and_parents(&cwd).unwrap();
    fs.write_file(
        &cwd.get_relative_str("my.rc"),
        b"build --verbose_failures\n",
    )
    .unwrap();

    let mut startup = StartupOptions::default();
    startup.bazelrc_files.push("my.rc".to_string());
    let config =
        discover_and_load_rc_files(&mut startup, Some(&ws), None, &cwd, &fs, "0.0.1").unwrap();
    assert!(config
        .sections
        .get("build")
        .unwrap()
        .iter()
        .any(|(flag, _)| flag == "--verbose_failures"));
}

#[test]
fn test_rc_unknown_startup_option_fatal() {
    let fs = InMemoryFileSystem::default();
    let ws = PathFragment::create("/workspace");
    let cwd = PathFragment::create("/workspace");
    fs.create_directory_and_parents(&ws).unwrap();
    fs.write_file(
        &ws.get_relative_str(".bazelrc"),
        b"startup --nosuchstartupflag\n",
    )
    .unwrap();

    let mut startup = StartupOptions::default();
    let err =
        discover_and_load_rc_files(&mut startup, Some(&ws), None, &cwd, &fs, "0.0.1").unwrap_err();
    assert!(
        err.message
            .contains("FATAL: Unknown startup option: '--nosuchstartupflag'"),
        "{}",
        err.message
    );
}

#[test]
fn test_rc_only_bazelrc_read_no_zelrc() {
    let fs = InMemoryFileSystem::default();
    let ws = PathFragment::create("/workspace");
    let cwd = PathFragment::create("/workspace");
    fs.create_directory_and_parents(&ws).unwrap();
    fs.write_file(
        &ws.get_relative_str(".zelrc"),
        b"build --verbose_failures\n",
    )
    .unwrap();

    let mut startup = StartupOptions::default();
    let config =
        discover_and_load_rc_files(&mut startup, Some(&ws), None, &cwd, &fs, "0.0.1").unwrap();
    assert!(!config.sections.contains_key("build"));
}

#[test]
fn test_canonicalize_flags_invocation_policy_malformed() {
    let args = vec!["--invocation_policy=malformed".to_string()];
    let err = canonicalize_flags(&args).unwrap_err();
    assert!(
        err.message
            .contains("Malformed value of --invocation_policy: malformed"),
        "{}",
        err.message
    );
}

#[test]
fn test_canonicalize_flags_options_before_double_dash_not_canonicalized() {
    let args = vec!["--keep_going".to_string()];
    let canon = canonicalize_flags(&args).unwrap();
    assert!(
        canon.is_empty(),
        "Options before double-dash must not be canonicalized: {canon:?}"
    );
}

#[test]
fn test_enable_platform_specific_config_post_expansion_and_last_wins() {
    let plat = get_platform_name();
    let mut rc = BazelrcConfig::default();
    rc.sections.insert(
        format!("build:{plat}"),
        vec![("--jobs=42".to_string(), "rc".to_string())],
    );
    rc.sections.insert(
        "build:enable_plat".to_string(),
        vec![(
            "--enable_platform_specific_config=yes".to_string(),
            "rc".to_string(),
        )],
    );
    rc.sections.insert(
        "build:disable_plat".to_string(),
        vec![(
            "--noenable_platform_specific_config".to_string(),
            "rc".to_string(),
        )],
    );

    // Config body enables platform-specific config
    let (expanded, _) =
        expand_command_args(&rc, "build", &["--config=enable_plat".to_string()]).unwrap();
    let parsed = ParsedCommandOptions::parse_for_command("build", &expanded).unwrap();
    assert_eq!(parsed.jobs, 42, "{expanded:?}");

    // Later --noenable_platform_specific_config disables earlier enable
    let (expanded2, _) = expand_command_args(
        &rc,
        "build",
        &[
            "--config=enable_plat".to_string(),
            "--noenable_platform_specific_config".to_string(),
        ],
    )
    .unwrap();
    let parsed2 = ParsedCommandOptions::parse_for_command("build", &expanded2).unwrap();
    assert_ne!(parsed2.jobs, 42, "{expanded2:?}");

    // Config body disables earlier enable
    let (expanded3, _) = expand_command_args(
        &rc,
        "build",
        &[
            "--enable_platform_specific_config=t".to_string(),
            "--config=disable_plat".to_string(),
        ],
    )
    .unwrap();
    let parsed3 = ParsedCommandOptions::parse_for_command("build", &expanded3).unwrap();
    assert_ne!(parsed3.jobs, 42, "{expanded3:?}");

    // Explicit --config=<plat> + --enable_platform_specific_config does not warn duplicate <plat>
    let (_exp4, warns4) = expand_command_args(
        &rc,
        "build",
        &[
            format!("--config={plat}"),
            "--enable_platform_specific_config".to_string(),
        ],
    )
    .unwrap();
    assert!(
        !warns4.iter().any(|w| w.contains("expanded more than once")),
        "{warns4:?}"
    );
}

#[test]
fn test_edit_options_priorities_and_commands() {
    // coverage forces --collect_code_coverage at SoftwareRequirement (beats --nocollect_code_coverage)
    // and sets --test_timeout=300,600,1200,3600 at ComputedDefault (overridden by CLI --test_timeout=10)
    let cov = ParsedCommandOptions::parse_for_command(
        "coverage",
        &[
            "--nocollect_code_coverage".to_string(),
            "--test_timeout=10".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(cov.get_bool("collect_code_coverage"), Some(true));
    assert_eq!(cov.parsed_options["test_timeout"].raw_values, vec!["10"]);

    let cov_default = ParsedCommandOptions::parse_for_command("coverage", &[]).unwrap();
    assert_eq!(
        cov_default.parsed_options["test_timeout"].raw_values,
        vec!["300,600,1200,3600"]
    );

    // test --test_output=streamed forces SoftwareRequirement sharding/strategy
    let streamed = ParsedCommandOptions::parse_for_command(
        "test",
        &[
            "--test_output=streamed".to_string(),
            "--test_sharding_strategy=explicit".to_string(),
            "--test_strategy=standalone".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(streamed.get_str("test_sharding_strategy"), Some("disabled"));
    assert_eq!(streamed.get_str("test_strategy"), Some("exclusive"));

    // cquery forces nobuild, build_manual_tests, noexpand_test_suites, nobuild_tests_only, output=transitions
    let cq = ParsedCommandOptions::parse_for_command(
        "cquery",
        &[
            "--transitions=lite".to_string(),
            "--show_config_fragments=direct".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(cq.get_bool("build"), Some(false));
    assert_eq!(cq.get_bool("build_manual_tests"), Some(true));
    assert_eq!(cq.get_bool("expand_test_suites"), Some(false));
    assert_eq!(cq.get_bool("build_tests_only"), Some(false));
    assert_eq!(cq.get_str("output"), Some("transitions"));
    assert_eq!(
        cq.get_str("include_config_fragments_provider"),
        Some("direct")
    );

    // aquery forces --nobuild
    let aq = ParsedCommandOptions::parse_for_command("aquery", &[]).unwrap();
    assert_eq!(aq.get_bool("build"), Some(false));
}

#[test]
fn test_starlark_flag_syntax_and_non_analysis_commands() {
    // Bazel 9.3.2 `OptionsParserImpl` applies `STARLARK_SKIPPED_PREFIXES` (`--//`, `--@`,
    // `--no//`, `--no@`, including canonical `--@@` and `--no@@`) on ALL commands, including
    // non-analysis commands (`query`, `shutdown`, `version`, `info`, `clean`, `mod`).
    let starlark_args = vec![
        "--@rules_go//go/config:pure".to_string(),
        "--//pkg:flag=val".to_string(),
        "--no//pkg:bflag".to_string(),
        "--no@repo//pkg:flag".to_string(),
        "--@@canon//pkg:flag".to_string(),
        "--no@@canon//pkg:neg_flag".to_string(),
        "--@@canon//pkg:str_flag=hello".to_string(),
    ];
    for cmd in [
        "query", "shutdown", "version", "info", "clean", "mod", "build",
    ] {
        let mut args = starlark_args.clone();
        if cmd == "query" || cmd == "build" {
            args.push("//...".to_string());
        }
        let parsed = ParsedCommandOptions::parse_for_command(cmd, &args)
            .unwrap_or_else(|e| panic!("{cmd} should accept Starlark flags: {}", e.message));
        assert_eq!(
            parsed
                .starlark_options
                .get("@rules_go//go/config:pure")
                .map(String::as_str),
            Some("true"),
            "{cmd}"
        );
        assert_eq!(
            parsed
                .starlark_options
                .get("//pkg:flag")
                .map(String::as_str),
            Some("val"),
            "{cmd}"
        );
        assert_eq!(
            parsed
                .starlark_options
                .get("//pkg:bflag")
                .map(String::as_str),
            Some("false"),
            "{cmd}"
        );
        assert_eq!(
            parsed
                .starlark_options
                .get("@repo//pkg:flag")
                .map(String::as_str),
            Some("false"),
            "{cmd}"
        );
        assert_eq!(
            parsed
                .starlark_options
                .get("@@canon//pkg:flag")
                .map(String::as_str),
            Some("true"),
            "{cmd}"
        );
        assert_eq!(
            parsed
                .starlark_options
                .get("@@canon//pkg:neg_flag")
                .map(String::as_str),
            Some("false"),
            "{cmd}"
        );
        assert_eq!(
            parsed
                .starlark_options
                .get("@@canon//pkg:str_flag")
                .map(String::as_str),
            Some("hello"),
            "{cmd}"
        );
        if cmd == "query" || cmd == "build" {
            assert_eq!(parsed.targets, vec!["//..."], "{cmd}");
        } else {
            assert!(
                parsed.targets.is_empty(),
                "{cmd} should have no residue targets: {:?}",
                parsed.targets
            );
        }

        // Truly invalid non-Starlark CLI flags must still be rejected.
        let err = ParsedCommandOptions::parse_for_command(
            cmd,
            &["--totally_invalid_non_starlark_flag".to_string()],
        )
        .unwrap_err();
        assert!(
            err.message
                .contains("Unrecognized option: --totally_invalid_non_starlark_flag"),
            "{cmd}: {}",
            err.message
        );

        // Single-dash `-@` / `-//` must still be rejected with the Starlark syntax hint.
        let single_dash_err = ParsedCommandOptions::parse_for_command(
            cmd,
            &["-@rules_go//go/config:pure".to_string()],
        )
        .unwrap_err();
        assert!(
            single_dash_err
                .message
                .contains("always start with '--', not '-'"),
            "{cmd}: {}",
            single_dash_err.message
        );
    }

    // `--//command_line_option:...` is skipped on non-analyzing commands without taking effect.
    let q_clo = ParsedCommandOptions::parse_for_command(
        "query",
        &[
            "--//command_line_option:output=xml".to_string(),
            "--//command_line_option:copt=-O2".to_string(),
            "//...".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(q_clo.query_output_format, "label");
    assert_eq!(q_clo.targets, vec!["//..."]);

    // --no//pkg:flag=value keeps `no//pkg:flag` as the name
    let parsed = ParsedCommandOptions::parse_for_command(
        "build",
        &[
            "--no//pkg:flag=val".to_string(),
            "--//pkg:bare".to_string(),
            "5".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(parsed.raw_starlark_args[0].flag_name, "no//pkg:flag");
    assert_eq!(parsed.raw_starlark_args[0].value.as_deref(), Some("val"));
    assert!(!parsed.raw_starlark_args[0].negated);
    assert_eq!(parsed.raw_starlark_args[1].flag_name, "//pkg:bare");
    assert_eq!(parsed.raw_starlark_args[1].value, None);
    assert_eq!(
        parsed.raw_starlark_args[1].next_non_flag_token.as_deref(),
        Some("5")
    );
}

#[test]
fn test_common_rc_starlark_flags_across_non_analysis_and_build_commands() {
    let fs = InMemoryFileSystem::default();
    let ws = PathFragment::create("/workspace");
    fs.create_directory_and_parents(&ws).unwrap();
    let rc_content = "\
common --@rules_go//go/config:pure
common --//pkg:flag=val
common --no@repo//pkg:flag
common --@@canon//pkg:flag
common --no@@canon//pkg:neg_flag
common --copt=-O2
";
    let mut rc = BazelrcConfig::default();
    let mut visited = HashSet::new();
    rc.parse_str(rc_content, "/workspace/.bazelrc", &ws, &fs, &mut visited)
        .unwrap();

    for cmd in [
        "query", "shutdown", "version", "info", "clean", "mod", "build",
    ] {
        let cli: Vec<String> = match cmd {
            "query" | "build" => vec!["//...".to_string()],
            "mod" => vec!["deps".to_string()],
            _ => vec![],
        };
        let (expanded, notes) = rc
            .expand_command_args_with_diagnostics(cmd, &cli)
            .unwrap_or_else(|e| panic!("expand failed for {cmd}: {}", e.message));

        // Starlark flags are never reported as "Ignored as unsupported" by `common`.
        for note in &notes {
            if let Some((_, ignored_line)) = note.split_once("Ignored as unsupported") {
                assert!(
                    !ignored_line.contains("--@rules_go//go/config:pure")
                        && !ignored_line.contains("--//pkg:flag=val")
                        && !ignored_line.contains("--no@repo//pkg:flag")
                        && !ignored_line.contains("--@@canon//pkg:flag")
                        && !ignored_line.contains("--no@@canon//pkg:neg_flag"),
                    "{cmd} unexpectedly marked Starlark flag ignored: {note}"
                );
            }
        }
        // Build-only native `--copt=-O2` IS ignored on commands that don't support it.
        if matches!(cmd, "query" | "shutdown" | "version" | "mod") {
            assert!(
                notes
                    .iter()
                    .any(|n| n.contains(&format!("Ignored as unsupported by '{cmd}': --copt=-O2"))),
                "{cmd} should ignore --copt=-O2 in common: {notes:?}"
            );
        }

        let parsed = ParsedCommandOptions::parse_for_command(cmd, &expanded)
            .unwrap_or_else(|e| panic!("parse failed for {cmd}: {}", e.message));
        assert_eq!(
            parsed
                .starlark_options
                .get("@rules_go//go/config:pure")
                .map(String::as_str),
            Some("true"),
            "{cmd}"
        );
        assert_eq!(
            parsed
                .starlark_options
                .get("//pkg:flag")
                .map(String::as_str),
            Some("val"),
            "{cmd}"
        );
        assert_eq!(
            parsed
                .starlark_options
                .get("@repo//pkg:flag")
                .map(String::as_str),
            Some("false"),
            "{cmd}"
        );
        assert_eq!(
            parsed
                .starlark_options
                .get("@@canon//pkg:flag")
                .map(String::as_str),
            Some("true"),
            "{cmd}"
        );
        assert_eq!(
            parsed
                .starlark_options
                .get("@@canon//pkg:neg_flag")
                .map(String::as_str),
            Some("false"),
            "{cmd}"
        );
        match cmd {
            "query" | "build" => assert_eq!(parsed.targets, vec!["//..."]),
            "mod" => assert_eq!(parsed.targets, vec!["deps"]),
            _ => assert!(parsed.targets.is_empty(), "{cmd}: {:?}", parsed.targets),
        }
    }

    // Truly unrecognized flag in `common` is still rejected on every command.
    let mut bad_rc = BazelrcConfig::default();
    let mut bad_visited = HashSet::new();
    bad_rc
        .parse_str(
            "common --not_a_real_flag_anywhere\n",
            "/workspace/.bazelrc",
            &ws,
            &fs,
            &mut bad_visited,
        )
        .unwrap();
    for cmd in ["query", "shutdown", "version", "info", "build"] {
        let expanded = bad_rc.expand_command_args(cmd, &[]).unwrap();
        let err = ParsedCommandOptions::parse_for_command(cmd, &expanded).unwrap_err();
        assert!(
            err.message
                .contains("Unrecognized option: --not_a_real_flag_anywhere"),
            "{cmd}: {}",
            err.message
        );
    }

    // `common --flag_alias` + `common --<alias>` works on commands supporting `flag_alias`
    // (`query`, `info`, `build`) and rejects `--<alias>` on commands without `flag_alias` (`version`).
    let mut alias_rc = BazelrcConfig::default();
    let mut alias_visited = HashSet::new();
    alias_rc
        .parse_str(
            "common --flag_alias=pure=@rules_go//go/config:pure\ncommon --pure\n",
            "/workspace/.bazelrc",
            &ws,
            &fs,
            &mut alias_visited,
        )
        .unwrap();
    for cmd in ["query", "info", "build"] {
        let expanded = alias_rc.expand_command_args(cmd, &[]).unwrap();
        let parsed = ParsedCommandOptions::parse_for_command(cmd, &expanded)
            .unwrap_or_else(|e| panic!("{cmd}: {}", e.message));
        assert_eq!(
            parsed
                .starlark_options
                .get("@rules_go//go/config:pure")
                .map(String::as_str),
            Some("true"),
            "{cmd}"
        );
    }
    let ver_expanded = alias_rc.expand_command_args("version", &[]).unwrap();
    let ver_err = ParsedCommandOptions::parse_for_command("version", &ver_expanded).unwrap_err();
    assert!(
        ver_err.message.contains("Unrecognized option: --pure"),
        "{}",
        ver_err.message
    );

    // `canonicalize-flags` accepts Starlark flags both before `--` and for non-analysis `--for_command`.
    let canon_before = canonicalize_flags(&[
        "--@rules_go//go/config:pure".to_string(),
        "--".to_string(),
        "--jobs=4".to_string(),
    ])
    .unwrap();
    assert_eq!(canon_before, vec!["--jobs=4"]);
    let canon_query = canonicalize_flags(&[
        "--for_command=query".to_string(),
        "--".to_string(),
        "--//pkg:flag=val".to_string(),
    ])
    .unwrap();
    assert_eq!(canon_query, vec!["--//pkg:flag=val"]);
}

#[test]
fn test_extract_client_env_both_forms_and_empty_when_absent() {
    assert!(ParsedCommandOptions::extract_client_env(&["//a:b".to_string()]).is_empty());
    let env = ParsedCommandOptions::extract_client_env(&[
        "--client_env=A=1=2".to_string(),
        "--client_env".to_string(),
        "B=".to_string(),
        "--client_env".to_string(),
        "A=override".to_string(),
        "--".to_string(),
        "--client_env=C=ignored".to_string(),
    ]);
    assert_eq!(env.get("A").map(String::as_str), Some("override"));
    assert_eq!(env.get("B").map(String::as_str), Some(""));
    assert!(!env.contains_key("C"));
}

#[test]
fn test_path_fragment_converter_expands_tilde_and_normalizes() {
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty() {
        let parsed = ParsedCommandOptions::parse_for_command(
            "build",
            &[
                "--profile=~/subdir/../trace.json.gz".to_string(),
                "--client_cwd=~/ws/./sub".to_string(),
            ],
        )
        .unwrap();
        let norm_home = zel_vfs::PathFragment::create(&home)
            .path_string()
            .to_string();
        assert_eq!(
            parsed.get_str("profile"),
            Some(format!("{norm_home}/trace.json.gz").as_str())
        );
        assert_eq!(
            parsed
                .profile
                .as_ref()
                .map(zel_vfs::PathFragment::path_string),
            Some(format!("{norm_home}/trace.json.gz").as_str())
        );
        assert_eq!(
            parsed.get_str("client_cwd"),
            Some(format!("{norm_home}/ws/sub").as_str())
        );

        let (startup, _, _) = zel_options::split_command_line(&[
            "--output_base=~/my_ob/./nested/..".to_string(),
            "build".to_string(),
        ])
        .unwrap();
        assert_eq!(
            startup
                .output_base
                .as_ref()
                .map(zel_vfs::PathFragment::path_string),
            Some(format!("{norm_home}/my_ob").as_str())
        );
    }

    // `--client_env=HOME=...` (and `USERPROFILE` fallback when `HOME` is empty) overrides process
    // `HOME` for `PathFragmentConverter` / `EmptyToNullPathFragmentConverter` regardless of flag order.
    let parsed_client_home = ParsedCommandOptions::parse_for_command(
        "build",
        &[
            "--workspace_status_command=~/ws/status.sh".to_string(),
            "--execution_log_json_file=~/logs/exec.json".to_string(),
            "--client_env=HOME=/custom/client_home".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(
        parsed_client_home.get_str("workspace_status_command"),
        Some("/custom/client_home/ws/status.sh")
    );
    assert_eq!(
        parsed_client_home.get_str("execution_log_json_file"),
        Some("/custom/client_home/logs/exec.json")
    );

    let parsed_userprofile = ParsedCommandOptions::parse_for_command(
        "build",
        &[
            "--client_env=HOME=".to_string(),
            "--client_env=USERPROFILE=/users/win_alice".to_string(),
            "--workspace_status_command=~/ws/status.bat".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(
        parsed_userprofile.get_str("workspace_status_command"),
        Some("/users/win_alice/ws/status.bat")
    );
}

#[test]
fn test_uuid_converter_empty_null_and_signed_long_bounds() {
    // Empty --invocation_id converts to null (None) so env fallback can apply.
    let parsed =
        ParsedCommandOptions::parse_for_command("build", &["--invocation_id=".to_string()])
            .unwrap();
    assert_eq!(parsed.get_str("invocation_id"), None);

    // 16 hex digits exceeding i64::MAX (MSB set) is rejected by Java's Long.parseLong(..., 16).
    let err = ParsedCommandOptions::parse_for_command(
        "build",
        &["--invocation_id=ffffffffffffffff-1-1-1-1".to_string()],
    )
    .unwrap_err();
    assert!(
        err.message.contains("is not a value UUID"),
        "{}",
        err.message
    );

    // 15 hex digits (within signed i64) is accepted.
    let ok = ParsedCommandOptions::parse_for_command(
        "build",
        &["--invocation_id=7fffffffffffffff-1-1-1-1".to_string()],
    )
    .unwrap();
    assert_eq!(
        ok.get_str("invocation_id"),
        Some("7fffffffffffffff-1-1-1-1")
    );
}

#[test]
fn test_command_line_option_pseudo_package_rewrites_to_native() {
    let parsed = ParsedCommandOptions::parse_for_command(
        "build",
        &[
            "--//command_line_option:jobs=6".to_string(),
            "--@//command_line_option:keep_going".to_string(),
            "--@@//command_line_option:compilation_mode=opt".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(parsed.jobs, 6);
    assert!(parsed.keep_going);
    assert_eq!(parsed.compilation_mode, "opt");

    let parsed_neg = ParsedCommandOptions::parse_for_command(
        "build",
        &[
            "-k".to_string(),
            "--no//command_line_option:keep_going".to_string(),
        ],
    )
    .unwrap();
    assert!(!parsed_neg.keep_going);

    // Empty target name in --//command_line_option:=val must fail.
    let bad_empty = ParsedCommandOptions::parse_for_command(
        "build",
        &["--//command_line_option:=val".to_string()],
    )
    .unwrap_err();
    assert!(
        bad_empty.message.contains("empty target name")
            || bad_empty.message.contains("Error loading option"),
        "{}",
        bad_empty.message
    );

    // Non-boolean --//command_line_option:jobs without `=` does not consume the next token.
    let missing_eq = ParsedCommandOptions::parse_for_command(
        "build",
        &["--//command_line_option:jobs".to_string(), "6".to_string()],
    )
    .unwrap_err();
    assert!(
        missing_eq
            .message
            .contains("Did you mean --//command_line_option:jobs=6?"),
        "{}",
        missing_eq.message
    );
}

#[test]
fn test_default_override_applies_rc_options_and_validates_two_token_form() {
    // `--rc_source` / `--default_override` apply to `canonicalize-flags` itself (including
    // `--for_command`, `--flag_alias`, and pre-`--` `--config` expansions) and are NOT emitted
    // as canonicalized residue flags (`CanonicalizeCommand.exec` + `BlazeOptionHandler`).
    let flags = zel_options::canonicalize_flags(&[
        "--rc_source=/path/to/.bazelrc".to_string(),
        "--default_override=0:canonicalize-flags=--for_command=cquery".to_string(),
        "--default_override=0:build=--jobs=8".to_string(),
        "--default_override=0:build=--flag_alias=drink=//pkg:type".to_string(),
        "--default_override=0:common=--flag_alias=snack=//pkg:food".to_string(),
        "--".to_string(),
        "--output=label".to_string(),
        "--drink=coffee".to_string(),
        "--snack=tea".to_string(),
    ])
    .unwrap();
    assert_eq!(
        flags,
        vec!["--output=label", "--//pkg:type=coffee", "--//pkg:food=tea",]
    );

    // Pre-`--` `--config` expands against `rc_cfg`, while `--config` after `--` stays unexpanded.
    let cfg_flags = zel_options::canonicalize_flags(&[
        "--rc_source=/path/to/.bazelrc".to_string(),
        "--default_override=0:canonicalize-flags:q=--for_command=query".to_string(),
        "--default_override=0:build:opt=-c".to_string(),
        "--default_override=0:build:opt=opt".to_string(),
        "--config=q".to_string(),
        "--".to_string(),
        "--output=label".to_string(),
        "--config=opt".to_string(),
    ])
    .unwrap();
    assert_eq!(cfg_flags, vec!["--output=label", "--config=opt"]);

    // `--flag_alias` in `.bazelrc` is disallowed outside `build`, `common`, and `always`.
    for disallowed in [
        "0:test=--flag_alias=drink=//pkg:type",
        "0:build:foo=--flag_alias=drink=//pkg:type",
    ] {
        let err = zel_options::canonicalize_flags(&[
            "--rc_source=/path/to/.bazelrc".to_string(),
            format!("--default_override={disallowed}"),
            "--".to_string(),
            "--drink=coffee".to_string(),
        ])
        .unwrap_err();
        assert!(
            err.message.contains(
                "disallowed. --flag_alias only supports these commands: build, common, always"
            ),
            "{}",
            err.message
        );
    }

    // Two-token --default_override with invalid format fails.
    let bad = zel_options::canonicalize_flags(&[
        "--".to_string(),
        "--default_override".to_string(),
        "not_valid".to_string(),
    ])
    .unwrap_err();
    assert!(
        bad.message
            .contains("option overrides must be in form rcfile:command=option"),
        "{}",
        bad.message
    );

    // Flag alias before `--` in canonicalize-flags rewrites alias after `--`.
    let aliased = zel_options::canonicalize_flags(&[
        "--flag_alias=my_flag=//pkg:setting".to_string(),
        "--".to_string(),
        "--my_flag=custom".to_string(),
    ])
    .unwrap();
    assert_eq!(aliased, vec!["--//pkg:setting=custom"]);
}

#[test]
fn test_common_config_reports_ignored_unsupported_options() {
    let mut rc = BazelrcConfig::default();
    rc.sections.insert(
        "common:ci".to_string(),
        vec![
            ("--keep_going".to_string(), "/ws/.bazelrc".to_string()),
            ("--jobs=4".to_string(), "/ws/.bazelrc".to_string()),
        ],
    );
    let (expanded, notes) =
        zel_options::expand_command_args(&rc, "query", &["--config=ci".to_string()]).unwrap();
    assert_eq!(expanded, vec!["--keep_going"]);
    assert!(
        notes
            .iter()
            .any(|n| n.contains("Ignored as unsupported by 'query': --jobs=4")),
        "{notes:?}"
    );
}

#[test]
fn test_semver_precedence_tilde_ranges_and_invalid_versions() {
    let ordered = [
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0",
        "1.2.3-zzz",
        "1.2.3",
    ];
    let parsed: Vec<SemVer> = ordered
        .iter()
        .map(|s| str::parse::<SemVer>(s).ok().unwrap())
        .collect();
    for i in 0..parsed.len() {
        for j in (i + 1)..parsed.len() {
            assert!(
                parsed[i] < parsed[j],
                "expected {} < {}",
                ordered[i],
                ordered[j]
            );
        }
    }
    // Build metadata is accepted and ignored in comparisons.
    assert_eq!(
        str::parse::<SemVer>("1.2.3+20130313144700").ok().unwrap(),
        str::parse::<SemVer>("1.2.3+exp.sha.5114f85").ok().unwrap()
    );
    // NextMinorVersion and tilde semantics (~X.Y.Z, ~X.Y -> < X.(Y+1).0; ~X -> < (X+1).0.0).
    assert!(eval_bazel_version_condition("~1.2.3", "1.2.9").unwrap());
    assert!(!eval_bazel_version_condition("~1.2.3", "1.3.0").unwrap());
    assert!(eval_bazel_version_condition("~1.2", "1.2.5").unwrap());
    assert!(!eval_bazel_version_condition("~1.2", "1.3.0").unwrap());
    assert!(eval_bazel_version_condition("~8", "8.3.0").unwrap());
    assert!(!eval_bazel_version_condition("~8", "9.0.0").unwrap());
    assert!(!eval_bazel_version_condition("~8.2.4-beta", "8.2.4-alpha").unwrap());
    assert!(eval_bazel_version_condition("~8.2.4-beta", "8.2.4-rc.1").unwrap());
    assert!(eval_bazel_version_condition("~8.2.4-beta", "8.2.4").unwrap());
    assert!(!eval_bazel_version_condition("~8.2.4-beta", "8.3.0").unwrap());
    // Unparseable current build label skips conditional imports.
    assert!(!eval_bazel_version_condition(">=7.0.0", "no_version").unwrap());
    // Leading 'v' is rejected with Bazel's error wording.
    assert!(eval_bazel_version_condition(">=v8.4.2", "8.4.2")
        .unwrap_err()
        .contains("Could not parse version 'v8.4.2' as a valid semantic version"));
    assert!(eval_bazel_version_condition("~v1.2.3", "1.2.3")
        .unwrap_err()
        .contains("Could not parse the tilde range version 'v1.2.3'"));
}

#[test]
fn test_rc_startup_os_section_single_quote_backslash_and_missing_import() {
    assert_eq!(tokenize_rc_line(r"'a\ b' 'end\"), vec!["a b", "end"]);

    let fs = InMemoryFileSystem::default();
    let ws = PathFragment::create("/workspace");
    fs.create_directory_and_parents(&ws).unwrap();
    let plat = get_platform_name();
    fs.write_file(
        &ws.get_relative_str(".bazelrc"),
        format!("startup --max_idle_secs=1\nstartup:{plat} --max_idle_secs=42\n").as_bytes(),
    )
    .unwrap();

    let mut startup = StartupOptions::default();
    discover_and_load_rc_files(&mut startup, Some(&ws), None, &ws, &fs, "9.3.2").unwrap();
    assert_eq!(startup.max_idle_secs, 42);
    assert_eq!(startup.raw_tagged_options.len(), 2);

    fs.write_file(&ws.get_relative_str("bad.rc"), b"import somefile\n")
        .unwrap();
    let mut cfg = BazelrcConfig::default();
    let err = cfg
        .parse_file(&ws.get_relative_str("bad.rc"), Some(&ws), &fs, "9.3.2")
        .unwrap_err();
    assert!(
        err.message
            .contains("Unexpected error reading config file 'somefile'"),
        "{}",
        err.message
    );
}

#[test]
fn test_startup_tilde_expansion_and_policy_use_default_and_append() {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            let mut s = StartupOptions::default();
            s.apply_flag("--output_user_root=~/zel_sub", "command line")
                .unwrap();
            assert_eq!(
                s.output_user_root.as_ref().unwrap().path_string(),
                PathFragment::create(&format!("{}/zel_sub", home.trim_end_matches(['/', '\\'])))
                    .path_string()
            );
            s.apply_flag("--output_user_root=~", "command line")
                .unwrap();
            assert_eq!(
                s.output_user_root.as_ref().unwrap().path_string(),
                PathFragment::create(&home).path_string()
            );
        }
    }

    // UseDefault resets legacy fields and removes canonical flags.
    let policy = InvocationPolicy::parse(
        r#"
flag_policies {
  flag_name: "compilation_mode"
  use_default {}
}
flag_policies {
  flag_name: "copt"
  set_value {
    flag_value: "-DFROM_POLICY"
    behavior: APPEND
  }
}
"#,
    )
    .unwrap();
    let mut parsed = ParsedCommandOptions::parse_for_command(
        "build",
        &[
            "-c".to_string(),
            "opt".to_string(),
            "--copt=-DFROM_USER".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(parsed.compilation_mode, "opt");
    parsed.apply_invocation_policy(&policy, "build").unwrap();
    assert_eq!(parsed.compilation_mode, "fastbuild");
    assert!(!parsed
        .canonical_flags
        .iter()
        .any(|f| f.starts_with("--compilation_mode=")));
    assert_eq!(
        parsed.parsed_options["copt"].value,
        OptionValue::List(vec![
            OptionValue::String("-DFROM_USER".to_string()),
            OptionValue::String("-DFROM_POLICY".to_string()),
        ])
    );
}

#[test]
fn test_empty_to_null_path_fragment_converter_returns_void() {
    let parsed = ParsedCommandOptions::parse_for_command(
        "build",
        &[
            "--execution_log_binary_file=".to_string(),
            "--execution_log_compact_file=".to_string(),
            "--execution_log_json_file=/tmp/exec.json".to_string(),
            "--execution_log_json_file=".to_string(),
            "--remote_grpc_log=test.log".to_string(),
            "--remote_grpc_log=".to_string(),
            "--remote_grpc_service_config=".to_string(),
        ],
    )
    .unwrap();

    for flag in [
        "execution_log_binary_file",
        "execution_log_compact_file",
        "execution_log_json_file",
        "remote_grpc_log",
        "remote_grpc_service_config",
    ] {
        assert_eq!(
            parsed.parsed_options[flag].value,
            zel_options::OptionValue::Void,
            "{flag} should convert empty input to OptionValue::Void"
        );
        assert_eq!(
            parsed.get_str(flag),
            None,
            "{flag} get_str should be None when empty"
        );
    }

    let non_empty = ParsedCommandOptions::parse_for_command(
        "build",
        &["--remote_grpc_log=dir/sub/../grpc.log".to_string()],
    )
    .unwrap();
    assert_eq!(non_empty.get_str("remote_grpc_log"), Some("dir/grpc.log"));
}

#[test]
fn test_comma_separated_list_converter_and_execution_info_modifier() {
    let parsed = ParsedCommandOptions::parse_for_command(
        "build",
        &[
            "--extra_execution_platforms=plat_a,plat_b".to_string(),
            "--extra_toolchains=t1,t2".to_string(),
            "--extra_toolchains=t3".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(
        parsed.parsed_options["extra_execution_platforms"].value,
        OptionValue::List(vec![
            OptionValue::String("plat_a".to_string()),
            OptionValue::String("plat_b".to_string()),
        ])
    );
    assert_eq!(
        parsed.parsed_options["extra_toolchains"].value,
        OptionValue::List(vec![
            OptionValue::String("t1".to_string()),
            OptionValue::String("t2".to_string()),
            OptionValue::String("t3".to_string()),
        ])
    );

    let add_mod = ExecutionInfoModifier::from_flag_values(
        ["Genrule=+x,.*=+y,CppCompile=+z", "Genrule=-x"],
        true,
    )
    .unwrap();
    let mut info = std::collections::BTreeMap::new();
    add_mod.apply("Genrule", &mut info);
    assert_eq!(info.keys().cloned().collect::<Vec<_>>(), vec!["y"]);
    let mut cc_info = std::collections::BTreeMap::new();
    add_mod.apply("CppCompile", &mut cc_info);
    assert_eq!(cc_info.keys().cloned().collect::<Vec<_>>(), vec!["y", "z"]);

    let non_add =
        ExecutionInfoModifier::from_flag_values(["OtherAction=+o", "Genrule=+g"], false).unwrap();
    assert!(!non_add.matches("OtherAction"));
    assert!(non_add.matches("Genrule"));
}

#[test]
fn test_startup_help_flags_empty_command_and_absolute_paths() {
    // `-help`, `--help`, and `-h` all dispatch to `help` and preserve trailing arguments.
    for flag in ["-help", "--help", "-h"] {
        let (_, cmd, args) = split_command_line(&[flag.to_string(), "build".to_string()]).unwrap();
        assert_eq!(cmd, "help");
        assert_eq!(args, vec!["build"]);
    }

    // Explicit empty command token fails during `split_command_line` before rc loading.
    let err = split_command_line(&[String::new()]).unwrap_err();
    assert!(
        err.message.contains("Command cannot be the empty string."),
        "{}",
        err.message
    );

    // `absolute_path_from_flag` handles `""`, `~`, `~/...`, `~sub`, and relative paths.
    let cwd = PathFragment::create("/work/sub");
    assert_eq!(
        absolute_path_from_flag("", &cwd, Some("/home/u")),
        PathFragment::create("/work/sub")
    );
    assert_eq!(
        absolute_path_from_flag("~", &cwd, Some("/home/u")),
        PathFragment::create("/home/u")
    );
    assert_eq!(
        absolute_path_from_flag("~/ob", &cwd, Some("/home/u")),
        PathFragment::create("/home/u/ob")
    );
    assert_eq!(
        absolute_path_from_flag("rel/ob", &cwd, Some("/home/u")),
        PathFragment::create("/work/sub/rel/ob")
    );

    // CLI startup options outrank `.bazelrc` startup options (`startup` and `startup:<os>`).
    let fs = InMemoryFileSystem::default();
    let ws = PathFragment::create("/workspace");
    fs.create_directory_and_parents(&ws).unwrap();
    let plat = get_platform_name();
    fs.write_file(
        &ws.get_relative_str(".bazelrc"),
        format!("startup --max_idle_secs=999 --output_base rel_ob\nstartup:{plat} --quiet\n")
            .as_bytes(),
    )
    .unwrap();
    let (mut startup, cmd, _) =
        split_command_line(&["--max_idle_secs=42".to_string(), "build".to_string()]).unwrap();
    assert_eq!(cmd, "build");
    discover_and_load_rc_files(&mut startup, Some(&ws), Some("/home/u"), &cwd, &fs, "9.3.2")
        .unwrap();
    assert_eq!(startup.max_idle_secs, 42);
    assert!(startup.quiet);
    assert_eq!(
        startup.output_base,
        Some(PathFragment::create("/work/sub/rel_ob"))
    );
}
