//! Skymeld: merged analysis and execution (`--experimental_merged_skyframe_analysis_execution`).
//!
//! Mirrors `SkymeldModule.processOptions` (the effective value of the merge flag, with the
//! incompatibility notes Bazel logs) and the `--experimental_skymeld_analysis_overlap_percentage`
//! option of `BuildRequestOptions`.

use crate::exec_phase::{opt_bool, opt_last, opt_list};
use std::collections::HashSet;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use zel_analysis::{ActionAnalysisMetadata, Artifact, ConfiguredTarget};
use zel_events::Reporter;
use zel_exec::{CompactPersistentActionCache, ExecOptions, ScheduleResult};
use zel_options::ParsedCommandOptions;
use zel_rules::resolver::TargetResolver;
use zel_util::resource_converter::{HostResources, IntegerSpec};
use zel_vfs::{FileSystem, PathFragment};

/// The inputs of the Skymeld decision, separated from option parsing so the decision is easy to
/// test.
#[derive(Debug, Clone)]
pub(crate) struct SkymeldInputs {
    pub command: String,
    /// `--experimental_merged_skyframe_analysis_execution`.
    pub flag: bool,
    /// `--build`; false for `--nobuild`.
    pub build: bool,
    /// `--explain` was given.
    pub explain: bool,
    /// The `--package_path` entries.
    pub package_path: Vec<String>,
    /// `--experimental_skyframe_cpu_heavy_skykeys_thread_pool_size` (resolved, never "auto").
    pub cpu_heavy_pool_size: i64,
    /// `--experimental_aquery_dump_after_build_format` or `..._output_file` was given.
    pub aquery_dump: bool,
    /// `--check_licenses`.
    pub check_licenses: bool,
}

/// The effective value of the merge flag, plus the notes Bazel logs for every incompatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkymeldDecision {
    pub enabled: bool,
    /// Info-level log lines, in the order Bazel emits them (at most one per decision).
    pub notes: Vec<String>,
}

impl SkymeldInputs {
    pub(crate) fn from_parsed(parsed: &ParsedCommandOptions, command: &str) -> Self {
        // `ColonSeparatedOptionListConverter`: always ':'-separated, empty elements kept
        // (only an empty value is an empty list).
        let package_path = opt_last(parsed, "package_path")
            .filter(|s| !s.is_empty())
            .map(|s| s.split(':').map(str::to_string).collect())
            .unwrap_or_default();
        // `CpuResourceConverter`: an integer or a `HOST_CPUS` expression (`HOST_CPUS*0`, ...).
        let cpu_heavy_pool_size = opt_last(
            parsed,
            "experimental_skyframe_cpu_heavy_skykeys_thread_pool_size",
        )
        .and_then(|v| {
            IntegerSpec::CPU
                .convert_with_host(&v, &HostResources::detect_cached())
                .ok()
        })
        .map(i64::from)
        // The default (`HOST_CPUS`) is always positive.
        .unwrap_or(1);
        Self {
            command: command.to_string(),
            flag: opt_bool(
                parsed,
                "experimental_merged_skyframe_analysis_execution",
                true,
            ),
            build: opt_bool(parsed, "build", true),
            explain: opt_last(parsed, "explain").is_some(),
            package_path,
            cpu_heavy_pool_size,
            aquery_dump: opt_last(parsed, "experimental_aquery_dump_after_build_format").is_some()
                || opt_last(parsed, "experimental_aquery_dump_after_build_output_file").is_some(),
            check_licenses: opt_bool(parsed, "check_licenses", false),
        }
    }

    /// `SkymeldModule.processOptions`.
    pub(crate) fn decide(&self) -> SkymeldDecision {
        let mut notes = Vec::new();
        let mut enabled = self.flag;
        let mut ignore = |enabled: &mut bool, note: Option<String>| {
            if let Some(n) = note {
                notes.push(n);
            }
            *enabled = false;
        };
        // `--nobuild` runs no execution, so there is nothing to interleave. `aquery` and `cquery`
        // imply `--nobuild`, which makes a note pointless to the user.
        if enabled && !self.build {
            let note = (!matches!(self.command.as_str(), "aquery" | "cquery")).then(|| {
                "--experimental_merged_skyframe_analysis_execution is incompatible with --nobuild and will be ignored.".to_string()
            });
            ignore(&mut enabled, note);
        }
        if enabled && self.explain {
            ignore(
                &mut enabled,
                Some("--experimental_merged_skyframe_analysis_execution is incompatible with --explain and will be ignored.".to_string()),
            );
        }
        if enabled && self.package_path.len() > 1 {
            ignore(
                &mut enabled,
                Some(format!(
                    "--experimental_merged_skyframe_analysis_execution is incompatible with multiple --package_path ( {}) and its value will be ignored.",
                    self.package_path.join(", ")
                )),
            );
        }
        if enabled && self.cpu_heavy_pool_size <= 0 {
            ignore(
                &mut enabled,
                Some("--experimental_merged_skyframe_analysis_execution is incompatible with a non-positive --experimental_skyframe_cpu_heavy_skykeys_thread_pool_size and its value will be ignored.".to_string()),
            );
        }
        if enabled && self.aquery_dump {
            ignore(
                &mut enabled,
                Some("--experimental_merged_skyframe_analysis_execution is incompatible with generating an aquery dump after builds and its value will be ignored.".to_string()),
            );
        }
        if enabled && self.check_licenses {
            ignore(
                &mut enabled,
                Some("--experimental_merged_skyframe_analysis_execution is incompatible with --check_licenses and its value will be ignored.".to_string()),
            );
        }
        SkymeldDecision { enabled, notes }
    }
}

