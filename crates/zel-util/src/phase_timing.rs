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
    Span {
        name,
        start: Some(Instant::now()),
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some(start) = self.start else { return };
        let inclusive = start.elapsed();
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

/// Returns the totals recorded so far and clears them.
pub fn take() -> BTreeMap<&'static str, SpanStats> {
    std::mem::take(
        &mut *TOTALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// Renders `stats` as a table sorted by self time. `wall` is the wall time of the traced region.
pub fn render(stats: &BTreeMap<&'static str, SpanStats>, wall: Duration) -> String {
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

    #[test]
    fn self_time_excludes_nested_spans() {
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
}
