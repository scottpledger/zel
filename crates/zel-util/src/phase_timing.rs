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

//! Opt-in wall-clock accounting for the loading and analysis phases.
//!
//! Set `ZEL_ANALYSIS_TIMING=1` to have each span (`phase_timing::span("name")`) record its
//! inclusive and self time, and to print a table after analysis. Self time excludes nested spans
//! on the same thread, so the self column sums to the traced wall time on a single-threaded run
//! even though spans recurse (`analyze_target` -> `analyze_target`). When the analysis later runs
//! on several threads, per-thread self times add up to CPU time, which together with the wall
//! time of the phase gives the achieved parallelism.
//!
//! Disabled spans cost one relaxed atomic load.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static ENABLED: AtomicU8 = AtomicU8::new(0); // 0 = unknown, 1 = off, 2 = on

/// Whether `ZEL_ANALYSIS_TIMING` requests span accounting.
pub fn enabled() -> bool {
    match ENABLED.load(Ordering::Relaxed) {
        0 => {
            let on =
                std::env::var_os("ZEL_ANALYSIS_TIMING").is_some_and(|v| v != "0" && !v.is_empty());
            ENABLED.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
        v => v == 2,
    }
}

/// Forces accounting on or off (tests).
pub fn set_enabled(on: bool) {
    ENABLED.store(if on { 2 } else { 1 }, Ordering::Relaxed);
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct SpanStats {
    pub count: u64,
    pub inclusive: Duration,
    pub own: Duration,
}

static TOTALS: Mutex<BTreeMap<&'static str, SpanStats>> = Mutex::new(BTreeMap::new());

thread_local! {
    /// Time spent in already-finished child spans, one slot per open span on this thread.
    static OPEN: RefCell<Vec<Duration>> = const { RefCell::new(Vec::new()) };
}

static PHASES: Mutex<BTreeMap<String, Vec<&'static str>>> = Mutex::new(BTreeMap::new());

fn wait_log_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("ZEL_WAIT_LOG").is_some())
}

/// The innermost open spans of `thread` (diagnostics for `ZEL_WAIT_LOG`).
pub fn current_phases(thread: &str) -> String {
    let p = PHASES.lock().unwrap();
    match p.get(thread) {
        Some(v) => v.iter().rev().take(3).copied().collect::<Vec<_>>().join("<"),
        None => String::new(),
    }
}

fn thread_key() -> String {
    format!("{:?}", std::thread::current().id())
}

/// Guard returned by [`span`]; records on drop.
pub struct Span {
    name: &'static str,
    start: Option<Instant>,
}

/// Starts a named span. Cheap no-op unless [`enabled`].
pub fn span(name: &'static str) -> Span {
    if !enabled() {
        return Span { name, start: None };
    }
    OPEN.with(|o| o.borrow_mut().push(Duration::ZERO));
    if wait_log_on() {
        PHASES.lock().unwrap().entry(thread_key()).or_default().push(name);
    }
    Span {
        name,
        start: Some(Instant::now()),
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some(start) = self.start else { return };
        let inclusive = start.elapsed();
        if wait_log_on() {
            if let Some(v) = PHASES.lock().unwrap().get_mut(&thread_key()) {
                v.pop();
            }
        }
        let children = OPEN.with(|o| {
            let mut o = o.borrow_mut();
            let children = o.pop().unwrap_or_default();
            if let Some(parent) = o.last_mut() {
                *parent += inclusive;
            }
            children
        });
        let mut t = TOTALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let e = t.entry(self.name).or_default();
        e.count += 1;
        e.inclusive += inclusive;
        e.own += inclusive.saturating_sub(children);
    }
}

/// User plus system CPU time of this process so far, where the platform reports it. Divided by
/// the wall time of a region it gives the number of cores kept busy, which (unlike the summed
/// self time of the spans) does not count time spent blocked.
pub fn process_cpu_time() -> Option<Duration> {
    #[cfg(unix)]
    {
        // SAFETY: `getrusage` fills the zeroed `rusage` it is given; nothing else is touched.
        let ru = unsafe {
            let mut ru: libc::rusage = std::mem::zeroed();
            if libc::getrusage(libc::RUSAGE_SELF, &mut ru) != 0 {
                return None;
            }
            ru
        };
        let tv = |t: libc::timeval| {
            Duration::new(
                u64::try_from(t.tv_sec).unwrap_or(0),
                u32::try_from(t.tv_usec).unwrap_or(0).saturating_mul(1000),
            )
        };
        Some(tv(ru.ru_utime) + tv(ru.ru_stime))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Locks `m`, and when timing is on records the time spent waiting for it under the span `name`
/// (so a contended lock shows up as its own row, and its wait is not charged to the caller's
/// span). Without timing this is a plain lock.
pub fn locked<'a, T>(
    m: &'a std::sync::Mutex<T>,
    name: &'static str,
) -> std::sync::MutexGuard<'a, T> {
    if !enabled() {
        return m.lock().unwrap();
    }
    if let Ok(g) = m.try_lock() {
        return g;
    }
    let _wait = span(name);
    m.lock().unwrap()
}

