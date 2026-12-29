//! Standalone test strategy: runs tests through Bazel's real `tools/test/test-setup.sh`
//! (embedded verbatim), with the environment from `TestRunnerAction`, sharding, `--runs_per_test`,
//! flaky attempts, timeouts and Bazel-format summaries (`TestSummaryPrinter`,
//! `TerminalTestResultNotifier`).

use crate::test_status::{self, TestResultData};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use zel_sandbox::{Spawn, SpawnStatus};
use zel_vfs::typed_paths::ExecPath;
use zel_vfs::PathFragment;

/// Bazel's `tools/test/test-setup.sh`, embedded verbatim.
pub const TEST_SETUP_SH: &str = include_str!("../resources/test-setup.sh");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TestStatus {
    #[default]
    NoStatus = 0,
    Passed = 1,
    Flaky = 2,
    Timeout = 3,
    Failed = 4,
    Incomplete = 5,
    RemoteFailure = 6,
    FailedToBuild = 7,
    BlazeHaltedBeforeTesting = 8,
}

impl TestStatus {
    pub fn name(self) -> &'static str {
        match self {
            Self::NoStatus => "NO STATUS",
            Self::Passed => "PASSED",
            Self::Flaky => "FLAKY",
            Self::Timeout => "TIMEOUT",
            Self::Failed => "FAILED",
            Self::Incomplete => "INCOMPLETE",
            Self::RemoteFailure => "REMOTE FAILURE",
            Self::FailedToBuild => "FAILED TO BUILD",
            Self::BlazeHaltedBeforeTesting => "BLAZE HALTED BEFORE TESTING",
        }
    }
    /// `TestResult.isBlazeTestStatusPassed`: `PASSED` or `FLAKY`.
    pub fn is_passed(self) -> bool {
        matches!(self, Self::Passed | Self::Flaky)
    }
    /// `TestResultAggregator.aggregateStatus`: the status with the larger `BlazeTestStatus`
    /// number takes precedence.
    pub fn aggregate(self, other: Self) -> Self {
        if (self as i32) > (other as i32) {
            self
        } else {
            other
        }
    }
    fn from_i32(v: u64) -> Self {
        match v {
            1 => Self::Passed,
            2 => Self::Flaky,
            3 => Self::Timeout,
            4 => Self::Failed,
            5 => Self::Incomplete,
            6 => Self::RemoteFailure,
            7 => Self::FailedToBuild,
            8 => Self::BlazeHaltedBeforeTesting,
            _ => Self::NoStatus,
        }
    }
}