/// `--experimental_skymeld_analysis_overlap_percentage`: the share of the analysis phase that may
/// overlap with execution, `0..=100` (default 100).
pub(crate) fn overlap_percentage(parsed: &ParsedCommandOptions) -> u32 {
    opt_last(parsed, "experimental_skymeld_analysis_overlap_percentage")
        .and_then(|v| v.parse::<i64>().ok())
        .map(|v| v.clamp(0, 100) as u32)
        .unwrap_or(100)
}

/// What [`AnalysisOperationWatcher::concluded`] tells the caller to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct WatcherSignal {
    /// Execution tasks queued so far may now launch (sent at most once).
    pub go_ahead: bool,
    /// Every expected top-level entity has been analyzed.
    pub finished: bool,
}

/// `AnalysisOperationWatcher`: tracks the top-level keys still being analyzed and lets
/// execution go ahead once no more than `keys * overlap_percentage / 100` of them are left.
#[derive(Debug)]
pub(crate) struct AnalysisOperationWatcher {
    expected: std::collections::HashSet<String>,
    lower_threshold: f64,
    signalled_go_ahead: bool,
}

impl AnalysisOperationWatcher {
    pub(crate) fn new(
        expected_keys: impl IntoIterator<Item = String>,
        overlap_percentage: u32,
    ) -> Self {
        let expected: std::collections::HashSet<String> = expected_keys.into_iter().collect();
        let lower_threshold = expected.len() as f64 * f64::from(overlap_percentage) / 100.0;
        Self {
            expected,
            lower_threshold,
            signalled_go_ahead: false,
        }
    }

    /// `handleTopLevelEntityAnalysisConcluded`. Repeated events for one key are not counted
    /// twice, and nothing is signalled once all keys concluded.
    pub(crate) fn concluded(&mut self, key: &str) -> WatcherSignal {
        let mut signal = WatcherSignal::default();
        if self.expected.is_empty() {
            return signal;
        }
        self.expected.remove(key);
        if !self.signalled_go_ahead && self.expected.len() as f64 <= self.lower_threshold {
            self.signalled_go_ahead = true;
            signal.go_ahead = true;
        }
        signal.finished = self.expected.is_empty();
        signal
    }
}

/// Largest number of top-level targets analyzed with overlapped execution. Each analyzed target
/// is checked and registered against the graph seen so far, so very wide builds fall back to the
/// sequential path rather than pay that per target.
pub(crate) const MAX_OVERLAPPED_ROOTS: usize = 256;

/// Whether this build may overlap execution with analysis. Skymeld itself must be effective, and
/// the build must not use a feature that needs the whole analysis result before any action runs:
/// extra actions, `--check_up_to_date`, `--subcommands`, or several package
/// roots, or more than [`MAX_OVERLAPPED_ROOTS`] top-level targets. Everything else keeps the
/// sequential path.
pub(crate) fn can_overlap(
    parsed: &ParsedCommandOptions,
    command: &str,
    skymeld_effective: bool,
    workspace_is_only_package_root: bool,
    root_count: usize,
) -> bool {
    if !skymeld_effective
        || !matches!(command, "build" | "test" | "run" | "coverage")
        || !workspace_is_only_package_root
        || root_count > MAX_OVERLAPPED_ROOTS
    {
        return false;
    }
    // Sibling layouts re-link on every run.
    if opt_bool(parsed, "experimental_sibling_repository_layout", false) {
        return false;
    }
    if !opt_bool(parsed, "build", true) || !opt_bool(parsed, "analyze", true) {
        return false;
    }
    if !opt_bool(parsed, "use_action_cache", true) {
        return false;
    }
    let set = |name: &str| opt_last(parsed, name).is_some_and(|v| !v.is_empty());
    // A label `--run_under` of `test` and `coverage` must be an executable target, which is only
    // checked once analysis finished: nothing may have run before that error is reported.
    let label_run_under = matches!(command, "test" | "coverage")
        && opt_last(parsed, "run_under")
            .and_then(|v| v.split_whitespace().next().map(str::to_string))
            .is_some_and(|first| first.starts_with("//") || first.starts_with('@'));
    let any_list = |name: &str| !opt_list(parsed, name).is_empty();
    !(parsed.subcommands
        || any_list("experimental_action_listener")
        || any_list("target_environment")
        || set("experimental_remote_analysis_cache_mode")
        || set("experimental_remote_analysis_cache")
        || label_run_under
        || opt_bool(parsed, "check_up_to_date", false)
        || opt_bool(parsed, "check_tests_up_to_date", false)
        || opt_bool(parsed, "compile_one_dependency", false)
        || opt_bool(parsed, "experimental_ui_debug_all_events", false))
}

