//! Engine-level tests: versioned nodes, dirty/rebuild, change pruning, restarts, errors,
//! cycles, parallelism.

use crate::cycles::CyclesReporter;
use crate::engine::*;
use crate::{SkyFunction, SkyFunctionError, SkyFunctionName, SkyKey, SkyValue};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const T: SkyFunctionName = SkyFunctionName("TEST");

fn key(s: &str) -> SkyKey {
    SkyKey::Custom {
        function_name: T,
        argument: s.to_string(),
    }
}

fn name_of(k: &SkyKey) -> String {
    match k {
        SkyKey::Custom { argument, .. } => argument.clone(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Num(i64);

impl SkyValue for Num {
    fn eq_value(&self, other: &dyn SkyValue) -> bool {
        crate::sky_eq(self, other)
    }
}

#[derive(Clone, Debug)]
enum Def {
    Leaf(i64),
    /// Sum of the named deps, requested in one batch.
    Sum(Vec<&'static str>),
    /// Requests deps one by one (forces restarts).
    SeqSum(Vec<&'static str>),
    /// value % 2 of the dep.
    Parity(&'static str),
    Fail(&'static str),
    TransientFail(&'static str),
    /// Sum of deps with failures replaced by -1.
    Tolerant(Vec<&'static str>),
    Panic,
    /// Chooses deps depending on the first dep's value: if > 0 uses `then`, else `other`.
    Branch(&'static str, &'static str, &'static str),
}

struct World {
    defs: Mutex<HashMap<&'static str, Def>>,
    calls: Mutex<Vec<String>>,
    transient_fail_count: AtomicUsize,
}

impl World {
    fn new(defs: Vec<(&'static str, Def)>) -> Arc<World> {
        Arc::new(World {
            defs: Mutex::new(defs.into_iter().collect()),
            calls: Mutex::new(vec![]),
            transient_fail_count: AtomicUsize::new(0),
        })
    }
    fn set(&self, k: &'static str, d: Def) {
        self.defs.lock().unwrap().insert(k, d);
    }
    fn calls_for(&self, k: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == k)
            .count()
    }
    fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }
}

struct TestFn(Arc<World>);

fn num(v: Option<Arc<dyn SkyValue>>) -> i64 {
    v.unwrap().downcast_ref::<Num>().unwrap().0
}

impl SkyFunction for TestFn {
    fn compute(
        &self,
        k: &SkyKey,
        env: &mut Environment<'_>,
    ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
        let name = name_of(k);
        self.0.calls.lock().unwrap().push(name.clone());
        let def = self
            .0
            .defs
            .lock()
            .unwrap()
            .get(name.as_str())
            .cloned()
            .unwrap_or_else(|| panic!("no def {name}"));
        let val = match def {
            Def::Leaf(v) => v,
            Def::Sum(deps) => {
                let keys: Vec<SkyKey> = deps.iter().map(|d| key(d)).collect();
                let vals = env.get_values(&keys);
                if env.values_missing() {
                    return Ok(None);
                }
                vals.into_iter().map(num_opt).sum()
            }
            Def::SeqSum(deps) => {
                let mut sum = 0;
                for d in deps {
                    match env.get_value(&key(d)) {
                        Some(v) => sum += num(Some(v)),
                        None => return Ok(None),
                    }
                }
                sum
            }
            Def::Parity(d) => {
                let Some(v) = env.get_value(&key(d)) else {
                    return Ok(None);
                };
                num(Some(v)) % 2
            }
            Def::Fail(m) => return Err(SkyFunctionError::persistent(m)),
            Def::TransientFail(m) => {
                self.0.transient_fail_count.fetch_add(1, Ordering::SeqCst);
                return Err(SkyFunctionError::transient(m));
            }
            Def::Tolerant(deps) => {
                let mut sum = 0;
                let mut missing = false;
                for d in deps {
                    match env.get_value_or_error(&key(d)) {
                        Ok(Some(v)) => sum += num(Some(v)),
                        Ok(None) => missing = true,
                        Err(_) => sum -= 1,
                    }
                }
                if missing {
                    return Ok(None);
                }
                sum
            }
            Def::Panic => panic!("kaboom"),
            Def::Branch(cond, then, other) => {
                let Some(c) = env.get_value(&key(cond)) else {
                    return Ok(None);
                };
                let pick = if num(Some(c)) > 0 { then } else { other };
                let Some(v) = env.get_value(&key(pick)) else {
                    return Ok(None);
                };
                num(Some(v))
            }
        };
        Ok(Some(Arc::new(Num(val))))
    }
}

fn num_opt(v: Option<Arc<dyn SkyValue>>) -> i64 {
    num(v)
}

fn evaluator(w: &Arc<World>) -> InMemoryMemoizingEvaluator {
    let mut e = InMemoryMemoizingEvaluator::new();
    e.register_function(T, Arc::new(TestFn(Arc::clone(w))));
    e
}

fn val(r: &EvaluationResult, k: &str) -> i64 {
    r.get::<Num>(&key(k))
        .unwrap_or_else(|| panic!("no value for {k}: {:?}", r.errors))
        .0
}

fn names(keys: &[SkyKey]) -> Vec<String> {
    let mut v: Vec<String> = keys.iter().map(name_of).collect();
    v.sort();
    v
}

#[test]
fn change_log_accumulates_until_reset() {
    let w = World::new(vec![
        ("leaf", Def::Leaf(1)),
        ("top", Def::Sum(vec!["leaf"])),
    ]);
    let e = evaluator(&w);
    e.evaluate(&[key("top")]);
    assert_eq!(e.change_log().changed.len(), 2);
    e.reset_change_log();
    assert_eq!(e.change_log(), ChangeLog::default());
    w.set("leaf", Def::Leaf(2));
    e.invalidate(&[key("leaf")]);
    e.evaluate(&[key("top")]);
    e.evaluate(&[key("top")]);
    assert_eq!(e.change_log().changed.len(), 2);
}

#[test]
fn focus_keeps_working_set_and_frontier_and_sweeps_the_rest() {
    let w = World::new(vec![
        ("active", Def::Leaf(1)),
        ("lib", Def::Leaf(10)),
        ("lib_dep", Def::Leaf(100)),
        ("libtop", Def::Sum(vec!["lib_dep"])),
        ("mid", Def::Sum(vec!["active", "libtop"])),
        ("top", Def::Sum(vec!["mid"])),
        ("unrelated", Def::Sum(vec!["lib"])),
    ]);
    let e = evaluator(&w);
    e.evaluate(&[key("top"), key("unrelated")]);
    let r = e.focus(|k| *k == key("active"));
    assert_eq!(r.working_set, vec![key("active"), key("mid"), key("top")]);
    assert_eq!(r.frontier, vec![key("libtop")]);
    assert_eq!(r.removed, 3); // lib, lib_dep, unrelated
    assert!(!e.contains(&key("lib_dep")));
    assert!(!e.contains(&key("unrelated")));
    assert!(e.direct_deps(&key("libtop")).is_empty());
    // The focused graph still builds incrementally: change the active leaf.
    w.set("active", Def::Leaf(5));
    e.invalidate(&[key("active")]);
    let again = e.evaluate(&[key("top")]);
    assert!(again.stats.evaluated.contains(&key("mid")));
    assert!(!again.stats.evaluated.contains(&key("libtop")));
    assert_eq!(again.get::<Num>(&key("top")).map(|v| v.0), Some(5 + 100));
}

#[test]
fn evaluation_changes_distinguish_origins_dependencies_and_pruned_values() {
    let w = World::new(vec![
        ("leaf", Def::Leaf(1)),
        ("parity", Def::Parity("leaf")),
        ("top", Def::Sum(vec!["parity"])),
    ]);
    let e = evaluator(&w);
    let first = e.evaluate(&[key("top")]);
    let change = |stats: &EvaluationStats, name: &str| {
        stats
            .changed
            .iter()
            .find(|change| change.key == key(name))
            .cloned()
    };
    assert_eq!(change(&first.stats, "leaf").unwrap().changed_deps, vec![]);
    assert_eq!(
        change(&first.stats, "top").unwrap().changed_deps,
        vec![key("parity")]
    );

    w.set("leaf", Def::Leaf(3));
    e.invalidate(&[key("leaf")]);
    let same_parity = e.evaluate(&[key("top")]);
    assert_eq!(
        change(&same_parity.stats, "leaf").unwrap().changed_deps,
        vec![]
    );
    assert!(same_parity.stats.pruned.contains(&key("parity")));
    assert!(change(&same_parity.stats, "top").is_none());

    w.set("leaf", Def::Leaf(4));
    e.invalidate(&[key("leaf")]);
    let changed = e.evaluate(&[key("top")]);
    assert_eq!(
        change(&changed.stats, "parity").unwrap().changed_deps,
        vec![key("leaf")]
    );
    assert_eq!(
        change(&changed.stats, "top").unwrap().changed_deps,
        vec![key("parity")]
    );
    assert!(e.evaluate(&[key("top")]).stats.changed.is_empty());
}

#[test]
fn evaluates_a_dag_with_batches_and_sequential_restarts() {
    let w = World::new(vec![
        ("a", Def::Leaf(1)),
        ("b", Def::Leaf(2)),
        ("c", Def::Leaf(3)),
        ("batch", Def::Sum(vec!["a", "b", "c"])),
        ("seq", Def::SeqSum(vec!["a", "b", "c"])),
        ("top", Def::Sum(vec!["batch", "seq"])),
    ]);
    let e = evaluator(&w);
    // One worker makes the schedule deterministic: `seq` runs before its leaves exist.
    let r = e.evaluate_with(
        &[key("top")],
        &EvaluationOptions {
            keep_going: true,
            threads: 1,
            cancel: None,
        },
    );
    assert!(!r.has_error());
    assert_eq!(val(&r, "top"), 12);
    // Every leaf computed once; restarts only re-run the dependent functions.
    for l in ["a", "b", "c"] {
        assert_eq!(w.calls_for(l), 1, "{l}");
    }
    assert!(w.calls_for("seq") >= 2, "sequential requests need restarts");
    assert_eq!(e.version(), 1);
    assert_eq!(e.node_count(), 6);
    // Reverse deps are recorded.
    assert_eq!(names(&e.reverse_deps(&key("a"))), ["batch", "seq"]);
    assert_eq!(names(&e.direct_deps(&key("top"))), ["batch", "seq"]);
}

#[test]
fn graph_snapshot_keeps_successful_values_and_edges_at_one_point_in_time() {
    let w = World::new(vec![
        ("a", Def::Leaf(1)),
        ("bad", Def::Fail("failure")),
        ("top", Def::Tolerant(vec!["a", "bad"])),
    ]);
    let e = evaluator(&w);
    e.evaluate(&[key("top")]);
    let snapshot = e.snapshot_graph();
    assert_eq!(snapshot.len(), 2);
    assert!(!snapshot.contains_key(&key("bad")));
    assert_eq!(names(&snapshot[&key("top")].direct_deps), ["a", "bad"]);
    assert_eq!(names(&snapshot[&key("a")].reverse_deps), ["top"]);
    assert_eq!(num(Some(Arc::clone(&snapshot[&key("a")].value))), 1);
    assert_eq!(snapshot[&key("a")].last_changed, 1);

    e.invalidate(&[key("a")]);
    let dirty_snapshot = e.snapshot_graph();
    assert!(!dirty_snapshot.contains_key(&key("a")));
    assert!(!dirty_snapshot.contains_key(&key("top")));
    assert_eq!(names(&snapshot[&key("a")].reverse_deps), ["top"]);
    assert_eq!(num(Some(Arc::clone(&snapshot[&key("a")].value))), 1);
}

#[test]
fn unchanged_graph_reevaluates_nothing() {
    let w = World::new(vec![("a", Def::Leaf(1)), ("top", Def::Sum(vec!["a"]))]);
    let e = evaluator(&w);
    e.evaluate(&[key("top")]);
    w.clear_calls();
    let r = e.evaluate(&[key("top")]);
    assert_eq!(val(&r, "top"), 1);
    assert!(w.calls.lock().unwrap().is_empty());
    assert_eq!(r.stats.function_calls, 0);
    assert_eq!(r.version, 2);
}

#[test]
fn invalidation_rebuilds_only_the_affected_path() {
    let w = World::new(vec![
        ("a", Def::Leaf(1)),
        ("b", Def::Leaf(10)),
        ("left", Def::Sum(vec!["a"])),
        ("right", Def::Sum(vec!["b"])),
        ("top", Def::Sum(vec!["left", "right"])),
    ]);
    let e = evaluator(&w);
    assert_eq!(val(&e.evaluate(&[key("top")]), "top"), 11);
    w.clear_calls();
    w.set("a", Def::Leaf(5));
    let n = e.invalidate(&[key("a")]);
    assert_eq!(n, 3, "a + left + top");
    assert!(!e.is_clean(&key("top")));
    assert!(e.is_clean(&key("right")));
    let r = e.evaluate(&[key("top")]);
    assert_eq!(val(&r, "top"), 15);
    assert_eq!(names(&r.stats.evaluated), ["a", "left", "top"]);
    assert_eq!(w.calls_for("b"), 0);
    assert_eq!(w.calls_for("right"), 0);
}

#[test]
fn change_pruning_stops_propagation() {
    let w = World::new(vec![
        ("leaf", Def::Leaf(2)),
        ("parity", Def::Parity("leaf")),
        ("top", Def::Sum(vec!["parity"])),
        ("top2", Def::Sum(vec!["top"])),
    ]);
    let e = evaluator(&w);
    assert_eq!(val(&e.evaluate(&[key("top2")]), "top2"), 0);
    w.clear_calls();
    w.set("leaf", Def::Leaf(4)); // still even
    e.invalidate(&[key("leaf")]);
    let r = e.evaluate(&[key("top2")]);
    assert_eq!(val(&r, "top2"), 0);
    assert_eq!(w.calls_for("leaf"), 1);
    assert_eq!(w.calls_for("parity"), 1);
    assert_eq!(
        w.calls_for("top"),
        0,
        "parity unchanged => top verified clean, not rebuilt"
    );
    assert_eq!(w.calls_for("top2"), 0);
    assert_eq!(names(&r.stats.cleaned), ["top", "top2"]);
    assert!(names(&r.stats.pruned).contains(&"parity".to_string()));
    // Now an odd value does propagate.
    w.clear_calls();
    w.set("leaf", Def::Leaf(5));
    e.invalidate(&[key("leaf")]);
    let r = e.evaluate(&[key("top2")]);
    assert_eq!(val(&r, "top2"), 1);
    assert_eq!(w.calls_for("top"), 1);
    assert_eq!(w.calls_for("top2"), 1);
}

#[test]
fn dirty_node_with_identical_result_is_verified_not_recomputed_downstream() {
    let w = World::new(vec![
        ("a", Def::Leaf(1)),
        ("mid", Def::Sum(vec!["a"])),
        ("top", Def::Sum(vec!["mid"])),
    ]);
    let e = evaluator(&w);
    e.evaluate(&[key("top")]);
    w.clear_calls();
    e.invalidate(&[key("a")]); // external "change" that produces the same value
    let r = e.evaluate(&[key("top")]);
    assert_eq!(val(&r, "top"), 1);
    assert_eq!(w.calls_for("a"), 1);
    assert_eq!(w.calls_for("mid"), 0);
    assert_eq!(w.calls_for("top"), 0);
}

#[test]
fn dependency_set_changes_update_reverse_deps() {
    let w = World::new(vec![
        ("sel", Def::Leaf(1)),
        ("x", Def::Leaf(100)),
        ("y", Def::Leaf(200)),
        ("top", Def::Branch("sel", "x", "y")),
    ]);
    let e = evaluator(&w);
    assert_eq!(val(&e.evaluate(&[key("top")]), "top"), 100);
    assert!(
        e.reverse_deps(&key("y")).is_empty(),
        "y was never requested"
    );
    w.set("sel", Def::Leaf(0));
    e.invalidate(&[key("sel")]);
    assert_eq!(val(&e.evaluate(&[key("top")]), "top"), 200);
    assert!(e.reverse_deps(&key("x")).is_empty(), "stale edge removed");
    assert_eq!(names(&e.reverse_deps(&key("y"))), ["top"]);
    // Changing x no longer affects top.
    w.clear_calls();
    w.set("x", Def::Leaf(7));
    e.invalidate(&[key("x")]);
    e.evaluate(&[key("top")]);
    assert_eq!(w.calls_for("top"), 0);
}

#[test]
fn inject_precomputed_dirties_dependents_only_on_change() {
    let mut e = InMemoryMemoizingEvaluator::new();
    struct UsesInjected(Arc<AtomicUsize>);
    impl SkyFunction for UsesInjected {
        fn compute(
            &self,
            _k: &SkyKey,
            env: &mut Environment<'_>,
        ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let Some(v) = env.get_value(&SkyKey::Precomputed("opt".into())) else {
                return Ok(None);
            };
            Ok(Some(Arc::new(Num(num(Some(v)) * 2))))
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    e.register_function(T, Arc::new(UsesInjected(Arc::clone(&calls))));
    e.inject_precomputed(SkyKey::Precomputed("opt".into()), Arc::new(Num(21)));
    assert_eq!(val(&e.evaluate(&[key("top")]), "top"), 42);
    let c0 = calls.load(Ordering::SeqCst);
    e.inject_precomputed(SkyKey::Precomputed("opt".into()), Arc::new(Num(21)));
    e.evaluate(&[key("top")]);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        c0,
        "same value: nothing dirtied"
    );
    e.inject_precomputed(SkyKey::Precomputed("opt".into()), Arc::new(Num(5)));
    assert_eq!(val(&e.evaluate(&[key("top")]), "top"), 10);
    assert!(calls.load(Ordering::SeqCst) > c0);
}

#[test]
fn keep_going_collects_all_errors_and_independent_values() {
    let w = World::new(vec![
        ("ok", Def::Leaf(1)),
        ("bad", Def::Fail("boom")),
        ("bad_parent", Def::Sum(vec!["bad", "ok"])),
        ("good_root", Def::Sum(vec!["ok"])),
    ]);
    let e = evaluator(&w);
    let r = e.evaluate_with(
        &[key("bad_parent"), key("good_root")],
        &EvaluationOptions {
            keep_going: true,
            ..Default::default()
        },
    );
    assert!(r.has_error());
    assert_eq!(val(&r, "good_root"), 1);
    assert!(r.get::<Num>(&key("bad_parent")).is_none());
    assert_eq!(r.errors[&key("bad_parent")].message, "boom");
    assert_eq!(r.errors[&key("bad")].message, "boom");
    let info = &r.error_infos[&key("bad_parent")];
    assert_eq!(info.root_causes, vec![key("bad")], "root cause identified");
    assert!(!r.aborted);
}

#[test]
fn without_keep_going_the_first_error_aborts() {
    // A long chain of independent slow-ish work after the failure must not all run.
    let mut defs: Vec<(&'static str, Def)> = vec![
        ("bad", Def::Fail("early failure")),
        ("root_bad", Def::Sum(vec!["bad"])),
    ];
    let leaked: Vec<&'static str> = (0..50)
        .map(|i| &*Box::leak(format!("n{i}").into_boxed_str()))
        .collect();
    for n in &leaked {
        defs.push((n, Def::Leaf(1)));
    }
    defs.push(("root_ok", Def::Sum(leaked.clone())));
    let w = World::new(defs);
    let e = evaluator(&w);
    let r = e.evaluate_with(
        &[key("root_bad"), key("root_ok")],
        &EvaluationOptions {
            keep_going: false,
            threads: 1,
            cancel: None,
        },
    );
    assert!(r.aborted);
    assert_eq!(r.errors[&key("root_bad")].message, "early failure");
    assert!(
        r.get::<Num>(&key("root_ok")).is_none(),
        "second root abandoned"
    );
}

#[test]
fn errors_bubble_unless_the_parent_handles_them() {
    let w = World::new(vec![
        ("bad", Def::Fail("nope")),
        ("ok", Def::Leaf(5)),
        ("tolerant", Def::Tolerant(vec!["bad", "ok"])),
        ("strict", Def::Sum(vec!["bad", "ok"])),
        ("above_tolerant", Def::Sum(vec!["tolerant"])),
        ("above_strict", Def::Sum(vec!["strict"])),
    ]);
    let e = evaluator(&w);
    let r = e.evaluate(&[key("above_tolerant"), key("above_strict")]);
    assert_eq!(val(&r, "above_tolerant"), 4, "5 - 1");
    assert!(r.errors.contains_key(&key("above_strict")));
    assert_eq!(
        r.error_infos[&key("above_strict")].root_causes,
        vec![key("bad")]
    );
}

#[test]
fn persistent_errors_are_cached_transient_errors_retried() {
    let w = World::new(vec![
        ("p", Def::Fail("persistent")),
        ("t", Def::TransientFail("flaky")),
        ("top_p", Def::Sum(vec!["p"])),
        ("top_t", Def::Sum(vec!["t"])),
    ]);
    let e = evaluator(&w);
    e.evaluate(&[key("top_p"), key("top_t")]);
    assert_eq!(w.calls_for("p"), 1);
    assert_eq!(w.transient_fail_count.load(Ordering::SeqCst), 1);
    let r = e.evaluate(&[key("top_p"), key("top_t")]);
    assert_eq!(w.calls_for("p"), 1, "persistent error memoized");
    assert_eq!(
        w.transient_fail_count.load(Ordering::SeqCst),
        2,
        "transient error re-evaluated"
    );
    assert!(r.errors.contains_key(&key("top_t")));
    // Once the transient failure heals, the whole chain recovers.
    w.set("t", Def::Leaf(9));
    let r = e.evaluate(&[key("top_t")]);
    assert_eq!(val(&r, "top_t"), 9);
}

#[test]
fn fixing_a_failed_dependency_rebuilds_failed_parents() {
    let w = World::new(vec![
        ("bad", Def::Fail("broken")),
        ("top", Def::Sum(vec!["bad"])),
    ]);
    let e = evaluator(&w);
    assert!(e.evaluate(&[key("top")]).has_error());
    w.set("bad", Def::Leaf(3));
    e.invalidate(&[key("bad")]);
    assert_eq!(val(&e.evaluate(&[key("top")]), "top"), 3);
}

#[test]
fn panics_become_errors() {
    let w = World::new(vec![("p", Def::Panic), ("top", Def::Sum(vec!["p"]))]);
    let e = evaluator(&w);
    let r = e.evaluate(&[key("top")]);
    assert!(
        r.errors[&key("p")].message.contains("kaboom"),
        "{:?}",
        r.errors
    );
    assert!(r.errors.contains_key(&key("top")));
}

#[test]
fn unregistered_function_is_an_error() {
    let e = InMemoryMemoizingEvaluator::new();
    let r = e.evaluate(&[key("x")]);
    assert!(r.errors[&key("x")]
        .message
        .contains("No SkyFunction registered"));
}

fn pretty(k: &SkyKey) -> String {
    format!("//t:{}", name_of(k))
}

#[test]
fn cycle_detection_reports_path_and_cycle() {
    let w = World::new(vec![
        ("top", Def::Sum(vec!["a"])),
        ("a", Def::Sum(vec!["b"])),
        ("b", Def::Sum(vec!["c"])),
        ("c", Def::Sum(vec!["b"])),
    ]);
    let e = evaluator(&w);
    let r = e.evaluate(&[key("top")]);
    assert!(r.has_error());
    assert_eq!(r.root_cycles.len(), 1);
    let (root, info) = &r.root_cycles[0];
    assert_eq!(root, &key("top"));
    assert_eq!(names(&info.path_to_cycle), ["a", "top"]);
    assert_eq!(
        info.path_to_cycle[0],
        key("top"),
        "path starts at the top-level key"
    );
    assert_eq!(info.cycle, vec![key("b"), key("c")]);
    assert_eq!(r.cycles[0].first(), Some(&key("top")));
    assert_eq!(
        r.cycles[0].last(),
        Some(&key("b")),
        "closed cycle repeats its entry"
    );
    let mut rep = CyclesReporter::new();
    let msg = rep.report(&key("top"), info, &pretty, &|k| {
        (
            format!("/ws/BUILD:{}", name_of(k)),
            format!("rule {}", pretty(k)),
        )
    });
    assert_eq!(
        msg,
        "ERROR: /ws/BUILD:b: in rule //t:b: cycle in dependency graph:\n    //t:top\n    //t:a\n.-> //t:b\n|   //t:c\n`-- //t:b"
    );
    // Cycle members and their ancestors all carry the error.
    for k in ["a", "b", "c", "top"] {
        assert!(e.is_clean(&key(k)) || r.error_infos.contains_key(&key(k)));
    }
}

#[test]
fn self_edge_and_shared_cycle_between_roots() {
    let w = World::new(vec![
        ("self", Def::Sum(vec!["self"])),
        ("r1", Def::Sum(vec!["x"])),
        ("r2", Def::Sum(vec!["y"])),
        ("x", Def::Sum(vec!["y"])),
        ("y", Def::Sum(vec!["x"])),
    ]);
    let e = evaluator(&w);
    let r = e.evaluate(&[key("self"), key("r1"), key("r2")]);
    let selfc = r
        .root_cycles
        .iter()
        .find(|(k, _)| *k == key("self"))
        .unwrap();
    assert_eq!(selfc.1.cycle, vec![key("self")]);
    let mut rep = CyclesReporter::new();
    let d = |k: &SkyKey| ("loc".to_string(), pretty(k));
    let m = rep.report(&selfc.0, &selfc.1, &pretty, &d);
    assert!(m.ends_with(".-> //t:self [self-edge]\n`--"), "{m}");
    let mut texts = vec![];
    for (root, info) in r.root_cycles.iter().filter(|(k, _)| *k != key("self")) {
        texts.push(rep.report(root, info, &pretty, &d));
    }
    assert_eq!(texts.len(), 2);
    assert!(
        texts.iter().any(|t| t.contains("already-reported")),
        "{texts:?}"
    );
    assert!(texts
        .iter()
        .any(|t| t.contains("cycle in dependency graph:\n")));
}

#[test]
fn cycle_is_cleared_by_breaking_it() {
    let w = World::new(vec![("a", Def::Sum(vec!["b"])), ("b", Def::Sum(vec!["a"]))]);
    let e = evaluator(&w);
    assert!(e.evaluate(&[key("a")]).has_error());
    w.set("b", Def::Leaf(4));
    e.invalidate(&[key("b")]);
    let r = e.evaluate(&[key("a")]);
    assert_eq!(val(&r, "a"), 4);
}

#[test]
fn large_layered_graph_evaluates_in_parallel_and_updates_incrementally() {
    // 15 layers x 25 nodes; each node sums 3 nodes of the previous layer.
    let layers = 15usize;
    let width = 25usize;
    let mut names_v: Vec<Vec<&'static str>> = vec![];
    for l in 0..layers {
        let mut row = vec![];
        for i in 0..width {
            row.push(&*Box::leak(format!("L{l}_{i}").into_boxed_str()));
        }
        names_v.push(row);
    }
    let mut defs = vec![];
    for &name in names_v[0].iter().take(width) {
        defs.push((name, Def::Leaf(1)));
    }
    for l in 1..layers {
        for i in 0..width {
            let deps = vec![
                names_v[l - 1][i],
                names_v[l - 1][(i + 1) % width],
                names_v[l - 1][(i + 2) % width],
            ];
            defs.push((names_v[l][i], Def::Sum(deps)));
        }
    }
    let root: &'static str = "ROOT";
    defs.push((root, Def::Sum(names_v[layers - 1].clone())));
    let w = World::new(defs);
    let e = evaluator(&w);
    let r = e.evaluate_with(
        &[key(root)],
        &EvaluationOptions {
            keep_going: true,
            threads: 8,
            cancel: None,
        },
    );
    assert!(!r.has_error(), "{:?}", r.errors);
    assert_eq!(val(&r, root), 25 * 3i64.pow(14));
    let total = (layers * width) + 1;
    assert_eq!(e.node_count(), total);
    for row in names_v.iter().take(layers) {
        for &k in row {
            assert!(w.calls_for(k) >= 1);
        }
    }
    // Incremental: tweak one leaf; only its cone is recomputed.
    w.clear_calls();
    w.set(names_v[0][0], Def::Leaf(2));
    e.invalidate(&[key(names_v[0][0])]);
    let r2 = e.evaluate_with(
        &[key(root)],
        &EvaluationOptions {
            keep_going: true,
            threads: 8,
            cancel: None,
        },
    );
    assert!(r2.stats.evaluated.len() < total);
    assert!(!r2.stats.evaluated.is_empty());
    assert_eq!(
        w.calls_for(names_v[0][5]),
        0,
        "untouched leaf not recomputed"
    );
}

#[test]
fn smaller_parallel_graph_has_exact_values() {
    let mut defs: Vec<(&'static str, Def)> = vec![];
    let leaves: Vec<&'static str> = (0..200)
        .map(|i| &*Box::leak(format!("leaf{i}").into_boxed_str()))
        .collect();
    for (i, l) in leaves.iter().enumerate() {
        defs.push((l, Def::Leaf(i as i64)));
    }
    let mids: Vec<&'static str> = (0..20)
        .map(|i| &*Box::leak(format!("mid{i}").into_boxed_str()))
        .collect();
    for (i, m) in mids.iter().enumerate() {
        defs.push((m, Def::Sum(leaves[i * 10..(i + 1) * 10].to_vec())));
    }
    defs.push(("total", Def::Sum(mids.clone())));
    let w = World::new(defs);
    let e = evaluator(&w);
    let r = e.evaluate_with(
        &[key("total")],
        &EvaluationOptions {
            keep_going: true,
            threads: 16,
            cancel: None,
        },
    );
    assert_eq!(val(&r, "total"), (0..200).sum::<i64>());
    assert_eq!(r.stats.evaluated.len(), 221);
}

#[test]
fn delete_functions_rebuilds_dependents() {
    const OTHER: SkyFunctionName = SkyFunctionName("OTHER");
    let mut e = InMemoryMemoizingEvaluator::new();
    struct F(&'static str, Arc<AtomicUsize>);
    impl SkyFunction for F {
        fn compute(
            &self,
            k: &SkyKey,
            env: &mut Environment<'_>,
        ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            if self.0 == "leaf" {
                return Ok(Some(Arc::new(Num(1))));
            }
            let dep = SkyKey::Custom {
                function_name: SkyFunctionName("OTHER"),
                argument: format!("dep-of-{}", name_of(k)),
            };
            let Some(v) = env.get_value(&dep) else {
                return Ok(None);
            };
            Ok(Some(Arc::new(Num(num(Some(v)) + 1))))
        }
    }
    let leaf_calls = Arc::new(AtomicUsize::new(0));
    let top_calls = Arc::new(AtomicUsize::new(0));
    e.register_function(OTHER, Arc::new(F("leaf", Arc::clone(&leaf_calls))));
    e.register_function(T, Arc::new(F("top", Arc::clone(&top_calls))));
    assert_eq!(val(&e.evaluate(&[key("x")]), "x"), 2);
    assert_eq!(e.delete_functions(&[OTHER]), 1);
    assert!(!e.is_clean(&key("x")));
    assert_eq!(val(&e.evaluate(&[key("x")]), "x"), 2);
    assert_eq!(
        leaf_calls.load(Ordering::SeqCst),
        2,
        "deleted node recomputed"
    );
    assert_eq!(
        top_calls.load(Ordering::SeqCst),
        4,
        "2 calls (restart) per evaluation"
    );
}

#[test]
fn delete_functions_dirties_transitive_dependents() {
    const LEAF: SkyFunctionName = SkyFunctionName("DELETE_LEAF");
    struct Chain(Arc<AtomicUsize>);
    impl SkyFunction for Chain {
        fn compute(
            &self,
            k: &SkyKey,
            env: &mut Environment<'_>,
        ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
            if k.function_name() == LEAF {
                return Ok(Some(Arc::new(Num(self.0.load(Ordering::SeqCst) as i64))));
            }
            let dep = if name_of(k) == "top" {
                key("middle")
            } else {
                SkyKey::Custom {
                    function_name: LEAF,
                    argument: "leaf".into(),
                }
            };
            Ok(env
                .get_value(&dep)
                .map(|v| Arc::new(Num(num(Some(v)) + 1)) as Arc<dyn SkyValue>))
        }
    }
    let value = Arc::new(AtomicUsize::new(1));
    let mut e = InMemoryMemoizingEvaluator::new();
    e.register_function(T, Arc::new(Chain(Arc::clone(&value))));
    e.register_function(LEAF, Arc::new(Chain(Arc::clone(&value))));
    assert_eq!(val(&e.evaluate(&[key("top")]), "top"), 3);
    assert_eq!(e.delete_functions(&[LEAF]), 1);
    assert!(!e.is_clean(&key("middle")));
    assert!(!e.is_clean(&key("top")));
    let unchanged = e.evaluate(&[key("top")]);
    assert_eq!(val(&unchanged, "top"), 3);
    assert!(unchanged.stats.evaluated.contains(&key("middle")));
    assert!(unchanged.stats.cleaned.contains(&key("top")));
    value.store(7, Ordering::SeqCst);
    assert_eq!(e.delete_functions(&[LEAF]), 1);
    assert_eq!(val(&e.evaluate(&[key("top")]), "top"), 9);
}

#[test]
fn cancellation_stops_evaluation() {
    struct Slow;
    impl SkyFunction for Slow {
        fn compute(
            &self,
            _k: &SkyKey,
            _env: &mut Environment<'_>,
        ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
            std::thread::sleep(std::time::Duration::from_millis(30));
            Ok(Some(Arc::new(Num(1))))
        }
    }
    let mut e = InMemoryMemoizingEvaluator::new();
    e.register_function(T, Arc::new(Slow));
    let cancel = Arc::new(AtomicBool::new(false));
    let roots: Vec<SkyKey> = (0..200).map(|i| key(&format!("s{i}"))).collect();
    let c2 = Arc::clone(&cancel);
    let h = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(60));
        c2.store(true, Ordering::SeqCst);
    });
    let r = e.evaluate_with(
        &roots,
        &EvaluationOptions {
            keep_going: true,
            threads: 2,
            cancel: Some(cancel),
        },
    );
    h.join().unwrap();
    assert!(r.aborted);
    assert!(r.values.len() < 200);
}

#[test]
fn nokeep_going_short_circuits_cached_error_and_child_errors() {
    let w = World::new(vec![
        ("bad", Def::Fail("cached fail")),
        ("parent_bad", Def::Sum(vec!["bad"])),
        ("ok", Def::Leaf(42)),
    ]);
    let e = evaluator(&w);
    // Populate `bad` in cache.
    let r0 = e.evaluate_with(
        &[key("bad")],
        &EvaluationOptions {
            keep_going: true,
            threads: 1,
            cancel: None,
        },
    );
    assert!(r0.has_error());
    w.clear_calls();

    // Cached root error short-circuits remaining roots when keep_going is false.
    let r1 = e.evaluate_with(
        &[key("bad"), key("ok")],
        &EvaluationOptions {
            keep_going: false,
            threads: 1,
            cancel: None,
        },
    );
    assert!(r1.aborted);
    assert!(r1.errors.contains_key(&key("bad")));
    assert!(
        r1.get::<Num>(&key("ok")).is_none(),
        "ok should not be evaluated"
    );
    assert_eq!(w.calls_for("ok"), 0);

    // Child cached error aborts when keep_going is false.
    let r2 = e.evaluate_with(
        &[key("parent_bad"), key("ok")],
        &EvaluationOptions {
            keep_going: false,
            threads: 1,
            cancel: None,
        },
    );
    assert!(r2.aborted);
    assert!(r2.errors.contains_key(&key("parent_bad")));
    assert_eq!(w.calls_for("ok"), 0);
}

#[test]
fn nokeep_going_cycle_does_not_commit_and_aborts() {
    let w = World::new(vec![
        ("top", Def::Sum(vec!["a"])),
        ("a", Def::Sum(vec!["b"])),
        ("b", Def::Sum(vec!["a"])),
        ("other", Def::Sum(vec!["x"])),
        ("x", Def::Sum(vec!["x"])),
    ]);
    let e = evaluator(&w);
    let r = e.evaluate_with(
        &[key("top"), key("other")],
        &EvaluationOptions {
            keep_going: false,
            threads: 1,
            cancel: None,
        },
    );
    assert!(r.aborted);
    assert_eq!(r.root_cycles.len(), 1, "only first root cycle reported");
    assert_eq!(r.root_cycles[0].0, key("top"));
    assert!(
        !e.is_clean(&key("a")),
        "cycle nodes not committed in nokeep_going mode"
    );
    assert!(!e.is_clean(&key("b")));
}

#[test]
fn catastrophic_error_aborts_keep_going() {
    struct CatastrophicFn;
    impl SkyFunction for CatastrophicFn {
        fn compute(
            &self,
            k: &SkyKey,
            _env: &mut Environment<'_>,
        ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
            if name_of(k) == "boom" {
                Err(SkyFunctionError::catastrophic_transient("disk error"))
            } else {
                std::thread::sleep(std::time::Duration::from_millis(20));
                Ok(Some(Arc::new(Num(1))))
            }
        }
    }
    let mut e = InMemoryMemoizingEvaluator::new();
    e.register_function(T, Arc::new(CatastrophicFn));
    let mut roots = vec![key("boom")];
    for i in 0..30 {
        roots.push(key(&format!("slow{i}")));
    }
    let r = e.evaluate_with(
        &roots,
        &EvaluationOptions {
            keep_going: true,
            threads: 1,
            cancel: None,
        },
    );
    assert!(r.aborted);
    assert!(r.catastrophic);
    assert!(r.errors.contains_key(&key("boom")));
    assert!(r.values.len() < 30);
}

#[test]
fn mark_dirty_and_rewind_semantics() {
    let w = World::new(vec![("a", Def::Leaf(10)), ("top", Def::Sum(vec!["a"]))]);
    let e = evaluator(&w);
    assert_eq!(val(&e.evaluate(&[key("top")]), "top"), 10);
    w.clear_calls();

    // `mark_dirty` starts in CHECK_DEPENDENCIES, so if dep did not change, node is cleaned without rebuild.
    e.mark_dirty(&[key("top")]);
    let r = e.evaluate(&[key("top")]);
    assert_eq!(val(&r, "top"), 10);
    assert_eq!(w.calls_for("top"), 0);
    assert!(r.stats.cleaned.contains(&key("top")));

    // `rewind` forces rebuild even when no dep changed.
    e.rewind(&[key("top")]);
    let r2 = e.evaluate(&[key("top")]);
    assert_eq!(val(&r2, "top"), 10);
    assert_eq!(w.calls_for("top"), 1);
}

// ---------------------------------------------------------------------------------------
// Concurrent evaluations

/// Upper bound for waits that only time out when the engine is broken.
const HANG: std::time::Duration = std::time::Duration::from_secs(60);

/// A flag threads can wait for.
#[derive(Default)]
struct Latch(Mutex<bool>, std::sync::Condvar);

impl Latch {
    fn open(&self) {
        *self.0.lock().unwrap() = true;
        self.1.notify_all();
    }
    fn is_open(&self) -> bool {
        *self.0.lock().unwrap()
    }
    /// Waits until the latch is open; panics (failing the waiting node or test) if it never is.
    fn wait(&self) {
        let (open, _) = self
            .1
            .wait_timeout_while(self.0.lock().unwrap(), HANG, |open| !*open)
            .unwrap();
        assert!(*open, "timed out waiting for a latch");
    }
}

/// `TestFn` with hooks that run at the start of the named nodes' computations.
struct HookedFn {
    inner: TestFn,
    hooks: HashMap<&'static str, Box<dyn Fn() + Send + Sync>>,
}

impl SkyFunction for HookedFn {
    fn compute(
        &self,
        k: &SkyKey,
        env: &mut Environment<'_>,
    ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
        if let Some(h) = self.hooks.get(name_of(k).as_str()) {
            h();
        }
        self.inner.compute(k, env)
    }
}

type Hook = (&'static str, Box<dyn Fn() + Send + Sync>);

fn hooked(w: &Arc<World>, hooks: Vec<Hook>) -> InMemoryMemoizingEvaluator {
    let mut e = InMemoryMemoizingEvaluator::new();
    e.register_function(
        T,
        Arc::new(HookedFn {
            inner: TestFn(Arc::clone(w)),
            hooks: hooks.into_iter().collect(),
        }),
    );
    e
}

fn opts(keep_going: bool, threads: usize) -> EvaluationOptions {
    EvaluationOptions {
        keep_going,
        threads,
        cancel: None,
    }
}

/// Opens `mine`, then waits for `other`.
fn rendezvous(mine: &Arc<Latch>, other: &Arc<Latch>) -> Box<dyn Fn() + Send + Sync> {
    let (mine, other) = (Arc::clone(mine), Arc::clone(other));
    Box::new(move || {
        mine.open();
        other.wait();
    })
}

#[test]
fn independent_evaluations_overlap() {
    let w = World::new(vec![("a", Def::Leaf(1)), ("b", Def::Leaf(2))]);
    let (la, lb) = (Arc::new(Latch::default()), Arc::new(Latch::default()));
    // Each function returns only once the other one has started.
    let e = hooked(
        &w,
        vec![("a", rendezvous(&la, &lb)), ("b", rendezvous(&lb, &la))],
    );
    std::thread::scope(|s| {
        let a = s.spawn(|| e.evaluate_with(&[key("a")], &opts(false, 1)));
        let b = s.spawn(|| e.evaluate_with(&[key("b")], &opts(false, 1)));
        assert_eq!(val(&a.join().unwrap(), "a"), 1);
        assert_eq!(val(&b.join().unwrap(), "b"), 2);
    });
    // Overlapping evaluations share a graph version; the next one gets a new version.
    assert_eq!(e.version(), 1);
    assert_eq!(e.evaluate(&[key("a")]).version, 2);
}

#[test]
fn a_node_needed_by_several_evaluations_is_evaluated_once() {
    let w = World::new(vec![
        ("shared", Def::Leaf(7)),
        ("a", Def::Sum(vec!["shared"])),
        ("b", Def::Sum(vec!["shared"])),
    ]);
    let (started, release) = (Arc::new(Latch::default()), Arc::new(Latch::default()));
    let b_started = Arc::new(Latch::default());
    let b_hook = Arc::clone(&b_started);
    let e = hooked(
        &w,
        vec![
            ("shared", rendezvous(&started, &release)),
            ("b", Box::new(move || b_hook.open())),
        ],
    );
    std::thread::scope(|s| {
        let a = s.spawn(|| e.evaluate_with(&[key("a")], &opts(true, 1)));
        started.wait();
        // `b` needs the node as a dependency, `root` as a root.
        let b = s.spawn(|| e.evaluate_with(&[key("b")], &opts(true, 1)));
        let root = s.spawn(|| e.evaluate_with(&[key("shared")], &opts(false, 1)));
        b_started.wait();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!b.is_finished() && !root.is_finished());
        release.open();
        let (a, b, root) = (a.join().unwrap(), b.join().unwrap(), root.join().unwrap());
        assert_eq!(
            (val(&a, "a"), val(&b, "b"), val(&root, "shared")),
            (7, 7, 7)
        );
        // Statistics count the node for the evaluation that evaluated it.
        assert_eq!(names(&a.stats.evaluated), ["a", "shared"]);
        assert_eq!(names(&b.stats.evaluated), ["b"]);
        assert!(root.stats.evaluated.is_empty());
    });
    assert_eq!(w.calls_for("shared"), 1);
    assert_eq!(e.change_log().changed.len(), 3);
}

#[test]
fn an_error_aborts_only_its_own_evaluation() {
    let w = World::new(vec![
        ("bad", Def::Fail("boom")),
        ("queued", Def::Leaf(5)),
        ("slow", Def::Leaf(1)),
        ("b", Def::Sum(vec!["slow", "queued"])),
        ("tolerant", Def::Tolerant(vec!["bad", "queued"])),
        ("strict", Def::Sum(vec!["bad"])),
    ]);
    let (bad_started, slow_started) = (Arc::new(Latch::default()), Arc::new(Latch::default()));
    let a_done = Arc::new(Latch::default());
    let e = hooked(
        &w,
        vec![
            ("bad", rendezvous(&bad_started, &slow_started)),
            ("slow", rendezvous(&slow_started, &a_done)),
        ],
    );
    std::thread::scope(|s| {
        // One worker: `queued` is owned by this evaluation but never started, because `bad`
        // fails first.
        let a = s.spawn(|| e.evaluate_with(&[key("bad"), key("queued")], &opts(false, 1)));
        bad_started.wait();
        // Wait for nodes of the evaluation that is about to abort, without keep_going.
        let tolerant = s.spawn(|| e.evaluate_with(&[key("tolerant")], &opts(false, 1)));
        let strict = s.spawn(|| e.evaluate_with(&[key("strict")], &opts(false, 1)));
        while w.calls_for("tolerant") == 0 || w.calls_for("strict") == 0 {
            std::thread::yield_now();
        }
        let b = s.spawn(|| e.evaluate_with(&[key("b")], &opts(false, 1)));
        let a = a.join().unwrap();
        // (`queued` may have a value here if another evaluation has finished it by now.)
        assert!(a.aborted && !a.values.contains_key(&key("bad")));
        assert_eq!(a.errors[&key("bad")].message, "boom");
        assert!(!b.is_finished());
        a_done.open();
        let b = b.join().unwrap();
        assert!(!b.aborted && !b.has_error(), "{:?}", b.errors);
        assert_eq!(val(&b, "b"), 6);
        // The failed node is a cached error for the others: handled here, fatal there.
        let tolerant = tolerant.join().unwrap();
        assert!(!tolerant.aborted);
        assert_eq!(val(&tolerant, "tolerant"), 4);
        let strict = strict.join().unwrap();
        assert!(strict.aborted);
        assert_eq!(strict.errors[&key("strict")].message, "boom");
    });
    assert_eq!(w.calls_for("bad"), 1);
    assert_eq!(w.calls_for("queued"), 1);
}

#[test]
fn graph_mutations_wait_for_running_evaluations() {
    type Mutation = fn(&InMemoryMemoizingEvaluator);
    let mutations: [Mutation; 5] = [
        |e| assert_eq!(e.invalidate(&[key("a")]), 2),
        |e| assert_eq!(e.focus(|k| *k == key("a")).working_set.len(), 2),
        |e| assert_eq!(e.delete_functions(&[T]), 2),
        InMemoryMemoizingEvaluator::reset_change_log,
        InMemoryMemoizingEvaluator::clear,
    ];
    for mutate in mutations {
        let w = World::new(vec![
            ("a", Def::Leaf(1)),
            ("top", Def::Sum(vec!["a"])),
            ("late", Def::Leaf(3)),
        ]);
        let (started, release) = (Arc::new(Latch::default()), Arc::new(Latch::default()));
        let e = hooked(&w, vec![("a", rendezvous(&started, &release))]);
        let mutated = Latch::default();
        std::thread::scope(|s| {
            let eval = s.spawn(|| e.evaluate_with(&[key("top")], &opts(true, 2)));
            started.wait();
            let m = s.spawn(|| {
                mutate(&e);
                mutated.open();
            });
            std::thread::sleep(std::time::Duration::from_millis(30));
            assert!(!mutated.is_open(), "mutation ran during an evaluation");
            // An evaluation that starts later runs after the waiting mutation.
            let late = s.spawn(|| e.evaluate_with(&[key("late")], &opts(true, 1)));
            std::thread::sleep(std::time::Duration::from_millis(10));
            assert_eq!(w.calls_for("late"), 0);
            release.open();
            assert_eq!(val(&eval.join().unwrap(), "top"), 1);
            m.join().unwrap();
            let late = late.join().unwrap();
            assert_eq!((val(&late, "late"), late.version), (3, 2));
        });
    }
}

#[test]
fn a_transient_error_is_retried_without_disturbing_running_evaluations() {
    let w = World::new(vec![
        ("flaky", Def::TransientFail("net")),
        ("slow", Def::Leaf(1)),
        ("a", Def::SeqSum(vec!["slow"])),
    ]);
    let (started, release) = (Arc::new(Latch::default()), Arc::new(Latch::default()));
    let e = hooked(&w, vec![("slow", rendezvous(&started, &release))]);
    std::thread::scope(|s| {
        let a = s.spawn(|| e.evaluate_with(&[key("flaky"), key("a")], &opts(true, 1)));
        started.wait();
        // `flaky` failed in the running evaluation: a later one waits for that and retries.
        let again = s.spawn(|| e.evaluate_with(&[key("flaky")], &opts(true, 1)));
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!again.is_finished());
        w.set("flaky", Def::Leaf(9));
        release.open();
        let a = a.join().unwrap();
        assert_eq!(a.errors[&key("flaky")].message, "net");
        assert_eq!(val(&a, "a"), 1);
        assert_eq!(val(&again.join().unwrap(), "flaky"), 9);
    });
}

#[test]
fn a_cycle_across_evaluations_is_reported_by_each() {
    for (kg_x, kg_y) in [(true, true), (true, false), (false, true), (false, false)] {
        let w = World::new(vec![
            ("above_x", Def::Sum(vec!["x"])),
            ("x", Def::Sum(vec!["y"])),
            ("y", Def::Sum(vec!["x"])),
            ("above_y", Def::Sum(vec!["y"])),
        ]);
        let (lx, ly) = (Arc::new(Latch::default()), Arc::new(Latch::default()));
        // Both halves of the cycle are owned by different evaluations.
        let e = hooked(
            &w,
            vec![("x", rendezvous(&lx, &ly)), ("y", rendezvous(&ly, &lx))],
        );
        std::thread::scope(|s| {
            let x = s.spawn(|| e.evaluate_with(&[key("above_x")], &opts(kg_x, 2)));
            let y = s.spawn(|| e.evaluate_with(&[key("above_y")], &opts(kg_y, 2)));
            for (r, root) in [(x, "above_x"), (y, "above_y")] {
                let r = r.join().unwrap();
                assert!(r.values.is_empty());
                let (_, c) = r
                    .root_cycles
                    .iter()
                    .find(|(k, _)| *k == key(root))
                    .unwrap_or_else(|| panic!("{kg_x} {kg_y} {root}: {:?}", r.error_infos));
                assert_eq!(names(&c.cycle), ["x", "y"]);
                assert_eq!(c.path_to_cycle, [key(root)]);
            }
        });
    }
}

#[test]
fn cancelling_does_not_wait_for_nodes_of_other_evaluations() {
    let w = World::new(vec![
        ("shared", Def::Leaf(7)),
        ("a", Def::Sum(vec!["shared"])),
        ("b", Def::Sum(vec!["shared"])),
    ]);
    let (started, release) = (Arc::new(Latch::default()), Arc::new(Latch::default()));
    let e = hooked(&w, vec![("shared", rendezvous(&started, &release))]);
    let cancel = Arc::new(AtomicBool::new(false));
    std::thread::scope(|s| {
        let a = s.spawn(|| e.evaluate_with(&[key("a")], &opts(true, 1)));
        started.wait();
        let b = s.spawn(|| {
            e.evaluate_with(
                &[key("b")],
                &EvaluationOptions {
                    keep_going: true,
                    threads: 2,
                    cancel: Some(Arc::clone(&cancel)),
                },
            )
        });
        while w.calls_for("b") == 0 {
            std::thread::yield_now();
        }
        cancel.store(true, Ordering::SeqCst);
        assert!(b.join().unwrap().aborted);
        assert!(!a.is_finished());
        release.open();
        assert_eq!(val(&a.join().unwrap(), "a"), 7);
    });
}

#[test]
fn concurrent_evaluations_share_the_worker_budget() {
    const EVALUATIONS: usize = 6;
    const THREADS: usize = 4;
    struct Busy(AtomicUsize, AtomicUsize);
    impl SkyFunction for Busy {
        fn compute(
            &self,
            _: &SkyKey,
            _: &mut Environment<'_>,
        ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
            let now = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            self.1.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(2));
            self.0.fetch_sub(1, Ordering::SeqCst);
            Ok(Some(Arc::new(Num(1))))
        }
    }
    let busy = Arc::new(Busy(AtomicUsize::new(0), AtomicUsize::new(0)));
    let mut e = InMemoryMemoizingEvaluator::new();
    e.register_function(T, Arc::clone(&busy) as Arc<dyn SkyFunction>);
    let roots = |i: usize| -> Vec<SkyKey> { (0..40).map(|n| key(&format!("{i}.{n}"))).collect() };
    // Alone, an evaluation uses all its threads and no more.
    assert_eq!(
        e.evaluate_with(&roots(99), &opts(true, THREADS))
            .values
            .len(),
        40
    );
    assert_eq!(busy.1.swap(0, Ordering::SeqCst), THREADS);
    std::thread::scope(|s| {
        for i in 0..EVALUATIONS {
            let (e, roots) = (&e, &roots);
            s.spawn(move || {
                let r = e.evaluate_with(&roots(i), &opts(true, THREADS));
                assert_eq!(r.values.len(), 40);
            });
        }
    });
    let peak = busy.1.load(Ordering::SeqCst);
    assert!(peak < EVALUATIONS + THREADS, "{peak} functions at once");
}

/// Random graphs with failures and cycles, evaluated by many threads with different options, give
/// the same values and failures as one evaluation at a time.
#[test]
fn concurrent_evaluations_agree_with_a_serial_one() {
    let name: Vec<&'static str> = (0..70)
        .map(|i| &*Box::leak(format!("n{i}").into_boxed_str()))
        .collect();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut rand = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for round in 0..150 {
        // Incremental rounds have no failure-tolerant nodes, whose value after an invalidation
        // depends on how their dependencies were re-checked.
        let incremental = round % 2 == 1;
        let mut defs: Vec<(&'static str, Def)> = Vec::new();
        for (i, n) in name.iter().enumerate() {
            // The first nodes may form cycles; the others only depend on earlier nodes.
            let limit = if i < 20 { 20 } else { i };
            let deps: Vec<&'static str> = (0..1 + rand(3)).map(|_| name[rand(limit)]).collect();
            let def = match rand(20) {
                _ if i % 20 < 8 => Def::Leaf(i as i64),
                0 => Def::Fail("boom"),
                1..=5 if i >= 20 && !incremental => Def::Tolerant(deps),
                6..=10 => Def::SeqSum(deps),
                _ => Def::Sum(deps),
            };
            defs.push((n, def));
        }
        let w = World::new(defs);
        let e = evaluator(&w);
        for step in 0..if incremental { 4 } else { 1 } {
            if step > 0 {
                let leaf = name[[0, 1, 21, 22, 41][rand(5)]];
                w.set(leaf, Def::Leaf(1000 + step));
                e.invalidate(&[key(leaf)]);
            }
            let expected = evaluator(&w).evaluate_with(
                &name.iter().map(|n| key(n)).collect::<Vec<_>>(),
                &opts(true, 1),
            );
            let jobs: Vec<(Vec<SkyKey>, EvaluationOptions)> = (0..8)
                .map(|_| {
                    let roots = (0..1 + rand(4)).map(|_| key(name[rand(70)])).collect();
                    (roots, opts(rand(3) > 0, 1 + rand(3)))
                })
                .collect();
            w.clear_calls();
            std::thread::scope(|s| {
                for (roots, o) in &jobs {
                    let (e, expected) = (&e, &expected);
                    s.spawn(move || {
                        let r = e.evaluate_with(roots, o);
                        let mut failing = false;
                        for k in roots {
                            let want = expected.get::<Num>(k);
                            failing |= want.is_none();
                            if o.keep_going || r.values.contains_key(k) {
                                assert_eq!(r.get::<Num>(k), want, "{k}");
                                assert_eq!(r.errors.contains_key(k), want.is_none(), "{k}");
                            }
                        }
                        if o.keep_going {
                            assert!(!r.aborted);
                        } else if r.aborted {
                            assert!(r.has_error());
                        } else {
                            assert!(!failing);
                            assert!(roots.iter().all(|k| r.values.contains_key(k)));
                        }
                    });
                }
            });
            // Nothing is left behind: a serial evaluation of everything still agrees.
            let after = e.evaluate_with(
                &name.iter().map(|n| key(n)).collect::<Vec<_>>(),
                &opts(true, 1),
            );
            for n in &name {
                let k = key(n);
                assert_eq!(after.get::<Num>(&k), expected.get::<Num>(&k), "{k}");
            }
        }
    }
}
