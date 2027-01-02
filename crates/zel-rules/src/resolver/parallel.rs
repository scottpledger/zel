//! Analysis on several threads.
//!
//! When a rule's attributes are converted, every dependency label of one attribute is known at
//! once (`DepResolver::prefetch_configured_targets`). Those dependencies are queued for worker
//! threads, so they are analyzed while the analysis thread is still busy with the first one.
//! A worker walks a dependency exactly like the analysis thread would (the same `analyze`), but:
//!
//! * its results are only a head start. A worker that meets a cycle gives up (`Err`) without
//!   reporting it; the analysis thread analyzes the target again and reports the cycle itself.
//! * its outputs that depend on the order of analysis (the `order` list and the rule warnings)
//!   go to a per-target buffer instead of the shared lists. The buffer is replayed when the
//!   analysis thread first looks the target up, in the position the serial analysis would have
//!   produced them, so the output is the same as without workers.
//! * a key that another thread is analyzing is waited for, not analyzed twice. A worker that
//!   blocks hands its running slot to a spare thread, so `threads` threads are running at a time.
//!   A wait that could never finish (a chain of waits that leads back to the waiting thread) is
//!   not started.
//!
//! The number of threads is `--loading_phase_threads`, as in Bazel (`ZEL_ANALYSIS_THREADS`
//! overrides it for experiments; 1 or less analyzes on the calling thread only).

use super::{key, NodeKey, TargetResolver};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Condvar, Mutex};
use zel_analysis::BuildConfigurationKey;
use zel_cmdline::Label;

