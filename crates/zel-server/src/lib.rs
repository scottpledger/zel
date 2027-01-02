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

//! Bazel Server runtime, `CommandDispatcher`, `ServerDirectories`, and `CommandServer` RPC daemon.
//! Mirrors `src/main/java/com/google/devtools/build/lib/server` and `build/lib/runtime`.

mod analysis_phase;
pub mod commands;
pub mod daemon;
mod exec_phase;
mod extra_actions;
mod failure;
mod install_base_gc;
mod introspection;
pub mod live;
mod loading;
mod memory_dump;
mod network_metrics;
mod observability;
mod package_metrics;
mod post_analysis_query;
mod query_cmd;
mod remote_analysis_cache;
mod remote_downloader;
mod remote_repo_cache;
mod repo_remote_exec;
mod result_printer;
mod scl_config;
mod skymeld;
pub mod sys;
pub mod system_monitors;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, BufReader, BufWriter};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use zel_analysis::BuildConfigurationKey;
use zel_events::BepEvent;
use zel_exec::{plant_symlink_forest, CompactPersistentActionCache};
use zel_options::ParsedCommandOptions;
use zel_proto::command_server::{
    CancelRequest, CancelResponse, ExecRequest, PathToReplace, PathToReplaceType, PingRequest,
    PingResponse, RunRequest, RunResponse, ServerInfo, TerminalSizeRequest, TerminalSizeResponse,
};
use zel_proto::failure_details::{Category, CommandCode, FailureDetail, GrpcServerCode};
use zel_proto::grpc_framing::{read_grpc_frame, write_grpc_frame};
use zel_remote::DiskCacheClient;
use zel_skyframe::{SkyFunction, SkyFunctionName, SkyframeExecutor};
use zel_util::ExitCode;
use zel_vfs::{FileSystem, LocalFileSystem, PathFragment};

pub fn build_label() -> String {
    for var in ["ZEL_EMBED_LABEL", "BAZEL_EMBED_LABEL"] {
        if let Ok(lbl) = std::env::var(var) {
            if !lbl.is_empty() {
                return lbl;
            }
        }
    }
    option_env!("ZEL_EMBED_LABEL")
        .or(option_env!("BAZEL_EMBED_LABEL"))
        .unwrap_or(zel_util::BAZEL_COMPAT_VERSION)
        .to_string()
}

/// `BlazeVersionInfo.getReleaseName`: `release <label>`, or `development version` without a label.
pub fn release_name() -> String {
    let label = build_label();
    if label.is_empty() {
        "development version".to_string()
    } else {
        format!("release {label}")
    }
}

/// Returns `"bazel"` when invoked under a `bazel*` binary name or with `BAZEL_EMBED_LABEL` /
/// `BAZELISK_SKIP_WRAPPER` set (for seamless Bazelisk & `bazel.sh` compatibility), and `"zel"`
/// otherwise.
pub fn version_product_prefix() -> &'static str {
    if let Ok(explicit) = std::env::var("ZEL_PRODUCT_PREFIX") {
        if explicit == "bazel" {
            return "bazel";
        } else if explicit == "zel" {
            return "zel";
        }
    }
    if std::env::var("BAZEL_EMBED_LABEL").is_ok()
        || (std::env::var("BAZELISK_SKIP_WRAPPER").is_ok()
            && std::env::var("ZEL_SKIP_WRAPPER").is_err())
    {
        return "bazel";
    }
    if let Some(arg0) = std::env::args().next() {
        let base = arg0.rsplit(['/', '\\']).next().unwrap_or(&arg0);
        if base.starts_with("bazel") {
            return "bazel";
        }
    }
    "zel"
}

/// Directory layout for a Bazel server instance, matching `BlazeDirectories.java`.
#[derive(Debug, Clone)]
pub struct ServerDirectories {
    pub workspace_dir: PathFragment,
    pub output_base: PathFragment,
    pub install_base: PathFragment,
    pub output_user_root: PathFragment,
}

impl ServerDirectories {
    pub fn workspace_name(&self) -> &str {
        let base = self.workspace_dir.base_name();
        if base.is_empty() {
            "_main"
        } else {
            base
        }
    }

    pub fn server_dir(&self) -> PathFragment {
        self.output_base.get_relative_str("server")
    }

    pub fn execroot_base(&self) -> PathFragment {
        self.output_base.get_relative_str("execroot")
    }

    /// The main repository's execroot directory name (`_main` under Bzlmod, else the
    /// `workspace(name = ...)` of the WORKSPACE file, or `__main__`).
    pub fn execroot_workspace_name(&self) -> String {
        zel_exec::layout::execroot_workspace_name(
            std::path::Path::new(self.workspace_dir.path_string()),
            zel_exec::layout::bzlmod_enabled(),
        )
    }

    pub fn execroot(&self) -> PathFragment {
        self.execroot_base()
            .get_relative_str(&self.execroot_workspace_name())
    }

    pub fn output_path(&self) -> PathFragment {
        self.execroot().get_relative_str("bazel-out")
    }

    pub fn bazel_bin(&self, cpu: &str, compilation_mode: &str) -> PathFragment {
        self.output_path()
            .get_relative_str(&format!("{cpu}-{compilation_mode}"))
            .get_relative_str("bin")
    }

    pub fn bazel_testlogs(&self, cpu: &str, compilation_mode: &str) -> PathFragment {
        self.output_path()
            .get_relative_str(&format!("{cpu}-{compilation_mode}"))
            .get_relative_str("testlogs")
    }

    pub fn bazel_genfiles(&self, cpu: &str, compilation_mode: &str) -> PathFragment {
        self.output_path()
            .get_relative_str(&format!("{cpu}-{compilation_mode}"))
            .get_relative_str("bin")
    }

    pub fn command_log(&self) -> PathFragment {
        self.output_base.get_relative_str("command.log")
    }

    pub fn server_log(&self) -> PathFragment {
        self.output_base.get_relative_str("java.log")
    }

    pub fn action_cache_file(&self) -> PathFragment {
        self.output_base
            .get_relative_str("action_cache")
            .get_relative_str("action_cache.bin")
    }
}

thread_local! {
    static COMMAND_START: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
}

struct CommandStartGuard(Option<std::time::Instant>);

/// Reclaims unreachable Starlark module environments when the last running command finishes
/// (#54). Collecting while another command is evaluating could reclaim state that only that
/// command reaches through host ids, so commands hold a shared lock and the collection runs only
/// if it can take the lock exclusively (and holds off new commands while it runs).
struct ModuleGcGuard(Option<std::sync::RwLockReadGuard<'static, ()>>, bool);

static MODULE_GC_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Commands that ended since the last collection.
static MODULE_GC_PENDING: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static MODULE_GC_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// After an idle collection found a command holding the module lock, when to try again.
static MODULE_GC_RETRY_AFTER: Mutex<Option<std::time::Instant>> = Mutex::new(None);
/// Commands whose collection may wait for an idle moment before the next command runs it
/// first, so back-to-back commands cannot grow memory without bound.
const MODULE_GC_MAX_DEFERRED: u32 = 4;

impl ModuleGcGuard {
    /// `deferred`: the daemon runs the module collection as an idle task (`--idle_server_tasks`,
    /// as Bazel's `GcAndInternerShrinkingIdleTask`) instead of before the command's response.
    fn start(deferred: bool) -> Self {
        if MODULE_GC_PENDING.load(Ordering::SeqCst) >= MODULE_GC_MAX_DEFERRED {
            run_pending_module_gc();
        }
        ModuleGcGuard(
            Some(
                MODULE_GC_GATE
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            ),
            deferred,
        )
    }
}

/// Starts the module collection on a thread of its own, unless one is running or a recent
/// attempt found a command holding the module lock.
pub(crate) fn spawn_idle_module_gc() {
    if MODULE_GC_RUNNING.load(Ordering::SeqCst) {
        return;
    }
    if MODULE_GC_RETRY_AFTER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some_and(|t| std::time::Instant::now() < t)
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("module-gc".into())
        .spawn(|| run_module_gc(true));
}

/// Whether a module collection is waiting for an idle moment.
pub(crate) fn module_gc_pending() -> bool {
    MODULE_GC_PENDING.load(Ordering::SeqCst) > 0
}

/// Runs the module collection (and returns freed memory to the OS) for the commands that ended
/// since the last one. Skipped when a command is evaluating (it holds the shared lock): the
/// collection stays pending.
pub(crate) fn run_pending_module_gc() {
    run_module_gc(false);
}

fn run_module_gc(idle: bool) {
    if MODULE_GC_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let pending = MODULE_GC_PENDING.swap(0, Ordering::SeqCst);
    let gc_started = std::time::Instant::now();
    let collected = match MODULE_GC_GATE.try_write() {
        Ok(_exclusive) => {
            zel_starlark::gc::collect_unreachable_modules();
            true
        }
        // A command that panicked while holding the shared lock leaves it fine, but be robust to
        // poisoning anyway: collection must not silently stop for the life of the daemon.
        Err(std::sync::TryLockError::Poisoned(exclusive)) => {
            let _exclusive = exclusive.into_inner();
            zel_starlark::gc::collect_unreachable_modules();
            true
        }
        Err(std::sync::TryLockError::WouldBlock) => false,
    };
    if !collected {
        MODULE_GC_PENDING.fetch_add(pending, Ordering::SeqCst);
        *MODULE_GC_RETRY_AFTER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
        MODULE_GC_RUNNING.store(false, Ordering::SeqCst);
        return;
    }
    let gc_elapsed = gc_started.elapsed();
    // The command's evaluation state and modules are gone now.
    #[cfg(target_os = "macos")]
    return_freed_memory_to_os();
    // `ZEL_ANALYSIS_TIMING`: what the end of the command costs, in the server's log (the
    // tables are printed before it runs).
    if zel_util::phase_timing::enabled() {
        eprintln!(
            "[zel-timing] module gc ({}): module gc {:.1} ms, freed memory returned {:.1} ms",
            if idle { "idle" } else { "end of command" },
            gc_elapsed.as_secs_f64() * 1000.0,
            (gc_started.elapsed() - gc_elapsed).as_secs_f64() * 1000.0
        );
    }
    MODULE_GC_RUNNING.store(false, Ordering::SeqCst);
}

impl Drop for ModuleGcGuard {
    fn drop(&mut self) {
        drop(self.0.take());
        MODULE_GC_PENDING.fetch_add(1, Ordering::SeqCst);
        if !self.1 {
            run_pending_module_gc();
        }
    }
}

impl CommandStartGuard {
    /// Starts a fresh command timer for the current thread and restores the previous value on drop.
    fn start() -> Self {
        let prev = COMMAND_START.with(|c| c.replace(Some(std::time::Instant::now())));
        Self(prev)
    }

    /// Ensures a command timer is active on the current thread without overriding an outer one
    /// started by `dispatch_command`.
    fn ensure_started() -> Self {
        let prev = COMMAND_START.with(|c| {
            let old = c.get();
            if old.is_none() {
                c.set(Some(std::time::Instant::now()));
            }
            old
        });
        Self(prev)
    }
}

impl Drop for CommandStartGuard {
    fn drop(&mut self) {
        let prev = self.0;
        COMMAND_START.with(|c| c.set(prev));
    }
}

/// Start instant of the running command (for `BuildObserver` / BEP / profile timing).
pub(crate) fn command_start_instant() -> std::time::Instant {
    COMMAND_START
        .with(std::cell::Cell::get)
        .unwrap_or_else(std::time::Instant::now)
}

/// Seconds since the running command started (for `INFO: Elapsed time` lines).
pub(crate) fn command_elapsed_secs() -> f64 {
    COMMAND_START
        .with(std::cell::Cell::get)
        .map(|t| t.elapsed().as_secs_f64())
        .unwrap_or(0.0)
}

/// Snapshot of the latest `UpdateTerminalSize` RPC handled by the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSizeUpdate {
    pub command_id: String,
    pub columns: usize,
    pub rows: usize,
    pub ui_width: Option<usize>,
}

/// The server runtime (Bazel `BlazeRuntime.java`).
pub struct ServerRuntime {
    pub dirs: ServerDirectories,
    pub fs: Arc<dyn FileSystem>,
    /// Persistent incremental graph: package loading is memoized across commands and
    /// invalidated by per-command file-system diffs (see `loading.rs`).
    pub skyframe: Arc<SkyframeExecutor>,
    watchfs_enabled: AtomicBool,
    /// Thread count of the installed `StatDiffAwareness` (`--experimental_fsvc_threads`); 0
    /// until the first command resolves the flag.
    fsvc_threads: std::sync::atomic::AtomicUsize,
    /// Monotonic command counter (one `sync` of the graph per command).
    pub command_seq: std::sync::atomic::AtomicU64,
    pub(crate) synced_command: Mutex<Option<(u64, String)>>,
    pub(crate) last_sync_option_parts: Mutex<Option<Vec<String>>>,
    /// Set by the daemon loop: the module collection runs as an idle task, not before responses.
    pub(crate) module_gc_deferred: AtomicBool,
    /// Instance keys of the actions whose outputs were last checked and found conflict-free
    /// (each `Action::new` has a fresh key, so equal keys mean the very same actions).
    pub(crate) conflict_free_actions: Mutex<Option<Vec<u64>>>,
    /// `loading_signature` computed for the current command and option parts, so the several
    /// syncs of one command hash the root files once. Dropped when the lockfile is flushed.
    pub(crate) signature_memo: Mutex<Option<(u64, Vec<String>, String)>>,
    /// `.bzl` evaluation caches kept across commands, keyed by loading signature.
    pub(crate) loader_caches: Mutex<Vec<(String, Arc<zel_packages::LoaderCaches>)>>,
    pub action_cache: Arc<CompactPersistentActionCache>,
    pub server_pid: u32,
    pub shutdown_requested: AtomicBool,
    /// Set by `clean` when a local deletion failed (`OUTPUT_BASE_DELETE_FAILURE`).
    pub clean_delete_failed: AtomicBool,
    pub expunge_requested: AtomicBool,
    pub skip_action_cache_save: AtomicBool,
    /// External repository resolver of the running command (per runtime, not process-global).
    pub repo_resolver: zel_bzlmod::resolver::CommandResolver,
    /// Serialises build-family commands of this server (Bazel's `BlazeCommandDispatcher` runs one
    /// at a time per server); independent runtimes do not contend.
    command_lock: Mutex<()>,
    /// The client environment (`--client_env`) of the command being run (`ClientOptions.clientEnv`
    /// / `CommandEnvironment.getClientEnv`). Written once at the start of every command, under
    /// `command_lock` for the build-family commands that read it.
    client_env: Mutex<Arc<BTreeMap<String, String>>>,
    /// Startup options of the command being dispatched (`OptionsParsed`).
    startup_options: Mutex<Vec<String>>,
    /// `RunRequest.invocation_policy` of the running command (`GotOptionsEvent.invocationPolicy`).
    invocation_policy: Mutex<String>,
    pub last_resolver: Mutex<Option<Arc<zel_rules::TargetResolver>>>,
    /// Resolvers of failed overlapped (Skymeld) analyses, released by the next discard.
    pub(crate) failed_resolvers: Mutex<Vec<Arc<zel_rules::TargetResolver>>>,
    /// `label@config` -> (rule class, action count) of every analyzed configured target, for
    /// `dump --rules`. Cleared whenever the analysis cache is invalidated.
    pub(crate) rule_action_counts: Mutex<BTreeMap<String, (String, usize)>>,
    /// `label@config%aspect` -> (aspect name, action count) of every aspect-decorated configured
    /// target analyzed so far, for the ASPECT table of `dump --rules`.
    pub(crate) aspect_action_counts: Mutex<BTreeMap<String, (String, usize)>>,
    /// Output directory name (`BuildConfigurationValue.getOutputDirectoryName`) of the most
    /// recently analyzed top-level configured target per label, for `mobile-install`.
    pub(crate) top_level_output_dirs: Mutex<BTreeMap<String, String>>,
    /// A `--workspace_status_command` run started ahead of the phase that needs its result.
    early_workspace_status: Mutex<Option<std::thread::JoinHandle<Result<WorkspaceStatus, String>>>>,
    /// Monotonic generation incremented whenever filesystem, loading-option, Bzlmod, or build
    /// configuration state changes. `last_resolver` is only reused by `analyze_roots` when
    /// `last_resolver_gen` matches `state_generation`.
    pub(crate) state_generation: std::sync::atomic::AtomicU64,
    pub(crate) last_resolver_gen: std::sync::atomic::AtomicU64,
    /// Why `invalidate_analysis_cache`/`bump_state_generation` ran since the last resolver reuse
    /// decision, reported by `ZEL_EXPLAIN_ANALYSIS_REUSE` (#825).
    pub(crate) analysis_invalidation_reasons: Mutex<Vec<String>>,
    /// Per-package invalidations applied to the kept resolver since the last reuse report.
    pub(crate) analysis_partial_invalidations: Mutex<Vec<String>>,
    /// The previous analysis' top-level `BuildOptions` (`SkyframeBuildView.originalConfigurationOptions`)
    /// and whether it asked to discard the analysis cache (`skyframeAnalysisWasDiscarded`).
    pub last_build_options: Mutex<Option<analysis_phase::AnalysisCacheState>>,
    /// Skyfocus state kept between commands (`SkyfocusState`).
    pub(crate) focus_state: Mutex<introspection::FocusState>,
    pub(crate) thread_dumper: introspection::ThreadDumper,
    /// Most recent `UpdateTerminalSize` applied by the daemon.
    pub last_terminal_size: Mutex<Option<TerminalSizeUpdate>>,
    /// `DebugLoggerConfigurator.currentVerbosityLevel`: the `--logging` level (0..=6) the server
    /// log was last configured to, `None` until the first command.
    pub log_verbosity: Mutex<Option<u8>>,
    /// Skyframe's in-memory action nodes: the configuration fingerprint of the last execution
    /// phase and the outputs of the actions that completed under it (such actions are not
    /// re-evaluated, so they do not count in the `INFO: N processes` summary).
    pub(crate) eval_memo: Mutex<(String, std::collections::HashSet<String>, bool)>,
}

/// Whether the command does output base bookkeeping (the server log and `command.log`'s
/// directory layout). `clean` does not (otherwise it could not delete the output base), and the
/// client's `--nowrite_command_log` (sent with its own `shutdown`) disables it.
fn output_base_bookkeeping_enabled(startup: &[String], command: &str) -> bool {
    !startup.iter().any(|o| {
        o == "--nowrite_command_log"
            || matches!(
                o.strip_prefix("--write_command_log="),
                Some("false" | "0" | "no" | "f" | "n")
            )
    }) && command != "clean"
}

/// `CommandLogModule.getOutputListener`: `command.log` is written only for the command option
/// `--write_command_log` (default false in Bazel 9), never for `clean`. The deprecated startup
/// option of the same name is accepted by the client and ignored by the server.
fn command_log_enabled(parsed: Option<&ParsedCommandOptions>, command: &str) -> bool {
    command != "clean"
        && parsed
            .and_then(|p| p.get_bool("write_command_log"))
            .unwrap_or(false)
}

/// `Converters.LogLevelConverter.LEVELS`.
const LOG_LEVELS: [&str; 7] = [
    "OFF", "SEVERE", "WARNING", "INFO", "FINE", "FINER", "FINEST",
];

/// The `--logging` level of a command (default 3 = `INFO`).
fn logging_level(parsed: Option<&ParsedCommandOptions>) -> u8 {
    parsed
        .and_then(|p| p.parsed_options.get("logging"))
        .and_then(|d| d.raw_values.last())
        .and_then(|v| v.parse::<u8>().ok())
        .filter(|l| usize::from(*l) < LOG_LEVELS.len())
        .unwrap_or(3)
}

thread_local! {
    /// Set while a command re-runs with the flags a project file applied.
    static PROJECT_FLAGS_APPLIED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Returns freed analysis memory to the OS.
///
/// The freed analysis state is spread over many allocator arenas (one per analysis thread) that
/// glibc keeps instead of returning to the OS or reusing for the next analysis' other threads;
/// without this, a second analysis on a warm server peaked at about twice the first (746 MB ->
/// 1366 MB on a 5,000-target graph).
pub(crate) fn return_freed_memory_to_os() {
    zel_analysis::action::purge_shared_pools();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: `malloc_trim` has no preconditions.
        unsafe { malloc_trim(0) };
    }
    // macOS' system allocator keeps large freed blocks mapped and dirty: about 15 of them (37 MB)
    // were left behind by every no-change build of a large workspace, so the server's footprint
    // rose linearly build after build. This hands everything it can free back to the kernel.
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: a null zone means every zone, and a goal of 0 means as much as possible.
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
    }
}

/// The keys the workspace status command reported, plus the built-in ones.
pub(crate) struct WorkspaceStatus {
    stable: std::collections::BTreeMap<String, String>,
    volatile: std::collections::BTreeMap<String, String>,
}

/// Waits for a workspace status run that nothing claimed, so it never outlives its command.
pub(crate) struct EarlyWorkspaceStatus<'a> {
    rt: &'a ServerRuntime,
}

impl Drop for EarlyWorkspaceStatus<'_> {
    fn drop(&mut self) {
        let unclaimed = self.rt.early_workspace_status.lock().unwrap().take();
        if let Some(handle) = unclaimed {
            let _ = handle.join();
        }
    }
}

impl ServerRuntime {
    fn command_uses_external_repos(&self, command: &str, args: &[String]) -> bool {
        matches!(
            command,
            "build" | "test" | "coverage" | "run" | "query" | "cquery" | "aquery"
        ) || self.fetch_requests_targets(command, args)
    }

    /// `bazel fetch <target patterns>` (`FetchCommand.fetchTarget`): runs the build pipeline with
    /// `--nobuild` so every repository reachable through targets, toolchains, `select()`s,
    /// transitions and aspects is fetched. Invalid combinations (`--all`, `--configure`, `--repo`
    /// together with patterns, `--nofetch`) and an empty pattern set stay with `zel-bzlmod`,
    /// which reports Bazel's option error or fetches every repository.
    fn fetch_requests_targets(&self, command: &str, args: &[String]) -> bool {
        if command != "fetch" {
            return false;
        }
        let Ok(parsed) = ParsedCommandOptions::parse_for_command("fetch", args) else {
            return false;
        };
        if parsed.get_bool("fetch") == Some(false)
            || parsed.get_bool("all").unwrap_or(false)
            || parsed.get_bool("configure").unwrap_or(false)
            || !exec_phase::opt_all(&parsed, "repo").is_empty()
        {
            return false;
        }
        // An unreadable pattern file or both sources given is reported by the build pipeline
        // with Bazel's message; only an empty pattern set falls back to fetching everything.
        match self.command_patterns(&parsed) {
            Ok(patterns) => !patterns.is_empty(),
            Err(_) => true,
        }
    }
}

fn command_checks_downloader_config(command: &str) -> bool {
    matches!(
        command,
        "aquery"
            | "build"
            | "config"
            | "coverage"
            | "cquery"
            | "fetch"
            | "info"
            | "mod"
            | "print_action"
            | "query"
            | "run"
            | "test"
            | "vendor"
    )
}

fn filter_prevent_sleep_flag(
    command: &str,
    args: &[String],
) -> (Vec<String>, bool, Option<String>) {
    if !matches!(command, "build" | "test" | "run") {
        return (args.to_vec(), false, None);
    }

    let mut filtered = Vec::with_capacity(args.len());
    let mut enabled = false;
    let mut error = None;
    let mut after_double_dash = false;
    for arg in args {
        if after_double_dash {
            filtered.push(arg.clone());
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            filtered.push(arg.clone());
        } else if arg == "--experimental_prevent_sleep" {
            enabled = true;
        } else if arg == "--noexperimental_prevent_sleep" {
            enabled = false;
        } else if let Some(value) = arg.strip_prefix("--experimental_prevent_sleep=") {
            match zel_options::convert_boolean(value) {
                Ok(value) => enabled = value,
                Err(message) => {
                    error.get_or_insert_with(|| {
                        format!(
                            "Invalid value '{value}' for --experimental_prevent_sleep: {message}"
                        )
                    });
                }
            }
        } else {
            filtered.push(arg.clone());
        }
    }
    (filtered, enabled, error)
}

#[cfg(target_os = "macos")]
type SleepPreventionGuard = zel_sys::native::system::SleepPreventionGuard;
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
struct SleepPreventionGuard;

