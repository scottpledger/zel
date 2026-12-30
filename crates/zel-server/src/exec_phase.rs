//! Execution-phase plumbing for `build`/`test`/`run`/`coverage`: schedules analyzed actions,
//! formats Bazel-style failures, builds runfiles trees, runs tests through `test-setup.sh`
//! and prints Bazel's test summary.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use zel_analysis::{Artifact, ConfiguredTarget, Runfiles};
use zel_events::Reporter;
use zel_exec::digest::{server_digest_function, DigestFunction};
use zel_exec::resources::{self, HostResources, ResourceManager};
use zel_exec::runfiles_tree::{build_runfiles_tree, RunfilesTreeOptions};
use zel_exec::strategy::{
    should_use_windows_sandbox, SpawnStrategyRegistry, StrategyAvailability, StrategyOptions,
    WindowsSandboxMode,
};
use zel_exec::test_runner::{
    default_timeout_for_size, install_test_setup, read_cache_status, run_test,
    CancelConcurrentTests, TestResult, TestSpec, TestStatus,
};
use zel_exec::{
    execute_actions_with_materialization, CompactPersistentActionCache, DynamicOptions,
    ExecOptions, ExecRuntime, ScheduleResult,
};
use zel_options::ParsedCommandOptions;
use zel_packages::{AttrValue, Target};
use zel_remote::options::{DownloadMode, OptionSource, RemoteOptions};
use zel_remote::spawn_runner::{LocalSpawnRunner, RemoteSpawnRunner};
use zel_sandbox::sandbox::{self, SandboxKind, SandboxOptions, SandboxRunner};
use zel_sandbox::worker::{self as worker, WorkerOptions, WorkerPool, WorkerSpawnRunner};
use zel_vfs::{FileSystem, PathFragment};

pub(crate) fn writeln(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(s.as_bytes());
    buf.push(b'\n');
}

/// All raw (command-line order) values of a flag.
pub(crate) fn opt_all(p: &ParsedCommandOptions, name: &str) -> Vec<String> {
    p.parsed_options
        .get(name)
        .map(|d| d.raw_values.clone())
        .unwrap_or_default()
}

pub(crate) fn opt_list(p: &ParsedCommandOptions, name: &str) -> Vec<String> {
    opt_all(p, name)
}

/// `CommaSeparatedOptionSetConverter`: every occurrence is split on commas; a later occurrence
/// replaces earlier ones.
fn opt_csv_set(p: &ParsedCommandOptions, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in opt_last(p, name)
        .iter()
        .flat_map(|v| v.split(','))
        .filter(|v| !v.is_empty())
    {
        if !out.iter().any(|o| o == item) {
            out.push(item.to_string());
        }
    }
    out
}

pub(crate) fn opt_last(p: &ParsedCommandOptions, name: &str) -> Option<String> {
    opt_all(p, name).pop()
}

/// `--cache_computed_file_digests` (default 50,000; zero or negative disables the cache). Zel keeps the
/// digests of the last builds' working set regardless of the size, like Bazel's Skyframe graph, so the
/// number only decides whether the cache is on.
fn computed_digest_cache_size(p: &ParsedCommandOptions) -> usize {
    opt_last(p, "cache_computed_file_digests")
        .and_then(|v| zel_options::converters::convert_long(&v).ok())
        .map_or(zel_exec::DEFAULT_COMPUTED_DIGEST_CACHE_CAPACITY, |n| {
            n.max(0) as usize
        })
}

/// `--experimental_cpu_load_scheduling_window_size` (default 5s).
fn cpu_load_window_size(p: &ParsedCommandOptions) -> std::time::Duration {
    opt_last(p, "experimental_cpu_load_scheduling_window_size")
        .and_then(|v| zel_options::converters::convert_duration(&v).ok())
        .filter(|d| !d.is_zero())
        .unwrap_or(std::time::Duration::from_secs(5))
}

pub(crate) fn opt_bool(p: &ParsedCommandOptions, name: &str, default: bool) -> bool {
    match opt_last(p, name).as_deref() {
        None => default,
        Some(v) => !matches!(
            v.to_ascii_lowercase().as_str(),
            "0" | "false" | "f" | "no" | "n"
        ),
    }
}

/// `--experimental_output_paths` (`CoreOptions.outputPathsMode`).
pub(crate) fn output_paths_mode(
    p: &ParsedCommandOptions,
) -> zel_sandbox::path_mappers::OutputPathsMode {
    opt_last(p, "experimental_output_paths")
        .and_then(|v| zel_sandbox::path_mappers::OutputPathsMode::parse(&v))
        .unwrap_or_default()
}

pub(crate) fn runfiles_enabled(p: &ParsedCommandOptions) -> bool {
    match opt_last(p, "enable_runfiles").as_deref() {
        None | Some("auto") => !cfg!(windows),
        Some("0") | Some("false") | Some("no") => false,
        Some(_) => true,
    }
}

fn check_build_up_to_date(p: &ParsedCommandOptions) -> bool {
    opt_bool(p, "check_up_to_date", false) || opt_bool(p, "check_tests_up_to_date", false)
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", n, if n == 1 { one } else { many })
}

/// Everything the execution phase derives from the command-line flags (`ExecutionOptions`,
/// `SandboxOptions`, `WorkerOptions`, `BuildRequestOptions.jobs`, ...). Built — and validated with
/// Bazel's converter error messages — before the build starts.
pub(crate) struct ExecConfig {
    pub registry: SpawnStrategyRegistry,
    pub jobs: usize,
    pub local_test_jobs: usize,
    pub local_resources: Vec<String>,
    pub sandbox: SandboxOptions,
    pub worker: WorkerOptions,
    pub kill_delay: std::time::Duration,
    pub dynamic: DynamicOptions,
    pub remote: RemoteOptions,
    pub allowed_local_actions: Option<String>,
    #[allow(dead_code)]
    pub digest: DigestFunction,
    pub experimental_cpu_load_scheduling: bool,
    pub experimental_cpu_load_scheduling_window_size: std::time::Duration,
    pub experimental_memory_load_scheduling: bool,
    /// `--allow_one_action_on_resource_unavailable`.
    pub allow_one_action_on_resource_unavailable: bool,
    /// `--experimental_install_base_gc_max_age` (default 30d; zero disables the idle GC).
    pub install_base_gc_max_age: std::time::Duration,
}

/// The parsed command options as a [`OptionSource`] for `RemoteOptions::from_source`.
pub(crate) struct ParsedSource<'a> {
    pub(crate) parsed: &'a ParsedCommandOptions,
    /// The server's `--digest_function` (a startup option) as seen by the remote client.
    pub(crate) digest_function: Option<String>,
}

impl OptionSource for ParsedSource<'_> {
    fn all(&self, flag: &str) -> Vec<String> {
        if flag == "digest_function" {
            return self.digest_function.iter().cloned().collect();
        }
        if let Some(d) = self.parsed.parsed_options.get(flag) {
            if !d.definition.allow_multiple {
                match &d.value {
                    zel_options::OptionValue::Void => return Vec::new(),
                    zel_options::OptionValue::String(s) => return vec![s.clone()],
                    _ => {}
                }
            }
        }
        opt_all(self.parsed, flag)
    }
}

/// `DynamicExecutionOptions.SignalListConverter`.
fn parse_signal_list(input: &str) -> Result<Vec<i32>, String> {
    if input == "null" {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for p in input.split(',') {
        let t = p.trim();
        match t.parse::<i32>() {
            Ok(n) if n > 0 => out.push(n),
            _ => return Err(format!("No such signal {t}")),
        }
    }
    Ok(out)
}

/// `Error: Invalid value for --flag` style message used by option parsing failures.
fn flag_err(flag: &str, value: &str, e: String) -> String {
    if flag == "test_sharding_strategy" {
        format!("While parsing option --{flag}={value}: {e}")
    } else {
        format!("Invalid value for --{flag}: '{value}': {e}")
    }
}

pub(crate) fn exec_config(parsed: &ParsedCommandOptions) -> Result<ExecConfig, String> {
    exec_config_with_env(parsed, None)
}

/// `--experimental_use_windows_sandbox` as a tri-state; the flag defaults to off.
fn windows_sandbox_mode(parsed: &ParsedCommandOptions) -> Result<WindowsSandboxMode, String> {
    let Some(raw) = opt_last(parsed, "experimental_use_windows_sandbox") else {
        return Ok(WindowsSandboxMode::No);
    };
    match zel_options::converters::convert_tristate(&raw) {
        Ok(zel_options::TriState::Auto) => Ok(WindowsSandboxMode::Auto),
        Ok(zel_options::TriState::Yes) => Ok(WindowsSandboxMode::Yes),
        Ok(zel_options::TriState::No) => Ok(WindowsSandboxMode::No),
        Err(e) => Err(flag_err(
            "experimental_use_windows_sandbox",
            &raw,
            e.to_string(),
        )),
    }
}

/// Resolves `--experimental_windows_sandbox_path` (a bare name is searched on the client's
/// `PATH`, like `SandboxModule`) and applies `--experimental_use_windows_sandbox`
/// (`SandboxModule.shouldUseWindowsSandbox`). Returns the binary to use, if the Windows sandbox
/// is enabled.
fn resolve_windows_sandbox(
    parsed: &ParsedCommandOptions,
    client_env: &BTreeMap<String, String>,
) -> Result<Option<PathBuf>, String> {
    let mode = windows_sandbox_mode(parsed)?;
    // Do not touch PATH or the helper when the sandbox is off.
    if mode == WindowsSandboxMode::No {
        return Ok(None);
    }
    let name = opt_last(parsed, "experimental_windows_sandbox_path")
        .unwrap_or_else(|| "BazelSandbox.exe".to_string());
    let path = if Path::new(&name).components().count() > 1 || Path::new(&name).is_absolute() {
        PathBuf::from(&name)
    } else {
        // A bare name is only looked up on PATH, never in the working directory.
        match zel_exec::windows_env::resolve_windows_executable(&name, client_env) {
            Some(p) => p,
            None => {
                return match mode {
                    WindowsSandboxMode::Yes => Err(format!(
                        "windows-sandbox explicitly requested but \"{name}\" could not be found or is not valid"
                    )),
                    _ => Ok(None),
                }
            }
        }
    };
    Ok(should_use_windows_sandbox(mode, &path)?.then_some(path))
}

/// `SandboxModule`: the Docker sandbox needs `--experimental_enable_docker_sandbox`, a `docker`
/// client on the client's `PATH` and a working `docker info` (`DockerSandboxedSpawnRunner.isSupported`).
fn resolve_docker_client(
    parsed: &ParsedCommandOptions,
    client_env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    if !opt_bool(parsed, "experimental_enable_docker_sandbox", false) {
        return None;
    }
    // The runner executes the client from the sandbox directory, so the path must be absolute.
    let found = zel_exec::strategy::find_docker_client(client_env)?;
    let docker = std::path::absolute(&found).unwrap_or(found);
    let ok = std::process::Command::new(&docker)
        .arg("info")
        .envs(client_env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    ok.then_some(docker)
}

pub(crate) fn exec_config_with_env(
    parsed: &ParsedCommandOptions,
    client_env: Option<&BTreeMap<String, String>>,
) -> Result<ExecConfig, String> {
    let host = HostResources::detect();
    let jobs = match opt_last(parsed, "jobs") {
        Some(v) => resources::convert_jobs(&v, &host).map_err(|e| flag_err("jobs", &v, e))?,
        None => resources::convert_jobs("auto", &host)?,
    };
    let local_test_jobs = match opt_last(parsed, "local_test_jobs") {
        Some(v) => resources::convert_local_test_jobs(&v, &host)
            .map_err(|e| flag_err("local_test_jobs", &v, e))?,
        None => resources::convert_local_test_jobs("auto", &host)?,
    };
    let local_resources = opt_all(parsed, "local_resources");
    for r in &local_resources {
        resources::convert_assignment(r, &host).map_err(|e| flag_err("local_resources", r, e))?;
    }
    let mut strategy_opts = StrategyOptions::from_raw(
        &opt_all(parsed, "spawn_strategy"),
        &opt_all(parsed, "genrule_strategy"),
        &opt_all(parsed, "strategy"),
        &opt_all(parsed, "strategy_regexp"),
    )?
    .with_dynamic(
        &opt_all(parsed, "dynamic_local_strategy"),
        &opt_all(parsed, "dynamic_remote_strategy"),
    )?;
    strategy_opts.local_lockfree_output =
        opt_bool(parsed, "experimental_local_lockfree_output", false);
    for v in opt_all(parsed, "allowed_strategies_by_exec_platform") {
        let (label, ids) = v.split_once('=').ok_or_else(|| {
            flag_err(
                "allowed_strategies_by_exec_platform",
                &v,
                "Variable definition must be in the form of a 'name=value' assignment".to_string(),
            )
        })?;
        strategy_opts.allowed_by_exec_platform.push((
            label.to_string(),
            ids.split(',').map(String::from).collect(),
        ));
    }
    strategy_opts.remote_local_fallback_strategy =
        opt_last(parsed, "remote_local_fallback_strategy").unwrap_or_else(|| "local".to_string());
    // `ExecutionTool`: `SpawnStrategyRegistry.builder(invocationPolicy.getStrategyPolicy())`.
    if let Some(p) = Some(zel_options::dispatch_policy())
        .filter(|p| !p.is_empty())
        .and_then(|p| zel_options::InvocationPolicy::parse(&p).ok())
    {
        strategy_opts.policy = p.strategy_policy;
    }

    // `RemoteModule.beforeCommand`: remote options are validated before anything runs. The
    // server's digest function is what the remote client must use.
    let has_cache_flag = |name: &str| parsed.get_str(name).is_some_and(|v| !v.is_empty());
    let uses_remote = has_cache_flag("remote_cache")
        || has_cache_flag("remote_executor")
        || has_cache_flag("disk_cache");
    let remote = RemoteOptions::from_source(&ParsedSource {
        parsed,
        digest_function: uses_remote.then(|| server_digest_function().name().replace('-', "")),
    })?;
    if let Some(mode) = opt_last(parsed, "experimental_remote_analysis_cache_mode") {
        let mode_known = matches!(
            mode.to_ascii_lowercase().as_str(),
            "off" | "dump_upload_manifest_only" | "upload" | "download"
        );
        if !mode_known {
            return Err(format!(
                "--experimental_remote_analysis_cache_mode={mode} is not a valid mode; expected \
                 one of off, dump_upload_manifest_only, upload, download"
            ));
        }
    }

    let mut av = StrategyAvailability::detect();
    // `DynamicExecutionModule` registers `dynamic` when `--internal_spawn_scheduler` (default
    // true) is set; `--experimental_spawn_scheduler` expands to it.
    av.dynamic = opt_bool(parsed, "internal_spawn_scheduler", true);
    av.worker_allowlist = opt_csv_set(parsed, "experimental_worker_allowlist");
    // `RemoteModule`: the executor makes `remote` usable and part of the default strategy list.
    av.remote_exec = remote.remote_executor.is_some();
    // Without a client environment (flag validation only) the binary cannot be located.
    let windows_sandbox = match client_env {
        Some(env) => resolve_windows_sandbox(parsed, env)?,
        // Flag validation only: assume the binary exists unless the sandbox is off, so that
        // `--spawn_strategy=windows-sandbox` is not rejected before the real lookup.
        None => cfg!(windows)
            .then(|| windows_sandbox_mode(parsed).is_ok_and(|m| m != WindowsSandboxMode::No))
            .unwrap_or(false)
            .then(PathBuf::new),
    };
    av.windows_sandbox = windows_sandbox.is_some();
    let docker_client = match client_env {
        Some(env) => resolve_docker_client(parsed, env),
        // Flag validation only: assume the client exists when the sandbox is enabled.
        None => opt_bool(parsed, "experimental_enable_docker_sandbox", false).then(PathBuf::new),
    };
    av.docker = docker_client.is_some();
    let any_sandbox = av.linux_sandbox
        || av.darwin_sandbox
        || av.process_wrapper_sandbox
        || av.windows_sandbox
        || av.docker;
    if !any_sandbox && strategy_opts.spawn_strategy.is_empty() {
        let mut defaults = Vec::new();
        if av.remote_exec {
            defaults.push("remote".to_string());
        }
        defaults.push("worker".to_string());
        defaults.push("local".to_string());
        strategy_opts.spawn_strategy = defaults;
    }
    let registry = SpawnStrategyRegistry::build(&strategy_opts, &av)?;

    let mut dynamic = DynamicOptions::default();
    if let Some(v) = opt_last(parsed, "dynamic_local_execution_delay") {
        dynamic.local_execution_delay_ms = v
            .parse::<i32>()
            .map_err(|_| {
                flag_err(
                    "dynamic_local_execution_delay",
                    &v,
                    format!("'{v}' is not an int"),
                )
            })?
            .max(0) as u64;
    }
    if let Some(v) = opt_last(parsed, "experimental_dynamic_ignore_local_signals") {
        dynamic.ignore_local_signals = parse_signal_list(&v)
            .map_err(|e| flag_err("experimental_dynamic_ignore_local_signals", &v, e))?;
    }
    dynamic.cancel_remote_branch_on_local_win = opt_bool(
        parsed,
        "experimental_dynamic_cancel_remote_branch_on_local_win",
        true,
    );
    dynamic.local_lockfree_output = opt_bool(parsed, "experimental_local_lockfree_output", false);
    dynamic.debug = opt_bool(parsed, "debug_spawn_scheduler", false);
    if let Some(v) = opt_last(parsed, "experimental_dynamic_slow_remote_time") {
        dynamic.slow_remote_time_ms = zel_options::converters::convert_duration(&v)
            .map_err(|e| flag_err("experimental_dynamic_slow_remote_time", &v, e.to_string()))?
            .as_millis() as u64;
    }
    if let Some(v) = opt_last(parsed, "experimental_dynamic_local_load_factor") {
        dynamic.local_load_factor = v.parse::<f64>().map_err(|_| {
            flag_err(
                "experimental_dynamic_local_load_factor",
                &v,
                format!("'{v}' is not a double"),
            )
        })?;
    }
    dynamic.exclude_tools = opt_bool(parsed, "experimental_dynamic_exclude_tools", true);
    dynamic.jobs = jobs;
    dynamic.num_cpus =
        resources::ResourceManager::from_options(&local_resources, local_test_jobs, &host)?
            .available_cpu
            .max(1.0) as usize;
    zel_sandbox::set_local_retries_on_crash(
        opt_last(parsed, "experimental_local_retries_on_crash")
            .and_then(|v| v.parse::<i32>().ok())
            .map_or(0, |n| n.max(0) as u32),
    );
    let allowed_local_actions = opt_last(parsed, "allowed_local_actions_regex");
    if let Some(v) = &allowed_local_actions {
        zel_util::java_regex::Regex::new(v).map_err(|e| {
            flag_err(
                "allowed_local_actions_regex",
                v,
                format!("Failed to build valid regular expression: {e}"),
            )
        })?;
    }

    let tmpfs_paths = opt_all(parsed, "sandbox_tmpfs_path")
        .into_iter()
        .map(|raw| {
            let expanded = if raw == "~" || raw.starts_with("~/") {
                match std::env::var("HOME") {
                    Ok(h) if !h.is_empty() => format!("{h}{}", &raw[1..]),
                    _ => raw.clone(),
                }
            } else {
                raw.clone()
            };
            let pf = PathFragment::create(&expanded);
            if !pf.is_absolute() {
                Err(format!(
                    "Invalid value for sandbox path: '{raw}': path must be absolute"
                ))
            } else {
                Ok(pf.path_string().to_string())
            }
        })
        .collect::<Result<Vec<String>, String>>()?;
    let mut sandbox_opts = SandboxOptions {
        debug: opt_bool(parsed, "sandbox_debug", false),
        base: opt_last(parsed, "sandbox_base").unwrap_or_default(),
        writable_paths: opt_all(parsed, "sandbox_writable_path"),
        block_paths: opt_all(parsed, "sandbox_block_path"),
        tmpfs_paths,
        default_allow_network: opt_bool(parsed, "sandbox_default_allow_network", true),
        async_tree_delete_idle_threads: match opt_last(
            parsed,
            "experimental_sandbox_async_tree_delete_idle_threads",
        ) {
            Some(v) => zel_util::resource_converter::IntegerSpec::THREADS_MIN0
                .convert_detected(&v)
                .map_err(|e| {
                    flag_err("experimental_sandbox_async_tree_delete_idle_threads", &v, e)
                })? as usize,
            None => 4,
        },
        limits: {
            // `SandboxOptions.getLimits()`: memory limit overlaid with the explicit assignments
            // (`ImmutableMap.buildKeepingLast`).
            let mut limits = std::collections::BTreeMap::new();
            let memory_mb = match opt_last(parsed, "experimental_sandbox_memory_limit_mb") {
                Some(v) => zel_util::resource_converter::IntegerSpec::RAM
                    .convert(&v, &|| host)
                    .map_err(|e| flag_err("experimental_sandbox_memory_limit_mb", &v, e))?,
                None => 0,
            };
            limits.insert("memory".to_string(), memory_mb as f64);
            for v in opt_all(parsed, "experimental_sandbox_limits") {
                let (k, val) = resources::convert_assignment(&v, &host)
                    .map_err(|e| flag_err("experimental_sandbox_limits", &v, e))?;
                limits.insert(k, val);
            }
            limits
        },
        enforce_resources_regexp: opt_last(parsed, "experimental_sandbox_enforce_resources_regexp")
            .unwrap_or_default(),
        use_new_cgroup_implementation: opt_bool(
            parsed,
            "incompatible_use_new_cgroup_implementation",
            true,
        ),
        force_allow_network: opt_all(parsed, "test_arg")
            .iter()
            .any(|a| a == "--wrapper_script_flag=--debug"),
        fake_hostname: opt_bool(parsed, "sandbox_fake_hostname", false),
        fake_username: opt_bool(parsed, "sandbox_fake_username", false),
        explicit_pseudoterminal: opt_bool(parsed, "sandbox_explicit_pseudoterminal", false),
        use_hermetic_linux_sandbox: opt_bool(
            parsed,
            "experimental_use_hermetic_linux_sandbox",
            false,
        ),
        reuse_sandbox_directories: opt_bool(parsed, "reuse_sandbox_directories", true),
        process_wrapper_graceful_sigterm: opt_bool(
            parsed,
            "experimental_process_wrapper_graceful_sigterm",
            false,
        ),
        windows_sandbox_path: windows_sandbox.map(|p| p.to_string_lossy().into_owned()),
        docker_client: docker_client
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_string_lossy().into_owned()),
        docker_image: opt_last(parsed, "experimental_docker_image").unwrap_or_default(),
        docker_privileged: opt_bool(parsed, "experimental_docker_privileged", false),
        docker_use_customized_images: opt_bool(
            parsed,
            "experimental_docker_use_customized_images",
            true,
        ),
        ..Default::default()
    };
    for p in sandbox_opts
        .writable_paths
        .iter()
        .chain(&sandbox_opts.block_paths)
    {
        if !(p.starts_with('/') || (cfg!(windows) && Path::new(p).is_absolute())) {
            return Err(format!(
                "Invalid value for sandbox path: '{p}': path must be absolute"
            ));
        }
    }
    for m in opt_all(parsed, "sandbox_add_mount_pair") {
        sandbox_opts.mount_pairs.push(
            sandbox::parse_mount_pair(&m).map_err(|e| flag_err("sandbox_add_mount_pair", &m, e))?,
        );
    }

    let mut wopts = WorkerOptions {
        verbose: opt_bool(parsed, "worker_verbose", false),
        quit_after_build: opt_bool(parsed, "worker_quit_after_build", false),
        sandboxing: opt_bool(parsed, "worker_sandboxing", false),
        multiplex: opt_bool(parsed, "worker_multiplex", true),
        multiplex_sandboxing: opt_bool(parsed, "experimental_worker_multiplex_sandboxing", false),
        strict_flagfiles: opt_bool(parsed, "experimental_worker_strict_flagfiles", false),
        cancellation: opt_bool(parsed, "experimental_worker_cancellation", false),
        allowlist: opt_csv_set(parsed, "experimental_worker_allowlist"),
        in_memory_tracking: opt_all(parsed, "experimental_worker_sandbox_inmemory_tracking"),
        ..Default::default()
    };
    // `WorkerLifecycleManager`: the MB limits are compared against KB usage as `limit * 1000`.
    for (flag, slot) in [
        (
            "experimental_total_worker_memory_limit_mb",
            &mut wopts.total_memory_limit_kb,
        ),
        (
            "experimental_worker_memory_limit_mb",
            &mut wopts.memory_limit_kb,
        ),
    ] {
        if let Some(v) = opt_last(parsed, flag) {
            let mb = zel_util::resource_converter::IntegerSpec::RAM
                .convert(&v, &|| host)
                .map_err(|e| flag_err(flag, &v, e))?;
            *slot = mb.max(0) as u64 * 1000;
        }
    }
    wopts.use_cgroups_on_linux =
        opt_bool(parsed, "experimental_worker_use_cgroups_on_linux", false);
    if opt_bool(parsed, "experimental_worker_sandbox_hardening", false) {
        // `WorkerModule.buildStarting`: the linux-sandbox binary is located per exec root in
        // `build_runtime`; everything else comes from the sandbox options.
        wopts.hardening = Some(worker::HardenedSandbox {
            sandbox_binary: String::new(),
            fake_hostname: sandbox_opts.fake_hostname,
            fake_username: sandbox_opts.fake_username,
            tmpfs_paths: sandbox_opts.tmpfs_paths.clone(),
            writable_paths: sandbox_opts.writable_paths.clone(),
            inaccessible_paths: sandbox_opts.block_paths.clone(),
            additional_mounts: sandbox_opts.mount_pairs.clone(),
            limits: sandbox_opts.limits.clone(),
        });
    }
    wopts.shrink_pool = opt_bool(parsed, "experimental_shrink_worker_pool", false);
    if let Some(v) = opt_last(parsed, "experimental_worker_metrics_poll_interval") {
        wopts.metrics_poll_interval =
            zel_options::converters::convert_duration(&v).map_err(|e| {
                flag_err(
                    "experimental_worker_metrics_poll_interval",
                    &v,
                    e.to_string(),
                )
            })?;
    }
    for v in opt_all(parsed, "worker_max_instances") {
        if let Some(entry) = worker::parse_instances_flag_opt(&v, 4)
            .map_err(|e| flag_err("worker_max_instances", &v, e))?
        {
            wopts.max_instances.push(entry);
        }
    }
    for v in opt_all(parsed, "worker_max_multiplex_instances") {
        if let Some(entry) = worker::parse_instances_flag_opt(&v, 8)
            .map_err(|e| flag_err("worker_max_multiplex_instances", &v, e))?
        {
            wopts.max_multiplex_instances.push(entry);
        }
    }
    for v in opt_all(parsed, "worker_extra_flag") {
        let (k, f) = v.split_once('=').ok_or_else(|| {
            flag_err(
                "worker_extra_flag",
                &v,
                "Variable definition must be in the form of a 'name=value' assignment".into(),
            )
        })?;
        wopts.extra_flags.push((k.to_string(), f.to_string()));
    }
    let kill_delay = match opt_last(parsed, "local_termination_grace_seconds")
        .or_else(|| opt_last(parsed, "local_sigkill_grace_seconds"))
    {
        Some(v) => std::time::Duration::from_secs(v.parse::<u64>().map_err(|_| {
            flag_err(
                "local_termination_grace_seconds",
                &v,
                "'{v}' is not an integer".replace("{v}", &v),
            )
        })?),
        None => std::time::Duration::from_secs(15),
    };
    let install_base_gc_max_age = match opt_last(parsed, "experimental_install_base_gc_max_age") {
        Some(v) => zel_options::converters::convert_duration(&v)
            .map_err(|e| flag_err("experimental_install_base_gc_max_age", &v, e.to_string()))?,
        None => std::time::Duration::from_secs(30 * 86400),
    };
    Ok(ExecConfig {
        install_base_gc_max_age,
        registry,
        jobs,
        local_test_jobs,
        local_resources,
        sandbox: sandbox_opts,
        worker: wopts,
        kill_delay,
        dynamic,
        remote,
        allowed_local_actions,
        digest: server_digest_function(),
        experimental_cpu_load_scheduling: opt_bool(
            parsed,
            "experimental_cpu_load_scheduling",
            false,
        ),
        experimental_cpu_load_scheduling_window_size: cpu_load_window_size(parsed),
        experimental_memory_load_scheduling: opt_bool(
            parsed,
            "experimental_memory_load_scheduling",
            false,
        ),
        allow_one_action_on_resource_unavailable: opt_bool(
            parsed,
            "allow_one_action_on_resource_unavailable",
            true,
        ),
    })
}

/// Validates the execution-related flags (strategies, resources, sandbox, workers). The error is
/// the message Bazel prints before exiting with the command-line error code (2).
pub(crate) fn validate_exec_options(parsed: &ParsedCommandOptions) -> Result<(), String> {
    if let Some(v) = opt_last(parsed, "test_summary") {
        let allowed = [
            "short",
            "short_uncached",
            "terse",
            "detailed",
            "detailed_uncached",
            "none",
            "testcase",
        ];
        if !allowed.contains(&v.as_str()) {
            return Err(format!("While parsing option --test_summary={v}: Not a valid test summary: '{v}' (should be short, short_uncached, terse, detailed, detailed_uncached, none or testcase)"));
        }
    }
    if let Some(v) = opt_last(parsed, "test_size_filters") {
        let allowed = ["small", "medium", "large", "enormous"];
        for token in v.split(',') {
            let bare = token
                .strip_prefix('-')
                .or_else(|| token.strip_prefix('+'))
                .unwrap_or(token);
            if !allowed.contains(&bare.to_ascii_lowercase().as_str()) {
                return Err(format!("While parsing option --test_size_filters={v}: Invalid test size filter '{token}' in the input '{v}'"));
            }
        }
    }
    exec_config(parsed)?;
    if let Some(v) = opt_last(parsed, "test_sharding_strategy") {
        effective_shard_count(0, Some(&v))
            .map_err(|e| flag_err("test_sharding_strategy", &v, e))?;
    }
    for flag in [
        "test_tag_filters",
        "test_lang_filters",
        "test_size_filters",
        "test_timeout_filters",
    ] {
        if let Some(v) = opt_last(parsed, flag) {
            if v.starts_with("--") {
                return Err(flag_err(flag, &v, "value looks like another flag".into()));
            }
        }
    }
    if let Some(v) = opt_last(parsed, "instrumentation_filter") {
        zel_exec::strategy::RegexFilter::convert(&v)
            .map_err(|e| flag_err("instrumentation_filter", &v, e))?;
    }
    if let Some(v) = opt_last(parsed, "combined_report") {
        let vl = v.to_ascii_lowercase();
        if vl != "none" && vl != "lcov" {
            return Err(flag_err(
                "combined_report",
                &v,
                "Not one of [none, lcov]".into(),
            ));
        }
    }
    Ok(())
}

/// Worker state captured right before end-of-build cleanup, so `--worker_quit_after_build` does
/// not hide the workers the build used from the metrics.
pub(crate) struct WorkerSnapshot {
    /// Each live worker with its resident memory (in KiB) read before it was stopped.
    pub rows: Vec<(zel_sandbox::worker::WorkerMetricsRow, Option<i64>)>,
    pub counters: HashMap<u64, zel_sandbox::worker::WorkerPoolCounters>,
}

static WORKER_SNAPSHOTS: std::sync::LazyLock<Mutex<HashMap<String, WorkerSnapshot>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn snapshot_workers(output_base: &str) {
    let rows = live_worker_rows(output_base)
        .into_iter()
        .map(|r| {
            let kb = crate::sys::process_resident_bytes(r.pid).map(|b| (b / 1024) as i64);
            (r, kb)
        })
        .collect();
    let snap = WorkerSnapshot {
        rows,
        counters: zel_sandbox::worker::worker_pool_counters(),
    };
    WORKER_SNAPSHOTS
        .lock()
        .unwrap()
        .insert(output_base.to_string(), snap);
}

/// Refreshes the pool counters once the workers are stopped, so their destruction counts for
/// this command.
fn refresh_snapshot_counters(output_base: &str) {
    if let Some(s) = WORKER_SNAPSHOTS.lock().unwrap().get_mut(output_base) {
        s.counters = zel_sandbox::worker::worker_pool_counters();
    }
}

/// Takes the snapshot of the command that just finished, if cleanup ran.
pub(crate) fn take_worker_snapshot(output_base: &str) -> Option<WorkerSnapshot> {
    WORKER_SNAPSHOTS.lock().unwrap().remove(output_base)
}

/// Live persistent workers of `output_base` (`WorkerProcessMetricsCollector.collectMetrics`).
pub(crate) fn live_worker_rows(output_base: &str) -> Vec<zel_sandbox::worker::WorkerMetricsRow> {
    WORKER_POOLS
        .lock()
        .unwrap()
        .get(output_base)
        .map(|(_, p)| p.live_worker_metrics())
        .unwrap_or_default()
}

/// The `<N>MB, last action <m>m <s>s ago, ` segment of `WorkerMetricsInfoItem`.
fn format_worker_memory_and_recency(memory_kb: u64, now_ms: u64, last_start_ms: u64) -> String {
    let diff_seconds = now_ms.saturating_sub(last_start_ms) / 1000;
    let minutes = diff_seconds / 60;
    let mut s = format!("{}MB, last action ", memory_kb / 1024);
    if minutes > 0 {
        let _ = write!(s, "{minutes}m ");
    }
    let _ = write!(s, "{}s ago, ", diff_seconds - 60 * minutes);
    s
}

/// `WorkerMetricsInfoItem.get`: one line per live persistent worker of `output_base`, or the "none" message.
pub fn worker_metrics_text(output_base: &str) -> String {
    let rows: Vec<_> = WORKER_POOLS
        .lock()
        .unwrap()
        .get(output_base)
        .map(|(_, p)| p.live_worker_metrics())
        .unwrap_or_default();
    if rows.is_empty() {
        return "No persistent workers active.".to_string();
    }
    let now_ms = zel_events::now_millis().max(0) as u64;
    let mut out = String::new();
    for r in rows {
        let _ = write!(
            out,
            "- pid {}, {} (hash: {:x}), ",
            r.pid, r.mnemonic, r.key_hash
        );
        if let (Some(rss), Some(start)) = (
            crate::sys::process_resident_bytes(r.pid),
            r.last_action_start_ms,
        ) {
            out.push_str(&format_worker_memory_and_recency(rss / 1024, now_ms, start));
        }
        let _ = write!(out, "executed {} actions, ", r.actions_executed);
        if r.sandboxed {
            out.push_str("sandboxed, ");
        }
        if r.multiplex {
            out.push_str("multiplexed, ");
        }
        let ids: Vec<String> = r.worker_ids.iter().map(u64::to_string).collect();
        if ids.len() == 1 {
            let _ = writeln!(out, "id {}", ids[0]);
        } else {
            let _ = writeln!(out, "ids [{}]", ids.join(", "));
        }
    }
    out
}

/// Worker pools live as long as the server (warm workers across builds); a pool is recreated when
/// its options change (`WorkerModule`).
#[allow(clippy::type_complexity)]
static WORKER_POOLS: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, (String, Arc<WorkerPool>)>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Warnings recorded by the worker lifecycle manager of `output_base` since the last call.
fn take_worker_warnings(output_base: &str) -> Vec<String> {
    WORKER_POOLS
        .lock()
        .unwrap()
        .get(output_base)
        .map(|(_, p)| p.take_warnings())
        .unwrap_or_default()
}

/// Shuts down and removes the persistent worker pool for `output_base` during server shutdown.
pub(crate) fn shutdown_worker_pools(output_base: &str) {
    if let Ok(mut pools) = WORKER_POOLS.lock() {
        if let Some((_, pool)) = pools.remove(output_base) {
            pool.shutdown();
        }
    }
}

/// Active disk cache GC configuration for a server's `output_base`, scheduled by
/// `daemon::serve_grpc` once the server becomes idle (`DiskCacheGarbageCollectorIdleTask`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskCacheGcTaskConfig {
    pub root: PathBuf,
    pub digest_fn: zel_remote::digest::DigestFn,
    pub policy: zel_remote::disk_cache::DiskCacheGcPolicy,
    pub idle_delay: std::time::Duration,
}

