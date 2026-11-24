//! Parallel, dependency-aware action scheduler (`--jobs`, `--keep_going`), mirroring the
//! behaviour of Bazel's `SkyframeActionExecutor` for a fixed, already-analyzed action graph.

use crate::{
    execute_action_with, ActionExecutionOutcome, CompactPersistentActionCache, ExecOptions,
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
    for (i, a) in uniq.iter().enumerate() {
        for o in a.outputs() {
            producer.insert(o.exec_path.path_string().to_string(), i);
        }
    }
    let mut deps_ordered: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut deps: Vec<HashSet<usize>> = vec![HashSet::new(); n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, a) in uniq.iter().enumerate() {
        for inp in a.inputs() {
            if let Some(&p) = producer.get(inp.exec_path.path_string()) {
                if deps[i].insert(p) {
                    deps_ordered[i].push(p);
                    dependents[p].push(i);
                }
            }
        }
        // Symlink actions implicitly depend on the producer of their target.
        if let ActionAnalysisMetadata::SymlinkAction { input_path, .. } = a {
            if let Some(&p) = producer.get(input_path.path_string()) {
                if deps[i].insert(p) {
                    deps_ordered[i].push(p);
                    dependents[p].push(i);
                }
            }
        }
    }
    let pending: Vec<usize> = deps.iter().map(|d| d.len()).collect();
    let ready: VecDeque<usize> = (0..n).filter(|&i| pending[i] == 0).collect();
    let state = Mutex::new(State {
        ready,
        pending_deps: pending,
        states: vec![ActionState::NotRun; n],
        results: (0..n).map(|_| None).collect(),
        io_errors: vec![None; n],
        finished_at: vec![0; n],
        crit_pred: vec![None; n],
        running: 0,
        stop: false,
        catastrophic_stop: false,
        completion: Vec::new(),
        done_or_dead: 0,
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
                let res = execute_action_with(uniq[idx], execroot, fs, cache, reporter, opts);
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
                    Err(e) => (false, true, None, Some(e.to_string())),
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
    fn missing_generated_input_never_runs_consumer() {
        struct DeleteOutput {
            path: std::path::PathBuf,
        }
        impl zel_events::ActionListener for DeleteOutput {
            fn action_finished(
                &self,
                action: &zel_events::ActionInfo,
                result: &zel_events::ActionResultInfo,
            ) {
                if result.success && action.outputs.iter().any(|o| o.ends_with("/producer")) {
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
                    ..Default::default()
                },
            );
            let failure = result.actions[1]
                .outcome
                .as_ref()
                .unwrap()
                .failure
                .as_ref()
                .unwrap();
            assert!(failure.messages[0].contains("Unexpected lost inputs"));
            assert!(!std::path::Path::new(r.path_string())
                .join("bazel-out/k8-fastbuild/bin/pkg/consumer")
                .exists());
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
