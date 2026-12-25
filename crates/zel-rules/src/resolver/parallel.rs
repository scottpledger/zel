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
    /// Output buffers of the analyses running on this worker thread (innermost last).
    static FRAMES: std::cell::RefCell<Vec<Vec<OutEntry>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Something an analysis reports that the serial analysis would append to a shared list.
pub(super) enum OutEntry {
    /// A rule warning (`TargetResolver::warnings`).
    Warn(String),
    /// The analysis looked up this key at this point (its output goes here when first replayed).
    Dep(NodeKey),
}

type Job = (Label, BuildConfigurationKey);

pub(super) struct ParallelAnalysis {
    /// Threads that run analysis at the same time, the calling thread included (0 or 1: none).
    threads: AtomicUsize,
    overridden: AtomicBool,
    queue: Mutex<VecDeque<Job>>,
    queue_cv: Condvar,
    queued: AtomicUsize,
    started: AtomicBool,
    /// Keys already handed to the workers.
    seen: Mutex<HashSet<NodeKey>>,
    /// Keys being analyzed, with the thread analyzing them.
    inflight: Mutex<HashMap<NodeKey, std::thread::ThreadId>>,
    /// The key each blocked thread waits for (to refuse waits that cannot finish).
    waiting_on: Mutex<HashMap<std::thread::ThreadId, NodeKey>>,
    done: Condvar,
    waiters: AtomicUsize,
    /// Workers running a job (not blocked).
    running: AtomicUsize,
    /// Workers waiting for a job.
    idle: AtomicUsize,
    nthreads: AtomicUsize,
    /// Outputs of the analyses a worker finished, until the analysis thread first looks them up.
    pending: Mutex<HashMap<NodeKey, Vec<OutEntry>>>,
    pending_len: AtomicUsize,
}