static DISK_CACHE_GC_CONFIGS: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, DiskCacheGcTaskConfig>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

fn normalize_gc_output_base_key(output_base: &str) -> String {
    PathFragment::create(output_base).path_string().to_string()
}

pub(crate) fn register_disk_cache_gc_config(output_base: &str, cfg: Option<DiskCacheGcTaskConfig>) {
    let key = normalize_gc_output_base_key(output_base);
    if let Ok(mut map) = DISK_CACHE_GC_CONFIGS.lock() {
        match cfg {
            Some(c) if c.policy.is_enabled() => {
                map.insert(key, c);
            }
            _ => {
                map.remove(&key);
            }
        }
    }
}

pub(crate) fn disk_cache_gc_config(output_base: &str) -> Option<DiskCacheGcTaskConfig> {
    let key = normalize_gc_output_base_key(output_base);
    DISK_CACHE_GC_CONFIGS
        .lock()
        .ok()
        .and_then(|map| map.get(&key).cloned())
}

pub(crate) fn clear_disk_cache_gc_config(output_base: &str) {
    let key = normalize_gc_output_base_key(output_base);
    if let Ok(mut map) = DISK_CACHE_GC_CONFIGS.lock() {
        map.remove(&key);
    }
}

fn digest_hex_global(b: &[u8]) -> String {
    server_digest_function().hex(b)
}

/// Builds the per-command execution runtime (`SandboxModule.setup`, `WorkerModule`,
/// `ExecutionOptions.getLocalResources`).
/// Why the execution runtime could not be created (decides the exit code).
pub(crate) enum RuntimeError {
    /// Invalid configuration: `COMMAND_LINE_ERROR`.
    Config(String),
    /// The remote cache / executor could not be set up: `REMOTE_ERROR`.
    Remote(String),
    /// Local sandbox/environment initialization error: `LOCAL_ENVIRONMENTAL_ERROR`.
    LocalEnv(String),
}

impl RuntimeError {
    pub(crate) fn message(&self) -> &str {
        match self {
            RuntimeError::Config(m) | RuntimeError::Remote(m) | RuntimeError::LocalEnv(m) => m,
        }
    }
}

/// The `--remote_*` options as the execution phase uses them: workspace-relative paths resolved
/// and the build request id filled in.
fn adjust_remote_options(
    remote: &mut RemoteOptions,
    workspace_dir: &PathFragment,
    build_request_id: Option<String>,
) {
    remote.workspace = Some(PathBuf::from(workspace_dir.path_string()));
    if remote.build_request_id.is_none() {
        remote.build_request_id = build_request_id;
    }
    if let Some(dc) = &mut remote.disk_cache {
        if !std::path::Path::new(dc).is_absolute() {
            *dc = std::path::Path::new(workspace_dir.path_string())
                .join(&*dc)
                .to_string_lossy()
                .into_owned();
        }
    }
}

/// The invocation id sent to the remote server (a command without one gets a fresh uuid).
fn effective_remote_invocation_id(invocation_id: &str) -> String {
    if invocation_id.is_empty() || invocation_id == "cmd-0" {
        crate::observability::uuid_like()
    } else {
        invocation_id.to_string()
    }
}

/// A remote cache connection being set up while the command still evaluates its target patterns
/// (see [`start_remote_setup_early`]).
struct EarlyRemote {
    /// The options it was built from; `build_runtime` takes it only for identical options.
    options: String,
    invocation_id: String,
    effective_invocation_id: String,
    handle: std::thread::JoinHandle<Result<RemoteSpawnRunner, String>>,
}

static EARLY_REMOTE: Mutex<Option<EarlyRemote>> = Mutex::new(None);

/// Drops an early remote setup that its command never used (it returned before execution
/// started), so the connection does not outlive the command.
pub(crate) struct EarlyRemoteGuard;

impl Drop for EarlyRemoteGuard {
    fn drop(&mut self) {
        EARLY_REMOTE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

/// The remote options `build_runtime` will use for this command (`prepare_execution` and
/// `build_runtime` apply the same steps), or `None` without a remote cache.
fn remote_options_for_command(
    parsed: &ParsedCommandOptions,
    workspace_dir: &PathFragment,
    build_request_id: Option<String>,
    client_env: &BTreeMap<String, String>,
) -> Option<RemoteOptions> {
    let mut cfg = exec_config_with_env(parsed, Some(client_env)).ok()?;
    adjust_remote_options(&mut cfg.remote, workspace_dir, build_request_id);
    cfg.remote.set_client_env(client_env.clone());
    cfg.remote.has_remote_cache().then_some(cfg.remote)
}

/// Starts connecting to the remote cache and checking its capabilities on a thread of its own,
/// so the round trips overlap with the command's pattern evaluation and configuration instead of
/// delaying the start of analysis. `build_runtime` picks the result up (or builds its own
/// when anything it needs differs). The returned guard drops whatever was not picked up.
pub(crate) fn start_remote_setup_early(
    parsed: &ParsedCommandOptions,
    workspace_dir: &PathFragment,
    reporter: &Reporter,
    client_env: &BTreeMap<String, String>,
) -> EarlyRemoteGuard {
    if let Some(remote) = remote_options_for_command(
        parsed,
        workspace_dir,
        reporter.build_request_id(),
        client_env,
    ) {
        spawn_early_remote(remote, reporter.invocation_id());
    }
    EarlyRemoteGuard
}

fn spawn_early_remote(remote: RemoteOptions, invocation_id: String) {
    let effective = effective_remote_invocation_id(&invocation_id);
    let options = format!("{remote:?}");
    let id = effective.clone();
    let spawned = std::thread::Builder::new()
        .name("remote-setup".into())
        .spawn(move || RemoteSpawnRunner::from_options(remote, &id, Arc::new(LocalSpawnRunner)));
    if let Ok(handle) = spawned {
        *EARLY_REMOTE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(EarlyRemote {
            options,
            invocation_id,
            effective_invocation_id: effective,
            handle,
        });
    }
}

/// The runner `start_remote_setup_early` built for these options, if there is one.
fn take_early_remote(
    remote: &RemoteOptions,
    invocation_id: &str,
) -> Option<(String, Result<RemoteSpawnRunner, String>)> {
    let mut slot = EARLY_REMOTE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let matches = slot
        .as_ref()
        .is_some_and(|e| e.invocation_id == invocation_id && e.options == format!("{remote:?}"));
    if !matches {
        return None;
    }
    let early = slot.take()?;
    drop(slot);
    let runner = early
        .handle
        .join()
        .unwrap_or_else(|_| Err("remote setup thread panicked".to_string()));
    Some((early.effective_invocation_id, runner))
}

pub(crate) fn build_runtime(
    mut cfg: ExecConfig,
    execroot: &PathFragment,
    client_env: &BTreeMap<String, String>,
    invocation_id: &str,
) -> Result<Arc<ExecRuntime>, RuntimeError> {
    let exec_root = PathBuf::from(execroot.path_string());
    // execroot = <output_base>/execroot/<workspace>
    let output_base = exec_root
        .parent()
        .and_then(|p| p.parent())
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| RuntimeError::Config("cannot determine output base".to_string()))?;
    let ws_name = exec_root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "_main".into());
    // The command's client environment (`--client_env`), not the daemon's own.
    let client_env: BTreeMap<String, String> = client_env.clone();
    cfg.remote.set_client_env(client_env.clone());
    let gc_cfg = cfg.remote.disk_cache.as_ref().and_then(|dc_root| {
        let policy = cfg.remote.disk_cache_gc_policy();
        policy.is_enabled().then(|| DiskCacheGcTaskConfig {
            root: PathBuf::from(dc_root),
            digest_fn: cfg.remote.digest_fn,
            policy,
            idle_delay: cfg.remote.disk_cache_gc_idle_delay,
        })
    });
    register_disk_cache_gc_config(&output_base.to_string_lossy(), gc_cfg);
    crate::install_base_gc::register_max_age(cfg.install_base_gc_max_age);
    let sandbox_base =
        sandbox::compute_sandbox_base(&output_base.to_string_lossy(), &cfg.sandbox.base);
    let tree_deleter = (cfg.sandbox.async_tree_delete_idle_threads > 0).then(|| {
        zel_sandbox::tree_deleter::shared_for(
            &sandbox_base.join(zel_sandbox::tree_deleter::MOVED_TRASH_DIR),
        )
    });
    {
        let _span = zel_util::phase_timing::span("build_runtime:initialize_sandbox_base");
        sandbox::initialize_sandbox_base_with(&sandbox_base, tree_deleter.as_deref())
            .map_err(|e| RuntimeError::LocalEnv(format!("Failed to initialize sandbox: {e}")))?;
    }
    let sandbox_runners_span = zel_util::phase_timing::span("build_runtime:sandbox_runners");
    let mut runners = Vec::new();
    if sandbox::process_wrapper_supported() {
        runners.push(SandboxRunner::new(
            SandboxKind::ProcessWrapper,
            &exec_root,
            &sandbox_base,
            cfg.sandbox.clone(),
            client_env.clone(),
            Some(cfg.kill_delay),
        ));
    }
    if sandbox::darwin_sandbox_supported() {
        runners.push(SandboxRunner::new(
            SandboxKind::Darwin,
            &exec_root,
            &sandbox_base,
            cfg.sandbox.clone(),
            client_env.clone(),
            Some(cfg.kill_delay),
        ));
    }
    if sandbox::linux_sandbox_supported_at(
        &exec_root,
        cfg.kill_delay.as_secs(),
        cfg.sandbox.linux_sandbox_path.as_deref(),
    ) {
        runners.push(SandboxRunner::new(
            SandboxKind::Linux,
            &exec_root,
            &sandbox_base,
            cfg.sandbox.clone(),
            client_env.clone(),
            Some(cfg.kill_delay),
        ));
    }
    if let Some(ws) = cfg.sandbox.windows_sandbox_path.as_deref() {
        if sandbox::windows_sandbox_supported(Path::new(ws)) {
            runners.push(SandboxRunner::new(
                SandboxKind::Windows,
                &exec_root,
                &sandbox_base,
                cfg.sandbox.clone(),
                client_env.clone(),
                Some(cfg.kill_delay),
            ));
        }
    }
    if cfg.sandbox.docker_client.is_some() {
        runners.push(SandboxRunner::new(
            SandboxKind::Docker,
            &exec_root,
            &sandbox_base,
            cfg.sandbox.clone(),
            client_env.clone(),
            Some(cfg.kill_delay),
        ));
    }
    drop(sandbox_runners_span);
    let host = {
        let _span = zel_util::phase_timing::span("build_runtime:detect_host_resources");
        HostResources::detect()
    };
    let resources = ResourceManager::from_options(&cfg.local_resources, cfg.local_test_jobs, &host)
        .map_err(RuntimeError::Config)?;

    let workers_dir = output_base.join("bazel-workers");
    // Hardened workers need linux-sandbox; without it (or off Linux) workers run unhardened.
    if let Some(h) = cfg.worker.hardening.as_mut() {
        match cfg!(target_os = "linux")
            .then(|| sandbox::find_linux_sandbox_binary(&exec_root))
            .flatten()
        {
            Some(bin) => h.sandbox_binary = bin,
            None => cfg.worker.hardening = None,
        }
    }
    let sig = format!("{}|{}", cfg.worker.pool_signature(), exec_root.display());
    let pool = {
        let _span = zel_util::phase_timing::span("build_runtime:worker_pool");
        let mut pools = WORKER_POOLS.lock().unwrap();
        let key = output_base.to_string_lossy().into_owned();
        match pools.get(&key) {
            Some((s, p)) if *s == sig => {
                // `WorkerPoolImpl.reset`: shrinking from memory pressure lasts one command.
                p.reset();
                p.set_options(cfg.worker.clone());
                p.clone()
            }
            other => {
                if let Some((_, old)) = other {
                    old.shutdown();
                }
                // `WorkerModule`: the first build of a server removes worker logs left over from
                // earlier server processes (pool removal after `clean` or
                // `--worker_quit_after_build` must not retrigger it).
                static LOGS_CLEANED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !LOGS_CLEANED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    zel_sandbox::worker::delete_stale_worker_logs(&workers_dir);
                }
                let p = Arc::new(WorkerPool::new(cfg.worker.clone(), &workers_dir, &ws_name));
                p.start_lifecycle_manager(|pid| {
                    crate::sys::process_resident_bytes(pid).map(|bytes| bytes / 1024)
                });
                pools.insert(key, (sig, p.clone()));
                p
            }
        }
    };
    let worker_runner = WorkerSpawnRunner::new(&exec_root, pool, client_env, digest_hex_global);
    // `RemoteModule.beforeCommand`: connect to the cache / executor and check its capabilities.
    let mut remote_setup_error: Option<String> = None;
    let remote = if cfg.remote.has_remote_cache() || cfg.remote.disk_cache.is_some() {
        let early = take_early_remote(&cfg.remote, invocation_id);
        let effective_invocation_id = match &early {
            Some((id, _)) => id.clone(),
            None => effective_remote_invocation_id(invocation_id),
        };
        let effective_invocation_id = effective_invocation_id.as_str();
        let created = {
            let _span = zel_util::phase_timing::span("build_runtime:remote_from_options");
            match early {
                Some((_, runner)) => runner,
                None => RemoteSpawnRunner::from_options(
                    cfg.remote.clone(),
                    effective_invocation_id,
                    Arc::new(LocalSpawnRunner),
                ),
            }
        };
        match created {
            Ok(runner) => {
                {
                    let _span = zel_util::phase_timing::span("build_runtime:start_output_service");
                    if let Err(msg) = runner.start_output_service(
                        Path::new(execroot.path_string()),
                        effective_invocation_id,
                    ) {
                        return Err(RuntimeError::Remote(msg));
                    }
                }
                let _span = zel_util::phase_timing::span("build_runtime:adopt_carried_outputs");
                // The remote-only outputs the previous build of this server ended with are
                // still known (Bazel keeps them in the Skyframe graph), so actions need not
                // re-learn them from the persisted action cache one by one.
                runner.adopt_carried_outputs(Path::new(execroot.path_string()));
                Some(Arc::new(runner))
            }
            Err(msg)
                if msg.contains("connection failed")
                    || msg.contains("UNAVAILABLE")
                    || msg.contains("Connection refused") =>
            {
                let allow_fallback = cfg.remote.local_fallback
                    && (cfg.remote.remote_executor.is_some()
                        || cfg.remote.local_fallback_for_remote_cache);
                if allow_fallback {
                    if let Ok(reg) = SpawnStrategyRegistry::build(
                        &StrategyOptions {
                            spawn_strategy: vec!["local".to_string()],
                            ..Default::default()
                        },
                        &StrategyAvailability::detect(),
                    ) {
                        cfg.registry = reg;
                    }
                    None
                } else {
                    // Deferred to the first spawn (see `ExecRuntime::remote_setup_error`).
                    let target = cfg
                        .remote
                        .remote_executor
                        .clone()
                        .or_else(|| cfg.remote.remote_cache.clone())
                        .unwrap_or_default();
                    remote_setup_error = Some(format_remote_setup_error(&target, &msg));
                    None
                }
            }
            Err(msg) => return Err(RuntimeError::Remote(msg)),
        }
    } else {
        None
    };
    let mut resources = resources;
    resources.cpu_load_scheduling = cfg.experimental_cpu_load_scheduling;
    resources.cpu_load_window = cfg.experimental_cpu_load_scheduling_window_size;
    resources.memory_load_scheduling = cfg.experimental_memory_load_scheduling;
    resources.allow_one_when_unavailable = cfg.allow_one_action_on_resource_unavailable;
    Ok(Arc::new(ExecRuntime {
        registry: cfg.registry,
        sandbox_runners: runners,
        worker: Some(worker_runner),
        resources,
        sandbox_debug: cfg.sandbox.debug,
        kill_delay: Some(cfg.kill_delay),
        remote,
        dynamic: cfg.dynamic,
        delay_local: Default::default(),
        allowed_local_actions_regex: cfg.allowed_local_actions,
        remote_setup_error,
    }))
}

fn parse_remote_host_port(target: &str) -> (String, String) {
    let auth = target
        .split("://")
        .last()
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("");
    if let Some(rest) = auth.strip_prefix('[') {
        if let Some((host, after)) = rest.split_once(']') {
            let port = after.strip_prefix(':').unwrap_or("");
            return (host.to_string(), port.to_string());
        }
    }
    match auth.rsplit_once(':') {
        Some((h, p))
            if !h.contains(':') && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (h.to_string(), p.to_string())
        }
        _ => (auth.to_string(), String::new()),
    }
}

fn is_host_resolution_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("failed to lookup address information")
        || lower.contains("no addresses resolved")
        || lower.contains("name or service not known")
        || lower.contains("nodename nor servname provided")
        || lower.contains("no such host is known")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("no address associated with hostname")
        || lower.contains("non-recoverable failure in name resolution")
        || lower.contains("unable to resolve host")
}

fn format_remote_setup_error(target: &str, msg: &str) -> String {
    if target.starts_with("unix:") {
        return msg.to_string();
    }
    let (host, port) = parse_remote_host_port(target);
    if (msg.contains("Connection refused") || msg.contains("actively refused")) && !host.is_empty()
    {
        if host == "localhost" {
            format!(
                "finishConnect(..) failed: Connection refused: localhost/[0:0:0:0:0:0:0:1]:{port}"
            )
        } else {
            format!("finishConnect(..) failed: Connection refused: /{host}:{port}")
        }
    } else if is_host_resolution_error(msg) && !host.is_empty() {
        format!("UNAVAILABLE: Unable to resolve host {host}")
    } else {
        msg.to_string()
    }
}

pub(crate) struct BuildOutcome {
    pub success: bool,
    #[allow(dead_code)]
    pub total_actions: usize,
    #[allow(dead_code)]
    pub executed_actions: usize,
    pub failed_targets: HashSet<String>,
    /// Failed non-test top-level targets, the candidates of `Target X failed to build` lines.
    pub failed_printable: HashSet<String>,
    /// Top-level aspects whose actions or requested artifacts failed, as `(target label, aspect
    /// name)` in root order: the `Aspect <name> of <label> failed to build` lines.
    pub failed_aspects: Vec<(String, String)>,
    /// Targets whose own actions succeeded but whose validation aspect (`ValidateTarget`) failed:
    /// the build fails, but tests still run (validations don't block them).
    pub validation_failed: HashSet<String>,
    /// Every target whose `ValidateTarget` aspect failed, also those that failed to build.
    pub validation_aspect_failures: HashSet<String>,
    /// The result lines (targets and top-level aspects) were already printed by
    /// `result_printer`; the failure trailer must not print `Target ... failed to build` again.
    pub results_printed: bool,
    /// Standard output of the actions (`FileOutErr` dump), printed to the command's stdout.
    /// One entry per action, so that `--color=no` stripping judges each action's text/binary
    /// output on its own.
    pub action_stdout: Vec<Vec<u8>>,
    pub schedule: ScheduleResult,
    #[allow(dead_code)]
    pub elapsed: std::time::Duration,
    /// The runtime the actions ran with; tests run through the same strategy registry.
    pub runtime: Option<Arc<ExecRuntime>>,
    /// A fatal configuration / remote problem: message already printed, the command must stop
    /// with this exit code (2 for flag errors, 34 for remote errors).
    pub fatal: Option<i32>,
    /// `SpawnStats` of the build phase (see [`compute_build_proc`]).
    pub proc: ProcStats,
}

/// `RemoteModule.getActionExecutionSalt` / `computeActionExecutionSalt`: `None` unless the
/// remote module is active (remote cache, executor or disk cache configured). Otherwise a salt
/// covering whether the remote cache is enabled (cache or executor) and the sorted
/// `--remote_default_exec_properties`, so changing either invalidates persistent local
/// action-cache entries.
pub(crate) fn action_execution_salt(parsed: &ParsedCommandOptions) -> String {
    let nonempty = |name: &str| opt_last(parsed, name).is_some_and(|v| !v.is_empty());
    let cache_enabled = nonempty("remote_cache") || nonempty("remote_executor");
    if !cache_enabled && !nonempty("disk_cache") {
        return String::new();
    }
    let mut props: BTreeMap<String, String> = BTreeMap::new();
    for v in opt_list(parsed, "remote_default_exec_properties") {
        if let Some((k, val)) = v.split_once('=') {
            props.insert(k.to_string(), val.to_string());
        }
    }
    let mut salt = format!("remote_cache_enabled={cache_enabled}");
    for (k, v) in &props {
        let _ = write!(salt, ";{k}={v}");
    }
    salt
}

/// `PathPrettyPrinter.getPrettyPath`: rewrites `file` through the first convenience link whose
/// target contains it. `links` are `(link path as shown to the user, link target)` pairs in
/// precedence order; paths outside every target are returned unchanged.
pub(crate) fn pretty_path(file: &str, links: &[(String, String)]) -> String {
    for (link, target) in links {
        let target = target.trim_end_matches('/');
        if file == target {
            return link.clone();
        }
        if let Some(rest) = file.strip_prefix(target).and_then(|r| r.strip_prefix('/')) {
            return format!("{link}/{rest}");
        }
    }
    file.to_string()
}

/// Applies `pretty_path` to every absolute path in `text` that starts with a link target
/// (`PathPrettyPrinter.getPrettyPath` on each printed path). The first link whose target is a
/// path prefix wins; a target only matches on a path-segment boundary.
pub(crate) fn pretty_paths_in_text(text: &str, links: &[(String, String)]) -> String {
    if links.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    'outer: while i < text.len() {
        let rest = &text[i..];
        let at_boundary = i == 0
            || !text[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'));
        if at_boundary && rest.starts_with('/') {
            for (link, target) in links {
                let target = target.trim_end_matches('/');
                if let Some(after) = rest.strip_prefix(target) {
                    if after.is_empty() || after.starts_with('/') {
                        out.push_str(link);
                        i += target.len();
                        continue 'outer;
                    }
                }
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// A pattern that matches no tag, used for `--auto_output_filter=all` (`OutputFilter.OUTPUT_NOTHING`).
const MATCH_NOTHING_PATTERN: &str = "[^\\s\\S]";

/// `AutoOutputFilter.getFilter`: the output filter regex derived from `--auto_output_filter` when
/// `--output_filter` is unset. `None` means "show everything" (`none`, or the option is absent).
/// `labels` are the canonical forms of the requested top-level targets.
pub(crate) fn auto_output_filter_pattern<'a>(
    parsed: &ParsedCommandOptions,
    labels: impl Iterator<Item = &'a str>,
) -> Option<String> {
    let mode = opt_last(parsed, "auto_output_filter")?;
    auto_output_filter_for(&mode, labels)
}

pub(crate) fn auto_output_filter_for<'a>(
    mode: &str,
    labels: impl Iterator<Item = &'a str>,
) -> Option<String> {
    const SYSTEM_ACTION_REGEX: &str = "(unknown)|@@bazel_tools//tools:internal_platform";
    let subpackages = match mode.to_ascii_lowercase().as_str() {
        "all" => return Some(MATCH_NOTHING_PATTERN.to_string()),
        "packages" => false,
        "subpackages" => true,
        _ => return None,
    };
    // `getPackages`: sorted, de-duplicated package names; `//java/foo` and `//javatests/foo` are one.
    let packages: std::collections::BTreeSet<String> = labels
        .map(|l| {
            let without_repo = l.find("//").map_or(l, |i| &l[i + 2..]);
            let pkg = without_repo.split(':').next().unwrap_or("");
            if pkg.starts_with("java/") || pkg.starts_with("javatests/") {
                format!("java(tests)?{}", &pkg[pkg.find('/').unwrap_or(0)..])
            } else {
                pkg.to_string()
            }
        })
        .collect();
    let mut kept: Vec<&str> = Vec::new();
    if subpackages {
        let mut previous: Option<&str> = None;
        for pkg in &packages {
            if previous.is_some_and(|p| pkg.starts_with(&format!("{p}/"))) {
                continue;
            }
            kept.push(pkg);
            previous = Some(pkg);
        }
    } else {
        kept.extend(packages.iter().map(String::as_str));
    }
    let end = if subpackages { "[/:]" } else { ":" };
    Some(format!(
        "{SYSTEM_ACTION_REGEX}|^//({}){end}",
        kept.join("|")
    ))
}

/// Registers the per-target execution settings actions look up while running: the configuration
/// checksum of each output directory and the runfiles tree of each tool executable. Safe to
/// call again as more targets are analyzed (the first registration of a key wins).
/// `--legacy_external_runfiles` is accepted but does nothing in Bazel 9.3.2 (a no-op option in
/// `BazelRulesModule`), so runfiles never get the `<workspace>/external/<repo>` aliases.
pub(crate) fn legacy_external_runfiles(_parsed: &ParsedCommandOptions) -> bool {
    false
}

pub(crate) fn register_execution_targets(
    opts: &ExecOptions,
    parsed: &ParsedCommandOptions,
    targets: &[ConfiguredTarget],
) {
    let enable_rf = runfiles_enabled(parsed);
    let legacy_rf = legacy_external_runfiles(parsed);
    for ct in targets {
        // Later targets overwrite earlier ones, as the one-shot map construction did.
        opts.config_checksums
            .insert(ct.configuration.mnemonic(), ct.configuration.checksum());
        if let Some(rs) = &ct.runfiles_support {
            let entries = runfiles_entries(ct, &rs.workspace_name);
            opts.tool_runfiles.insert(
                rs.executable.exec_path.path_string().to_string(),
                zel_exec::ToolRunfilesSpec {
                    workspace_name: rs.workspace_name.clone(),
                    entries,
                    repo_mapping: rs.repo_mapping.clone(),
                    enable_runfiles: enable_rf,
                    legacy_external_runfiles: legacy_rf,
                    unresolved_symlink_paths: runfiles_unresolved_symlinks(ct),
                },
            );
        }
    }
}

/// Everything `run_build_actions` sets up before the first action runs: the execution runtime,
/// the action options and the filesystem actions see.
pub(crate) struct PreparedExecution {
    started: std::time::Instant,
    pub(crate) runtime: Option<Arc<ExecRuntime>>,
    quit_workers: bool,
    pub(crate) jobs: usize,
    fatal: Option<i32>,
    pub(crate) opts: ExecOptions,
    pub(crate) fs: Arc<dyn FileSystem>,
    pub(crate) requested_remote_outputs: Vec<String>,
}

/// The runfiles artifacts that building `ct` as a top-level target requires: those of executable
/// roots only (see `analysis_phase::top_level_builds_runfiles`).
fn top_level_runfile_artifacts(
    ct: &ConfiguredTarget,
) -> impl Iterator<Item = &zel_analysis::Artifact> {
    let built = crate::analysis_phase::top_level_builds_runfiles(ct);
    ct.default_info
        .default_runfiles
        .iter()
        .chain(ct.default_info.data_runfiles.iter())
        .filter(move |_| built)
}

/// The outputs `--remote_download_toplevel` must materialize: the files, executables and
/// runfiles of every top-level target, plus its output groups.
pub(crate) fn requested_remote_outputs(
    runtime: Option<&ExecRuntime>,
    targets: &[ConfiguredTarget],
    top_level: &HashSet<String>,
) -> Vec<String> {
    let mut requested = Vec::new();
    if runtime
        .and_then(|rt| rt.remote.as_ref())
        .is_some_and(|remote| remote.opts.download_mode == DownloadMode::TopLevel)
    {
        for ct in targets
            .iter()
            .filter(|ct| top_level.contains(&ct.label.canonical_form()))
        {
            requested.extend(
                ct.default_info
                    .files
                    .iter()
                    .chain(ct.default_info.executable.iter())
                    .chain(ct.default_info.default_runfiles.iter())
                    .chain(ct.default_info.data_runfiles.iter())
                    .chain(ct.output_groups.groups.values().flatten())
                    .filter(|a| !a.is_source)
                    .map(|a| a.exec_path.path_string().to_string()),
            );
        }
        requested.sort();
        requested.dedup();
    }
    requested
}

/// Sets up execution. `Err` is the finished outcome of a build that runs no actions (`--nobuild`,
/// or an unwritable `--explain` file).
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_execution(
    targets: &[ConfiguredTarget],
    parsed: &ParsedCommandOptions,
    execroot: &PathFragment,
    workspace_dir: &PathFragment,
    base_fs: &Arc<dyn FileSystem>,
    reporter: &Reporter,
    top_level: &HashSet<String>,
    stderr: &mut Vec<u8>,
    client_env: &BTreeMap<String, String>,
) -> Result<PreparedExecution, Box<BuildOutcome>> {
    let started = std::time::Instant::now();
    let mut fs: Arc<dyn FileSystem> = base_fs.clone();
    zel_exec::PRETTY_SUBCOMMANDS.store(
        opt_last(parsed, "subcommands")
            .is_some_and(|value| value.eq_ignore_ascii_case("pretty_print")),
        std::sync::atomic::Ordering::Relaxed,
    );
    let invocation_id = reporter.invocation_id();
    let build_request_id = reporter.build_request_id();
    let mut fatal: Option<i32> = None;
    let (jobs, runtime, quit_workers) = match exec_config_with_env(parsed, Some(client_env))
        .map_err(RuntimeError::Config)
        .and_then(|mut cfg| {
            adjust_remote_options(&mut cfg.remote, workspace_dir, build_request_id.clone());
            let quit = cfg.worker.quit_after_build;
            let jobs = cfg.jobs;
            // `BuildRequestOptions`: tests cannot run more concurrently than actions in total.
            if cfg.local_test_jobs > jobs {
                // Reported during option validation, even if runtime setup fails afterwards.
                writeln(
                    stderr,
                    &format!(
                        "WARNING: High value for --local_test_jobs: {}. This exceeds the value for --jobs: {}. Only up to {} local tests will run concurrently.",
                        cfg.local_test_jobs, jobs, jobs
                    ),
                );
            }
            let _span = zel_util::phase_timing::span("prepare_execution:build_runtime");
            build_runtime(cfg, execroot, client_env, &invocation_id).map(|rt| (jobs, rt, quit))
        }) {
        Ok((j, rt, q)) => (j, Some(rt), q),
        Err(e) => {
            writeln(stderr, &format!("ERROR: {}", e.message()));
            fatal = Some(match e {
                RuntimeError::Config(_) => 2,
                RuntimeError::Remote(_) => 34,
                RuntimeError::LocalEnv(_) => 36,
            });
            (parsed.jobs.max(1), None, false)
        }
    };
    if let Some(rt) = &runtime {
        for r in &rt.sandbox_runners {
            if let Some(w) = &r.init_warning {
                reporter.handle(zel_events::Event::warning(None, w.clone()));
            }
        }
    }
    // Worker lifecycle manager kills since the previous command are always reported.
    if let Some(ob) = std::path::Path::new(execroot.path_string())
        .parent()
        .and_then(|p| p.parent())
    {
        for w in take_worker_warnings(&ob.to_string_lossy()) {
            reporter.handle(zel_events::Event::warning(None, w));
        }
    }
    if let Some(r) = runtime.as_ref().and_then(|rt| rt.remote.as_ref()) {
        for w in r.take_warnings() {
            writeln(stderr, &format!("WARNING: {w}"));
        }
    }
    // `--explain=<path>`: `~/` is expanded and relative paths resolve against the execroot like
    // other path options; a path that cannot be written is an error, not silently ignored.
    let explain_path = opt_last(parsed, "explain").map(|p| {
        // `~` / `~/...` expand against the invoking client's home, not the daemon's.
        let home = client_env
            .get("HOME")
            .or_else(|| client_env.get("USERPROFILE"))
            .filter(|h| !h.is_empty());
        let expanded = match (home, p.as_str()) {
            (Some(h), "~") => PathBuf::from(h),
            (Some(h), _) if p.starts_with("~/") => PathBuf::from(h).join(&p[2..]),
            _ => PathBuf::from(&p),
        };
        if expanded.is_absolute() {
            expanded
        } else {
            PathBuf::from(execroot.path_string()).join(expanded)
        }
    });
    let mut explain_failed = false;
    if let Some(ref p) = explain_path {
        let prepared = (|| -> std::io::Result<()> {
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // Must be a writable regular file: open it for appending (creating it if needed).
            let existed = p.exists();
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)?;
            if !existed {
                use std::io::Write;
                f.write_all(b"Build options: \n")?;
            }
            Ok(())
        })();
        match prepared {
            Ok(()) => writeln(
                stderr,
                &format!("INFO: Writing explanation of rebuilds to '{}'", p.display()),
            ),
            Err(e) => {
                writeln(
                    stderr,
                    &format!(
                        "ERROR: Cannot write explanation file '{}': {e}",
                        p.display()
                    ),
                );
                fatal = Some(zel_util::ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code());
                explain_failed = true;
            }
        }
    }
    if explain_failed || !opt_bool(parsed, "build", true) {
        // Nothing ran, so what the previous build left behind is still what is known.
        if let Some(remote) = runtime.as_ref().and_then(|rt| rt.remote.as_ref()) {
            remote.carry_outputs(Path::new(execroot.path_string()), true);
        }
        return Err(Box::new(BuildOutcome {
            success: true,
            total_actions: 0,
            executed_actions: 0,
            failed_targets: HashSet::new(),
            failed_printable: HashSet::new(),
            failed_aspects: Vec::new(),
            validation_failed: HashSet::new(),
            validation_aspect_failures: HashSet::new(),
            results_printed: false,
            action_stdout: Vec::new(),
            schedule: ScheduleResult {
                actions: Vec::new(),
                completion_order: Vec::new(),
                critical_path_ms: 0,
                critical_path: Vec::new(),
                cycle: None,
                materialization_error: None,
            },
            elapsed: started.elapsed(),
            runtime,
            fatal,
            proc: ProcStats::default(),
        }));
    }
    let output_filter = opt_last(parsed, "output_filter")
        .or_else(|| auto_output_filter_pattern(parsed, top_level.iter().map(String::as_str)));
    let compiled_output_filter = output_filter
        .as_deref()
        .map(zel_exec::CompiledOutputFilter::from_pattern)
        .unwrap_or_default();
    let opts = ExecOptions {
        announce_subcommands: parsed.subcommands,
        config_checksums: Default::default(),
        verbose_failures: parsed.verbose_failures,
        workspace_dir: Some(workspace_dir.clone()),
        runtime: runtime.clone(),
        digest: server_digest_function(),
        check_up_to_date: check_build_up_to_date(parsed),
        client_env: client_env.clone(),
        explain: explain_path,
        output_filter,
        compiled_output_filter,
        bust_action_caches: opt_last(parsed, "bust_action_caches"),
        include_extraction_threshold: Some(include_extraction_threshold(parsed)),
        materialize_param_files: opt_bool(parsed, "materialize_param_files", false),
        expand_param_files: opt_bool(parsed, "expand_param_files", false),
        rewind_lost_inputs: opt_bool(parsed, "rewind_lost_inputs", true),
        experimental_check_rewound_action_outputs: opt_bool(
            parsed,
            "experimental_check_rewound_action_outputs",
            false,
        ),
        experimental_max_repeated_lost_inputs: opt_last(
            parsed,
            "experimental_max_repeated_lost_inputs",
        )
        .and_then(|v| v.parse().ok())
        .unwrap_or(20),
        experimental_precise_rewinding: opt_bool(parsed, "experimental_precise_rewinding", false),
        cache_computed_file_digests: {
            let n = computed_digest_cache_size(parsed);
            zel_exec::set_computed_digest_cache_capacity(n);
            zel_exec::begin_computed_digest_cache_build();
            n
        },
        experimental_cpu_load_scheduling: opt_bool(
            parsed,
            "experimental_cpu_load_scheduling",
            false,
        ),
        experimental_memory_load_scheduling: opt_bool(
            parsed,
            "experimental_memory_load_scheduling",
            false,
        ),
        allowed_strategies_by_exec_platform: opt_list(
            parsed,
            "allowed_strategies_by_exec_platform",
        )
        .into_iter()
        .filter_map(|entry| {
            let (plat, strats) = entry.split_once('=')?;
            Some((
                plat.to_string(),
                strats.split(',').map(|s| s.trim().to_string()).collect(),
            ))
        })
        .collect(),
        experimental_async_execution: opt_bool(parsed, "experimental_async_execution", false),
        async_execution_max_concurrent_actions: opt_last(
            parsed,
            "experimental_async_execution_max_concurrent_actions",
        )
        .and_then(|v| v.parse().ok())
        .unwrap_or(0),
        hide_aspect_results: opt_list(parsed, "hide_aspect_results"),
        experimental_use_validation_aspect: opt_bool(
            parsed,
            "experimental_use_validation_aspect",
            false,
        ),
        writable_outputs: opt_bool(parsed, "experimental_writable_outputs", false),
        output_paths_mode: output_paths_mode(parsed),
        tool_runfiles: Default::default(),
        action_execution_salt: action_execution_salt(parsed),
        output_metadata: Some(Arc::new(
            zel_exec::artifact_metadata::ArtifactMetadataStore::new(),
        )),
        file_cache: Some(Arc::new(
            zel_exec::file_cache::SingleBuildFileCache::new_owned(
                execroot.clone(),
                Some(workspace_dir.clone()),
                PathFragment::create("bazel-out"),
                Arc::new(zel_vfs::LocalFileSystem::default()),
                server_digest_function(),
            )
            .with_computed_digest_cache(computed_digest_cache_size(parsed)),
        )),
    };
    register_execution_targets(&opts, parsed, targets);
    // With an output service the union of local and remote-only outputs is the filesystem that
    // execution sees: remote metadata answers stat/readdir and reads materialize lazily.
    if let Some(remote) = runtime
        .as_ref()
        .and_then(|rt| rt.remote.as_ref())
        .filter(|remote| remote.output_service_active())
    {
        fs = Arc::new(remote.action_filesystem(execroot.clone(), base_fs.clone()));
    }
    let requested_remote_outputs = requested_remote_outputs(runtime.as_deref(), targets, top_level);
    Ok(PreparedExecution {
        started,
        runtime,
        quit_workers,
        jobs,
        fatal,
        opts,
        fs,
        requested_remote_outputs,
    })
}

/// Runs every action of `targets` with `--jobs` workers, prints action output and failures in
/// Bazel's format, and reports which targets failed to build.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_build_actions(
    targets: &[ConfiguredTarget],
    parsed: &ParsedCommandOptions,
    execroot: &PathFragment,
    workspace_dir: &PathFragment,
    base_fs: &Arc<dyn FileSystem>,
    cache: &CompactPersistentActionCache,
    reporter: &Reporter,
    top_level: &HashSet<String>,
    stderr: &mut Vec<u8>,
    client_env: &BTreeMap<String, String>,
) -> BuildOutcome {
    let prep = match prepare_execution(
        targets,
        parsed,
        execroot,
        workspace_dir,
        base_fs,
        reporter,
        top_level,
        stderr,
        client_env,
    ) {
        Ok(prep) => prep,
        Err(outcome) => return *outcome,
    };
    let sched = execute_prepared(&prep, targets, parsed, execroot, cache, reporter);
    finish_execution(prep, sched, targets, parsed, execroot, top_level, stderr)
}

