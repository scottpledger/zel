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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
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

/// Spare threads a blocked worker may be replaced by, per analysis thread. A worker waiting for a
/// target another thread analyzes keeps its thread; with too few, every thread ends up waiting
/// while thousands of jobs sit queued. `ZEL_ANALYSIS_THREAD_FACTOR` overrides it.
fn thread_cap_factor() -> usize {
    static FACTOR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *FACTOR.get_or_init(|| {
        std::env::var("ZEL_ANALYSIS_THREAD_FACTOR")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| *n >= 1)
            .unwrap_or(32)
    })
}

pub(super) struct ParallelAnalysis {
    /// Threads that run analysis at the same time, the calling thread included (0 or 1: none).
    threads: AtomicUsize,
    overridden: AtomicBool,
    pool: std::sync::Arc<Pool>,
    /// Keys already handed to the workers.
    seen: Mutex<HashSet<NodeKey>>,
    /// Keys being analyzed, with the thread analyzing them.
    inflight: Mutex<HashMap<NodeKey, std::thread::ThreadId>>,
    /// The key each blocked thread waits for (to refuse waits that cannot finish).
    waiting_on: Mutex<HashMap<std::thread::ThreadId, NodeKey>>,
    done: Condvar,
    waiters: AtomicUsize,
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
            seen: Mutex::new(HashSet::new()),
            inflight: Mutex::new(HashMap::new()),
            waiting_on: Mutex::new(HashMap::new()),
            done: Condvar::new(),
            waiters: AtomicUsize::new(0),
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
        if Self::is_worker() || self.par.pool.nthreads.load(SeqCst) == 0 {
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
            self.par.done.notify_all();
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
            inflight = self
                .par
                .done
                .wait_timeout(inflight, std::time::Duration::from_millis(5))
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

    /// Starts a worker thread; false when the system refuses one (the count is not kept).
    fn spawn_worker(&self) -> bool {
        let pool = self.par.pool.clone();
        let i = pool.nthreads.fetch_add(1, SeqCst);
        let me = self.me.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("zel-analysis-{i}"))
            .stack_size(256 << 20)
            .spawn(move || {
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
            // A refused thread (limits, address space) must not count: replacements stop
            // while workers block otherwise.
            self.par.pool.nthreads.fetch_sub(1, SeqCst);
            return false;
        }
        true
    }

    /// A worker about to block gives up its running slot; a spare thread takes over when work
    /// is queued and no worker is idle.
    fn release_slot(&self) {
        let pool = &self.par.pool;
        pool.running.fetch_sub(1, SeqCst);
        if pool.queued.load(SeqCst) > 0
            && pool.idle.load(SeqCst) == 0
            && pool.nthreads.load(SeqCst) < self.par.workers() * thread_cap_factor()
        {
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
        if pool.nthreads.load(SeqCst) == 0 {
            // No worker could start: nothing would run the jobs, and a reset that finds no
            // workers would leave them queued for the next analysis.
            return;
        }
        let mut seen = self.par.seen.lock().unwrap();
        let mut q = pool.queue.lock().unwrap();
        if pool.quiescing.load(SeqCst) {
            return;
        }
        for dep in deps {
            let k = key(dep, cfg);
            if seen.insert(k) && !self.cache.lock().unwrap().contains_key(&k) {
                pool.queued.fetch_add(1, SeqCst);
                q.push_back((dep.clone(), cfg.clone()));
            }
        }
        drop(q);
        pool.cv.notify_all();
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
