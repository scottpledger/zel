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

//! Bazel Execution Phase (`CompactPersistentActionCache`, `SymlinkForest`, `ActionExecutor`,
//! and `StandaloneTestStrategy`).
//! Mirrors `src/main/java/com/google/devtools/build/lib/exec` and `actions/cache`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

pub mod action_cache;
pub mod action_verdicts;
pub mod artifact_metadata;
pub mod bin_tools;
pub mod buildjar;
pub mod digest;
pub mod dynamic_scheduler;
pub mod file_cache;
pub mod include_scanning;
pub mod input_expander;
pub mod java_compile;
pub mod junit_runner;
pub mod layout;
pub mod path_mapping;
pub mod resources;
pub mod runfiles_tree;
pub mod scheduler;
pub mod strategy;
pub mod symlinks;
pub mod test_runner;
pub mod test_status;
pub mod windows_env;
pub use scheduler::*;
use zel_analysis::{ActionAnalysisMetadata, Artifact};
use zel_events::{Event, Reporter};
use zel_remote::spawn_runner::{ExecMode, RemoteSpawnRunner, SpawnRunner};
use zel_sandbox::{execute_spawn_local, Spawn, SpawnStatus};
use zel_vfs::typed_paths::ExecPath;
use zel_vfs::{FileSystem, PathFragment};

pub use action_cache::{
    ActionCacheEntry, ActionKeyParts, ActionKind, CompactPersistentActionCache, MustExecuteReason,
};
pub use digest::DigestFunction;

/// Plants the `$EXECROOT/_main` directory and workspace convenience symlinks
/// (`bazel-bin`, `bazel-out`, `bazel-testlogs`).
#[allow(clippy::too_many_arguments)]
pub fn plant_symlink_forest(
    fs: &dyn FileSystem,
    workspace_dir: &PathFragment,
    execroot: &PathFragment,
    bazel_out: &PathFragment,
    bazel_bin: &PathFragment,
    bazel_testlogs: &PathFragment,
    source_artifacts: &[Artifact],
    package_roots: &[PathFragment],
    product_name: &str,
) -> io::Result<()> {
    let prefix = format!("{product_name}-");
    fs.create_directory_and_parents(execroot)?;
    // `SymlinkForest`: one symlink per top-level workspace entry (so every source file is
    // visible in the execroot), `external/<repo>` links, and a real `bazel-out`.
    {
        let er = std::path::Path::new(execroot.path_string());
        let ws = std::path::Path::new(workspace_dir.path_string());
        if ws.is_dir() && er.is_absolute() {
            let ignored = layout::read_ignored_subdirectories(ws)?;
            if package_roots.len() > 1
                || package_roots
                    .first()
                    .is_some_and(|root| root != workspace_dir)
            {
                let roots: Vec<_> = package_roots
                    .iter()
                    .map(|root| std::path::PathBuf::from(root.path_string()))
                    .collect();
                let required_sources: Vec<_> = source_artifacts
                    .iter()
                    .filter(|artifact| artifact.is_source)
                    .map(|artifact| std::path::PathBuf::from(artifact.exec_path.path_string()))
                    .collect();
                layout::plant_multi_root_symlink_forest(
                    er,
                    &roots,
                    &prefix,
                    &ignored,
                    &required_sources,
                )?;
            } else {
                layout::plant_symlink_forest(er, ws, &prefix, &ignored)?;
            }
            if let Some(ob) = er.parent().and_then(|p| p.parent()) {
                layout::plant_external_repo_links(er, ob)?;
            }
        }
    }
    fs.create_directory_and_parents(bazel_out)?;
    fs.create_directory_and_parents(bazel_bin)?;
    fs.create_directory_and_parents(bazel_testlogs)?;

    stage_source_artifacts(fs, workspace_dir, execroot, source_artifacts, package_roots)
}

/// Stages source artifacts into the execroot if the symlink forest did not already link them
/// (single package root only). Safe to call repeatedly, e.g. once per analyzed top-level target.
pub fn stage_source_artifacts(
    fs: &dyn FileSystem,
    workspace_dir: &PathFragment,
    execroot: &PathFragment,
    source_artifacts: &[Artifact],
    package_roots: &[PathFragment],
) -> io::Result<()> {
    // Many actions share the same source inputs (toolchain files in particular: a repeat build of
    // a mid-sized Rust target lists ~800k of them for a few thousand distinct paths), so stage
    // each (exec path, workspace path) pair once.
    let mut seen: std::collections::HashSet<(&str, &str)> =
        std::collections::HashSet::with_capacity(source_artifacts.len().min(1 << 16));
    // Different artifacts can name the same file (a toolchain header reached through several
    // workspace-relative paths): each file is looked at once.
    let mut present: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    fn exists(
        fs: &dyn FileSystem,
        present: &mut std::collections::HashMap<String, bool>,
        path: &PathFragment,
    ) -> bool {
        *present
            .entry(path.path_string().to_string())
            .or_insert_with(|| fs.exists(path, true))
    }
    // Almost every file is staged already (the symlink forest links it): look at the exec paths
    // on several threads first, then go through the artifacts in order and stage what is missing.
    if package_roots.len() <= 1
        && package_roots
            .first()
            .is_none_or(|root| root == workspace_dir)
    {
        let mut distinct = std::collections::HashSet::new();
        let paths: Vec<PathFragment> = source_artifacts
            .iter()
            .filter(|art| art.is_source && distinct.insert(art.exec_path.path_string()))
            .map(|art| execroot.get_relative(&art.exec_path))
            .collect();
        const PARALLEL_FROM: usize = 2048;
        if paths.len() >= PARALLEL_FROM {
            let threads = std::thread::available_parallelism()
                .map_or(4, std::num::NonZero::get)
                .min(16);
            let chunk = paths.len().div_ceil(threads);
            std::thread::scope(|scope| {
                let handles: Vec<_> = paths
                    .chunks(chunk)
                    .map(|part| {
                        scope.spawn(move || {
                            part.iter()
                                .map(|path| fs.exists(path, true))
                                .collect::<Vec<bool>>()
                        })
                    })
                    .collect();
                for (part, handle) in paths.chunks(chunk).zip(handles) {
                    // A chunk that could not be looked at is looked at one by one below.
                    if let Ok(found) = handle.join() {
                        for (path, found) in part.iter().zip(found) {
                            present.insert(path.path_string().to_string(), found);
                        }
                    }
                }
            });
        }
    }
    for art in source_artifacts {
        if art.is_source
            && seen.insert((
                art.exec_path.path_string(),
                art.root_relative_path.path_string(),
            ))
        {
            let ws_file = workspace_dir.get_relative(&art.root_relative_path);
            let exec_file = execroot.get_relative(&art.exec_path);
            if package_roots.len() <= 1
                && package_roots
                    .first()
                    .is_none_or(|root| root == workspace_dir)
                && !exists(fs, &mut present, &exec_file)
                && exists(fs, &mut present, &ws_file)
            {
                if let Some(parent) = exec_file.parent_directory() {
                    fs.create_directory_and_parents(&parent)?;
                }
                if fs.create_symbolic_link(&exec_file, &ws_file).is_err() {
                    if let Ok(bytes) = fs.read_file(&ws_file) {
                        let _ = fs.write_file(&exec_file, &bytes);
                    }
                }
                // What exists stays (nothing is removed here), but a path found missing may exist
                // now: staging made parent directories and wrote through links.
                present.retain(|_, found| *found);
                present.insert(
                    exec_file.path_string().to_string(),
                    fs.exists(&exec_file, true),
                );
            }
        }
    }

    Ok(())
}

/// Why an action failed; formatted like Bazel's `ActionExecutionException` console output.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ActionFailure {
    /// `ERROR: ...` lines (without trailing newline) printed to the console.
    pub messages: Vec<String>,
    pub exit_code: i32,
    pub catastrophic: bool,
    /// Exec paths of generated inputs (or outputs) lost during execution.
    pub lost_inputs: Vec<String>,
}

/// Builder for execution configuration (`ExecutorBuilder.java`).
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct ExecutorBuilder {
    action_execution_salt: Option<String>,
}

impl ExecutorBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_action_execution_salt(
        &mut self,
        salt: impl Into<String>,
    ) -> Result<&mut Self, String> {
        if self.action_execution_salt.is_some() {
            return Err("actionExecutionSalt was already set".to_string());
        }
        self.action_execution_salt = Some(salt.into());
        Ok(self)
    }

    pub fn action_execution_salt(&self) -> &str {
        self.action_execution_salt.as_deref().unwrap_or("")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct ActionExecutionOutcome {
    pub cache_hit: bool,
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub failure: Option<ActionFailure>,
    pub wall_time_ms: u64,
    /// Name of the spawn runner that executed the action (`local`, `worker`, `darwin-sandbox`...).
    pub runner: Option<String>,
    /// Progress message of the spawn (`Executing genrule //:x`), for `INFO: From <progress>:`.
    pub progress: String,
    /// Status of the spawn that ran the action, if one ran (`SpawnResult.status`).
    pub spawn_status: Option<zel_util::spawn_status::SpawnFailureStatus>,
    /// Digest of the remote action of the spawn (`SpawnResult.getDigest`).
    pub spawn_digest: Option<(String, i64)>,
    /// Host that ran the spawn remotely (`SpawnResult.getExecutorHostName`).
    pub executor_hostname: Option<String>,
}

impl ActionExecutionOutcome {
    pub fn succeeded(&self) -> bool {
        self.failure.is_none()
    }
    fn ok(cache_hit: bool) -> Self {
        Self {
            cache_hit,
            exit_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            failure: None,
            wall_time_ms: 0,
            runner: None,
            progress: String::new(),
            spawn_status: None,
            spawn_digest: None,
            executor_hostname: None,
        }
    }
}

/// Dynamic-execution knobs (`DynamicExecutionOptions`).
#[derive(Debug, Clone)]
pub struct DynamicOptions {
    /// `--dynamic_local_execution_delay` (ms): how long the local branch is delayed after a
    /// remote cache hit was seen during this build.
    pub local_execution_delay_ms: u64,
    /// `--experimental_dynamic_ignore_local_signals`.
    pub ignore_local_signals: Vec<i32>,
    /// `--experimental_dynamic_cancel_remote_branch_on_local_win`.
    pub cancel_remote_branch_on_local_win: bool,
    /// `--experimental_local_lockfree_output`.
    pub local_lockfree_output: bool,
    /// `--debug_spawn_scheduler`.
    pub debug: bool,
    /// `--experimental_dynamic_exclude_tools`.
    pub exclude_tools: bool,
    /// `--experimental_dynamic_slow_remote_time` (ms): 0 disables.
    pub slow_remote_time_ms: u64,
    /// `--experimental_dynamic_local_load_factor`.
    pub local_load_factor: f64,
    /// `--jobs`, the permit count of the local-branch scheduler when the load factor is 0.
    pub jobs: usize,
    /// CPUs available for local execution (`--local_resources=cpu=`), the permit count when
    /// the load factor is positive.
    pub num_cpus: usize,
    /// The local-branch scheduler, created on first use from the fields above.
    pub scheduler: Arc<std::sync::OnceLock<dynamic_scheduler::LocalJobScheduler>>,
}

impl DynamicOptions {
    fn local_scheduler(&self) -> &dynamic_scheduler::LocalJobScheduler {
        self.scheduler.get_or_init(|| {
            dynamic_scheduler::LocalJobScheduler::new(
                self.num_cpus,
                self.jobs,
                self.local_load_factor,
                std::time::Duration::from_millis(self.slow_remote_time_ms),
            )
        })
    }
}

impl Default for DynamicOptions {
    fn default() -> Self {
        Self {
            local_execution_delay_ms: 1000,
            ignore_local_signals: Vec::new(),
            cancel_remote_branch_on_local_win: true,
            local_lockfree_output: false,
            debug: false,
            exclude_tools: true,
            slow_remote_time_ms: 0,
            local_load_factor: 0.0,
            jobs: usize::MAX / 4,
            num_cpus: usize::MAX / 4,
            scheduler: Default::default(),
        }
    }
}

/// The execution-side runtime of a command: spawn strategy registry, the sandbox / worker
/// runners, the local `ResourceManager`, the remote cache / executor client and sandbox settings
/// (`SandboxModule`, `WorkerModule`, `RemoteModule`, `DynamicExecutionModule`, `LocalSpawnRunner`).
pub struct ExecRuntime {
    pub registry: strategy::SpawnStrategyRegistry,
    pub sandbox_runners: Vec<zel_sandbox::sandbox::SandboxRunner>,
    pub worker: Option<zel_sandbox::worker::WorkerSpawnRunner>,
    pub resources: resources::ResourceManager,
    pub sandbox_debug: bool,
    pub kill_delay: Option<std::time::Duration>,
    /// Remote cache / executor client (`--remote_cache`, `--remote_executor`, `--disk_cache`).
    pub remote: Option<Arc<RemoteSpawnRunner>>,
    pub dynamic: DynamicOptions,
    /// Set once a remote branch produced a cache hit: delays the local branch of later spawns.
    pub delay_local: AtomicBool,
    /// `--allowed_local_actions_regex`: only mnemonics matching it may run with the standalone
    /// (`local`) strategy.
    pub allowed_local_actions_regex: Option<String>,
    /// Deferred `--remote_cache`/`--remote_executor` connection failure of *this* command: reported by its first
    /// spawn (per runtime, not process-global, so concurrent commands never see each other's error).
    pub remote_setup_error: Option<String>,
}

impl std::fmt::Debug for ExecRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ExecRuntime {{ default_strategies: {:?} }}",
            self.registry.default_strategies()
        )
    }
}

/// Race statistics of dynamically executed spawns (`DynamicExecutionFinishedEvent`), keyed by
/// `(mnemonic, local runner, remote runner)`, valued `(local wins, remote wins)`.
static DYNAMIC_RACES: Mutex<BTreeMap<RaceKey, (i32, i32)>> = Mutex::new(BTreeMap::new());

/// `(mnemonic, local runner, remote runner)`.
pub type RaceKey = (String, String, String);

/// Drains the race statistics recorded since the last call
/// (`BuildMetrics.DynamicExecutionMetrics.race_statistics`).
pub fn take_dynamic_race_stats() -> Vec<(RaceKey, (i32, i32))> {
    std::mem::take(&mut *DYNAMIC_RACES.lock().unwrap())
        .into_iter()
        .collect()
}

fn record_dynamic_race(mnemonic: &str, local: &str, remote: &str, winner: Branch) {
    let mut m = DYNAMIC_RACES.lock().unwrap();
    let e = m
        .entry((mnemonic.into(), local.into(), remote.into()))
        .or_default();
    match winner {
        Branch::Local => e.0 += 1,
        Branch::Remote => e.1 += 1,
    }
}

/// Which branch of a dynamic execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Branch {
    Local,
    Remote,
}

/// Shared state of one dynamically executed spawn (`strategyThatCancelled` and the two branch
/// futures in `DynamicSpawnStrategy`).
struct Race {
    winner: Mutex<Option<Branch>>,
    local_cancel: zel_sandbox::process_wrapper::CancelFlag,
    outer_cancel: Option<zel_sandbox::process_wrapper::CancelFlag>,
    remote_cancelled: zel_sandbox::process_wrapper::CancelFlag,
    local_done: (Mutex<bool>, Condvar),
    outcome: Mutex<RaceOutcome>,
    changed: Condvar,
    ignore_local_signals: Vec<i32>,
    cancel_remote_on_local_win: bool,
}

#[derive(Default)]
struct RaceOutcome {
    result: Option<(Branch, io::Result<zel_sandbox::SpawnResult>)>,
    finished: usize,
    remote_publishing: bool,
}

impl Race {
    fn is_outer_cancelled(&self) -> bool {
        self.outer_cancel
            .as_ref()
            .is_some_and(zel_sandbox::process_wrapper::CancelFlag::is_cancelled)
    }

    fn cancel_all(&self) {
        self.local_cancel.cancel();
        self.remote_cancelled.cancel();
        self.local_done.1.notify_all();
        self.changed.notify_all();
    }

    fn is_cancelled(&self, b: Branch) -> bool {
        if self.is_outer_cancelled() {
            self.cancel_all();
            return true;
        }
        match b {
            Branch::Local => self.local_cancel.is_cancelled(),
            Branch::Remote => self.remote_cancelled.is_cancelled(),
        }
    }

    /// `DynamicSpawnStrategy.stopBranch` (preceded by `maybeIgnoreFailure`): the first branch to
    /// get here wins and cancels the other; the loser must not publish any output.
    fn lock_with_outer(
        &self,
        b: Branch,
        exit_code: i32,
        outer_lock: Option<&(dyn Fn(i32) -> bool + Send + Sync)>,
        from_deliver: bool,
    ) -> bool {
        // A local branch killed by an ignorable signal cancels itself in favor of remote.
        if b == Branch::Local
            && exit_code != 0
            && self.ignore_local_signals.contains(&(exit_code - 128))
        {
            return false;
        }
        if self.is_cancelled(b) {
            return false;
        }
        let first_claim = {
            let mut w = self.winner.lock().unwrap();
            match *w {
                Some(m) if m != b => return false,
                Some(_) => false,
                None => {
                    *w = Some(b);
                    true
                }
            }
        };
        if first_claim {
            match b {
                Branch::Remote => {
                    // `otherBranch.cancel()` + `otherBranch.getDoneSemaphore().acquire()`,
                    // aborting if outer cancellation arrives while waiting.
                    self.local_cancel.cancel();
                    let (m, cv) = &self.local_done;
                    let mut done = m.lock().unwrap();
                    while !*done && !self.is_cancelled(Branch::Remote) {
                        done = cv.wait(done).unwrap();
                    }
                    if self.is_cancelled(Branch::Remote) {
                        return false;
                    }
                }
                Branch::Local => {
                    if self.cancel_remote_on_local_win {
                        // `Branch.cancel()`: the flag aborts the remote branch's in-flight RPCs and
                        // stops it from publishing outputs.
                        self.remote_cancelled.cancel();
                    }
                }
            }
            if let Some(f) = outer_lock {
                if !f(exit_code) {
                    return false;
                }
            }
        }
        if b == Branch::Remote {
            let mut o = self.outcome.lock().unwrap();
            if self.is_cancelled(Branch::Remote) {
                return false;
            }
            if !from_deliver {
                o.remote_publishing = true;
            }
        }
        !self.is_cancelled(b)
    }

    fn deliver(&self, b: Branch, r: io::Result<zel_sandbox::SpawnResult>) {
        let keep = match &r {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => false,
            Ok(res) => self.lock_with_outer(b, res.exit_code, None, true),
            Err(_) => self.lock_with_outer(b, 1, None, true),
        };
        let mut o = self.outcome.lock().unwrap();
        if b == Branch::Remote {
            o.remote_publishing = false;
        }
        o.finished += 1;
        if keep && o.result.is_none() {
            o.result = Some((b, r));
        }
        self.changed.notify_all();
    }

    fn local_finished(&self) {
        let (m, cv) = &self.local_done;
        *m.lock().unwrap() = true;
        cv.notify_all();
    }
}

/// Adapter so the remote runner can fall back to / wrap a local strategy of this runtime.
struct LocalKindRunner<'a> {
    rt: &'a ExecRuntime,
    kind: strategy::StrategyKind,
    hooks: zel_sandbox::ExecHooks,
}

impl SpawnRunner for LocalKindRunner<'_> {
    fn name(&self) -> &str {
        self.kind.name()
    }
    fn can_exec(&self, spawn: &Spawn) -> bool {
        self.rt.registry.can_exec(self.kind, spawn)
    }
    fn exec(
        &self,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
    ) -> io::Result<zel_sandbox::SpawnResult> {
        match self
            .rt
            .run_local_kind(self.kind, spawn, execroot, fs, &self.hooks)
        {
            Ok(r) => r,
            Err(m) => Err(io::Error::other(m)),
        }
    }
}

/// `DynamicSpawnStrategy.getSpawnNotExecutableReason`.
fn spawn_not_executable_reason(spawn: &Spawn) -> String {
    let can_local = !spawn.execution_info.contains_key("no-local");
    let can_remote = zel_remote::spawn_runner::may_be_executed_remotely(spawn);
    let mut msg = String::new();
    if !can_local && !can_remote {
        msg.push_str("Neither local nor remote execution allowed for action ");
    } else if !can_remote {
        msg.push_str(
            "No usable dynamic_local_strategy found (and remote execution disabled) for action ",
        );
    } else if !can_local {
        msg.push_str(
            "No usable dynamic_remote_strategy found (and local execution disabled) for action ",
        );
    } else {
        msg.push_str(
            "No usable dynamic_local_strategy or dynamic_remote_strategy found for action ",
        );
    }
    msg.push_str(&spawn.mnemonic);
    msg.push_str(". ");
    msg
}

impl ExecRuntime {
    fn sandbox_runner(
        &self,
        kind: zel_sandbox::sandbox::SandboxKind,
    ) -> Option<&zel_sandbox::sandbox::SandboxRunner> {
        self.sandbox_runners.iter().find(|r| r.kind == kind)
    }

    /// Runs `spawn` with the local (non-remote) strategy `kind`. `Err` means the strategy is not
    /// available in this runtime.
    /// Whether local CPU / RAM slots are taken when a spawn really runs locally, after the cache
    /// lookup, instead of before the spawn is handed to its runner (`LocalSpawnRunner.exec`
    /// acquires its resources; a cache hit never does).
    fn acquires_resources_when_running_locally(&self) -> bool {
        self.remote.as_ref().is_some_and(|r| r.has_cache())
    }

    /// The slots a spawn declared (`Spawn::local_resources`). The spawn may run remotely, where
    /// local capacity is irrelevant: a request that cannot be granted is not an error here.
    fn acquire_for_spawn(&self, spawn: &Spawn) -> Option<resources::ResourceHandle<'_>> {
        if spawn.local_resources.0.is_empty() {
            return None;
        }
        let rs = resources::ResourceSet::from_map(&spawn.local_resources.0);
        self.resources.acquire(&rs).ok()
    }

    fn run_local_kind(
        &self,
        kind: strategy::StrategyKind,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        hooks: &zel_sandbox::ExecHooks,
    ) -> Result<io::Result<zel_sandbox::SpawnResult>, String> {
        let _held = if hooks.lazy_local_resources {
            self.acquire_for_spawn(spawn)
        } else {
            None
        };
        // Only local execution needs the Windows Bash path; remote spawns keep `/bin/bash`.
        if cfg!(windows) {
            let mut local = spawn.clone();
            let client_env = local.client_env.clone().unwrap_or_default();
            windows_env::resolve_posix_shell_argv0(&mut local.argv, &client_env);
            return self.run_local_kind_inner(kind, &local, execroot, fs, hooks);
        }
        self.run_local_kind_inner(kind, spawn, execroot, fs, hooks)
    }

    fn run_local_kind_inner(
        &self,
        kind: strategy::StrategyKind,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        hooks: &zel_sandbox::ExecHooks,
    ) -> Result<io::Result<zel_sandbox::SpawnResult>, String> {
        Ok(match kind {
            strategy::StrategyKind::Standalone => {
                // `LocalSpawnRunner`: `--allowed_local_actions_regex` (`RegexPatternOption.matcher()`).
                if let Some(pat) = &self.allowed_local_actions_regex {
                    let allowed = zel_util::java_regex::Regex::new(pat)
                        .map(|r| r.full_match(&spawn.mnemonic))
                        .unwrap_or(true);
                    if !allowed {
                        let msg = format!(
                            "Action type {} is not allowed to run locally due to regex filter: {pat}",
                            spawn.mnemonic
                        );
                        return Ok(Ok(zel_sandbox::SpawnResult {
                            status: SpawnStatus::ExecutionDenied,
                            exit_code: -1,
                            stdout: Vec::new(),
                            stderr: format!("{msg}\n").into_bytes(),
                            wall_time_ms: 0,
                            runner_name: "local".into(),
                            failure_message: Some(msg),
                            ..Default::default()
                        }));
                    }
                }
                let mut r = zel_sandbox::execute_spawn_local_with(spawn, execroot, fs, hooks);
                if let Ok(r) = &mut r {
                    r.runner_name = "local".into();
                }
                r
            }
            strategy::StrategyKind::DarwinSandbox => {
                match self.sandbox_runner(zel_sandbox::sandbox::SandboxKind::Darwin) {
                    Some(r) => r.exec_with(spawn, hooks),
                    None => return Err("darwin-sandbox is not available".into()),
                }
            }
            strategy::StrategyKind::LinuxSandbox => {
                match self.sandbox_runner(zel_sandbox::sandbox::SandboxKind::Linux) {
                    Some(r) => r.exec_with(spawn, hooks),
                    None => return Err("linux-sandbox is not available".into()),
                }
            }
            strategy::StrategyKind::WindowsSandbox => {
                match self.sandbox_runner(zel_sandbox::sandbox::SandboxKind::Windows) {
                    Some(r) => r.exec_with(spawn, hooks),
                    None => return Err("windows-sandbox is not available".into()),
                }
            }
            strategy::StrategyKind::Docker => {
                match self.sandbox_runner(zel_sandbox::sandbox::SandboxKind::Docker) {
                    Some(r) => r.exec_with(spawn, hooks),
                    None => return Err("docker is not available".into()),
                }
            }
            strategy::StrategyKind::ProcessWrapperSandbox => {
                match self.sandbox_runner(zel_sandbox::sandbox::SandboxKind::ProcessWrapper) {
                    Some(r) => r.exec_with(spawn, hooks),
                    None => return Err("processwrapper-sandbox is not available".into()),
                }
            }
            strategy::StrategyKind::Worker => match &self.worker {
                Some(w) => w.exec_with(spawn, hooks),
                None => return Err("worker strategy is not available".into()),
            },
            k => {
                return Err(format!(
                    "strategy {} cannot execute spawns in this build",
                    k.name()
                ))
            }
        })
    }

    /// Runs `spawn` with `kind`, going through the remote cache like `AbstractSpawnStrategy` does
    /// with the `SpawnCache` context (lookup, local run on a miss, upload).
    fn run_strategy(
        &self,
        kind: strategy::StrategyKind,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        hooks: &zel_sandbox::ExecHooks,
    ) -> Result<io::Result<zel_sandbox::SpawnResult>, String> {
        match kind {
            strategy::StrategyKind::Remote => {
                let Some(remote) = &self.remote else {
                    return Err("remote strategy is not available".into());
                };
                let allow_local = hooks.lock_outputs.is_none();
                let fallback = LocalKindRunner {
                    rt: self,
                    kind: self.registry.remote_local_fallback(),
                    hooks: if allow_local {
                        hooks.clone()
                    } else {
                        Default::default()
                    },
                };
                let mode = ExecMode {
                    allow_remote_exec: true,
                    fallback: Some(&fallback),
                    allow_local,
                    hooks: hooks.clone(),
                };
                Ok(remote.exec_ext(spawn, execroot, fs, &mode))
            }
            strategy::StrategyKind::Dynamic => Err("dynamic cannot be nested".into()),
            k => match &self.remote {
                Some(remote) if remote.has_cache() => {
                    let local = LocalKindRunner {
                        rt: self,
                        kind: k,
                        hooks: hooks.clone(),
                    };
                    let mode = ExecMode {
                        allow_remote_exec: false,
                        fallback: Some(&local),
                        allow_local: true,
                        hooks: hooks.clone(),
                    };
                    Ok(remote.exec_ext(spawn, execroot, fs, &mode).map(|mut r| {
                        if r.runner_name == "remote-cache" {
                            r.runner_name = k.name().into();
                        }
                        r
                    }))
                }
                _ => self.run_local_kind(k, spawn, execroot, fs, hooks),
            },
        }
    }

    /// Resolves the strategy for `spawn` and runs it. `Err` carries the resolver's message.
    pub fn execute(
        self: &Arc<Self>,
        spawn: &Spawn,
        description: &str,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        reporter: &Reporter,
    ) -> Result<io::Result<zel_sandbox::SpawnResult>, String> {
        self.execute_opt(
            spawn,
            Some(description),
            Some(description),
            execroot,
            fs,
            reporter,
        )
    }

    pub fn execute_opt(
        self: &Arc<Self>,
        spawn: &Spawn,
        strategy_description: Option<&str>,
        progress_event: Option<&str>,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        reporter: &Reporter,
    ) -> Result<io::Result<zel_sandbox::SpawnResult>, String> {
        self.execute_opt_with_hooks(
            spawn,
            strategy_description,
            progress_event,
            execroot,
            fs,
            reporter,
            &Default::default(),
        )
    }

    pub fn execute_with_hooks(
        self: &Arc<Self>,
        spawn: &Spawn,
        description: &str,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        reporter: &Reporter,
        hooks: &zel_sandbox::ExecHooks,
    ) -> Result<io::Result<zel_sandbox::SpawnResult>, String> {
        self.execute_opt_with_hooks(
            spawn,
            Some(description),
            Some(description),
            execroot,
            fs,
            reporter,
            hooks,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_opt_with_hooks(
        self: &Arc<Self>,
        spawn: &Spawn,
        strategy_description: Option<&str>,
        progress_event: Option<&str>,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        reporter: &Reporter,
        hooks: &zel_sandbox::ExecHooks,
    ) -> Result<io::Result<zel_sandbox::SpawnResult>, String> {
        if self.remote.is_none() {
            if let Some(e) = self.remote_setup_error.clone() {
                return Err(format!(
                    "Failed to query remote execution capabilities: {e}"
                ));
            }
        }
        let (mut strategies, resolved_progress) =
            self.registry.resolve_opt(spawn, strategy_description)?;
        let progress = resolved_progress.or_else(|| {
            progress_event
                .filter(|p| !p.is_empty())
                .map(std::string::ToString::to_string)
        });
        if let Some(p) = progress {
            reporter.handle(Event::progress(p));
        }
        let chosen = strategies.remove(0);
        if let Some(id) = spawn.outputs.first() {
            reporter.action_phase(
                id.path_string(),
                zel_events::SpawnPhase::Running,
                chosen.name(),
            );
        }
        if chosen == strategy::StrategyKind::Dynamic {
            return self.exec_dynamic_with_hooks(spawn, execroot, fs, hooks);
        }
        self.run_strategy(chosen, spawn, execroot, fs, hooks)
    }

    /// `DynamicSpawnStrategy.exec`: runs the local and the remote strategy of the spawn in
    /// parallel; the first branch to finish publishes its outputs and cancels the other.
    fn exec_dynamic_with_hooks(
        self: &Arc<Self>,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        outer_hooks: &zel_sandbox::ExecHooks,
    ) -> Result<io::Result<zel_sandbox::SpawnResult>, String> {
        if outer_hooks.is_cancelled() {
            return Ok(Err(zel_sandbox::cancelled_error()));
        }
        let local = self.registry.dynamic_can_exec_local(spawn);
        let remote = if self.remote.as_ref().is_some_and(|r| r.is_scrubbed(spawn)) {
            None
        } else {
            self.registry.dynamic_can_exec_remote(spawn)
        };
        let (local, remote) = match (local, remote) {
            (None, None) => {
                return Err(format!(
                    "Spawn is not executable in local: {}",
                    spawn_not_executable_reason(spawn)
                ));
            }
            // `maybeExecuteNonDynamically`.
            (None, Some(r)) => return self.run_strategy(r, spawn, execroot, fs, outer_hooks),
            (Some(l), None) => return self.run_strategy(l, spawn, execroot, fs, outer_hooks),
            // `--experimental_dynamic_exclude_tools`: spawns built for a tool run remotely only
            // (`maybeExecuteNonDynamically`).
            (Some(_), Some(r)) if self.dynamic.exclude_tools && spawn.owner_is_tool => {
                return self.run_strategy(r, spawn, execroot, fs, outer_hooks)
            }
            (Some(l), Some(r)) => (l, r),
        };
        // Both branches race: the slots are held for the whole race, as before. A spawn that
        // runs one branch only (above) takes them when that branch runs locally.
        let mut raced_hooks = outer_hooks.clone();
        let _held = if std::mem::take(&mut raced_hooks.lazy_local_resources) {
            self.acquire_for_spawn(spawn)
        } else {
            None
        };
        let outer_hooks = &raced_hooks;
        let race = Arc::new(Race {
            winner: Mutex::new(None),
            local_cancel: Default::default(),
            outer_cancel: outer_hooks.cancel.clone(),
            remote_cancelled: Default::default(),
            local_done: (Mutex::new(false), Condvar::new()),
            outcome: Mutex::new(RaceOutcome::default()),
            changed: Condvar::new(),
            ignore_local_signals: self.dynamic.ignore_local_signals.clone(),
            cancel_remote_on_local_win: self.dynamic.cancel_remote_branch_on_local_win,
        });
        let local_lockfree =
            self.dynamic.local_lockfree_output || outer_hooks.local_lockfree_output;
        let hooks_for = |b: Branch| {
            let race_lock = race.clone();
            let outer_lock = outer_hooks.lock_outputs.clone();
            let stream_out = if b == Branch::Local {
                outer_hooks.stream_out.as_ref().map(|cb| {
                    let cb = cb.clone();
                    let race_stream = race.clone();
                    let wrapped: zel_sandbox::StreamOutHook = Arc::new(move |chunk: &[u8]| {
                        if !race_stream.is_cancelled(Branch::Local) {
                            cb(chunk);
                        }
                    });
                    wrapped
                })
            } else {
                None
            };
            zel_sandbox::ExecHooks {
                cancel: Some(match b {
                    Branch::Local => race.local_cancel.clone(),
                    Branch::Remote => race.remote_cancelled.clone(),
                }),
                lock_outputs: Some(Arc::new(move |code| {
                    race_lock.lock_with_outer(b, code, outer_lock.as_deref(), false)
                })),
                runfiles_updater: outer_hooks.runfiles_updater.clone(),
                local_lockfree_output: b == Branch::Local && local_lockfree,
                stream_out,
                lazy_local_resources: false,
            }
        };
        // Remote branch: detached; cancelling it aborts its in-flight RPCs.
        {
            let rt = self.clone();
            let race = race.clone();
            let spawn = spawn.clone();
            let execroot = execroot.clone();
            let hooks = hooks_for(Branch::Remote);
            // The detached thread outlives the borrowed `fs`; it gets an equivalent on-disk file
            // system with the caller's digest function (not the default one).
            let fs = zel_vfs::LocalFileSystem::new(fs.digest_hash_function());
            std::thread::spawn(move || {
                let r = match rt.run_strategy(remote, &spawn, &execroot, &fs, &hooks) {
                    Ok(r) => r,
                    Err(m) => Err(io::Error::other(m)),
                };
                if matches!(&r, Ok(res) if res.runner_name.contains("cache hit")) {
                    rt.delay_local.store(true, Ordering::SeqCst);
                }
                race.deliver(Branch::Remote, r);
            });
        }
        // The permit of the local branch is held until the whole spawn is done
        // (`DynamicSpawnStrategy.exec`'s `finally` releases it).
        let local_permit: Mutex<Option<dynamic_scheduler::LocalPermit<'_>>> = Mutex::new(None);
        let permit_slot = &local_permit;
        let result = std::thread::scope(|scope| {
            let scope_done = Arc::new(AtomicBool::new(false));
            if let Some(outer_c) = outer_hooks.cancel.clone() {
                let race_watch = race.clone();
                let done_watch = scope_done.clone();
                scope.spawn(move || {
                    let mut guard = race_watch.outcome.lock().unwrap();
                    while !done_watch.load(Ordering::SeqCst)
                        && guard.result.is_none()
                        && guard.finished < 2
                    {
                        if outer_c.is_cancelled() {
                            drop(guard);
                            race_watch.cancel_all();
                            break;
                        }
                        let (next_guard, _) = race_watch
                            .changed
                            .wait_timeout(guard, std::time::Duration::from_millis(5))
                            .unwrap();
                        guard = next_guard;
                    }
                });
            }
            let hooks = hooks_for(Branch::Local);
            let race2 = race.clone();
            scope.spawn(move || {
                // `tryScheduleLocalJob`: the local branch waits for a scheduler permit first.
                let Some(permit) = self
                    .dynamic
                    .local_scheduler()
                    .acquire(&|| race2.is_cancelled(Branch::Local))
                else {
                    race2.local_finished();
                    race2.deliver(Branch::Local, Err(zel_sandbox::cancelled_error()));
                    return;
                };
                *permit_slot.lock().unwrap() = Some(permit);
                let delay = self
                    .delay_local
                    .load(Ordering::SeqCst)
                    .then_some(self.dynamic.local_execution_delay_ms);
                let r = (|| {
                    if let Some(ms) = delay {
                        let until =
                            std::time::Instant::now() + std::time::Duration::from_millis(ms);
                        while std::time::Instant::now() < until {
                            if race2.is_cancelled(Branch::Local) {
                                return Err(zel_sandbox::cancelled_error());
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                    }
                    if race2.is_cancelled(Branch::Local) {
                        return Err(zel_sandbox::cancelled_error());
                    }
                    // `LocalBranch`: the speculative local branch never consults or populates
                    // the caches; only the remote branch does.
                    match self.run_local_kind(local, spawn, execroot, fs, &hooks) {
                        Ok(r) => r,
                        Err(m) => Err(io::Error::other(m)),
                    }
                })();
                // The local branch is "done" once it stopped touching the exec root.
                race2.local_finished();
                race2.deliver(Branch::Local, r);
            });
            let mut o = race.outcome.lock().unwrap();
            while o.result.is_none()
                && o.finished < 2
                && (!outer_hooks.is_cancelled() || o.remote_publishing)
            {
                o = race.changed.wait(o).unwrap();
            }
            if outer_hooks.is_cancelled() {
                drop(o);
                race.cancel_all();
                let mut o = race.outcome.lock().unwrap();
                while o.remote_publishing {
                    o = race.changed.wait(o).unwrap();
                }
                drop(o);
                scope_done.store(true, Ordering::SeqCst);
                race.changed.notify_all();
                return Ok(Err(zel_sandbox::cancelled_error()));
            }
            let res = match o.result.take() {
                Some((winner, r)) => {
                    record_dynamic_race(&spawn.mnemonic, local.name(), remote.name(), winner);
                    Ok(r)
                }
                None => Err(format!("Neither branch of {} completed.", spawn.mnemonic)),
            };
            drop(o);
            scope_done.store(true, Ordering::SeqCst);
            race.changed.notify_all();
            res
        });
        drop(local_permit.lock().unwrap().take());
        result
    }

    /// Downloads the outputs known only by digest (`--remote_download_outputs`) for the given
    /// exec-root-relative paths.
    pub fn materialize_remote_outputs(
        &self,
        paths: &[String],
        execroot: &str,
    ) -> Result<usize, String> {
        match &self.remote {
            Some(r) => r.materialize(paths, std::path::Path::new(execroot)),
            None => Ok(0),
        }
    }

    /// End-of-build cleanup (`SandboxModule.afterCommand`, `--worker_quit_after_build`).
    pub fn after_command(&self, quit_workers: bool) {
        // Asynchronous sandbox deletions may still be running: ramp the pool up to the configured
        // number of idle threads so the backlog drains quickly.
        if let Some(n) = self
            .sandbox_runners
            .iter()
            .map(zel_sandbox::sandbox::SandboxRunner::async_tree_delete_idle_threads)
            .max()
        {
            zel_sandbox::tree_deleter::ramp_up_after_command(n);
        }
        if !self.sandbox_debug {
            for r in &self.sandbox_runners {
                let _ = r.cleanup_sandbox_base();
            }
        }
        if quit_workers {
            if let Some(w) = &self.worker {
                w.pool.shutdown();
            }
        }
        if let Some(r) = &self.remote {
            r.close();
        }
    }
}

/// Knobs for action execution (`--subcommands`, `--verbose_failures`, ...).
#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    pub announce_subcommands: bool,
    /// Configuration checksum (`BuildOptions.checksum()`) by output directory name
    /// (`bazel-out/<mnemonic>/...`), used by `--subcommands`/`--verbose_failures` output.
    pub config_checksums: SharedMap<String>,
    pub verbose_failures: bool,
    pub workspace_dir: Option<PathFragment>,
    /// Strategy registry / runners / resources; `None` runs every spawn through the local
    /// (standalone) runner with no resource limits.
    pub runtime: Option<std::sync::Arc<ExecRuntime>>,
    pub digest: DigestFunction,
    /// `--check_up_to_date`: never execute; an action that would have to run fails the build
    /// (`ActionCacheChecker.isActionExecutionProhibited`).
    pub check_up_to_date: bool,
    /// The client environment of the command (`CommandEnvironment.getClientEnv`): the source of
    /// inherited action variables (`--action_env=NAME`, `env_inherit`, ...), whose values are
    /// part of the action cache key.
    pub client_env: BTreeMap<String, String>,
    /// `--explain=<file>`: record execution explanations to a file.
    pub explain: Option<std::path::PathBuf>,
    /// `--output_filter=<regex>`: filter action output to targets matching pattern.
    pub output_filter: Option<String>,
    /// Pre-compiled / lazily cached `--output_filter` shared across actions in a build.
    pub compiled_output_filter: CompiledOutputFilter,
    pub bust_action_caches: Option<String>,
    /// `--experimental_remote_include_extraction_size_threshold`: files larger than this many bytes
    /// are include-scanned with `grep-includes` (0 = all files).
    pub include_extraction_threshold: Option<u64>,
    pub materialize_param_files: bool,
    pub expand_param_files: bool,
    pub rewind_lost_inputs: bool,
    pub experimental_check_rewound_action_outputs: bool,
    pub experimental_max_repeated_lost_inputs: usize,
    pub experimental_precise_rewinding: bool,
    pub cache_computed_file_digests: usize,
    pub experimental_cpu_load_scheduling: bool,
    pub experimental_memory_load_scheduling: bool,
    pub allowed_strategies_by_exec_platform: Vec<(String, Vec<String>)>,
    pub experimental_async_execution: bool,
    pub async_execution_max_concurrent_actions: usize,
    pub hide_aspect_results: Vec<String>,
    pub experimental_use_validation_aspect: bool,
    /// `--experimental_writable_outputs` (default `false`): output files/trees use `0755` when true, `0555` when false.
    pub writable_outputs: bool,
    /// `--experimental_output_paths` (`CoreOptions.outputPathsMode`).
    pub output_paths_mode: zel_sandbox::path_mappers::OutputPathsMode,
    /// Pre-configured tool runfiles trees, keyed by tool executable exec path.
    pub tool_runfiles: SharedMap<ToolRunfilesSpec>,
    /// Salt mixed into action cache keys (`ExecutorBuilder.setActionExecutionSalt`).
    pub action_execution_salt: String,
    /// Per-build source / non-derived input metadata cache (`SingleBuildFileCache`).
    pub file_cache: Option<Arc<file_cache::SingleBuildFileCache<'static>>>,
    /// Per-build digests of generated artifacts (`ActionOutputMetadataStore`); `None` disables
    /// memoization.
    pub output_metadata: Option<Arc<artifact_metadata::ArtifactMetadataStore>>,
}

/// Shared compiled `--output_filter` cache (`OutputFilter.RegexOutputFilter`).
///
/// Compiles the Java regex pattern once per build / `ExecOptions` (and shares it across clones via
/// `Arc`) rather than recompiling on every non-`TestRunner` action.
#[derive(Debug, Clone, Default)]
pub struct CompiledOutputFilter(
    Arc<std::sync::OnceLock<(String, Option<zel_events::OutputFilter>)>>,
);

impl CompiledOutputFilter {
    /// Eagerly compiles `pattern` once for reuse across all actions in an execution phase.
    pub fn from_pattern(pattern: &str) -> Self {
        let lock = std::sync::OnceLock::new();
        let _ = lock.set((
            pattern.to_string(),
            zel_events::OutputFilter::from_regex(pattern).ok(),
        ));
        Self(Arc::new(lock))
    }

    /// Evaluates `tag` against `pattern`, compiling `pattern` at most once when `pattern`
    /// matches the cached pattern string.
    pub fn show_output(&self, pattern: &str, tag: &str) -> bool {
        let (cached_pat, compiled) = self.0.get_or_init(|| {
            (
                pattern.to_string(),
                zel_events::OutputFilter::from_regex(pattern).ok(),
            )
        });
        if cached_pat == pattern {
            match compiled {
                Some(of) => of.show_output(tag),
                None => tag.contains(pattern),
            }
        } else {
            match zel_events::OutputFilter::from_regex(pattern) {
                Ok(of) => of.show_output(tag),
                Err(_) => tag.contains(pattern),
            }
        }
    }

    /// Returns `true` once the underlying pattern cache has been populated.
    pub fn is_compiled(&self) -> bool {
        self.0.get().is_some()
    }
}

/// A string-keyed map that can grow while actions already run against it (clones share the
/// storage). Under Skymeld the per-target execution settings (configuration checksums, tool
/// runfiles) are registered as each top-level target finishes analysis, before its actions are
/// submitted.
#[derive(Debug)]
pub struct SharedMap<V>(
    Arc<std::sync::RwLock<BTreeMap<String, V>>>,
    Arc<std::sync::atomic::AtomicU64>,
);

impl<V> Clone for SharedMap<V> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0), Arc::clone(&self.1))
    }
}

impl<V> Default for SharedMap<V> {
    fn default() -> Self {
        Self(Arc::default(), Arc::default())
    }
}

impl<V> From<BTreeMap<String, V>> for SharedMap<V> {
    fn from(map: BTreeMap<String, V>) -> Self {
        Self(Arc::new(std::sync::RwLock::new(map)), Arc::default())
    }
}

impl<V> FromIterator<(String, V)> for SharedMap<V> {
    fn from_iter<I: IntoIterator<Item = (String, V)>>(iter: I) -> Self {
        Self::from(iter.into_iter().collect::<BTreeMap<_, _>>())
    }
}

impl<V: Clone> SharedMap<V> {
    pub fn get(&self, key: &str) -> Option<V> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    /// Bumped by every `insert` and `update`, so a memo derived from entries can tell they changed.
    pub fn generation(&self) -> u64 {
        self.1.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn insert(&self, key: String, value: V) {
        let mut map = self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert(key, value);
        // Bump after the change, still under the write lock: a reader that sees the old
        // generation can only read the old state, and one that sees the new one blocks until
        // this lock is released.
        self.1.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Edits the entry for `key` in place, if present.
    pub fn update(&self, key: &str, f: impl FnOnce(&mut V)) {
        let mut map = self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(v) = map.get_mut(key) {
            f(v);
        }
        self.1.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    pub fn len(&self) -> usize {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Clone, Default)]
pub struct ToolRunfilesSpec {
    pub workspace_name: String,
    pub entries: BTreeMap<String, String>,
    pub repo_mapping: Vec<(String, String, String)>,
    pub enable_runfiles: bool,
    pub legacy_external_runfiles: bool,
    pub unresolved_symlink_paths: std::collections::BTreeSet<String>,
}

/// Resolves the environment of a spawn: fixed values, then the inherited variables present in
/// the client environment, minus the explicitly unset ones (`ActionEnvironment.resolve`).
/// On Windows, variable names (`PATH`/`Path`, `SystemRoot`, `COMSPEC`, `PATHEXT`, ...) are
/// merged, inherited, and unset case-insensitively.
pub fn resolve_spawn_env(
    fixed: &BTreeMap<String, String>,
    inherited: &std::collections::BTreeSet<String>,
    unset: &std::collections::BTreeSet<String>,
    client_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    windows_env::resolve_spawn_env_for_os(fixed, inherited, unset, client_env, cfg!(windows))
}

/// `ShellEscaper.escape`: safe characters are ASCII alphanumerics and `@%-_+:,./`; `~` is safe
/// except as the first character. `=` is not safe.
fn shell_quote(s: &str) -> String {
    zel_util::shell_escaper::escape_string(s)
}

/// Locates `name = "<target>"` in the package's BUILD file and returns Bazel's
/// `path:line:col` location (col of the `(` that opens the rule call).
pub fn build_file_location(workspace: Option<&PathFragment>, label: &zel_cmdline::Label) -> String {
    let pkg = label.package_identifier().package_fragment();
    let Some(ws) = workspace else {
        return format!("{pkg}/BUILD");
    };
    for name in ["BUILD.bazel", "BUILD"] {
        let rel = if pkg.path_string().is_empty() {
            ws.get_relative_str(name)
        } else {
            ws.get_relative(pkg).get_relative_str(name)
        };
        let Ok(text) = std::fs::read_to_string(rel.path_string()) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        let needle_a = format!("name = \"{}\"", label.name());
        let needle_b = format!("name=\"{}\"", label.name());
        for (i, l) in lines.iter().enumerate() {
            if l.contains(&needle_a) || l.contains(&needle_b) {
                // Walk back to the line that starts the rule call.
                let mut j = i;
                loop {
                    let t = lines[j];
                    if !t.starts_with(' ') && !t.starts_with('\t') && t.contains('(') {
                        let col = t.find('(').unwrap() + 1;
                        return format!("{}:{}:{}", rel, j + 1, col);
                    }
                    if j == 0 {
                        break;
                    }
                    j -= 1;
                }
                return format!("{}:{}:1", rel, i + 1);
            }
        }
        return format!("{}:1:1", rel);
    }
    format!("{pkg}/BUILD")
}

pub static PRETTY_SUBCOMMANDS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn describe_command_pretty(
    argv: &[String],
    env: &BTreeMap<String, String>,
    execroot: &PathFragment,
) -> String {
    let mut s = format!(
        "(cd {} && \\\n  exec env - \\\n",
        shell_quote(execroot.path_string())
    );
    for (k, v) in env {
        let _ = writeln!(s, "    {}={} \\", shell_quote(k), shell_quote(v));
    }
    let quoted: Vec<String> = argv.iter().map(|a| shell_quote(a)).collect();
    for (i, a) in quoted.iter().enumerate() {
        let indent = if i == 0 { "  " } else { "    " };
        if i + 1 == quoted.len() {
            let _ = write!(s, "{indent}{a})");
        } else {
            let _ = writeln!(s, "{indent}{a} \\");
        }
    }
    s
}

fn describe_command(
    argv: &[String],
    env: &BTreeMap<String, String>,
    execroot: &PathFragment,
    verbose: bool,
) -> String {
    if !verbose {
        // `CommandFailureUtils.describeCommand` ABBREVIATED form: stop once the message would
        // exceed ~200 characters.
        const APPROXIMATE_MAXIMUM_MESSAGE_LENGTH: usize = 200;
        let mut message = String::new();
        let size = argv.len();
        let mut remaining = size;
        for a in argv {
            // Java `String.length()` counts UTF-16 code units.
            let utf16_len = |t: &str| t.encode_utf16().count();
            if utf16_len(&message) + utf16_len(a) > APPROXIMATE_MAXIMUM_MESSAGE_LENGTH {
                let _ = write!(
                    message,
                    " ... (remaining {remaining} argument{} skipped)",
                    if remaining == 1 { "" } else { "s" }
                );
                break;
            }
            if remaining < size {
                message.push(' ');
            }
            message.push_str(&shell_quote(a));
            remaining -= 1;
        }
        return format!(" {message}");
    }
    let quoted: Vec<String> = argv.iter().map(|a| shell_quote(a)).collect();
    let mut s = format!(
        "(cd {} && \\\n  exec env - \\\n",
        shell_quote(execroot.path_string())
    );
    for (k, v) in env {
        let _ = writeln!(s, "    {}={} \\", shell_quote(k), shell_quote(v));
    }
    let _ = write!(s, "  {})", quoted.join(" "));
    s
}

type DigestKey = (DigestFunction, String);
type DigestEntry = (u64, u64, u64, u64, Vec<u8>);

/// Digests of files whose metadata is unchanged, kept for the working set of the last builds.
///
/// Bazel keeps each file's digest with its metadata in the Skyframe graph, validated once per
/// build by a stat and shared by every action that uses the file; only digests of files it
/// reads outside the graph go through a size-limited (`--cache_computed_file_digests`) cache.
/// Zel mirrors that with two generations: `current` holds every digest used since the build
/// started, `previous` those of the build before. A lookup in `previous` promotes the entry,
/// and `begin_build` drops what the last build did not use. The capacity only bounds how many
/// *unused* entries survive (none), so a build touching more files than the capacity keeps
/// its digests instead of evicting them in a cycle.
#[derive(Default)]
struct DigestCache {
    current: std::collections::HashMap<DigestKey, DigestEntry>,
    previous: std::collections::HashMap<DigestKey, DigestEntry>,
}

impl DigestCache {
    /// The entry used in this build, if any, without touching the cache (shared lock).
    fn peek(&self, key: &DigestKey) -> Option<&DigestEntry> {
        self.current.get(key)
    }

    fn get(&mut self, key: &DigestKey) -> Option<&DigestEntry> {
        if !self.current.contains_key(key) {
            let e = self.previous.remove(key)?;
            self.current.insert(key.clone(), e);
        }
        self.current.get(key)
    }

    fn insert(&mut self, key: DigestKey, entry: DigestEntry) {
        self.previous.remove(&key);
        self.current.insert(key, entry);
    }

    /// Starts a build: digests the previous build did not use are dropped. (The process-wide
    /// cache decides across all its shards instead; see `ShardedDigestCache::begin_build`.)
    #[cfg(test)]
    fn begin_build(&mut self) {
        // A start without any digest used since the previous one (execution set up twice, or a
        // command that never reached the file cache) must not discard the last real build.
        if self.current.is_empty() {
            return;
        }
        self.rotate();
    }

    /// Makes this build's digests the previous ones, dropping what the previous build left.
    fn rotate(&mut self) {
        self.previous = std::mem::take(&mut self.current);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.current.len() + self.previous.len()
    }

    fn clear(&mut self) {
        self.current.clear();
        self.previous.clear();
    }

    fn remove(&mut self, key: &DigestKey) {
        self.current.remove(key);
        self.previous.remove(key);
    }

    fn retain(&mut self, mut f: impl FnMut(&DigestKey) -> bool) {
        self.current.retain(|k, _| f(k));
        self.previous.retain(|k, _| f(k));
    }
}

/// The process-wide computed-digest cache, split into shards by path so that the hundreds of
/// executor threads of a build do not queue on one lock (a hit on an entry of the previous build
/// moves it, which needs the exclusive lock of its shard).
struct ShardedDigestCache {
    shards: Vec<std::sync::RwLock<DigestCache>>,
}

impl ShardedDigestCache {
    const SHARDS: usize = 64;

    fn new() -> Self {
        Self {
            shards: (0..Self::SHARDS).map(|_| Default::default()).collect(),
        }
    }

    fn shard(&self, key: &DigestKey) -> &std::sync::RwLock<DigestCache> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.1.hash(&mut h);
        &self.shards[(h.finish() as usize) % self.shards.len()]
    }

    fn begin_build(&self) {
        // Like `DigestCache::begin_build`, a start without any digest used since the previous
        // one must not discard the last real build: decided over all shards.
        let used = self
            .shards
            .iter()
            .any(|s| s.read().is_ok_and(|c| !c.current.is_empty()));
        if !used {
            return;
        }
        for s in &self.shards {
            if let Ok(mut c) = s.write() {
                c.rotate();
            }
        }
    }

    fn clear(&self) {
        for s in &self.shards {
            if let Ok(mut c) = s.write() {
                c.clear();
            }
        }
    }

    fn remove(&self, key: &DigestKey) {
        if let Ok(mut c) = self.shard(key).write() {
            c.remove(key);
        }
    }

    fn retain(&self, f: impl Fn(&DigestKey) -> bool) {
        for s in &self.shards {
            if let Ok(mut c) = s.write() {
                c.retain(&f);
            }
        }
    }
}

static COMPUTED_DIGEST_CACHE: std::sync::LazyLock<ShardedDigestCache> =
    std::sync::LazyLock::new(ShardedDigestCache::new);

/// `--cache_computed_file_digests` default (Bazel: 50,000).
pub const DEFAULT_COMPUTED_DIGEST_CACHE_CAPACITY: usize = 50_000;

static COMPUTED_DIGEST_CACHE_CAPACITY: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(DEFAULT_COMPUTED_DIGEST_CACHE_CAPACITY);

/// Applies `--cache_computed_file_digests`: the maximum number of cached digests used by
/// [`path_digest`]. `0` disables the cache.
pub fn set_computed_digest_cache_capacity(max_entries: usize) {
    COMPUTED_DIGEST_CACHE_CAPACITY.store(max_entries, std::sync::atomic::Ordering::Relaxed);
    if max_entries == 0 {
        clear_computed_digests();
    }
}

/// `ZEL_WALK_DIAG`: what happened to each lookup of the computed file digest cache in the current
/// build: hit, not cached, cached entry differs, too recent to cache, uncacheable.
static DIGEST_STATS: [std::sync::atomic::AtomicU64; 5] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Counts builds (commands that reached execution) for `ZEL_WALK_DIAG` logs.
static BUILD_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Marks the start of a build for the computed digest cache: digests that the previous build did
/// not use are released.
pub fn begin_computed_digest_cache_build() {
    if artifact_metadata::walk_diag() {
        let n = |i: usize| DIGEST_STATS[i].swap(0, std::sync::atomic::Ordering::Relaxed);
        eprintln!(
            "[zel-walk] file digests of the last build: cache hits {}, not cached {}, entry differs {}, too recent to cache {}, uncacheable {}",
            n(0),
            n(1),
            n(2),
            n(3),
            n(4)
        );
    }
    action_verdicts::new_build();
    BUILD_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    PLAIN_DIRS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    COMPUTED_DIGEST_CACHE.begin_build();
}

fn computed_digest_cache_capacity() -> usize {
    COMPUTED_DIGEST_CACHE_CAPACITY.load(std::sync::atomic::Ordering::Relaxed)
}

/// Drops every entry of the process-wide computed digest cache (`clean --expunge`).
pub fn clear_computed_digests() {
    COMPUTED_DIGEST_CACHE.clear();
}

pub fn invalidate_computed_digest(path: &str) {
    for df in DigestFunction::ALL {
        COMPUTED_DIGEST_CACHE.remove(&(df, path.to_string()));
    }
}

/// Evicts all entries in the computed file digest cache whose path equals or sits beneath
/// `prefix` (used when external repository mappings or targets change across invocations).
pub fn invalidate_computed_digests_under_prefix(prefix: &str) {
    let norm_prefix = prefix.replace('\\', "/");
    let trimmed = norm_prefix.trim_end_matches('/');
    if trimmed.is_empty() {
        return;
    }
    let with_slash = format!("{trimmed}/");
    {
        COMPUTED_DIGEST_CACHE.retain(|(_, key_path)| {
            let norm = key_path.replace('\\', "/");
            if cfg!(windows) {
                let lower = norm.to_ascii_lowercase();
                let t_lower = trimmed.to_ascii_lowercase();
                let ws_lower = with_slash.to_ascii_lowercase();
                lower != t_lower && !lower.starts_with(&ws_lower)
            } else {
                norm != trimmed && !norm.starts_with(&with_slash)
            }
        });
    }
}

/// Computes `path`'s digest using `digest`, consulting the process-wide `(inode, size, mtime,
/// ctime)` cache when `max_entries > 0`, the filesystem provides a non-zero `node_id`, and the
/// file is outside the 2-second racy-mtime window.
pub(crate) fn cached_file_digest_bytes(
    digest: DigestFunction,
    fs: &dyn FileSystem,
    path: &PathFragment,
    st: &zel_vfs::FileStatus,
    max_entries: usize,
) -> io::Result<Vec<u8>> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let cacheable = max_entries > 0
        && st.node_id != 0
        && st.last_modified_time_ms != 0
        && now_ms.saturating_sub(st.last_modified_time_ms) >= 2000;
    let key = (digest, path.path_string().to_string());
    let matches = |e: &DigestEntry| {
        e.0 == st.node_id
            && e.1 == st.size
            && e.2 == st.last_modified_time_ms
            && e.3 == st.last_change_time_ms
    };
    let lookup = || -> Option<Vec<u8>> {
        // Entries already used in this build are read under a shared lock, so the many
        // concurrent lookups of one build do not queue behind each other.
        {
            let r = COMPUTED_DIGEST_CACHE.shard(&key).read().ok()?;
            if let Some(e) = r.peek(&key) {
                return matches(e).then(|| e.4.clone());
            }
        }
        // An entry of the previous build moves into this one: that needs the exclusive lock.
        let mut r = COMPUTED_DIGEST_CACHE.shard(&key).write().ok()?;
        let e = r.get(&key)?;
        matches(e).then(|| e.4.clone())
    };
    if cacheable {
        if let Some(hit) = lookup() {
            if artifact_metadata::walk_diag() {
                DIGEST_STATS[0].fetch_add(1, Ordering::Relaxed);
            }
            return Ok(hit);
        }
    }
    // Concurrent actions that need the same (large) file hash it once: the others wait for the
    // first and then hit the cache, instead of each reading the whole file at the same time.
    let gate = cacheable.then(|| {
        let mut m = DIGEST_IN_FLIGHT
            .shard(&key)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::sync::Arc::clone(m.entry(key.clone()).or_default())
    });
    let _held = gate
        .as_ref()
        .map(|g| g.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    if cacheable {
        if let Some(hit) = lookup() {
            if artifact_metadata::walk_diag() {
                DIGEST_STATS[0].fetch_add(1, Ordering::Relaxed);
            }
            drop(_held);
            release_digest_gate(&key, gate);
            return Ok(hit);
        }
    }
    if artifact_metadata::walk_diag() {
        // Hashed after all: why the cache did not have it.
        let stat = if cacheable {
            let known = COMPUTED_DIGEST_CACHE
                .shard(&key)
                .read()
                .is_ok_and(|r| r.peek(&key).is_some());
            if known {
                2
            } else {
                1
            }
        } else if max_entries > 0
            && st.node_id != 0
            && st.last_modified_time_ms != 0
            && now_ms.saturating_sub(st.last_modified_time_ms) < 2000
        {
            3
        } else {
            4
        };
        DIGEST_STATS[stat].fetch_add(1, Ordering::Relaxed);
    }
    let hashing_started = zel_util::phase_timing::enabled().then(std::time::Instant::now);
    let computed = (|| -> io::Result<Vec<u8>> {
        let streamed = if digest == DigestFunction::Sha256 {
            fs.sha256_streaming(path)?
        } else {
            None
        };
        Ok(match streamed {
            Some(sum) => sum.to_vec(),
            None => digest.hash(&fs.read_file(path)?),
        })
    })();
    // Concurrent requests for this file wait for this hash: a slow one stalls every action
    // that needs the file, so timing mode names it.
    if let Some(t) =
        hashing_started.filter(|t| t.elapsed() >= std::time::Duration::from_millis(200))
    {
        eprintln!(
            "zel: hashing {} ({} bytes) took {:.3} s",
            path.path_string(),
            st.size,
            t.elapsed().as_secs_f64()
        );
    }
    if let (true, Ok(sum)) = (cacheable, &computed) {
        if let Ok(mut w) = COMPUTED_DIGEST_CACHE.shard(&key).write() {
            w.insert(
                key.clone(),
                (
                    st.node_id,
                    st.size,
                    st.last_modified_time_ms,
                    st.last_change_time_ms,
                    sum.clone(),
                ),
            );
        }
    }
    drop(_held);
    release_digest_gate(&key, gate);
    computed
}

/// Per-path locks of digests being computed (see [`cached_file_digest_bytes`]).
type DigestGates =
    std::collections::HashMap<(DigestFunction, String), std::sync::Arc<std::sync::Mutex<()>>>;

/// The in-flight locks, split by path so the first digests of a build (every action thread
/// hashing its own inputs) do not queue on one mutex.
struct ShardedDigestGates {
    shards: Vec<std::sync::Mutex<DigestGates>>,
}

impl ShardedDigestGates {
    fn shard(&self, key: &DigestKey) -> &std::sync::Mutex<DigestGates> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.1.hash(&mut h);
        &self.shards[(h.finish() as usize) % self.shards.len()]
    }
}

static DIGEST_IN_FLIGHT: std::sync::LazyLock<ShardedDigestGates> =
    std::sync::LazyLock::new(|| ShardedDigestGates {
        shards: (0..ShardedDigestCache::SHARDS)
            .map(|_| Default::default())
            .collect(),
    });

/// Forgets a path's in-flight lock once no other thread is waiting on it.
fn release_digest_gate(
    key: &(DigestFunction, String),
    gate: Option<std::sync::Arc<std::sync::Mutex<()>>>,
) {
    let Some(gate) = gate else { return };
    let mut m = DIGEST_IN_FLIGHT
        .shard(key)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Drop this thread's reference while the shard is locked: every release does so, so the
    // last one to run sees only the map's reference. Dropping it after unlocking let two
    // concurrent releases each still count the other's reference and both leave the entry.
    drop(gate);
    // The map holds one reference; more means a waiter still needs the lock.
    if m.get(key)
        .is_some_and(|g| std::sync::Arc::strong_count(g) <= 1)
    {
        m.remove(key);
    }
}

/// Recursively deletes a file, symlink, or directory tree via `FileSystem`.
/// `ActionOutputDirectoryHelper.createOutputDirectories`: creates `dir` (below `execroot`) and
/// its ancestors for an action output. Each existing ancestor that is not a directory (a regular
/// file or symlink left from a previous build that is now an output parent) is removed and
/// replaced, and pre-existing directories lacking owner `rwx` are chmodded to `| 0700`.
fn create_output_directories(
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    dir: &PathFragment,
) -> io::Result<()> {
    let mut chain: Vec<PathFragment> = Vec::new();
    let mut cur = Some(dir.clone());
    while let Some(p) = cur {
        if p == *execroot || !p.starts_with(execroot) {
            break;
        }
        cur = p.parent_directory();
        chain.push(p);
    }
    chain.reverse();
    for p in &chain {
        match fs.stat(p, false) {
            Ok(st) if st.is_directory => {
                let mode = (st.permissions as u32) & 0o7777;
                if mode & 0o700 != 0o700 {
                    let _ = fs.chmod(p, mode | 0o700);
                }
            }
            Ok(_) => {
                // Another action may have replaced the blocker concurrently; only delete what
                // is still a non-directory and accept a directory that appeared meanwhile.
                if fs.stat(p, false).is_ok_and(|st| st.is_directory) {
                    continue;
                }
                let _ = fs.delete(p);
                if let Err(e) = fs.create_directory(p) {
                    if !fs.stat(p, false).is_ok_and(|st| st.is_directory) {
                        return Err(e);
                    }
                }
            }
            Err(e) => {
                if let Err(e2) = fs.create_directory(p) {
                    if !fs.stat(p, false).is_ok_and(|st| st.is_directory) {
                        return Err(if p == dir { e2 } else { e });
                    }
                }
            }
        }
    }
    if chain.is_empty() {
        fs.create_directory_and_parents(dir)?;
    }
    Ok(())
}

/// Deletes whatever occupies a non-spawn action's output (stale directory, read-only file or
/// symlink) so that it can be rewritten (`ActionOutputDirectoryHelper` / `deleteOutputs`).
fn clean_stale_output(fs: &dyn FileSystem, out_path: &PathFragment) {
    delete_path_recursive(fs, out_path);
}

fn delete_path_recursive(fs: &dyn FileSystem, path: &PathFragment) {
    if let Ok(st) = fs.stat(path, false) {
        if st.is_directory {
            if let Ok(entries) = fs.readdir(path) {
                for e in entries {
                    delete_path_recursive(fs, &path.get_relative_str(&e.name));
                }
            }
        }
    }
    if fs.delete(path).is_err() {
        // Bazel output directories are read-only (`0555`), so unlinking an entry fails until
        // the parent is writable again (`Path.deleteTree`'s `chmod` fallback).
        // Only add the owner bits; keep group, other and special bits as they are.
        if let Some(parent) = path.parent_directory() {
            // `chmod` follows symlinks, so only touch a parent that is itself a directory.
            if let Ok(st) = fs.stat(&parent, false) {
                if st.is_directory && !st.is_symlink {
                    let _ = fs.chmod(&parent, (st.permissions as u32 & 0o7777) | 0o700);
                }
            }
        }
        let _ = fs.delete(path);
    }
}

thread_local! {
    /// Paths read by the digest or listing currently being computed for the per-build
    /// [`artifact_metadata::ArtifactMetadataStore`] (see [`record_dep`]).
    static DIGEST_DEPS: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

fn record_dep(path: &PathFragment) {
    DIGEST_DEPS.with(|d| {
        if let Some(v) = d.borrow_mut().as_mut() {
            v.push(path.path_string().to_string());
        }
    });
}

/// Records every path the operating system visits while resolving the absolute `path`: each
/// prefix and every link target met on the way, also below a missing component.
fn record_os_resolution_deps(path: &str) {
    use std::path::{Component, Path, PathBuf};
    let path = Path::new(path);
    // Nothing to record outside a digest computation, and relative paths have no fixed meaning.
    if !path.is_absolute() || DIGEST_DEPS.with(|d| d.borrow().is_none()) {
        return;
    }
    let record = |p: &Path| {
        if let Some(p) = p.to_str() {
            record_dep(&PathFragment::create(p));
        }
    };
    let split = |p: &Path| -> Vec<PathBuf> {
        p.components()
            .rev()
            .map(|c| PathBuf::from(c.as_os_str()))
            .collect()
    };
    let mut pending = split(path);
    let mut cur = PathBuf::new();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        match Path::new(&part).components().next() {
            Some(Component::Prefix(_) | Component::RootDir) => cur.push(&part),
            Some(Component::ParentDir) => {
                // A plain directory left by `..` is not recorded. Recording it ties the digest
                // to every write below it (the execroot, `external/`, the workspace behind the
                // source links), and a plain directory being replaced under a running build
                // is not something build actions do; links and missing entries, which can
                // change the answer, are recorded as they are met.
                cur.pop();
            }
            Some(Component::Normal(name)) => {
                cur.push(name);
                let link = std::fs::read_link(&cur);
                // Plain existing directories on the way are left out: recording every ancestor
                // would make every write below them a dependency hit. Links, missing entries
                // and the last component are recorded; so is a directory left by `..` (above).
                if link.is_ok() || std::fs::symlink_metadata(&cur).is_err() || pending.is_empty() {
                    record(&cur);
                }
                if let Ok(target) = link {
                    links += 1;
                    if links > 40 {
                        DIGEST_DEPS.with(|d| *d.borrow_mut() = None);
                        return;
                    }
                    cur.pop();
                    if target.is_absolute() {
                        cur = PathBuf::new();
                    }
                    pending.extend(split(&target));
                }
            }
            _ => {}
        }
    }
    // Where the walk ends, also when it ends on a `..` or `.` hop.
    record(&cur);
}

/// Records where `path` resolves to (all symlinks followed) as a dependency of the digest being
/// computed; when it cannot be resolved, the digest depends on everything.
fn record_resolved_dep(fs: &dyn FileSystem, path: &PathFragment) {
    match resolve_symlink_path(fs, path) {
        Ok(real) => {
            // The resolution collapses `..` lexically; the operating system's resolution can
            // differ (a link target that goes through another link and then `..`), so the
            // links it actually walks are dependencies too, existing or not.
            record_os_resolution_deps(path.path_string());
            record_dep(&real);
        }
        Err(_) => DIGEST_DEPS.with(|d| *d.borrow_mut() = None),
    }
}

/// Runs `f` collecting every path it records through [`record_dep`] (nested calls share the
/// outermost collection).
fn with_recorded_deps<T>(f: impl FnOnce() -> T) -> (T, Option<Vec<String>>) {
    let outer = DIGEST_DEPS.with(|d| d.borrow().is_some());
    if outer {
        return (f(), None);
    }
    // Resets the thread's recording state even if `f` panics, so a later computation on this
    // thread never starts out as a nested one with a stale directory cache.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            DIGEST_DEPS.with(|d| d.borrow_mut().take());
        }
    }
    DIGEST_DEPS.with(|d| *d.borrow_mut() = Some(Vec::new()));
    let reset = Reset;
    let r = f();
    let deps = DIGEST_DEPS.with(|d| d.borrow_mut().take());
    drop(reset);
    (r, deps)
}

/// Advances whenever something that could turn a plain directory into something else may have
/// happened (an invalidation of any store, the start of a build); see [`PLAIN_DIRS`].
pub(crate) static PLAIN_DIRS_EPOCH: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// Directories already seen to be plain (not symlinks) by this thread's digest computations,
    /// so resolving the thousands of entries of a tree, or of the inputs below one directory,
    /// does not stat every ancestor again for each one. Only used while [`with_recorded_deps`]
    /// is active. Valid for one [`PLAIN_DIRS_EPOCH`]: anything that invalidates memoized digests
    /// also drops it.
    static PLAIN_DIRS: std::cell::RefCell<(u64, std::collections::HashSet<String>)> =
        std::cell::RefCell::new((0, std::collections::HashSet::new()));
}

fn plain_dir_known(path: &str) -> bool {
    PLAIN_DIRS.with(|d| {
        let mut d = d.borrow_mut();
        let epoch = PLAIN_DIRS_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        if d.0 != epoch {
            d.0 = epoch;
            d.1.clear();
        }
        d.1.contains(path)
    })
}

fn note_plain_dir(path: &str, epoch_at_check: u64) {
    PLAIN_DIRS.with(|d| {
        let mut d = d.borrow_mut();
        let epoch = PLAIN_DIRS_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        // An invalidation since the directory was looked at: do not remember it.
        if epoch != epoch_at_check {
            return;
        }
        if d.0 != epoch {
            d.0 = epoch;
            d.1.clear();
        }
        d.1.insert(path.to_string());
    });
}

/// Resolves all symbolic links along `path`, returning `io::ErrorKind::InvalidData` (`ELOOP`) if
/// more than 40 symlink indirections are encountered (`Path.resolveSymbolicLinks`).
fn resolve_symlink_path(fs: &dyn FileSystem, path: &PathFragment) -> io::Result<PathFragment> {
    let _timing = zel_util::phase_timing::span("ac.resolve_symlink");
    fn step(
        fs: &dyn FileSystem,
        orig: &PathFragment,
        cur_path: &PathFragment,
        depth: &mut usize,
    ) -> io::Result<PathFragment> {
        if !cur_path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path must be absolute: {cur_path}"),
            ));
        }
        let segs = cur_path.segments();
        let prefix = &cur_path.path_string()[..cur_path.drive_str_length()];
        let mut acc = PathFragment::create_already_normalized(prefix);
        for seg in &segs {
            acc = acc.get_relative_str(seg);
            let recording = DIGEST_DEPS.with(|d| d.borrow().is_some());
            if recording && plain_dir_known(acc.path_string()) {
                continue;
            }
            let epoch = PLAIN_DIRS_EPOCH.load(std::sync::atomic::Ordering::Acquire);
            while let Some(st) = fs.stat_if_found(&acc, false)? {
                if !st.is_symlink {
                    if recording && st.is_directory {
                        note_plain_dir(acc.path_string(), epoch);
                    }
                    break;
                }
                // The link itself is a dependency: rewriting it redirects everything below.
                record_dep(&acc);
                *depth += 1;
                if *depth > 40 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{orig} (Too many levels of symbolic links)"),
                    ));
                }
                let target = fs.read_symbolic_link(&acc)?;
                let next = if target.is_absolute() {
                    target
                } else if let Some(parent) = acc.parent_directory() {
                    parent.get_relative(&target)
                } else {
                    acc.get_relative(&target)
                };
                acc = step(fs, orig, &next, depth)?;
            }
        }
        Ok(acc)
    }
    let mut depth = 0usize;
    step(fs, path, path, &mut depth)
}

#[derive(Clone, Copy)]
enum TreeVisitEvent<'a> {
    File(&'a PathFragment),
    EnterDir,
    ExitDir,
}

/// Visits entries inside a materialized tree artifact matching `TreeArtifactValue.visitTree`:
/// enumerates with `NOFOLLOW`, rejects dangling symlinks, cyclic directory symlinks, and special
/// files, and reports apparent tree-relative paths.
fn visit_tree_artifact<F>(
    fs: &dyn FileSystem,
    base_abs: &PathFragment,
    mut on_entry: F,
) -> io::Result<()>
where
    F: FnMut(&str, TreeVisitEvent<'_>) -> io::Result<()>,
{
    let _timing = zel_util::phase_timing::span("ac.visit_tree");
    fn walk<F>(
        fs: &dyn FileSystem,
        real_base: &PathFragment,
        apparent_rel: &str,
        cur_abs: &PathFragment,
        active_dirs: &mut BTreeSet<PathFragment>,
        on_entry: &mut F,
    ) -> io::Result<()>
    where
        F: FnMut(&str, TreeVisitEvent<'_>) -> io::Result<()>,
    {
        let mut entries = fs.readdir(cur_abs)?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        for e in entries {
            let clean_name = e.name.replace('\\', "/");
            let rel = if apparent_rel.is_empty() {
                clean_name
            } else {
                format!("{apparent_rel}/{clean_name}")
            };
            let child_abs = cur_abs.get_relative_str(&e.name);
            // Keep the `lstat`: `readdir` names are lossy for non-UTF-8 entries, so the stat is also
            // the existence check for `child_abs`.
            let lst = fs.stat(&child_abs, false)?;
            let (lst_is_symlink, lst_is_special, lst_is_file, lst_is_dir) = (
                lst.is_symlink,
                lst.is_special_file,
                lst.is_file,
                lst.is_directory,
            );
            if e.dirent_type == zel_vfs::DirentType::Symlink || lst_is_symlink {
                let real_target = resolve_symlink_path(fs, &child_abs)?;
                record_dep(&real_target);
                let Some(target_st) = fs.stat_if_found(&real_target, false)? else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("child {rel} is a dangling symbolic link"),
                    ));
                };
                if target_st.is_file && !target_st.is_special_file {
                    on_entry(&rel, TreeVisitEvent::File(&real_target))?;
                } else if target_st.is_directory {
                    if real_base.starts_with(&real_target)
                        || !active_dirs.insert(real_target.clone())
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("{child_abs} (Too many levels of symbolic links)"),
                        ));
                    }
                    on_entry(&rel, TreeVisitEvent::EnterDir)?;
                    let res = walk(fs, real_base, &rel, &real_target, active_dirs, on_entry);
                    active_dirs.remove(&real_target);
                    res?;
                    on_entry(&rel, TreeVisitEvent::ExitDir)?;
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("child {rel} has an unsupported type"),
                    ));
                }
            } else if e.dirent_type == zel_vfs::DirentType::Unknown
                || lst_is_special
                || (!lst_is_file && !lst_is_dir)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("child {rel} has an unsupported type"),
                ));
            } else if lst_is_dir {
                // `cur_abs` is already fully resolved and `child_abs` is a plain directory (not a
                // link), so it is its own real path; no per-subdirectory resolution is needed.
                let real_dir = child_abs.clone();
                record_dep(&real_dir);
                let inserted = active_dirs.insert(real_dir.clone());
                on_entry(&rel, TreeVisitEvent::EnterDir)?;
                let res = walk(fs, real_base, &rel, &child_abs, active_dirs, on_entry);
                if inserted {
                    active_dirs.remove(&real_dir);
                }
                res?;
                on_entry(&rel, TreeVisitEvent::ExitDir)?;
            } else {
                on_entry(&rel, TreeVisitEvent::File(&child_abs))?;
            }
        }
        Ok(())
    }

    let real_base = resolve_symlink_path(fs, base_abs)?;
    record_dep(base_abs);
    record_dep(&real_base);
    let mut active_dirs = BTreeSet::new();
    active_dirs.insert(real_base.clone());
    walk(
        fs,
        &real_base,
        "",
        &real_base,
        &mut active_dirs,
        &mut on_entry,
    )
}

/// Recursively collects `(tree_relative_path, Artifact)` entries inside a materialized tree artifact.
fn collect_tree_children(
    fs: &dyn FileSystem,
    base_abs: &PathFragment,
    parent_art: &Artifact,
    owner: &zel_cmdline::Label,
    out: &mut Vec<(String, Artifact)>,
) -> io::Result<()> {
    visit_tree_artifact(fs, base_abs, |rel, ev| {
        if matches!(ev, TreeVisitEvent::File(_)) {
            let child_art = Artifact::from(zel_analysis::ArtifactData {
                is_source: false,
                is_tree_artifact: false,
                root: parent_art.root,
                is_unresolved_symlink: false,
                is_constant_metadata: false,
                exec_path: zel_vfs::typed_paths::ExecPath::from_fragment(
                    parent_art.exec_path.get_relative_str(rel),
                ),
                root_relative_path: zel_vfs::typed_paths::RootRelativePath::from_fragment(
                    parent_art.root_relative_path.get_relative_str(rel),
                ),
                owner_label: owner.clone(),
            });
            out.push((rel.to_string(), child_art));
        }
        Ok(())
    })
}

/// Digest of a produced output: file contents, or for directories (tree artifacts) a digest over
/// the sorted `(relative path, content digest)` listing. `None` when the path does not exist.
pub fn path_digest(
    digest: DigestFunction,
    fs: &dyn FileSystem,
    path: &PathFragment,
) -> Option<String> {
    let st = fs.stat(path, true).ok()?;
    let cache_capacity = computed_digest_cache_capacity();
    if st.is_directory {
        let mut buf = Vec::new();
        visit_tree_artifact(fs, path, |rel, ev| {
            match ev {
                TreeVisitEvent::File(resolved_path) => {
                    let slash_rel = format!("/{rel}");
                    buf.extend_from_slice(slash_rel.as_bytes());
                    buf.push(0);
                    if let Ok(fst) = fs.stat(resolved_path, true) {
                        if let Ok(d) = cached_file_digest_bytes(
                            digest,
                            fs,
                            resolved_path,
                            &fst,
                            cache_capacity,
                        ) {
                            buf.extend_from_slice(zel_util::to_hex(&d).as_bytes());
                        }
                    } else if let Ok(b) = fs.read_file(resolved_path) {
                        buf.extend_from_slice(digest.hex(&b).as_bytes());
                    }
                    buf.push(0);
                }
                TreeVisitEvent::EnterDir => {
                    let slash_rel = format!("/{rel}");
                    buf.extend_from_slice(slash_rel.as_bytes());
                    buf.push(0);
                }
                TreeVisitEvent::ExitDir => {
                    buf.push(0);
                }
            }
            Ok(())
        })
        .ok()?;
        return Some(digest.hex(&buf));
    }
    if !st.is_file {
        return None;
    }
    record_dep(path);
    match resolve_symlink_path(fs, path) {
        Ok(real) => record_dep(&real),
        // Unknown real location: make the entry depend on everything.
        Err(_) => DIGEST_DEPS.with(|d| *d.borrow_mut() = None),
    }
    cached_file_digest_bytes(digest, fs, path, &st, cache_capacity)
        .ok()
        .map(|d| zel_util::to_hex(&d))
}

/// Decodes raw `.d` bytes as ISO-8859-1 (`Latin-1`), matching Bazel's `DepsScanner`.
pub fn decode_latin1(bytes: &[u8]) -> String {
    zel_vfs::path_encoding::latin1_from_bytes(bytes)
}

/// Filters MSVC `/showIncludes` lines (`ShowIncludesFilter`) from `stdout`, returning
/// `(filtered_stdout, discovered_headers)`.
pub fn filter_msvc_show_includes(stdout: &[u8], prefix: &str) -> (Vec<u8>, Vec<String>) {
    let pfx = if prefix.is_empty() {
        "Note: including file:"
    } else {
        prefix
    };
    let mut filtered = Vec::with_capacity(stdout.len());
    let mut headers = Vec::new();
    for chunk in stdout.split_inclusive(|&b| b == b'\n') {
        let line_no_eol = chunk
            .strip_suffix(b"\r\n")
            .or_else(|| chunk.strip_suffix(b"\n"))
            .unwrap_or(chunk);
        let decoded = decode_latin1(line_no_eol);
        if let Some(rest) = decoded.strip_prefix(pfx) {
            let hdr = rest.trim();
            if !hdr.is_empty() {
                headers.push(hdr.to_string());
            }
        } else {
            filtered.extend_from_slice(chunk);
        }
    }
    let mut seen = std::collections::HashSet::new();
    headers.retain(|h| seen.insert(h.clone()));
    (filtered, headers)
}

/// Normalizes a header path from `.d` or `/showIncludes` (`HeaderDiscovery`), returning `None`
/// for `.cppmap` files, built-in system headers outside `execroot`, or paths escaping `execroot`.
pub fn normalize_discovered_header(dep: &str, execroot_str: &str) -> Option<String> {
    let unified = dep.replace('\\', "/");
    let er = execroot_str.replace('\\', "/");
    let er_slash = format!("{}/", er.trim_end_matches('/'));
    let rel = if let Some(s) = unified.strip_prefix(&er_slash) {
        s.to_string()
    } else if let Some(s) = unified.strip_prefix("/proc/self/cwd/") {
        s.to_string()
    } else {
        unified
    };
    if rel.starts_with('/')
        || (rel.len() >= 2 && rel.as_bytes()[0].is_ascii_alphabetic() && rel.as_bytes()[1] == b':')
    {
        return None;
    }
    let frag = zel_vfs::PathFragment::create(&rel);
    let norm = frag.path_string();
    if norm.is_empty() || norm == "." || norm.starts_with("../") || norm == ".." {
        return None;
    }
    if norm.ends_with(".cppmap") {
        return None;
    }
    Some(norm.to_string())
}

#[derive(Default)]
struct RemoteTreeNode {
    files: BTreeMap<String, (String, bool)>,
    dirs: BTreeMap<String, RemoteTreeNode>,
}

impl RemoteTreeNode {
    fn from_entries(entries: Vec<(String, String, bool)>) -> Self {
        let mut root = Self::default();
        for (rel, hash, valid) in entries {
            let segs: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
            let Some((name, parents)) = segs.split_last() else {
                continue;
            };
            let mut cur = &mut root;
            for p in parents {
                cur = cur.dirs.entry((*p).to_string()).or_default();
            }
            cur.files.insert((*name).to_string(), (hash, valid));
        }
        root
    }

    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dirs.is_empty()
    }
}

/// Canonicalizes `start` by resolving intermediate and leaf symlinks on `fs` (up to 32 hops,
/// matching `RemoteActionFileSystem.resolveSymbolicLinks`), returning `(execroot_rel,
/// traversed_symlink)` when the resolved path lies within `execroot/`.
fn canonicalize_in_execroot(
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    start: &PathFragment,
) -> Option<(String, bool)> {
    canonicalize_in_execroot_with(fs, execroot, start, None)
}

/// [`canonicalize_in_execroot`] that remembers the plain directories it walks through in the
/// per-build `store`, so the many inputs below one directory do not stat each ancestor again.
fn canonicalize_in_execroot_with(
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    start: &PathFragment,
    store: Option<&artifact_metadata::ArtifactMetadataStore>,
) -> Option<(String, bool)> {
    let generation = store.map(artifact_metadata::ArtifactMetadataStore::generation);
    let mut seen_plain: Vec<String> = Vec::new();
    let result = canonicalize_walk(fs, execroot, start, store, &mut seen_plain);
    if let (Some(st), Some(g)) = (store, generation) {
        st.note_plain_dirs(g, seen_plain);
    }
    result
}

fn canonicalize_walk(
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    start: &PathFragment,
    store: Option<&artifact_metadata::ArtifactMetadataStore>,
    seen_plain: &mut Vec<String>,
) -> Option<(String, bool)> {
    let er_prefix = format!("{}/", execroot.path_string());
    let mut cur = start.clone();
    let mut hops = 0usize;
    loop {
        let rel = cur.path_string().strip_prefix(&er_prefix)?;
        let segs: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        let mut acc = execroot.clone();
        let mut redirected = None;
        for (i, seg) in segs.iter().enumerate() {
            acc = acc.get_relative_str(seg);
            if i + 1 < segs.len() && store.is_some_and(|s| s.is_plain_dir(acc.path_string())) {
                continue;
            }
            let Ok(st) = fs.stat(&acc, false) else {
                break;
            };
            if !st.is_symlink && st.is_directory && i + 1 < segs.len() {
                seen_plain.push(acc.path_string().to_string());
            }
            if st.is_symlink {
                hops += 1;
                if hops > 32 {
                    return None;
                }
                record_dep(&acc);
                let target = fs.read_symbolic_link(&acc).ok()?;
                let resolved_head = if target.is_absolute() {
                    target
                } else {
                    let parent = acc.parent_directory()?;
                    PathFragment::create(&format!(
                        "{}/{}",
                        parent.path_string(),
                        target.path_string()
                    ))
                };
                let tail = segs[i + 1..].join("/");
                redirected = Some(if tail.is_empty() {
                    resolved_head
                } else {
                    PathFragment::create(&format!("{}/{tail}", resolved_head.path_string()))
                });
                break;
            }
        }
        match redirected {
            Some(next) => cur = next,
            None => {
                let final_rel = cur.path_string().strip_prefix(&er_prefix)?.to_string();
                return Some((final_rel, hops > 0));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_hybrid_dir(
    digest: DigestFunction,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    dir_abs: &PathFragment,
    rel_prefix: &str,
    rnode: Option<&RemoteTreeNode>,
    remote: Option<&zel_remote::spawn_runner::RemoteSpawnRunner>,
    check_ttl: bool,
    expired: &mut bool,
    remote_used: &mut bool,
    out: &mut Vec<u8>,
    depth: usize,
) {
    if *expired || depth > 256 {
        return;
    }
    let readdir_span = zel_util::phase_timing::span("ac.walk_readdir");
    let local_entries: BTreeMap<String, zel_vfs::Dirent> = fs
        .readdir(dir_abs)
        .unwrap_or_default()
        .into_iter()
        // A remote download in progress writes `.zel-dl-*.tmp` next to its destination; those
        // are not part of the directory.
        .filter(|e| !(e.name.starts_with(".zel-dl-") && e.name.ends_with(".tmp")))
        .map(|e| (e.name.clone(), e))
        .collect();
    drop(readdir_span);
    let mut names: std::collections::BTreeSet<String> = local_entries.keys().cloned().collect();
    if let Some(rn) = rnode {
        names.extend(rn.files.keys().cloned());
        names.extend(rn.dirs.keys().cloned());
    }
    for name in names {
        let p = dir_abs.get_relative_str(&name);
        let child_rel = format!("{rel_prefix}/{name}");
        out.extend_from_slice(child_rel.as_bytes());
        out.push(0);
        let child_rdir = rnode.and_then(|rn| rn.dirs.get(&name));
        let child_rfile = rnode.and_then(|rn| rn.files.get(&name));
        if let Some(dirent) = local_entries.get(&name) {
            let stat_span = zel_util::phase_timing::span("ac.walk_stat");
            let stat = fs.stat(&p, true);
            drop(stat_span);
            match stat {
                Ok(s) if s.is_directory => {
                    let resolved_link = (dirent.dirent_type == zel_vfs::DirentType::Symlink)
                        .then(|| canonicalize_in_execroot(fs, execroot, &p))
                        .flatten()
                        .filter(|(_, traversed)| *traversed);
                    if dirent.dirent_type == zel_vfs::DirentType::Symlink {
                        match &resolved_link {
                            // A link inside the execroot: the digest depends on the link and on
                            // its target (the links resolved on the way were recorded already).
                            Some((target_rel, _)) => {
                                record_dep(&p);
                                record_dep(&execroot.get_relative_str(target_rel));
                            }
                            // A linked directory outside the execroot is walked through its
                            // target: the digest depends on where the link resolves to, since
                            // an action writing there does so through a link (the paths an
                            // action may change include where its outputs resolve to).
                            None => record_resolved_dep(fs, &p),
                        }
                    }
                    let next_dir_abs;
                    let linked_tree;
                    let (sub_abs, sub_rnode) = if let Some((target_rel, _)) = resolved_link {
                        next_dir_abs = execroot.get_relative_str(&target_rel);
                        linked_tree = remote
                            .map(|r| {
                                RemoteTreeNode::from_entries(r.remote_tree_entries(&target_rel))
                            })
                            .filter(|t| !t.is_empty());
                        // Only remote entries under the target make the digest depend on remote
                        // metadata; a link between local directories does not.
                        *remote_used |= linked_tree.is_some();
                        (&next_dir_abs, linked_tree.as_ref())
                    } else {
                        (&p, child_rdir)
                    };
                    walk_hybrid_dir(
                        digest,
                        fs,
                        execroot,
                        sub_abs,
                        &child_rel,
                        sub_rnode,
                        remote,
                        check_ttl,
                        expired,
                        remote_used,
                        out,
                        depth + 1,
                    );
                }
                Ok(st) => {
                    // A file that is a symlink also depends on where it points.
                    if dirent.dirent_type == zel_vfs::DirentType::Symlink {
                        match resolve_symlink_path(fs, &p) {
                            Ok(real) => record_dep(&real),
                            Err(_) => DIGEST_DEPS.with(|d| *d.borrow_mut() = None),
                        }
                    }
                    // Unchanged files are served from the computed-digest cache (keyed by the
                    // stat), like `path_digest`, instead of being read and hashed in every build.
                    let _file_span = zel_util::phase_timing::span("ac.walk_file_digest");
                    match cached_file_digest_bytes(
                        digest,
                        fs,
                        &p,
                        &st,
                        computed_digest_cache_capacity(),
                    ) {
                        Ok(d) => out.extend_from_slice(zel_util::to_hex(&d).as_bytes()),
                        Err(_) => {
                            if let Ok(b) = fs.read_file(&p) {
                                out.extend_from_slice(digest.hex(&b).as_bytes());
                            }
                        }
                    }
                }
                Err(_) => {
                    // A path that does not resolve locally may be found in remote metadata. When
                    // it is not found there either, the digest depends only on the link and on
                    // where it points (it changes when something is written there, which drops
                    // the entry); only an entry that is found makes it depend on remote metadata.
                    let resolved = remote.and_then(|_| canonicalize_in_execroot(fs, execroot, &p));
                    match &resolved {
                        Some((target_rel, _)) => record_dep(&execroot.get_relative_str(target_rel)),
                        // Below a directory outside the execroot (or without a remote runner):
                        // where the path itself resolves to.
                        None => {
                            record_dep(&p);
                            record_resolved_dep(fs, &p);
                        }
                    }
                    if let (Some(r), Some((target_rel, true))) = (remote, resolved) {
                        if let Some((hash, valid)) = r.remote_file_entry(&target_rel) {
                            *remote_used = true;
                            if check_ttl && !valid {
                                *expired = true;
                                return;
                            }
                            out.extend_from_slice(hash.as_bytes());
                        } else {
                            let target_tree =
                                RemoteTreeNode::from_entries(r.remote_tree_entries(&target_rel));
                            if !target_tree.is_empty() {
                                *remote_used = true;
                                let target_abs = execroot.get_relative_str(&target_rel);
                                walk_hybrid_dir(
                                    digest,
                                    fs,
                                    execroot,
                                    &target_abs,
                                    &child_rel,
                                    Some(&target_tree),
                                    remote,
                                    check_ttl,
                                    expired,
                                    remote_used,
                                    out,
                                    depth + 1,
                                );
                            }
                        }
                    }
                }
            }
        } else if let Some(sub_rdir) = child_rdir {
            *remote_used = true;
            walk_hybrid_dir(
                digest,
                fs,
                execroot,
                &p,
                &child_rel,
                Some(sub_rdir),
                remote,
                check_ttl,
                expired,
                remote_used,
                out,
                depth + 1,
            );
        } else if let Some((hash, valid)) = child_rfile {
            *remote_used = true;
            if check_ttl && !*valid {
                *expired = true;
                return;
            }
            out.extend_from_slice(hash.as_bytes());
        }
        if *expired {
            return;
        }
        out.push(0);
    }
}

/// Checks whether `execroot/rel` exists in the union of `fs` and `remote`
/// (`RemoteActionFileSystem.exists`).
fn exists_in_action_fs(
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    rel: &str,
    follow_symlinks: bool,
    remote: Option<&zel_remote::spawn_runner::RemoteSpawnRunner>,
) -> bool {
    let abs_path = execroot.get_relative_str(rel);
    if fs.exists(&abs_path, follow_symlinks) {
        return true;
    }
    let Some(r) = remote else {
        return false;
    };
    if r.is_pending_output(rel) {
        return true;
    }
    follow_symlinks
        && canonicalize_in_execroot(fs, execroot, &abs_path)
            .is_some_and(|(cr, traversed)| traversed && r.is_pending_output(&cr))
}

/// The digest of directory `canon_abs` as seen through local files and remote metadata
/// (`walk_hybrid_dir`). When it turns out to depend on local files only (no remote entry under
/// the directory, no symlink or missing path that remote metadata could resolve), it is memoized
/// per build when a store is given: without that every action that has the directory as an input
/// reads and hashes all of its files again. Such a digest has no expiry and cannot change when
/// remote outputs are restored, so the TTL check does not matter for it. Its dependency paths are
/// the directory and the symlinks involved, so only actions that write there drop it.
#[allow(clippy::too_many_arguments)]
fn hybrid_tree_digest(
    digest: DigestFunction,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    rel: &str,
    canon_rel: &str,
    canon_abs: &PathFragment,
    remote: &zel_remote::spawn_runner::RemoteSpawnRunner,
    check_ttl: bool,
    store: Option<&artifact_metadata::ArtifactMetadataStore>,
) -> Option<String> {
    let walk = || {
        // Remote metadata is read here, after the store entry was claimed: an invalidation that
        // follows a change of that metadata (restored outputs) then discards what this computes.
        let rtree = RemoteTreeNode::from_entries(remote.remote_tree_entries(canon_rel));
        let mut expired = false;
        let mut remote_used = !rtree.is_empty();
        let mut buf = Vec::new();
        walk_hybrid_dir(
            digest,
            fs,
            execroot,
            canon_abs,
            "",
            (!rtree.is_empty()).then_some(&rtree),
            Some(remote),
            check_ttl,
            &mut expired,
            &mut remote_used,
            &mut buf,
            0,
        );
        ((!expired).then(|| digest.hex(&buf)), !remote_used)
    };
    let Some(st) = store else {
        return walk().0;
    };
    let abs_path = execroot.get_relative_str(rel);
    // Digests that involve remote metadata are not recorded (they can expire), but threads that
    // were already waiting for this walk share its result instead of walking the tree again.
    st.get_or_compute_outcome(
        // The NUL keeps the key apart from any artifact path.
        &format!("\0hybrid-tree\0{rel}"),
        // An unrecorded digest is only shared with callers using the same TTL mode: one computed
        // without TTL checks must not satisfy a caller that requires them.
        u8::from(check_ttl),
        || {
            // The digest depends on the directory (so an action writing anywhere inside it, or
            // replacing it, drops the entry) and on every symlink resolved to reach it or found
            // among its files; other actions leave it alone.
            let (result, deps) = with_recorded_deps(|| {
                record_dep(&abs_path);
                if canonicalize_in_execroot_with(fs, execroot, &abs_path, Some(st)).is_none() {
                    // The directory is reached through a path that leaves the execroot: it
                    // depends on where that resolves to.
                    record_resolved_dep(fs, &abs_path);
                }
                record_dep(canon_abs);
                walk()
            });
            if artifact_metadata::walk_diag() {
                static WALKS: std::sync::LazyLock<
                    std::sync::Mutex<std::collections::HashMap<String, u32>>,
                > = std::sync::LazyLock::new(Default::default);
                let nth = {
                    let mut w = WALKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let build = BUILD_SERIAL.load(std::sync::atomic::Ordering::Relaxed);
                    let n = w.entry(format!("{build}\0{rel}")).or_insert(0);
                    *n += 1;
                    *n
                };
                eprintln!(
                    "[zel-walk] build={} walk {rel} nth={nth} record_eligible={} deps={} found={} ttl={check_ttl}",
                    BUILD_SERIAL.load(std::sync::atomic::Ordering::Relaxed),
                    result.1,
                    if deps.is_some() { "known" } else { "unknown" },
                    result.0.is_some()
                );
            }
            match result {
                (Some(d), true) => artifact_metadata::DigestOutcome::Recorded(d, deps),
                (Some(d), false) => artifact_metadata::DigestOutcome::Shared(d),
                (None, _) => artifact_metadata::DigestOutcome::Missing,
            }
        },
    )
}

/// Computes the digest of an exec-root-relative artifact path over the union of `fs` (local disk)
/// and `remote` (unmaterialized BwoB entries), matching `RemoteActionFileSystem` +
/// `ActionCacheChecker.loadCachedOutputMetadata` (local filesystem entries override remote entries,
/// and both local and remote tree children participate in canonical sorted order so the digest
/// matches [`path_digest`] once fully materialized).
fn hybrid_path_digest(
    digest: DigestFunction,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    rel: &str,
    remote: Option<&zel_remote::spawn_runner::RemoteSpawnRunner>,
    check_ttl: bool,
    store: Option<&artifact_metadata::ArtifactMetadataStore>,
) -> Option<String> {
    let abs_path = execroot.get_relative_str(rel);
    // The digest of what is on disk at `path`, memoized per build when a store is given.
    let local_digest_at = |key: &str, path: &PathFragment| match store {
        Some(st) => st.get_or_compute_with_deps(key, || {
            let (d, deps) = with_recorded_deps(|| {
                // The entry is keyed by `rel` but may be computed from the canonical path, so
                // it also depends on `rel` itself and on every symlink resolved to get there.
                record_dep(&abs_path);
                let _ = canonicalize_in_execroot_with(fs, execroot, &abs_path, store);
                path_digest(digest, fs, path)
            });
            d.map(|d| (d, deps))
        }),
        None => path_digest(digest, fs, path),
    };
    let local_digest = |path: &PathFragment| local_digest_at(rel, path);
    let Some(r) = remote else {
        return local_digest(&abs_path);
    };

    // With nothing unmaterialized (no remote outputs pending), what is on disk is all there is, so
    // resolving symlinks, looking at the path and digesting it can all be memoized together:
    // later actions that share this input only look it up. Anything else (a path that does not
    // exist locally, or remote state) takes the full path below.
    if let Some(st) = store {
        if r.pending_remote_outputs() == 0 {
            let found = st.get_or_compute_with_deps(rel, || {
                let (d, deps) = with_recorded_deps(|| {
                    record_dep(&abs_path);
                    let canon_abs =
                        match canonicalize_in_execroot_with(fs, execroot, &abs_path, store) {
                            Some((cr, true)) => execroot.get_relative_str(&cr),
                            _ => abs_path.clone(),
                        };
                    fs.stat(&canon_abs, true)
                        .ok()
                        .and_then(|_| path_digest(digest, fs, &canon_abs))
                });
                d.map(|d| (d, deps))
            });
            if found.is_some() {
                return found;
            }
        }
    }

    // An input an earlier action of this build already digested (from local files only, so no
    // remote metadata is involved) is answered from the store before any path is resolved or
    // looked at again. Entries are dropped by the same invalidations that protect every other
    // memoized digest, so this returns what the full path below would.
    if let Some(st) = store {
        if let Some(d) = st.recorded(&format!("\0slow-file\0{rel}")).or_else(|| {
            // A tree digest that involved no remote metadata. It stands only while remote
            // outputs are pending: without any, the local path decides (and rejects some
            // trees the hybrid walk accepts).
            (r.pending_remote_outputs() > 0)
                .then(|| st.recorded(&format!("\0hybrid-tree\0{rel}")))
                .flatten()
        }) {
            return Some(d);
        }
    }

    // `ZEL_ANALYSIS_TIMING`: how often an input takes the full path (remote outputs pending).
    let _slow_span = zel_util::phase_timing::span("ac.hybrid_slow_path");
    let (canon_rel, canon_abs) = match canonicalize_in_execroot_with(fs, execroot, &abs_path, store)
    {
        Some((cr, true)) => {
            let ca = execroot.get_relative_str(&cr);
            (cr, ca)
        }
        _ => (rel.to_string(), abs_path.clone()),
    };

    let remote_children = r.remote_tree_entries(&canon_rel);

    match fs.stat(&canon_abs, true) {
        Ok(st) if st.is_directory => {
            // Even when `canon_rel` has no remaining `lazy` entries of its own (e.g. after
            // `materialize(&[canon_rel])`), a symlink inside the directory may still target an
            // unmaterialized remote artifact elsewhere in `execroot`, so keep consulting
            // `walk_hybrid_dir` whenever any unmaterialized remote outputs exist.
            if remote_children.is_empty() && r.pending_remote_outputs() == 0 {
                return local_digest(&canon_abs);
            }
            hybrid_tree_digest(
                digest, fs, execroot, rel, &canon_rel, &canon_abs, r, check_ttl, store,
            )
        }
        // A file: kept under its own key, which later lookups of this input in a build with
        // pending remote outputs answer first (a directory recorded under `rel` while nothing
        // was pending is not reused there).
        Ok(_) => local_digest_at(&format!("\0slow-file\0{rel}"), &canon_abs),
        Err(_) => {
            if !remote_children.is_empty() {
                return hybrid_tree_digest(
                    digest, fs, execroot, rel, &canon_rel, &canon_abs, r, check_ttl, store,
                );
            }
            if let Some((hash, valid)) = r.remote_file_entry(&canon_rel) {
                return (!check_ttl || valid).then_some(hash);
            }
            None
        }
    }
}

/// Parses a Makefile-style dependency file (`.d`, as written by `gcc -MD`) into the prerequisite
/// paths, mirroring `DependencySet.process`: input must end in a newline; a `:` followed by a
/// space or line break closes the target (anything before the target on a line is ignored);
/// `\\`-newline continuations are removed (joining the surrounding text); `\\ ` is a literal
/// space; `$$` is `$`; `\r` is ignored; and only spaces and newlines separate tokens (a tab is
/// part of a token). A token ending right before a continuation at the very end of the file is
/// dropped, as in Bazel.
pub fn parse_depfile(text: &str) -> Result<Vec<String>, String> {
    if !text.is_empty() && !text.ends_with('\n') {
        return Err("File does not end in a newline".to_string());
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut saw_target = false;
    let mut r = 0;
    while r < chars.len() {
        let c = chars[r];
        r += 1;
        match c {
            ' ' => {
                if saw_target && !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            '\r' => {}
            '\n' => {
                if saw_target && !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                cur.clear();
                saw_target = false;
            }
            ':' => match chars.get(r) {
                Some(' ' | '\n' | '\r') => {
                    if !cur.is_empty() {
                        cur.clear();
                        saw_target = true;
                    }
                }
                _ => cur.push(':'),
            },
            '\\' => match chars.get(r) {
                Some(' ') => {
                    cur.push(' ');
                    r += 1;
                }
                Some('\n') => r += 1,
                Some('\r') => {
                    r += 1;
                    if chars.get(r) == Some(&'\n') {
                        r += 1;
                    }
                }
                _ => cur.push('\\'),
            },
            '$' if chars.get(r) == Some(&'$') => {
                cur.push('$');
                r += 1;
            }
            c => cur.push(c),
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|p| seen.insert(p.clone()));
    Ok(out)
}

fn cpp_compile_roots(spawn: &zel_sandbox::Spawn) -> Vec<PathFragment> {
    let include_header = spawn.mnemonic == "CppCompileHeader";
    spawn
        .inputs
        .iter()
        .filter(|path| !spawn.tool_inputs.contains(path))
        .filter(|path| {
            let name = path.base_name();
            let extension = name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "c" | "cc" | "cpp" | "cxx" | "c++" | "m" | "mm" | "i"
            ) || (include_header
                && matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "h" | "hh" | "hpp" | "hxx"
                ))
        })
        .cloned()
        .collect()
}

/// Adds the command-line extraction threshold unless the action already carries one.
fn with_include_extraction_threshold(
    execution_info: &BTreeMap<String, String>,
    threshold: Option<u64>,
) -> BTreeMap<String, String> {
    let mut info = execution_info.clone();
    if let Some(threshold) = threshold {
        info.entry("zel-include-extraction-threshold".to_string())
            .or_insert_with(|| threshold.to_string());
    }
    info
}

/// Runs `grep-includes` extractions as `GrepIncludes` spawns through the strategy registry
/// (`SpawnIncludeScanner.extractInclusions`), so a remote executor can read headers that exist
/// only in the remote cache.
struct GrepSpawnRunner<'a> {
    runtime: &'a Arc<ExecRuntime>,
    execroot: &'a PathFragment,
    fs: &'a dyn FileSystem,
    reporter: &'a Reporter,
}

impl<'a> GrepSpawnRunner<'a> {
    /// `Some` only when the build executes remotely; local-only builds run the tool directly.
    fn for_runtime(
        runtime: Option<&'a Arc<ExecRuntime>>,
        execroot: &'a PathFragment,
        fs: &'a dyn FileSystem,
        reporter: &'a Reporter,
    ) -> Option<Self> {
        let runtime = runtime?;
        if runtime.remote.is_none() || !runtime.registry.remote_exec_enabled() {
            return None;
        }
        Some(Self {
            runtime,
            execroot,
            fs,
            reporter,
        })
    }

    /// `command` is `[grep-includes, <input>, <output>, <c++|swig>]`.
    fn run(&self, command: &[String]) -> io::Result<()> {
        let [tool, input, output, ..] = command else {
            return Err(io::Error::other("malformed grep-includes command"));
        };
        let spawn = zel_sandbox::Spawn {
            mnemonic: "GrepIncludes".to_string(),
            owner_label: String::new(),
            argv: command.to_vec(),
            inputs: vec![PathFragment::create(tool), PathFragment::create(input)],
            tool_inputs: vec![PathFragment::create(tool)],
            outputs: vec![output.as_str().into()],
            ..Default::default()
        };
        let description = format!("Extracting include lines from {input}");
        match self
            .runtime
            .execute(&spawn, &description, self.execroot, self.fs, self.reporter)
        {
            // The extraction output is tiny and read right back, so fetch it even when
            // `--remote_download_outputs` leaves intermediate outputs in the remote cache.
            Ok(Ok(result)) if result.exit_code == 0 => self
                .runtime
                .materialize_remote_outputs(
                    std::slice::from_ref(output),
                    self.execroot.path_string(),
                )
                .map(|_| ())
                .map_err(io::Error::other),
            Ok(Ok(result)) => Err(io::Error::other(format!(
                "exit status {}",
                result.exit_code
            ))),
            Ok(Err(error)) => Err(error),
            Err(message) => Err(io::Error::other(message)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_compile_inputs(
    mnemonic: &str,
    argv: &[String],
    execution_info: &BTreeMap<String, String>,
    inputs: &[Artifact],
    tools: &[Artifact],
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    spawn_runner: Option<&GrepSpawnRunner<'_>>,
) -> Option<std::collections::HashSet<PathFragment>> {
    if !execution_info.contains_key("zel-include-scanning") {
        return None;
    }
    let spawn = zel_sandbox::Spawn {
        mnemonic: mnemonic.to_string(),
        argv: argv.to_vec(),
        inputs: inputs
            .iter()
            .map(|input| input.exec_path.clone().into_fragment())
            .collect(),
        tool_inputs: tools
            .iter()
            .map(|tool| tool.exec_path.clone().into_fragment())
            .collect(),
        execution_info: execution_info.clone(),
        ..Default::default()
    };
    let roots = cpp_compile_roots(&spawn);
    if roots.is_empty() {
        return None;
    }
    // Optional `INCLUDE_HINTS` file (exec-root relative); an unreadable or malformed file keeps
    // the full input set.
    let hints = match execution_info.get("zel-include-hints") {
        Some(path) if !path.is_empty() => {
            // The hints file must be a declared input so its producer ran and changes are tracked.
            if !inputs
                .iter()
                .any(|input| input.exec_path.path_string() == path)
            {
                return None;
            }
            let Ok(bytes) = fs.read_file(&execroot.get_relative_str(path)) else {
                return None;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                return None;
            };
            let Ok(hints) = include_scanning::IncludeHints::parse(&text) else {
                return None;
            };
            hints
        }
        _ => include_scanning::IncludeHints::empty(),
    };
    // Files over `zel-include-extraction-threshold` bytes (0 = all files) are extracted by running
    // the toolchain's `grep-includes` (`zel-grep-includes`) instead of the in-process parser.
    let run_tool = |command: &[String]| -> std::io::Result<()> {
        // With a remote executor the extraction runs as a `GrepIncludes` spawn through the
        // strategy registry (`SpawnIncludeScanner`), so generated headers that only exist in the
        // remote cache never have to be downloaded.
        if let Some(runner) = spawn_runner {
            return runner.run(command);
        }
        // Resolve the tool against the exec root (not the server's directory) and run it with a
        // minimal environment.
        let tool = execroot.get_relative_str(&command[0]);
        let status = std::process::Command::new(tool.path_string())
            .args(&command[1..])
            .current_dir(execroot.path_string())
            .env_clear()
            .envs(
                ["PATH", "SystemRoot", "PATHEXT", "TMPDIR", "TEMP", "TMP"]
                    .into_iter()
                    .filter_map(|name| std::env::var(name).ok().map(|value| (name, value))),
            )
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("exit status {status}")))
        }
    };
    let grep = include_scanning::GrepIncludesExtractor {
        grep_includes: execution_info
            .get("zel-grep-includes")
            .cloned()
            .unwrap_or_default(),
        file_type: "c++",
        run: &run_tool,
    };
    let threshold = execution_info
        .get("zel-include-extraction-threshold")
        .and_then(|value| value.parse::<u64>().ok());
    // The extraction tool must be a declared tool of the action.
    let grep_declared = tools
        .iter()
        .chain(inputs.iter())
        .any(|tool| tool.exec_path.path_string() == grep.grep_includes);
    let threshold_extractor = include_scanning::ThresholdIncludeExtractor {
        threshold: threshold.unwrap_or(0),
        remote: &grep,
        // A remote spawn trusts `grep-includes`; reading a visible remote header here would
        // download it.
        parse_readable_locally: spawn_runner.is_none(),
    };
    let extractor: &dyn include_scanning::IncludeExtractor = if threshold.is_some() && grep_declared
    {
        &threshold_extractor
    } else {
        &include_scanning::LocalIncludeExtractor
    };
    let Ok(reachable) = include_scanning::scan_transitive_includes_with(
        fs,
        execroot,
        &spawn.argv,
        &roots,
        &spawn.inputs,
        &hints,
        extractor,
    ) else {
        return None;
    };
    Some(reachable)
}

fn prune_scanned_include_inputs(
    spawn: &mut zel_sandbox::Spawn,
    reachable: Option<&std::collections::HashSet<PathFragment>>,
) {
    let Some(reachable) = reachable else {
        return;
    };
    spawn.inputs.retain(|path| {
        !include_scanning::is_prunable_header(path)
            || reachable.contains(path)
            || spawn.tool_inputs.contains(path)
    });
}

/// The parts of `action` that define it for the action cache key. Deferred arguments contribute
/// their structural fingerprint; the executor uses [`action_key_parts_with`] to key them by the
/// strings they expand to.
pub fn action_key_parts(action: &ActionAnalysisMetadata) -> ActionKeyParts {
    action_key_parts_with(action, &|deferred| deferred.fingerprint())
}

/// [`action_key_parts`] with the contribution of a deferred argument list chosen by the caller.
pub fn action_key_parts_with(
    action: &ActionAnalysisMetadata,
    deferred_key: &dyn Fn(&zel_analysis::args::DeferredArgs) -> String,
) -> ActionKeyParts {
    action_key_parts_with_inputs(action, &action.inputs(), deferred_key)
}

/// [`action_key_parts_with`] for a caller that has flattened the action's inputs already.
pub fn action_key_parts_with_inputs(
    action: &ActionAnalysisMetadata,
    inputs: &[Artifact],
    deferred_key: &dyn Fn(&zel_analysis::args::DeferredArgs) -> String,
) -> ActionKeyParts {
    let mut p = ActionKeyParts {
        mnemonic: action.mnemonic().to_string(),
        input_paths: inputs
            .iter()
            .map(|a| a.exec_path.path_string().to_string())
            .collect(),
        output_paths: action
            .outputs()
            .iter()
            .map(|a| a.exec_path.path_string().to_string())
            .collect(),
        ..Default::default()
    };
    p.input_paths.sort();
    match action {
        ActionAnalysisMetadata::SpawnAction {
            argv,
            env,
            inherited_env,
            unset_env,
            execution_info,
            unused_inputs_list,
            ..
        } => {
            p.kind = ActionKind::Spawn;
            p.command_line = argv.clone();
            p.env = (**env).clone();
            p.inherited_env = inherited_env.iter().cloned().collect();
            p.unset_env = unset_env.iter().cloned().collect();
            p.execution_info = (**execution_info).clone();
            if let Some(u) = unused_inputs_list {
                let s = u.exec_path.path_string();
                p.payload.extend_from_slice(b"unused_inputs_list\0");
                p.payload.extend_from_slice(&(s.len() as u64).to_le_bytes());
                p.payload.extend_from_slice(s.as_bytes());
            }
        }
        ActionAnalysisMetadata::FileWriteAction {
            content,
            is_executable,
            param_file_spec,
            ..
        } => {
            p.kind = ActionKind::FileWrite;
            p.payload = content.clone();
            p.payload.push(*is_executable as u8);
            if let Some(spec) = param_file_spec {
                p.payload.push(spec.format as u8);
                p.payload.push(spec.flags_only as u8);
                p.payload
                    .extend_from_slice(&(spec.args.len() as u32).to_le_bytes());
                for item in &spec.args {
                    p.payload
                        .extend_from_slice(&(item.len() as u32).to_le_bytes());
                    p.payload.extend_from_slice(item.as_bytes());
                }
                p.payload
                    .extend_from_slice(&(spec.flag_groups.len() as u32).to_le_bytes());
                for &(s, e) in &spec.flag_groups {
                    p.payload.extend_from_slice(&(s as u32).to_le_bytes());
                    p.payload.extend_from_slice(&(e as u32).to_le_bytes());
                }
                if let Some(deferred) = &spec.deferred {
                    p.payload
                        .extend_from_slice(deferred_key(deferred).as_bytes());
                }
            }
        }
        ActionAnalysisMetadata::SourceSymlinkManifestAction { spec, inputs, .. } => {
            p.kind = ActionKind::SourceSymlinkManifest;
            p.payload
                .extend_from_slice(&(spec.workspace_name.len() as u32).to_le_bytes());
            p.payload.extend_from_slice(spec.workspace_name.as_bytes());
            p.payload.push(spec.legacy_external_runfiles as u8);
            p.payload
                .extend_from_slice(&(spec.entries.len() as u32).to_le_bytes());
            for (k, v) in &spec.entries {
                p.payload.extend_from_slice(&(k.len() as u32).to_le_bytes());
                p.payload.extend_from_slice(k.as_bytes());
                p.payload.extend_from_slice(&(v.len() as u32).to_le_bytes());
                p.payload.extend_from_slice(v.as_bytes());
            }
            let mut unresolved: Vec<&str> = inputs
                .iter()
                .filter(|a| a.is_unresolved_symlink)
                .map(|a| a.exec_path.path_string())
                .collect();
            unresolved.sort_unstable();
            p.payload
                .extend_from_slice(&(unresolved.len() as u32).to_le_bytes());
            for u in unresolved {
                p.payload.extend_from_slice(&(u.len() as u32).to_le_bytes());
                p.payload.extend_from_slice(u.as_bytes());
            }
        }
        ActionAnalysisMetadata::SymlinkAction { input_path, .. } => {
            p.kind = ActionKind::Symlink;
            p.payload = input_path.path_string().as_bytes().to_vec();
        }
        ActionAnalysisMetadata::TemplateExpansionAction { substitutions, .. } => {
            p.kind = ActionKind::Template;
            for (k, v) in substitutions {
                p.payload.extend_from_slice(k.as_bytes());
                p.payload.push(0);
                p.payload.extend_from_slice(v.as_bytes());
                p.payload.push(0);
            }
        }
        ActionAnalysisMetadata::BuildInfoTranslateAction {
            template,
            status_file,
            is_volatile,
            translator,
            ..
        } => {
            p.kind = ActionKind::BuildInfoTranslate;
            p.payload
                .extend_from_slice(template.exec_path.path_string().as_bytes());
            p.payload.push(0);
            p.payload
                .extend_from_slice(status_file.exec_path.path_string().as_bytes());
            p.payload.push(*is_volatile as u8);
            p.payload.extend_from_slice(translator.key.as_bytes());
        }
        ActionAnalysisMetadata::MapDirectoryAction(spec) => {
            fn push_str(buf: &mut Vec<u8>, s: &str) {
                buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
                buf.extend_from_slice(s.as_bytes());
            }
            p.kind = ActionKind::MapDirectory;
            p.env = spec.env.clone();
            p.inherited_env = spec.inherited_env.iter().cloned().collect();
            p.unset_env = spec.unset_env.iter().cloned().collect();
            p.execution_info = spec.execution_info.clone();
            push_str(&mut p.payload, &spec.expanded_mnemonic);
            push_str(&mut p.payload, &spec.expander.key_fingerprint());
            p.payload
                .extend_from_slice(&(spec.input_directories.len() as u64).to_le_bytes());
            for (k, dir) in &spec.input_directories {
                push_str(&mut p.payload, k);
                push_str(&mut p.payload, dir.exec_path.path_string());
            }
            p.payload
                .extend_from_slice(&(spec.output_directories.len() as u64).to_le_bytes());
            for (k, dir) in &spec.output_directories {
                push_str(&mut p.payload, k);
                push_str(&mut p.payload, dir.exec_path.path_string());
            }
            p.payload
                .extend_from_slice(&(spec.tools.len() as u64).to_le_bytes());
            for tool in &spec.tools {
                push_str(&mut p.payload, tool.exec_path.path_string());
            }
        }
    }
    p
}

/// Executes an action with `CompactPersistentActionCache` checking (no subcommand/verbose options).
pub fn execute_action(
    action: &ActionAnalysisMetadata,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    action_cache: &CompactPersistentActionCache,
    reporter: &Reporter,
    announce_subcommands: bool,
) -> io::Result<ActionExecutionOutcome> {
    execute_action_with(
        action,
        execroot,
        fs,
        action_cache,
        reporter,
        &ExecOptions {
            announce_subcommands,
            ..Default::default()
        },
    )
}

/// Executes an `ActionAnalysisMetadata` honoring `ExecOptions`. Non-zero exits, timeouts, missing
/// inputs and missing declared outputs yield an outcome with `failure` set (Bazel's
/// `ActionExecutionException` semantics); declared outputs of failed actions are removed and
/// their action-cache entries dropped.
/// Recursively lists all non-directory entries beneath `<execroot>/<dir>` through the action VFS,
/// returning sorted execroot-relative paths normalized with `/` separators on all platforms.
fn expand_tree_dir_via_fs(
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    dir: &str,
    remote: Option<&RemoteSpawnRunner>,
) -> Result<Vec<String>, String> {
    let _timing = zel_util::phase_timing::span("exec.tree_listing");
    let dir_norm = dir.replace('\\', "/").trim_end_matches('/').to_string();
    let root = execroot.get_relative(&PathFragment::create(&dir_norm));
    let remote_entries = remote
        .map(|r| r.remote_tree_entries(&dir_norm))
        .unwrap_or_default();
    record_dep(&root);
    match resolve_symlink_path(fs, &root) {
        Ok(real) => record_dep(&real),
        Err(_) => DIGEST_DEPS.with(|d| *d.borrow_mut() = None),
    }
    let mut files = std::collections::BTreeSet::new();
    let mut stack: Vec<(PathFragment, String)> = if fs.exists(&root, true) {
        vec![(root.clone(), dir_norm.clone())]
    } else if remote_entries.is_empty() {
        return Err(format!(
            "cannot expand directory '{dir_norm}': directory does not exist"
        ));
    } else {
        Vec::new()
    };
    while let Some((abs_dir, rel_prefix)) = stack.pop() {
        let entries = fs
            .readdir(&abs_dir)
            .map_err(|e| format!("cannot expand directory '{dir_norm}': {e}"))?;
        for entry in entries {
            let child_abs = abs_dir.get_relative_str(&entry.name);
            let child_rel = if rel_prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{rel_prefix}/{}", entry.name)
            };
            let is_dir = match entry.dirent_type {
                zel_vfs::DirentType::Directory => true,
                zel_vfs::DirentType::Symlink | zel_vfs::DirentType::Unknown => fs
                    .stat(&child_abs, true)
                    .map(|st| st.is_directory)
                    .unwrap_or(false),
                zel_vfs::DirentType::File => false,
            };
            if !is_dir && entry.dirent_type == zel_vfs::DirentType::Symlink {
                // A dangling link: its target may be a directory known only by digest that is
                // materialized later, so the listing cannot be kept or shared.
                if fs.stat(&child_abs, true).is_err() {
                    DIGEST_DEPS.with(|d| *d.borrow_mut() = None);
                }
            }
            if is_dir && entry.dirent_type != zel_vfs::DirentType::Directory {
                // A symlinked directory: its target may live anywhere.
                match resolve_symlink_path(fs, &child_abs) {
                    Ok(real) => record_dep(&real),
                    Err(_) => DIGEST_DEPS.with(|d| *d.borrow_mut() = None),
                }
            }
            if is_dir {
                stack.push((child_abs, child_rel));
            } else {
                files.insert(child_rel);
            }
        }
    }
    for (rel, _, _) in remote_entries {
        let path = format!("{dir_norm}/{rel}");
        let mut ancestor = execroot.get_relative_str(&path);
        let mut shadowed = false;
        while let Some(parent) = ancestor.parent_directory() {
            if parent == root {
                break;
            }
            if let Ok(stat) = fs.stat(&parent, true) {
                if !stat.is_directory {
                    shadowed = true;
                    break;
                }
            }
            ancestor = parent;
        }
        if !shadowed {
            files.insert(path);
        }
    }
    Ok(files.into_iter().collect())
}

/// Lists the files of a tree artifact (once per build through the output metadata store).
fn list_tree_dir(
    opts: &ExecOptions,
    fs: &dyn FileSystem,
    execroot: &PathFragment,
    remote: Option<&RemoteSpawnRunner>,
    dir: &str,
) -> Result<Vec<String>, String> {
    // The remote runner only adds files known by digest below the directory: without any, listing
    // the directory is the same as without a runner (and can be shared between actions).
    let remote = remote.filter(|r| {
        let norm = dir.replace('\\', "/");
        r.has_remote_tree_entries(norm.trim_end_matches('/'))
    });
    match (opts.output_metadata.as_deref(), remote) {
        // Every consumer of a tree artifact expands it; list it once per build.
        (Some(store), None) => {
            // With skipping on, a listing is kept from build to build while nothing under the
            // directory changed (`action_verdicts`).
            let token = if action_verdicts::skip_enabled() {
                match action_verdicts::tree_listing(fs, execroot, dir) {
                    Ok(listing) => return Ok(listing.as_ref().clone()),
                    Err(token) => token,
                }
            } else {
                None
            };
            let tracked = std::cell::Cell::new(false);
            let listing = store.get_or_compute_listing_with_deps(dir, || {
                let (r, deps) =
                    with_recorded_deps(|| expand_tree_dir_via_fs(fs, execroot, dir, None));
                tracked.set(deps.is_some());
                r.map(|l| (l, deps))
            });
            if let (Some(token), Ok(l), true) = (token, &listing, tracked.get()) {
                action_verdicts::remember_tree_listing(execroot, dir, token, Arc::clone(l));
            }
            listing.map(|l| l.as_ref().clone())
        }
        _ => expand_tree_dir_via_fs(fs, execroot, dir, remote),
    }
}

/// Lowered actions of deferred command lines by [`deferred_expansion_key`].
static DEFERRED_EXPANSIONS: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, DeferredExpansion>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// The lowered actions of one expansion, with the pins that keep the functions of its key alive
/// so that an address in a key is never reused.
type DeferredExpansion = (zel_analysis::args::Pins, Arc<Vec<ActionAnalysisMetadata>>);

/// Upper bound on [`DEFERRED_EXPANSIONS`]; the map is emptied when it is reached.
const DEFERRED_EXPANSIONS_MAX: usize = 50_000;

/// Identifies one expansion of `original`: the action's key (which covers its deferred arguments
/// and their `map_each` callbacks) and the contents of every tree input, the only other things
/// the expansion reads. `None` if a tree cannot be listed; the caller then expands, and reports
/// the error, as before. The functions are identified by address, not by their code, which is
/// costly to fingerprint: the key is only good in this process, and the pins returned with it
/// keep those addresses unique.
fn deferred_expansion_key(
    original: &zel_analysis::action::Action,
    list_tree: &dyn Fn(&str) -> Result<Vec<String>, String>,
) -> Option<(String, zel_analysis::args::Pins)> {
    let _timing = zel_util::phase_timing::span("exec.deferred_memo_key");
    let mut pins = zel_analysis::args::Pins::new();
    let mut fp = zel_util::Fingerprint::new();
    {
        let _key = zel_util::phase_timing::span("exec.deferred_action_key");
        fp.add_str(&original.key_with_deferred(&mut |deferred| {
            let (identity, deferred_pins) = deferred.identity();
            pins.extend(deferred_pins);
            identity
        }));
        // Expansion copies the action's owner onto the files of its trees, where `map_each`
        // can read it; `key()` does not cover it.
        fp.add_str(&format!("{:?}", original.owner));
    }
    for input in original.inputs.iter().filter(|i| i.is_tree_artifact) {
        let path = input.exec_path.path_string();
        let listing = list_tree(path).ok()?;
        let _hash = zel_util::phase_timing::span("exec.deferred_listing_hash");
        // The whole tree artifact (owner, root, path) is read by `map_each`, not only its path.
        fp.add_str(&format!("{input:?}"))
            .add_u64(listing.len() as u64);
        fp.add_strings(listing.iter());
    }
    Some((fp.hex_digest_and_reset(), pins))
}

pub fn execute_action_with(
    action: &ActionAnalysisMetadata,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    action_cache: &CompactPersistentActionCache,
    reporter: &Reporter,
    opts: &ExecOptions,
) -> io::Result<ActionExecutionOutcome> {
    execute_action_with_rewind(
        action,
        execroot,
        fs,
        action_cache,
        reporter,
        opts,
        false,
        None,
    )
}

thread_local! {
    /// Where the outputs of the action about to run resolve (see `store_invalidation_paths`),
    /// recorded by `execute_action_inner` just before the action runs.
    static PRE_RUN_RESOLVED: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `execute_action_inner`, then drops every memoized artifact digest if the action ran or
/// failed (it may have rewritten outputs, including ones reachable through symlinks or nested
/// inside tree artifacts). Up-to-date actions touch nothing, so a warm build keeps its store.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_action_with_rewind(
    action: &ActionAnalysisMetadata,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    action_cache: &CompactPersistentActionCache,
    reporter: &Reporter,
    opts: &ExecOptions,
    force_rewind: bool,
    implicit_generated_input: Option<&PathFragment>,
) -> io::Result<ActionExecutionOutcome> {
    // Where the outputs resolved before the action ran is only needed if it runs: the inner
    // function records it just before that point (`PRE_RUN_RESOLVED`). An action found up to date
    // (or skipped) does not pay for resolving its outputs.
    let saved_pre_run = PRE_RUN_RESOLVED.with(|c| c.borrow_mut().take());
    // An action without declared outputs has no cache check to record it in.
    if opts.output_metadata.is_some() && action.outputs().is_empty() {
        let resolved = store_invalidation_paths(action, execroot, fs, opts);
        PRE_RUN_RESOLVED.with(|c| *c.borrow_mut() = Some(resolved));
    }
    let verdict_mark = action_verdicts::mark();
    let result = execute_action_inner(
        action,
        execroot,
        fs,
        action_cache,
        reporter,
        opts,
        force_rewind,
        implicit_generated_input,
    );
    if action_verdicts::enabled() {
        let discovered = action
            .outputs()
            .first()
            .and_then(|primary| action_cache.get_entry(primary.exec_path.path_string()))
            .map(|e| e.discovered_inputs.clone())
            .unwrap_or_default();
        action_verdicts::finish(
            verdict_mark,
            fs,
            execroot,
            matches!(&result, Ok(o) if o.succeeded()),
            !matches!(&result, Ok(o) if o.cache_hit),
            &discovered,
            &action
                .outputs()
                .iter()
                .map(|o| o.exec_path.path_string().to_string())
                .collect::<Vec<_>>(),
        );
    }
    let resolved_before = PRE_RUN_RESOLVED
        .with(|c| c.borrow_mut().take())
        .unwrap_or_default();
    PRE_RUN_RESOLVED.with(|c| *c.borrow_mut() = saved_pre_run);
    let _store_span = zel_util::phase_timing::span("exec.invalidate_store");
    if let Some(store) = opts.output_metadata.as_deref() {
        if !matches!(&result, Ok(o) if o.cache_hit) {
            invalidate_store_for_action(store, action, execroot, fs, opts, &resolved_before);
        }
    }
    result
}

/// Drops the memoized digests an action that ran (or failed) may have invalidated: those derived
/// from paths overlapping its declared outputs. A `MapDirectoryAction` also runs sub-actions with
/// outputs of their own, so it drops everything.
fn invalidate_store_for_action(
    store: &artifact_metadata::ArtifactMetadataStore,
    action: &ActionAnalysisMetadata,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    opts: &ExecOptions,
    resolved_before: &[String],
) {
    if matches!(action, ActionAnalysisMetadata::MapDirectoryAction(_)) {
        store.invalidate_all();
        return;
    }
    let mut paths = store_invalidation_paths(action, execroot, fs, opts);
    // A write-through symlink may be gone after the action (it failed, or replaced the link), so
    // the locations resolved before it ran count too.
    paths.extend(resolved_before.iter().cloned());
    store.invalidate_outputs(&paths);
}

/// The paths an action may change: its declared outputs, the tool runfiles trees that running
/// it rebuilds (not declared outputs), and where each of those currently resolves to, because
/// an action can write through a symlink left at (or above) such a path.
fn store_invalidation_paths(
    action: &ActionAnalysisMetadata,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    opts: &ExecOptions,
) -> Vec<String> {
    let mut raw: Vec<PathFragment> = action
        .outputs()
        .iter()
        .map(|o| execroot.get_relative_str(o.exec_path.path_string()))
        .collect();
    if let ActionAnalysisMetadata::SpawnAction { tools, .. } = action {
        for tp in tools {
            if opts.tool_runfiles.get(tp.exec_path.path_string()).is_some() {
                let abs = execroot.get_relative_str(tp.exec_path.path_string());
                raw.push(PathFragment::create(&format!(
                    "{}.runfiles",
                    abs.path_string()
                )));
                raw.push(PathFragment::create(&format!(
                    "{}.runfiles_manifest",
                    abs.path_string()
                )));
            }
        }
    }
    let mut paths = Vec::with_capacity(raw.len());
    for abs in raw {
        if let Ok(real) = resolve_symlink_path(fs, &abs) {
            if real != abs {
                paths.push(real.path_string().to_string());
            }
        }
        paths.push(abs.path_string().to_string());
    }
    paths
}

#[allow(clippy::too_many_arguments)]
fn execute_action_inner(
    action: &ActionAnalysisMetadata,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    action_cache: &CompactPersistentActionCache,
    reporter: &Reporter,
    opts: &ExecOptions,
    force_rewind: bool,
    implicit_generated_input: Option<&PathFragment>,
) -> io::Result<ActionExecutionOutcome> {
    let digest = opts.digest;
    let outputs = action.outputs();
    let started = std::time::Instant::now();
    let deferred_span = zel_util::phase_timing::span("exec.deferred_command_line");
    if let ActionAnalysisMetadata::SpawnAction {
        deferred_command_line: Some(original),
        ..
    } = action
    {
        let remote = opts.runtime.as_ref().and_then(|rt| rt.remote.as_deref());
        let tree_check_span = zel_util::phase_timing::span("exec.deferred_tree_inputs");
        let missing: Vec<String> = original
            .inputs
            .iter()
            .filter(|input| {
                input.is_tree_artifact
                    && !input.is_source
                    && !exists_in_action_fs(
                        fs,
                        execroot,
                        input.exec_path.path_string(),
                        true,
                        remote,
                    )
            })
            .map(|input| input.exec_path.path_string().to_string())
            .collect();
        drop(tree_check_span);
        if !missing.is_empty() {
            for output in &outputs {
                delete_path_recursive(fs, &execroot.get_relative(&output.exec_path));
            }
            // Outputs were removed outside the cache-miss path, so memoized digests (and the
            // existence they imply) of anything that may have been among them are stale.
            if let Some(store) = opts.output_metadata.as_deref() {
                store.invalidate_all();
            }
            action_cache.remove_all(outputs.iter().map(|o| o.exec_path.path_string()));
            let detail = if opts.rewind_lost_inputs {
                "attempting action rewinding"
            } else {
                "action rewinding is disabled"
            };
            return Ok(ActionExecutionOutcome {
                cache_hit: false,
                exit_code: 1,
                stdout: Vec::new(),
                stderr: Vec::new(),
                failure: Some(ActionFailure {
                    messages: vec![format!(
                        "ERROR: {}: Unexpected lost inputs ({detail}): {}",
                        build_file_location(opts.workspace_dir.as_ref(), action.owner()),
                        missing.join(", ")
                    )],
                    exit_code: 1,
                    catastrophic: false,
                    lost_inputs: if opts.rewind_lost_inputs {
                        missing
                    } else {
                        Vec::new()
                    },
                }),
                wall_time_ms: started.elapsed().as_millis() as u64,
                runner: None,
                progress: String::new(),
                spawn_status: None,
                spawn_digest: None,
                executor_hostname: None,
            });
        }
        let expand_span = zel_util::phase_timing::span("exec.deferred_expand");
        let list_tree = |dir: &str| list_tree_dir(opts, fs, execroot, remote, dir);
        // The expansion (Starlark `map_each` callbacks, tree directory contents) and the lowering
        // are pure functions of the action and the contents of its tree inputs, and only decide
        // what the lowered actions look like. A repeat build that reuses its analysis finds the
        // same action and the same listings, so it reuses the lowered actions instead of running
        // the callbacks again (Bazel keys such actions without expanding the command line).
        let memo_key = deferred_expansion_key(original, &list_tree);
        let memoized = memo_key.as_ref().and_then(|(k, _)| {
            DEFERRED_EXPANSIONS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(k)
                .map(|(_, lowered)| lowered.clone())
        });
        let lowered_actions = match memoized {
            Some(lowered) => lowered,
            None => {
                let expanded = match original.expand_command_line(&list_tree) {
                    Ok(expanded) => expanded,
                    Err(message) => {
                        for output in &outputs {
                            delete_path_recursive(fs, &execroot.get_relative(&output.exec_path));
                        }
                        if let Some(store) = opts.output_metadata.as_deref() {
                            store.invalidate_all();
                        }
                        action_cache.remove_all(outputs.iter().map(|o| o.exec_path.path_string()));
                        return Ok(ActionExecutionOutcome {
                            cache_hit: false,
                            exit_code: 1,
                            stdout: Vec::new(),
                            stderr: Vec::new(),
                            failure: Some(ActionFailure {
                                messages: vec![format!(
                                    "ERROR: {}: {} failed: {message}",
                                    build_file_location(
                                        opts.workspace_dir.as_ref(),
                                        action.owner()
                                    ),
                                    action.mnemonic()
                                )],
                                exit_code: 1,
                                catastrophic: false,
                                lost_inputs: Vec::new(),
                            }),
                            wall_time_ms: started.elapsed().as_millis() as u64,
                            runner: None,
                            progress: String::new(),
                            spawn_status: None,
                            spawn_digest: None,
                            executor_hostname: None,
                        });
                    }
                };
                let lowered = Arc::new(expanded.lower());
                if let Some((k, pins)) = memo_key {
                    let mut memo = DEFERRED_EXPANSIONS
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if memo.len() >= DEFERRED_EXPANSIONS_MAX {
                        memo.clear();
                    }
                    memo.insert(k, (pins, lowered.clone()));
                }
                lowered
            }
        };
        drop(expand_span);
        let mut outcome = ActionExecutionOutcome::ok(false);
        for lowered in lowered_actions.iter() {
            outcome = execute_action_with(lowered, execroot, fs, action_cache, reporter, opts)?;
            if outcome.failure.is_some() {
                break;
            }
        }
        return Ok(outcome);
    }
    drop(deferred_span);
    let ac_check = zel_util::phase_timing::span("exec.cache_check");
    let abs = |p: &PathFragment| execroot.get_relative(p);

    let key_span = zel_util::phase_timing::span("ac.key");
    // Deferred arguments are keyed by the strings they expand to, as Bazel keys `map_each`; if
    // they cannot be expanded yet (a missing tree) the structural fingerprint stands in.
    let action_inputs_for_key = action.inputs();
    let mut parts = action_key_parts_with_inputs(action, &action_inputs_for_key, &|deferred| {
        let remote = opts.runtime.as_ref().and_then(|rt| rt.remote.as_deref());
        let list_tree = |dir: &str| list_tree_dir(opts, fs, execroot, remote, dir);
        deferred
            .expanded_digest(&action_inputs_for_key, &list_tree)
            .unwrap_or_else(|_| deferred.fingerprint())
    });
    parts.action_execution_salt = opts.action_execution_salt.clone();
    parts.path_mapping_guid = zel_sandbox::path_mappers::fingerprint_contribution(
        zel_sandbox::path_mappers::effective_output_paths_mode(
            opts.output_paths_mode,
            &parts.mnemonic,
            &parts.execution_info,
        ),
    )
    .map(str::to_string);
    if let Some(rt) = &opts.runtime {
        if let Some(remote) = &rt.remote {
            parts.remote_cache_enabled = remote.has_cache();
            parts.remote_default_exec_properties = remote.opts.default_exec_properties.clone();
        }
    }
    let action_key = action_cache.compute_action_key(&parts);
    drop(key_span);
    // `ActionCacheChecker.computeEffectiveEnvironment`: the values of the inherited variables
    // that exist in the client environment.
    let used_client_env: BTreeMap<String, String> = match action {
        ActionAnalysisMetadata::SpawnAction { inherited_env, .. } => {
            windows_env::used_client_env_for_os(inherited_env, &opts.client_env, cfg!(windows))
        }
        ActionAnalysisMetadata::MapDirectoryAction(spec) => windows_env::used_client_env_for_os(
            &spec.inherited_env,
            &opts.client_env,
            cfg!(windows),
        ),
        _ => BTreeMap::new(),
    };
    let env_digest = action_cache.client_env_digest(&used_client_env);
    let declared_inputs: Vec<String> = parts.input_paths;
    let mut tool_rf_entries: Vec<(String, Option<String>)> = Vec::new();
    let action_tools: &[Artifact] = match action {
        ActionAnalysisMetadata::SpawnAction { tools, .. } => tools,
        ActionAnalysisMetadata::MapDirectoryAction(spec) => &spec.tools,
        _ => &[],
    };
    for tp in action_tools {
        if let Some(spec) = opts.tool_runfiles.get(tp.exec_path.path_string()) {
            for (rf_path, target) in &spec.entries {
                tool_rf_entries.push((
                    format!("runfiles:{}:{}", tp.exec_path.path_string(), rf_path),
                    Some(target.clone()),
                ));
            }
        }
    }
    let action_inputs = &action_inputs_for_key;
    let constant_metadata_paths: std::collections::HashSet<&str> = action_inputs
        .iter()
        .filter(|a| a.is_constant_metadata)
        .map(|a| a.exec_path.path_string())
        .collect();
    let unresolved_symlink_inputs: std::collections::HashSet<&str> = action_inputs
        .iter()
        .filter(|a| a.is_unresolved_symlink)
        .map(|a| a.exec_path.path_string())
        .collect();
    let source_by_exec: std::collections::HashMap<&str, &Artifact> = action_inputs
        .iter()
        .filter(|a| a.is_source && !a.is_tree_artifact && !a.is_unresolved_symlink)
        .map(|a| (a.exec_path.path_string(), a))
        .collect();
    let scan_span = zel_util::phase_timing::span("ac.include_scan");
    let include_scan_reachable = match action {
        ActionAnalysisMetadata::SpawnAction {
            mnemonic,
            argv,
            execution_info,
            ..
        } => scan_compile_inputs(
            mnemonic,
            argv,
            &with_include_extraction_threshold(execution_info, opts.include_extraction_threshold),
            action_inputs,
            action_tools,
            execroot,
            fs,
            GrepSpawnRunner::for_runtime(opts.runtime.as_ref(), execroot, fs, reporter).as_ref(),
        ),
        _ => None,
    };
    drop(scan_span);
    let remote_runner = opts.runtime.as_ref().and_then(|rt| rt.remote.as_deref());
    let builtin_ijar_exe = match action {
        ActionAnalysisMetadata::SpawnAction { argv, mnemonic, .. }
            if should_run_builtin_ijar(mnemonic, argv, execroot, fs, remote_runner) =>
        {
            argv.first().map(String::as_str)
        }
        _ => None,
    };
    // Cleared once the action is committed to running: from then on its own sub-actions and
    // post-execution digests (discovered inputs) must observe the filesystem, not the store.
    let memoize_inputs = std::cell::Cell::new(true);
    let missing_generated_inputs = || -> Vec<String> {
        let mut missing: Vec<String> = action_inputs
            .iter()
            .filter(|input| {
                !input.is_source
                    && builtin_ijar_exe != Some(input.exec_path.path_string())
                    // A digest recorded for the input in this build means it was there then, and
                    // anything that removes an output also drops its entry.
                    && !opts
                        .output_metadata
                        .as_deref()
                        .filter(|_| memoize_inputs.get())
                        .is_some_and(|st| st.contains(input.exec_path.path_string()))
                    && !exists_in_action_fs(
                        fs,
                        execroot,
                        input.exec_path.path_string(),
                        !input.is_unresolved_symlink,
                        remote_runner,
                    )
            })
            .map(|input| input.exec_path.path_string().to_string())
            .collect();
        if let Some(input) = implicit_generated_input {
            if !exists_in_action_fs(fs, execroot, input.path_string(), true, remote_runner) {
                missing.push(input.path_string().to_string());
            }
        }
        missing
    };
    let input_digest_with = |p: &str, check_ttl: bool| -> Option<String> {
        let _timing = zel_util::phase_timing::span("ac.input_digest");
        let lookup_hybrid = || {
            let _generated = zel_util::phase_timing::span("ac.input_generated");
            hybrid_path_digest(
                digest,
                fs,
                execroot,
                p,
                remote_runner,
                check_ttl,
                opts.output_metadata
                    .as_deref()
                    .filter(|_| memoize_inputs.get()),
            )
        };
        if constant_metadata_paths.contains(p) || p == "bazel-out/volatile-status.txt" {
            let target = execroot.get_relative_str(p);
            fs.exists(&target, true)
                .then(|| "CONSTANT_METADATA".to_string())
        } else if unresolved_symlink_inputs.contains(p) {
            let target = execroot.get_relative_str(p);
            fs.read_symbolic_link_raw(&target)
                .ok()
                .map(|t| digest.hex_unresolved_symlink(&t))
        } else if let Some(fc) = &opts.file_cache {
            if let Some(src_art) = source_by_exec.get(p) {
                let cached = {
                    let _source = zel_util::phase_timing::span("ac.input_source");
                    fc.get_artifact_metadata(src_art)
                };
                match cached {
                    Ok(m) => Some(zel_util::to_hex(&m.digest)),
                    Err(file_cache::FileCacheError::Directory(_)) => lookup_hybrid(),
                    Err(_) => None,
                }
            } else if !p.starts_with("bazel-out/") {
                let cached = {
                    let _source = zel_util::phase_timing::span("ac.input_source");
                    fc.get_input_metadata(&PathFragment::create(p))
                };
                match cached {
                    Ok(m) => Some(zel_util::to_hex(&m.digest)),
                    Err(file_cache::FileCacheError::Directory(_)) => lookup_hybrid(),
                    Err(_) if remote_runner.is_some() => lookup_hybrid(),
                    Err(_) => None,
                }
            } else {
                lookup_hybrid()
            }
        } else {
            lookup_hybrid()
        }
    };
    let has_unused_inputs_list = matches!(
        action,
        ActionAnalysisMetadata::SpawnAction {
            unused_inputs_list: Some(_),
            ..
        }
    );
    let md_digest_with = |discovered: &[String], check_ttl: bool| -> String {
        if let Some(reachable) = &include_scan_reachable {
            let current_headers: std::collections::HashSet<String> = reachable
                .iter()
                .filter(|path| include_scanning::is_prunable_header(path))
                .map(|path| path.path_string().to_string())
                .collect();
            let cached_headers: std::collections::HashSet<String> = discovered
                .iter()
                .filter(|path| include_scanning::is_prunable_header(&PathFragment::create(path)))
                .cloned()
                .collect();
            if current_headers != cached_headers {
                return action_cache.compute_md_digest(&[(
                    "__zel_include_scan_dependencies_changed__".to_string(),
                    Some("changed".to_string()),
                )]);
            }
        }
        // Borrow paths instead of cloning them; build each `PathFragment` once per input.
        let mut all: Vec<(&str, Option<String>)> =
            Vec::with_capacity(declared_inputs.len() + discovered.len() + tool_rf_entries.len());
        if !has_unused_inputs_list {
            for p in &declared_inputs {
                if let Some(reachable) = &include_scan_reachable {
                    let frag = PathFragment::create(p);
                    if include_scanning::is_prunable_header(&frag) && !reachable.contains(&frag) {
                        continue;
                    }
                }
                all.push((p.as_str(), input_digest_with(p, check_ttl)));
            }
        }
        for p in discovered {
            all.push((p.as_str(), input_digest_with(p, check_ttl)));
        }
        for (p, d) in &tool_rf_entries {
            all.push((p.as_str(), d.clone()));
        }
        let _combine = zel_util::phase_timing::span("ac.md_combine");
        all.sort();
        all.dedup();
        action_cache.compute_md_digest_sorted(all.iter().map(|(p, d)| (*p, d.as_deref())))
    };
    let md_digest_of = |discovered: &[String]| -> String { md_digest_with(discovered, true) };

    let is_busted = if let Some(bust_target) = &opts.bust_action_caches {
        let owner_canon = action.owner().canonical_form();
        let owner_str = action.owner().to_string();
        bust_target == &owner_canon
            || bust_target == &owner_str
            || bust_target.trim_start_matches('@') == owner_canon.trim_start_matches('@')
            || bust_target.trim_start_matches('@') == owner_str.trim_start_matches('@')
    } else {
        false
    };
    let is_unconditional = force_rewind
        || is_busted
        || matches!(
            action,
            ActionAnalysisMetadata::SpawnAction {
                execute_unconditionally: true,
                ..
            }
        )
        || matches!(
            action,
            ActionAnalysisMetadata::BuildInfoTranslateAction {
                is_volatile: true,
                ..
            }
        );

    let out_digest_with = |o: &Artifact, check_ttl: bool| -> Option<String> {
        let _timing = zel_util::phase_timing::span("ac.output_digest");
        let p = abs(&o.exec_path);
        let rel = o.exec_path.path_string();
        if o.is_unresolved_symlink {
            fs.read_symbolic_link_raw(&p)
                .ok()
                .map(|t| digest.hex_unresolved_symlink(&t))
        } else {
            hybrid_path_digest(digest, fs, execroot, rel, remote_runner, check_ttl, None)
        }
    };
    let out_digest = |o: &Artifact| -> Option<String> { out_digest_with(o, true) };
    // Cache check (`ActionCacheChecker.mustExecute`): every output must exist and match the
    // recorded digest, and the action key / inputs (incl. discovered inputs) must be unchanged.
    if let Some(primary) = outputs.first() {
        let skip_check = action_verdicts::enabled().then(|| {
            action_verdicts::begin(
                primary.exec_path.path_string(),
                &action_key,
                &env_digest,
                &declared_inputs,
                outputs
                    .iter()
                    .map(|o| o.exec_path.path_string().to_string())
                    .collect(),
                is_unconditional,
            );
            action_verdicts::would_skip_with(
                primary.exec_path.path_string(),
                &action_key,
                &env_digest,
                fs,
                execroot,
                is_unconditional,
                // An entry known only remotely is good while its lease lasts.
                &|rel| remote_runner.is_some_and(|r| r.remote_lease_valid(rel)),
            )
        });
        // Skipping (`ZEL_ACTION_SKIP`): nothing the action depends on changed since it was last
        // found up to date or ran, so none of the digests below need to be computed. An action
        // with an output known only remotely whose lease ran out goes through the full check.
        if action_verdicts::skip_enabled() {
            let remote_only = remote_runner.is_some_and(|r| {
                outputs.iter().any(|o| {
                    let path = o.exec_path.path_string();
                    r.has_remote_only_output(path, o.is_tree_artifact)
                        && !r.remote_lease_valid(path)
                })
            });
            let entry_matches = matches!(skip_check, Some(Ok(())))
                && action_cache.entry_matches_key(primary.exec_path.path_string(), &action_key);
            // An input directory with files known only remotely (they are not on disk, so the
            // recorded footprint does not list them): their leases must still last.
            let input_lease_expired = remote_runner.is_some_and(|r| {
                r.any_remote_lease_expired()
                    && declared_inputs
                        .iter()
                        .any(|i| r.remote_lease_expired_below(i))
            });
            if entry_matches && !remote_only && !input_lease_expired {
                action_cache.account_hit();
                action_verdicts::skipped();
                return Ok(ActionExecutionOutcome::ok(true));
            }
            // For `ZEL_ACTION_SKIP_CHECK=verbose`: why this action goes through the full check.
            action_verdicts::not_skipped(
                primary.exec_path.path_string(),
                match &skip_check {
                    Some(Err(reason)) => reason,
                    Some(Ok(())) if !entry_matches => {
                        "the action cache entry does not match the key"
                    }
                    _ if input_lease_expired => "the lease of an input known only remotely ran out",
                    _ => "an output is known only remotely",
                },
            );
        }
        // Remote-only outputs recorded by an earlier server are trusted again while their lease
        // lasts (`ActionCacheChecker` honoring the expiration time of remote metadata).
        if let (Some(r), Some(e)) = (
            remote_runner,
            action_cache.get_entry(primary.exec_path.path_string()),
        ) {
            if e.action_key == action_key && !e.remote_outputs.is_empty() {
                let absent: BTreeMap<_, _> = e
                    .remote_outputs
                    .iter()
                    .filter(|(p, _)| fs.stat(&execroot.get_relative_str(p), false).is_err())
                    .map(|(p, o)| (p.clone(), o.clone()))
                    .collect();
                let restored_remote = r.restore_remote_outputs(&absent);
                if restored_remote > 0 {
                    // `ZEL_ANALYSIS_TIMING`: actions whose remote outputs were restored.
                    drop(zel_util::phase_timing::span("ac.restored_remote_outputs"));
                    // Restored outputs are visible through remote metadata only: what was
                    // memoized about them is stale, the rest of the store is not (hundreds of
                    // actions restore their outputs in a build; dropping everything each time
                    // makes the others recompute the digests of all their inputs).
                    if let Some(store) = opts.output_metadata.as_deref() {
                        let restored: Vec<String> = absent
                            .keys()
                            .map(|p| execroot.get_relative_str(p).path_string().to_string())
                            .collect();
                        store.invalidate_outputs(&restored);
                    }
                }
            }
        }
        let current: Vec<(String, Option<String>)> = outputs
            .iter()
            .map(|o| (o.exec_path.path_string().to_string(), out_digest(o)))
            .collect();
        let must_exec_span = zel_util::phase_timing::span("ac.must_execute");
        let reason = action_cache.must_execute(
            primary.exec_path.path_string(),
            &action_key,
            &env_digest,
            &md_digest_of,
            &current,
        );
        drop(must_exec_span);
        if let (Some(skip), false) = (&skip_check, action_verdicts::skip_enabled()) {
            let up_to_date = !is_unconditional
                && missing_generated_inputs().is_empty()
                && reason == MustExecuteReason::UpToDate;
            action_verdicts::compare(
                primary.exec_path.path_string(),
                skip,
                up_to_date,
                &format!("{reason:?}"),
            )
            .map_err(io::Error::other)?;
        }
        if !is_unconditional
            && missing_generated_inputs().is_empty()
            && reason == MustExecuteReason::UpToDate
        {
            action_cache.account_hit();
            // Leases extended since the entry was written are persisted with it
            // (`RemoteLeaseExtension.extendLeaseForAction` updating the action cache).
            if let Some(r) = remote_runner {
                if let Some(mut e) = action_cache
                    .get_entry(primary.exec_path.path_string())
                    .map(|e| (*e).clone())
                {
                    if !e.remote_outputs.is_empty() {
                        let fresh = r.persisted_remote_outputs(
                            outputs.iter().map(|o| o.exec_path.path_string()),
                        );
                        let mut changed = false;
                        for (p, o) in &mut e.remote_outputs {
                            if let Some(f) = fresh.get(p) {
                                if f.hash == o.hash && f.expires_at_ms > o.expires_at_ms {
                                    o.expires_at_ms = f.expires_at_ms;
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            action_cache.put_entry(primary.exec_path.path_string(), e);
                        }
                    }
                }
            }
            return Ok(ActionExecutionOutcome::ok(true));
        }
        if opts.output_metadata.is_some() {
            let resolved = store_invalidation_paths(action, execroot, fs, opts);
            PRE_RUN_RESOLVED.with(|c| *c.borrow_mut() = Some(resolved));
        }
        // The action is going to run (`--check_up_to_date` never runs it): remote metadata of its
        // outputs (restored from the persisted entry, or carried over from an earlier build) is
        // stale.
        if !opts.check_up_to_date {
            if let Some(r) = remote_runner {
                let stale: Vec<String> = outputs
                    .iter()
                    .map(|o| o.exec_path.path_string().to_string())
                    .collect();
                r.invalidate_outputs(&stale);
            }
        }
        // `ActionCacheChecker.mustExecute` miss accounting. An up-to-date entry held back only
        // by missing generated inputs is rewound, not a miss.
        if is_unconditional || reason != MustExecuteReason::UpToDate {
            action_cache.account_miss(if is_unconditional {
                action_cache::MissReason::UnconditionalExecution
            } else if reason == MustExecuteReason::NotCached {
                action_cache::MissReason::NotCached
            } else {
                action_cache::MissReason::DigestMismatch
            });
        }
        if let Some(path) = &opts.explain {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let reason_desc = if is_unconditional {
                    "unconditional execution is requested.".to_string()
                } else {
                    format!("{}.", reason.explanation())
                };
                let _ = writeln!(f, "Executing action '{}': {reason_desc}", action.mnemonic());
            }
        }
    }
    if opts.check_up_to_date {
        let describe = match action {
            ActionAnalysisMetadata::SpawnAction {
                mnemonic,
                progress_message,
                owner,
                ..
            } => {
                if progress_message.is_empty() {
                    format!("{mnemonic} {owner}")
                } else {
                    progress_message.clone()
                }
            }
            ActionAnalysisMetadata::FileWriteAction { output, owner, .. } => {
                if output
                    .root_relative_path
                    .path_string()
                    .ends_with(".repo_mapping")
                {
                    format!("Writing repo mapping manifest for {owner}")
                } else if output
                    .root_relative_path
                    .path_string()
                    .ends_with(".runfiles_manifest")
                {
                    format!("Creating source manifest for {owner}")
                } else {
                    format!("Writing file {}", output.root_relative_path)
                }
            }
            ActionAnalysisMetadata::SourceSymlinkManifestAction { owner, .. } => {
                format!("Creating source manifest for {owner}")
            }
            ActionAnalysisMetadata::TemplateExpansionAction { output, .. } => {
                format!("Expanding template {}", output.root_relative_path)
            }
            ActionAnalysisMetadata::BuildInfoTranslateAction { is_volatile, .. } => {
                if *is_volatile {
                    "Translating volatile BuildInfo file".to_string()
                } else {
                    "Translating stable BuildInfo file".to_string()
                }
            }
            ActionAnalysisMetadata::SymlinkAction { output, .. } => {
                format!("Creating symlink {}", output.root_relative_path)
            }
            ActionAnalysisMetadata::MapDirectoryAction(spec) => {
                let dirs: Vec<String> = spec
                    .input_directories
                    .iter()
                    .map(|(_, d)| d.root_relative_path.path_string().to_string())
                    .collect();
                format!("Expanding [{}] into actions.", dirs.join(", "))
            }
        };
        let mut messages = vec![format!("ERROR: action '{describe}' is not up-to-date")];
        if matches!(action, ActionAnalysisMetadata::SymlinkAction { .. }) {
            messages.push(format!(
                "ERROR: action 'Writing repo mapping manifest for {}' is not up-to-date",
                action.owner()
            ));
        }
        return Ok(ActionExecutionOutcome {
            cache_hit: false,
            exit_code: 1,
            stdout: Vec::new(),
            stderr: Vec::new(),
            failure: Some(ActionFailure {
                messages,
                exit_code: 1,
                catastrophic: false,
                lost_inputs: Vec::new(),
            }),
            wall_time_ms: 0,
            runner: None,
            progress: String::new(),
            spawn_status: None,
            spawn_digest: None,
            executor_hostname: None,
        });
    }

    drop(ac_check);
    // `ActionCacheChecker.getTokenIfNeedToExecute`: on a miss, evict the stale entry (under every
    // output key) before execution starts, so an interrupted run cannot leave it behind.
    action_cache.remove_all(outputs.iter().map(|o| o.exec_path.path_string()));
    // The action will (re)write outputs: drop memoized digests and stop memoizing for the rest of
    // this execution (sub-actions, discovered inputs) until the wrapper clears the store again.
    if let Some(store) = opts.output_metadata.as_deref() {
        invalidate_store_for_action(store, action, execroot, fs, opts, &[]);
    }
    // Entries overlapping this action's outputs were just dropped, so later lookups (the input
    // digests recorded after execution, discovered inputs) stay sound. Only a map-directory action
    // runs sub-actions that write outputs of their own; those must observe the filesystem.
    if matches!(action, ActionAnalysisMetadata::MapDirectoryAction(_)) {
        memoize_inputs.set(false);
    }

    let owner = action.owner();
    let loc = build_file_location(opts.workspace_dir.as_ref(), owner);
    let mut outcome = ActionExecutionOutcome::ok(false);
    let spawn_status: std::cell::Cell<Option<zel_util::spawn_status::SpawnFailureStatus>> =
        std::cell::Cell::new(None);
    let spawn_digest: std::cell::RefCell<Option<(String, i64)>> = std::cell::RefCell::new(None);
    let executor_hostname: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);

    let fail_ext = |messages: Vec<String>,
                    code: i32,
                    stdout: Vec<u8>,
                    stderr: Vec<u8>,
                    runner: Option<String>,
                    catastrophic: bool| {
        // Bazel removes outputs of failed actions and forgets their cache entries.
        for o in &outputs {
            delete_path_recursive(fs, &execroot.get_relative(&o.exec_path));
        }
        action_cache.remove_all(outputs.iter().map(|o| o.exec_path.path_string()));
        ActionExecutionOutcome {
            cache_hit: false,
            exit_code: code,
            stdout,
            stderr,
            failure: Some(ActionFailure {
                messages,
                exit_code: code,
                catastrophic,
                lost_inputs: Vec::new(),
            }),
            wall_time_ms: started.elapsed().as_millis() as u64,
            runner,
            progress: String::new(),
            spawn_status: spawn_status.get(),
            spawn_digest: spawn_digest.borrow().clone(),
            executor_hostname: executor_hostname.borrow().clone(),
        }
    };
    let fail = |messages: Vec<String>,
                code: i32,
                stdout: Vec<u8>,
                stderr: Vec<u8>,
                runner: Option<String>| {
        fail_ext(messages, code, stdout, stderr, runner, false)
    };
    let lost = |paths: Vec<String>, stdout: Vec<u8>, stderr: Vec<u8>, runner: Option<String>| {
        let detail = if opts.rewind_lost_inputs {
            "attempting action rewinding"
        } else {
            "action rewinding is disabled"
        };
        let mut result = fail(
            vec![format!(
                "ERROR: {loc}: Unexpected lost inputs ({detail}): {}",
                paths.join(", ")
            )],
            1,
            stdout,
            stderr,
            runner,
        );
        if opts.rewind_lost_inputs {
            result.failure.as_mut().unwrap().lost_inputs = paths;
        }
        result
    };
    let missing = missing_generated_inputs();
    if !missing.is_empty() {
        return Ok(lost(missing, Vec::new(), Vec::new(), None));
    }
    let _run = zel_util::phase_timing::span(
        if matches!(action, ActionAnalysisMetadata::SpawnAction { .. }) {
            "exec.run_spawn_action"
        } else {
            "exec.run_internal_action"
        },
    );
    if matches!(
        action,
        ActionAnalysisMetadata::TemplateExpansionAction { .. }
            | ActionAnalysisMetadata::BuildInfoTranslateAction { .. }
            | ActionAnalysisMetadata::MapDirectoryAction(_)
    ) {
        if let Some(remote) = remote_runner {
            let paths: Vec<String> = action_inputs
                .iter()
                .filter(|input| !input.is_source)
                .map(|input| input.exec_path.path_string().to_string())
                .collect();
            if let Err(error) =
                remote.materialize_with_lost(&paths, std::path::Path::new(execroot.path_string()))
            {
                if let Some(path) = error.lost_path {
                    return Ok(lost(vec![path], Vec::new(), Vec::new(), None));
                }
                return Ok(fail(
                    vec![format!("ERROR: {loc}: {}", error.message)],
                    1,
                    Vec::new(),
                    Vec::new(),
                    None,
                ));
            }
        }
    }
    if matches!(
        action,
        ActionAnalysisMetadata::SymlinkAction {
            is_executable: true,
            ..
        }
    ) {
        if let (Some(remote), Some(input)) = (remote_runner, implicit_generated_input) {
            if let Err(error) = remote.materialize_with_lost(
                &[input.path_string().to_string()],
                std::path::Path::new(execroot.path_string()),
            ) {
                if let Some(path) = error.lost_path {
                    return Ok(lost(vec![path], Vec::new(), Vec::new(), None));
                }
                return Ok(fail(
                    vec![format!("ERROR: {loc}: {}", error.message)],
                    1,
                    Vec::new(),
                    Vec::new(),
                    None,
                ));
            }
        }
    }

    let pre_exec_inputs: BTreeMap<String, Option<String>> = declared_inputs
        .iter()
        .filter(|p| p.as_str() != "bazel-out/volatile-status.txt")
        // The computed digest cache is validated by (inode, size, mtime, ctime) and skips files
        // inside the racy window, so a stale entry cannot be returned. Inputs are not changed by
        // executing the action (only its outputs are), so their entries stay for the next build.
        .map(|p| (p.clone(), input_digest_with(p, false)))
        .collect();
    let mut pruned_unused_inputs: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    match action {
        ActionAnalysisMetadata::FileWriteAction {
            output,
            content,
            is_executable,
            param_file_spec,
            inputs,
            ..
        } => {
            let out_path = execroot.get_relative(&output.exec_path);
            if let Some(parent) = out_path.parent_directory() {
                if let Err(e) = create_output_directories(fs, execroot, &parent) {
                    return Ok(fail_ext(
                        vec![format!(
                            "ERROR: {loc}: Writing file {} failed: {e}",
                            output.root_relative_path
                        )],
                        36,
                        Vec::new(),
                        Vec::new(),
                        None,
                        true,
                    ));
                }
            }
            // A read-only regular file left from a previous build is replaced (symlinks are
            // written through and a directory collision stays a catastrophic write failure).
            if let Ok(st) = fs.stat(&out_path, false) {
                if st.is_file && (st.permissions & 0o200) == 0 {
                    clean_stale_output(fs, &out_path);
                }
            }
            let final_bytes: Vec<u8> =
                if let Some(spec) = param_file_spec.as_ref().filter(|s| s.has_tree_artifacts()) {
                    match spec.render_expanded(inputs, &|dir| {
                        expand_tree_dir_via_fs(fs, execroot, dir, remote_runner)
                    }) {
                        Ok(bytes) => bytes,
                        Err(msg) => {
                            return Ok(fail(
                                vec![format!(
                                    "ERROR: {loc}: Writing file {} failed: {msg}",
                                    output.root_relative_path
                                )],
                                1,
                                Vec::new(),
                                Vec::new(),
                                None,
                            ));
                        }
                    }
                } else if content
                    .windows(zel_analysis::TREE_MARKER.len())
                    .any(|w| w == zel_analysis::TREE_MARKER.as_bytes())
                {
                    if let Ok(text) = std::str::from_utf8(content) {
                        let had_trailing_nl = text.ends_with('\n');
                        let raw_lines: Vec<String> = text.lines().map(str::to_string).collect();
                        match zel_analysis::expand_tree_artifact_args(&raw_lines, &|dir| {
                            expand_tree_dir_via_fs(fs, execroot, dir, remote_runner)
                        }) {
                            Ok(expanded) => {
                                let mut joined = expanded.join("\n");
                                if had_trailing_nl && !expanded.is_empty() {
                                    joined.push('\n');
                                }
                                joined.into_bytes()
                            }
                            Err(msg) => {
                                return Ok(fail(
                                    vec![format!(
                                        "ERROR: {loc}: Writing file {} failed: {msg}",
                                        output.root_relative_path
                                    )],
                                    1,
                                    Vec::new(),
                                    Vec::new(),
                                    None,
                                ));
                            }
                        }
                    } else {
                        content.clone()
                    }
                } else {
                    content.clone()
                };
            let host_parent_exists = out_path
                .parent_directory()
                .is_some_and(|pd| std::path::Path::new(pd.path_string()).is_dir());
            if host_parent_exists {
                let p = std::path::Path::new(out_path.path_string());
                if let Err(e) = file_write_strategy_write(p, &final_bytes, *is_executable) {
                    return Ok(fail_ext(
                        vec![format!(
                            "ERROR: {loc}: Writing file {} failed: {e}",
                            output.root_relative_path
                        )],
                        36,
                        Vec::new(),
                        Vec::new(),
                        None,
                        true,
                    ));
                }
            } else {
                if let Err(e) = fs.write_file(&out_path, &final_bytes) {
                    return Ok(fail_ext(
                        vec![format!(
                            "ERROR: {loc}: Writing file {} failed: {e}",
                            output.root_relative_path
                        )],
                        36,
                        Vec::new(),
                        Vec::new(),
                        None,
                        true,
                    ));
                }
                if *is_executable {
                    let _ = fs.chmod(&out_path, 0o755);
                }
            }
        }
        ActionAnalysisMetadata::SourceSymlinkManifestAction {
            output,
            spec,
            inputs,
            ..
        } => {
            let out_path = execroot.get_relative(&output.exec_path);
            if let Some(parent) = out_path.parent_directory() {
                create_output_directories(fs, execroot, &parent)?;
            }
            let unresolved: std::collections::BTreeSet<String> = inputs
                .iter()
                .filter(|a| a.is_unresolved_symlink)
                .map(|a| a.exec_path.path_string().to_string())
                .collect();
            let resolved = crate::runfiles_tree::resolve_manifest_entries_with(
                std::path::Path::new(execroot.path_string()),
                &spec.entries,
                &unresolved,
                &spec.workspace_name,
                spec.legacy_external_runfiles,
                |abs_path, force_unresolved| {
                    let pf = PathFragment::create(&abs_path.to_string_lossy());
                    let is_unresolved = force_unresolved
                        || (fs.stat(&pf, false).is_ok_and(|st| st.is_symlink)
                            && !fs.exists(&pf, true));
                    if is_unresolved {
                        fs.read_symbolic_link_raw(&pf).ok()
                    } else {
                        None
                    }
                },
            );
            let final_bytes = crate::runfiles_tree::encode_source_manifest_iso_8859_1(&resolved);
            // The previous build left the manifest read-only (`0555`); remove it first, as Bazel
            // does for every action output before the action runs, so it can be rewritten.
            clean_stale_output(fs, &out_path);
            let host_parent_exists = out_path
                .parent_directory()
                .is_some_and(|pd| std::path::Path::new(pd.path_string()).is_dir());
            if host_parent_exists {
                let p = std::path::Path::new(out_path.path_string());
                if let Err(e) = file_write_strategy_write(p, &final_bytes, false) {
                    return Ok(fail_ext(
                        vec![format!(
                            "ERROR: {loc}: Creating source manifest {} failed: {e}",
                            output.root_relative_path
                        )],
                        36,
                        Vec::new(),
                        Vec::new(),
                        None,
                        true,
                    ));
                }
            } else if let Err(e) = fs.write_file(&out_path, &final_bytes) {
                return Ok(fail_ext(
                    vec![format!(
                        "ERROR: {loc}: Creating source manifest {} failed: {e}",
                        output.root_relative_path
                    )],
                    36,
                    Vec::new(),
                    Vec::new(),
                    None,
                    true,
                ));
            }
        }
        ActionAnalysisMetadata::SymlinkAction {
            input_path,
            output,
            is_executable,
            ..
        } => {
            let out_path = execroot.get_relative(&output.exec_path);
            if let Some(parent) = out_path.parent_directory() {
                create_output_directories(fs, execroot, &parent)?;
            }
            clean_stale_output(fs, &out_path);
            let target = if output.is_unresolved_symlink || input_path.is_absolute() {
                input_path.clone()
            } else {
                execroot.get_relative(input_path)
            };
            if *is_executable && !output.is_unresolved_symlink {
                let host_meta = std::fs::metadata(target.path_string());
                match host_meta {
                    Ok(meta) => {
                        if !meta.is_file() {
                            return Ok(fail(
                                vec![format!(
                                    "ERROR: {loc}: Creating symlink {} failed: '{}' is not a file",
                                    output.root_relative_path, input_path
                                )],
                                1,
                                Vec::new(),
                                Vec::new(),
                                None,
                            ));
                        }
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            if meta.permissions().mode() & 0o111 == 0 {
                                return Ok(fail(
                                    vec![format!(
                                        "ERROR: {loc}: Creating symlink {} failed: failed to create symbolic link '{}': file '{}' is not executable",
                                        output.root_relative_path, output.exec_path, input_path
                                    )],
                                    1,
                                    Vec::new(),
                                    Vec::new(),
                                    None,
                                ));
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound && fs.exists(&target, true) => {
                        if fs.stat(&target, true).is_ok_and(|s| s.is_directory) {
                            return Ok(fail(
                                vec![format!(
                                    "ERROR: {loc}: Creating symlink {} failed: '{}' is not a file",
                                    output.root_relative_path, input_path
                                )],
                                1,
                                Vec::new(),
                                Vec::new(),
                                None,
                            ));
                        }
                    }
                    Err(_) => {
                        return Ok(fail(
                            vec![format!(
                                "ERROR: {loc}: Creating symlink {} failed: '{}' is not a file",
                                output.root_relative_path, input_path
                            )],
                            1,
                            Vec::new(),
                            Vec::new(),
                            None,
                        ));
                    }
                }
            }
            if output.is_unresolved_symlink {
                fs.create_symbolic_link(&out_path, &target)?;
            } else if let Err(sym_err) = fs.create_symbolic_link(&out_path, &target) {
                if *is_executable && sym_err.kind() != std::io::ErrorKind::Unsupported {
                    return Ok(fail(
                        vec![format!(
                            "ERROR: {loc}: Creating symlink {} failed: {sym_err}",
                            output.root_relative_path
                        )],
                        1,
                        Vec::new(),
                        Vec::new(),
                        None,
                    ));
                }
                let src = target.clone();
                match fs.read_file(&src) {
                    Ok(bytes) => fs.write_file(&out_path, &bytes)?,
                    Err(_) => {
                        return Ok(fail(
                            vec![format!(
                                "ERROR: {loc}: Creating symlink {} failed: missing input file '{}'",
                                output.root_relative_path, input_path
                            )],
                            1,
                            Vec::new(),
                            Vec::new(),
                            None,
                        ))
                    }
                }
            }
        }
        ActionAnalysisMetadata::TemplateExpansionAction {
            template,
            output,
            substitutions,
            is_executable,
            ..
        } => {
            let tmpl_path = execroot.get_relative(&template.exec_path);
            let raw = match fs.read_file(&tmpl_path) {
                Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                Err(e) if e.kind() == io::ErrorKind::NotFound && !template.is_source => {
                    return Ok(lost(
                        vec![template.exec_path.path_string().to_string()],
                        Vec::new(),
                        Vec::new(),
                        None,
                    ));
                }
                Err(_) => {
                    return Ok(fail(
                        vec![format!(
                            "ERROR: {loc}: Expanding template {} failed: missing input file '{}'",
                            output.root_relative_path, template.root_relative_path
                        )],
                        1,
                        Vec::new(),
                        Vec::new(),
                        None,
                    ))
                }
            };
            let mut expanded = raw;
            for (k, v) in substitutions {
                if !k.is_empty() {
                    expanded = expanded.replace(k, v);
                }
            }
            let out_path = execroot.get_relative(&output.exec_path);
            if let Some(parent) = out_path.parent_directory() {
                create_output_directories(fs, execroot, &parent)?;
            }
            clean_stale_output(fs, &out_path);
            fs.write_file(&out_path, expanded.as_bytes())?;
            #[cfg(unix)]
            if *is_executable {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(out_path.path_string()) {
                    let mut perms = meta.permissions();
                    perms.set_mode(0o755);
                    let _ = std::fs::set_permissions(out_path.path_string(), perms);
                }
            }
            let _ = is_executable;
        }
        ActionAnalysisMetadata::BuildInfoTranslateAction {
            template,
            status_file,
            output,
            is_volatile,
            translator,
            ..
        } => {
            let tmpl_path = execroot.get_relative(&template.exec_path);
            let raw = match fs.read_file(&tmpl_path) {
                Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                Err(e) if e.kind() == io::ErrorKind::NotFound && !template.is_source => {
                    return Ok(lost(vec![template.exec_path.path_string().to_string()], Vec::new(), Vec::new(), None));
                }
                Err(_) => {
                    return Ok(fail(
                        vec![format!(
                            "ERROR: {loc}: Translating {} BuildInfo file {} failed: missing input file '{}'",
                            if *is_volatile { "volatile" } else { "stable" },
                            output.root_relative_path,
                            template.root_relative_path
                        )],
                        1,
                        Vec::new(),
                        Vec::new(),
                        None,
                    ))
                }
            };
            let mut status_map: BTreeMap<String, String> = if *is_volatile {
                BTreeMap::from([
                    ("BUILD_TIMESTAMP".to_string(), "0".to_string()),
                    (
                        "FORMATTED_DATE".to_string(),
                        "1970 Jan 01 00 00 00 Thu".to_string(),
                    ),
                ])
            } else {
                BTreeMap::from([
                    ("BUILD_EMBED_LABEL".to_string(), String::new()),
                    ("BUILD_HOST".to_string(), "hostname".to_string()),
                    ("BUILD_USER".to_string(), "username".to_string()),
                ])
            };
            let status_path = execroot.get_relative(&status_file.exec_path);
            if fs.exists(&status_path, true) {
                status_map.clear();
                if let Err(e) =
                    zel_analysis::read_workspace_status_file(fs, &status_path, &mut status_map)
                {
                    return Ok(fail(
                        vec![format!(
                            "ERROR: {loc}: Translating {} BuildInfo file {} failed: {e}",
                            if *is_volatile { "volatile" } else { "stable" },
                            output.root_relative_path,
                        )],
                        1,
                        Vec::new(),
                        Vec::new(),
                        None,
                    ));
                }
            }
            let subs = match translator.translate(&status_map) {
                Ok(s) => s,
                Err(e) => {
                    return Ok(fail(
                        vec![format!(
                            "ERROR: {loc}: Translating {} BuildInfo file {} failed: {e}",
                            if *is_volatile { "volatile" } else { "stable" },
                            output.root_relative_path,
                        )],
                        1,
                        Vec::new(),
                        Vec::new(),
                        None,
                    ))
                }
            };
            let mut expanded = raw;
            for (k, v) in &subs {
                if !k.is_empty() {
                    expanded = expanded.replace(k, v);
                }
            }
            let out_path = execroot.get_relative(&output.exec_path);
            if let Some(parent) = out_path.parent_directory() {
                create_output_directories(fs, execroot, &parent)?;
            }
            clean_stale_output(fs, &out_path);
            fs.write_file(&out_path, expanded.as_bytes())?;
        }
        ActionAnalysisMetadata::SpawnAction {
            owner,
            mnemonic,
            progress_message,
            argv,
            env,
            inherited_env,
            unset_env,
            inputs,
            outputs: spawn_outputs,
            execution_info,
            tools,
            unused_inputs_list,
            java_compile,
            resource_set,
            execution_platform,
            ..
        } => {
            let exec_platform_label = execution_platform
                .as_deref()
                .unwrap_or("@@platforms//host:host");
            // Flatten the shared input sets once for this execution.
            let inputs = &inputs.to_vec();
            for so in spawn_outputs {
                let rel = execroot.get_relative(&so.exec_path);
                let p = std::path::Path::new(rel.path_string());
                if p.exists() {
                    let _ = zel_sandbox::delete_tree(p);
                }
            }
            let resolved_env = resolve_spawn_env(env, inherited_env, unset_env, &opts.client_env);
            let env = &resolved_env;
            let strategy_desc = (!progress_message.is_empty()).then_some(progress_message.as_str());
            let progress = if progress_message.is_empty() {
                format!("{} {}", mnemonic, owner)
            } else {
                progress_message.clone()
            };
            // `SkyframeActionExecutor.deleteOutputs` + `createOutputDirectories`: remove any stale
            // output paths and ensure output directories (including nested parent directories inside
            // output tree artifacts) exist before the action executes.
            for o in spawn_outputs {
                let out_abs = execroot.get_relative(&o.exec_path);
                clean_stale_output(fs, &out_abs);
                if o.is_tree_artifact {
                    create_output_directories(fs, execroot, &out_abs).map_err(|e| {
                        io::Error::new(
                            e.kind(),
                            format!("creating output directory {}: {e}", out_abs.path_string()),
                        )
                    })?;
                } else if let Some(parent) = out_abs.parent_directory() {
                    create_output_directories(fs, execroot, &parent).map_err(|e| {
                        io::Error::new(
                            e.kind(),
                            format!("creating output directory {}: {e}", parent.path_string()),
                        )
                    })?;
                }
            }
            // `add_all(tree_artifact)` placeholders expand to the files of the (now produced)
            // directory (`expand_directories`).
            let argv_expanded = match zel_analysis::expand_tree_artifact_args(argv, &|dir| {
                expand_tree_dir_via_fs(fs, execroot, dir, remote_runner)
            }) {
                Ok(a) => a,
                Err(msg) => {
                    return Ok(fail(
                        vec![format!("ERROR: {loc}: {progress} failed: {msg}")],
                        1,
                        Vec::new(),
                        Vec::new(),
                        None,
                    ))
                }
            };
            let builtin_ijar =
                should_run_builtin_ijar(mnemonic, &argv_expanded, execroot, fs, remote_runner);
            let exe_first = argv_expanded.first().map(String::as_str).unwrap_or("");
            let mut missing_sources = Vec::new();
            for input in inputs {
                let rel = input.exec_path.path_string();
                if builtin_ijar && rel == exe_first {
                    continue;
                }
                if !exists_in_action_fs(
                    fs,
                    execroot,
                    rel,
                    !input.is_unresolved_symlink,
                    remote_runner,
                ) {
                    if input.is_source {
                        let lbl = input.owner_label.canonical_form();
                        missing_sources.push(format!(
                            "ERROR: {loc}: {progress} failed: missing input file '{lbl}'"
                        ));
                    } else {
                        return Ok(lost(vec![rel.to_string()], Vec::new(), Vec::new(), None));
                    }
                }
            }
            if !missing_sources.is_empty() {
                missing_sources.push(format!(
                    "ERROR: {loc}: {progress} failed: {} input file(s) do not exist",
                    missing_sources.len()
                ));
                return Ok(fail(missing_sources, 1, Vec::new(), Vec::new(), None));
            }
            let should_materialize =
                opts.materialize_param_files || opts.announce_subcommands || opts.verbose_failures;
            if should_materialize {
                for input in inputs {
                    let s = input.exec_path.path_string();
                    if s.ends_with(".params") || s.contains("-params") || s.ends_with(".param") {
                        let inp_path = execroot.get_relative(&input.exec_path);
                        if let Some(p) = inp_path.parent_directory() {
                            let _ = fs.create_directory_and_parents(&p);
                        }
                    }
                }
            }
            // `JavaCompileAction.execute` with `--experimental_java_classpath=bazel`: the first attempt
            // runs with a reduced classpath; when JavaBuilder asks for it (the `.jdeps` output has
            // `requires_reduced_classpath_fallback`) the action is re-run with the full classpath.
            let jc = java_compile
                .as_deref()
                .filter(|j| j.classpath_mode == "BAZEL" || j.classpath_mode == "BAZEL_NO_FALLBACK");
            let all_input_paths: Vec<String> = inputs
                .iter()
                .map(|a| a.exec_path.path_string().to_string())
                .collect();
            let mut java_fallback = false;
            loop {
                let (attempt_inputs, optional_outputs): (Vec<PathFragment>, Vec<ExecPath>) =
                    match jc {
                        Some(spec) => {
                            let cp: Vec<String> = if java_fallback {
                                spec.transitive_inputs.clone()
                            } else {
                                let root = std::path::PathBuf::from(execroot.path_string());
                                match java_compile::reduced_classpath(spec, &|p| std::fs::read(root.join(p))) {
                            Ok(v) => v,
                            Err(e) => {
                                return Ok(fail(
                                    vec![format!("ERROR: {loc}: {progress} failed: .jdeps read IOException: {e}")],
                                    1,
                                    Vec::new(),
                                    Vec::new(),
                                    None,
                                ))
                            }
                        }
                            };
                            let params_abs = execroot.get_relative_str(&spec.classpath_params_path);
                            if let Some(parent) = params_abs.parent_directory() {
                                fs.create_directory_and_parents(&parent)?;
                            }
                            let _ = fs.delete(&params_abs);
                            fs.write_file(
                                &params_abs,
                                java_compile::classpath_param_file(spec, &cp, java_fallback)
                                    .as_bytes(),
                            )?;
                            let ins = java_compile::attempt_inputs(spec, &all_input_paths, &cp)
                                .into_iter()
                                .map(|p| PathFragment::create(&p))
                                .collect();
                            // `JavaSpawn.isMandatoryOutput`: only the .jdeps of the first attempt.
                            let opt = if java_fallback {
                                Vec::new()
                            } else {
                                spawn_outputs
                                    .iter()
                                    .filter(|a| a.exec_path.path_string() != spec.deps_proto)
                                    .map(|a| a.exec_path.clone())
                                    .collect()
                            };
                            (ins, opt)
                        }
                        None => (
                            inputs
                                .iter()
                                .map(|a| a.exec_path.clone().into_fragment())
                                .collect(),
                            Vec::new(),
                        ),
                    };
                let tool_paths: Vec<PathFragment> = tools
                    .iter()
                    .map(|a| a.exec_path.clone().into_fragment())
                    .collect();
                for tp in &tool_paths {
                    if let Some(spec) = opts.tool_runfiles.get(tp.path_string()) {
                        let er_path = std::path::Path::new(execroot.path_string());
                        let exe_abs = er_path.join(tp.path_string());
                        let rf_opts = crate::runfiles_tree::RunfilesTreeOptions {
                            enable_runfiles: spec.enable_runfiles,
                            legacy_external_runfiles: spec.legacy_external_runfiles,
                            repo_mapping: spec.repo_mapping.clone(),
                            unresolved_symlink_paths: spec.unresolved_symlink_paths.clone(),
                        };
                        let hash = crate::runfiles_tree::spec_hash(
                            &spec.workspace_name,
                            &spec.entries,
                            &rf_opts,
                        );
                        if crate::runfiles_tree::tree_built_from(&exe_abs, hash) {
                            continue;
                        }
                        let _rf_guard = zel_sandbox::TOOL_RUNFILES_LOCK
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        // Another action may have built it while this one waited for the lock.
                        if crate::runfiles_tree::tree_built_from(&exe_abs, hash) {
                            continue;
                        }
                        let built = crate::runfiles_tree::build_runfiles_tree(
                            er_path,
                            &exe_abs,
                            &spec.workspace_name,
                            &spec.entries,
                            &rf_opts,
                        );
                        if built.is_ok() {
                            crate::runfiles_tree::remember_built_tree(
                                er_path,
                                &exe_abs,
                                hash,
                                &spec.entries,
                                &spec.unresolved_symlink_paths,
                            );
                        } else {
                            if let Err(e) = &built {
                                eprintln!(
                                    "WARNING: failed to build the runfiles tree of {}: {e}",
                                    exe_abs.display()
                                );
                            }
                            crate::runfiles_tree::forget_built_tree(&exe_abs);
                        }
                    }
                }
                let exe_arg = argv_expanded.first().map(String::as_str).unwrap_or("");
                let rf_prefix = format!("{exe_arg}.runfiles/");
                let mut tool_inputs = tool_paths;
                if !exe_arg.is_empty() {
                    for p in &attempt_inputs {
                        let s = p.path_string();
                        if (s == exe_arg || s.starts_with(&rf_prefix)) && !tool_inputs.contains(p) {
                            tool_inputs.push(p.clone());
                        }
                    }
                }
                let mut symlink_inputs: Vec<PathFragment> = inputs
                    .iter()
                    .filter(|a| a.is_unresolved_symlink)
                    .map(|a| a.exec_path.clone().into_fragment())
                    .collect();
                let mut symlink_input_sources: std::collections::BTreeMap<
                    PathFragment,
                    PathFragment,
                > = std::collections::BTreeMap::new();
                let mut spawn_execution_info = execution_info.clone();
                if force_rewind {
                    spawn_execution_info.insert("zel-rewind".to_string(), String::new());
                }
                // Bazel's spawn inputs for a tool with runfiles are its executable and the
                // `.runfiles` tree entries, not the manifest files (see
                // `runfiles_tree::spawn_inputs_with_runfiles_tree`).
                let mut attempt_inputs = attempt_inputs;
                let tool_path_set: std::collections::BTreeSet<String> = action_tools
                    .iter()
                    .map(|a| a.exec_path.path_string().to_string())
                    .collect();
                let tool_exe_set: std::collections::BTreeSet<String> = action_tools
                    .iter()
                    .map(|a| a.exec_path.path_string().to_string())
                    .filter(|p| opts.tool_runfiles.get(p).is_some())
                    .collect();
                for tp in action_tools {
                    let Some(spec) = opts.tool_runfiles.get(tp.exec_path.path_string()) else {
                        continue;
                    };
                    if !spec.enable_runfiles {
                        continue;
                    }
                    // Only a tool passed as a `FilesToRunProvider` brings its runfiles along (its
                    // manifest files are inputs then); a plain executable file in `tools` is just
                    // that file, and its runfiles sources need not even be built.
                    let manifest_input =
                        format!("{}.runfiles_manifest", tp.exec_path.path_string());
                    if !attempt_inputs
                        .iter()
                        .any(|p| p.path_string() == manifest_input)
                    {
                        continue;
                    }
                    let tree_keys: std::collections::BTreeSet<String> =
                        runfiles_tree::resolve_manifest_entries_with(
                            std::path::Path::new(execroot.path_string()),
                            &spec.entries,
                            &spec.unresolved_symlink_paths,
                            &spec.workspace_name,
                            spec.legacy_external_runfiles,
                            |_, _| None,
                        )
                        .into_keys()
                        .collect();
                    attempt_inputs = runfiles_tree::spawn_inputs_with_runfiles_tree(
                        attempt_inputs,
                        tp.exec_path.path_string(),
                        &tool_path_set,
                        &tool_exe_set,
                        &spec.entries,
                        &tree_keys,
                    );
                    let rf_prefix = format!("{}.runfiles/", tp.exec_path.path_string());
                    // Tree entries that are unresolved symlinks stay symlinks, as the source
                    // artifacts they replace did.
                    for (key, source) in runfiles_tree::unresolved_symlink_tree_sources(
                        &spec.entries,
                        &spec.unresolved_symlink_paths,
                        &spec.workspace_name,
                        spec.legacy_external_runfiles,
                    ) {
                        let path = PathFragment::create(&format!("{rf_prefix}{key}"));
                        // The link is read from the artifact itself (as Bazel does), since the
                        // tree entry may not exist when the sandbox is prepared.
                        symlink_input_sources.insert(path.clone(), PathFragment::create(&source));
                        if !symlink_inputs.contains(&path) {
                            symlink_inputs.push(path);
                        }
                    }
                    let kept: std::collections::HashSet<&str> = attempt_inputs
                        .iter()
                        .map(PathFragment::path_string)
                        .collect();
                    tool_inputs.retain(|p| kept.contains(p.path_string()));
                    let mut have: std::collections::HashSet<String> = tool_inputs
                        .iter()
                        .map(|p| p.path_string().to_string())
                        .collect();
                    for p in &attempt_inputs {
                        if p.path_string().starts_with(&rf_prefix)
                            && have.insert(p.path_string().to_string())
                        {
                            tool_inputs.push(p.clone());
                        }
                    }
                }
                if !tool_exe_set.is_empty() {
                    let live: std::collections::HashSet<&str> = attempt_inputs
                        .iter()
                        .map(PathFragment::path_string)
                        .collect();
                    symlink_inputs.retain(|p| live.contains(p.path_string()));
                }
                let mut spawn = Spawn {
                    mnemonic: mnemonic.clone(),
                    owner_label: owner.canonical_form(),
                    owner_is_tool: action.owner_is_tool(),
                    argv: argv_expanded.clone(),
                    env: env.clone(),
                    inputs: attempt_inputs,
                    optional_outputs,
                    outputs: spawn_outputs.iter().map(|a| a.exec_path.clone()).collect(),
                    output_dirs: spawn_outputs
                        .iter()
                        .filter(|a| a.is_tree_artifact)
                        .map(|a| a.exec_path.clone())
                        .collect(),
                    execution_info: (*spawn_execution_info).clone(),
                    kill_delay: opts.runtime.as_ref().and_then(|r| r.kill_delay),
                    tool_inputs,
                    symlink_inputs,
                    symlink_input_sources,
                    client_env: Some(opts.client_env.clone()),
                    execution_platform: execution_platform.clone(),
                    ..Default::default()
                };
                // `Spawn.getLocalResources()`: the sandbox enforces it as cgroup limits for mnemonics matching
                // `--experimental_sandbox_enforce_resources_regexp`. Invalid requests are reported below.
                if let Ok(rs) = resources::ResourceSet::for_spawn(resource_set, execution_info) {
                    spawn.local_resources = zel_sandbox::LocalResources(rs.to_map());
                }
                prune_scanned_include_inputs(&mut spawn, include_scan_reachable.as_ref());
                // `PathMappers.create`: config-stripped execution paths.
                let path_mapper = path_mapping::path_mapper_for_action(
                    opts.output_paths_mode,
                    mnemonic,
                    execution_info,
                    inputs,
                    spawn_outputs,
                    execroot,
                    fs,
                    opts.digest,
                );
                path_mapping::apply_path_mapper(&mut spawn, path_mapper, execroot, fs);
                if let Err(err_msg) = spawn.parse_timeout() {
                    return Ok(fail(
                        vec![format!("ERROR: {loc}: {progress} failed: {err_msg}")],
                        1,
                        Vec::new(),
                        Vec::new(),
                        None,
                    ));
                }
                let sandbox_debug = opts.runtime.as_ref().is_some_and(|r| r.sandbox_debug);
                if opts.announce_subcommands && !sandbox_debug {
                    let runner_name = match &opts.runtime {
                        Some(rt) => match rt.registry.resolve_opt(&spawn, strategy_desc) {
                            Ok((strats, _)) => strats
                                .first()
                                .map(|s| s.name().to_string())
                                .unwrap_or_else(|| "local".to_string()),
                            Err(_) => "local".to_string(),
                        },
                        None => "local".to_string(),
                    };
                    let cmd_argv = if opts.expand_param_files {
                        expand_param_file_args(argv, execroot, fs)
                    } else {
                        argv.clone()
                    };
                    let from_rule = if mnemonic == "Genrule" {
                        format!("genrule rule target {owner}")
                    } else {
                        format!("rule target {owner}")
                    };
                    let cfg_hash = config_checksum_of(opts, spawn_outputs);
                    reporter.handle(Event::subcommand(format!(
                        "# {from_rule} [action '{progress}', configuration: {cfg_hash}, execution platform: {exec_platform_label}, mnemonic: {mnemonic}]\n{}\n# Configuration: {cfg_hash}\n# Execution platform: {exec_platform_label}\n# Runner: {runner_name}",
                        if PRETTY_SUBCOMMANDS.load(std::sync::atomic::Ordering::Relaxed) {
                            describe_command_pretty(&cmd_argv, env, execroot)
                        } else {
                            describe_command(&cmd_argv, env, execroot, true)
                        }
                    )));
                }
                // Live phases (`SpawnCheckingCacheEvent`, `SpawnSchedulingEvent`): the action id is
                // its primary output.
                let phase_id = spawn_outputs
                    .first()
                    .map(|o| o.exec_path.path_string().to_string());
                let announce = |phase: zel_events::SpawnPhase, strategy: &str| {
                    if let Some(id) = &phase_id {
                        reporter.action_phase(id, phase, strategy);
                    }
                };
                if opts
                    .runtime
                    .as_ref()
                    .is_some_and(|r| r.remote.as_ref().is_some_and(|x| x.has_cache()))
                {
                    announce(zel_events::SpawnPhase::CheckingCache, "");
                }
                announce(zel_events::SpawnPhase::Scheduling, "");
                // Resources (`ResourceManager.acquire`) are held for the duration of the spawn.
                // The action's `resource_set` with its `cpu:*` / `resources:*` execution
                // requirements and `exec_properties` applied (invalid or untracked requests fail).
                let _held = match opts.runtime.as_ref() {
                    // With a cache, the runner takes the slots only if it runs the spawn itself.
                    Some(r) if !builtin_ijar && r.acquires_resources_when_running_locally() => None,
                    Some(r) => {
                        let acquired =
                            resources::ResourceSet::for_spawn(resource_set, execution_info)
                                .and_then(|rs| r.resources.acquire(&rs));
                        match acquired {
                            Ok(h) => Some(h),
                            // The spawn may run remotely, where local capacity is irrelevant.
                            Err(_) if r.remote.is_some() => None,
                            Err(msg) => {
                                return Ok(fail(
                                    vec![format!("ERROR: {loc}: {msg}")],
                                    1,
                                    Vec::new(),
                                    Vec::new(),
                                    None,
                                ));
                            }
                        }
                    }
                    None => None,
                };
                if builtin_ijar || opts.runtime.is_none() {
                    announce(zel_events::SpawnPhase::Running, "local");
                }
                let run = if builtin_ijar {
                    if let Some(rr) = remote_runner {
                        let need_paths: Vec<String> = spawn
                            .inputs
                            .iter()
                            .map(|p| p.path_string().to_string())
                            .filter(|rel| rel != exe_first)
                            .collect();
                        if let Err(error) = rr.materialize_with_lost(
                            &need_paths,
                            std::path::Path::new(execroot.path_string()),
                        ) {
                            if let Some(path) = error.lost_path {
                                return Ok(lost(vec![path], Vec::new(), Vec::new(), None));
                            }
                            return Ok(fail(
                                vec![format!(
                                    "ERROR: {loc}: {progress} failed: {}",
                                    error.message
                                )],
                                1,
                                Vec::new(),
                                Vec::new(),
                                None,
                            ));
                        }
                    }
                    execute_builtin_ijar(&spawn, execroot, fs)
                } else {
                    let _spawn = zel_util::phase_timing::span("spawn.execute");
                    match &opts.runtime {
                        Some(rt) => match rt.execute_opt_with_hooks(
                            &spawn,
                            strategy_desc,
                            Some(&progress),
                            execroot,
                            fs,
                            reporter,
                            &zel_sandbox::ExecHooks {
                                lazy_local_resources: rt.acquires_resources_when_running_locally()
                                    && !builtin_ijar,
                                ..Default::default()
                            },
                        ) {
                            Ok(r) => r,
                            Err(msg) => {
                                return Ok(fail(
                                    vec![format!("ERROR: {loc}: {progress} failed: {msg}")],
                                    1,
                                    Vec::new(),
                                    Vec::new(),
                                    None,
                                ))
                            }
                        },
                        None => {
                            let mut local = spawn.clone();
                            let client_env = local.client_env.clone().unwrap_or_default();
                            windows_env::resolve_posix_shell_argv0(&mut local.argv, &client_env);
                            execute_spawn_local(&local, execroot, fs)
                        }
                    }
                };
                let res = match run {
                    Ok(res) => res,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        let missing: Vec<String> = inputs
                            .iter()
                            .filter(|input| {
                                !(input.is_source
                                    || (builtin_ijar && input.exec_path.path_string() == exe_first)
                                    || exists_in_action_fs(
                                        fs,
                                        execroot,
                                        input.exec_path.path_string(),
                                        !input.is_unresolved_symlink,
                                        remote_runner,
                                    ))
                            })
                            .map(|input| input.exec_path.path_string().to_string())
                            .collect();
                        if missing.is_empty() {
                            return Err(error);
                        }
                        return Ok(lost(missing, Vec::new(), Vec::new(), None));
                    }
                    Err(error) => return Err(error),
                };
                let failure = res.status.failure_status(res.catastrophic);
                spawn_status.set(failure);
                outcome.spawn_status = failure;
                outcome.spawn_digest = res.digest.clone();
                outcome.executor_hostname = res.executor_hostname.clone();
                *spawn_digest.borrow_mut() = res.digest.clone();
                *executor_hostname.borrow_mut() = res.executor_hostname.clone();
                let missing_after_spawn: Vec<String> = inputs
                    .iter()
                    .filter(|input| {
                        !(input.is_source
                            || (builtin_ijar && input.exec_path.path_string() == exe_first)
                            || exists_in_action_fs(
                                fs,
                                execroot,
                                input.exec_path.path_string(),
                                !input.is_unresolved_symlink,
                                remote_runner,
                            ))
                    })
                    .map(|input| input.exec_path.path_string().to_string())
                    .collect();
                if !missing_after_spawn.is_empty() {
                    return Ok(lost(
                        missing_after_spawn,
                        res.stdout,
                        res.stderr,
                        Some(res.runner_name),
                    ));
                }
                if opts.announce_subcommands
                    && sandbox_debug
                    && !matches!(res.status, SpawnStatus::MissingInputs)
                {
                    let (cmd_argv, cmd_env, cmd_cwd) = match &res.executed_command {
                        Some(c) => (c.argv.clone(), c.env.clone(), PathFragment::create(&c.cwd)),
                        None => (argv_expanded.clone(), env.clone(), execroot.clone()),
                    };
                    let cmd_argv = if opts.expand_param_files {
                        expand_param_file_args(&cmd_argv, execroot, fs)
                    } else {
                        cmd_argv
                    };
                    let runner = &res.runner_name;
                    let from_rule = if mnemonic == "Genrule" {
                        format!("genrule rule target {owner}")
                    } else {
                        format!("rule target {owner}")
                    };
                    let cfg_hash = config_checksum_of(opts, spawn_outputs);
                    reporter.handle(Event::subcommand(format!(
                    "# {from_rule} [action '{progress}', configuration: {cfg_hash}, execution platform: {exec_platform_label}, mnemonic: {mnemonic}]\n{}\n# Configuration: {cfg_hash}\n# Execution platform: {exec_platform_label}\n# Runner: {runner}",
                    if PRETTY_SUBCOMMANDS.load(std::sync::atomic::Ordering::Relaxed) {
                        describe_command_pretty(&cmd_argv, &cmd_env, &cmd_cwd)
                    } else {
                        describe_command(&cmd_argv, &cmd_env, &cmd_cwd, true)
                    }
                )));
                }
                outcome.runner = Some(res.runner_name.clone());
                outcome.progress = progress.clone();
                let runner = outcome.runner.clone();
                let rel_of = |exec: &str| -> String {
                    spawn_outputs
                        .iter()
                        .find(|a| a.exec_path.path_string() == exec)
                        .map(|a| a.root_relative_path.path_string().to_string())
                        .unwrap_or_else(|| exec.to_string())
                };
                // With --sandbox_debug the failure shows the sandbox's own command line.
                let is_sandbox_debug = opts.runtime.as_ref().is_some_and(|r| r.sandbox_debug)
                    && res.runner_name.ends_with("-sandbox")
                    && res.executed_command.is_some();
                if is_sandbox_debug {
                    if let Some(dbg) = res
                        .executed_command
                        .as_ref()
                        .and_then(|c| c.debug_output.as_ref())
                    {
                        reporter.handle(Event::debug(format!(
                            "Sandbox debug output for {mnemonic} {owner}:\n{dbg}"
                        )));
                    }
                }
                let (fail_argv, fail_env, fail_cwd, fail_verbose) =
                    match (&res.executed_command, &opts.runtime) {
                        (Some(c), Some(rt)) if rt.sandbox_debug => (
                            c.argv.clone(),
                            c.env.clone(),
                            PathFragment::create(&c.cwd),
                            true,
                        ),
                        _ => (
                            argv_expanded.clone(),
                            env.clone(),
                            execroot.clone(),
                            opts.verbose_failures,
                        ),
                    };
                let fail_argv = if opts.expand_param_files {
                    expand_param_file_args(&fail_argv, execroot, fs)
                } else {
                    fail_argv
                };
                match res.status {
                    SpawnStatus::Success
                        if spawn_outputs.iter().any(|o| {
                            !o.is_tree_artifact
                                && !o.is_unresolved_symlink
                                && std::fs::metadata(
                                    execroot.get_relative(&o.exec_path).path_string(),
                                )
                                .is_ok_and(|m| m.is_dir())
                        }) =>
                    {
                        // `SkyframeActionExecutor`: a declared file output that is a directory.
                        let mut msgs: Vec<String> = spawn_outputs
                        .iter()
                        .filter(|o| {
                            !o.is_tree_artifact
                                && !o.is_unresolved_symlink
                                && std::fs::metadata(execroot.get_relative(&o.exec_path).path_string()).is_ok_and(|m| m.is_dir())
                        })
                        .map(|o| format!("ERROR: {loc}: output '{}' of {owner} is a directory but was not declared as such", o.root_relative_path.path_string()))
                        .collect();
                        msgs.push(format!("ERROR: {loc}: {progress} failed: not all outputs were created or valid"));
                        return Ok(fail(msgs, 1, res.stdout, res.stderr, runner));
                    }
                    SpawnStatus::Success => {
                        // Like Bazel's `setOutputsReadOnlyAndExecutable`, every regular-file output of a
                        // spawn is executable (so `run` of an `executable = True` genrule output works).
                        #[cfg(unix)]
                        for o in spawn_outputs {
                            use std::os::unix::fs::PermissionsExt;
                            let p = execroot.get_relative(&o.exec_path);
                            if let Ok(meta) = std::fs::symlink_metadata(p.path_string()) {
                                if meta.is_file() {
                                    let mut perms = meta.permissions();
                                    perms.set_mode(perms.mode() | 0o111);
                                    let _ = std::fs::set_permissions(p.path_string(), perms);
                                }
                            }
                        }
                        outcome.stdout = res.stdout;
                        outcome.stderr = res.stderr;
                    }
                    SpawnStatus::MissingInputs => {
                        let missing_generated: Vec<String> = res
                            .missing
                            .iter()
                            .filter(|path| {
                                inputs.iter().any(|a| {
                                    !a.is_source && a.exec_path.path_string() == path.as_str()
                                })
                            })
                            .cloned()
                            .collect();
                        if !missing_generated.is_empty() {
                            return Ok(lost(missing_generated, res.stdout, res.stderr, runner));
                        }
                        let mut msgs = Vec::new();
                        for m in &res.missing {
                            let lbl = if m.starts_with("//") {
                                m.clone()
                            } else {
                                format!("//:{m}")
                            };
                            msgs.push(format!(
                                "ERROR: {loc}: {progress} failed: missing input file '{lbl}'"
                            ));
                        }
                        msgs.push(format!(
                            "ERROR: {loc}: {progress} failed: {} input file(s) do not exist",
                            res.missing.len()
                        ));
                        return Ok(fail(msgs, 1, res.stdout, res.stderr, runner));
                    }
                    SpawnStatus::MissingOutputs => {
                        if let Some(unused_art) = unused_inputs_list {
                            let unused_abs = execroot.get_relative(&unused_art.exec_path);
                            if !fs.exists(&unused_abs, true) {
                                return Ok(fail(
                                    vec![format!(
                                        "ERROR: {loc}: {progress} failed: Action did not create expected output file listing unused inputs: {}",
                                        unused_art.exec_path
                                    )],
                                    1,
                                    res.stdout,
                                    res.stderr,
                                    runner,
                                ));
                            }
                        }
                        let mut msgs: Vec<String> = res
                        .missing
                        .iter()
                        .map(|m| {
                            if mnemonic == "Genrule" {
                                format!(
                                    "ERROR: {loc}: declared output '{}' was not created by genrule. This is probably because the genrule actually didn't create this output, or because the output was a directory and the genrule was run remotely (note that only the contents of declared file outputs are copied from genrules run remotely)",
                                    rel_of(m)
                                )
                            } else {
                                format!("ERROR: {loc}: output '{}' was not created", rel_of(m))
                            }
                        })
                        .collect();
                        msgs.push(format!(
                        "ERROR: {loc}: {progress} failed: not all outputs were created or valid"
                    ));
                        // The spawn itself succeeded (exit 0); only its outputs are missing.
                        return Ok(fail(msgs, 0, res.stdout, res.stderr, runner));
                    }
                    SpawnStatus::InvalidTimeout => {
                        let msg = res
                            .failure_message
                            .unwrap_or_else(|| "Invalid timeout".to_string());
                        return Ok(fail(
                            vec![format!("ERROR: {loc}: {progress} failed: {msg}")],
                            1,
                            res.stdout,
                            res.stderr,
                            runner,
                        ));
                    }
                    SpawnStatus::ExecutionDenied => {
                        let msg = res.failure_message.unwrap_or_else(|| {
                            format!("Action type {} is not allowed to run locally", mnemonic)
                        });
                        return Ok(fail_ext(
                            vec![format!("ERROR: {loc}: {progress} failed: {msg}")],
                            1,
                            res.stdout,
                            res.stderr,
                            runner,
                            res.catastrophic,
                        ));
                    }
                    SpawnStatus::RemoteCacheEvicted => {
                        if !res.missing.is_empty() {
                            return Ok(lost(res.missing, res.stdout, res.stderr, runner));
                        }
                        let msg = res.failure_message.unwrap_or_else(|| {
                            "Lost inputs no longer available remotely".to_string()
                        });
                        return Ok(fail_ext(
                            vec![format!("ERROR: {loc}: {progress} failed: {msg}")],
                            39,
                            res.stdout,
                            res.stderr,
                            runner,
                            true,
                        ));
                    }
                    SpawnStatus::OutOfMemory => {
                        let msg = if let Some(fm) = &res.failure_message {
                            format!("ERROR: {loc}: {progress} failed: (Out of memory): {fm}")
                        } else {
                            let from_rule = if mnemonic == "Genrule" {
                                format!("(from genrule rule target {owner})")
                            } else {
                                format!("(from rule target {owner})")
                            };
                            let desc =
                                describe_command(&fail_argv, &fail_env, &fail_cwd, fail_verbose);
                            format!(
                                "ERROR: {loc}: {progress} failed: (Out of memory): {} failed: error executing {mnemonic} command {from_rule}{desc}\nAction was terminated because it exceeded its memory limit.",
                                argv.first()
                                    .map(|a| a.rsplit('/').next().unwrap_or(a))
                                    .unwrap_or("")
                            )
                        };
                        return Ok(fail_ext(
                            vec![msg],
                            res.exit_code.max(1),
                            res.stdout,
                            res.stderr,
                            runner,
                            res.catastrophic,
                        ));
                    }
                    SpawnStatus::Timeout => {
                        let from_rule = if mnemonic == "Genrule" {
                            format!("(from genrule rule target {owner})")
                        } else {
                            format!("(from rule target {owner})")
                        };
                        let desc = describe_command(&fail_argv, &fail_env, &fail_cwd, fail_verbose);
                        let wall_secs = res.wall_time_ms / 1000;
                        // The timeout sentence trails the command; with `--verbose_failures` the
                        // `CommandFailureUtils` footers (same layout as a non-zero exit) follow it.
                        let (cmd_part, footer) = if fail_verbose {
                            let cfg_hash = config_checksum_of(opts, spawn_outputs);
                            (
                                format!(" \n  {desc}"),
                                format!(
                                    "\n# Configuration: {cfg_hash}\n# Execution platform: {exec_platform_label}"
                                ),
                            )
                        } else {
                            (desc, String::new())
                        };
                        let msg = format!(
                            "ERROR: {loc}: {progress} failed: (Timeout): {} failed: error executing {} command {}{} (timed out after {} seconds){footer}",
                            argv.first().map(|a| a.rsplit('/').next().unwrap_or(a)).unwrap_or(""),
                            mnemonic,
                            from_rule,
                            cmd_part,
                            wall_secs,
                        );
                        return Ok(fail_ext(
                            vec![msg],
                            res.exit_code,
                            res.stdout,
                            res.stderr,
                            runner,
                            res.catastrophic,
                        ));
                    }
                    SpawnStatus::NonZeroExit | SpawnStatus::ExecutionFailed => {
                        // `JavaCompileAction`: JavaBuilder exits non-zero when the reduced classpath
                        // misses transitive jars, but it still writes `.jdeps` with
                        // `requires_reduced_classpath_fallback = true`; that retry must win over
                        // reporting the failure.
                        if res.status == SpawnStatus::NonZeroExit && !java_fallback {
                            if let Some(spec) = jc {
                                let jdeps_path = execroot.get_relative_str(&spec.deps_proto);
                                let wants_fallback = fs
                                    .read_file(&jdeps_path)
                                    .ok()
                                    .and_then(|b| java_compile::parse_jdeps(&b).ok())
                                    .is_some_and(|d| d.requires_reduced_classpath_fallback);
                                if wants_fallback {
                                    for o in spawn_outputs {
                                        let _ = fs.delete(&execroot.get_relative(&o.exec_path));
                                    }
                                    java_fallback = true;
                                    continue;
                                }
                            }
                        }
                        if res.status == SpawnStatus::ExecutionFailed {
                            if let Some(fm) =
                                res.failure_message.as_deref().filter(|s| !s.is_empty())
                            {
                                return Ok(fail_ext(
                                    vec![format!("ERROR: {loc}: {progress} failed: {fm}")],
                                    res.exit_code,
                                    res.stdout,
                                    res.stderr,
                                    runner,
                                    res.catastrophic,
                                ));
                            }
                        }
                        let tool = fail_argv
                            .first()
                            .map(|a| a.rsplit('/').next().unwrap_or(a).to_string())
                            .unwrap_or_default();
                        let from_rule = if is_sandbox_debug {
                            String::new()
                        } else if mnemonic == "Genrule" {
                            format!("(from genrule rule target {owner})")
                        } else {
                            format!("(from rule target {owner})")
                        };
                        let cfg_hash = config_checksum_of(opts, spawn_outputs);
                        let mut desc =
                            describe_command(&fail_argv, &fail_env, &fail_cwd, fail_verbose);
                        if fail_verbose {
                            if is_sandbox_debug {
                                desc = format!("\n  {desc}");
                            } else {
                                // `CommandFailureUtils`: the `(from ...) ` header ends with a space, the
                                // command block starts on its own line indented by two.
                                desc = format!(" \n  {desc}\n# Configuration: {cfg_hash}\n# Execution platform: {exec_platform_label}");
                            }
                        }
                        let mut msgs = vec![format!(
                        "ERROR: {loc}: {progress} failed: (Exit {}): {tool} failed: error executing {mnemonic} command {}{}",
                        res.exit_code,
                        from_rule,
                        desc,
                    )];
                        if runner.as_deref().is_some_and(|r| r.ends_with("-sandbox"))
                            && opts.runtime.as_ref().is_none_or(|r| !r.sandbox_debug)
                        {
                            msgs.push("Use --sandbox_debug to see verbose messages from the sandbox and retain the sandbox build root for debugging".to_string());
                        }
                        return Ok(fail_ext(
                            msgs,
                            res.exit_code,
                            res.stdout,
                            res.stderr,
                            runner,
                            res.catastrophic,
                        ));
                    }
                }
                if let Some(spec) = jc {
                    let jdeps_path = execroot.get_relative_str(&spec.deps_proto);
                    let raw_jdeps = fs.read_file(&jdeps_path).map_err(|e| e.to_string());
                    let jdeps = match raw_jdeps {
                        Ok(bytes) => {
                            let rewritten = java_compile::create_full_output_deps(
                                &bytes,
                                &spec.transitive_inputs,
                            )
                            .unwrap_or_else(|_| bytes.clone());
                            if rewritten != bytes {
                                let _ = fs.write_file(&jdeps_path, &rewritten);
                            }
                            java_compile::parse_jdeps(&rewritten)
                        }
                        Err(e) => Err(e),
                    };
                    match jdeps {
                        Ok(d) if !java_fallback && d.requires_reduced_classpath_fallback => {
                            // Delete the outputs of the reduced attempt and re-run with the full classpath.
                            for o in spawn_outputs {
                                let _ = fs.delete(&execroot.get_relative(&o.exec_path));
                            }
                            outcome.stdout.clear();
                            outcome.stderr.clear();
                            java_fallback = true;
                            continue;
                        }
                        // `JavaCompileAction.readFullOutputDeps`: a `.jdeps` with `success = false`
                        // fails the action even when JavaBuilder exited 0.
                        Ok(d) if d.success == Some(false) => {
                            return Ok(fail(
                                vec![format!(
                                    "ERROR: {loc}: {progress} failed: JavaBuilder reported compilation failure in {}",
                                    spec.deps_proto
                                )],
                                1,
                                outcome.stdout.clone(),
                                outcome.stderr.clone(),
                                outcome.runner.clone(),
                            ))
                        }
                        Ok(_) => {}
                        Err(e) if !java_fallback => {
                            return Ok(fail(
                                vec![format!(
                                    "ERROR: {loc}: {progress} failed: .jdeps read IOException: {e}"
                                )],
                                1,
                                Vec::new(),
                                Vec::new(),
                                outcome.runner.clone(),
                            ))
                        }
                        Err(_) => {}
                    }
                }
                break;
            }
            if let Some(unused_art) = unused_inputs_list {
                let unused_abs = execroot.get_relative(&unused_art.exec_path);
                if !fs.exists(&unused_abs, true) {
                    return Ok(fail(
                        vec![format!(
                            "ERROR: {loc}: {progress} failed: Action did not create expected output file listing unused inputs: {}",
                            unused_art.exec_path
                        )],
                        1,
                        outcome.stdout.clone(),
                        outcome.stderr.clone(),
                        outcome.runner.clone(),
                    ));
                }
                match fs.read_file(&unused_abs) {
                    Ok(bytes) => {
                        for raw_line in bytes.split(|&b| b == b'\n') {
                            let line = String::from_utf8_lossy(raw_line);
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            pruned_unused_inputs.insert(trimmed.to_string());
                            #[cfg(windows)]
                            if trimmed.contains('\\') {
                                pruned_unused_inputs.insert(trimmed.replace('\\', "/"));
                            }
                        }
                    }
                    Err(e) => {
                        return Ok(fail(
                            vec![format!(
                                "ERROR: {loc}: {progress} failed: Unused inputs read failure: {e}"
                            )],
                            1,
                            outcome.stdout.clone(),
                            outcome.stderr.clone(),
                            outcome.runner.clone(),
                        ));
                    }
                }
            }
        }
        ActionAnalysisMetadata::MapDirectoryAction(spec) => {
            let dirs_desc: Vec<String> = spec
                .input_directories
                .iter()
                .map(|(_, d)| d.root_relative_path.path_string().to_string())
                .collect();
            let progress = format!("Expanding [{}] into actions.", dirs_desc.join(", "));
            outcome.progress = progress.clone();

            let mut discovered: BTreeMap<String, Vec<(String, Artifact)>> = BTreeMap::new();
            for (key, dir_art) in &spec.input_directories {
                let dir_abs = execroot.get_relative(&dir_art.exec_path);
                if !fs.exists(&dir_abs, true) {
                    return Ok(fail(
                        vec![format!(
                            "ERROR: {loc}: {progress} failed: missing input directory '{}'",
                            dir_art.exec_path
                        )],
                        1,
                        Vec::new(),
                        Vec::new(),
                        None,
                    ));
                }
                let mut kids = Vec::new();
                if let Err(e) = collect_tree_children(fs, &dir_abs, dir_art, &spec.owner, &mut kids)
                {
                    return Ok(fail(
                        vec![format!(
                            "ERROR: {loc}: {progress} failed: cannot read directory '{}': {e}",
                            dir_art.exec_path
                        )],
                        1,
                        Vec::new(),
                        Vec::new(),
                        None,
                    ));
                }
                for (_, child_art) in &kids {
                    invalidate_computed_digest(
                        execroot.get_relative(&child_art.exec_path).path_string(),
                    );
                }
                kids.sort_by(|a, b| a.0.cmp(&b.0));
                discovered.insert(key.clone(), kids);
            }

            let sub_actions = match spec.expander.expand(&discovered) {
                Ok(acts) => acts,
                Err(msg) => {
                    return Ok(fail(
                        vec![format!("ERROR: {loc}: {msg}")],
                        1,
                        Vec::new(),
                        Vec::new(),
                        None,
                    ));
                }
            };

            let mut declared_sub_outputs: BTreeSet<PathFragment> = BTreeSet::new();
            for sub_action in &sub_actions {
                for o in sub_action.outputs() {
                    declared_sub_outputs.insert(execroot.get_relative(&o.exec_path));
                }
            }
            for (_, out_dir) in &spec.output_directories {
                let out_abs = execroot.get_relative(&out_dir.exec_path);
                if let Ok(Some(st)) = fs.stat_if_found(&out_abs, false) {
                    if !st.is_directory || st.is_symlink {
                        if !zel_vfs::unlink_path_for_write(std::path::Path::new(
                            out_abs.path_string(),
                        )) {
                            let _ = fs.delete(&out_abs);
                        }
                    } else {
                        #[cfg(unix)]
                        {
                            fn unlock_dirs(dir: &std::path::Path) {
                                use std::os::unix::fs::PermissionsExt;
                                if let Ok(sm) = std::fs::symlink_metadata(dir) {
                                    if sm.file_type().is_dir()
                                        && !zel_vfs::is_junction_or_symlink(dir)
                                    {
                                        let _ = std::fs::set_permissions(
                                            dir,
                                            std::fs::Permissions::from_mode(0o755),
                                        );
                                        if let Ok(rd) = std::fs::read_dir(dir) {
                                            for entry in rd.flatten() {
                                                unlock_dirs(&entry.path());
                                            }
                                        }
                                    }
                                }
                            }
                            unlock_dirs(std::path::Path::new(out_abs.path_string()));
                        }
                        fn prune_unowned(
                            fs: &dyn FileSystem,
                            execroot: &PathFragment,
                            dir: &PathFragment,
                            keep: &BTreeSet<PathFragment>,
                            action_cache: &CompactPersistentActionCache,
                        ) -> bool {
                            let Ok(entries) = fs.readdir(dir) else {
                                return false;
                            };
                            let mut has_kept = false;
                            for e in entries {
                                let child = dir.get_relative_str(&e.name);
                                if keep.contains(&child) {
                                    has_kept = true;
                                    continue;
                                }
                                let is_real_dir = fs
                                    .stat(&child, false)
                                    .is_ok_and(|s| s.is_directory && !s.is_symlink);
                                if is_real_dir {
                                    if prune_unowned(fs, execroot, &child, keep, action_cache) {
                                        has_kept = true;
                                    } else {
                                        let _ = fs.delete(&child);
                                    }
                                } else {
                                    if let Ok(rel) = child.relative_to(execroot) {
                                        action_cache.remove(rel.path_string());
                                    }
                                    invalidate_computed_digest(child.path_string());
                                    if !zel_vfs::unlink_path_for_write(std::path::Path::new(
                                        child.path_string(),
                                    )) {
                                        let _ = fs.delete(&child);
                                    }
                                }
                            }
                            has_kept
                        }
                        let _ = prune_unowned(
                            fs,
                            execroot,
                            &out_abs,
                            &declared_sub_outputs,
                            action_cache,
                        );
                    }
                }
                fs.create_directory_and_parents(&out_abs)?;
            }

            for sub_action in &sub_actions {
                let sub_res =
                    execute_action_with(sub_action, execroot, fs, action_cache, reporter, opts)?;
                outcome.stdout.extend_from_slice(&sub_res.stdout);
                outcome.stderr.extend_from_slice(&sub_res.stderr);
                if sub_res.runner.is_some() {
                    outcome.runner = sub_res.runner;
                }
                if let Some(sub_fail) = sub_res.failure {
                    return Ok(fail_ext(
                        sub_fail.messages,
                        sub_fail.exit_code,
                        outcome.stdout,
                        outcome.stderr,
                        outcome.runner,
                        sub_fail.catastrophic,
                    ));
                }
            }
        }
    }

    let is_cc_compile = matches!(
        action.mnemonic(),
        "CppCompile" | "ObjcCompile" | "CppLinkstampCompile" | "CppCompileHeader"
    );
    let mut show_includes_headers: Vec<String> = Vec::new();
    if is_cc_compile {
        let prefix = if let ActionAnalysisMetadata::SpawnAction { env, .. } = action {
            env.get("MSVC_SHOWINCLUDES_PREFIX")
                .map(String::as_str)
                .unwrap_or("Note: including file:")
        } else {
            "Note: including file:"
        };
        if !outcome.stdout.is_empty() {
            let (filtered_out, hdrs) = filter_msvc_show_includes(&outcome.stdout, prefix);
            if !hdrs.is_empty() {
                outcome.stdout = filtered_out;
                show_includes_headers = hdrs;
            }
        }
    }

    for out_art in &outputs {
        // Outputs of a remote/disk cache hit or remote execution in BwoB mode exist in the
        // remote output table regardless of `--experimental_remote_cache_ttl` (which governs
        // subsequent `ActionCacheChecker` reuse rather than post-execution existence).
        let out_path = execroot.get_relative(&out_art.exec_path);
        let rel = out_art.exec_path.path_string();
        let pending = remote_runner.is_some_and(|r| r.is_pending_output(rel));
        if is_cc_compile
            && rel.ends_with(".gcno")
            && !exists_in_action_fs(fs, execroot, rel, true, remote_runner)
        {
            if let Some(parent) = out_path.parent_directory() {
                let _ = fs.create_directory_and_parents(&parent);
            }
            let _ = fs.write_file(&out_path, b"");
        }
        if !exists_in_action_fs(
            fs,
            execroot,
            rel,
            !out_art.is_unresolved_symlink,
            remote_runner,
        ) {
            return Ok(fail(
                vec![
                    format!(
                        "ERROR: {loc}: output '{}' was not created",
                        out_art.root_relative_path
                    ),
                    format!(
                        "ERROR: {loc}: {} failed: not all outputs were created or valid",
                        action.mnemonic()
                    ),
                ],
                1,
                Vec::new(),
                Vec::new(),
                outcome.runner.clone(),
            ));
        }
        if !pending && out_art.is_tree_artifact {
            if let Err(e) = visit_tree_artifact(fs, &out_path, |_, _| Ok(())) {
                return Ok(fail(
                    vec![
                        format!(
                            "ERROR: {loc}: error while validating output tree artifact {}: {e}",
                            out_art.exec_path
                        ),
                        format!(
                            "ERROR: {loc}: {} failed: not all outputs were created or valid",
                            action.mnemonic()
                        ),
                    ],
                    1,
                    Vec::new(),
                    Vec::new(),
                    outcome.runner.clone(),
                ));
            }
            let root_host = std::path::Path::new(out_path.path_string());
            if root_host.exists() {
                if let Err(tree_err) =
                    validate_and_chmod_tree_artifact(root_host, opts.writable_outputs)
                {
                    return Ok(fail(
                        vec![
                            format!(
                                "ERROR: {loc}: error while validating output tree artifact {}: {tree_err}",
                                out_art.exec_path
                            ),
                            format!(
                                "ERROR: {loc}: {} failed: not all outputs were created or valid",
                                action.mnemonic()
                            ),
                        ],
                        1,
                        Vec::new(),
                        Vec::new(),
                        outcome.runner.clone(),
                    ));
                }
            }
        } else if !pending && !out_art.is_unresolved_symlink {
            // Bazel's `ActionMetadataHandler` makes every regular-file action output read-only and
            // executable (`0555`, or `0755` with `--experimental_writable_outputs`) once its
            // metadata is read, whatever kind of action produced it. Write, template-expansion and
            // copy actions therefore end up with the same mode as spawn outputs, which is part of a
            // file's entry in a remote action's input tree and so of the action cache key.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let p = std::path::Path::new(out_path.path_string());
                if let Ok(sm) = std::fs::symlink_metadata(p) {
                    if !sm.file_type().is_symlink() {
                        let target_mode = if opts.writable_outputs { 0o755 } else { 0o555 };
                        let _ = std::fs::set_permissions(
                            p,
                            std::fs::Permissions::from_mode(target_mode),
                        );
                    }
                }
            }
        }
    }

    // Record the action in the cache (`ActionCacheChecker.updateActionCache`): output digests and
    // the metadata digest over declared + discovered inputs (from `.d` depfiles and `/showIncludes`).
    if let Some(primary) = outputs.first() {
        let _record = zel_util::phase_timing::span("ac.record");
        let mut discovered: Vec<String> = Vec::new();
        let mut malformed_depfile = false;
        if let Some(reachable) = &include_scan_reachable {
            discovered.extend(
                reachable
                    .iter()
                    .filter(|path| include_scanning::is_prunable_header(path))
                    .map(|path| path.path_string().to_string()),
            );
        }
        if let ActionAnalysisMetadata::SpawnAction {
            unused_inputs_list, ..
        } = action
        {
            if unused_inputs_list.is_some() {
                for p in &declared_inputs {
                    if !pruned_unused_inputs.contains(p) {
                        discovered.push(p.clone());
                    }
                }
            }
            // Built once: `declared_inputs` is a Vec, and each discovered header is checked below.
            let declared_set: std::collections::HashSet<&str> =
                declared_inputs.iter().map(String::as_str).collect();
            for hdr in &show_includes_headers {
                if let Some(rel) = normalize_discovered_header(hdr, execroot.path_string()) {
                    if !declared_set.contains(rel.as_str()) && !pruned_unused_inputs.contains(&rel)
                    {
                        discovered.push(rel);
                    }
                }
            }
            for o in &outputs {
                if o.exec_path.path_string().ends_with(".d") {
                    if let Ok(b) = fs.read_file(&execroot.get_relative(&o.exec_path)) {
                        let deps = match parse_depfile(&decode_latin1(&b)) {
                            Ok(deps) => deps,
                            Err(_) => {
                                // Malformed depfile: do not record a cache entry, so the action
                                // re-executes instead of trusting incomplete discovered inputs.
                                malformed_depfile = true;
                                Vec::new()
                            }
                        };
                        for dep in deps {
                            if let Some(rel) =
                                normalize_discovered_header(&dep, execroot.path_string())
                            {
                                if !declared_set.contains(rel.as_str())
                                    && !pruned_unused_inputs.contains(&rel)
                                {
                                    discovered.push(rel);
                                }
                            }
                        }
                    }
                }
            }
            discovered.sort();
            discovered.dedup();
        }
        let files: BTreeMap<String, String> = outputs
            .iter()
            .map(|o| {
                let p = abs(&o.exec_path);
                invalidate_computed_digest(p.path_string());
                (
                    o.exec_path.path_string().to_string(),
                    out_digest_with(o, false).unwrap_or_default(),
                )
            })
            .collect();
        let recorded_md = {
            let mut all: Vec<(String, Option<String>)> = if has_unused_inputs_list {
                Vec::new()
            } else {
                let mut base: Vec<(String, Option<String>)> = pre_exec_inputs
                    .iter()
                    .filter(|(path, _)| {
                        include_scan_reachable.as_ref().is_none_or(|_| {
                            !include_scanning::is_prunable_header(&PathFragment::create(path))
                        })
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if declared_inputs
                    .iter()
                    .any(|p| p.as_str() == "bazel-out/volatile-status.txt")
                {
                    base.push((
                        "bazel-out/volatile-status.txt".to_string(),
                        input_digest_with("bazel-out/volatile-status.txt", false),
                    ));
                }
                base
            };
            for p in &discovered {
                let d = if p == "bazel-out/volatile-status.txt" {
                    input_digest_with("bazel-out/volatile-status.txt", false)
                } else {
                    pre_exec_inputs
                        .get(p)
                        .cloned()
                        .unwrap_or_else(|| input_digest_with(p, false))
                };
                all.push((p.clone(), d));
            }
            all.extend(tool_rf_entries.iter().cloned());
            all.sort();
            all.dedup();
            action_cache.compute_md_digest(&all)
        };
        // Drop stale entries keyed by secondary outputs (e.g. left by a previous action shape
        // that had a different primary output); the entry lives under the primary output only.
        action_cache.remove_all(outputs.iter().skip(1).map(|o| o.exec_path.path_string()));
        if !malformed_depfile {
            action_cache.put_entry(
                primary.exec_path.path_string(),
                ActionCacheEntry {
                    action_key,
                    used_client_env_digest: env_digest,
                    md_digest: recorded_md,
                    files,
                    discovered_inputs: discovered,
                    remote_outputs: remote_runner
                        .map(|r| {
                            r.persisted_remote_outputs(
                                outputs.iter().map(|o| o.exec_path.path_string()),
                            )
                        })
                        .unwrap_or_default(),
                },
            );
        }
    }
    if action.mnemonic() != "TestRunner" {
        let owner_str = action.owner().to_string();
        let shown = if let Some(filter) = &opts.output_filter {
            opts.compiled_output_filter.show_output(filter, &owner_str)
        } else {
            reporter.show_output(&owner_str)
        };
        if !shown {
            outcome.stdout.clear();
            outcome.stderr.clear();
        }
    }
    outcome.wall_time_ms = started.elapsed().as_millis() as u64;
    Ok(outcome)
}

/// `FileWriteStrategy.beginWrite`: opens `out_path` with truncate (without creating parent
/// directories or unlinking first), writes all bytes, flushes, and ORs executable bits when
/// `is_executable` is set.
pub fn file_write_strategy_write(
    out_path: &std::path::Path,
    content: &[u8],
    is_executable: bool,
) -> io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(out_path)?;
    f.write_all(content)?;
    f.flush()?;
    drop(f);
    if is_executable {
        zel_sandbox::set_executable_mode(out_path)?;
    }
    Ok(())
}

fn validate_and_chmod_tree_artifact(
    root: &std::path::Path,
    writable_outputs: bool,
) -> Result<(), String> {
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        writable: bool,
        depth: usize,
    ) -> Result<(), String> {
        if depth > 64 {
            return Err("Too many levels of symbolic links".to_string());
        }
        let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
        let mut children: Vec<std::path::PathBuf> =
            entries.filter_map(|e| e.ok().map(|x| x.path())).collect();
        children.sort();
        for child in children {
            let sm = std::fs::symlink_metadata(&child).map_err(|e| e.to_string())?;
            let ft = sm.file_type();
            if zel_vfs::is_junction_or_symlink(&child) {
                match std::fs::metadata(&child) {
                    Ok(_) => {}
                    Err(e)
                        if e.raw_os_error() == Some(40)
                            || e.raw_os_error() == Some(62)
                            || e.to_string()
                                .to_ascii_lowercase()
                                .contains("too many levels") =>
                    {
                        return Err("Too many levels of symbolic links".to_string());
                    }
                    Err(_) => {
                        let rel = zel_vfs::path_encoding::slash_separated(
                            child.strip_prefix(root).unwrap_or(&child),
                        );
                        return Err(format!("child {rel} is a dangling symbolic link"));
                    }
                }
            } else if ft.is_dir() {
                walk(root, &child, writable, depth + 1)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = if writable { 0o755 } else { 0o555 };
                    let _ = std::fs::set_permissions(&child, std::fs::Permissions::from_mode(mode));
                }
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = if writable { 0o755 } else { 0o555 };
                    let _ = std::fs::set_permissions(&child, std::fs::Permissions::from_mode(mode));
                }
            }
        }
        Ok(())
    }
    walk(root, root, writable_outputs, 0)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if writable_outputs { 0o755 } else { 0o555 };
        let _ = std::fs::set_permissions(root, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = writable_outputs;
    Ok(())
}

fn expand_param_file_args(
    argv: &[String],
    execroot: &PathFragment,
    fs: &dyn FileSystem,
) -> Vec<String> {
    let mut expanded = Vec::new();
    for arg in argv {
        expand_param_file_arg_recursive(arg, execroot, fs, &mut expanded, 0);
    }
    expanded
}

fn expand_param_file_arg_recursive(
    arg: &str,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    expanded: &mut Vec<String>,
    depth: usize,
) {
    if depth <= 64 {
        if let Some(escaped) = arg.strip_prefix("@@") {
            expanded.push(format!("@{escaped}"));
            return;
        }
        if let Some(param_path) = arg.strip_prefix('@') {
            let p = execroot.get_relative_str(param_path);
            if let Ok(b) = fs.read_file(&p) {
                let content = String::from_utf8_lossy(&b);
                for line in zel_util::jar::split_java_lines(&content) {
                    if !line.is_empty() {
                        expand_param_file_arg_recursive(line, execroot, fs, expanded, depth + 1);
                    }
                }
                return;
            }
        }
    }
    expanded.push(arg.to_string());
}

/// The checksum of the configuration an action runs in: derived from the output directory
/// (`bazel-out/<mnemonic>/...`) of its outputs and the analysed configurations.
fn config_checksum_of(opts: &ExecOptions, outputs: &[Artifact]) -> String {
    outputs
        .iter()
        .filter_map(|a| {
            a.exec_path
                .path_string()
                .split('/')
                .nth(1)
                .map(str::to_string)
        })
        .find_map(|dir| opts.config_checksums.get(&dir))
        .unwrap_or_default()
}

fn is_ijar_executable(exe: &str) -> bool {
    let base = exe.rsplit(['/', '\\']).next().unwrap_or(exe);
    base == "ijar" || base == "ijar.exe"
}

fn should_run_builtin_ijar(
    mnemonic: &str,
    argv: &[String],
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    remote: Option<&zel_remote::spawn_runner::RemoteSpawnRunner>,
) -> bool {
    let Some(exe) = argv.first().map(String::as_str) else {
        return false;
    };
    if !is_ijar_executable(exe) {
        return false;
    };
    if exe == "_bin/ijar" || exe.ends_with("/_bin/ijar") {
        return true;
    }
    let _ = mnemonic;
    if std::path::Path::new(exe).is_absolute() {
        !fs.exists(&PathFragment::create(exe), true)
    } else {
        !exists_in_action_fs(fs, execroot, exe, true, remote)
    }
}

fn execute_builtin_ijar(
    spawn: &Spawn,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
) -> io::Result<zel_sandbox::SpawnResult> {
    let t0 = std::time::Instant::now();
    let base_dir = std::path::Path::new(execroot.path_string());
    let raw_args: &[String] = if spawn.argv.len() > 1 {
        &spawn.argv[1..]
    } else {
        &[]
    };
    let read_pf = |p: &std::path::Path| -> Result<Vec<u8>, String> {
        let pf = PathFragment::create(&p.to_string_lossy());
        fs.read_file(&pf)
            .map_err(|e| format!("{}: {e}", p.display()))
    };
    let opts = match zel_util::ijar::parse_ijar_args_with_reader(raw_args, base_dir, &|p| {
        let bytes = read_pf(p)?;
        String::from_utf8(bytes).map_err(|e| format!("{}: {e}", p.display()))
    }) {
        Ok(o) => o,
        Err(msg) => {
            return Ok(zel_sandbox::SpawnResult {
                status: SpawnStatus::NonZeroExit,
                exit_code: 1,
                stderr: format!("ijar: {msg}\n").into_bytes(),
                wall_time_ms: t0.elapsed().as_millis() as u64,
                runner_name: "in-process".to_string(),
                ..Default::default()
            })
        }
    };
    let in_bytes = match read_pf(&opts.input_jar) {
        Ok(b) => b,
        Err(msg) => {
            return Ok(zel_sandbox::SpawnResult {
                status: SpawnStatus::NonZeroExit,
                exit_code: 1,
                stderr: format!("Opening zip \"{}\": {msg}\n", opts.input_jar.display())
                    .into_bytes(),
                wall_time_ms: t0.elapsed().as_millis() as u64,
                runner_name: "in-process".to_string(),
                ..Default::default()
            })
        }
    };
    match zel_util::ijar::process_jar_bytes(
        &in_bytes,
        opts.strip_jar,
        opts.target_label.as_deref(),
        opts.injecting_rule_kind.as_deref(),
        opts.verbose,
    ) {
        Ok((out_bytes, log)) => {
            let out_pf = PathFragment::create(&opts.output_jar.to_string_lossy());
            if let Some(parent) = out_pf.parent_directory() {
                fs.create_directory_and_parents(&parent)?;
            }
            fs.write_file(&out_pf, &out_bytes)?;
            let mut missing = Vec::new();
            for out in &spawn.outputs {
                if !fs.exists(&execroot.get_relative(out), true) {
                    missing.push(out.path_string().to_string());
                }
            }
            let status = if missing.is_empty() {
                SpawnStatus::Success
            } else {
                SpawnStatus::MissingOutputs
            };
            Ok(zel_sandbox::SpawnResult {
                status,
                exit_code: 0,
                stderr: log,
                wall_time_ms: t0.elapsed().as_millis() as u64,
                runner_name: "in-process".to_string(),
                missing,
                ..Default::default()
            })
        }
        Err(msg) => Ok(zel_sandbox::SpawnResult {
            status: SpawnStatus::NonZeroExit,
            exit_code: 1,
            stderr: format!("ijar: {msg}\n").into_bytes(),
            wall_time_ms: t0.elapsed().as_millis() as u64,
            runner_name: "in-process".to_string(),
            ..Default::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    /// Tests that start a build of the process-wide computed digest cache (which drops entries
    /// the last two builds did not use), or that rely on an entry staying in it, take this lock:
    /// run side by side they evict each other's entries.
    static COMPUTED_DIGEST_CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn computed_digest_cache_test_guard() -> std::sync::MutexGuard<'static, ()> {
        COMPUTED_DIGEST_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn digest_entry(n: u64) -> DigestEntry {
        (n, 1, 1, 1, vec![n as u8])
    }

    #[test]
    fn recording_state_is_reset_when_a_digest_computation_panics() {
        let r = std::panic::catch_unwind(|| {
            with_recorded_deps(|| {
                record_dep(&PathFragment::create("/x"));
                panic!("boom");
            })
        });
        assert!(r.is_err());
        // A new computation starts fresh instead of being treated as nested in the failed one.
        let ((), deps) = with_recorded_deps(|| record_dep(&PathFragment::create("/y")));
        assert_eq!(deps, Some(vec!["/y".to_string()]));
    }

    #[test]
    fn directory_inputs_are_hashed_once_per_build_while_remote_outputs_are_pending() {
        use crate::file_cache::tests::CountingFs;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zel_remote::options::{options_from_args, RemoteOptions};
        use zel_remote::spawn_runner::{
            LocalSpawnRunner, PersistedRemoteOutput, RemoteSpawnRunner,
        };
        let root = std::env::temp_dir().join(format!("zel-hybrid-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dir/sub")).unwrap();
        std::fs::write(root.join("dir/sub/a.h"), "a").unwrap();
        std::fs::write(root.join("dir/b.h"), "b").unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let execroot = PathFragment::create(root.to_str().unwrap());
        let remote = RemoteSpawnRunner::new(
            RemoteOptions::from_source(&options_from_args(&[])).unwrap(),
            None,
            std::sync::Arc::new(LocalSpawnRunner),
        )
        .unwrap();
        // An output known only by digest elsewhere keeps the runner in its "pending" state, so
        // directory inputs take the hybrid walk.
        let far_future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 3_600_000;
        remote.restore_remote_outputs(&std::collections::BTreeMap::from([(
            "out/remote.bin".to_string(),
            PersistedRemoteOutput {
                hash: "0".repeat(64),
                size_bytes: 1,
                executable: false,
                expires_at_ms: far_future,
            },
        )]));
        assert_eq!(remote.pending_remote_outputs(), 1);
        let fs = CountingFs {
            inner: zel_vfs::LocalFileSystem::default(),
            reads: std::sync::Arc::new(AtomicUsize::new(0)),
            stats: AtomicUsize::new(0),
        };
        let store = artifact_metadata::ArtifactMetadataStore::new();
        let digest = |store: Option<&artifact_metadata::ArtifactMetadataStore>| {
            super::hybrid_path_digest(
                DigestFunction::Sha256,
                &fs,
                &execroot,
                "dir",
                Some(&remote),
                true,
                store,
            )
        };
        let first = digest(Some(&store));
        assert!(first.is_some());
        let reads = fs.reads.load(Ordering::SeqCst);
        assert!(reads >= 2, "the first lookup reads the files: {reads}");
        for _ in 0..5 {
            assert_eq!(digest(Some(&store)), first);
        }
        assert_eq!(
            fs.reads.load(Ordering::SeqCst),
            reads,
            "a directory already digested in this build is not read again"
        );
        // A download in progress next to the files is not part of the directory.
        std::fs::write(root.join("dir/.zel-dl-b.h-1-0.tmp"), "partial").unwrap();
        assert_eq!(digest(None), first);
        std::fs::remove_file(root.join("dir/.zel-dl-b.h-1-0.tmp")).unwrap();
        // A path that does not resolve locally and is not in remote metadata either does not make
        // the digest depend on remote metadata: it is recorded, with the link and its target as
        // dependencies, and dropped when something is written at the target.
        #[cfg(unix)]
        {
            std::fs::create_dir_all(root.join("dang")).unwrap();
            std::os::unix::fs::symlink(root.join("nowhere"), root.join("dang/l")).unwrap();
            let dangling = |store: &artifact_metadata::ArtifactMetadataStore| {
                super::hybrid_path_digest(
                    DigestFunction::Sha256,
                    &fs,
                    &execroot,
                    "dang",
                    Some(&remote),
                    true,
                    Some(store),
                )
            };
            let before = store.computes();
            let d1 = dangling(&store);
            assert!(d1.is_some());
            assert_eq!(dangling(&store), d1);
            assert_eq!(store.computes() - before, 1, "memoized");
            store.invalidate_outputs(&[root.join("unrelated").to_str().unwrap().to_string()]);
            assert_eq!(dangling(&store), d1);
            assert_eq!(store.computes() - before, 1, "an unrelated write keeps it");
            store.invalidate_outputs(&[root.join("nowhere").to_str().unwrap().to_string()]);
            assert_eq!(dangling(&store), d1);
            assert_eq!(
                store.computes() - before,
                2,
                "a write at the target drops it"
            );
            // Once remote metadata resolves the target, the digest depends on it and on its
            // lease, so it is no longer recorded.
            remote.restore_remote_outputs(&std::collections::BTreeMap::from([(
                "nowhere".to_string(),
                PersistedRemoteOutput {
                    hash: "1".repeat(64),
                    size_bytes: 1,
                    executable: false,
                    expires_at_ms: far_future,
                },
            )]));
            store.invalidate_outputs(&[root.join("nowhere").to_str().unwrap().to_string()]);
            let before = store.computes();
            let d2 = dangling(&store);
            assert_ne!(d2, d1, "the remote entry is part of the digest");
            assert!(dangling(&store).is_some());
            assert_eq!(store.computes() - before, 2, "not memoized");
        }
        // A link between directories of the execroot does not involve remote metadata: the tree
        // is digested once per build (it used to be walked again by every action).
        #[cfg(unix)]
        {
            std::fs::create_dir_all(root.join("inl/real")).unwrap();
            std::fs::write(root.join("inl/real/y.h"), "y").unwrap();
            std::fs::create_dir_all(root.join("inl2")).unwrap();
            std::os::unix::fs::symlink(root.join("inl/real"), root.join("inl2/link")).unwrap();
            let inl = |store: &artifact_metadata::ArtifactMetadataStore| {
                super::hybrid_path_digest(
                    DigestFunction::Sha256,
                    &fs,
                    &execroot,
                    "inl2",
                    Some(&remote),
                    true,
                    Some(store),
                )
            };
            let before = store.computes();
            let d = inl(&store);
            assert!(d.is_some());
            assert_eq!(inl(&store), d);
            assert_eq!(store.computes() - before, 1, "memoized");
            // Unrelated writes keep it; a write below the link's target drops it.
            store.invalidate_outputs(&[root.join("unrelated").to_str().unwrap().to_string()]);
            assert_eq!(inl(&store), d);
            assert_eq!(store.computes() - before, 1, "an unrelated write keeps it");
            std::fs::write(root.join("inl/real/y.h"), "changed").unwrap();
            store.invalidate_outputs(&[root.join("inl/real/y.h").to_str().unwrap().to_string()]);
            assert_ne!(inl(&store), d, "a write at the target is seen");
        }
        // A linked directory outside the execroot: the entry depends on where the link resolves
        // to, so an action writing elsewhere leaves it alone and one writing there drops it.
        #[cfg(unix)]
        {
            let outside = std::env::temp_dir()
                .join(format!("zel-hybrid-tree-outside-{}", std::process::id()));
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("x.h"), "x").unwrap();
            std::fs::create_dir_all(root.join("ext")).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("ext/link")).unwrap();
            let ext = |store: &artifact_metadata::ArtifactMetadataStore| {
                super::hybrid_path_digest(
                    DigestFunction::Sha256,
                    &fs,
                    &execroot,
                    "ext",
                    Some(&remote),
                    true,
                    Some(store),
                )
            };
            let before = store.computes();
            assert!(ext(&store).is_some());
            assert!(ext(&store).is_some());
            assert_eq!(
                store.computes() - before,
                1,
                "reused until something there is written"
            );
            store.invalidate_outputs(&[execroot
                .get_relative_str("elsewhere/out.o")
                .path_string()
                .to_string()]);
            assert!(ext(&store).is_some());
            assert_eq!(store.computes() - before, 1, "an unrelated write keeps it");
            let canonical_outside = std::fs::canonicalize(&outside).unwrap();
            store.invalidate_outputs(&[canonical_outside
                .join("x.h")
                .to_str()
                .unwrap()
                .to_string()]);
            assert!(ext(&store).is_some());
            assert_eq!(
                store.computes() - before,
                2,
                "a write at the target drops it"
            );
            let _ = std::fs::remove_dir_all(&outside);
        }
        // The same value without a store, and a change followed by an invalidation is seen.
        assert_eq!(digest(None), first);
        // An action that writes somewhere else leaves the entry alone.
        let reads_before = fs.reads.load(Ordering::SeqCst);
        store.invalidate_outputs(&[execroot
            .get_relative_str("elsewhere/out.o")
            .path_string()
            .to_string()]);
        assert_eq!(digest(Some(&store)), first);
        assert_eq!(fs.reads.load(Ordering::SeqCst), reads_before);
        std::fs::write(root.join("dir/b.h"), "changed").unwrap();
        store.invalidate_outputs(&[execroot
            .get_relative_str("dir/b.h")
            .path_string()
            .to_string()]);
        assert_ne!(digest(Some(&store)), first);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn os_resolution_deps_cover_skipped_links_and_missing_targets() {
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("zel-os-resolution-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("real/inner")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        // `via` is a link; `via/../missing` goes through it and then up from its target.
        std::os::unix::fs::symlink(root.join("real/inner"), root.join("via")).unwrap();
        let path = root.join("via/../missing");
        let (_, deps) = with_recorded_deps(|| {
            record_os_resolution_deps(path.to_str().unwrap());
        });
        let deps = deps.expect("deps stay known");
        let want = |p: std::path::PathBuf| p.to_str().unwrap().to_string();
        assert!(deps.contains(&want(root.join("via"))), "{deps:?}");
        // Where the OS looks for the missing entry: below the link's target's parent.
        assert!(deps.contains(&want(root.join("real/missing"))), "{deps:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn remembered_plain_directories_are_forgotten_after_an_invalidation() {
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("zel-plain-epoch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        std::fs::write(root.join("d/f"), "x").unwrap();
        std::fs::write(root.join("elsewhere/f"), "y").unwrap();
        let fs = zel_vfs::LocalFileSystem::default();
        let path = PathFragment::create(root.join("d/f").to_str().unwrap());
        let resolve = || {
            with_recorded_deps(|| resolve_symlink_path(&fs, &path).unwrap())
                .0
                .path_string()
                .to_string()
        };
        let before = resolve();
        assert!(before.ends_with("/d/f"));
        // The directory becomes a link; until something is invalidated the old answer may stand,
        // after an invalidation it must not.
        std::fs::remove_dir_all(root.join("d")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join("d")).unwrap();
        let store = artifact_metadata::ArtifactMetadataStore::new();
        store.invalidate_outputs(&[root.join("d").to_str().unwrap().to_string()]);
        assert!(resolve().ends_with("/elsewhere/f"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_directory_digested_while_nothing_was_pending_sees_remote_children_later() {
        use zel_remote::options::{options_from_args, RemoteOptions};
        use zel_remote::spawn_runner::{
            LocalSpawnRunner, PersistedRemoteOutput, RemoteSpawnRunner,
        };
        let root = std::env::temp_dir().join(format!("zel-slow-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("dir/a.h"), "a").unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let execroot = PathFragment::create(root.to_str().unwrap());
        let remote = RemoteSpawnRunner::new(
            RemoteOptions::from_source(&options_from_args(&[])).unwrap(),
            None,
            std::sync::Arc::new(LocalSpawnRunner),
        )
        .unwrap();
        let fs = zel_vfs::LocalFileSystem::default();
        let store = artifact_metadata::ArtifactMetadataStore::new();
        let digest = || {
            super::hybrid_path_digest(
                DigestFunction::Sha256,
                &fs,
                &execroot,
                "dir",
                Some(&remote),
                true,
                Some(&store),
            )
        };
        let local_only = digest();
        // Remote metadata for a child of the directory arrives (before the store hears of it):
        // the next digest must include it, not the one recorded for local files only.
        remote.restore_remote_outputs(&std::collections::BTreeMap::from([(
            "dir/remote.o".to_string(),
            PersistedRemoteOutput {
                hash: "b".repeat(64),
                size_bytes: 1,
                executable: false,
                expires_at_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64
                    + 3_600_000,
            },
        )]));
        store.invalidate_outputs(&[execroot
            .get_relative_str("dir/remote.o")
            .path_string()
            .to_string()]);
        assert_ne!(digest(), local_only);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inputs_digested_again_in_a_build_with_pending_remote_outputs_touch_no_files() {
        use crate::file_cache::tests::CountingFs;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zel_remote::options::{options_from_args, RemoteOptions};
        use zel_remote::spawn_runner::{LocalSpawnRunner, RemoteSpawnRunner};
        let root = std::env::temp_dir().join(format!("zel-slow-memo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dir/sub")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for f in ["dir/sub/a.h", "dir/b.h"] {
            std::fs::write(root.join(f), f).unwrap();
            std::fs::File::options()
                .write(true)
                .open(root.join(f))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let root = std::fs::canonicalize(&root).unwrap();
        let execroot = PathFragment::create(root.to_str().unwrap());
        let remote = RemoteSpawnRunner::new(
            RemoteOptions::from_source(&options_from_args(&[])).unwrap(),
            None,
            std::sync::Arc::new(LocalSpawnRunner),
        )
        .unwrap();
        remote.restore_remote_outputs(&std::collections::BTreeMap::from([(
            "out/remote.bin".to_string(),
            zel_remote::spawn_runner::PersistedRemoteOutput {
                hash: "0".repeat(64),
                size_bytes: 1,
                executable: false,
                expires_at_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64
                    + 3_600_000,
            },
        )]));
        let fs = CountingFs {
            inner: zel_vfs::LocalFileSystem::default(),
            reads: std::sync::Arc::new(AtomicUsize::new(0)),
            stats: AtomicUsize::new(0),
        };
        let store = artifact_metadata::ArtifactMetadataStore::new();
        let digest = |rel: &str| {
            super::hybrid_path_digest(
                DigestFunction::Sha256,
                &fs,
                &execroot,
                rel,
                Some(&remote),
                true,
                Some(&store),
            )
        };
        let (file, tree) = (digest("dir/b.h"), digest("dir"));
        assert!(file.is_some() && tree.is_some());
        let stats = fs.stats.load(Ordering::SeqCst);
        // Every further action using these inputs is answered without touching the disk.
        for _ in 0..3 {
            assert_eq!(
                (digest("dir/b.h"), digest("dir")),
                (file.clone(), tree.clone())
            );
        }
        assert_eq!(fs.stats.load(Ordering::SeqCst), stats);
        // A write to the file drops its entry, and the new content is seen.
        std::fs::write(root.join("dir/b.h"), "changed!").unwrap();
        store.invalidate_outputs(&[execroot
            .get_relative_str("dir/b.h")
            .path_string()
            .to_string()]);
        assert_ne!(digest("dir/b.h"), file);
        assert_ne!(digest("dir"), tree);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hybrid_directory_walk_reuses_cached_file_digests() {
        use crate::file_cache::tests::CountingFs;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zel_remote::options::{options_from_args, RemoteOptions};
        use zel_remote::spawn_runner::{LocalSpawnRunner, RemoteSpawnRunner};
        let root = std::env::temp_dir().join(format!("zel-hybrid-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dir/sub")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for f in ["dir/sub/a.h", "dir/b.h"] {
            std::fs::write(root.join(f), f).unwrap();
            std::fs::File::options()
                .write(true)
                .open(root.join(f))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let root = std::fs::canonicalize(&root).unwrap();
        let execroot = PathFragment::create(root.to_str().unwrap());
        let remote = RemoteSpawnRunner::new(
            RemoteOptions::from_source(&options_from_args(&[])).unwrap(),
            None,
            std::sync::Arc::new(LocalSpawnRunner),
        )
        .unwrap();
        // An output known only by digest elsewhere makes directory inputs take the hybrid walk.
        remote.restore_remote_outputs(&std::collections::BTreeMap::from([(
            "out/remote.bin".to_string(),
            zel_remote::spawn_runner::PersistedRemoteOutput {
                hash: "0".repeat(64),
                size_bytes: 1,
                executable: false,
                expires_at_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64
                    + 3_600_000,
            },
        )]));
        assert_eq!(remote.pending_remote_outputs(), 1);
        let fs = CountingFs {
            inner: zel_vfs::LocalFileSystem::default(),
            reads: std::sync::Arc::new(AtomicUsize::new(0)),
            stats: AtomicUsize::new(0),
        };
        // Without a store nothing is memoized per build, as for the first digest of a new build.
        let digest = || {
            super::hybrid_path_digest(
                DigestFunction::Sha256,
                &fs,
                &execroot,
                "dir",
                Some(&remote),
                true,
                None,
            )
        };
        let first = digest();
        assert!(first.is_some());
        let reads = fs.reads.load(Ordering::SeqCst);
        assert_eq!(digest(), first);
        assert_eq!(
            fs.reads.load(Ordering::SeqCst),
            reads,
            "unchanged files are not read again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "timing probe, run by hand"]
    fn probe_repeated_builds_over_many_directory_inputs() {
        let _digest_cache = computed_digest_cache_test_guard();
        use zel_remote::options::{options_from_args, RemoteOptions};
        use zel_remote::spawn_runner::{
            LocalSpawnRunner, PersistedRemoteOutput, RemoteSpawnRunner,
        };
        let root = std::env::temp_dir().join(format!("zel-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (dirs, files) = (200usize, 300usize);
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for d in 0..dirs {
            std::fs::create_dir_all(root.join(format!("d{d}/sub"))).unwrap();
            for f in 0..files {
                let p = root.join(format!("d{d}/sub/f{f}.h"));
                std::fs::write(&p, format!("{d} {f}")).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&p)
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            }
        }
        let root = std::fs::canonicalize(&root).unwrap();
        let execroot = PathFragment::create(root.to_str().unwrap());
        let remote = RemoteSpawnRunner::new(
            RemoteOptions::from_source(&options_from_args(&[])).unwrap(),
            None,
            std::sync::Arc::new(LocalSpawnRunner),
        )
        .unwrap();
        remote.restore_remote_outputs(&std::collections::BTreeMap::from([(
            "out/remote.bin".to_string(),
            PersistedRemoteOutput {
                hash: "0".repeat(64),
                size_bytes: 1,
                executable: false,
                expires_at_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64
                    + 3_600_000,
            },
        )]));
        let fs = zel_vfs::LocalFileSystem::default();
        for build in 0..5 {
            begin_computed_digest_cache_build();
            let store = artifact_metadata::ArtifactMetadataStore::new();
            let started = std::time::Instant::now();
            std::thread::scope(|s| {
                for t in 0..64usize {
                    let (fs, execroot, remote, store) = (&fs, &execroot, &remote, &store);
                    s.spawn(move || {
                        // Every thread asks for every directory, as actions sharing inputs do.
                        for i in 0..dirs {
                            let d = (i + t) % dirs;
                            let r = super::hybrid_path_digest(
                                DigestFunction::Sha256,
                                fs,
                                execroot,
                                &format!("d{d}"),
                                Some(remote),
                                true,
                                Some(store),
                            );
                            assert!(r.is_some());
                        }
                    });
                }
            });
            eprintln!("build {build}: {:?}", started.elapsed());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn memoized_inputs_cost_no_filesystem_calls_with_a_remote_runner() {
        use crate::file_cache::tests::CountingFs;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zel_remote::options::{options_from_args, RemoteOptions};
        use zel_remote::spawn_runner::{LocalSpawnRunner, RemoteSpawnRunner};
        let root = std::env::temp_dir().join(format!("zel-hybrid-fast-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::write(root.join("a/b/c/f.h"), "f").unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let execroot = PathFragment::create(root.to_str().unwrap());
        let remote = RemoteSpawnRunner::new(
            RemoteOptions::from_source(&options_from_args(&[])).unwrap(),
            None,
            std::sync::Arc::new(LocalSpawnRunner),
        )
        .unwrap();
        let fs = CountingFs {
            inner: zel_vfs::LocalFileSystem::default(),
            reads: std::sync::Arc::new(AtomicUsize::new(0)),
            stats: AtomicUsize::new(0),
        };
        let store = artifact_metadata::ArtifactMetadataStore::new();
        let digest = || {
            super::hybrid_path_digest(
                DigestFunction::Sha256,
                &fs,
                &execroot,
                "a/b/c/f.h",
                Some(&remote),
                true,
                Some(&store),
            )
        };
        let first = digest();
        assert!(first.is_some());
        let after_first = fs.stats.load(Ordering::SeqCst);
        assert!(after_first > 0);
        assert!(store.contains("a/b/c/f.h"));
        assert_eq!(digest(), first);
        assert_eq!(
            fs.stats.load(Ordering::SeqCst),
            after_first,
            "a memoized input must not be resolved or stat'ed again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolving_many_tree_entries_does_not_restat_their_ancestors() {
        use crate::file_cache::tests::CountingFs;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = std::env::temp_dir().join(format!("zel-ancestors-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b/c/d")).unwrap();
        for i in 0..50 {
            std::fs::write(root.join(format!("a/b/c/d/f{i}")), "x").unwrap();
        }
        let root = std::fs::canonicalize(&root).unwrap();
        let fs = CountingFs {
            inner: zel_vfs::LocalFileSystem::default(),
            reads: std::sync::Arc::new(AtomicUsize::new(0)),
            stats: AtomicUsize::new(0),
        };
        let resolve_all = |recorded: bool| {
            let run = || {
                for i in 0..50 {
                    let p =
                        PathFragment::create(root.join(format!("a/b/c/d/f{i}")).to_str().unwrap());
                    super::resolve_symlink_path(&fs, &p).unwrap();
                }
            };
            fs.stats.store(0, Ordering::SeqCst);
            if recorded {
                super::with_recorded_deps(run);
            } else {
                run();
            }
            fs.stats.load(Ordering::SeqCst)
        };
        let plain = resolve_all(false);
        let recorded = resolve_all(true);
        // Every entry resolves all its ancestors without the cache; with it, each directory
        // is looked at once and only the 50 leaves are stat'ed on top.
        assert!(
            recorded < plain / 2,
            "{recorded} stats with the cache, {plain} without"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Not a test: `cargo test -p zel-exec --lib bench_no_change_inputs -- --ignored --nocapture`
    /// times what a build with nothing changed spends digesting the inputs of its actions.
    #[test]
    #[ignore]
    fn bench_no_change_inputs() {
        let _digest_cache = computed_digest_cache_test_guard();
        use zel_remote::options::{options_from_args, RemoteOptions};
        use zel_remote::spawn_runner::{
            LocalSpawnRunner, PersistedRemoteOutput, RemoteSpawnRunner,
        };
        let root = std::env::temp_dir().join(format!("zel-bench-inputs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (dirs, per_dir) = (
            std::env::var("BENCH_DIRS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2000),
            18,
        );
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let mut rels = Vec::new();
        for d in 0..dirs {
            let dir = root.join(format!("pkg{}/sub{}/inc", d % 50, d));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..per_dir {
                let path = dir.join(format!("f{f}.h"));
                std::fs::write(&path, format!("{d} {f}")).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
                rels.push(format!("pkg{}/sub{}/inc/f{f}.h", d % 50, d));
            }
        }
        let root = std::fs::canonicalize(&root).unwrap();
        let execroot = PathFragment::create(root.to_str().unwrap());
        let remote = RemoteSpawnRunner::new(
            RemoteOptions::from_source(&options_from_args(&[])).unwrap(),
            None,
            std::sync::Arc::new(LocalSpawnRunner),
        )
        .unwrap();
        let pending = std::env::var("BENCH_PENDING").is_ok();
        if pending {
            let far = u64::MAX / 4;
            remote.restore_remote_outputs(&std::collections::BTreeMap::from([(
                "bazel-out/x/out.o".to_string(),
                PersistedRemoteOutput {
                    hash: "a".repeat(64),
                    size_bytes: 3,
                    executable: false,
                    expires_at_ms: far,
                },
            )]));
        }
        let fs = zel_vfs::LocalFileSystem::default();
        for pass in 0..4 {
            begin_computed_digest_cache_build();
            let store = artifact_metadata::ArtifactMetadataStore::new();
            let t = std::time::Instant::now();
            std::thread::scope(|sc| {
                for chunk in rels.chunks(rels.len() / 8 + 1) {
                    let (fs, execroot, remote, store) = (&fs, &execroot, &remote, &store);
                    sc.spawn(move || {
                        // Every input is asked for by four actions.
                        for _ in 0..4 {
                            for rel in chunk {
                                hybrid_path_digest(
                                    DigestFunction::Sha256,
                                    fs,
                                    execroot,
                                    rel,
                                    Some(remote),
                                    true,
                                    Some(store),
                                );
                            }
                        }
                    });
                }
            });
            eprintln!(
                "pass {pass}: {:?} for {} inputs x4 (pending={pending}, computes {})",
                t.elapsed(),
                rels.len(),
                store.computes()
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hybrid_path_digest_memoizes_local_inputs_when_a_remote_runner_is_configured() {
        use zel_remote::options::{options_from_args, RemoteOptions};
        use zel_remote::spawn_runner::{LocalSpawnRunner, RemoteSpawnRunner};
        let root = std::env::temp_dir().join(format!("zel-hybrid-memo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("tree/sub")).unwrap();
        std::fs::write(root.join("tree/sub/a.h"), "a").unwrap();
        std::fs::write(root.join("f.h"), "f").unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let execroot = PathFragment::create(root.to_str().unwrap());
        let remote = RemoteSpawnRunner::new(
            RemoteOptions::from_source(&options_from_args(&[])).unwrap(),
            None,
            std::sync::Arc::new(LocalSpawnRunner),
        )
        .unwrap();
        let fs = zel_vfs::LocalFileSystem::default();
        let store = artifact_metadata::ArtifactMetadataStore::new();
        let digest = |rel: &str| {
            super::hybrid_path_digest(
                DigestFunction::Sha256,
                &fs,
                &execroot,
                rel,
                Some(&remote),
                true,
                Some(&store),
            )
        };
        let (tree1, file1) = (digest("tree"), digest("f.h"));
        assert!(tree1.is_some() && file1.is_some());
        assert_eq!(store.computes(), 2, "both inputs go through the store");
        let before = store.computes();
        // Repeated lookups, as for every action sharing these inputs, hit the store.
        assert_eq!((digest("tree"), digest("f.h")), (tree1, file1));
        assert_eq!(store.computes() - before, 0);
        #[cfg(unix)]
        {
            // An entry reached through a symlink depends on the link itself, not just its target.
            std::os::unix::fs::symlink(root.join("f.h"), root.join("lnk")).unwrap();
            assert!(digest("lnk").is_some());
            let before = store.computes();
            assert!(digest("lnk").is_some());
            assert_eq!(store.computes() - before, 0);
            store.invalidate_outputs(&[root.join("lnk").to_str().unwrap().to_string()]);
            assert!(digest("lnk").is_some());
            assert_eq!(
                store.computes() - before,
                1,
                "rewriting the link drops the entry"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn digest_cache_keeps_the_whole_working_set_of_a_build() {
        let mut c = DigestCache::default();
        let key = |i: u64| (DigestFunction::Sha256, format!("f{i}"));
        // Far more files than any LRU capacity: all of them are served within the build and
        // survive into the next one while they are used.
        for i in 0..1000 {
            c.insert(key(i), digest_entry(i));
        }
        c.begin_build();
        for round in 0..3 {
            for i in 0..1000 {
                assert!(c.get(&key(i)).is_some(), "f{i} evicted in round {round}");
            }
            c.begin_build();
        }
    }

    #[test]
    fn digests_used_in_every_build_survive_any_number_of_builds() {
        // A private cache: rotating the process-wide one would evict other tests' digests.
        let cache = ShardedDigestCache::new();
        let keys: Vec<DigestKey> = (0..200)
            .map(|i| (DigestFunction::Sha256, format!("dir/file{i}")))
            .collect();
        for k in &keys {
            let mut shard = cache.shard(k).write().unwrap();
            shard.insert(k.clone(), (1, 2, 3, 4, vec![9]));
        }
        for build in 2..=6 {
            cache.begin_build();
            for k in &keys {
                let hit = cache.shard(k).write().unwrap().get(k).is_some();
                assert!(hit, "build {build}: {k:?} was dropped");
            }
        }
    }

    #[test]
    fn sharded_digest_cache_drops_unused_entries_in_every_shard() {
        let c = ShardedDigestCache::new();
        let key = |i: u64| (DigestFunction::Sha256, format!("f{i}"));
        let put = |k: DigestKey, i: u64| c.shard(&k).write().unwrap().insert(k, digest_entry(i));
        let has = |k: &DigestKey| c.shard(k).write().unwrap().get(k).is_some();
        for i in 0..200 {
            put(key(i), i);
        }
        c.begin_build();
        // Only some files are used during the next build, so most shards see few or no hits.
        assert!(has(&key(0)));
        c.begin_build();
        assert!(has(&key(0)));
        assert!(
            !has(&key(1)),
            "an unused entry is dropped wherever it lives"
        );
        assert!((2..200).all(|i| !has(&key(i))));
    }

    #[test]
    fn digest_cache_drops_files_a_whole_build_did_not_use() {
        let mut c = DigestCache::default();
        let key = |i: u64| (DigestFunction::Sha256, format!("f{i}"));
        c.insert(key(0), digest_entry(0));
        c.insert(key(1), digest_entry(1));
        c.begin_build();
        assert!(c.get(&key(0)).is_some());
        c.begin_build();
        assert!(c.get(&key(0)).is_some());
        assert!(c.get(&key(1)).is_none());
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn digest_cache_repeated_build_start_keeps_the_last_working_set() {
        let mut c = DigestCache::default();
        let key = |i: u64| (DigestFunction::Sha256, format!("f{i}"));
        c.insert(key(0), digest_entry(0));
        c.begin_build();
        c.begin_build();
        c.begin_build();
        assert!(c.get(&key(0)).is_some());
    }

    #[test]
    fn digest_cache_remove_and_retain_cover_both_generations() {
        let mut c = DigestCache::default();
        let key = |i: u64| (DigestFunction::Sha256, format!("f{i}"));
        c.insert(key(0), digest_entry(0));
        c.begin_build();
        c.insert(key(1), digest_entry(1));
        c.remove(&key(0));
        assert!(c.get(&key(0)).is_none());
        c.begin_build();
        c.retain(|(_, p)| p != "f1");
        assert!(c.get(&key(1)).is_none());
    }

    #[test]
    fn shell_quote_matches_shell_escaper() {
        assert_eq!(super::shell_quote(""), "''");
        assert_eq!(super::shell_quote("a/b-c_d.e"), "a/b-c_d.e");
        assert_eq!(super::shell_quote("a=b"), "'a=b'");
        assert_eq!(super::shell_quote("~foo"), "'~foo'");
        assert_eq!(super::shell_quote("a~b"), "a~b");
        assert_eq!(super::shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn describe_command_abbreviates_long_argv() {
        let argv: Vec<String> = (0..50).map(|i| format!("argument-number-{i}")).collect();
        let d =
            super::describe_command(&argv, &BTreeMap::new(), &PathFragment::create("/x"), false);
        assert!(d.contains(" ... (remaining "), "{d}");
        assert!(d.ends_with(" arguments skipped)"), "{d}");
    }

    use super::*;
    use zel_cmdline::Label;
    use zel_vfs::InMemoryFileSystem;

    #[test]
    fn shared_map_clones_see_later_registrations() {
        let map: SharedMap<String> = SharedMap::default();
        let reader = map.clone();
        assert_eq!(reader.get("k"), None);
        map.insert("k".into(), "v1".into());
        assert_eq!(reader.get("k").as_deref(), Some("v1"));
        map.insert("k".into(), "v2".into());
        reader.update("k", |v| v.push('!'));
        assert_eq!(map.get("k").as_deref(), Some("v2!"));
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn staging_links_exactly_the_missing_source_files_of_a_large_build() {
        let fs = InMemoryFileSystem::default();
        let (ws, er) = (PathFragment::create("/ws"), PathFragment::create("/er"));
        fs.create_directory_and_parents(&ws).unwrap();
        fs.create_directory_and_parents(&er).unwrap();
        let owner = Label::parse_canonical("//pkg:compile").unwrap();
        let mut arts = Vec::new();
        for i in 0..3000 {
            let name = format!("pkg/f{i}.h");
            if i % 3 != 2 {
                // A file that is not in the workspace is never staged.
                fs.create_directory_and_parents(&ws.get_relative_str("pkg"))
                    .unwrap();
                fs.write_file(&ws.get_relative_str(&name), b"h").unwrap();
            }
            if i % 3 == 0 {
                // Staged by an earlier build (or by the symlink forest).
                fs.create_directory_and_parents(&er.get_relative_str("pkg"))
                    .unwrap();
                fs.write_file(&er.get_relative_str(&name), b"h").unwrap();
            }
            let art = Artifact::source(PathFragment::create(&name), owner.clone());
            arts.push(art.clone());
            arts.push(art);
        }
        stage_source_artifacts(&fs, &ws, &er, &arts, std::slice::from_ref(&ws)).unwrap();
        for i in 0..3000 {
            let found = fs.exists(&er.get_relative_str(&format!("pkg/f{i}.h")), true);
            assert_eq!(found, i % 3 != 2, "f{i}.h");
        }
    }

    #[test]
    fn include_scanning_prunes_only_unreferenced_header_inputs() {
        let fs = InMemoryFileSystem::default();
        let execroot = PathFragment::create("/execroot");
        fs.create_directory_and_parents(&execroot).unwrap();
        for (path, content) in [
            ("src.cc", b"#include \"used.h\"\n".as_slice()),
            ("used.h", b"".as_slice()),
            ("unused.h", b"".as_slice()),
            ("tool.h", b"".as_slice()),
        ] {
            fs.write_file(&execroot.get_relative_str(path), content)
                .unwrap();
        }
        let owner = Label::parse_canonical("//pkg:compile").unwrap();
        let source = Artifact::source(PathFragment::create("src.cc"), owner.clone());
        let used = Artifact::source(PathFragment::create("used.h"), owner.clone());
        let unused = Artifact::source(PathFragment::create("unused.h"), owner.clone());
        let tool = Artifact::source(PathFragment::create("tool.h"), owner);
        let inputs = vec![source, used, unused, tool.clone()];
        let tools = vec![tool.clone()];
        let execution_info = BTreeMap::from([("zel-include-scanning".to_string(), String::new())]);
        let argv = vec!["cc".into(), "-I.".into()];
        let reachable = scan_compile_inputs(
            "CppCompile",
            &argv,
            &execution_info,
            &inputs,
            &tools,
            &execroot,
            &fs,
            None,
        )
        .unwrap();
        let mut spawn = Spawn {
            argv,
            mnemonic: "CppCompile".into(),
            inputs: inputs
                .iter()
                .map(|input| input.exec_path.clone().into_fragment())
                .collect(),
            tool_inputs: vec![tool.exec_path.clone().into_fragment()],
            ..Default::default()
        };
        prune_scanned_include_inputs(&mut spawn, Some(&reachable));
        assert!(spawn.inputs.contains(&PathFragment::create("src.cc")));
        assert!(spawn.inputs.contains(&PathFragment::create("used.h")));
        assert!(spawn.inputs.contains(&PathFragment::create("tool.h")));
        assert!(!spawn.inputs.contains(&PathFragment::create("unused.h")));
    }

    #[test]
    fn test_incremental_action_cache_hit() {
        let fs = InMemoryFileSystem::default();
        let execroot = PathFragment::create("/execroot/_main");
        fs.create_directory_and_parents(&execroot).unwrap();

        let lbl = Label::parse_canonical("//pkg:out").unwrap();
        let out_art = Artifact::derived(
            "darwin-fastbuild",
            PathFragment::create("pkg/out.txt"),
            lbl.clone(),
        );
        let action = ActionAnalysisMetadata::FileWriteAction {
            owner: lbl,
            output: out_art,
            content: b"cached content".to_vec(),
            is_executable: false,
            inputs: Vec::new(),
            param_file_spec: None,
        };

        let cache = CompactPersistentActionCache::new();
        let reporter = Reporter::new();

        // First execution: cache miss
        let out1 = execute_action(&action, &execroot, &fs, &cache, &reporter, false).unwrap();
        assert!(!out1.cache_hit);
        assert_eq!(out1.exit_code, 0);

        // Second execution without changes: cache hit!
        let out2 = execute_action(&action, &execroot, &fs, &cache, &reporter, false).unwrap();
        assert!(out2.cache_hit);
        assert_eq!(out2.exit_code, 0);
    }

    /// `Action.executeUnconditionally()` (`CopyWithoutCachingAction`): never an action-cache hit.
    #[cfg(unix)]
    #[test]
    fn execute_unconditionally_spawn_is_never_an_action_cache_hit() {
        let d = std::env::temp_dir().join(format!("zel-unconditional-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("pkg")).unwrap();
        let execroot = PathFragment::create(d.to_str().unwrap());
        let fs = zel_vfs::LocalFileSystem::default();
        let lbl = Label::parse_canonical("//pkg:t").unwrap();
        let out = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/out.txt"),
            lbl.clone(),
        );
        let make = |unconditional: bool| ActionAnalysisMetadata::SpawnAction {
            owner: lbl.clone(),
            mnemonic: "Touch".to_string(),
            progress_message: String::new(),
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("echo hi > {}", out.exec_path.path_string()),
            ],
            env: BTreeMap::new().into(),
            inherited_env: Default::default(),
            unset_env: Default::default(),
            inputs: Default::default(),
            outputs: vec![out.clone()],
            execution_info: BTreeMap::new().into(),
            tools: Vec::new(),
            unused_inputs_list: None,
            java_compile: None,
            deferred_command_line: None,
            resource_set: Default::default(),
            execution_platform: None,
            owner_is_tool: false,
            execute_unconditionally: unconditional,
        };
        let reporter = Reporter::new();
        for (unconditional, second_is_hit) in [(false, true), (true, false)] {
            let cache = CompactPersistentActionCache::new();
            let act = make(unconditional);
            let first = execute_action(&act, &execroot, &fs, &cache, &reporter, false).unwrap();
            assert!(first.succeeded() && !first.cache_hit);
            let second = execute_action(&act, &execroot, &fs, &cache, &reporter, false).unwrap();
            assert_eq!(
                second.cache_hit, second_is_hit,
                "unconditional={unconditional}"
            );
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn file_write_preserves_raw_bytes_and_makes_outputs_read_only_executable() {
        let d = std::env::temp_dir().join(format!("zel-fw-raw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let execroot = PathFragment::create(d.to_str().unwrap());
        let fs = zel_vfs::LocalFileSystem::default();
        let cache = CompactPersistentActionCache::new();
        let reporter = Reporter::new();

        // Even with .runfiles_manifest suffix, bytes (incl. CRLF and invalid UTF-8) are written verbatim.
        let raw = b"k rel/path\r\n\xff\xfe".to_vec();
        let lbl = Label::parse_canonical("//pkg:m").unwrap();
        let out_art = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/t.runfiles_manifest"),
            lbl.clone(),
        );
        let act = ActionAnalysisMetadata::FileWriteAction {
            owner: lbl.clone(),
            output: out_art.clone(),
            content: raw.clone(),
            is_executable: false,
            inputs: Vec::new(),
            param_file_spec: None,
        };
        let res = execute_action(&act, &execroot, &fs, &cache, &reporter, false).unwrap();
        assert!(res.succeeded());
        assert_eq!(
            std::fs::read(d.join(out_art.exec_path.path_string())).unwrap(),
            raw
        );

        // The action ORs 0111 onto the written file's mode, and the post-action step then makes
        // every regular-file output read-only and executable like Bazel's `ActionMetadataHandler`.
        let exe_art = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/script.sh"),
            lbl.clone(),
        );
        let act_exe = ActionAnalysisMetadata::FileWriteAction {
            owner: lbl,
            output: exe_art.clone(),
            content: b"#!/bin/sh\n".to_vec(),
            is_executable: true,
            inputs: Vec::new(),
            param_file_spec: None,
        };
        let res = execute_action(&act_exe, &execroot, &fs, &cache, &reporter, false).unwrap();
        assert!(res.succeeded());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(d.join(exe_art.exec_path.path_string()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o555);
        }

        // Non-executable write outputs get the same mode (this is what Bazel's execroot has for
        // params, json and other generated files, and it is part of the remote input tree).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(d.join(out_art.exec_path.path_string()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o555);
        }
    }

    /// A read-only manifest left by the previous build (every output is made `0555`) is replaced
    /// when the `SourceSymlinkManifestAction` runs again with different content.
    #[cfg(unix)]
    #[test]
    fn source_symlink_manifest_is_rewritten_over_read_only_output() {
        let d = std::env::temp_dir().join(format!("zel-ssm-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("pkg")).unwrap();
        std::fs::write(d.join("pkg/a.txt"), b"a").unwrap();
        std::fs::write(d.join("pkg/b.txt"), b"b").unwrap();
        let execroot = PathFragment::create(d.to_str().unwrap());
        let fs = zel_vfs::LocalFileSystem::default();
        let cache = CompactPersistentActionCache::new();
        let reporter = Reporter::new();
        let lbl = Label::parse_canonical("//pkg:m").unwrap();
        let out = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/m_manifest"),
            lbl.clone(),
        );
        let make = |names: &[&str]| ActionAnalysisMetadata::SourceSymlinkManifestAction {
            owner: lbl.clone(),
            output: out.clone(),
            spec: zel_analysis::SourceSymlinkManifestSpec {
                entries: names
                    .iter()
                    .map(|n| (format!("_main/pkg/{n}"), format!("pkg/{n}")))
                    .collect(),
                workspace_name: "_main".into(),
                legacy_external_runfiles: false,
            },
            inputs: Vec::new(),
        };
        let path = d.join(out.exec_path.path_string());
        let first =
            execute_action(&make(&["a.txt"]), &execroot, &fs, &cache, &reporter, false).unwrap();
        assert!(first.succeeded());
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o555);
        }
        // Keep the old file alive through a hard link: it only keeps its content if the action
        // deletes the output instead of truncating it in place.
        let old_copy = d.join("old_manifest");
        std::fs::hard_link(&path, &old_copy).unwrap();
        let second = execute_action(
            &make(&["a.txt", "b.txt"]),
            &execroot,
            &fs,
            &cache,
            &reporter,
            false,
        )
        .unwrap();
        assert!(second.succeeded(), "{:?}", second.failure);
        assert!(std::fs::read_to_string(&path).unwrap().contains("b.txt"));
        // Truncating the read-only file in place would fail for an ordinary user, and as root
        // (where the open succeeds) it would also change the hard-linked copy.
        assert!(!std::fs::read_to_string(&old_copy)
            .unwrap()
            .contains("b.txt"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn java_ijar_spawn_runs_in_process_when_ijar_binary_absent() {
        let fs = InMemoryFileSystem::default();
        let execroot = PathFragment::create("/execroot/_main");
        fs.create_directory_and_parents(&execroot).unwrap();

        let lbl = Label::parse_canonical("//pkg:lib").unwrap();
        let in_art = Artifact::source(PathFragment::create("pkg/in.jar"), lbl.clone());
        let tool_art = Artifact::source(
            PathFragment::create("external/remote_java_tools/java_tools/ijar/ijar"),
            lbl.clone(),
        );
        let out_art = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/in-ijar.jar"),
            lbl.clone(),
        );

        let jar_bytes = zel_util::ijar::write_stored_jar(&[zel_util::ijar::JarEntry {
            name: "META-INF/my.kotlin_module".to_string(),
            external_attr: 0o100644 << 16,
            data: b"kt".to_vec(),
        }])
        .unwrap();
        let in_path = execroot.get_relative(&in_art.exec_path);
        fs.create_directory_and_parents(&in_path.parent_directory().unwrap())
            .unwrap();
        fs.write_file(&in_path, &jar_bytes).unwrap();

        let act = ActionAnalysisMetadata::SpawnAction {
            execution_platform: None,
            owner: lbl,
            mnemonic: "JavaIjar".to_string(),
            progress_message: "Extracting interface //pkg:lib".to_string(),
            argv: vec![
                tool_art.exec_path.path_string().to_string(),
                in_art.exec_path.path_string().to_string(),
                out_art.exec_path.path_string().to_string(),
                "--target_label".to_string(),
                "//pkg:lib".to_string(),
            ],
            env: BTreeMap::new().into(),
            inherited_env: Default::default(),
            unset_env: Default::default(),
            inputs: vec![in_art, tool_art.clone()].into(),
            outputs: vec![out_art.clone()],
            execution_info: BTreeMap::new().into(),
            tools: vec![tool_art],
            unused_inputs_list: None,
            java_compile: None,
            deferred_command_line: None,
            resource_set: Default::default(),
            execute_unconditionally: false,
            owner_is_tool: false,
        };

        let cache = CompactPersistentActionCache::new();
        let reporter = Reporter::new();
        let res = execute_action(&act, &execroot, &fs, &cache, &reporter, false).unwrap();
        assert!(res.succeeded(), "JavaIjar failed: {:?}", res.failure);

        let out_bytes = fs
            .read_file(&execroot.get_relative(&out_art.exec_path))
            .unwrap();
        let entries = zel_util::ijar::read_jar_entries(&out_bytes).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"META-INF/MANIFEST.MF"));
        assert!(names.contains(&"META-INF/my.kotlin_module"));
    }

    #[test]
    fn skipping_treats_an_unchanged_action_as_up_to_date_without_the_cache_check() {
        let _digest_cache = computed_digest_cache_test_guard();
        action_verdicts::TEST_SKIP.with(|c| c.set(Some(true)));
        let dir = std::env::temp_dir().join(format!("zel-skip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fs = zel_vfs::LocalFileSystem::new(zel_vfs::DigestHashFunction::Sha256);
        let execroot = PathFragment::create(&dir.to_string_lossy());
        let lbl = Label::parse_canonical("//pkg:writer").unwrap();
        let out_art = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/skip.params"),
            lbl.clone(),
        );
        let mut typed = zel_analysis::Action::new(
            lbl,
            "FileWrite",
            zel_analysis::ActionKind::FileWrite {
                content: zel_analysis::FileContent::Args {
                    args: vec!["--header".into()],
                    format: zel_analysis::ParamFileFormat::Shell,
                    flag_groups: Vec::new(),
                    deferred: None,
                },
                is_executable: false,
            },
        );
        typed.outputs.push(out_art);
        let lowered = typed.lower();
        let reporter = Reporter::new();
        let opts = ExecOptions::default();
        let cache = CompactPersistentActionCache::new();
        let run = |cache: &CompactPersistentActionCache| {
            begin_computed_digest_cache_build();
            execute_action_with(&lowered[0], &execroot, &fs, cache, &reporter, &opts).unwrap()
        };
        let first = run(&cache);
        assert!(!first.cache_hit);
        // The output is too recent to trust the first time: the action is checked in full.
        let out = dir.join("bazel-out/k8-fastbuild/bin/pkg/skip.params");
        assert!(out.exists(), "{}", out.display());
        // The verdict is recorded once the action is checked and its entries are old enough to
        // trust.
        std::thread::sleep(action_verdicts::RACY_WINDOW * 2);
        assert!(run(&cache).cache_hit);
        std::thread::sleep(action_verdicts::RACY_WINDOW * 2);
        assert!(run(&cache).cache_hit);
        // From here the verdict holds. An entry that the full check would reject (its recorded
        // output digests differ) is still a hit, which shows that the check was skipped.
        let primary = "bazel-out/k8-fastbuild/bin/pkg/skip.params";
        let mut entry = (*cache.get_entry(primary).unwrap()).clone();
        entry.files.clear();
        cache.put_entry(primary, entry);
        assert!(run(&cache).cache_hit);
        // A cache without the entry is checked in full, and the action runs.
        let empty = CompactPersistentActionCache::new();
        assert!(!run(&empty).cache_hit);
        // Rewriting the output makes the action run.
        std::fs::remove_file(&out).unwrap();
        std::fs::write(&out, "tampered").unwrap();
        assert!(!run(&cache).cache_hit);
        action_verdicts::TEST_SKIP.with(|c| c.set(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn executing_an_action_keeps_the_computed_digest_of_its_inputs_cached() {
        let _digest_cache = computed_digest_cache_test_guard();
        let dir =
            std::env::temp_dir().join(format!("zel-keep-input-digest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("pkg")).unwrap();
        let fs = zel_vfs::LocalFileSystem::new(zel_vfs::DigestHashFunction::Sha256);
        let execroot = PathFragment::create(&dir.to_string_lossy());
        let lbl = Label::parse_canonical("//pkg:w").unwrap();
        let in_art = Artifact::source(PathFragment::create("pkg/in.txt"), lbl.clone());
        let out_art = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/o.txt"),
            lbl.clone(),
        );
        let in_file = dir.join("pkg/in.txt");
        std::fs::write(&in_file, "input").unwrap();
        // Old enough to be outside the racy window, so its digest is cacheable.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&in_file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let in_path = execroot.get_relative(&in_art.exec_path);
        let key = (DigestFunction::Sha256, in_path.path_string().to_string());
        // A marker in place of the real digest shows whether the entry is used or recomputed.
        let marker = vec![0xAB; 32];
        let cached_digest = || {
            COMPUTED_DIGEST_CACHE
                .shard(&key)
                .read()
                .unwrap()
                .peek(&key)
                .map(|e| e.4.clone())
        };
        assert!(path_digest(DigestFunction::Sha256, &fs, &in_path).is_some());
        {
            let mut shard = COMPUTED_DIGEST_CACHE.shard(&key).write().unwrap();
            let mut entry = shard.peek(&key).expect("digest should be cached").clone();
            entry.4 = marker.clone();
            shard.insert(key.clone(), entry);
        }
        let act = ActionAnalysisMetadata::FileWriteAction {
            owner: lbl,
            output: out_art,
            content: b"x".to_vec(),
            is_executable: false,
            inputs: vec![in_art],
            param_file_spec: None,
        };
        let cache = CompactPersistentActionCache::new();
        let reporter = Reporter::new();
        let res = execute_action(&act, &execroot, &fs, &cache, &reporter, false).unwrap();
        assert!(res.succeeded(), "{:?}", res.failure);
        assert!(!res.cache_hit);
        assert_eq!(
            cached_digest(),
            Some(marker),
            "executing the action must neither evict nor rehash its input"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_write_tree_artifact_expands_via_in_memory_fs_and_tracks_cache_inputs() {
        let _digest_cache = computed_digest_cache_test_guard();
        let fs = InMemoryFileSystem::default();
        let execroot = PathFragment::create("/mem/execroot/_main");
        let lbl = Label::parse_canonical("//pkg:writer").unwrap();
        let mut tree_art = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/tree_out"),
            lbl.clone(),
        );
        tree_art.is_tree_artifact = true;
        let out_art = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/manifest.params"),
            lbl.clone(),
        );

        let tree_exec = tree_art.exec_path.path_string().to_string();
        let tree_abs = execroot.get_relative(&tree_art.exec_path);
        fs.create_directory_and_parents(&tree_abs.get_relative_str("nested"))
            .unwrap();
        fs.write_file(&tree_abs.get_relative_str("b.txt"), b"b")
            .unwrap();
        fs.write_file(&tree_abs.get_relative_str("nested/with space.txt"), b"s")
            .unwrap();

        let placeholder = format!("{}\u{1}\u{1}{tree_exec}", zel_analysis::TREE_MARKER);
        let mut typed = zel_analysis::Action::new(
            lbl,
            "FileWrite",
            zel_analysis::ActionKind::FileWrite {
                content: zel_analysis::FileContent::Args {
                    args: vec!["--header".into(), placeholder],
                    format: zel_analysis::ParamFileFormat::Shell,
                    flag_groups: Vec::new(),
                    deferred: None,
                },
                is_executable: false,
            },
        );
        typed.inputs.push(tree_art.clone());
        typed.outputs.push(out_art.clone());
        let lowered = typed.lower();
        assert_eq!(lowered.len(), 1);
        assert_eq!(lowered[0].inputs(), vec![tree_art]);

        let cache = CompactPersistentActionCache::new();
        let reporter = Reporter::new();
        let opts = ExecOptions::default();

        let res1 =
            execute_action_with(&lowered[0], &execroot, &fs, &cache, &reporter, &opts).unwrap();
        assert!(res1.succeeded(), "{:?}", res1.failure);
        assert!(!res1.cache_hit);

        let written = String::from_utf8(
            fs.read_file(&execroot.get_relative(&out_art.exec_path))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            written,
            format!("--header\n{tree_exec}/b.txt\n'{tree_exec}/nested/with space.txt'\n")
        );

        // Repeat execution with unchanged in-memory tree is a cache hit.
        let res2 =
            execute_action_with(&lowered[0], &execroot, &fs, &cache, &reporter, &opts).unwrap();
        assert!(res2.cache_hit);

        // Adding a new file to the in-memory tree invalidates the FileWriteAction cache entry.
        fs.write_file(&tree_abs.get_relative_str("a.txt"), b"a")
            .unwrap();
        // The edit happens between builds.
        begin_computed_digest_cache_build();
        let res3 =
            execute_action_with(&lowered[0], &execroot, &fs, &cache, &reporter, &opts).unwrap();
        assert!(!res3.cache_hit);
        let updated = String::from_utf8(
            fs.read_file(&execroot.get_relative(&out_art.exec_path))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            updated,
            format!(
                "--header\n{tree_exec}/a.txt\n{tree_exec}/b.txt\n'{tree_exec}/nested/with space.txt'\n"
            )
        );
    }

    #[test]
    fn msvc_show_includes_and_latin1_depfile_header_discovery() {
        let raw_stdout = b"Note: including file:   C:\\execroot\\pkg\\hdr.h\r\nreal warning\r\nNote: including file: C:\\Program Files\\MSVC\\stdio.h\r\n";
        let (filtered, hdrs) = filter_msvc_show_includes(raw_stdout, "Note: including file:");
        assert_eq!(filtered, b"real warning\r\n");
        assert_eq!(
            hdrs,
            vec![
                r"C:\execroot\pkg\hdr.h".to_string(),
                r"C:\Program Files\MSVC\stdio.h".to_string(),
            ]
        );
        assert_eq!(
            normalize_discovered_header(r"C:\execroot\pkg\sub\..\hdr.h", r"C:\execroot"),
            Some("pkg/hdr.h".to_string())
        );
        assert_eq!(
            normalize_discovered_header(r"C:\Program Files\MSVC\stdio.h", r"C:\execroot"),
            None
        );
        assert_eq!(
            normalize_discovered_header("/execroot/pkg/mod.cppmap", "/execroot"),
            None
        );

        let latin1_d = b"out.o: pkg/caf\xe9.h /usr/include/stdlib.h\n";
        let parsed = parse_depfile(&decode_latin1(latin1_d)).unwrap();
        assert_eq!(
            normalize_discovered_header(&parsed[0], "/execroot"),
            Some("pkg/caf\u{e9}.h".to_string())
        );
        assert_eq!(normalize_discovered_header(&parsed[1], "/execroot"), None);
    }

    #[test]
    fn parse_depfile_matches_bazel_depfile_parser() {
        assert_eq!(
            parse_depfile("out.o: a.h b\\ c.h\n").unwrap(),
            vec!["a.h", "b c.h"]
        );
        // Continuations join the surrounding text rather than splitting it.
        assert_eq!(
            parse_depfile("out.o: foo\\\nbar.h \\\n baz.h\n").unwrap(),
            vec!["foobar.h", "baz.h"]
        );
        assert_eq!(
            parse_depfile("out.o: foo\\\r\nbar.h\r\n").unwrap(),
            vec!["foobar.h"]
        );
        // Only `:` followed by whitespace/EOL ends the target.
        assert_eq!(
            parse_depfile("C:\\out.o: C:\\inc\\a.h x:y.h\n").unwrap(),
            vec!["C:\\inc\\a.h", "x:y.h"]
        );
        assert_eq!(parse_depfile("a:b.o: dep.h\n").unwrap(), vec!["dep.h"]);
        assert_eq!(parse_depfile("out.o:\n").unwrap(), Vec::<String>::new());
        // `$$` unescapes and tabs are not separators.
        assert_eq!(
            parse_depfile("out.o: a$$b.h c\td.h\n").unwrap(),
            vec!["a$b.h", "c\td.h"]
        );
        // Malformed.
        assert!(parse_depfile("out.o: a.h").is_err());
        assert_eq!(
            parse_depfile("no separator here\nout.o: a.h\n").unwrap(),
            vec!["a.h"]
        );
        assert_eq!(parse_depfile("out.o: a.h \\\n").unwrap(), vec!["a.h"]);
        // As in Bazel, a token directly before a trailing continuation is dropped.
        assert_eq!(parse_depfile("out.o: a.h b.h\\\n").unwrap(), vec!["a.h"]);
        assert_eq!(parse_depfile("").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn create_output_directories_replaces_blockers_and_repairs_modes() {
        let fs = InMemoryFileSystem::default();
        let root = PathFragment::create("/root");
        fs.create_directory_and_parents(&root).unwrap();
        // A regular file where an output parent directory is now required.
        fs.write_file(&root.get_relative_str("a"), b"x").unwrap();
        let dir = root.get_relative_str("a/b/c");
        create_output_directories(&fs, &root, &dir).unwrap();
        assert!(fs.stat(&dir, false).unwrap().is_directory);
        // A symlink blocker is replaced too.
        fs.delete(&root.get_relative_str("a/b/c")).unwrap();
        fs.delete(&root.get_relative_str("a/b")).unwrap();
        fs.create_symbolic_link(
            &root.get_relative_str("a/b"),
            &PathFragment::create("/elsewhere"),
        )
        .unwrap();
        create_output_directories(&fs, &root, &dir).unwrap();
        assert!(fs.stat(&dir, false).unwrap().is_directory);
    }

    #[test]
    fn action_cache_remove_all_evicts_every_output_key() {
        let cache = CompactPersistentActionCache::new();
        for k in ["o/a", "o/b", "o/c"] {
            cache.put_entry(k, ActionCacheEntry::default());
        }
        cache.remove_all(["o/a", "o/b"]);
        assert!(cache.get_entry("o/a").is_none());
        assert!(cache.get_entry("o/b").is_none());
        assert!(cache.get_entry("o/c").is_some());
    }

    #[test]
    fn visit_tree_artifact_nested_dirs_report_sorted_events_and_ignore_plain_subdir_resolution() {
        let fs = InMemoryFileSystem::default();
        let root = PathFragment::create("/execroot/nested_tree");
        fs.create_directory_and_parents(&root.get_relative_str("b/c"))
            .unwrap();
        fs.create_directory_and_parents(&root.get_relative_str("a"))
            .unwrap();
        fs.write_file(&root.get_relative_str("z.txt"), b"z")
            .unwrap();
        fs.write_file(&root.get_relative_str("b/c/d.txt"), b"d")
            .unwrap();
        fs.write_file(&root.get_relative_str("a/x.txt"), b"x")
            .unwrap();
        let mut events = Vec::new();
        visit_tree_artifact(&fs, &root, |rel, ev| {
            let kind = match ev {
                TreeVisitEvent::File(p) => format!("file {rel} -> {p}"),
                TreeVisitEvent::EnterDir => format!("enter {rel}"),
                TreeVisitEvent::ExitDir => format!("exit {rel}"),
            };
            events.push(kind);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            events,
            vec![
                "enter a".to_string(),
                "file a/x.txt -> /execroot/nested_tree/a/x.txt".to_string(),
                "exit a".to_string(),
                "enter b".to_string(),
                "enter b/c".to_string(),
                "file b/c/d.txt -> /execroot/nested_tree/b/c/d.txt".to_string(),
                "exit b/c".to_string(),
                "exit b".to_string(),
                "file z.txt -> /execroot/nested_tree/z.txt".to_string(),
            ]
        );
        assert!(path_digest(DigestFunction::Sha256, &fs, &root).is_some());
    }

    #[test]
    fn collect_tree_children_rejects_cycles_and_dangling_and_resolves_valid_symlinks() {
        let fs = InMemoryFileSystem::default();
        let owner = Label::parse_canonical("//pkg:tree").unwrap();
        let mut parent_art = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/tree"),
            owner.clone(),
        );
        parent_art.is_tree_artifact = true;

        // 1. Valid file symlink + non-cyclic external directory symlink (`TreeArtifactValue.visitTree`).
        let ext_dir = PathFragment::create("/external/dir");
        fs.create_directory_and_parents(&ext_dir).unwrap();
        fs.write_file(&ext_dir.get_relative_str("leaf.txt"), b"ext")
            .unwrap();

        let tree_ok = PathFragment::create("/execroot/_main/bazel-out/k8-fastbuild/bin/pkg/tree");
        fs.create_directory_and_parents(&tree_ok).unwrap();
        fs.write_file(&tree_ok.get_relative_str("real.txt"), b"hello")
            .unwrap();
        fs.create_symbolic_link(
            &tree_ok.get_relative_str("file_sym.txt"),
            &PathFragment::create("real.txt"),
        )
        .unwrap();
        fs.create_symbolic_link(&tree_ok.get_relative_str("ext_sub"), &ext_dir)
            .unwrap();

        let mut kids = Vec::new();
        collect_tree_children(&fs, &tree_ok, &parent_art, &owner, &mut kids).unwrap();
        let rels: Vec<&str> = kids.iter().map(|(r, _)| r.as_str()).collect();
        assert_eq!(rels, vec!["ext_sub/leaf.txt", "file_sym.txt", "real.txt"]);
        assert!(path_digest(DigestFunction::Sha256, &fs, &tree_ok).is_some());

        // 2. Self-referential directory symlink (`loop -> .`) is rejected without stack overflow.
        let tree_self = PathFragment::create("/execroot/_main/tree_self");
        fs.create_directory_and_parents(&tree_self).unwrap();
        fs.create_symbolic_link(
            &tree_self.get_relative_str("loop"),
            &PathFragment::create("."),
        )
        .unwrap();
        let err_self = collect_tree_children(&fs, &tree_self, &parent_art, &owner, &mut Vec::new())
            .unwrap_err();
        assert!(
            err_self
                .to_string()
                .contains("Too many levels of symbolic links"),
            "unexpected error: {err_self}"
        );
        assert!(path_digest(DigestFunction::Sha256, &fs, &tree_self).is_none());

        // 3. Ancestor-escaping directory symlink (`sub/up -> ../..`) is rejected immediately.
        let tree_up = PathFragment::create("/execroot/_main/tree_up");
        fs.create_directory_and_parents(&tree_up.get_relative_str("sub"))
            .unwrap();
        fs.create_symbolic_link(
            &tree_up.get_relative_str("sub/up"),
            &PathFragment::create("../.."),
        )
        .unwrap();
        let err_up =
            collect_tree_children(&fs, &tree_up, &parent_art, &owner, &mut Vec::new()).unwrap_err();
        assert!(
            err_up
                .to_string()
                .contains("Too many levels of symbolic links"),
            "unexpected error: {err_up}"
        );

        // 4. Mutual directory symlink cycle (`a/to_b -> ../b`, `b/to_a -> ../a`) is rejected.
        let tree_mutual = PathFragment::create("/execroot/_main/tree_mutual");
        fs.create_directory_and_parents(&tree_mutual.get_relative_str("a"))
            .unwrap();
        fs.create_directory_and_parents(&tree_mutual.get_relative_str("b"))
            .unwrap();
        fs.create_symbolic_link(
            &tree_mutual.get_relative_str("a/to_b"),
            &PathFragment::create("../b"),
        )
        .unwrap();
        fs.create_symbolic_link(
            &tree_mutual.get_relative_str("b/to_a"),
            &PathFragment::create("../a"),
        )
        .unwrap();
        let err_mutual =
            collect_tree_children(&fs, &tree_mutual, &parent_art, &owner, &mut Vec::new())
                .unwrap_err();
        assert!(
            err_mutual
                .to_string()
                .contains("Too many levels of symbolic links"),
            "unexpected error: {err_mutual}"
        );

        // 5. Dangling symlink inside tree artifact is rejected (`TreeArtifactValue.visitTree`).
        let tree_dangling = PathFragment::create("/execroot/_main/tree_dangling");
        fs.create_directory_and_parents(&tree_dangling).unwrap();
        fs.create_symbolic_link(
            &tree_dangling.get_relative_str("broken"),
            &PathFragment::create("does_not_exist"),
        )
        .unwrap();
        let err_dangling =
            collect_tree_children(&fs, &tree_dangling, &parent_art, &owner, &mut Vec::new())
                .unwrap_err();
        assert!(
            err_dangling
                .to_string()
                .contains("child broken is a dangling symbolic link"),
            "unexpected error: {err_dangling}"
        );

        // 6. Windows drive-prefixed tree path (`C:/...`) normalizes nested relative paths with `/`.
        let win_tree = PathFragment::create(
            "C:\\execroot\\_main\\bazel-out\\x64_windows-fastbuild\\bin\\pkg\\tree",
        );
        fs.create_directory_and_parents(&win_tree.get_relative_str("nested/deep"))
            .unwrap();
        fs.write_file(&win_tree.get_relative_str("nested/deep/item.txt"), b"win")
            .unwrap();
        let mut win_kids = Vec::new();
        collect_tree_children(&fs, &win_tree, &parent_art, &owner, &mut win_kids).unwrap();
        assert_eq!(win_kids.len(), 1);
        assert_eq!(win_kids[0].0, "nested/deep/item.txt");
    }

    #[test]
    fn sub_mapper_child_entrypoint() {
        if std::env::var("ZEL_SUB_MAPPER_MODE").as_deref() != Ok("1") {
            return;
        }
        use std::io::Write;
        let rel = std::env::var("ZEL_SUB_MAPPER_REL").expect("ZEL_SUB_MAPPER_REL");
        let log_path = std::env::var("ZEL_SUB_MAPPER_LOG").expect("ZEL_SUB_MAPPER_LOG");
        let in_path = std::env::var("ZEL_SUB_MAPPER_IN").expect("ZEL_SUB_MAPPER_IN");
        let out_path = std::env::var("ZEL_SUB_MAPPER_OUT").expect("ZEL_SUB_MAPPER_OUT");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .unwrap();
        writeln!(f, "{rel}").unwrap();
        let body = std::fs::read_to_string(in_path).unwrap();
        // Intentionally omit `create_dir_all` on `out_path` to verify `SpawnAction` pre-creates
        // nested parent directories inside output tree artifacts.
        std::fs::write(out_path, body.to_ascii_uppercase()).unwrap();
    }

    #[test]
    fn map_directory_incremental_rebuild_reuses_unchanged_sub_action_cache_and_prunes_stale() {
        #[derive(Debug)]
        struct TestMapExpander {
            owner: Label,
            out_dir: Artifact,
            mapper_bin: std::path::PathBuf,
            log_file: std::path::PathBuf,
        }

        impl zel_analysis::MapDirectoryExpander for TestMapExpander {
            fn expand(
                &self,
                discovered_children: &BTreeMap<String, Vec<(String, Artifact)>>,
            ) -> Result<Vec<ActionAnalysisMetadata>, String> {
                let mut acts = Vec::new();
                for (rel, in_art) in discovered_children.get("src").into_iter().flatten() {
                    let out_rel = format!("{rel}.out");
                    let out_art = Artifact::from(zel_analysis::ArtifactData {
                        is_source: false,
                        is_tree_artifact: false,
                        root: self.out_dir.root,
                        is_unresolved_symlink: false,
                        is_constant_metadata: false,
                        exec_path: zel_vfs::typed_paths::ExecPath::from_fragment(
                            self.out_dir.exec_path.get_relative_str(&out_rel),
                        ),
                        root_relative_path: zel_vfs::typed_paths::RootRelativePath::from_fragment(
                            self.out_dir.root_relative_path.get_relative_str(&out_rel),
                        ),
                        owner_label: self.owner.clone(),
                    });
                    let env = BTreeMap::from([
                        ("ZEL_SUB_MAPPER_MODE".to_string(), "1".to_string()),
                        ("ZEL_SUB_MAPPER_REL".to_string(), rel.clone()),
                        (
                            "ZEL_SUB_MAPPER_LOG".to_string(),
                            self.log_file.to_string_lossy().into_owned(),
                        ),
                        (
                            "ZEL_SUB_MAPPER_IN".to_string(),
                            in_art.exec_path.path_string().to_string(),
                        ),
                        (
                            "ZEL_SUB_MAPPER_OUT".to_string(),
                            out_art.exec_path.path_string().to_string(),
                        ),
                    ]);
                    acts.push(ActionAnalysisMetadata::SpawnAction {
                        execution_platform: None,
                        owner: self.owner.clone(),
                        mnemonic: "MapSub".to_string(),
                        progress_message: format!("Mapping {rel}"),
                        argv: vec![
                            self.mapper_bin.to_string_lossy().into_owned(),
                            "--exact".to_string(),
                            "tests::sub_mapper_child_entrypoint".to_string(),
                            "--quiet".to_string(),
                        ],
                        env: env.into(),
                        inherited_env: BTreeSet::new().into(),
                        unset_env: BTreeSet::new().into(),
                        inputs: vec![in_art.clone()].into(),
                        outputs: vec![out_art],
                        execution_info: BTreeMap::new().into(),
                        tools: Vec::new(),
                        unused_inputs_list: None,
                        java_compile: None,
                        deferred_command_line: None,
                        resource_set: Default::default(),
                        execute_unconditionally: false,
                        owner_is_tool: false,
                    });
                }
                Ok(acts)
            }

            fn key_fingerprint(&self) -> String {
                "test-map-expander-v1".to_string()
            }
        }

        let tmp = std::env::temp_dir().join(format!("zel-mapdir-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let exec_dir = tmp.join("execroot");
        std::fs::create_dir_all(&exec_dir).unwrap();
        let log_file = tmp.join("runs.log");

        // Re-invoke the running test binary (`current_exe()`) in child-helper mode so this test
        // runs hermetically on Linux (including Bazel's `linux-sandbox` where `HOME=$TEST_TMPDIR`
        // and no `rustup` toolchain is configured), macOS, and Windows without `/bin/sh` or `rustc`.
        let mapper_bin = std::env::current_exe().expect("current_exe must be available");

        let execroot = PathFragment::create(exec_dir.to_str().unwrap());
        let fs = zel_vfs::LocalFileSystem::default();
        let cache = CompactPersistentActionCache::new();
        let reporter = Reporter::new();

        let owner = Label::parse_canonical("//pkg:mapped").unwrap();
        let mut in_dir = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/in_tree"),
            owner.clone(),
        );
        in_dir.is_tree_artifact = true;
        let mut out_dir = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/out_tree"),
            owner.clone(),
        );
        out_dir.is_tree_artifact = true;

        let in_abs = exec_dir.join(in_dir.exec_path.path_string());
        let out_abs = exec_dir.join(out_dir.exec_path.path_string());
        std::fs::create_dir_all(in_abs.join("sub")).unwrap();
        std::fs::write(in_abs.join("a.txt"), "alpha-v1").unwrap();
        std::fs::write(in_abs.join("sub").join("b.txt"), "beta-v1").unwrap();

        let map_action =
            ActionAnalysisMetadata::MapDirectoryAction(Box::new(zel_analysis::MapDirectorySpec {
                owner: owner.clone(),
                input_directories: vec![("src".to_string(), in_dir.clone())],
                output_directories: vec![("dst".to_string(), out_dir.clone())],
                inputs: vec![in_dir.clone()],
                outputs: vec![out_dir.clone()],
                tools: Vec::new(),
                env: BTreeMap::new(),
                inherited_env: BTreeSet::new(),
                unset_env: BTreeSet::new(),
                execution_info: BTreeMap::new(),
                expanded_mnemonic: "MapSub".to_string(),
                expander: std::sync::Arc::new(TestMapExpander {
                    owner,
                    out_dir,
                    mapper_bin,
                    log_file: log_file.clone(),
                }),
            }));

        // 1. Initial build executes both `a.txt` and `sub/b.txt` child actions.
        let r1 = execute_action(&map_action, &execroot, &fs, &cache, &reporter, false).unwrap();
        assert!(r1.succeeded(), "{:?}", r1.failure);
        assert!(!r1.cache_hit);
        let runs1: Vec<String> = std::fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(runs1, vec!["a.txt", "sub/b.txt"]);
        assert_eq!(
            std::fs::read_to_string(out_abs.join("a.txt.out")).unwrap(),
            "ALPHA-V1"
        );
        assert_eq!(
            std::fs::read_to_string(out_abs.join("sub").join("b.txt.out")).unwrap(),
            "BETA-V1"
        );

        // 2. Modify only `sub/b.txt`: `MapDirectoryAction` misses cache, `a.txt` hits sub-action cache,
        //    and ONLY `sub/b.txt` re-executes!
        std::fs::write(&log_file, "").unwrap();
        std::fs::write(in_abs.join("sub").join("b.txt"), "beta-v2").unwrap();
        invalidate_computed_digest(execroot.get_relative(&in_dir.exec_path).path_string());

        let r2 = execute_action(&map_action, &execroot, &fs, &cache, &reporter, false).unwrap();
        assert!(r2.succeeded(), "{:?}", r2.failure);
        assert!(!r2.cache_hit);
        let runs2: Vec<String> = std::fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            runs2,
            vec!["sub/b.txt"],
            "unchanged child action a.txt must hit action cache"
        );
        assert_eq!(
            std::fs::read_to_string(out_abs.join("a.txt.out")).unwrap(),
            "ALPHA-V1"
        );
        assert_eq!(
            std::fs::read_to_string(out_abs.join("sub").join("b.txt.out")).unwrap(),
            "BETA-V2"
        );

        // 3. Remove `a.txt` from input tree: `out_tree/a.txt.out` is pruned and `sub/b.txt` still hits cache!
        std::fs::write(&log_file, "").unwrap();
        std::fs::remove_file(in_abs.join("a.txt")).unwrap();
        invalidate_computed_digest(execroot.get_relative(&in_dir.exec_path).path_string());

        let r3 = execute_action(&map_action, &execroot, &fs, &cache, &reporter, false).unwrap();
        assert!(r3.succeeded(), "{:?}", r3.failure);
        assert!(
            !out_abs.join("a.txt.out").exists(),
            "stale child output should be pruned"
        );
        assert_eq!(
            std::fs::read_to_string(out_abs.join("sub").join("b.txt.out")).unwrap(),
            "BETA-V2"
        );
        assert_eq!(std::fs::read_to_string(&log_file).unwrap(), "");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod dynamic_race_stats_tests {
    use super::*;

    #[test]
    fn race_wins_are_grouped_by_mnemonic_and_runners() {
        let _ = take_dynamic_race_stats();
        record_dynamic_race("CppCompile", "worker", "remote", Branch::Local);
        record_dynamic_race("CppCompile", "worker", "remote", Branch::Remote);
        record_dynamic_race("CppCompile", "worker", "remote", Branch::Remote);
        record_dynamic_race("Genrule", "sandboxed", "remote", Branch::Local);
        let stats = take_dynamic_race_stats();
        assert_eq!(
            stats,
            vec![
                (
                    ("CppCompile".into(), "worker".into(), "remote".into()),
                    (1, 2)
                ),
                (
                    ("Genrule".into(), "sandboxed".into(), "remote".into()),
                    (1, 0)
                ),
            ]
        );
        assert!(take_dynamic_race_stats().is_empty());
    }

    #[test]
    fn concurrent_digests_of_one_large_file_agree_and_leave_no_gate_behind() {
        use zel_vfs::FileSystem;
        let dir = std::env::temp_dir().join(format!("zel-digest-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("big.bin");
        let data: Vec<u8> = (0..400_003u32).map(|i| (i % 253) as u8).collect();
        std::fs::write(&file, &data).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let fs = zel_vfs::LocalFileSystem::default();
        let path = PathFragment::create(file.to_str().unwrap());
        let st = fs.stat(&path, true).unwrap();
        let want = DigestFunction::Sha256.hash(&data);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let got =
                        cached_file_digest_bytes(DigestFunction::Sha256, &fs, &path, &st, 100)
                            .unwrap();
                    assert_eq!(got, want);
                });
            }
        });
        let key = (DigestFunction::Sha256, path.path_string().to_string());
        assert!(!DIGEST_IN_FLIGHT
            .shard(&key)
            .lock()
            .unwrap()
            .contains_key(&key));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