/// Default timeouts by size, in seconds (`TestTimeout`): small 60, medium 300, large 900, enormous 3600.
pub fn default_timeout_for_size(size: &str) -> u64 {
    match size {
        "small" => 60,
        "large" => 900,
        "enormous" => 3600,
        _ => 300,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CancelConcurrentTests {
    #[default]
    Never,
    OnFailed,
    OnPassed,
}

#[derive(Debug, Clone)]
pub struct TestSpec {
    pub label: String,
    pub exe_path: PathBuf,
    /// Test executable path relative to `$TEST_SRCDIR/$TEST_WORKSPACE`.
    pub exe_runfiles_path: String,
    /// `<exe>.runfiles`
    pub runfiles_dir: PathBuf,
    pub exec_root: PathBuf,
    pub workspace_name: String,
    /// `bazel-testlogs/<pkg>/<name>`
    pub test_log_dir: PathBuf,
    pub size: String,
    pub timeout_secs: u64,
    pub shard_count: u32,
    pub runs_per_test: u32,
    pub flaky_attempts: u32,
    pub runs_per_test_detects_flakes: bool,
    pub cancel_concurrent_tests: CancelConcurrentTests,
    pub run_under: Option<String>,
    pub args: Vec<String>,
    /// The rule-specified test environment, already resolved against the client environment
    /// (`TestRunnerAction.getExtraTestEnv`: `RunEnvironmentInfo`, or `env`/`env_inherit` of native
    /// rules); applied after `--action_env` and `--test_env`.
    pub env: BTreeMap<String, String>,
    /// The configuration-level layers beneath it (see [`build_test_env`]).
    pub base_env: TestBaseEnv,
    pub test_filter: Option<String>,
    pub coverage: bool,
    /// Coverage mode: `collect_coverage.sh` (Bazel's, embedded verbatim), the LCOV merger and the
    /// instrumented-files manifest (`COVERAGE_MANIFEST`).
    pub coverage_script: Option<PathBuf>,
    pub lcov_merger: Option<PathBuf>,
    pub coverage_manifest: Option<PathBuf>,
    /// `--zip_undeclared_test_outputs` (default false): exports `TEST_UNDECLARED_OUTPUTS_ZIP`.
    pub zip_undeclared_outputs: bool,
    pub setup_script: PathBuf,
    /// Extra execution requirements (e.g. `timeout` override for tests).
    pub kill_delay_ms: Option<u64>,
    /// `--test_tmpdir`: base temporary directory.
    pub test_tmpdir: Option<PathBuf>,
    /// `--[no]incompatible_check_sharding_support`
    pub check_sharding_support: bool,
    /// `--[no]test_runner_fail_fast`: exports `TESTBRIDGE_TEST_RUNNER_FAIL_FAST=1`.
    pub test_runner_fail_fast: bool,
    /// Exec-root relative paths (below the runfiles tree) of the inputs that are unresolved
    /// symlinks; the execution log records them as links instead of following them.
    pub unresolved_symlink_inputs: std::collections::BTreeSet<String>,
}

/// The configuration-level environment layers of a test (`TestPolicy.computeTestEnvironment`).
#[derive(Debug, Clone, Default)]
pub struct TestBaseEnv {
    /// `--action_env` (the configuration's action environment: strict/default `PATH`, ...).
    pub action_env: zel_util::action_env::ActionEnvironment,
    /// `--test_env`.
    pub test_env: zel_util::action_env::ActionEnvironment,
    /// The command's client environment, source of the inherited variables.
    pub client_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct AttemptResult {
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub log: Vec<u8>,
    pub sharding_unsupported: bool,
    pub premature_exit: bool,
    pub cachable: bool,
    pub run: u32,
    pub shard: u32,
    pub attempt: u32,
    /// Spawn runner that executed the test (`darwin-sandbox`, `local`...); empty when the spawn
    /// itself failed (an action without spawns counts as internal in `SpawnStats`).
    pub runner: String,
    /// The test did not write `test.xml`, so Bazel runs a second spawn to generate it
    /// (`StandaloneTestStrategy.createXmlGeneratingSpawn`).
    pub xml_generated: bool,
    pub remotely_cached: bool,
    pub is_remote_strategy: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TestResult {
    pub status: TestStatus,
    pub attempts: Vec<AttemptResult>,
    pub total_attempts: usize,
    pub failed_attempts: usize,
    pub failed_logs: Vec<String>,
    pub duration_ms: u64,
    pub times_ms: Vec<u8_or_u64::U64>,
    pub log_path: PathBuf,
    pub xml_path: PathBuf,
    pub cached: bool,
    pub cachable: bool,
    pub remotely_cached: bool,
    pub is_remote_strategy: bool,
    pub runs: usize,
    /// The effective shard count of the test (`TestParams.getShards()`): `0` unless sharded.
    pub shard_count: u32,
    pub exit_code: i32,
    pub start_time_ms: u64,
    pub has_coverage: bool,
    /// Parsed `test.xml` (`TestXmlOutputParser`), stored in `test.cache_status`.
    pub test_case: Option<test_status::TestCase>,
    /// Parsed `test.xml` of every run/shard unit in execution order (`None` = no test case
    /// information); Bazel's `TestSummary` collects the cases of all of them.
    pub unit_cases: Vec<Option<test_status::TestCase>>,
}

mod u8_or_u64 {
    pub type U64 = u64;
}

/// Writes `test-setup.sh` to `dest` (executable) if it does not already have the right contents.
pub fn install_test_setup(dest: &Path) -> std::io::Result<()> {
    if std::fs::read_to_string(dest)
        .map(|c| c == TEST_SETUP_SH)
        .unwrap_or(false)
    {
        return Ok(());
    }
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(dest, TEST_SETUP_SH)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Bazel's `tools/test/generate-xml.sh`, embedded verbatim.
pub const GENERATE_XML_SH: &str = include_str!("../resources/generate-xml.sh");

/// Writes `generate-xml.sh` to `dest` (executable) if it does not already have the right contents.
pub fn install_xml_generator(dest: &Path) -> std::io::Result<()> {
    if std::fs::read_to_string(dest)
        .map(|c| c == GENERATE_XML_SH)
        .unwrap_or(false)
    {
        return Ok(());
    }
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(dest, GENERATE_XML_SH)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Bazel's `tools/test/collect_coverage.sh`, embedded verbatim.
pub const COLLECT_COVERAGE_SH: &str = include_str!("../resources/collect_coverage.sh");
/// The LCOV merger / coverage report generator (`CoverageOutputGenerator`) as a shell+awk tool.
pub const LCOV_MERGER_SH: &str = include_str!("../resources/lcov_merger.sh");
/// Bazel's `tools/test/collect_cc_coverage.sh`, embedded verbatim.
pub const COLLECT_CC_COVERAGE_SH: &str = include_str!("../resources/collect_cc_coverage.sh");

fn install_script(dest: &Path, contents: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(dest)
        .map(|c| c == contents)
        .unwrap_or(false)
    {
        return Ok(());
    }
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(dest, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Installs `collect_coverage.sh` and `lcov_merger` next to `test-setup.sh`.
pub fn install_coverage_tools(tools_test_dir: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    let collect = tools_test_dir.join("collect_coverage.sh");
    let merger = tools_test_dir.join("lcov_merger");
    install_script(&collect, COLLECT_COVERAGE_SH)?;
    install_script(&merger, LCOV_MERGER_SH)?;
    install_script(
        &tools_test_dir.join("collect_cc_coverage.sh"),
        COLLECT_CC_COVERAGE_SH,
    )?;
    Ok((collect, merger))
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Computes the 32-hex character hash for a test's unique tmpdir per `TestStrategy.getTmpDirName`.
pub fn test_tmpdir_hash(exe_path: &Path, shard: u32, run: u32) -> String {
    let mut fp = zel_util::Fingerprint::new();
    fp.add_str(&exe_path.to_string_lossy());
    fp.add_i32(shard as i32);
    fp.add_i32(run as i32);
    let hex = fp.hex_digest_and_reset();
    if hex.len() >= 32 {
        hex[..32].to_string()
    } else {
        hex
    }
}

/// Extra configuration knobs for `TestRunnerAction.setupEnvVariables`.
#[derive(Debug, Clone)]
pub struct TestPolicyConfig {
    pub runfiles_enabled: bool,
    pub test_runner_fail_fast: bool,
    pub split_coverage_post_processing: bool,
    pub coverage_env: BTreeMap<String, String>,
}

impl Default for TestPolicyConfig {
    fn default() -> Self {
        Self {
            runfiles_enabled: true,
            test_runner_fail_fast: false,
            split_coverage_post_processing: false,
            coverage_env: BTreeMap::new(),
        }
    }
}

fn callable_path_string(p: &PathFragment) -> String {
    if p.is_absolute() {
        p.path_string().to_string()
    } else if p.is_empty() {
        ".".to_string()
    } else if !p.path_string().contains('/') {
        format!("./{}", p.path_string())
    } else {
        p.path_string().to_string()
    }
}

/// `PathFragment.getCallablePathStringForOs`: [`callable_path_string`] with the execution OS's
/// native separator (`OsPathPolicy.postProcessPathStringForExecution` turns `/` into `\` for
/// Windows).
fn callable_path_string_for_os(p: &PathFragment, windows: bool) -> String {
    let callable = callable_path_string(p);
    if windows {
        callable.replace('/', "\\")
    } else {
        callable
    }
}

/// Builds the environment `TestRunnerAction` + `StandaloneTestStrategy` give a test, for one
/// shard/run/attempt (variables consumed by `test-setup.sh` and the test).
pub fn build_test_env(
    spec: &TestSpec,
    attempt_dir: &Path,
    shard: u32,
    run: u32,
    attempt: u32,
) -> BTreeMap<String, String> {
    build_test_env_with_policy(
        spec,
        attempt_dir,
        shard,
        run,
        attempt,
        &TestPolicyConfig::default(),
    )
}

pub fn build_test_env_with_policy(
    spec: &TestSpec,
    attempt_dir: &Path,
    shard: u32,
    run: u32,
    _attempt: u32,
    policy: &TestPolicyConfig,
) -> BTreeMap<String, String> {
    let tmp = if let Some(base_tmp) = &spec.test_tmpdir {
        let hash = test_tmpdir_hash(&spec.exe_path, shard, run);
        base_tmp.join("_tmp").join(hash)
    } else {
        let hash = test_tmpdir_hash(&spec.exe_path, shard, run);
        spec.exec_root.join("_tmp").join(hash)
    };
    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::create_dir_all(&tmp);
    let er_frag = PathFragment::create(&s(&spec.exec_root));
    let rel = |p: &Path| {
        let pf = PathFragment::create(&s(p));
        pf.relative_to(&er_frag)
            .map(|r| r.path_string().to_string())
            .unwrap_or_else(|_| pf.path_string().to_string())
    };
    let undeclared = rel(&attempt_dir.join("test.outputs"));
    // `TestPolicy.computeTestEnvironment`, in this order: the default policy (TZ, TEST_SRCDIR,
    // TEST_TMPDIR, HOME, ...), then the configuration's action environment (`--action_env`, which
    // carries PATH), then `--test_env`, then the rule's environment; every layer can override or
    // (action/test layers) unset what the earlier ones set.
    let mut env =
        zel_util::action_env::test_policy_environment(&rel(&spec.runfiles_dir), &rel(&tmp));
    if cfg!(windows) {
        let resolved_action = crate::windows_env::resolve_spawn_env_for_os(
            spec.base_env.action_env.fixed_env(),
            spec.base_env.action_env.inherited_env(),
            spec.base_env.action_env.unset_env(),
            &spec.base_env.client_env,
            true,
        );
        env = crate::windows_env::merge_windows_env(&env, &resolved_action);
        for u in spec.base_env.action_env.unset_env() {
            crate::windows_env::remove_env_ci(&mut env, u);
        }
        let resolved_test = crate::windows_env::resolve_spawn_env_for_os(
            spec.base_env.test_env.fixed_env(),
            spec.base_env.test_env.inherited_env(),
            spec.base_env.test_env.unset_env(),
            &spec.base_env.client_env,
            true,
        );
        env = crate::windows_env::merge_windows_env(&env, &resolved_test);
        for u in spec.base_env.test_env.unset_env() {
            crate::windows_env::remove_env_ci(&mut env, u);
        }
        env = crate::windows_env::merge_windows_env(&env, &spec.env);
    } else {
        spec.base_env
            .action_env
            .resolve(&mut env, &spec.base_env.client_env);
        spec.base_env
            .test_env
            .resolve(&mut env, &spec.base_env.client_env);
        for (k, v) in &spec.env {
            env.insert(k.clone(), v.clone());
        }
    }
    // `TestRunnerAction.setupEnvVariables`: coverageEnv.forEach(env::putIfAbsent).
    for (k, v) in &policy.coverage_env {
        env.entry(k.clone()).or_insert_with(|| v.clone());
    }
    let set = |env: &mut BTreeMap<String, String>, k: &str, v: String| {
        env.insert(k.to_string(), v);
    };
    set(&mut env, "TEST_WORKSPACE", spec.workspace_name.clone());
    set(&mut env, "TEST_TARGET", spec.label.clone());
    let binary = callable_path_string_for_os(
        &PathFragment::create(&spec.exe_runfiles_path),
        cfg!(windows),
    );
    set(&mut env, "TEST_BINARY", binary);
    set(&mut env, "TEST_SIZE", spec.size.clone());
    set(&mut env, "TEST_TIMEOUT", spec.timeout_secs.to_string());
    // Different `TEST_RANDOM_SEED` / `TEST_RUN_NUMBER` per run when a test runs several times;
    // `--test_env` and rules may set them first.
    if spec.runs_per_test > 1 {
        env.entry("TEST_RUN_NUMBER".into())
            .or_insert_with(|| (run + 1).to_string());
        env.entry("TEST_RANDOM_SEED".into())
            .or_insert_with(|| (run + 1).to_string());
    }
    set(
        &mut env,
        "TEST_PREMATURE_EXIT_FILE",
        rel(&attempt_dir.join("test.exited_prematurely")),
    );
    set(
        &mut env,
        "TEST_WARNINGS_OUTPUT_FILE",
        rel(&attempt_dir.join("test.warnings")),
    );
    set(
        &mut env,
        "TEST_LOGSPLITTER_OUTPUT_FILE",
        rel(&attempt_dir.join("test.raw_splitlogs/test.splitlogs")),
    );
    set(
        &mut env,
        "TEST_INFRASTRUCTURE_FAILURE_FILE",
        rel(&attempt_dir.join("test.infrastructure_failure")),
    );
    set(
        &mut env,
        "TEST_UNUSED_RUNFILES_LOG_FILE",
        rel(&attempt_dir.join("test.unused_runfiles_log")),
    );
    set(&mut env, "TEST_UNDECLARED_OUTPUTS_DIR", undeclared);
    set(
        &mut env,
        "TEST_UNDECLARED_OUTPUTS_MANIFEST",
        rel(&attempt_dir.join("test.outputs_manifest/MANIFEST")),
    );
    if spec.zip_undeclared_outputs {
        set(
            &mut env,
            "TEST_UNDECLARED_OUTPUTS_ZIP",
            rel(&attempt_dir.join("test.outputs/outputs.zip")),
        );
    }
    set(
        &mut env,
        "TEST_UNDECLARED_OUTPUTS_ANNOTATIONS",
        rel(&attempt_dir.join("test.outputs_manifest/ANNOTATIONS")),
    );
    set(
        &mut env,
        "TEST_UNDECLARED_OUTPUTS_ANNOTATIONS_DIR",
        rel(&attempt_dir.join("test.outputs_manifest")),
    );
    set(
        &mut env,
        "XML_OUTPUT_FILE",
        rel(&attempt_dir.join("test.xml")),
    );
    if spec.shard_count > 1 {
        set(&mut env, "TEST_TOTAL_SHARDS", spec.shard_count.to_string());
        set(&mut env, "TEST_SHARD_INDEX", shard.to_string());
        set(
            &mut env,
            "TEST_SHARD_STATUS_FILE",
            rel(&attempt_dir.join("test.shard")),
        );
    }
    if let Some(f) = &spec.test_filter {
        set(&mut env, "TESTBRIDGE_TEST_ONLY", f.clone());
    }
    if policy.test_runner_fail_fast {
        set(&mut env, "TESTBRIDGE_TEST_RUNNER_FAIL_FAST", "1".into());
    }
    if !policy.runfiles_enabled {
        set(&mut env, "RUNFILES_MANIFEST_ONLY", "1".into());
    }
    if spec.coverage {
        // `TestRunnerAction.setupEnvironment` (coverage mode).
        set(&mut env, "RUNTEST_PRESERVE_CWD", "1".into());
        // collect_coverage.sh expects exec-root-relative paths (it prefixes `$ROOT/`).
        set(
            &mut env,
            "COVERAGE_DIR",
            rel(&attempt_dir.join("_coverage")),
        );
        if let Some(m) = &spec.coverage_manifest {
            set(&mut env, "COVERAGE_MANIFEST", rel(m));
        }
        set(
            &mut env,
            "COVERAGE_OUTPUT_FILE",
            rel(&attempt_dir.join("coverage.dat")),
        );
        set(
            &mut env,
            "SPLIT_COVERAGE_POST_PROCESSING",
            if policy.split_coverage_post_processing {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        set(&mut env, "IS_COVERAGE_SPAWN", "0".into());
        // The merger comes from the test rule's `_lcov_merger` attribute in Bazel.
        if let Some(l) = &spec.lcov_merger {
            set(&mut env, "LCOV_MERGER", rel(l));
        }
    }
    env
}

/// Renders an exit code or terminating signal as Bazel does (`TerminationStatus.toShortString`).
pub fn format_exit_status(exit_code: i32) -> String {
    if (129..=191).contains(&exit_code) {
        let sig = exit_code - 128;
        match sig {
            1 => "Hangup".to_string(),
            2 => "Interrupt".to_string(),
            3 => "Quit".to_string(),
            4 => "Illegal instruction".to_string(),
            5 => "Trace/breakpoint trap".to_string(),
            6 => "Aborted".to_string(),
            7 => "Bus error".to_string(),
            8 => "Floating point exception".to_string(),
            9 => "Killed".to_string(),
            10 => "User defined signal 1".to_string(),
            11 => "Segmentation fault".to_string(),
            12 => "User defined signal 2".to_string(),
            13 => "Broken pipe".to_string(),
            14 => "Alarm clock".to_string(),
            15 => "Terminated".to_string(),
            16 => "Stack fault".to_string(),
            17 => "Child exited".to_string(),
            18 => "Continued".to_string(),
            19 => "Stopped (signal)".to_string(),
            20 => "Stopped".to_string(),
            21 => "Stopped (tty input)".to_string(),
            22 => "Stopped (tty output)".to_string(),
            23 => "Urgent I/O condition".to_string(),
            24 => "CPU time limit exceeded".to_string(),
            25 => "File size limit exceeded".to_string(),
            26 => "Virtual timer expired".to_string(),
            27 => "Profiling timer expired".to_string(),
            28 => "Window changed".to_string(),
            29 => "I/O possible".to_string(),
            30 => "Power failure".to_string(),
            31 => "Bad system call".to_string(),
            _ => format!("Signal {sig}"),
        }
    } else {
        format!("Exit {exit_code}")
    }
}

/// Encodes raw test log bytes for inclusion in an XML 1.0 CDATA section matching
/// `tools/test/generate-xml.sh`: illegal XML/UTF-8 bytes are replaced with `?`, trailing newlines
/// are stripped (like command substitution), and `]]>` is split as `]]>]]<![CDATA[>`.
pub fn encode_xml_log_bytes(raw: &[u8]) -> String {
    let mut end = raw.len();
    while end > 0 && raw[end - 1] == b'\n' {
        end -= 1;
    }
    let b = &raw[..end];
    let mut sanitized: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        let b0 = b[i];
        if b0 == b'\t' || b0 == b'\n' || b0 == b'\r' || (0x20..=0x7F).contains(&b0) {
            sanitized.push(b0);
            i += 1;
        } else if (0xC2..=0xDF).contains(&b0)
            && i + 1 < b.len()
            && (0x80..=0xBF).contains(&b[i + 1])
        {
            sanitized.extend_from_slice(&b[i..i + 2]);
            i += 2;
        } else if i + 2 < b.len() && (0x80..=0xBF).contains(&b[i + 2]) {
            let b1 = b[i + 1];
            let b2 = b[i + 2];
            let ok3 = (b0 == 0xE0 && (0xA0..=0xBF).contains(&b1))
                || ((0xE1..=0xEC).contains(&b0) && (0x80..=0xBF).contains(&b1))
                || (b0 == 0xED && (0x80..=0x9F).contains(&b1))
                || (b0 == 0xEE && (0x80..=0xBF).contains(&b1))
                || (b0 == 0xEF
                    && ((0x80..=0xBE).contains(&b1)
                        || (b1 == 0xBF && (0x80..=0xBD).contains(&b2))));
            if ok3 {
                sanitized.extend_from_slice(&b[i..i + 3]);
                i += 3;
                continue;
            }
            if i + 3 < b.len() && (0x80..=0xBF).contains(&b[i + 3]) {
                let ok4 = (b0 == 0xF0 && (0x90..=0xBF).contains(&b1))
                    || ((0xF1..=0xF3).contains(&b0) && (0x80..=0xBF).contains(&b1))
                    || (b0 == 0xF4 && (0x80..=0x8F).contains(&b1));
                if ok4 {
                    sanitized.extend_from_slice(&b[i..i + 4]);
                    i += 4;
                    continue;
                }
            }
            sanitized.push(b'?');
            i += 1;
        } else {
            sanitized.push(b'?');
            i += 1;
        }
    }
    let text = String::from_utf8(sanitized)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    text.replace("]]>", "]]>]]<![CDATA[>")
}

/// Minimal JUnit XML for a test that did not write `XML_OUTPUT_FILE` itself
/// (like `test-setup.sh` / `generate-xml.sh`'s generated report).
pub fn synthesize_xml(
    label: &str,
    exit_code: i32,
    timed_out: bool,
    duration_ms: u64,
    log: &str,
) -> String {
    let esc = crate::junit_runner::XmlEscapers::escape_attribute;
    let failed = exit_code != 0 || timed_out;
    let msg = if timed_out {
        "timed out".to_string()
    } else {
        format!("exited with error code {exit_code}")
    };
    let target_name = label.rsplit_once(':').map(|x| x.1).unwrap_or(label);
    let secs = if duration_ms.is_multiple_of(1000) {
        (duration_ms / 1000).to_string()
    } else {
        format!("{}", duration_ms as f64 / 1000.0)
    };
    let mut x = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = write!(x,
        "<testsuites>\n  <testsuite name=\"{0}\" tests=\"1\" failures=\"0\" errors=\"{1}\">\n    <testcase name=\"{0}\" classname=\"\" status=\"run\" duration=\"{2}\" time=\"{2}\">",
        esc(target_name),
        if failed { 1 } else { 0 },
        secs,
    );
    if failed {
        let _ = write!(x, "<error message=\"{}\"></error>", esc(&msg));
    }
    let trimmed_log = log.strip_suffix('\n').unwrap_or(log);
    let _ = write!(x,
        "</testcase>\n      <system-out>\nGenerated test.log (if the file is not UTF-8, then this may be unreadable):\n<![CDATA[{}]]>\n      </system-out>\n    </testsuite>\n</testsuites>\n",
        crate::junit_runner::XmlEscapers::sanitize_cdata(trimmed_log)
    );
    x
}

/// Byte-preserving fallback XML writer matching `tools/test/generate-xml.sh` on raw `test.log`
/// bytes (whole-second duration, `?` replacement for illegal XML/UTF-8 bytes, and `]]>` split).
pub fn synthesize_xml_bytes(
    label: &str,
    exit_code: i32,
    timed_out: bool,
    duration_ms: u64,
    log: &[u8],
) -> String {
    let esc = crate::junit_runner::XmlEscapers::escape_attribute;
    let failed = exit_code != 0 || timed_out;
    let msg = if timed_out {
        "timed out".to_string()
    } else {
        format!("exited with error code {exit_code}")
    };
    let target_name = label.rsplit_once(':').map(|x| x.1).unwrap_or(label);
    let secs = duration_ms / 1000;
    let mut x = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = write!(x,
        "<testsuites>\n  <testsuite name=\"{0}\" tests=\"1\" failures=\"0\" errors=\"{1}\">\n    <testcase name=\"{0}\" classname=\"\" status=\"run\" duration=\"{2}\" time=\"{2}\">",
        esc(target_name),
        if failed { 1 } else { 0 },
        secs,
    );
    if failed {
        let _ = write!(x, "<error message=\"{}\"></error>", esc(&msg));
    }
    let encoded_log = encode_xml_log_bytes(log);
    let _ = write!(x,
        "</testcase>\n      <system-out>\nGenerated test.log (if the file is not UTF-8, then this may be unreadable):\n<![CDATA[{encoded_log}]]>\n      </system-out>\n    </testsuite>\n</testsuites>\n"
    );
    x
}

/// Live tailer for `--test_output=streamed` (`StreamedTestOutput.java` +
/// `TestLogHelper.FilterTestHeaderOutputStream`).
pub struct StreamedTestOutput {
    /// Dropping the sender wakes the pump thread immediately so `close` never waits out a poll interval.
    stop: Option<std::sync::mpsc::Sender<()>>,
    state: std::sync::Arc<std::sync::Mutex<StreamFilterState>>,
    handle: Option<std::thread::JoinHandle<()>>,
    log_path: PathBuf,
    sink: zel_sandbox::StreamOutHook,
}

struct StreamFilterState {
    offset: u64,
    seen_delimiter: bool,
    line_buf: Vec<u8>,
}

impl StreamFilterState {
    fn feed(&mut self, chunk: &[u8], sink: &(dyn Fn(&[u8]) + Send + Sync)) {
        const DELIM: &[u8] =
            b"-----------------------------------------------------------------------------\n";
        if self.seen_delimiter {
            if !chunk.is_empty() {
                sink(chunk);
            }
            return;
        }
        let mut i = 0;
        while i < chunk.len() {
            let b = chunk[i];
            i += 1;
            self.line_buf.push(b);
            if b == b'\n' {
                if self.line_buf.as_slice() == DELIM {
                    self.seen_delimiter = true;
                    self.line_buf.clear();
                    if i < chunk.len() {
                        sink(&chunk[i..]);
                    }
                    return;
                }
                self.line_buf.clear();
            }
        }
    }
}

impl StreamedTestOutput {
    pub fn start(log_path: PathBuf, sink: zel_sandbox::StreamOutHook) -> std::io::Result<Self> {
        if let Some(p) = log_path.parent() {
            std::fs::create_dir_all(p)?;
        }
        if !log_path.exists() {
            std::fs::File::create(&log_path)?;
        }
        let (stop, stop_rx) = std::sync::mpsc::channel::<()>();
        let state = std::sync::Arc::new(std::sync::Mutex::new(StreamFilterState {
            offset: 0,
            seen_delimiter: false,
            line_buf: Vec::new(),
        }));
        let state_bg = state.clone();
        let path_bg = log_path.clone();
        let sink_bg = sink.clone();
        let handle = std::thread::spawn(move || {
            // The log file is appended to by another process, so it is still polled on a timer,
            // but the wait is a channel receive that returns as soon as `close` drops the sender.
            loop {
                Self::pump_available(&path_bg, &state_bg, sink_bg.as_ref());
                match stop_rx.recv_timeout(std::time::Duration::from_millis(100)) {
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    _ => break,
                }
            }
        });
        Ok(Self {
            stop: Some(stop),
            state,
            handle: Some(handle),
            log_path,
            sink,
        })
    }

    fn pump_available(
        path: &Path,
        state: &std::sync::Mutex<StreamFilterState>,
        sink: &(dyn Fn(&[u8]) + Send + Sync),
    ) {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut f) = std::fs::File::open(path) else {
            return;
        };
        let mut guard = state.lock().unwrap();
        if f.seek(SeekFrom::Start(guard.offset)).is_err() {
            return;
        }
        let mut buf = [0u8; 1024];
        while let Ok(n) = f.read(&mut buf) {
            if n == 0 {
                break;
            }
            guard.offset += n as u64;
            guard.feed(&buf[..n], sink);
        }
    }

    pub fn close(mut self) -> std::io::Result<()> {
        use std::io::Read;
        drop(self.stop.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        Self::pump_available(&self.log_path, &self.state, self.sink.as_ref());
        let seen = self.state.lock().unwrap().seen_delimiter;
        if !seen && self.log_path.exists() {
            let mut f = std::fs::File::open(&self.log_path)?;
            let mut buf = [0u8; 1024];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                (self.sink)(&buf[..n]);
            }
        }
        Ok(())
    }
}

/// How a test is executed through the spawn strategy registry (`StandaloneTestStrategy` creates a
/// `TestRunner` spawn and hands it to the `SpawnStrategyResolver`).
pub struct TestExec<'a> {
    pub runtime: &'a std::sync::Arc<crate::ExecRuntime>,
    pub reporter: &'a zel_events::Reporter,
    /// Exec-root-relative inputs of the test spawn (the test binary and its runfiles): they
    /// make up the action's remote-cache key and are checked for existence before running.
    pub inputs: Vec<String>,
    /// Execution requirements derived from the test's tags (`local`, `no-sandbox`, `no-cache`...).
    pub execution_info: BTreeMap<String, String>,
    /// Resources a test of this size needs (`TestRunnerAction.estimateResourceConsumption`).
    pub resources: crate::resources::ResourceSet,
    pub announce_subcommands: bool,
    /// `BuildOptions.checksum()` of the test target's configuration.
    pub config_checksum: String,
    /// Whether `--cache_test_results` allows caching this test (`StandaloneTestStrategy` injects
    /// `no-cache` into execution info when false).
    pub cache_results: bool,
    /// An `exclusive` test needs the machine to itself, so its shards run one at a time.
    pub exclusive: bool,
    /// The XML generator script (`$xml_generator_script`, `generate-xml.sh`) spawned to create a
    /// `test.xml` when the test did not write one (`StandaloneTestStrategy.createXmlGeneratingSpawn`).
    /// Without one the report is synthesized in-process.
    pub xml_generator: Option<PathBuf>,
    /// Rule class of the test target (`cc_test`): the owner shown in `--subcommands`.
    pub rule_class: String,
    /// The execution platform the test action is registered with (`TestActionBuilder`'s
    /// `getTestActionOwner`); `@@platforms//host:host` when unknown.
    pub execution_platform: Option<String>,
    /// Live output sink when `--test_output=streamed` is active.
    pub streamed_out: Option<zel_sandbox::StreamOutHook>,
}

/// How `--subcommands` and the execution log name the wrapper script/binary of the embedded
/// `@bazel_tools` repository (`tools/test/test-setup.sh` or the Windows `tw.exe`), whatever the
/// host's separators in the installed path.
fn bazel_tools_test_tool_path(installed: &str) -> Option<String> {
    let normalized = installed.replace('\\', "/");
    ["test-setup.sh", "tw.exe"]
        .into_iter()
        .find(|tool| normalized.ends_with(&format!("tools/test/{tool}")))
        .map(|tool| format!("external/bazel_tools/tools/test/{tool}"))
}

/// File name of the XML generator (`generate-xml.sh`, or `xml.exe` on Windows).
fn xml_tool_name(e: &TestExec) -> String {
    e.xml_generator
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "generate-xml.sh".to_string())
}

/// Runs the XML generator as a real spawn (`StandaloneTestStrategy.createXmlGeneratingSpawn`):
/// `generate-xml.sh <test.log> <test.xml> <duration seconds> <exit code>` with the test's
/// environment plus `TEST_NAME`. Returns whether the spawn succeeded; the caller falls back to
/// the in-process writer when it did not (e.g. no `bash` for the script).
#[allow(clippy::too_many_arguments)]
fn run_xml_generator_spawn(
    spec: &TestSpec,
    e: &TestExec,
    test_env: &BTreeMap<String, String>,
    dir: &Path,
    shard: u32,
    execroot: &PathFragment,
    exit_code: i32,
    dur_ms: u64,
    fs: &dyn zel_vfs::FileSystem,
) -> bool {
    let Some(script) = e.xml_generator.as_ref() else {
        return false;
    };
    let rel = |p: &Path| -> String {
        p.strip_prefix(&spec.exec_root)
            .map(s)
            .unwrap_or_else(|_| s(p))
    };
    let mut argv = Vec::new();
    // `xml.exe` (the Windows `$xml_writer`) is a native executable; only `generate-xml.sh` needs a shell.
    if cfg!(windows)
        && script
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("exe"))
    {
        argv.push(crate::windows_env::resolve_bazel_sh(
            None,
            &spec.base_env.client_env,
        ));
    }
    argv.push(s(script));
    argv.push(rel(&dir.join("test.log")));
    argv.push(rel(&dir.join("test.xml")));
    argv.push((dur_ms / 1000).to_string());
    argv.push(exit_code.to_string());
    let mut env = test_env.clone();
    env.insert("TEST_NAME".into(), spec.label.clone());
    // The test env only carries the shard variables for a sharded action; the generator
    // defaults them to 0 otherwise (`createXmlGeneratingSpawn`), so it adds no `_shard_` suffix.
    if spec.shard_count > 1 {
        env.insert("TEST_SHARD_INDEX".into(), shard.to_string());
        env.insert("TEST_TOTAL_SHARDS".into(), spec.shard_count.to_string());
    } else {
        env.insert("TEST_SHARD_INDEX".into(), "0".into());
        env.insert("TEST_TOTAL_SHARDS".into(), "0".into());
    }
    let mut info = e.execution_info.clone();
    // The script is referenced by its host path rather than declared as an input, so a cached
    // result would not notice a changed script: never cache this spawn.
    info.insert("no-cache".to_string(), String::new());
    let xml_spawn = Spawn {
        mnemonic: "TestRunner".into(),
        owner_label: spec.label.clone(),
        argv,
        env,
        inputs: vec![PathFragment::create(&rel(&dir.join("test.log")))],
        outputs: vec![rel(&dir.join("test.xml")).as_str().into()],
        optional_outputs: Vec::new(),
        execution_info: info,
        kill_delay: e.runtime.kill_delay,
        client_env: Some(spec.base_env.client_env.clone()),
        // `createXmlGeneratingSpawn` uses `SpawnAction.DEFAULT_RESOURCE_SET` (250 MB, 1 CPU), ignoring the
        // test target's own `cpu:`/`resources:` entries.
        local_resources: zel_sandbox::LocalResources(
            crate::resources::ResourceSet::default_action().to_map(),
        ),
        ..Default::default()
    };
    let desc = format!("Testing {}", spec.label);
    matches!(
        e.runtime.execute(&xml_spawn, &desc, execroot, fs, e.reporter),
        Ok(Ok(r)) if r.status == SpawnStatus::Success
    )
}

/// Collects the runfiles tree's entries as spawn inputs, empty-file markers and relative symlinks.
/// Membership sets keep the de-duplication O(1) per entry (it was a `Vec::contains` scan, quadratic
/// in the runfiles tree size); the Vecs keep their insertion order.
fn collect_runfiles_spawn_inputs(
    runfiles_dir: &Path,
    exec_root: &Path,
    inputs: &mut Vec<PathFragment>,
    empty: &mut Vec<PathFragment>,
    symlinks: &mut Vec<PathFragment>,
) {
    struct RfSets {
        inputs: std::collections::HashSet<PathFragment>,
        symlinks: std::collections::HashSet<PathFragment>,
    }
    fn rec(
        d: &Path,
        er: &Path,
        inputs: &mut Vec<PathFragment>,
        empty: &mut Vec<PathFragment>,
        symlinks: &mut Vec<PathFragment>,
        sets: &mut RfSets,
    ) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if md.is_dir() && !md.file_type().is_symlink() {
                rec(&p, er, inputs, empty, symlinks, sets);
            } else if p.file_name().is_some_and(|n| n == "MANIFEST") {
                continue;
            } else if let Ok(rel) = p.strip_prefix(er) {
                let pf = PathFragment::create(&s(rel));
                if sets.inputs.insert(pf.clone()) {
                    inputs.push(pf.clone());
                }
                if md.file_type().is_symlink() {
                    if std::fs::read_link(&p).is_ok_and(|t| t.is_relative())
                        && sets.symlinks.insert(pf.clone())
                    {
                        symlinks.push(pf);
                    }
                } else if md.is_file() && md.len() == 0 {
                    empty.push(pf);
                }
            }
        }
    }
    let mut sets = RfSets {
        inputs: inputs.iter().cloned().collect(),
        symlinks: symlinks.iter().cloned().collect(),
    };
    rec(runfiles_dir, exec_root, inputs, empty, symlinks, &mut sets);
}

fn run_attempt(
    spec: &TestSpec,
    dir: &Path,
    shard: u32,
    run: u32,
    attempt: u32,
    exec: Option<&TestExec>,
) -> std::io::Result<AttemptResult> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir)?;
    let _ = std::fs::create_dir_all(dir.join("test.outputs"));
    let _ = std::fs::create_dir_all(dir.join("test.outputs_manifest"));
    let _ = std::fs::create_dir_all(dir.join("test.raw_splitlogs"));
    let policy = TestPolicyConfig {
        test_runner_fail_fast: spec.test_runner_fail_fast,
        ..Default::default()
    };
    let env = build_test_env_with_policy(spec, dir, shard, run, attempt, &policy);
    // test-setup.sh `cd`s into $TEST_SRCDIR/$TEST_WORKSPACE itself relative to PWD, so run from
    // the exec root and give it relative script/test paths exactly like the spawn does.
    let rel_str = |p: &Path| {
        p.strip_prefix(&spec.exec_root)
            .map(s)
            .unwrap_or_else(|_| s(p))
    };
    let mut argv = vec![s(&spec.setup_script)];
    if spec.coverage {
        if let Some(c) = &spec.coverage_script {
            argv.push(rel_str(c));
        }
    }
    if let Some(ru) = &spec.run_under {
        // `RunUnder`: the command is tokenized like a shell would and precedes the test binary.
        // `TestTargetExecutionSettings.needsShell`: a first token without '/' (a builtin or a
        // PATH lookup) is wrapped in a shell invocation.
        let words = shell_tokenize_words(ru.trim());
        if words.first().is_some_and(|w| !w.contains('/')) {
            let bash = if cfg!(windows) {
                crate::windows_env::resolve_bazel_sh(None, &spec.base_env.client_env)
            } else {
                "/bin/bash".to_string()
            };
            argv.push(bash.clone());
            argv.push("-c".into());
            argv.push("\"$@\"".into());
            argv.push(bash);
        }
        argv.extend(words);
    }
    if Path::new(&spec.exe_runfiles_path).is_absolute() {
        argv.push(spec.exe_runfiles_path.clone());
    } else {
        argv.push(format!("./{}", spec.exe_runfiles_path));
    }
    argv.extend(spec.args.iter().cloned());
    let mut info = BTreeMap::new();
    if let Some(e) = exec {
        info.extend(e.execution_info.iter().map(|(k, v)| (k.clone(), v.clone())));
        if !e.cache_results {
            info.insert("no-cache".to_string(), String::new());
        }
    }
    info.insert("timeout".to_string(), spec.timeout_secs.to_string());
    if let Some(k) = spec.kill_delay_ms {
        info.insert("zel-kill-delay-ms".to_string(), k.to_string());
    }
    let rel_exec = |p: &Path| -> PathFragment {
        if let Ok(r) = p.strip_prefix(&spec.exec_root) {
            PathFragment::create(&s(r))
        } else {
            PathFragment::create(&s(p))
        }
    };
    let mut inputs: Vec<PathFragment> = exec
        .map(|e| e.inputs.iter().map(|i| PathFragment::create(i)).collect())
        .unwrap_or_default();
    let mut empty_inputs: Vec<PathFragment> = Vec::new();
    let mut symlink_inputs: Vec<PathFragment> = Vec::new();
    // Include runfiles tree entries (and empty-file markers) so sandbox/remote test spawns see them.
    if spec.runfiles_dir.starts_with(&spec.exec_root) && spec.runfiles_dir.is_dir() {
        collect_runfiles_spawn_inputs(
            &spec.runfiles_dir,
            &spec.exec_root,
            &mut inputs,
            &mut empty_inputs,
            &mut symlink_inputs,
        );
    }
    if let Some(m) = &spec.coverage_manifest {
        inputs.push(rel_exec(m));
    }
    let mut outputs = vec![
        rel_exec(&dir.join("test.log")),
        rel_exec(&dir.join("test.xml")),
        rel_exec(&dir.join("test.shard")),
        rel_exec(&dir.join("test.exited_prematurely")),
        rel_exec(&dir.join("test.infrastructure_failure")),
        rel_exec(&dir.join("test.outputs")),
        rel_exec(&dir.join("test.outputs_manifest")),
    ];
    if spec.coverage {
        outputs.push(rel_exec(&dir.join("coverage.dat")));
        outputs.push(rel_exec(&dir.join("_coverage")));
    }
    outputs.push(rel_exec(&dir.join("test.warnings")));
    outputs.push(rel_exec(&dir.join("test.raw_splitlogs/test.splitlogs")));
    outputs.push(rel_exec(&dir.join("test.unused_runfiles_log")));
    outputs.push(rel_exec(&dir.join("test.err")));
    outputs.push(rel_exec(&dir.join("test.outputs_manifest/MANIFEST")));
    outputs.push(rel_exec(&dir.join("test.outputs_manifest/ANNOTATIONS")));
    outputs.push(rel_exec(&dir.join("test.outputs_manifest/ANNOTATIONS.pb")));
    let outputs: Vec<ExecPath> = outputs.into_iter().map(ExecPath::from_fragment).collect();
    let optional_outputs = outputs.clone();
    let sp = Spawn {
        mnemonic: "TestRunner".into(),
        owner_label: spec.label.clone(),
        argv,
        env,
        inputs,
        symlink_inputs,
        empty_inputs,
        optional_outputs,
        outputs,
        execution_info: info,
        kill_delay: exec.and_then(|e| e.runtime.kill_delay),
        client_env: Some(spec.base_env.client_env.clone()),
        // The test's `cpu:N` / `resources:*` tags, enforced as cgroup limits for `TestRunner` when the
        // mnemonic matches `--experimental_sandbox_enforce_resources_regexp`.
        local_resources: zel_sandbox::LocalResources(
            exec.map(|e| e.resources.to_map()).unwrap_or_default(),
        ),
        ..Default::default()
    };
    let execroot = PathFragment::create(&s(&spec.exec_root));
    let t = std::time::Instant::now();
    let fs = zel_vfs::LocalFileSystem::new(zel_vfs::DigestHashFunction::Sha256);
    if let Some(e) = exec {
        if e.announce_subcommands {
            let runner = if zel_sandbox::sandbox::linux_sandbox_supported() {
                "linux-sandbox"
            } else if zel_sandbox::sandbox::darwin_sandbox_supported() {
                "darwin-sandbox"
            } else {
                "processwrapper-sandbox"
            };
            let cfg_hash = e.config_checksum.as_str();
            let exec_platform = e
                .execution_platform
                .as_deref()
                .unwrap_or("@@platforms//host:host");
            let rule_class = if e.rule_class.is_empty() {
                "test"
            } else {
                e.rule_class.as_str()
            };
            let prefix = format!("{}/", s(&spec.exec_root));
            let mut sub_env = sp.env.clone();
            for v in sub_env.values_mut() {
                if let Some(rest) = v.strip_prefix(&prefix) {
                    *v = rest.to_string();
                }
                *v = v.replace("/attempt/", "/");
            }
            let mut sub_argv = sp.argv.clone();
            if let Some(a0) = sub_argv.first_mut() {
                if let Some(shown) = bazel_tools_test_tool_path(a0) {
                    *a0 = shown;
                }
            }
            e.reporter.handle(zel_events::Event::subcommand(format!(
                "# {rule_class} rule target {} [action 'Testing {}', configuration: {cfg_hash}, execution platform: {exec_platform}, mnemonic: TestRunner]\n{}\n# Configuration: {cfg_hash}\n# Execution platform: {exec_platform}\n# Runner: {runner}",
                spec.label,
                spec.label,
                if crate::PRETTY_SUBCOMMANDS.load(std::sync::atomic::Ordering::Relaxed) {
                    crate::describe_command_pretty(&sub_argv, &sub_env, &execroot)
                } else {
                    crate::describe_command(&sub_argv, &sub_env, &execroot, true)
                }
            )));
            let mut xml_env = sub_env.clone();
            xml_env.insert("TEST_NAME".into(), spec.label.clone());
            xml_env.insert("TEST_SHARD_INDEX".into(), shard.to_string());
            xml_env.insert("TEST_TOTAL_SHARDS".into(), spec.shard_count.to_string());
            let log_rel = xml_env
                .get("XML_OUTPUT_FILE")
                .cloned()
                .unwrap_or_default()
                .replace("/test.xml", "/test.log");
            let xml_rel = xml_env.get("XML_OUTPUT_FILE").cloned().unwrap_or_default();
            let xml_argv = vec![
                format!("external/bazel_tools/tools/test/{}", xml_tool_name(e)),
                log_rel,
                xml_rel,
                "0".to_string(),
                "0".to_string(),
            ];
            e.reporter.handle(zel_events::Event::subcommand(format!(
                "# {rule_class} rule target {} [action 'Testing {}', configuration: {cfg_hash}, execution platform: {exec_platform}, mnemonic: TestRunner]\n{}\n# Configuration: {cfg_hash}\n# Execution platform: {exec_platform}\n# Runner: {runner}",
                spec.label,
                spec.label,
                if crate::PRETTY_SUBCOMMANDS.load(std::sync::atomic::Ordering::Relaxed) {
                    crate::describe_command_pretty(&xml_argv, &xml_env, &execroot)
                } else {
                    crate::describe_command(&xml_argv, &xml_env, &execroot, true)
                }
            )));
        }
    }
    let live_log_path = dir.join("test.log");
    let mut streamer: Option<StreamedTestOutput> = None;
    let streamed_any = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut hooks = zel_sandbox::ExecHooks::default();
    if let Some(sink) = exec.and_then(|e| e.streamed_out.as_ref()) {
        let log_for_hook = live_log_path.clone();
        let file_mutex = std::sync::Arc::new(std::sync::Mutex::new(
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&log_for_hook)?,
        ));
        let streamed_any_bg = streamed_any.clone();
        hooks.stream_out = Some(std::sync::Arc::new(move |chunk: &[u8]| {
            use std::io::Write;
            if !chunk.is_empty() {
                streamed_any_bg.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if let Ok(mut f) = file_mutex.lock() {
                let _ = f.write_all(chunk);
                let _ = f.flush();
            }
        }));
        streamer = Some(StreamedTestOutput::start(
            live_log_path.clone(),
            sink.clone(),
        )?);
    }
    let res = match exec {
        // Through the strategy registry (remote / dynamic / sandboxed / local ...), holding the
        // test's resources for the duration of the spawn.
        Some(e) => match e.runtime.resources.acquire(&e.resources) {
            // The test may run remotely, where local capacity is irrelevant.
            Err(msg) if e.runtime.remote.is_none() => Err(std::io::Error::other(msg)),
            held => {
                let _held = held.ok();
                let desc = format!("Testing {}", spec.label);
                let exec_res = if hooks.stream_out.is_some() {
                    e.runtime
                        .execute_with_hooks(&sp, &desc, &execroot, &fs, e.reporter, &hooks)
                } else {
                    e.runtime.execute(&sp, &desc, &execroot, &fs, e.reporter)
                };
                match exec_res {
                    Ok(r) => r,
                    Err(msg) => Err(std::io::Error::other(format!("{} failed: {msg}", desc))),
                }
            }
        },
        None => zel_sandbox::execute_spawn_local_with(&sp, &execroot, &fs, &hooks),
    };
    hooks.stream_out = None;
    let dur = t.elapsed().as_millis() as u64;
    match res {
        Ok(r) => {
            if r.catastrophic
                || matches!(
                    r.status,
                    SpawnStatus::ExecutionFailed
                        | SpawnStatus::ExecutionDenied
                        | SpawnStatus::InvalidTimeout
                        | SpawnStatus::RemoteCacheEvicted
                        | SpawnStatus::MissingInputs
                )
            {
                if let Some(st) = streamer.take() {
                    let _ = st.close();
                }
                let msg = r
                    .failure_message
                    .unwrap_or_else(|| format!("Test spawn failed ({:?})", r.status));
                return Err(std::io::Error::other(msg));
            }
            if spec.coverage {
                if let Some(e) = exec {
                    let coverage_paths: Vec<String> =
                        [dir.join("coverage.dat"), dir.join("_coverage")]
                            .iter()
                            .filter_map(|path| path.strip_prefix(&spec.exec_root).ok())
                            .map(|path| path.to_string_lossy().into_owned())
                            .collect();
                    e.runtime
                        .materialize_remote_outputs(&coverage_paths, &s(&spec.exec_root))
                        .map_err(std::io::Error::other)?;
                }
            }
            let mut log = r.stdout.clone();
            log.extend_from_slice(&r.stderr);
            let timed_out = r.status == SpawnStatus::Timeout;
            if log.windows(27).any(|w| w == b"tools/test/test-setup.sh: l") {
                let text = String::from_utf8_lossy(&log);
                let mut cleaned = String::new();
                for l in text.lines() {
                    if let Some((_, rest)) = l.split_once("tools/test/test-setup.sh: line ") {
                        if let Some((_, tail)) = rest.split_once(": ") {
                            let _ =
                                writeln!(cleaned,
                                "external/bazel_tools/tools/test/test-setup.sh: line 270: {tail}"
                            );
                            continue;
                        }
                    }
                    cleaned.push_str(l);
                    cleaned.push('\n');
                }
                log = cleaned.into_bytes();
            }
            let pre_trailer_len = log.len();
            let mut exit_code = r.exit_code;
            let mut premature_exit = false;
            let mut cachable = matches!(
                r.status,
                SpawnStatus::Success
                    | SpawnStatus::NonZeroExit
                    | SpawnStatus::Timeout
                    | SpawnStatus::OutOfMemory
            ) && !r.catastrophic;
            // Always delete TEST_PREMATURE_EXIT_FILE; if it existed when the test passed, force
            // failed and non-cachable (`StandaloneTestStrategy.java`).
            if std::fs::remove_file(dir.join("test.exited_prematurely")).is_ok()
                && exit_code == 0
                && !timed_out
            {
                premature_exit = true;
                cachable = false;
                exit_code = 1;
                log.extend_from_slice(
                    b"-- Test exited prematurely (TEST_PREMATURE_EXIT_FILE exists) --\n",
                );
            }
            let mut sharding_unsupported = false;
            if exit_code == 0
                && !timed_out
                && spec.shard_count > 1
                && spec.check_sharding_support
                && !dir.join("test.shard").exists()
            {
                exit_code = 1;
                sharding_unsupported = true;
                cachable = false;
                log.extend_from_slice(b"Sharding requested, but the test runner did not advertise support for it by touching TEST_SHARD_STATUS_FILE. Either remove the 'shard_count' attribute, use a test runner that supports sharding or temporarily disable this check via --noincompatible_check_sharding_support.\n");
            }
            if !streamed_any.load(std::sync::atomic::Ordering::SeqCst) {
                write_writable_file(&live_log_path, &log)?;
            } else if log.len() > pre_trailer_len {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&live_log_path)
                {
                    let _ = f.write_all(&log[pre_trailer_len..]);
                    let _ = f.flush();
                }
            }
            if let Some(st) = streamer.take() {
                st.close()?;
            }
            if streamed_any.load(std::sync::atomic::Ordering::SeqCst) {
                write_writable_file(&live_log_path, &log)?;
            }
            let xml = dir.join("test.xml");
            let xml_generated = !xml.exists() && !sharding_unsupported;
            // The test spawn (and the XML generator spawn) are logged like any other spawn.
            if let Some(e) = exec {
                let cwd_rel = |p: &Path| rel_exec(p).path_string().to_string();
                // The test action's own log paths (not the per-attempt scratch directory) and the
                // setup script under its repository exec path.
                let log_dir = if dir.to_string_lossy().contains("test_attempts") {
                    // `<unit>/test_attempts/attempt_N.tmp` -> `<unit>`
                    let mut ld = dir.to_path_buf();
                    while ld.file_name().is_some_and(|n| n != "test_attempts") && ld.pop() {}
                    ld.pop();
                    ld
                } else if dir.ends_with("attempt") {
                    dir.parent().unwrap_or(dir).to_path_buf()
                } else {
                    dir.to_path_buf()
                };
                // `TestRunnerAction`'s declared outputs (per-action testlogs directory).
                let outputs_logged: Vec<String> = [
                    "test.exited_prematurely",
                    "test.infrastructure_failure",
                    "test.outputs",
                    "test.outputs_manifest/ANNOTATIONS",
                    "test.outputs_manifest/ANNOTATIONS.pb",
                    "test.outputs_manifest/MANIFEST",
                    "test.raw_splitlogs/test.splitlogs",
                    "test.unused_runfiles_log",
                    "test.warnings",
                    "test.xml",
                ]
                .iter()
                .map(|n| cwd_rel(&log_dir.join(n)))
                .collect();
                let mut logged_argv = sp.argv.clone();
                if let Some(a0) = logged_argv.first_mut() {
                    if let Some(shown) = bazel_tools_test_tool_path(a0) {
                        *a0 = shown;
                    }
                }
                let info = zel_events::ActionInfo {
                    id: cwd_rel(&dir.join("test.log")),
                    owner: spec.label.clone(),
                    mnemonic: "TestRunner".into(),
                    progress_message: format!("Testing {}", spec.label),
                    argv: logged_argv,
                    env: sp.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                    inputs: logged_test_inputs(spec, dir),
                    outputs: outputs_logged,
                    is_spawn: true,
                    // The effective test timeout is a requirement of the test spawn itself.
                    execution_info: {
                        let mut info = e.execution_info.clone();
                        info.insert("timeout".to_string(), spec.timeout_secs.to_string());
                        info
                    },
                    tool_inputs: Default::default(),
                    symlink: None,
                    runfiles_trees: Vec::new(),
                    unresolved_symlinks: spec.unresolved_symlink_inputs.clone(),
                };
                let res_info = zel_events::ActionResultInfo {
                    cache_hit: false,
                    success: true,
                    exit_code: r.exit_code,
                    runner: Some(r.runner_name.clone()),
                    wall_time_ms: dur,
                    start_millis: 0,
                    ..Default::default()
                };
                let gen_res_info = zel_events::ActionResultInfo {
                    exit_code: 0,
                    ..res_info.clone()
                };
                e.reporter.action_started(&info);
                e.reporter.action_finished(&info, &res_info);
                if xml_generated {
                    let gen = zel_events::ActionInfo {
                        id: cwd_rel(&dir.join("test.xml")),
                        owner: spec.label.clone(),
                        mnemonic: "TestRunner".into(),
                        progress_message: format!("Testing {}", spec.label),
                        argv: vec![
                            format!("external/bazel_tools/tools/test/{}", xml_tool_name(e)),
                            cwd_rel(&log_dir.join("test.log")),
                            cwd_rel(&log_dir.join("test.xml")),
                            (dur / 1000).to_string(),
                            r.exit_code.to_string(),
                        ],
                        env: {
                            let mut e: BTreeMap<String, String> =
                                sp.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                            e.insert("TEST_NAME".into(), spec.label.clone());
                            e.insert("TEST_SHARD_INDEX".into(), shard.to_string());
                            e.insert("TEST_TOTAL_SHARDS".into(), spec.shard_count.to_string());
                            e.into_iter().collect()
                        },
                        inputs: vec![
                            (cwd_rel(&log_dir.join("test.log")), false),
                            (
                                format!("external/bazel_tools/tools/test/{}", xml_tool_name(e)),
                                false,
                            ),
                        ],
                        outputs: vec![cwd_rel(&log_dir.join("test.xml"))],
                        is_spawn: true,
                        ..Default::default()
                    };
                    e.reporter.action_started(&gen);
                    e.reporter.action_finished(&gen, &gen_res_info);
                }
            }
            if xml_generated {
                let spawned = match exec.filter(|e| e.xml_generator.is_some()) {
                    Some(e) => run_xml_generator_spawn(
                        spec, e, &sp.env, dir, shard, &execroot, exit_code, dur, &fs,
                    ),
                    None => false,
                };
                if !spawned || !xml.exists() {
                    write_writable_file(
                        &xml,
                        synthesize_xml_bytes(&spec.label, exit_code, timed_out, dur, &log)
                            .as_bytes(),
                    )?;
                }
            }
            Ok(AttemptResult {
                exit_code,
                timed_out,
                duration_ms: dur,
                log,
                sharding_unsupported,
                premature_exit,
                cachable,
                run,
                shard,
                attempt,
                runner: r.runner_name.clone(),
                xml_generated,
                remotely_cached: r.runner_name.contains("cache hit"),
                is_remote_strategy: r.runner_name == "remote",
            })
        }
        Err(e) => {
            if let Some(st) = streamer.take() {
                let _ = st.close();
            }
            Err(e)
        }
    }
}

fn write_writable_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_symlink() {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode();
            if mode & 0o200 == 0 {
                let _ =
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o200));
            }
        }
    }
    std::fs::write(path, bytes)
}

