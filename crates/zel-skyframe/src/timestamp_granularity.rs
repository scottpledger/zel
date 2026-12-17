//! `TimestampGranularityMonitor` (`com.google.devtools.build.lib.util.io.TimestampGranularityMonitor`).
//!
//! A file whose mtime equals the command start time (to the millisecond, or the start second on
//! filesystems with one-second mtime granularity) may be edited again within the same tick without
//! its mtime changing. When a command observed such a file, it must not finish until the clock has
//! moved past that tick, so the next command's stat-based diff cannot miss a rapid follow-up edit.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Wall clock in milliseconds since the Unix epoch (`BlazeClock`).
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        crate::diff::now_ms()
    }
}

/// Margin past the end of the start second, matching Bazel's 1050 ms.
const SECOND_GRANULARITY_MARGIN_MS: u64 = 1050;

pub struct TimestampGranularityMonitor {
    clock: Arc<dyn Clock>,
    command_start_ms: AtomicU64,
    /// The start time rounded down to the second.
    command_start_rounded_ms: AtomicU64,
    must_wait_second: AtomicBool,
    must_wait_ms: AtomicBool,
}

impl Default for TimestampGranularityMonitor {
    fn default() -> Self {
        Self::new(Arc::new(SystemClock))
    }
}

impl TimestampGranularityMonitor {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        let m = Self {
            clock,
            command_start_ms: AtomicU64::new(0),
            command_start_rounded_ms: AtomicU64::new(0),
            must_wait_second: AtomicBool::new(false),
            must_wait_ms: AtomicBool::new(false),
        };
        m.set_command_start_time();
        m
    }

    /// Records the command start time and clears any wait left over from a previous command.
    pub fn set_command_start_time(&self) {
        let now = self.clock.now_ms();
        self.command_start_ms.store(now, Ordering::SeqCst);
        self.command_start_rounded_ms
            .store(now / 1000 * 1000, Ordering::SeqCst);
        self.must_wait_second.store(false, Ordering::SeqCst);
        self.must_wait_ms.store(false, Ordering::SeqCst);
    }

    /// Notes that the command depends on a file whose mtime is `mtime_ms`.
    pub fn notify_dependence_on_file_time(&self, mtime_ms: u64) {
        if mtime_ms == 0 {
            return;
        }
        if mtime_ms == self.command_start_ms.load(Ordering::SeqCst) {
            self.must_wait_ms.store(true, Ordering::SeqCst);
        }
        if mtime_ms == self.command_start_rounded_ms.load(Ordering::SeqCst) {
            // A whole-second mtime: the filesystem may have one-second granularity.
            self.must_wait_second.store(true, Ordering::SeqCst);
        }
    }

    /// Whether [`wait_for_timestamp_granularity`](Self::wait_for_timestamp_granularity) would block.
    pub fn must_wait(&self) -> bool {
        self.must_wait_second.load(Ordering::SeqCst) || self.must_wait_ms.load(Ordering::SeqCst)
    }

    /// Blocks until the clock has moved past the observed tick; a no-op when no observed file
    /// shared the command-start tick. Prints Bazel's `Hang on a second...` /
    /// `Hang on a millisecond...` notice to `out` before sleeping.
    pub fn wait_for_timestamp_granularity(&self, out: &mut dyn Write) {
        let start = self.command_start_ms.load(Ordering::SeqCst);
        let (target, msg) = if self.must_wait_second.swap(false, Ordering::SeqCst) {
            self.must_wait_ms.store(false, Ordering::SeqCst);
            (
                self.command_start_rounded_ms.load(Ordering::SeqCst) + SECOND_GRANULARITY_MARGIN_MS,
                "Hang on a second...",
            )
        } else if self.must_wait_ms.swap(false, Ordering::SeqCst) {
            (start + 1, "Hang on a millisecond...")
        } else {
            return;
        };
        if self.clock.now_ms() >= target {
            return;
        }
        let _ = writeln!(out, "INFO: {msg}");
        loop {
            let now = self.clock.now_ms();
            if now >= target {
                break;
            }
            std::thread::sleep(Duration::from_millis((target - now).clamp(1, 50)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// Clock that advances by `step` on every read.
    struct StepClock {
        now: AtomicU64,
        step: u64,
    }
    impl Clock for StepClock {
        fn now_ms(&self) -> u64 {
            self.now.fetch_add(self.step, Ordering::SeqCst)
        }
    }

    fn monitor(start: u64, step: u64) -> (TimestampGranularityMonitor, Arc<StepClock>) {
        let clock = Arc::new(StepClock {
            now: AtomicU64::new(start),
            step,
        });
        (TimestampGranularityMonitor::new(clock.clone()), clock)
    }

    #[test]
    fn no_wait_when_no_file_shares_the_start_tick() {
        let (m, _) = monitor(10_500, 100);
        m.notify_dependence_on_file_time(9_000);
        assert!(!m.must_wait());
        let mut out = Vec::new();
        m.wait_for_timestamp_granularity(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn waits_a_millisecond_when_mtime_equals_start() {
        let (m, clock) = monitor(10_500, 1);
        // start = 10_500 (first read); mtime matches the exact start millisecond.
        m.notify_dependence_on_file_time(10_500);
        assert!(m.must_wait());
        let mut out = Vec::new();
        m.wait_for_timestamp_granularity(&mut out);
        assert!(clock.now.load(Ordering::SeqCst) > 10_500);
        assert!(!m.must_wait());
    }

    #[test]
    fn waits_past_the_second_when_mtime_is_the_rounded_start_second() {
        let (m, clock) = monitor(10_500, 100);
        m.notify_dependence_on_file_time(10_000);
        assert!(m.must_wait());
        let mut out = Vec::new();
        m.wait_for_timestamp_granularity(&mut out);
        assert!(clock.now.load(Ordering::SeqCst) >= 10_000 + 1050);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "INFO: Hang on a second...\n"
        );
        assert!(!m.must_wait());
    }

    #[test]
    fn set_command_start_time_clears_pending_wait() {
        let (m, _) = monitor(10_500, 1);
        m.notify_dependence_on_file_time(10_500);
        m.set_command_start_time();
        assert!(!m.must_wait());
    }
}