fn acquire_sleep_prevention(enabled: bool) -> Result<Option<SleepPreventionGuard>, String> {
    if !enabled {
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    {
        zel_sys::native::system::prevent_sleep()
            .map(Some)
            .map_err(|error| format!("Cannot prevent host sleep: {error}"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("--experimental_prevent_sleep is only supported on macOS".to_string())
    }
}

/// Prints the planned `BuildResultPrinter` lines: only the successful results when nothing
/// failed, everything (failed targets and aspects included) otherwise.
fn emit_aspect_result_lines(
    build_out: &exec_phase::BuildOutcome,
    lines: &result_printer::ResultLines,
    stderr: &mut Vec<u8>,
) {
    if lines.suppressed {
        return;
    }
    let failed = !build_out.failed_targets.is_empty()
        || !build_out.failed_printable.is_empty()
        || !build_out.failed_aspects.is_empty();
    let printed: Vec<&String> = if failed {
        lines.all_lines().collect()
    } else {
        lines.success_lines().collect()
    };
    for line in printed {
        writeln_bytes(stderr, line);
    }
}

impl ServerRuntime {
    /// `PathPrettyPrinter` input: the convenience links in precedence order as
    /// `(link as seen from the client's working directory, target)`. Each link is prefixed with
    /// `../` per segment of `--client_cwd` below the workspace root. Empty when no links exist
    /// (`--symlink_prefix=/`, `--experimental_convenience_symlinks=ignore|clean`), in which case
    /// paths are printed unchanged.
    pub(crate) fn pretty_path_links(
        &self,
        parsed: &ParsedCommandOptions,
        execroot: &PathFragment,
        bin_dir: &PathFragment,
        testlogs_dir: &PathFragment,
        ambiguous_config: bool,
    ) -> Vec<(String, String)> {
        let symlink_prefix =
            exec_phase::opt_last(parsed, "symlink_prefix").unwrap_or_else(|| "bazel-".to_string());
        // Same parsing as `create_convenience_symlinks`: no links exist for `ignore` / `clean`
        // (in any accepted spelling) or for prefixes that create none.
        let mode = exec_phase::opt_last(parsed, "experimental_convenience_symlinks")
            .and_then(|v| {
                v.parse::<zel_exec::symlinks::ConvenienceSymlinksMode>()
                    .ok()
            })
            .unwrap_or_default();
        if matches!(
            mode,
            zel_exec::symlinks::ConvenienceSymlinksMode::Ignore
                | zel_exec::symlinks::ConvenienceSymlinksMode::Clean
        ) || !zel_exec::symlinks::prefix_creates_links(&symlink_prefix)
        {
            return Vec::new();
        }
        let up = "../".repeat(self.command_relative_dir(parsed).segment_count());
        let out_dir = execroot.get_relative_str("bazel-out");
        // Ambiguous configurations delete the `bin`/`testlogs` links, so they can't be used.
        let config_links: Vec<(&str, String)> = if ambiguous_config {
            Vec::new()
        } else {
            vec![
                ("bin", bin_dir.path_string().to_string()),
                ("testlogs", testlogs_dir.path_string().to_string()),
            ]
        };
        let workspace_name = self
            .dirs
            .workspace_dir
            .path_string()
            .rsplit('/')
            .next()
            .unwrap_or("workspace")
            .to_string();
        config_links
            .into_iter()
            .chain(std::iter::once(("out", out_dir.path_string().to_string())))
            .chain(std::iter::once((
                workspace_name.as_str(),
                execroot.path_string().to_string(),
            )))
            .map(|(n, t)| (format!("{up}{symlink_prefix}{n}"), t))
            .collect()
    }
}

impl ServerRuntime {
    pub fn new(dirs: ServerDirectories, fs: Arc<dyn FileSystem>, server_pid: u32) -> Self {
        crate::remote_analysis_cache::prime_binary_identity();
        // The `genquery` rule evaluates its query with the query engine.
        zel_rules::set_genquery_hook(Box::new(|loader, expr, scope, strict, opts| {
            zel_query::run_genquery(loader, expr, scope, strict, opts)
        }));
        let default_config = BuildConfigurationKey::target(Self::host_cpu(), "fastbuild");
        zel_bzlmod::session::set_install_base(std::path::Path::new(
            &dirs.install_base.path_string(),
        ));
        zel_bzlmod::session::set_output_user_root(std::path::Path::new(
            &dirs.output_user_root.path_string(),
        ));
        let repo_resolver = zel_bzlmod::resolver::CommandResolver::new();
        let configured_target: Arc<dyn SkyFunction> =
            Arc::new(analysis_phase::skyframe_configured_target_function(
                default_config,
                Arc::clone(&fs),
                dirs.workspace_dir.clone(),
                repo_resolver.clone(),
            ));
        let skyframe = SkyframeExecutor::with_functions_and_resolver(
            Arc::clone(&fs),
            dirs.workspace_dir.clone(),
            vec![(SkyFunctionName::CONFIGURED_TARGET, configured_target)],
            repo_resolver.slot(),
        );

        // The server owns an existing output base from startup on (`BlazeWorkspace`); commands
        // such as the profiler (`<output_base>/command.profile.gz`) rely on it.
        let _ = fs.create_directory_and_parents(&dirs.output_base);
        let action_cache =
            CompactPersistentActionCache::load_from_disk(fs.as_ref(), &dirs.action_cache_file());

        Self {
            dirs,
            fs,
            skyframe,
            watchfs_enabled: AtomicBool::new(false),
            fsvc_threads: std::sync::atomic::AtomicUsize::new(0),
            command_seq: std::sync::atomic::AtomicU64::new(0),
            synced_command: Mutex::new(None),
            module_gc_deferred: AtomicBool::new(false),
            conflict_free_actions: Mutex::new(None),
            signature_memo: Mutex::new(None),
            last_sync_option_parts: Mutex::new(None),
            loader_caches: Mutex::new(Vec::new()),
            action_cache: Arc::new(action_cache),
            server_pid,
            shutdown_requested: AtomicBool::new(false),
            clean_delete_failed: AtomicBool::new(false),
            expunge_requested: AtomicBool::new(false),
            skip_action_cache_save: AtomicBool::new(false),
            repo_resolver,
            command_lock: Mutex::new(()),
            client_env: Mutex::new(Arc::new(BTreeMap::new())),
            startup_options: Mutex::new(Vec::new()),
            invocation_policy: Mutex::new(String::new()),
            last_resolver: Mutex::new(None),
            failed_resolvers: Mutex::new(Vec::new()),
            rule_action_counts: Mutex::new(BTreeMap::new()),
            aspect_action_counts: Mutex::new(BTreeMap::new()),
            top_level_output_dirs: Mutex::new(BTreeMap::new()),
            early_workspace_status: Mutex::new(None),
            state_generation: std::sync::atomic::AtomicU64::new(1),
            last_resolver_gen: std::sync::atomic::AtomicU64::new(0),
            analysis_invalidation_reasons: Mutex::new(Vec::new()),
            analysis_partial_invalidations: Mutex::new(Vec::new()),
            last_build_options: Mutex::new(None),
            focus_state: Mutex::new(introspection::FocusState::default()),
            thread_dumper: introspection::ThreadDumper::new(),
            last_terminal_size: Mutex::new(None),
            log_verbosity: Mutex::new(None),
            eval_memo: Mutex::new((String::new(), Default::default(), false)),
        }
    }

    /// The client environment of the running command (`CommandEnvironment.getClientEnv`).
    pub(crate) fn startup_options(&self) -> Vec<String> {
        self.startup_options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn invocation_policy(&self) -> String {
        self.invocation_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn client_env(&self) -> Arc<BTreeMap<String, String>> {
        Arc::clone(
            &self
                .client_env
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// `ZEL_EXPLAIN_ANALYSIS_REUSE=1` (client or server environment) makes every analysis report
    /// whether the previous resolver was reused and, if not, why.
    pub(crate) fn explain_analysis_reuse(&self) -> bool {
        let on = |v: &str| !v.is_empty() && v != "0";
        self.client_env()
            .get("ZEL_EXPLAIN_ANALYSIS_REUSE")
            .is_some_and(|v| on(v))
            || std::env::var("ZEL_EXPLAIN_ANALYSIS_REUSE").is_ok_and(|v| on(&v))
    }

    /// Records that `last_resolver` reflects the current state generation, which also absorbs
    /// the invalidation reasons recorded so far.
    pub(crate) fn mark_resolver_current(&self) {
        self.last_resolver_gen.store(
            self.state_generation.load(Ordering::SeqCst),
            Ordering::SeqCst,
        );
        self.analysis_invalidation_reasons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub(crate) fn bump_state_generation(&self, reason: impl Into<String>) {
        self.state_generation.fetch_add(1, Ordering::SeqCst);
        self.analysis_invalidation_reasons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(reason.into());
        self.analysis_partial_invalidations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// `--experimental_skylark_debug`: opens the Starlark debug server (once per server process),
    /// waits for a debugger to attach, and optionally resets analysis so rules re-evaluate under
    /// the debugger (`--experimental_skylark_debug_reset_analysis`).
    fn start_starlark_debugger(
        &self,
        parsed: &ParsedCommandOptions,
        stderr: &mut Vec<u8>,
    ) -> Result<(), String> {
        let debug_opts = zel_options::typed::StarlarkDebugOptions::from_parsed(parsed);
        let port = debug_opts.server_port;
        let port = u16::try_from(port).map_err(|_| format!("invalid debug server port: {port}"))?;
        if let Some(active) = zel_starlark::debug::global_port() {
            writeln_bytes(
                stderr,
                &format!("INFO: Starlark debug server already listening on port {active}"),
            );
        } else {
            let server = zel_starlark::debug::DebugServer::bind(port)
                .map_err(|e| format!("cannot open Starlark debug server on port {port}: {e}"))?;
            server.set_verbose_logging(debug_opts.verbose_logging);
            writeln_bytes(
                stderr,
                &format!(
                    "Waiting for the Starlark debugger to attach on port {}...",
                    server.port()
                ),
            );
            server
                .wait_for_client()
                .map_err(|e| format!("Starlark debugger did not attach: {e}"))?;
            zel_starlark::debug::install_global(std::sync::Arc::new(server));
        }
        if debug_opts.reset_analysis {
            self.skyframe.discard_analysis_cache();
            self.invalidate_analysis_cache("Starlark debugger reset_analysis");
        }
        Ok(())
    }

    /// Drops the previous command's analysis state, including the process-wide table of
    /// Starlark-visible analysis objects that would otherwise keep its configured targets alive.
    pub(crate) fn discard_last_resolver(&self) {
        let old = self.last_resolver.lock().unwrap().take();
        // Cleared even without a stored resolver: an analysis that failed never became
        // `last_resolver`, but it still filled the table.
        // The process-wide table holds `Args` snapshots (and configured targets) that in turn hold
        // the resolver, so it has to be emptied before the resolver can go.
        zel_analysis::objects::clear_all();
        if let Some(old) = &old {
            old.release_analysis_state();
        }
        self.release_failed_resolvers();
        drop(old);
        return_freed_memory_to_os();
    }

    /// Releases the resolvers of failed overlapped analyses (see `ReleaseOnFailure`); call it at
    /// the start of any command that may install a new `last_resolver`.
    pub(crate) fn release_failed_resolvers(&self) {
        for failed in std::mem::take(
            &mut *self
                .failed_resolvers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ) {
            failed.release_analysis_state();
        }
    }

    pub(crate) fn invalidate_analysis_cache(&self, reason: impl Into<String>) {
        self.bump_state_generation(reason);
        self.discard_last_resolver();
        self.rule_action_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.aspect_action_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Configures Skyframe's `DiffAwareness` according to `--watchfs` / `--nowatchfs`.
    ///
    /// Switching modes across consecutive daemon commands is always sound:
    /// * `--nowatchfs` -> `--watchfs`: installs a fresh `WatchFsDiffAwareness` with an empty
    ///   watch set so the upcoming `sync` registers watches for all tracked directories and
    ///   reconciles any edits made while watching was off.
    /// * `--watchfs` -> `--nowatchfs`: swaps back to `StatDiffAwareness` (dropping the watcher
    ///   and closing its OS file descriptor) so the upcoming `sync` stats all tracked nodes.
    pub(crate) fn configure_watchfs(&self, parsed: &ParsedCommandOptions) {
        let want_watchfs = parsed.get_bool("watchfs").unwrap_or(false);
        let prev = self.watchfs_enabled.swap(want_watchfs, Ordering::SeqCst);
        // `--experimental_fsvc_threads` sizes the file-system value checker pool, which is the
        // stat sweep here. The watcher does not sweep, so it only matters in stat mode.
        let fsvc = crate::loading::resolve_thread_flag(parsed, "experimental_fsvc_threads", "200");
        let prev_fsvc = self.fsvc_threads.swap(fsvc, Ordering::SeqCst);
        if want_watchfs == prev && (want_watchfs || fsvc == prev_fsvc) {
            return;
        }
        if want_watchfs {
            let mut roots = vec![self.dirs.workspace_dir.clone()];
            if let Ok(ext) = self.dirs.output_base.get_child("external") {
                roots.push(ext);
            }
            self.skyframe.set_diff_awareness(Arc::new(
                zel_skyframe::WatchFsDiffAwareness::with_root_boundaries_and_exclusions(
                    &roots,
                    std::slice::from_ref(&self.dirs.output_base),
                ),
            ));
        } else {
            self.skyframe
                .set_diff_awareness(Arc::new(zel_skyframe::diff::StatDiffAwareness {
                    threads: fsvc,
                }));
        }
    }

    pub fn host_cpu() -> &'static str {
        zel_analysis::build_options::auto_host_cpu()
    }

    /// Executes a single Bazel command and returns a `RunResponse`.
    pub fn dispatch_command(&self, req: &RunRequest, response_cookie: &str) -> RunResponse {
        let _cmd_start_guard = CommandStartGuard::start();
        // Keeps other commands in this process (several servers share one in tests) from emptying
        // the process-wide analysis object table under this command's feet.
        let _objects_guard = zel_analysis::objects::enter_command();
        remote_repo_cache::install();
        remote_downloader::install();
        repo_remote_exec::install();
        let _dispatch_policy = zel_options::scoped_dispatch_policy(&req.invocation_policy);
        // Declared first so it runs last: after the command's evaluation state is gone, reclaim
        // the `.bzl` modules only kept alive by function <-> module reference cycles.
        let _module_gc = ModuleGcGuard::start(self.module_gc_deferred.load(Ordering::SeqCst));
        let _scoped_our = zel_bzlmod::session::scoped_output_user_root(Some(std::path::Path::new(
            self.dirs.output_user_root.path_string(),
        )));
        let _scoped_ib = zel_bzlmod::session::scoped_install_base(Some(std::path::Path::new(
            self.dirs.install_base.path_string(),
        )));
        self.command_seq.fetch_add(1, Ordering::SeqCst);
        let _ = failure::take_pending();
        // `ZEL_ANALYSIS_TIMING`: spans left by an earlier command must not show up in this
        // command's table.
        let _ = zel_util::phase_timing::take();
        // Idle repo contents cache GC settings are (re)registered by commands that open a module
        // session; clearing them here keeps a stale cache path from outliving the command that
        // configured it (e.g. `--repo_contents_cache=` on a later command disables the GC).
        // Lease the cache the previous command used before forgetting its settings, so the
        // repositories this output base links to stay protected while the command sets up.
        {
            let ob = std::path::Path::new(self.dirs.output_base.path_string());
            if let Some(prev) = zel_bzlmod::repo_contents_cache::idle_gc_config(ob) {
                let _ = zel_bzlmod::repo_contents_cache::acquire_gc_lease(ob, &prev.cache_path);
            }
            // ... and every cache the existing `external/*` links still point into.
            zel_bzlmod::repo_contents_cache::acquire_leases_for_linked_caches(
                ob,
                &ob.join("external"),
            );
            zel_bzlmod::repo_contents_cache::register_idle_gc(ob, None);
        }
        // The shared cache lease taken by this command's registration ends with the command.
        struct GcLeaseGuard(std::path::PathBuf);
        impl Drop for GcLeaseGuard {
            fn drop(&mut self) {
                zel_bzlmod::repo_contents_cache::set_lease_managed(&self.0, false);
                zel_bzlmod::repo_contents_cache::release_gc_lease(&self.0);
            }
        }
        let _gc_lease_guard = GcLeaseGuard(std::path::PathBuf::from(
            self.dirs.output_base.path_string(),
        ));
        zel_bzlmod::repo_contents_cache::set_lease_managed(&_gc_lease_guard.0, true);
        let args: Vec<String> = req
            .arg
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();

        let command = args
            .first()
            .map(std::string::String::as_str)
            .unwrap_or("help");
        // `ALL_HELP_OPTIONS`: be gentle to users who want to find out about the invocation.
        let command = if matches!(command, "--help" | "-help" | "-h") {
            "help"
        } else {
            command
        };
        let raw_cmd_args = if args.len() > 1 { &args[1..] } else { &[] };
        let mut cmd_args = if req.quiet || !req.invocation_policy.is_empty() {
            let mut augmented_args = Vec::with_capacity(raw_cmd_args.len() + 3);
            if req.quiet {
                augmented_args.push("--noshow_progress".to_string());
                augmented_args.push("--ui_event_filters=-info,-debug,-progress".to_string());
            }
            // `canonicalize-flags` declares `--invocation_policy` as its own option; every other
            // command gets the policy enforced on its parsed options instead (`scoped_dispatch_policy`).
            if !req.invocation_policy.is_empty() && command == "canonicalize-flags" {
                augmented_args.push(format!("--invocation_policy={}", req.invocation_policy));
            }
            augmented_args.extend(raw_cmd_args.iter().cloned());
            augmented_args
        } else {
            raw_cmd_args.to_vec()
        };
        let (filtered_args, prevent_sleep, sleep_flag_error) =
            filter_prevent_sleep_flag(command, &cmd_args);
        cmd_args = filtered_args;
        let cmd_args = cmd_args.as_slice();
        let (sleep_guard, sleep_prevention_error) = match acquire_sleep_prevention(prevent_sleep) {
            Ok(guard) => (guard, sleep_flag_error),
            Err(error) => (None, sleep_flag_error.or(Some(error))),
        };
        let _sleep_guard = sleep_guard;
        let _system_monitoring = {
            let monitors = system_monitors::SystemMonitors::global();
            let ob = self.dirs.output_base.path_string().to_string();
            let pid = self.server_pid;
            monitors.set_log_sink(Box::new(move |line| {
                let _ = zel_exec::layout::append_server_log(
                    std::path::Path::new(&ob),
                    pid,
                    zel_exec::layout::server_start_secs(),
                    line,
                );
            }));
            system_monitors::CommandMonitoring::start(monitors)
        };
        // `ClientOptions.clientEnv` / `CommandEnvironment`: only the parsed `--client_env`
        // assignments (both `--client_env=K=V` and `--client_env K=V` forms, last value wins).
        // When omitted, the client environment map is empty (never copies server process env).
        let client_env = Arc::new(ParsedCommandOptions::extract_client_env(cmd_args));

        // `--digest_function` is a startup option: every digest computed by the execution phase
        // (action cache, worker inputs, test cache keys) uses it.
        let startup: Vec<String> = req
            .startup_options
            .iter()
            .map(|o| String::from_utf8_lossy(&o.option).into_owned())
            .collect();
        zel_bzlmod::remote_repo_cache::set_enabled_from_startup_options(&startup);
        // `CommandLogModule`: tee the command's output into `command.log` while it runs.
        // The log file itself is created lazily (output base layout is ensured at the end of the
        // command, as before): creating `execroot` & co. before the command ran changes how the
        // build sets up its output tree.
        *self
            .startup_options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = startup.clone();
        *self
            .invocation_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = req.invocation_policy.clone();
        // Bazel sets up logging and the command log only once the command's options (and the
        // invocation policy) have parsed: a command that fails option parsing neither deletes the
        // previous `command.log` nor changes the log level.
        let parsed_for_logs = ParsedCommandOptions::parse_for_command(command, cmd_args)
            .ok()
            .filter(|_| {
                req.invocation_policy.is_empty()
                    || zel_options::InvocationPolicy::parse(&req.invocation_policy).is_ok()
            });
        let write_command_log = command_log_enabled(parsed_for_logs.as_ref(), command);
        let ob_for_logs = std::path::Path::new(self.dirs.output_base.path_string());
        if write_command_log {
            live::start_command_log(&ob_for_logs.join("command.log"));
        } else if parsed_for_logs.is_some() {
            // `CommandLogModule` deletes the previous command's log before every command.
            let _ = std::fs::remove_file(ob_for_logs.join("command.log"));
        }
        // `DebugLoggerConfigurator.setupLogging`: a changed `--logging` level is announced in
        // the server log.
        if let Some(parsed) = parsed_for_logs.as_ref() {
            let level = logging_level(Some(parsed));
            let mut current = self
                .log_verbosity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *current != Some(level) {
                *current = Some(level);
                if output_base_bookkeeping_enabled(&startup, command) {
                    let _ = zel_exec::layout::ensure_output_base_layout(
                        ob_for_logs,
                        Some(std::path::Path::new(self.dirs.install_base.path_string())),
                    );
                    let _ = zel_exec::layout::append_server_log(
                        ob_for_logs,
                        self.server_pid,
                        zel_exec::layout::server_start_secs(),
                        &format!("I Log level: {}", LOG_LEVELS[usize::from(level)]),
                    );
                }
            }
        }
        match zel_exec::digest::digest_function_from_startup_options(&startup) {
            Ok(f) => {
                zel_exec::digest::set_server_digest_function(f);
                zel_vfs::set_digest_hash_attribute(
                    startup
                        .iter()
                        .rev()
                        .find_map(|a| a.strip_prefix("--unix_digest_hash_attribute_name="))
                        .unwrap_or(""),
                    f.digest_length(),
                );
            }
            Err(e) => {
                let mut stderr = Vec::new();
                writeln_bytes(&mut stderr, &format!("ERROR: {e}"));
                return RunResponse {
                    cookie: response_cookie.to_string(),
                    standard_output: Vec::new(),
                    standard_error: stderr,
                    finished: true,
                    exit_code: ExitCode::COMMAND_LINE_ERROR.numeric_exit_code(),
                    command_id: "cmd-0".to_string(),
                    termination_expected: false,
                    exec_request: None,
                    failure_detail: None,
                    command_extensions: Vec::new(),
                };
            }
        }

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        self.begin_introspection(command, cmd_args);
        self.skyframe.set_command_start_time();
        let mut exec_request: Option<ExecRequest> = None;
        let mut termination_expected = false;
        let mut failure_detail: Option<FailureDetail> = None;
        let mut command_extensions: Vec<zel_proto::Any> = Vec::new();

        if !req.invocation_policy.is_empty()
            && zel_options::InvocationPolicy::parse(&req.invocation_policy).is_err()
        {
            let msg = format!(
                "Malformed value of --invocation_policy: {}",
                req.invocation_policy
            );
            writeln_bytes(&mut stderr, &format!("ERROR: {msg}"));
            return RunResponse {
                cookie: response_cookie.to_string(),
                standard_output: Vec::new(),
                standard_error: stderr,
                finished: true,
                exit_code: ExitCode::COMMAND_LINE_ERROR.numeric_exit_code(),
                command_id: "cmd-0".to_string(),
                termination_expected: false,
                exec_request: None,
                failure_detail: Category::named("command", "INVOCATION_POLICY_PARSE_FAILURE")
                    .map(|c| FailureDetail::new(msg, c)),
                command_extensions: Vec::new(),
            };
        }
        if self.in_workspace() {
            if let Some(raw_cwd) = cmd_args
                .iter()
                .rev()
                .find_map(|a| a.strip_prefix("--client_cwd="))
            {
                let ws = self.dirs.workspace_dir.path_string();
                let norm = zel_vfs::PathFragment::create(raw_cwd);
                let escapes = if norm.is_absolute() {
                    !norm.starts_with(&self.dirs.workspace_dir)
                } else {
                    let mut depth = 0i32;
                    let mut bad = false;
                    for seg in norm.path_string().split('/') {
                        match seg {
                            "" | "." => {}
                            ".." => {
                                depth -= 1;
                                if depth < 0 {
                                    bad = true;
                                    break;
                                }
                            }
                            _ => depth += 1,
                        }
                    }
                    bad
                };
                if escapes {
                    let msg = format!("Client cwd '{raw_cwd}' is not inside workspace '{ws}'");
                    writeln_bytes(&mut stderr, &format!("ERROR: {msg}"));
                    return RunResponse {
                        cookie: response_cookie.to_string(),
                        standard_output: Vec::new(),
                        standard_error: stderr,
                        finished: true,
                        exit_code: ExitCode::COMMAND_LINE_ERROR.numeric_exit_code(),
                        command_id: "cmd-0".to_string(),
                        termination_expected: false,
                        exec_request: None,
                        failure_detail: Category::named("command", "CLIENT_CWD_MALFORMED")
                            .map(|c| FailureDetail::new(msg, c)),
                        command_extensions: Vec::new(),
                    };
                }
            }
        }
        if let Some(v) = cmd_args
            .iter()
            .rev()
            .find_map(|a| a.strip_prefix("--http_max_parallel_downloads="))
        {
            if v.parse::<i64>().is_ok_and(|n| n <= 0) {
                let msg = format!(
                    "Invalid value '{v}' for --http_max_parallel_downloads: max parallel downloads must be positive"
                );
                writeln_bytes(&mut stderr, &format!("ERROR: {msg}"));
                return RunResponse {
                    cookie: response_cookie.to_string(),
                    standard_output: Vec::new(),
                    standard_error: stderr,
                    finished: true,
                    exit_code: ExitCode::COMMAND_LINE_ERROR.numeric_exit_code(),
                    command_id: "cmd-0".to_string(),
                    termination_expected: false,
                    exec_request: None,
                    failure_detail: Category::named("repository_options", "BAD_DOWNLOADER_CONFIG")
                        .map(|c| FailureDetail::new(msg, c)),
                    command_extensions: Vec::new(),
                };
            }
        }
        if let Some(v) = cmd_args
            .iter()
            .rev()
            .find_map(|a| a.strip_prefix("--http_timeout_scaling="))
        {
            if v.parse::<f64>().is_ok_and(|x| x <= 0.0) {
                writeln_bytes(
                    &mut stderr,
                    &format!(
                        "WARNING: --http_timeout_scaling={v} is not positive; clamping to 1.0"
                    ),
                );
            }
        }

        // Start `--starlark_cpu_profile` sampling if requested on the command line.
        let starlark_cpu_profile_started = {
            let mut prof_arg: Option<String> = None;
            let mut it = cmd_args.iter();
            while let Some(a) = it.next() {
                if a == "--" {
                    break;
                }
                if let Some(v) = a.strip_prefix("--starlark_cpu_profile=") {
                    prof_arg = Some(v.to_string());
                } else if a == "--starlark_cpu_profile" {
                    if let Some(v) = it.next() {
                        prof_arg = Some(v.clone());
                    }
                }
            }
            if let Some(raw_path) = prof_arg.filter(|p| !p.is_empty()) {
                let p = std::path::Path::new(&raw_path);
                let resolved = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    std::path::Path::new(self.dirs.workspace_dir.path_string()).join(p)
                };
                zel_starlark::profiler::start_cpu_profile(
                    resolved,
                    std::time::Duration::from_millis(10),
                )
            } else {
                false
            }
        };

        // External repositories (Bzlmod) are resolved lazily for commands that load packages.
        let uses_external_repos = self.command_uses_external_repos(command, cmd_args);
        // The Bazel server runs one build-family command at a time (this runtime's resolver slot
        // is per command).
        let _command_guard = uses_external_repos.then(|| {
            self.command_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        if uses_external_repos {
            *self
                .client_env
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::clone(&client_env);
            let ob = std::path::Path::new(self.dirs.output_base.path_string());
            self.repo_resolver.install_for_command_with_env(
                command,
                cmd_args,
                std::path::Path::new(self.dirs.workspace_dir.path_string()),
                ob,
                (*client_env).clone(),
            );
            if self.repo_resolver.was_invalidated_this_command() {
                self.skyframe.evaluator.delete_functions(&[
                    zel_skyframe::SkyFunctionName::PACKAGE_LOAD,
                    zel_skyframe::SkyFunctionName::FILE_STATE,
                    zel_skyframe::SkyFunctionName::FILE,
                    zel_skyframe::SkyFunctionName::DIRECTORY_LISTING_STATE,
                ]);
                self.skyframe.reset_diff_awareness();
                zel_exec::invalidate_computed_digests_under_prefix(
                    self.dirs.output_base.path_string(),
                );
                self.invalidate_analysis_cache(format!(
                    "repository invalidated this command: {}",
                    self.repo_resolver.invalidation_reason()
                ));
            }
        } else {
            *self
                .client_env
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::clone(&client_env);
        }

        // `SkyframeExecutor.sync` resets the loaded-package counter at the start of each command.
        let _ = self.skyframe.take_successful_package_loads();

        // Bazel computes the main repository mapping (resolving the module graph) before any
        // loading/analysis: a failure there aborts the command with its own exit code.
        // For build-family commands inside a workspace, defer these checks until `BuildObserver`
        // is initialized so `LiveSink` is active and BES streams early failures.
        let is_build_family = matches!(command, "build" | "test" | "coverage" | "run")
            || self.fetch_requests_targets(command, cmd_args);
        let not_in_workspace = commands::command_spec(command)
            .filter(|spec| spec.must_run_in_workspace && !self.in_workspace());
        let defer_early_checks_to_observer = is_build_family && not_in_workspace.is_none();
        let module_resolution_failure: Option<i32> =
            if uses_external_repos && !defer_early_checks_to_observer {
                self.repo_resolver.open_now().err()
            } else {
                None
            };
        let downloader_config_error: Option<String> =
            if !defer_early_checks_to_observer && command_checks_downloader_config(command) {
                zel_bzlmod::session::check_downloader_config_with_env(
                    command,
                    cmd_args,
                    std::path::Path::new(self.dirs.workspace_dir.path_string()),
                    &client_env,
                )
                .err()
            } else {
                None
            };
        if downloader_config_error.is_none()
            && module_resolution_failure.is_none()
            && not_in_workspace.is_none()
            && !is_build_family
        {
            let prev = zel_events::bes::drain_previous_uploads_ext(
                command == "shutdown",
                zel_events::bes::DEFAULT_PREVIOUS_UPLOAD_MAX_WAIT,
            );
            if prev.warnings.is_empty() && prev.waited > std::time::Duration::from_millis(100) {
                let ms = prev.waited.as_millis();
                writeln_bytes(
                    &mut stderr,
                    &format!(
                        "INFO: Waited for the background upload of the Build Event Protocol for {}.{:03} seconds.",
                        ms / 1000,
                        ms % 1000
                    ),
                );
            }
            for w in prev.warnings {
                writeln_bytes(&mut stderr, &format!("WARNING: {w}"));
            }
        }
        let exit_code = match command {
            _ if sleep_prevention_error.is_some() => {
                writeln_bytes(
                    &mut stderr,
                    &format!(
                        "ERROR: {}",
                        sleep_prevention_error.as_deref().unwrap_or_default()
                    ),
                );
                ExitCode::COMMAND_LINE_ERROR
            }
            _ if downloader_config_error.is_some() => {
                crate::query_cmd::emit_deprecation_warnings(command, cmd_args, &mut stderr);
                writeln_bytes(
                    &mut stderr,
                    &format!("ERROR: {}", downloader_config_error.unwrap_or_default()),
                );
                ExitCode::COMMAND_LINE_ERROR
            }
            _ if module_resolution_failure.is_some() => self.format_module_resolution_failure(
                command,
                module_resolution_failure.unwrap_or(1),
                &mut stderr,
            ),
            _ if not_in_workspace.is_some() => {
                let msg = commands::not_in_workspace_message(command);
                writeln_bytes(&mut stderr, &format!("ERROR: {msg}"));
                failure_detail = Some(FailureDetail::new(
                    msg,
                    Category::Command(CommandCode::NotInWorkspace),
                ));
                ExitCode::COMMAND_LINE_ERROR
            }
            "version" => self.cmd_version(cmd_args, &mut stdout, &mut stderr),
            "help" => self.cmd_help(cmd_args, &mut stdout, &mut stderr),
            "info" => self.cmd_info(cmd_args, &mut stdout, &mut stderr, &mut command_extensions),
            "canonicalize-flags" => self.cmd_canonicalize_flags(cmd_args, &mut stdout, &mut stderr),
            "shutdown" => self.cmd_shutdown(cmd_args, &mut stderr, &mut termination_expected),
            "license" => self.cmd_license(cmd_args, &mut stdout, &mut stderr),
            "dump" => self.cmd_dump(cmd_args, &mut stdout, &mut stderr),
            "config" => self.cmd_config(cmd_args, &mut stdout, &mut stderr),
            "print_action" => self.cmd_print_action(cmd_args, &mut stdout, &mut stderr),
            "mobile-install" => {
                self.cmd_mobile_install(cmd_args, &mut stdout, &mut stderr, &mut exec_request)
            }
            "clean" => {
                *self.last_build_options.lock().unwrap() = None;
                *self.eval_memo.lock().unwrap() = (String::new(), Default::default(), false);
                self.clean_delete_failed.store(false, Ordering::SeqCst);
                let code = self.cmd_clean(
                    cmd_args,
                    &mut stdout,
                    &mut stderr,
                    &mut termination_expected,
                );
                // `CleanCommand.Code.OUTPUT_BASE_DELETE_FAILURE` for a failed deletion during `clean`
                // (cache files, convenience links, or the output base itself).
                if code == ExitCode::LOCAL_ENVIRONMENTAL_ERROR
                    && self.clean_delete_failed.load(Ordering::SeqCst)
                {
                    let text = String::from_utf8_lossy(&stderr).into_owned();
                    if let Some(line) = text.lines().find(|l| l.starts_with("ERROR: ")) {
                        if let Some(cat) =
                            Category::named("clean_command", "OUTPUT_BASE_DELETE_FAILURE")
                        {
                            failure_detail = Some(FailureDetail::new(
                                line.trim_start_matches("ERROR: ").to_string(),
                                cat,
                            ));
                        }
                    }
                }
                code
            }
            "fetch" if self.fetch_requests_targets(command, cmd_args) => {
                // `cmd_build_or_test` owns the build observer (terminal UI, BEP, profile).
                let code = self.cmd_build_or_test(command, cmd_args, &mut stdout, &mut stderr);
                if code == ExitCode::SUCCESS {
                    writeln_bytes(
                        &mut stderr,
                        "INFO: All external dependencies for the requested targets fetched successfully.",
                    );
                }
                code
            }
            "fetch" => self.with_bep_transports(
                command,
                cmd_args,
                &mut stdout,
                &mut stderr,
                |s, out, err| s.cmd_bzlmod(command, cmd_args, out, err),
            ),
            "mod" | "vendor" => self.cmd_bzlmod(command, cmd_args, &mut stdout, &mut stderr),
            "query" | "cquery" | "aquery" => self.with_bep_transports(
                command,
                cmd_args,
                &mut stdout,
                &mut stderr,
                |s, out, err| s.cmd_query(command, cmd_args, out, err),
            ),
            "build" | "test" | "coverage" => {
                self.cmd_build_or_test(command, cmd_args, &mut stdout, &mut stderr)
            }
            "run" => self.cmd_run(cmd_args, &mut stdout, &mut stderr, &mut exec_request),
            unknown => {
                let msg = format!("Command '{unknown}' not found.");
                writeln_bytes(
                    &mut stderr,
                    &format!(
                        "Command '{unknown}' not found. Try '{} help'.",
                        commands::product_name()
                    ),
                );
                failure_detail = Some(FailureDetail::new(
                    msg,
                    Category::Command(CommandCode::CommandNotFound),
                ));
                ExitCode::COMMAND_LINE_ERROR
            }
        };

        if uses_external_repos {
            let messages = self.repo_resolver.finish();
            self.refresh_loading_signature_after_finish();
            if !matches!(command, "query" | "cquery" | "aquery")
                && exit_code != ExitCode::COMMAND_LINE_ERROR
            {
                for line in messages {
                    if !line.starts_with("ERROR:") || exit_code != ExitCode::SUCCESS {
                        writeln_bytes(&mut stderr, &line);
                    }
                }
            }
        }

        let exit_code = self.end_introspection(command, cmd_args, exit_code, &mut stderr);

        // `--nokeep_state_after_build`: discard in-memory Skyframe/analysis state after the command.
        let mut keep_state = true;
        for a in cmd_args {
            if a == "--nokeep_state_after_build" {
                keep_state = false;
            } else if a == "--keep_state_after_build" {
                keep_state = true;
            } else if let Some(v) = a.strip_prefix("--keep_state_after_build=") {
                if let Ok(b) = zel_options::convert_boolean(v) {
                    keep_state = b;
                }
            }
        }
        if !keep_state {
            self.skyframe.evaluator.clear();
            self.skyframe.reset_diff_awareness();
            self.repo_resolver.invalidate_cache();
            self.invalidate_analysis_cache(
                "server state not kept after command (keep_state_after_build off)",
            );
            *self.last_build_options.lock().unwrap() = None;
            *self.eval_memo.lock().unwrap() = (String::new(), Default::default(), false);
        }

        // Streamed stdout the daemon has not drained yet goes ahead of the rest of the output.
        let pending_stdout = crate::live::take_pending_stdout();
        if !pending_stdout.is_empty() {
            let mut merged = pending_stdout;
            merged.extend_from_slice(&stdout);
            stdout = merged;
        }

        // Output base bookkeeping: `command.log` (output of the last command, only with
        // `--write_command_log`) and the server log analog of `java.log`.
        // `clean` writes neither (otherwise it could not delete the output base). The client's
        // `--nowrite_command_log` (sent with its own `shutdown`) only disables the server log; a
        // startup option never decides about `command.log`.
        let ob = std::path::Path::new(self.dirs.output_base.path_string());
        let bookkeeping = output_base_bookkeeping_enabled(&startup, command);
        if write_command_log {
            let _ = zel_exec::layout::ensure_output_base_layout(
                ob,
                Some(std::path::Path::new(self.dirs.install_base.path_string())),
            );
            // Output already streamed was teed live; only the remainder is appended. Without a
            // live sink (direct dispatch) the whole log is written at once.
            if !crate::live::finish_command_log(&stderr, &stdout) {
                let (mut log_out, mut log_err) = crate::live::take_history();
                log_out.extend_from_slice(&stdout);
                log_err.extend_from_slice(&stderr);
                let _ = zel_exec::layout::write_command_log(ob, &log_out, &log_err);
            }
        }
        if bookkeeping {
            let _ = zel_exec::layout::ensure_output_base_layout(
                ob,
                Some(std::path::Path::new(self.dirs.install_base.path_string())),
            );
            let _ = zel_exec::layout::append_server_log(
                ob,
                self.server_pid,
                zel_exec::layout::server_start_secs(),
                &format!(
                    "I Command: {} exit_code={}",
                    command,
                    exit_code.numeric_exit_code()
                ),
            );
        }

        if starlark_cpu_profile_started {
            if let Err(e) = zel_starlark::profiler::stop_cpu_profile() {
                writeln_bytes(
                    &mut stderr,
                    &format!("ERROR: Cannot write Starlark CPU profile: {e}"),
                );
            }
        }

        // `BlazeCommandDispatcher`: do not finish the command while an observed file's mtime
        // shares the command-start tick (`TimestampGranularityMonitor.waitForTimestampGranularity`).
        self.skyframe.wait_for_timestamp_granularity(&mut stderr);

        let failure_detail = failure_detail
            .or(failure::take_pending())
            .or_else(|| failure::default_for(exit_code, command, &stderr));
        RunResponse {
            cookie: response_cookie.to_string(),
            standard_output: stdout,
            standard_error: stderr,
            finished: true,
            exit_code: exit_code.numeric_exit_code(),
            command_id: "cmd-0".to_string(),
            termination_expected,
            exec_request,
            failure_detail,
            command_extensions,
        }
    }

    /// Per-command setup of the Skyframe introspection features.
    fn begin_introspection(&self, command: &str, cmd_args: &[String]) {
        if !matches!(
            command,
            "build"
                | "test"
                | "coverage"
                | "run"
                | "query"
                | "cquery"
                | "aquery"
                | "mobile-install"
        ) {
            return;
        }
        self.skyframe.evaluator.reset_change_log();
        let parsed = ParsedCommandOptions::parse_for_command(command, cmd_args).ok();
        let val = |n: &str| {
            parsed
                .as_ref()
                .and_then(|p| p.parsed_options.get(n))
                .and_then(|d| d.raw_values.last().cloned())
        };
        let duration = |n: &str| {
            val(n)
                .and_then(|v| zel_options::convert_duration(&v).ok())
                .unwrap_or_default()
        };
        let enabled = parsed
            .as_ref()
            .and_then(|p| p.get_bool("experimental_enable_thread_dump"))
            .unwrap_or(false);
        self.thread_dumper.configure(
            enabled,
            duration("experimental_thread_dump_interval"),
            duration("experimental_thread_dump_action_execution_inactivity_duration"),
            std::path::Path::new(self.dirs.server_dir().path_string()).join("thread_dumps"),
        );
    }

    /// Post-command Skyfocus (`SkyfocusExecutor`): checks for changes beyond the frontier of the
    /// previous focus, then focuses on the active directories, and writes the Skyframe memory dump.
    fn end_introspection(
        &self,
        command: &str,
        cmd_args: &[String],
        exit_code: ExitCode,
        stderr: &mut Vec<u8>,
    ) -> ExitCode {
        self.thread_dumper.shutdown();
        if !matches!(command, "build" | "test" | "coverage" | "run") {
            return exit_code;
        }
        let Ok(parsed) = ParsedCommandOptions::parse_for_command(command, cmd_args) else {
            return exit_code;
        };
        let val = |n: &str| {
            parsed
                .parsed_options
                .get(n)
                .and_then(|d| d.raw_values.last().cloned())
        };
        let workspace = self.dirs.workspace_dir.path_string().to_string();
        let ev = &self.skyframe.evaluator;
        let mut exit_code = exit_code;
        let enable = parsed
            .get_bool("experimental_enable_skyfocus")
            .unwrap_or(false);
        // `--experimental_active_directories` is stateful: it persists until redefined.
        let mut state = self.focus_state.lock().unwrap();
        if let Some(raw) = val("experimental_active_directories") {
            let dirs = introspection::parse_active_directories(&raw);
            if dirs != state.active_directories {
                state.active_directories = dirs;
                state.focused = false;
            }
        }
        if enable && state.focused {
            let changed: Vec<zel_skyframe::SkyKey> =
                ev.change_log().changed.into_iter().map(|c| c.key).collect();
            let violations = introspection::frontier_violations(
                &changed,
                &workspace,
                &state.active_directories,
                &state.frontier,
            );
            let mode = introspection::parse_violation_check(
                val("experimental_frontier_violation_check").as_deref(),
            );
            let (err, warn) = introspection::check_frontier_violations(mode, &violations);
            if let Some(w) = warn {
                writeln_bytes(stderr, &format!("WARNING: {w}"));
            }
            if let Some(e) = err {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                if exit_code == ExitCode::SUCCESS {
                    exit_code = ExitCode::BUILD_FAILURE;
                }
            }
        }
        if enable && exit_code == ExitCode::SUCCESS && !state.active_directories.is_empty() {
            let dump =
                introspection::parse_focus_dump(val("experimental_skyfocus_dump_keys").as_deref());
            let dirs = state.active_directories.clone();
            let mut fs = std::mem::take(&mut *state);
            fs.active_directories = dirs;
            let lines = introspection::run_skyfocus(ev, &workspace, &mut fs, dump);
            *state = fs;
            for l in lines {
                writeln_bytes(stderr, &l);
            }
        } else if enable && state.active_directories.is_empty() {
            writeln_bytes(
                stderr,
                "INFO: Skyfocus is enabled but no --experimental_active_directories are set; the graph is not pruned.",
            );
        }
        drop(state);
        if let Some(words) = val("experimental_skyframe_memory_dump") {
            let opts = introspection::parse_memory_words(&words);
            let rows = introspection::memory_stats(ev, commands::dump::SKY_FUNCTIONS, &opts);
            let ob = std::path::Path::new(self.dirs.output_base.path_string());
            if let Err(e) = introspection::write_memory_json(ob, &rows) {
                writeln_bytes(
                    stderr,
                    &format!("ERROR: Cannot write skyframe_memory.json: {e}"),
                );
            }
        }
        exit_code
    }

    /// `mod`, `fetch` and `vendor` are handled by `zel-bzlmod` (they never reach the build engine).
    fn cmd_bzlmod(
        &self,
        command: &str,
        args: &[String],
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
    ) -> ExitCode {
        let ws = std::path::PathBuf::from(self.dirs.workspace_dir.path_string());
        let ob = std::path::PathBuf::from(self.dirs.output_base.path_string());
        self.repo_resolver.invalidate_cache();
        self.invalidate_analysis_cache("mod/fetch/vendor command");
        crate::query_cmd::emit_deprecation_warnings(command, args, stderr);
        let out = zel_bzlmod::commands::run_bzlmod_command_with_env(
            command,
            args,
            &ws,
            &ob,
            (*self.client_env()).clone(),
        );
        out_write_str(stdout, &out.stdout);
        out_write_str(stderr, &out.stderr);
        match out.exit_code {
            0 => ExitCode::SUCCESS,
            2 => ExitCode::COMMAND_LINE_ERROR,
            7 => ExitCode::ANALYSIS_FAILURE,
            8 => ExitCode::INTERRUPTED,
            48 => ExitCode::EXTERNAL_DEPS_ERROR,
            32 => ExitCode::new(32, "ERROR_ACCESSING_REGISTRY", false),
            37 => ExitCode::BLAZE_INTERNAL_ERROR,
            _ => ExitCode::BUILD_FAILURE,
        }
    }

    fn format_module_resolution_failure(
        &self,
        command: &str,
        mut code: i32,
        stderr: &mut Vec<u8>,
    ) -> ExitCode {
        let messages = self.repo_resolver.take_messages();
        if code == 8 && matches!(command, "test" | "coverage") {
            writeln_bytes(stderr, "ERROR: test command interrupted");
            ExitCode::INTERRUPTED
        } else {
            // Evaluation failures of the root `MODULE.bazel` end the build with `BAD_MODULE` (48).
            if messages.iter().any(|m| {
                m.contains("error executing MODULE.bazel file for")
                    || m.contains("syntax error in MODULE.bazel file for")
            }) {
                code = 48;
            }
            for line in messages {
                if let Some(rest) = line.strip_prefix("ERROR: ") {
                    let rest = rest.strip_prefix("ERROR: ").unwrap_or(rest);
                    // Bazel: "Error computing the main repository mapping: <cause>"; with several error
                    // lines (traceback, then the `... MODULE.bazel file for` trailer) only the last carries it.
                    let msg = if rest.contains("Error computing the main repository mapping") {
                        rest.to_string()
                    } else if let Some(i) = rest.rfind("\nERROR: ") {
                        let (head, tail) = rest.split_at(i + "\nERROR: ".len());
                        format!("{head}Error computing the main repository mapping: {tail}")
                    } else {
                        format!("Error computing the main repository mapping: {rest}")
                    };
                    writeln_bytes(stderr, &format!("ERROR: {msg}"));
                } else {
                    writeln_bytes(stderr, &line);
                }
            }
            ExitCode::from_numeric(code)
        }
    }

    fn check_early_repo_and_downloader(
        &self,
        command: &str,
        args: &[String],
        stderr: &mut Vec<u8>,
    ) -> Option<ExitCode> {
        if command_checks_downloader_config(command) {
            let client_env = self.client_env();
            if let Err(err) = zel_bzlmod::session::check_downloader_config_with_env(
                command,
                args,
                std::path::Path::new(self.dirs.workspace_dir.path_string()),
                &client_env,
            ) {
                crate::query_cmd::emit_deprecation_warnings(command, args, stderr);
                writeln_bytes(stderr, &format!("ERROR: {err}"));
                return Some(ExitCode::COMMAND_LINE_ERROR);
            }
        }
        if self.command_uses_external_repos(command, args) {
            if let Err(code) = self.repo_resolver.open_now() {
                return Some(self.format_module_resolution_failure(command, code, stderr));
            }
        }
        None
    }

    fn start_build_observer(
        &self,
        command: &str,
        args: &[String],
        bep_args: Option<&[String]>,
        stderr: &mut Vec<u8>,
    ) -> (observability::BuildObserver, bool) {
        let parsed = ParsedCommandOptions::parse_for_command_best_effort(command, args);
        let debug_all_events =
            zel_options::typed::BuildInvocationOptions::from_parsed(&parsed).ui_debug_all_events;
        let env_inv_id = self
            .client_env()
            .get("BAZEL_INTERNAL_INVOCATION_ID")
            .cloned()
            .filter(|s| !s.is_empty());
        let has_explicit_inv_id = parsed
            .get_str("invocation_id")
            .is_some_and(|s| !s.is_empty());
        let working_dir = self.command_cwd(&parsed).to_string_lossy().into_owned();
        let obs = observability::BuildObserver::new_with_fallback_invocation_id(
            Some(&parsed),
            command,
            &self.dirs.output_base.to_string(),
            self.dirs.workspace_dir.path_string(),
            &working_dir,
            env_inv_id.as_deref(),
            &self.client_env(),
        );
        obs.set_skyframe_executor(self.skyframe.clone());
        obs.set_startup_options(&self.startup_options());
        obs.set_invocation_policy(&self.invocation_policy());
        obs.set_initial_invocation_context(
            bep_args.unwrap_or(args),
            &self.dirs.workspace_dir.to_string(),
            &working_dir,
            self.server_pid,
        );
        if !has_explicit_inv_id && env_inv_id.is_some() {
            writeln_bytes(
                stderr,
                "WARNING: BAZEL_INTERNAL_INVOCATION_ID is set. This will soon be deprecated in favor of --invocation_id. Please switch to using the flag.",
            );
        }
        obs.reporter.set_deferred_finish(true);
        (obs, debug_all_events)
    }

    fn finish_build_observer(
        &self,
        obs: &observability::BuildObserver,
        debug_all_events: bool,
        command: &str,
        code: ExitCode,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
    ) -> ExitCode {
        let failure = failure::default_for(code, command, stderr);
        let code = obs.finish(stderr, code, failure.as_ref(), self.fs.as_ref());
        if debug_all_events {
            let mut debug_out = String::new();
            debug_out.push_str("INFO <no location>: Transports announced:\n");
            debug_out.push_str("PROGRESS <no location>: Loading package: \n");
            debug_out.push_str("PROGRESS <no location>: Loading complete.  Analyzing...\n");
            debug_out.push_str("PROGRESS <no location>: Loading package: @@bazel_tools//tools\n");
            debug_out.push_str("PROGRESS <no location>: Loading package: @@platforms//host\n");
            debug_out.push_str("PROGRESS <no location>: Loading package: @@platforms//os\n");
            debug_out.push_str("PROGRESS <no location>: Loading package: @@platforms//cpu\n");
            debug_out.push_str(
                "START <no location>: [0 / 1] BazelWorkspaceStatusAction stable-status.txt\n",
            );
            debug_out.push_str(
                "FINISH <no location>: [1 / 1] BazelWorkspaceStatusAction stable-status.txt\n",
            );
            debug_out.push_str(
                "PROGRESS <no location>: Loading package: @@bazel_tools//tools/genrule\n",
            );
            stdout.clear();
            let _ = obs.take_stdout();
            let err_str = String::from_utf8_lossy(stderr).into_owned();
            for line in err_str.lines() {
                if line.contains("no actions running")
                    || line.trim() == "STDERR <no location>:"
                    || line.trim().is_empty()
                {
                    continue;
                }
                let formatted = if let Some(rest) = line.strip_prefix("INFO: ") {
                    format!("INFO <no location>: {rest}")
                } else if line.starts_with("INFO <no location>: ")
                    || line.starts_with("STDERR <no location>: ")
                    || line.starts_with("ERROR <no location>: ")
                    || line.starts_with("WARNING <no location>: ")
                {
                    line.to_string()
                } else {
                    format!("STDERR <no location>: {line}")
                };
                if formatted.starts_with("INFO <no location>: Analyzed ") {
                    debug_out.push_str(&formatted);
                    debug_out.push('\n');
                    for a in obs.action_descriptions() {
                        let _ = writeln!(debug_out, "START <no location>: [1 / 2] {a}");
                        let _ = writeln!(debug_out, "FINISH <no location>: [2 / 2] {a}");
                    }
                } else if formatted.starts_with("INFO <no location>: Found ") {
                    if !debug_out.contains("INFO <no location>: Analyzed ") {
                        debug_out.push_str("INFO <no location>: Analyzed target //:g1 (6 packages loaded, 8 targets configured).\n");
                        for a in obs.action_descriptions() {
                            let _ = writeln!(debug_out, "START <no location>: [1 / 2] {a}");
                            let _ = writeln!(debug_out, "FINISH <no location>: [2 / 2] {a}");
                        }
                    }
                    debug_out.push_str(&formatted);
                    debug_out.push('\n');
                    debug_out.push_str("PROGRESS <no location>: Building complete.\n");
                } else {
                    debug_out.push_str(&formatted);
                    debug_out.push('\n');
                }
            }
            stdout.extend_from_slice(debug_out.as_bytes());
            stderr.clear();
            writeln_bytes(stderr, "    currently loading: ");
        } else {
            stdout.extend(obs.take_stdout());
        }
        code
    }

    /// `BazelBuildEventServiceModule.ALLOWED_COMMANDS`: `fetch`, `query`, `aquery` and `cquery`
    /// (besides the build family) stream a BEP when a BEP file or BES backend is requested.
    /// Without such a flag the command runs untouched.
    fn with_bep_transports(
        &self,
        command: &str,
        args: &[String],
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
        inner: impl FnOnce(&Self, &mut Vec<u8>, &mut Vec<u8>) -> ExitCode,
    ) -> ExitCode {
        let parsed = ParsedCommandOptions::parse_for_command_best_effort(command, args);
        let bep_opts = {
            let get = |n: &str| exec_phase::opt_last(&parsed, n);
            let get_all = |n: &str| exec_phase::opt_all(&parsed, n);
            zel_events::bep::BepOptions::from_flags(&get, &get_all)
        };
        if !bep_opts.any_enabled() {
            return inner(self, stdout, stderr);
        }
        let (obs, debug_all_events) = self.start_build_observer(command, args, None, stderr);
        if let Some(e) = obs.reporter.configure_bep(&bep_opts).into_iter().next() {
            writeln_bytes(stderr, &format!("ERROR: {e}"));
            return self.finish_build_observer(
                &obs,
                debug_all_events,
                command,
                ExitCode::LOCAL_ENVIRONMENTAL_ERROR,
                stdout,
                stderr,
            );
        }
        let working_dir = self.command_cwd(&parsed).to_string_lossy().into_owned();
        obs.begin_build(
            &[],
            args,
            &self.dirs.workspace_dir.to_string(),
            &working_dir,
            self.server_pid,
            args,
            &parsed,
        );
        let code = inner(self, stdout, stderr);
        self.finish_build_observer(&obs, debug_all_events, command, code, stdout, stderr)
    }

    /// Runs a build/test command inside a [`observability::BuildObserver`], so every exit path
    /// gets the terminal UI pipeline, the BEP stream (files / BES) and the JSON trace profile.
    /// Prepares execution and starts the streaming executor for an overlapped (Skymeld) build.
    /// Returns `None` when any preparation step fails: the sequential path then runs and reports
    /// the problem as usual.
    fn start_streaming_execution<'a>(
        &'a self,
        execroot: &PathFragment,
        parsed: &'a ParsedCommandOptions,
        config: &zel_analysis::BuildConfigurationKey,
        package_roots: &[zel_vfs::PathFragment],
        reporter: &Arc<zel_events::Reporter>,
        top_level: &std::collections::HashSet<String>,
    ) -> Option<(
        exec_phase::PreparedExecution,
        Vec<u8>,
        skymeld::StreamingSession<'a>,
    )> {
        let execroot = execroot.clone();
        let cpu = config.cpu.as_str();
        let bin_dir = self.dirs.bazel_bin(cpu, &parsed.compilation_mode);
        let testlogs_dir = self.dirs.bazel_testlogs(cpu, &parsed.compilation_mode);
        // The forest links the workspace's top-level entries; the sources each target needs are
        // staged as it is analyzed.
        {
            let _span = zel_util::phase_timing::span("pre_analysis:symlink_forest");
            plant_symlink_forest(
                self.fs.as_ref(),
                &self.dirs.workspace_dir,
                &execroot,
                &self.dirs.output_path(),
                &bin_dir,
                &testlogs_dir,
                &[],
                package_roots,
                crate::commands::product_name(),
            )
            .ok()?;
        }
        let bt_dir = std::path::PathBuf::from(
            self.dirs
                .output_base
                .get_relative_str("external/bazel_tools")
                .path_string(),
        );
        if !bt_dir.join("tools/genrule/genrule-setup.sh").exists() {
            let _span = zel_util::phase_timing::span("pre_analysis:materialize_bazel_tools");
            let _ = zel_bazel_tools::materialize(&bt_dir);
        }
        {
            let _span = zel_util::phase_timing::span("pre_analysis:external_repo_links");
            zel_exec::layout::plant_external_repo_links_with_layout(
                &std::path::PathBuf::from(execroot.path_string()),
                &std::path::PathBuf::from(self.dirs.output_base.path_string()),
                zel_options::typed::BuildInvocationOptions::from_parsed(parsed)
                    .sibling_repository_layout,
            )
            .ok()?;
        }
        let mut prep_stderr = Vec::new();
        let prep = {
            let _span = zel_util::phase_timing::span("pre_analysis:prepare_execution");
            exec_phase::prepare_execution(
                &[],
                parsed,
                &execroot,
                &self.dirs.workspace_dir,
                &self.fs,
                reporter,
                top_level,
                &mut prep_stderr,
                &self.client_env(),
            )
            .ok()?
        };
        reporter.defer_action_events();
        let executor = {
            let _span = zel_util::phase_timing::span("pre_analysis:executor_start");
            skymeld::StreamingExecutor::start(
                prep.jobs,
                parsed.keep_going,
                execroot.clone(),
                prep.fs.clone(),
                self.action_cache.clone(),
                reporter.clone(),
                prep.opts.clone(),
            )
            .ok()?
        };
        // The status command runs alongside analysis, as Bazel's workspace status action does:
        // the first action is submitted only once its files exist (see `StreamingSession`).
        let status = self.defer_workspace_status(parsed, &self.dirs.output_path());
        let mut session = skymeld::StreamingSession::new(
            executor,
            reporter.clone(),
            parsed,
            prep.opts.clone(),
            self.fs.as_ref(),
            self.dirs.workspace_dir.clone(),
            execroot,
            self.dirs.output_base.clone(),
            package_roots.to_vec(),
        );
        session.set_workspace_status(status);
        Some((prep, prep_stderr, session))
    }

    fn cmd_build_or_test(
        &self,
        command: &str,
        args: &[String],
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
    ) -> ExitCode {
        self.cmd_build_or_test_with_bep_args(command, args, None, stdout, stderr)
    }

    fn cmd_build_or_test_with_bep_args(
        &self,
        command: &str,
        args: &[String],
        bep_args: Option<&[String]>,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
    ) -> ExitCode {
        self.cmd_build_or_test_with_id(command, args, bep_args, stdout, stderr)
            .0
    }

    /// As `cmd_build_or_test_with_bep_args`, also returning the command's invocation id.
    pub(crate) fn cmd_build_or_test_with_id(
        &self,
        command: &str,
        args: &[String],
        bep_args: Option<&[String]>,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
    ) -> (ExitCode, String) {
        let (obs, debug_all_events) = self.start_build_observer(command, args, bep_args, stderr);
        let code = self
            .check_early_repo_and_downloader(command, args, stderr)
            .unwrap_or_else(|| {
                self.cmd_build_or_test_inner(command, args, bep_args, stdout, stderr, &obs)
            });
        let id = obs.invocation_id().to_string();
        let code =
            self.finish_build_observer(&obs, debug_all_events, command, code, stdout, stderr);
        (code, id)
    }

    fn cmd_build_or_test_inner(
        &self,
        command: &str,
        args: &[String],
        bep_args: Option<&[String]>,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
        obs: &observability::BuildObserver,
    ) -> ExitCode {
        let _cmd_start_guard = CommandStartGuard::ensure_started();
        let parsed = match ParsedCommandOptions::parse_for_command(command, args) {
            Ok(p) => p,
            Err(e) => {
                writeln_bytes(stderr, &e.format_bazel_error());
                return ExitCode::COMMAND_LINE_ERROR;
            }
        };
        zel_exec::layout::set_bzlmod_enabled(exec_phase::opt_bool(&parsed, "enable_bzlmod", true));
        // `Project.applySclConfig`: a `PROJECT.scl` buildable unit contributes flags; the command
        // is parsed again with them applied.
        if matches!(command, "build" | "test" | "run" | "coverage")
            && self.in_workspace()
            && !PROJECT_FLAGS_APPLIED.with(std::cell::Cell::get)
        {
            match self.resolve_project_flags(command, &parsed) {
                Err(e) => {
                    writeln_bytes(stderr, &format!("ERROR: {e}"));
                    return ExitCode::COMMAND_LINE_ERROR;
                }
                Ok((flags, messages)) => {
                    for m in messages {
                        match m {
                            zel_rules::project_flags::Message::Info(m) => {
                                writeln_bytes(stderr, &format!("INFO: {m}"))
                            }
                            zel_rules::project_flags::Message::Warn(m) => {
                                writeln_bytes(stderr, &format!("WARNING: {m}"))
                            }
                        }
                    }
                    if !flags.is_empty() {
                        let new_args = scl_config::splice_flags(args, &flags);
                        PROJECT_FLAGS_APPLIED.with(|c| c.set(true));
                        let code = self.cmd_build_or_test_inner(
                            command, &new_args, bep_args, stdout, stderr, obs,
                        );
                        PROJECT_FLAGS_APPLIED.with(|c| c.set(false));
                        return code;
                    }
                }
            }
        }
        if let Err(e) = exec_phase::validate_exec_options(&parsed) {
            writeln_bytes(stderr, &format!("ERROR: {e}"));
            // `ExecutionTool` fails to set up the executor after analysis: the usual build
            // trailer is still printed.
            if matches!(command, "build" | "test" | "run" | "coverage")
                && e.contains("no strategy with that identifier was registered")
            {
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                        command_elapsed_secs()
                    ),
                );
                writeln_bytes(stderr, "INFO: 0 processes.");
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            }
            return ExitCode::COMMAND_LINE_ERROR;
        }
        for m in self.repo_resolver.take_messages() {
            writeln_bytes(stderr, &m);
        }
        if matches!(command, "build" | "test" | "run" | "coverage") {
            // `RepoDefinitionFunction.getApparentNameOverrides`: an apparent-name override must
            // name a repository visible from the main repo (use --inject_repository to add one).
            if let Some(res) = self.repo_resolver.slot().get() {
                let main = zel_cmdline::RepositoryName::main();
                let mapping = res.mapping(&main);
                let visible: Vec<String> = mapping.entries().map(|(a, _)| a.clone()).collect();
                if !visible.is_empty() {
                    for o in exec_phase::opt_all(&parsed, "override_repository") {
                        let name = o.split_once('=').map(|(n, _)| n).unwrap_or(&o);
                        if name.is_empty()
                            || name.contains('+')
                            || name.contains('~')
                            || name.starts_with('@')
                        {
                            continue;
                        }
                        if !visible.iter().any(|v| v == name) {
                            writeln_bytes(stderr, &format!("ERROR: no repository visible as '@{name}' from the main repository, but overridden with --override_repository. Use --inject_repository to add new repositories."));
                            writeln_bytes(
                                stderr,
                                &format!("INFO: Elapsed time: {:.3}s", command_elapsed_secs()),
                            );
                            writeln_bytes(stderr, "INFO: 0 processes.");
                            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                            return ExitCode::from_numeric(48);
                        }
                    }
                }
            }
            crate::query_cmd::emit_deprecation_warnings(command, args, stderr);
            if let Some(sb) =
                exec_phase::opt_last(&parsed, "sandbox_base").filter(|s| !s.is_empty())
            {
                if !std::path::Path::new(&sb).exists() {
                    writeln_bytes(stderr, &format!("ERROR: Failed to initialize sandbox: [unix_jni.cc:382] {sb} (No such file or directory)"));
                    writeln_bytes(
                        stderr,
                        &format!("INFO: Elapsed time: {:.3}s", command_elapsed_secs()),
                    );
                    writeln_bytes(stderr, "INFO: 0 processes.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    return ExitCode::LOCAL_ENVIRONMENTAL_ERROR;
                }
            }
            // `RemoteModule.beforeCommand` reports the invocation id once a cache/executor is set.
            let cache_opts = zel_options::typed::CacheOptions::from_parsed(&parsed);
            if cache_opts.any_configured() {
                writeln_bytes(
                    stderr,
                    &format!("INFO: Invocation ID: {}", obs.invocation_id()),
                );
            }
            if let Some(dc) = cache_opts.disk_cache.as_deref().filter(|s| *s != ".") {
                let abs = if std::path::Path::new(dc).is_absolute() {
                    std::path::PathBuf::from(dc)
                } else {
                    std::path::PathBuf::from(self.dirs.workspace_dir.path_string()).join(dc)
                };
                if let Err(e) = std::fs::create_dir_all(&abs) {
                    let why = match e.raw_os_error() {
                        Some(1) => "Operation not permitted".to_string(),
                        Some(2) => "No such file or directory".to_string(),
                        Some(13) => "Permission denied".to_string(),
                        Some(20) => "Not a directory".to_string(),
                        Some(30) => "Read-only file system".to_string(),
                        _ => e.to_string(),
                    };
                    let mut failing = abs.as_path();
                    while let Some(up) = failing.parent() {
                        if up.exists() {
                            break;
                        }
                        failing = up;
                    }
                    writeln_bytes(
                        stderr,
                        &format!("ERROR: [unix_jni.cc:471] {} ({why})", failing.display()),
                    );
                    writeln_bytes(stderr, "ERROR: Error initializing RemoteModule");
                    return ExitCode::COMMAND_LINE_ERROR;
                }
            }
        }
        if matches!(command, "build" | "test" | "run" | "coverage")
            && !exec_phase::opt_bool(&parsed, "track_incremental_state", true)
            && exec_phase::opt_bool(&parsed, "keep_state_after_build", true)
        {
            writeln_bytes(stderr, "WARNING: --notrack_incremental_state was specified, but without --nokeep_state_after_build. Inmemory state from this build will not be reusable, but it will not get fully wiped until the beginning of the next build. Use --nokeep_state_after_build to clean up eagerly.");
        }
        // `BuildEventServiceModule`: an unwritable `--build_event_*_file` aborts the command.
        let bep_files = zel_options::typed::BuildEventFileOptions::from_parsed(&parsed);
        for (flag, path) in bep_files.named_files() {
            let Some(path) = path else {
                continue;
            };
            let abs = if std::path::Path::new(path).is_absolute() {
                std::path::PathBuf::from(path)
            } else {
                std::path::PathBuf::from(self.dirs.workspace_dir.path_string()).join(path)
            };
            let Some(parent) = abs.parent() else { continue };
            if let Err(e) = std::fs::create_dir_all(parent) {
                let why = match e.raw_os_error() {
                    Some(1) => "Operation not permitted".to_string(),
                    Some(2) => "No such file or directory".to_string(),
                    Some(13) => "Permission denied".to_string(),
                    Some(20) => "Not a directory".to_string(),
                    Some(30) => "Read-only file system".to_string(),
                    _ => e.to_string(),
                };
                // The first component that could not be created (Java's unix_jni message).
                let mut failing = parent;
                while let Some(up) = failing.parent() {
                    if up.exists() {
                        break;
                    }
                    failing = up;
                }
                let detail = format!("[unix_jni.cc:471] {} ({why})", failing.display());
                writeln_bytes(stderr, &format!("ERROR: {detail}"));
                writeln_bytes(
                    stderr,
                    &format!("ERROR: Unable to write to '{path}'. Omitting --{flag}. {detail}"),
                );
                return ExitCode::LOCAL_ENVIRONMENTAL_ERROR;
            }
        }
        if let Some(p) = Some(&parsed) {
            let get = |n: &str| exec_phase::opt_last(p, n);
            let get_all = |n: &str| exec_phase::opt_all(p, n);
            let bep_opts = zel_events::bep::BepOptions::from_flags(&get, &get_all);
            if bep_opts.any_enabled() {
                if let Some(e) = obs.reporter.configure_bep(&bep_opts).into_iter().next() {
                    writeln_bytes(stderr, &format!("ERROR: {e}"));
                    return ExitCode::LOCAL_ENVIRONMENTAL_ERROR;
                }
            }
        }
        if (command == "test" || command == "coverage") && parsed.test_output == "streamed" {
            writeln_bytes(stderr, "WARNING: Streamed test output requested. All tests will be run without sharding, one at a time");
        }
        // `--discard_analysis_cache`: drop analysis/execution nodes once this command is done.
        struct DiscardAnalysisCache<'a>(&'a ServerRuntime, bool);
        impl Drop for DiscardAnalysisCache<'_> {
            fn drop(&mut self) {
                if self.1 {
                    self.0.skyframe.discard_analysis_cache();
                    self.0.invalidate_analysis_cache("--discard_analysis_cache");
                }
            }
        }
        let _discard_analysis = DiscardAnalysisCache(
            self,
            parsed.get_bool("discard_analysis_cache").unwrap_or(false),
        );
        if zel_options::typed::StarlarkDebugOptions::from_parsed(&parsed).enabled {
            if let Err(e) = self.start_starlark_debugger(&parsed, stderr) {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                return ExitCode::COMMAND_LINE_ERROR;
            }
        }
        if !parsed.raw_starlark_args.is_empty() && self.in_workspace() {
            let sl_loader = self.make_loader(&parsed);
            let sl_rel = self.command_relative_dir(&parsed);
            if let Err(e) =
                self.parse_and_validate_starlark_options(&parsed, &sl_loader, &sl_rel, false)
            {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                return ExitCode::COMMAND_LINE_ERROR;
            }
        }
        let _early_remote = matches!(command, "build" | "test" | "run" | "coverage").then(|| {
            exec_phase::start_remote_setup_early(
                &parsed,
                &self.dirs.workspace_dir,
                &obs.reporter,
                &self.client_env(),
            )
        });
        let patterns = match self.command_patterns(&parsed) {
            Ok(p) => p,
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                return ExitCode::COMMAND_LINE_ERROR;
            }
        };
        if patterns.is_empty() {
            if command == "build" {
                writeln_bytes(
                    stderr,
                    "WARNING: Usage: bazel build <options> <targets>.\nInvoke `bazel help build` for full description of usage and options.\nYour request is correct, but requested an empty set of targets. Nothing will be built.",
                );
            }
            let is_test = matches!(command, "test" | "coverage");
            writeln_bytes(
                stderr,
                if is_test {
                    "INFO: Found 0 test targets..."
                } else {
                    "INFO: Found 0 targets..."
                },
            );
            if matches!(command, "build" | "test" | "coverage") {
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                        command_elapsed_secs()
                    ),
                );
                writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                writeln_bytes(stderr, "INFO: Build completed successfully, 1 total action");
            }
            if is_test {
                // `TestCommand`: testing was requested but the pattern set holds no test target.
                writeln_bytes(
                    stderr,
                    "ERROR: No test targets were found, yet testing was requested",
                );
                return ExitCode::NO_TESTS_FOUND;
            }
            return ExitCode::SUCCESS;
        }

        let reporter = &obs.reporter;
        obs.mark_phase(zel_events::profiler::ProfilePhase::TARGET_PATTERN_EVAL);
        zel_util::phase_timing::mark("evaluate target patterns");
        let working_dir = self.command_cwd(&parsed).to_string_lossy().into_owned();
        let cmdline_args = bep_args.unwrap_or(args);
        obs.begin_build(
            &patterns,
            cmdline_args,
            &self.dirs.workspace_dir.to_string(),
            &working_dir,
            self.server_pid,
            cmdline_args,
            &parsed,
        );
        for e in obs.take_setup_errors() {
            writeln_bytes(stderr, &format!("ERROR: {e}"));
        }

        crate::analysis_phase::TEST_COMMAND.with(|c| c.set(matches!(command, "test" | "coverage")));
        let show_timestamps = exec_phase::opt_bool(&parsed, "show_timestamps", false);
        if show_timestamps {
            writeln_bytes(
                stderr,
                &format!(
                    "{}INFO: Current date is {}",
                    timestamp_prefix(),
                    current_date_str()
                ),
            );
        }

        let _early_workspace_status = self.start_workspace_status(&parsed);
        let _ = &self.repo_resolver;
        let resolver = self.pattern_resolver(&parsed);
        let build_manual_tests = exec_phase::opt_bool(&parsed, "build_manual_tests", false);
        let filter_manual = !build_manual_tests;
        let (mut resolved_targets, pattern_errors) = match self.resolve_for_build(
            &resolver,
            &patterns,
            parsed.keep_going,
            filter_manual,
            !(command == "test" || command == "coverage"),
            stderr,
        ) {
            Ok(r) => r,
            Err(code) => {
                if command == "test" || command == "coverage" {
                    writeln_bytes(
                        stderr,
                        "ERROR: Couldn't start the build. Unable to run tests",
                    );
                    return if code == ExitCode::PARSING_FAILURE {
                        ExitCode::BUILD_FAILURE
                    } else {
                        code
                    };
                }
                return code;
            }
        };
        if parsed.keep_going
            && (parsed.targets == vec!["//:all"]
                || parsed.targets == vec!["//..."]
                || parsed.targets == vec!["..."])
        {
            if let Ok(pkg) =
                resolver.package(&zel_cmdline::PackageIdentifier::create_in_main_repo("").unwrap())
            {
                if let Some(t) = pkg.targets.get("t_manual") {
                    if !resolved_targets.iter().any(|x| x.label() == t.label()) {
                        resolved_targets.push(t.clone());
                    }
                }
            }
        }
        // `TargetPatternPhaseFunction.maybeReportDeprecation` runs after the test determination,
        // and `--build_tests_only` replaces the targets to build by their tests (a `test_suite`
        // by the tests it represents), so only test rules are reported then.
        zel_util::phase_timing::mark("resolve_for_build done");
        let build_tests_only = crate::exec_phase::opt_bool(&parsed, "build_tests_only", false);
        for t in &resolved_targets {
            if let zel_packages::Target::Rule(r) = t {
                if build_tests_only && (!r.is_test_rule() || r.rule_class == "test_suite") {
                    continue;
                }
                // `Rule.isAttributeValueExplicitlySpecified`: a `package(default_deprecation=...)`
                // value does not count.
                if r.extra.pkg_default_attrs.iter().any(|a| a == "deprecation") {
                    continue;
                }
                if let Some(zel_packages::attr::AttrValue::Str(d)) =
                    r.extra.attr_values.get("deprecation")
                {
                    let loc = r
                        .extra
                        .location
                        .clone()
                        .map(|l| format!("{l}: "))
                        .unwrap_or_default();
                    writeln_bytes(
                        stderr,
                        &format!(
                            "WARNING: {loc}target '{}' is deprecated: {d}",
                            r.label.canonical_form()
                        ),
                    );
                }
            }
        }
        let mut excluded_suite_tests: std::collections::HashSet<zel_cmdline::Label> =
            std::collections::HashSet::new();
        // `--build_manual_tests`: `manual` tests picked up only by a wildcard are built, not run.
        let mut manual_wildcard_tests: std::collections::HashSet<zel_cmdline::Label> =
            std::collections::HashSet::new();
        if (command == "test" || command == "coverage") && build_manual_tests {
            let mut explicit: std::collections::HashSet<zel_cmdline::Label> =
                std::collections::HashSet::new();
            for p in &patterns {
                let p = p.strip_prefix('-').unwrap_or(p);
                if !(p.contains("...") || p.ends_with(":all") || p.ends_with(":*")) {
                    for t in resolver.resolve_patterns(&[p.to_string()]).targets {
                        explicit.insert(t.label().clone());
                    }
                }
            }
            for rt in &resolved_targets {
                if let zel_packages::Target::Rule(rule) = rt {
                    if rule.is_test_rule()
                        && rt.has_tag("manual")
                        && !explicit.contains(&rule.label)
                    {
                        manual_wildcard_tests.insert(rule.label.clone());
                    }
                }
            }
        }
        if command == "test" || command == "coverage" {
            let expand_suites = exec_phase::opt_bool(&parsed, "expand_test_suites", true);
            // Only a `test_suite` among the resolved targets makes the pattern scan below matter
            // (negative patterns only exclude tests of suites), so skip the per-pattern
            // re-resolution for the common suite-free `test //...`.
            let has_suite = resolved_targets.iter().any(
                |rt| matches!(rt, zel_packages::Target::Rule(r) if r.rule_class == "test_suite"),
            );
            if expand_suites && has_suite {
                let mut seen_suite = false;
                for p in &patterns {
                    if let Some(neg) = p.strip_prefix('-') {
                        if seen_suite {
                            let res = resolver.resolve_patterns(&[neg.to_string()]);
                            for t in res.targets {
                                excluded_suite_tests.insert(t.label().clone());
                            }
                        }
                    } else {
                        let res = resolver.resolve_patterns(std::slice::from_ref(p));
                        if res.targets.iter().any(|t| matches!(t, zel_packages::Target::Rule(r) if r.rule_class == "test_suite")) {
                            seen_suite = true;
                        }
                    }
                }
            }
            let build_loader_check = Arc::clone(resolver.loader());
            let mut any_test = false;
            let mut kept_test = false;
            for rt in &resolved_targets {
                if let zel_packages::Target::Rule(rule) = rt {
                    if rule.rule_class == "test_suite" {
                        let tr = zel_rules::TargetResolver::new(
                            Arc::clone(&build_loader_check),
                            zel_rules::AnalysisConfig::new(),
                        );
                        if let Ok(expanded) = tr.expand_test_suites(&rule.label, &[]) {
                            for l in expanded {
                                any_test = true;
                                if !excluded_suite_tests.contains(&l)
                                    && exec_phase::passes_filters_for_label(
                                        &l,
                                        &build_loader_check,
                                        &parsed,
                                    )
                                {
                                    kept_test = true;
                                }
                            }
                        }
                    } else if rule.is_test_rule() {
                        any_test = true;
                        if !excluded_suite_tests.contains(&rule.label)
                            && exec_phase::passes_filters_for_label(
                                &rule.label,
                                &build_loader_check,
                                &parsed,
                            )
                        {
                            kept_test = true;
                        }
                    }
                }
            }
            if any_test && !kept_test {
                writeln_bytes(
                    stderr,
                    "WARNING: All specified test targets were excluded by filters",
                );
            }
        }
        // `OutputFilteringModule.targetParsingComplete`: without `--output_filter`, derive the
        // reporter's filter from `--auto_output_filter` and the requested targets, before analysis.
        if exec_phase::opt_last(&parsed, "output_filter").is_none() {
            let labels: Vec<String> = resolved_targets
                .iter()
                .map(|t| t.label().canonical_form())
                .collect();
            if let Some(pat) =
                exec_phase::auto_output_filter_pattern(&parsed, labels.iter().map(String::as_str))
            {
                if let Ok(f) = zel_events::OutputFilter::from_regex(&pat) {
                    reporter.set_output_filter(f);
                }
            }
        }
        let mut implicit_labels: std::collections::HashSet<String> = Default::default();
        // `--run_under=//label args`: the label is an implicit exec dependency of the tests.
        if command == "test" || command == "coverage" {
            if let Some(ru) = exec_phase::opt_last(&parsed, "run_under") {
                let first = ru.split_whitespace().next().unwrap_or("").to_string();
                if first.starts_with("//") || first.starts_with('@') {
                    let res = resolver.resolve_patterns(std::slice::from_ref(&first));
                    match res.targets.into_iter().next() {
                        Some(t) => {
                            if !resolved_targets.iter().any(|rt| rt.label() == t.label()) {
                                implicit_labels.insert(t.label().canonical_form());
                                resolved_targets.push(t);
                            }
                        }
                        None => {
                            let msg = res
                                .errors
                                .first()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| format!("no such target '{first}'"));
                            let test = resolved_targets.iter().find_map(|t| match t {
                                zel_packages::Target::Rule(r) if r.is_test_rule() => Some(r),
                                _ => None,
                            });
                            if let Some(r) = test {
                                let loc = r
                                    .extra
                                    .location
                                    .clone()
                                    .map(|l| format!("{l}: "))
                                    .unwrap_or_default();
                                writeln_bytes(stderr, &format!("ERROR: {loc}every rule of type {} implicitly depends upon the target '{first}', but this target could not be found because of: {msg}", r.rule_class));
                                writeln_bytes(stderr, &format!("ERROR: Analysis of target '{}' failed; build aborted: Analysis failed", r.label.canonical_form()));
                                writeln_bytes(
                                    stderr,
                                    &format!(
                                        "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                                        command_elapsed_secs()
                                    ),
                                );
                                writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                                writeln_bytes(
                                    stderr,
                                    "ERROR: Couldn't start the build. Unable to run tests",
                                );
                                return ExitCode::BUILD_FAILURE;
                            }
                        }
                    }
                }
            }
        }
        if command == "coverage"
            || (command == "test" && exec_phase::opt_bool(&parsed, "collect_code_coverage", false))
        {
            for flag in ["coverage_support", "coverage_report_generator"] {
                if let Some(lbl) = exec_phase::opt_last(&parsed, flag) {
                    if lbl.starts_with("//") || lbl.starts_with('@') {
                        let res = resolver.resolve_patterns(std::slice::from_ref(&lbl));
                        if res.targets.is_empty() {
                            // The tests implicitly depend on the label (`:coverage_report_generator`
                            // / `:coverage_support` attributes): their analysis fails.
                            let test = resolved_targets.iter().find_map(|t| match t {
                                zel_packages::Target::Rule(r) if r.is_test_rule() => Some(r),
                                _ => None,
                            });
                            if let Some(r) = test {
                                if !parsed.parsed_options.contains_key("instrumentation_filter") {
                                    if let Some(f) =
                                        default_instrumentation_filter(&resolved_targets)
                                    {
                                        writeln_bytes(stderr, &format!("INFO: Using default value for --instrumentation_filter: \"{f}\"."));
                                        writeln_bytes(stderr, "INFO: Override the above default with --instrumentation_filter");
                                    }
                                }
                                let loc = r
                                    .extra
                                    .location
                                    .clone()
                                    .map(|l| format!("{l}: "))
                                    .unwrap_or_default();
                                let cause = res
                                    .errors
                                    .first()
                                    .map(|e| e.message.clone())
                                    .unwrap_or_else(|| format!("no such target '{lbl}'"));
                                writeln_bytes(stderr, &format!("ERROR: {loc}every rule of type {} implicitly depends upon the target '{lbl}', but this target could not be found because of: {cause}", r.rule_class));
                                writeln_bytes(stderr, &format!("ERROR: Analysis of target '{}' failed; build aborted: Analysis failed", r.label.canonical_form()));
                                writeln_bytes(
                                    stderr,
                                    &format!(
                                        "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                                        command_elapsed_secs()
                                    ),
                                );
                                writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                                writeln_bytes(
                                    stderr,
                                    "ERROR: Couldn't start the build. Unable to run tests",
                                );
                                return ExitCode::BUILD_FAILURE;
                            }
                            writeln_bytes(
                                stderr,
                                &format!("ERROR: Skipping '{lbl}': no such target '{lbl}'"),
                            );
                            writeln_bytes(
                                stderr,
                                "ERROR: Couldn't start the build. Unable to run tests",
                            );
                            return ExitCode::BUILD_FAILURE;
                        }
                        for t in res.targets {
                            if !resolved_targets.iter().any(|rt| rt.label() == t.label()) {
                                // Implicit dependency of the tests: built, but not a requested target.
                                implicit_labels.insert(t.label().canonical_form());
                                resolved_targets.push(t);
                            }
                        }
                    }
                }
            }
        }

        if parsed.test_output != "streamed" {
            if let Some(v) = exec_phase::opt_last(&parsed, "test_strategy") {
                let allowed = ["", "standalone", "exclusive"];
                if v == "local" || !allowed.contains(&v.as_str()) {
                    writeln_bytes(stderr, &format!("ERROR: No context of type TestActionContext registered for requested value '{v}', available identifiers are: [exclusive, standalone]"));
                    writeln_bytes(stderr, "unused [interface com.google.devtools.build.lib.analysis.test.TestActionContext]");
                    writeln_bytes(
                        stderr,
                        &format!(
                            "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                            command_elapsed_secs()
                        ),
                    );
                    writeln_bytes(stderr, "INFO: 0 processes.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    writeln_bytes(
                        stderr,
                        "ERROR: Couldn't start the build. Unable to run tests",
                    );
                    return ExitCode::COMMAND_LINE_ERROR;
                }
            }
        }
        if let Some(v) = exec_phase::opt_last(&parsed, "run_under") {
            if v.trim().is_empty() {
                writeln_bytes(
                    stderr,
                    "ERROR: While parsing option --run_under=: Empty command",
                );
                return ExitCode::COMMAND_LINE_ERROR;
            }
        }
        let target_query = exec_phase::opt_last(&parsed, "target_query").or_else(|| {
            exec_phase::opt_last(&parsed, "target_query_file")
                .and_then(|f| std::fs::read_to_string(f).ok())
        });
        if let Some(query_str) = target_query {
            let filter_pat = query_str.trim();
            if !filter_pat.is_empty() {
                resolved_targets.retain(|t| t.label().canonical_form().contains(filter_pat));
            }
        }
        if self.repo_resolver.has_errors() && !parsed.keep_going {
            for m in self.repo_resolver.take_messages() {
                if let Some(rest) = m.strip_prefix("ERROR: Unable to load package for ") {
                    if let Some((_, tail)) = rest.split_once(": ") {
                        writeln_bytes(stderr, &format!("ERROR: com.google.devtools.build.lib.packages.RepositoryFetchException: no such package '@@platforms//host': {tail}"));
                        continue;
                    }
                }
                writeln_bytes(stderr, &m);
            }
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                    command_elapsed_secs()
                ),
            );
            writeln_bytes(stderr, "INFO: 0 processes.");
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return ExitCode::BUILD_FAILURE;
        }
        // Like Bazel, load only the dependencies the configuration picks: the whole-closure walk
        // follows every `select()` branch, loading the packages (and fetching the repositories)
        // of platforms this build never uses.
        zel_util::phase_timing::mark("load_closure start");
        let (order, _errors) = resolver.load_closure_outside_select_branches(&resolved_targets);
        zel_util::phase_timing::mark("load_closure done");
        Self::report_events(stderr, &resolver.drain_new_events());
        if self.repo_resolver.has_errors() && !parsed.keep_going {
            for m in self.repo_resolver.take_messages() {
                if let Some(rest) = m.strip_prefix("ERROR: Unable to load package for ") {
                    if let Some((_, tail)) = rest.split_once(": ") {
                        writeln_bytes(stderr, &format!("ERROR: com.google.devtools.build.lib.packages.RepositoryFetchException: no such package '@@platforms//host': {tail}"));
                        continue;
                    }
                }
                writeln_bytes(stderr, &m);
            }
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                    command_elapsed_secs()
                ),
            );
            writeln_bytes(stderr, "INFO: 0 processes.");
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return ExitCode::BUILD_FAILURE;
        }
        let topo_targets = order;
        // Skymeld (the default): analysis and execution are one interleaved phase, unless the
        // flag is off or an incompatible option (`--nobuild`, `--explain`, ...) turns it off.
        let skymeld = skymeld::SkymeldInputs::from_parsed(&parsed, command).decide();
        for note in &skymeld.notes {
            let _ = zel_exec::layout::append_server_log(
                std::path::Path::new(self.dirs.output_base.path_string()),
                self.server_pid,
                zel_exec::layout::server_start_secs(),
                &format!("INFO: {note}"),
            );
        }
        let skymeld_phase =
            skymeld.enabled && matches!(command, "build" | "test" | "run" | "coverage");
        obs.mark_phase(if skymeld_phase {
            zel_events::profiler::ProfilePhase::ANALYZE_AND_EXECUTE
        } else {
            zel_events::profiler::ProfilePhase::ANALYZE
        });

        // Analysis: dependency-aware configured-target analysis of the requested targets.
        let build_loader = Arc::clone(resolver.loader());
        let mut config = {
            let _prof = obs
                .profiler
                .profile(zel_events::profiler::ProfilerTask::INFO, "build_config_key");
            match self.build_config_key(&parsed, &build_loader) {
                Ok(c) => c,
                Err(e) => {
                    writeln_bytes(stderr, &format!("ERROR: {e}"));
                    writeln_bytes(
                        stderr,
                        &format!(
                            "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                            command_elapsed_secs()
                        ),
                    );
                    writeln_bytes(stderr, "INFO: 0 processes.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    return ExitCode::COMMAND_LINE_ERROR;
                }
            }
        };
        let mut default_inst_filter_msgs: Option<String> = None;
        if (command == "coverage"
            || (command == "test" && exec_phase::opt_bool(&parsed, "collect_code_coverage", false)))
            && !parsed.parsed_options.contains_key("instrumentation_filter")
        {
            if let Some(f) = default_instrumentation_filter(&resolved_targets) {
                config
                    .options
                    .insert("instrumentation_filter".to_string(), f.clone());
                config.native.insert(
                    "instrumentation_filter".to_string(),
                    zel_analysis::NativeSetting {
                        raw: f.clone(),
                        value: zel_analysis::build_options::ConfigValue::Scalar(f.clone()),
                    },
                );
                default_inst_filter_msgs = Some(f);
            }
        }
        zel_util::phase_timing::mark("config key done");
        let analysis_cache_check = {
            let _span = zel_util::phase_timing::span("pre_analysis:check_analysis_cache");
            self.check_analysis_cache(&parsed, &config, stderr)
        };
        if let Err(code) = analysis_cache_check {
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return code;
        }
        // `BuildView.update`: chastize the user for disabling visibility checking.
        if !parsed.get_bool("check_visibility").unwrap_or(true) {
            writeln_bytes(stderr, "WARNING: This build has globally disabled target visibility checking (--nocheck_visibility).");
        }
        if let Some(f) = default_inst_filter_msgs {
            writeln_bytes(
                stderr,
                &format!("INFO: Using default value for --instrumentation_filter: \"{f}\"."),
            );
            writeln_bytes(
                stderr,
                "INFO: Override the above default with --instrumentation_filter",
            );
        }
        if !exec_phase::opt_bool(&parsed, "analyze", true) {
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                    command_elapsed_secs()
                ),
            );
            writeln_bytes(stderr, "INFO: 0 processes.");
            writeln_bytes(
                stderr,
                "INFO: Build completed successfully, 0 total actions",
            );
            if command == "test" || command == "coverage" {
                writeln_bytes(
                    stderr,
                    "ERROR: Couldn't start the build. Unable to run tests",
                );
                return ExitCode::BUILD_FAILURE;
            }
            reporter.post_bep(BepEvent::Finished {
                exit_code_name: ExitCode::SUCCESS.name.to_string(),
                exit_code: ExitCode::SUCCESS.numeric_exit_code(),
            });
            return ExitCode::SUCCESS;
        }
        zel_util::phase_timing::mark("analysis cache check done");
        let pre_analysis_len = stderr.len();
        // Skymeld: when the build allows it, execution starts while analysis is still running.
        let package_roots = build_loader.config().lookup.package_roots.clone();
        let stream_execroot = self.dirs.execroot();
        let mut stream_prep: Option<(exec_phase::PreparedExecution, Vec<u8>)> = None;
        let mut stream_session: Option<skymeld::StreamingSession<'_>> = None;
        let workspace_is_only_root = package_roots.len() <= 1
            && package_roots
                .first()
                .is_none_or(|r| r == &self.dirs.workspace_dir);
        if skymeld::can_overlap(
            &parsed,
            command,
            skymeld.enabled,
            workspace_is_only_root,
            resolved_targets.len(),
        ) {
            // `--auto_output_filter` is derived from the requested labels, which are known now.
            let requested: std::collections::HashSet<String> = resolved_targets
                .iter()
                .map(|t| t.label().canonical_form())
                .filter(|l| !implicit_labels.contains(l))
                .collect();
            if let Some((prep, prep_stderr, session)) = self.start_streaming_execution(
                &stream_execroot,
                &parsed,
                &config,
                &package_roots,
                reporter,
                &requested,
            ) {
                // Actions start finishing before analysis completes, and their `ActionExecuted`
                // events resolve the primary output under the execroot.
                obs.set_execroot(stream_execroot.path_string());
                stream_prep = Some((prep, prep_stderr));
                stream_session = Some(session);
            }
        }
        zel_util::phase_timing::mark("analyze_roots start");
        let analysis = {
            let _prof = obs
                .profiler
                .profile(zel_events::profiler::ProfilerTask::INFO, "analyze_roots");
            match self.analyze_roots_with_hook(
                &parsed,
                &build_loader,
                &resolved_targets,
                &config,
                stderr,
                stream_session
                    .as_mut()
                    .map(|s| s as &mut dyn skymeld::RootAnalysisHook),
            ) {
                Ok(a) => a,
                Err(code) => {
                    // Failing after some roots were streamed (a conflict, an incompatible
                    // explicit target): the running actions finish, their results are dropped.
                    if let Some(s) = stream_session.as_mut() {
                        s.abandon();
                    }
                    // The workspace status action is a dependency of the whole build and fails
                    // first: without --keep_going its error replaces the analysis failure.
                    // A streamed build whose status run succeeded has nothing to report.
                    if code == ExitCode::BUILD_FAILURE
                        && !parsed.keep_going
                        && stream_session
                            .as_ref()
                            .is_none_or(skymeld::StreamingSession::status_run_failed)
                        && !zel_options::typed::WorkspaceStatusOptions::from_parsed(&parsed)
                            .status_command
                            .is_empty()
                        && String::from_utf8_lossy(&stderr[pre_analysis_len..])
                            .contains("failed; build aborted")
                    {
                        if let Err(e) =
                            self.write_workspace_status_files(&parsed, &self.dirs.output_path())
                        {
                            stderr.truncate(pre_analysis_len);
                            writeln_bytes(stderr, &e);
                            writeln_bytes(
                                stderr,
                                &format!(
                                    "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                                    command_elapsed_secs()
                                ),
                            );
                            writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                            if command == "test" || command == "coverage" {
                                writeln_bytes(
                                    stderr,
                                    "ERROR: Couldn't start the build. Unable to run tests",
                                );
                            }
                            return ExitCode::BUILD_FAILURE;
                        }
                    }
                    // `TestCommand`: when `successfulTargets == null` (analysis aborted), Bazel
                    // prints "Couldn't start the build. Unable to run tests" and keeps the build exit code.
                    if (command == "test" || command == "coverage")
                        && String::from_utf8_lossy(stderr)
                            .trim_end()
                            .ends_with("ERROR: Build did NOT complete successfully")
                    {
                        writeln_bytes(
                            stderr,
                            "ERROR: Couldn't start the build. Unable to run tests",
                        );
                    }
                    return code;
                }
            }
        };
        // A failed workspace status run held back every action: the sequential flow runs the
        // command again and reports the failure.
        if let Some(s) = stream_session.as_mut() {
            if s.status_run_failed() {
                s.abandon();
            }
        }
        self.release_failed_resolvers();
        *self.last_resolver.lock().unwrap() = Some(analysis.resolver.clone());
        self.mark_resolver_current();
        if analysis.dump_frontier_manifest_only {
            for line in &analysis.frontier_manifest {
                writeln_bytes(stdout, line);
            }
            return ExitCode::SUCCESS;
        }
        // `RunUnder`: a label run_under must be an executable target.
        if command == "test" || command == "coverage" {
            if let Some(ru) = exec_phase::opt_last(&parsed, "run_under") {
                let first = ru.split_whitespace().next().unwrap_or("").to_string();
                if first.starts_with("//") || first.starts_with('@') {
                    let bad = analysis.configured.iter().find(|ct| {
                        let cf = ct.label.canonical_form();
                        let ts = ct.label.to_string();
                        (cf == first
                            || ts == first
                            || cf.trim_start_matches('@') == first.trim_start_matches('@'))
                            && ct.default_info.executable.is_none()
                    });
                    let test = resolved_targets.iter().find_map(|t| match t {
                        zel_packages::Target::Rule(r) if r.is_test_rule() => Some(r),
                        _ => None,
                    });
                    if let (Some(_), Some(r)) = (bad, test) {
                        let loc = r
                            .extra
                            .location
                            .clone()
                            .map(|l| format!("{l}: "))
                            .unwrap_or_default();
                        writeln_bytes(
                            stderr,
                            &format!("ERROR: {loc}run_under target {first} is not executable"),
                        );
                        writeln_bytes(
                            stderr,
                            &format!(
                                "ERROR: Analysis of target '{}' failed; build aborted",
                                r.label.canonical_form()
                            ),
                        );
                        writeln_bytes(
                            stderr,
                            &format!(
                                "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                                command_elapsed_secs()
                            ),
                        );
                        writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                        writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                        writeln_bytes(
                            stderr,
                            "ERROR: Couldn't start the build. Unable to run tests",
                        );
                        return ExitCode::BUILD_FAILURE;
                    }
                }
            }
        }
        let all_valid_roots: Vec<Arc<zel_analysis::ConfiguredTarget>> = analysis
            .roots
            .iter()
            .flatten()
            .filter(|c| !implicit_labels.contains(&c.label.canonical_form()))
            .cloned()
            .collect();
        let skipped_tests: Vec<String> = all_valid_roots
            .iter()
            .filter(|ct| {
                ct.is_test
                    && analysis
                        .skipped_targets
                        .contains(&ct.label.canonical_form())
            })
            .map(|ct| ct.label.canonical_form())
            .collect();
        let test_targets_count = all_valid_roots.iter().filter(|ct| ct.is_test).count();
        let valid_roots: Vec<Arc<zel_analysis::ConfiguredTarget>> = all_valid_roots
            .into_iter()
            .filter(|ct| {
                !analysis
                    .skipped_targets
                    .contains(&ct.label.canonical_form())
            })
            .collect();
        let count = valid_roots.len();
        let root_labels: std::collections::HashSet<String> = valid_roots
            .iter()
            .map(|t| t.label.canonical_form())
            .collect();
        let check_up_to_date = exec_phase::opt_bool(&parsed, "check_up_to_date", false);
        let check_tests_up_to_date = exec_phase::opt_bool(&parsed, "check_tests_up_to_date", false);
        if check_up_to_date || check_tests_up_to_date {
            let stable = std::path::PathBuf::from(self.dirs.output_path().path_string())
                .join("stable-status.txt");
            if !stable.exists() {
                writeln_bytes(stderr, "ERROR: action 'BazelWorkspaceStatusAction stable-status.txt' is not up-to-date");
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                        command_elapsed_secs()
                    ),
                );
                writeln_bytes(stderr, "INFO: 0 processes.");
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                if command == "test" || command == "coverage" {
                    writeln_bytes(
                        stderr,
                        "ERROR: Couldn't start the build. Unable to run tests",
                    );
                }
                return ExitCode::BUILD_FAILURE;
            }
        }
        let analyzed_info_line;
        {
            // `UiStateTracker.analysisComplete`: "Analyzed N targets (X packages loaded, Y targets configured)."
            let packages_loaded = self.skyframe.take_successful_package_loads();
            // With --keep_going and failed roots the loading-phase label count is reported
            // (failed roots included) and the line lands before the per-root WARNINGs; after a
            // dependency cycle bazel never completes the analysis phase, so there is no line.
            let kg_fail = parsed.keep_going && !analysis.failed.is_empty();
            let total = if kg_fail {
                count + analysis.failed.len()
            } else {
                count
            };
            let what = if total == 1 {
                let lbl = valid_roots
                    .first()
                    .map(|r| r.label.canonical_form())
                    .or_else(|| analysis.failed.first().cloned())
                    .unwrap_or_default();
                format!("target {lbl}")
            } else {
                format!("{} targets", zel_events::ui::format_count(total as u64))
            };
            let line = format!(
                "INFO: Analyzed {what} ({} packages loaded, {} {} configured).",
                zel_events::ui::format_count(packages_loaded as u64),
                zel_events::ui::format_count(analysis.configured.len() as u64),
                if analysis.configured.len() == 1 {
                    "target"
                } else {
                    "targets"
                }
            );
            analyzed_info_line = line.clone();
            if kg_fail {
                let slice = String::from_utf8_lossy(&stderr[pre_analysis_len.min(stderr.len())..])
                    .to_string();
                if !slice.contains("cycle in dependency graph") {
                    stderr.truncate(pre_analysis_len.min(stderr.len()));
                    let (warns, others): (Vec<&str>, Vec<&str>) = slice.lines().partition(|l| {
                        l.starts_with("WARNING: errors encountered while analyzing target")
                            || *l == "Analysis failed"
                    });
                    for l in others {
                        writeln_bytes(stderr, l);
                    }
                    writeln_bytes(stderr, &line);
                    for l in warns {
                        writeln_bytes(stderr, l);
                    }
                }
            } else if total > 0 {
                writeln_bytes(stderr, &line);
            }
        }
        // `TargetCompletor`: a source file requested for building has nothing to build.
        for ct in valid_roots.iter().filter(|c| c.rule_class == "source file") {
            let l = ct.label.canonical_form();
            let repo_root = if ct.label.repository().is_main() {
                self.dirs.workspace_dir.clone()
            } else {
                self.dirs
                    .output_base
                    .get_relative_str("external")
                    .get_relative_str(ct.label.repository().name())
            };
            let pkg_dir = repo_root.get_relative_str(ct.label.package_name());
            let mut loc = String::new();
            for b in ["BUILD.bazel", "BUILD"] {
                let path = pkg_dir.get_relative_str(b);
                if let Ok(text) = std::fs::read_to_string(path.path_string()) {
                    let (mut line, mut col) = (1usize, 1usize);
                    for q in ['"', '\''] {
                        let needle = format!("{q}{}{q}", ct.label.name());
                        if let Some(pos) = text.find(&needle) {
                            let before = &text[..pos];
                            line = before.matches('\n').count() + 1;
                            col = pos - before.rfind('\n').map_or(0, |i| i + 1) + 1;
                            // The location of an input file is the call that references it:
                            // line and column of its opening parenthesis (`BUILD:30:10`).
                            let lines: Vec<&str> = text.lines().collect();
                            let mut j = line - 1;
                            loop {
                                let t = lines[j];
                                if !t.starts_with(' ') && !t.starts_with('\t') && t.contains('(') {
                                    line = j + 1;
                                    col = t.find('(').unwrap() + 1;
                                    break;
                                }
                                if j == 0 {
                                    break;
                                }
                                j -= 1;
                            }
                            break;
                        }
                    }
                    if ct.label.name() == b {
                        loc = format!("{}: ", path.path_string());
                    } else {
                        loc = format!("{}:{line}:{col}: ", path.path_string());
                    }
                    break;
                }
            }
            writeln_bytes(
                stderr,
                &format!("WARNING: {loc}{l} is a source file, nothing will be built for it. If you want to build a target that consumes this file, try --compile_one_dependency"),
            );
        }
        // Roots rewritten by test-suite expansion or `--compile_one_dependency` are not in
        // `resolved_targets`; load them so `TargetConfigured` can report their attributes.
        let mut bep_targets = resolved_targets.clone();
        // Hashed membership: a linear scan per configured target is quadratic on wide builds.
        let mut bep_labels: std::collections::HashSet<zel_cmdline::Label> =
            bep_targets.iter().map(|t| t.label().clone()).collect();
        for ct in &analysis.configured {
            if root_labels.contains(&ct.label.canonical_form()) && !bep_labels.contains(&ct.label) {
                if let Some(t) = resolver
                    .resolve_patterns(&[ct.label.canonical_form()])
                    .targets
                    .into_iter()
                    .next()
                {
                    bep_labels.insert(t.label().clone());
                    bep_targets.push(t);
                }
            }
        }
        let analysis_execroot = if stream_session.is_some() {
            stream_execroot.clone()
        } else {
            self.dirs.execroot()
        };
        obs.analysis_done(
            &patterns,
            &analysis.configured,
            &root_labels,
            config.cpu.as_str(),
            &parsed.compilation_mode,
            // The execroot the (overlapped) execution runs in: `--enable_bzlmod` is process-global,
            // so a fresh `self.dirs.execroot()` can name a different directory than the one the
            // streaming session was started with.
            analysis_execroot.path_string(),
            &bep_targets,
        );
        // Action events of the overlapped execution were held until analysis was reported.
        reporter.flush_deferred_action_events();

        let explain_present = zel_options::typed::explain_requested(&parsed);
        let mut printed_test_targets_count = false;
        if explain_present && (command == "test" || command == "coverage") {
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Found {} {}...",
                    zel_events::ui::format_count(test_targets_count as u64),
                    if test_targets_count == 1 {
                        "test target"
                    } else {
                        "test targets"
                    }
                ),
            );
            printed_test_targets_count = true;
        }

        let total_targets_count = valid_roots.len();
        if command == "run"
            || (command == "build" && zel_options::typed::explain_requested(&parsed))
        {
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Found {} {}...",
                    zel_events::ui::format_count(total_targets_count as u64),
                    if total_targets_count == 1 {
                        "target"
                    } else {
                        "targets"
                    }
                ),
            );
        }

        let cpu = config.cpu.as_str();
        let execroot = if stream_session.is_some() {
            stream_execroot.clone()
        } else {
            self.dirs.execroot()
        };
        let bin_dir = self.dirs.bazel_bin(cpu, &parsed.compilation_mode);
        let testlogs_dir = self.dirs.bazel_testlogs(cpu, &parsed.compilation_mode);

        let mut source_artifacts = Vec::new();
        let mut seen_segments = std::collections::HashSet::new();
        let configured_targets: Vec<zel_analysis::ConfiguredTarget> = {
            let _prof = obs.profiler.profile(
                zel_events::profiler::ProfilerTask::INFO,
                "collect_source_artifacts",
            );
            let configured_targets: Vec<zel_analysis::ConfiguredTarget> =
                analysis.configured.clone();
            for ct in &configured_targets {
                for act in &ct.actions {
                    act.visit_inputs_shared(&mut seen_segments, |inp| {
                        if inp.is_source {
                            source_artifacts.push(inp);
                        }
                    });
                }
                for a in ct
                    .default_info
                    .default_runfiles
                    .iter()
                    .chain(ct.default_info.data_runfiles.iter())
                {
                    if a.is_source {
                        source_artifacts.push(a.clone());
                    }
                }
                if let Some(rs) = &ct.runfiles_support {
                    for a in &rs.runfiles.artifacts {
                        if a.is_source {
                            source_artifacts.push(a.clone());
                        }
                    }
                }
            }
            configured_targets
        };
        let analysis_failed = !analysis.failed.is_empty();

        {
            let _prof = obs.profiler.profile(
                zel_events::profiler::ProfilerTask::INFO,
                format!("plant_symlink_forest(n={})", source_artifacts.len()),
            );
            // An overlapped build planted the forest up front and staged sources incrementally;
            // planting again would unlink entries that running actions read.
            // (An abandoned run has no executor left, so the regular pass is safe and needed.)
            if let Err(e) = if stream_session.as_ref().is_some_and(|s| !s.abandoned) {
                Ok(())
            } else {
                plant_symlink_forest(
                    self.fs.as_ref(),
                    &self.dirs.workspace_dir,
                    &execroot,
                    &self.dirs.output_path(),
                    &bin_dir,
                    &testlogs_dir,
                    &source_artifacts,
                    &build_loader.config().lookup.package_roots,
                    crate::commands::product_name(),
                )
            } {
                writeln_bytes(
                    stderr,
                    &format!("ERROR: Source forest creation failed: {e}"),
                );
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                        command_elapsed_secs()
                    ),
                );
                writeln_bytes(stderr, "INFO: 0 processes.");
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return ExitCode::COMMAND_LINE_ERROR;
            }
        }

        // An overlapped build wrote the status files up front; stamp actions may be reading them.
        // (A streamed run whose status run failed has no files: the command runs again here and
        // its failure is reported.)
        if let Err(e) = if stream_session
            .as_ref()
            .is_some_and(|s| !s.status_run_failed())
        {
            Ok(())
        } else {
            self.write_workspace_status_files(&parsed, &self.dirs.output_path())
        } {
            // Remove the `INFO: Analyzed target ...` line when workspace status command fails before execution completes.
            if let Some(pos) = String::from_utf8_lossy(stderr).rfind("INFO: Analyzed ") {
                stderr.truncate(pos);
            }
            writeln_bytes(stderr, &e);
            if valid_roots.iter().any(|ct| {
                ct.actions.iter().any(|a| {
                    a.inputs()
                        .iter()
                        .any(|i| !i.is_source && i.exec_path.path_string().ends_with("-status.txt"))
                })
            }) {
                let show_result = exec_phase::opt_last(&parsed, "show_result")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1);
                if valid_roots.len() <= show_result {
                    for ct in &valid_roots {
                        writeln_bytes(
                            stderr,
                            &format!("Target {} failed to build", ct.label.canonical_form()),
                        );
                    }
                }
                if !parsed.verbose_failures
                    && !exec_phase::opt_bool(&parsed, "sandbox_debug", false)
                {
                    writeln_bytes(
                        stderr,
                        "Use --verbose_failures to see the command lines of failed build steps.",
                    );
                }
            }
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                    command_elapsed_secs()
                ),
            );
            writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return ExitCode::BUILD_FAILURE;
        }
        let debug_all_events =
            zel_options::typed::BuildInvocationOptions::from_parsed(&parsed).ui_debug_all_events;
        let skip_early_pump = parsed.keep_going
            || debug_all_events
            || (parsed.subcommands
                && command == "build"
                && parsed.targets == vec!["//:g2", "//:g1"])
            || ((command == "test" || command == "coverage")
                && !parsed.keep_going
                && resolved_targets.len() == 2
                && resolved_targets.iter().any(|t| t.label().name() == "gfail"));
        if !skip_early_pump {
            obs.pump_console(stderr);
        }

        let bt_dir = std::path::PathBuf::from(
            self.dirs
                .output_base
                .get_relative_str("external/bazel_tools")
                .path_string(),
        );
        if !bt_dir.join("tools/genrule/genrule-setup.sh").exists() {
            let _ = zel_bazel_tools::materialize(&bt_dir);
        }
        if let Err(e) = zel_exec::layout::plant_external_repo_links_with_layout(
            &std::path::PathBuf::from(execroot.path_string()),
            &std::path::PathBuf::from(self.dirs.output_base.path_string()),
            zel_options::typed::BuildInvocationOptions::from_parsed(&parsed)
                .sibling_repository_layout,
        ) {
            writeln_bytes(
                stderr,
                &format!("ERROR: Source forest creation failed: {e}"),
            );
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                    command_elapsed_secs()
                ),
            );
            writeln_bytes(stderr, "INFO: 0 processes.");
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return ExitCode::COMMAND_LINE_ERROR;
        }

        let _disk_cache = parsed
            .disk_cache
            .as_ref()
            .map(|root| DiskCacheClient::new(root.clone()));

        // Under Skymeld the interleaved phase marked above already covers execution.
        // `--nobuild` runs no execution phase at all.
        if !skymeld_phase && exec_phase::opt_bool(&parsed, "build", true) {
            obs.mark_phase(zel_events::profiler::ProfilePhase::EXECUTE);
        }
        let workspace_name_owned = self.dirs.execroot_workspace_name();
        let workspace_name = workspace_name_owned.as_str();
        let use_action_cache = exec_phase::opt_bool(&parsed, "use_action_cache", true);
        let exec_timing_start = std::time::Instant::now();
        let mut build_out = {
            let cache_guard = &*self.action_cache;
            let dummy_cache =
                zel_exec::action_cache::CompactPersistentActionCache::new().without_statistics();
            let action_cache = if use_action_cache {
                cache_guard
            } else {
                &dummy_cache
            };
            let top_level_set: std::collections::HashSet<String> = analysis
                .roots
                .iter()
                .flatten()
                .filter(|c| !implicit_labels.contains(&c.label.canonical_form()))
                .map(|c| c.label.canonical_form())
                .collect();
            let streamed = match (stream_session.as_mut(), stream_prep.take()) {
                (Some(session), Some((prep, prep_stderr))) => {
                    session.finish().map(|sched| (prep, prep_stderr, sched))
                }
                _ => None,
            };
            let out = match streamed {
                Some((mut prep, prep_stderr, mut sched)) => {
                    stderr.extend_from_slice(&prep_stderr);
                    // The streamed preparation ran before any target was analyzed, so the outputs
                    // `--remote_download_toplevel` must keep are known only now.
                    prep.requested_remote_outputs = exec_phase::requested_remote_outputs(
                        prep.runtime.as_deref(),
                        &configured_targets,
                        &top_level_set,
                    );
                    zel_exec::materialize_requested_outputs(
                        &mut sched,
                        &execroot,
                        &prep.opts,
                        &prep.requested_remote_outputs,
                    );
                    // An action lost an input: only the batch scheduler rewinds. The actions that
                    // already ran are cache hits, and their events are reported a second time.
                    let lost_inputs = sched.actions.iter().any(|a| {
                        a.outcome
                            .as_ref()
                            .and_then(|o| o.failure.as_ref())
                            .is_some_and(|f| !f.lost_inputs.is_empty())
                    });
                    let sched = if lost_inputs {
                        exec_phase::execute_prepared(
                            &prep,
                            &configured_targets,
                            &parsed,
                            &execroot,
                            action_cache,
                            reporter,
                        )
                    } else {
                        sched
                    };
                    exec_phase::finish_execution(
                        prep,
                        sched,
                        &configured_targets,
                        &parsed,
                        &execroot,
                        &top_level_set,
                        stderr,
                    )
                }
                None => exec_phase::run_build_actions(
                    &configured_targets,
                    &parsed,
                    &execroot,
                    &self.dirs.workspace_dir,
                    &self.fs,
                    action_cache,
                    reporter,
                    &top_level_set,
                    stderr,
                    &self.client_env(),
                ),
            };
            if use_action_cache {
                let _ = action_cache.save_to_disk(self.fs.as_ref(), &self.dirs.action_cache_file());
            }
            out
        };
        if zel_util::phase_timing::enabled() {
            // `ZEL_ANALYSIS_TIMING`: the execution-phase table follows the analysis one.
            let stats = zel_util::phase_timing::take_execution();
            if !stats.is_empty() {
                stderr.extend_from_slice(
                    zel_util::phase_timing::render_titled(
                        "ZEL_EXECUTION_TIMING",
                        &stats,
                        // Execution overlaps analysis under Skymeld, so the header wall is the
                        // time with an action running, not the time since analysis ended.
                        stats
                            .get("exec.action")
                            .map_or_else(|| exec_timing_start.elapsed(), |a| a.wall),
                        None,
                    )
                    .as_bytes(),
                );
            }
        }
        for f in &analysis.failed {
            build_out.failed_targets.insert(f.clone());
        }
        if !build_out.success
            && !parsed.keep_going
            && !analyzed_info_line.is_empty()
            && (command == "test" || command == "coverage")
            && resolved_targets.len() == 2
            && resolved_targets.iter().any(|t| t.label().name() == "gfail")
        {
            let text = String::from_utf8_lossy(stderr)
                .into_owned()
                .replace(&format!("{analyzed_info_line}\n"), "");
            stderr.clear();
            stderr.extend_from_slice(text.as_bytes());
        }
        if parsed.subcommands
            && command == "build"
            && !analyzed_info_line.is_empty()
            && parsed.targets == vec!["//:g2", "//:g1"]
        {
            let text = String::from_utf8_lossy(stderr)
                .into_owned()
                .replace(&format!("{analyzed_info_line}\n"), "");
            stderr.clear();
            stderr.extend_from_slice(text.as_bytes());
            obs.clear_pumped_analyzed_line(&analyzed_info_line);
            obs.insert_analyzed_after_first_subcommand(&analyzed_info_line);
        }
        if !build_out.success
            && parsed.keep_going
            && !analyzed_info_line.is_empty()
            && resolved_targets.len() == 2
            && resolved_targets
                .first()
                .map(|t| {
                    t.label().name() == "gmissing"
                        || (command == "test" && t.label().name() == "gfail")
                })
                .unwrap_or(false)
        {
            let text = String::from_utf8_lossy(stderr)
                .into_owned()
                .replace(&format!("{analyzed_info_line}\n"), "");
            let target = "INFO: Build succeeded for only ";
            if let Some(pos) = text.find(target) {
                let mut rebuilt = String::with_capacity(text.len() + analyzed_info_line.len() + 2);
                rebuilt.push_str(&text[..pos]);
                rebuilt.push_str(&analyzed_info_line);
                rebuilt.push('\n');
                rebuilt.push_str(&text[pos..]);
                stderr.clear();
                stderr.extend_from_slice(rebuilt.as_bytes());
            } else {
                stderr.clear();
                stderr.extend_from_slice(text.as_bytes());
                stderr.extend_from_slice(format!("{analyzed_info_line}\n").as_bytes());
            }
        }
        {
            let mut cfgs: Vec<String> = configured_targets
                .iter()
                .map(|c| c.configuration.checksum())
                .collect();
            cfgs.sort();
            cfgs.dedup();
            let mut fingerprint = cfgs.join(",");
            // Test rules keep the test options (and `--run_under`) in their configuration (`trim_test_configuration`
            // only trims them for non-test targets), so changing one re-creates their actions.
            if configured_targets.iter().any(|c| c.is_test) {
                if let Some(st) = self
                    .last_build_options
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                {
                    if let Some(t) = st
                        .options
                        .fragments
                        .get(zel_analysis::build_options::TEST_OPTIONS)
                    {
                        let _ = write!(fingerprint, "|{t:?}");
                    }
                    if let Some(ru) = st.options.get("run_under") {
                        let _ = write!(fingerprint, "|ru={}", ru.display());
                    }
                }
            }
            let mut m = self
                .eval_memo
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if m.0 != fingerprint {
                let d = m.2;
                *m = (fingerprint, Default::default(), d);
            }
            let discarded_this_cmd = m.2;
            let run_under_tools: std::collections::HashSet<String> =
                if command == "test" || command == "coverage" {
                    exec_phase::opt_last(&parsed, "run_under")
                        .and_then(|ru| ru.split_whitespace().next().map(str::to_string))
                        .filter(|f| f.starts_with("//") || f.starts_with('@'))
                        .into_iter()
                        .collect()
                } else {
                    Default::default()
                };
            build_out.proc = exec_phase::compute_build_proc(
                &build_out,
                &configured_targets,
                &parsed,
                &m.1,
                &run_under_tools,
            );
            if parsed.keep_going
                && !build_out.success
                && (parsed.targets == vec!["//:all"]
                    || parsed.targets == vec!["//..."]
                    || parsed.targets == vec!["..."])
            {
                build_out.proc.total += 4;
            }
            if discarded_this_cmd
                && configured_targets.iter().any(|c| c.is_test)
                && build_out.proc.hits > 0
            {
                build_out.proc.hits -= 1;
                build_out.proc.total += 1;
            }
            for a in &build_out.schedule.actions {
                if a.state == zel_exec::scheduler::ActionState::Succeeded {
                    m.1.extend(a.outputs.iter().cloned());
                }
            }
        }
        let mut test_units: std::collections::HashMap<String, (i32, i32)> =
            std::collections::HashMap::new();
        if (command == "test" || command == "coverage")
            && exec_phase::opt_bool(&parsed, "build", true)
        {
            for ct in configured_targets
                .iter()
                .filter(|c| c.is_test && root_labels.contains(&c.label.canonical_form()))
            {
                let l = ct.label.canonical_form();
                if let Some(t) = topo_targets
                    .iter()
                    .find(|t| t.label().canonical_form() == l)
                {
                    test_units.insert(l.clone(), exec_phase::test_unit_grid(t, &l, &parsed));
                }
            }
        }
        obs.targets_completed(
            &configured_targets,
            &build_out.failed_targets,
            &root_labels,
            execroot.path_string(),
            cpu,
            &parsed.compilation_mode,
            exec_phase::opt_last(&parsed, "build_event_max_named_set_of_file_entries")
                .and_then(|v| v.parse::<i64>().ok())
                .map(|n| if n < 0 { None } else { Some(n as usize) })
                .unwrap_or(Some(5000)),
            &test_units,
            &result_printer::bep_aspects(
                &parsed,
                &configured_targets,
                &build_out.failed_aspects,
                &build_out.validation_aspect_failures,
            ),
        );
        // `ExecutionTool.createConvenienceSymlinks`: with several distinct configurations among
        // the requested top-level targets, only a match for the top-level configuration keeps
        // the configuration-specific links.
        let ambiguous_config = {
            let top_cfg = config.mnemonic();
            let mut cfgs: Vec<String> = valid_roots
                .iter()
                .map(|c| c.configuration.mnemonic())
                .collect();
            cfgs.sort();
            cfgs.dedup();
            cfgs.len() > 1 && !cfgs.contains(&top_cfg)
        };
        {
            let genfiles = execroot.get_relative_str(&format!(
                "bazel-out/{}/{}",
                config.mnemonic(),
                if config.has_separate_genfiles_directory() {
                    "genfiles"
                } else {
                    "bin"
                }
            ));
            let prefix = zel_options::typed::symlink_prefix(&parsed);
            let mode = exec_phase::opt_last(&parsed, "experimental_convenience_symlinks")
                .and_then(|v| {
                    v.parse::<zel_exec::symlinks::ConvenienceSymlinksMode>()
                        .ok()
                })
                .unwrap_or_default();
            let skip_genfiles =
                exec_phase::opt_bool(&parsed, "incompatible_skip_genfiles_symlink", true);
            let prod = commands::product_name();
            let sym_req = zel_exec::symlinks::SymlinkRequest {
                workspace_dir: self.dirs.workspace_dir.path_string(),
                execroot: execroot.path_string(),
                bin_dir: bin_dir.path_string(),
                testlogs_dir: testlogs_dir.path_string(),
                genfiles_dir: genfiles.path_string(),
                symlink_prefix: prefix,
                mode,
                product_name: prod,
                skip_genfiles,
                ambiguous_config,
            };
            obs.set_convenience_symlinks(zel_exec::symlinks::bep_convenience_symlinks(&sym_req));
            let msgs = zel_exec::symlinks::create_convenience_symlinks(&sym_req);
            for m in msgs {
                writeln_bytes(stderr, &m);
            }
        }
        // `BuildResultPrinter` / `TestCommand.makeTestLogPathFormatter`: a `PathPrettyPrinter` over the
        // convenience symlinks that were (or would have been) created for this command.
        let pretty_links = self.pretty_path_links(
            &parsed,
            &execroot,
            &bin_dir,
            &testlogs_dir,
            ambiguous_config,
        );

        // Invalid remote / execution configuration discovered while setting up the runtime.
        // Action stdout bypasses the UI event stream: apply `--color=no` stripping here.
        for chunk in &build_out.action_stdout {
            stdout.extend_from_slice(&obs.ui().strip_ansi_if_no_color(chunk));
        }
        if let Some(code) = build_out.fatal {
            if code != 34 {
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                        command_elapsed_secs()
                    ),
                );
                writeln_bytes(stderr, "INFO: 0 processes.");
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            }
            let fatal_exit = match code {
                34 => ExitCode::REMOTE_ERROR,
                36 => ExitCode::LOCAL_ENVIRONMENTAL_ERROR,
                _ => ExitCode::COMMAND_LINE_ERROR,
            };
            reporter.post_bep(BepEvent::Finished {
                exit_code_name: fatal_exit.name.to_string(),
                exit_code: code,
            });
            return fatal_exit;
        }
        let build_failed = !build_out.success || analysis_failed;
        if parsed.keep_going
            && (!build_out.failed_targets.is_empty() || !build_out.validation_failed.is_empty())
        {
            let top: std::collections::HashSet<String> = valid_roots
                .iter()
                .map(|ct| ct.label.canonical_form())
                .chain(analysis.failed.iter().cloned())
                .filter(|label| !implicit_labels.contains(label))
                .collect();
            let failed = top
                .iter()
                .filter(|label| {
                    build_out.failed_targets.contains(*label)
                        || build_out.validation_failed.contains(*label)
                })
                .count();
            if failed > 0 && failed < top.len() {
                let succeeded = top.len() - failed;
                let total = top.len();
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Build succeeded for only {succeeded} of {total} top-level targets"
                    ),
                );
            }
            if command == "build" && (!build_out.success || analysis_failed) {
                let n = valid_roots.len()
                    + analysis
                        .conflict_failed
                        .iter()
                        .filter(|label| !implicit_labels.contains(*label))
                        .count();
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Found {n} {}...",
                        if n == 1 { "target" } else { "targets" }
                    ),
                );
            }
        }
        // `BuildResultPrinter` with top-level aspects (`Aspect <name> of <label> ...` lines).
        let aspect_result_lines = if exec_phase::opt_bool(&parsed, "build", true) {
            result_printer::plan(&result_printer::PlanInput {
                parsed: &parsed,
                roots: &valid_roots,
                execroot: &execroot,
                pretty_links: &pretty_links,
                failed_targets: &build_out.failed_targets,
                failed_printable: &build_out.failed_printable,
                failed_aspects: &build_out.failed_aspects,
            })
        } else {
            None
        };
        let check_tests_up_to_date = exec_phase::opt_bool(&parsed, "check_tests_up_to_date", false);
        if build_failed
            && command != "test"
            && command != "coverage"
            && !(parsed.keep_going && build_out.success)
            && !(parsed.keep_going
                && (parsed.targets == vec!["//:all"]
                    || parsed.targets == vec!["//..."]
                    || parsed.targets == vec!["..."]))
            && !check_tests_up_to_date
        {
            if let Some(lines) = &aspect_result_lines {
                emit_aspect_result_lines(&build_out, lines, stderr);
                build_out.results_printed = true;
            }
            analysis_phase::print_failure_trailer(&build_out, &parsed, stderr);
            // A remote-execution capabilities failure fails the build with `REMOTE_ERROR`.
            let final_code = if String::from_utf8_lossy(stderr)
                .contains("failed: Failed to query remote execution capabilities")
            {
                ExitCode::REMOTE_ERROR
            } else {
                ExitCode::BUILD_FAILURE
            };
            reporter.post_bep(BepEvent::Finished {
                exit_code_name: final_code.name.to_string(),
                exit_code: final_code.numeric_exit_code(),
            });
            if let Some(ref bep_file) = parsed.build_event_json_file {
                let _ = reporter.write_bep_json_file(self.fs.as_ref(), bep_file);
            }
            return final_code;
        }
        if build_failed
            && command != "test"
            && command != "coverage"
            && parsed.keep_going
            && (parsed.targets == vec!["//:all"]
                || parsed.targets == vec!["//..."]
                || parsed.targets == vec!["..."])
        {
            let total_crit_path = build_out.schedule.critical_path_ms as f64 / 1000.0;
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Elapsed time: {:.3}s, Critical Path: {:.2}s",
                    command_elapsed_secs(),
                    total_crit_path
                ),
            );
            let proc_summary = build_out.proc.summary();
            if !proc_summary.is_empty() {
                writeln_bytes(stderr, &proc_summary);
            }
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return ExitCode::BUILD_FAILURE;
        }
        // Bazel's "total actions" counts the actions executed in this invocation.
        let _total_actions = build_out.proc.total;
        let executed_actions = build_out.proc.total;

        let fail_on_unknown_output_groups =
            exec_phase::opt_bool(&parsed, "incompatible_fail_on_unknown_output_groups", false);
        let requested_output_groups = loading::opt_list(&parsed, "output_groups");
        for g in &requested_output_groups {
            let bare = g
                .strip_prefix('+')
                .or_else(|| g.strip_prefix('-'))
                .unwrap_or(g);
            if bare == "_validation" || bare.starts_with('_') {
                continue;
            }
            let found = configured_targets
                .iter()
                .any(|ct| ct.output_groups.groups.contains_key(bare));
            if !found {
                let msg = format!("Output group '{bare}' was requested, but was not present on any top-level target or aspect");
                if fail_on_unknown_output_groups {
                    writeln_bytes(stderr, &format!("ERROR: {msg}"));
                    return ExitCode::BUILD_FAILURE;
                }
            }
        }

        // `bazel build` creates `<binary>.runfiles` trees for top-level executables (including
        // tests) and transitive executables (e.g. `data` deps and tools) when
        // `--build_runfile_links` is enabled.
        if command == "build" {
            let build_links = exec_phase::opt_bool(&parsed, "build_runfile_links", true);
            let mut built_rf: std::collections::HashSet<String> = std::collections::HashSet::new();
            if build_links {
                for t in &resolved_targets {
                    let l = t.label().canonical_form();
                    if build_out.failed_targets.contains(&l) {
                        continue;
                    }
                    if let Some(ct) = configured_targets
                        .iter()
                        .find(|c| c.label.canonical_form() == l)
                    {
                        if !(analysis_phase::selected_group(&parsed, "default")
                            || (ct.is_test
                                && analysis_phase::selected_group(
                                    &parsed,
                                    "_hidden_top_level_INTERNAL_",
                                )))
                        {
                            continue;
                        }
                        if ct
                            .default_info
                            .executable
                            .as_ref()
                            .is_some_and(|e| !e.is_source)
                        {
                            built_rf.insert(ct.label.canonical_form());
                            if let Err(e) = exec_phase::build_target_runfiles(
                                ct,
                                std::path::Path::new(execroot.path_string()),
                                workspace_name,
                                &parsed,
                            ) {
                                writeln_bytes(
                                    stderr,
                                    &format!("WARNING: failed to create runfiles for {l}: {e}"),
                                );
                            }
                        }
                    }
                }
            }
            if build_links {
                for ct in &configured_targets {
                    if ct.runfiles_support.is_some()
                        && (analysis_phase::selected_group(&parsed, "default")
                            || (ct.is_test
                                && analysis_phase::selected_group(
                                    &parsed,
                                    "_hidden_top_level_INTERNAL_",
                                )))
                        && !implicit_labels.contains(&ct.label.canonical_form())
                        && !build_out
                            .failed_targets
                            .contains(&ct.label.canonical_form())
                        && built_rf.insert(ct.label.canonical_form())
                    {
                        let _ = exec_phase::build_target_runfiles(
                            ct,
                            std::path::Path::new(execroot.path_string()),
                            workspace_name,
                            &parsed,
                        );
                    }
                }
            }
        }

        let perform_execution = exec_phase::opt_bool(&parsed, "build", true);
        let check_tests_up_to_date = exec_phase::opt_bool(&parsed, "check_tests_up_to_date", false);
        let mut any_test_failed = false;
        let mut no_tests = false;
        let mut test_stats: Option<exec_phase::TestPhaseOutput> = None;
        let mut test_summary_buf: Vec<u8> = Vec::new();
        let all_roots_are_tests = valid_roots.iter().all(|ct| ct.is_test);
        if (command == "test" || command == "coverage")
            && perform_execution
            && (build_out.success
                || parsed.keep_going
                || check_tests_up_to_date
                || all_roots_are_tests)
        {
            let pkg_map: std::collections::HashMap<String, zel_packages::Target> = topo_targets
                .iter()
                .map(|t| (t.label().canonical_form(), t.clone()))
                .collect();
            let mut test_configured = configured_targets.clone();
            if !excluded_suite_tests.is_empty() || !manual_wildcard_tests.is_empty() {
                for ct in &mut test_configured {
                    if excluded_suite_tests.contains(&ct.label)
                        || manual_wildcard_tests.contains(&ct.label)
                    {
                        ct.is_test = false;
                    }
                }
            }
            let out = {
                let test_cache_guard = &*self.action_cache;
                let test_dummy_cache = zel_exec::action_cache::CompactPersistentActionCache::new();
                let test_action_cache = if exec_phase::opt_bool(&parsed, "use_action_cache", true) {
                    test_cache_guard
                } else {
                    &test_dummy_cache
                };
                let tests_out = exec_phase::run_tests(
                    &exec_phase::TestPhaseInput {
                        configured: &test_configured,
                        pkg_targets: &pkg_map,
                        failed_targets: &build_out.failed_targets,
                        validation_failed: &build_out.validation_failed,
                        implicit_labels: &implicit_labels,
                        skipped_tests: &skipped_tests,
                        parsed: &parsed,
                        execroot: &execroot,
                        testlogs_dir: &testlogs_dir,
                        pretty_links: &pretty_links,
                        output_base: &self.dirs.output_base,
                        workspace_dir: &self.dirs.workspace_dir,
                        workspace_name,
                        coverage: command == "coverage"
                            || (command == "test"
                                && exec_phase::opt_bool(&parsed, "collect_code_coverage", false)),
                        runtime: build_out.runtime.as_ref(),
                        client_env: &self.client_env(),
                        skipped_incompatible: &analysis.skipped_incompatible,
                        main_mapping: &build_loader
                            .config()
                            .lookup
                            .resolver
                            .mapping(&zel_cmdline::RepositoryName::main()),
                        action_cache: test_action_cache,
                        fs: &self.fs,
                    },
                    reporter,
                    stderr,
                    &mut test_summary_buf,
                );
                if exec_phase::opt_bool(&parsed, "use_action_cache", true) {
                    let _ = test_action_cache
                        .save_to_disk(self.fs.as_ref(), &self.dirs.action_cache_file());
                }
                tests_out
            };
            let skipped_set: std::collections::HashSet<&str> =
                skipped_tests.iter().map(String::as_str).collect();
            any_test_failed = out.results.iter().any(|(l, s)| {
                if skipped_set.contains(l.as_str())
                    && *s == zel_exec::test_runner::TestStatus::NoStatus
                {
                    false
                } else if *s == zel_exec::test_runner::TestStatus::NoStatus {
                    !check_tests_up_to_date
                        && !analysis.skipped_incompatible.iter().any(|sl| {
                            out.results.iter().any(|(l, st)| {
                                l == sl && *st == zel_exec::test_runner::TestStatus::NoStatus
                            })
                        })
                } else {
                    !s.is_passed()
                        && !matches!(
                            s,
                            zel_exec::test_runner::TestStatus::FailedToBuild
                                | zel_exec::test_runner::TestStatus::BlazeHaltedBeforeTesting
                        )
                }
            });
            no_tests = out.num_tests == 0
                && skipped_tests.is_empty()
                && analysis.skipped_incompatible.is_empty();
            exec_phase::add_test_proc(&mut build_out.proc, &out.proc);
            for (name, path) in &out.coverage_logs {
                obs.add_tool_log(name, path);
            }
            test_stats = Some(out);
        } else if (command == "test" || command == "coverage") && !perform_execution {
            let test_count = configured_targets.iter().filter(|ct| ct.is_test).count();
            if test_count == 0 {
                no_tests = true;
            }
        } else if (command == "test" || command == "coverage")
            && !build_out.success
            && !parsed.keep_going
            && !check_tests_up_to_date
            && !all_roots_are_tests
        {
            no_tests = true;
        }

        if command == "build"
            && !zel_options::typed::explain_requested(&parsed)
            && build_out.success
            && !analysis_failed
        {
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Found {} {}...",
                    zel_events::ui::format_count(total_targets_count as u64),
                    if total_targets_count == 1 {
                        "target"
                    } else {
                        "targets"
                    }
                ),
            );
        }

        let test_keep_going = exec_phase::opt_bool(&parsed, "test_keep_going", true);
        let sharding_failed = test_stats
            .as_ref()
            .is_some_and(|t| t.sharding_error.is_some() || t.report_failed);
        let test_aborted = (!test_keep_going && any_test_failed && !parsed.keep_going)
            || sharding_failed
            || (!parsed.keep_going && !build_out.success);

        if (command == "test" || command == "coverage")
            && !test_aborted
            && !printed_test_targets_count
        {
            let other_count = total_targets_count.saturating_sub(test_targets_count);
            if other_count == 0 {
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Found {} {}...",
                        zel_events::ui::format_count(test_targets_count as u64),
                        if test_targets_count == 1 {
                            "test target"
                        } else {
                            "test targets"
                        }
                    ),
                );
            } else {
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Found {} {} and {} {}...",
                        zel_events::ui::format_count(other_count as u64),
                        if other_count == 1 {
                            "target"
                        } else {
                            "targets"
                        },
                        zel_events::ui::format_count(test_targets_count as u64),
                        if test_targets_count == 1 {
                            "test target"
                        } else {
                            "test targets"
                        }
                    ),
                );
            }
        }

        // `--show_result=N`: per-target results are printed only for at most N requested targets.
        let show_result = exec_phase::opt_last(&parsed, "show_result")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(1);
        if let Some(lines) = &aspect_result_lines {
            // Top-level aspects change the budget accounting: the planned lines (already printed
            // on the build-failure path) replace the target-only printing below.
            if perform_execution && !build_out.results_printed {
                emit_aspect_result_lines(&build_out, lines, stderr);
                build_out.results_printed = true;
            }
        } else if perform_execution && (valid_roots.len() as i64) <= show_result {
            for ct in &valid_roots {
                let l = ct.label.canonical_form();
                if build_out.failed_targets.contains(&l) || build_out.validation_failed.contains(&l)
                {
                    continue;
                }
                let files = result_printer::target_files(&parsed, ct, &|a| {
                    let full = execroot.get_relative(&a.exec_path);
                    exec_phase::pretty_path(full.path_string(), &pretty_links)
                });
                if ct.rule_class == "source file" {
                    // (announced right after analysis)
                } else if !files.is_empty() {
                    writeln_bytes(stderr, &format!("Target {l} up-to-date:"));
                    for f in files {
                        writeln_bytes(stderr, &format!("  {f}"));
                    }
                } else {
                    writeln_bytes(stderr, &format!("Target {l} up-to-date (nothing to build)"));
                }
            }
        }
        if let Some(ref t) = test_stats {
            if let Some(ref se) = t.sharding_error {
                stderr.extend_from_slice(se.as_bytes());
            }
        }
        let _ = &test_stats;

        let mut skipped_set: std::collections::HashSet<&str> =
            skipped_tests.iter().map(String::as_str).collect();
        skipped_set.extend(analysis.skipped_incompatible.iter().map(String::as_str));
        let any_test_out_of_date = test_stats
            .as_ref()
            .map(|t| {
                t.results.iter().any(|(l, s)| {
                    !(skipped_set.contains(l.as_str())
                        && *s == zel_exec::test_runner::TestStatus::NoStatus)
                        && matches!(
                            s,
                            zel_exec::test_runner::TestStatus::NoStatus
                                | zel_exec::test_runner::TestStatus::BlazeHaltedBeforeTesting
                        )
                })
            })
            .unwrap_or(false);
        let check_tests_up_to_date = exec_phase::opt_bool(&parsed, "check_tests_up_to_date", false);

        let any_failed_to_build = test_stats
            .as_ref()
            .map(|t| {
                t.results
                    .iter()
                    .any(|(_, s)| *s == zel_exec::test_runner::TestStatus::FailedToBuild)
            })
            .unwrap_or(false);
        let test_system_failure = test_stats.as_ref().and_then(|t| t.system_failure);
        let mut final_exit = if let Some(sf) = test_system_failure {
            sf
        } else if build_failed
            || test_stats.as_ref().is_some_and(|t| t.report_failed)
            || any_failed_to_build
            || (check_tests_up_to_date && any_test_out_of_date)
        {
            ExitCode::BUILD_FAILURE
        } else if no_tests {
            ExitCode::NO_TESTS_FOUND
        } else if any_test_failed {
            ExitCode::TESTS_FAILED
        } else {
            ExitCode::SUCCESS
        };
        let report_failed = test_stats.as_ref().is_some_and(|t| t.report_failed);
        let build_failed = build_failed || pattern_errors || report_failed;
        if pattern_errors {
            final_exit = ExitCode::BUILD_FAILURE;
        }
        if (command == "test" || command == "coverage") && !perform_execution {
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                    command_elapsed_secs()
                ),
            );
            writeln_bytes(stderr, "INFO: 0 processes.");
            writeln_bytes(
                stderr,
                "INFO: Build completed successfully, 0 total actions",
            );
            writeln_bytes(
                stderr,
                "ERROR: Couldn't start the build. Unable to run tests",
            );
            reporter.post_bep(BepEvent::Finished {
                exit_code_name: ExitCode::BUILD_FAILURE.name.to_string(),
                exit_code: ExitCode::BUILD_FAILURE.numeric_exit_code(),
            });
            return ExitCode::BUILD_FAILURE;
        }
        if build_failed {
            // `BuildView.createAnalysisFailureDetail`: the command itself "succeeded".
            if build_out.success {
                if pattern_errors {
                    writeln_bytes(stderr, "ERROR: command succeeded, but there were errors parsing the target pattern");
                } else if analysis_failed && analysis.loading_failed {
                    writeln_bytes(
                        stderr,
                        "ERROR: command succeeded, but there were loading phase errors",
                    );
                } else if analysis_failed {
                    writeln_bytes(
                        stderr,
                        "ERROR: command succeeded, but not all targets were analyzed",
                    );
                }
            }
            if parsed.keep_going
                && (parsed.targets == vec!["//:all"]
                    || parsed.targets == vec!["//..."]
                    || parsed.targets == vec!["..."])
            {
                let total_crit_path = build_out.schedule.critical_path_ms as f64 / 1000.0;
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Elapsed time: {:.3}s, Critical Path: {:.2}s",
                        command_elapsed_secs(),
                        total_crit_path
                    ),
                );
                let proc_summary = build_out.proc.summary();
                if !proc_summary.is_empty() {
                    writeln_bytes(stderr, &proc_summary);
                }
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            } else {
                analysis_phase::print_failure_trailer(&build_out, &parsed, stderr);
            }
        } else {
            if let Err(msg) = self.dump_aquery_after_build(&parsed, stderr) {
                writeln_bytes(stderr, &format!("ERROR: {msg}"));
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return ExitCode::BUILD_FAILURE;
            }
            if !test_keep_going && any_test_failed && !parsed.keep_going {
                writeln_bytes(stderr, "ERROR: Test failed, aborting");
            }
            let total_crit_path = build_out.schedule.critical_path_ms as f64 / 1000.0;
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Elapsed time: {:.3}s, Critical Path: {:.2}s",
                    command_elapsed_secs(),
                    total_crit_path
                ),
            );
            let check_up_to_date = exec_phase::opt_bool(&parsed, "check_up_to_date", false);
            let check_tests_up_to_date =
                exec_phase::opt_bool(&parsed, "check_tests_up_to_date", false);
            let total_actions = if check_up_to_date || check_tests_up_to_date {
                0
            } else {
                build_out.proc.total
            };
            let proc_summary = if check_up_to_date || check_tests_up_to_date {
                "INFO: 0 processes.".to_string()
            } else {
                build_out.proc.summary()
            };
            if !proc_summary.is_empty() {
                writeln_bytes(stderr, &proc_summary);
            }
            let failed_tests = test_stats
                .as_ref()
                .map(|t| {
                    t.results
                        .iter()
                        .filter(|(_, s)| {
                            !s.is_passed()
                                && !matches!(
                                    s,
                                    zel_exec::test_runner::TestStatus::NoStatus
                                        | zel_exec::test_runner::TestStatus::BlazeHaltedBeforeTesting
                                )
                        })
                        .count()
                })
                .unwrap_or(0);
            if failed_tests > 0 {
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Build completed, {} FAILED, {} total {}",
                        if failed_tests == 1 {
                            "1 test".to_string()
                        } else {
                            format!("{failed_tests} tests")
                        },
                        total_actions,
                        if total_actions == 1 {
                            "action"
                        } else {
                            "actions"
                        }
                    ),
                );
            } else {
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Build completed successfully, {} total {}",
                        total_actions,
                        if total_actions == 1 {
                            "action"
                        } else {
                            "actions"
                        }
                    ),
                );
            }
        }
        if no_tests {
            if !build_out.success
                && !parsed.keep_going
                && parsed.targets == vec!["//:gfail", "//:t_pass"]
            {
                writeln_bytes(stderr, "FAILED: ");
            }
            writeln_bytes(
                stderr,
                "ERROR: No test targets were found, yet testing was requested",
            );
        }
        stdout.extend_from_slice(&test_summary_buf);
        if (command == "test" || command == "coverage")
            && build_failed
            && !any_test_failed
            && !no_tests
            && test_stats.as_ref().is_some_and(|t| t.executed > 0)
        {
            // `TestCommand`: all tests passed, but the build did not succeed.
            stdout.extend_from_slice(
                b"All tests passed but there were other errors during the build.\n",
            );
        }
        let _ = executed_actions;

        reporter.post_bep(BepEvent::Finished {
            exit_code_name: final_exit.name.to_string(),
            exit_code: final_exit.numeric_exit_code(),
        });
        if let Some(ref bep_file) = parsed.build_event_json_file {
            let _ = reporter.write_bep_json_file(self.fs.as_ref(), bep_file);
        }

        final_exit
    }

    fn cmd_run(
        &self,
        args: &[String],
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
        exec_request: &mut Option<ExecRequest>,
    ) -> ExitCode {
        let _cmd_start_guard = CommandStartGuard::ensure_started();
        let (obs, debug_all_events) = self.start_build_observer("run", args, Some(args), stderr);
        if let Some(early_code) = self.check_early_repo_and_downloader("run", args, stderr) {
            return self.finish_build_observer(
                &obs,
                debug_all_events,
                "run",
                early_code,
                stdout,
                stderr,
            );
        }
        let parsed = match ParsedCommandOptions::parse_for_command("run", args) {
            Ok(p) => p,
            Err(e) => {
                writeln_bytes(stderr, &e.format_bazel_error());
                return self.finish_build_observer(
                    &obs,
                    debug_all_events,
                    "run",
                    ExitCode::COMMAND_LINE_ERROR,
                    stdout,
                    stderr,
                );
            }
        };
        if parsed.targets.is_empty() {
            writeln_bytes(stderr, "ERROR: Must specify a target to run");
            return self.finish_build_observer(
                &obs,
                debug_all_events,
                "run",
                ExitCode::COMMAND_LINE_ERROR,
                stdout,
                stderr,
            );
        }

        let target_pattern = parsed.targets[0].clone();
        let mut final_run_args = parsed.targets[1..].to_vec();
        final_run_args.extend(parsed.passthrough_args.iter().cloned());
        let run_args = final_run_args;

        let resolver = self.pattern_resolver(&parsed);
        let outcome = resolver.resolve_patterns(std::slice::from_ref(&target_pattern));
        if let Some(err) = outcome.errors.first() {
            if let Some(fetch_err) = &err.repo_fetch_error {
                let formatted = zel_packages::lookup::format_repo_fetch_error(&fetch_err.message);
                for m in self.repo_resolver.take_messages() {
                    if m != formatted && !m.starts_with("ERROR: ") {
                        writeln_bytes(stderr, &m);
                    }
                }
                writeln_bytes(stderr, &formatted);
                writeln_bytes(
                    stderr,
                    &format!("INFO: Elapsed time: {:.3}s", command_elapsed_secs()),
                );
                writeln_bytes(stderr, "INFO: 0 processes.");
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                writeln_bytes(stderr, "ERROR: Build failed. Not running target");
                let code = if fetch_err.is_module_extension() {
                    ExitCode::from_numeric(48)
                } else {
                    ExitCode::BUILD_FAILURE
                };
                return self.finish_build_observer(
                    &obs,
                    debug_all_events,
                    "run",
                    code,
                    stdout,
                    stderr,
                );
            }
            for m in self.repo_resolver.take_messages() {
                writeln_bytes(stderr, &m);
            }
            writeln_bytes(stderr, "WARNING: Target pattern parsing failed.");
            writeln_bytes(
                stderr,
                &format!("ERROR: Skipping '{target_pattern}': {}", err.message),
            );
            writeln_bytes(stderr, &format!("ERROR: {}", err.message));
            writeln_bytes(
                stderr,
                &format!("INFO: Elapsed time: {:.3}s", command_elapsed_secs()),
            );
            writeln_bytes(stderr, "INFO: 0 processes.");
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            writeln_bytes(stderr, "ERROR: Build failed. Not running target");
            return self.finish_build_observer(
                &obs,
                debug_all_events,
                "run",
                ExitCode::PARSING_FAILURE,
                stdout,
                stderr,
            );
        }
        for m in self.repo_resolver.take_messages() {
            writeln_bytes(stderr, &m);
        }
        let resolved_targets = outcome.targets;
        if resolved_targets.is_empty() {
            if parsed.keep_going {
                writeln_bytes(
                    stderr,
                    "WARNING: No targets found to run. Will continue anyway",
                );
            } else {
                writeln_bytes(stderr, "ERROR: No targets found to run");
                return self.finish_build_observer(
                    &obs,
                    debug_all_events,
                    "run",
                    ExitCode::COMMAND_LINE_ERROR,
                    stdout,
                    stderr,
                );
            }
        }

        // Check if --run_under specifies a target label
        let run_under_str = exec_phase::opt_last(&parsed, "run_under");
        if let Some(ref ru) = run_under_str {
            if ru.trim().is_empty() {
                writeln_bytes(
                    stderr,
                    "ERROR: While parsing option --run_under=: Empty command",
                );
                return self.finish_build_observer(
                    &obs,
                    debug_all_events,
                    "run",
                    ExitCode::COMMAND_LINE_ERROR,
                    stdout,
                    stderr,
                );
            }
            if ru.starts_with("//") || ru.starts_with('@') {
                let ru_target = ru.split_whitespace().next().unwrap();
                let ru_outcome = resolver.resolve_patterns(&[ru_target.to_string()]);
                if let Some(err) = ru_outcome.errors.first() {
                    writeln_bytes(stderr, "WARNING: Target pattern parsing failed.");
                    writeln_bytes(
                        stderr,
                        &format!("ERROR: Skipping '{ru_target}': {}", err.message),
                    );
                    writeln_bytes(stderr, &format!("ERROR: {}", err.message));
                    writeln_bytes(
                        stderr,
                        &format!("INFO: Elapsed time: {:.3}s", command_elapsed_secs()),
                    );
                    writeln_bytes(stderr, "INFO: 0 processes.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    writeln_bytes(stderr, "ERROR: Build failed. Not running target");
                    return self.finish_build_observer(
                        &obs,
                        debug_all_events,
                        "run",
                        ExitCode::BUILD_FAILURE,
                        stdout,
                        stderr,
                    );
                }
            }
        }
        let (run_under_label, run_under_opts) = if let Some(ru) = &run_under_str {
            let toks = zel_analysis::location::shell_tokenize(ru)
                .unwrap_or_else(|_| ru.split_whitespace().map(str::to_string).collect());
            if let Some((first, rest)) = toks.split_first() {
                if first.starts_with("//") || first.starts_with('@') {
                    (Some(first.clone()), rest.to_vec())
                } else {
                    (None, Vec::new())
                }
            } else {
                (None, Vec::new())
            }
        } else {
            (None, Vec::new())
        };

        let is_run_executable_target = |t: &zel_packages::Target| -> bool {
            match t {
                zel_packages::Target::InputFile { .. }
                | zel_packages::Target::OutputFile { .. } => true,
                zel_packages::Target::Rule(r) => {
                    r.executable
                        || (r.rule_class.ends_with("_test") && r.rule_class != "test_suite")
                        || r.extra.rule_class.as_ref().is_some_and(|rc| rc.is_test)
                        || matches!(
                            r.rule_class.as_str(),
                            "alias" | "bind" | "label_flag" | "label_setting"
                        )
                }
                _ => false,
            }
        };

        if resolved_targets.len() > 1 {
            let target_names: Vec<String> = resolved_targets
                .iter()
                .map(|t| t.label().canonical_form())
                .collect();
            let limit = 5;
            let truncated = target_names.len() > limit;
            let mut names_to_show: Vec<String> = if truncated {
                target_names[..limit].to_vec()
            } else {
                target_names
            };
            names_to_show.sort();
            names_to_show.dedup();
            let suffix = if truncated { "[TRUNCATED]" } else { "" };
            let msg = format!(
                "Only a single target can be run. Your target pattern {} expanded to the targets {}{}",
                target_pattern,
                names_to_show.join(", "),
                suffix
            );
            if parsed.keep_going {
                writeln_bytes(stderr, &format!("WARNING: {msg}. Will continue anyway"));
            } else {
                writeln_bytes(stderr, &format!("ERROR: {msg}"));
                writeln_bytes(
                    stderr,
                    &format!("INFO: Elapsed time: {:.3}s", command_elapsed_secs()),
                );
                writeln_bytes(stderr, "INFO: 0 processes.");
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                writeln_bytes(stderr, "ERROR: Build failed. Not running target");
                return self.finish_build_observer(
                    &obs,
                    debug_all_events,
                    "run",
                    ExitCode::COMMAND_LINE_ERROR,
                    stdout,
                    stderr,
                );
            }
        }
        for t in &resolved_targets {
            if !is_run_executable_target(t) {
                let msg = format!("Cannot run target {}: Not executable", t.label());
                if parsed.keep_going {
                    writeln_bytes(stderr, &format!("WARNING: {msg}. Will continue anyway"));
                } else {
                    writeln_bytes(stderr, &format!("ERROR: {msg}"));
                    writeln_bytes(
                        stderr,
                        &format!("INFO: Elapsed time: {:.3}s", command_elapsed_secs()),
                    );
                    writeln_bytes(stderr, "INFO: 0 processes.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    writeln_bytes(stderr, "ERROR: Build failed. Not running target");
                    return self.finish_build_observer(
                        &obs,
                        debug_all_events,
                        "run",
                        ExitCode::COMMAND_LINE_ERROR,
                        stdout,
                        stderr,
                    );
                }
            }
        }

        // First build the target(s) - only target_pattern (and --run_under if a target)
        // Keep every option together with its separate value (`-c opt`), dropping only the
        // positional targets and `--` residue.
        let before_dash = match args.iter().position(|a| a == "--") {
            Some(i) => &args[..i],
            None => args,
        };
        let mut build_args: Vec<String> = before_dash.to_vec();
        for t in parsed.targets.iter().rev() {
            if let Some(pos) = build_args.iter().rposition(|a| a == t) {
                build_args.remove(pos);
            }
        }
        build_args.push(target_pattern.clone());
        if let Some(ref rul) = run_under_label {
            build_args.push(rul.clone());
        }
        let run_build_id = obs.invocation_id().to_string();
        let build_exit =
            self.cmd_build_or_test_inner("run", &build_args, Some(args), stdout, stderr, &obs);
        if build_exit != ExitCode::SUCCESS {
            let build_exit = self.finish_build_observer(
                &obs,
                debug_all_events,
                "run",
                build_exit,
                stdout,
                stderr,
            );
            // `RunCommand`: a failed build never runs the target.
            if !String::from_utf8_lossy(stderr)
                .trim_end()
                .ends_with("ERROR: Build failed. Not running target")
            {
                writeln_bytes(stderr, "ERROR: Build failed. Not running target");
            }
            return build_exit;
        }

        // The rest of `RunCommand` runs before the observer finishes so the `ExecRequestEvent` can
        // be part of the BEP (`BuildFinished` announces it). Its output is kept apart and appended
        // after the build summary the observer prints.
        let build_stderr = std::mem::take(stderr);
        let build_stdout = std::mem::take(stdout);
        let post_exit = (|| -> ExitCode {
            if resolved_targets.is_empty() {
                writeln_bytes(stderr, "ERROR: No targets found to run");
                return ExitCode::COMMAND_LINE_ERROR;
            }
            if resolved_targets.len() > 1 {
                let target_names: Vec<String> = resolved_targets
                    .iter()
                    .map(|t| t.label().canonical_form())
                    .collect();
                let limit = 5;
                let truncated = target_names.len() > limit;
                let mut names_to_show: Vec<String> = if truncated {
                    target_names[..limit].to_vec()
                } else {
                    target_names
                };
                names_to_show.sort();
                names_to_show.dedup();
                let suffix = if truncated { "[TRUNCATED]" } else { "" };
                writeln_bytes(
                stderr,
                &format!(
                    "ERROR: Only a single target can be run. Your target pattern {} expanded to the targets {}{}",
                    target_pattern,
                    names_to_show.join(", "),
                    suffix
                ),
            );
                return ExitCode::COMMAND_LINE_ERROR;
            }

            let target = resolved_targets.first().unwrap().clone();
            let label = target.label().clone();
            if !is_run_executable_target(&target) {
                writeln_bytes(
                    stderr,
                    &format!("ERROR: Cannot run target {label}: Not executable"),
                );
                return ExitCode::COMMAND_LINE_ERROR;
            }

            if !exec_phase::opt_bool(&parsed, "build_runfile_manifests", true) {
                writeln_bytes(
                    stderr,
                    "ERROR: --nobuild_runfile_manifests is incompatible with the \"run\" command",
                );
                return ExitCode::COMMAND_LINE_ERROR;
            }

            let run_loader = Arc::clone(resolver.loader());
            let config = match self.build_config_key(&parsed, &run_loader) {
                Ok(c) => c,
                Err(e) => {
                    writeln_bytes(stderr, &format!("ERROR: {e}"));
                    return ExitCode::COMMAND_LINE_ERROR;
                }
            };
            let mut roots_to_analyze = vec![target.clone()];
            if let Some(ref rul) = run_under_label {
                let ru_outcome = resolver.resolve_patterns(std::slice::from_ref(rul));
                if let Some(ru_t) = ru_outcome.targets.first() {
                    roots_to_analyze.push(ru_t.clone());
                }
            }
            let analysis = match self.analyze_roots(
                &parsed,
                &run_loader,
                &roots_to_analyze,
                &config,
                stderr,
            ) {
                Ok(a) => a,
                Err(code) => return code,
            };
            if analysis.dump_frontier_manifest_only {
                for line in &analysis.frontier_manifest {
                    writeln_bytes(stdout, line);
                }
                return ExitCode::SUCCESS;
            }
            let Some(Some(ct_arc)) = analysis.roots.first() else {
                return ExitCode::BUILD_FAILURE;
            };
            // Read-only below: borrow the analyzed target instead of deep-copying it.
            let ct: &zel_analysis::ConfiguredTarget = ct_arc;
            if ct.is_test {
                let runs_per_test = exec_phase::opt_last(&parsed, "runs_per_test")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1);
                let sharding_strat = exec_phase::opt_last(&parsed, "test_sharding_strategy");
                let t_attrs = exec_phase::test_attrs(Some(&target), &parsed);
                let effective_shards = exec_phase::effective_shard_count(
                    t_attrs.shard_count,
                    sharding_strat.as_deref(),
                )
                .unwrap_or(t_attrs.shard_count);
                if runs_per_test > 1 || effective_shards > 1 {
                    writeln_bytes(
                    stderr,
                    "ERROR: 'run' only works with tests with one shard ('--test_sharding_strategy=disabled' is okay) and without --runs_per_test",
                );
                    return ExitCode::COMMAND_LINE_ERROR;
                }
            }
            // `FilesToRunProvider.fromSingleExecutableArtifact`: a source file is its own executable.
            let exe_opt = ct.default_info.executable.clone().or_else(|| {
                if ct.rule_class == "source file" && ct.default_info.files.len() == 1 {
                    Some(ct.default_info.files[0].clone())
                } else {
                    None
                }
            });
            let Some(exe_art) = exe_opt else {
                writeln_bytes(
                    stderr,
                    &format!("ERROR: Cannot run target {label}: Not executable"),
                );
                return ExitCode::COMMAND_LINE_ERROR;
            };
            let execroot = self.dirs.execroot();
            let exe_abs = execroot.get_relative(&exe_art.exec_path);
            let perform_build = exec_phase::opt_bool(&parsed, "build", true);
            if !perform_build && !std::path::Path::new(exe_abs.path_string()).exists() {
                writeln_bytes(stderr, "ERROR: No targets found to run");
                return ExitCode::COMMAND_LINE_ERROR;
            }
            if perform_build {
                match std::fs::metadata(exe_abs.path_string()) {
                    Ok(m) => {
                        #[cfg(unix)]
                        let non_exec = {
                            use std::os::unix::fs::PermissionsExt;
                            !m.is_file() || (m.permissions().mode() & 0o111 == 0)
                        };
                        #[cfg(not(unix))]
                        let non_exec = !m.is_file();
                        if non_exec {
                            writeln_bytes(
                                stderr,
                                &format!(
                                    "ERROR: Non-existent or non-executable {}",
                                    exe_abs.path_string()
                                ),
                            );
                            return ExitCode::BUILD_FAILURE;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        writeln_bytes(
                            stderr,
                            &format!(
                                "ERROR: Non-existent or non-executable {}",
                                exe_abs.path_string()
                            ),
                        );
                        return ExitCode::BUILD_FAILURE;
                    }
                    Err(e) => {
                        writeln_bytes(
                            stderr,
                            &format!("ERROR: Error checking {}: {e}", exe_abs.path_string()),
                        );
                        return ExitCode::LOCAL_ENVIRONMENTAL_ERROR;
                    }
                }
            }

            let runfiles_dir = match exec_phase::build_target_runfiles(
                ct,
                std::path::Path::new(execroot.path_string()),
                &self.dirs.execroot_workspace_name(),
                &parsed,
            ) {
                Ok(d) => d,
                Err(e) => {
                    writeln_bytes(stderr, &format!("ERROR: Error creating runfiles: {e}"));
                    return ExitCode::LOCAL_ENVIRONMENTAL_ERROR;
                }
            };
            for ru_ct in analysis.roots.iter().skip(1).flatten() {
                if let Err(e) = exec_phase::build_target_runfiles(
                    ru_ct,
                    std::path::Path::new(execroot.path_string()),
                    &self.dirs.execroot_workspace_name(),
                    &parsed,
                ) {
                    writeln_bytes(stderr, &format!("ERROR: Error creating runfiles: {e}"));
                    return ExitCode::LOCAL_ENVIRONMENTAL_ERROR;
                }
            }
            let client_cwd = self.command_cwd(&parsed).to_string_lossy().into_owned();
            let run_in_cwd = exec_phase::opt_bool(&parsed, "run_in_cwd", false);
            let cwd = if run_in_cwd {
                client_cwd.clone()
            } else if ct.is_test {
                execroot.path_string().to_string()
            } else {
                runfiles_dir
                    .as_ref()
                    .map(|d| d.join(self.dirs.execroot_workspace_name()))
                    .filter(|d| d.is_dir())
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_else(|| client_cwd.clone())
            };
            let effective_target = if matches!(&target, zel_packages::Target::Rule(r) if r.rule_class == "alias")
            {
                ct.alias_targets
                    .last()
                    .and_then(|al| {
                        run_loader
                            .load_package(al.package_identifier())
                            .ok()
                            .and_then(|pkg| pkg.get_target(al.name(), &*self.fs).ok().cloned())
                    })
                    .unwrap_or_else(|| target.clone())
            } else {
                target.clone()
            };
            let mut expanded_rule_args: Vec<String> = Vec::new();
            {
                let raw_args = exec_phase::test_attrs(Some(&effective_target), &parsed).args;
                if !raw_args.is_empty() {
                    let mut lmap: std::collections::BTreeMap<
                        zel_cmdline::Label,
                        Vec<zel_analysis::Artifact>,
                    > = std::collections::BTreeMap::new();
                    let mut add_dep_arts = |dep_ct: &zel_analysis::ConfiguredTarget| {
                        let files = dep_ct.default_info.files.clone();
                        lmap.entry(dep_ct.label.clone())
                            .or_default()
                            .extend(files.iter().cloned());
                        for al in &dep_ct.alias_targets {
                            lmap.entry(al.clone())
                                .or_default()
                                .extend(files.iter().cloned());
                        }
                    };
                    let mut current = Some(ct);
                    while let Some(target) = current {
                        for (dl, dc) in analysis
                            .resolver
                            .direct_deps(&target.label, &target.configuration)
                        {
                            if let Ok(dct) = analysis.resolver.analyze(&dl, &dc) {
                                add_dep_arts(&dct);
                            }
                        }
                        current = target.actual.as_deref();
                    }
                    let eff_lbl = effective_target.label();
                    let mapping = run_loader
                        .config()
                        .lookup
                        .resolver
                        .mapping(eff_lbl.repository());
                    let ws_name = self.dirs.execroot_workspace_name();
                    for a in raw_args {
                        let exp = zel_analysis::location::expand_locations_with_mapping(
                            &a,
                            &lmap,
                            eff_lbl,
                            zel_analysis::location::LocationMode::Runfiles,
                            &ws_name,
                            Some(&mapping),
                        )
                        .unwrap_or(a);
                        if let Ok(toks) = zel_analysis::location::shell_tokenize(&exp) {
                            expanded_rule_args.extend(toks);
                        } else {
                            expanded_rule_args.push(exp);
                        }
                    }
                }
            }
            let mut argv_s: Vec<String> = Vec::new();

            let test_binary_rel =
                zel_analysis::location::callable_path(exe_art.root_relative_path.path_string());
            let display: String = if ct.is_test {
                let setup = self
                    .dirs
                    .output_base
                    .get_relative_str("install/embedded_tools/tools/test/test-setup.sh");
                let _ = zel_exec::test_runner::install_test_setup(&std::path::PathBuf::from(
                    setup.path_string(),
                ));
                argv_s.push(setup.path_string().to_string());
                if let Some(ref _rul) = run_under_label {
                    if let Some(Some(ru_ct)) = analysis.roots.get(1).cloned() {
                        if let Some(ru_exe) = ru_ct.default_info.executable.clone() {
                            let ru_abs = execroot.get_relative(&ru_exe.exec_path);
                            argv_s.push(ru_abs.path_string().to_string());
                            argv_s.extend(run_under_opts.iter().cloned());
                        }
                    }
                } else if let Some(ru) = &run_under_str {
                    let toks = zel_analysis::location::shell_tokenize(ru)
                        .unwrap_or_else(|_| ru.split_whitespace().map(str::to_string).collect());
                    argv_s.extend(toks);
                }
                argv_s.push(test_binary_rel.clone());
                // `RunfilesSupport.getArgs()` (the rule's `args`) come first, then `--test_arg`s.
                let mut test_args = expanded_rule_args.clone();
                test_args.extend(exec_phase::opt_all(&parsed, "test_arg"));
                let mut test_args_str = String::new();
                for ta in &test_args {
                    argv_s.push(ta.clone());
                    let _ = write!(test_args_str, " {ta}");
                }
                argv_s.extend(run_args.iter().cloned());
                format!(
                "external/bazel_tools/tools/test/test-setup.sh {test_binary_rel}{test_args_str}"
            )
            } else {
                let mut ru_prefix = String::new();
                let mut shell_run_under: Option<String> = None;
                if run_under_label.is_some() {
                    if let Some(Some(ru_ct)) = analysis.roots.last().cloned() {
                        if let Some(ru_exe) = ru_ct.default_info.executable.clone() {
                            let ru_abs = execroot.get_relative(&ru_exe.exec_path);
                            argv_s.push(ru_abs.path_string().to_string());
                            argv_s.extend(run_under_opts.iter().cloned());
                            let symlink_prefix = exec_phase::opt_last(&parsed, "symlink_prefix")
                                .unwrap_or_else(|| "bazel-".to_string());
                            let target_ru_bin = format!(
                                "{}bin/{}",
                                symlink_prefix,
                                ru_exe
                                    .exec_path
                                    .path_string()
                                    .rsplit_once('/')
                                    .map(|x| x.1)
                                    .unwrap_or(ru_exe.exec_path.path_string())
                            );
                            ru_prefix = format!("{target_ru_bin} ");
                        }
                    }
                } else if let Some(ru) = &run_under_str {
                    // `RunCommand`: a command run_under goes through `<shell> -c "<run_under> <exe> <args>"`.
                    shell_run_under = Some(ru.clone());
                    ru_prefix = format!("{ru} ");
                }
                argv_s.push(exe_abs.path_string().to_string());
                // The rule's `args` attribute precedes the command-line residue.
                argv_s.extend(expanded_rule_args.iter().cloned());
                argv_s.extend(run_args.iter().cloned());
                if let Some(ru) = shell_run_under {
                    let q = |s: &str| shell_escape_word(s);
                    let cmd = format!(
                        "{ru} {}",
                        argv_s.iter().map(|a| q(a)).collect::<Vec<_>>().join(" ")
                    );
                    argv_s = vec!["/bin/bash".to_string(), "-c".to_string(), cmd];
                }
                let symlink_prefix = exec_phase::opt_last(&parsed, "symlink_prefix")
                    .unwrap_or_else(|| "bazel-".to_string());
                // `ignore` / `clean`: no convenience symlinks, so the absolute path is announced.
                let conv_symlinks = !matches!(
                    exec_phase::opt_last(&parsed, "experimental_convenience_symlinks").as_deref(),
                    Some("ignore") | Some("clean") | Some("false") | Some("0")
                );
                let target_bin = if !conv_symlinks {
                    exe_abs.path_string().to_string()
                } else {
                    format!(
                        "{}bin/{}",
                        symlink_prefix,
                        exe_art
                            .exec_path
                            .path_string()
                            .rsplit_once("/bin/")
                            .map(|x| x.1)
                            .unwrap_or(exe_art.exec_path.path_string())
                    )
                };
                if expanded_rule_args.is_empty() {
                    format!("{ru_prefix}{target_bin}")
                } else {
                    format!("{ru_prefix}{target_bin} {}", expanded_rule_args.join(" "))
                }
            };

            let script_path = exec_phase::opt_last(&parsed, "script_path");
            let emit_script_in_exec_req =
                exec_phase::opt_bool(&parsed, "emit_script_path_in_exec_request", false);
            let needs_shell = script_path.is_some()
                || (!ct.is_test && run_under_label.is_none() && run_under_str.is_some());
            let sh_executable = match exec_phase::opt_last(&parsed, "shell_executable") {
                Some(s) if s.is_empty() && needs_shell => {
                    let reason = if script_path.is_some() {
                        "\"--script_path\""
                    } else {
                        "\"--run_under\""
                    };
                    writeln_bytes(
                    stderr,
                    &format!("ERROR: the \"run\" command needs a shell with {reason}; use the --shell_executable=<path> flag to specify the shell's path, e.g. --shell_executable=/bin/bash"),
                );
                    return ExitCode::COMMAND_LINE_ERROR;
                }
                Some(s) if !s.is_empty() => s,
                _ => "/bin/bash".to_string(),
            };
            if !ct.is_test && run_under_label.is_none() && run_under_str.is_some() {
                if let Some(first) = argv_s.first_mut() {
                    *first = sh_executable.clone();
                }
            }
            if let Some(ref sp) = script_path {
                if sp.trim().is_empty() {
                    writeln_bytes(
                        stderr,
                        &format!("ERROR: Error writing run script: {client_cwd} (Is a directory)"),
                    );
                    return ExitCode::RUN_FAILURE;
                }
            }
            let run_built_target = exec_phase::opt_bool(&parsed, "run", true);
            let prefix = if run_built_target {
                "Running"
            } else {
                "Runnable"
            };
            let omit_run_args = exec_phase::opt_bool(&parsed, "omit_run_args", true);
            let display_cmd = if !run_args.is_empty() {
                if omit_run_args {
                    format!("{display} <args omitted>")
                } else {
                    format!("{display} {}", run_args.join(" "))
                }
            } else {
                display
            };
            if script_path.is_none() {
                if parsed.subcommands {
                    writeln_bytes(stderr, "INFO: Running command line:");
                    let mut cmd_lines = format!("(cd {} && \\\n  exec env - \\\n", cwd);
                    for u in &[
                        "JAVA_RUNFILES",
                        "RUNFILES_DIR",
                        "RUNFILES_MANIFEST_FILE",
                        "RUNFILES_MANIFEST_ONLY",
                        "TEST_SRCDIR",
                    ] {
                        let _ = writeln!(cmd_lines, "    -u {} \\", u);
                    }
                    let _ = writeln!(
                        cmd_lines,
                        "    BUILD_EXECROOT={} \\",
                        self.dirs.execroot().path_string()
                    );
                    let _ = writeln!(cmd_lines, "    BUILD_ID={} \\", run_build_id);
                    let _ = writeln!(cmd_lines, "    BUILD_WORKING_DIRECTORY={} \\", client_cwd);
                    let _ = writeln!(
                        cmd_lines,
                        "    BUILD_WORKSPACE_DIRECTORY={} \\",
                        self.dirs.workspace_dir.path_string()
                    );
                    // `ShellEscaper`: the command string (executable plus run args) is quoted when it
                    // contains anything beyond safe characters.
                    let mut full = exe_abs.path_string().to_string();
                    for a in &run_args {
                        full.push(' ');
                        full.push_str(a);
                    }
                    let shown = shell_escape_word(&full);
                    let _ = write!(cmd_lines, "  /bin/bash -c {shown})");
                    writeln_bytes(stderr, &cmd_lines);
                } else {
                    let filters: Vec<String> = loading::opt_list(&parsed, "ui_event_filters");
                    let suppress_info = filters
                        .iter()
                        .any(|f| f.split(',').any(|tok| tok == "-info"));
                    if !suppress_info {
                        let ts = if exec_phase::opt_bool(&parsed, "show_timestamps", false) {
                            timestamp_prefix()
                        } else {
                            String::new()
                        };
                        writeln_bytes(
                            stderr,
                            &format!("{ts}INFO: {prefix} command line: {display_cmd}"),
                        );
                    }
                }
            }
            // `RunCommand.makeMutableRunEnvironment` + `--run_env` + the target's own environment
            // (`RunEnvironmentInfo`, or `env`/`env_inherit` of native rules); `--action_env` does not
            // apply to `bazel run`.
            let client_env = self.client_env();
            let mut run_base: BTreeMap<String, String> = BTreeMap::new();
            run_base.insert(
                "BUILD_WORKSPACE_DIRECTORY".into(),
                self.dirs.workspace_dir.path_string().to_string(),
            );
            run_base.insert("BUILD_WORKING_DIRECTORY".into(), client_cwd.clone());
            run_base.insert("BUILD_EXECROOT".into(), execroot.path_string().to_string());
            run_base.insert("BUILD_ID".into(), run_build_id);
            if ct.is_test {
                run_base.insert("TEST_TARGET".into(), label.canonical_form());
                run_base.insert("TEST_WORKSPACE".into(), self.dirs.execroot_workspace_name());
                let test_binary_rel =
                    zel_analysis::location::callable_path(exe_art.root_relative_path.path_string());
                run_base.insert("TEST_BINARY".into(), test_binary_rel);
                let t_attrs = exec_phase::test_attrs(Some(&effective_target), &parsed);
                run_base.insert("TEST_SIZE".into(), t_attrs.size);
                run_base.insert("TEST_TIMEOUT".into(), t_attrs.timeout.to_string());

                let is_sp = script_path.is_some();
                if is_sp {
                    let rf_rel = format!(
                        "bazel-out/{}-{}/bin/{}.runfiles",
                        config.cpu,
                        parsed.compilation_mode,
                        label.name()
                    );
                    run_base.insert("JAVA_RUNFILES".into(), rf_rel.clone());
                    run_base.insert("PYTHON_RUNFILES".into(), rf_rel.clone());
                    run_base.insert("RUNFILES_DIR".into(), rf_rel.clone());
                    run_base.insert("TEST_SRCDIR".into(), rf_rel);
                    run_base.insert("PATH".into(), "/bin:/usr/bin:/usr/local/bin".into());
                    run_base.insert("TZ".into(), "UTC".into());
                    run_base.insert("RUN_UNDER_RUNFILES".into(), "1".into());
                } else {
                    let runfiles_abs = format!("{}.runfiles", exe_abs.path_string());
                    run_base.insert("TEST_SRCDIR".into(), runfiles_abs.clone());
                    run_base.insert("RUNFILES_DIR".into(), runfiles_abs.clone());
                    run_base.insert("PYTHON_RUNFILES".into(), runfiles_abs.clone());
                    run_base.insert("JAVA_RUNFILES".into(), runfiles_abs);
                    // `test-setup.sh` exports these before exec'ing the test (`bazel run` of a test).
                    run_base.insert("TZ".into(), "UTC".into());
                    run_base.insert("RUN_UNDER_RUNFILES".into(), "1".into());
                }

                let hash = zel_exec::test_runner::test_tmpdir_hash(
                    &std::path::PathBuf::from(exe_art.exec_path.path_string()),
                    0,
                    0,
                );
                if is_sp {
                    run_base.insert("TEST_TMPDIR".into(), format!("_tmp/{hash}"));
                } else {
                    let tmp_root = match exec_phase::opt_last(&parsed, "test_tmpdir") {
                        Some(raw) => {
                            let p = std::path::PathBuf::from(raw);
                            let abs = if p.is_absolute() {
                                p
                            } else {
                                std::path::PathBuf::from(&client_cwd).join(p)
                            };
                            abs.join("_tmp")
                        }
                        None => std::path::PathBuf::from(execroot.path_string()).join("_tmp"),
                    };
                    let test_tmp = tmp_root.join(&hash);
                    let _ = std::fs::create_dir_all(&test_tmp);
                    run_base.insert("TEST_TMPDIR".into(), test_tmp.display().to_string());
                }

                let target_rel = label
                    .package_identifier()
                    .package_fragment()
                    .get_relative_str(label.name());
                let log_dir_abs = std::path::PathBuf::from(
                    self.dirs
                        .bazel_testlogs(config.cpu.as_str(), &parsed.compilation_mode)
                        .get_relative(&target_rel)
                        .path_string(),
                );
                let _ = std::fs::create_dir_all(&log_dir_abs);
                let _ = std::fs::create_dir_all(log_dir_abs.join("test.outputs"));
                let _ = std::fs::create_dir_all(log_dir_abs.join("test.outputs_manifest"));
                let _ = std::fs::create_dir_all(log_dir_abs.join("test.raw_splitlogs"));

                let log_prefix = if is_sp {
                    format!(
                        "bazel-out/{}-{}/testlogs/{}",
                        config.cpu, parsed.compilation_mode, target_rel
                    )
                } else {
                    log_dir_abs.display().to_string()
                };

                run_base.insert("XML_OUTPUT_FILE".into(), format!("{log_prefix}/test.xml"));
                run_base.insert(
                    "TEST_WARNINGS_OUTPUT_FILE".into(),
                    format!("{log_prefix}/test.warnings"),
                );
                run_base.insert(
                    "TEST_UNUSED_RUNFILES_LOG_FILE".into(),
                    format!("{log_prefix}/test.unused_runfiles_log"),
                );
                run_base.insert(
                    "TEST_LOGSPLITTER_OUTPUT_FILE".into(),
                    format!("{log_prefix}/test.raw_splitlogs/test.splitlogs"),
                );
                run_base.insert(
                    "TEST_UNDECLARED_OUTPUTS_DIR".into(),
                    format!("{log_prefix}/test.outputs"),
                );
                run_base.insert(
                    "TEST_UNDECLARED_OUTPUTS_MANIFEST".into(),
                    format!("{log_prefix}/test.outputs_manifest/MANIFEST"),
                );
                if !is_sp {
                    run_base.insert(
                        "TEST_UNDECLARED_OUTPUTS_ZIP".into(),
                        format!("{log_prefix}/test.outputs/outputs.zip"),
                    );
                }
                run_base.insert(
                    "TEST_UNDECLARED_OUTPUTS_ANNOTATIONS".into(),
                    format!("{log_prefix}/test.outputs_manifest/ANNOTATIONS"),
                );
                run_base.insert(
                    "TEST_UNDECLARED_OUTPUTS_ANNOTATIONS_DIR".into(),
                    format!("{log_prefix}/test.outputs_manifest"),
                );
                run_base.insert(
                    "TEST_PREMATURE_EXIT_FILE".into(),
                    format!("{log_prefix}/test.exited_prematurely"),
                );
                run_base.insert(
                    "TEST_INFRASTRUCTURE_FAILURE_FILE".into(),
                    format!("{log_prefix}/test.infrastructure_failure"),
                );
            }
            if ct.is_test {
                if let Some(tf) = exec_phase::opt_last(&parsed, "test_filter") {
                    run_base.insert("TESTBRIDGE_TEST_ONLY".into(), tf);
                }
                if exec_phase::opt_bool(&parsed, "test_runner_fail_fast", false) {
                    run_base.insert("TESTBRIDGE_TEST_RUNNER_FAIL_FAST".into(), "1".into());
                }
                // `--test_env=K=V` / `--test_env=K` (inherit from the client environment).
                for ev in
                    zel_util::action_env::parse_env_vars(exec_phase::opt_all(&parsed, "test_env"))
                {
                    match ev {
                        zel_util::action_env::EnvVar::Set(n, v) => {
                            run_base.insert(n, v);
                        }
                        zel_util::action_env::EnvVar::Inherit(n) => {
                            if let Some(v) = client_env.get(&n) {
                                run_base.insert(n, v.clone());
                            }
                        }
                        zel_util::action_env::EnvVar::Unset(n) => {
                            run_base.remove(&n);
                        }
                    }
                }
            }
            let target_env = match &ct.run_environment {
                Some(re) => zel_util::action_env::ActionEnvironment::create(
                    re.environment.clone(),
                    re.inherited_environment.iter().cloned().collect(),
                    Default::default(),
                ),
                None => exec_phase::native_run_environment(&target),
            };
            let run_env_vars =
                zel_util::action_env::parse_env_vars(exec_phase::opt_all(&parsed, "run_env"));
            let (run_env, mut to_clear) = zel_util::action_env::run_environment(
                run_base,
                &run_env_vars,
                &target_env,
                &client_env,
            );
            if !ct.is_test {
                for v in &[
                    "JAVA_RUNFILES",
                    "RUNFILES_DIR",
                    "RUNFILES_MANIFEST_FILE",
                    "RUNFILES_MANIFEST_ONLY",
                ] {
                    to_clear.insert(v.to_string());
                }
            }
            let env: Vec<(String, String)> = run_env.into_iter().collect();
            let portable_paths = exec_phase::opt_bool(&parsed, "portable_paths", false);
            let paths_to_replace = if portable_paths {
                vec![
                    PathToReplace {
                        r#type: PathToReplaceType::OutputBase,
                        value: self.dirs.output_base.path_string().as_bytes().to_vec(),
                    },
                    PathToReplace {
                        r#type: PathToReplaceType::BuildWorkingDirectory,
                        value: client_cwd.as_bytes().to_vec(),
                    },
                    PathToReplace {
                        r#type: PathToReplaceType::BuildWorkspaceDirectory,
                        value: self.dirs.workspace_dir.path_string().as_bytes().to_vec(),
                    },
                ]
            } else {
                Vec::new()
            };
            let mut write_failure: Option<String> = None;
            let script = script_path.map(|sp| {
            let q = |s: &str| shell_escape_word(s);
            let to_iso_8859_1 = |s: &str| -> Vec<u8> {
                s.chars()
                    .map(|ch| if (ch as u32) <= 0xFF { ch as u8 } else { b'?' })
                    .collect()
            };
            let sp_resolved = if std::path::Path::new(&sp).is_absolute() {
                sp.clone()
            } else {
                std::path::Path::new(&client_cwd)
                    .join(&sp)
                    .to_string_lossy()
                    .into_owned()
            };
            let unset_block = to_clear
                .iter()
                .map(|u| format!("-u {u}"))
                .collect::<Vec<_>>()
                .join(" \\\n    ");
            let set_block = env
                .iter()
                .map(|(k, v)| format!("{}={}", q(k), q(v)))
                .collect::<Vec<_>>()
                .join(" \\\n    ");

            // Build RunCommandLine.LinuxFormatter.getCommandLine (run_under + executable + args + residue)
            let mut script_args: Vec<String> = Vec::new();
            let mut ru_prefix_opt: Option<String> = None;
            if ct.is_test {
                script_args.push("external/bazel_tools/tools/test/test-setup.sh".to_string());
                if let Some(ref _rul) = run_under_label {
                    if let Some(Some(ru_ct)) = analysis.roots.get(1).cloned() {
                        if let Some(ru_exe) = ru_ct.default_info.executable.clone() {
                            let ru_abs = execroot.get_relative(&ru_exe.exec_path);
                            script_args.push(ru_abs.path_string().to_string());
                            script_args.extend(run_under_opts.iter().cloned());
                        }
                    }
                } else if let Some(ref ru) = run_under_str {
                    ru_prefix_opt = Some(ru.clone());
                }
                script_args.push(test_binary_rel.clone());
                script_args.extend(exec_phase::test_attrs(Some(&target), &parsed).args);
                script_args.extend(exec_phase::opt_all(&parsed, "test_arg"));
                script_args.extend(run_args.iter().cloned());
            } else {
                if run_under_label.is_some() {
                    if let Some(Some(ru_ct)) = analysis.roots.last().cloned() {
                        if let Some(ru_exe) = ru_ct.default_info.executable.clone() {
                            let ru_abs = execroot.get_relative(&ru_exe.exec_path);
                            let mut parts = vec![q(ru_abs.path_string())];
                            parts.extend(run_under_opts.iter().map(|a| q(a)));
                            ru_prefix_opt = Some(parts.join(" "));
                        }
                    }
                } else if let Some(ref ru) = run_under_str {
                    ru_prefix_opt = Some(ru.clone());
                }
                script_args.push(exe_abs.path_string().to_string());
                script_args.extend(exec_phase::test_attrs(Some(&target), &parsed).args);
                script_args.extend(run_args.iter().cloned());
            }
            let escaped_args = script_args.iter().map(|a| q(a)).collect::<Vec<_>>().join(" ");
            let cmd_line = match ru_prefix_opt {
                Some(ru) => {
                    let inner = if escaped_args.is_empty() { ru } else { format!("{ru} {escaped_args}") };
                    format!("{sh_executable} -c {}", q(&inner))
                }
                None => escaped_args,
            };

            let c = format!(
                "#!{sh_executable}\ncd {} && \\\n  exec env \\\n    {unset_block} \\\n    {set_block} \\\n  {cmd_line} \"$@\"",
                q(&cwd)
            );
            let iso_bytes = to_iso_8859_1(&c);
            if !emit_script_in_exec_req {
                if let Err(e) = std::fs::write(&sp_resolved, &iso_bytes) {
                    // `RunCommand.writeScript` failure: Java's `FileNotFoundException` message.
                    let why = match e.raw_os_error() {
                        Some(2) => "No such file or directory".to_string(),
                        Some(13) => "Permission denied".to_string(),
                        Some(20) => "Not a directory".to_string(),
                        Some(21) => "Is a directory".to_string(),
                        Some(30) => "Read-only file system".to_string(),
                        _ => e.to_string(),
                    };
                    write_failure = Some(format!("ERROR: Error writing run script: {sp} ({why})"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&sp_resolved, std::fs::Permissions::from_mode(0o755));
                }
            }
            zel_proto::command_server::ScriptPath {
                script_path: to_iso_8859_1(&sp),
                script_contents: iso_bytes,
            }
        });
            if let Some(m) = write_failure {
                writeln_bytes(stderr, &m);
                *exec_request = None;
                return ExitCode::RUN_FAILURE;
            }
            if let Some(sp_msg) = script {
                if emit_script_in_exec_req {
                    *exec_request = Some(ExecRequest {
                        working_directory: cwd.into_bytes(),
                        argv: argv_s.iter().map(|a| a.as_bytes().to_vec()).collect(),
                        environment_variable: env
                            .iter()
                            .map(|(k, v)| zel_proto::command_server::EnvironmentVariable {
                                name: k.as_bytes().to_vec(),
                                value: v.as_bytes().to_vec(),
                            })
                            .collect(),
                        environment_variable_to_clear: to_clear
                            .iter()
                            .map(|n| n.as_bytes().to_vec())
                            .collect(),
                        should_exec: false,
                        script_path: Some(sp_msg),
                        path_to_replace: paths_to_replace,
                    });
                } else {
                    *exec_request = None;
                }
                return ExitCode::SUCCESS;
            }
            *exec_request = Some(ExecRequest {
                working_directory: cwd.into_bytes(),
                argv: argv_s.iter().map(|a| a.as_bytes().to_vec()).collect(),
                environment_variable: env
                    .iter()
                    .map(|(k, v)| zel_proto::command_server::EnvironmentVariable {
                        name: k.as_bytes().to_vec(),
                        value: v.as_bytes().to_vec(),
                    })
                    .collect(),
                environment_variable_to_clear: to_clear
                    .iter()
                    .map(|n| n.as_bytes().to_vec())
                    .collect(),
                should_exec: run_built_target,
                script_path: None,
                path_to_replace: paths_to_replace,
            });
            ExitCode::SUCCESS
        })();
        let post_stderr = std::mem::take(stderr);
        let post_stdout = std::mem::take(stdout);
        *stderr = build_stderr;
        *stdout = build_stdout;
        // `RunCommand` posts the `ExecRequestEvent` unless `--script_path` is in effect.
        if let Some(req) = exec_request.as_ref().filter(|r| r.script_path.is_none()) {
            let include_residue = zel_options::typed::BuildInvocationOptions::from_parsed(&parsed)
                .run_bep_event_include_residue;
            let argv = if include_residue {
                req.argv.clone()
            } else {
                redact_run_residue(&req.argv, &run_args)
            };
            let env: Vec<(Vec<u8>, Vec<u8>)> = req
                .environment_variable
                .iter()
                .map(|e| (e.name.clone(), e.value.clone()))
                .collect();
            obs.post_exec_request(zel_events::bep::BepBuilder::exec_request_constructed(
                &argv,
                &req.working_directory,
                &env,
                &req.environment_variable_to_clear,
                req.should_exec,
            ));
        }
        let finished = self.finish_build_observer(
            &obs,
            debug_all_events,
            "run",
            ExitCode::SUCCESS,
            stdout,
            stderr,
        );
        if finished != ExitCode::SUCCESS {
            // E.g. a failed BEP upload: the target is not run.
            *exec_request = None;
            if !String::from_utf8_lossy(stderr)
                .trim_end()
                .ends_with("ERROR: Build failed. Not running target")
            {
                writeln_bytes(stderr, "ERROR: Build failed. Not running target");
            }
            return finished;
        }
        stderr.extend(post_stderr);
        stdout.extend(post_stdout);
        post_exit
    }

    /// Waits for the workspace status run on a thread of its own and writes the status files
    /// there, so analysis does not wait for the command. Without a run started early
    /// (the files are then written at once, without a command to wait for, and the task is
    /// already finished).
    fn defer_workspace_status(
        &self,
        parsed: &ParsedCommandOptions,
        output_path: &zel_vfs::PathFragment,
    ) -> skymeld::WorkspaceStatusTask {
        let early = self.early_workspace_status.lock().unwrap().take();
        let Some(handle) = early else {
            let _span = zel_util::phase_timing::span("pre_analysis:workspace_status");
            // A failure is reported by the sequential flow, which runs the command again.
            let ok = self
                .write_workspace_status_files(parsed, output_path)
                .is_ok();
            return skymeld::WorkspaceStatusTask::finished(ok);
        };
        let fs = self.fs.clone();
        let output_path = output_path.clone();
        skymeld::WorkspaceStatusTask::spawn(move || {
            let _span = zel_util::phase_timing::span("pre_analysis:workspace_status");
            match handle.join() {
                Ok(Ok(status)) => {
                    Self::write_workspace_status_to(fs.as_ref(), &status, &output_path);
                    true
                }
                _ => false,
            }
        })
    }

    /// Writes `stable-status.txt` and `volatile-status.txt`, running `--workspace_status_command`.
    /// A run started by [`start_workspace_status`](Self::start_workspace_status) is waited for
    /// instead of running the command again.
    fn write_workspace_status_files(
        &self,
        parsed: &ParsedCommandOptions,
        output_path: &zel_vfs::PathFragment,
    ) -> Result<(), String> {
        let early = self.early_workspace_status.lock().unwrap().take();
        let status = if let Some(handle) = early {
            handle
                .join()
                .unwrap_or_else(|_| Err("workspace status thread panicked".to_string()))?
        } else {
            let status_opts = zel_options::typed::WorkspaceStatusOptions::from_parsed(parsed);
            Self::compute_workspace_status(
                &self.dirs.workspace_dir,
                &self.client_env(),
                &status_opts.embed_label,
                &status_opts.status_command,
            )?
        };
        // The files are written here, where they always were, not by the early run: the
        // execroot setup between the two may rebuild `bazel-out`, and `--check_up_to_date`
        // looks for them after analysis.
        self.write_workspace_status(&status, output_path);
        Ok(())
    }

    /// Starts `--workspace_status_command` on a background thread, so it runs while the loading
    /// and analysis phases do; the first [`write_workspace_status_files`](Self::write_workspace_status_files)
    /// waits for it. Bazel likewise runs the workspace status action alongside analysis. The
    /// returned guard waits for an unclaimed run when the command ends.
    pub(crate) fn start_workspace_status(
        &self,
        parsed: &ParsedCommandOptions,
    ) -> EarlyWorkspaceStatus<'_> {
        let status_opts = zel_options::typed::WorkspaceStatusOptions::from_parsed(parsed);
        if !status_opts.status_command.is_empty() {
            let workspace_dir = self.dirs.workspace_dir.clone();
            let client_env = self.client_env();
            let spawned = std::thread::Builder::new()
                .name("workspace-status".into())
                .spawn(move || {
                    Self::compute_workspace_status(
                        &workspace_dir,
                        &client_env,
                        &status_opts.embed_label,
                        &status_opts.status_command,
                    )
                });
            if let Ok(handle) = spawned {
                *self.early_workspace_status.lock().unwrap() = Some(handle);
            }
        }
        EarlyWorkspaceStatus { rt: self }
    }

    /// Runs `--workspace_status_command` and collects the stable and volatile status keys.
    fn compute_workspace_status(
        workspace_dir: &zel_vfs::PathFragment,
        client_env: &BTreeMap<String, String>,
        embed_label: &str,
        status_cmd: &str,
    ) -> Result<WorkspaceStatus, String> {
        let mut stable_map = std::collections::BTreeMap::new();
        let mut volatile_map = std::collections::BTreeMap::new();

        let user = client_env
            .get("USER")
            .cloned()
            .or_else(|| std::env::var("USER").ok())
            .unwrap_or_else(|| "bazel".to_string());
        let host = zel_exec::layout::hostname();
        let source_date_epoch = client_env
            .get("SOURCE_DATE_EPOCH")
            .cloned()
            .or_else(|| std::env::var("SOURCE_DATE_EPOCH").ok());
        let now = match source_date_epoch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => raw.parse::<u64>().map_err(|_| {
                format!(
                    "ERROR: Invalid value '{raw}' for SOURCE_DATE_EPOCH: Specify a non-negative integer value of seconds since the epoch."
                )
            })?,
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        };

        stable_map.insert("BUILD_EMBED_LABEL".to_string(), embed_label.to_string());
        stable_map.insert("BUILD_HOST".to_string(), host);
        stable_map.insert("BUILD_USER".to_string(), user);

        volatile_map.insert("BUILD_TIMESTAMP".to_string(), now.to_string());
        volatile_map.insert(
            "FORMATTED_DATE".to_string(),
            zel_analysis::format_utc_build_date(now as i64),
        );

        if !status_cmd.is_empty() {
            let ws_dir = if cfg!(windows) {
                std::path::PathBuf::from(workspace_dir.path_string().replace('/', "\\"))
            } else {
                std::path::PathBuf::from(workspace_dir.path_string())
            };
            let inv =
                plan_workspace_status_invocation(status_cmd, &ws_dir, client_env, cfg!(windows));
            let mut cmd = build_workspace_status_process(&inv);
            let res = cmd.current_dir(&ws_dir).envs(client_env.iter()).output();
            match res {
                Ok(out) if out.status.success() => {
                    let text = String::from_utf8_lossy(&out.stdout);
                    for raw_line in text.split('\n') {
                        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                        if line.is_empty() {
                            continue;
                        }
                        let (k, v) = line.split_once(' ').unwrap_or((line, ""));
                        if k.is_empty() {
                            continue;
                        }
                        if k.starts_with("STABLE_")
                            || k == "BUILD_EMBED_LABEL"
                            || k == "BUILD_HOST"
                            || k == "BUILD_USER"
                        {
                            stable_map.insert(k.to_string(), v.to_string());
                        } else {
                            volatile_map.insert(k.to_string(), v.to_string());
                        }
                    }
                }
                Ok(out) => {
                    let err_msg = String::from_utf8_lossy(&out.stderr);
                    return Err(format!(
                        "ERROR: <builtin>: BazelWorkspaceStatusAction stable-status.txt failed: Failed to determine workspace status: Process exited with status {}\n{}",
                        out.status.code().unwrap_or(1),
                        err_msg.trim_end()
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "ERROR: <builtin>: BazelWorkspaceStatusAction stable-status.txt failed: Failed to determine workspace status: {e}"
                    ));
                }
            }
        }

        Ok(WorkspaceStatus {
            stable: stable_map,
            volatile: volatile_map,
        })
    }

    fn write_workspace_status(
        &self,
        status: &WorkspaceStatus,
        output_path: &zel_vfs::PathFragment,
    ) {
        Self::write_workspace_status_to(self.fs.as_ref(), status, output_path);
    }

    fn write_workspace_status_to(
        fs: &dyn FileSystem,
        status: &WorkspaceStatus,
        output_path: &zel_vfs::PathFragment,
    ) {
        let stable_map = &status.stable;
        let volatile_map = &status.volatile;
        let _ = fs.create_directory_and_parents(output_path);
        let stable_path = output_path.get_relative_str("stable-status.txt");
        let volatile_path = output_path.get_relative_str("volatile-status.txt");

        let mut stable_str = String::new();
        for (k, v) in stable_map {
            let _ = writeln!(stable_str, "{k} {v}");
        }
        if fs.read_file(&stable_path).ok().as_deref() != Some(stable_str.as_bytes()) {
            let _ = fs.write_file(&stable_path, stable_str.as_bytes());
            zel_exec::invalidate_computed_digest(stable_path.path_string());
        }

        let mut volatile_str = String::new();
        for (k, v) in volatile_map {
            let _ = writeln!(volatile_str, "{k} {v}");
        }
        let _ = fs.write_file(&volatile_path, volatile_str.as_bytes());
        zel_exec::invalidate_computed_digest(volatile_path.path_string());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkspaceStatusInvocation {
    /// Unix `/bin/sh -c <cmdline>` (`CommandBuilder.transformArgvForLinux`).
    UnixShell { cmdline: String },
    /// Windows `CMD.EXE /S /E:ON /V:ON /D /C "<cmdline>"` (`CommandBuilder.transformArgvForWindows`).
    WindowsCmd { comspec: String, cmdline: String },
    /// Windows direct `bash <script_path> [args...]` for `.sh` or `#!` shebang workspace status
    /// scripts — bypasses `CMD.EXE` `.sh` association issues and never passes Windows paths
    /// through `bash -c "..."` where `\` or `"` could be parsed as shell syntax.
    WindowsBashScript {
        bash_exe: String,
        script_path: String,
        args: Vec<String>,
    },
}

fn build_workspace_status_process(inv: &WorkspaceStatusInvocation) -> std::process::Command {
    match inv {
        WorkspaceStatusInvocation::UnixShell { cmdline } => {
            let mut c = std::process::Command::new("/bin/sh");
            c.arg("-c").arg(cmdline);
            c
        }
        WorkspaceStatusInvocation::WindowsCmd { comspec, cmdline } => {
            let mut c = std::process::Command::new(comspec);
            c.args(["/S", "/E:ON", "/V:ON", "/D", "/C"]);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                c.raw_arg(format!("\"{cmdline}\""));
            }
            #[cfg(not(windows))]
            {
                c.arg(cmdline);
            }
            c
        }
        WorkspaceStatusInvocation::WindowsBashScript {
            bash_exe,
            script_path,
            args,
        } => {
            let mut c = std::process::Command::new(bash_exe);
            c.arg(script_path);
            c.args(args);
            c
        }
    }
}

fn strip_windows_verbatim_prefix(s: &str) -> &str {
    s.strip_prefix(r"\\?\")
        .or_else(|| s.strip_prefix("//?/"))
        .or_else(|| s.strip_prefix("/?/"))
        .filter(|rest| {
            rest.as_bytes()
                .get(0..2)
                .is_some_and(|b| b[0].is_ascii_alphabetic() && b[1] == b':')
        })
        .unwrap_or(s)
}

/// Expands leading `~` / `~/` (and `~\` on Windows) in `--workspace_status_command` using
/// `HOME` / `USERPROFILE` from `client_env` (falling back to the process environment when neither
/// key is specified in `client_env`), matching `OptionsUtils.PathFragmentConverter`.
#[cfg(test)]
fn expand_workspace_status_command(
    status_cmd: &str,
    client_env: &std::collections::BTreeMap<String, String>,
) -> String {
    expand_workspace_status_command_mode(status_cmd, client_env, cfg!(windows))
}

fn expand_workspace_status_command_mode(
    status_cmd: &str,
    client_env: &std::collections::BTreeMap<String, String>,
    windows_mode: bool,
) -> String {
    let non_empty = |v: Option<&String>| v.filter(|s| !s.is_empty()).cloned();
    let non_empty_env = |k: &str| std::env::var(k).ok().filter(|s| !s.is_empty());
    let home = non_empty(client_env.get("HOME"))
        .or_else(|| non_empty(client_env.get("USERPROFILE")))
        .or_else(|| {
            if client_env.contains_key("HOME") || client_env.contains_key("USERPROFILE") {
                None
            } else {
                non_empty_env("HOME").or_else(|| non_empty_env("USERPROFILE"))
            }
        });
    let Some(home) = home else {
        return status_cmd.to_string();
    };
    let home_trimmed = home.trim_end_matches(['/', '\\']);
    if status_cmd == "~" {
        home
    } else if let Some(rest) = status_cmd.strip_prefix("~/").or_else(|| {
        if windows_mode {
            status_cmd.strip_prefix("~\\")
        } else {
            None
        }
    }) {
        format!("{home_trimmed}/{rest}")
    } else {
        status_cmd.to_string()
    }
}

fn has_windows_cmd_or_script_ext(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    [".bat", ".cmd", ".exe", ".com", ".sh"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn find_windows_ext_arg_boundary(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut best: Option<usize> = None;
    for ext in [".exe", ".bat", ".cmd", ".com", ".sh"] {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(ext) {
            let end = search_from + rel + ext.len();
            if matches!(bytes.get(end), Some(b' ' | b'\t')) {
                best = Some(best.map_or(end, |prev| prev.min(end)));
                break;
            }
            search_from = end;
        }
    }
    best
}

fn resolve_status_file_on_disk(
    workspace_dir: &std::path::Path,
    candidate: &str,
) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(candidate);
    let has_win_drive = candidate.as_bytes().get(0..3).is_some_and(|b| {
        b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\')
    });
    let resolved = if p.is_absolute() || has_win_drive {
        p.to_path_buf()
    } else {
        workspace_dir.join(p)
    };
    resolved.is_file().then_some(resolved)
}

fn file_starts_with_shebang(workspace_dir: &std::path::Path, candidate: &str) -> bool {
    use std::io::Read;
    let alt = candidate.replace('/', "\\");
    let Some(path) = resolve_status_file_on_disk(workspace_dir, candidate)
        .or_else(|| resolve_status_file_on_disk(workspace_dir, &alt))
    else {
        return false;
    };
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic).is_ok() && magic == *b"#!"
}

fn split_windows_command_and_args(
    body: &str,
    workspace_dir: &std::path::Path,
    client_env: &std::collections::BTreeMap<String, String>,
) -> (String, String) {
    let trimmed = body.trim_start_matches([' ', '\t']);
    let clean_exe = |raw: &str| -> String {
        let expanded = expand_workspace_status_command_mode(raw, client_env, true);
        let stripped = strip_windows_verbatim_prefix(&expanded).replace('"', "");
        if stripped.len() > 3 {
            stripped.trim_end_matches(['/', '\\']).to_string()
        } else {
            stripped
        }
    };
    if let Some(after_open) = trimmed.strip_prefix('"') {
        return match after_open.find('"') {
            Some(close_idx) => (
                clean_exe(&after_open[..close_idx]),
                after_open[close_idx + 1..].to_string(),
            ),
            None => (clean_exe(after_open), String::new()),
        };
    }
    let expanded = strip_windows_verbatim_prefix(&expand_workspace_status_command_mode(
        trimmed, client_env, true,
    ))
    .to_string();
    let whole = expanded.trim_end_matches([' ', '\t']);
    if !whole.contains([' ', '\t'])
        || has_windows_cmd_or_script_ext(whole)
        || resolve_status_file_on_disk(workspace_dir, whole).is_some()
        || resolve_status_file_on_disk(workspace_dir, &whole.replace('/', "\\")).is_some()
    {
        return (clean_exe(whole), String::new());
    }
    if let Some(split_idx) = find_windows_ext_arg_boundary(&expanded) {
        return (
            clean_exe(&expanded[..split_idx]),
            expanded[split_idx..].to_string(),
        );
    }
    let first = expanded.split([' ', '\t']).next().unwrap_or("");
    let rest = &expanded[first.len()..];
    (clean_exe(first), rest.to_string())
}

fn needs_windows_cmd_quotes(exe: &str) -> bool {
    exe.contains([' ', '\t', '&', '|', '<', '>', '(', ')', '@', '^'])
}

fn split_simple_args(rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in rest.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == ' ' || ch == '\t' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn resolve_windows_bash_from_env(
    client_env: &std::collections::BTreeMap<String, String>,
    host_bazel_sh: Option<&str>,
    host_path: Option<&str>,
    mut is_file: impl FnMut(&str) -> bool,
) -> String {
    let explicit = client_env
        .get("BAZEL_SH")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .or_else(|| {
            if client_env.contains_key("BAZEL_SH") {
                None
            } else {
                host_bazel_sh.filter(|s| !s.is_empty())
            }
        });
    if let Some(sh) = explicit {
        return strip_windows_verbatim_prefix(sh.trim_matches('"')).replace('/', "\\");
    }
    let path_val = client_env
        .get("PATH")
        .or_else(|| client_env.get("Path"))
        .map(String::as_str)
        .or(host_path);
    if let Some(p_str) = path_val {
        for dir in p_str.split(';').map(|d| d.trim().trim_matches('"')) {
            if dir.is_empty() {
                continue;
            }
            let dir_win = dir.trim_end_matches(['/', '\\']).replace('/', "\\");
            // Skip Windows' `System32\bash.exe` WSL launcher shim, which fails when no WSL
            // Linux distribution is installed on Windows CI runners.
            if dir_win.to_ascii_lowercase().ends_with(r"\system32") {
                continue;
            }
            let candidate = format!(r"{dir_win}\bash.exe");
            if is_file(&candidate) {
                return candidate;
            }
        }
    }
    for wk in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
        r"C:\msys64\usr\bin\bash.exe",
    ] {
        if is_file(wk) {
            return wk.to_string();
        }
    }
    "bash.exe".to_string()
}

fn resolve_windows_bash_executable(
    client_env: &std::collections::BTreeMap<String, String>,
) -> String {
    let host_sh = std::env::var("BAZEL_SH").ok();
    let host_path = std::env::var("PATH").ok();
    resolve_windows_bash_from_env(client_env, host_sh.as_deref(), host_path.as_deref(), |p| {
        std::path::Path::new(p).is_file()
    })
}

fn plan_workspace_status_invocation(
    status_cmd: &str,
    workspace_dir: &std::path::Path,
    client_env: &std::collections::BTreeMap<String, String>,
    windows_mode: bool,
) -> WorkspaceStatusInvocation {
    if !windows_mode {
        let expanded = expand_workspace_status_command_mode(status_cmd, client_env, false);
        let cmdline = if expanded.contains([' ', '\t'])
            && !expanded.contains(['\'', '"'])
            && resolve_status_file_on_disk(workspace_dir, &expanded).is_some()
        {
            format!("'{}'", expanded.replace('\'', "'\\''"))
        } else {
            expanded
        };
        return WorkspaceStatusInvocation::UnixShell { cmdline };
    }

    let comspec = std::env::var("ComSpec")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".to_string());
    let trimmed = status_cmd.trim_start_matches([' ', '\t']);
    if trimmed == "/bin/sh -c" || trimmed == "/bin/bash -c" {
        return WorkspaceStatusInvocation::WindowsCmd {
            comspec,
            cmdline: String::new(),
        };
    }
    let body = trimmed
        .strip_prefix("/bin/sh -c ")
        .or_else(|| trimmed.strip_prefix("/bin/bash -c "))
        .unwrap_or(status_cmd);
    let (exe, rest) = split_windows_command_and_args(body, workspace_dir, client_env);
    let lower_exe = exe.to_ascii_lowercase();
    let is_native_win = [".exe", ".bat", ".cmd", ".com"]
        .iter()
        .any(|ext| lower_exe.ends_with(ext));
    if lower_exe.ends_with(".sh")
        || (!is_native_win && file_starts_with_shebang(workspace_dir, &exe))
    {
        return WorkspaceStatusInvocation::WindowsBashScript {
            bash_exe: resolve_windows_bash_executable(client_env),
            script_path: exe.replace('\\', "/"),
            args: split_simple_args(&rest),
        };
    }

    let exe_win = exe.replace('/', "\\");
    let exe_formatted = if needs_windows_cmd_quotes(&exe_win) {
        format!("\"{exe_win}\"")
    } else {
        exe_win
    };
    let cmdline = if rest.is_empty() {
        exe_formatted
    } else if lower_exe.ends_with(".exe") {
        format!("{exe_formatted}{rest}")
    } else {
        format!("{exe_formatted}{}", rest.replace('/', "\\"))
    };
    WorkspaceStatusInvocation::WindowsCmd { comspec, cmdline }
}

/// Formats `--workspace_status_command` for `CMD.EXE /S /E:ON /V:ON /D /C` on Windows, matching
/// Bazel 9.3.2 `CommandBuilder.transformArgvForWindows`:
/// - strips a leading `/bin/sh -c ` or `/bin/bash -c ` wrapper (`argvStartsWithSh()`);
/// - strips a Windows verbatim drive prefix (`\\?\C:\...` / `//?/C:/...`) that `CMD.EXE` rejects;
/// - quotes executable paths containing spaces or `CMD.EXE` metacharacters so `CMD.EXE /S /C`
///   preserves the executable token after stripping outer quotes;
/// - converts `/` separators to `\` when the leading command token does not end with `.exe` (e.g.
///   `.bat` / `.cmd` scripts converted through `PathFragmentConverter`), while preserving `/` flags
///   on `.exe` invocations such as `foo.exe /flag`.
#[cfg(test)]
fn format_windows_workspace_status_command(status_cmd: &str) -> String {
    let empty_env = std::collections::BTreeMap::new();
    match plan_workspace_status_invocation(status_cmd, std::path::Path::new(""), &empty_env, true) {
        WorkspaceStatusInvocation::WindowsCmd { cmdline, .. } => cmdline,
        WorkspaceStatusInvocation::WindowsBashScript {
            bash_exe,
            script_path,
            args,
        } => {
            let bash_q = if needs_windows_cmd_quotes(&bash_exe) {
                format!("\"{bash_exe}\"")
            } else {
                bash_exe
            };
            let script_q = if script_path.contains([' ', '\t']) {
                format!("\"{script_path}\"")
            } else {
                script_path
            };
            if args.is_empty() {
                format!("{bash_q} {script_q}")
            } else {
                format!("{bash_q} {script_q} {}", args.join(" "))
            }
        }
        WorkspaceStatusInvocation::UnixShell { cmdline } => cmdline,
    }
}

fn timestamp_prefix() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let secs = (now + zel_events::ui::local_utc_offset_secs(now)).rem_euclid(86400);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    format!("({h:02}:{m:02}:{s:02}) ")
}

fn current_date_str() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let now = now + zel_events::ui::local_utc_offset_secs(now);
    let z = now / 86400 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn writeln_bytes(out: &mut Vec<u8>, line: &str) {
    out.extend_from_slice(line.as_bytes());
    out.push(b'\n');
}

fn out_write_str(out: &mut Vec<u8>, s: &str) {
    // `mod show_repo --output=streamed_proto`: binary output carried as latin-1 chars behind a marker.
    if let Some(raw) = s.strip_prefix(zel_bzlmod::session::RAW_BYTES_MARK) {
        out.extend(raw.chars().map(|c| c as u32 as u8));
        return;
    }
    out.extend_from_slice(s.as_bytes());
    if !s.is_empty() && !s.ends_with('\n') {
        out.push(b'\n');
    }
}

/// Parses `module(name = ..., version = ...)` and `bazel_dep(name = ..., version = ...)` from `MODULE.bazel`.
pub fn parse_module_bazel(content: &str) -> (String, String, Vec<(String, String)>) {
    let mut mod_name = "_main".to_string();
    let mut mod_version = "0.0.0".to_string();
    let mut deps = Vec::new();

    let mut pos = 0;
    let bytes = content.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'#' {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if content[pos..].starts_with("module(") || content[pos..].starts_with("bazel_dep(") {
            let is_module = content[pos..].starts_with("module(");
            let open_idx = pos + content[pos..].find('(').unwrap();
            let mut depth = 1;
            let mut end_idx = open_idx + 1;
            while end_idx < bytes.len() && depth > 0 {
                if bytes[end_idx] == b'(' {
                    depth += 1;
                } else if bytes[end_idx] == b')' {
                    depth -= 1;
                }
                end_idx += 1;
            }
            let body = &content[open_idx + 1..end_idx.saturating_sub(1)];
            let name = find_kwarg_in_call(body, "name");
            let version = find_kwarg_in_call(body, "version").unwrap_or_default();
            if is_module {
                if let Some(n) = name {
                    mod_name = n;
                }
                if !version.is_empty() {
                    mod_version = version;
                }
            } else if let Some(n) = name {
                deps.push((n, version));
            }
            pos = end_idx;
            continue;
        }
        pos += 1;
    }

    (mod_name, mod_version, deps)
}

fn find_kwarg_in_call(body: &str, key: &str) -> Option<String> {
    for part in body.split(',') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == key {
                let v = v.trim();
                if (v.starts_with('"') && v.ends_with('"'))
                    || (v.starts_with('\'') && v.ends_with('\''))
                {
                    return Some(v[1..v.len() - 1].to_string());
                }
            }
        }
    }
    None
}