impl ParallelAnalysis {
    pub(super) fn from_env() -> Self {
        let env = std::env::var("ZEL_ANALYSIS_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok());
        Self {
            threads: AtomicUsize::new(env.unwrap_or(0)),
            overridden: AtomicBool::new(env.is_some()),
            queue: Mutex::new(VecDeque::new()),
            queue_cv: Condvar::new(),
            queued: AtomicUsize::new(0),
            started: AtomicBool::new(false),
            seen: Mutex::new(HashSet::new()),
            inflight: Mutex::new(HashMap::new()),
            waiting_on: Mutex::new(HashMap::new()),
            done: Condvar::new(),
            waiters: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            idle: AtomicUsize::new(0),
            nthreads: AtomicUsize::new(0),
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
        if !self.par.overridden.load(SeqCst) && !self.par.started.load(SeqCst) {
            self.par.threads.store(threads, SeqCst);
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
            FRAMES.with(|f| f.borrow_mut().push(Vec::new()));
        }
    }

    /// The analysis of the innermost key ended; returns what it reported.
    pub(super) fn end_frame() -> Vec<OutEntry> {
        if Self::is_worker() {
            FRAMES.with(|f| f.borrow_mut().pop()).unwrap_or_default()
        } else {
            Vec::new()
        }
    }

    /// The analysis on the stack looked `k` up.
    pub(super) fn record_lookup(k: NodeKey) {
        if Self::is_worker() {
            FRAMES.with(|f| {
                if let Some(top) = f.borrow_mut().last_mut() {
                    top.push(OutEntry::Dep(k));
                }
            });
        }
    }

    /// Reports an analysis-time rule warning.
    pub(super) fn report_warning(&self, w: String) {
        if Self::is_worker() {
            let buffered = FRAMES.with(|f| {
                f.borrow_mut()
                    .last_mut()
                    .map(|top| top.push(OutEntry::Warn(w.clone())))
                    .is_some()
            });
            if buffered {
                return;
            }
        }
        self.warnings.lock().unwrap().push(w);
    }

    /// A worker finished analyzing `k` (a new cache entry): keep its outputs until the analysis
    /// thread asks for it. Must run before the cache insert.
    pub(super) fn park_outputs(&self, k: NodeKey, entries: Vec<OutEntry>) {
        self.par.pending.lock().unwrap().insert(k, entries);
        self.par.pending_len.fetch_add(1, SeqCst);
    }

    /// A worker analyzed a key that already had an entry: its outputs are not needed.
    pub(super) fn drop_parked(&self, k: NodeKey) {
        let _ = self.take_pending(k);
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

    /// Drops the buffered outputs (the analysis state is being reset).
    pub(super) fn clear_parallel_state(&self) {
        self.par.pending.lock().unwrap().clear();
        self.par.pending_len.store(0, SeqCst);
        self.par.seen.lock().unwrap().clear();
    }

    // ---- in-flight keys ----

    pub(super) fn mark_inflight(&self, k: NodeKey) {
        if self.parallel_enabled() {
            self.par
                .inflight
                .lock()
                .unwrap()
                .insert(k, std::thread::current().id());
        }
    }

    pub(super) fn finish_inflight(&self, k: &NodeKey) {
        if self.parallel_enabled() {
            self.par.inflight.lock().unwrap().remove(k);
            if self.par.waiters.load(SeqCst) > 0 {
                self.par.done.notify_all();
            }
        }
    }

    /// Waits while another thread analyzes `k`, so the same target is not analyzed twice at once.
    /// Returns `Err` without waiting when that wait could never finish: the holder is this
    /// thread, or waits (through other holders) for a key this thread holds.
    pub(super) fn wait_for_inflight(&self, k: &NodeKey) -> Result<(), ()> {
        let mut inflight = self.par.inflight.lock().unwrap();
        let Some(holder) = inflight.get(k).copied() else {
            return Ok(());
        };
        let me = std::thread::current().id();
        {
            let waiting = self.par.waiting_on.lock().unwrap();
            let mut cur = holder;
            for _ in 0..10_000 {
                if cur == me {
                    return Err(());
                }
                let Some(next) = waiting.get(&cur).and_then(|nk| inflight.get(nk)) else {
                    break;
                };
                cur = *next;
            }
        }
        let prev = self.par.waiting_on.lock().unwrap().insert(me, *k);
        self.par.waiters.fetch_add(1, SeqCst);
        let worker = Self::is_worker();
        if worker {
            drop(inflight);
            self.release_slot();
            inflight = self.par.inflight.lock().unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while inflight.contains_key(k) && std::time::Instant::now() < deadline {
            inflight = self
                .par
                .done
                .wait_timeout(inflight, std::time::Duration::from_millis(5))
                .unwrap()
                .0;
        }
        drop(inflight);
        if worker {
            self.par.running.fetch_add(1, SeqCst);
        }
        self.par.waiters.fetch_sub(1, SeqCst);
        let mut waiting = self.par.waiting_on.lock().unwrap();
        match prev {
            Some(p) => waiting.insert(me, p),
            None => waiting.remove(&me),
        };
        Ok(())
    }

    // ---- workers ----

    fn spawn_worker(&self) {
        let i = self.par.nthreads.fetch_add(1, SeqCst);
        let me = self.me.clone();
        let limit = self.par.workers();
        let _ = std::thread::Builder::new()
            .name(format!("zel-analysis-{i}"))
            .stack_size(256 << 20)
            .spawn(move || {
                WORKER.with(|w| w.set(true));
                loop {
                    let Some(r) = me.upgrade() else { break };
                    let job = {
                        let mut q = r.par.queue.lock().unwrap();
                        loop {
                            if r.par.running.load(SeqCst) < limit {
                                if let Some(j) = q.pop_front() {
                                    r.par.running.fetch_add(1, SeqCst);
                                    break Some(j);
                                }
                            }
                            r.par.idle.fetch_add(1, SeqCst);
                            let (g, t) = r
                                .par
                                .queue_cv
                                .wait_timeout(q, std::time::Duration::from_millis(200))
                                .unwrap();
                            q = g;
                            r.par.idle.fetch_sub(1, SeqCst);
                            if t.timed_out() && me.strong_count() == 0 {
                                break None;
                            }
                        }
                    };
                    let Some((label, cfg)) = job else { break };
                    r.par.queued.fetch_sub(1, SeqCst);
                    // The result is in the memo; an error is found again by the analysis thread.
                    let _ = r.analyze(&label, &cfg);
                    r.par.running.fetch_sub(1, SeqCst);
                    r.par.queue_cv.notify_all();
                }
            });
    }

    /// A worker about to block gives up its running slot; a spare thread takes over when work
    /// is queued and no worker is idle.
    fn release_slot(&self) {
        self.par.running.fetch_sub(1, SeqCst);
        if self.par.queued.load(SeqCst) > 0
            && self.par.idle.load(SeqCst) == 0
            && self.par.nthreads.load(SeqCst) < self.par.workers() * 8
        {
            self.spawn_worker();
        }
        self.par.queue_cv.notify_all();
    }

    /// Queues `deps` (analyzed in `cfg`) for the workers, starting them on first use.
    pub(super) fn queue_dependencies(&self, deps: &[Label], cfg: &BuildConfigurationKey) {
        if !self.par.started.swap(true, SeqCst) {
            for _ in 0..self.par.workers() {
                self.spawn_worker();
            }
        }
        let mut seen = self.par.seen.lock().unwrap();
        let mut q = self.par.queue.lock().unwrap();
        for dep in deps {
            let k = key(dep, cfg);
            if seen.insert(k) && !self.cache.lock().unwrap().contains_key(&k) {
                self.par.queued.fetch_add(1, SeqCst);
                q.push_back((dep.clone(), cfg.clone()));
            }
        }
        drop(q);
        self.par.queue_cv.notify_all();
    }
}