/// Everything one (run, shard) unit produced, merged in shard order by [`run_test_in`].
struct UnitOutcome {
    unit_status: TestStatus,
    unit_failed: usize,
    unit_exit: i32,
    last_exit: i32,
    times: Vec<u64>,
    log: Vec<u8>,
    failed_attempts: usize,
    xml_src: Option<PathBuf>,
    coverage: Vec<PathBuf>,
    attempts: Vec<AttemptResult>,
}

/// Runs a test target: for each of `runs_per_test` runs and each shard, up to `flaky_attempts`
/// attempts (stopping at the first pass). Writes `test.log`, `test.xml`, `test.cache_status` (and
/// `test_attempts/attempt_N.log` for failed attempts of flaky runs) under `test_log_dir`.
pub fn run_test(spec: &TestSpec) -> std::io::Result<TestResult> {
    run_test_in(spec, None)
}

/// [`run_test`] through the spawn strategy registry of `exec` (when given).
pub fn run_test_in(spec: &TestSpec, exec: Option<&TestExec>) -> std::io::Result<TestResult> {
    std::fs::create_dir_all(&spec.test_log_dir)?;
    let _ = std::fs::create_dir_all(spec.test_log_dir.join("test.outputs_manifest"));
    let _ = std::fs::create_dir_all(spec.test_log_dir.join("test.raw_splitlogs"));
    let runs = spec.runs_per_test.max(1);
    let shards = spec.shard_count.max(1);
    let mut all_attempts: Vec<AttemptResult> = Vec::new();
    let mut failed_attempts = 0usize;
    let mut times = Vec::new();
    let mut overall = TestStatus::Passed;
    let mut full_log: Vec<u8> = Vec::new();
    let mut any_flaky = false;
    let mut xml_src: Option<PathBuf> = None;
    let mut last_exit = 0;
    // Exit code of the unit that determined the aggregated (most severe) status.
    let mut overall_exit: Option<i32> = None;
    let start_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut coverage_files: Vec<PathBuf> = Vec::new();
    let mut cancelled_shards = BTreeSet::new();
    let run_unit = |run: u32, shard: u32| -> std::io::Result<UnitOutcome> {
        let mut u_last_exit = 0;
        let mut u_times: Vec<u64> = Vec::new();
        let mut u_log: Vec<u8> = Vec::new();
        let mut u_failed_attempts = 0usize;
        let mut u_xml_src: Option<PathBuf> = None;
        let mut u_coverage: Vec<PathBuf> = Vec::new();
        let mut u_attempts: Vec<AttemptResult> = Vec::new();
        let base = unit_log_dir(&spec.test_log_dir, run, runs, shard, spec.shard_count);
        std::fs::create_dir_all(&base)?;
        for stale_dir in [
            "test.outputs",
            "test.outputs_manifest",
            "test.raw_splitlogs",
            "test_attempts",
            "_coverage",
        ] {
            let _ = std::fs::remove_dir_all(base.join(stale_dir));
        }
        for stale_file in [
            "test.log",
            "test.xml",
            "test.warnings",
            "test.unused_runfiles_log",
            "test.infrastructure_failure",
            "test.err",
            "test.exited_prematurely",
            "test.shard",
            "coverage.dat",
            "test.zip",
        ] {
            let _ = std::fs::remove_file(base.join(stale_file));
        }
        let _ = std::fs::create_dir_all(base.join("test.outputs_manifest"));
        let _ = std::fs::create_dir_all(base.join("test.raw_splitlogs"));
        let max_attempts = spec.flaky_attempts.max(1);
        let mut unit_status = TestStatus::Failed;
        let mut unit_failed = 0;
        let mut unit_exit = 0;
        for attempt in 1..=max_attempts {
            let adir = if max_attempts > 1 {
                base.join(format!("test_attempts/attempt_{attempt}.tmp"))
            } else {
                base.join("attempt")
            };
            let r = run_attempt(spec, &adir, shard, run, attempt, exec)?;
            u_last_exit = r.exit_code;
            unit_exit = r.exit_code;
            u_times.push(r.duration_ms);
            let pass =
                r.exit_code == 0 && !r.timed_out && !r.sharding_unsupported && !r.premature_exit;
            if r.sharding_unsupported {
                unit_status = TestStatus::NoStatus;
            } else if pass {
                unit_status = TestStatus::Passed;
            } else if r.timed_out {
                unit_status = TestStatus::Timeout;
            } else {
                unit_status = TestStatus::Failed;
            }
            u_log.extend_from_slice(&r.log);
            if !pass {
                unit_failed += 1;
                u_failed_attempts += 1;
            }
            let is_final_attempt =
                max_attempts == 1 || attempt == max_attempts || pass || r.sharding_unsupported;
            if !is_final_attempt {
                let att_dir = base.join("test_attempts");
                std::fs::create_dir_all(&att_dir)?;
                write_writable_file(&att_dir.join(format!("attempt_{attempt}.log")), &r.log)?;
                // Archive failed attempt outputs (`test.*` -> `attempt_N.*`) into
                // `test_attempts/` without polluting `base/` (`StandaloneTestStrategy.renameOutputs`).
                if let Ok(rd) = std::fs::read_dir(&adir) {
                    for entry in rd.flatten() {
                        let src = entry.path();
                        let Some(fname) = src.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        if fname == "test.log" {
                            continue;
                        }
                        if fname.contains("test") {
                            let mapped = fname.replacen("test", &format!("attempt_{attempt}"), 1);
                            let dst = att_dir.join(mapped);
                            if src.is_dir() {
                                let has_any = std::fs::read_dir(&src)
                                    .map(|mut d| d.next().is_some())
                                    .unwrap_or(false);
                                if !has_any {
                                    continue;
                                }
                                let _ = std::fs::remove_dir_all(&dst);
                                if std::fs::rename(&src, &dst).is_err() {
                                    let _ = copy_dir(&src, &dst);
                                }
                            } else {
                                let _ = std::fs::remove_file(&dst);
                                if std::fs::rename(&src, &dst).is_err() {
                                    let _ = std::fs::copy(&src, &dst);
                                }
                            }
                        }
                    }
                }
            } else {
                let dst_xml = base.join("test.xml");
                let _ = std::fs::remove_file(&dst_xml);
                let x = adir.join("test.xml");
                if x.exists() && std::fs::copy(&x, &dst_xml).is_ok() {
                    u_xml_src = Some(dst_xml);
                }
                let dst_uo = base.join("test.outputs");
                let _ = std::fs::remove_dir_all(&dst_uo);
                let uo = adir.join("test.outputs");
                if uo.is_dir() {
                    let _ = copy_dir(&uo, &dst_uo);
                }
                write_writable_file(&base.join("test.log"), &r.log)?;
                if spec.coverage && pass {
                    let cov = adir.join("coverage.dat");
                    if cov.exists() {
                        let dst = base.join("coverage.dat");
                        if std::fs::copy(&cov, &dst).is_ok() {
                            u_coverage.push(dst);
                        }
                    }
                }
                for extra_dir in ["test.outputs_manifest", "test.raw_splitlogs"] {
                    let dst_d = base.join(extra_dir);
                    let _ = std::fs::remove_dir_all(&dst_d);
                    let _ = std::fs::create_dir_all(&dst_d);
                    let src_d = adir.join(extra_dir);
                    if src_d.is_dir() {
                        let _ = copy_dir(&src_d, &dst_d);
                    }
                }
                for extra_file in [
                    "test.warnings",
                    "test.unused_runfiles_log",
                    "test.infrastructure_failure",
                    "test.err",
                ] {
                    let dst_f = base.join(extra_file);
                    let _ = std::fs::remove_file(&dst_f);
                    let src_f = adir.join(extra_file);
                    if src_f.exists() {
                        let _ = std::fs::copy(&src_f, &dst_f);
                    }
                }
            }
            let stop_unit = pass || r.sharding_unsupported;
            let _ = std::fs::remove_dir_all(&adir);
            u_attempts.push(r);
            if stop_unit {
                break;
            }
        }
        Ok(UnitOutcome {
            unit_status,
            unit_failed,
            unit_exit,
            last_exit: u_last_exit,
            times: u_times,
            log: u_log,
            failed_attempts: u_failed_attempts,
            xml_src: u_xml_src,
            coverage: u_coverage,
            attempts: u_attempts,
        })
    };
    // `StandaloneTestStrategy`: every (run, shard) pair is its own action, so with
    // `--runs_per_test` the runs execute concurrently too (bounded by the local resource
    // manager), like Bazel. Concurrent-run cancellation needs the serial order, so it keeps it.
    let parallel_runs = runs > 1
        && exec.is_some_and(|e| !e.exclusive)
        && !(spec.runs_per_test_detects_flakes
            && spec.cancel_concurrent_tests != CancelConcurrentTests::Never);
    let mut precomputed: Vec<Vec<(u32, std::io::Result<UnitOutcome>)>> = Vec::new();
    if parallel_runs {
        let units: Vec<(u32, u32)> = (0..runs)
            .flat_map(|r| (0..shards).map(move |s| (r, s)))
            .collect();
        let workers = units.len().min(64);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let slots: Vec<std::sync::Mutex<Option<std::io::Result<UnitOutcome>>>> =
            units.iter().map(|_| std::sync::Mutex::new(None)).collect();
        std::thread::scope(|sc| {
            for _ in 0..workers {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&(r, s)) = units.get(i) else { break };
                    let out =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_unit(r, s)))
                            .unwrap_or_else(|_| {
                                Err(std::io::Error::other("test run thread panicked"))
                            });
                    *slots[i].lock().unwrap() = Some(out);
                });
            }
        });
        let mut it = slots.into_iter();
        for _ in 0..runs {
            let mut v = Vec::new();
            for s in 0..shards {
                let o = it.next().unwrap().into_inner().unwrap().unwrap();
                v.push((s, o));
            }
            precomputed.push(v);
        }
    }
    for run in 0..runs {
        let shard_list: Vec<u32> = (0..shards)
            .filter(|s| !cancelled_shards.contains(s))
            .collect();
        let outcomes: Box<dyn Iterator<Item = (u32, std::io::Result<UnitOutcome>)> + '_> =
            if parallel_runs {
                Box::new(std::mem::take(&mut precomputed[run as usize]).into_iter())
            } else if exec.is_some_and(|e| !e.exclusive) && shard_list.len() > 1 {
                let results: Vec<(u32, std::io::Result<UnitOutcome>)> = std::thread::scope(|sc| {
                    let handles: Vec<_> = shard_list
                        .iter()
                        .map(|&shard| (shard, sc.spawn(move || run_unit(run, shard))))
                        .collect();
                    handles
                        .into_iter()
                        .map(|(shard, h)| {
                            (
                                shard,
                                h.join().unwrap_or_else(|_| {
                                    Err(std::io::Error::other("test shard thread panicked"))
                                }),
                            )
                        })
                        .collect()
                });
                Box::new(results.into_iter())
            } else {
                Box::new(
                    shard_list
                        .into_iter()
                        .map(|shard| (shard, run_unit(run, shard))),
                )
            };
        for (shard, outcome) in outcomes {
            let UnitOutcome {
                unit_status,
                unit_failed,
                unit_exit,
                last_exit: unit_last_exit,
                times: unit_times,
                log: unit_log,
                failed_attempts: unit_failed_attempts,
                xml_src: unit_xml_src,
                coverage: unit_coverage,
                attempts: unit_attempts,
            } = outcome?;
            last_exit = unit_last_exit;
            times.extend(unit_times);
            full_log.extend_from_slice(&unit_log);
            failed_attempts += unit_failed_attempts;
            if unit_xml_src.is_some() {
                xml_src = unit_xml_src;
            }
            coverage_files.extend(unit_coverage);
            all_attempts.extend(unit_attempts);
            if unit_status == TestStatus::Passed && unit_failed > 0 {
                any_flaky = true;
            }
            // Keep moving on to remaining shards even when sharding_unsupported is detected.
            if unit_status == TestStatus::NoStatus
                && !all_attempts.last().is_some_and(|a| a.sharding_unsupported)
            {
                overall = TestStatus::NoStatus;
                break;
            } else if unit_status == TestStatus::NoStatus {
                overall = TestStatus::NoStatus;
            } else if !unit_status.is_passed() {
                // `TestResultAggregator.aggregateStatus`: the most severe status wins.
                let next = if overall == TestStatus::NoStatus {
                    // Unsupported sharding stays reported as such.
                    overall
                } else {
                    overall.aggregate(unit_status)
                };
                if next != overall {
                    overall = next;
                    overall_exit = Some(unit_exit);
                }
            }
            if spec.runs_per_test_detects_flakes {
                let cancel = match spec.cancel_concurrent_tests {
                    CancelConcurrentTests::Never => false,
                    CancelConcurrentTests::OnFailed => {
                        matches!(unit_status, TestStatus::Failed | TestStatus::Timeout)
                    }
                    CancelConcurrentTests::OnPassed => unit_status.is_passed(),
                };
                if cancel {
                    cancelled_shards.insert(shard);
                }
            }
        }
        if overall == TestStatus::NoStatus && !all_attempts.iter().any(|a| a.sharding_unsupported) {
            break;
        }
    }
    if overall == TestStatus::Passed && any_flaky {
        overall = TestStatus::Flaky;
    }
    if spec.runs_per_test_detects_flakes && runs > 1 {
        let any_pass = all_attempts
            .iter()
            .any(|a| a.exit_code == 0 && !a.timed_out && !a.sharding_unsupported);
        let any_fail = all_attempts
            .iter()
            .any(|a| a.exit_code != 0 || a.timed_out || a.sharding_unsupported);
        if any_pass && any_fail {
            overall = TestStatus::Flaky;
        }
    }
    let log_path = spec.test_log_dir.join("test.log");
    let xml_path = spec.test_log_dir.join("test.xml");
    if runs > 1 || spec.shard_count > 1 {
        // Aggregate: top-level test.log concatenates all units.
        std::fs::write(&log_path, &full_log)?;
        if let Some(x) = xml_src {
            let _ = std::fs::copy(&x, &xml_path);
        }
    }
    let duration_ms = times.iter().copied().max().unwrap_or(0);
    let any_uncachable =
        all_attempts.iter().any(|a| !a.cachable && a.premature_exit) && !overall.is_passed();
    let remotely_cached =
        !all_attempts.is_empty() && all_attempts.iter().all(|a| a.remotely_cached);
    let is_remote_strategy = all_attempts.iter().any(|a| a.is_remote_strategy);
    let total_attempts = all_attempts.len();
    let mut failed_logs: Vec<String> = Vec::new();
    if !overall.is_passed() && overall != TestStatus::Incomplete && overall != TestStatus::NoStatus
    {
        failed_logs.push(s(&log_path));
    }
    if let Ok(rd) = std::fs::read_dir(spec.test_log_dir.join("test_attempts")) {
        let mut v: Vec<String> = rd
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "log"))
            .map(|p| s(&p))
            .collect();
        v.sort();
        failed_logs.extend(v);
    }
    let result = TestResult {
        status: overall,
        failed_attempts,
        total_attempts,
        failed_logs,
        attempts: all_attempts,
        duration_ms,
        times_ms: times,
        log_path,
        xml_path: xml_path.clone(),
        cached: false,
        cachable: overall != TestStatus::Incomplete
            && overall != TestStatus::NoStatus
            && !any_uncachable,
        remotely_cached,
        is_remote_strategy,
        runs: runs as usize,
        shard_count: spec.shard_count,
        exit_code: if overall.is_passed() {
            last_exit
        } else {
            overall_exit.unwrap_or(last_exit)
        },
        start_time_ms: start_ms,
        has_coverage: spec.coverage,
        test_case: parse_xml_file(&xml_path),
        unit_cases: (0..runs)
            .flat_map(|run| (0..shards).map(move |shard| (run, shard)))
            .map(|(run, shard)| {
                let base = unit_log_dir(&spec.test_log_dir, run, runs, shard, spec.shard_count);
                parse_xml_file(&base.join("test.xml"))
            })
            .collect(),
    };
    if spec.coverage {
        merge_coverage(spec, &coverage_files)?;
    }
    if overall != TestStatus::NoStatus {
        write_cache_status(&spec.test_log_dir, &result)?;
    }
    Ok(result)
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let t = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &t)?;
        } else {
            std::fs::copy(e.path(), t)?;
        }
    }
    Ok(())
}