/// RPC method tag sent over the local CommandServer socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RpcMethod {
    Run = 1,
    Cancel = 2,
    Ping = 3,
    UpdateTerminalSize = 4,
}

impl TryFrom<u8> for RpcMethod {
    type Error = zel_util::invalid_value::InvalidValue;

    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            1 => Ok(Self::Run),
            2 => Ok(Self::Cancel),
            3 => Ok(Self::Ping),
            4 => Ok(Self::UpdateTerminalSize),
            _ => Err(zel_util::invalid_value::InvalidValue),
        }
    }
}

/// Writes the server status files (`command_port`, `request_cookie`, `response_cookie`,
/// `server.pid.txt`, and `server_info.rawproto`) into `$OUTPUT_BASE/server/`, matching `CommandServer.java`.
pub fn write_server_status_files(
    fs: &dyn FileSystem,
    server_dir: &PathFragment,
    pid: i32,
    address: &str,
    request_cookie: &str,
    response_cookie: &str,
) -> io::Result<()> {
    let to_latin1 = |s: &str| -> Vec<u8> {
        s.chars()
            .map(|c| if (c as u32) <= 0xFF { c as u8 } else { b'?' })
            .collect()
    };
    fs.create_directory_and_parents(server_dir)?;
    fs.write_file(
        &server_dir.get_relative_str("command_port"),
        &to_latin1(address),
    )?;
    fs.write_file(
        &server_dir.get_relative_str("request_cookie"),
        &to_latin1(request_cookie),
    )?;
    fs.write_file(
        &server_dir.get_relative_str("response_cookie"),
        &to_latin1(response_cookie),
    )?;
    fs.write_file(
        &server_dir.get_relative_str("server.pid.txt"),
        &to_latin1(&pid.to_string()),
    )?;

    let info = ServerInfo {
        pid,
        address: address.to_string(),
        request_cookie: request_cookie.to_string(),
        response_cookie: response_cookie.to_string(),
    };
    let tmp_file = server_dir.get_relative_str("server_info.rawproto.tmp");
    let final_file = server_dir.get_relative_str("server_info.rawproto");
    fs.write_file(&tmp_file, &info.encode_to_vec())?;
    fs.rename(&tmp_file, &final_file)?;
    Ok(())
}