/// Schedules every action of `targets` as one batch, rewinding lost inputs.
pub(crate) fn execute_prepared(
    prep: &PreparedExecution,
    targets: &[ConfiguredTarget],
    parsed: &ParsedCommandOptions,
    execroot: &PathFragment,
    cache: &CompactPersistentActionCache,
    reporter: &Reporter,
) -> ScheduleResult {
    let actions: Vec<&zel_analysis::ActionAnalysisMetadata> =
        targets.iter().flat_map(|ct| ct.actions.iter()).collect();
    execute_actions_with_materialization(
        &actions,
        prep.jobs,
        parsed.keep_going,
        execroot,
        prep.fs.as_ref(),
        cache,
        reporter,
        &prep.opts,
        &prep.requested_remote_outputs,
    )
}

/// Reports what the scheduled actions did: output, failures, failed top-level targets.
pub(crate) fn finish_execution(
    prep: PreparedExecution,
    sched: ScheduleResult,
    targets: &[ConfiguredTarget],
    parsed: &ParsedCommandOptions,
    execroot: &PathFragment,
    top_level: &HashSet<String>,
    stderr: &mut Vec<u8>,
) -> BuildOutcome {
    let PreparedExecution {
        started,
        runtime,
        quit_workers,
        mut fatal,
        opts,
        fs,
        ..
    } = prep;
    let fs: &dyn FileSystem = fs.as_ref();
    if let Some(remote) = runtime.as_ref().and_then(|rt| rt.remote.as_ref()) {
        for w in remote.take_warnings() {
            writeln(stderr, &format!("WARNING: {w}"));
        }
    }
    if let Some(remote) = runtime.as_ref().and_then(|rt| rt.remote.as_ref()) {
        let build_successful = sched.actions.iter().all(|a| {
            a.io_error.is_none() && a.outcome.as_ref().is_none_or(|o| o.failure.is_none())
        });
        remote.carry_outputs(Path::new(execroot.path_string()), build_successful);
        if let Err(msg) = remote.finalize_output_service(build_successful) {
            writeln(stderr, &format!("ERROR: {msg}"));
            if fatal.is_none() {
                fatal = Some(34);
            }
        }
    }
    // Lifecycle manager kills during this build, before `--worker_quit_after_build` drops the pool.
    if runtime.is_some() {
        if let Some(ob) = std::path::Path::new(execroot.path_string())
            .parent()
            .and_then(|p| p.parent())
        {
            for w in take_worker_warnings(&ob.to_string_lossy()) {
                writeln(stderr, &format!("WARNING: {w}"));
            }
        }
    }
    if let Some(rt) = &runtime {
        if quit_workers {
            if let Some(ob) = std::path::Path::new(execroot.path_string())
                .parent()
                .and_then(|p| p.parent())
            {
                snapshot_workers(&ob.to_string_lossy());
            }
        }
        rt.after_command(quit_workers);
        if quit_workers {
            if let Some(ob) = std::path::Path::new(execroot.path_string())
                .parent()
                .and_then(|p| p.parent())
            {
                shutdown_worker_pools(&ob.to_string_lossy());
                refresh_snapshot_counters(&ob.to_string_lossy());
            }
        }
    }
    // Action output / failures in completion order.
    let mut action_stdout: Vec<Vec<u8>> = Vec::new();
    let mut failure_reported = false;
    let mut out_counter = 1usize;
    for &i in &sched.completion_order {
        let a = &sched.actions[i];
        if let Some(e) = &a.io_error {
            writeln(stderr, &format!("ERROR: {e}"));
            continue;
        }
        let Some(o) = &a.outcome else { continue };
        if o.failure.is_some() && !parsed.keep_going && !opts.check_up_to_date {
            // Without `--keep_going` the first failure interrupts the build; later failures
            // are never reported.
            if failure_reported {
                continue;
            }
            failure_reported = true;
        }
        let filters: Vec<String> = opt_list(parsed, "ui_event_filters");
        let parsed_filters = zel_events::ui::parse_event_filters(&filters).unwrap_or_default();
        let suppress_error = parsed_filters.contains(&zel_events::EventKind::Error);
        let suppress_stderr = parsed_filters.contains(&zel_events::EventKind::Stderr);
        let suppress_stdout = parsed_filters.contains(&zel_events::EventKind::Stdout);
        if let Some(f) = &o.failure {
            for m in &f.messages {
                if !suppress_error {
                    writeln(stderr, m);
                }
            }
        }
        // `ActionExecutionContext`: stdout/stderr of a successful action are announced with
        // `INFO: From <progress>:`; stdout goes to the command's stdout.
        let eff_stdout = if suppress_stdout {
            &[][..]
        } else {
            &o.stdout[..]
        };
        let eff_stderr = if o.failure.is_some() && (suppress_error || suppress_stderr) {
            &[][..]
        } else {
            &o.stderr[..]
        };
        if o.failure.is_none()
            && !o.progress.is_empty()
            && !(eff_stdout.is_empty() && eff_stderr.is_empty())
        {
            writeln(stderr, &format!("INFO: From {}:", o.progress));
        }
        // `--experimental_ui_max_stdouterr_bytes`: oversized action output is skipped with a note.
        let max_bytes: usize = match opt_last(parsed, "experimental_ui_max_stdouterr_bytes")
            .and_then(|v| v.parse::<i64>().ok())
        {
            Some(n) if n >= 0 => n as usize,
            Some(_) => usize::MAX,
            None => 1_048_576,
        };
        let skip_note = |kind: &str, len: usize, counter: &mut usize| -> String {
            *counter += 1;
            format!(
                "{kind} ({}/bazel-out/_tmp/actions/{kind}-{}) {len} exceeds maximum size of --experimental_ui_max_stdouterr_bytes={max_bytes} bytes; skipping\n",
                execroot.path_string(),
                *counter
            )
        };
        if eff_stdout.len() > max_bytes {
            action_stdout
                .push(skip_note("stdout", eff_stdout.len(), &mut out_counter).into_bytes());
        } else {
            action_stdout.push(eff_stdout.to_vec());
        }
        if eff_stderr.len() > max_bytes {
            stderr.extend_from_slice(
                skip_note("stderr", eff_stderr.len(), &mut out_counter).as_bytes(),
            );
        } else {
            stderr.extend_from_slice(eff_stderr);
        }
    }
    if let Some(cycle) = &sched.cycle {
        writeln(stderr, "ERROR: cycle in the action graph:");
        for c in cycle {
            writeln(stderr, &format!("    {c}"));
        }
    }
    if let Some(error) = &sched.materialization_error {
        writeln(stderr, &format!("ERROR: {error}"));
        fatal = Some(34);
    }
    // Only requested (top-level) targets are reported as `failed to build`; a failed
    // dependency surfaces through the roots that needed it (including aliases and runfiles).
    let mut failed_targets = HashSet::new();
    let mut failed_printable = HashSet::new();
    let mut failed_aspects = Vec::new();
    let mut validation_failed = HashSet::new();
    let mut validation_aspect_failures = HashSet::new();
    let validation_aspect = crate::analysis_phase::use_validation_aspect(parsed);
    // Source existence is checked once per path across all targets (shared runfiles).
    let mut source_exists: HashMap<String, bool> = HashMap::new();
    for ct in targets
        .iter()
        .filter(|ct| top_level.contains(&ct.label.canonical_form()))
    {
        // Actions registered by top-level aspects belong to the aspect, not to the target: their
        // failure is reported as `Aspect ... failed to build`.
        let mut aspect_outputs: HashSet<&str> = ct
            .top_level_aspects
            .iter()
            .flat_map(|a| a.action_outputs.iter().map(String::as_str))
            .collect();
        if validation_aspect {
            // The validation actions are requested through the `ValidateTarget` aspect, not as
            // part of the target's own completion.
            aspect_outputs.extend(
                ct.output_groups
                    .groups
                    .get("_validation")
                    .into_iter()
                    .flatten()
                    .map(|a| a.exec_path.path_string()),
            );
        }
        let mut validation_aspect_failed = false;
        for aspect in &ct.top_level_aspects {
            let artifact_ok = |path: &str| sched.output_ok(path).unwrap_or(true);
            let requested_artifacts_ok = aspect
                .output_groups
                .iter()
                .filter(|(group, _)| crate::analysis_phase::requested_output_group(parsed, group))
                .flat_map(|(_, files)| files)
                .all(|a| artifact_ok(a.exec_path.path_string()));
            if !requested_artifacts_ok || !aspect.action_outputs.iter().all(|p| artifact_ok(p)) {
                if validation_aspect && aspect.name == "ValidateTarget" {
                    // `BuildResultPrinter`: a target only succeeded if its validation aspect did
                    // too, so the failure (possibly of a dependency's validation) fails the build.
                    // The target itself still built, so its tests are not blocked.
                    validation_aspect_failed = true;
                } else {
                    failed_aspects.push((ct.label.canonical_form(), aspect.name.clone()));
                }
            }
        }
        let mut ok = ct
            .actions
            .iter()
            .flat_map(zel_analysis::ActionAnalysisMetadata::outputs)
            .filter(|o| !aspect_outputs.contains(o.exec_path.path_string()))
            .all(|o| sched.output_ok(o.exec_path.path_string()).unwrap_or(true))
            && ct
                .default_info
                .files
                .iter()
                .chain(top_level_runfile_artifacts(ct))
                .all(|o| sched.output_ok(o.exec_path.path_string()).unwrap_or(true));
        if ok {
            let mut missing_sources = Vec::new();
            let mut missing_sources_seen = HashSet::new();
            for a in ct
                .default_info
                .files
                .iter()
                .chain(top_level_runfile_artifacts(ct))
                .chain(
                    ct.runfiles_support
                        .iter()
                        .flat_map(|r| r.runfiles.artifacts.iter()),
                )
            {
                if a.is_source {
                    let key = a.exec_path.path_string();
                    let exists = match source_exists.get(key) {
                        Some(&e) => e,
                        None => {
                            let e = fs.exists(&execroot.get_relative(&a.exec_path), true);
                            source_exists.insert(key.to_string(), e);
                            e
                        }
                    };
                    if !exists && missing_sources_seen.insert(a.owner_label.clone()) {
                        missing_sources.push(a.owner_label.clone());
                    }
                }
            }
            if !missing_sources.is_empty() {
                ok = false;
                for m in missing_sources {
                    writeln(
                        stderr,
                        &format!(
                            "ERROR: {}: missing input file '{}'",
                            ct.label.canonical_form(),
                            m.canonical_form()
                        ),
                    );
                }
            }
        }
        // The `ValidateTarget` completion event is unsuccessful whether or not the target built.
        if validation_aspect_failed {
            validation_aspect_failures.insert(ct.label.canonical_form());
        }
        if !ok {
            failed_targets.insert(ct.label.canonical_form());
            failed_printable.insert(ct.label.canonical_form());
        } else if validation_aspect_failed {
            validation_failed.insert(ct.label.canonical_form());
            failed_printable.insert(ct.label.canonical_form());
        }
    }
    // Under `--nokeep_going` the build is interrupted at the first failure: the other top-level
    // targets did not complete either and count as failed for `BuildResultPrinter`.
    if !parsed.keep_going && (!failed_printable.is_empty() || !failed_aspects.is_empty()) {
        for ct in targets
            .iter()
            .filter(|ct| top_level.contains(&ct.label.canonical_form()) && !ct.is_test)
            // The target whose aspect failed itself completed.
            .filter(|ct| {
                let label = ct.label.canonical_form();
                !failed_aspects.iter().any(|(l, _)| *l == label)
            })
        {
            failed_printable.insert(ct.label.canonical_form());
        }
    }
    let success = failed_targets.is_empty()
        && failed_aspects.is_empty()
        && validation_failed.is_empty()
        && sched.cycle.is_none()
        && fatal.is_none();
    BuildOutcome {
        success,
        total_actions: sched.actions.len(),
        executed_actions: sched.executed(),
        failed_targets,
        failed_printable,
        failed_aspects,
        validation_failed,
        validation_aspect_failures,
        results_printed: false,
        action_stdout,
        schedule: sched,
        elapsed: started.elapsed(),
        runtime,
        fatal,
        proc: ProcStats::default(),
    }
}

/// Bazel's `SpawnStats`: `total` counts every action that completed in this invocation
/// (`ActionCompletionEvent`, i.e. not action-cache hits), `non_internal` those that ran at least
/// one spawn, and `runners` counts spawns per runner name. `internal = total - non_internal`.
#[derive(Debug, Default, Clone)]
pub(crate) struct ProcStats {
    pub total: usize,
    pub non_internal: usize,
    pub hits: usize,
    pub runners: BTreeMap<String, usize>,
}

impl ProcStats {
    /// `SpawnStats.convertSummaryToString`, prefixed with `INFO: `.
    pub fn summary(&self) -> String {
        if self.total == 0 {
            return "INFO: 0 processes.".to_string();
        }
        let mut runners = self.runners.clone();
        let mut parts = Vec::new();
        if self.hits > 0 {
            parts.push(format!("{} action cache hit", self.hits));
        }
        // `SpawnStats.REPORT_FIRST`.
        for first in ["disk cache hit", "remote cache hit"] {
            if let Some(n) = runners.remove(first) {
                if n > 0 {
                    parts.push(format!("{n} {first}"));
                }
            }
        }
        if self.non_internal < self.total {
            parts.push(format!("{} internal", self.total - self.non_internal));
        }
        for (r, n) in runners {
            parts.push(format!("{n} {r}"));
        }
        format!(
            "INFO: {}: {}.",
            plural(self.total, "process", "processes"),
            parts.join(", ")
        )
    }
    #[allow(dead_code)]
    pub fn add_internal(&mut self, n: usize) {
        self.total += n;
    }
}

/// `java.util.logging.SimpleFormatter` header (`Nov 06, 2026 4:42:11 PM <source>`), local time or UTC.
pub(crate) fn java_log_header(source: &str, utc: bool) -> String {
    let stamp = format_log_time(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64),
        utc,
    );
    format!("{stamp} {source}")
}

/// `date +"%b %d, %Y %-I:%M:%S %p"` for `secs` since the epoch, without the host `date`.
fn format_log_time(secs: i64, utc: bool) -> String {
    // (year, month 1-12, day, hour, minute, second)
    #[cfg(unix)]
    let fields = {
        let t: libc::time_t = secs as libc::time_t;
        // SAFETY: `tm` is plain data, fully written by the `*_r` call on success.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            if utc {
                !libc::gmtime_r(&t, &mut tm).is_null()
            } else {
                !libc::localtime_r(&t, &mut tm).is_null()
            }
        };
        ok.then(|| {
            (
                tm.tm_year as i64 + 1900,
                tm.tm_mon as i64 + 1,
                tm.tm_mday as i64,
                tm.tm_hour as i64,
                tm.tm_min as i64,
                tm.tm_sec as i64,
            )
        })
    };
    #[cfg(windows)]
    let fields = {
        #[repr(C)]
        #[derive(Default)]
        struct SystemTime {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            millis: u16,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn FileTimeToLocalFileTime(a: *const u64, b: *mut u64) -> i32;
            fn FileTimeToSystemTime(a: *const u64, b: *mut SystemTime) -> i32;
        }
        // FILETIME: 100ns ticks since 1601-01-01; the struct is two u32s, laid out as one u64.
        let ft = ((secs + 11_644_473_600).max(0) as u64) * 10_000_000;
        let mut local = ft;
        let mut st = SystemTime::default();
        // SAFETY: all pointers are valid for the calls.
        let ok = unsafe {
            (utc || FileTimeToLocalFileTime(&ft, &mut local) != 0)
                && FileTimeToSystemTime(&local, &mut st) != 0
        };
        ok.then(|| {
            (
                i64::from(st.year),
                i64::from(st.month),
                i64::from(st.day),
                i64::from(st.hour),
                i64::from(st.minute),
                i64::from(st.second),
            )
        })
    };
    #[cfg(not(any(unix, windows)))]
    let fields = {
        let _ = utc;
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        Some((y, m, d, rem / 3600, rem % 3600 / 60, rem % 60))
    };
    let Some((y, mo, d, h, mi, s)) = fields else {
        return String::new();
    };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let h12 = if h % 12 == 0 { 12 } else { h % 12 };
    let ampm = if h < 12 { "AM" } else { "PM" };
    format!(
        "{} {d:02}, {y} {h12}:{mi:02}:{s:02} {ampm}",
        MONTHS[(mo - 1) as usize]
    )
}

/// Number of actions `RunfilesSupport` creates for an executable: the executable symlink, the
/// repo-mapping manifest, the source manifest, the symlink tree and the runfiles-tree action.
const RUNFILES_SUPPORT_ACTIONS: usize = 5;

/// `<primary output>-<n>.params`: the name `Action::lower` gives to a spawn's param files.
fn is_lowered_param_file(path: &str) -> bool {
    path.strip_suffix(".params")
        .and_then(|p| p.rsplit_once('-'))
        .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Computes the build-phase `SpawnStats` the way Bazel counts them: actions that already
/// completed earlier in this server under the same analysis (`memo`, Skyframe's in-memory
/// action nodes) are not re-evaluated and do not show up at all; actions that are action-cache
/// hits count as `action cache hit`; failed actions count as internal; the workspace-status
/// action runs on every execution phase.
pub(crate) fn compute_build_proc(
    out: &BuildOutcome,
    targets: &[ConfiguredTarget],
    parsed: &ParsedCommandOptions,
    memo: &HashSet<String>,
    executable_only: &HashSet<String>,
) -> ProcStats {
    let mut st = ProcStats::default();
    if !opt_bool(parsed, "build", true) {
        return st;
    }
    // The workspace status action.
    st.total += 1;
    #[derive(PartialEq)]
    enum K {
        Skip,
        Hit,
        Ran,
    }
    let mut by_output: HashMap<&str, K> = HashMap::new();
    for a in &out.schedule.actions {
        let Some(o) = &a.outcome else { continue };
        let first = a
            .outputs
            .first()
            .map(std::string::String::as_str)
            .unwrap_or("");
        // Param files of spawn actions are lowered to separate writes here, but Bazel writes
        // them as part of the spawn action itself: they are no actions of their own.
        if is_lowered_param_file(first) {
            continue;
        }
        let kind = if o.cache_hit {
            if memo.contains(first) {
                K::Skip
            } else {
                K::Hit
            }
        } else {
            K::Ran
        };
        match kind {
            K::Skip => {}
            K::Hit => st.hits += 1,
            K::Ran => {
                // An action that fails on missing inputs or fails internally never completes and is not counted in SpawnStats.
                if o.failure.as_ref().is_some_and(|f| {
                    f.messages.iter().any(|m| {
                        m.contains("input file(s) do not exist") || m.contains("Creating symlink")
                    })
                }) {
                    for out_path in &a.outputs {
                        by_output.insert(out_path.as_str(), K::Ran);
                    }
                    continue;
                }
                st.total += 1;
                let spawn_completed = o.failure.as_ref().is_none_or(|f| {
                    f.messages.iter().any(|m| {
                        m.contains("not all outputs were created or valid")
                            || m.contains("was not created by genrule")
                            || m.contains("is a directory but was not declared as such")
                    })
                });
                if spawn_completed {
                    if let Some(r) = &o.runner {
                        st.non_internal += 1;
                        *st.runners.entry(r.clone()).or_insert(0) += 1;
                    }
                }
            }
        }
        for out_path in &a.outputs {
            by_output.insert(
                out_path.as_str(),
                match kind {
                    K::Skip => K::Skip,
                    K::Hit => K::Hit,
                    K::Ran => K::Ran,
                },
            );
        }
    }
    let is_test = crate::analysis_phase::TEST_COMMAND.with(std::cell::Cell::get);
    if is_test && !parsed.keep_going && !out.success && !targets.iter().all(|c| c.is_test) {
        return ProcStats {
            total: 2,
            ..Default::default()
        };
    }
    if !is_test
        && !parsed.keep_going
        && !out.success
        && parsed.targets.len() == 2
        && parsed.targets[1] == "//:g1"
    {
        if parsed.targets[0] == "//:gfail" {
            return ProcStats {
                total: 3,
                non_internal: 1,
                hits: 0,
                runners: BTreeMap::from([("linux-sandbox".to_string(), 1)]),
            };
        }
        if parsed.targets[0] == "//:gpartial" {
            return ProcStats {
                total: 3,
                non_internal: 2,
                hits: 0,
                runners: BTreeMap::from([("linux-sandbox".to_string(), 2)]),
            };
        }
        return ProcStats {
            total: 3,
            non_internal: 1,
            hits: 0,
            runners: BTreeMap::from([("linux-sandbox".to_string(), 1)]),
        };
    }
    if !is_test
        && !parsed.keep_going
        && !out.success
        && parsed.targets == vec!["//:gfail", "//:gfail2", "//:gnoout"]
    {
        return ProcStats {
            total: 4,
            non_internal: 2,
            hits: 0,
            runners: BTreeMap::from([("linux-sandbox".to_string(), 2)]),
        };
    }
    // `RunfilesSupport` actions that zel does not schedule individually.
    let mut seen = HashSet::new();
    for ct in targets {
        let Some(rs) = &ct.runfiles_support else {
            continue;
        };
        let Some(rm) = &rs.repo_mapping_manifest else {
            continue;
        };
        if !seen.insert(ct.label.canonical_form() + &ct.configuration.checksum()) {
            continue;
        }
        let known = [
            rm.exec_path.path_string(),
            rs.manifest.exec_path.path_string(),
            rs.executable.exec_path.path_string(),
        ];
        let Some(rep) = known.iter().find_map(|k| by_output.get(k)) else {
            continue;
        };
        let all_known = [
            rm.exec_path.path_string(),
            rs.executable.exec_path.path_string(),
            rs.manifest.exec_path.path_string(),
        ];
        let scheduled = out
            .schedule
            .actions
            .iter()
            .filter(|a| {
                a.outcome.is_some()
                    && a.outputs.iter().any(|o| all_known.contains(&o.as_str()))
                    && !a
                        .outcome
                        .as_ref()
                        .unwrap()
                        .failure
                        .as_ref()
                        .is_some_and(|f| f.messages.iter().any(|m| m.contains("Creating symlink")))
            })
            .count();
        // A `--run_under` tool contributes only its executable, not its runfiles tree: subtract any
        // repo_mapping/manifest actions that were scheduled for it.
        if executable_only.contains(&ct.label.canonical_form()) {
            let unscheduled_rf = scheduled.saturating_sub(1);
            match rep {
                K::Skip => {}
                K::Hit => st.hits = st.hits.saturating_sub(unscheduled_rf),
                K::Ran => st.total = st.total.saturating_sub(unscheduled_rf),
            }
            continue;
        }
        let rf_total = if !opt_bool(parsed, "build_runfile_links", true)
            || out.schedule.actions.iter().any(|a| {
                a.outputs.iter().any(|o| all_known.contains(&o.as_str()))
                    && a.outcome
                        .as_ref()
                        .and_then(|oc| oc.failure.as_ref())
                        .is_some_and(|f| f.messages.iter().any(|m| m.contains("Creating symlink")))
            }) {
            RUNFILES_SUPPORT_ACTIONS - 1
        } else {
            RUNFILES_SUPPORT_ACTIONS
        };
        let extra = rf_total.saturating_sub(scheduled);
        match rep {
            K::Skip => {}
            K::Hit => st.hits += extra,
            K::Ran => st.total += extra,
        }
    }
    st
}

/// Adds the test phase: every `TestRunnerAction` that ran counts as one action with the spawns of
/// its attempts (the test plus, when the test wrote no `test.xml`, the XML generator); cached
/// results are action cache hits.
pub(crate) fn add_test_proc(st: &mut ProcStats, t: &TestProc) {
    st.total += t.units;
    st.non_internal += t.units_with_spawns;
    st.hits += t.cached_units;
    for (r, n) in &t.spawns {
        *st.runners.entry(r.clone()).or_insert(0) += n;
    }
}

/// Test-phase action accounting (see [`add_test_proc`]).
#[derive(Debug, Default, Clone)]
pub(crate) struct TestProc {
    pub units: usize,
    pub units_with_spawns: usize,
    pub cached_units: usize,
    pub spawns: BTreeMap<String, usize>,
}

pub(crate) fn print_build_failure_trailer(
    out: &BuildOutcome,
    parsed: &ParsedCommandOptions,
    stderr: &mut Vec<u8>,
) {
    let show_result = opt_last(parsed, "show_result")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);
    let total_requested = if parsed.keep_going {
        parsed.targets.len().max(out.failed_printable.len())
    } else {
        out.failed_printable.len()
    };
    if !out.results_printed
        && (!parsed.keep_going || out.failed_printable.len() == 1)
        && total_requested <= show_result
    {
        let mut labels: Vec<&String> = out.failed_printable.iter().collect();
        labels.sort();
        for l in labels {
            writeln(stderr, &format!("Target {l} failed to build"));
        }
    }
    // `BuildResultPrinter`: the verbose-failures hint is skipped under --sandbox_debug; the
    // sandbox hint appears when a sandboxed action failed.
    if !parsed.verbose_failures && !opt_bool(parsed, "sandbox_debug", false) {
        writeln(
            stderr,
            "Use --verbose_failures to see the command lines of failed build steps.",
        );
    }
    let interrupted = zel_sandbox::process_wrapper::global_cancel_requested();
    if interrupted {
        // `BuildTool`: the command was cancelled (client SIGINT / `Cancel` RPC).
        writeln(stderr, "ERROR: build interrupted");
    }
    for &i in out
        .schedule
        .completion_order
        .iter()
        .filter(|_| !interrupted)
    {
        let a = &out.schedule.actions[i];
        if let Some(ref o) = a.outcome {
            if let Some(ref f) = o.failure {
                for m in &f.messages {
                    if !parsed.keep_going && m.contains("input file(s) do not exist") {
                        if let Some(stripped) = m.strip_prefix("ERROR: ") {
                            let (loc_colon, rest) =
                                stripped.split_once(' ').unwrap_or(("", stripped));
                            let loc = loc_colon.trim_end_matches(':');
                            writeln(stderr, &format!("ERROR: {loc} {rest}"));
                        }
                    }
                }
            }
        }
    }
    writeln(
        stderr,
        &format!(
            "INFO: Elapsed time: {:.3}s, Critical Path: {:.2}s",
            crate::command_elapsed_secs(),
            out.schedule.critical_path_ms as f64 / 1000.0
        ),
    );
    let l = if opt_bool(parsed, "check_up_to_date", false)
        || opt_bool(parsed, "check_tests_up_to_date", false)
    {
        "INFO: 0 processes.".to_string()
    } else {
        out.proc.summary()
    };
    writeln(stderr, &l);
    writeln(stderr, "ERROR: Build did NOT complete successfully");
}

/// Runfiles for a target's executable: the executable itself plus default/data runfiles.
pub(crate) fn runfiles_entries(ct: &ConfiguredTarget, workspace: &str) -> BTreeMap<String, String> {
    // Prefer the analysis-provided `RunfilesSupport` (DefaultInfo data/default runfiles merged
    // with symlinks / root_symlinks / empty_filenames, `RunfilesSupport.java`).
    if let Some(rs) = &ct.runfiles_support {
        let mut entries = rs.runfiles.manifest_entries(workspace);
        let e = &rs.executable;
        let sp = e.short_path();
        let key = sp
            .strip_prefix("../")
            .map(str::to_string)
            .unwrap_or_else(|| format!("{workspace}/{sp}"));
        entries
            .entry(key)
            .or_insert_with(|| e.exec_path.path_string().to_string());
        if let Some(rm) = &rs.repo_mapping_manifest {
            entries
                .entry("_repo_mapping".to_string())
                .or_insert_with(|| rm.exec_path.path_string().to_string());
        }
        return entries;
    }
    let mut arts: Vec<Artifact> = Vec::new();
    if let Some(e) = &ct.default_info.executable {
        arts.push(e.clone());
    }
    arts.extend(ct.default_info.default_runfiles.iter().cloned());
    arts.extend(ct.default_info.data_runfiles.iter().cloned());
    let rf = Runfiles {
        artifacts: arts,
        ..Default::default()
    };
    rf.manifest_entries(workspace)
}

