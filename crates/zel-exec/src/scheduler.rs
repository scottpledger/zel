//! Parallel, dependency-aware action scheduler (`--jobs`, `--keep_going`), mirroring the
//! behaviour of Bazel's `SkyframeActionExecutor` for a fixed, already-analyzed action graph.

use crate::{
    execute_action_with_rewind, ActionExecutionOutcome, CompactPersistentActionCache, ExecOptions,
};
use std::borrow::Borrow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use zel_analysis::ActionAnalysisMetadata;
use zel_events::Reporter;
use zel_vfs::{FileSystem, PathFragment};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionState {
    /// Never started (build stopped early or a dependency failed).
    NotRun,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CriticalPathEntry {
    pub action_index: usize,
    pub duration_ms: u64,
    pub cumulative_ms: u64,
    pub primary_output: String,
    pub progress_message: String,
}

#[derive(Debug)]
#[must_use]
pub struct ScheduleResult {
    /// One entry per *unique* action (deduplicated by first output), in input order.
    pub actions: Vec<ActionResult>,
    /// Indices into `actions` in completion order.
    pub completion_order: Vec<usize>,
    pub critical_path_ms: u64,
    /// Critical path components in reverse execution order (`AggregatingCriticalPath.components`).
    pub critical_path: Vec<CriticalPathEntry>,
    /// Set when the action graph contains a dependency cycle.
    pub cycle: Option<Vec<String>>,
    /// A remote output materialization failure not attributable to a scheduled action.
    pub materialization_error: Option<String>,
}

#[derive(Debug)]
pub struct ActionResult {
    pub state: ActionState,
    pub outcome: Option<ActionExecutionOutcome>,
    pub io_error: Option<String>,
    pub is_spawn: bool,
    /// Exec paths of all outputs of this action.
    pub outputs: Vec<String>,
}

impl ScheduleResult {
    pub fn executed(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(&a.outcome, Some(o) if !o.cache_hit))
            .count()
    }
    pub fn cache_hits(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(&a.outcome, Some(o) if o.cache_hit))
            .count()
    }
    pub fn failed(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| a.state == ActionState::Failed)
            .count()
    }
    /// True if the action producing `output_exec_path` ran (or was cached) successfully.
    pub fn output_ok(&self, output_exec_path: &str) -> Option<bool> {
        self.actions
            .iter()
            .find(|a| a.outputs.iter().any(|o| o == output_exec_path))
            .map(|a| a.state == ActionState::Succeeded)
    }
}

struct State<A> {
    /// Unique actions in submission order (deduplicated by first output).
    actions: Vec<A>,
    seen: HashSet<String>,
    producer: HashMap<String, usize>,
    tree_producers: HashMap<String, usize>,
    deps_ordered: Vec<Vec<usize>>,
    deps: Vec<HashSet<usize>>,
    dependents: Vec<Vec<usize>>,
    ready: VecDeque<usize>,
    pending_deps: Vec<usize>,
    states: Vec<ActionState>,
    results: Vec<Option<ActionExecutionOutcome>>,
    io_errors: Vec<Option<String>>,
    finished_at: Vec<u64>,
    crit_pred: Vec<Option<usize>>,
    running: usize,
    stop: bool,
    catastrophic_stop: bool,
    completion: Vec<usize>,
    done_or_dead: usize,
    /// No more actions will be submitted.
    closed: bool,
}

type Retained = HashMap<usize, (Option<ActionExecutionOutcome>, Option<String>)>;

impl<A: Borrow<ActionAnalysisMetadata> + Clone> State<A> {
    fn new() -> Self {
        State {
            actions: Vec::new(),
            seen: HashSet::new(),
            producer: HashMap::new(),
            tree_producers: HashMap::new(),
            deps_ordered: Vec::new(),
            deps: Vec::new(),
            dependents: Vec::new(),
            ready: VecDeque::new(),
            pending_deps: Vec::new(),
            states: Vec::new(),
            results: Vec::new(),
            io_errors: Vec::new(),
            finished_at: Vec::new(),
            crit_pred: Vec::new(),
            running: 0,
            stop: false,
            catastrophic_stop: false,
            completion: Vec::new(),
            done_or_dead: 0,
            closed: false,
        }
    }

    fn find_producer(&self, path: &str) -> Option<usize> {
        self.producer.get(path).copied().or_else(|| {
            if self.tree_producers.is_empty() {
                return None;
            }
            // The longest tree root that is a strict ancestor of `path` wins.
            let mut end = path.len();
            while let Some(slash) = path[..end].rfind('/') {
                end = slash;
                if let Some(index) = self.tree_producers.get(&path[..end]) {
                    return Some(*index);
                }
            }
            None
        })
    }

    /// Adds `new` actions to the graph. An action whose producer already succeeded is ready
    /// right away; one whose producer failed never runs. Producers of inputs must be submitted
    /// no later than their consumers (a consumer submitted first would see its input as a
    /// source file).
    fn add_actions(&mut self, new: Vec<A>, retained: &Retained) {
        let first = self.actions.len();
        for a in new {
            let key = {
                let m: &ActionAnalysisMetadata = a.borrow();
                m.outputs()
                    .first()
                    .map(|o| o.exec_path.path_string().to_string())
                    .unwrap_or_else(|| m.action_key())
            };
            if !self.seen.insert(key) {
                continue;
            }
            let i = self.actions.len();
            for o in a.borrow().outputs() {
                let path = o.exec_path.path_string().to_string();
                if o.is_tree_artifact {
                    self.tree_producers.insert(path.clone(), i);
                }
                self.producer.insert(path, i);
            }
            self.actions.push(a);
            self.deps_ordered.push(Vec::new());
            self.deps.push(HashSet::new());
            self.dependents.push(Vec::new());
            self.pending_deps.push(0);
            let is_retained = retained.contains_key(&i);
            self.states.push(if is_retained {
                ActionState::Failed
            } else {
                ActionState::NotRun
            });
            self.results
                .push(retained.get(&i).and_then(|(outcome, _)| outcome.clone()));
            self.io_errors
                .push(retained.get(&i).and_then(|(_, error)| error.clone()));
            self.finished_at.push(0);
            self.crit_pred.push(None);
            if is_retained {
                self.completion.push(i);
                self.done_or_dead += 1;
            }
        }
        for i in first..self.actions.len() {
            let a = self.actions[i].clone();
            let m: &ActionAnalysisMetadata = a.borrow();
            let mut producers: Vec<usize> = Vec::new();
            for inp in m.inputs() {
                if let Some(p) = self.find_producer(inp.exec_path.path_string()) {
                    producers.push(p);
                }
            }
            // Symlink actions implicitly depend on the producer of their target.
            if let ActionAnalysisMetadata::SymlinkAction { input_path, .. } = m {
                if let Some(p) = self.find_producer(input_path.path_string()) {
                    producers.push(p);
                }
            }
            for p in producers {
                if self.deps[i].insert(p) {
                    self.deps_ordered[i].push(p);
                    self.dependents[p].push(i);
                    if self.states[p] != ActionState::Succeeded {
                        self.pending_deps[i] += 1;
                    }
                }
            }
            if self.pending_deps[i] == 0 && !retained.contains_key(&i) {
                self.ready.push_back(i);
            }
        }
    }
}

/// Handle given to the producer closure of [`execute_actions_streaming`]: actions submitted
/// through it start executing while the closure is still running (Skymeld overlap).
pub struct ActionSubmitter<'a, A> {
    state: &'a Mutex<State<A>>,
    cv: &'a Condvar,
    /// `(released, queued)`. Held across the graph insertion so submissions are added in the
    /// order they were made: a consumer can never overtake a still-queued producer.
    gate: Mutex<(bool, Vec<A>)>,
}

impl<A: Borrow<ActionAnalysisMetadata> + Clone> ActionSubmitter<'_, A> {
    /// Submits actions. Until [`release`](Self::release) they are only queued, which models
    /// `--experimental_skymeld_analysis_overlap_percentage` holding back execution tasks.
    pub fn submit(&self, actions: Vec<A>) {
        let mut gate = self.gate.lock().unwrap();
        if gate.0 {
            self.add(actions);
        } else {
            gate.1.extend(actions);
        }
    }

    /// Lets queued and future submissions run.
    pub fn release(&self) {
        let mut gate = self.gate.lock().unwrap();
        gate.0 = true;
        let queued = std::mem::take(&mut gate.1);
        if !queued.is_empty() {
            self.add(queued);
        }
    }

    /// Stops scheduling new actions, as after a failure without `--keep_going`: running actions
    /// finish, everything queued or submitted later stays `NotRun`. Has no effect on a
    /// `--keep_going` schedule, which keeps running independent actions.
    pub fn stop(&self) {
        let mut st = self.state.lock().unwrap();
        st.stop = true;
        self.cv.notify_all();
    }

    /// True once the build stopped scheduling new actions (a failure without `--keep_going`).
    pub fn stopped(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.catastrophic_stop || st.stop
    }

    fn add(&self, actions: Vec<A>) {
        let mut st = self.state.lock().unwrap();
        let before = st.ready.len();
        st.add_actions(actions, &HashMap::new());
        // One wakeup per newly-ready action; a waiter that finds nothing to do re-waits.
        for _ in before..st.ready.len() {
            self.cv.notify_one();
        }
    }
}

