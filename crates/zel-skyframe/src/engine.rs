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

//! The incremental evaluation engine (`InMemoryMemoizingEvaluator` + `ParallelEvaluator`).
//!
//! Faithful to Bazel's model:
//!
//! * **Versioned nodes.** Each node remembers the version at which its value last *changed*
//!   (`last_changed`) and the version at which it was last *evaluated/verified*
//!   (`last_evaluated`). An `evaluate` call that starts while no other one runs gets a fresh,
//!   increased graph version; calls that overlap it share that version (see below).
//! * **Dirty/rebuild lifecycle.** Invalidating a key marks it `NeedsRebuild` and all of its
//!   transitive reverse dependencies `CheckDependencies`. During evaluation a
//!   `CheckDependencies` node re-evaluates its previous dependency groups *in order*; if none
//!   of them changed after the node's `last_evaluated`, the node is verified clean without
//!   running its function; otherwise it is rebuilt.
//! * **Change pruning.** A rebuilt node whose new value equals the old one keeps its
//!   `last_changed`, so its reverse dependencies are verified clean instead of rebuilt.
//! * **Restarts.** A function that needs a missing dependency returns `Ok(None)`; the engine
//!   evaluates the missing deps (in parallel) and re-runs the function from scratch.
//! * **Parallel evaluation** on a pool of worker threads; function bodies run outside the
//!   graph lock.
//! * **Concurrent evaluations.** Several `evaluate` calls may run at once over the shared graph.
//!   Each has its own run state (ready queue, abort flag, failures, statistics). An unfinished
//!   node is owned by exactly one run; other runs that need it wait for it and then read it like
//!   any cached node, so an error or abort never leaks into another run. A run that aborts hands
//!   the nodes others still wait for over to them. Everything that dirties or removes nodes
//!   ([`InMemoryMemoizingEvaluator::invalidate`], `focus`, ...) waits until no evaluation runs.
//!   Hence a node that completed stays valid until the last overlapping evaluation ends, which is
//!   what makes a shared version sound: a dependency can only change after its dependents were
//!   evaluated if an exclusive operation came in between, and the next evaluation then has a
//!   higher version.
//! * **Errors.** `keep_going` mode finishes every independent subgraph; without it the first
//!   error aborts the evaluation. Errors bubble to reverse dependencies unless they request the
//!   dependency with `get_value_or_error`.
//! * **Cycles.** When evaluation stalls with unfinished nodes the engine runs a DFS over the
//!   waiting graph, reports `CycleInfo`s (path to cycle + cycle) and fails the involved nodes.

use crate::cycles::CycleInfo;
use crate::{SkyFunction, SkyFunctionError, SkyFunctionName, SkyKey, SkyValue};
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

pub type Version = u64;

/// Error state of a node (`ErrorInfo`).
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorInfo {
    /// The originating function error (`None` for a pure cycle).
    pub error: Option<SkyFunctionError>,
    /// Keys whose functions produced the underlying error.
    pub root_causes: Vec<SkyKey>,
    pub cycles: Vec<CycleInfo>,
    pub directly_transient: bool,
    pub transitively_transient: bool,
    pub catastrophic: bool,
}

impl ErrorInfo {
    pub fn from_error(key: &SkyKey, e: SkyFunctionError) -> Self {
        let transient = e.transient;
        let catastrophic = e.catastrophic;
        Self {
            error: Some(e),
            root_causes: vec![key.clone()],
            cycles: vec![],
            directly_transient: transient,
            transitively_transient: transient,
            catastrophic,
        }
    }

    pub fn from_cycle(path_to_cycle: Vec<SkyKey>, cycle: Vec<SkyKey>) -> Self {
        let root_causes = cycle.first().cloned().into_iter().collect();
        let cycles = CycleInfo::normalize_cycle(path_to_cycle, cycle)
            .into_iter()
            .collect();
        Self {
            error: None,
            root_causes,
            cycles,
            directly_transient: false,
            transitively_transient: false,
            catastrophic: false,
        }
    }

    pub fn message(&self) -> String {
        match (&self.error, self.cycles.first()) {
            (Some(e), _) => e.message.clone(),
            (None, Some(_)) => "cycle in dependency graph".to_string(),
            _ => "unknown error".to_string(),
        }
    }

    pub fn is_directly_transient(&self) -> bool {
        self.directly_transient
    }

    pub fn is_transitively_transient(&self) -> bool {
        self.transitively_transient
    }

    pub fn is_transient(&self) -> bool {
        self.transitively_transient
    }

    pub fn is_catastrophic(&self) -> bool {
        self.catastrophic || self.error.as_ref().map(|e| e.catastrophic).unwrap_or(false)
    }

    /// Error of `parent` caused by the failure of one or more dependencies
    /// (`ErrorInfo.fromChildErrors`): prefers the first non-cycle exception, OR-merges
    /// `transitively_transient` and `catastrophic` across all failed children, and marks
    /// `directly_transient = false`.
    pub fn from_child_errors<'a, I>(parent: &SkyKey, children: I) -> Self
    where
        I: IntoIterator<Item = &'a ErrorInfo>,
    {
        let mut first_error: Option<SkyFunctionError> = None;
        let mut root_causes: Vec<SkyKey> = Vec::new();
        let mut cycles: Vec<CycleInfo> = Vec::new();
        let mut transitively_transient = false;
        let mut catastrophic = false;

        for child in children {
            if first_error.is_none() && child.error.is_some() {
                first_error = child.error.clone();
            }
            if child.is_transitively_transient() {
                transitively_transient = true;
            }
            if child.is_catastrophic() {
                catastrophic = true;
            }
            for rc in &child.root_causes {
                if !root_causes.contains(rc) {
                    root_causes.push(rc.clone());
                }
            }
            cycles.extend(CycleInfo::prepare_cycles(parent, &child.cycles));
        }
        if let Some(err) = first_error.as_mut() {
            if catastrophic {
                err.catastrophic = true;
            }
        }
        Self {
            error: first_error,
            root_causes,
            cycles,
            directly_transient: false,
            transitively_transient,
            catastrophic,
        }
    }

    /// Error of `parent` caused by the failure of its dependency `child`.
    fn bubbled(parent: &SkyKey, child: &ErrorInfo) -> Self {
        Self::from_child_errors(parent, std::iter::once(child))
    }
}

#[derive(Clone)]
enum NodeValue {
    Value(Arc<dyn SkyValue>),
    Error(ErrorInfo),
}