thread_local! {
    /// Set on the analysis worker threads.
    static WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Output buffers of the analyses running on this worker thread (innermost last), each with
    /// the number of aborts seen when it started.
    static FRAMES: std::cell::RefCell<Vec<(u64, Vec<OutEntry>)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Walks this worker thread gave up (a cycle, or a wait that could never finish).
    static ABORTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Something an analysis reports that the serial analysis would append to a shared list.
pub(super) enum OutEntry {
    /// A rule warning (`TargetResolver::warnings`).
    Warn(String),
    /// The analysis looked up this key at this point (its output goes here when first replayed).
    Dep(NodeKey),
}

type Job = (Label, BuildConfigurationKey);

/// The job queue and slot counts. Worker threads share it without holding the resolver, so an
/// idle worker never keeps the analysis state alive.
/// Condition variables the threads waiting for in-flight keys are spread over.
const DONE_SHARDS: usize = 64;

fn done_shard(k: &NodeKey) -> usize {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    k.hash(&mut h);
    (h.finish() as usize) % DONE_SHARDS
}

/// Dependencies announced together that get a thread each (more go to the pool's queue).
const HELPER_FANOUT: usize = 8;
/// Helper threads at once.
const MAX_HELPERS: usize = 64;

struct Pool {
    queue: Mutex<VecDeque<Job>>,
    cv: Condvar,
    queued: AtomicUsize,
    /// Threads that may run at the same time (`--loading_phase_threads`).
    limit: AtomicUsize,
    /// Workers running a job (not blocked).
    running: AtomicUsize,
    /// Workers inside a job, blocked or not.
    active: AtomicUsize,
    /// Workers waiting for a job.
    idle: AtomicUsize,
    nthreads: AtomicUsize,
    shutdown: AtomicBool,
    /// Set while a reset waits for the workers: nothing new is queued.
    quiescing: AtomicBool,
}

pub(super) struct ParallelAnalysis {
    /// Threads that run analysis at the same time, the calling thread included (0 or 1: none).
    threads: AtomicUsize,
    overridden: AtomicBool,
    pool: std::sync::Arc<Pool>,
    /// Helper threads running (see `spawn_helper`).
    helpers: AtomicUsize,
    /// Serializes `spawn_for_backlog`.
    backlog: Mutex<()>,
    /// Keys already handed to the workers.
    seen: Mutex<HashSet<NodeKey>>,
    /// Repositories whose fetch was already started for a queued dependency.
    fetching: Mutex<HashSet<zel_cmdline::RepositoryName>>,
    /// Repositories waiting for a fetch thread.
    fetch_queue: Mutex<VecDeque<zel_cmdline::RepositoryName>>,
    /// Fetch threads running.
    fetch_threads: AtomicUsize,
    /// Fetches queued or running (a reset waits for them).
    fetch_active: AtomicUsize,
    /// Keys being analyzed, with the thread analyzing them.
    inflight: Mutex<HashMap<NodeKey, std::thread::ThreadId>>,
    /// The key each blocked thread waits for (to refuse waits that cannot finish).
    waiting_on: Mutex<HashMap<std::thread::ThreadId, NodeKey>>,
    /// Signals that a key left `inflight`, one condition variable per shard of keys so that a
    /// finished analysis wakes only the threads waiting for keys of its shard, not all of them.
    done: Vec<Condvar>,
    waiters: AtomicUsize,
    /// Milliseconds a waiter sleeps before it looks at `inflight` again without a wake-up (a
    /// lock outside the table may hold the key's analysis up); tests raise it to prove wake-ups.
    recheck_ms: AtomicU64,
    /// Outputs of the analyses a worker finished, until the analysis thread first looks them up.
    pending: Mutex<HashMap<NodeKey, Vec<OutEntry>>>,
    pending_len: AtomicUsize,
}

impl Drop for ParallelAnalysis {
    fn drop(&mut self) {
        self.pool.shutdown.store(true, SeqCst);
        self.pool.cv.notify_all();
    }
}

impl ParallelAnalysis {
    pub(super) fn from_env() -> Self {
        let env = std::env::var("ZEL_ANALYSIS_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok());
        let threads = env.unwrap_or(0);
        Self {
            threads: AtomicUsize::new(threads),
            overridden: AtomicBool::new(env.is_some()),
            pool: std::sync::Arc::new(Pool {
                queue: Mutex::new(VecDeque::new()),
                cv: Condvar::new(),
                queued: AtomicUsize::new(0),
                limit: AtomicUsize::new(threads),
                running: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                idle: AtomicUsize::new(0),
                nthreads: AtomicUsize::new(0),
                shutdown: AtomicBool::new(false),
                quiescing: AtomicBool::new(false),
            }),
            helpers: AtomicUsize::new(0),
            backlog: Mutex::new(()),
            seen: Mutex::new(HashSet::new()),
            fetching: Mutex::new(HashSet::new()),
            fetch_queue: Mutex::new(VecDeque::new()),
            fetch_threads: AtomicUsize::new(0),
            fetch_active: AtomicUsize::new(0),
            inflight: Mutex::new(HashMap::new()),
            waiting_on: Mutex::new(HashMap::new()),
            done: (0..DONE_SHARDS).map(|_| Condvar::new()).collect(),
            waiters: AtomicUsize::new(0),
            recheck_ms: AtomicU64::new(5),
            pending: Mutex::new(HashMap::new()),
            pending_len: AtomicUsize::new(0),
        }
    }

    fn workers(&self) -> usize {
        match self.threads.load(SeqCst) {
            0 | 1 => 0,
            n => n,
        }
    }
}

impl TargetResolver {
    /// Sets how many threads analyze at once (`--loading_phase_threads`). Ignored when
    /// `ZEL_ANALYSIS_THREADS` is set. Workers start with the first batch of dependencies.
    pub fn set_analysis_threads(&self, threads: usize) {
        if !self.par.overridden.load(SeqCst) {
            self.par.threads.store(threads, SeqCst);
            self.par.pool.limit.store(threads, SeqCst);
        }
    }

    pub(super) fn parallel_enabled(&self) -> bool {
        self.par.workers() > 0
    }

    pub(super) fn is_worker() -> bool {
        WORKER.with(std::cell::Cell::get)
    }

    /// Runs `f` as a worker would: its outputs are buffered and its cycles are not reported.
    #[cfg(test)]
    pub(crate) fn as_worker<R>(f: impl FnOnce() -> R) -> R {
        let prev = WORKER.with(|w| w.replace(true));
        let r = f();
        WORKER.with(|w| w.set(prev));
        r
    }

    // ---- output buffers ----

    /// A worker starts analyzing a key: its outputs go to a fresh buffer.
    pub(super) fn begin_frame() {
        if Self::is_worker() {
            let aborts = ABORTS.with(std::cell::Cell::get);
            FRAMES.with(|f| f.borrow_mut().push((aborts, Vec::new())));
        }
    }

    /// The analysis of the innermost key ended; returns what it reported, and whether a walk
    /// below it was given up (its result must not be kept: a dependency it converted into an
    /// analysis failure may only be a speculative abort).
    pub(super) fn end_frame() -> (Vec<OutEntry>, bool) {
        if !Self::is_worker() {
            return (Vec::new(), false);
        }
        let (start, entries) = FRAMES
            .with(|f| f.borrow_mut().pop())
            .unwrap_or((0, Vec::new()));
        (entries, ABORTS.with(std::cell::Cell::get) != start)
    }

    /// A worker gives up the walk it is on.
    pub(super) fn note_abort() {
        ABORTS.with(|a| a.set(a.get() + 1));
    }

    /// The analysis on the stack looked `k` up.
    pub(super) fn record_lookup(k: NodeKey) {
        if Self::is_worker() {
            FRAMES.with(|f| {
                if let Some((_, top)) = f.borrow_mut().last_mut() {
                    top.push(OutEntry::Dep(k));
                }
            });
        }
    }

    /// A walk that already gave up on this worker may be working from fallback values: what it
    /// computes from now on is not shared (the aspect cache).
    pub(super) fn walk_given_up() -> bool {
        Self::is_worker() && ABORTS.with(std::cell::Cell::get) > 0
    }

    /// Reports analysis-time rule warnings.
    pub(super) fn report_warnings(&self, ws: impl IntoIterator<Item = String>) {
        for w in ws {
            if Self::is_worker() {
                let buffered = FRAMES.with(|f| {
                    f.borrow_mut()
                        .last_mut()
                        .map(|(_, top)| top.push(OutEntry::Warn(w.clone())))
                        .is_some()
                });
                if buffered {
                    continue;
                }
            }
            self.warnings.lock().unwrap().push(w);
        }
    }

    /// A worker finished analyzing `k`: adds the cache entry together with its parked outputs
    /// (one step, so a reader of the entry finds them). Returns the entry already there, if any;
    /// then the outputs are dropped.
    pub(super) fn publish_from_worker(
        &self,
        k: NodeKey,
        ct: &std::sync::Arc<zel_analysis::ConfiguredTarget>,
        entries: Vec<OutEntry>,
    ) -> Option<std::sync::Arc<zel_analysis::ConfiguredTarget>> {
        let mut pending = self.par.pending.lock().unwrap();
        let mut cache = self.cache.lock().unwrap();
        if let Some(e) = cache.get(&k) {
            return Some(e.clone());
        }
        // The outputs are in place before the entry is visible (`replay_outputs` skips the
        // lookup when nothing is parked), and both locks are held until both are done.
        if pending.insert(k, entries).is_none() {
            self.par.pending_len.fetch_add(1, SeqCst);
        }
        cache.insert(k, ct.clone());
        None
    }

    fn take_pending(&self, k: NodeKey) -> Option<Vec<OutEntry>> {
        let e = self.par.pending.lock().unwrap().remove(&k)?;
        self.par.pending_len.fetch_sub(1, SeqCst);
        Some(e)
    }

    /// The analysis thread looked `k` up: if a worker analyzed it, its outputs (and those of the
    /// dependencies it looked up first) are appended now, in the serial analysis' order.
    pub(super) fn replay_outputs(&self, k: NodeKey) {
        if Self::is_worker() || self.par.pending_len.load(SeqCst) == 0 {
            return;
        }
        let Some(entries) = self.take_pending(k) else {
            return;
        };
        let mut work = vec![(k, entries.into_iter())];
        while let Some((cur, it)) = work.last_mut() {
            match it.next() {
                Some(OutEntry::Warn(w)) => self.warnings.lock().unwrap().push(w),
                Some(OutEntry::Dep(d)) => {
                    if let Some(e) = self.take_pending(d) {
                        work.push((d, e.into_iter()));
                    }
                }
                None => {
                    let cur = *cur;
                    work.pop();
                    let ct = self.cache.lock().unwrap().get(&cur).cloned();
                    if let Some(ct) = ct {
                        self.order.lock().unwrap().push(ct);
                    }
                }
            }
        }
    }

    /// Waits until no worker is inside an analysis and drops what is still queued, so output a
    /// worker publishes outside its frame (`--toolchain_resolution_debug` events) is complete
    /// before the caller reads it.
    pub fn settle_workers(&self) {
        self.quiesce_workers();
    }

    /// Stops the workers' queue and waits until none is inside an analysis, so a reset or an
    /// invalidation cannot race with a worker that inserts a stale result afterwards.
    pub(super) fn quiesce_workers(&self) {
        if Self::is_worker() {
            return;
        }
        let pool = &self.par.pool;
        let drain = || {
            let mut q = pool.queue.lock().unwrap();
            let n = q.len();
            q.clear();
            pool.queued.fetch_sub(n, SeqCst);
        };
        // Workers still inside an analysis may queue more; refuse that while waiting.
        pool.quiescing.store(true, SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        loop {
            // Drain on every round: a worker that was past its `quiescing` check when it was
            // set may still push, and an idle worker would pop that job.
            drain();
            if pool.active.load(SeqCst) == 0 || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        drain();
        // No worker is left to start a fetch (they refuse while `quiescing`), so what runs now
        // is all there is.
        self.quiesce_fetches();
        pool.quiescing.store(false, SeqCst);
    }

    /// Drops the parked outputs of entries that left the cache (an invalidation forgot them).
    pub(super) fn prune_parked_outputs(&self) {
        let mut pending = self.par.pending.lock().unwrap();
        let cache = self.cache.lock().unwrap();
        pending.retain(|k, _| cache.contains_key(k));
        self.par.pending_len.store(pending.len(), SeqCst);
    }

    /// Forgets what workers analyzed ahead and the analysis thread never asked for: their cache
    /// entries go too, or a later lookup would find a target whose outputs are lost.
    pub(super) fn clear_parallel_state(&self) {
        self.quiesce_workers();
        let keys: Vec<NodeKey> = self.par.pending.lock().unwrap().keys().copied().collect();
        if !keys.is_empty() {
            let mut cache = self.cache.lock().unwrap();
            for k in &keys {
                cache.remove(k);
            }
        }
        self.par.pending.lock().unwrap().clear();
        self.par.pending_len.store(0, SeqCst);
        self.par.seen.lock().unwrap().clear();
    }

    // ---- in-flight keys ----

    /// Releases the claim this thread holds on `k`.
    pub(super) fn finish_inflight(&self, k: &NodeKey) {
        let me = std::thread::current().id();
        let mut inflight = self.par.inflight.lock().unwrap();
        if inflight.get(k) == Some(&me) {
            inflight.remove(k);
        }
        drop(inflight);
        if self.par.waiters.load(SeqCst) > 0 {
            self.par.done[done_shard(k)].notify_all();
        }
    }

    /// Takes the right to analyze `k`, waiting while another thread has it. The claim and the
    /// check that nobody holds it are one step, so two threads never analyze the same key.
    pub(super) fn claim_inflight(&self, k: &NodeKey) -> Claim {
        let me = std::thread::current().id();
        let worker = Self::is_worker();
        let mut inflight = self.par.inflight.lock().unwrap();
        let mut registered: Option<Option<NodeKey>> = None;
        let started = std::time::Instant::now();
        let result = loop {
            let Some(holder) = inflight.get(k).copied() else {
                if self.cache.lock().unwrap().contains_key(k) {
                    break Claim::Ready;
                }
                inflight.insert(*k, me);
                break Claim::Mine;
            };
            // Wait-for chain: holder -> key it waits on -> that key's holder -> ...
            let cycle = {
                let waiting = self.par.waiting_on.lock().unwrap();
                let mut cur = holder;
                let mut cycle = false;
                for _ in 0..10_000 {
                    if cur == me {
                        cycle = true;
                        break;
                    }
                    let Some(next) = waiting.get(&cur).and_then(|nk| inflight.get(nk)) else {
                        break;
                    };
                    cur = *next;
                }
                cycle
            };
            if cycle {
                break Claim::Refused;
            }
            if registered.is_none() {
                registered = Some(self.par.waiting_on.lock().unwrap().insert(me, *k));
                self.par.waiters.fetch_add(1, SeqCst);
                if worker {
                    drop(inflight);
                    self.release_slot();
                    inflight = self.par.inflight.lock().unwrap();
                    continue;
                }
            }
            // A holder blocked on something this table does not know (a lock outside it) would
            // hang the build; give up after a long time and let the caller analyze it itself.
            inflight = self.par.done[done_shard(k)]
                .wait_timeout(
                    inflight,
                    std::time::Duration::from_millis(self.par.recheck_ms.load(SeqCst)),
                )
                .unwrap()
                .0;
            if started.elapsed() > std::time::Duration::from_secs(600) {
                break Claim::Refused;
            }
        };
        drop(inflight);
        if let Some(prev) = registered {
            if worker {
                self.par.pool.running.fetch_add(1, SeqCst);
            }
            self.par.waiters.fetch_sub(1, SeqCst);
            let mut waiting = self.par.waiting_on.lock().unwrap();
            match prev {
                Some(p) => waiting.insert(me, p),
                None => waiting.remove(&me),
            };
        }
        result
    }

    // ---- workers ----

    /// Starts a worker thread unless the pool is at its thread cap; the thread is counted by an
    /// atomic reservation, so concurrent callers (a parking worker, a finishing helper, the
    /// backlog) cannot grow the pool past the cap together. Returns whether one was started.
    fn spawn_worker(&self) -> bool {
        let pool = self.par.pool.clone();
        let cap = self.par.workers() * 8;
        let Ok(i) = pool
            .nthreads
            .try_update(SeqCst, SeqCst, |n| (n < cap).then_some(n + 1))
        else {
            return false;
        };
        let me = self.me.clone();
        let thread_pool = pool.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("zel-analysis-{i}"))
            .stack_size(256 << 20)
            .spawn(move || {
                let pool = thread_pool;
                WORKER.with(|w| w.set(true));
                loop {
                    // Only the pool is held while idle: the resolver may be dropped meanwhile.
                    let job = {
                        let mut q = pool.queue.lock().unwrap();
                        loop {
                            if pool.shutdown.load(SeqCst) || me.strong_count() == 0 {
                                break None;
                            }
                            if pool.running.load(SeqCst) < pool.limit.load(SeqCst) {
                                if let Some(j) = q.pop_front() {
                                    pool.running.fetch_add(1, SeqCst);
                                    pool.active.fetch_add(1, SeqCst);
                                    break Some(j);
                                }
                            }
                            pool.idle.fetch_add(1, SeqCst);
                            q = pool
                                .cv
                                .wait_timeout(q, std::time::Duration::from_millis(200))
                                .unwrap()
                                .0;
                            pool.idle.fetch_sub(1, SeqCst);
                        }
                    };
                    let Some((label, cfg)) = job else { break };
                    ABORTS.with(|a| a.set(0));
                    pool.queued.fetch_sub(1, SeqCst);
                    if let Some(r) = me.upgrade() {
                        // The result is in the memo; an error is found again by the analysis thread.
                        let _ = r.analyze(&label, &cfg);
                    }
                    pool.running.fetch_sub(1, SeqCst);
                    pool.active.fetch_sub(1, SeqCst);
                    pool.cv.notify_all();
                }
                pool.nthreads.fetch_sub(1, SeqCst);
            });
        if spawned.is_err() {
            pool.nthreads.fetch_sub(1, SeqCst);
            return false;
        }
        true
    }

    /// Analyzes `label` on a thread of its own (already counted in `running`, `active` and
    /// `helpers`).
    fn spawn_helper(&self, label: Label, cfg: BuildConfigurationKey) {
        let pool = self.par.pool.clone();
        let me = self.me.clone();
        let spawned = std::thread::Builder::new()
            .name("zel-analysis-helper".into())
            .stack_size(256 << 20)
            .spawn({
                let pool = pool.clone();
                let me = me.clone();
                move || {
                    WORKER.with(|w| w.set(true));
                    ABORTS.with(|a| a.set(0));
                    let r = me.upgrade();
                    if let Some(r) = &r {
                        let _ = r.analyze(&label, &cfg);
                    }
                    // Only the running slot is given up before the backlog is looked at: the
                    // helper and active reservations stay until that is done, so new batches
                    // cannot reuse them while this thread (and its stack) is still alive.
                    pool.running.fetch_sub(1, SeqCst);
                    // The slot this helper held may be what kept queued jobs waiting while every
                    // worker is parked on a claim: give it to a thread for them.
                    if let Some(r) = &r {
                        if !pool.quiescing.load(SeqCst) {
                            r.spawn_for_backlog();
                        }
                        r.par.helpers.fetch_sub(1, SeqCst);
                    }
                    pool.active.fetch_sub(1, SeqCst);
                    pool.cv.notify_all();
                }
            });
        if spawned.is_err() {
            if let Some(r) = me.upgrade() {
                r.par.helpers.fetch_sub(1, SeqCst);
            }
            pool.running.fetch_sub(1, SeqCst);
            pool.active.fetch_sub(1, SeqCst);
            // The analysis thread finds the dependency itself.
        }
    }

    /// A worker about to block gives up its running slot; a spare thread takes over when work
    /// is queued and no worker is idle.
    fn release_slot(&self) {
        let pool = &self.par.pool;
        pool.running.fetch_sub(1, SeqCst);
        if pool.queued.load(SeqCst) > 0 && pool.idle.load(SeqCst) == 0 {
            self.spawn_worker();
        }
        pool.cv.notify_all();
    }

    /// Queues `deps` (analyzed in `cfg`) for the workers, starting them on first use.
    pub(super) fn queue_dependencies(&self, deps: &[Label], cfg: &BuildConfigurationKey) {
        let pool = &self.par.pool;
        if pool.quiescing.load(SeqCst) {
            return;
        }
        while pool.nthreads.load(SeqCst) < self.par.workers() {
            if !self.spawn_worker() {
                break;
            }
        }
        let mut seen = self.par.seen.lock().unwrap();
        let mut q = pool.queue.lock().unwrap();
        if pool.quiescing.load(SeqCst) {
            return;
        }
        // A few dependencies of one target are analyzed at once by helper threads: the pool's
        // threads may all be parked on claims, and the analysis that announced them reaches them
        // one at a time.
        // A lone dependency is reached by the analysis that announced it, and idle workers take
        // what they can: helpers are for several dependencies with no worker to spare.
        let few = (2..=HELPER_FANOUT).contains(&deps.len())
            && pool
                .idle
                .load(SeqCst)
                .saturating_sub(pool.queued.load(SeqCst))
                < deps.len();
        let mut helped: Vec<Label> = Vec::new();
        for dep in deps {
            let k = key(dep, cfg);
            if seen.insert(k) && !self.cache.lock().unwrap().contains_key(&k) {
                // Within the helper cap and the pool's slots, counting those already taken by this batch.
                let taken = helped.len();
                if few
                    && self.par.helpers.load(SeqCst) + taken < MAX_HELPERS
                    && pool.running.load(SeqCst) + taken < pool.limit.load(SeqCst)
                {
                    helped.push(dep.clone());
                    continue;
                }
                pool.queued.fetch_add(1, SeqCst);
                q.push_back((dep.clone(), cfg.clone()));
            }
        }
        // Counted before the locks are released, so that a reset waits for them.
        for _ in &helped {
            self.par.helpers.fetch_add(1, SeqCst);
            pool.running.fetch_add(1, SeqCst);
            pool.active.fetch_add(1, SeqCst);
        }
        drop(q);
        drop(seen);
        for dep in helped {
            self.spawn_helper(dep, cfg.clone());
        }
        // Workers blocked on a claim have given up their slot but are not waiting for a job, so
        // work queued while all of them are parked would wait until one of them finishes (seconds
        // on a large graph). Start a thread for each job that has a free slot and no idle worker
        // to take it, as `release_slot` does for a worker that is about to block.
        self.spawn_for_backlog();
        pool.cv.notify_all();
        self.fetch_repos_of(deps);
    }

    /// Starts the fetch of each external repository a queued dependency lives in. The analysis
    /// of a dependency waits for its repository, and every thread that could take the job may
    /// already be parked (the pool is capped), so the fetch would only begin once the analysis
    /// that queued it reaches the dependency. Bazel's Skyframe requests all dependencies, so
    /// their repositories fetch together. Fetches are memoized per repository and a failure is
    /// reported by the later lookup, as for `prefetch_repo` elsewhere.
    fn fetch_repos_of(&self, deps: &[Label]) {
        const MAX_FETCH_THREADS: usize = 16;
        let resolver = self.loader.config().lookup.resolver.clone();
        if !resolver.can_prefetch_concurrently() {
            return;
        }
        let par = &self.par;
        if par.pool.quiescing.load(SeqCst) {
            return;
        }
        // Threads are counted under the queue lock, with the queue they serve, so that
        // concurrent callers cannot start more than the cap and a thread leaving cannot strand
        // a repository queued meanwhile.
        let start = {
            let mut fetching = par.fetching.lock().unwrap();
            let mut queue = par.fetch_queue.lock().unwrap();
            for dep in deps {
                let repo = dep.package_identifier().repository();
                if !repo.is_main() && fetching.insert(repo.clone()) {
                    par.fetch_active.fetch_add(1, SeqCst);
                    queue.push_back(repo.clone());
                }
            }
            if std::env::var_os("ZEL_FETCH_TRACE").is_some() {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                eprintln!(
                    "FETCHTRACE {now:.3} queue len={} threads={}",
                    queue.len(),
                    par.fetch_threads.load(SeqCst)
                );
            }
            let threads = par.fetch_threads.load(SeqCst);
            let start = queue
                .len()
                .saturating_sub(threads)
                .min(MAX_FETCH_THREADS.saturating_sub(threads));
            par.fetch_threads.fetch_add(start, SeqCst);
            start
        };
        for _ in 0..start {
            let me = self.me.clone();
            let resolver = resolver.clone();
            let context = zel_util::phase_timing::context_snapshot();
            let spawned = std::thread::Builder::new()
                .name("zel-repo-prefetch".into())
                .spawn(move || {
                    let _ctx = zel_util::phase_timing::adopt_context(&context);
                    loop {
                        // The resolver may be gone: only what the thread needs is held.
                        let Some(r) = me.upgrade() else { break };
                        let par = &r.par;
                        let repo = {
                            let mut queue = par.fetch_queue.lock().unwrap();
                            match queue.pop_front() {
                                Some(repo) => repo,
                                None => {
                                    par.fetch_threads.fetch_sub(1, SeqCst);
                                    break;
                                }
                            }
                        };
                        drop(r);
                        let t0 = std::time::Instant::now();
                        resolver.prefetch_repo(&repo);
                        if std::env::var_os("ZEL_FETCH_TRACE").is_some()
                            && t0.elapsed().as_millis() > 300
                        {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs_f64())
                                .unwrap_or(0.0);
                            eprintln!(
                                "FETCHTRACE {now:.3} prefetch {} fetch={}ms",
                                repo.name(),
                                t0.elapsed().as_millis()
                            );
                        }
                        if let Some(r) = me.upgrade() {
                            r.par.fetch_active.fetch_sub(1, SeqCst);
                        }
                    }
                });
            if spawned.is_err() {
                par.fetch_threads.fetch_sub(1, SeqCst);
            }
        }
    }

    /// Drops the fetches that have not started and waits for the running ones, so none outlives
    /// the command (the lockfile and the repository messages are final once it ends).
    fn quiesce_fetches(&self) {
        let par = &self.par;
        if par.fetch_active.load(SeqCst) == 0 {
            return;
        }
        {
            let mut fetching = par.fetching.lock().unwrap();
            let mut queue = par.fetch_queue.lock().unwrap();
            for repo in queue.drain(..) {
                fetching.remove(&repo);
                par.fetch_active.fetch_sub(1, SeqCst);
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        while par.fetch_active.load(SeqCst) > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// Starts workers for queued jobs that no thread outside a job can take: threads inside a
    /// job are parked on a claim or a fetch and do not look at the queue, while an idle or still
    /// starting thread takes one job itself. Bounded by the free slots and the thread cap;
    /// `spawn_worker` counts a new thread at once, so concurrent callers do not overshoot.
    fn spawn_for_backlog(&self) {
        // One caller at a time, so that two of them do not start threads for the same job or
        // past the cap (`spawn_worker` counts its thread before it returns).
        let _one_at_a_time = self.par.backlog.lock().unwrap();
        let pool = &self.par.pool;
        let nthreads = pool.nthreads.load(SeqCst);
        // `active` also counts helper threads, which take no jobs from the queue.
        let busy_workers = pool
            .active
            .load(SeqCst)
            .saturating_sub(self.par.helpers.load(SeqCst));
        let takers = nthreads.saturating_sub(busy_workers);
        let uncovered = pool.queued.load(SeqCst).saturating_sub(takers);
        let free = pool
            .limit
            .load(SeqCst)
            .saturating_sub(pool.running.load(SeqCst));
        let room = (self.par.workers() * 8).saturating_sub(nthreads);
        for _ in 0..uncovered.min(free).min(room) {
            if !self.spawn_worker() {
                break;
            }
        }
    }
}

/// The outcome of [`TargetResolver::claim_inflight`].
pub(super) enum Claim {
    /// This thread analyzes the key and must release it (`InflightClaim`).
    Mine,
    /// Another thread finished it; read the cache.
    Ready,
    /// Waiting could never finish (the holder waits on this thread) or took too long.
    Refused,
}

/// Releases a claimed key when the analysis ends, however it ends.
pub(super) struct InflightClaim<'a> {
    pub(super) resolver: &'a TargetResolver,
    pub(super) key: NodeKey,
    pub(super) held: bool,
}

impl Drop for InflightClaim<'_> {
    fn drop(&mut self) {
        if self.held {
            self.resolver.finish_inflight(&self.key);
        }
    }
}

#[cfg(test)]
mod inflight_tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use zel_analysis::BuildConfigurationKey;
    use zel_cmdline::Label;
    use zel_packages::{LoaderConfig, PackageLoader, SimpleRepoResolver};
    use zel_vfs::{FileSystem, InMemoryFileSystem, PathFragment};

    fn resolver() -> Arc<TargetResolver> {
        let fs = Arc::new(InMemoryFileSystem::default());
        let root = PathFragment::create("/ws");
        fs.create_directory_and_parents(&root).unwrap();
        let loader = PackageLoader::new(LoaderConfig::new(
            fs,
            Arc::new(SimpleRepoResolver::new(root)),
        ));
        let r = TargetResolver::new(loader, crate::AnalysisConfig::new());
        // A wake-up that never comes must fail the test, not be papered over by the re-check.
        r.par.recheck_ms.store(60_000, SeqCst);
        r
    }

    #[test]
    fn queued_dependencies_start_the_fetch_of_their_repositories_at_once() {
        struct Recording {
            inner: SimpleRepoResolver,
            fetched: Mutex<Vec<String>>,
        }
        impl zel_packages::lookup::RepoResolver for Recording {
            fn repo_root(&self, repo: &zel_cmdline::RepositoryName) -> Option<PathFragment> {
                self.inner.repo_root(repo)
            }
            fn prefetch_repo(&self, repo: &zel_cmdline::RepositoryName) {
                self.fetched.lock().unwrap().push(repo.name().to_string());
            }
            fn mapping(&self, o: &zel_cmdline::RepositoryName) -> zel_cmdline::RepositoryMapping {
                self.inner.mapping(o)
            }
        }
        let fs = Arc::new(InMemoryFileSystem::default());
        let root = PathFragment::create("/ws");
        fs.create_directory_and_parents(&root).unwrap();
        let mut inner = SimpleRepoResolver::new(root);
        inner
            .external
            .insert("r1".into(), PathFragment::create("/ext/r1"));
        let rr = Arc::new(Recording {
            inner,
            fetched: Default::default(),
        });
        let r = TargetResolver::new(
            PackageLoader::new(LoaderConfig::new(fs, rr.clone())),
            crate::AnalysisConfig::new(),
        );
        // No worker exists: the fetch must not depend on a thread taking the job.
        let deps = [
            Label::parse_canonical("@r1//a:x").unwrap(),
            Label::parse_canonical("@r1//b:y").unwrap(),
            Label::parse_canonical("//p:main").unwrap(),
        ];
        r.fetch_repos_of(&deps);
        r.fetch_repos_of(&deps);
        let started = Instant::now();
        while rr.fetched.lock().unwrap().is_empty() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(50));
        // Once per repository; the main repository is left alone.
        assert_eq!(*rr.fetched.lock().unwrap(), ["r1"]);
    }

    #[test]
    fn repository_fetches_are_bounded_and_a_reset_waits_for_them() {
        struct Gate {
            inner: SimpleRepoResolver,
            running: AtomicUsize,
            peak: AtomicUsize,
            open: AtomicBool,
            done: AtomicUsize,
        }
        impl zel_packages::lookup::RepoResolver for Gate {
            fn repo_root(&self, repo: &zel_cmdline::RepositoryName) -> Option<PathFragment> {
                self.inner.repo_root(repo)
            }
            fn prefetch_repo(&self, _repo: &zel_cmdline::RepositoryName) {
                let n = self.running.fetch_add(1, SeqCst) + 1;
                self.peak.fetch_max(n, SeqCst);
                while !self.open.load(SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                self.running.fetch_sub(1, SeqCst);
                self.done.fetch_add(1, SeqCst);
            }
            fn mapping(&self, o: &zel_cmdline::RepositoryName) -> zel_cmdline::RepositoryMapping {
                self.inner.mapping(o)
            }
        }
        let fs = Arc::new(InMemoryFileSystem::default());
        let root = PathFragment::create("/ws");
        fs.create_directory_and_parents(&root).unwrap();
        let gate = Arc::new(Gate {
            inner: SimpleRepoResolver::new(root),
            running: Default::default(),
            peak: Default::default(),
            open: AtomicBool::new(false),
            done: Default::default(),
        });
        let r = TargetResolver::new(
            PackageLoader::new(LoaderConfig::new(fs, gate.clone())),
            crate::AnalysisConfig::new(),
        );
        let deps: Vec<Label> = (0..40)
            .map(|i| Label::parse_canonical(&format!("@r{i}//a:x")).unwrap())
            .collect();
        // Several analysis threads queue dependencies at the same time.
        std::thread::scope(|scope| {
            for chunk in deps.chunks(5) {
                let r = &r;
                scope.spawn(move || r.fetch_repos_of(chunk));
            }
        });
        let started = Instant::now();
        while gate.running.load(SeqCst) < 16 && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(gate.peak.load(SeqCst), 16, "at most 16 fetches at once");
        // A reset drops the fetches that have not started and waits for the 16 that run.
        let opener = {
            let gate = gate.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                gate.open.store(true, SeqCst);
            })
        };
        r.quiesce_workers();
        assert_eq!(gate.running.load(SeqCst), 0, "no fetch outlives the reset");
        assert_eq!(gate.done.load(SeqCst), 16);
        opener.join().unwrap();
        // The dropped repositories can be queued again.
        r.fetch_repos_of(&deps);
        let started = Instant::now();
        while gate.done.load(SeqCst) < 40 && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(gate.done.load(SeqCst), 40);
    }

    /// Two keys whose waiters sleep on different condition variables.
    fn keys_in_different_shards() -> (NodeKey, NodeKey) {
        let cfg = BuildConfigurationKey::default();
        let first = NodeKey::new(&Label::parse_canonical("//p:t0").unwrap(), &cfg);
        for i in 1..1000 {
            let second = NodeKey::new(&Label::parse_canonical(&format!("//p:t{i}")).unwrap(), &cfg);
            if done_shard(&first) != done_shard(&second) {
                return (first, second);
            }
        }
        panic!("no two keys in different shards");
    }

    #[test]
    fn a_finished_key_wakes_its_waiter_without_the_recheck() {
        let r = resolver();
        let (k1, k2) = keys_in_different_shards();
        assert!(matches!(r.claim_inflight(&k1), Claim::Mine));
        // A waiter for another key parks on the other shard and must not be what wakes k1's.
        let me = std::thread::current().id();
        r.par.inflight.lock().unwrap().insert(k2, me);
        let r2 = r.clone();
        let other = std::thread::spawn(move || {
            let claim = r2.claim_inflight(&k2);
            if matches!(claim, Claim::Mine) {
                r2.finish_inflight(&k2);
            }
        });
        let r1 = r.clone();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            let claim = r1.claim_inflight(&k1);
            if matches!(claim, Claim::Mine) {
                r1.finish_inflight(&k1);
            }
            claim
        });
        // Let both waiters park, then finish only k1.
        while r.par.waiters.load(SeqCst) < 2 && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        r.finish_inflight(&k1);
        let claim = waiter.join().unwrap();
        assert!(
            matches!(claim, Claim::Mine),
            "the waiter takes the key over"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "woken by the finish, not by the 60 s re-check"
        );
        // Release the other waiter too.
        r.finish_inflight(&k2);
        other.join().unwrap();
    }

    /// A few dependencies announced together are analyzed on helper threads, which are counted
    /// while they run and leave every counter as it was once they finish.
    #[test]
    fn helpers_are_counted_while_they_run_and_leave_the_counters_as_they_were() {
        let r = resolver();
        r.set_analysis_threads(4);
        let pool = r.par.pool.clone();
        // Workers exist already, so only helpers are started.
        pool.nthreads.store(r.par.workers(), SeqCst);
        pool.idle.store(0, SeqCst);
        let deps = [
            Label::parse_canonical("//p:t0").unwrap(),
            Label::parse_canonical("//p:t1").unwrap(),
        ];
        r.queue_dependencies(&deps, &BuildConfigurationKey::default());
        assert!(
            pool.queue.lock().unwrap().is_empty(),
            "both went to helpers, none to the queue"
        );
        let started = std::time::Instant::now();
        while r.par.helpers.load(SeqCst) != 0
            || pool.running.load(SeqCst) != 0
            || pool.active.load(SeqCst) != 0
        {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "helpers finish and release their slots"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pool.queued.load(SeqCst), 0);
    }

    /// Every worker is parked on a claim (inside a job, its slot given up, not waiting for a
    /// job): work queued meanwhile gets a thread of its own instead of waiting for one of them to
    /// finish.
    #[test]
    fn queued_work_gets_a_thread_when_every_worker_is_parked() {
        let r = resolver();
        // A few dependencies at a time get helper threads; this test is about the queue.
        r.par.helpers.store(MAX_HELPERS, SeqCst);
        r.set_analysis_threads(2);
        r.par.pool.nthreads.store(2, SeqCst);
        r.par.pool.active.store(2 + MAX_HELPERS, SeqCst);
        let label = Label::parse_canonical("//p:t0").unwrap();
        r.queue_dependencies(&[label], &BuildConfigurationKey::default());
        assert_eq!(
            r.par.pool.nthreads.load(SeqCst),
            3,
            "a thread was started for the queued job"
        );
    }

    /// A worker that is idle or still starting takes the job, and a full set of slots has no room
    /// for another thread: nothing is started.
    #[test]
    fn queued_work_gets_threads_only_for_jobs_no_free_worker_can_take_and_only_with_a_free_slot() {
        let label = Label::parse_canonical("//p:t0").unwrap();
        let cfg = BuildConfigurationKey::default();
        // One of the two workers is not inside a job (idle or starting): it takes the one job.
        let r = resolver();
        r.par.helpers.store(MAX_HELPERS, SeqCst);
        r.set_analysis_threads(2);
        r.par.pool.nthreads.store(2, SeqCst);
        r.par.pool.active.store(1 + MAX_HELPERS, SeqCst);
        r.queue_dependencies(std::slice::from_ref(&label), &cfg);
        assert_eq!(r.par.pool.nthreads.load(SeqCst), 2);
        // A second job has no taker: one thread is started for it.
        let other = Label::parse_canonical("//p:t1").unwrap();
        r.queue_dependencies(std::slice::from_ref(&other), &cfg);
        assert_eq!(r.par.pool.nthreads.load(SeqCst), 3);
        // Every worker runs: no free slot.
        let r = resolver();
        r.par.helpers.store(MAX_HELPERS, SeqCst);
        r.set_analysis_threads(2);
        r.par.pool.nthreads.store(2, SeqCst);
        r.par.pool.active.store(2 + MAX_HELPERS, SeqCst);
        r.par.pool.running.store(2, SeqCst);
        r.queue_dependencies(std::slice::from_ref(&label), &cfg);
        assert_eq!(r.par.pool.nthreads.load(SeqCst), 2);
    }

    /// Callers that start a worker at the same time (a parking worker, a finishing helper, the
    /// backlog) cannot grow the pool past its cap together.
    #[test]
    fn concurrent_callers_cannot_start_workers_past_the_cap() {
        let r = resolver();
        r.set_analysis_threads(2);
        let cap = r.par.workers() * 8;
        r.par.pool.nthreads.store(cap - 1, SeqCst);
        let started = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (r, started, barrier) = (r.clone(), started.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    if r.spawn_worker() {
                        started.fetch_add(1, SeqCst);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(started.load(SeqCst), 1, "only the one free place was taken");
        assert!(r.par.pool.nthreads.load(SeqCst) <= cap);
    }

    #[test]
    fn a_cycle_between_keys_on_different_condition_variables_is_refused() {
        let r = resolver();
        let (k1, k2) = keys_in_different_shards();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let run = |mine: NodeKey, other: NodeKey| {
            let r = r.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                assert!(matches!(r.claim_inflight(&mine), Claim::Mine));
                barrier.wait();
                let started = Instant::now();
                let claim = r.claim_inflight(&other);
                let refused = matches!(claim, Claim::Refused);
                // Whoever detected the cycle backs off; the other can then take over.
                r.finish_inflight(&mine);
                if matches!(claim, Claim::Mine) {
                    r.finish_inflight(&other);
                }
                (refused, started.elapsed())
            })
        };
        let a = run(k1, k2);
        let b = run(k2, k1);
        let (ra, ta) = a.join().unwrap();
        let (rb, tb) = b.join().unwrap();
        assert!(ra || rb, "one of the two waits is refused as a cycle");
        assert!(
            ta.max(tb) < Duration::from_secs(20),
            "no thread sleeps out the re-check"
        );
    }
}