/// Marks the graph closed when dropped, so workers drain and exit even if the producer panics
/// (otherwise `thread::scope` would wait forever on idle workers and swallow the panic).
struct CloseOnDrop<'a, A> {
    state: &'a Mutex<State<A>>,
    cv: &'a Condvar,
}

impl<A> Drop for CloseOnDrop<'_, A> {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed = true;
        self.cv.notify_all();
    }
}

/// Runs `produce` on the calling thread while worker threads execute every action it submits
/// as soon as the action's inputs are ready. Returns once `produce` returned and all submitted
/// actions finished (or the build stopped). Lost-input rewinding is not done here: callers fall
/// back to [`execute_actions_with_materialization`] over the full action list when the result
/// reports lost inputs.
#[allow(clippy::too_many_arguments)]
pub fn execute_actions_streaming<A, R>(
    jobs: usize,
    keep_going: bool,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    cache: &CompactPersistentActionCache,
    reporter: &Reporter,
    opts: &ExecOptions,
    produce: impl FnOnce(&ActionSubmitter<'_, A>) -> R,
) -> (ScheduleResult, R)
where
    A: Borrow<ActionAnalysisMetadata> + Clone + Send + Sync,
{
    let result = run_core(
        jobs,
        None,
        keep_going,
        execroot,
        fs,
        cache,
        reporter,
        opts,
        &HashSet::new(),
        &HashMap::new(),
        produce,
    );
    crate::action_verdicts::report_build();
    result
}

/// Runs all `actions` with at most `jobs` concurrent workers. Actions are started only after all
/// actions producing their inputs succeeded. Without `keep_going`, the first failure stops new
/// actions from starting (running ones finish); with it, independent actions continue.
#[allow(clippy::too_many_arguments)]
pub fn execute_actions(
    actions: &[&ActionAnalysisMetadata],
    jobs: usize,
    keep_going: bool,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    cache: &CompactPersistentActionCache,
    reporter: &Reporter,
    opts: &ExecOptions,
) -> ScheduleResult {
    execute_actions_with_materialization(
        actions,
        jobs,
        keep_going,
        execroot,
        fs,
        cache,
        reporter,
        opts,
        &[],
    )
}

/// Downloads the remote outputs the build must leave on disk (`--remote_download_toplevel`).
/// A lost output fails its producing action with a lost-input failure so the caller can rewind
/// it; any other failure becomes `materialization_error`.
pub fn materialize_requested_outputs(
    result: &mut ScheduleResult,
    execroot: &PathFragment,
    opts: &ExecOptions,
    materialize_paths: &[String],
) {
    if result.cycle.is_none() && !materialize_paths.is_empty() {
        if let Some(remote) = opts.runtime.as_ref().and_then(|r| r.remote.as_ref()) {
            let ready_paths: Vec<String> = materialize_paths
                .iter()
                .filter(|path| {
                    result
                        .actions
                        .iter()
                        .flat_map(|action| {
                            action.outputs.iter().map(move |output| (action, output))
                        })
                        .filter(|(_, output)| {
                            path.as_str() == output.as_str()
                                || path.starts_with(&format!("{output}/"))
                        })
                        .max_by_key(|(_, output)| output.len())
                        .is_none_or(|(action, _)| action.state == ActionState::Succeeded)
                })
                .cloned()
                .collect();
            if let Err(error) = remote
                .materialize_with_lost(&ready_paths, std::path::Path::new(execroot.path_string()))
            {
                if let Some(path) = error.lost_path {
                    let index = result
                        .actions
                        .iter()
                        .enumerate()
                        .flat_map(|(i, action)| {
                            action.outputs.iter().map(move |output| (i, output))
                        })
                        .filter(|(_, output)| {
                            path == **output || path.starts_with(&format!("{output}/"))
                        })
                        .max_by_key(|(_, output)| output.len())
                        .map(|(i, _)| i);
                    if let Some(index) = index {
                        let action = &mut result.actions[index];
                        action.state = ActionState::Failed;
                        let outcome = action.outcome.as_mut().expect("completed action");
                        outcome.exit_code = 39;
                        outcome.failure = Some(crate::ActionFailure {
                            messages: vec![format!("ERROR: {}", error.message)],
                            exit_code: 39,
                            catastrophic: false,
                            lost_inputs: if opts.rewind_lost_inputs {
                                vec![path]
                            } else {
                                Vec::new()
                            },
                        });
                    } else {
                        result.materialization_error = Some(error.message);
                    }
                } else {
                    result.materialization_error = Some(error.message);
                }
            }
        }
    }
}

/// Executes the graph and materializes requested remote outputs within the same rewind loop.
#[allow(clippy::too_many_arguments)]
pub fn execute_actions_with_materialization(
    actions: &[&ActionAnalysisMetadata],
    jobs: usize,
    keep_going: bool,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    cache: &CompactPersistentActionCache,
    reporter: &Reporter,
    opts: &ExecOptions,
    materialize_paths: &[String],
) -> ScheduleResult {
    let mut retries: HashMap<String, usize> = HashMap::new();
    let mut forced = HashSet::new();
    let mut retained_failures: HashMap<usize, (Option<ActionExecutionOutcome>, Option<String>)> =
        HashMap::new();
    let mut previous_executions: HashMap<usize, ActionExecutionOutcome> = HashMap::new();
    loop {
        let mut result = execute_actions_once(
            actions,
            jobs,
            keep_going,
            execroot,
            fs,
            cache,
            reporter,
            opts,
            &forced,
            &retained_failures,
        );
        forced.clear();
        crate::action_verdicts::report_build();
        materialize_requested_outputs(&mut result, execroot, opts, materialize_paths);
        for (index, action) in result.actions.iter_mut().enumerate() {
            if action.state == ActionState::Succeeded {
                if let Some(outcome) = &mut action.outcome {
                    if outcome.cache_hit {
                        if let Some(previous) = previous_executions.get(&index) {
                            *outcome = previous.clone();
                        }
                    } else {
                        previous_executions.insert(index, outcome.clone());
                    }
                }
            }
        }
        if result.materialization_error.is_some() {
            return result;
        }
        let mut losses = Vec::new();
        let mut ordinary_failure = false;
        for (index, action) in result.actions.iter().enumerate() {
            if action.state != ActionState::Failed {
                continue;
            }
            match action.outcome.as_ref().and_then(|o| o.failure.as_ref()) {
                Some(f) if !f.lost_inputs.is_empty() => {
                    losses.extend(f.lost_inputs.iter().cloned());
                }
                failure => {
                    if !keep_going || failure.is_none_or(|f| f.catastrophic) {
                        ordinary_failure = true;
                    } else {
                        retained_failures
                            .insert(index, (action.outcome.clone(), action.io_error.clone()));
                    }
                }
            }
        }
        if losses.is_empty() || ordinary_failure {
            return result;
        }
        losses.sort();
        losses.dedup();
        let mut error = None;
        for lost in &losses {
            let count = retries.entry(lost.clone()).or_default();
            *count += 1;
            if *count > opts.experimental_max_repeated_lost_inputs {
                error = Some(format!(
                    "Lost input '{lost}' exceeded --experimental_max_repeated_lost_inputs ({})",
                    opts.experimental_max_repeated_lost_inputs
                ));
                break;
            }
            let producer = actions
                .iter()
                .filter_map(|a| {
                    a.outputs()
                        .iter()
                        .filter(|o| {
                            let output = o.exec_path.path_string();
                            output == lost
                                || (o.is_tree_artifact && lost.starts_with(&format!("{output}/")))
                        })
                        .map(|o| (o.exec_path.path_string().len(), *a))
                        .max_by_key(|(len, _)| *len)
                })
                .max_by_key(|(len, _)| *len)
                .map(|(_, action)| action);
            let Some(producer) = producer else {
                error = Some(format!("No producing action found for lost input '{lost}'"));
                break;
            };
            if let Some(primary) = producer.outputs().first() {
                let key = primary.exec_path.path_string().to_string();
                cache.remove(&key);
                forced.insert(key);
                if let Some(remote) = opts.runtime.as_ref().and_then(|r| r.remote.as_ref()) {
                    let outputs = producer
                        .outputs()
                        .iter()
                        .map(|o| o.exec_path.path_string().to_string())
                        .collect::<Vec<_>>();
                    remote.invalidate_outputs(&outputs);
                }
            } else {
                error = Some(format!("Producer for lost input '{lost}' has no outputs"));
                break;
            }
        }
        if let Some(message) = error {
            for action in &mut result.actions {
                if let Some(failure) = action.outcome.as_mut().and_then(|o| o.failure.as_mut()) {
                    if !failure.lost_inputs.is_empty() {
                        failure.messages.push(format!("ERROR: {message}"));
                        failure.lost_inputs.clear();
                    }
                }
            }
            return result;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_actions_once(
    actions: &[&ActionAnalysisMetadata],
    jobs: usize,
    keep_going: bool,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    cache: &CompactPersistentActionCache,
    reporter: &Reporter,
    opts: &ExecOptions,
    forced: &HashSet<String>,
    retained_failures: &HashMap<usize, (Option<ActionExecutionOutcome>, Option<String>)>,
) -> ScheduleResult {
    let (result, ()) = run_core(
        jobs,
        Some(actions.to_vec()),
        keep_going,
        execroot,
        fs,
        cache,
        reporter,
        opts,
        forced,
        retained_failures,
        |_: &ActionSubmitter<'_, &ActionAnalysisMetadata>| (),
    );
    result
}

#[allow(clippy::too_many_arguments)]
fn run_core<A, R>(
    jobs: usize,
    initial: Option<Vec<A>>,
    keep_going: bool,
    execroot: &PathFragment,
    fs: &dyn FileSystem,
    cache: &CompactPersistentActionCache,
    reporter: &Reporter,
    opts: &ExecOptions,
    forced: &HashSet<String>,
    retained_failures: &Retained,
    produce: impl FnOnce(&ActionSubmitter<'_, A>) -> R,
) -> (ScheduleResult, R)
where
    A: Borrow<ActionAnalysisMetadata> + Clone + Send + Sync,
{
    if let Some(ref p) = opts.explain {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if !p.exists() {
            let _ = std::fs::write(p, "Build options: \n");
        }
    }
    let jobs =
        if opts.experimental_async_execution && opts.async_execution_max_concurrent_actions > 0 {
            jobs.max(opts.async_execution_max_concurrent_actions)
        } else {
            jobs
        };
    let mut initial_state = State::new();
    // A fixed graph never needs more workers than actions.
    let workers = match &initial {
        Some(a) => jobs.max(1).min(a.len().max(1)),
        None => jobs.max(1),
    };
    if let Some(acts) = initial {
        initial_state.add_actions(acts, retained_failures);
        initial_state.closed = true;
    }
    let state = Mutex::new(initial_state);
    let cv = Condvar::new();
    let submitter = ActionSubmitter {
        state: &state,
        cv: &cv,
        gate: Mutex::new((false, Vec::new())),
    };

    let rf_infos = RunfilesInfoCache::default();
    let produced = std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let (idx, act, implicit_input) = {
                    let mut st = state.lock().unwrap();
                    loop {
                        if st.catastrophic_stop || (st.stop && !keep_going) {
                            // No new actions; wake others.
                            cv.notify_all();
                            return;
                        }
                        if let Some(i) = st.ready.pop_front() {
                            st.running += 1;
                            let act = st.actions[i].clone();
                            let implicit_input = match act.borrow() {
                                ActionAnalysisMetadata::SymlinkAction {
                                    input_path,
                                    output,
                                    ..
                                } if !output.is_unresolved_symlink
                                    && st.find_producer(input_path.path_string()).is_some() =>
                                {
                                    Some(input_path.clone())
                                }
                                _ => None,
                            };
                            break (i, act, implicit_input);
                        }
                        if st.running == 0 && st.closed {
                            cv.notify_all();
                            return;
                        }
                        st = cv.wait(st).unwrap();
                    }
                };
                let action: &ActionAnalysisMetadata = act.borrow();
                let listening = reporter.has_action_listeners();
                let info = listening.then(|| Arc::new(action_info_cached(action, opts, &rf_infos)));
                let start_millis = zel_events::now_millis();
                if let Some(i) = &info {
                    reporter.action_started_shared(i);
                }
                let force = action
                    .outputs()
                    .first()
                    .is_some_and(|o| forced.contains(o.exec_path.path_string()));
                let action_span = zel_util::phase_timing::span("exec.action");
                let res = execute_action_with_rewind(
                    action,
                    execroot,
                    fs,
                    cache,
                    reporter,
                    opts,
                    force,
                    implicit_input.as_ref(),
                );
                drop(action_span);
                if let Some(i) = &info {
                    reporter.action_finished_shared(i, &action_result_info(&res, start_millis));
                }
                let mut st = state.lock().unwrap();
                st.running -= 1;
                let ready_before = st.ready.len();
                let (ok, catastrophic, outcome, err) = match res {
                    Ok(o) => {
                        let cat = o.failure.as_ref().is_some_and(|f| f.catastrophic);
                        (o.succeeded(), cat, Some(o), None)
                    }
                    Err(e) => {
                        // An unadorned OS error ("No such file or directory (os error 2)") gives
                        // no hint which action or path failed; say which.
                        let target = action
                            .outputs()
                            .first()
                            .map(|o| o.exec_path.path_string().to_string())
                            .unwrap_or_default();
                        let msg = format!("{} action '{}' failed: {e}", action.mnemonic(), target);
                        (false, true, None, Some(msg))
                    }
                };
                st.results[idx] = outcome;
                st.io_errors[idx] = err;
                st.completion.push(idx);
                st.done_or_dead += 1;
                let mut best_dep: Option<(usize, u64)> = None;
                for &d in &st.deps_ordered[idx] {
                    let df = st.finished_at[d];
                    if best_dep.map(|(_, b)| df > b).unwrap_or(true) {
                        best_dep = Some((d, df));
                    }
                }
                let dep_finish = best_dep.map(|(_, df)| df).unwrap_or(0);
                st.crit_pred[idx] = best_dep.map(|(d, _)| d);
                let dur = st.results[idx]
                    .as_ref()
                    .map(|o| o.wall_time_ms)
                    .unwrap_or(0);
                st.finished_at[idx] = dep_finish + dur;
                if ok {
                    st.states[idx] = ActionState::Succeeded;
                    let dependents = st.dependents[idx].clone();
                    for d in dependents {
                        st.pending_deps[d] -= 1;
                        if st.pending_deps[d] == 0 {
                            st.ready.push_back(d);
                        }
                    }
                } else {
                    st.states[idx] = ActionState::Failed;
                    if catastrophic {
                        st.catastrophic_stop = true;
                        st.stop = true;
                    } else if !keep_going {
                        st.stop = true;
                    }
                }
                // Targeted wakeups. This worker returns to the top of the loop and takes one
                // ready action itself, so only the rest need a waiter. Everything that changes
                // the termination condition (stop, or the last running action finishing while
                // the graph is closed) still wakes every waiter so they can exit.
                if st.stop || st.catastrophic_stop || st.running == 0 {
                    cv.notify_all();
                } else {
                    for _ in 1..(st.ready.len() - ready_before.min(st.ready.len())) {
                        cv.notify_one();
                    }
                }
            });
        }
        let _close = CloseOnDrop {
            state: &state,
            cv: &cv,
        };
        let produced = produce(&submitter);
        // Whatever was held back for the overlap threshold runs now.
        submitter.release();
        produced
    });

    let st = state.into_inner().unwrap();
    let n = st.actions.len();
    let deps = &st.deps;
    let dependents = &st.dependents;
    let cycle =
        if st.states.iter().all(|s| *s != ActionState::NotRun) || st.stop || st.catastrophic_stop {
            None
        } else {
            // Distinguish genuine action-graph cycles from actions left `NotRun` because an
            // upstream dependency failed (potentially multiple hops away under `--keep_going`).
            // On the induced subgraph of `NotRun` actions, peel all zero-in-degree nodes (which
            // removes every DAG chain downstream of a failed action), then peel zero-out-degree
            // nodes so only true cycle members remain.
            let mut alive: Vec<bool> = (0..n)
                .map(|i| st.states[i] == ActionState::NotRun)
                .collect();
            let mut in_deg: Vec<usize> = (0..n)
                .map(|i| {
                    if alive[i] {
                        deps[i].iter().filter(|&&d| alive[d]).count()
                    } else {
                        0
                    }
                })
                .collect();
            let mut q: VecDeque<usize> = (0..n).filter(|&i| alive[i] && in_deg[i] == 0).collect();
            while let Some(u) = q.pop_front() {
                if !alive[u] {
                    continue;
                }
                alive[u] = false;
                for &v in &dependents[u] {
                    if alive[v] {
                        in_deg[v] -= 1;
                        if in_deg[v] == 0 {
                            q.push_back(v);
                        }
                    }
                }
            }
            let mut out_deg: Vec<usize> = (0..n)
                .map(|i| {
                    if alive[i] {
                        dependents[i].iter().filter(|&&v| alive[v]).count()
                    } else {
                        0
                    }
                })
                .collect();
            let mut rq: VecDeque<usize> = (0..n).filter(|&i| alive[i] && out_deg[i] == 0).collect();
            while let Some(u) = rq.pop_front() {
                if !alive[u] {
                    continue;
                }
                alive[u] = false;
                for &d in &deps[u] {
                    if alive[d] {
                        out_deg[d] -= 1;
                        if out_deg[d] == 0 {
                            rq.push_back(d);
                        }
                    }
                }
            }
            let stuck: Vec<usize> = (0..n).filter(|&i| alive[i]).collect();
            if stuck.is_empty() {
                None
            } else {
                Some(
                    stuck
                        .iter()
                        .map(|&i| {
                            st.actions[i]
                                .borrow()
                                .outputs()
                                .first()
                                .map(|o| o.exec_path.path_string().to_string())
                                .unwrap_or_default()
                        })
                        .collect(),
                )
            }
        };
    let mut best_root: Option<(usize, u64)> = None;
    for i in 0..n {
        if st.states[i] != ActionState::NotRun {
            let f = st.finished_at[i];
            if best_root.is_none_or(|(_, b)| f > b) {
                best_root = Some((i, f));
            }
        }
    }
    let critical = best_root.map(|(_, f)| f).unwrap_or(0);
    let mut critical_path = Vec::new();
    let mut cur = best_root.map(|(i, _)| i);
    while let Some(ci) = cur {
        let dur_ms = st.results[ci].as_ref().map(|o| o.wall_time_ms).unwrap_or(0);
        let primary_output = st.actions[ci]
            .borrow()
            .outputs()
            .first()
            .map(|o| o.exec_path.path_string().to_string())
            .unwrap_or_default();
        let progress_message = st.results[ci]
            .as_ref()
            .map(|o| o.progress.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| progress_message(st.actions[ci].borrow()));
        critical_path.push(CriticalPathEntry {
            action_index: ci,
            duration_ms: dur_ms,
            cumulative_ms: st.finished_at[ci],
            primary_output,
            progress_message,
        });
        cur = st.crit_pred[ci];
    }
    let actions_out = (0..n)
        .map(|i| ActionResult {
            state: st.states[i],
            outputs: st.actions[i]
                .borrow()
                .outputs()
                .iter()
                .map(|o| o.exec_path.path_string().to_string())
                .collect(),
            outcome: None,
            io_error: st.io_errors[i].clone(),
            is_spawn: matches!(
                st.actions[i].borrow(),
                ActionAnalysisMetadata::SpawnAction { .. }
            ),
        })
        .collect::<Vec<_>>();
    let mut results = st.results;
    let mut actions_out = actions_out;
    for (i, a) in actions_out.iter_mut().enumerate() {
        a.outcome = results[i].take();
    }
    (
        ScheduleResult {
            actions: actions_out,
            completion_order: st.completion,
            critical_path_ms: critical,
            critical_path,
            cycle,
            materialization_error: None,
        },
        produced,
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use zel_analysis::Artifact;
    use zel_cmdline::Label;
    use zel_vfs::LocalFileSystem;

    fn root(name: &str) -> PathFragment {
        let d = std::env::temp_dir().join(format!("zel-sched-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        PathFragment::create(d.to_str().unwrap())
    }

    fn out(rel: &str) -> Artifact {
        Artifact::derived(
            "k8-fastbuild",
            PathFragment::create(rel.trim_start_matches("bazel-out/k8-fastbuild/bin/")),
            Label::parse_canonical("//pkg:t").unwrap(),
        )
    }

    fn sh(script: &str, inputs: Vec<Artifact>, outputs: Vec<Artifact>) -> ActionAnalysisMetadata {
        ActionAnalysisMetadata::SpawnAction {
            execution_platform: None,
            owner: Label::parse_canonical("//pkg:t").unwrap(),
            mnemonic: "Genrule".into(),
            progress_message: "Executing genrule //pkg:t".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: BTreeMap::new().into(),
            inherited_env: Default::default(),
            unset_env: Default::default(),
            inputs: inputs.into(),
            outputs,
            execution_info: BTreeMap::new().into(),
            tools: Vec::new(),
            unused_inputs_list: None,
            java_compile: None,
            deferred_command_line: None,
            resource_set: Default::default(),
            execute_unconditionally: false,
            owner_is_tool: false,
        }
    }

    fn run(
        actions: &[ActionAnalysisMetadata],
        jobs: usize,
        kg: bool,
        r: &PathFragment,
    ) -> ScheduleResult {
        let refs: Vec<&ActionAnalysisMetadata> = actions.iter().collect();
        execute_actions(
            &refs,
            jobs,
            kg,
            r,
            &LocalFileSystem::default(),
            &CompactPersistentActionCache::new(),
            &Reporter::new(),
            &ExecOptions::default(),
        )
    }

    #[derive(Default)]
    struct PhaseRecorder(std::sync::Mutex<Vec<String>>);

    impl zel_events::ActionListener for PhaseRecorder {
        fn action_started(&self, a: &zel_events::ActionInfo) {
            self.0.lock().unwrap().push(format!("started {}", a.id));
        }
        fn action_phase(&self, id: &str, phase: zel_events::SpawnPhase, strategy: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("{phase:?} {id} [{strategy}]"));
        }
        fn action_finished(&self, a: &zel_events::ActionInfo, _: &zel_events::ActionResultInfo) {
            self.0.lock().unwrap().push(format!("finished {}", a.id));
        }
    }

    #[test]
    fn spawns_report_scheduling_then_running_between_start_and_finish() {
        let r = root("phases");
        let a = sh(
            "echo hi > $1",
            vec![],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/phase.txt")],
        );
        let reporter = Reporter::new();
        let rec = std::sync::Arc::new(PhaseRecorder::default());
        reporter.add_action_listener(rec.clone());
        let refs = vec![&a];
        let res = execute_actions(
            &refs,
            1,
            false,
            &r,
            &LocalFileSystem::default(),
            &CompactPersistentActionCache::new(),
            &reporter,
            &ExecOptions::default(),
        );
        assert!(res.actions[0].outcome.is_some());
        let events = rec.0.lock().unwrap().clone();
        let id = "bazel-out/k8-fastbuild/bin/pkg/phase.txt";
        assert_eq!(
            events,
            vec![
                format!("started {id}"),
                format!("Scheduling {id} []"),
                format!("Running {id} [local]"),
                format!("finished {id}"),
            ]
        );
    }

    #[test]
    fn failure_message_and_missing_outputs() {
        let r = root("fail");
        let a = sh(
            "echo oops >&2; exit 1",
            vec![],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/a.txt")],
        );
        let res = run(&[a], 2, false, &r);
        let o = res.actions[0].outcome.as_ref().unwrap();
        let f = o.failure.as_ref().unwrap();
        assert_eq!(f.exit_code, 1);
        assert!(f.messages[0].contains("Executing genrule //pkg:t failed: (Exit 1): sh failed: error executing Genrule command (from genrule rule target //pkg:t)"), "{:?}", f.messages);
        assert_eq!(o.stderr, b"oops\n");

        let a = sh(
            "true",
            vec![],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/b.txt")],
        );
        let res = run(&[a], 1, false, &r);
        let f = res.actions[0]
            .outcome
            .as_ref()
            .unwrap()
            .failure
            .as_ref()
            .unwrap();
        assert!(
            f.messages[0].contains("output 'pkg/b.txt' was not created"),
            "{:?}",
            f.messages
        );
        assert!(f.messages[1].contains("not all outputs were created or valid"));
    }

    #[test]
    fn dependencies_order_and_dependents_skipped_on_failure() {
        let r = root("deps");
        let a_out = out("bazel-out/k8-fastbuild/bin/pkg/a");
        let b_out = out("bazel-out/k8-fastbuild/bin/pkg/b");
        let c_out = out("bazel-out/k8-fastbuild/bin/pkg/c");
        // b depends on a; listed first to prove ordering is by dependency, not input order.
        let b = sh(
            "cat bazel-out/k8-fastbuild/bin/pkg/a > bazel-out/k8-fastbuild/bin/pkg/b",
            vec![a_out.clone()],
            vec![b_out.clone()],
        );
        let a = sh(
            "echo A > bazel-out/k8-fastbuild/bin/pkg/a",
            vec![],
            vec![a_out.clone()],
        );
        let res = run(&[b, a], 4, false, &r);
        assert_eq!(res.failed(), 0);
        assert_eq!(
            std::fs::read_to_string(format!("{}/bazel-out/k8-fastbuild/bin/pkg/b", r)).unwrap(),
            "A\n"
        );

        // a fails => b (dependent) never runs; independent c runs with keep_going.
        let a = sh("exit 2", vec![], vec![a_out.clone()]);
        let b = sh(
            "echo B > bazel-out/k8-fastbuild/bin/pkg/b",
            vec![a_out],
            vec![b_out],
        );
        let c = sh(
            "echo C > bazel-out/k8-fastbuild/bin/pkg/c",
            vec![],
            vec![c_out],
        );
        let r2 = root("deps2");
        let res = run(&[a, b, c], 1, true, &r2);
        assert_eq!(res.actions[0].state, ActionState::Failed);
        assert_eq!(res.actions[1].state, ActionState::NotRun);
        assert_eq!(res.actions[2].state, ActionState::Succeeded);
        assert_eq!(
            res.output_ok("bazel-out/k8-fastbuild/bin/pkg/b"),
            Some(false)
        );
    }

    #[test]
    fn stop_on_first_failure_without_keep_going_and_parallelism() {
        let r = root("nokg");
        let mk = |n: &str, s: &str| {
            sh(
                s,
                vec![],
                vec![out(&format!("bazel-out/k8-fastbuild/bin/pkg/{n}"))],
            )
        };
        let actions = vec![
            mk("f", "exit 1"),
            mk("g", "echo g > bazel-out/k8-fastbuild/bin/pkg/g"),
        ];
        let res = run(&actions, 1, false, &r);
        assert_eq!(res.actions[0].state, ActionState::Failed);
        assert_eq!(res.actions[1].state, ActionState::NotRun);

        // 4 actions each sleeping 0.4s finish in well under 1.6s with jobs=4.
        let r = root("par");
        let actions: Vec<_> = (0..4)
            .map(|i| {
                mk(
                    &format!("p{i}"),
                    &format!("sleep 0.4; echo x > bazel-out/k8-fastbuild/bin/pkg/p{i}"),
                )
            })
            .collect();
        let t = std::time::Instant::now();
        let res = run(&actions, 4, false, &r);
        assert_eq!(res.failed(), 0);
        assert!(t.elapsed().as_millis() < 1300, "{:?}", t.elapsed());
        let t = std::time::Instant::now();
        let r = root("ser");
        let res = run(&actions, 1, false, &r);
        assert_eq!(res.executed(), 4);
        assert!(t.elapsed().as_millis() >= 1600);
    }

    #[test]
    fn action_cache_skips_second_run_and_detects_tampered_output() {
        let r = root("cache");
        let o = out("bazel-out/k8-fastbuild/bin/pkg/z");
        let act = sh(
            "echo hi > bazel-out/k8-fastbuild/bin/pkg/z",
            vec![],
            vec![o],
        );
        let cache = CompactPersistentActionCache::new();
        let fs = LocalFileSystem::default();
        let rep = Reporter::new();
        let opts = ExecOptions::default();
        let a = [&act];
        let r1 = execute_actions(&a, 1, false, &r, &fs, &cache, &rep, &opts);
        assert_eq!(r1.executed(), 1);
        let r2 = execute_actions(&a, 1, false, &r, &fs, &cache, &rep, &opts);
        assert_eq!(r2.cache_hits(), 1);
        let out_file = format!("{}/bazel-out/k8-fastbuild/bin/pkg/z", r);
        let _ = std::fs::remove_file(&out_file);
        std::fs::write(&out_file, "tampered").unwrap();
        let r3 = execute_actions(&a, 1, false, &r, &fs, &cache, &rep, &opts);
        assert_eq!(r3.executed(), 1);
        assert_eq!(
            std::fs::read_to_string(format!("{}/bazel-out/k8-fastbuild/bin/pkg/z", r)).unwrap(),
            "hi\n"
        );
    }

    #[test]
    fn successive_losses_only_force_current_producers_and_preserve_executed_counts() {
        struct DeleteOnceEach(
            std::path::PathBuf,
            std::sync::Mutex<HashSet<String>>,
            std::sync::atomic::AtomicUsize,
        );
        impl zel_events::ActionListener for DeleteOnceEach {
            fn action_finished(
                &self,
                action: &zel_events::ActionInfo,
                result: &zel_events::ActionResultInfo,
            ) {
                if result.success {
                    for output in &action.outputs {
                        if output.ends_with("/first") && !result.cache_hit {
                            self.2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        if (output.ends_with("/first") || output.ends_with("/second"))
                            && self.1.lock().unwrap().insert(output.clone())
                        {
                            std::fs::remove_file(self.0.join(output)).unwrap();
                        }
                    }
                }
            }
        }
        let r = root("successive-losses");
        let first = out("bazel-out/k8-fastbuild/bin/pkg/first");
        let middle = out("bazel-out/k8-fastbuild/bin/pkg/middle");
        let second = out("bazel-out/k8-fastbuild/bin/pkg/second");
        let actions = [
            sh(
                "echo first > bazel-out/k8-fastbuild/bin/pkg/first",
                vec![],
                vec![first.clone()],
            ),
            sh(
                "cat bazel-out/k8-fastbuild/bin/pkg/first > bazel-out/k8-fastbuild/bin/pkg/middle",
                vec![first],
                vec![middle.clone()],
            ),
            sh(
                "cat bazel-out/k8-fastbuild/bin/pkg/middle > bazel-out/k8-fastbuild/bin/pkg/second",
                vec![middle],
                vec![second.clone()],
            ),
            sh(
                "cat bazel-out/k8-fastbuild/bin/pkg/second > bazel-out/k8-fastbuild/bin/pkg/final",
                vec![second],
                vec![out("bazel-out/k8-fastbuild/bin/pkg/final")],
            ),
        ];
        let reporter = Reporter::new();
        let listener = std::sync::Arc::new(DeleteOnceEach(
            std::path::PathBuf::from(r.path_string()),
            std::sync::Mutex::new(HashSet::new()),
            std::sync::atomic::AtomicUsize::new(0),
        ));
        reporter.add_action_listener(listener.clone());
        let result = execute_actions(
            &actions.iter().collect::<Vec<_>>(),
            1,
            false,
            &r,
            &LocalFileSystem::default(),
            &CompactPersistentActionCache::new(),
            &reporter,
            &ExecOptions {
                rewind_lost_inputs: true,
                experimental_max_repeated_lost_inputs: 2,
                ..Default::default()
            },
        );
        assert_eq!(result.failed(), 0, "{:?}", result.actions);
        assert_eq!(result.executed(), 4);
        assert_eq!(result.cache_hits(), 0);
        assert_eq!(listener.2.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn repeated_lost_input_stops_at_configured_limit() {
        struct LoseEveryOutput {
            path: std::path::PathBuf,
            count: std::sync::atomic::AtomicUsize,
        }
        impl zel_events::ActionListener for LoseEveryOutput {
            fn action_finished(
                &self,
                action: &zel_events::ActionInfo,
                result: &zel_events::ActionResultInfo,
            ) {
                if result.success && action.outputs.iter().any(|o| o.ends_with("/producer")) {
                    self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    std::fs::remove_file(&self.path).unwrap();
                }
            }
        }
        let r = root("lost-limit");
        let intermediate = out("bazel-out/k8-fastbuild/bin/pkg/producer");
        let producer = sh(
            "echo input > bazel-out/k8-fastbuild/bin/pkg/producer",
            vec![],
            vec![intermediate.clone()],
        );
        let consumer = sh(
            "echo ran > bazel-out/k8-fastbuild/bin/pkg/consumer",
            vec![intermediate],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/consumer")],
        );
        let reporter = Reporter::new();
        let listener = std::sync::Arc::new(LoseEveryOutput {
            path: std::path::Path::new(r.path_string())
                .join("bazel-out/k8-fastbuild/bin/pkg/producer"),
            count: std::sync::atomic::AtomicUsize::new(0),
        });
        reporter.add_action_listener(listener.clone());
        let result = execute_actions(
            &[&producer, &consumer],
            2,
            false,
            &r,
            &LocalFileSystem::default(),
            &CompactPersistentActionCache::new(),
            &reporter,
            &ExecOptions {
                rewind_lost_inputs: true,
                experimental_max_repeated_lost_inputs: 2,
                ..Default::default()
            },
        );
        assert_eq!(listener.count.load(std::sync::atomic::Ordering::SeqCst), 3);
        let failure = result.actions[1]
            .outcome
            .as_ref()
            .unwrap()
            .failure
            .as_ref()
            .unwrap();
        assert!(failure
            .messages
            .iter()
            .any(|m| m.contains("exceeded --experimental_max_repeated_lost_inputs (2)")));
        assert!(!std::path::Path::new(r.path_string())
            .join("bazel-out/k8-fastbuild/bin/pkg/consumer")
            .exists());
    }

    #[test]
    fn missing_generated_input_is_rewound_or_fails_when_disabled() {
        struct DeleteOutput {
            path: std::path::PathBuf,
            remaining: std::sync::atomic::AtomicUsize,
        }
        impl zel_events::ActionListener for DeleteOutput {
            fn action_finished(
                &self,
                action: &zel_events::ActionInfo,
                result: &zel_events::ActionResultInfo,
            ) {
                if result.success
                    && action.outputs.iter().any(|o| o.ends_with("/producer"))
                    && self
                        .remaining
                        .try_update(
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                            |n| n.checked_sub(1),
                        )
                        .is_ok()
                {
                    std::fs::remove_file(&self.path).unwrap();
                }
            }
        }
        for rewind in [false, true] {
            let r = root(if rewind { "lost-on" } else { "lost-off" });
            let intermediate = out("bazel-out/k8-fastbuild/bin/pkg/producer");
            let producer = sh(
                "echo input > bazel-out/k8-fastbuild/bin/pkg/producer",
                vec![],
                vec![intermediate.clone()],
            );
            let consumer = sh(
                "echo ran > bazel-out/k8-fastbuild/bin/pkg/consumer",
                vec![intermediate],
                vec![out("bazel-out/k8-fastbuild/bin/pkg/consumer")],
            );
            let reporter = Reporter::new();
            reporter.add_action_listener(std::sync::Arc::new(DeleteOutput {
                path: std::path::Path::new(r.path_string())
                    .join("bazel-out/k8-fastbuild/bin/pkg/producer"),
                remaining: std::sync::atomic::AtomicUsize::new(1),
            }));
            let result = execute_actions(
                &[&producer, &consumer],
                1,
                false,
                &r,
                &LocalFileSystem::default(),
                &CompactPersistentActionCache::new(),
                &reporter,
                &ExecOptions {
                    rewind_lost_inputs: rewind,
                    experimental_max_repeated_lost_inputs: 2,
                    ..Default::default()
                },
            );
            let consumer_path = std::path::Path::new(r.path_string())
                .join("bazel-out/k8-fastbuild/bin/pkg/consumer");
            if rewind {
                assert_eq!(result.failed(), 0);
                assert_eq!(std::fs::read_to_string(consumer_path).unwrap(), "ran\n");
            } else {
                let failure = result.actions[1]
                    .outcome
                    .as_ref()
                    .unwrap()
                    .failure
                    .as_ref()
                    .unwrap();
                assert!(failure.messages[0].contains("Unexpected lost inputs"));
                assert!(!consumer_path.exists());
            }
        }
    }

    #[test]
    fn keep_going_transitive_failure_not_reported_as_cycle() {
        let r = root("kg-trans-fail");
        let a_out = out("bazel-out/k8-fastbuild/bin/smoke_bundle.tar");
        let b_out = out("bazel-out/k8-fastbuild/bin/smoke_build_test_0__deps.out");
        let w_out = out("bazel-out/k8-fastbuild/bin/smoke_build_test.sh");
        let c_out = out("bazel-out/k8-fastbuild/bin/smoke_build_test.sh.runfiles_manifest");
        let d_out = out("bazel-out/k8-fastbuild/bin/independent.txt");

        // Exact `build_test` graph: A (bundle) fails -> B (genrule) skipped -> C (runfiles_manifest) skipped.
        let a = sh("exit 1", vec![], vec![a_out.clone()]);
        let b = sh(
            "touch bazel-out/k8-fastbuild/bin/smoke_build_test_0__deps.out",
            vec![a_out],
            vec![b_out.clone()],
        );
        let w = sh(
            "echo '#!/bin/sh' > bazel-out/k8-fastbuild/bin/smoke_build_test.sh",
            vec![],
            vec![w_out.clone()],
        );
        let c = ActionAnalysisMetadata::FileWriteAction {
            owner: Label::parse_canonical("//:smoke_build_test").unwrap(),
            output: c_out,
            content: b"_main/smoke_build_test.sh bazel-out/k8-fastbuild/bin/smoke_build_test.sh\n"
                .to_vec(),
            is_executable: false,
            inputs: vec![w_out, b_out],
            param_file_spec: None,
        };
        let d = sh(
            "echo ok > bazel-out/k8-fastbuild/bin/independent.txt",
            vec![],
            vec![d_out],
        );

        let res = run(&[a, b, w, c, d], 2, true, &r);
        assert!(
            res.cycle.is_none(),
            "transitive dependents of failed actions must not be reported as a cycle: {:?}",
            res.cycle
        );
        assert_eq!(res.actions[0].state, ActionState::Failed);
        assert_eq!(res.actions[1].state, ActionState::NotRun);
        assert_eq!(res.actions[2].state, ActionState::Succeeded);
        assert_eq!(res.actions[3].state, ActionState::NotRun);
        assert_eq!(res.actions[4].state, ActionState::Succeeded);
    }

    #[test]
    fn keep_going_rewinds_independent_lost_input_without_retrying_failure() {
        struct DeleteOnce(std::path::PathBuf, std::sync::atomic::AtomicBool);
        impl zel_events::ActionListener for DeleteOnce {
            fn action_finished(
                &self,
                action: &zel_events::ActionInfo,
                result: &zel_events::ActionResultInfo,
            ) {
                if result.success
                    && action.outputs.iter().any(|o| o.ends_with("/producer"))
                    && !self.1.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    std::fs::remove_file(&self.0).unwrap();
                }
            }
        }
        let r = root("lost-keep-going");
        let intermediate = out("bazel-out/k8-fastbuild/bin/pkg/producer");
        let producer = sh(
            "echo input > bazel-out/k8-fastbuild/bin/pkg/producer",
            vec![],
            vec![intermediate.clone()],
        );
        let consumer = sh(
            "cat bazel-out/k8-fastbuild/bin/pkg/producer > bazel-out/k8-fastbuild/bin/pkg/consumer",
            vec![intermediate],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/consumer")],
        );
        let failing = sh(
            "echo attempt >> attempts; exit 1",
            vec![],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/failure")],
        );
        let reporter = Reporter::new();
        reporter.add_action_listener(std::sync::Arc::new(DeleteOnce(
            std::path::Path::new(r.path_string()).join("bazel-out/k8-fastbuild/bin/pkg/producer"),
            std::sync::atomic::AtomicBool::new(false),
        )));
        let result = execute_actions(
            &[&failing, &producer, &consumer],
            1,
            true,
            &r,
            &LocalFileSystem::default(),
            &CompactPersistentActionCache::new(),
            &reporter,
            &ExecOptions {
                rewind_lost_inputs: true,
                experimental_max_repeated_lost_inputs: 2,
                ..Default::default()
            },
        );
        assert_eq!(result.actions[0].state, ActionState::Failed);
        assert_eq!(result.actions[2].state, ActionState::Succeeded);
        assert_eq!(
            std::fs::read_to_string(std::path::Path::new(r.path_string()).join("attempts"))
                .unwrap(),
            "attempt\n"
        );
    }

    #[test]
    fn rewinds_a_missing_implicit_symlink_input() {
        struct DeleteOnce(std::path::PathBuf, std::sync::atomic::AtomicBool);
        impl zel_events::ActionListener for DeleteOnce {
            fn action_finished(
                &self,
                action: &zel_events::ActionInfo,
                result: &zel_events::ActionResultInfo,
            ) {
                if result.success
                    && action.outputs.iter().any(|o| o.ends_with("/producer"))
                    && !self.1.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    std::fs::remove_file(&self.0).unwrap();
                }
            }
        }
        let r = root("lost-symlink");
        let intermediate = out("bazel-out/k8-fastbuild/bin/pkg/producer");
        let producer = sh(
            "echo input > bazel-out/k8-fastbuild/bin/pkg/producer",
            vec![],
            vec![intermediate.clone()],
        );
        let link = out("bazel-out/k8-fastbuild/bin/pkg/link");
        let consumer = ActionAnalysisMetadata::SymlinkAction {
            owner: Label::parse_canonical("//pkg:t").unwrap(),
            input_path: intermediate.exec_path.clone().into_fragment(),
            output: link.clone(),
            is_executable: false,
            progress_message: None,
            target_type: zel_analysis::SymlinkTargetType::Unspecified,
        };
        let reporter = Reporter::new();
        reporter.add_action_listener(std::sync::Arc::new(DeleteOnce(
            std::path::Path::new(r.path_string()).join("bazel-out/k8-fastbuild/bin/pkg/producer"),
            std::sync::atomic::AtomicBool::new(false),
        )));
        let result = execute_actions(
            &[&producer, &consumer],
            1,
            false,
            &r,
            &LocalFileSystem::default(),
            &CompactPersistentActionCache::new(),
            &reporter,
            &ExecOptions {
                rewind_lost_inputs: true,
                experimental_max_repeated_lost_inputs: 2,
                ..Default::default()
            },
        );
        assert_eq!(result.failed(), 0, "{:?}", result.actions);
        assert_eq!(
            std::fs::read_to_string(
                std::path::Path::new(r.path_string()).join(link.exec_path.path_string())
            )
            .unwrap(),
            "input\n"
        );
    }

    #[test]
    fn rewinds_a_lost_child_of_a_tree_output() {
        struct DeleteOnce(std::path::PathBuf, std::sync::atomic::AtomicBool);
        impl zel_events::ActionListener for DeleteOnce {
            fn action_finished(
                &self,
                action: &zel_events::ActionInfo,
                result: &zel_events::ActionResultInfo,
            ) {
                if result.success
                    && action.outputs.iter().any(|o| o.ends_with("/tree"))
                    && !self.1.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(
                        self.0.parent().unwrap(),
                        std::fs::Permissions::from_mode(0o755),
                    )
                    .unwrap();
                    std::fs::remove_file(&self.0).unwrap();
                }
            }
        }
        let r = root("lost-tree-child");
        let mut tree = out("bazel-out/k8-fastbuild/bin/pkg/tree");
        tree.is_tree_artifact = true;
        let child = out("bazel-out/k8-fastbuild/bin/pkg/tree/child");
        let producer = sh(
            "echo input > bazel-out/k8-fastbuild/bin/pkg/tree/child",
            vec![],
            vec![tree],
        );
        let consumer = sh(
            "cat bazel-out/k8-fastbuild/bin/pkg/tree/child > bazel-out/k8-fastbuild/bin/pkg/result",
            vec![child],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/result")],
        );
        let reporter = Reporter::new();
        reporter.add_action_listener(std::sync::Arc::new(DeleteOnce(
            std::path::Path::new(r.path_string()).join("bazel-out/k8-fastbuild/bin/pkg/tree/child"),
            std::sync::atomic::AtomicBool::new(false),
        )));
        let result = execute_actions(
            &[&consumer, &producer],
            2,
            false,
            &r,
            &LocalFileSystem::default(),
            &CompactPersistentActionCache::new(),
            &reporter,
            &ExecOptions {
                rewind_lost_inputs: true,
                experimental_max_repeated_lost_inputs: 2,
                ..Default::default()
            },
        );
        assert_eq!(result.failed(), 0, "{:?}", result.actions);
        assert_eq!(
            std::fs::read_to_string(
                std::path::Path::new(r.path_string()).join("bazel-out/k8-fastbuild/bin/pkg/result")
            )
            .unwrap(),
            "input\n"
        );
    }

    #[test]
    fn real_cycle_detected_under_keep_going_without_downstream_bystanders() {
        let r = root("kg-real-cycle");
        let a_out = out("bazel-out/k8-fastbuild/bin/pkg/fail.out");
        let x_out = out("bazel-out/k8-fastbuild/bin/pkg/x.out");
        let y_out = out("bazel-out/k8-fastbuild/bin/pkg/y.out");
        let z_out = out("bazel-out/k8-fastbuild/bin/pkg/z.out");

        // A fails and feeds X, while X <-> Y is a genuine cycle and Z is downstream of Y.
        let a = sh("exit 1", vec![], vec![a_out.clone()]);
        let x = sh(
            "echo x > bazel-out/k8-fastbuild/bin/pkg/x.out",
            vec![a_out, y_out.clone()],
            vec![x_out.clone()],
        );
        let y = sh(
            "echo y > bazel-out/k8-fastbuild/bin/pkg/y.out",
            vec![x_out],
            vec![y_out.clone()],
        );
        let z = sh(
            "echo z > bazel-out/k8-fastbuild/bin/pkg/z.out",
            vec![y_out],
            vec![z_out],
        );

        let res = run(&[a, x, y, z], 2, true, &r);
        let cycle = res.cycle.expect("genuine X <-> Y cycle must be detected");
        assert!(cycle.iter().any(|p| p.ends_with("pkg/x.out")), "{cycle:?}");
        assert!(cycle.iter().any(|p| p.ends_with("pkg/y.out")), "{cycle:?}");
        assert!(
            !cycle.iter().any(|p| p.ends_with("pkg/z.out")),
            "downstream bystander Z should be peeled from cycle report: {cycle:?}"
        );
    }

    /// Targeted wakeups (`notify_one` per newly-ready action) must never strand a ready action
    /// with every worker asleep. Wide fan-out / fan-in layers with more workers than ready
    /// actions at the joins exercise the "finisher takes one, wake the rest" accounting; a
    /// watchdog turns a lost wakeup into a failure instead of a hung test run.
    #[test]
    fn targeted_wakeups_do_not_lose_ready_actions() {
        const WIDTH: usize = 12;
        const LAYERS: usize = 3;
        for round in 0..8 {
            let r = root(&format!("wake{round}"));
            let o = |name: &str| out(&format!("bazel-out/k8-fastbuild/bin/pkg/{name}"));
            let mut actions = Vec::new();
            let mut prev_join: Option<Artifact> = None;
            for layer in 0..LAYERS {
                let mut mids = Vec::new();
                for i in 0..WIDTH {
                    let m = o(&format!("m{layer}_{i}"));
                    let inputs: Vec<Artifact> = prev_join.iter().cloned().collect();
                    actions.push(sh(
                        &format!("echo {i} > bazel-out/k8-fastbuild/bin/pkg/m{layer}_{i}"),
                        inputs,
                        vec![m.clone()],
                    ));
                    mids.push(m);
                }
                let j = o(&format!("j{layer}"));
                actions.push(sh(
                    &format!("echo j > bazel-out/k8-fastbuild/bin/pkg/j{layer}"),
                    mids,
                    vec![j.clone()],
                ));
                prev_join = Some(j);
            }
            let n = actions.len();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let res = run(&actions, 16, false, &r);
                let _ = tx.send((res.failed(), res.executed()));
            });
            let (failed, executed) = rx
                .recv_timeout(std::time::Duration::from_secs(60))
                .expect("scheduler hung: lost wakeup");
            assert_eq!((failed, executed), (0, n));
        }
    }

    fn stream(
        r: &PathFragment,
        jobs: usize,
        kg: bool,
        produce: impl FnOnce(&ActionSubmitter<'_, std::sync::Arc<ActionAnalysisMetadata>>),
    ) -> ScheduleResult {
        execute_actions_streaming(
            jobs,
            kg,
            r,
            &LocalFileSystem::default(),
            &CompactPersistentActionCache::new(),
            &Reporter::new(),
            &ExecOptions::default(),
            produce,
        )
        .0
    }

    fn exists_within(path: &std::path::Path, secs: u64) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        while std::time::Instant::now() < deadline {
            if path.exists() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        path.exists()
    }

    #[test]
    fn streaming_runs_actions_while_the_producer_is_still_running() {
        let r = root("stream-overlap");
        let a_out = out("bazel-out/k8-fastbuild/bin/pkg/a.out");
        let b_out = out("bazel-out/k8-fastbuild/bin/pkg/b.out");
        let a = sh(
            "echo a > bazel-out/k8-fastbuild/bin/pkg/a.out",
            vec![],
            vec![a_out.clone()],
        );
        let b = sh(
            "cat bazel-out/k8-fastbuild/bin/pkg/a.out > bazel-out/k8-fastbuild/bin/pkg/b.out",
            vec![a_out],
            vec![b_out],
        );
        let a_path =
            std::path::Path::new(r.path_string()).join("bazel-out/k8-fastbuild/bin/pkg/a.out");
        let res = stream(&r, 2, false, |sub| {
            sub.release();
            sub.submit(vec![std::sync::Arc::new(a)]);
            // The producer is "still analyzing": `a` must already run.
            assert!(
                exists_within(&a_path, 20),
                "a did not start during production"
            );
            // A consumer of an already-finished producer is ready immediately.
            sub.submit(vec![std::sync::Arc::new(b)]);
        });
        assert_eq!(res.actions.len(), 2);
        assert!(res
            .actions
            .iter()
            .all(|a| a.state == ActionState::Succeeded));
        assert!(res.cycle.is_none());
    }

    #[test]
    fn streaming_stop_leaves_later_submissions_unrun() {
        let r = root("stream-stop");
        let a = sh(
            "echo a > bazel-out/k8-fastbuild/bin/pkg/s.out",
            vec![],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/s.out")],
        );
        let path =
            std::path::Path::new(r.path_string()).join("bazel-out/k8-fastbuild/bin/pkg/s.out");
        let res = stream(&r, 2, false, |sub| {
            sub.release();
            sub.stop();
            assert!(sub.stopped());
            sub.submit(vec![std::sync::Arc::new(a)]);
        });
        assert_eq!(res.actions[0].state, ActionState::NotRun);
        assert!(!path.exists());
        assert!(res.cycle.is_none(), "{:?}", res.cycle);
    }

    #[test]
    fn streaming_holds_actions_until_released() {
        let r = root("stream-hold");
        let a = sh(
            "echo a > bazel-out/k8-fastbuild/bin/pkg/h.out",
            vec![],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/h.out")],
        );
        let path =
            std::path::Path::new(r.path_string()).join("bazel-out/k8-fastbuild/bin/pkg/h.out");
        let res = stream(&r, 2, false, |sub| {
            sub.submit(vec![std::sync::Arc::new(a)]);
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(!path.exists(), "held action ran before release");
            sub.release();
            assert!(exists_within(&path, 20));
        });
        assert_eq!(res.actions[0].state, ActionState::Succeeded);
    }

    #[test]
    fn streaming_producer_panic_does_not_deadlock_the_workers() {
        let r = root("stream-panic");
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            stream(&r, 2, false, |_sub| panic!("analysis blew up"))
        }));
        assert!(caught.is_err());
    }

    #[test]
    fn streaming_submissions_keep_their_order_across_release() {
        let r = root("stream-order");
        let a_out = out("bazel-out/k8-fastbuild/bin/pkg/o1.out");
        let a = sh(
            "sleep 0.2; echo a > bazel-out/k8-fastbuild/bin/pkg/o1.out",
            vec![],
            vec![a_out.clone()],
        );
        let b = sh(
            "cat bazel-out/k8-fastbuild/bin/pkg/o1.out > bazel-out/k8-fastbuild/bin/pkg/o2.out",
            vec![a_out],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/o2.out")],
        );
        let res = stream(&r, 2, false, |sub| {
            sub.submit(vec![std::sync::Arc::new(a)]);
            std::thread::scope(|s| {
                s.spawn(|| sub.release());
                s.spawn(|| sub.submit(vec![std::sync::Arc::new(b)]));
            });
        });
        assert!(res
            .actions
            .iter()
            .all(|a| a.state == ActionState::Succeeded));
    }

    #[test]
    fn streaming_flushes_held_actions_when_the_producer_finishes() {
        let r = root("stream-flush");
        let a = sh(
            "echo a > bazel-out/k8-fastbuild/bin/pkg/f.out",
            vec![],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/f.out")],
        );
        let res = stream(&r, 1, false, |sub| sub.submit(vec![std::sync::Arc::new(a)]));
        assert_eq!(res.actions[0].state, ActionState::Succeeded);
    }

    #[test]
    fn streaming_consumer_of_a_failed_producer_never_runs() {
        let r = root("stream-fail");
        let a_out = out("bazel-out/k8-fastbuild/bin/pkg/bad.out");
        let a = sh("exit 1", vec![], vec![a_out.clone()]);
        let b = sh(
            "echo b > bazel-out/k8-fastbuild/bin/pkg/dep.out",
            vec![a_out],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/dep.out")],
        );
        let res = stream(&r, 2, true, |sub| {
            sub.release();
            sub.submit(vec![std::sync::Arc::new(a)]);
            std::thread::sleep(std::time::Duration::from_millis(500));
            sub.submit(vec![std::sync::Arc::new(b)]);
        });
        assert_eq!(res.actions[0].state, ActionState::Failed);
        assert_eq!(res.actions[1].state, ActionState::NotRun);
        assert!(res.cycle.is_none(), "{:?}", res.cycle);
    }

    #[test]
    fn spawn_infos_carry_the_runfiles_trees_of_their_tools() {
        let tool = out("bazel-out/k8-fastbuild/bin/pkg/tool");
        let tool_path = tool.exec_path.path_string().to_string();
        let mut a = sh(
            "true",
            Vec::new(),
            vec![out("bazel-out/k8-fastbuild/bin/pkg/o")],
        );
        if let ActionAnalysisMetadata::SpawnAction { tools, .. } = &mut a {
            tools.push(tool);
        }
        let opts = ExecOptions::default();
        opts.tool_runfiles.insert(
            tool_path.clone(),
            crate::ToolRunfilesSpec {
                workspace_name: "_main".into(),
                enable_runfiles: true,
                unresolved_symlink_paths: ["pkg/f".to_string()].into(),
                entries: BTreeMap::from([
                    ("_main/pkg/f".to_string(), "pkg/f".to_string()),
                    ("_main/pkg/empty".to_string(), String::new()),
                ]),
                ..Default::default()
            },
        );
        let info = action_info(&a, &opts);
        assert_eq!(info.runfiles_trees.len(), 1);
        let t = &*info.runfiles_trees[0];
        assert_eq!(t.path, format!("{tool_path}.runfiles"));
        assert_eq!(t.workspace, "_main");
        assert_eq!(t.entries.len(), 2);
        assert!(info.unresolved_symlinks.contains("pkg/f"));
        assert!(action_info(&a, &ExecOptions::default())
            .runfiles_trees
            .is_empty());
    }

    #[test]
    fn spawn_infos_list_their_unresolved_symlink_inputs() {
        let mut link = out("bazel-out/k8-fastbuild/bin/pkg/link");
        link.is_unresolved_symlink = true;
        let file = out("bazel-out/k8-fastbuild/bin/pkg/file");
        let a = sh(
            "true",
            vec![link, file],
            vec![out("bazel-out/k8-fastbuild/bin/pkg/o")],
        );
        let info = action_info(&a, &ExecOptions::default());
        assert_eq!(
            info.unresolved_symlinks.iter().collect::<Vec<_>>(),
            ["bazel-out/k8-fastbuild/bin/pkg/link"]
        );
    }

    #[test]
    fn symlink_actions_expose_their_paths_and_bazel_mnemonic() {
        let link = |target_type| ActionAnalysisMetadata::SymlinkAction {
            owner: Label::parse_canonical("//pkg:t").unwrap(),
            input_path: zel_vfs::PathFragment::create("pkg/in"),
            output: out("bazel-out/k8-fastbuild/bin/pkg/link"),
            is_executable: false,
            progress_message: None,
            target_type,
        };
        let plain = action_info(
            &link(zel_analysis::SymlinkTargetType::File),
            &ExecOptions::default(),
        );
        assert_eq!(plain.mnemonic, "Symlink");
        assert_eq!(
            plain.symlink,
            Some((
                "pkg/in".to_string(),
                "bazel-out/k8-fastbuild/bin/pkg/link".to_string()
            ))
        );
        let exe = action_info(
            &link(zel_analysis::SymlinkTargetType::Executable),
            &ExecOptions::default(),
        );
        assert_eq!(exe.mnemonic, "ExecutableSymlink");
    }
}