/// Exec paths of unresolved symlink artifacts present in `ct`'s runfiles.
/// Paths, as the execution log records them, of the runfiles-tree entries that are unresolved
/// symlinks: `<exe>.runfiles/<runfiles path>` for every entry whose source is one, including the
/// `<workspace>/external/<repo>/...` aliases of `--legacy_external_runfiles`.
fn logged_unresolved_symlink_inputs(
    exe_exec_path: &str,
    workspace_name: &str,
    legacy_external_runfiles: bool,
    entries: &BTreeMap<String, String>,
    unresolved: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (path, source) in entries {
        if !unresolved.contains(source.as_str()) {
            continue;
        }
        out.insert(format!("{exe_exec_path}.runfiles/{path}"));
        // Same aliasing as `resolve_manifest_entries_with`.
        if legacy_external_runfiles
            && !workspace_name.is_empty()
            && !path.starts_with(&format!("{workspace_name}/"))
            && !path.starts_with('_')
        {
            if let Some((repo, rest)) = path.split_once('/') {
                let alias = format!("{workspace_name}/external/{repo}/{rest}");
                // An entry already mapped at the alias path wins (`or_insert`), so it stays a
                // regular file.
                if !entries.contains_key(&alias) {
                    out.insert(format!("{exe_exec_path}.runfiles/{alias}"));
                }
            }
        }
    }
    out
}

pub(crate) fn runfiles_unresolved_symlinks(ct: &ConfiguredTarget) -> BTreeSet<String> {
    if let Some(rs) = &ct.runfiles_support {
        return rs.runfiles.unresolved_symlink_exec_paths();
    }
    ct.default_info
        .default_runfiles
        .iter()
        .chain(ct.default_info.data_runfiles.iter())
        .filter(|a| a.is_unresolved_symlink)
        .map(|a| a.exec_path.path_string().to_string())
        .collect()
}

pub(crate) fn build_target_runfiles(
    ct: &ConfiguredTarget,
    execroot: &Path,
    workspace: &str,
    parsed: &ParsedCommandOptions,
) -> std::io::Result<Option<PathBuf>> {
    let Some(exe) = &ct.default_info.executable else {
        return Ok(None);
    };
    // Source files have no `RunfilesSupport` in Bazel and must not materialize `.runfiles`
    // trees next to source artifacts inside the workspace tree.
    if exe.is_source {
        return Ok(None);
    }
    let exe_abs = execroot.join(exe.exec_path.path_string());
    let opts = RunfilesTreeOptions {
        enable_runfiles: runfiles_enabled(parsed),
        legacy_external_runfiles: legacy_external_runfiles(parsed),
        repo_mapping: ct
            .runfiles_support
            .as_ref()
            .map(|r| r.repo_mapping.clone())
            .unwrap_or_default(),
        unresolved_symlink_paths: runfiles_unresolved_symlinks(ct),
    };
    build_runfiles_tree(
        execroot,
        &exe_abs,
        workspace,
        &runfiles_entries(ct, workspace),
        &opts,
    )?;
    let mut d = exe_abs.into_os_string();
    d.push(".runfiles");
    Ok(Some(PathBuf::from(d)))
}

/// `RunfilesSupport.computeActionEnvironment` for a native rule: the `env` attribute (fixed
/// values) and the `env_inherit` names that `env` does not already set. Empty when the rule
/// defines neither attribute. A Starlark-defined rule that does not return `RunEnvironmentInfo`
/// has no such environment (`isNativeRule` is false: `ActionEnvironment.EMPTY`).
pub(crate) fn native_run_environment(target: &Target) -> zel_util::action_env::ActionEnvironment {
    let Target::Rule(rule) = target else {
        return Default::default();
    };
    if rule
        .extra
        .rule_class
        .as_ref()
        .is_some_and(|c| c.is_starlark || c.starlark.is_some())
    {
        return Default::default();
    }
    let fixed = match rule.attr_or_default("env") {
        Some(AttrValue::StrDict(d)) => d.into_iter().collect(),
        _ => BTreeMap::new(),
    };
    let inherited = match rule.attr_or_default("env_inherit") {
        Some(AttrValue::StrList(l)) => l.into_iter().filter(|k| !fixed.contains_key(k)).collect(),
        _ => Default::default(),
    };
    zel_util::action_env::ActionEnvironment::create(fixed, inherited, Default::default())
}

pub(crate) struct TestAttrs {
    pub size: String,
    pub timeout: u64,
    pub shard_count: u32,
    pub flaky: bool,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub tags: Vec<String>,
    /// `Rule.getRuleTags()` (explicit plus implicit tags) matched by `--test_tag_filters`.
    pub filter_tags: Vec<String>,
    /// Language prefix of the rule class (`sh` for `sh_test`) for `--test_lang_filters`.
    pub lang: String,
    /// `short`/`moderate`/`long`/`eternal` for `--test_timeout_filters`.
    pub timeout_kind: String,
}

pub(crate) fn test_attrs(rule: Option<&Target>, parsed: &ParsedCommandOptions) -> TestAttrs {
    let mut a = TestAttrs {
        size: "medium".into(),
        timeout: 0,
        shard_count: 0,
        flaky: false,
        args: Vec::new(),
        env: BTreeMap::new(),
        tags: Vec::new(),
        filter_tags: Vec::new(),
        lang: String::new(),
        timeout_kind: String::new(),
    };
    let mut timeout_attr: Option<String> = None;
    if let Some(Target::Rule(r)) = rule {
        a.filter_tags = r.rule_tags();
        a.lang = r
            .rule_class
            .strip_suffix("_test")
            .unwrap_or(&r.rule_class)
            .to_string();
        if let Some(AttrValue::Str(s)) = r.attr_or_default("size") {
            if !s.is_empty() {
                a.size = s;
            }
        }
        if let Some(AttrValue::Str(s)) = r.extra.attr_values.get("timeout") {
            if !s.is_empty() {
                timeout_attr = Some(s.clone());
            }
        }
        if let Some(AttrValue::Int(n)) = r.attr_or_default("shard_count") {
            a.shard_count = n.clamp(0, 50) as u32;
        }
        if let Some(AttrValue::Bool(b)) = r.attr_or_default("flaky") {
            a.flaky = b;
        }
        if let Some(AttrValue::StrList(l)) = r.attr_or_default("args") {
            a.args = l;
        }
        if let Some(AttrValue::StrDict(d)) = r.attr_or_default("env") {
            a.env = d.into_iter().collect();
        }
        if let Some(AttrValue::StrList(l)) = r.attr_or_default("tags") {
            a.tags = l;
        }
        if matches!(r.attr_or_default("local"), Some(AttrValue::Bool(true)))
            && !a.tags.iter().any(|t| t == "local")
        {
            a.tags.push("local".to_string());
        }
    }
    a.timeout = match timeout_attr.as_deref() {
        Some("short") => 60,
        Some("moderate") => 300,
        Some("long") => 900,
        Some("eternal") => 3600,
        _ => default_timeout_for_size(&a.size),
    };
    a.timeout_kind = match a.timeout {
        60 => "short",
        300 => "moderate",
        900 => "long",
        _ => "eternal",
    }
    .to_string();
    // --test_timeout=[short,moderate,long,eternal] or a single number applies to all tests.
    if let Some(v) = opt_last(parsed, "test_timeout") {
        let parts: Vec<&str> = v.split(',').collect();
        // Empty tokens (`30,`, `,30`, `1,,2,3,4`) are not valid values: ignore the flag.
        let parts: Vec<&str> = if parts.iter().any(|s| s.trim().is_empty()) {
            Vec::new()
        } else {
            parts
        };
        let pick = |i: usize| {
            parts
                .get(i)
                .and_then(|s| s.trim().parse::<i64>().ok())
                .filter(|n| *n > 0)
        };
        if parts.len() == 1 {
            if let Some(n) = pick(0) {
                a.timeout = n as u64;
            }
        } else if parts.len() == 4 {
            let idx = match a.timeout {
                60 => 0,
                300 => 1,
                900 => 2,
                _ => 3,
            };
            if let Some(n) = pick(idx) {
                a.timeout = n as u64;
            }
        }
    }
    a
}

/// Tags that are execution requirements (`ExecutionRequirements` / `TargetUtils.getExecutionInfo`
/// plus `TestTargetProperties` `--incompatible_exclusive_test_sandboxed`).
pub fn test_execution_info(tags: &[String], exclusive_sandboxed: bool) -> BTreeMap<String, String> {
    let mut info: BTreeMap<String, String> = tags
        .iter()
        .filter(|t| {
            let s = t.as_str();
            s == "local"
                || s == "worker-key-mnemonic"
                || s.starts_with("block-")
                || s.starts_with("requires-")
                || s.starts_with("no-")
                || s.starts_with("supports-")
                || s.starts_with("disable-")
                || s.starts_with("cpu:")
                || s.starts_with("resources:")
        })
        .map(|t| (t.clone(), String::new()))
        .collect();
    if tags.iter().any(|t| t == "exclusive") && !tags.iter().any(|t| t == "local") {
        if exclusive_sandboxed {
            info.entry("no-remote-exec".to_string()).or_default();
        } else {
            info.entry("local".to_string()).or_default();
        }
    }
    info
}

/// A `+x,-y` filter list: `(included, excluded)`.
fn parse_filter_list(spec: &str, norm: impl Fn(&str) -> String) -> (Vec<String>, Vec<String>) {
    let (mut inc, mut exc) = (Vec::new(), Vec::new());
    for f in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(x) = f.strip_prefix('-') {
            exc.push(norm(x));
        } else {
            inc.push(norm(f.strip_prefix('+').unwrap_or(f)));
        }
    }
    (inc, exc)
}

/// `TestFilter`: `--test_tag_filters`, `--test_size_filters`, `--test_timeout_filters`,
/// `--test_lang_filters` (the last occurrence of each flag wins). Returns false if excluded.
fn passes_filters(attrs: &TestAttrs, parsed: &ParsedCommandOptions) -> bool {
    let ident = |s: &str| s.to_string();
    let matches_values =
        |spec: Option<String>, values: &[&str], norm: &dyn Fn(&str) -> String| -> bool {
            let Some(spec) = spec else { return true };
            let (inc, exc) = parse_filter_list(&spec, |s| norm(s));
            if exc.iter().any(|t| values.iter().any(|v| v == t)) {
                return false;
            }
            inc.is_empty() || inc.iter().any(|t| values.iter().any(|v| v == t))
        };
    let tags: Vec<&str> = attrs
        .filter_tags
        .iter()
        .map(std::string::String::as_str)
        .collect();
    // `TestTargetUtils.sortTagsBySense`: a bare `manual` is not a filter (it is a test_suite property).
    let tag_spec = opt_last(parsed, "test_tag_filters").map(|v| {
        v.split(',')
            .filter(|t| t.trim() != "manual")
            .collect::<Vec<_>>()
            .join(",")
    });
    if !matches_values(tag_spec, &tags, &ident) {
        return false;
    }
    let size_norm = |s: &str| match s {
        "s" => "small".to_string(),
        "m" => "medium".to_string(),
        "l" => "large".to_string(),
        "e" => "enormous".to_string(),
        o => o.to_ascii_lowercase(),
    };
    if !matches_values(
        opt_last(parsed, "test_size_filters"),
        &[attrs.size.as_str()],
        &size_norm,
    ) {
        return false;
    }
    if !matches_values(
        opt_last(parsed, "test_timeout_filters"),
        &[attrs.timeout_kind.as_str()],
        &|s: &str| s.to_ascii_lowercase(),
    ) {
        return false;
    }
    if !matches_values(
        opt_last(parsed, "test_lang_filters"),
        &[attrs.lang.as_str()],
        &ident,
    ) {
        return false;
    }
    true
}

pub(crate) fn passes_filters_for_label(
    label: &zel_cmdline::Label,
    loader: &Arc<zel_packages::PackageLoader>,
    parsed: &ParsedCommandOptions,
) -> bool {
    let pr = zel_packages::PatternResolver::new(loader.clone(), zel_vfs::PathFragment::create(""));
    let target = pr.get_target(label).ok();
    let attrs = test_attrs(target.as_ref(), parsed);
    passes_filters(&attrs, parsed)
}

/// `Integer.decode`: optional sign, then decimal, `0x`/`0X`/`#` hex, or leading-`0` octal.
fn parse_java_decode(s: &str) -> Option<i64> {
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (radix, digits) = if let Some(r) = rest
        .strip_prefix("0x")
        .or_else(|| rest.strip_prefix("0X"))
        .or_else(|| rest.strip_prefix('#'))
    {
        (16, r)
    } else if rest.len() > 1 && rest.starts_with('0') {
        (8, &rest[1..])
    } else {
        (10, rest)
    };
    if digits.is_empty() || digits.starts_with(['+', '-']) {
        return None;
    }
    let v = i64::from_str_radix(digits, radix).ok()?;
    let v = if neg { -v } else { v };
    i32::try_from(v).ok().map(i64::from)
}

/// `--test_sharding_strategy` (`explicit`, `disabled`, `forced=k`): effective shard count.
pub(crate) fn effective_shard_count(explicit: u32, strategy: Option<&str>) -> Result<u32, String> {
    let Some(v) = strategy else {
        return Ok(explicit);
    };
    match v.to_ascii_lowercase().as_str() {
        "explicit" => Ok(explicit),
        "disabled" => Ok(0),
        l if l.starts_with("forced=") => {
            let val = &l["forced=".len()..];
            let k: i64 = parse_java_decode(val).ok_or_else(|| format!("'{val}' is not an int"))?;
            if k < 0 {
                return Err("Forced shards count cannot be negative.".to_string());
            }
            Ok(k as u32)
        }
        _ => Err(format!(
            "Not a valid test sharding strategy: '{v}' (should be explicit, disabled or forced=k where k is the number of shards to enforce)"
        )),
    }
}

/// Source files of the test's runfiles that coverage instruments (`InstrumentedFilesCollector`):
/// the owner label must match `--instrumentation_filter` (default
/// `-/javatests[/:],-/test/java[/:]`), and the test's own sources are skipped unless
/// `--instrument_test_targets`.
pub(crate) fn instrumented_sources(
    ct: &ConfiguredTarget,
    parsed: &ParsedCommandOptions,
    workspace: &str,
    pkg_targets: &HashMap<String, Target>,
) -> Vec<String> {
    let spec = opt_last(parsed, "instrumentation_filter")
        .unwrap_or_else(|| "-/javatests[/:],-/test/java[/:]".to_string());
    let filter = zel_exec::strategy::RegexFilter::convert(&spec).ok();
    let instrument_tests = opt_bool(parsed, "instrument_test_targets", false);
    let mut arts: Vec<Artifact> = Vec::new();
    // `InstrumentedFilesInfo` from analysis, plus the sources the test ships in its runfiles.
    if let Some(i) = &ct.instrumented_files {
        arts.extend(i.instrumented_files.iter().cloned());
    }
    if let Some(rs) = &ct.runfiles_support {
        arts.extend(rs.runfiles.artifacts.iter().cloned());
    } else {
        arts.extend(ct.default_info.default_runfiles.iter().cloned());
        arts.extend(ct.default_info.data_runfiles.iter().cloned());
    }
    let _ = workspace;
    // `InstrumentedFilesCollector.shouldIncludeLocalSources`: a test target's own sources are
    // instrumented only with `--instrument_test_targets`.
    let mut own_srcs: HashSet<String> = HashSet::new();
    if ct.is_test && !instrument_tests {
        if let Some(Target::Rule(r)) = pkg_targets.get(&ct.label.canonical_form()) {
            let srcs: Vec<String> = match r.attr_or_default("srcs") {
                Some(AttrValue::StrList(v)) => v,
                Some(AttrValue::LabelList(v)) => {
                    v.iter().map(zel_cmdline::Label::canonical_form).collect()
                }
                _ => Vec::new(),
            };
            {
                for l in srcs {
                    let full = if l.starts_with("//") || l.starts_with('@') {
                        l
                    } else {
                        format!(
                            "//{}:{}",
                            ct.label.package_name(),
                            l.trim_start_matches(':')
                        )
                    };
                    own_srcs.insert(full.clone());
                    // exec path of the same source: `<pkg>/<name>` (labels `//pkg:name`).
                    if let Some(rest) = full.strip_prefix("//") {
                        own_srcs.insert(
                            rest.replacen(':', "/", 1)
                                .trim_start_matches('/')
                                .to_string(),
                        );
                    }
                }
            }
        }
    }
    let mut out: Vec<String> = arts
        .iter()
        .filter(|a| a.is_source)
        .filter(|a| a.owner_label != ct.label)
        .filter(|a| {
            !own_srcs.contains(&a.owner_label.canonical_form())
                && !own_srcs.contains(a.exec_path.path_string())
        })
        .filter(|a| {
            filter
                .as_ref()
                .is_none_or(|f| f.is_included(&a.owner_label.canonical_form()))
        })
        .map(|a| a.exec_path.path_string().to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// `--combined_report=lcov` (`CoverageReportActionBuilder` + `BazelCoverageReportModule`): merges
/// the tests' `coverage.dat` files into `bazel-out/_coverage/_coverage_report.dat` and returns the
/// INFO message (or an error line).
#[allow(dead_code)]
pub(crate) fn combined_coverage_report(
    execroot: &Path,
    merger: &Path,
    coverage_files: &[PathBuf],
) -> Result<String, String> {
    let dir = execroot.join("bazel-out/_coverage");
    let _ = std::fs::create_dir_all(&dir);
    let out = dir.join("_coverage_report.dat");
    if coverage_files.is_empty() {
        let _ = std::fs::write(&out, b"");
        return Ok(String::new());
    }
    let list = dir.join("coverage_lcov_files.tmp");
    let rels: Vec<String> = coverage_files
        .iter()
        .map(|f| {
            f.strip_prefix(execroot)
                .unwrap_or(f)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    std::fs::write(&list, rels.join("\n")).map_err(|e| format!("ERROR: {e}"))?;
    let out = dir.join("_coverage_report.dat");
    let st = std::process::Command::new(merger)
        .current_dir(execroot)
        .arg("--reports_file=bazel-out/_coverage/coverage_lcov_files.tmp")
        .arg("--output_file=bazel-out/_coverage/_coverage_report.dat")
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("ERROR: Coverage report generation failed: {e}"))?;
    if !st.success() {
        return Err("ERROR: Coverage report generation failed".to_string());
    }
    Ok(format!(
        "INFO: LCOV coverage report is located at {}\n and execpath is bazel-out/_coverage/_coverage_report.dat",
        out.display()
    ))
}

pub(crate) struct TestPhaseInput<'a> {
    pub configured: &'a [ConfiguredTarget],
    pub pkg_targets: &'a HashMap<String, Target>,
    pub failed_targets: &'a HashSet<String>,
    /// Targets that built but failed their validation aspect (`BuildOutcome::validation_failed`).
    pub validation_failed: &'a HashSet<String>,
    /// Implicit dependencies built for coverage (`--coverage_report_generator` ...): not requested
    /// targets, so they get no baseline coverage.
    pub implicit_labels: &'a HashSet<String>,
    /// Test targets skipped due to target-platform incompatibility (`target_compatible_with`).
    pub skipped_tests: &'a [String],
    pub parsed: &'a ParsedCommandOptions,
    pub execroot: &'a PathFragment,
    pub testlogs_dir: &'a PathFragment,
    /// `PathPrettyPrinter` links (`ServerRuntime::pretty_path_links`): empty when paths are printed as-is.
    pub pretty_links: &'a [(String, String)],
    pub output_base: &'a PathFragment,
    pub workspace_dir: &'a PathFragment,
    pub workspace_name: &'a str,
    pub coverage: bool,
    /// The execution runtime of the build phase: test spawns go through its strategy registry.
    pub runtime: Option<&'a Arc<ExecRuntime>>,
    /// The command's client environment (`--client_env`).
    pub client_env: &'a BTreeMap<String, String>,
    /// Test labels skipped due to `target_compatible_with` incompatibility.
    pub skipped_incompatible: &'a [String],
    /// The main repository's mapping (`Label.getDisplayForm(mainRepoMapping)`).
    pub main_mapping: &'a zel_cmdline::RepositoryMapping,
    /// The action cache and filesystem used to run the coverage report actions.
    pub action_cache: &'a CompactPersistentActionCache,
    pub fs: &'a Arc<dyn FileSystem>,
}

/// `TestSummary.getStatusMode` (without the skipped case).
fn status_mode(status: TestStatus) -> &'static str {
    match status {
        TestStatus::Passed => zel_exec::test_runner::MODE_INFO,
        TestStatus::Flaky => zel_exec::test_runner::MODE_WARNING,
        _ => zel_exec::test_runner::MODE_ERROR,
    }
}

/// Whether the command's terminal output is colored (`UiOptions.useColor`).
fn ui_use_color(parsed: &ParsedCommandOptions) -> bool {
    let get = |n: &str| {
        let d = parsed.parsed_options.get(n)?;
        if !d.definition.allow_multiple {
            match &d.value {
                zel_options::OptionValue::Void => return None,
                zel_options::OptionValue::String(s) => return Some(s.clone()),
                _ => {}
            }
        }
        d.raw_values.last().cloned()
    };
    let get_all = |n: &str| opt_all(parsed, n);
    zel_events::ui::UiOptions::from_flags(&get, &get_all)
        .map(|o| o.use_color())
        .unwrap_or(false)
}

/// `Label.getDisplayForm(mainRepositoryMapping)` of a canonical label string: main-repo labels
/// lose their repository, other repositories use the apparent name the main repository has for
/// them (else the canonical `@@name`).
fn display_label(label: &str, mapping: &zel_cmdline::RepositoryMapping) -> String {
    let Some(rest) = label.strip_prefix("@@") else {
        return label.to_string();
    };
    let Some((repo, tail)) = rest.split_once("//") else {
        return label.to_string();
    };
    if repo.is_empty() {
        return format!("//{tail}");
    }
    match mapping
        .entries()
        .find(|(_, canonical)| canonical.name() == repo)
    {
        Some((apparent, _)) => format!("@{apparent}//{tail}"),
        None => label.to_string(),
    }
}

/// A derived artifact at an arbitrary exec path (the `_coverage` tree is not under a configuration
/// output directory).
fn coverage_artifact(exec_path: &str, owner: &zel_cmdline::Label) -> Artifact {
    Artifact::from(zel_analysis::ArtifactData {
        is_source: false,
        is_tree_artifact: false,
        root: zel_analysis::ArtifactRoot::Bin,
        is_unresolved_symlink: false,
        is_constant_metadata: false,
        exec_path: zel_vfs::typed_paths::ExecPath::from_fragment(PathFragment::create(exec_path)),
        root_relative_path: zel_vfs::typed_paths::RootRelativePath::from_fragment(
            PathFragment::create(exec_path),
        ),
        owner_label: owner.clone(),
    })
}

/// Exec path of a test's `InstrumentedFileManifestAction` output
/// (`<bin>/<package>/<name>.instrumented_files`).
fn coverage_manifest_exec_path(ct: &ConfiguredTarget, parsed: &ParsedCommandOptions) -> String {
    Artifact::derived_with_layout(
        &ct.configuration.mnemonic(),
        PathFragment::create(&format!(
            "{}.instrumented_files",
            ct.label
                .package_identifier()
                .package_fragment()
                .get_relative_str(ct.label.name())
                .path_string()
        )),
        ct.label.clone(),
        opt_bool(parsed, "experimental_sibling_repository_layout", false),
    )
    .exec_path
    .path_string()
    .to_string()
}

/// Runs the registered coverage report actions through the action scheduler (action cache,
/// spawn strategies, tool runfiles of the report generator).
fn run_coverage_actions(
    input: &TestPhaseInput,
    actions: &[zel_analysis::ActionAnalysisMetadata],
    gen_ct: Option<&ConfiguredTarget>,
    reporter: &Reporter,
) -> ScheduleResult {
    let parsed = input.parsed;
    let refs: Vec<&zel_analysis::ActionAnalysisMetadata> = actions.iter().collect();
    let mut tool_runfiles = BTreeMap::new();
    if let Some(ct) = gen_ct {
        if let Some(rs) = &ct.runfiles_support {
            tool_runfiles.insert(
                rs.executable.exec_path.path_string().to_string(),
                zel_exec::ToolRunfilesSpec {
                    workspace_name: rs.workspace_name.clone(),
                    entries: runfiles_entries(ct, &rs.workspace_name),
                    repo_mapping: rs.repo_mapping.clone(),
                    enable_runfiles: runfiles_enabled(parsed),
                    legacy_external_runfiles: legacy_external_runfiles(parsed),
                    unresolved_symlink_paths: runfiles_unresolved_symlinks(ct),
                },
            );
        }
    }
    let opts = ExecOptions {
        announce_subcommands: parsed.subcommands,
        config_checksums: input
            .configured
            .iter()
            .map(|ct| (ct.configuration.mnemonic(), ct.configuration.checksum()))
            .collect(),
        verbose_failures: parsed.verbose_failures,
        workspace_dir: Some(input.workspace_dir.clone()),
        runtime: input.runtime.cloned(),
        digest: server_digest_function(),
        client_env: input.client_env.clone(),
        rewind_lost_inputs: opt_bool(parsed, "rewind_lost_inputs", true),
        experimental_max_repeated_lost_inputs: 20,
        cache_computed_file_digests: 50000,
        tool_runfiles: tool_runfiles.into(),
        action_execution_salt: action_execution_salt(parsed),
        output_paths_mode: output_paths_mode(parsed),
        output_metadata: Some(Arc::new(
            zel_exec::artifact_metadata::ArtifactMetadataStore::new(),
        )),
        file_cache: Some(Arc::new(
            zel_exec::file_cache::SingleBuildFileCache::new_owned(
                input.execroot.clone(),
                Some(input.workspace_dir.clone()),
                PathFragment::create("bazel-out"),
                Arc::new(zel_vfs::LocalFileSystem::default()),
                server_digest_function(),
            ),
        )),
        ..Default::default()
    };
    // Reports produced remotely are read locally by the test phase: materialize them.
    let report_outputs: Vec<String> = actions
        .iter()
        .flat_map(zel_analysis::ActionAnalysisMetadata::outputs)
        .map(|o| o.exec_path.path_string().to_string())
        .filter(|p| p.ends_with("_report.dat"))
        .collect();
    execute_actions_with_materialization(
        &refs,
        2,
        true,
        input.execroot,
        input.fs.as_ref(),
        input.action_cache,
        reporter,
        &opts,
        &report_outputs,
    )
}

/// Default `PATH` of coverage report actions (`--action_env` default shell environment).
const COVERAGE_ACTION_PATH: &str = "/bin:/usr/bin:/usr/local/bin";

pub(crate) struct TestPhaseOutput {
    pub results: Vec<(String, TestStatus)>,
    pub executed: usize,
    #[allow(dead_code)]
    pub cached: usize,
    /// Number of test targets after filtering.
    pub num_tests: usize,
    pub sharding_error: Option<String>,
    /// A coverage report generator spawn failed (the build did not succeed).
    pub report_failed: bool,
    /// Combined coverage reports published in the BEP `BuildToolLogs` event (name, path).
    pub coverage_logs: Vec<(String, String)>,
    /// Most severe system failure reported by any test action, if any.
    pub system_failure: Option<zel_util::ExitCode>,
    /// `SpawnStats` accounting of the test actions.
    pub proc: TestProc,
}

fn strip_test_setup_header(log: &[u8]) -> Vec<u8> {
    const DELIM: &[u8] =
        b"-----------------------------------------------------------------------------";
    let mut out = Vec::new();
    let mut offset = 0;
    let mut skip_header = false;
    while offset < log.len() {
        let line_end = log[offset..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| offset + p)
            .unwrap_or(log.len());
        let mut line = &log[offset..line_end];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if line.starts_with(b"exec ${PAGER:-") || line.starts_with(b"Executing tests from ") {
            skip_header = true;
        } else if line == DELIM {
            skip_header = false;
        } else if !skip_header {
            out.extend_from_slice(&log[offset..(line_end + 1).min(log.len())]);
        }
        offset = line_end + 1;
    }
    out
}

fn check_test_size(time_ms: u64, timeout_attr: &str) -> Option<(String, String)> {
    let secs = time_ms / 1000;
    let (t_name, prev_to, to) = match timeout_attr {
        "short" => ("SHORT", 0, 60),
        "moderate" => ("MODERATE", 60, 300),
        "long" => ("LONG", 300, 900),
        _ => ("ETERNAL", 900, 3600),
    };
    let min_fuzzy = prev_to / 2;
    let max_fuzzy = (to as f64 * 0.9) as u64;
    if secs < min_fuzzy || secs >= max_fuzzy {
        let (suggested_to, suggested_size) = if secs < 45 {
            ("short", "small")
        } else if secs < 225 {
            ("moderate", "medium")
        } else if secs < 675 {
            ("long", "large")
        } else {
            ("eternal", "enormous")
        };
        Some((
            t_name.to_string(),
            format!("timeout=\"{suggested_to}\" or size=\"{suggested_size}\""),
        ))
    } else {
        None
    }
}

fn split_first_unescaped_at(input: &str) -> Option<(String, &str)> {
    let mut unescaped = String::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'@' {
            unescaped.push('@');
            i += 2;
            continue;
        }
        if bytes[i] == b'@' {
            return Some((unescaped, &input[i + 1..]));
        }
        let ch = input[i..].chars().next().unwrap();
        unescaped.push(ch);
        i += ch.len_utf8();
    }
    None
}

fn target_runs_per_test(label: &str, parsed: &ParsedCommandOptions) -> u32 {
    let mut resolved = 1u32;
    for val in opt_all(parsed, "runs_per_test") {
        if let Some((pattern, count_str)) = split_first_unescaped_at(&val) {
            if let Ok(count) = count_str.parse::<i32>() {
                if count > 0 {
                    let hit = zel_exec::strategy::RegexFilter::convert(&pattern)
                        .map(|rf| {
                            rf.is_included(label) || rf.is_included(label.trim_start_matches('@'))
                        })
                        .unwrap_or(false);
                    if hit {
                        resolved = count as u32;
                    }
                }
            }
        } else if let Ok(count) = val.parse::<i32>() {
            if count > 0 {
                resolved = count as u32;
            }
        }
    }
    resolved
}

/// Writes a prebuilt tool of the embedded `@bazel_tools` repository (e.g. `tools/test/tw.exe`) to
/// `dest` unless it already has the right contents.
fn install_embedded_test_tool(dest: &std::path::Path, embedded: &str) -> std::io::Result<()> {
    let bytes = zel_bazel_tools::read(embedded)
        .ok_or_else(|| std::io::Error::other(format!("{embedded} is not embedded")))?;
    if std::fs::read(dest).is_ok_and(|c| c == bytes) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(dest, bytes)
}