/// Parses `test.xml` into the `TestCase` tree stored in `test.cache_status`.
fn parse_xml_file(p: &Path) -> Option<test_status::TestCase> {
    let text = std::fs::read_to_string(p).ok()?;
    test_status::parse_test_xml(&text).ok().flatten()
}

/// Merges per-shard/run `coverage.dat` files into `<test_log_dir>/coverage.dat` with the LCOV
/// merger (a single file is copied as is).
fn merge_coverage(spec: &TestSpec, files: &[PathBuf]) -> std::io::Result<()> {
    let out = spec.test_log_dir.join("coverage.dat");
    match files.len() {
        0 => {
            // "Always create the coverage report": an empty file when nothing was collected.
            if !out.exists() {
                std::fs::write(&out, b"")?;
            }
        }
        1 => {
            if files[0] != out {
                std::fs::copy(&files[0], &out)?;
            }
        }
        _ => {
            let Some(merger) = &spec.lcov_merger else {
                return Ok(());
            };
            // The guard removes the list on every exit path, including a failed spawn (`?`).
            let list =
                zel_util::scratch::ScratchPath::new(spec.test_log_dir.join("coverage_reports.tmp"));
            let text: Vec<String> = files.iter().map(|f| s(f)).collect();
            std::fs::write(list.path(), text.join("\n"))?;
            let status = std::process::Command::new(merger)
                .arg(format!("--reports_file={}", s(list.path())))
                .arg(format!("--output_file={}", s(&out)))
                .status()?;
            drop(list);
            if !status.success() {
                return Err(std::io::Error::other("lcov merger failed"));
            }
        }
    }
    Ok(())
}