/// Plain-data view of an action for [`zel_events::ActionListener`]s.
#[cfg(test)]
fn action_info(a: &ActionAnalysisMetadata, opts: &ExecOptions) -> zel_events::ActionInfo {
    action_info_cached(a, opts, &RunfilesInfoCache::default())
}

type RunfilesEntry = (
    Arc<zel_events::RunfilesTreeInfo>,
    Arc<std::collections::BTreeSet<String>>,
);

/// Per-run memo of each tool's [`zel_events::RunfilesTreeInfo`], so the (possibly huge) entry list
/// is built once and shared by every action that uses the tool. `SharedMap::get` deep-clones the
/// whole spec, so a hit also avoids that. Only tools with a logged tree are memoized; a spec is
/// registered before the actions that use it are submitted.
#[derive(Default)]
struct RunfilesInfoCache(Mutex<(u64, HashMap<String, RunfilesEntry>)>);

impl RunfilesInfoCache {
    fn get(&self, tool: &str, opts: &ExecOptions) -> Option<RunfilesEntry> {
        // Skymeld re-registers specs for later roots; drop the memo whenever the map changed.
        let generation = opts.tool_runfiles.generation();
        {
            let mut memo = self.0.lock().unwrap();
            if memo.0 != generation {
                *memo = (generation, HashMap::new());
            }
            if let Some(hit) = memo.1.get(tool) {
                return Some(hit.clone());
            }
        }
        // With `--nobuild_runfile_links` only a minimal directory exists, so no tree to log.
        let spec = opts.tool_runfiles.get(tool).filter(|s| s.enable_runfiles)?;
        let tree = Arc::new(zel_events::RunfilesTreeInfo {
            path: format!("{tool}.runfiles"),
            workspace: spec.workspace_name.clone(),
            entries: spec
                .entries
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        });
        let entry = (tree, Arc::new(spec.unresolved_symlink_paths));
        let mut memo = self.0.lock().unwrap();
        // Only memoize if no registration raced with the build of this tree.
        if memo.0 == generation {
            memo.1.insert(tool.to_string(), entry.clone());
        }
        Some(entry)
    }
}