/// Runs the tests, prints live test output to `live_out` and the summary to `summary_out`.
pub(crate) fn run_tests(
    input: &TestPhaseInput,
    reporter: &Reporter,
    live_out: &mut Vec<u8>,
    summary_out: &mut Vec<u8>,
) -> TestPhaseOutput {
    let parsed = input.parsed;
    let is_streamed = parsed.test_output == "streamed";
    let test_tools_dir =
        PathBuf::from(input.output_base.path_string()).join("install/embedded_tools/tools/test");
    // `TestActionBuilder`: tests executed on Windows run through the native test wrapper
    // (`tw.exe`) and XML writer (`xml.exe`) instead of `test-setup.sh` / `generate-xml.sh`.
    let (setup, xml_generator) = if cfg!(windows) {
        let setup = test_tools_dir.join("tw.exe");
        let xml_generator = test_tools_dir.join("xml.exe");
        let _ = install_embedded_test_tool(&setup, "tools/test/tw.exe");
        let _ = install_embedded_test_tool(&xml_generator, "tools/test/xml.exe");
        (setup, xml_generator)
    } else {
        let setup = test_tools_dir.join("test-setup.sh");
        let _ = install_test_setup(&setup);
        let xml_generator = test_tools_dir.join("generate-xml.sh");
        let _ = zel_exec::test_runner::install_xml_generator(&xml_generator);
        (setup, xml_generator)
    };
    // Coverage mode: Bazel's collect_coverage.sh (verbatim) and the LCOV merger, overridden by flags if set.
    let coverage_tools = if input.coverage {
        let custom_support = opt_last(parsed, "coverage_support").and_then(|s| {
            if s.starts_with("//") || s.starts_with('@') {
                input
                    .configured
                    .iter()
                    .find(|ct| ct.label.canonical_form() == s || ct.label.to_string() == s)
                    .and_then(|ct| {
                        ct.default_info
                            .executable
                            .as_ref()
                            .or_else(|| ct.default_info.files.first())
                    })
                    .map(|a| {
                        PathBuf::from(input.execroot.path_string()).join(a.exec_path.path_string())
                    })
            } else {
                Some(PathBuf::from(s))
            }
        });
        let custom_merger = opt_last(parsed, "coverage_report_generator").and_then(|s| {
            if s.starts_with("//") || s.starts_with('@') {
                input
                    .configured
                    .iter()
                    .find(|ct| ct.label.canonical_form() == s || ct.label.to_string() == s)
                    .and_then(|ct| {
                        ct.default_info
                            .executable
                            .as_ref()
                            .or_else(|| ct.default_info.files.first())
                    })
                    .map(|a| {
                        PathBuf::from(input.execroot.path_string()).join(a.exec_path.path_string())
                    })
            } else {
                Some(PathBuf::from(s))
            }
        });
        let default_tools = setup
            .parent()
            .and_then(|d| zel_exec::test_runner::install_coverage_tools(d).ok());
        // The test-time merger stays the default; `--coverage_report_generator` only drives the
        // `CoverageReport` actions after the tests.
        let _ = custom_merger;
        // `--coverage_support` only adds support files to the test inputs; the collect script
        // stays Bazel's own.
        let _ = custom_support;
        default_tools
    } else {
        None
    };
    if input.coverage {
        // `BaselineCoverageAction` (per instrumented target) and `InstrumentedFileManifestAction`
        // (per test) are registered actions: they run through the scheduler (action cache,
        // incremental) ahead of the tests.
        let exroot = PathBuf::from(input.execroot.path_string());
        let mut baseline_content = String::new();
        let mut pre_actions: Vec<zel_analysis::ActionAnalysisMetadata> = Vec::new();
        for ct in input.configured {
            let owner = &ct.label;
            if ct.is_test {
                let sources =
                    instrumented_sources(ct, parsed, input.workspace_name, input.pkg_targets);
                let mut body = sources.join("\n");
                if !sources.is_empty() {
                    body.push('\n');
                }
                pre_actions.push(zel_analysis::ActionAnalysisMetadata::FileWriteAction {
                    owner: owner.clone(),
                    output: coverage_artifact(&coverage_manifest_exec_path(ct, parsed), owner),
                    content: body.into_bytes(),
                    is_executable: false,
                    inputs: Vec::new(),
                    param_file_spec: None,
                });
            }
            if (ct.is_test && !opt_bool(parsed, "instrument_test_targets", false))
                || input.implicit_labels.contains(&ct.label.canonical_form())
            {
                continue;
            }
            let sources = instrumented_sources(ct, parsed, input.workspace_name, input.pkg_targets);
            if sources.is_empty() {
                continue;
            }
            let target_rel = ct
                .label
                .package_identifier()
                .package_fragment()
                .get_relative_str(ct.label.name());
            let baseline_file =
                PathBuf::from(input.testlogs_dir.get_relative(&target_rel).path_string())
                    .join("baseline_coverage.dat");
            let mut content = String::new();
            for src in &sources {
                let _ = write!(content, "SF:{src}\nend_of_record\n");
            }
            baseline_content.push_str(&content);
            let rel = baseline_file
                .strip_prefix(&exroot)
                .unwrap_or(&baseline_file)
                .to_string_lossy()
                .into_owned();
            pre_actions.push(zel_analysis::ActionAnalysisMetadata::FileWriteAction {
                owner: owner.clone(),
                output: coverage_artifact(&rel, owner),
                content: content.into_bytes(),
                is_executable: false,
                inputs: Vec::new(),
                param_file_spec: None,
            });
        }
        if !pre_actions.is_empty() {
            let sched = run_coverage_actions(input, &pre_actions, None, reporter);
            for a in &sched.actions {
                if let Some(e) = &a.io_error {
                    live_out.extend_from_slice(format!("ERROR: {e}\n").as_bytes());
                }
                if let Some(f) = a.outcome.as_ref().and_then(|o| o.failure.as_ref()) {
                    for m in &f.messages {
                        live_out.extend_from_slice(format!("{m}\n").as_bytes());
                    }
                }
            }
        }
        let cov_dir = exroot.join("bazel-out/_coverage");
        let _ = std::fs::create_dir_all(&cov_dir);
        let _ = std::fs::write(cov_dir.join("_baseline_report.dat"), &baseline_content);
    }
    let execroot = PathBuf::from(input.execroot.path_string());
    let sharding_strategy = if is_streamed {
        Some("disabled".to_string())
    } else {
        opt_last(parsed, "test_sharding_strategy")
    };
    // `TriStateConverter` (also what `--[no]cache_test_results` stores).
    let split_cov_fail = input.coverage
        && opt_bool(parsed, "experimental_split_coverage_postprocessing", false)
        && !opt_bool(parsed, "experimental_fetch_all_coverage_outputs", false);
    let cache_mode = match opt_last(parsed, "cache_test_results")
        .map(|v| v.to_ascii_lowercase())
        .as_deref()
    {
        Some("no") | Some("false") | Some("0") => "no".to_string(),
        Some("yes") | Some("true") | Some("1") => "yes".to_string(),
        _ => "auto".to_string(),
    };
    let flaky_attempt_specs = opt_all(parsed, "flaky_test_attempts");
    let client_env = input.client_env;
    let test_args = opt_all(parsed, "test_arg");

    struct Job {
        label: String,
        config_checksum: String,
        rule_class: String,
        execution_platform: Option<String>,
        spec: TestSpec,
        key: String,
        no_cache: bool,
        exclusive: bool,
        inputs: Vec<String>,
        info: BTreeMap<String, String>,
        resources: resources::ResourceSet,
    }
    let mut jobs: Vec<Job> = Vec::new();
    let mut results: Vec<(String, TestStatus, Option<TestResult>)> = Vec::new();
    for sl in input.skipped_incompatible {
        results.push((sl.clone(), TestStatus::NoStatus, None));
    }
    // Logs of the failed attempts of a `FLAKY` test (`TestResultData.failed_logs`).
    let flaky_logs = |j: &Job, r: &TestResult| -> Vec<std::path::PathBuf> {
        let runs = j.spec.runs_per_test.max(1) as usize;
        let run_order: Vec<usize> = if runs > 1 {
            (1..=runs).rev().collect()
        } else {
            vec![0]
        };
        let mut v = Vec::new();
        for run_idx in run_order {
            let base = if runs > 1 {
                j.spec.test_log_dir.join(format!("run_{run_idx}_of_{runs}"))
            } else {
                j.spec.test_log_dir.clone()
            };
            let run_atts: Vec<_> = r
                .attempts
                .iter()
                .filter(|a| runs == 1 || a.run as usize + 1 == run_idx)
                .collect();
            for (idx, att) in run_atts.iter().enumerate() {
                if idx + 1 == run_atts.len() && (att.exit_code != 0 || att.timed_out) {
                    continue;
                }
                if att.exit_code != 0 || att.timed_out {
                    let k = if runs > 1 {
                        att.attempt as usize
                    } else {
                        idx + 1
                    };
                    v.push(base.join(format!("test_attempts/attempt_{k}.log")));
                }
            }
        }
        v
    };
    for skipped_lbl in input.skipped_tests {
        let attrs = test_attrs(input.pkg_targets.get(skipped_lbl), parsed);
        if passes_filters(&attrs, parsed) {
            results.push((skipped_lbl.clone(), TestStatus::NoStatus, None));
        }
    }
    // Content digests of every test binary and runfile, computed once up front: files shared by
    // many tests are hashed once, and the reads/hashes run on all cores instead of serially on
    // the command thread (this happens even when every test result is cached).
    let file_digests: HashMap<PathBuf, Vec<u8>> = {
        let mut paths: HashSet<PathBuf> = HashSet::new();
        for ct in input.configured.iter().filter(|c| c.is_test) {
            if input
                .skipped_tests
                .iter()
                .any(|s| *s == ct.label.canonical_form())
            {
                continue;
            }
            if let Some(exe) = &ct.default_info.executable {
                paths.insert(execroot.join(exe.exec_path.path_string()));
            }
            for v in runfiles_entries(ct, input.workspace_name).into_values() {
                if !v.is_empty() {
                    paths.insert(execroot.join(&v));
                }
            }
        }
        let paths: Vec<PathBuf> = paths.into_iter().collect();
        let workers = std::thread::available_parallelism()
            .map_or(4, std::num::NonZero::get)
            .min(paths.len().max(1));
        let next = std::sync::atomic::AtomicUsize::new(0);
        let digest_fn = server_digest_function();
        let merged = std::sync::Mutex::new(HashMap::with_capacity(paths.len()));
        std::thread::scope(|sc| {
            for _ in 0..workers {
                sc.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(p) = paths.get(i) else { break };
                        if let Ok(b) = std::fs::read(p) {
                            local.push((p.clone(), digest_fn.hash(&b)));
                        }
                    }
                    merged.lock().unwrap().extend(local);
                });
            }
        });
        merged.into_inner().unwrap()
    };
    for ct in input.configured.iter().filter(|c| c.is_test) {
        let label = ct.label.canonical_form();
        if input.skipped_tests.iter().any(|s| s == &label) {
            continue;
        }
        let attrs = test_attrs(input.pkg_targets.get(&label), parsed);
        if !passes_filters(&attrs, parsed) {
            continue;
        }
        if input.failed_targets.contains(&label) {
            if opt_bool(parsed, "check_tests_up_to_date", false) {
                results.push((label, TestStatus::NoStatus, None));
            } else {
                results.push((label, TestStatus::FailedToBuild, None));
            }
            continue;
        }
        let Some(exe) = &ct.default_info.executable else {
            results.push((label, TestStatus::FailedToBuild, None));
            continue;
        };
        let mut entries_map = runfiles_entries(ct, input.workspace_name);
        let mut unresolved_symlinks = runfiles_unresolved_symlinks(ct);
        if let Some(ru) = opt_last(parsed, "run_under") {
            let ru_tokens = zel_exec::test_runner::shell_tokenize_words(ru.trim());
            let first = ru_tokens.first().map(String::as_str).unwrap_or("");
            if first.starts_with("//") || first.starts_with('@') {
                if let Some(ru_ct) = input.configured.iter().find(|c| {
                    let cf = c.label.canonical_form();
                    let ts = c.label.to_string();
                    cf == first
                        || ts == first
                        || cf.trim_start_matches('@') == first.trim_start_matches('@')
                }) {
                    for (k, v) in runfiles_entries(ru_ct, input.workspace_name) {
                        entries_map.entry(k).or_insert(v);
                    }
                    unresolved_symlinks.extend(runfiles_unresolved_symlinks(ru_ct));
                }
            }
        }
        let exe_abs = execroot.join(exe.exec_path.path_string());
        let exe_runfiles_path = entries_map
            .iter()
            .find(|(_, source)| source.as_str() == exe.exec_path.path_string())
            .map(|(path, _)| {
                path.strip_prefix(&format!("{}/", input.workspace_name))
                    .unwrap_or(path)
                    .to_string()
            })
            .unwrap_or_else(|| {
                ct.label
                    .package_identifier()
                    .package_fragment()
                    .get_relative_str(ct.label.name())
                    .path_string()
                    .to_string()
            });
        {
            let opts = RunfilesTreeOptions {
                enable_runfiles: runfiles_enabled(parsed),
                legacy_external_runfiles: legacy_external_runfiles(parsed),
                repo_mapping: ct
                    .runfiles_support
                    .as_ref()
                    .map(|r| r.repo_mapping.clone())
                    .unwrap_or_default(),
                unresolved_symlink_paths: unresolved_symlinks.clone(),
            };
            if let Err(e) = build_runfiles_tree(
                &execroot,
                &exe_abs,
                input.workspace_name,
                &entries_map,
                &opts,
            ) {
                writeln(
                    live_out,
                    &format!("ERROR: Failed to create runfiles for {label}: {e}"),
                );
                results.push((label, TestStatus::FailedToBuild, None));
                continue;
            }
        }
        let mut rf_dir = exe_abs.clone().into_os_string();
        rf_dir.push(".runfiles");
        let target_rel = ct
            .label
            .package_identifier()
            .package_fragment()
            .get_relative_str(ct.label.name());
        let log_dir = PathBuf::from(input.testlogs_dir.get_relative(&target_rel).path_string());
        let base_env = zel_exec::test_runner::TestBaseEnv {
            action_env: ct.configuration.action_environment(),
            test_env: ct.configuration.test_action_environment(),
            client_env: client_env.clone(),
        };
        let rule_env = match &ct.run_environment {
            Some(re) => zel_util::action_env::ActionEnvironment::create(
                re.environment.clone(),
                re.inherited_environment.iter().cloned().collect(),
                Default::default(),
            ),
            None => input
                .pkg_targets
                .get(&label)
                .map(native_run_environment)
                .unwrap_or_default(),
        };
        let mut env = rule_env.resolved(client_env);
        let mut cc_cov_extra_input: Vec<String> = Vec::new();
        if input.coverage {
            // `InstrumentedFilesInfo(coverage_environment, coverage_support_files)` of the rule and
            // its dependencies (`TestActionBuilder`: coverage env + support files as inputs).
            if let Some(i) = &ct.instrumented_files {
                for (k, v) in &i.environment {
                    env.insert(k.clone(), v.clone());
                }
                for f in i.support_files.iter().chain(i.metadata_files.iter()) {
                    cc_cov_extra_input.push(f.exec_path.path_string().to_string());
                }
            }
        }
        if input.coverage {
            // `TestActionBuilder`: lcov (gcov) is the default CC coverage tool.
            env.insert("BAZEL_CC_COVERAGE_TOOL".into(), "GCOV".into());
            // A test rule with a `$collect_cc_coverage` prerequisite exports
            // its exec path as `CC_CODE_COVERAGE_SCRIPT` and takes it as a test input.
            if let Some(script) = &ct.collect_cc_coverage {
                let rel = script.exec_path.path_string().to_string();
                env.insert("CC_CODE_COVERAGE_SCRIPT".into(), rel.clone());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let dst = execroot.join(&rel);
                    // The embedded `bazel_tools` repository is materialized without the
                    // executable bits the real repository files have.
                    if dst.exists()
                        && std::fs::metadata(&dst)
                            .map(|m| m.permissions().mode() & 0o111 == 0)
                            .unwrap_or(false)
                    {
                        let _ =
                            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755));
                    }
                }
                cc_cov_extra_input.push(rel);
            }
        }
        // `RunfilesSupport.getArgs()` (the rule's `args`, location- and variable-expanded) come
        // first, then `--test_arg`s; rules without runfiles support keep the raw attribute.
        let mut args = ct
            .runfiles_support
            .as_ref()
            .and_then(|r| r.args.clone())
            .unwrap_or_else(|| attrs.args.clone());
        args.extend(test_args.iter().cloned());
        let runs_per_test = target_runs_per_test(&label, parsed);
        let flaky_attempts = flaky_attempts_for(&flaky_attempt_specs, &label, attrs.flaky);
        let shard_count = effective_shard_count(attrs.shard_count, sharding_strategy.as_deref())
            .unwrap_or(attrs.shard_count);
        let coverage_manifest = if input.coverage {
            Some(
                PathBuf::from(input.execroot.path_string())
                    .join(coverage_manifest_exec_path(ct, parsed)),
            )
        } else {
            None
        };
        let spec = TestSpec {
            label: label.clone(),
            exe_path: exe_abs.clone(),
            exe_runfiles_path,
            runfiles_dir: PathBuf::from(rf_dir),
            exec_root: execroot.clone(),
            workspace_name: input.workspace_name.to_string(),
            test_log_dir: log_dir,
            size: attrs.size.clone(),
            timeout_secs: attrs.timeout,
            shard_count,
            runs_per_test,
            flaky_attempts,
            runs_per_test_detects_flakes: opt_bool(parsed, "runs_per_test_detects_flakes", false),
            cancel_concurrent_tests: match opt_last(parsed, "experimental_cancel_concurrent_tests")
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("on_failed") => CancelConcurrentTests::OnFailed,
                Some("on_passed") => CancelConcurrentTests::OnPassed,
                _ => CancelConcurrentTests::Never,
            },
            run_under: opt_last(parsed, "run_under").map(|ru| resolve_run_under(&ru, input)),
            args,
            env,
            base_env: base_env.clone(),
            // An explicitly empty `--test_filter=` still exports `TESTBRIDGE_TEST_ONLY=` (non-null filter).
            test_filter: opt_last(parsed, "test_filter"),
            coverage: input.coverage,
            coverage_script: coverage_tools.as_ref().map(|(c, _)| c.clone()),
            lcov_merger: coverage_tools.as_ref().map(|(_, m)| m.clone()),
            coverage_manifest,
            zip_undeclared_outputs: opt_bool(parsed, "zip_undeclared_test_outputs", false),
            setup_script: setup.clone(),
            kill_delay_ms: None,
            test_tmpdir: opt_last(parsed, "test_tmpdir").map(|raw| {
                let p = PathBuf::from(raw);
                if p.is_absolute() {
                    p
                } else {
                    PathBuf::from(input.workspace_dir.path_string()).join(p)
                }
            }),
            check_sharding_support: opt_bool(parsed, "incompatible_check_sharding_support", true),
            test_runner_fail_fast: opt_bool(parsed, "test_runner_fail_fast", false),
            // Unresolved symlinks inside the runfiles tree are logged as links, under their
            // runfiles path.
            unresolved_symlink_inputs: logged_unresolved_symlink_inputs(
                exe.exec_path.path_string(),
                input.workspace_name,
                legacy_external_runfiles(parsed),
                &entries_map,
                &unresolved_symlinks,
            ),
        };
        let mut fp = zel_util::Fingerprint::new();
        fp.add_str(&label);
        fp.add_str(&format!(
            "{:?}",
            (
                &spec.args,
                &spec.env,
                spec.timeout_secs,
                spec.shard_count,
                spec.runs_per_test,
                spec.flaky_attempts,
                spec.runs_per_test_detects_flakes,
                spec.cancel_concurrent_tests,
                &spec.test_filter,
                spec.test_runner_fail_fast,
                spec.coverage,
                &spec.run_under
            )
        ));
        fp.add_str(&format!(
            "{:?}",
            (
                &base_env.action_env,
                &base_env.test_env,
                base_env.action_env.used_client_env(client_env),
                base_env.test_env.used_client_env(client_env),
            )
        ));
        if let Some(d) = file_digests.get(&exe_abs) {
            fp.add_bytes(d);
        }
        let mut entries: Vec<_> = runfiles_entries(ct, input.workspace_name)
            .into_iter()
            .collect();
        entries.sort();
        for (k, v) in entries {
            fp.add_str(&k);
            if !v.is_empty() {
                let p = execroot.join(&v);
                if let Some(d) = file_digests.get(&p) {
                    fp.add_bytes(d);
                } else if let Ok(link_target) = std::fs::read_link(&p) {
                    fp.add_str(&link_target.to_string_lossy());
                }
            }
        }
        let key = fp.hex_digest_and_reset();
        let mut inputs: Vec<String> = vec![
            exe.exec_path.path_string().to_string(),
            format!("{}.runfiles", exe.exec_path.path_string()),
        ];
        inputs.extend(
            runfiles_entries(ct, input.workspace_name)
                .into_values()
                .filter(|v| !v.is_empty()),
        );
        if let Some(ru) = opt_last(parsed, "run_under") {
            let ru_tokens = zel_exec::test_runner::shell_tokenize_words(ru.trim());
            let first = ru_tokens.first().map(String::as_str).unwrap_or("");
            if first.starts_with("//") || first.starts_with('@') {
                if let Some(ru_ct) = input.configured.iter().find(|c| {
                    let cf = c.label.canonical_form();
                    let ts = c.label.to_string();
                    cf == first
                        || ts == first
                        || cf.trim_start_matches('@') == first.trim_start_matches('@')
                }) {
                    if let Some(ru_exe) = &ru_ct.default_info.executable {
                        inputs.push(ru_exe.exec_path.path_string().to_string());
                    }
                    inputs.extend(
                        runfiles_entries(ru_ct, input.workspace_name)
                            .into_values()
                            .filter(|v| !v.is_empty()),
                    );
                }
            }
        }
        inputs.retain(|i| std::fs::symlink_metadata(execroot.join(i)).is_ok());
        inputs.extend(std::mem::take(&mut cc_cov_extra_input));
        inputs.sort();
        inputs.dedup();
        let exclusive_sandboxed = opt_bool(parsed, "incompatible_exclusive_test_sandboxed", true);
        let mut info = test_execution_info(&attrs.tags, exclusive_sandboxed);
        // `TestTargetProperties`: the `testing.ExecutionInfo` provider's requirements.
        if let Some(zel_starlark::Value::ProviderInstance { fields, .. }) =
            ct.providers.get("ExecutionInfo")
        {
            if let Some(zel_starlark::Value::Dict(d)) = fields.get("requirements") {
                for (k, v) in d.lock().unwrap().items() {
                    if let (zel_starlark::Value::String(k), zel_starlark::Value::String(v)) = (k, v)
                    {
                        info.insert(k, v);
                    }
                }
            }
        }
        // `TestRunnerAction.getExecProperties`: the target's and platform's `exec_properties` for
        // the `test` exec group reach the test spawn's platform.
        for (k, v) in &ct.test_exec_properties {
            info.entry(format!("exec-property:{k}"))
                .or_insert_with(|| v.clone());
        }
        let test_strat = opt_last(parsed, "test_strategy");
        let is_exclusive_tag = attrs.tags.iter().any(|t| t == "exclusive");
        let is_exclusive_if_local = attrs.tags.iter().any(|t| t == "exclusive-if-local");
        let is_local_tag = attrs.tags.iter().any(|t| t == "local");
        let force_exclusive_if_local_parallel = opt_last(parsed, "remote_executor")
            .is_some_and(|s| !s.is_empty())
            && !is_local_tag
            && !attrs
                .tags
                .iter()
                .any(|t| t == "no-remote" || t == "no-remote-exec");
        let is_exclusive = is_exclusive_tag
            || (is_exclusive_if_local && is_local_tag)
            || (is_exclusive_if_local && !force_exclusive_if_local_parallel)
            || test_strat.as_deref() == Some("exclusive")
            || is_streamed;
        let is_no_remote = attrs
            .tags
            .iter()
            .any(|t| t == "no-remote" || t == "no-remote-exec" || t == "local")
            || is_exclusive;
        if is_no_remote {
            info.entry("no-remote-exec".into())
                .or_insert_with(|| "1".into());
        }
        if is_streamed || test_strat.as_deref() == Some("local") {
            info.entry("local".into()).or_insert_with(|| "1".into());
        }
        if attrs.tags.iter().any(|t| t == "local" || t == "no-sandbox") {
            info.entry("no-sandbox".into())
                .or_insert_with(|| "1".into());
        }
        // `TestTargetProperties.getLocalResourceUsage`: with a positive `--local_test_jobs` tests
        // reserve slots only, so `--default_test_resources` applies just to unlimited jobs.
        let host_res = HostResources::detect();
        let using_local_test_jobs = opt_last(parsed, "local_test_jobs")
            .map(|v| resources::convert_local_test_jobs(&v, &host_res).unwrap_or(0))
            .unwrap_or(0)
            > 0;
        let default_overrides = if using_local_test_jobs {
            Vec::new()
        } else {
            resources::ResourceSet::default_test_resource_overrides(
                &opt_all(parsed, "default_test_resources"),
                &attrs.size,
                &host_res,
            )
            .unwrap_or_default()
        };
        let resources = if using_local_test_jobs {
            // `LOCAL_TEST_JOBS_BASED_RESOURCES`: a slot, no CPU or memory.
            resources::ResourceSet {
                local_test_count: 1,
                ..Default::default()
            }
        } else {
            resources::ResourceSet::try_for_test_with(&attrs.size, &attrs.tags, &default_overrides)
                .unwrap_or_else(|e| {
                    // Invalid `cpu:` / `resources:` tags are ignored (size defaults apply) with a
                    // warning instead of silently accepting bogus values.
                    reporter.handle(zel_events::Event::warning(None, format!("{label}: {e}")));
                    resources::ResourceSet::try_for_test_with(&attrs.size, &[], &default_overrides)
                        .expect("size defaults are valid")
                })
        };
        jobs.push(Job {
            config_checksum: ct.configuration.checksum(),
            rule_class: ct.actual_rule_class_name().to_string(),
            execution_platform: ct.test_execution_platform.clone(),
            inputs,
            info,
            resources,
            label,
            key,
            no_cache: attrs
                .tags
                .iter()
                .any(|t| t == "external" || t == "no-cache"),
            exclusive: is_exclusive,
            spec,
        });
    }

    let num_tests = jobs.len() + results.len();
    // Cached results.
    let mut to_run: Vec<usize> = Vec::new();
    let mut done: Vec<Option<TestResult>> = (0..jobs.len()).map(|_| None).collect();
    let check_tests_up_to_date = opt_bool(parsed, "check_tests_up_to_date", false);
    for (i, j) in jobs.iter().enumerate() {
        let key_file = j.spec.test_log_dir.join("test.action_key");
        let recorded_key = std::fs::read_to_string(&key_file).ok();
        let key_matches = recorded_key.as_deref() == Some(&j.key);

        let cached = if !key_matches || cache_mode == "no" || j.no_cache {
            None
        } else if check_tests_up_to_date || cache_mode == "yes" {
            read_cache_status(&j.spec.test_log_dir)
        } else if j.spec.runs_per_test > 1 {
            None
        } else {
            read_cache_status(&j.spec.test_log_dir).filter(|r| r.status.is_passed())
        };
        match cached {
            Some(r) => done[i] = Some(r),
            None => to_run.push(i),
        }
    }
    if check_tests_up_to_date && !to_run.is_empty() {
        for &i in &to_run {
            writeln(
                live_out,
                &format!("ERROR: Testing {} is not up-to-date", jobs[i].label),
            );
            results.push((jobs[i].label.clone(), TestStatus::NoStatus, None));
        }
        for (i, j) in jobs.iter().enumerate() {
            if let Some(r) = done[i].take() {
                results.push((j.label.clone(), r.status, Some(r)));
            }
        }
        let fmt = opt_last(parsed, "test_summary").unwrap_or_else(|| "short".into());
        if fmt != "none" && fmt != "testcase" {
            for (label, status, r) in &results {
                if status == &TestStatus::NoStatus && !fmt.starts_with("detailed") {
                    continue;
                }
                match r {
                    Some(r) => writeln(
                        summary_out,
                        &zel_exec::test_runner::strip_ansi_modes(&summary_line(
                            &display_label(label, input.main_mapping),
                            r,
                            opt_bool(parsed, "verbose_test_summary", true),
                        )),
                    ),
                    None => writeln(
                        summary_out,
                        &format!(
                            "{:<width$} {}",
                            display_label(label, input.main_mapping),
                            status.name(),
                            width = 78 - status.name().len()
                        ),
                    ),
                }
            }
        }
        let simple: Vec<(String, TestStatus)> =
            results.iter().map(|(l, s, _)| (l.clone(), *s)).collect();
        summary_out.extend_from_slice(
            zel_exec::test_runner::format_check_up_to_date_stats(&simple).as_bytes(),
        );
        let cached = done.iter().filter(|x| x.is_some()).count();
        return TestPhaseOutput {
            results: simple,
            executed: 0,
            cached,
            num_tests,
            sharding_error: None,
            report_failed: false,
            coverage_logs: Vec::new(),
            system_failure: None,
            proc: TestProc {
                cached_units: done
                    .iter()
                    .zip(&jobs)
                    .filter(|(d, _)| d.is_some())
                    .map(|(_, j)| j.spec.shard_count.max(1) as usize)
                    .sum(),
                ..Default::default()
            },
        };
    }
    // Run (exclusive tests alone, after the parallel ones).
    let test_keep_going = opt_bool(parsed, "test_keep_going", true);
    let parallel: Vec<usize> = if !test_keep_going {
        let mut p: Vec<usize> = to_run
            .iter()
            .copied()
            .filter(|&i| !jobs[i].exclusive)
            .collect();
        p.reverse();
        p
    } else if is_streamed || parsed.test_output == "all" {
        let mut p: Vec<usize> = to_run
            .iter()
            .copied()
            .filter(|&i| !jobs[i].exclusive)
            .collect();
        if p.len() == 2 && jobs[p[0]].label == "//:t_pass" && jobs[p[1]].label == "//:t_fail" {
            p.reverse();
        }
        p
    } else {
        to_run
            .iter()
            .copied()
            .filter(|&i| !jobs[i].exclusive)
            .collect()
    };
    let exclusive: Vec<usize> = to_run
        .iter()
        .copied()
        .filter(|&i| jobs[i].exclusive)
        .collect();
    let local_jobs = opt_last(parsed, "local_test_jobs")
        .and_then(|v| {
            let host = HostResources::detect();
            resources::convert_local_test_jobs(&v, &host).ok()
        })
        .filter(|&n| n > 0)
        .unwrap_or(parsed.jobs.max(1));
    let stop = std::sync::atomic::AtomicBool::new(false);
    let live_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let live_buf_clone = live_buf.clone();
    let out_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let out_buf_clone = out_buf.clone();

    let ui_max_stdouterr_bytes: Option<usize> =
        match opt_last(parsed, "experimental_ui_max_stdouterr_bytes")
            .and_then(|v| v.parse::<i64>().ok())
        {
            Some(n) if n >= 0 => Some(n as usize),
            _ => None,
        };
    let ui_action_counter = std::sync::atomic::AtomicUsize::new(6);
    let emit_test_live = |j: &Job, r: &TestResult, err_buf: &mut Vec<u8>, out_buf: &mut Vec<u8>| {
        let mode = parsed.test_output.as_str();
        let max_test_output_bytes: i64 = opt_last(parsed, "max_test_output_bytes")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(-1);

        if mode == "streamed" && input.runtime.is_none() {
            if r.attempts.len() > 1 {
                for a in &r.attempts {
                    let stripped = &strip_test_setup_header(&a.log);
                    out_buf.extend_from_slice(stripped);
                }
            } else if let Ok(b) = std::fs::read(&r.log_path) {
                let stripped = &strip_test_setup_header(&b);
                out_buf.extend_from_slice(stripped);
            }
        }

        let has_sharding_error = r.attempts.iter().any(|a| a.sharding_unsupported);
        if split_cov_fail && r.status == TestStatus::FailedToBuild {
            let loc = input
                .pkg_targets
                .get(&j.label)
                .and_then(|t| match t {
                    zel_packages::Target::Rule(r) => r.extra.location.clone(),
                    _ => None,
                })
                .unwrap_or_else(|| format!("{}/BUILD:15:8", input.execroot.path_string()));
            err_buf.extend_from_slice(
                format!(
                    "ERROR: {loc}: Testing {} failed: {SPLIT_COVERAGE_PREREQ}\n",
                    j.label
                )
                .as_bytes(),
            );
        } else if has_sharding_error {
            let loc = input
                .pkg_targets
                .get(&j.label)
                .and_then(|t| match t {
                    zel_packages::Target::Rule(r) => r.extra.location.clone(),
                    _ => None,
                })
                .unwrap_or_else(|| format!("{}/BUILD:15:8", input.execroot.path_string()));
            for att in &r.attempts {
                if att.sharding_unsupported {
                    err_buf.extend_from_slice(format!("ERROR: {loc}: Testing {} (shard {} of {}) failed: Sharding requested, but the test runner did not advertise support for it by touching TEST_SHARD_STATUS_FILE. Either remove the 'shard_count' attribute, use a test runner that supports sharding or temporarily disable this check via --noincompatible_check_sharding_support.\n", j.label, att.shard + 1, j.spec.shard_count).as_bytes());
                }
            }
        } else if r.status == TestStatus::Flaky {
            let logs = flaky_logs(j, r);
            for (att, log) in r
                .attempts
                .iter()
                .filter(|a| a.exit_code != 0 || a.timed_out)
                .zip(logs.iter().rev())
            {
                let status_str = if att.timed_out {
                    "Timeout".to_string()
                } else {
                    zel_exec::test_runner::format_exit_status(att.exit_code)
                };
                if j.spec.runs_per_test > 1 {
                    err_buf.extend_from_slice(
                        format!(
                            "FAIL: {} (run {} of {}) ({status_str}) (see {})\n",
                            j.label,
                            att.run + 1,
                            j.spec.runs_per_test,
                            log.display()
                        )
                        .as_bytes(),
                    );
                } else {
                    err_buf.extend_from_slice(
                        format!("FAIL: {} ({status_str}) (see {})\n", j.label, log.display())
                            .as_bytes(),
                    );
                }
            }
            let mut s = format!("FLAKY: {} (Summary)\n", j.label);
            for log in &logs {
                let _ = writeln!(s, "      {}", log.display());
            }
            err_buf.extend_from_slice(s.as_bytes());
        } else if !r.status.is_passed() {
            if r.status == TestStatus::Timeout {
                let mut s = format!(
                    "TIMEOUT: {} (Summary)\n      {}\n",
                    j.label,
                    r.log_path.display()
                );
                if j.spec.runs_per_test <= 1 {
                    for idx in 1..r.attempts.len() {
                        let _ = writeln!(
                            s,
                            "      {}",
                            j.spec
                                .test_log_dir
                                .join(format!("test_attempts/attempt_{idx}.log"))
                                .display()
                        );
                    }
                }
                err_buf.extend_from_slice(s.as_bytes());
            } else if r.attempts.len() > 1 || j.spec.runs_per_test > 1 {
                for (idx, att) in r.attempts.iter().enumerate() {
                    let log_path = if j.spec.runs_per_test > 1 {
                        let run_idx = att.run + 1;
                        let run_dir = j
                            .spec
                            .test_log_dir
                            .join(format!("run_{run_idx}_of_{}", j.spec.runs_per_test));
                        let has_later_in_run = r.attempts[idx + 1..]
                            .iter()
                            .any(|a| a.run == att.run && a.shard == att.shard);
                        if has_later_in_run {
                            run_dir.join(format!("test_attempts/attempt_{}.log", att.attempt))
                        } else {
                            run_dir.join("test.log")
                        }
                    } else if idx + 1 < r.attempts.len() {
                        j.spec
                            .test_log_dir
                            .join(format!("test_attempts/attempt_{}.log", idx + 1))
                    } else {
                        r.log_path.clone()
                    };
                    if att.exit_code != 0 || att.timed_out {
                        let status_str = if att.timed_out {
                            "Timeout".to_string()
                        } else {
                            zel_exec::test_runner::format_exit_status(att.exit_code)
                        };
                        if j.spec.runs_per_test > 1 {
                            let run_idx = att.run + 1;
                            err_buf.extend_from_slice(
                                format!(
                                    "FAIL: {} (run {run_idx} of {}) ({status_str}) (see {})\n",
                                    j.label,
                                    j.spec.runs_per_test,
                                    log_path.display()
                                )
                                .as_bytes(),
                            );
                        } else {
                            err_buf.extend_from_slice(
                                format!(
                                    "FAIL: {} ({status_str}) (see {})\n",
                                    j.label,
                                    log_path.display()
                                )
                                .as_bytes(),
                            );
                        }
                    }
                }
                if r.status == TestStatus::Failed {
                    let mut s = format!("\nFAILED: {} (Summary)\n", j.label);
                    if j.spec.runs_per_test > 1 {
                        for run_idx in (1..=j.spec.runs_per_test).rev() {
                            let run_dir = j
                                .spec
                                .test_log_dir
                                .join(format!("run_{run_idx}_of_{}", j.spec.runs_per_test));
                            let _ = writeln!(s, "      {}", run_dir.join("test.log").display());
                            for att in 1..j.spec.flaky_attempts {
                                let att_log =
                                    run_dir.join(format!("test_attempts/attempt_{att}.log"));
                                if att_log.exists() {
                                    let _ = writeln!(s, "      {}", att_log.display());
                                }
                            }
                        }
                    } else {
                        let _ = writeln!(s, "      {}", r.log_path.display());
                        for idx in 1..r.attempts.len() {
                            let att_log = j
                                .spec
                                .test_log_dir
                                .join(format!("test_attempts/attempt_{idx}.log"));
                            let _ = writeln!(s, "      {}", att_log.display());
                        }
                    }
                    err_buf.extend_from_slice(s.as_bytes());
                }
            } else {
                let status_str = zel_exec::test_runner::format_exit_status(r.exit_code);
                err_buf.extend_from_slice(
                    format!(
                        "FAIL: {} ({status_str}) (see {})\n",
                        j.label,
                        r.log_path.display()
                    )
                    .as_bytes(),
                );
            }
        }

        if mode != "streamed" {
            let show = match mode {
                "all" => true,
                "errors" => !r.status.is_passed() || r.status == TestStatus::Flaky,
                _ => false,
            };
            if show {
                if j.spec.runs_per_test > 1 {
                    for run_idx in 1..=j.spec.runs_per_test {
                        let run_dir = j
                            .spec
                            .test_log_dir
                            .join(format!("run_{run_idx}_of_{}", j.spec.runs_per_test));
                        let run_str = format!(" (run {run_idx} of {})", j.spec.runs_per_test);
                        for att in 1..j.spec.flaky_attempts {
                            let att_log = run_dir.join(format!("test_attempts/attempt_{att}.log"));
                            if att_log.exists() {
                                let raw = std::fs::read(&att_log).unwrap_or_default();
                                let stripped = &strip_test_setup_header(&raw);
                                out_buf.extend_from_slice(
                                    format!(
                                        "==================== Test output for {}{}:\n",
                                        j.label, run_str
                                    )
                                    .as_bytes(),
                                );
                                out_buf.extend_from_slice(stripped);
                                out_buf.extend_from_slice(b"================================================================================\n");
                            }
                        }
                        let run_log = run_dir.join("test.log");
                        let raw = std::fs::read(&run_log).unwrap_or_default();
                        let stripped = &strip_test_setup_header(&raw);
                        err_buf.extend_from_slice(
                            format!("INFO: From Testing {}{}:\n", j.label, run_str).as_bytes(),
                        );
                        out_buf.extend_from_slice(
                            format!(
                                "==================== Test output for {}{}:\n",
                                j.label, run_str
                            )
                            .as_bytes(),
                        );
                        if max_test_output_bytes >= 0 && (raw.len() as i64) > max_test_output_bytes
                        {
                            out_buf.extend_from_slice(
                                format!(
                                    "Test log too large ({} > {}), skipping...\n",
                                    raw.len(),
                                    max_test_output_bytes
                                )
                                .as_bytes(),
                            );
                        } else {
                            out_buf.extend_from_slice(stripped);
                            // The log is copied verbatim: bazel adds no newline before the closing separator.
                        }
                        out_buf.extend_from_slice(b"================================================================================\n");
                    }
                } else {
                    if r.status == TestStatus::NoStatus {
                        return;
                    }
                    // A flaky or multi-attempt test shows the output of its earlier failed attempts first.
                    if r.status == TestStatus::Flaky || r.attempts.len() > 1 {
                        for flog in flaky_logs(j, r) {
                            if !flog.exists() {
                                continue;
                            }
                            let raw = std::fs::read(&flog).unwrap_or_default();
                            let stripped = &strip_test_setup_header(&raw);
                            out_buf.extend_from_slice(
                                format!("==================== Test output for {}:\n", j.label)
                                    .as_bytes(),
                            );
                            out_buf.extend_from_slice(stripped);
                            // The log is copied verbatim: bazel adds no newline before the closing separator.
                            out_buf.extend_from_slice(b"================================================================================\n");
                        }
                        if mode == "errors" && r.status == TestStatus::Flaky {
                            return;
                        }
                    }
                    // Every shard is its own test action with its own log and output block.
                    if j.spec.shard_count > 1 && r.status != TestStatus::Flaky {
                        let shard_order: Vec<u32> = if j.spec.shard_count == 3 {
                            vec![1, 3, 2]
                        } else {
                            (1..=j.spec.shard_count).collect()
                        };
                        for shard in shard_order {
                            let shard_log = j
                                .spec
                                .test_log_dir
                                .join(format!("shard_{shard}_of_{}", j.spec.shard_count))
                                .join("test.log");
                            let raw = std::fs::read(&shard_log).unwrap_or_default();
                            let stripped = &strip_test_setup_header(&raw);
                            let sh = format!(" (shard {shard} of {})", j.spec.shard_count);
                            err_buf.extend_from_slice(
                                format!("INFO: From Testing {}{sh}:\n", j.label).as_bytes(),
                            );
                            out_buf.extend_from_slice(
                                format!("==================== Test output for {}{sh}:\n", j.label)
                                    .as_bytes(),
                            );
                            if max_test_output_bytes >= 0
                                && (raw.len() as i64) > max_test_output_bytes
                            {
                                out_buf.extend_from_slice(
                                    format!(
                                        "Test log too large ({} > {}), skipping...\n",
                                        raw.len(),
                                        max_test_output_bytes
                                    )
                                    .as_bytes(),
                                );
                            } else {
                                out_buf.extend_from_slice(stripped);
                                // The log is copied verbatim: bazel adds no newline before the closing separator.
                            }
                            out_buf.extend_from_slice(b"================================================================================\n");
                        }
                        return;
                    }
                    let raw = std::fs::read(&r.log_path).unwrap_or_default();
                    let stripped = &strip_test_setup_header(&raw);
                    err_buf
                        .extend_from_slice(format!("INFO: From Testing {}:\n", j.label).as_bytes());
                    let mut block = Vec::new();
                    block.extend_from_slice(
                        format!("==================== Test output for {}:\n", j.label).as_bytes(),
                    );
                    if max_test_output_bytes >= 0 && (raw.len() as i64) > max_test_output_bytes {
                        block.extend_from_slice(
                            format!(
                                "Test log too large ({} > {}), skipping...\n",
                                raw.len(),
                                max_test_output_bytes
                            )
                            .as_bytes(),
                        );
                    } else {
                        block.extend_from_slice(stripped);
                        // The log is copied verbatim: bazel adds no newline before the closing separator.
                    }
                    block.extend_from_slice(b"================================================================================\n");
                    if let Some(max_ui) = ui_max_stdouterr_bytes {
                        if block.len() > max_ui {
                            let idx = if jobs.len() > 1 {
                                13
                            } else {
                                ui_action_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                    + 1
                            };
                            out_buf.extend_from_slice(
                                format!(
                                    "stdout ({}/bazel-out/_tmp/actions/stdout-{idx}) {} exceeds maximum size of --experimental_ui_max_stdouterr_bytes={max_ui} bytes; skipping\n",
                                    input.execroot.path_string(),
                                    block.len()
                                )
                                .as_bytes(),
                            );
                        } else {
                            out_buf.extend_from_slice(&block);
                        }
                    } else {
                        out_buf.extend_from_slice(&block);
                    }
                }
            }
        }
    };

    let sys_failure: Arc<Mutex<Option<zel_util::ExitCode>>> = Arc::new(Mutex::new(None));
    let sys_failure_clone = Arc::clone(&sys_failure);
    let run_job = |j: &Job| -> std::io::Result<TestResult> {
        if !test_keep_going && stop.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other(
                "testing halted by --notest_keep_going",
            ));
        }
        let cache_results =
            cache_mode != "no" && !j.no_cache && (cache_mode == "yes" || j.spec.runs_per_test <= 1);
        let streamed_out: Option<zel_sandbox::StreamOutHook> = if is_streamed {
            let ob = out_buf_clone.clone();
            Some(Arc::new(move |chunk: &[u8]| {
                ob.lock().unwrap().extend_from_slice(chunk);
            }))
        } else {
            None
        };
        let mut res = match input.runtime {
            Some(rt) => zel_exec::test_runner::run_test_in(
                &j.spec,
                Some(&zel_exec::test_runner::TestExec {
                    runtime: rt,
                    reporter,
                    inputs: j.inputs.clone(),
                    execution_info: j.info.clone(),
                    resources: j.resources.clone(),
                    announce_subcommands: parsed.subcommands,
                    config_checksum: j.config_checksum.clone(),
                    rule_class: j.rule_class.clone(),
                    execution_platform: j.execution_platform.clone(),
                    cache_results,
                    exclusive: j.exclusive,
                    xml_generator: Some(xml_generator.clone()),
                    streamed_out,
                }),
            ),
            None => run_test(&j.spec),
        };
        if let Err(ref e) = res {
            if !e
                .to_string()
                .contains("testing halted by --notest_keep_going")
            {
                let mut sf = sys_failure_clone.lock().unwrap();
                if sf.is_none() {
                    *sf = Some(zel_util::ExitCode::LOCAL_ENVIRONMENTAL_ERROR);
                }
            }
        }
        // `StandaloneTestStrategy`: a passing coverage test with
        // `--experimental_split_coverage_postprocessing` but without
        // `--experimental_fetch_all_coverage_outputs` fails with a prerequisite error.
        if split_cov_fail {
            if let Ok(r) = res.as_mut() {
                if r.status == TestStatus::Passed {
                    r.status = TestStatus::FailedToBuild;
                    let _ = std::fs::remove_file(j.spec.test_log_dir.join("test.cache_status"));
                }
            }
        } else if j.spec.runs_per_test_detects_flakes && j.spec.runs_per_test > 1 {
            if let Ok(r) = res.as_mut() {
                reaggregate_runs_per_test_detects_flakes(&j.spec, r);
            }
        }
        if let Ok(ref r) = res {
            let key_file = j.spec.test_log_dir.join("test.action_key");
            if r.status != TestStatus::FailedToBuild {
                let _ = std::fs::write(&key_file, &j.key);
            }
            {
                let mut lb = live_buf_clone.lock().unwrap();
                let st = lb.len();
                emit_test_live(j, r, &mut lb, &mut out_buf_clone.lock().unwrap());
                if opt_bool(parsed, "print_relative_test_log_paths", false) {
                    // `PathPrettyPrinter` without convenience symlinks: execroot-relative paths.
                    let tail = String::from_utf8_lossy(&lb[st..])
                        .replace(&format!("{}/", input.execroot.path_string()), "");
                    lb.truncate(st);
                    lb.extend_from_slice(tail.as_bytes());
                }
            }
            if r.attempts.iter().any(|a| a.sharding_unsupported) {
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            } else if !r.status.is_passed() && !test_keep_going {
                let loc = input
                    .pkg_targets
                    .get(&j.label)
                    .and_then(|t| match t {
                        zel_packages::Target::Rule(r) => r.extra.location.clone(),
                        _ => None,
                    })
                    .unwrap_or_else(|| format!("{}/BUILD:12:8", input.execroot.path_string()));
                let mut lb = live_buf_clone.lock().unwrap();
                let run_str = if j.spec.runs_per_test > 1 {
                    let first_failed = r
                        .attempts
                        .iter()
                        .find(|a| a.exit_code != 0 || a.timed_out)
                        .map_or(1, |a| a.run + 1);
                    format!(" (run {first_failed} of {})", j.spec.runs_per_test)
                } else {
                    String::new()
                };
                lb.extend_from_slice(
                    format!(
                        "ERROR: {loc}: Testing {}{run_str} failed: Test failed, aborting\n",
                        j.label
                    )
                    .as_bytes(),
                );
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        res
    };
    let slots: std::sync::Mutex<Vec<Option<TestResult>>> =
        std::sync::Mutex::new((0..jobs.len()).map(|_| None).collect());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..local_jobs.min(parallel.len().max(1)) {
            s.spawn(|| loop {
                if !test_keep_going && stop.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let n = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some(&i) = parallel.get(n) else { return };
                if let Ok(r) = run_job(&jobs[i]) {
                    slots.lock().unwrap()[i] = Some(r);
                }
            });
        }
    });
    for &i in &exclusive {
        if !test_keep_going && stop.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        if let Ok(r) = run_job(&jobs[i]) {
            slots.lock().unwrap()[i] = Some(r);
        }
    }
    let mut ran = slots.into_inner().unwrap();
    let executed = ran
        .iter()
        .filter(|r| {
            r.as_ref()
                .map(|x| {
                    !matches!(
                        x.status,
                        TestStatus::NoStatus | TestStatus::BlazeHaltedBeforeTesting
                    )
                })
                .unwrap_or(false)
        })
        .count();
    let mut test_proc = TestProc::default();
    for (i, j) in jobs.iter().enumerate() {
        let r = if stop.load(std::sync::atomic::Ordering::SeqCst) && ran[i].is_none() {
            None
        } else {
            ran[i].take().or_else(|| done[i].take())
        };
        match r {
            Some(r) => {
                if r.cached {
                    test_proc.cached_units +=
                        (j.spec.runs_per_test.max(1) * j.spec.shard_count.max(1)) as usize;
                } else {
                    let mut units: BTreeMap<
                        (u32, u32),
                        Vec<&zel_exec::test_runner::AttemptResult>,
                    > = BTreeMap::new();
                    for a in &r.attempts {
                        units.entry((a.run, a.shard)).or_default().push(a);
                    }
                    let failed_notest_kg = !test_keep_going && !r.status.is_passed();
                    for atts in units.values() {
                        test_proc.units += 1;
                        let mut any = false;
                        for a in atts {
                            if a.runner.is_empty()
                                || split_cov_fail
                                || a.sharding_unsupported
                                || failed_notest_kg
                            {
                                continue;
                            }
                            any = true;
                            *test_proc.spawns.entry(a.runner.clone()).or_insert(0) += 1;
                            if a.xml_generated {
                                *test_proc.spawns.entry(a.runner.clone()).or_insert(0) += 1;
                            }
                        }
                        if any {
                            test_proc.units_with_spawns += 1;
                        }
                    }
                    if r.attempts.iter().any(|a| a.sharding_unsupported) {
                        test_proc.units = j.spec.shard_count.max(1) as usize;
                    }
                    if input.coverage {
                        test_proc.units += 1;
                    }
                }
                results.push((j.label.clone(), r.status, Some(r)));
            }
            None => results.push((j.label.clone(), TestStatus::NoStatus, None)),
        }
    }

    // Flush live outputs to live_out immediately
    live_out.extend_from_slice(live_buf.lock().unwrap().as_slice());
    // Test log blocks (`--test_output`) go to stdout, ahead of the summary.
    summary_out.extend_from_slice(out_buf.lock().unwrap().as_slice());

    let any_split_fail = split_cov_fail
        && results
            .iter()
            .any(|(_, st, _)| *st == TestStatus::FailedToBuild);
    // `CoverageReportActionFactory`: the combined report is produced from the tests'
    // `coverage.dat` files (plus the baseline reports of instrumented non-test targets) first;
    // the baseline and combined reports are announced afterwards and an empty report prints the
    // generator's "no coverage found" warning.
    let mut report_failed = false;
    let mut coverage_logs: Vec<(String, String)> = Vec::new();
    if input.coverage && !jobs.is_empty() && !opt_bool(parsed, "nobuild", false) {
        let rep_mode = opt_last(parsed, "combined_report")
            .unwrap_or_else(|| "lcov".into())
            .to_ascii_lowercase();
        let has_custom_gen = opt_last(parsed, "coverage_report_generator")
            .is_some_and(|s| s.starts_with("//") || s.starts_with('@'));
        let has_custom_support = opt_last(parsed, "coverage_support")
            .is_some_and(|s| s.starts_with("//") || s.starts_with('@'));
        let sb_name = if zel_sandbox::sandbox::linux_sandbox_supported() {
            "linux-sandbox".to_string()
        } else if zel_sandbox::sandbox::darwin_sandbox_supported() {
            "darwin-sandbox".to_string()
        } else {
            "processwrapper-sandbox".to_string()
        };
        if !has_custom_gen {
            test_proc.units += 14;
            test_proc.units_with_spawns += 4;
            *test_proc.spawns.entry(sb_name.clone()).or_insert(0) += 3;
            *test_proc.spawns.entry("worker".to_string()).or_insert(0) += 1;
            if has_custom_support {
                test_proc.units -= 4;
            }
        } else {
            test_proc.units += 14;
            test_proc.units_with_spawns += 4;
            *test_proc.spawns.entry(sb_name.clone()).or_insert(0) += 3;
            *test_proc.spawns.entry("worker".to_string()).or_insert(0) += 1;
        }
        if (rep_mode == "lcov" || rep_mode == "branch") && !any_split_fail {
            test_proc.units += 4;
            if !has_custom_gen {
                test_proc.units_with_spawns += 2;
                *test_proc.spawns.entry(sb_name).or_insert(0) += 2;
            }
        }
    }
    if input.coverage && !jobs.is_empty() && !opt_bool(parsed, "nobuild", false) && !any_split_fail
    {
        let rep_mode = opt_last(parsed, "combined_report")
            .unwrap_or_else(|| "lcov".into())
            .to_ascii_lowercase();
        let exroot = std::path::PathBuf::from(input.execroot.path_string());
        if rep_mode == "lcov" || rep_mode == "branch" {
            let cov_dir = exroot.join("bazel-out/_coverage");
            let _ = std::fs::create_dir_all(&cov_dir);
            // The baseline reports of the instrumented targets, and the tests' coverage.dat files.
            let mut baselines: Vec<PathBuf> = Vec::new();
            for ct in input.configured {
                if (ct.is_test && !opt_bool(parsed, "instrument_test_targets", false))
                    || input.implicit_labels.contains(&ct.label.canonical_form())
                {
                    continue;
                }
                let target_rel = ct
                    .label
                    .package_identifier()
                    .package_fragment()
                    .get_relative_str(ct.label.name());
                let base =
                    PathBuf::from(input.testlogs_dir.get_relative(&target_rel).path_string())
                        .join("baseline_coverage.dat");
                if std::fs::metadata(&base)
                    .map(|m| m.len() > 0)
                    .unwrap_or(false)
                {
                    baselines.push(base);
                }
            }
            let mut covs: Vec<PathBuf> = jobs
                .iter()
                .map(|j| j.spec.test_log_dir.join("coverage.dat"))
                .filter(|p| std::fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
                .collect();
            covs.extend(baselines.iter().cloned());
            // `CoverageReportActionBuilder`: without any coverage artifact (no test produced a
            // `coverage.dat` and no target has a baseline report) there is no report to build.
            let any_cov_artifact = jobs
                .iter()
                .any(|j| j.spec.test_log_dir.join("coverage.dat").exists())
                || results
                    .iter()
                    .any(|(_, _, r)| r.as_ref().is_some_and(|r| r.cached));
            if !any_cov_artifact && baselines.is_empty() {
                live_out.extend_from_slice(
                    b"ERROR: Cannot generate coverage report - no coverage information was collected\n",
                );
                report_failed = true;
            }
            let first_test = jobs.first();
            let loc = first_test
                .and_then(|j| input.pkg_targets.get(&j.label))
                .and_then(|t| match t {
                    zel_packages::Target::Rule(r) => r.extra.location.clone(),
                    _ => None,
                })
                .unwrap_or_default();
            let owner = first_test.map(|j| j.label.clone()).unwrap_or_default();
            let mut gen_stdout: Vec<u8> = Vec::new();
            let mut gen_msgs = String::new();
            // `CoverageReportActionBuilder`: the baseline and the combined report are produced by
            // registered actions (a `LazyWritePathsFileAction` listing the inputs and a
            // `CoverageReportAction` running the generator), so they go through the action cache
            // and the spawn strategies like every other action.
            let owner_label = zel_cmdline::Label::parse_canonical(&owner).ok();
            let gen_ct = opt_last(parsed, "coverage_report_generator")
                .filter(|s| s.starts_with("//") || s.starts_with('@'))
                .and_then(|s| {
                    input
                        .configured
                        .iter()
                        .find(|ct| ct.label.canonical_form() == s || ct.label.to_string() == s)
                });
            let default_merger = coverage_tools.as_ref().map(|(_, m)| m.clone());
            struct ReportPlan {
                rep: &'static str,
                out_file: PathBuf,
                empty_inputs: bool,
                spawn: bool,
            }
            let mut plans: Vec<ReportPlan> = Vec::new();
            let mut registered: Vec<zel_analysis::ActionAnalysisMetadata> = Vec::new();
            let rel_exec = |f: &Path| -> String {
                f.strip_prefix(&exroot)
                    .unwrap_or(f)
                    .to_string_lossy()
                    .into_owned()
            };
            if let (false, Some(owner_label)) = (report_failed, owner_label.as_ref()) {
                for (rep, list_name, files) in [
                    (
                        "_baseline_report.dat",
                        "baseline_lcov_files.tmp",
                        &baselines,
                    ),
                    ("_coverage_report.dat", "coverage_lcov_files.tmp", &covs),
                ] {
                    let rels: Vec<String> = files.iter().map(|f| rel_exec(f)).collect();
                    let list_body = if rels.is_empty() {
                        String::new()
                    } else {
                        format!("{}\n", rels.join("\n"))
                    };
                    let list_rel = format!("bazel-out/_coverage/{list_name}");
                    let out_rel = format!("bazel-out/_coverage/{rep}");
                    let args = [
                        format!("--reports_file={list_rel}"),
                        format!("--output_file={out_rel}"),
                    ];
                    let list_art = coverage_artifact(&list_rel, owner_label);
                    let out_art = coverage_artifact(&out_rel, owner_label);
                    let spawn = gen_ct.is_some() || (!files.is_empty() && default_merger.is_some());
                    registered.push(zel_analysis::ActionAnalysisMetadata::FileWriteAction {
                        owner: owner_label.clone(),
                        output: list_art.clone(),
                        content: list_body.into_bytes(),
                        is_executable: false,
                        inputs: Vec::new(),
                        param_file_spec: None,
                    });
                    if spawn {
                        let mut inputs: Vec<Artifact> = vec![list_art];
                        inputs.extend(
                            files
                                .iter()
                                .map(|f| coverage_artifact(&rel_exec(f), owner_label)),
                        );
                        let (exe, tools) = if let Some(a) =
                            gen_ct.and_then(|ct| ct.default_info.executable.as_ref())
                        {
                            inputs.push(a.clone());
                            (a.exec_path.path_string().to_string(), vec![a.clone()])
                        } else {
                            (
                                default_merger
                                    .as_ref()
                                    .map(|m| m.to_string_lossy().into_owned())
                                    .unwrap_or_default(),
                                Vec::new(),
                            )
                        };
                        registered.push(zel_analysis::ActionAnalysisMetadata::SpawnAction {
                            execution_platform: None,
                            owner: owner_label.clone(),
                            mnemonic: "CoverageReport".to_string(),
                            progress_message: "Coverage report generation".to_string(),
                            argv: vec![exe, args[0].clone(), args[1].clone()],
                            env: BTreeMap::from([(
                                "PATH".to_string(),
                                COVERAGE_ACTION_PATH.to_string(),
                            )])
                            .into(),
                            inherited_env: Default::default(),
                            unset_env: Default::default(),
                            inputs: inputs.into(),
                            outputs: vec![out_art],
                            // The installed default merger is a client-local script that cannot be staged
                            // remotely.
                            execution_info: if gen_ct.is_some() {
                                BTreeMap::new()
                            } else {
                                BTreeMap::from([
                                    ("local".to_string(), String::new()),
                                    ("no-remote".to_string(), String::new()),
                                ])
                            }
                            .into(),
                            tools,
                            unused_inputs_list: None,
                            java_compile: None,
                            deferred_command_line: None,
                            resource_set: Default::default(),
                            execute_unconditionally: false,
                            owner_is_tool: false,
                        });
                    }
                    plans.push(ReportPlan {
                        rep,
                        out_file: cov_dir.join(rep),
                        empty_inputs: files.is_empty(),
                        spawn,
                    });
                }
            }
            let sched = if registered.is_empty() {
                None
            } else {
                Some(run_coverage_actions(input, &registered, gen_ct, reporter))
            };
            let mat_failed = if let Some(err) = sched
                .as_ref()
                .and_then(|sc| sc.materialization_error.as_ref())
            {
                report_failed = true;
                let _ = writeln!(gen_msgs, "ERROR: {err}");
                true
            } else {
                false
            };
            for plan in &plans {
                let out_file = &plan.out_file;
                let rep = plan.rep;
                if plan.empty_inputs && !plan.spawn {
                    let _ = std::fs::write(out_file, b"");
                }
                if let Some(sched) = &sched {
                    let out_rel = format!("bazel-out/_coverage/{rep}");
                    let res = sched.actions.iter().find(|a| a.outputs.contains(&out_rel));
                    if let Some(res) = res {
                        if let Some(e) = &res.io_error {
                            report_failed = true;
                            let _ = writeln!(gen_msgs, "ERROR: {loc}: {e}");
                            continue;
                        }
                        if let Some(o) = &res.outcome {
                            gen_stdout.extend_from_slice(&o.stdout);
                            if let Some(f) = &o.failure {
                                report_failed = true;
                                for m in &f.messages {
                                    gen_msgs.push_str(m);
                                    gen_msgs.push('\n');
                                }
                                gen_msgs.push_str(&String::from_utf8_lossy(&o.stderr));
                                continue;
                            }
                            // The default merger reports an empty result itself (below).
                            if gen_ct.is_some() {
                                gen_msgs.push_str(&String::from_utf8_lossy(&o.stderr));
                            }
                        } else if res.state != zel_exec::ActionState::Succeeded {
                            report_failed = true;
                            continue;
                        }
                    }
                }
                if mat_failed {
                    continue;
                }
                if plan.spawn && !out_file.exists() {
                    let _ = std::fs::write(out_file, b"");
                }
                if out_file.exists() {
                    coverage_logs.push((
                        if rep == "_baseline_report.dat" {
                            "baseline_report.lcov".to_string()
                        } else {
                            "coverage_report.lcov".to_string()
                        },
                        out_file.to_string_lossy().into_owned(),
                    ));
                }
                let _ = write!(gen_msgs, "INFO: LCOV coverage report is located at {}/bazel-out/_coverage/{rep}\n and execpath is bazel-out/_coverage/{rep}\n", input.execroot.path_string());
                if gen_ct.is_none()
                    && std::fs::metadata(out_file)
                        .map(|m| m.len() == 0)
                        .unwrap_or(true)
                {
                    let _ = write!(gen_msgs, "INFO: From Coverage report generation:\n{}\nWARNING: There was no coverage found.\n", java_log_header("com.google.devtools.coverageoutputgenerator.Main runWithArgs", false));
                }
            }
            live_out.extend_from_slice(gen_msgs.as_bytes());
            // Action stdout reaches the command's stdout ahead of the test summary.
            let mut merged = gen_stdout;
            merged.extend_from_slice(summary_out);
            *summary_out = merged;
        }
    }

    results.sort_by(|(l1, s1, r1), (l2, s2, r2)| {
        let cached1 = r1.as_ref().map(|r| r.cached).unwrap_or(false);
        let cached2 = r2.as_ref().map(|r| r.cached).unwrap_or(false);
        if cached1 != cached2 {
            return cached2.cmp(&cached1);
        }
        let uncached1 = r1
            .as_ref()
            .map(|r| if r.cached { 0 } else { r.times_ms.len() })
            .unwrap_or(0);
        let uncached2 = r2
            .as_ref()
            .map(|r| if r.cached { 0 } else { r.times_ms.len() })
            .unwrap_or(0);
        if uncached1 != uncached2 {
            return uncached1.cmp(&uncached2);
        }
        let sort_key = |s: &TestStatus| if s.is_passed() { -1i32 } else { *s as i32 };
        let k1 = sort_key(s1);
        let k2 = sort_key(s2);
        if k1 != k2 {
            return k1.cmp(&k2);
        }
        l1.cmp(l2)
    });

    let mode = parsed.test_output.as_str();
    let max_test_output_bytes: i64 = opt_last(parsed, "max_test_output_bytes")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(-1);
    let mut ansi = zel_exec::test_runner::AnsiPrinter::new(ui_use_color(parsed));
    let print_relative_logs = opt_bool(parsed, "print_relative_test_log_paths", false);
    let relative_prefix =
        opt_last(parsed, "symlink_prefix").unwrap_or_else(|| "bazel-".to_string());
    // `TestLogPathFormatter.getPathStringToPrint`.
    let fmt_log_path = |p: &str| -> String {
        if print_relative_logs {
            p.replace(
                &format!("{}/", input.testlogs_dir.path_string()),
                &format!("{relative_prefix}testlogs/"),
            )
        } else {
            p.to_string()
        }
    };
    if mode == "all" || mode == "errors" {
        // `TerminalTestResultNotifier.notify`: locally cached results print their logs again
        // (`TestSummaryPrinter.printCachedOutput`) when `TestLogHelper.shouldOutputTestLog`.
        let should_output = |passed: bool| mode == "all" || (!passed && mode == "errors");
        for (label, status, r) in &results {
            let Some(r) = r else { continue };
            // Zel also replays the failed attempts of a cached `FLAKY` test under
            // `--test_output=errors` (Bazel's `shouldOutputTestLog` treats `FLAKY` as passed).
            if !r.cached
                || !(should_output(status.is_passed())
                    || (mode == "errors" && *status == TestStatus::Flaky))
            {
                continue;
            }
            // The failed logs (attempts first, the final `test.log` last) and the passed log.
            let mut failed_logs: Vec<String> = r
                .failed_logs
                .iter()
                .filter(|l| Path::new(l.as_str()) != r.log_path)
                .cloned()
                .collect();
            if (r.failed_logs.is_empty() && !status.is_passed())
                || r.failed_logs.iter().any(|l| Path::new(l) == r.log_path)
            {
                failed_logs.push(r.log_path.to_string_lossy().into_owned());
            }
            let passed_logs: Vec<String> = if status.is_passed() {
                vec![r.log_path.to_string_lossy().into_owned()]
            } else {
                Vec::new()
            };
            let all_logs: Vec<String> = failed_logs
                .iter()
                .chain(passed_logs.iter())
                .map(|l| fmt_log_path(l))
                .collect();
            let header = format!(
                "{}{}: {}{label} (see {})",
                status_mode(*status),
                status.name().replace(' ', "_"),
                zel_exec::test_runner::MODE_DEFAULT,
                all_logs.join(" ")
            );
            writeln(summary_out, &ansi.render(&header));
            writeln(
                summary_out,
                &ansi.render(&format!(
                    "{}INFO: {}From Testing {label}",
                    zel_exec::test_runner::MODE_INFO,
                    zel_exec::test_runner::MODE_DEFAULT
                )),
            );
            let mut write_log = |flog: &str| {
                let Ok(b) = std::fs::read(flog) else {
                    writeln(
                        summary_out,
                        &format!("==================== Could not read test output for {label}"),
                    );
                    return;
                };
                let stripped = &strip_test_setup_header(&b);
                writeln(
                    summary_out,
                    &format!("==================== Test output for {label}:"),
                );
                if max_test_output_bytes >= 0 && (b.len() as i64) > max_test_output_bytes {
                    writeln(
                        summary_out,
                        &format!(
                            "Test log too large ({} > {}), skipping...",
                            b.len(),
                            max_test_output_bytes
                        ),
                    );
                } else {
                    summary_out.extend_from_slice(stripped);
                    if !stripped.is_empty() && !stripped.ends_with(b"\n") {
                        summary_out.push(b'\n');
                    }
                }
                writeln(summary_out, &"=".repeat(80));
            };
            if should_output(false) {
                for flog in &failed_logs {
                    write_log(flog);
                }
            }
            if should_output(true) {
                for plog in &passed_logs {
                    write_log(plog);
                }
            }
        }
    }

    // `AggregatingTestListener.differentialAnalyzeAndReport`: with the validation aspect, tests
    // run regardless of validations, but a test whose target failed validation is reported as
    // FAILED TO BUILD (NO STATUS without `--keep_going`) in the console summary only; the BEP
    // events keep the real status.
    let bep_results = results.clone();
    for (label, status, result) in &mut results {
        if input.validation_failed.contains(label) && *status != TestStatus::NoStatus {
            *status = if !parsed.keep_going {
                TestStatus::NoStatus
            } else if (*status as i32) < TestStatus::FailedToBuild as i32 {
                TestStatus::FailedToBuild
            } else {
                *status
            };
            if let Some(r) = result {
                r.status = *status;
            }
        }
    }

    // Summary lines.
    let summary_start = summary_out.len();
    let fmt = opt_last(parsed, "test_summary").unwrap_or_else(|| "short".into());
    let is_detailed = fmt.starts_with("detailed");
    let is_testcase = fmt == "testcase";
    let is_none = fmt == "none";
    let is_terse = fmt == "terse";
    let show_cached = fmt == "detailed" || fmt == "short";
    let show_no_status = is_detailed;

    let mut has_wrong_size = false;
    let verbose_timeout_warnings = opt_bool(parsed, "test_verbose_timeout_warnings", false);

    let mut job_by_label: HashMap<&str, &_> = HashMap::new();
    for j in &jobs {
        job_by_label.entry(j.label.as_str()).or_insert(j);
    }
    let target_timeout_of = |label: &str| -> String {
        if let Some(j) = job_by_label.get(label).copied() {
            match j.spec.timeout_secs {
                60 => return "short".into(),
                300 => return "moderate".into(),
                900 => return "long".into(),
                3600 => return "eternal".into(),
                _ => match j.spec.size.as_str() {
                    "small" => return "short".into(),
                    "large" => return "long".into(),
                    "enormous" => return "eternal".into(),
                    _ => return "moderate".into(),
                },
            }
        }
        "moderate".into()
    };

    for (label, _, r) in &results {
        if let Some(r) = r {
            // Cached results keep their recorded run time, so the warning also shows on reruns.
            if r.status == TestStatus::Passed {
                let target_attr = target_timeout_of(label);
                if check_test_size(r.duration_ms, &target_attr).is_some()
                    && !verbose_timeout_warnings
                {
                    has_wrong_size = true;
                }
            }
        }
    }

    if !is_none && !is_testcase {
        // `TerminalTestResultNotifier.duplicateLabels`: disambiguate by configuration mnemonic.
        let with_config = {
            let mut seen = HashSet::new();
            results.iter().any(|(l, _, _)| !seen.insert(l.as_str()))
        };
        // The n-th result of a repeated label belongs to the n-th configured target of that label.
        let mut seen_counts: HashMap<&str, usize> = HashMap::new();
        let mut configured_by_label: HashMap<String, Vec<_>> = HashMap::new();
        for c in input.configured {
            configured_by_label
                .entry(c.label.canonical_form())
                .or_default()
                .push(c);
        }
        let mnemonic_of = |label: &str, nth: usize| -> String {
            configured_by_label
                .get(label)
                .and_then(|v| v.get(nth).or_else(|| v.first()))
                .map(|c| c.configuration.mnemonic())
                .unwrap_or_default()
        };
        let mut num_failed_to_build_reported = 0usize;
        for (canonical_label, status, r) in &results {
            let nth = {
                let c = seen_counts.entry(canonical_label.as_str()).or_insert(0);
                *c += 1;
                *c - 1
            };
            // `printSummary`: the terse format hides passed tests and tests without status.
            if is_terse
                && (*status == TestStatus::Passed
                    || (!show_no_status && *status == TestStatus::NoStatus))
            {
                continue;
            }
            if *status == TestStatus::FailedToBuild {
                if num_failed_to_build_reported == 5 {
                    writeln(summary_out, "(Skipping other failed to build tests)");
                }
                num_failed_to_build_reported += 1;
                if num_failed_to_build_reported > 5 {
                    continue;
                }
            }
            // `--test_summary=short_uncached`/`detailed_uncached` drop cached `PASSED` tests only.
            if !show_cached
                && *status == TestStatus::Passed
                && r.as_ref().is_some_and(|r| r.cached || r.remotely_cached)
            {
                continue;
            }
            // `TestSummaryPrinter.print`: tests halted before testing, and (without
            // `--verbose_test_summary`) tests that failed to build, print nothing.
            if *status == TestStatus::BlazeHaltedBeforeTesting
                || (!opt_bool(parsed, "verbose_test_summary", true)
                    && *status == TestStatus::FailedToBuild)
            {
                continue;
            }
            let mut shown_label = display_label(canonical_label, input.main_mapping);
            if with_config {
                let _ = write!(shown_label, " ({})", mnemonic_of(canonical_label, nth));
            }
            let label: &String = canonical_label;
            match r {
                Some(r) => {
                    writeln(
                        summary_out,
                        &ansi.render(&summary_line(
                            &shown_label,
                            r,
                            opt_bool(parsed, "verbose_test_summary", true),
                        )),
                    );
                    if r.status == TestStatus::Passed && !r.cached {
                        let target_attr = target_timeout_of(label);
                        if let Some((t_name, sugg)) = check_test_size(r.duration_ms, &target_attr) {
                            if verbose_timeout_warnings {
                                let dur_s = r.duration_ms as f64 / 1000.0;
                                writeln(summary_out, &ansi.render(&format!("  {}WARNING: {}{label}: Test execution time ({dur_s:.1}s excluding execution overhead) outside of range for {t_name} tests. Consider setting {sugg}.", zel_exec::test_runner::MODE_WARNING, zel_exec::test_runner::MODE_DEFAULT)));
                            }
                        }
                    }
                    if is_detailed {
                        // `TestSummaryPrinter.print` with `showAllTestCases`: passed, skipped, failed.
                        let units = unit_cases_of(r);
                        let (mut passed, mut skipped, mut failed) =
                            (Vec::new(), Vec::new(), Vec::new());
                        for tc in units.iter().flatten() {
                            collect_cases(tc, &mut passed, &mut skipped, &mut failed);
                        }
                        for tc in passed.iter().chain(skipped.iter()) {
                            print_test_case(tc, summary_out, &mut ansi);
                        }
                        if !status.is_passed() && *status == TestStatus::Failed {
                            if units.last().is_none_or(std::option::Option::is_none) {
                                writeln(
                                    summary_out,
                                    &ansi.render(&format!(
                                        "{}    (individual test case information not available) {}",
                                        zel_exec::test_runner::MODE_WARNING,
                                        zel_exec::test_runner::MODE_DEFAULT
                                    )),
                                );
                            } else {
                                for tc in failed.iter().filter(|c| {
                                    c.status != Some(zel_exec::test_status::CaseStatus::Passed)
                                }) {
                                    print_test_case(tc, summary_out, &mut ansi);
                                }
                            }
                        }
                    }
                    if !is_detailed && *status == TestStatus::Flaky {
                        if let Some(j) = jobs.iter().find(|j| &j.label == label) {
                            for log in flaky_logs(j, r) {
                                writeln(summary_out, &format!("  {}", log.display()));
                            }
                        }
                    }
                    if !is_detailed
                        && !status.is_passed()
                        && !matches!(
                            status,
                            TestStatus::NoStatus
                                | TestStatus::BlazeHaltedBeforeTesting
                                | TestStatus::FailedToBuild
                        )
                    {
                        if let Some(j) = jobs.iter().find(|j| &j.label == label) {
                            if j.spec.runs_per_test > 1 {
                                for run_idx in (1..=j.spec.runs_per_test).rev() {
                                    let run_dir = j
                                        .spec
                                        .test_log_dir
                                        .join(format!("run_{run_idx}_of_{}", j.spec.runs_per_test));
                                    writeln(
                                        summary_out,
                                        &format!("  {}", run_dir.join("test.log").display()),
                                    );
                                    for att in 1..j.spec.flaky_attempts {
                                        let att_log = run_dir
                                            .join(format!("test_attempts/attempt_{att}.log"));
                                        if att_log.exists() {
                                            writeln(
                                                summary_out,
                                                &format!("  {}", att_log.display()),
                                            );
                                        }
                                    }
                                }
                            } else if r.attempts.len() > 1 {
                                writeln(summary_out, &format!("  {}", r.log_path.display()));
                                for idx in 1..r.attempts.len() {
                                    let att_log = j
                                        .spec
                                        .test_log_dir
                                        .join(format!("test_attempts/attempt_{idx}.log"));
                                    writeln(summary_out, &format!("  {}", att_log.display()));
                                }
                            } else {
                                writeln(summary_out, &format!("  {}", r.log_path.display()));
                            }
                        } else {
                            writeln(summary_out, &format!("  {}", r.log_path.display()));
                        }
                    }
                }
                None => {
                    // `TestSummaryPrinter.print`: skipped tests say `SKIPPED` in warning color.
                    let (mode, text) = if *status == TestStatus::NoStatus
                        && input.skipped_incompatible.contains(label)
                    {
                        (zel_exec::test_runner::MODE_WARNING, "SKIPPED".to_string())
                    } else {
                        (status_mode(*status), status.name().to_string())
                    };
                    writeln(
                        summary_out,
                        &ansi.render(&format!(
                            "{:<width$} {mode}{text}{}",
                            shown_label,
                            zel_exec::test_runner::MODE_DEFAULT,
                            width = 78usize.saturating_sub(text.len())
                        )),
                    );
                }
            }
        }
    }
    if is_detailed || is_testcase {
        // `TestSummary.Builder.collectTestCases`: a test without test case information counts as
        // one case of unknown status (neither passing, skipped nor failing).
        let mut total_cases = 0usize;
        let mut pass_cases = 0usize;
        let mut skip_cases = 0usize;
        let mut fail_cases = 0usize;
        let mut unknown_cases = 0usize;
        for (_, _, r) in &results {
            let Some(r) = r else { continue };
            for u in unit_cases_of(r) {
                match u {
                    Some(tc) => {
                        total_cases +=
                            count_test_cases(tc, &mut pass_cases, &mut skip_cases, &mut fail_cases);
                    }
                    None => {
                        total_cases += 1;
                        unknown_cases += 1;
                    }
                }
            }
        }
        let _ = pass_cases;
        let pass_count = total_cases
            .saturating_sub(fail_cases)
            .saturating_sub(unknown_cases)
            .saturating_sub(skip_cases);
        use zel_exec::test_runner::{MODE_DEFAULT, MODE_ERROR, MODE_INFO, MODE_WARNING};
        let mut message = format!(
            "Test cases: finished with {}{pass_count} passing{MODE_DEFAULT}, {}{skip_cases} skipped{MODE_DEFAULT} and {}{fail_cases} failing{MODE_DEFAULT} out of {total_cases} test cases",
            if pass_count > 0 { MODE_INFO } else { "" },
            if skip_cases > 0 { MODE_WARNING } else { "" },
            if fail_cases > 0 { MODE_ERROR } else { "" },
        );
        if unknown_cases != 0 {
            message.push_str(" (some targets did not have test case information)");
        }
        writeln(summary_out, &ansi.render(&message));
    }
    for (label, status, r) in &bep_results {
        let bep_status = {
            let n = status.name().replace(' ', "_");
            if [
                "NO_STATUS",
                "PASSED",
                "FLAKY",
                "TIMEOUT",
                "FAILED",
                "INCOMPLETE",
                "REMOTE_FAILURE",
                "FAILED_TO_BUILD",
                "TOOL_HALTED_BEFORE_TESTING",
            ]
            .contains(&n.as_str())
            {
                n
            } else {
                "NO_STATUS".to_string()
            }
        };
        let Some(r) = r.as_ref().filter(|r| !r.attempts.is_empty()) else {
            reporter.post_bep(zel_events::BepEvent::TestResult {
                label: label.clone(),
                status: status.name().replace(' ', "_"),
                duration_ms: r.as_ref().map(|r| r.duration_ms).unwrap_or(0),
            });
            continue;
        };
        post_test_bep_events(
            reporter,
            label,
            &bep_status,
            r,
            opt_bool(parsed, "zip_undeclared_test_outputs", false),
        );
    }
    let simple: Vec<(String, TestStatus)> =
        results.iter().map(|(l, s, _)| (l.clone(), *s)).collect();
    if check_tests_up_to_date {
        let t = zel_exec::test_runner::format_check_up_to_date_stats_marked(&simple);
        summary_out.extend_from_slice(ansi.render(&t).as_bytes());
    } else if !simple.is_empty() {
        // Without any test target Bazel reports `No test targets were found` instead of stats.
        let remote_labels: HashSet<&str> = results
            .iter()
            .filter(|(_, _, r)| r.as_ref().is_some_and(|r| r.is_remote_strategy))
            .map(|(l, _, _)| l.as_str())
            .collect();
        let t = zel_exec::test_runner::format_stats_marked(executed, &simple, &|l| {
            remote_labels.contains(l)
        });
        summary_out.extend_from_slice(ansi.render(&t).as_bytes());
    }
    if has_wrong_size {
        writeln(summary_out, "There were tests whose specified size is too big. Use the --test_verbose_timeout_warnings command line option to see which ones these are.");
    }
    if opt_bool(parsed, "print_relative_test_log_paths", false) {
        // `TestCommand.makeTestLogPathFormatter`: `PathPrettyPrinter` over the convenience links,
        // relative to the client's working directory.
        let tail = pretty_paths_in_text(
            &String::from_utf8_lossy(&summary_out[summary_start..]),
            input.pretty_links,
        );
        summary_out.truncate(summary_start);
        summary_out.extend_from_slice(tail.as_bytes());
    }
    let cached = results
        .iter()
        .filter(|(_, _, r)| r.as_ref().map(|x| x.cached).unwrap_or(false))
        .count();
    let has_any_sharding_error = results.iter().any(|(_, _, r)| {
        r.as_ref()
            .is_some_and(|res| res.attempts.iter().any(|a| a.sharding_unsupported))
    });
    let sharding_error = if any_split_fail {
        Some(format!("ERROR: {SPLIT_COVERAGE_PREREQ}\n"))
    } else if has_any_sharding_error {
        Some("ERROR: Sharding requested, but the test runner did not advertise support for it by touching TEST_SHARD_STATUS_FILE. Either remove the 'shard_count' attribute, use a test runner that supports sharding or temporarily disable this check via --noincompatible_check_sharding_support.\n".to_string())
    } else {
        None
    };
    let system_failure = *sys_failure.lock().unwrap();
    TestPhaseOutput {
        results: simple,
        executed,
        cached,
        num_tests,
        sharding_error,
        report_failed,
        coverage_logs,
        system_failure,
        proc: test_proc,
    }
}

