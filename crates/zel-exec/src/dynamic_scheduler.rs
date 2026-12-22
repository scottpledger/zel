//! Local-branch scheduler of dynamic execution (`DynamicSpawnStrategy.waitingLocalJobs` +
//! `ShrinkableSemaphore`): the local branch of a dynamically executed spawn only starts once a
//! permit is free, so a clean build does not flood the local machine while remote execution
//! does the work.
//!
//! * `--experimental_dynamic_local_load_factor`: `0` limits concurrent local branches to
//!   `--jobs`; `> 0` limits them to the available CPUs and, when `< 1`, shrinks the permits as
//!   the queue of waiting local branches grows.
//! * `--experimental_dynamic_slow_remote_time`: when the oldest waiting local branch has waited
//!   longer than this, it is scheduled first (otherwise the newest waiting one goes first).

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

struct Waiting {
    id: u64,
    created: Instant,
}

struct State {
    /// Available permits; may go negative after a shrink (`Semaphore.reducePermits`).
    permits: i64,
    /// `permitsPreviouslyShrunkBy`.
    shrunk_by: i64,
    waiting: VecDeque<Waiting>,
    granted_ids: Vec<u64>,
    next_id: u64,
}

pub struct LocalJobScheduler {
    total_permits: i64,
    max_load: i64,
    load_factor: f64,
    slow_remote_time: Duration,
    state: Mutex<State>,
    changed: Condvar,
}

impl std::fmt::Debug for LocalJobScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalJobScheduler")
            .field("total_permits", &self.total_permits)
            .finish()
    }
}

/// A scheduled (permit-holding) local branch; releases its permit when dropped.
pub struct LocalPermit<'a> {
    scheduler: &'a LocalJobScheduler,
}

impl Drop for LocalPermit<'_> {
    fn drop(&mut self) {
        let mut st = self.scheduler.state.lock().unwrap();
        st.permits += 1;
        self.scheduler.try_schedule(&mut st);
        drop(st);
        self.scheduler.changed.notify_all();
    }
}

impl LocalJobScheduler {
    /// `new ShrinkableSemaphore(loadFactor > 0 ? numCpus : jobs, jobs, loadFactor)`.
    pub fn new(num_cpus: usize, jobs: usize, load_factor: f64, slow_remote_time: Duration) -> Self {
        let total = if load_factor > 0.0 { num_cpus } else { jobs }.max(1) as i64;
        LocalJobScheduler {
            total_permits: total,
            max_load: (jobs as i64).max(1),
            load_factor,
            slow_remote_time,
            state: Mutex::new(State {
                permits: total,
                shrunk_by: 0,
                waiting: VecDeque::new(),
                granted_ids: Vec::new(),
                next_id: 0,
            }),
            changed: Condvar::new(),
        }
    }

    /// `ShrinkableSemaphore.updateLoad`.
    fn update_load(&self, st: &mut State, load: usize) {
        if self.load_factor > 0.0 && self.load_factor < 1.0 {
            let shrink_factor =
                (1.0 - self.load_factor) * (load as f32 as f64 / self.max_load as f64);
            let shrink_by =
                ((self.total_permits as f64 * shrink_factor) as i64).min(self.total_permits - 1);
            let reduction = shrink_by - st.shrunk_by;
            st.shrunk_by = shrink_by;
            st.permits -= reduction;
        }
    }

    /// `DynamicSpawnStrategy.tryScheduleLocalJob`.
    fn try_schedule(&self, st: &mut State) {
        self.update_load(st, st.waiting.len());
        while !st.waiting.is_empty() && st.permits > 0 {
            st.permits -= 1;
            let slow = !self.slow_remote_time.is_zero()
                && st
                    .waiting
                    .front()
                    .is_some_and(|w| w.created.elapsed() > self.slow_remote_time);
            let job = if slow {
                st.waiting.pop_front()
            } else {
                st.waiting.pop_back()
            };
            let job = job.expect("waiting is non-empty");
            st.granted_ids.push(job.id);
        }
    }