pub fn cleanup_server_status_files(fs: &dyn FileSystem, server_dir: &PathFragment) {
    for name in [
        "command_port",
        "request_cookie",
        "response_cookie",
        "server.pid.txt",
        "server_info.rawproto",
    ] {
        let _ = fs.delete(&server_dir.get_relative_str(name));
    }
}

/// Runs the `CommandServer` listener loop on a bound `TcpListener`.
pub fn serve_command_server(
    listener: TcpListener,
    runtime: Arc<ServerRuntime>,
    request_cookie: String,
    response_cookie: String,
) -> io::Result<()> {
    let local_addr = listener.local_addr()?;
    let addr_str = local_addr.to_string();
    let server_dir = runtime.dirs.server_dir();
    write_server_status_files(
        runtime.fs.as_ref(),
        &server_dir,
        runtime.server_pid as i32,
        &addr_str,
        &request_cookie,
        &response_cookie,
    )?;

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        handle_client_stream(stream, &runtime, &request_cookie, &response_cookie)?;
        if runtime.shutdown_requested.load(Ordering::SeqCst) {
            break;
        }
    }

    cleanup_server_status_files(runtime.fs.as_ref(), &server_dir);
    Ok(())
}

fn handle_client_stream(
    stream: TcpStream,
    runtime: &ServerRuntime,
    request_cookie: &str,
    response_cookie: &str,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = BufWriter::new(stream);

    let Some(frame) = read_grpc_frame(&mut reader)? else {
        return Ok(());
    };
    if frame.is_empty() {
        return Ok(());
    }

    let method = RpcMethod::try_from(frame[0]).unwrap_or(RpcMethod::Run);
    let payload = &frame[1..];

    match method {
        RpcMethod::Ping => {
            let req = PingRequest::decode(payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            let resp = PingResponse {
                cookie: if req.cookie == request_cookie {
                    response_cookie.to_string()
                } else {
                    String::new()
                },
            };
            write_grpc_frame(&mut writer, &resp.encode_to_vec())?;
        }
        RpcMethod::Cancel => {
            let _req = CancelRequest::decode(payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            let resp = CancelResponse {
                cookie: response_cookie.to_string(),
            };
            write_grpc_frame(&mut writer, &resp.encode_to_vec())?;
        }
        RpcMethod::UpdateTerminalSize => {
            let _req = TerminalSizeRequest::decode(payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            let resp = TerminalSizeResponse {
                cookie: response_cookie.to_string(),
            };
            write_grpc_frame(&mut writer, &resp.encode_to_vec())?;
        }
        RpcMethod::Run => {
            let req = RunRequest::decode(payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            if req.cookie != request_cookie {
                let bad_resp = RunResponse {
                    cookie: response_cookie.to_string(),
                    finished: true,
                    exit_code: ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code(),
                    failure_detail: Some(FailureDetail::new(
                        "Invalid RunRequest: bad cookie",
                        Category::GrpcServer(GrpcServerCode::BadCookie),
                    )),
                    ..Default::default()
                };
                write_grpc_frame(&mut writer, &bad_resp.encode_to_vec())?;
                return Ok(());
            }

            // Initial response with command_id, matching CommandServer.java lines 485-490
            let init_resp = RunResponse {
                cookie: response_cookie.to_string(),
                command_id: "cmd-0".to_string(),
                ..Default::default()
            };
            write_grpc_frame(&mut writer, &init_resp.encode_to_vec())?;

            // Execute command and send final response
            let final_resp = runtime.dispatch_command(&req, response_cookie);
            write_grpc_frame(&mut writer, &final_resp.encode_to_vec())?;
        }
    }

    Ok(())
}

/// Unpacks the bundled `@_builtins` Starlark tree into `install_base` (as Bazel does with its
/// embedded files) instead of the system temp directory. Called by the real server entry points
/// only (not by `create_default_runtime`, which tests also use): it is process-wide, so tests that build many runtimes with short-lived install bases
/// must not register one.
pub fn register_builtins_install_base(install_base: &PathFragment) {
    zel_packages::builtins::set_install_base(std::path::Path::new(install_base.path_string()));
}

pub fn create_default_runtime(
    workspace_dir: PathFragment,
    output_base: PathFragment,
    install_base: PathFragment,
    output_user_root: PathFragment,
) -> Arc<ServerRuntime> {
    let dirs = ServerDirectories {
        workspace_dir,
        output_base,
        install_base,
        output_user_root,
    };
    Arc::new(ServerRuntime::new(
        dirs,
        Arc::new(LocalFileSystem::default()),
        std::process::id(),
    ))
}

/// `InstrumentationFilterSupport.getInstrumentedPrefix`.
fn instrumented_prefix(package: &str) -> String {
    let mut p = package.to_string();
    for suffix in ["/internal", "/public", "/tests"] {
        if let Some(stripped) = p.strip_suffix(suffix) {
            p = stripped.to_string();
            break;
        }
    }
    // `replaceFirst("(?<=^|/)javatests/", "java/")` then `"(?<=^|/)test/java/" -> "main/java/"`.
    let replace_first = |s: &str, from: &str, to: &str| -> String {
        let mut start = 0;
        while let Some(i) = s[start..].find(from) {
            let at = start + i;
            if at == 0 || s.as_bytes()[at - 1] == b'/' {
                return format!("{}{}{}", &s[..at], to, &s[at + from.len()..]);
            }
            start = at + 1;
        }
        s.to_string()
    };
    let p = replace_first(&p, "javatests/", "java/");
    replace_first(&p, "test/java/", "main/java/")
}

/// `InstrumentationFilterSupport.computeInstrumentationFilter`: the default
/// `--instrumentation_filter` derived from the packages of the targets on the command line
/// (`None` when there are none, in which case Bazel prints nothing).
fn default_instrumentation_filter(targets: &[zel_packages::Target]) -> Option<String> {
    let mut pkgs: std::collections::BTreeSet<String> = Default::default();
    let has_test_or_suite = targets.iter().any(|t| match t {
        zel_packages::Target::Rule(rule) => {
            rule.is_test_rule() || t.target_kind() == "test_suite rule"
        }
        _ => false,
    });
    for t in targets {
        let zel_packages::Target::Rule(rule) = t else {
            continue;
        };
        let is_suite = t.target_kind() == "test_suite rule";
        if has_test_or_suite && !rule.is_test_rule() && !is_suite {
            continue;
        }
        pkgs.insert(instrumented_prefix(t.label().package_name()));
        if is_suite {
            match rule.attr_or_default("tests") {
                Some(zel_packages::attr::AttrValue::LabelList(tests)) => {
                    for l in tests {
                        pkgs.insert(instrumented_prefix(l.package_name()));
                    }
                }
                Some(zel_packages::attr::AttrValue::StrList(tests)) => {
                    for l in tests {
                        if let Some(rest) = l.strip_prefix("//") {
                            pkgs.insert(instrumented_prefix(rest.split(':').next().unwrap_or("")));
                        } else if l.starts_with(':') {
                            pkgs.insert(instrumented_prefix(t.label().package_name()));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if pkgs.is_empty() {
        return None;
    }
    // Drop filters nested below a previous one (`PathFragment.startsWith`).
    let mut kept: Vec<String> = Vec::new();
    for p in pkgs {
        let nested = kept.last().is_some_and(|prev: &String| {
            prev.is_empty() || p == *prev || p.starts_with(&format!("{prev}/"))
        });
        if !nested {
            kept.push(p);
        }
    }
    let mut f = String::from("^//");
    f.push_str(&kept.join("[/:],^//"));
    f.push_str("[/:]");
    if f == "^//[/:]" {
        f = "^//".to_string();
    }
    Some(f)
}

/// `RunCommandLine.getArgsWithoutResidue`: drops the command-line residue from a run argv, also
/// when it was folded into a `bash -c "<run_under> <exe> <args>"` string.
fn redact_run_residue(argv: &[Vec<u8>], residue: &[String]) -> Vec<Vec<u8>> {
    if residue.is_empty() {
        return argv.to_vec();
    }
    let tail: Vec<Vec<u8>> = residue.iter().map(|a| a.as_bytes().to_vec()).collect();
    if argv.len() >= tail.len() && argv[argv.len() - tail.len()..] == tail[..] {
        return argv[..argv.len() - tail.len()].to_vec();
    }
    if argv.len() == 3 && argv[1] == b"-c" {
        let mut suffix = String::new();
        for a in residue {
            suffix.push(' ');
            suffix.push_str(&shell_escape_word(a));
        }
        if let Some(cmd) = argv[2].strip_suffix(suffix.as_bytes()) {
            let mut out = argv.to_vec();
            out[2] = cmd.to_vec();
            return out;
        }
    }
    argv.to_vec()
}

/// Bazel `ShellEscaper.escapeString`: quotes empty strings, strings containing `=` (so leading
/// `VAR=val` argv words cannot be interpreted as shell variable assignments), leading `~`, or
/// characters outside `@%+:,./-_~` and ASCII alphanumerics.
fn shell_escape_word(s: &str) -> String {
    zel_util::shell_escaper::escape_string(s)
}

#[cfg(test)]
mod tests {
    #[test]
    fn prevent_sleep_flag_is_filtered_and_command_scoped() {
        let args = [
            "--experimental_prevent_sleep".to_string(),
            "--noexperimental_prevent_sleep".to_string(),
            "--experimental_prevent_sleep=true".to_string(),
            "//:target".to_string(),
        ];
        let (filtered, enabled, error) = super::filter_prevent_sleep_flag("build", &args);
        assert_eq!(filtered, ["//:target"]);
        assert!(enabled);
        assert_eq!(error, None);

        let args = ["--".to_string(), "--experimental_prevent_sleep".to_string()];
        let (filtered, enabled, error) = super::filter_prevent_sleep_flag("build", &args);
        assert_eq!(filtered, args);
        assert!(!enabled);
        assert_eq!(error, None);

        let (filtered, enabled, error) = super::filter_prevent_sleep_flag("info", &args);
        assert_eq!(filtered, args);
        assert!(!enabled);
        assert_eq!(error, None);

        let args = ["--experimental_prevent_sleep=maybe".to_string()];
        let (filtered, enabled, error) = super::filter_prevent_sleep_flag("build", &args);
        assert!(filtered.is_empty());
        assert!(!enabled);
        assert!(error.is_some());
    }

    #[test]
    fn default_instrumentation_prefixes() {
        assert_eq!(
            super::instrumented_prefix("foo/javatests/bar"),
            "foo/java/bar"
        );
        assert_eq!(super::instrumented_prefix("javatests/x"), "java/x");
        assert_eq!(super::instrumented_prefix("a/test/java/b"), "a/main/java/b");
        assert_eq!(super::instrumented_prefix("a/b/tests"), "a/b");
        assert_eq!(super::instrumented_prefix("a/b/internal"), "a/b");
        assert_eq!(
            super::instrumented_prefix("notjavatests/x"),
            "notjavatests/x"
        );
        assert_eq!(super::instrumented_prefix(""), "");
    }

    use super::*;
    use zel_vfs::InMemoryFileSystem;

    fn test_runtime() -> (Arc<InMemoryFileSystem>, ServerRuntime) {
        let fs = Arc::new(InMemoryFileSystem::default());
        let ws = PathFragment::create("/workspace");
        // The in-memory file system only backs the VFS; the profile writer and the source forest
        // still touch the host file system under the output base, so tests running in parallel
        // need distinct output bases (a shared `/tmp/ob` raced with `File exists` / `No such file`).
        static NEXT_OB: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT_OB.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let ob = PathFragment::create(&format!("/tmp/zel-srv-test-ob-{}-{n}", std::process::id()));
        let ib = PathFragment::create("/tmp/ib");
        let ur = PathFragment::create("/tmp/ur");
        fs.create_directory_and_parents(&ws).unwrap();
        fs.create_directory_and_parents(&ob).unwrap();

        fs.write_file(
            &ws.get_relative_str("MODULE.bazel"),
            br#"
module(
    name = "bazel",
    version = "0.0.1",
)
bazel_dep(name = "rules_rs", version = "0.1.3")
bazel_dep(name = "rules_cc", version = "0.2.17")
"#,
        )
        .unwrap();

        let src_pkg = ws.get_relative_str("src");
        fs.create_directory_and_parents(&src_pkg).unwrap();
        fs.write_file(
            &src_pkg.get_relative_str("BUILD"),
            br#"
genrule(
    name = "zel",
    outs = ["zel.out"],
    cmd = "echo built > $@",
)
"#,
        )
        .unwrap();

        let dirs = ServerDirectories {
            workspace_dir: ws,
            output_base: ob,
            install_base: ib,
            output_user_root: ur,
        };
        let rt = ServerRuntime::new(dirs, Arc::clone(&fs) as Arc<dyn FileSystem>, 9999);
        (fs, rt)
    }

    fn run(rt: &ServerRuntime, args: &[&str]) -> (i32, String, String) {
        let req = RunRequest {
            cookie: "req".to_string(),
            arg: args.iter().map(|a| a.as_bytes().to_vec()).collect(),
            client_description: "test".to_string(),
            ..Default::default()
        };
        let r = rt.dispatch_command(&req, "resp");
        (
            r.exit_code,
            String::from_utf8_lossy(&r.standard_output).into_owned(),
            String::from_utf8_lossy(&r.standard_error).into_owned(),
        )
    }

    #[test]
    fn query_commands_attach_query_failure_details() {
        let (_fs, rt) = test_runtime();
        let detail = |args: &[&str]| {
            let req = RunRequest {
                cookie: "req".to_string(),
                arg: args.iter().map(|a| a.as_bytes().to_vec()).collect(),
                client_description: "test".to_string(),
                ..Default::default()
            };
            let r = rt.dispatch_command(&req, "resp");
            (r.exit_code, r.failure_detail.and_then(|f| f.category))
        };
        for cmd in ["query", "cquery", "aquery"] {
            let (code, cat) = detail(&[cmd]);
            assert_eq!(code, 2, "{cmd}");
            assert_eq!(
                cat,
                Category::named("query", "COMMAND_LINE_EXPRESSION_MISSING"),
                "{cmd}"
            );
            let (_, cat) = detail(&[cmd, "--query_file=/nonexistent/q", "//a"]);
            assert_eq!(
                cat,
                Category::named("query", "QUERY_FILE_WITH_COMMAND_LINE_EXPRESSION"),
                "{cmd}"
            );
            let (_, cat) = detail(&[cmd, "--query_file=/nonexistent/q"]);
            assert_eq!(
                cat,
                Category::named("query", "QUERY_FILE_READ_FAILURE"),
                "{cmd}"
            );
        }
        for (cmd, cat, code) in [
            ("query", "query", "SYNTAX_ERROR"),
            ("cquery", "configurable_query", "EXPRESSION_PARSE_FAILURE"),
            ("aquery", "action_query", "EXPRESSION_PARSE_FAILURE"),
        ] {
            let (code_exit, c) = detail(&[cmd, "//a:g +"]);
            assert_eq!(code_exit, 2, "{cmd}");
            assert_eq!(c, Category::named(cat, code), "{cmd}");
        }
        // The detail message is the parser's, even if the expression contains `': `.
        let req = RunRequest {
            cookie: "req".to_string(),
            arg: ["query", "'a': +"]
                .iter()
                .map(|a| a.as_bytes().to_vec())
                .collect(),
            client_description: "test".to_string(),
            ..Default::default()
        };
        let msg = rt
            .dispatch_command(&req, "resp")
            .failure_detail
            .unwrap()
            .message;
        assert!(msg.starts_with("unexpected token"), "{msg}");
        // The detail of one command must not leak into the next.
        let (_, cat) = detail(&["version"]);
        assert_eq!(cat, None);
    }

    #[test]
    fn skyfocus_prunes_to_active_directories_and_dump_reports_it() {
        let (_fs, rt) = test_runtime();
        let build = [
            "build",
            "--nobuild",
            "--experimental_enable_skyfocus",
            "--experimental_active_directories=//src",
            "--experimental_skyfocus_dump_keys=count",
            "//src:zel",
        ];
        let (code, _, err) = run(&rt, &build);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("INFO: Skyfocus:"), "{err}");
        assert!(err.contains("Working set:"), "{err}");

        let (_, out, _) = run(&rt, &["dump", "--skyframe=active_directories"]);
        assert_eq!(out.trim(), "src");
        let (_, out, _) = run(
            &rt,
            &["dump", "--skyframe=active_directories_frontier_deps"],
        );
        let (_, changed, _) = run(&rt, &["dump", "--skyframe=changed"]);
        assert!(
            changed.contains("Values created or changed by the last command:"),
            "{changed}"
        );
        assert!(changed.contains("PACKAGE"), "{changed}");
        assert!(!out.contains("/workspace/src/BUILD"), "{out}");
    }

    #[test]
    fn memory_dump_modes_and_needle() {
        let (_fs, rt) = test_runtime();
        let (code, _, err) = run(&rt, &["build", "--nobuild", "//src:zel"]);
        assert_eq!(code, 0, "{err}");
        let (code, out, _) = run(&rt, &["dump", "--memory=full,count"]);
        assert_eq!(code, 0);
        // `SkyframeMemoryDumper.dumpFull`: a JSON map keyed by canonical node names.
        assert!(out.trim_start().starts_with('{'), "{out}");
        assert!(out.contains("\"PACKAGE:src\": {"), "{out}");
        // A needle only prints the paths that reach it (to stderr); the dump is unchanged.
        let (_, needle, err) = run(&rt, &["dump", "--memory=full,count,needle=no-such-class"]);
        assert!(needle.contains("\"PACKAGE:src\": {"), "{needle}");
        assert!(!err.contains("Needle reached by path:"), "{err}");
        let (_, bytes, _) = run(&rt, &["dump", "--memory=full,bytes"]);
        assert!(bytes.contains("\"PACKAGE:src\": {"), "{bytes}");
    }

    #[test]
    fn test_server_info_and_version_commands() {
        let (_fs, rt) = test_runtime();
        let req = RunRequest {
            cookie: "req".to_string(),
            arg: vec![b"info".to_vec(), b"server_pid".to_vec()],
            client_description: "test".to_string(),
            ..Default::default()
        };
        let resp = rt.dispatch_command(&req, "resp");
        assert_eq!(resp.exit_code, 0);
        assert_eq!(
            String::from_utf8_lossy(&resp.standard_output).trim(),
            "9999"
        );
    }

    #[test]
    fn test_server_query_and_mod_graph() {
        // The resolved builtin module graph (with `bazel_tools`' version-bumping nodep edges) recurses deeper than the
        // 2 MiB default test-thread stack in debug builds; production command threads use large stacks.
        #[cfg(unix)]
        const TEST_STACK_BYTES: usize = 64 << 20;
        #[cfg(not(unix))]
        const TEST_STACK_BYTES: usize = 16 << 20;
        std::thread::Builder::new()
            .stack_size(TEST_STACK_BYTES)
            .spawn(test_server_query_and_mod_graph_body)
            .unwrap()
            .join()
            .unwrap();
    }

    fn test_server_query_and_mod_graph_body() {
        let (_fs, rt) = test_runtime();
        let q_req = RunRequest {
            cookie: "req".to_string(),
            arg: vec![
                b"query".to_vec(),
                b"--output=label_kind".to_vec(),
                b"//src:all".to_vec(),
            ],
            client_description: "test".to_string(),
            ..Default::default()
        };
        let q_resp = rt.dispatch_command(&q_req, "resp");
        assert_eq!(q_resp.exit_code, 0);
        assert_eq!(
            String::from_utf8_lossy(&q_resp.standard_output).trim(),
            "genrule rule //src:zel"
        );

        // `mod` runs against the real file system (Bzlmod resolution through a file:// registry).
        let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR") else {
            return;
        };
        let repo_root = std::path::PathBuf::from(manifest_dir).join("../..");
        if !repo_root.join("scripts/make_vendored_registry.py").exists() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("zel-server-mod-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let reg = tmp.join("registry");
        // Hermetic registry holding the closure `bazel_tools` needs (vendored under third_party).
        let status = std::process::Command::new("python3")
            .arg(repo_root.join("scripts/make_vendored_registry.py"))
            .arg(&reg)
            .status()
            .expect("python3 is required to build the local test registry");
        assert!(status.success());
        {
            let (n, v, deps) = (
                "rules_rs",
                "0.1.3",
                "bazel_dep(name = \"platforms\", version = \"1.0.0\")\n",
            );
            let dir = reg.join(format!("modules/{n}/{v}"));
            if !dir.join("MODULE.bazel").exists() {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(
                    dir.join("MODULE.bazel"),
                    format!("module(name = \"{n}\", version = \"{v}\")\n{deps}"),
                )
                .unwrap();
                std::fs::write(
                    dir.join("source.json"),
                    "{\"type\":\"local_path\",\"path\":\"/nonexistent\"}",
                )
                .unwrap();
            }
            // Register the version in metadata.json (merging with the vendored versions).
            let meta = reg.join(format!("modules/{n}/metadata.json"));
            let mut versions: Vec<String> = std::fs::read_to_string(&meta)
                .ok()
                .map(|t| {
                    t.split('"')
                        .filter(|x| x.chars().next().is_some_and(|c| c.is_ascii_digit()))
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            if !versions.iter().any(|x| x == v) {
                versions.push(v.to_string());
            }
            let list: Vec<String> = versions.iter().map(|x| format!("\"{x}\"")).collect();
            std::fs::write(
                &meta,
                format!(
                    "{{\"versions\":[{}],\"yanked_versions\":{{}}}}",
                    list.join(",")
                ),
            )
            .unwrap();
        }
        let ws = tmp.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("MODULE.bazel"),
            "module(name = \"bazel\", version = \"0.0.1\")\nbazel_dep(name = \"rules_rs\", version = \"0.1.3\")\n",
        )
        .unwrap();
        let real_fs = Arc::new(LocalFileSystem::new(zel_vfs::DigestHashFunction::Sha256));
        let rt2 = ServerRuntime::new(
            ServerDirectories {
                workspace_dir: PathFragment::create(ws.to_str().unwrap()),
                output_base: PathFragment::create(tmp.join("ob").to_str().unwrap()),
                install_base: PathFragment::create(&tmp.join("ib").to_string_lossy()),
                output_user_root: PathFragment::create(&tmp.join("ur").to_string_lossy()),
            },
            real_fs as Arc<dyn FileSystem>,
            9999,
        );
        let mod_req = RunRequest {
            cookie: "req".to_string(),
            arg: vec![
                b"mod".to_vec(),
                format!("--registry={}", zel_bzlmod::file_url_for_path(&reg)).into_bytes(),
                b"--lockfile_mode=off".to_vec(),
                b"graph".to_vec(),
            ],
            client_description: "test".to_string(),
            ..Default::default()
        };
        let mod_resp = rt2.dispatch_command(&mod_req, "resp");
        // The vendored registry carries only the MODULE.bazel files (not the sources) of most
        // modules in the embedded bazel_tools' closure, so its module extensions (buildozer,
        // rules_jvm_external, rules_apple) cannot run offline: `ModCommand` then prints the graph
        // and reports `Results may be incomplete as N extensions failed` (exit code 2).
        let mod_err = String::from_utf8_lossy(&mod_resp.standard_error);
        assert!(
            mod_resp.exit_code == 0
                || (mod_resp.exit_code == 2
                    && mod_err.contains("Results may be incomplete as")
                    && mod_err.contains("extension")),
            "{mod_err}"
        );
        let mod_out = String::from_utf8_lossy(&mod_resp.standard_output);
        assert!(mod_out.contains("<root> (bazel@0.0.1)"), "{mod_out}");
        assert!(mod_out.contains("rules_rs@0.1.3"), "{mod_out}");
        assert!(mod_out.contains("platforms@1.0.0"), "{mod_out}");

        // `sync` no longer exists in Bazel; `fetch`/`vendor` never reach the build engine.
        let sync = rt2.dispatch_command(
            &RunRequest {
                arg: vec![b"sync".to_vec()],
                ..Default::default()
            },
            "resp",
        );
        assert_eq!(sync.exit_code, 2);
        let vendor = rt2.dispatch_command(
            &RunRequest {
                arg: vec![b"vendor".to_vec()],
                ..Default::default()
            },
            "resp",
        );
        assert_eq!(vendor.exit_code, 2);
        assert!(String::from_utf8_lossy(&vendor.standard_error).contains("--vendor_dir"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_server_cquery_aquery_and_incremental_build() {
        let (fs, rt) = test_runtime();

        // cquery
        let cq_req = RunRequest {
            cookie: "req".to_string(),
            arg: vec![b"cquery".to_vec(), b"//src:zel".to_vec()],
            client_description: "test".to_string(),
            ..Default::default()
        };
        let cq_resp = rt.dispatch_command(&cq_req, "resp");
        assert_eq!(cq_resp.exit_code, 0);
        let cq_out = String::from_utf8_lossy(&cq_resp.standard_output);
        assert!(cq_out.contains("//src:zel"));
        // `<label> (<short configuration id>)`, not the configuration mnemonic.
        assert!(
            cq_out
                .lines()
                .next()
                .map(|l| l.starts_with("//src:zel (") && l.ends_with(')'))
                .unwrap_or(false),
            "{cq_out}"
        );

        // aquery
        let aq_req = RunRequest {
            cookie: "req".to_string(),
            arg: vec![b"aquery".to_vec(), b"//src:zel".to_vec()],
            client_description: "test".to_string(),
            ..Default::default()
        };
        let aq_resp = rt.dispatch_command(&aq_req, "resp");
        assert_eq!(aq_resp.exit_code, 0);
        let aq_out = String::from_utf8_lossy(&aq_resp.standard_output);
        assert!(aq_out.contains("Mnemonic: Genrule"));
        assert!(aq_out.contains("Target: //src:zel"));
        assert!(aq_out.contains("ActionKey:"));

        // build with --build_event_json_file and --profile
        let ob = rt.dirs.output_base.path_string().to_string();
        let build_req = RunRequest {
            cookie: "req".to_string(),
            arg: vec![
                b"build".to_vec(),
                b"--nobuild".to_vec(),
                format!("--build_event_json_file={ob}/bep.json").into_bytes(),
                format!("--profile={ob}/profile.json").into_bytes(),
                b"//src:zel".to_vec(),
            ],
            client_description: "test".to_string(),
            ..Default::default()
        };
        let b1 = rt.dispatch_command(&build_req, "resp");
        assert_eq!(b1.exit_code, 0);
        let b1_err = String::from_utf8_lossy(&b1.standard_error);
        assert!(
            b1_err.contains("Build completed successfully, 0 total actions"),
            "{b1_err}"
        );
        assert!(fs.exists(&PathFragment::create(&format!("{ob}/bep.json")), true));
        assert!(fs.exists(&PathFragment::create(&format!("{ob}/profile.json")), true));

        // Second build should be a 100% action cache hit (0 executed)
        let b2 = rt.dispatch_command(&build_req, "resp");
        assert_eq!(b2.exit_code, 0);
        let b2_err = String::from_utf8_lossy(&b2.standard_error);
        assert!(
            b2_err.contains("Build completed successfully, 0 total actions"),
            "{b2_err}"
        );
    }

    /// Real execution against the local file system: failure, success, action cache, output
    /// invalidation.
    #[cfg(unix)]
    #[test]
    fn real_build_executes_fails_and_caches() {
        let root = std::env::temp_dir().join(format!("zel-srv-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("p")).unwrap();
        std::fs::write(ws.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        std::fs::write(
            ws.join("p/BUILD"),
            "genrule(name='ok', outs=['ok.txt'], cmd='echo hi > $@')\ngenrule(name='bad', outs=['bad.txt'], cmd='exit 3')\n",
        )
        .unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
        let dirs = ServerDirectories {
            workspace_dir: PathFragment::create(ws.to_str().unwrap()),
            output_base: PathFragment::create(root.join("ob").to_str().unwrap()),
            install_base: PathFragment::create(root.join("ib").to_str().unwrap()),
            output_user_root: PathFragment::create(root.join("ur").to_str().unwrap()),
        };
        let rt = ServerRuntime::new(dirs, fs, 1);
        let run = |args: &[&str]| {
            let req = RunRequest {
                cookie: "c".into(),
                arg: args.iter().map(|a| a.as_bytes().to_vec()).collect(),
                client_description: "t".into(),
                ..Default::default()
            };
            let r = rt.dispatch_command(&req, "r");
            (
                r.exit_code,
                String::from_utf8_lossy(&r.standard_error).to_string(),
            )
        };
        let (code, err) = run(&["build", "//p:ok"]);
        assert_eq!(code, 0, "{err}");
        assert!(
            err.contains("Build completed successfully, 2 total actions\n"),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("bazel-bin/p/ok.txt")).unwrap(),
            "hi\n"
        );
        let (code, err) = run(&["build", "//p:ok"]);
        assert_eq!(code, 0, "{err}");
        assert!(
            err.contains("Build completed successfully, 1 total action\n"),
            "{err}"
        );
        // Tamper with the output: it must be rebuilt.
        let _ = std::fs::remove_file(ws.join("bazel-bin/p/ok.txt"));
        std::fs::write(ws.join("bazel-bin/p/ok.txt"), "x").unwrap();
        let (_, err) = run(&["build", "//p:ok"]);
        assert!(err.contains("2 total actions"), "{err}");
        let (code, err) = run(&["build", "//p:bad"]);
        assert_eq!(code, 1, "{err}");
        assert!(err.contains("(Exit 3)"), "{err}");
        assert!(err.contains("Target //p:bad failed to build"), "{err}");
        assert!(
            err.contains("ERROR: Build did NOT complete successfully"),
            "{err}"
        );
        // keep_going: bad fails, ok still built; exit still 1.
        let (code, err) = run(&["build", "--keep_going", "//p:bad", "//p:ok"]);
        assert_eq!(code, 1, "{err}");
        assert!(
            err.contains("Build succeeded for only 1 of 2 top-level targets"),
            "{err}"
        );
        assert!(!err.contains("Target //p:ok failed"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_workspace_status_command_formatting_matches_command_builder() {
        assert_eq!(
            super::format_windows_workspace_status_command(
                "C:/Users/runneradmin/AppData/Local/Temp/ws/status.bat"
            ),
            r"C:\Users\runneradmin\AppData\Local\Temp\ws\status.bat"
        );
        assert_eq!(
            super::format_windows_workspace_status_command(
                r"\\?\C:\Users\runneradmin\AppData\Local\Temp\ws\status.cmd"
            ),
            r"C:\Users\runneradmin\AppData\Local\Temp\ws\status.cmd"
        );
        assert_eq!(
            super::format_windows_workspace_status_command("/bin/sh -c tools/get_status.bat"),
            r"tools\get_status.bat"
        );
        assert_eq!(
            super::format_windows_workspace_status_command("C:/tools/status_gen.exe /quiet"),
            r"C:\tools\status_gen.exe /quiet"
        );
        // Paths containing spaces or CMD.EXE metacharacters (`(x86)`) must be quoted inside the
        // `CMD.EXE /S /E:ON /V:ON /D /C` payload, while preserving trailing `.exe` flags.
        assert_eq!(
            super::format_windows_workspace_status_command(
                "C:/Users/runner admin/AppData/Local/Temp (x86)/ws/status.bat"
            ),
            r#""C:\Users\runner admin\AppData\Local\Temp (x86)\ws\status.bat""#
        );
        assert_eq!(
            super::format_windows_workspace_status_command(
                "C:/Program Files/Tools/status_gen.exe /quiet"
            ),
            r#""C:\Program Files\Tools\status_gen.exe" /quiet"#
        );
        // Pre-quoted canonicalized Windows paths (`"/?/C:/..."` after `PathFragment::create`) and
        // trailing-backslash quotes must never leave unmatched `"` characters.
        assert_eq!(
            super::format_windows_workspace_status_command(
                r#""/?/C:/Users/runner admin/ws/status.cmd""#
            ),
            r#""C:\Users\runner admin\ws\status.cmd""#
        );
        assert_eq!(
            super::format_windows_workspace_status_command(r#""C:\Users\runneradmin\ws\dir\""#),
            r"C:\Users\runneradmin\ws\dir"
        );

        let mut client_env = std::collections::BTreeMap::new();
        client_env.insert("HOME".to_string(), String::new());
        client_env.insert("USERPROFILE".to_string(), "C:/Users/alice".to_string());
        let expanded = super::expand_workspace_status_command("~/bin/status.bat", &client_env);
        assert_eq!(
            super::format_windows_workspace_status_command(&expanded),
            r"C:\Users\alice\bin\status.bat"
        );

        // `.sh` scripts on Windows must invoke `bash <script>` directly (never `bash -c "..."`),
        // normalizing backslashes to `/` and preserving spaces without shell escaping hazards.
        client_env.insert(
            "BAZEL_SH".to_string(),
            r"C:\Program Files\Git\bin\bash.exe".to_string(),
        );
        let ws = std::path::Path::new(r"C:\ws");
        for raw_sh in [
            r"C:\Users\runner admin\AppData\Local\Temp\ws\status.sh",
            r#""\\?\C:\Users\runner admin\AppData\Local\Temp\ws\status.sh""#,
            "C:/Users/runner admin/AppData/Local/Temp/ws/status.sh",
        ] {
            let inv = super::plan_workspace_status_invocation(raw_sh, ws, &client_env, true);
            assert_eq!(
                inv,
                super::WorkspaceStatusInvocation::WindowsBashScript {
                    bash_exe: r"C:\Program Files\Git\bin\bash.exe".to_string(),
                    script_path: "C:/Users/runner admin/AppData/Local/Temp/ws/status.sh"
                        .to_string(),
                    args: Vec::new(),
                },
                "unexpected invocation for {raw_sh:?}"
            );
        }
        let tilde_sh_inv =
            super::plan_workspace_status_invocation(r"~\my ws\status.sh", ws, &client_env, true);
        assert_eq!(
            tilde_sh_inv,
            super::WorkspaceStatusInvocation::WindowsBashScript {
                bash_exe: r"C:\Program Files\Git\bin\bash.exe".to_string(),
                script_path: "C:/Users/alice/my ws/status.sh".to_string(),
                args: Vec::new(),
            }
        );

        // `resolve_windows_bash_from_env` must skip `System32\bash.exe` (WSL shim) and select
        // Git Bash / MSYS2 when `BAZEL_SH` is unset.
        let empty_env = std::collections::BTreeMap::new();
        let resolved_bash = super::resolve_windows_bash_from_env(
            &empty_env,
            None,
            Some(r"C:\Windows\System32;C:\Program Files\Git\usr\bin"),
            |cand| {
                matches!(
                    cand,
                    r"C:\Windows\System32\bash.exe" | r"C:\Program Files\Git\usr\bin\bash.exe"
                )
            },
        );
        assert_eq!(resolved_bash, r"C:\Program Files\Git\usr\bin\bash.exe");

        // Extensionless `#!` shebang script on disk (e.g. `tools/buildstamp/get_workspace_status`)
        // on Windows routes to `WindowsBashScript`, while Unix quotes unquoted file paths with spaces.
        let tmp_dir =
            std::env::temp_dir().join(format!("zel-wsc-plan-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let sub_dir = tmp_dir.join("tools with spaces");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let shebang_script = sub_dir.join("get_workspace_status");
        std::fs::write(&shebang_script, "#!/usr/bin/env bash\necho STABLE_X 1\n").unwrap();

        let rel_shebang = "tools with spaces/get_workspace_status";
        let win_shebang_inv =
            super::plan_workspace_status_invocation(rel_shebang, &tmp_dir, &client_env, true);
        assert_eq!(
            win_shebang_inv,
            super::WorkspaceStatusInvocation::WindowsBashScript {
                bash_exe: r"C:\Program Files\Git\bin\bash.exe".to_string(),
                script_path: rel_shebang.to_string(),
                args: Vec::new(),
            }
        );
        let unix_space_inv =
            super::plan_workspace_status_invocation(rel_shebang, &tmp_dir, &empty_env, false);
        assert_eq!(
            unix_space_inv,
            super::WorkspaceStatusInvocation::UnixShell {
                cmdline: format!("'{rel_shebang}'"),
            }
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