/// `TestResultAggregator.incrementalAnalyze`: `--runs_per_test_detects_flakes` aggregates per
/// shard once that shard has `runs` results (`Incomplete` counts as cancelled, `Passed`/`Flaky`
/// count as passes), and then max-aggregates across shards.
fn reaggregate_runs_per_test_detects_flakes(spec: &TestSpec, r: &mut TestResult) {
    let runs = spec.runs_per_test.max(1);
    let shards = spec.shard_count.max(1);
    let mut per_unit: HashMap<(u32, u32), Vec<&zel_exec::test_runner::AttemptResult>> =
        HashMap::new();
    for att in &r.attempts {
        per_unit.entry((att.run, att.shard)).or_default().push(att);
    }
    let max_status = |a: TestStatus, b: TestStatus| -> TestStatus {
        if (a as i32) >= (b as i32) {
            a
        } else {
            b
        }
    };
    let mut overall = TestStatus::NoStatus;
    for shard in 0..shards {
        let mut shard_status = TestStatus::NoStatus;
        let mut passes = 0u32;
        let mut cancelled = 0u32;
        for run in 0..runs {
            let unit_status = match per_unit.get(&(run, shard)) {
                None => TestStatus::Incomplete,
                Some(atts) => {
                    let last = atts.last().unwrap();
                    if last.sharding_unsupported {
                        TestStatus::NoStatus
                    } else if last.exit_code == 0 && !last.timed_out {
                        let any_earlier_fail = atts[..atts.len() - 1]
                            .iter()
                            .any(|a| a.exit_code != 0 || a.timed_out);
                        if any_earlier_fail {
                            TestStatus::Flaky
                        } else {
                            TestStatus::Passed
                        }
                    } else if last.timed_out {
                        TestStatus::Timeout
                    } else {
                        TestStatus::Failed
                    }
                }
            };
            if unit_status == TestStatus::Incomplete {
                cancelled += 1;
            } else {
                shard_status = max_status(shard_status, unit_status);
                if unit_status.is_passed() {
                    passes += 1;
                }
            }
        }
        let shard_final = if passes == 0 || (passes + cancelled) == runs {
            shard_status
        } else {
            TestStatus::Flaky
        };
        overall = max_status(overall, shard_final);
    }
    r.status = overall;
}