/// Called by the analysis phase for each top-level target.
pub(crate) trait RootAnalysisHook {
    /// The top-level labels about to be analyzed.
    fn begin(&mut self, root_labels: &[String]);
    /// `root` was analyzed successfully (`TopLevelEntityAnalysisConcludedEvent`).
    fn root_analyzed(
        &mut self,
        resolver: &Arc<TargetResolver>,
        loader: &Arc<zel_packages::PackageLoader>,
        root: &Arc<ConfiguredTarget>,
    );
    /// Analysis failed without `--keep_going`: the build stops and nothing else is submitted.
    fn analysis_aborted(&mut self);
    /// `Action::instance_key`s of the actions a conflict must be resolved in favor of: those
    /// already analyzed when their root was handed to the streaming executor (they cannot be
    /// unbuilt) and those the incremental conflict check accepted.
    fn streamed_actions(&self) -> HashSet<u64> {
        HashSet::new()
    }
}

enum ExecutorMsg {
    /// Nothing is submitted before this run succeeds; after a failure nothing is.
    Gate(Arc<StatusDone>),
    Submit(Vec<Arc<ActionAnalysisMetadata>>),
    Release,
    /// The build is over: running actions finish, nothing queued starts.
    Stop,
}

/// The result of the workspace status run, shared with whoever waits for it.
pub(crate) struct StatusDone {
    /// The run's result, and whether the build was aborted (the executor stops waiting).
    state: std::sync::Mutex<(Option<bool>, bool)>,
    changed: std::sync::Condvar,
}

impl StatusDone {
    fn new(result: Option<bool>) -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new((result, false)),
            changed: std::sync::Condvar::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (Option<bool>, bool)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set(&self, ok: bool) {
        let mut state = self.lock();
        if state.0.is_none() {
            state.0 = Some(ok);
        }
        self.changed.notify_all();
    }

    /// Releases a waiting executor without a result: the build is over.
    fn abort(&self) {
        self.lock().1 = true;
        self.changed.notify_all();
    }