/// Writes `test.cache_status`, the serialized `TestResultData` (`test_status.proto`).
pub fn write_cache_status(dir: &Path, r: &TestResult) -> std::io::Result<()> {
    let passed = r.status.is_passed();
    let mut failed_logs: Vec<String> = r.failed_logs.clone();
    if failed_logs.is_empty() {
        if !passed && r.status != TestStatus::Incomplete {
            failed_logs.push(s(&r.log_path));
        }
        if let Ok(rd) = std::fs::read_dir(dir.join("test_attempts")) {
            let mut v: Vec<String> = rd
                .filter_map(std::result::Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "log"))
                .map(|p| s(&p))
                .collect();
            v.sort();
            failed_logs.extend(v);
        }
    }
    let d = TestResultData {
        cachable: Some(r.cachable && r.status != TestStatus::Incomplete),
        test_passed: Some(passed),
        status: Some(r.status as u64),
        failed_logs,
        has_coverage: Some(r.has_coverage),
        remotely_cached: Some(r.remotely_cached),
        is_remote_strategy: Some(r.is_remote_strategy),
        test_times: r.times_ms.iter().map(|t| *t as i64).collect(),
        passed_log: passed.then(|| s(&r.log_path)),
        test_process_times: r.times_ms.iter().map(|t| *t as i64).collect(),
        run_duration_millis: Some(r.duration_ms as i64),
        test_case: r.test_case.clone(),
        start_time_millis_epoch: Some(r.start_time_ms as i64),
        exit_code: Some(r.exit_code),
        ..Default::default()
    };
    write_writable_file(&dir.join("test.cache_status"), &d.encode())
}