    /// Queues a local branch and blocks until it is scheduled. Returns `None` when `cancelled`
    /// reports true first (the branch is removed from the queue).
    pub fn acquire(&self, cancelled: &dyn Fn() -> bool) -> Option<LocalPermit<'_>> {
        let mut st = self.state.lock().unwrap();
        let id = st.next_id;
        st.next_id += 1;
        st.waiting.push_back(Waiting {
            id,
            created: Instant::now(),
        });
        self.try_schedule(&mut st);
        loop {
            if let Some(pos) = st.granted_ids.iter().position(|g| *g == id) {
                st.granted_ids.swap_remove(pos);
                return Some(LocalPermit { scheduler: self });
            }
            if cancelled() {
                st.waiting.retain(|w| w.id != id);
                // Removing a waiter lowers the load, which may free shrunk permits.
                self.try_schedule(&mut st);
                drop(st);
                self.changed.notify_all();
                return None;
            }
            // A slow-remote deadline passing is not an event of its own: poll.
            let (g, _) = self
                .changed
                .wait_timeout(st, Duration::from_millis(5))
                .unwrap();
            st = g;
            // The oldest job may have turned "slow" without any other state change.
            if !self.slow_remote_time.is_zero() {
                self.try_schedule(&mut st);
            }
        }
    }

    #[cfg(test)]
    fn waiting_len(&self) -> usize {
        self.state.lock().unwrap().waiting.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn permits_limit_concurrent_local_branches_to_jobs() {
        let s = LocalJobScheduler::new(8, 2, 0.0, Duration::ZERO);
        let never = || false;
        let p1 = s.acquire(&never).unwrap();
        let _p2 = s.acquire(&never).unwrap();
        // A third branch blocks until it is cancelled.
        let flag = AtomicBool::new(false);
        std::thread::scope(|sc| {
            // Cancel the blocked branch even if an assertion below fails, otherwise the scope
            // would wait for it forever and the test would hang instead of failing.
            struct Cancel<'a>(&'a AtomicBool);
            impl Drop for Cancel<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let _cancel = Cancel(&flag);
            let h = sc.spawn(|| s.acquire(&|| flag.load(Ordering::SeqCst)).is_none());
            // A fixed sleep is not enough for the thread to queue on slow (Windows CI) runners.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while s.waiting_len() < 1 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(s.waiting_len(), 1);
            flag.store(true, Ordering::SeqCst);
            assert!(h.join().unwrap());
        });
        assert_eq!(s.waiting_len(), 0);
        drop(p1);
        assert!(s.acquire(&never).is_some());
    }

    #[test]
    fn newest_waiting_branch_goes_first() {
        let s = Arc::new(LocalJobScheduler::new(1, 1, 0.0, Duration::ZERO));
        let held = s.acquire(&|| false).unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hs = Vec::new();
        for i in 0..3 {
            let (sched, order) = (s.clone(), order.clone());
            hs.push(std::thread::spawn(move || {
                let p = sched.acquire(&|| false).unwrap();
                order.lock().unwrap().push(i);
                std::thread::sleep(Duration::from_millis(10));
                drop(p);
            }));
            // Wait until this branch is actually queued, so arrival order is deterministic
            // even on slow runners (a fixed sleep is not enough on Windows CI).
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while s.waiting_len() < i + 1 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "branch {i} never queued"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        drop(held);
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![2, 1, 0]);
    }

    #[test]
    fn slow_remote_time_promotes_the_oldest_waiting_branch() {
        let s = Arc::new(LocalJobScheduler::new(1, 1, 0.0, Duration::from_millis(60)));
        let held = s.acquire(&|| false).unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hs = Vec::new();
        for i in 0..2 {
            let (s, order) = (s.clone(), order.clone());
            hs.push(std::thread::spawn(move || {
                let p = s.acquire(&|| false).unwrap();
                order.lock().unwrap().push(i);
                drop(p);
            }));
            std::thread::sleep(Duration::from_millis(40));
        }
        std::thread::sleep(Duration::from_millis(80));
        drop(held);
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![0, 1]);
    }

    #[test]
    fn load_factor_shrinks_permits_as_the_queue_grows() {
        // 4 cpus, load factor 0.5, max load 4: with 4 waiters the shrink is
        // min((int)(4 * 0.5 * 4/4), 3) = 2 permits.
        let s = LocalJobScheduler::new(4, 4, 0.5, Duration::ZERO);
        let mut st = s.state.lock().unwrap();
        s.update_load(&mut st, 4);
        assert_eq!(st.permits, 2);
        s.update_load(&mut st, 0);
        assert_eq!(st.permits, 4);
    }
}