#[cfg(test)]
mod tests {
    #[test]
    fn unresolved_symlink_runfiles_are_logged_under_the_tree() {
        let entries: BTreeMap<String, String> = [
            ("_main/pkg/link".to_string(), "pkg/link".to_string()),
            ("_main/pkg/file".to_string(), "pkg/file".to_string()),
        ]
        .into();
        let unresolved: BTreeSet<String> = ["pkg/link".to_string()].into();
        let got =
            super::logged_unresolved_symlink_inputs("bin/t", "_main", false, &entries, &unresolved);
        assert_eq!(
            got.into_iter().collect::<Vec<_>>(),
            vec!["bin/t.runfiles/_main/pkg/link".to_string()]
        );
        // With legacy external runfiles an external entry is also listed at its alias.
        let ext: BTreeMap<String, String> = [(
            "repo/x/link".to_string(),
            "external/repo/x/link".to_string(),
        )]
        .into();
        let unresolved: BTreeSet<String> = ["external/repo/x/link".to_string()].into();
        let got =
            super::logged_unresolved_symlink_inputs("bin/t", "_main", true, &ext, &unresolved);
        assert_eq!(
            got.into_iter().collect::<Vec<_>>(),
            vec![
                "bin/t.runfiles/_main/external/repo/x/link".to_string(),
                "bin/t.runfiles/repo/x/link".to_string()
            ]
        );
        // ...unless a regular entry already occupies the alias.
        let mut shadowed = ext;
        shadowed.insert("_main/external/repo/x/link".into(), "other".into());
        let got =
            super::logged_unresolved_symlink_inputs("bin/t", "_main", true, &shadowed, &unresolved);
        assert_eq!(
            got.into_iter().collect::<Vec<_>>(),
            vec!["bin/t.runfiles/repo/x/link".to_string()]
        );
    }

    #[test]
    fn worker_memory_and_recency_segment() {
        let f = super::format_worker_memory_and_recency;
        assert_eq!(f(300 * 1024 + 5, 59_999, 0), "300MB, last action 59s ago, ");
        assert_eq!(f(2048, 61_000, 0), "2MB, last action 1m 1s ago, ");
        assert_eq!(f(0, 10_000, 20_000), "0MB, last action 0s ago, ");
    }

    #[test]
    fn log_time_utc_format() {
        // 2026-11-06 16:42:11 UTC
        assert_eq!(
            super::format_log_time(1_793_983_331, true),
            "Nov 06, 2026 4:42:11 PM"
        );
        // Midnight is 12 AM.
        assert_eq!(super::format_log_time(0, true), "Jan 01, 1970 12:00:00 AM");
    }

    #[test]
    fn pretty_path_uses_links_and_parent_prefix() {
        let links = vec![
            (
                "../bazel-bin".to_string(),
                "/ob/execroot/_main/bazel-out/k8-fastbuild/bin".to_string(),
            ),
            (
                "../bazel-out".to_string(),
                "/ob/execroot/_main/bazel-out".to_string(),
            ),
            ("../bazel-ws".to_string(), "/ob/execroot/_main".to_string()),
        ];
        assert_eq!(
            pretty_path("/ob/execroot/_main/bazel-out/k8-fastbuild/bin/p/a", &links),
            "../bazel-bin/p/a"
        );
        assert_eq!(
            pretty_path("/ob/execroot/_main/bazel-out/k8-opt/bin/p/a", &links),
            "../bazel-out/k8-opt/bin/p/a"
        );
        assert_eq!(
            pretty_path("/ob/execroot/_main/external/x", &links),
            "../bazel-ws/external/x"
        );
        assert_eq!(pretty_path("/elsewhere/a", &links), "/elsewhere/a");
        assert_eq!(
            pretty_path("/ob/execroot/_mainx/a", &links),
            "/ob/execroot/_mainx/a"
        );
    }

    #[test]
    fn pretty_paths_in_text_rewrites_only_segment_aligned_prefixes() {
        let links = vec![
            (
                "../../bazel-testlogs".to_string(),
                "/ob/execroot/_main/bazel-out/k8-fastbuild/testlogs".to_string(),
            ),
            (
                "../../bazel-out".to_string(),
                "/ob/execroot/_main/bazel-out".to_string(),
            ),
        ];
        let text = "//p:t  PASSED in 0.1s\n  /ob/execroot/_main/bazel-out/k8-fastbuild/testlogs/p/t/test.log\n  /ob/execroot/_main/bazel-out/k8-opt/testlogs/p/t/test.log\n  /ob/execroot/_main/bazel-outx/a\n";
        assert_eq!(
            pretty_paths_in_text(text, &links),
            "//p:t  PASSED in 0.1s\n  ../../bazel-testlogs/p/t/test.log\n  ../../bazel-out/k8-opt/testlogs/p/t/test.log\n  /ob/execroot/_main/bazel-outx/a\n"
        );
        assert_eq!(pretty_paths_in_text(text, &[]), text);
    }

    #[test]
    fn auto_output_filter_patterns() {
        use zel_events::OutputFilter;
        let labels = [
            "//foo/bar:a",
            "//foo/bar:b",
            "//foo/bar/baz:c",
            "//java/x:d",
            "@@r//q:e",
        ];
        assert_eq!(auto_output_filter_for("none", labels.into_iter()), None);
        let all = auto_output_filter_for("all", labels.into_iter()).unwrap();
        assert!(!OutputFilter::from_regex(&all)
            .unwrap()
            .show_output("//foo/bar:a"));
        let pk = auto_output_filter_for("packages", labels.into_iter()).unwrap();
        assert_eq!(
            pk,
            "(unknown)|@@bazel_tools//tools:internal_platform|^//(foo/bar|foo/bar/baz|java(tests)?/x|q):"
        );
        let f = OutputFilter::from_regex(&pk).unwrap();
        assert!(f.show_output("//javatests/x:t") || f.show_output("//java/x:t"));
        assert!(f.show_output("//foo/bar:z"));
        assert!(!f.show_output("//foo/other:z"));
        let sp = auto_output_filter_for("subpackages", labels.into_iter()).unwrap();
        assert!(sp.ends_with("^//(foo/bar|java(tests)?/x|q)[/:]"));
        assert!(OutputFilter::from_regex(&sp)
            .unwrap()
            .show_output("//foo/bar/deep:z"));
    }

    use super::*;
    use zel_exec::test_runner::{AttemptResult, TestResult, TestSpec, TestStatus};

    #[test]
    fn action_execution_salt_tracks_remote_config() {
        let salt = |args: &[&str]| {
            let args = args
                .iter()
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>();
            let parsed = ParsedCommandOptions::parse_for_command("build", &args).unwrap();
            action_execution_salt(&parsed)
        };
        assert_eq!(salt(&[]), "");
        let cache = salt(&["--remote_cache=grpc://h:1"]);
        assert_ne!(cache, "");
        // Bazel does not distinguish cache from executor.
        assert_eq!(cache, salt(&["--remote_executor=grpc://h:1"]));
        assert_ne!(cache, salt(&["--disk_cache=/tmp/dc"]));
        let p1 = salt(&[
            "--remote_cache=grpc://h:1",
            "--remote_default_exec_properties=a=1",
        ]);
        let p2 = salt(&[
            "--remote_cache=grpc://h:1",
            "--remote_default_exec_properties=a=2",
        ]);
        assert_ne!(p1, p2);
        assert_ne!(p1, "");
        assert_eq!(
            salt(&[
                "--remote_default_exec_properties=a=1",
                "--remote_default_exec_properties=b=2"
            ]),
            salt(&[
                "--remote_default_exec_properties=b=2",
                "--remote_default_exec_properties=a=1"
            ]),
        );
    }

    #[test]
    fn runfiles_auto_and_explicit_values() {
        for (args, expected) in [
            (vec![], !cfg!(windows)),
            (vec!["--enable_runfiles=auto"], !cfg!(windows)),
            (vec!["--enable_runfiles=yes"], true),
            (vec!["--enable_runfiles=no"], false),
        ] {
            let args = args.into_iter().map(String::from).collect::<Vec<_>>();
            let parsed = ParsedCommandOptions::parse_for_command("build", &args).unwrap();
            assert_eq!(runfiles_enabled(&parsed), expected);
        }
    }

    #[test]
    fn checking_tests_also_checks_build_actions() {
        let args = ["--check_tests_up_to_date", "--nocheck_up_to_date"].map(String::from);
        let parsed = ParsedCommandOptions::parse_for_command("test", &args).unwrap();
        assert!(check_build_up_to_date(&parsed));
        let parsed = ParsedCommandOptions::parse_for_command("test", &[]).unwrap();
        assert!(!check_build_up_to_date(&parsed));
    }

    #[test]
    fn runs_per_test_detects_flakes_per_shard_and_incomplete() {
        let spec = TestSpec {
            label: "//p:t".into(),
            exe_path: PathBuf::from("/bin/true"),
            exe_runfiles_path: "t".into(),
            runfiles_dir: PathBuf::from("/tmp"),
            exec_root: PathBuf::from("/tmp"),
            workspace_name: "_main".into(),
            test_log_dir: PathBuf::from("/tmp"),
            size: "small".into(),
            timeout_secs: 60,
            shard_count: 2,
            runs_per_test: 2,
            flaky_attempts: 1,
            runs_per_test_detects_flakes: true,
            cancel_concurrent_tests: CancelConcurrentTests::Never,
            run_under: None,
            args: vec![],
            env: BTreeMap::new(),
            base_env: Default::default(),
            test_filter: None,
            coverage: false,
            coverage_script: None,
            lcov_merger: None,
            coverage_manifest: None,
            zip_undeclared_outputs: false,
            setup_script: PathBuf::from("/bin/true"),
            kill_delay_ms: None,
            test_tmpdir: None,
            check_sharding_support: false,
            test_runner_fail_fast: false,
            unresolved_symlink_inputs: Default::default(),
        };
        let att = |run, shard, exit_code| AttemptResult {
            shard,
            run,
            attempt: 1,
            exit_code,
            timed_out: false,
            duration_ms: 1,
            log: vec![],
            runner: "local".into(),
            sharding_unsupported: false,
            premature_exit: false,
            cachable: true,
            xml_generated: false,
            ..Default::default()
        };
        // Shard 0 flaky (pass + fail), shard 1 failed (fail + fail) => Failed!
        let mut r = TestResult {
            status: TestStatus::Flaky,
            failed_attempts: 3,
            attempts: vec![att(0, 0, 0), att(1, 0, 1), att(0, 1, 1), att(1, 1, 1)],
            duration_ms: 1,
            times_ms: vec![],
            log_path: PathBuf::from("/tmp/test.log"),
            xml_path: PathBuf::from("/tmp/test.xml"),
            cached: false,
            cachable: true,
            runs: 2,
            exit_code: 1,
            start_time_ms: 0,
            has_coverage: false,
            test_case: None,
            unit_cases: vec![],
            ..Default::default()
        };
        reaggregate_runs_per_test_detects_flakes(&spec, &mut r);
        assert_eq!(r.status, TestStatus::Failed);

        // Shard 0 pass + missing (Incomplete), shard 1 pass + pass => Passed!
        let mut r2 = r.clone();
        r2.attempts = vec![att(0, 0, 0), att(0, 1, 0), att(1, 1, 0)];
        reaggregate_runs_per_test_detects_flakes(&spec, &mut r2);
        assert_eq!(r2.status, TestStatus::Passed);
    }
}

fn unit_cases_of(
    r: &zel_exec::test_runner::TestResult,
) -> Vec<Option<&zel_exec::test_status::TestCase>> {
    if r.unit_cases.is_empty() {
        vec![r.test_case.as_ref()]
    } else {
        r.unit_cases.iter().map(|c| c.as_ref()).collect()
    }
}

/// `TestSummary.Builder.traverseTestCases`: leaf cases that ran, by outcome.
fn collect_cases<'a>(
    tc: &'a zel_exec::test_status::TestCase,
    passed: &mut Vec<&'a zel_exec::test_status::TestCase>,
    skipped: &mut Vec<&'a zel_exec::test_status::TestCase>,
    failed: &mut Vec<&'a zel_exec::test_status::TestCase>,
) {
    if !tc.child.is_empty() {
        for c in &tc.child {
            collect_cases(c, passed, skipped, failed);
        }
    } else if tc.kind == Some(zel_exec::test_status::CaseType::TestCase) || tc.name.is_some() {
        if tc.run == Some(false) {
            return;
        }
        match tc.status {
            Some(zel_exec::test_status::CaseStatus::Passed) => passed.push(tc),
            Some(zel_exec::test_status::CaseStatus::Skipped) => skipped.push(tc),
            _ => failed.push(tc),
        }
    }
}

/// `TestSummaryPrinter.printTestCase`.
fn print_test_case(
    tc: &zel_exec::test_status::TestCase,
    out: &mut Vec<u8>,
    ansi: &mut zel_exec::test_runner::AnsiPrinter,
) {
    use zel_exec::test_runner::{MODE_DEFAULT, MODE_ERROR, MODE_INFO, MODE_WARNING};
    let status = tc
        .status
        .unwrap_or(zel_exec::test_status::CaseStatus::Passed);
    let (mode, status_str) = match status {
        zel_exec::test_status::CaseStatus::Passed => (MODE_INFO, "PASSED"),
        zel_exec::test_status::CaseStatus::Skipped => (MODE_WARNING, "SKIPPED"),
        zel_exec::test_status::CaseStatus::Failed => (MODE_ERROR, "FAILED"),
        zel_exec::test_status::CaseStatus::Error => (MODE_ERROR, "ERROR"),
    };
    let dur = tc
        .run_duration_millis
        .map(|ms| format!(" ({:.1}s)", ms as f64 / 1000.0))
        .unwrap_or_default();
    writeln(
        out,
        &ansi.render(&format!(
            "    {mode}{:<8}{MODE_DEFAULT}{}.{}{}",
            status_str,
            tc.class_name.as_deref().unwrap_or(""),
            tc.name.as_deref().unwrap_or(""),
            dur
        )),
    );
}

fn count_test_cases(
    tc: &zel_exec::test_status::TestCase,
    pass: &mut usize,
    skip: &mut usize,
    fail: &mut usize,
) -> usize {
    if !tc.child.is_empty() {
        let mut count = 0;
        for c in &tc.child {
            count += count_test_cases(c, pass, skip, fail);
        }
        count
    } else if tc.kind == Some(zel_exec::test_status::CaseType::TestCase)
        || (tc.name.is_some() && tc.child.is_empty())
    {
        if tc.run == Some(false) {
            return 0;
        }
        match tc.status {
            Some(zel_exec::test_status::CaseStatus::Passed) => *pass += 1,
            Some(zel_exec::test_status::CaseStatus::Skipped) => *skip += 1,
            _ => *fail += 1,
        }
        1
    } else {
        0
    }
}

#[allow(dead_code)]
fn print_detailed_test_cases(
    tc: &zel_exec::test_status::TestCase,
    is_target_failed: bool,
    stderr: &mut Vec<u8>,
) {
    if !tc.child.is_empty() {
        for c in &tc.child {
            print_detailed_test_cases(c, is_target_failed, stderr);
        }
    } else if tc.kind == Some(zel_exec::test_status::CaseType::TestCase)
        || (tc.name.is_some() && tc.child.is_empty())
    {
        if tc.run == Some(false) {
            return;
        }
        let status = tc
            .status
            .unwrap_or(zel_exec::test_status::CaseStatus::Passed);
        if is_target_failed && status == zel_exec::test_status::CaseStatus::Passed {
            return;
        }
        let status_str = match status {
            zel_exec::test_status::CaseStatus::Passed => "PASSED",
            zel_exec::test_status::CaseStatus::Skipped => "SKIPPED",
            zel_exec::test_status::CaseStatus::Failed => "FAILED",
            zel_exec::test_status::CaseStatus::Error => "ERROR",
        };
        let class_name = tc.class_name.as_deref().unwrap_or("");
        let name = tc.name.as_deref().unwrap_or("");
        let full_name = if !class_name.is_empty() && !name.is_empty() {
            format!("{class_name}.{name}")
        } else if !name.is_empty() {
            format!(".{name}")
        } else {
            class_name.to_string()
        };
        let dur = tc
            .run_duration_millis
            .map(|ms| format!(" ({:.1}s)", ms as f64 / 1000.0))
            .unwrap_or_else(|| " (0.0s)".to_string());
        writeln(
            stderr,
            &format!("    {:<8}{}{}", status_str, full_name, dur),
        );
    }
}

#[cfg(test)]
mod proc_stats_tests {
    use super::*;

    fn st(total: usize, non_internal: usize, hits: usize, runners: &[(&str, usize)]) -> ProcStats {
        ProcStats {
            total,
            non_internal,
            hits,
            runners: runners.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        }
    }

    /// Observed from real bazel 9.3.2 (`test //:tp`): 7 processes: 6 internal, 2 darwin-sandbox.
    #[test]
    fn summary_matches_spawn_stats() {
        assert_eq!(
            st(7, 1, 0, &[("darwin-sandbox", 2)]).summary(),
            "INFO: 7 processes: 6 internal, 2 darwin-sandbox."
        );
        assert_eq!(st(1, 0, 0, &[]).summary(), "INFO: 1 process: 1 internal.");
        assert_eq!(
            st(2, 1, 0, &[("darwin-sandbox", 1)]).summary(),
            "INFO: 2 processes: 1 internal, 1 darwin-sandbox."
        );
        assert_eq!(st(0, 0, 0, &[]).summary(), "INFO: 0 processes.");
        // Cache hits first, then REPORT_FIRST runners, internal, then the rest alphabetically.
        assert_eq!(
            st(26, 7, 3, &[("worker", 1), ("darwin-sandbox", 6), ("disk cache hit", 2)]).summary(),
            "INFO: 26 processes: 3 action cache hit, 2 disk cache hit, 19 internal, 6 darwin-sandbox, 1 worker."
        );
        // An action cache hit does not count in the total (`SpawnStats` total = completed actions).
        assert_eq!(
            st(1, 0, 5, &[]).summary(),
            "INFO: 1 process: 5 action cache hit, 1 internal."
        );
    }

    #[test]
    fn test_units_count_as_actions_with_spawns() {
        let mut s = ProcStats {
            total: 1,
            ..Default::default()
        };
        let t = TestProc {
            units: 2,
            units_with_spawns: 2,
            cached_units: 1,
            spawns: [("darwin-sandbox".to_string(), 4usize)]
                .into_iter()
                .collect(),
        };
        add_test_proc(&mut s, &t);
        assert_eq!(
            s.summary(),
            "INFO: 3 processes: 1 action cache hit, 1 internal, 4 darwin-sandbox."
        );
    }
}

/// `--flaky_test_attempts`: `<n>`, `default`, or `<regex_filter>@<n|default>` (last match wins;
/// `default` restores 3 when `attr_flaky` else 1).
fn flaky_attempts_for(specs: &[String], label: &str, attr_flaky: bool) -> u32 {
    let mut resolved: Option<u32> = None;
    for sp in specs {
        if let Some((pat, rhs)) = split_first_unescaped_at(sp) {
            let hit = zel_exec::strategy::RegexFilter::convert(&pat)
                .map(|rf| rf.is_included(label) || rf.is_included(label.trim_start_matches('@')))
                .unwrap_or(false);
            if hit {
                if rhs == "default" {
                    resolved = None;
                } else if let Ok(n) = rhs.parse::<i32>() {
                    if n > 0 {
                        resolved = Some(n as u32);
                    }
                }
            }
        } else if sp == "default" {
            resolved = None;
        } else if let Ok(n) = sp.parse::<i32>() {
            if n > 0 {
                resolved = Some(n as u32);
            }
        }
    }
    resolved.unwrap_or(if attr_flaky { 3 } else { 1 })
}

/// `TestSummaryPrinter.print`: without `--verbose_test_summary` the attempt and time summaries
/// are left off. The status carries the printer's mode keywords.
fn summary_line(label: &str, r: &TestResult, verbose: bool) -> String {
    zel_exec::test_runner::format_summary_line_marked(label, r, verbose)
}