/// Reads a previously written `test.cache_status` (for `--cache_test_results`).
pub fn read_cache_status(dir: &Path) -> Option<TestResult> {
    let b = std::fs::read(dir.join("test.cache_status")).ok()?;
    let d = TestResultData::decode(&b).ok()?;
    let status = TestStatus::from_i32(d.status_or_default());
    if !dir.join("test.log").exists() {
        return None;
    }
    let dur = d.run_duration_millis.unwrap_or(0).max(0) as u64;
    let xml_path = dir.join("test.xml");
    let test_case = d.test_case.or_else(|| parse_xml_file(&xml_path));
    let logged_attempts = d.failed_logs.len() + usize::from(d.passed_log.is_some());
    let total_attempts = d.test_times.len().max(logged_attempts).max(1);
    let failed_attempts = if !d.failed_logs.is_empty() {
        d.failed_logs.len()
    } else if status.is_passed() {
        d.test_times.len().saturating_sub(1)
    } else {
        total_attempts
    };
    Some(TestResult {
        status,
        attempts: Vec::new(),
        total_attempts,
        failed_attempts,
        failed_logs: d.failed_logs,
        duration_ms: dur,
        times_ms: if d.test_times.is_empty() {
            vec![dur]
        } else {
            d.test_times.iter().map(|t| *t as u64).collect()
        },
        log_path: dir.join("test.log"),
        xml_path,
        cached: true,
        cachable: d.cachable.unwrap_or(true),
        remotely_cached: d.remotely_cached.unwrap_or(false),
        is_remote_strategy: d.is_remote_strategy.unwrap_or(false),
        runs: 1,
        shard_count: 0,
        exit_code: d.exit_code.unwrap_or(0),
        start_time_ms: d.start_time_millis_epoch.unwrap_or(0).max(0) as u64,
        has_coverage: d.has_coverage.unwrap_or(false),
        unit_cases: vec![test_case.clone()],
        test_case,
    })
}

fn time_in_sec(ms: u64) -> String {
    format!("{:.1}s", ms as f64 / 1000.0)
}

/// Formats one summary line exactly like `TestSummaryPrinter.print` (verbose summary on).
pub fn format_summary_line(label: &str, r: &TestResult) -> String {
    strip_ansi_modes(&format_summary_line_marked(label, r, true))
}

/// [`format_summary_line`] with the printer's mode keywords around the status; `verbose` is
/// `--verbose_test_summary` (attempt and time summaries).
pub fn format_summary_line_marked(label: &str, r: &TestResult, verbose: bool) -> String {
    let cache_msg = if r.cached
        && !matches!(
            r.status,
            TestStatus::NoStatus | TestStatus::Incomplete | TestStatus::FailedToBuild
        ) {
        "(cached) "
    } else {
        ""
    };
    let message = format!("{}{}", cache_msg, r.status.name());
    let pad = 78usize.saturating_sub(message.len());
    let mode = match r.status {
        TestStatus::Passed => MODE_INFO,
        TestStatus::Flaky => MODE_WARNING,
        _ => MODE_ERROR,
    };
    let mut line = format!("{label:<pad$} {mode}{message}{MODE_DEFAULT}");
    if !verbose {
        return line;
    }
    let attempts = if r.attempts.is_empty() {
        r.total_attempts
    } else {
        r.attempts.len()
    };
    if attempts > 1 {
        match r.status {
            TestStatus::Flaky => {
                let _ = write!(
                    line,
                    ", failed in {} out of {}",
                    r.failed_attempts, attempts
                );
            }
            TestStatus::Timeout | TestStatus::Failed => {
                let _ = write!(line, " in {} out of {}", r.failed_attempts, attempts);
            }
            _ => {}
        }
    }
    if !matches!(r.status, TestStatus::NoStatus | TestStatus::FailedToBuild)
        && !r.times_ms.is_empty()
    {
        if r.times_ms.len() == 1 {
            let _ = write!(line, " in {}", time_in_sec(r.times_ms[0]));
        } else {
            let n = r.times_ms.len() as f64;
            let min = *r.times_ms.iter().min().unwrap();
            let max = *r.times_ms.iter().max().unwrap();
            let sum: u64 = r.times_ms.iter().sum();
            let sumsq: f64 = r.times_ms.iter().map(|&v| (v as f64) * (v as f64)).sum();
            let mean = sum as f64 / n;
            let dev = ((sumsq - sum as f64 * mean) / n).max(0.0).sqrt();
            let _ = write!(
                line,
                " in {0}\n  Stats over {1} runs: max = {0}, min = {2}, avg = {3}, dev = {4}",
                time_in_sec(max),
                r.times_ms.len(),
                time_in_sec(min),
                time_in_sec(mean as u64),
                time_in_sec(dev as u64)
            );
        }
    }
    line
}

/// `StringUtil.joinEnglishList(items, "and")`.
pub fn join_english_list(items: &[String]) -> String {
    match items.len() {
        0 => "nothing".to_string(),
        1 => items[0].clone(),
        2 => format!("{} and {}", items[0], items[1]),
        n => format!("{}, and {}", items[..n - 1].join(", "), items[n - 1]),
    }
}

/// `AnsiTerminalPrinter.Mode` keywords (`{#INFO#}`, `{#ERROR#}`, `{#WARNING#}`, `{#DEFAULT#}`), as
/// embedded in the strings Bazel hands to its terminal printer.
pub const MODE_INFO: &str = "{#INFO#}";
pub const MODE_ERROR: &str = "{#ERROR#}";
pub const MODE_WARNING: &str = "{#WARNING#}";
pub const MODE_DEFAULT: &str = "{#DEFAULT#}";

const MODES: [&str; 4] = [MODE_INFO, MODE_ERROR, MODE_WARNING, MODE_DEFAULT];

/// Removes the `AnsiTerminalPrinter` mode keywords (what the printer does without color).
pub fn strip_ansi_modes(s: &str) -> String {
    let mut out = s.to_string();
    for m in MODES {
        out = out.replace(m, "");
    }
    out
}

/// `AnsiTerminalPrinter`: replaces mode keywords with ANSI sequences when `use_color` is set (and
/// strips them otherwise). The terminal is reset and re-colored only when the mode changes.
#[derive(Debug, Clone)]
pub struct AnsiPrinter {
    use_color: bool,
    last_mode: &'static str,
}

impl AnsiPrinter {
    pub fn new(use_color: bool) -> Self {
        Self {
            use_color,
            last_mode: MODE_DEFAULT,
        }
    }

    pub fn use_color(&self) -> bool {
        self.use_color
    }

    pub fn render(&mut self, s: &str) -> String {
        if !self.use_color {
            return strip_ansi_modes(s);
        }
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(i) = rest.find("{#") {
            out.push_str(&rest[..i]);
            let tail = &rest[i..];
            match MODES.iter().find(|m| tail.starts_with(**m)) {
                Some(mode) => {
                    if self.last_mode != *mode {
                        out.push_str("\x1b[0m");
                        self.last_mode = mode;
                        match *mode {
                            MODE_INFO => out.push_str("\x1b[32m"),
                            MODE_ERROR => out.push_str("\x1b[31m\x1b[1m"),
                            MODE_WARNING => out.push_str("\x1b[35m"),
                            _ => {}
                        }
                    }
                    rest = &tail[mode.len()..];
                }
                None => {
                    out.push_str("{#");
                    rest = &tail[2..];
                }
            }
        }
        out.push_str(rest);
        out
    }
}

