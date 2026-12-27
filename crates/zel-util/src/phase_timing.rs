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
//! Besides the self and inclusive times (summed over threads), every span reports its wall time:
//! the time during which at least one thread was inside it, so `incl / wall` is the average
//! concurrency of that step.
//!
//! Spans named `exec.`, `ac.` or `spawn.` belong to the execution phase and are reported by
//! [`take_execution`] / [`take_analysis`] as separate tables (execution overlaps analysis under
//! Skymeld).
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
    /// Time during which at least one thread was inside the span.
    pub wall: Duration,
    /// CPU time of the threads inside the span, nested spans excluded (zero where the platform
    /// does not report it). Compared with `own`, it shows how much of a span's time is spent
    /// blocked (locks, other threads, I/O) instead of computing.
    pub cpu_own: Duration,
}

#[derive(Default)]
struct Entry {
    stats: SpanStats,
    /// Threads currently inside the span, and when the first of them entered.
    active: u32,
    busy_since: Option<Instant>,
}

/// Measurement only: `ZEL_EXEC_TIMELINE=<file>` samples, every 100 ms, how many threads are inside
/// each execution span (`exec.`, `ac.`, `spawn.`), plus gauges set with [`gauge`], so a build's
/// concurrency over time can be plotted. Needs `ZEL_ANALYSIS_TIMING=1` for the spans to be live.
static LIVE: Mutex<BTreeMap<&'static str, i64>> = Mutex::new(BTreeMap::new());
static TIMELINE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn timeline_on() -> bool {
    *TIMELINE.get_or_init(|| {
        let Some(path) = std::env::var_os("ZEL_EXEC_TIMELINE") else {
            return false;
        };
        let Ok(mut f) = std::fs::File::create(path) else {
            return false;
        };
        std::thread::spawn(move || {
            use std::io::Write as _;
            let t0 = Instant::now();
            let wall0 = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let _ = writeln!(f, "# wall0_ms={wall0}");
            let _ = T0.set(t0);
            let mut spans = std::env::var_os("ZEL_EXEC_TIMELINE").and_then(|p| {
                let mut p = p;
                p.push(".spans");
                std::fs::File::create(p).ok()
            });
            loop {
                if let Some(sf) = spans.as_mut() {
                    let lines: Vec<String> = std::mem::take(
                        &mut *SPAN_LOG
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
                    for l in lines {
                        let _ = writeln!(sf, "{l}");
                    }
                    let _ = sf.flush();
                }
                std::thread::sleep(Duration::from_millis(100));
                let line = {
                    let l = LIVE
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut s = format!("{:.1}", t0.elapsed().as_secs_f64());
                    for (k, v) in l.iter() {
                        let _ = write!(s, " {k}={v}");
                    }
                    s
                };
                let _ = writeln!(f, "{line}");
                let _ = f.flush();
            }
        });
        true
    })
}

thread_local! {
    static ACTION_LABEL: RefCell<Option<String>> = const { RefCell::new(None) };
}
static SPAN_LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Tags the spans this thread opens with an action label until `clear_action_label` (measurement
/// only; written to `<ZEL_EXEC_TIMELINE>.spans`).
pub fn set_action_label(label: &str) {
    if timeline_on() {
        ACTION_LABEL.with(|l| *l.borrow_mut() = Some(label.replace(['\n', '\t'], " ")));
    }
}

pub fn clear_action_label() {
    if timeline_on() {
        ACTION_LABEL.with(|l| *l.borrow_mut() = None);
    }
}

fn log_span(name: &'static str, start: Instant, dur: Duration) {
    if !timeline_on() || !name.starts_with(['e', 's', 'a']) {
        return;
    }
    let Some(label) = ACTION_LABEL.with(|l| l.borrow().clone()) else {
        return;
    };
    let t0 = *T0.get_or_init(Instant::now);
    let line = format!(
        "{:.3}\t{:.3}\t{name}\t{label}",
        start.saturating_duration_since(t0).as_secs_f64(),
        dur.as_secs_f64()
    );
    SPAN_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(line);
}

/// Sets a named gauge in the timeline (measurement only).
pub fn gauge(name: &'static str, value: usize) {
    if timeline_on() {
        let mut l = LIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        l.insert(name, value as i64);
    }
}

fn live_add(name: &'static str, d: i64) {
    if timeline_on() {
        let mut l = LIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *l.entry(name).or_insert(0) += d;
    }
}

static TOTALS: Mutex<BTreeMap<&'static str, Entry>> = Mutex::new(BTreeMap::new());

fn totals() -> std::sync::MutexGuard<'static, BTreeMap<&'static str, Entry>> {
    TOTALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

thread_local! {
    /// Wall and CPU time spent in already-finished child spans, one slot per open span on this
    /// thread.
    static OPEN: RefCell<Vec<(Duration, Duration)>> = const { RefCell::new(Vec::new()) };
}

/// Guard returned by [`span`]; records on drop.
pub struct Span {
    name: &'static str,
    start: Option<Instant>,
    cpu_start: Duration,
}

/// CPU time of the calling thread so far, where the platform reports it.
fn thread_cpu_time() -> Duration {
    #[cfg(unix)]
    {
        // SAFETY: `clock_gettime` fills the zeroed `timespec` it is given.
        let ts = unsafe {
            let mut ts: libc::timespec = std::mem::zeroed();
            if libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) != 0 {
                return Duration::ZERO;
            }
            ts
        };
        Duration::new(
            u64::try_from(ts.tv_sec).unwrap_or(0),
            u32::try_from(ts.tv_nsec).unwrap_or(0),
        )
    }
    #[cfg(not(unix))]
    {
        Duration::ZERO
    }
}

/// Starts a named span. Cheap no-op unless [`enabled`].
pub fn span(name: &'static str) -> Span {
    if !enabled() {
        return Span {
            name,
            start: None,
            cpu_start: Duration::ZERO,
        };
    }
    live_add(name, 1);
    OPEN.with(|o| o.borrow_mut().push((Duration::ZERO, Duration::ZERO)));
    let cpu_start = thread_cpu_time();
    // The clock is read under the lock, in the same critical section that updates the busy
    // interval, so concurrent entries and exits cannot double count an interval.
    let mut t = totals();
    let now = Instant::now();
    let e = t.entry(name).or_default();
    if e.active == 0 {
        e.busy_since = Some(now);
    }
    e.active += 1;
    drop(t);
    Span {
        name,
        start: Some(now),
        cpu_start,
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some(start) = self.start else { return };
        live_add(self.name, -1);
        log_span(self.name, start, start.elapsed());
        let mut t = totals();
        let now = Instant::now();
        let inclusive = now.saturating_duration_since(start);
        let cpu = thread_cpu_time().saturating_sub(self.cpu_start);
        let (children, children_cpu) = OPEN.with(|o| {
            let mut o = o.borrow_mut();
            let children = o.pop().unwrap_or_default();
            if let Some(parent) = o.last_mut() {
                parent.0 += inclusive;
                parent.1 += cpu;
            }
            children
        });
        let e = t.entry(self.name).or_default();
        e.stats.count += 1;
        e.stats.inclusive += inclusive;
        e.stats.own += inclusive.saturating_sub(children);
        e.stats.cpu_own += cpu.saturating_sub(children_cpu);
        // A `take` while the span was open reset `active`; the entry then starts over.
        e.active = e.active.saturating_sub(1);
        if e.active == 0 {
            if let Some(since) = e.busy_since.take() {
                e.stats.wall += now.saturating_duration_since(since);
            }
        }
    }
}

/// Whether `name` is an execution-phase span (`exec.`, `ac.` or `spawn.`).
pub fn is_execution_span(name: &str) -> bool {
    name.starts_with("exec.") || name.starts_with("ac.") || name.starts_with("spawn.")
}

/// Removes the entries selected by `pick`. A span still open keeps its entry (and is counted
/// when it ends), so only finished work is reported.
fn take_where(pick: impl Fn(&str) -> bool) -> BTreeMap<&'static str, SpanStats> {
    let mut t = totals();
    let names: Vec<&'static str> = t.keys().copied().filter(|n| pick(n)).collect();
    let mut out = BTreeMap::new();
    for n in names {
        let open = t.get(n).is_some_and(|e| e.active > 0);
        if open {
            // Report what has finished so far and keep the open interval running.
            let e = t.get_mut(n).unwrap();
            let mut stats = std::mem::take(&mut e.stats);
            if let Some(since) = e.busy_since {
                stats.wall += since.elapsed();
                e.busy_since = Some(Instant::now());
            }
            out.insert(n, stats);
        } else if let Some(e) = t.remove(n) {
            out.insert(n, e.stats);
        }
    }
    out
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
    take_where(|_| true)
}

/// Like [`take`], for the loading and analysis spans only.
pub fn take_analysis() -> BTreeMap<&'static str, SpanStats> {
    take_where(|n| !is_execution_span(n))
}