    /// Waits for the run; `false` when it failed.
    pub(crate) fn wait(&self) -> bool {
        let mut state = self.lock();
        loop {
            if let Some(ok) = state.0 {
                return ok;
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn is_aborted(&self) -> bool {
        self.lock().1
    }

    /// As [`wait`](Self::wait), and `false` once the build was aborted.
    fn wait_to_submit(&self) -> bool {
        let mut state = self.lock();
        loop {
            if state.1 {
                return false;
            }
            if let Some(ok) = state.0 {
                return ok;
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

/// Publishes a failure if the run ends without a result (a panic), so nobody waits forever.
struct StatusGuard(Arc<StatusDone>);

impl Drop for StatusGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// The workspace status run and the writing of its files, on a thread of its own. The executor
/// submits the first action once it is done; a failure gives up on the streamed run, and the
/// sequential flow runs the command again and reports it.
pub(crate) struct WorkspaceStatusTask {
    done: Arc<StatusDone>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WorkspaceStatusTask {
    /// Runs `run` on a thread of its own, or here when no thread can be started (the run owns
    /// the command's handle, which a dropped closure would detach).
    pub(crate) fn spawn(run: impl FnOnce() -> bool + Send + 'static) -> Self {
        let done = StatusDone::new(None);
        let job = Arc::new(std::sync::Mutex::new(Some(run)));
        let (signal, shared) = (done.clone(), job.clone());
        let spawned = std::thread::Builder::new()
            .name("workspace-status-files".into())
            .spawn(move || {
                let guard = StatusGuard(signal);
                let run = shared.lock().unwrap().take();
                if let Some(run) = run {
                    let ok = run();
                    guard.0.set(ok);
                }
            });
        match spawned {
            Ok(thread) => Self {
                done,
                thread: Some(thread),
            },
            Err(_) => {
                let run = job.lock().unwrap().take();
                done.set(run.is_some_and(|run| run()));
                Self { done, thread: None }
            }
        }
    }

    /// A run that already ended with this result.
    pub(crate) fn finished(ok: bool) -> Self {
        Self {
            done: StatusDone::new(Some(ok)),
            thread: None,
        }
    }

    pub(crate) fn done(&self) -> Arc<StatusDone> {
        self.done.clone()
    }

    fn join(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Runs the streaming scheduler on its own thread so actions execute while the calling thread
/// keeps analyzing. Everything it needs is owned or reference counted.
pub(crate) struct StreamingExecutor {
    tx: Option<Sender<ExecutorMsg>>,
    handle: Option<std::thread::JoinHandle<ScheduleResult>>,
}

impl StreamingExecutor {
    pub(crate) fn start(
        jobs: usize,
        keep_going: bool,
        execroot: PathFragment,
        fs: Arc<dyn FileSystem>,
        cache: Arc<CompactPersistentActionCache>,
        reporter: Arc<Reporter>,
        opts: ExecOptions,
    ) -> std::io::Result<Self> {
        let (tx, rx) = channel::<ExecutorMsg>();
        let handle = std::thread::Builder::new()
            .name("zel-skymeld-exec".into())
            .spawn(move || {
                let (sched, ()) = zel_exec::execute_actions_streaming(
                    jobs,
                    keep_going,
                    &execroot,
                    fs.as_ref(),
                    &cache,
                    &reporter,
                    &opts,
                    |submitter| {
                        // Ends when the sender is dropped (`finish`, or an abandoned build).
                        let mut gate: Option<Arc<StatusDone>> = None;
                        let mut gate_open = true;
                        for msg in rx {
                            match msg {
                                ExecutorMsg::Gate(done) => {
                                    gate_open = done.wait_to_submit();
                                    gate = Some(done);
                                }
                                // An abandoned build (abort flag set, possibly just after the
                                // gate opened) starts nothing more, ahead of its `Stop`.
                                ExecutorMsg::Submit(_)
                                    if !gate_open
                                        || gate.as_ref().is_some_and(|g| g.is_aborted()) => {}
                                ExecutorMsg::Submit(actions) => submitter.submit(actions),
                                ExecutorMsg::Release => submitter.release(),
                                ExecutorMsg::Stop => submitter.stop(),
                            }
                        }
                    },
                );
                sched
            })?;
        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    fn send(&self, msg: ExecutorMsg) {
        if let Some(tx) = &self.tx {
            // A closed receiver means the scheduler already stopped; nothing left to feed.
            let _ = tx.send(msg);
        }
    }

    /// Holds back the submissions until the workspace status files exist.
    pub(crate) fn gate_on(&self, done: Arc<StatusDone>) {
        self.send(ExecutorMsg::Gate(done));
    }

    pub(crate) fn submit(&self, actions: Vec<Arc<ActionAnalysisMetadata>>) {
        self.send(ExecutorMsg::Submit(actions));
    }

    pub(crate) fn release(&self) {
        self.send(ExecutorMsg::Release);
    }

    /// Stops starting new actions (only effective without `--keep_going`).
    pub(crate) fn stop(&self) {
        self.send(ExecutorMsg::Stop);
    }

    /// Lets everything held back run, waits for all submitted actions and returns the schedule.
    pub(crate) fn finish(mut self) -> ScheduleResult {
        self.tx = None;
        self.handle
            .take()
            .expect("finish consumes the executor")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }
}

impl Drop for StreamingExecutor {
    fn drop(&mut self) {
        // An abandoned build (analysis failed): stop feeding and let running actions finish.
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Source files an analyzed target set needs in the execroot: action inputs and runfiles.
pub(crate) fn collect_source_artifacts(targets: &[ConfiguredTarget]) -> Vec<Artifact> {
    let mut sources = Vec::new();
    for ct in targets {
        for act in &ct.actions {
            sources.extend(act.inputs().into_iter().filter(|i| i.is_source));
        }
        sources.extend(
            ct.default_info
                .default_runfiles
                .iter()
                .chain(ct.default_info.data_runfiles.iter())
                .filter(|a| a.is_source)
                .cloned(),
        );
        if let Some(rs) = &ct.runfiles_support {
            sources.extend(
                rs.runfiles
                    .artifacts
                    .iter()
                    .filter(|a| a.is_source)
                    .cloned(),
            );
        }
    }
    sources
}

/// Feeds each analyzed top-level target to a [`StreamingExecutor`]: the registration of its
/// execution settings, the staging of its sources, the conflict check against everything
/// submitted so far, and the overlap threshold.
pub(crate) struct StreamingSession<'a> {
    executor: Option<StreamingExecutor>,
    reporter: Arc<Reporter>,
    parsed: &'a ParsedCommandOptions,
    opts: ExecOptions,
    fs: &'a dyn FileSystem,
    workspace_dir: PathFragment,
    execroot: PathFragment,
    output_base: PathFragment,
    package_roots: Vec<PathFragment>,
    conflicts: zel_analysis::conflict_index::ConflictIndex,
    indexed: HashSet<usize>,
    /// Targets whose actions are already in `streamed`: roots share most of their closure.
    streamed_targets: HashSet<usize>,
    submitted: HashSet<String>,
    /// Actions of the roots submitted to the executor (see `streamed_actions`), as they were
    /// when the root was analyzed.
    streamed: HashSet<u64>,
    /// Actions rejected by a conflict while `--keep_going` kept the run going: the roots that
    /// reach them are left out of the stream (the final conflict resolution fails them).
    rejected: HashSet<u64>,
    /// Every action registered with the conflict index, streamed or not.
    registered: HashSet<u64>,
    watcher: Option<AnalysisOperationWatcher>,
    overlap: u32,
    /// The workspace status run whose files the first action waits for.
    status: Option<WorkspaceStatusTask>,
    /// The streamed run was abandoned (a conflict that `--keep_going` cannot isolate, a target that may be incompatible with the
    /// platform, or an analysis failure): its results and events were dropped and the regular
    /// sequential flow builds everything, with the action cache turning what already ran into hits.
    pub(crate) abandoned: bool,
    pub(crate) roots_submitted: usize,
}

impl<'a> StreamingSession<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        executor: StreamingExecutor,
        reporter: Arc<Reporter>,
        parsed: &'a ParsedCommandOptions,
        opts: ExecOptions,
        fs: &'a dyn FileSystem,
        workspace_dir: PathFragment,
        execroot: PathFragment,
        output_base: PathFragment,
        package_roots: Vec<PathFragment>,
    ) -> Self {
        Self {
            executor: Some(executor),
            reporter,
            parsed,
            opts,
            fs,
            workspace_dir,
            execroot,
            output_base,
            package_roots,
            conflicts: Default::default(),
            indexed: HashSet::new(),
            streamed_targets: HashSet::new(),
            submitted: HashSet::new(),
            streamed: HashSet::new(),
            rejected: HashSet::new(),
            registered: HashSet::new(),
            watcher: None,
            overlap: overlap_percentage(parsed),
            status: None,
            abandoned: false,
            roots_submitted: 0,
        }
    }

    pub(crate) fn set_workspace_status(&mut self, status: WorkspaceStatusTask) {
        if let Some(executor) = &self.executor {
            executor.gate_on(status.done());
        }
        self.status = Some(status);
    }

    /// The streamed run's workspace status run failed (waits for it): the command is run again by
    /// the sequential flow that reports the failure before an analysis error.
    pub(crate) fn status_run_failed(&self) -> bool {
        self.status.as_ref().is_some_and(|t| !t.done.wait())
    }

    /// Releases anything held back for the overlap threshold, waits for the actions and returns
    /// their schedule. `None` once the run was abandoned.
    pub(crate) fn finish(&mut self) -> Option<ScheduleResult> {
        let result = self.executor.take().map(StreamingExecutor::finish);
        if let Some(status) = &mut self.status {
            status.join();
        }
        result
    }

    /// Waits for the running actions, drops their results and events, and leaves the build to the
    /// sequential flow.
    pub(crate) fn abandon(&mut self) {
        // An executor still waiting for the status files must not start what it holds.
        if let Some(status) = &self.status {
            status.done.abort();
        }
        if let Some(executor) = self.executor.take() {
            // The results are dropped: without `--keep_going` the build ends here, so actions
            // that have not started yet need not run (Bazel interrupts the execution too).
            if !self.parsed.keep_going {
                executor.stop();
            }
            let _ = executor.finish();
        }
        self.reporter.discard_deferred_action_events();
        self.abandoned = true;
        if let Some(status) = &mut self.status {
            status.join();
        }
    }
}

impl Drop for StreamingSession<'_> {
    fn drop(&mut self) {
        if let Some(status) = &mut self.status {
            status.join();
        }
    }
}

impl RootAnalysisHook for StreamingSession<'_> {
    fn begin(&mut self, root_labels: &[String]) {
        self.watcher = Some(AnalysisOperationWatcher::new(
            root_labels.iter().cloned(),
            self.overlap,
        ));
        // Test suites and patterns expand into more roots than were requested; nothing has been
        // submitted yet, so giving up here costs nothing.
        if root_labels.len() > MAX_OVERLAPPED_ROOTS {
            self.abandon();
        }
    }

    fn analysis_aborted(&mut self) {
        self.abandon();
    }

    fn root_analyzed(
        &mut self,
        resolver: &Arc<TargetResolver>,
        loader: &Arc<zel_packages::PackageLoader>,
        root: &Arc<ConfiguredTarget>,
    ) {
        if self.executor.is_none() {
            return;
        }
        let mut reachable = resolver.reachable_targets(std::slice::from_ref(root));
        if !reachable.iter().any(|c| Arc::ptr_eq(c, root)) {
            reachable.push(root.clone());
        }
        // Repositories fetched while this root was analyzed must be visible to its actions
        // (additive: existing links stay untouched).
        let _ = zel_exec::layout::plant_external_repo_links_with_layout(
            &std::path::PathBuf::from(self.execroot.path_string()),
            &std::path::PathBuf::from(self.output_base.path_string()),
            false,
        );
        let mut conflicts = Vec::new();
        for ct in &reachable {
            if self.indexed.insert(Arc::as_ptr(ct) as usize) {
                self.registered.extend(
                    ct.typed_actions
                        .iter()
                        .map(zel_analysis::Action::instance_key),
                );
                conflicts.extend(self.conflicts.add_target(ct.clone()));
            }
        }
        for c in &conflicts {
            self.rejected
                .extend(c.actions.iter().map(zel_analysis::Action::instance_key));
        }
        // Nothing rejected so far means no closure can reach a rejected action: skip hashing every
        // action of the closure for each root.
        let tainted = !self.rejected.is_empty()
            && reachable
                .iter()
                .flat_map(|ct| ct.typed_actions.iter())
                .any(|a| self.rejected.contains(&a.instance_key()));
        if tainted {
            // With `--keep_going` the build goes on without the roots that reach a rejected
            // action, as in Bazel, as long as no streamed action is involved. The final conflict
            // resolution (which favors the streamed actions) fails exactly those roots. Anything
            // else (no `--keep_going`, a prefix conflict, a streamed action in the conflict)
            // gives up on the streamed run.
            let isolated = self.parsed.keep_going
                && conflicts.iter().all(|c| {
                    !c.conflict.is_prefix_conflict
                        && c.actions
                            .iter()
                            .all(|a| !self.streamed.contains(&a.instance_key()))
                });
            if isolated {
                self.conclude(root);
            } else {
                self.abandon();
            }
            return;
        }
        // A root that is incompatible with the target platform is skipped after analysis by the
        // sequential flow, which also reports it: leave its actions out. An evaluation error is
        // reported by that flow too.
        let mut scratch = Vec::new();
        let incompatible = match crate::analysis_phase::platform_incompatibility(
            loader,
            resolver,
            &reachable,
            &mut scratch,
        ) {
            Ok(map) => {
                map.contains_key(&(root.label.canonical_form(), root.configuration.checksum()))
            }
            Err(_) => {
                self.abandon();
                return;
            }
        };
        if incompatible {
            self.conclude(root);
            return;
        }
        let selected = crate::analysis_phase::select_actions(
            resolver,
            &reachable,
            &[Some(root.clone())],
            self.parsed,
            &HashSet::new(),
            &[],
        );
        crate::exec_phase::register_execution_targets(&self.opts, self.parsed, &selected);
        let sources = collect_source_artifacts(&selected);
        // Staging problems resurface when the sequential flow runs the action.
        let _ = zel_exec::stage_source_artifacts(
            self.fs,
            &self.workspace_dir,
            &self.execroot,
            &sources,
            &self.package_roots,
        );
        let mut fresh = Vec::new();
        for ct in &selected {
            for action in &ct.actions {
                let key = action
                    .outputs()
                    .first()
                    .map(|o| o.exec_path.path_string().to_string())
                    .unwrap_or_else(|| action.action_key());
                if self.submitted.insert(key) {
                    fresh.push(Arc::new(action.clone()));
                }
            }
        }
        let Some(executor) = &self.executor else {
            return;
        };
        if !fresh.is_empty() {
            executor.submit(fresh);
        }
        self.roots_submitted += 1;
        for ct in &reachable {
            if self.streamed_targets.insert(Arc::as_ptr(ct) as usize) {
                self.streamed.extend(
                    ct.typed_actions
                        .iter()
                        .map(zel_analysis::Action::instance_key),
                );
            }
        }
        self.conclude(root);
    }

    fn streamed_actions(&self) -> HashSet<u64> {
        // The final conflict resolution must reach the incremental verdicts: every action that
        // the index accepted wins over the ones it rejected, streamed or not (a root left out
        // of the stream may hold the winning action).
        let mut first = self.streamed.clone();
        first.extend(self.registered.difference(&self.rejected));
        first
    }
}

impl StreamingSession<'_> {
    /// `root` finished analysis: counts toward the overlap threshold and may release execution.
    fn conclude(&mut self, root: &ConfiguredTarget) {
        if let (Some(w), Some(executor)) = (&mut self.watcher, &self.executor) {
            if w.concluded(&root.label.canonical_form()).go_ahead {
                executor.release();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlap(command: &str, args: &[&str], workspace_root: bool) -> bool {
        let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
        let parsed = ParsedCommandOptions::parse_for_command(command, &args).unwrap();
        can_overlap(&parsed, command, true, workspace_root, 1)
    }

    #[test]
    fn an_ineffective_skymeld_never_overlaps() {
        let parsed = ParsedCommandOptions::parse_for_command("build", &["//a:b".into()]).unwrap();
        assert!(!can_overlap(&parsed, "build", false, true, 1));
    }

    #[test]
    fn plain_builds_overlap() {
        assert!(overlap("build", &["//a:b"], true));
        assert!(overlap("test", &["//a:b"], true));
        assert!(overlap("run", &["//a:b"], true));
    }

    #[test]
    fn features_needing_the_whole_analysis_do_not_overlap() {
        assert!(overlap("coverage", &["//a:b"], true));
        assert!(overlap(
            "build",
            &["--collect_code_coverage", "//a:b"],
            true
        ));
        assert!(!overlap("build", &["//a:b"], false));
        assert!(!overlap("build", &["--nobuild", "//a:b"], true));
        assert!(!overlap("build", &["--subcommands", "//a:b"], true));
        assert!(overlap(
            "build",
            &["--auto_output_filter=packages", "//a:b"],
            true
        ));
        assert!(overlap(
            "build",
            &["--auto_output_filter=none", "//a:b"],
            true
        ));
        assert!(overlap(
            "build",
            &[
                "--auto_output_filter=packages",
                "--output_filter=x",
                "//a:b"
            ],
            true
        ));
        let parsed = ParsedCommandOptions::parse_for_command("build", &["//a:b".into()]).unwrap();
        assert!(!can_overlap(
            &parsed,
            "build",
            true,
            true,
            MAX_OVERLAPPED_ROOTS + 1
        ));
        assert!(overlap("build", &["--aspects=//a:x.bzl%y", "//a:b"], true));
        assert!(overlap("build", &["--output_groups=+foo", "//a:b"], true));
        assert!(overlap("run", &["--run_under=//a:wrap", "//a:b"], true));
        assert!(overlap("test", &["--run_under=valgrind", "//a:b"], true));
        assert!(!overlap("test", &["--run_under=//a:wrap", "//a:b"], true));
        assert!(!overlap(
            "coverage",
            &["--run_under=@r//a:wrap", "//a:b"],
            true
        ));
        assert!(overlap(
            "build",
            &["--remote_cache=grpc://x", "//a:b"],
            true
        ));
        assert!(overlap(
            "build",
            &["--remote_executor=grpc://x", "//a:b"],
            true
        ));
        assert!(overlap("build", &["--disk_cache=/tmp/dc", "//a:b"], true));
        // The status files are written before the first action is submitted; a failing command
        // falls back to the sequential path, which reports it before any analysis error.
        assert!(overlap(
            "build",
            &["--workspace_status_command=tools/status.sh", "//a:b"],
            true
        ));
    }

    fn base() -> SkymeldInputs {
        SkymeldInputs {
            command: "build".into(),
            flag: true,
            build: true,
            explain: false,
            package_path: vec!["%workspace%".into()],
            cpu_heavy_pool_size: 4,
            aquery_dump: false,
            check_licenses: false,
        }
    }

    #[test]
    fn enabled_by_default() {
        let d = base().decide();
        assert!(d.enabled);
        assert!(d.notes.is_empty());
    }

    #[test]
    fn flag_off_disables_silently() {
        let d = SkymeldInputs {
            flag: false,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes.is_empty());
    }

    #[test]
    fn nobuild_is_incompatible_but_silent_for_aquery_and_cquery() {
        let d = SkymeldInputs {
            build: false,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert_eq!(
            d.notes,
            ["--experimental_merged_skyframe_analysis_execution is incompatible with --nobuild and will be ignored."]
        );
        for c in ["aquery", "cquery"] {
            let d = SkymeldInputs {
                build: false,
                command: c.into(),
                ..base()
            }
            .decide();
            assert!(!d.enabled && d.notes.is_empty(), "{c}");
        }
    }

    #[test]
    fn explain_multiple_package_path_pool_size_aquery_dump_and_licenses() {
        let d = SkymeldInputs {
            explain: true,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes[0].contains("--explain and will be ignored."));

        let d = SkymeldInputs {
            package_path: vec!["%workspace%".into(), "otherroot".into()],
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes[0].contains(
            "multiple --package_path ( %workspace%, otherroot) and its value will be ignored."
        ));

        let d = SkymeldInputs {
            cpu_heavy_pool_size: 0,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes[0].contains("non-positive"));

        let d = SkymeldInputs {
            aquery_dump: true,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes[0].contains("aquery dump"));

        let d = SkymeldInputs {
            check_licenses: true,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert!(d.notes[0].contains("--check_licenses"));
    }

    #[test]
    fn only_the_first_incompatibility_is_reported() {
        let d = SkymeldInputs {
            build: false,
            explain: true,
            check_licenses: true,
            ..base()
        }
        .decide();
        assert!(!d.enabled);
        assert_eq!(d.notes.len(), 1);
        assert!(d.notes[0].contains("--nobuild"));
    }

    fn keys(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("//p:t{i}")).collect()
    }

    #[test]
    fn full_overlap_goes_ahead_on_the_first_conclusion() {
        let mut w = AnalysisOperationWatcher::new(keys(4), 100);
        assert_eq!(
            w.concluded("//p:t0"),
            WatcherSignal {
                go_ahead: true,
                finished: false
            }
        );
        assert_eq!(w.concluded("//p:t1"), WatcherSignal::default());
    }

    #[test]
    fn zero_overlap_waits_for_all_analysis() {
        let mut w = AnalysisOperationWatcher::new(keys(3), 0);
        assert_eq!(w.concluded("//p:t0"), WatcherSignal::default());
        assert_eq!(w.concluded("//p:t1"), WatcherSignal::default());
        assert_eq!(
            w.concluded("//p:t2"),
            WatcherSignal {
                go_ahead: true,
                finished: true
            }
        );
        // Nothing more once everything concluded.
        assert_eq!(w.concluded("//p:t2"), WatcherSignal::default());
    }

    #[test]
    fn partial_overlap_uses_the_remaining_share() {
        // 10 keys at 30%: go ahead once 3 or fewer remain.
        let mut w = AnalysisOperationWatcher::new(keys(10), 30);
        for i in 0..6 {
            assert!(!w.concluded(&format!("//p:t{i}")).go_ahead, "{i}");
        }
        // The seventh conclusion leaves 3.
        assert!(w.concluded("//p:t6").go_ahead);
        assert!(!w.concluded("//p:t7").go_ahead);
    }

    #[test]
    fn repeated_events_are_not_double_counted() {
        let mut w = AnalysisOperationWatcher::new(keys(2), 0);
        assert_eq!(w.concluded("//p:t0"), WatcherSignal::default());
        assert_eq!(w.concluded("//p:t0"), WatcherSignal::default());
        assert!(w.concluded("//p:t1").finished);
    }

    #[test]
    fn no_keys_never_signals() {
        let mut w = AnalysisOperationWatcher::new(Vec::new(), 100);
        assert_eq!(w.concluded("//p:x"), WatcherSignal::default());
    }
}

#[cfg(test)]
mod status_task_tests {
    use super::*;

    #[test]
    fn a_finished_run_reports_its_result() {
        assert!(WorkspaceStatusTask::finished(true).done().wait());
        assert!(!WorkspaceStatusTask::finished(false).done().wait());
    }

    #[test]
    fn a_spawned_run_reports_its_result_and_is_joined() {
        let mut ok = WorkspaceStatusTask::spawn(|| true);
        assert!(ok.done().wait());
        ok.join();
        let bad = WorkspaceStatusTask::spawn(|| false);
        assert!(!bad.done().wait());
    }

    #[test]
    fn a_panicking_run_is_a_failure_not_a_hang() {
        let task = WorkspaceStatusTask::spawn(|| panic!("status run failed badly"));
        assert!(!task.done().wait());
    }

    #[test]
    fn an_abort_releases_the_gate_but_not_the_result() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let mut task = WorkspaceStatusTask::spawn(move || {
            let _ = wait.recv();
            true
        });
        let done = task.done();
        assert!(!done.is_aborted());
        done.abort();
        assert!(done.is_aborted());
        // The executor's wait returns at once, without a result.
        assert!(!done.wait_to_submit());
        // The run's own result is still published when it ends.
        release.send(()).unwrap();
        assert!(done.wait());
        task.join();
    }

    #[test]
    fn the_gate_opens_when_the_run_succeeds() {
        let task = WorkspaceStatusTask::spawn(|| true);
        assert!(task.done().wait_to_submit());
    }
}