/// `TerminalTestResultNotifier.printStats` without `--check_tests_up_to_date`, with the printer's
/// mode keywords embedded. `ran_remotely` tells whether a failing test ran through a remote
/// strategy (`failed remotely` instead of `failed locally`).
pub fn format_stats_marked(
    executed: usize,
    results: &[(String, TestStatus)],
    ran_remotely: &dyn Fn(&str) -> bool,
) -> String {
    let mut pass = 0usize;
    let mut nostatus = 0usize;
    let mut f2b = 0usize;
    let mut failed_remote = 0usize;
    let mut failed_local = 0usize;
    for (label, st) in results {
        if st.is_passed() {
            pass += 1;
        } else if matches!(
            st,
            TestStatus::NoStatus | TestStatus::BlazeHaltedBeforeTesting
        ) {
            nostatus += 1;
        } else if *st == TestStatus::FailedToBuild {
            f2b += 1;
        } else if ran_remotely(label) {
            failed_remote += 1;
        } else {
            failed_local += 1;
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if pass == 1 {
        parts.push("1 test passes".into());
    } else if pass > 0 {
        parts.push(format!("{pass} tests pass"));
    }
    let mut add = |mode: &str, c: usize, sing: &str, plur: &str, msg: &str| {
        if c > 0 {
            parts.push(format!(
                "{}{} {} {}{}",
                mode,
                c,
                if c == 1 { sing } else { plur },
                msg,
                MODE_DEFAULT
            ));
        }
    };
    add(MODE_ERROR, f2b, "fails", "fail", "to build");
    add(MODE_ERROR, failed_local, "fails", "fail", "locally");
    add(MODE_ERROR, failed_remote, "fails", "fail", "remotely");
    add(MODE_WARNING, nostatus, "was", "were", "skipped");
    format!(
        "\nExecuted {} out of {} {}: {}.\n",
        executed,
        results.len(),
        if results.len() == 1 { "test" } else { "tests" },
        join_english_list(&parts)
    )
}

/// The `Executed N out of M tests: ...` trailer (`TerminalTestResultNotifier.printStats`).
pub fn format_stats(executed: usize, results: &[(String, TestStatus)]) -> String {
    strip_ansi_modes(&format_stats_marked(executed, results, &|_| false))
}

/// The `Finished with N passing and M failing tests up to date, K out of date.` trailer
/// (`TerminalTestResultNotifier.printStats` with `--check_tests_up_to_date`), with the printer's
/// mode keywords embedded.
pub fn format_check_up_to_date_stats_marked(results: &[(String, TestStatus)]) -> String {
    let pass = results.iter().filter(|(_, s)| s.is_passed()).count();
    let nostatus = results
        .iter()
        .filter(|(_, s)| {
            matches!(
                s,
                TestStatus::NoStatus | TestStatus::BlazeHaltedBeforeTesting
            )
        })
        .count();
    let failed = results.len().saturating_sub(pass).saturating_sub(nostatus);
    format!(
        "\nFinished with {} passing and {}{} failing{} tests up to date, {}{} out of date.{}\n",
        pass,
        if failed > 0 { MODE_ERROR } else { "" },
        failed,
        MODE_DEFAULT,
        if nostatus > 0 { MODE_ERROR } else { "" },
        nostatus,
        MODE_DEFAULT
    )
}

/// The `Finished with N passing and M failing tests up to date, K out of date.` trailer.
pub fn format_check_up_to_date_stats(results: &[(String, TestStatus)]) -> String {
    strip_ansi_modes(&format_check_up_to_date_stats_marked(results))
}

/// Per-unit log directory (`TestRunnerAction`): `run_R_of_T`, `shard_S_of_N`, or, when both
/// apply, the single combined `shard_S_of_N_run_R_of_T`. `run`/`shard` are 0-based.
pub fn unit_log_dir(base: &Path, run: u32, runs: u32, shard: u32, shard_count: u32) -> PathBuf {
    match (runs > 1, shard_count > 1) {
        (true, true) => base.join(format!(
            "shard_{}_of_{}_run_{}_of_{}",
            shard + 1,
            shard_count,
            run + 1,
            runs
        )),
        (true, false) => base.join(format!("run_{}_of_{}", run + 1, runs)),
        (false, true) => base.join(format!("shard_{}_of_{}", shard + 1, shard_count)),
        (false, false) => base.to_path_buf(),
    }
}

/// `ShellUtils.tokenize`: whitespace separated words with single/double quotes and backslash escapes.
pub fn shell_tokenize_words(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(n) = chars.next() {
                        if n != '\\' && n != '"' {
                            cur.push('\\');
                        }
                        cur.push(n);
                    }
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_word = true;
                }
                '\\' => {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                        in_word = true;
                    }
                }
                ' ' | '\t' => {
                    if in_word {
                        out.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                c => {
                    cur.push(c);
                    in_word = true;
                }
            },
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

/// Inputs of the test spawn as the execution log records them: every file of the runfiles tree
/// plus the XML generator and the test setup script (`TestRunnerAction.getInputs`).
fn logged_test_inputs(spec: &TestSpec, dir: &Path) -> Vec<(String, bool)> {
    let _ = dir;
    fn walk(p: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        for e in rd.flatten() {
            let path = e.path();
            let Ok(md) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            // Symlinks to directories (tree artifacts) are single inputs like in Bazel's tree.
            if md.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(&spec.runfiles_dir, &mut files);
    let rel = |p: &Path| -> String {
        let s = p
            .strip_prefix(&spec.exec_root)
            .map(|r| r.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string_lossy().into_owned());
        // Exec paths are slash-separated whatever the platform.
        if cfg!(windows) {
            s.replace('\\', "/")
        } else {
            s
        }
    };
    let mut v: Vec<String> = files
        .iter()
        .filter(|p| p.file_name().is_none_or(|n| n != "MANIFEST"))
        .map(|p| rel(p))
        .collect();
    v.push("external/bazel_tools/tools/test/generate-xml.sh".to_string());
    v.push("external/bazel_tools/tools/test/test-setup.sh".to_string());
    v.sort();
    v.dedup();
    v.into_iter().map(|p| (p, false)).collect()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn collect_runfiles_spawn_inputs_dedups_against_existing_and_keeps_order() {
        let root = std::env::temp_dir().join(format!("zel-rfin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let rf = root.join("t.runfiles/_main/sub");
        std::fs::create_dir_all(&rf).unwrap();
        std::fs::write(rf.join("a.txt"), b"a").unwrap();
        std::fs::write(rf.join("empty"), b"").unwrap();
        std::fs::write(root.join("t.runfiles/MANIFEST"), b"m").unwrap();
        std::os::unix::fs::symlink("a.txt", rf.join("rel_link")).unwrap();
        std::os::unix::fs::symlink("/abs/target", rf.join("abs_link")).unwrap();
        let pre = PathFragment::create("t.runfiles/_main/sub/a.txt");
        let mut inputs = vec![pre.clone()];
        let (mut empty, mut links) = (Vec::new(), Vec::new());
        collect_runfiles_spawn_inputs(
            &root.join("t.runfiles"),
            &root,
            &mut inputs,
            &mut empty,
            &mut links,
        );
        let got: std::collections::BTreeSet<String> =
            inputs.iter().map(|p| p.path_string().to_string()).collect();
        assert_eq!(inputs.len(), 4, "{inputs:?}");
        assert_eq!(
            inputs[0], pre,
            "pre-existing input stays first, no duplicate"
        );
        assert!(got.contains("t.runfiles/_main/sub/abs_link"));
        assert!(!got.iter().any(|p| p.ends_with("MANIFEST")));
        assert_eq!(empty.len(), 1);
        assert_eq!(links.len(), 1);
        assert!(links[0].path_string().ends_with("rel_link"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unit_log_dir_layout_matches_bazel() {
        let b = Path::new("/l");
        assert_eq!(unit_log_dir(b, 0, 1, 0, 0), PathBuf::from("/l"));
        assert_eq!(unit_log_dir(b, 1, 3, 0, 0), PathBuf::from("/l/run_2_of_3"));
        assert_eq!(
            unit_log_dir(b, 0, 1, 1, 4),
            PathBuf::from("/l/shard_2_of_4")
        );
        assert_eq!(
            unit_log_dir(b, 1, 3, 1, 4),
            PathBuf::from("/l/shard_2_of_4_run_2_of_3")
        );
    }

    use super::*;

    #[test]
    fn exit_status_signal_range_and_glibc_names() {
        assert_eq!(format_exit_status(128), "Exit 128");
        assert_eq!(format_exit_status(129), "Hangup");
        let names = [
            "Stack fault",
            "Child exited",
            "Continued",
            "Stopped (signal)",
            "Stopped",
            "Stopped (tty input)",
            "Stopped (tty output)",
            "Urgent I/O condition",
            "CPU time limit exceeded",
            "File size limit exceeded",
            "Virtual timer expired",
            "Profiling timer expired",
            "Window changed",
            "I/O possible",
            "Power failure",
            "Bad system call",
        ];
        for (index, name) in names.iter().enumerate() {
            assert_eq!(format_exit_status(144 + index as i32), *name);
        }
        assert_eq!(format_exit_status(191), "Signal 63");
        assert_eq!(format_exit_status(192), "Exit 192");
    }

    fn setup(name: &str, script: &str) -> TestSpec {
        let root = std::env::temp_dir().join(format!("zel-tr-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let rf = root.join("bin/t.runfiles/_main");
        std::fs::create_dir_all(&rf).unwrap();
        let exe = root.join("bin/t");
        std::fs::write(&exe, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let setup = root.join("test-setup.sh");
        install_test_setup(&setup).unwrap();
        TestSpec {
            label: "//pkg:t".into(),
            exe_runfiles_path: exe.to_string_lossy().into_owned(),
            exe_path: exe,
            runfiles_dir: root.join("bin/t.runfiles"),
            exec_root: root.clone(),
            workspace_name: "_main".into(),
            test_log_dir: root.join("testlogs/pkg/t"),
            size: "medium".into(),
            timeout_secs: 60,
            shard_count: 0,
            runs_per_test: 1,
            flaky_attempts: 1,
            runs_per_test_detects_flakes: false,
            cancel_concurrent_tests: CancelConcurrentTests::Never,
            run_under: None,
            args: vec![],
            env: BTreeMap::new(),
            base_env: TestBaseEnv {
                action_env: zel_util::action_env::EnvConfig::default().action_environment(false),
                ..Default::default()
            },
            test_filter: None,
            coverage: false,
            coverage_script: None,
            lcov_merger: None,
            coverage_manifest: None,
            zip_undeclared_outputs: false,
            setup_script: setup,
            kill_delay_ms: Some(200),
            test_tmpdir: None,
            check_sharding_support: false,
            test_runner_fail_fast: false,
            unresolved_symlink_inputs: Default::default(),
        }
    }

    #[test]
    fn merge_coverage_removes_reports_list_when_merger_cannot_spawn() {
        let mut spec = setup("merge_cov_spawn_fail", "#!/bin/sh\nexit 0\n");
        std::fs::create_dir_all(&spec.test_log_dir).unwrap();
        spec.lcov_merger = Some(spec.test_log_dir.join("no_such_merger"));
        let files = [
            spec.test_log_dir.join("a.dat"),
            spec.test_log_dir.join("b.dat"),
        ];
        assert!(merge_coverage(&spec, &files).is_err());
        assert!(!spec.test_log_dir.join("coverage_reports.tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cancels_later_runs_after_matching_result() {
        let mut failed = setup("cancel_on_failed", "#!/bin/sh\nexit 1\n");
        failed.runs_per_test = 3;
        failed.runs_per_test_detects_flakes = true;
        failed.cancel_concurrent_tests = CancelConcurrentTests::OnFailed;
        let failed_result = run_test(&failed).unwrap();
        assert_eq!(failed_result.status, TestStatus::Failed);
        assert_eq!(failed_result.attempts.len(), 1);

        let mut passed = setup("cancel_on_passed", "#!/bin/sh\nexit 0\n");
        passed.runs_per_test = 3;
        passed.runs_per_test_detects_flakes = true;
        passed.cancel_concurrent_tests = CancelConcurrentTests::OnPassed;
        let passed_result = run_test(&passed).unwrap();
        assert_eq!(passed_result.status, TestStatus::Passed);
        assert_eq!(passed_result.attempts.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn pass_fail_and_env() {
        let mut sp = setup("pf", "#!/bin/sh\necho \"$TEST_TARGET $TEST_SIZE ${TEST_TOTAL_SHARDS:-0} $TEST_WORKSPACE $1\"\n[ -d \"$TEST_TMPDIR\" ] && [ \"$PWD\" = \"$TEST_SRCDIR/_main\" ] || exit 7\n");
        sp.args = vec!["argA".into()];
        let r = run_test(&sp).unwrap();
        assert_eq!(
            r.status,
            TestStatus::Passed,
            "{}",
            String::from_utf8_lossy(&r.attempts[0].log)
        );
        let log = std::fs::read_to_string(&r.log_path).unwrap();
        assert!(log.contains("Executing tests from //pkg:t"), "{log}");
        assert!(log.contains("//pkg:t medium 0 _main argA"), "{log}");
        assert!(r.xml_path.exists());
        assert!(read_cache_status(&sp.test_log_dir).unwrap().cached);

        let sp = setup("fail", "#!/bin/sh\necho boom\nexit 3\n");
        let r = run_test(&sp).unwrap();
        assert_eq!(r.status, TestStatus::Failed);
        assert!(std::fs::read_to_string(&r.xml_path)
            .unwrap()
            .contains("exited with error code 3"));
    }

    #[cfg(unix)]
    #[test]
    fn flaky_timeout_runs_and_shards() {
        // Fails the first attempt, passes the second.
        let mut sp = setup("flaky", "#!/bin/sh\nf=\"$TEST_SRCDIR/../../flaky_marker\"\nif [ -e \"$f\" ]; then exit 0; fi\ntouch \"$f\"; exit 1\n");
        sp.flaky_attempts = 2;
        let _ = std::fs::remove_file(sp.exec_root.join("flaky_marker"));
        let r = run_test(&sp).unwrap();
        assert_eq!(r.status, TestStatus::Flaky, "{:?}", r.status);
        assert_eq!(r.attempts.len(), 2);
        assert!(format_summary_line("//pkg:t", &r).contains("FLAKY, failed in 1 out of 2"));
        assert!(sp.test_log_dir.join("test_attempts/attempt_1.log").exists());
        assert!(sp.test_log_dir.join("test_attempts/attempt_1.xml").exists());

        let mut sp = setup("to", "#!/bin/sh\nsleep 30\n");
        sp.timeout_secs = 1;
        let r = run_test(&sp).unwrap();
        assert_eq!(r.status, TestStatus::Timeout);

        let mut sp = setup(
            "shard",
            "#!/bin/sh\necho \"shard $TEST_SHARD_INDEX of $TEST_TOTAL_SHARDS\"\n",
        );
        sp.shard_count = 3;
        sp.runs_per_test = 2;
        let r = run_test(&sp).unwrap();
        assert_eq!(r.status, TestStatus::Passed);
        assert_eq!(r.attempts.len(), 6);
        let log = std::fs::read_to_string(&r.log_path).unwrap();
        assert!(log.contains("shard 2 of 3"));
        assert!(sp
            .test_log_dir
            .join("shard_3_of_3_run_2_of_2/test.log")
            .exists());
        assert!(format_summary_line("//pkg:t", &r).contains("Stats over 6 runs"));

        // Sharded test with check_sharding_support=true fails if it does not touch TEST_SHARD_STATUS_FILE
        let mut sp = setup("shard_support", "#!/bin/sh\nexit 0\n");
        sp.shard_count = 2;
        sp.check_sharding_support = true;
        let r = run_test(&sp).unwrap();
        assert_eq!(r.status, TestStatus::NoStatus);
        let log = std::fs::read_to_string(&r.log_path).unwrap();
        assert!(log.contains("Sharding requested, but the test runner did not advertise support for it by touching TEST_SHARD_STATUS_FILE"));
    }

    #[test]
    fn summary_formatting_matches_bazel() {
        let r = TestResult {
            exit_code: 0,
            start_time_ms: 0,
            has_coverage: false,
            test_case: None,
            unit_cases: Vec::new(),
            status: TestStatus::Passed,
            attempts: vec![],
            failed_attempts: 0,
            duration_ms: 100,
            times_ms: vec![100],
            log_path: PathBuf::new(),
            xml_path: PathBuf::new(),
            cached: false,
            cachable: true,
            runs: 1,
            ..Default::default()
        };
        let l = format_summary_line("//pkg:t", &r);
        assert_eq!(l.find("PASSED"), Some(78 - 6 + 1));
        assert!(l.starts_with("//pkg:t   ") && l.ends_with(" PASSED in 0.1s"));
        let mut c = r;
        c.cached = true;
        assert!(format_summary_line("//a:b", &c).contains("(cached) PASSED in 0.1s"));
        assert_eq!(
            format_stats(
                1,
                &[
                    ("a".into(), TestStatus::Passed),
                    ("b".into(), TestStatus::Failed)
                ]
            ),
            "\nExecuted 1 out of 2 tests: 1 test passes and 1 fails locally.\n"
        );
        assert_eq!(
            format_stats(
                3,
                &[
                    ("a".into(), TestStatus::Passed),
                    ("b".into(), TestStatus::Passed),
                    ("c".into(), TestStatus::Passed)
                ]
            ),
            "\nExecuted 3 out of 3 tests: 3 tests pass.\n"
        );
        assert_eq!(
            format_stats(0, &[]),
            "\nExecuted 0 out of 0 tests: nothing.\n"
        );
    }

    #[test]
    fn remote_failure_status_and_severity_aggregation() {
        assert_eq!(TestStatus::from_i32(6), TestStatus::RemoteFailure);
        assert_eq!(TestStatus::RemoteFailure.name(), "REMOTE FAILURE");
        assert!(!TestStatus::RemoteFailure.is_passed());
        // Larger `BlazeTestStatus` numbers win: TIMEOUT < FAILED < INCOMPLETE < REMOTE_FAILURE.
        assert_eq!(
            TestStatus::Timeout.aggregate(TestStatus::Failed),
            TestStatus::Failed
        );
        assert_eq!(
            TestStatus::Failed.aggregate(TestStatus::Timeout),
            TestStatus::Failed
        );
        assert_eq!(
            TestStatus::Failed.aggregate(TestStatus::RemoteFailure),
            TestStatus::RemoteFailure
        );
        assert_eq!(
            TestStatus::Passed.aggregate(TestStatus::Flaky),
            TestStatus::Flaky
        );
    }

    #[test]
    fn stats_split_remote_failures_and_color_modes() {
        let results = vec![
            ("a".to_string(), TestStatus::Failed),
            ("b".to_string(), TestStatus::Failed),
            ("c".to_string(), TestStatus::NoStatus),
        ];
        let marked = format_stats_marked(0, &results, &|l| l == "b");
        assert_eq!(
            marked,
            "\nExecuted 0 out of 3 tests: {#ERROR#}1 fails locally{#DEFAULT#}, {#ERROR#}1 fails remotely{#DEFAULT#}, and {#WARNING#}1 was skipped{#DEFAULT#}.\n"
        );
        assert_eq!(
            strip_ansi_modes(&marked),
            "\nExecuted 0 out of 3 tests: 1 fails locally, 1 fails remotely, and 1 was skipped.\n"
        );
        let mut color = AnsiPrinter::new(true);
        assert_eq!(
            color.render("a{#ERROR#}b{#DEFAULT#}c{#DEFAULT#}"),
            "a\x1b[0m\x1b[31m\x1b[1mb\x1b[0mc"
        );
        assert_eq!(
            AnsiPrinter::new(false).render("a{#INFO#}b{#DEFAULT#}"),
            "ab"
        );
        assert_eq!(
            format_check_up_to_date_stats_marked(&results),
            "\nFinished with 0 passing and {#ERROR#}2 failing{#DEFAULT#} tests up to date, {#ERROR#}1 out of date.{#DEFAULT#}\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn custom_test_tmpdir_is_honored() {
        let mut sp = setup(
            "tmpdir",
            "#!/bin/sh\ncase \"$TEST_TMPDIR\" in */custom_tmp_*/*) exit 0;; *) exit 1;; esac\n",
        );
        let custom = std::env::temp_dir().join(format!("custom_tmp_{}", std::process::id()));
        sp.test_tmpdir = Some(custom.clone());
        let r = run_test(&sp).unwrap();
        assert_eq!(r.status, TestStatus::Passed);
        let _ = std::fs::remove_dir_all(&custom);
    }

    #[cfg(unix)]
    #[test]
    fn premature_exit_file_fails_attempt_retries_and_marks_uncachable() {
        // Test exits 0 while leaving TEST_PREMATURE_EXIT_FILE behind => forced FAILED & uncachable.
        let sp = setup(
            "premature",
            "#!/bin/sh\ntouch \"$TEST_PREMATURE_EXIT_FILE\"\nexit 0\n",
        );
        let r = run_test(&sp).unwrap();
        assert_eq!(r.status, TestStatus::Failed);
        assert!(!r.cachable);
        assert!(r.attempts[0].premature_exit);
        let log = std::fs::read_to_string(&r.log_path).unwrap();
        assert!(
            log.contains("-- Test exited prematurely (TEST_PREMATURE_EXIT_FILE exists) --"),
            "{log}"
        );
        let cs = TestResultData::decode(
            &std::fs::read(sp.test_log_dir.join("test.cache_status")).unwrap(),
        )
        .unwrap();
        assert_eq!(cs.cachable, Some(false));

        // With flaky_attempts = 2, a premature exit on attempt 1 is retried.
        let mut sp2 = setup(
            "premature_retry",
            "#!/bin/sh\nf=\"$TEST_SRCDIR/../../marker_ok\"\nif [ -e \"$f\" ]; then exit 0; fi\ntouch \"$f\"\ntouch \"$TEST_PREMATURE_EXIT_FILE\"\nexit 0\n",
        );
        sp2.flaky_attempts = 2;
        let _ = std::fs::remove_file(sp2.exec_root.join("marker_ok"));
        let r2 = run_test(&sp2).unwrap();
        assert_eq!(r2.status, TestStatus::Flaky);
        assert_eq!(r2.attempts.len(), 2);
        assert!(r2.attempts[0].premature_exit);
        assert!(!r2.attempts[1].premature_exit);
    }

    #[test]
    fn test_policy_env_callable_binary_shards_coverage_and_runfiles_disabled() {
        let mut sp = setup("policy", "#!/bin/sh\nexit 0\n");
        sp.exe_runfiles_path = "pkg/my_test".into();
        sp.shard_count = 1; // shard_count == 1 must NOT export shard variables.
        sp.env.insert("COV_KEEP".into(), "from_rule".into());
        sp.base_env.test_env = zel_util::action_env::EnvConfig {
            test_env: zel_util::action_env::parse_env_vars(["=RUNFILES_MANIFEST_ONLY"]),
            ..Default::default()
        }
        .test_environment();

        let mut policy = TestPolicyConfig {
            runfiles_enabled: false,
            test_runner_fail_fast: true,
            split_coverage_post_processing: true,
            coverage_env: BTreeMap::from([
                ("COV_KEEP".into(), "from_cov".into()),
                ("COV_NEW".into(), "added".into()),
            ]),
        };
        sp.coverage = true;
        let attempt_dir = sp.exec_root.join("bazel-out/testlogs/pkg/t/attempt");
        let env = build_test_env_with_policy(&sp, &attempt_dir, 0, 0, 1, &policy);
        // `getCallablePathStringForOs(executionOs)`: native separators on a Windows execution OS.
        assert_eq!(
            env["TEST_BINARY"],
            if cfg!(windows) {
                "pkg\\my_test"
            } else {
                "pkg/my_test"
            }
        );
        assert!(
            !env.contains_key("TEST_TOTAL_SHARDS"),
            "shard_count=1 is not sharded"
        );
        assert_eq!(env["TESTBRIDGE_TEST_RUNNER_FAIL_FAST"], "1");
        assert_eq!(env["RUNFILES_MANIFEST_ONLY"], "1", "set after unset layers");
        assert_eq!(
            env["COV_KEEP"], "from_rule",
            "coverage_env uses putIfAbsent"
        );
        assert_eq!(env["COV_NEW"], "added");
        assert_eq!(env["SPLIT_COVERAGE_POST_PROCESSING"], "1");
        assert_eq!(
            env["XML_OUTPUT_FILE"],
            "bazel-out/testlogs/pkg/t/attempt/test.xml"
        );

        // Single-segment exe_runfiles_path gets "./" prefix; shard_count > 1 exports shard vars.
        sp.exe_runfiles_path = "my_test".into();
        sp.shard_count = 2;
        policy.runfiles_enabled = true;
        let env2 = build_test_env_with_policy(&sp, &attempt_dir, 1, 0, 1, &policy);
        assert_eq!(
            env2["TEST_BINARY"],
            if cfg!(windows) {
                ".\\my_test"
            } else {
                "./my_test"
            }
        );
        assert_eq!(env2["TEST_TOTAL_SHARDS"], "2");
        assert_eq!(env2["TEST_SHARD_INDEX"], "1");
    }

    #[test]
    fn test_tool_paths_are_shown_under_external_bazel_tools() {
        for (installed, shown) in [
            (
                "/ob/install/embedded_tools/tools/test/test-setup.sh",
                "test-setup.sh",
            ),
            (r"C:\ob\install\embedded_tools\tools\test\tw.exe", "tw.exe"),
        ] {
            assert_eq!(
                bazel_tools_test_tool_path(installed),
                Some(format!("external/bazel_tools/tools/test/{shown}"))
            );
        }
        assert_eq!(bazel_tools_test_tool_path("/usr/bin/true"), None);
    }

    #[test]
    fn callable_path_uses_the_execution_os_separator() {
        let p = PathFragment::create("src/google/protobuf/any_test.exe");
        assert_eq!(
            callable_path_string_for_os(&p, true),
            "src\\google\\protobuf\\any_test.exe"
        );
        assert_eq!(
            callable_path_string_for_os(&p, false),
            "src/google/protobuf/any_test.exe"
        );
        let single = PathFragment::create("my_test");
        assert_eq!(callable_path_string_for_os(&single, true), ".\\my_test");
        assert_eq!(callable_path_string_for_os(&single, false), "./my_test");
    }

    #[test]
    fn shell_tokenize_double_quote_backslash_preserves_non_quote_slash() {
        assert_eq!(
            shell_tokenize_words("-Dfoo=\"\\'foo\" -Dbar=\"a\\\\b\\\"c\" \"\\n\""),
            vec!["-Dfoo=\\'foo", "-Dbar=a\\b\"c", "\\n"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_setup_defaults_unset_empty_or_relative_home_to_test_tmpdir() {
        // Unset HOME -> HOME="$TEST_TMPDIR"
        let mut sp1 = setup(
            "home_unset",
            "#!/bin/sh\n[ \"$HOME\" = \"$TEST_TMPDIR\" ] || exit 1\n",
        );
        sp1.base_env.test_env = zel_util::action_env::ActionEnvironment::create(
            Default::default(),
            Default::default(),
            ["HOME".to_string()].into_iter().collect(),
        );
        let r1 = run_test(&sp1).unwrap();
        assert_eq!(
            r1.status,
            TestStatus::Passed,
            "{}",
            String::from_utf8_lossy(&r1.attempts[0].log)
        );

        // Relative HOME -> HOME="$TEST_TMPDIR"
        let mut sp2 = setup(
            "home_rel",
            "#!/bin/sh\n[ \"$HOME\" = \"$TEST_TMPDIR\" ] || exit 1\n",
        );
        sp2.env.insert("HOME".to_string(), "rel/home".to_string());
        let r2 = run_test(&sp2).unwrap();
        assert_eq!(
            r2.status,
            TestStatus::Passed,
            "{}",
            String::from_utf8_lossy(&r2.attempts[0].log)
        );
    }

    #[test]
    fn synthesize_xml_encodes_duration_attributes_and_cdata_cleanly() {
        let xml = synthesize_xml("//pkg:t'\"&\t", 2, false, 1500, "out]]>mid\x01end\n");
        assert!(xml.contains("name=\"t&apos;&quot;&amp;&#x9;\""), "{xml}");
        assert!(xml.contains("duration=\"1.5\" time=\"1.5\""), "{xml}");
        assert!(
            xml.contains("<![CDATA[out]]>]]<![CDATA[>mid\u{FFFD}end]]>"),
            "{xml}"
        );
        assert!(!xml.contains("]]&gt;"), "{xml}");
        let parsed = crate::test_status::parse_test_xml(&xml).unwrap().unwrap();
        assert_eq!(parsed.child[0].child[0].run_duration_millis, Some(1500));
    }

    #[cfg(unix)]
    #[test]
    fn run_test_propagates_test_runner_fail_fast() {
        let mut sp = setup(
            "fail_fast_env",
            "#!/bin/sh\n[ \"$TESTBRIDGE_TEST_RUNNER_FAIL_FAST\" = \"1\" ] || exit 1\n",
        );
        sp.test_runner_fail_fast = true;
        let r = run_test(&sp).unwrap();
        assert_eq!(
            r.status,
            TestStatus::Passed,
            "{}",
            String::from_utf8_lossy(&r.attempts[0].log)
        );
    }

    #[cfg(unix)]
    #[test]
    fn flaky_retry_isolates_failed_attempt_extras_from_passing_attempt() {
        let mut sp = setup(
            "flaky_extras_local",
            concat!(
                "#!/bin/sh\n",
                "set -eu\n",
                "marker=\"$TEST_SRCDIR/../../flaky_extras_once\"\n",
                "if [ ! -e \"$marker\" ]; then\n",
                "  touch \"$marker\"\n",
                "  printf 'warn1\\n' > \"$TEST_WARNINGS_OUTPUT_FILE\"\n",
                "  printf 'unused1\\n' > \"$TEST_UNUSED_RUNFILES_LOG_FILE\"\n",
                "  printf 'infra1\\n' > \"$TEST_INFRASTRUCTURE_FAILURE_FILE\"\n",
                "  printf 'split1\\n' > \"$TEST_LOGSPLITTER_OUTPUT_FILE\"\n",
                "  printf 'err1\\n' > \"$(dirname \"$XML_OUTPUT_FILE\")/test.err\"\n",
                "  printf 'only1' > \"$TEST_UNDECLARED_OUTPUTS_DIR/fail_only.txt\"\n",
                "  printf 'ann1' > \"$TEST_UNDECLARED_OUTPUTS_ANNOTATIONS_DIR/a.part\"\n",
                "  exit 1\n",
                "fi\n",
                "exit 0\n",
            ),
        );
        sp.flaky_attempts = 2;
        let _ = std::fs::remove_file(sp.exec_root.join("flaky_extras_once"));
        let r = run_test(&sp).unwrap();
        assert_eq!(r.status, TestStatus::Flaky);
        assert_eq!(r.attempts.len(), 2);

        let att = sp.test_log_dir.join("test_attempts");
        assert!(att.join("attempt_1.log").exists());
        assert!(att.join("attempt_1.xml").exists());
        assert!(att.join("attempt_1.warnings").exists());
        assert!(att.join("attempt_1.unused_runfiles_log").exists());
        assert!(att.join("attempt_1.infrastructure_failure").exists());
        assert!(att.join("attempt_1.raw_splitlogs/test.splitlogs").exists());
        assert!(att.join("attempt_1.err").exists());
        assert!(att.join("attempt_1.outputs/fail_only.txt").exists());
        assert!(att.join("attempt_1.outputs_manifest/MANIFEST").exists());
        assert!(att.join("attempt_1.outputs_manifest/ANNOTATIONS").exists());

        // Passing attempt 2 produced none of the optional extras; base dir must have zero leftovers.
        let base = &sp.test_log_dir;
        assert!(base.join("test.log").exists());
        assert!(base.join("test.xml").exists());
        assert!(!base.join("test.warnings").exists());
        assert!(!base.join("test.unused_runfiles_log").exists());
        assert!(!base.join("test.infrastructure_failure").exists());
        assert!(!base.join("test.raw_splitlogs/test.splitlogs").exists());
        assert!(!base.join("test.err").exists());
        assert!(!base.join("test.outputs/fail_only.txt").exists());
        assert!(!base.join("test.outputs_manifest/MANIFEST").exists());
        assert!(!base.join("test.outputs_manifest/ANNOTATIONS").exists());
    }
}