/// Returns the totals recorded so far and clears them.
pub fn take() -> BTreeMap<&'static str, SpanStats> {
    std::mem::take(
        &mut *TOTALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// Renders `stats` as a table sorted by self time. `wall` is the wall time of the traced region.
pub fn render(
    stats: &BTreeMap<&'static str, SpanStats>,
    wall: Duration,
    cpu: Option<Duration>,
) -> String {
    let mut rows: Vec<_> = stats.iter().collect();
    rows.sort_by_key(|a| std::cmp::Reverse(a.1.own));
    let total_own: Duration = rows.iter().map(|(_, s)| s.own).sum();
    let mut out = format!(
        "ZEL_ANALYSIS_TIMING wall {:.3}s, summed self time {:.3}s (parallelism {:.2})\n",
        wall.as_secs_f64(),
        total_own.as_secs_f64(),
        if wall.is_zero() {
            0.0
        } else {
            total_own.as_secs_f64() / wall.as_secs_f64()
        },
    );
    if let Some(cpu) = cpu.filter(|_| !wall.is_zero()) {
        let _ = writeln!(
            out,
            "process CPU time {:.3}s, busy cores {:.2}",
            cpu.as_secs_f64(),
            cpu.as_secs_f64() / wall.as_secs_f64()
        );
    }
    let _ = writeln!(
        out,
        "{:<28} {:>9} {:>10} {:>10}",
        "span", "count", "self(s)", "incl(s)"
    );
    for (name, s) in rows {
        let _ = writeln!(
            out,
            "{:<28} {:>9} {:>10.3} {:>10.3}",
            name,
            s.count,
            s.own.as_secs_f64(),
            s.inclusive.as_secs_f64()
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The totals are process-wide, so the tests that read them take turns.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn self_time_excludes_nested_spans() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_enabled(true);
        let _ = take();
        {
            let _a = span("outer_t");
            std::thread::sleep(Duration::from_millis(20));
            {
                let _b = span("inner_t");
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        let t = take();
        let (o, i) = (t["outer_t"], t["inner_t"]);
        assert!(o.inclusive >= Duration::from_millis(60));
        assert!(o.own < o.inclusive - Duration::from_millis(30));
        assert_eq!(i.own, i.inclusive);
        assert_eq!(o.count, 1);
    }

    #[test]
    fn contended_lock_wait_is_its_own_row() {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_enabled(true);
        let _ = take();
        let m = std::sync::Arc::new(std::sync::Mutex::new(0u32));
        let holder = {
            let m = m.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let h = std::thread::spawn(move || {
                let _g = m.lock().unwrap();
                tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(80));
            });
            rx.recv().unwrap();
            h
        };
        {
            let _outer = span("lock_outer_t");
            let _g = locked(&m, "lock:test_t");
        }
        holder.join().unwrap();
        let t = take();
        assert_eq!(t["lock:test_t"].count, 1);
        assert!(t["lock:test_t"].own >= Duration::from_millis(30));
        // The wait is not charged to the caller.
        assert!(t["lock_outer_t"].own < t["lock:test_t"].own);
    }

    #[test]
    fn render_reports_busy_cores() {
        let out = render(
            &BTreeMap::new(),
            Duration::from_secs(10),
            Some(Duration::from_secs(25)),
        );
        assert!(
            out.contains("process CPU time 25.000s, busy cores 2.50"),
            "{out}"
        );
        assert!(!render(&BTreeMap::new(), Duration::from_secs(10), None).contains("busy cores"));
    }

    #[cfg(unix)]
    #[test]
    fn process_cpu_time_grows_with_work() {
        let a = process_cpu_time().unwrap();
        let mut x = 0u64;
        for i in 0..50_000_000u64 {
            x = x.wrapping_add(std::hint::black_box(i));
        }
        std::hint::black_box(x);
        assert!(process_cpu_time().unwrap() > a);
    }
}
