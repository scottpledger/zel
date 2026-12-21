//! `FailureCircuitBreaker` (`remote/circuitbreaker`): stops calling the remote cache/executor once the failure
//! rate within a sliding window passes `--experimental_remote_failure_rate_threshold`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `CircuitBreakerFactory.DEFAULT_MIN_CALL_COUNT_TO_COMPUTE_FAILURE_RATE`.
pub const MIN_CALL_COUNT_TO_COMPUTE_FAILURE_RATE: usize = 100;
/// `CircuitBreakerFactory.DEFAULT_MIN_FAIL_COUNT_TO_COMPUTE_FAILURE_RATE`.
pub const MIN_FAIL_COUNT_TO_COMPUTE_FAILURE_RATE: usize = 12;

/// Message of `Retrier.CircuitBreakerException`.
pub const REJECTED_MESSAGE: &str = "Call not executed due to a high failure rate.";

/// `Retrier.CircuitBreaker.State` (only `FailureCircuitBreaker`'s two reachable states).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    AcceptCalls,
    RejectCalls,
}

#[derive(Default)]
struct Window {
    /// `(when, was_failure)` of every call still inside the sliding window, oldest first.
    events: VecDeque<(Instant, bool)>,
    successes: usize,
    failures: usize,
}

/// Opens (rejects every later call, for the rest of the build) when more than `failure_rate_threshold` percent of the
/// calls in the last `window` failed, once at least 100 calls or 12 failures were seen.
pub struct FailureCircuitBreaker {
    failure_rate_threshold: i32,
    /// `None` (a non-positive `--experimental_remote_failure_window_interval`) counts calls for the whole build.
    window: Option<Duration>,
    min_calls: usize,
    min_failures: usize,
    rejecting: AtomicBool,
    counts: Mutex<Window>,
}

impl std::fmt::Debug for FailureCircuitBreaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FailureCircuitBreaker")
            .field("failure_rate_threshold", &self.failure_rate_threshold)
            .field("window", &self.window)
            .field("state", &self.state())
            .finish()
    }
}

impl FailureCircuitBreaker {
    pub fn new(failure_rate_threshold: i32, window: Option<Duration>) -> Self {
        Self::with_minimums(
            failure_rate_threshold,
            window,
            MIN_CALL_COUNT_TO_COMPUTE_FAILURE_RATE,
            MIN_FAIL_COUNT_TO_COMPUTE_FAILURE_RATE,
        )
    }

    pub fn with_minimums(
        failure_rate_threshold: i32,
        window: Option<Duration>,
        min_calls: usize,
        min_failures: usize,
    ) -> Self {
        Self {
            failure_rate_threshold,
            window,
            min_calls,
            min_failures,
            rejecting: AtomicBool::new(false),
            counts: Mutex::new(Window::default()),
        }
    }

    pub fn state(&self) -> CircuitState {
        if self.rejecting.load(Ordering::Acquire) {
            CircuitState::RejectCalls
        } else {
            CircuitState::AcceptCalls
        }
    }

    fn expire(&self, w: &mut Window, now: Instant) {
        let Some(window) = self.window else { return };
        while let Some(&(at, failure)) = w.events.front() {
            if now.saturating_duration_since(at) < window {
                break;
            }
            w.events.pop_front();
            if failure {
                w.failures -= 1;
            } else {
                w.successes -= 1;
            }
        }
    }

    pub fn record_success(&self) {
        let mut w = self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Sampled under the lock so timestamps in `events` never run backwards.
        let now = Instant::now();
        self.expire(&mut w, now);
        w.successes += 1;
        if self.window.is_some() {
            w.events.push_back((now, false));
        }
    }

    pub fn record_failure(&self) {
        let mut w = self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        self.expire(&mut w, now);
        w.failures += 1;
        if self.window.is_some() {
            w.events.push_back((now, true));
        }
        let total = w.successes + w.failures;
        if total < self.min_calls && w.failures < self.min_failures {
            // Too few calls to compute a failure rate.
            return;
        }
        let rate = (w.failures as f64 * 100.0) / total as f64;
        // The state only ever changes to the open state.
        if rate > f64::from(self.failure_rate_threshold) {
            self.rejecting.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_closed_below_the_minimum_counts() {
        let b = FailureCircuitBreaker::new(10, None);
        // 11 failures: fewer than 12 failures and fewer than 100 calls.
        for _ in 0..11 {
            b.record_failure();
        }
        assert_eq!(b.state(), CircuitState::AcceptCalls);
        // The 12th failure reaches the failure minimum: 100% > 10%.
        b.record_failure();
        assert_eq!(b.state(), CircuitState::RejectCalls);
    }

    #[test]
    fn trips_on_rate_after_100_calls_and_stays_open() {
        let b = FailureCircuitBreaker::new(10, None);
        for _ in 0..90 {
            b.record_success();
        }
        // 10 failures out of 100 calls is exactly 10%: not greater than the threshold.
        for _ in 0..10 {
            b.record_failure();
        }
        assert_eq!(b.state(), CircuitState::AcceptCalls);
        b.record_failure();
        assert_eq!(b.state(), CircuitState::RejectCalls);
        // Successes never close it again.
        for _ in 0..1000 {
            b.record_success();
        }
        assert_eq!(b.state(), CircuitState::RejectCalls);
    }

    #[test]
    fn old_calls_leave_the_sliding_window() {
        let b = FailureCircuitBreaker::with_minimums(10, Some(Duration::from_millis(60)), 4, 4);
        for _ in 0..3 {
            b.record_failure();
        }
        std::thread::sleep(Duration::from_millis(100));
        // The three failures expired, so this one is a lone failure below the minimums.
        b.record_failure();
        assert_eq!(b.state(), CircuitState::AcceptCalls);
        for _ in 0..3 {
            b.record_failure();
        }
        assert_eq!(b.state(), CircuitState::RejectCalls);
    }
}