/// The progress message `action_info` reports for `a`, without building the rest of the info.
fn progress_message(a: &ActionAnalysisMetadata) -> String {
    match a {
        ActionAnalysisMetadata::SpawnAction {
            progress_message, ..
        } if !progress_message.is_empty() => progress_message.clone(),
        _ => format!("{} {}", a.mnemonic(), a.owner().canonical_form()),
    }
}

fn action_info_cached(
    a: &ActionAnalysisMetadata,
    opts: &ExecOptions,
    rf: &RunfilesInfoCache,
) -> zel_events::ActionInfo {
    let action_inputs = a.inputs();
    let outputs: Vec<String> = a
        .outputs()
        .iter()
        .map(|o| o.exec_path.path_string().to_string())
        .collect();
    let mut info = zel_events::ActionInfo {
        id: outputs.first().cloned().unwrap_or_default(),
        owner: a.owner().canonical_form(),
        mnemonic: a.mnemonic().to_string(),
        inputs: action_inputs
            .iter()
            .map(|i| (i.exec_path.path_string().to_string(), i.is_source))
            .collect(),
        outputs,
        unresolved_symlinks: action_inputs
            .iter()
            .filter(|i| i.is_unresolved_symlink)
            .map(|i| i.exec_path.path_string().to_string())
            .collect(),
        ..Default::default()
    };
    if let ActionAnalysisMetadata::SpawnAction {
        argv,
        env,
        progress_message,
        execution_info,
        tools,
        ..
    } = a
    {
        info.is_spawn = true;
        info.argv = argv.clone();
        info.env = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        info.progress_message = progress_message.clone();
        info.execution_info = (**execution_info).clone();
        info.tool_inputs = tools
            .iter()
            .map(|t| t.exec_path.path_string().to_string())
            .collect();
        // `Spawn.getRunfilesSupplier`: the `.runfiles` tree of every tool that has one.
        for t in tools {
            if let Some((tree, links)) = rf.get(t.exec_path.path_string(), opts) {
                // Unresolved symlinks that are only runfiles targets are logged as links too.
                info.unresolved_symlinks.extend(links.iter().cloned());
                info.runfiles_trees.push(tree);
            }
        }
    }
    if let ActionAnalysisMetadata::SymlinkAction {
        input_path, output, ..
    } = a
    {
        info.symlink = Some((
            input_path.path_string().to_string(),
            output.exec_path.path_string().to_string(),
        ));
    }
    if info.progress_message.is_empty() {
        info.progress_message = format!("{} {}", info.mnemonic, info.owner);
    }
    info
}

fn action_result_info(
    res: &std::io::Result<ActionExecutionOutcome>,
    start_millis: i64,
) -> zel_events::ActionResultInfo {
    match res {
        Ok(o) => zel_events::ActionResultInfo {
            cache_hit: o.cache_hit,
            success: o.succeeded(),
            exit_code: o.exit_code,
            runner: o.runner.clone(),
            wall_time_ms: o.wall_time_ms,
            start_millis,
            stdout: o.stdout.clone(),
            stderr: o.stderr.clone(),
            error: None,
            spawn_status: o.spawn_status,
            spawn_digest: o.spawn_digest.clone(),
            executor_hostname: o.executor_hostname.clone(),
        },
        Err(e) => zel_events::ActionResultInfo {
            success: false,
            exit_code: 1,
            start_millis,
            error: Some(e.to_string()),
            ..Default::default()
        },
    }
}