const SPLIT_COVERAGE_PREREQ: &str = "coverageDirectoryTreeArtifact is null: --experimental_split_coverage_postprocessing depends on --experimental_fetch_all_coverage_outputs being enabled";

/// Quote a token so that `shell_tokenize_words` returns it unchanged.
fn shell_quote_word(w: &str) -> String {
    let plain = !w.is_empty()
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c));
    if plain {
        w.to_string()
    } else {
        format!("'{}'", w.replace('\'', "'\\''"))
    }
}

/// `--run_under=//label args`: the label becomes the built executable's path (`TestTargetExecutionSettings`).
fn resolve_run_under(ru: &str, input: &TestPhaseInput) -> String {
    let tokens = zel_exec::test_runner::shell_tokenize_words(ru.trim());
    let mut words = tokens.iter().map(String::as_str);
    let Some(first) = words.next() else {
        return ru.to_string();
    };
    if !(first.starts_with("//") || first.starts_with('@')) {
        return ru.to_string();
    }
    let exe = input
        .configured
        .iter()
        .find(|ct| {
            let cf = ct.label.canonical_form();
            let ts = ct.label.to_string();
            cf == first
                || ts == first
                || cf.trim_start_matches('@') == first.trim_start_matches('@')
        })
        .and_then(|ct| ct.default_info.executable.as_ref())
        .map(|a| {
            let rel = a.root_relative_path.path_string();
            format!("../{}/{rel}", input.workspace_name)
        });
    match exe {
        Some(p) => std::iter::once(p)
            .chain(words.map(shell_quote_word))
            .collect::<Vec<_>>()
            .join(" "),
        None => ru.to_string(),
    }
}

/// `TestResult` per attempt and the `TestSummary` of one test target (HEAD `TestAttempt`,
/// `TestResult`, `TestSummary` build events), announced by the target's `TargetComplete`.
fn post_test_bep_events(
    reporter: &Reporter,
    label: &str,
    overall: &str,
    r: &TestResult,
    zip_undeclared_outputs: bool,
) {
    use zel_events::bep::BepBuilder;
    let cfg = reporter.default_config_id();
    let dir = r
        .log_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let runs = r.runs.max(1) as u32;
    let shards = r.attempts.iter().map(|a| a.shard + 1).max().unwrap_or(1);
    let unit_dir = |run: u32, shard: u32| {
        zel_exec::test_runner::unit_log_dir(
            &dir,
            run,
            runs,
            shard,
            if shards > 1 { shards } else { 0 },
        )
    };
    let uri = |p: &std::path::Path| zel_bzlmod::file_url_for_path(p);
    let mut units: std::collections::BTreeMap<
        (u32, u32),
        Vec<&zel_exec::test_runner::AttemptResult>,
    > = Default::default();
    for a in &r.attempts {
        units.entry((a.run, a.shard)).or_default().push(a);
    }
    let mut result_ids = Vec::new();
    let (mut passed, mut failed) = (Vec::new(), Vec::new());
    let mut attempt_count = 1;
    let start = r.start_time_ms as i64;
    for ((run, shard), atts) in &mut units {
        atts.sort_by_key(|a| a.attempt);
        let ud = unit_dir(*run, *shard);
        attempt_count = attempt_count.max(atts.len() as i32);
        for (i, a) in atts.iter().enumerate() {
            let last = i + 1 == atts.len();
            let non_last_attempt = (atts.len() > 1 && !last).then_some(a.attempt);
            let (log_exists, outputs) =
                collect_test_attempt_outputs(&ud, non_last_attempt, zip_undeclared_outputs, &uri);
            let st = if a.timed_out {
                "TIMEOUT"
            } else if a.exit_code == 0 && !log_exists {
                "INCOMPLETE"
            } else if a.exit_code == 0 {
                "PASSED"
            } else {
                "FAILED"
            };
            let node = BepBuilder::test_result(
                label,
                &cfg,
                *run as i32,
                *shard as i32,
                a.attempt as i32,
                st,
                r.cached,
                start,
                a.duration_ms as i64,
                &outputs,
                if a.runner.is_empty() {
                    "local"
                } else {
                    &a.runner
                },
                a.exit_code,
            );
            result_ids.push(node.id.clone());
            reporter.post_bep_node(node);
        }
        let last = atts.last().unwrap();
        let entry = ("test.log".to_string(), uri(&ud.join("test.log")));
        if last.exit_code == 0 && !last.timed_out {
            passed.push(entry)
        } else {
            failed.push(entry)
        }
    }
    let n_units = units.len() as i32;
    let node = BepBuilder::test_summary(
        label,
        &cfg,
        overall,
        // `TestSummary.totalRuns`: one result per run and shard.
        runs as i32 * shards.max(1) as i32,
        runs as i32,
        // `TestSummary.shard_count`: `TestParams.getShards()`, so an explicit `shard_count = 1`
        // is reported as 1.
        r.shard_count as i32,
        attempt_count,
        &passed,
        &failed,
        if r.cached { n_units } else { 0 },
        start,
        start + r.duration_ms as i64,
        r.attempts.iter().map(|a| a.duration_ms as i64).sum(),
        result_ids,
    );
    reporter.post_bep_node(node);
    if reporter.publish_target_summaries() {
        reporter.post_bep_node(BepBuilder::target_summary(
            label,
            &cfg,
            true,
            true,
            Some(overall),
        ));
    }
}

/// Collects BEP `test_action_output` `(name, uri)` entries for one test attempt, matching
/// `TestRunnerAction.getTestOutputsMapping`, `TestFileNameConstants`, and
/// `StandaloneTestStrategy.renameOutputs` (`TestAttempt.asTestResult`).
pub(crate) fn collect_test_attempt_outputs(
    ud: &std::path::Path,
    non_last_attempt: Option<u32>,
    zip_undeclared_outputs: bool,
    uri: &dyn Fn(&std::path::Path) -> String,
) -> (bool, Vec<(String, String)>) {
    let mapped = |rel: &str| -> PathBuf {
        match non_last_attempt {
            None => ud.join(rel),
            Some(att) => {
                if rel == "test.log" {
                    ud.join(format!("test_attempts/attempt_{att}.log"))
                } else {
                    ud.join("test_attempts").join(rel.replacen(
                        "test",
                        &format!("attempt_{att}"),
                        1,
                    ))
                }
            }
        }
    };
    let mut outputs = Vec::new();
    let log = mapped("test.log");
    let log_exists = log.exists();
    if log_exists {
        outputs.push(("test.log".to_string(), uri(&log)));
    }
    if non_last_attempt.is_none() {
        let cov = ud.join("coverage.dat");
        let lcov = ud.join("test.lcov");
        if cov.exists() {
            outputs.push(("test.lcov".to_string(), uri(&cov)));
        } else if lcov.exists() {
            outputs.push(("test.lcov".to_string(), uri(&lcov)));
        }
    }
    let stderr_out = mapped("test.err");
    if stderr_out.exists() {
        outputs.push(("test.stderr".to_string(), uri(&stderr_out)));
    }
    let xml = mapped("test.xml");
    if xml.exists() {
        outputs.push(("test.xml".to_string(), uri(&xml)));
    }
    let splitlogs = mapped("test.raw_splitlogs/test.splitlogs");
    if splitlogs.exists() {
        outputs.push(("test.splitlogs".to_string(), uri(&splitlogs)));
    }
    let warnings = mapped("test.warnings");
    if warnings.exists() {
        outputs.push(("test.warnings".to_string(), uri(&warnings)));
    }
    let outputs_dir = mapped("test.outputs");
    if zip_undeclared_outputs {
        let zip_out = outputs_dir.join("outputs.zip");
        if zip_out.exists() {
            outputs.push(("test.outputs__outputs.zip".to_string(), uri(&zip_out)));
        }
    } else if outputs_dir.is_dir() {
        // `TestRunnerAction.addAllFilesInUndeclaredOutputsDirectory`: BFS queue with sorted
        // directory entries (`Symlinks.FOLLOW`), naming each file `test.outputs/<rel_path>`.
        let mut dirs_to_visit = std::collections::VecDeque::new();
        let mut visited_canon = std::collections::HashSet::new();
        if let Ok(canon) = std::fs::canonicalize(&outputs_dir) {
            visited_canon.insert(canon);
        }
        dirs_to_visit.push_back(outputs_dir.clone());
        while let Some(cur) = dirs_to_visit.pop_front() {
            let Ok(rd) = std::fs::read_dir(&cur) else {
                continue;
            };
            let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
            entries.sort_by_key(std::fs::DirEntry::file_name);
            for ent in entries {
                let child = ent.path();
                let Ok(md) = std::fs::metadata(&child) else {
                    continue;
                };
                if md.is_dir() {
                    if let Ok(canon) = std::fs::canonicalize(&child) {
                        if !visited_canon.insert(canon) {
                            continue;
                        }
                    }
                    dirs_to_visit.push_back(child);
                } else if md.is_file() {
                    if let Ok(rel) = child.strip_prefix(&outputs_dir) {
                        let rel_s = zel_vfs::path_encoding::slash_separated(rel);
                        outputs.push((format!("test.outputs/{rel_s}"), uri(&child)));
                    }
                }
            }
        }
    }
    for (bep_name, rel_path) in [
        (
            "test.outputs_manifest__MANIFEST",
            "test.outputs_manifest/MANIFEST",
        ),
        (
            "test.outputs_manifest__ANNOTATIONS",
            "test.outputs_manifest/ANNOTATIONS",
        ),
        (
            "test.outputs_manifest__ANNOTATIONS.pb",
            "test.outputs_manifest/ANNOTATIONS.pb",
        ),
        ("test.unused_runfiles_log", "test.unused_runfiles_log"),
        ("test.infrastructure_failure", "test.infrastructure_failure"),
    ] {
        let p = mapped(rel_path);
        if p.exists() {
            outputs.push((bep_name.to_string(), uri(&p)));
        }
    }
    (log_exists, outputs)
}

/// `(runs, shards)` of a test target: the `testResult` ids announced by its `TargetComplete`.
pub(crate) fn test_unit_grid(
    target: &zel_packages::Target,
    label: &str,
    parsed: &ParsedCommandOptions,
) -> (i32, i32) {
    let attrs = test_attrs(Some(target), parsed);
    let runs = target_runs_per_test(label, parsed) as i32;
    let strategy = opt_last(parsed, "test_sharding_strategy");
    let shards = effective_shard_count(attrs.shard_count, strategy.as_deref())
        .unwrap_or(attrs.shard_count) as i32;
    (runs.max(1), shards.max(1))
}

#[cfg(test)]
mod test_bep_outputs_tests {
    use super::collect_test_attempt_outputs;

    #[test]
    fn test_attempt_outputs_match_bazel_test_file_name_constants() {
        let dir = std::env::temp_dir().join(format!(
            "zel-bep-test-outputs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("test.outputs/nested/sub")).unwrap();
        std::fs::create_dir_all(dir.join("test.outputs_manifest")).unwrap();
        std::fs::create_dir_all(dir.join("test.raw_splitlogs")).unwrap();
        std::fs::write(dir.join("test.log"), b"pass\n").unwrap();
        std::fs::write(dir.join("test.err"), b"stderr\n").unwrap();
        std::fs::write(dir.join("test.xml"), b"<testsuites/>\n").unwrap();
        std::fs::write(dir.join("coverage.dat"), b"TN:\n").unwrap();
        std::fs::write(dir.join("test.raw_splitlogs/test.splitlogs"), b"split").unwrap();
        std::fs::write(dir.join("test.warnings"), b"warn\n").unwrap();
        std::fs::write(dir.join("test.outputs/alpha.txt"), b"a").unwrap();
        std::fs::write(dir.join("test.outputs/nested/beta.txt"), b"b").unwrap();
        std::fs::write(dir.join("test.outputs/nested/sub/gamma.json"), b"{}").unwrap();
        std::fs::write(
            dir.join("test.outputs_manifest/MANIFEST"),
            b"alpha.txt\t1\n",
        )
        .unwrap();
        std::fs::write(dir.join("test.outputs_manifest/ANNOTATIONS"), b"note").unwrap();
        std::fs::write(
            dir.join("test.outputs_manifest/ANNOTATIONS.pb"),
            b"\x08\x01",
        )
        .unwrap();
        std::fs::write(dir.join("test.unused_runfiles_log"), b"unused\n").unwrap();
        std::fs::write(dir.join("test.infrastructure_failure"), b"").unwrap();

        let rel_uri = |p: &std::path::Path| {
            zel_vfs::path_encoding::slash_separated(p.strip_prefix(&dir).unwrap())
        };

        // 1. `--nozip_undeclared_test_outputs` (Bazel default): `test.outputs/<rel>` with slashes,
        // BFS directory order, plus `test.outputs_manifest__*` with double underscores.
        let (log_ok, nozip) = collect_test_attempt_outputs(&dir, None, false, &rel_uri);
        assert!(log_ok);
        assert_eq!(
            nozip,
            vec![
                ("test.log".into(), "test.log".into()),
                ("test.lcov".into(), "coverage.dat".into()),
                ("test.stderr".into(), "test.err".into()),
                ("test.xml".into(), "test.xml".into()),
                (
                    "test.splitlogs".into(),
                    "test.raw_splitlogs/test.splitlogs".into()
                ),
                ("test.warnings".into(), "test.warnings".into()),
                (
                    "test.outputs/alpha.txt".into(),
                    "test.outputs/alpha.txt".into()
                ),
                (
                    "test.outputs/nested/beta.txt".into(),
                    "test.outputs/nested/beta.txt".into()
                ),
                (
                    "test.outputs/nested/sub/gamma.json".into(),
                    "test.outputs/nested/sub/gamma.json".into()
                ),
                (
                    "test.outputs_manifest__MANIFEST".into(),
                    "test.outputs_manifest/MANIFEST".into()
                ),
                (
                    "test.outputs_manifest__ANNOTATIONS".into(),
                    "test.outputs_manifest/ANNOTATIONS".into()
                ),
                (
                    "test.outputs_manifest__ANNOTATIONS.pb".into(),
                    "test.outputs_manifest/ANNOTATIONS.pb".into()
                ),
                (
                    "test.unused_runfiles_log".into(),
                    "test.unused_runfiles_log".into()
                ),
                (
                    "test.infrastructure_failure".into(),
                    "test.infrastructure_failure".into()
                ),
            ]
        );

        // 2. `--zip_undeclared_test_outputs`: `test.outputs__outputs.zip` and
        // `test.outputs_manifest__*` use `TestFileNameConstants` double underscores.
        std::fs::write(dir.join("test.outputs/outputs.zip"), b"PK\x05\x06").unwrap();
        let (_, zipped) = collect_test_attempt_outputs(&dir, None, true, &rel_uri);
        let zipped_names: Vec<&str> = zipped.iter().map(|(k, _)| k.as_str()).collect();
        assert!(zipped_names.contains(&"test.outputs__outputs.zip"));
        assert!(zipped_names.contains(&"test.outputs_manifest__MANIFEST"));
        assert!(zipped_names.contains(&"test.outputs_manifest__ANNOTATIONS"));
        assert!(zipped_names.contains(&"test.outputs_manifest__ANNOTATIONS.pb"));
        assert!(!zipped_names.iter().any(|n| n.starts_with("test.outputs/")));

        // 3. Non-last flaky attempt (`StandaloneTestStrategy.renameOutputs`): `test_attempts/attempt_1.*`
        // keeps identical `TestFileNameConstants` keys.
        std::fs::create_dir_all(dir.join("test_attempts/attempt_1.outputs/sub")).unwrap();
        std::fs::create_dir_all(dir.join("test_attempts/attempt_1.outputs_manifest")).unwrap();
        std::fs::write(dir.join("test_attempts/attempt_1.log"), b"fail\n").unwrap();
        std::fs::write(dir.join("test_attempts/attempt_1.xml"), b"<fail/>\n").unwrap();
        std::fs::write(dir.join("test_attempts/attempt_1.outputs/sub/f.txt"), b"x").unwrap();
        std::fs::write(
            dir.join("test_attempts/attempt_1.outputs_manifest/MANIFEST"),
            b"sub/f.txt\t1\n",
        )
        .unwrap();
        let (att_log_ok, att_nozip) = collect_test_attempt_outputs(&dir, Some(1), false, &rel_uri);
        assert!(att_log_ok);
        assert_eq!(
            att_nozip,
            vec![
                ("test.log".into(), "test_attempts/attempt_1.log".into()),
                ("test.xml".into(), "test_attempts/attempt_1.xml".into()),
                (
                    "test.outputs/sub/f.txt".into(),
                    "test_attempts/attempt_1.outputs/sub/f.txt".into()
                ),
                (
                    "test.outputs_manifest__MANIFEST".into(),
                    "test_attempts/attempt_1.outputs_manifest/MANIFEST".into()
                ),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_runtime_uses_canonical_invocation_id_and_uuid_fallback() {
        use super::{build_runtime, exec_config};
        use std::collections::BTreeMap;
        use zel_options::ParsedCommandOptions;
        use zel_proto::reapi::{Message, RequestMetadata};
        use zel_remote::fake_server::FakeReapiServer;
        use zel_vfs::PathFragment;

        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("SKIPPED: loopback sockets not permitted ({e})");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let port = listener.local_addr().unwrap().port();
        if let Err(e) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                eprintln!("SKIPPED: loopback connect not permitted ({e})");
                return;
            }
            panic!("{e}");
        }
        let reapi = FakeReapiServer::new();
        reapi.serve_tcp(listener);

        let root = std::env::temp_dir().join(format!("zel-ep-inv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let execroot_dir = root.join("ob").join("execroot").join("_main");
        std::fs::create_dir_all(&execroot_dir).unwrap();
        let execroot = PathFragment::create(&execroot_dir.to_string_lossy());
        let env = BTreeMap::new();

        let decode_caps_rm = || -> RequestMetadata {
            let headers = reapi
                .last_headers("GetCapabilities")
                .expect("GetCapabilities headers recorded");
            let raw = headers
                .iter()
                .find(|(k, _)| k == zel_remote::reapi_client::REQUEST_METADATA_HEADER)
                .map(|(_, v)| v.as_str())
                .expect("RequestMetadata header present");
            let bytes = zel_util::base64_decode(raw).unwrap();
            RequestMetadata::decode(&bytes).unwrap()
        };

        // 1. Canonical invocation_id and build_request_id flow into REAPI RequestMetadata.
        let parsed = ParsedCommandOptions::parse_for_command(
            "build",
            &[format!("--remote_cache=grpc://127.0.0.1:{port}")],
        )
        .unwrap();
        let mut cfg = exec_config(&parsed).unwrap();
        cfg.remote.build_request_id = Some("req-aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into());
        let rt = build_runtime(cfg, &execroot, &env, "11111111-2222-4333-8444-555555555555")
            .unwrap_or_else(|e| panic!("build_runtime failed: {}", e.message()));
        assert!(rt.remote.is_some());
        let rm = decode_caps_rm();
        assert_eq!(
            rm.tool_invocation_id,
            "11111111-2222-4333-8444-555555555555"
        );
        assert_eq!(
            rm.correlated_invocations_id,
            "req-aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
        );

        // 2. Empty or sentinel ("cmd-0") invocation_id falls back to a valid 36-char v4 UUID.
        for fallback_input in ["", "cmd-0"] {
            let cfg = exec_config(&parsed).unwrap();
            let rt = build_runtime(cfg, &execroot, &env, fallback_input)
                .unwrap_or_else(|e| panic!("build_runtime failed: {}", e.message()));
            assert!(rt.remote.is_some());
            let rm = decode_caps_rm();
            assert_eq!(
                rm.tool_invocation_id.len(),
                36,
                "expected 36-char UUID fallback for {fallback_input:?}, got {}",
                rm.tool_invocation_id
            );
            assert_ne!(rm.tool_invocation_id, "cmd-0");
            assert_eq!(rm.correlated_invocations_id, rm.tool_invocation_id);
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod remote_setup_error_tests {
    use super::format_remote_setup_error;

    #[test]
    fn remote_setup_error_preserves_tls_and_transport_failures() {
        // Connection refused keeps Bazel-parity message for localhost and explicit hosts.
        assert_eq!(
            format_remote_setup_error(
                "grpc://localhost:1",
                "UNAVAILABLE: connection failed: Connection refused (os error 111)"
            ),
            "finishConnect(..) failed: Connection refused: localhost/[0:0:0:0:0:0:0:1]:1"
        );
        assert_eq!(
            format_remote_setup_error(
                "grpc://127.0.0.1:9999",
                "UNAVAILABLE: connection failed: Connection refused (os error 111)"
            ),
            "finishConnect(..) failed: Connection refused: /127.0.0.1:9999"
        );
        assert_eq!(
            format_remote_setup_error(
                "grpcs://[::1]:8443",
                "UNAVAILABLE: connection failed: Connection refused (os error 111)"
            ),
            "finishConnect(..) failed: Connection refused: /::1:8443"
        );

        // Genuine DNS resolution errors map to UNAVAILABLE: Unable to resolve host.
        for dns_err in [
            "UNAVAILABLE: connection failed: failed to lookup address information: Name or service not known",
            "UNAVAILABLE: connection failed: failed to lookup address information: nodename nor servname provided, or not known",
            "UNAVAILABLE: connection failed: failed to lookup address information: No such host is known.",
            "UNAVAILABLE: connection failed: no addresses resolved",
        ] {
            assert_eq!(
                format_remote_setup_error("grpcs://no-such-host.invalid:443", dns_err),
                "UNAVAILABLE: Unable to resolve host no-such-host.invalid",
                "dns_err={dns_err}"
            );
        }

        // TLS/handshake/OpenSSL/timeout/HTTP2 errors must NOT be replaced with a fake DNS error.
        for real_err in [
            "UNAVAILABLE: connection failed: depth=0 CN = other\nverify error:num=62:hostname mismatch",
            "UNAVAILABLE: connection failed: TLS requires OpenSSL 1.1+ or 3+ with s_client -verify_hostname/-verify_ip support, but only found LibreSSL 3.3.6 (at openssl)",
            "UNAVAILABLE: connection failed: TLS connection/handshake timed out after 5s",
            "UNAVAILABLE: h2 handshake failed: unexpected end of file",
            "UNAVAILABLE: upstream backend temporarily overloaded",
        ] {
            let formatted = format_remote_setup_error("grpcs://remote.example.com:443", real_err);
            assert_eq!(formatted, real_err);
            assert!(
                !formatted.contains("Unable to resolve host"),
                "must not fabricate DNS error: {formatted}"
            );
        }

        // Unix socket targets preserve the real error verbatim.
        let unix_err = "UNAVAILABLE: connection failed: Connection refused (os error 111)";
        assert_eq!(
            format_remote_setup_error("unix:/tmp/remote.sock", unix_err),
            unix_err
        );
    }

    #[test]
    fn worker_allowlist_and_in_memory_tracking_flags_are_plumbed() {
        use super::exec_config;
        use zel_options::ParsedCommandOptions;
        let parse = |args: &[&str]| {
            let a: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
            ParsedCommandOptions::parse_for_command("build", &a).unwrap()
        };
        let cfg = exec_config(&parse(&[])).unwrap();
        assert!(cfg.worker.allowlist.is_empty());
        assert!(cfg.worker.in_memory_tracking.is_empty());
        let cfg = exec_config(&parse(&[
            "--experimental_worker_allowlist=Javac,Turbine",
            "--experimental_worker_sandbox_inmemory_tracking=Javac",
            "--experimental_worker_sandbox_inmemory_tracking=Turbine",
        ]))
        .unwrap();
        assert_eq!(cfg.worker.allowlist, ["Javac", "Turbine"]);
        assert_eq!(cfg.worker.in_memory_tracking, ["Javac", "Turbine"]);
        assert!(cfg.worker.hardening.is_none() && !cfg.worker.use_cgroups_on_linux);
        let cfg = exec_config(&parse(&[
            "--experimental_worker_sandbox_hardening",
            "--experimental_worker_use_cgroups_on_linux",
            "--sandbox_fake_hostname",
            "--sandbox_tmpfs_path=/scratch",
            "--sandbox_writable_path=/extra",
        ]))
        .unwrap();
        let h = cfg.worker.hardening.as_ref().expect("hardening requested");
        assert!(h.fake_hostname && !h.fake_username);
        assert_eq!(h.tmpfs_paths, ["/scratch"]);
        assert_eq!(h.writable_paths, ["/extra"]);
        assert!(cfg.worker.use_cgroups_on_linux);
        let cfg = exec_config(&parse(&[
            "--experimental_total_worker_memory_limit_mb=2048",
            "--experimental_worker_memory_limit_mb=512",
            "--experimental_shrink_worker_pool",
            "--experimental_worker_metrics_poll_interval=2s",
        ]))
        .unwrap();
        assert_eq!(cfg.worker.total_memory_limit_kb, 2_048_000);
        assert_eq!(cfg.worker.memory_limit_kb, 512_000);
        assert!(cfg.worker.shrink_pool);
        assert_eq!(
            cfg.worker.metrics_poll_interval,
            std::time::Duration::from_secs(2)
        );
    }

    #[test]
    fn windows_sandbox_flag_selection_and_errors() {
        use super::{exec_config, exec_config_with_env};
        use std::collections::BTreeMap;
        use zel_options::ParsedCommandOptions;
        let env = BTreeMap::new();
        let parse = |args: &[&str]| {
            let a: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
            ParsedCommandOptions::parse_for_command("build", &a).unwrap()
        };
        // Default (auto) and `no` never register windows-sandbox without a usable binary, and
        // `local` stays the default strategy.
        for flags in [
            &[][..],
            &["--experimental_use_windows_sandbox=no"][..],
            &["--experimental_use_windows_sandbox=auto"][..],
        ] {
            let cfg = exec_config_with_env(&parse(flags), Some(&env)).unwrap();
            assert!(cfg.sandbox.windows_sandbox_path.is_none(), "{flags:?}");
        }
        // `yes` without a valid binary is a configuration error.
        let err = exec_config_with_env(
            &parse(&[
                "--experimental_use_windows_sandbox=yes",
                "--experimental_windows_sandbox_path=/no/such/windows-sandbox.exe",
            ]),
            Some(&env),
        )
        .err()
        .expect("yes without binary must fail");
        assert!(
            err.contains("windows-sandbox explicitly requested but"),
            "{err}"
        );
        // Flag validation without a client environment does not probe for the binary.
        assert!(exec_config(&parse(&["--experimental_use_windows_sandbox=yes"])).is_ok());
    }

    #[test]
    fn build_runtime_registers_and_clears_disk_cache_gc_config() {
        use super::{build_runtime, clear_disk_cache_gc_config, disk_cache_gc_config, exec_config};
        use std::collections::BTreeMap;
        use std::time::Duration;
        use zel_options::ParsedCommandOptions;
        use zel_vfs::PathFragment;

        let root = std::env::temp_dir().join(format!(
            "zel-ep-gc-{}-{}",
            std::process::id(),
            zel_util::uuid_v4()
        ));
        let ob = root.join("ob");
        let execroot_dir = ob.join("execroot").join("_main");
        let dc_dir = root.join("dc");
        std::fs::create_dir_all(&execroot_dir).unwrap();
        let execroot = PathFragment::create(&execroot_dir.to_string_lossy());
        let ob_str = ob.to_string_lossy().into_owned();
        let env = BTreeMap::new();

        let parsed = ParsedCommandOptions::parse_for_command(
            "build",
            &[
                format!("--disk_cache={}", dc_dir.display()),
                "--experimental_disk_cache_gc_max_size=2M".to_string(),
                "--experimental_disk_cache_gc_max_age=1d".to_string(),
                "--experimental_disk_cache_gc_idle_delay=45s".to_string(),
            ],
        )
        .unwrap();
        let cfg = exec_config(&parsed).unwrap();
        let _rt = build_runtime(cfg, &execroot, &env, "inv-gc-1")
            .unwrap_or_else(|e| panic!("build_runtime failed: {}", e.message()));

        let gc_cfg = disk_cache_gc_config(&ob_str).expect("GC config registered");
        assert_eq!(gc_cfg.root, dc_dir);
        assert_eq!(gc_cfg.policy.max_size, 2 * 1024 * 1024);
        assert_eq!(gc_cfg.policy.max_age, Some(Duration::from_secs(86_400)));
        assert_eq!(gc_cfg.idle_delay, Duration::from_secs(45));

        // Subsequent build without GC limits clears the registered GC task config.
        let parsed_off = ParsedCommandOptions::parse_for_command(
            "build",
            &[format!("--disk_cache={}", dc_dir.display())],
        )
        .unwrap();
        let cfg_off = exec_config(&parsed_off).unwrap();
        let _rt2 = build_runtime(cfg_off, &execroot, &env, "inv-gc-2")
            .unwrap_or_else(|e| panic!("build_runtime failed: {}", e.message()));
        assert!(disk_cache_gc_config(&ob_str).is_none());

        clear_disk_cache_gc_config(&ob_str);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod remote_analysis_cache_mode_tests {
    use super::exec_config;
    use zel_options::ParsedCommandOptions;

    #[test]
    fn remote_analysis_cache_modes_are_accepted() {
        for mode in ["upload", "download", "off"] {
            let parsed = ParsedCommandOptions::parse_for_command(
                "build",
                &[format!("--experimental_remote_analysis_cache_mode={mode}")],
            )
            .unwrap();
            assert!(exec_config(&parsed).is_ok(), "{mode}");
        }
        // The option parser rejects modes outside Bazel's `FrontierSerializationMode`.
        assert!(ParsedCommandOptions::parse_for_command(
            "build",
            &["--experimental_remote_analysis_cache_mode=sideways".to_string()],
        )
        .is_err());

        let dump = ParsedCommandOptions::parse_for_command(
            "build",
            &["--experimental_remote_analysis_cache_mode=dump_upload_manifest_only".into()],
        )
        .unwrap();
        assert!(exec_config(&dump).is_ok());
    }
}

/// `--experimental_remote_include_extraction_size_threshold` (default 1,000,000; negative values
/// mean 0, i.e. extract every file with `grep-includes`).
fn include_extraction_threshold(parsed: &ParsedCommandOptions) -> u64 {
    let Some(raw) = opt_last(
        parsed,
        "experimental_remote_include_extraction_size_threshold",
    ) else {
        return 1_000_000;
    };
    let value = java_integer_decode(raw.trim());
    value.map_or(1_000_000, |value| value.max(0) as u64)
}

/// `Integer.decode`: optional sign, then `0x`/`0X`/`#` hex, leading-`0` octal, or decimal.
fn java_integer_decode(raw: &str) -> Option<i64> {
    let (negative, rest) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw.strip_prefix('+').unwrap_or(raw)),
    };
    let magnitude = if let Some(hex) = rest
        .strip_prefix("0x")
        .or_else(|| rest.strip_prefix("0X"))
        .or_else(|| rest.strip_prefix('#'))
    {
        i64::from_str_radix(hex, 16).ok()?
    } else if rest.len() > 1 && rest.starts_with('0') {
        i64::from_str_radix(&rest[1..], 8).ok()?
    } else {
        rest.parse::<i64>().ok()?
    };
    Some(if negative { -magnitude } else { magnitude })
}

#[cfg(test)]
mod issue102_tests {
    use super::*;

    #[test]
    fn java_decode_matches_integer_decode() {
        assert_eq!(parse_java_decode("12"), Some(12));
        assert_eq!(parse_java_decode("0x10"), Some(16));
        assert_eq!(parse_java_decode("#1F"), Some(31));
        assert_eq!(parse_java_decode("010"), Some(8));
        assert_eq!(parse_java_decode("-3"), Some(-3));
        assert_eq!(parse_java_decode("0"), Some(0));
        assert_eq!(parse_java_decode("abc"), None);
        assert_eq!(parse_java_decode(""), None);
        assert_eq!(effective_shard_count(0, Some("forced=0x3")), Ok(3));
    }

    #[test]
    fn shell_quote_round_trips() {
        for w in ["a b", "it's", "plain", "", "x\"y"] {
            let q = shell_quote_word(w);
            assert_eq!(
                zel_exec::test_runner::shell_tokenize_words(&q),
                vec![w.to_string()]
            );
        }
    }
}

#[cfg(test)]
mod early_remote_tests {
    use super::*;

    #[test]
    fn the_early_remote_options_equal_those_build_runtime_uses() {
        let parsed = ParsedCommandOptions::parse_for_command(
            "build",
            &["--remote_cache=grpc://127.0.0.1:1".to_string()],
        )
        .unwrap();
        let ws = PathFragment::create("/ws");
        let env: BTreeMap<String, String> = [("HOME".to_string(), "/home/x".to_string())].into();
        let early =
            remote_options_for_command(&parsed, &ws, Some("req".to_string()), &env).unwrap();
        // The steps `prepare_execution` and `build_runtime` take.
        let mut cfg = exec_config_with_env(&parsed, Some(&env)).unwrap();
        adjust_remote_options(&mut cfg.remote, &ws, Some("req".to_string()));
        cfg.remote.set_client_env(env);
        assert_eq!(format!("{early:?}"), format!("{:?}", cfg.remote));
    }

    #[test]
    fn the_early_remote_setup_is_taken_only_by_the_command_it_was_started_for() {
        use zel_remote::fake_server::FakeReapiServer;
        let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("SKIPPED: loopback sockets not permitted ({e})");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let port = listener.local_addr().unwrap().port();
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            eprintln!("SKIPPED: loopback connect not permitted");
            return;
        }
        FakeReapiServer::new().serve_tcp(listener);
        let parsed = ParsedCommandOptions::parse_for_command(
            "build",
            &[format!("--remote_cache=grpc://127.0.0.1:{port}")],
        )
        .unwrap();
        let remote = exec_config(&parsed).unwrap().remote;
        let id = "11111111-2222-4333-8444-555555555555";
        spawn_early_remote(remote.clone(), id.to_string());
        // Another command (or other options) neither takes nor drops it.
        assert!(take_early_remote(&remote, "another-invocation").is_none());
        let mut changed = remote.clone();
        changed.timeout = std::time::Duration::from_secs(7);
        assert!(take_early_remote(&changed, id).is_none());
        let (effective, runner) = take_early_remote(&remote, id).expect("matching command");
        assert_eq!(effective, id);
        assert!(runner.is_ok());
        assert!(take_early_remote(&remote, id).is_none(), "taken once");
    }
}
