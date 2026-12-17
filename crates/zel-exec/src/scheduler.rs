//! Parallel, dependency-aware action scheduler (`--jobs`, `--keep_going`), mirroring the
//! behaviour of Bazel's `SkyframeActionExecutor` for a fixed, already-analyzed action graph.

use crate::{
    execute_action_with_rewind, ActionExecutionOutcome, CompactPersistentActionCache, ExecOptions,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Condvar, Mutex};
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

struct State {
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
                if let Err(error) = remote.materialize_with_lost(
                    &ready_paths,
                    std::path::Path::new(execroot.path_string()),
                ) {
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
    // Deduplicate shared actions (same first output).
    let mut seen = HashSet::new();
    let mut uniq: Vec<&ActionAnalysisMetadata> = Vec::new();
    for a in actions {
        let key = a
            .outputs()
            .first()
            .map(|o| o.exec_path.path_string().to_string())
            .unwrap_or_else(|| a.action_key());
        if seen.insert(key) {
            uniq.push(a);
        }
    }
    let n = uniq.len();
    let mut producer: HashMap<String, usize> = HashMap::new();
    let mut tree_producers = Vec::new();
    for (i, a) in uniq.iter().enumerate() {
        for o in a.outputs() {
            let path = o.exec_path.path_string().to_string();
            if o.is_tree_artifact {
                tree_producers.push((path.clone(), i));
            }
            producer.insert(path, i);
        }
    }
    let find_producer = |path: &str| {
        producer.get(path).copied().or_else(|| {
            tree_producers
                .iter()
                .filter(|(root, _)| path.starts_with(&format!("{root}/")))
                .max_by_key(|(root, _)| root.len())
                .map(|(_, index)| *index)
        })
    };
    let mut deps_ordered: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut deps: Vec<HashSet<usize>> = vec![HashSet::new(); n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, a) in uniq.iter().enumerate() {
        for inp in a.inputs() {
            if let Some(p) = find_producer(inp.exec_path.path_string()) {
                if deps[i].insert(p) {
                    deps_ordered[i].push(p);
                    dependents[p].push(i);
                }
            }
        }
        // Symlink actions implicitly depend on the producer of their target.
        if let ActionAnalysisMetadata::SymlinkAction { input_path, .. } = a {
            if let Some(p) = find_producer(input_path.path_string()) {
                if deps[i].insert(p) {
                    deps_ordered[i].push(p);
                    dependents[p].push(i);
                }
            }
        }
    }
    let pending: Vec<usize> = deps.iter().map(|d| d.len()).collect();
    let ready: VecDeque<usize> = (0..n)
        .filter(|&i| pending[i] == 0 && !retained_failures.contains_key(&i))
        .collect();
    let state = Mutex::new(State {
        ready,
        pending_deps: pending,
        states: (0..n)
            .map(|i| {
                if retained_failures.contains_key(&i) {
                    ActionState::Failed
                } else {
                    ActionState::NotRun
                }
            })
            .collect(),
        results: (0..n)
            .map(|i| {
                retained_failures
                    .get(&i)
                    .and_then(|(outcome, _)| outcome.clone())
            })
            .collect(),
        io_errors: (0..n)
            .map(|i| {
                retained_failures
                    .get(&i)
                    .and_then(|(_, error)| error.clone())
            })
            .collect(),
        finished_at: vec![0; n],
        crit_pred: vec![None; n],
        running: 0,
        stop: false,
        catastrophic_stop: false,
        completion: (0..n)
            .filter(|i| retained_failures.contains_key(i))
            .collect(),
        done_or_dead: retained_failures.len(),
    });
    let cv = Condvar::new();
    let workers = jobs.max(1).min(n.max(1));

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let idx = {
                    let mut st = state.lock().unwrap();
                    loop {
                        if st.catastrophic_stop || (st.stop && !keep_going) {
                            // No new actions; wake others.
                            cv.notify_all();
                            return;
                        }
                        if let Some(i) = st.ready.pop_front() {
                            st.running += 1;
                            break i;
                        }
                        if st.running == 0 {
                            cv.notify_all();
                            return;
                        }
                        st = cv.wait(st).unwrap();
                    }
                };
                let listening = reporter.has_action_listeners();
                let info = listening.then(|| action_info(uniq[idx]));
                let start_millis = zel_events::now_millis();
                if let Some(i) = &info {
                    reporter.action_started(i);
                }
                let force = uniq[idx]
                    .outputs()
                    .first()
                    .is_some_and(|o| forced.contains(o.exec_path.path_string()));
                let implicit_input = match uniq[idx] {
                    ActionAnalysisMetadata::SymlinkAction {
                        input_path, output, ..
                    } if !output.is_unresolved_symlink
                        && find_producer(input_path.path_string()).is_some() =>
                    {
                        Some(input_path)
                    }
                    _ => None,
                };
                let res = execute_action_with_rewind(
                    uniq[idx],
                    execroot,
                    fs,
                    cache,
                    reporter,
                    opts,
                    force,
                    implicit_input,
                );
                if let Some(i) = &info {
                    reporter.action_finished(i, &action_result_info(&res, start_millis));
                }
                let mut st = state.lock().unwrap();
                st.running -= 1;
                let (ok, catastrophic, outcome, err) = match res {
                    Ok(o) => {
                        let cat = o.failure.as_ref().is_some_and(|f| f.catastrophic);
                        (o.succeeded(), cat, Some(o), None)
                    }
                    Err(e) => {
                        // An unadorned OS error ("No such file or directory (os error 2)") gives
                        // no hint which action or path failed; say which.
                        let target = uniq[idx]
                            .outputs()
                            .first()
                            .map(|o| o.exec_path.path_string().to_string())
                            .unwrap_or_default();
                        let msg =
                            format!("{} action '{}' failed: {e}", uniq[idx].mnemonic(), target);
                        (false, true, None, Some(msg))
                    }
                };
                st.results[idx] = outcome;
                st.io_errors[idx] = err;
                st.completion.push(idx);
                st.done_or_dead += 1;
                let mut best_dep: Option<(usize, u64)> = None;
                for &d in &deps_ordered[idx] {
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
                    for &d in &dependents[idx] {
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
                cv.notify_all();
            });
        }
    });

    let st = state.into_inner().unwrap();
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
                            uniq[i]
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
        let primary_output = uniq[ci]
            .outputs()
            .first()
            .map(|o| o.exec_path.path_string().to_string())
            .unwrap_or_default();
        let progress_message = st.results[ci]
            .as_ref()
            .map(|o| o.progress.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| action_info(uniq[ci]).progress_message);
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
            outputs: uniq[i]
                .outputs()
                .iter()
                .map(|o| o.exec_path.path_string().to_string())
                .collect(),
            outcome: None,
            io_error: st.io_errors[i].clone(),
            is_spawn: matches!(uniq[i], ActionAnalysisMetadata::SpawnAction { .. }),
        })
        .collect::<Vec<_>>();
    let mut results = st.results;
    let mut actions_out = actions_out;
    for (i, a) in actions_out.iter_mut().enumerate() {
        a.outcome = results[i].take();
    }
    ScheduleResult {
        actions: actions_out,
        completion_order: st.completion,
        critical_path_ms: critical,
        critical_path,
        cycle,
        materialization_error: None,
    }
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
            owner: Label::parse_canonical("//pkg:t").unwrap(),
            mnemonic: "Genrule".into(),
            progress_message: "Executing genrule //pkg:t".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
            inherited_env: Default::default(),
            unset_env: Default::default(),
            inputs,
            outputs,
            execution_info: BTreeMap::new(),
            tools: Vec::new(),
            unused_inputs_list: None,
            java_compile: None,
            deferred_command_line: None,
            resource_set: Default::default(),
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
            vec![a_out.clone()],
            vec![b_out.clone()],
        );
        let c = sh(
            "echo C > bazel-out/k8-fastbuild/bin/pkg/c",
            vec![],
            vec![c_out.clone()],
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
                        .fetch_update(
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
            input_path: intermediate.exec_path.clone(),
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
}

/// Plain-data view of an action for [`zel_events::ActionListener`]s.
fn action_info(a: &ActionAnalysisMetadata) -> zel_events::ActionInfo {
    let outputs: Vec<String> = a
        .outputs()
        .iter()
        .map(|o| o.exec_path.path_string().to_string())
        .collect();
    let mut info = zel_events::ActionInfo {
        id: outputs.first().cloned().unwrap_or_default(),
        owner: a.owner().canonical_form(),
        mnemonic: a.mnemonic().to_string(),
        inputs: a
            .inputs()
            .iter()
            .map(|i| (i.exec_path.path_string().to_string(), i.is_source))
            .collect(),
        outputs,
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
        info.execution_info = execution_info.clone();
        info.tool_inputs = tools
            .iter()
            .map(|t| t.exec_path.path_string().to_string())
            .collect();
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