impl NodeValue {
    fn same_as(&self, other: &NodeValue) -> bool {
        match (self, other) {
            (NodeValue::Value(a), NodeValue::Value(b)) => {
                !a.is_not_comparable() && !b.is_not_comparable() && a.eq_value(b.as_ref())
            }
            (NodeValue::Error(a), NodeValue::Error(b)) => {
                !a.is_transitively_transient() && !b.is_transitively_transient() && a == b
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dirty {
    Clean,
    /// Some dependency may have changed.
    CheckDeps,
    /// The node itself was invalidated (or never evaluated).
    NeedsRebuild,
}

struct Node {
    value: Option<NodeValue>,
    last_changed: Version,
    last_evaluated: Version,
    /// Direct deps of the last evaluation, in request groups (a group is one `get_values` call).
    deps: Vec<Vec<SkyKey>>,
    rdeps: HashSet<SkyKey>,
    dirty: Dirty,
}

impl Node {
    fn new() -> Self {
        Self {
            value: None,
            last_changed: 0,
            last_evaluated: 0,
            deps: vec![],
            rdeps: HashSet::new(),
            dirty: Dirty::NeedsRebuild,
        }
    }
    fn is_done(&self) -> bool {
        self.value.is_some() && self.dirty == Dirty::Clean
    }
}

/// Result of `InMemoryMemoizingEvaluator::graph_stats`: counts per SkyFunction since the previous call.
#[derive(Debug, Default, Clone)]
pub struct GraphStats {
    pub node_count: usize,
    pub evaluated: std::collections::BTreeMap<&'static str, i64>,
    pub changed: std::collections::BTreeMap<&'static str, i64>,
    /// Nodes re-evaluated whose value changed (`EvaluationStats.built()`).
    pub built: std::collections::BTreeMap<&'static str, i64>,
    /// Nodes re-evaluated or verified whose value stayed equal (`EvaluationStats.cleaned()`).
    pub cleaned: std::collections::BTreeMap<&'static str, i64>,
    /// Nodes dirtied since the previous `graph_stats` call (`EvaluationStats.dirtied()`).
    pub dirtied: std::collections::BTreeMap<&'static str, i64>,
}

#[derive(Default)]
struct Graph {
    nodes: HashMap<SkyKey, Node>,
    /// Per-function counts accumulated over every evaluation since the last `graph_stats`
    /// (a command evaluates several times, and a cached evaluation still advances the version).
    tally: GraphStats,
}

impl Graph {
    fn mark_dirty(&mut self, keys: &[SkyKey], rebuild: bool) -> usize {
        let mut n = 0;
        let mut stack: Vec<(SkyKey, bool)> = keys.iter().map(|k| (k.clone(), rebuild)).collect();
        while let Some((k, rb)) = stack.pop() {
            let Some(node) = self.nodes.get_mut(&k) else {
                continue;
            };
            let target = if rb {
                Dirty::NeedsRebuild
            } else {
                Dirty::CheckDeps
            };
            // Already (at least as) dirty nodes have already propagated to their rdeps.
            let already = matches!(
                (node.dirty, target),
                (Dirty::NeedsRebuild, _) | (Dirty::CheckDeps, Dirty::CheckDeps)
            );
            if already && node.value.is_some() {
                continue;
            }
            if node.dirty == Dirty::Clean {
                // Only a clean node is newly dirtied; an upgrade to NeedsRebuild is not recounted.
                *self.tally.dirtied.entry(k.function_name().0).or_insert(0) += 1;
            }
            if node.dirty == Dirty::Clean || target == Dirty::NeedsRebuild {
                node.dirty = target;
            }
            n += 1;
            for r in &node.rdeps {
                stack.push((r.clone(), false));
            }
        }
        n
    }
}

/// Per-evaluation statistics (used by tests and `--noshow_progress`-style summaries).
#[derive(Debug, Default, Clone)]
pub struct EvaluationStats {
    /// Keys whose function ran to completion (value or error) in this evaluation.
    pub evaluated: Vec<SkyKey>,
    /// Keys verified clean without running their function (dirty, but no dep changed).
    pub cleaned: Vec<SkyKey>,
    /// Function invocations including restarts.
    pub function_calls: usize,
    /// Rebuilt nodes whose new value equalled the old one (change pruning).
    pub pruned: Vec<SkyKey>,
    /// Rebuilt nodes whose value changed, with the dependencies that changed since their
    /// previous evaluation.
    pub changed: Vec<EvaluationChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluationChange {
    pub key: SkyKey,
    pub changed_deps: Vec<SkyKey>,
}

#[derive(Debug)]
pub struct EvaluationResult {
    /// Values of the requested root keys that evaluated successfully.
    pub values: HashMap<SkyKey, Arc<dyn SkyValue>>,
    /// Errors of root keys (and of the originating failing keys).
    pub errors: HashMap<SkyKey, SkyFunctionError>,
    /// Full error information for every key that failed in this evaluation.
    pub error_infos: HashMap<SkyKey, ErrorInfo>,
    /// Cycles (closed: first key repeated at the end) for backward compatibility.
    pub cycles: Vec<Vec<SkyKey>>,
    /// Cycle information per root key.
    pub root_cycles: Vec<(SkyKey, CycleInfo)>,
    pub stats: EvaluationStats,
    /// Graph version of the evaluation (shared by evaluations that overlap in time).
    pub version: Version,
    pub aborted: bool,
    pub catastrophic: bool,
}

impl EvaluationResult {
    pub fn has_error(&self) -> bool {
        !self.errors.is_empty() || !self.cycles.is_empty() || !self.error_infos.is_empty()
    }

    pub fn get<T: SkyValue>(&self, key: &SkyKey) -> Option<&T> {
        self.values.get(key)?.downcast_ref::<T>()
    }
}

/// Options for one evaluation (`EvaluationContext`).
#[derive(Clone)]
pub struct EvaluationOptions {
    pub keep_going: bool,
    /// Worker threads of this evaluation. Concurrent evaluations share a budget: each may always
    /// have one worker, and may add another only while fewer than `threads - 1` such additional
    /// workers exist in all evaluations together.
    pub threads: usize,
    /// Set to abort a running evaluation (Ctrl-C).
    pub cancel: Option<Arc<AtomicBool>>,
}

impl Default for EvaluationOptions {
    fn default() -> Self {
        Self {
            keep_going: true,
            threads: std::thread::available_parallelism()
                .map(std::num::NonZero::get)
                .unwrap_or(4)
                .min(32),
            cancel: None,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Environment

pub(crate) enum Lookup {
    Value(Arc<dyn SkyValue>),
    Error(ErrorInfo),
    Missing,
}

pub(crate) trait DepLookup {
    fn lookup(&self, key: &SkyKey) -> Lookup;
}

/// `SkyFunction.Environment`: request dependencies; missing ones make the function restart.
pub struct Environment<'a> {
    lookup: &'a dyn DepLookup,
    groups: Vec<Vec<SkyKey>>,
    seen: HashSet<SkyKey>,
    handled: HashSet<SkyKey>,
    missing: Vec<SkyKey>,
    error_deps: Vec<(SkyKey, ErrorInfo)>,
    values_missing: bool,
}

impl<'a> Environment<'a> {
    pub(crate) fn new(lookup: &'a dyn DepLookup) -> Self {
        Self {
            lookup,
            groups: Vec::new(),
            seen: HashSet::new(),
            handled: HashSet::new(),
            missing: Vec::new(),
            error_deps: Vec::new(),
            values_missing: false,
        }
    }

    fn request(
        &mut self,
        keys: &[SkyKey],
        or_error: bool,
    ) -> Vec<Result<Option<Arc<dyn SkyValue>>, SkyFunctionError>> {
        let mut group = Vec::new();
        for k in keys {
            if self.seen.insert(k.clone()) {
                group.push(k.clone());
            }
        }
        if !group.is_empty() {
            self.groups.push(group);
        }
        if or_error {
            for k in keys {
                self.handled.insert(k.clone());
            }
        }
        keys.iter()
            .map(|k| match self.lookup.lookup(k) {
                Lookup::Value(v) => Ok(Some(v)),
                Lookup::Error(info) => {
                    if or_error {
                        Err(info
                            .error
                            .clone()
                            .unwrap_or_else(|| SkyFunctionError::persistent(info.message())))
                    } else {
                        self.values_missing = true;
                        self.error_deps.push((k.clone(), info));
                        Ok(None)
                    }
                }
                Lookup::Missing => {
                    self.values_missing = true;
                    if !self.missing.contains(k) {
                        self.missing.push(k.clone());
                    }
                    Ok(None)
                }
            })
            .collect()
    }

    /// Requests one dependency; `None` if it is not (yet) available.
    pub fn get_value(&mut self, key: &SkyKey) -> Option<Arc<dyn SkyValue>> {
        self.request(std::slice::from_ref(key), false)
            .pop()
            .and_then(|r| r.ok().flatten())
    }

    /// Requests several dependencies at once (they are evaluated in parallel).
    pub fn get_values(&mut self, keys: &[SkyKey]) -> Vec<Option<Arc<dyn SkyValue>>> {
        self.request(keys, false)
            .into_iter()
            .map(|r| r.ok().flatten())
            .collect()
    }

    /// `getValueOrThrow`: a failed dependency is returned as `Err` instead of failing this node.
    pub fn get_value_or_error(
        &mut self,
        key: &SkyKey,
    ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
        self.request(std::slice::from_ref(key), true).pop().unwrap()
    }

    pub fn values_missing(&self) -> bool {
        self.values_missing
    }

    /// Flat list of requested keys (compat helper).
    pub fn into_requested_deps(self) -> Vec<SkyKey> {
        self.groups.into_iter().flatten().collect()
    }
}

// ---------------------------------------------------------------------------------------
// Evaluator

/// Identifies one running `evaluate` call.
type RunId = u64;

/// An unfinished node that some evaluation is working on.
#[derive(Default)]
struct Inflight {
    /// The evaluation that evaluates this node.
    run: RunId,
    /// Evaluations (including possibly `run`) that requested this node as a root.
    root_of: Vec<RunId>,
    /// Non-empty exactly when the node is blocked; otherwise it is `running` or in the ready
    /// queue of `run`.
    waiting_on: Vec<SkyKey>,
    handled: HashSet<SkyKey>,
    running: bool,
    /// Dependency groups requested by the attempt that is now waiting (recorded as the node's
    /// deps if the node ends up failing, so a later fix of the cause re-dirties it).
    groups: Vec<Vec<SkyKey>>,
}

/// Condition variables of one evaluation; both are used with the evaluator's `core` mutex.
#[derive(Default)]
struct RunSignals {
    /// Wakes idle workers.
    work: Condvar,
    /// Wakes the thread that called `evaluate`, which spawns workers and detects the end.
    supervisor: Condvar,
}

/// State of one running evaluation.
struct RunState {
    signals: Arc<RunSignals>,
    ready: VecDeque<SkyKey>,
    /// Nodes in `Core::inflight` owned by this evaluation.
    owned: usize,
    /// Roots that are not done yet, whichever evaluation owns them.
    pending_roots: usize,
    /// Workers processing a node.
    active: usize,
    /// Workers waiting for a node, or just spawned.
    idle: usize,
    workers: usize,
    threads: usize,
    /// Idle workers asked to exit so that another evaluation can have a worker.
    shed: usize,
    /// The supervisor wanted another worker, but the shared budget was used up.
    denied: bool,
    roots: Vec<SkyKey>,
    done: bool,
    aborted: bool,
    catastrophic: bool,
    keep_going: bool,
    stats: EvaluationStats,
    failed: HashMap<SkyKey, ErrorInfo>,
    cycle_checked: bool,
}

struct Core {
    graph: Graph,
    /// Graph version of the latest evaluation.
    version: Version,
    runs: HashMap<RunId, RunState>,
    next_run: RunId,
    /// Unfinished nodes of all evaluations.
    inflight: HashMap<SkyKey, Inflight>,
    /// dep key -> in-flight keys (of any evaluation) waiting for it.
    waiters: HashMap<SkyKey, Vec<SkyKey>>,
    /// Workers beyond the first one of each evaluation.
    extra_workers: usize,
    /// Threads waiting until no evaluation runs; new evaluations let them go first.
    exclusive_waiting: usize,
    transient_errors: HashSet<SkyKey>,
    /// Changes accumulated by every evaluation since the last [`InMemoryMemoizingEvaluator::reset_change_log`]
    /// (`dump --skyframe=changed` reports on the whole command, which evaluates several times).
    change_log: ChangeLog,
}

impl RunState {
    /// No worker processes a node and none is ready: finished, stalled, or waiting for nodes of
    /// other evaluations.
    fn is_quiescent(&self) -> bool {
        self.active == 0 && self.ready.is_empty()
    }

    fn wants_worker(&self) -> bool {
        self.ready.len() > self.idle && self.workers < self.threads
    }

    /// Aborts because of `err` of `key`.
    fn abort_with(&mut self, key: &SkyKey, err: &ErrorInfo) {
        self.failed.insert(key.clone(), err.clone());
        self.aborted = true;
        if err.is_catastrophic() {
            self.catastrophic = true;
        }
    }

    /// Records that `key` failed in this evaluation, aborting it if the options say so.
    fn record_failure(&mut self, key: &SkyKey, err: &ErrorInfo) {
        if !self.keep_going || err.is_catastrophic() {
            self.abort_with(key, err);
        } else {
            self.failed.insert(key.clone(), err.clone());
        }
    }
}

impl Core {
    fn run(&mut self, id: RunId) -> &mut RunState {
        self.runs.get_mut(&id).unwrap()
    }

    fn may_add_worker(&self, run: &RunState) -> bool {
        run.workers == 0 || self.extra_workers + 1 < run.threads
    }

    /// Wakes whoever can process the ready nodes of `id`. Called after adding ready nodes for
    /// another thread, and after taking one while more are left.
    fn kick(&self, id: RunId) {
        let run = &self.runs[&id];
        if run.ready.is_empty() {
            return;
        }
        if run.idle > 0 {
            run.signals.work.notify_one();
        }
        if run.wants_worker() && (!run.denied || self.may_add_worker(run)) {
            run.signals.supervisor.notify_one();
        }
    }

    /// Tells `id` that another evaluation changed something it waits for.
    fn nudge(&self, id: RunId) {
        self.kick(id);
        let run = &self.runs[&id];
        if run.aborted || run.is_quiescent() {
            run.signals.supervisor.notify_one();
        }
    }

    /// Asks an idle worker of an evaluation other than `id` to exit, freeing its place.
    fn reclaim_idle_worker(&mut self, id: RunId) {
        let idle = self.runs.iter_mut().find(|(other, r)| {
            **other != id && r.workers > 1 && r.idle > r.shed && r.ready.is_empty()
        });
        if let Some((_, r)) = idle {
            r.shed += 1;
            r.signals.work.notify_one();
        }
    }

    /// An evaluation that has ready nodes but was denied another worker.
    fn denied_run(&self) -> Option<&RunState> {
        self.runs.values().find(|r| r.denied && r.wants_worker())
    }

    /// `waiter` no longer waits for `dep`.
    fn remove_waiter(&mut self, dep: &SkyKey, waiter: &SkyKey) {
        if let Some(ws) = self.waiters.get_mut(dep) {
            ws.retain(|w| w != waiter);
            if ws.is_empty() {
                self.waiters.remove(dep);
            }
        }
    }

    /// Takes `key` off the waiting lists of everything it waits for.
    fn stop_waiting(&mut self, key: &SkyKey) {
        let deps = self
            .inflight
            .get_mut(key)
            .map(|i| std::mem::take(&mut i.waiting_on))
            .unwrap_or_default();
        for d in &deps {
            self.remove_waiter(d, key);
        }
    }

    /// Dependencies to record for the blocked node `key` if it fails now.
    fn blocked_groups(&self, key: &SkyKey) -> Vec<Vec<SkyKey>> {
        match self.inflight.get(key) {
            Some(i) if !i.groups.is_empty() => i.groups.clone(),
            _ => self
                .graph
                .nodes
                .get(key)
                .map(|n| n.deps.clone())
                .unwrap_or_default(),
        }
    }
}

/// Evaluation-level change report accumulated over one command.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChangeLog {
    /// Nodes whose value changed, with the dependencies that changed since their last evaluation.
    pub changed: Vec<EvaluationChange>,
    /// Rebuilt nodes that evaluated to an equal value, which stopped the invalidation.
    pub pruned: Vec<SkyKey>,
}

/// Result of [`InMemoryMemoizingEvaluator::focus`] (`SkyframeFocuser`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[must_use]
pub struct FocusResult {
    /// Active leaves and everything that transitively depends on them (kept in full).
    pub working_set: Vec<SkyKey>,
    /// Direct dependencies of the working set outside of it, kept as value-only leaves.
    pub frontier: Vec<SkyKey>,
    /// Number of nodes swept from the graph.
    pub removed: usize,
}

struct LookupView<'a> {
    core: &'a Mutex<Core>,
}

impl DepLookup for LookupView<'_> {
    fn lookup(&self, key: &SkyKey) -> Lookup {
        let core = self.core.lock().unwrap();
        match core.graph.nodes.get(key) {
            Some(n) if n.is_done() => match n.value.as_ref().unwrap() {
                NodeValue::Value(v) => Lookup::Value(Arc::clone(v)),
                NodeValue::Error(e) => Lookup::Error(e.clone()),
            },
            _ => Lookup::Missing,
        }
    }
}

/// Incremental memoizing evaluator (`InMemoryMemoizingEvaluator`) with a parallel evaluator.
pub struct InMemoryMemoizingEvaluator {
    functions: HashMap<SkyFunctionName, Arc<dyn SkyFunction>>,
    core: Mutex<Core>,
    /// Signalled when the last evaluation ends and when the last exclusive operation got its turn.
    gate: Condvar,
    pub options: Mutex<EvaluationOptions>,
}

/// A successful, clean graph entry and its recorded edges at the time of a snapshot.
#[derive(Clone)]
pub struct GraphSnapshotEntry {
    pub value: Arc<dyn SkyValue>,
    pub direct_deps: Vec<SkyKey>,
    pub reverse_deps: Vec<SkyKey>,
    pub last_changed: Version,
}

impl Default for InMemoryMemoizingEvaluator {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryMemoizingEvaluator {
    pub fn new() -> Self {
        Self {
            functions: HashMap::new(),
            core: Mutex::new(Core {
                graph: Graph::default(),
                version: 0,
                runs: HashMap::new(),
                next_run: 0,
                inflight: HashMap::new(),
                waiters: HashMap::new(),
                extra_workers: 0,
                exclusive_waiting: 0,
                transient_errors: HashSet::new(),
                change_log: ChangeLog::default(),
            }),
            gate: Condvar::new(),
            options: Mutex::new(EvaluationOptions::default()),
        }
    }

    pub fn register_function(
        &mut self,
        name: SkyFunctionName,
        func: Arc<dyn SkyFunction>,
    ) -> &mut Self {
        self.functions.insert(name, func);
        self
    }

    /// Waits until no evaluation runs and keeps new ones out while the guard is held. Must not be
    /// called from a SkyFunction, whose own evaluation would never end.
    fn exclusive(&self) -> MutexGuard<'_, Core> {
        self.wait_until_idle(self.core.lock().unwrap())
    }

    fn wait_until_idle<'a>(&'a self, mut core: MutexGuard<'a, Core>) -> MutexGuard<'a, Core> {
        if core.runs.is_empty() {
            return core;
        }
        core.exclusive_waiting += 1;
        while !core.runs.is_empty() {
            core = self.gate.wait(core).unwrap();
        }
        core.exclusive_waiting -= 1;
        self.gate.notify_all();
        core
    }

    /// Graph version of the latest evaluation.
    pub fn version(&self) -> Version {
        self.core.lock().unwrap().version
    }

    pub fn node_count(&self) -> usize {
        self.core.lock().unwrap().graph.nodes.len()
    }

    /// Total number of dependency edges (node -> direct dep) in the graph.
    pub fn edge_count(&self) -> usize {
        self.core
            .lock()
            .unwrap()
            .graph
            .nodes
            .values()
            .map(|n| n.deps.iter().map(std::vec::Vec::len).sum::<usize>())
            .sum()
    }

    pub fn contains(&self, key: &SkyKey) -> bool {
        self.core.lock().unwrap().graph.nodes.contains_key(key)
    }

    /// Whether `key` currently holds a clean value (not dirty).
    pub fn is_clean(&self, key: &SkyKey) -> bool {
        self.core
            .lock()
            .unwrap()
            .graph
            .nodes
            .get(key)
            .map(Node::is_done)
            .unwrap_or(false)
    }

    pub fn keys_with_function(&self, name: SkyFunctionName) -> Vec<SkyKey> {
        self.core
            .lock()
            .unwrap()
            .graph
            .nodes
            .keys()
            .filter(|k| k.function_name() == name)
            .cloned()
            .collect()
    }

    /// Per-function counts of the nodes (re)evaluated and changed by the last completed
    /// evaluation (`EvaluationStats.evaluated()` / `changed()`), plus the graph size.
    pub fn graph_stats(&self) -> GraphStats {
        let mut core = self.core.lock().unwrap();
        let mut stats = std::mem::take(&mut core.graph.tally);
        stats.node_count = core.graph.nodes.len();
        stats
    }

    /// Starts a new command's evaluation/change counts. Dirtied counts are kept: the dirtying
    /// that precedes a command's evaluation belongs to that command.
    pub fn reset_run_stats(&self) {
        let mut core = self.exclusive();
        let dirtied = std::mem::take(&mut core.graph.tally.dirtied);
        core.graph.tally = GraphStats {
            dirtied,
            ..Default::default()
        };
    }

    /// Returns total and completed node counts by SkyFunction in one graph traversal.
    pub fn function_counts(
        &self,
        names: &[SkyFunctionName],
    ) -> HashMap<SkyFunctionName, (usize, usize)> {
        let core = self.core.lock().unwrap();
        let mut counts: HashMap<_, _> = names.iter().map(|name| (*name, (0, 0))).collect();
        for (key, node) in &core.graph.nodes {
            if let Some((total, done)) = counts.get_mut(&key.function_name()) {
                *total += 1;
                if node.is_done() {
                    *done += 1;
                }
            }
        }
        counts
    }

    /// Direct dependencies recorded for `key` (flattened, request order).
    pub fn direct_deps(&self, key: &SkyKey) -> Vec<SkyKey> {
        self.core
            .lock()
            .unwrap()
            .graph
            .nodes
            .get(key)
            .map(|n| n.deps.iter().flatten().cloned().collect())
            .unwrap_or_default()
    }

    pub fn reverse_deps(&self, key: &SkyKey) -> Vec<SkyKey> {
        self.core
            .lock()
            .unwrap()
            .graph
            .nodes
            .get(key)
            .map(|n| n.rdeps.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Injects (or updates) a value for a node that has no function (`Injectable.inject`).
    /// A changed value dirties all reverse dependencies.
    pub fn inject_precomputed(&self, key: SkyKey, value: Arc<dyn SkyValue>) {
        let mut core = self.exclusive();
        let next = core.version + 1;
        let node = core
            .graph
            .nodes
            .entry(key.clone())
            .or_insert_with(Node::new);
        let changed = match &node.value {
            Some(NodeValue::Value(old)) => !old.eq_value(value.as_ref()),
            _ => true,
        };
        if changed {
            node.value = Some(NodeValue::Value(value));
            node.last_changed = next;
            node.last_evaluated = next;
            node.dirty = Dirty::Clean;
            let rdeps: Vec<SkyKey> = node.rdeps.iter().cloned().collect();
            // A changed injected value is a changed value, but nothing was built or evaluated.
            *core
                .graph
                .tally
                .changed
                .entry(key.function_name().0)
                .or_insert(0) += 1;
            core.graph.mark_dirty(&rdeps, false);
        } else {
            node.dirty = Dirty::Clean;
        }
    }

    /// Updates the stored value of an existing precomputed node without advancing `last_changed`
    /// or dirtying reverse dependencies (used after a command flushes its own `MODULE.bazel.lock`
    /// so the subsequent command's `loading_signature` does not treat that self-write as an
    /// external edit).
    pub fn update_precomputed_silently(&self, key: SkyKey, value: Arc<dyn SkyValue>) {
        let mut core = self.exclusive();
        if let Some(node) = core.graph.nodes.get_mut(&key) {
            node.value = Some(NodeValue::Value(value));
            node.dirty = Dirty::Clean;
        }
    }

    /// Marks `keys` as changed externally (`NeedsRebuild`) and their transitive reverse
    /// dependencies as needing verification (`DirtyType.CHANGE`). Returns the number of nodes dirtied.
    /// Like every operation that dirties or removes nodes, waits for running evaluations.
    pub fn invalidate(&self, keys: &[SkyKey]) -> usize {
        let mut core = self.exclusive();
        core.graph.mark_dirty(keys, true)
    }

    /// Marks `keys` and their transitive reverse dependencies as needing dependency verification
    /// (`DirtyType.DIRTY` -> `CHECK_DEPENDENCIES`).
    pub fn mark_dirty(&self, keys: &[SkyKey]) -> usize {
        let mut core = self.exclusive();
        core.graph.mark_dirty(keys, false)
    }

    /// Marks `keys` for rewinding (`DirtyType.REWIND` -> `NEEDS_REBUILDING` without keeping the
    /// prior cached value for change pruning) and marks reverse dependencies `CheckDeps`.
    pub fn rewind(&self, keys: &[SkyKey]) -> usize {
        let mut core = self.exclusive();
        for k in keys {
            if let Some(node) = core.graph.nodes.get_mut(k) {
                node.value = None;
                node.last_evaluated = 0;
            }
            core.transient_errors.remove(k);
        }
        core.graph.mark_dirty(keys, true)
    }

    /// Deletes all nodes computed by the given functions (`--discard_analysis_cache`-style).
    /// Their remaining reverse dependencies are dirtied so they get rebuilt.
    pub fn delete_functions(&self, names: &[SkyFunctionName]) -> usize {
        let mut core = self.exclusive();
        let victims: Vec<SkyKey> = core
            .graph
            .nodes
            .keys()
            .filter(|k| names.contains(&k.function_name()))
            .cloned()
            .collect();
        let vset: HashSet<SkyKey> = victims.iter().cloned().collect();
        let mut survivors_dirty: Vec<SkyKey> = Vec::new();
        for k in &victims {
            if let Some(n) = core.graph.nodes.get(k) {
                survivors_dirty.extend(n.rdeps.iter().filter(|r| !vset.contains(*r)).cloned());
            }
        }
        // Remove edges from surviving deps to the victims.
        for k in &victims {
            let deps: Vec<SkyKey> = core
                .graph
                .nodes
                .get(k)
                .map(|n| n.deps.iter().flatten().cloned().collect())
                .unwrap_or_default();
            for d in deps {
                if let Some(dn) = core.graph.nodes.get_mut(&d) {
                    dn.rdeps.remove(k);
                }
            }
        }
        for k in &victims {
            core.graph.nodes.remove(k);
            core.transient_errors.remove(k);
        }
        // Rdeps lost a dependency: they must re-run to recompute it.
        core.graph.mark_dirty(&survivors_dirty, true);
        victims.len()
    }

    /// Changes recorded by all evaluations since the last [`Self::reset_change_log`].
    pub fn change_log(&self) -> ChangeLog {
        self.core.lock().unwrap().change_log.clone()
    }

    /// Starts a new change report (called at the start of every command).
    pub fn reset_change_log(&self) {
        self.exclusive().change_log = ChangeLog::default();
    }

    /// Skyfocus (`SkyframeFocuser`): keeps only the nodes a developer working on `is_active`
    /// leaves needs for incremental builds and drops the rest of the graph.
    ///
    /// The *working set* is every active node plus its transitive reverse dependencies. The
    /// *frontier* is the set of direct dependencies of the working set that are outside of it;
    /// they keep their values but lose their own dependency edges, so everything below them is
    /// swept. Returns the computed sets and the number of removed nodes.
    pub fn focus(&self, is_active: impl Fn(&SkyKey) -> bool) -> FocusResult {
        let mut core = self.exclusive();
        let mut working: HashSet<SkyKey> = core
            .graph
            .nodes
            .keys()
            .filter(|k| is_active(k))
            .cloned()
            .collect();
        let mut stack: Vec<SkyKey> = working.iter().cloned().collect();
        while let Some(k) = stack.pop() {
            let rdeps: Vec<SkyKey> = core.graph.nodes[&k].rdeps.iter().cloned().collect();
            for r in rdeps {
                if core.graph.nodes.contains_key(&r) && working.insert(r.clone()) {
                    stack.push(r);
                }
            }
        }
        let mut frontier: HashSet<SkyKey> = HashSet::new();
        for k in &working {
            for d in core.graph.nodes[k].deps.iter().flatten() {
                if !working.contains(d) && core.graph.nodes.contains_key(d) {
                    frontier.insert(d.clone());
                }
            }
        }
        let doomed: Vec<SkyKey> = core
            .graph
            .nodes
            .keys()
            .filter(|k| !working.contains(*k) && !frontier.contains(*k))
            .cloned()
            .collect();
        for k in &doomed {
            core.graph.nodes.remove(k);
            core.transient_errors.remove(k);
        }
        for k in &frontier {
            if let Some(n) = core.graph.nodes.get_mut(k) {
                n.deps.clear();
            }
        }
        // No surviving node may reference a swept node (frontier nodes lost all their deps).
        for n in core.graph.nodes.values_mut() {
            n.rdeps
                .retain(|r| working.contains(r) || frontier.contains(r));
        }
        let mut working_set: Vec<SkyKey> = working.into_iter().collect();
        let mut frontier: Vec<SkyKey> = frontier.into_iter().collect();
        working_set.sort();
        frontier.sort();
        FocusResult {
            working_set,
            frontier,
            removed: doomed.len(),
        }
    }

    /// Drops the entire graph (`clean` / `--discard_graph_edges`-style full reset).
    pub fn clear(&self) {
        let mut core = self.exclusive();
        core.graph = Graph::default();
        core.transient_errors.clear();
    }

    /// Keys of all nodes whose value was computed by one of the given functions.
    pub fn keys_by_function(&self, names: &[SkyFunctionName]) -> Vec<SkyKey> {
        self.core
            .lock()
            .unwrap()
            .graph
            .nodes
            .keys()
            .filter(|k| names.contains(&k.function_name()))
            .cloned()
            .collect()
    }

    /// Clean values of all nodes computed by the given functions.
    pub fn snapshot_values(&self, names: &[SkyFunctionName]) -> Vec<(SkyKey, Arc<dyn SkyValue>)> {
        let core = self.core.lock().unwrap();
        core.graph
            .nodes
            .iter()
            .filter(|(k, n)| names.contains(&k.function_name()) && n.is_done())
            .filter_map(|(k, n)| match n.value.as_ref()? {
                NodeValue::Value(v) => Some((k.clone(), Arc::clone(v))),
                _ => None,
            })
            .collect()
    }

    /// Keys of clean nodes computed by `names` for which `is_modified(key, value)` holds, evaluated
    /// on up to `threads` threads.
    ///
    /// Unlike [`snapshot_values`](Self::snapshot_values) this borrows the entries instead of cloning
    /// every key and value, and clones only the matching keys. The graph lock is held for the
    /// duration, so `is_modified` must not call back into the evaluator.
    pub fn par_filter_keys<F>(
        &self,
        names: &[SkyFunctionName],
        threads: usize,
        is_modified: F,
    ) -> Vec<SkyKey>
    where
        F: Fn(&SkyKey, &dyn SkyValue) -> bool + Sync,
    {
        let core = self.core.lock().unwrap();
        let nodes: Vec<(&SkyKey, &Arc<dyn SkyValue>)> = core
            .graph
            .nodes
            .iter()
            .filter(|(k, n)| names.contains(&k.function_name()) && n.is_done())
            .filter_map(|(k, n)| match n.value.as_ref()? {
                NodeValue::Value(v) => Some((k, v)),
                _ => None,
            })
            .collect();
        if nodes.is_empty() {
            return Vec::new();
        }
        let threads = threads.clamp(1, nodes.len());
        let chunk = nodes.len().div_ceil(threads);
        let out: Mutex<Vec<SkyKey>> = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for part in nodes.chunks(chunk) {
                let (out, is_modified) = (&out, &is_modified);
                s.spawn(move || {
                    let local: Vec<SkyKey> = part
                        .iter()
                        .filter(|(k, v)| is_modified(k, v.as_ref()))
                        .map(|(k, _)| (*k).clone())
                        .collect();
                    out.lock().unwrap().extend(local);
                });
            }
        });
        out.into_inner().unwrap()
    }

    /// Captures successful clean entries and their edges under a single graph lock.
    ///
    /// Edges can refer to entries omitted from the snapshot, such as failed or dirty nodes.
    pub fn snapshot_graph(&self) -> HashMap<SkyKey, GraphSnapshotEntry> {
        let core = self.core.lock().unwrap();
        core.graph
            .nodes
            .iter()
            .filter_map(|(key, node)| {
                if !node.is_done() {
                    return None;
                }
                let NodeValue::Value(value) = node.value.as_ref()? else {
                    return None;
                };
                Some((
                    key.clone(),
                    GraphSnapshotEntry {
                        value: Arc::clone(value),
                        direct_deps: node.deps.iter().flatten().cloned().collect(),
                        reverse_deps: node.rdeps.iter().cloned().collect(),
                        last_changed: node.last_changed,
                    },
                ))
            })
            .collect()
    }

    /// Value of a clean node, if any (`WalkableGraph.getValue`).
    pub fn peek(&self, key: &SkyKey) -> Option<Arc<dyn SkyValue>> {
        match self.core.lock().unwrap().graph.nodes.get(key) {
            Some(n) if n.is_done() => match n.value.as_ref()? {
                NodeValue::Value(v) => Some(Arc::clone(v)),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn get_value(&self, key: &SkyKey) -> Option<Arc<dyn SkyValue>> {
        self.peek(key)
    }

    /// Exception of a clean failed node (`WalkableGraph.getException`); returns `None` for
    /// missing, dirty, successful, or pure-cycle nodes.
    pub fn get_exception(&self, key: &SkyKey) -> Option<SkyFunctionError> {
        match self.core.lock().unwrap().graph.nodes.get(key) {
            Some(n) if n.is_done() => match n.value.as_ref()? {
                NodeValue::Error(info) => info.error.clone(),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn get_error_info(&self, key: &SkyKey) -> Option<ErrorInfo> {
        match self.core.lock().unwrap().graph.nodes.get(key) {
            Some(n) if n.is_done() => match n.value.as_ref()? {
                NodeValue::Error(info) => Some(info.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether `key` is a clean failed node carrying cycle information (`WalkableGraph.isCycle`).
    pub fn is_cycle(&self, key: &SkyKey) -> bool {
        match self.core.lock().unwrap().graph.nodes.get(key) {
            Some(n) if n.is_done() => match n.value.as_ref() {
                Some(NodeValue::Error(info)) => !info.cycles.is_empty(),
                _ => false,
            },
            _ => false,
        }
    }

    /// `WalkableGraph.getSuccessfulValues`: returns all requested keys that hold a clean `SkyValue`.
    pub fn get_successful_values(&self, keys: &[SkyKey]) -> HashMap<SkyKey, Arc<dyn SkyValue>> {
        let core = self.core.lock().unwrap();
        let mut out = HashMap::new();
        for k in keys {
            if let Some(n) = core.graph.nodes.get(k) {
                if n.is_done() {
                    if let Some(NodeValue::Value(v)) = &n.value {
                        out.insert(k.clone(), Arc::clone(v));
                    }
                }
            }
        }
        out
    }

    /// `WalkableGraph.getMissingAndExceptions`: omits clean successful keys; maps failed keys to
    /// `Some(err)` (or `None` when cycle-only) and missing/dirty keys to `None`.
    pub fn get_missing_and_exceptions(
        &self,
        keys: &[SkyKey],
    ) -> HashMap<SkyKey, Option<SkyFunctionError>> {
        let core = self.core.lock().unwrap();
        let mut out = HashMap::new();
        for k in keys {
            match core.graph.nodes.get(k) {
                Some(n) if n.is_done() => match &n.value {
                    Some(NodeValue::Value(_)) => {}
                    Some(NodeValue::Error(info)) => {
                        out.insert(k.clone(), info.error.clone());
                    }
                    None => {
                        out.insert(k.clone(), None);
                    }
                },
                _ => {
                    out.insert(k.clone(), None);
                }
            }
        }
        out
    }

    pub fn evaluate(&self, roots: &[SkyKey]) -> EvaluationResult {
        let opts = self.options.lock().unwrap().clone();
        self.evaluate_with(roots, &opts)
    }

    pub fn evaluate_with(&self, roots: &[SkyKey], opts: &EvaluationOptions) -> EvaluationResult {
        // Deduplicate roots in insertion order (`ParallelEvaluator.eval`).
        let mut seen_roots = HashSet::new();
        let unique_roots: Vec<SkyKey> = roots
            .iter()
            .filter(|k| seen_roots.insert((*k).clone()))
            .cloned()
            .collect();
        let mut short_circuited = false;
        let (id, version, work) = {
            let mut core = self.core.lock().unwrap();
            while core.exclusive_waiting > 0 {
                core = self.gate.wait(core).unwrap();
            }
            if !core.transient_errors.is_empty() {
                // Dirtying these could pull finished nodes from under a running evaluation.
                core = self.wait_until_idle(core);
            }
            if core.runs.is_empty() {
                core.version += 1;
                // Transient errors are re-evaluated on every build (`ErrorTransienceValue`).
                let transient: Vec<SkyKey> = core.transient_errors.drain().collect();
                core.graph.mark_dirty(&transient, true);
            }
            let mut run = RunState::new(opts, unique_roots.clone());
            if !opts.keep_going {
                // When keep_going is false, any already-done cached error root short-circuits
                // evaluation of remaining roots.
                for r in &unique_roots {
                    if let Some(n) = core.graph.nodes.get(r) {
                        if n.is_done() {
                            if let Some(NodeValue::Error(e)) = &n.value {
                                run.abort_with(r, e);
                                short_circuited = true;
                            }
                        }
                    }
                }
            }
            core.next_run += 1;
            let id = core.next_run;
            core.runs.insert(id, run);
            if !short_circuited {
                for r in &unique_roots {
                    Self::schedule(&mut core, id, r);
                    if let Some(i) = core.inflight.get_mut(r) {
                        i.root_of.push(id);
                        core.run(id).pending_roots += 1;
                    }
                }
            }
            let version = core.version;
            // Nothing to do if every root is already clean (the common warm case) or
            // short-circuited.
            let work = core.run(id).pending_roots > 0;
            (id, version, work)
        };
        if work {
            self.supervise(id, opts.cancel.as_deref());
        }
        let mut core = self.core.lock().unwrap();
        let run = core.runs.remove(&id).unwrap();
        if core.runs.is_empty() {
            self.gate.notify_all();
        }
        core.change_log
            .changed
            .extend(run.stats.changed.iter().cloned());
        core.change_log
            .pruned
            .extend(run.stats.pruned.iter().cloned());
        {
            let t = &mut core.graph.tally;
            let bump = |m: &mut std::collections::BTreeMap<&'static str, i64>, k: &SkyKey| {
                *m.entry(k.function_name().0).or_insert(0) += 1;
            };
            // Verified-clean nodes count as evaluated too (`EvaluationStats.evaluated()`).
            for k in run.stats.evaluated.iter().chain(&run.stats.cleaned) {
                bump(&mut t.evaluated, k);
            }
            for c in &run.stats.changed {
                bump(&mut t.changed, &c.key);
                bump(&mut t.built, &c.key);
            }
            for k in run.stats.cleaned.iter().chain(&run.stats.pruned) {
                bump(&mut t.cleaned, k);
            }
        }
        let mut result = EvaluationResult {
            values: HashMap::new(),
            errors: HashMap::new(),
            error_infos: run.failed.clone(),
            cycles: vec![],
            root_cycles: vec![],
            stats: run.stats,
            version,
            aborted: run.aborted,
            catastrophic: run.catastrophic,
        };
        for r in &unique_roots {
            match core.graph.nodes.get(r) {
                Some(n) if n.is_done() => match n.value.as_ref().unwrap() {
                    NodeValue::Value(v) => {
                        if opts.keep_going || !result.error_infos.contains_key(r) {
                            result.values.insert(r.clone(), Arc::clone(v));
                        }
                    }
                    NodeValue::Error(e) => {
                        if !short_circuited {
                            result
                                .error_infos
                                .entry(r.clone())
                                .or_insert_with(|| e.clone());
                        }
                    }
                },
                _ => {}
            }
        }
        let infos: Vec<(SkyKey, ErrorInfo)> = result
            .error_infos
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (k, info) in infos {
            if info.is_catastrophic() {
                result.catastrophic = true;
            }
            if let Some(e) = &info.error {
                result.errors.insert(k, e.clone());
            } else if !info.cycles.is_empty() {
                result
                    .errors
                    .insert(k, SkyFunctionError::persistent(info.message()));
            }
        }
        for r in &unique_roots {
            if let Some(info) = result.error_infos.get(r) {
                for c in &info.cycles {
                    let mut closed = c.path_to_cycle.clone();
                    closed.extend(c.cycle.iter().cloned());
                    closed.push(c.cycle[0].clone());
                    result.cycles.push(closed);
                    result.root_cycles.push((r.clone(), c.clone()));
                }
            }
        }
        result
    }

    // ------------------------------------------------------------------ scheduling

    /// Makes `run` evaluate `key` unless it is done or some evaluation already works on it.
    fn schedule(core: &mut Core, run: RunId, key: &SkyKey) {
        if core.inflight.contains_key(key) {
            return;
        }
        if core
            .graph
            .nodes
            .get(key)
            .map(Node::is_done)
            .unwrap_or(false)
        {
            return;
        }
        Self::start_node(core, run, key.clone(), Vec::new());
    }

    fn start_node(core: &mut Core, run: RunId, key: SkyKey, root_of: Vec<RunId>) {
        core.inflight.insert(
            key.clone(),
            Inflight {
                run,
                root_of,
                ..Default::default()
            },
        );
        let state = core.run(run);
        state.owned += 1;
        state.ready.push_back(key);
    }

    /// Runs evaluation `id` to its end from the calling thread: spawns workers as nodes become
    /// ready and the shared budget allows, and notices the end, a stall and cancellation even
    /// while the evaluation only waits for nodes of others and has no worker.
    fn supervise(&self, id: RunId, cancel: Option<&AtomicBool>) {
        std::thread::scope(|s| {
            let mut core = self.core.lock().unwrap();
            let signals = Arc::clone(&core.run(id).signals);
            loop {
                if core.run(id).done {
                    break;
                }
                if is_cancelled(cancel) {
                    core.run(id).aborted = true;
                }
                if core.run(id).aborted {
                    Self::abandon(&mut core, id);
                    break;
                }
                if Self::settle(&mut core, id) {
                    continue;
                }
                let run = &core.runs[&id];
                if run.wants_worker() {
                    if core.may_add_worker(run) {
                        let run = core.run(id);
                        run.denied = false;
                        run.idle += 1;
                        run.workers += 1;
                        if run.workers > 1 {
                            core.extra_workers += 1;
                        }
                        drop(core);
                        s.spawn(move || self.worker(id, cancel));
                        core = self.core.lock().unwrap();
                        continue;
                    }
                    core.run(id).denied = true;
                    core.reclaim_idle_worker(id);
                }
                core = match cancel {
                    Some(_) => {
                        signals
                            .supervisor
                            .wait_timeout(core, std::time::Duration::from_millis(20))
                            .unwrap()
                            .0
                    }
                    None => signals.supervisor.wait(core).unwrap(),
                };
            }
            drop(core);
            signals.work.notify_all();
        });
    }

    fn worker(&self, id: RunId, cancel: Option<&AtomicBool>) {
        let mut core = self.core.lock().unwrap();
        let signals = Arc::clone(&core.run(id).signals);
        core.run(id).idle -= 1;
        loop {
            if is_cancelled(cancel) && !core.run(id).done {
                core.run(id).aborted = true;
            }
            let run = core.run(id);
            if run.done || run.aborted {
                break;
            }
            if let Some(key) = run.ready.pop_front() {
                run.active += 1;
                core.kick(id);
                core = self.process(core, id, key);
                core.run(id).active -= 1;
                continue;
            }
            if Self::settle(&mut core, id) {
                continue;
            }
            let run = core.run(id);
            let asked_to_exit = run.shed > 0;
            run.shed = run.shed.saturating_sub(1);
            if run.workers > 1 && (asked_to_exit || core.denied_run().is_some()) {
                break;
            }
            core.run(id).idle += 1;
            core = signals.work.wait(core).unwrap();
            core.run(id).idle -= 1;
        }
        if core.run(id).aborted {
            Self::abandon(&mut core, id);
        }
        let run = core.run(id);
        run.workers -= 1;
        if run.workers > 0 {
            core.extra_workers -= 1;
            if let Some(r) = core.denied_run() {
                r.signals.supervisor.notify_one();
            }
        }
        drop(core);
        signals.supervisor.notify_one();
    }

    /// If `id` can make no progress by itself, checks why: marks it done when nothing is left,
    /// and resolves a stall. Returns false if there is nothing to do but wait (for its own
    /// workers or for other evaluations).
    fn settle(core: &mut Core, id: RunId) -> bool {
        let run = core.run(id);
        if !run.is_quiescent() {
            return false;
        }
        if run.owned == 0 && run.pending_roots == 0 {
            run.done = true;
            run.signals.work.notify_all();
            run.signals.supervisor.notify_one();
            return true;
        }
        let Some(foreign) = Self::stalled_on(core, id) else {
            return false;
        };
        // Take over the blocked nodes of other evaluations that this one needs: the stall is then
        // local, and is resolved and reported as if this evaluation ran alone. The previous
        // owners wait for the nodes if they need them, and get them back if this one aborts.
        for k in foreign {
            let node = core.inflight.get_mut(&k).unwrap();
            let owner = std::mem::replace(&mut node.run, id);
            core.run(owner).owned -= 1;
            core.run(id).owned += 1;
            core.nudge(owner);
        }
        let run = core.run(id);
        if run.cycle_checked {
            // No progress possible: fail whatever is left.
            Self::fail_stalled(core, id);
        } else {
            run.cycle_checked = true;
            Self::detect_cycles(core, id);
        }
        if core.run(id).aborted {
            Self::abandon(core, id);
        }
        core.kick(id);
        true
    }

    /// Whether everything the quiescent evaluation `id` still needs is blocked, in whichever
    /// evaluation. Returns the needed nodes owned by others in that case, and `None` if some
    /// needed node can still make progress.
    ///
    /// Whoever blocks or completes the last such node re-checks: the evaluation working on it when
    /// it becomes quiescent, and those with nodes waiting for it because they are nudged.
    fn stalled_on(core: &Core, id: RunId) -> Option<Vec<SkyKey>> {
        let run = &core.runs[&id];
        let mut seen: HashSet<&SkyKey> = HashSet::new();
        let mut foreign = Vec::new();
        let mut own = 0;
        let mut stack: Vec<&SkyKey> = run.roots.iter().collect();
        loop {
            while let Some(k) = stack.pop() {
                let Some(node) = core.inflight.get(k) else {
                    continue;
                };
                if !seen.insert(k) {
                    continue;
                }
                if node.waiting_on.is_empty() {
                    return None;
                }
                if node.run == id {
                    own += 1;
                } else {
                    foreign.push(k.clone());
                }
                stack.extend(&node.waiting_on);
            }
            if own == run.owned {
                return Some(foreign);
            }
            // Nodes no root needs any more (their dependent already failed) are finished too.
            stack.extend(
                core.inflight
                    .iter()
                    .filter(|(k, i)| i.run == id && !seen.contains(k))
                    .map(|(k, _)| k),
            );
        }
    }

    /// Gives up all nodes of the aborted evaluation `id` that no worker is processing (each
    /// worker gives up its own node when its function returns) and stops waiting for others.
    fn abandon(core: &mut Core, id: RunId) {
        let run = core.run(id);
        run.ready.clear();
        run.signals.work.notify_all();
        run.signals.supervisor.notify_one();
        if run.owned == 0 && run.pending_roots == 0 {
            return;
        }
        run.pending_roots = 0;
        for r in std::mem::take(&mut run.roots) {
            if let Some(i) = core.inflight.get_mut(&r) {
                i.root_of.retain(|x| *x != id);
            }
        }
        let idle: Vec<SkyKey> = core
            .inflight
            .iter()
            .filter(|(_, i)| i.run == id && !i.running)
            .map(|(k, _)| k.clone())
            .collect();
        for k in &idle {
            core.stop_waiting(k);
        }
        // Only other evaluations are left on the waiting lists now.
        for k in &idle {
            Self::release(core, k);
        }
    }

    /// Removes the unfinished `key` from its aborted evaluation; an evaluation that needs it
    /// starts it afresh.
    fn release(core: &mut Core, key: &SkyKey) {
        let node = core.inflight.remove(key).unwrap();
        core.run(node.run).owned -= 1;
        let next = core
            .waiters
            .get(key)
            .and_then(|ws| ws.first())
            .and_then(|w| core.inflight.get(w))
            .map(|w| w.run)
            .or_else(|| node.root_of.first().copied());
        if let Some(next) = next {
            Self::start_node(core, next, key.clone(), node.root_of);
            core.kick(next);
        }
    }

    /// Processes `key`, which a worker of `id` just took from the ready queue. The lock is
    /// released while the function runs.
    fn process<'a>(
        &'a self,
        mut core: MutexGuard<'a, Core>,
        id: RunId,
        key: SkyKey,
    ) -> MutexGuard<'a, Core> {
        core.inflight.get_mut(&key).unwrap().running = true;
        if !self.prepare(&mut core, id, &key) {
            return core;
        }
        drop(core);
        let func = self.function_for(&key);
        let view = LookupView { core: &self.core };
        let mut env = Environment::new(&view);
        let outcome = catch_unwind(AssertUnwindSafe(|| func.compute(&key, &mut env)));
        let mut core = self.core.lock().unwrap();
        core.run(id).stats.function_calls += 1;
        if core.run(id).aborted {
            Self::abandon(&mut core, id);
            Self::release(&mut core, &key);
            return core;
        }
        let Environment {
            groups,
            handled,
            missing,
            error_deps,
            values_missing,
            ..
        } = env;
        match outcome {
            Err(p) => {
                let msg = p
                    .downcast_ref::<&str>()
                    .map(std::string::ToString::to_string)
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".into());
                let info = ErrorInfo::from_error(
                    &key,
                    SkyFunctionError::persistent(format!("SkyFunction for {key} panicked: {msg}")),
                );
                Self::finish_error(&mut core, id, &key, info, groups);
            }
            Ok(Err(e)) => {
                let info = ErrorInfo::from_error(&key, e);
                Self::finish_error(&mut core, id, &key, info, groups);
            }
            Ok(Ok(Some(v))) => {
                if values_missing {
                    // A function must not produce a value while deps are missing; treat as a bug.
                    let info = ErrorInfo::from_error(
                        &key,
                        SkyFunctionError::persistent(format!(
                            "SkyFunction for {key} returned a value with missing dependencies"
                        )),
                    );
                    Self::finish_error(&mut core, id, &key, info, groups);
                } else {
                    Self::finish_value(&mut core, id, &key, NodeValue::Value(v), groups);
                }
            }
            Ok(Ok(None)) => {
                if !error_deps.is_empty() {
                    let info =
                        ErrorInfo::from_child_errors(&key, error_deps.iter().map(|(_, c)| c));
                    Self::finish_error(&mut core, id, &key, info, groups);
                    return core;
                }
                if missing.is_empty() {
                    let info = ErrorInfo::from_error(
                        &key,
                        SkyFunctionError::persistent(format!("SkyFunction for {key} returned null without requesting missing dependencies")),
                    );
                    Self::finish_error(&mut core, id, &key, info, groups);
                    return core;
                }
                // Wait for the missing deps (which may have completed in the meantime).
                let mut waiting = Vec::new();
                for d in missing {
                    if core.graph.nodes.get(&d).map(Node::is_done).unwrap_or(false) {
                        continue;
                    }
                    waiting.push(d);
                }
                let handled_set = handled;
                Self::wait_on(&mut core, id, &key, waiting, handled_set, groups);
            }
        }
        core
    }

    fn function_for(&self, key: &SkyKey) -> Arc<dyn SkyFunction> {
        match self.functions.get(&key.function_name()) {
            Some(f) => Arc::clone(f),
            None => Arc::new(MissingFunction(key.function_name())),
        }
    }

    fn wait_on(
        core: &mut Core,
        run: RunId,
        key: &SkyKey,
        waiting: Vec<SkyKey>,
        handled: HashSet<SkyKey>,
        groups: Vec<Vec<SkyKey>>,
    ) {
        if waiting.is_empty() {
            // Everything already available: restart right away.
            core.inflight.get_mut(key).unwrap().running = false;
            core.run(run).ready.push_back(key.clone());
            return;
        }
        for d in &waiting {
            Self::schedule(core, run, d);
            core.waiters.entry(d.clone()).or_default().push(key.clone());
        }
        let i = core.inflight.get_mut(key).unwrap();
        i.running = false;
        i.waiting_on = waiting;
        i.handled = handled;
        i.groups = groups;
    }

    /// Decides what to do with `key`. Returns true to compute, false when there is nothing
    /// more to do now (done, or waiting on deps).
    fn prepare(&self, core: &mut Core, id: RunId, key: &SkyKey) -> bool {
        let version = core.version;
        let node = core
            .graph
            .nodes
            .entry(key.clone())
            .or_insert_with(Node::new);
        if node.is_done() {
            if let Some(NodeValue::Error(e)) = &node.value {
                let err = e.clone();
                if !core.run(id).keep_going || err.is_catastrophic() {
                    core.run(id).abort_with(key, &err);
                }
            }
            Self::complete(core, key);
            return false;
        }
        if node.dirty == Dirty::CheckDeps && node.value.is_some() {
            let groups = node.deps.clone();
            let last_eval = node.last_evaluated;
            let mut changed = false;
            let mut waiting: Vec<SkyKey> = Vec::new();
            'outer: for g in &groups {
                for d in g {
                    match core.graph.nodes.get(d) {
                        Some(dn) if dn.is_done() => {
                            if dn.last_changed > last_eval {
                                changed = true;
                                break 'outer;
                            }
                        }
                        _ => waiting.push(d.clone()),
                    }
                }
                if !waiting.is_empty() {
                    break;
                }
            }
            if changed {
                let n = core.graph.nodes.get_mut(key).unwrap();
                n.dirty = Dirty::NeedsRebuild;
                return true;
            }
            if !waiting.is_empty() {
                // A dependency vanished from the graph (deleted) counts as a change.
                let missing_from_graph: bool = waiting.iter().any(|d| {
                    !core.graph.nodes.contains_key(d)
                        && !self.functions.contains_key(&d.function_name())
                });
                if missing_from_graph {
                    let n = core.graph.nodes.get_mut(key).unwrap();
                    n.dirty = Dirty::NeedsRebuild;
                    return true;
                }
                Self::wait_on(core, id, key, waiting, HashSet::new(), groups);
                return false;
            }
            // Verified clean: nothing changed, keep the value (no function call).
            let cached_err = {
                let n = core.graph.nodes.get_mut(key).unwrap();
                n.dirty = Dirty::Clean;
                n.last_evaluated = version;
                match &n.value {
                    Some(NodeValue::Error(e)) => Some(e.clone()),
                    _ => None,
                }
            };
            core.run(id).stats.cleaned.push(key.clone());
            if let Some(err) = cached_err {
                if !core.run(id).keep_going || err.is_catastrophic() {
                    core.run(id).abort_with(key, &err);
                }
            }
            Self::complete(core, key);
            return false;
        }
        true
    }

    fn finish_value(
        core: &mut Core,
        run: RunId,
        key: &SkyKey,
        value: NodeValue,
        groups: Vec<Vec<SkyKey>>,
    ) {
        Self::store_value(core, run, key, value, groups);
        Self::complete(core, key);
    }

    /// Records `value` and the dependency edges for `key` without signalling waiters.
    fn store_value(
        core: &mut Core,
        run: RunId,
        key: &SkyKey,
        value: NodeValue,
        groups: Vec<Vec<SkyKey>>,
    ) {
        let version = core.version;
        // Update the dependency edges.
        let old_deps: HashSet<SkyKey> = core
            .graph
            .nodes
            .get(key)
            .map(|n| n.deps.iter().flatten().cloned().collect())
            .unwrap_or_default();
        let new_deps: HashSet<SkyKey> = groups.iter().flatten().cloned().collect();
        let last_evaluated = core
            .graph
            .nodes
            .get(key)
            .map(|n| n.last_evaluated)
            .unwrap_or(0);
        let mut changed_deps: Vec<SkyKey> = new_deps
            .iter()
            .filter(|dep| {
                core.graph
                    .nodes
                    .get(*dep)
                    .map(|node| node.last_changed > last_evaluated)
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        changed_deps.sort();
        for d in old_deps.difference(&new_deps) {
            if let Some(dn) = core.graph.nodes.get_mut(d) {
                dn.rdeps.remove(key);
            }
        }
        for d in &new_deps {
            core.graph
                .nodes
                .entry(d.clone())
                .or_insert_with(Node::new)
                .rdeps
                .insert(key.clone());
        }
        let node = core.graph.nodes.get_mut(key).unwrap();
        let unchanged = node
            .value
            .as_ref()
            .map(|old| old.same_as(&value))
            .unwrap_or(false);
        if !unchanged {
            node.last_changed = version;
            core.run(run).stats.changed.push(EvaluationChange {
                key: key.clone(),
                changed_deps,
            });
        } else {
            core.run(run).stats.pruned.push(key.clone());
        }
        let is_directly_transient =
            matches!(&value, NodeValue::Error(e) if e.is_directly_transient());
        let node = core.graph.nodes.get_mut(key).unwrap();
        // Always store the fresh value (equal values may carry different metadata such as the
        // observed mtime); only `last_changed` is held back for change pruning.
        node.value = Some(value);
        node.last_evaluated = version;
        node.dirty = Dirty::Clean;
        node.deps = groups;
        if is_directly_transient {
            core.transient_errors.insert(key.clone());
        }
        core.run(run).stats.evaluated.push(key.clone());
    }

    /// Finishes `key` with an error, its own or bubbled from a dependency.
    fn finish_error(
        core: &mut Core,
        run: RunId,
        key: &SkyKey,
        info: ErrorInfo,
        groups: Vec<Vec<SkyKey>>,
    ) {
        core.run(run).record_failure(key, &info);
        Self::finish_value(core, run, key, NodeValue::Error(info), groups);
    }

    /// Signals waiters that the in-flight `key` is done; error-bubbling is done iteratively.
    ///
    /// For evaluations other than the one that evaluated the node it becomes an ordinary cached
    /// node: dependents blocked on it are re-run and see the value or error for themselves, and a
    /// failed root aborts without `keep_going`, as if the evaluation had started just now.
    fn complete(core: &mut Core, key: &SkyKey) {
        let mut stack = vec![key.clone()];
        while let Some(k) = stack.pop() {
            let Some(node) = core.inflight.remove(&k) else {
                continue;
            };
            let run = node.run;
            core.run(run).owned -= 1;
            let waiters = core.waiters.remove(&k).unwrap_or_default();
            let child_err = match core.graph.nodes.get(&k).and_then(|n| n.value.as_ref()) {
                Some(NodeValue::Error(e)) => Some(e.clone()),
                _ => None,
            };
            for r in node.root_of {
                let state = core.run(r);
                state.pending_roots -= 1;
                if r != run {
                    if let (Some(e), false) = (&child_err, state.keep_going) {
                        state.abort_with(&k, e);
                    }
                    core.nudge(r);
                }
            }
            for w in waiters {
                let Some(inf) = core.inflight.get_mut(&w) else {
                    continue;
                };
                inf.waiting_on.retain(|x| x != &k);
                let w_run = inf.run;
                if let Some(ce) = &child_err {
                    if w_run == run && !inf.handled.contains(&k) {
                        // Bubble: `w` fails with the child's error.
                        let mut info = ErrorInfo::bubbled(&w, ce);
                        info.root_causes = ce.root_causes.clone();
                        core.run(run).record_failure(&w, &info);
                        // Remove w from remaining waiters so it is not woken again.
                        core.stop_waiting(&w);
                        let groups = core.blocked_groups(&w);
                        Self::store_value(core, run, &w, NodeValue::Error(info), groups);
                        stack.push(w);
                        continue;
                    }
                }
                if inf.waiting_on.is_empty() && !inf.running {
                    core.run(w_run).ready.push_back(w);
                }
                if w_run != run {
                    core.nudge(w_run);
                }
            }
        }
    }

    // ------------------------------------------------------------------ cycles

    fn detect_cycles(core: &mut Core, id: RunId) {
        // Waiting graph among unfinished nodes.
        let mut order: Vec<SkyKey> = core.runs[&id]
            .roots
            .iter()
            .filter(|r| core.inflight.contains_key(*r))
            .cloned()
            .collect();
        let roots: HashSet<&SkyKey> = order.iter().collect();
        let mut rest: Vec<SkyKey> = core
            .inflight
            .iter()
            .filter(|(k, i)| i.run == id && !roots.contains(k))
            .map(|(k, _)| k.clone())
            .collect();
        rest.sort();
        order.extend(rest);
        let mut visited: HashSet<SkyKey> = HashSet::new();
        let mut cycles: Vec<Vec<SkyKey>> = Vec::new();
        let mut seen_ids: HashSet<Vec<SkyKey>> = HashSet::new();
        for start in &order {
            if visited.contains(start) {
                continue;
            }
            // Iterative DFS with explicit path and child iterators.
            let mut path: Vec<SkyKey> = vec![start.clone()];
            let mut idx: Vec<usize> = vec![0];
            visited.insert(start.clone());
            while let Some(top) = path.last().cloned() {
                let edges: Vec<SkyKey> = core
                    .inflight
                    .get(&top)
                    .map(|i| i.waiting_on.clone())
                    .unwrap_or_default();
                let i = *idx.last().unwrap();
                if i >= edges.len() {
                    path.pop();
                    idx.pop();
                    continue;
                }
                *idx.last_mut().unwrap() += 1;
                let next = edges[i].clone();
                if !core.inflight.contains_key(&next) {
                    continue;
                }
                if let Some(pos) = path.iter().position(|p| *p == next) {
                    let cycle: Vec<SkyKey> = path[pos..].to_vec();
                    if !core.runs[&id].keep_going {
                        // With keep_going off (`SimpleCycleDetector`): report only the first
                        // cycle as `ErrorInfo::from_cycle(path_to_cycle, cycle)` without committing
                        // cycle nodes to the graph or evaluating later roots.
                        let path_to_cycle = path[..pos].to_vec();
                        let info = ErrorInfo::from_cycle(path_to_cycle, cycle);
                        core.run(id).abort_with(start, &info);
                        return;
                    }
                    let id = CycleInfo::new(vec![], cycle.clone()).identity();
                    if seen_ids.insert(id) {
                        cycles.push(cycle);
                    }
                    continue;
                }
                if visited.insert(next.clone()) {
                    path.push(next);
                    idx.push(0);
                }
            }
        }
        if cycles.is_empty() {
            return;
        }
        // Phase 1: give every cycle member its own error (no signalling yet).
        let mut members: Vec<SkyKey> = Vec::new();
        for c in &cycles {
            for (j, m) in c.iter().enumerate() {
                if members.contains(m) {
                    continue;
                }
                let info = ErrorInfo::from_cycle(vec![], CycleInfo::rotated(c, j));
                core.run(id).failed.insert(m.clone(), info.clone());
                let groups = core.blocked_groups(m);
                core.graph.nodes.entry(m.clone()).or_insert_with(Node::new);
                Self::store_value(core, id, m, NodeValue::Error(info), groups);
                members.push(m.clone());
            }
        }
        // Remove members from the waiting structures.
        for m in &members {
            core.stop_waiting(m);
        }
        // Phase 2: signal (bubbles errors to everything waiting on a cycle member).
        for m in &members {
            Self::complete(core, m);
        }
        core.run(id).cycle_checked = false;
    }

    fn fail_stalled(core: &mut Core, id: RunId) {
        let keys: Vec<SkyKey> = core
            .inflight
            .iter()
            .filter(|(_, i)| i.run == id)
            .map(|(k, _)| k.clone())
            .collect();
        for k in &keys {
            let info = ErrorInfo::from_error(
                k,
                SkyFunctionError::persistent(format!(
                    "evaluation of {k} stalled: unresolved dependencies"
                )),
            );
            core.run(id).failed.insert(k.clone(), info.clone());
            let groups = core.inflight[k].groups.clone();
            core.graph.nodes.entry(k.clone()).or_insert_with(Node::new);
            Self::store_value(core, id, k, NodeValue::Error(info), groups);
        }
        for k in &keys {
            core.stop_waiting(k);
        }
        for k in &keys {
            Self::complete(core, k);
        }
    }
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::SeqCst))
}

impl RunState {
    fn new(opts: &EvaluationOptions, roots: Vec<SkyKey>) -> Self {
        Self {
            signals: Arc::default(),
            ready: VecDeque::new(),
            owned: 0,
            pending_roots: 0,
            active: 0,
            idle: 0,
            workers: 0,
            threads: opts.threads.max(1),
            shed: 0,
            denied: false,
            roots,
            done: false,
            aborted: false,
            catastrophic: false,
            keep_going: opts.keep_going,
            stats: EvaluationStats::default(),
            failed: HashMap::new(),
            cycle_checked: false,
        }
    }
}

struct MissingFunction(SkyFunctionName);

impl SkyFunction for MissingFunction {
    fn compute(
        &self,
        key: &SkyKey,
        _env: &mut Environment<'_>,
    ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
        Err(SkyFunctionError::persistent(format!(
            "No SkyFunction registered for {} (key {key})",
            self.0
        )))
    }
}