/// Like [`take`], for the execution-phase spans only.
pub fn take_execution() -> BTreeMap<&'static str, SpanStats> {
    take_where(is_execution_span)
}

/// Renders `stats` as a table sorted by self time. `wall` is the wall time of the traced region.
pub fn render(
    stats: &BTreeMap<&'static str, SpanStats>,
    wall: Duration,
    cpu: Option<Duration>,
) -> String {
    render_titled("ZEL_ANALYSIS_TIMING", stats, wall, cpu)
}

/// [`render`] with a caller-chosen title (the execution table says `ZEL_EXECUTION_TIMING`).
pub fn render_titled(
    title: &str,
    stats: &BTreeMap<&'static str, SpanStats>,
    wall: Duration,
    cpu: Option<Duration>,
) -> String {
    let mut rows: Vec<_> = stats.iter().collect();
    rows.sort_by_key(|a| std::cmp::Reverse(a.1.own));
    let total_own: Duration = rows.iter().map(|(_, s)| s.own).sum();
    let mut out = format!(
        "{title} wall {:.3}s, summed self time {:.3}s (parallelism {:.2})\n",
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
        "{:<28} {:>9} {:>10} {:>10} {:>10} {:>10}",
        "span", "count", "self(s)", "cpu(s)", "incl(s)", "wall(s)"
    );
    for (name, s) in rows {
        let _ = writeln!(
            out,
            "{:<28} {:>9} {:>10.3} {:>10.3} {:>10.3} {:>10.3}",
            name,
            s.count,
            s.own.as_secs_f64(),
            s.cpu_own.as_secs_f64(),
            s.inclusive.as_secs_f64(),
            s.wall.as_secs_f64()
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The totals are process-wide, so the tests that read them take turns.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn self_time_excludes_nested_spans() {
        let _serial = serial();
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
    fn wall_time_counts_overlapping_threads_once() {
        let _serial = serial();
        set_enabled(true);
        let _ = take();
        // All four threads are inside the span together for at least 50 ms, however late a
        // loaded machine starts them.
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let _p = span("par_t");
                    barrier.wait();
                    std::thread::sleep(Duration::from_millis(50));
                });
            }
        });
        let p = take()["par_t"];
        assert_eq!(p.count, 4);
        assert!(p.inclusive >= Duration::from_millis(200));
        // The 50 ms they spent together is counted four times by `inclusive`, once by `wall`.
        assert!(p.wall >= Duration::from_millis(50));
        assert!(
            p.inclusive - p.wall >= Duration::from_millis(140),
            "{:?} {:?}",
            p.inclusive,
            p.wall
        );
    }

    #[test]
    fn analysis_and_execution_spans_are_taken_separately() {
        let _serial = serial();
        set_enabled(true);
        let _ = take();
        drop(span("analyze_t"));
        drop(span("ac.key_t"));
        assert!(take_execution().contains_key("ac.key_t"));
        let rest = take_analysis();
        assert!(rest.contains_key("analyze_t") && !rest.contains_key("ac.key_t"));
    }

    #[test]
    fn contended_lock_wait_is_its_own_row() {
        let _serial = serial();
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
