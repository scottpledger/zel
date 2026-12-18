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

//! `NetworkMetricsCollector`: host network traffic during one command
//! (`BuildMetrics.NetworkMetrics.SystemNetworkStats`).

use crate::sys::NetworkCounters;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Totals and per-second peaks over the invocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SystemNetworkStats {
    pub bytes_sent: u64,
    pub bytes_recv: u64,
    pub packets_sent: u64,
    pub packets_recv: u64,
    pub peak_bytes_sent_per_sec: u64,
    pub peak_bytes_recv_per_sec: u64,
    pub peak_packets_sent_per_sec: u64,
    pub peak_packets_recv_per_sec: u64,
}

#[derive(Default)]
struct Shared {
    stop: Mutex<bool>,
    cv: Condvar,
    peaks: Mutex<SystemNetworkStats>,
}

/// Samples the interface counters once a second while the command runs.
pub(crate) struct NetworkUsage {
    start: NetworkCounters,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn delta(now: NetworkCounters, before: NetworkCounters) -> NetworkCounters {
    NetworkCounters {
        bytes_recv: now.bytes_recv.saturating_sub(before.bytes_recv),
        bytes_sent: now.bytes_sent.saturating_sub(before.bytes_sent),
        packets_recv: now.packets_recv.saturating_sub(before.packets_recv),
        packets_sent: now.packets_sent.saturating_sub(before.packets_sent),
    }
}

fn record_peaks(s: &Shared, d: NetworkCounters, secs: f64) {
    let per_sec = |v: u64| (v as f64 / secs) as u64;
    let mut p = s.peaks.lock().unwrap();
    p.peak_bytes_recv_per_sec = p.peak_bytes_recv_per_sec.max(per_sec(d.bytes_recv));
    p.peak_bytes_sent_per_sec = p.peak_bytes_sent_per_sec.max(per_sec(d.bytes_sent));
    p.peak_packets_recv_per_sec = p.peak_packets_recv_per_sec.max(per_sec(d.packets_recv));
    p.peak_packets_sent_per_sec = p.peak_packets_sent_per_sec.max(per_sec(d.packets_sent));
}

impl NetworkUsage {
    /// `None` where the platform exposes no counters.
    pub(crate) fn start() -> Option<Self> {
        let start = crate::sys::system_network_counters()?;
        let shared = Arc::new(Shared::default());
        let s = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("network-metrics".into())
            .spawn(move || {
                let mut prev = start;
                let mut prev_at = Instant::now();
                loop {
                    {
                        let stopped = s.stop.lock().unwrap();
                        let (stopped, _) =
                            s.cv.wait_timeout_while(stopped, Duration::from_secs(1), |st| !*st)
                                .unwrap();
                        if *stopped {
                            // Final partial interval: a burst right before the end still counts.
                            // Divided by at least a second so a short burst is not inflated.
                            if let Some(now) = crate::sys::system_network_counters() {
                                let secs = prev_at.elapsed().as_secs_f64().max(1.0);
                                record_peaks(&s, delta(now, prev), secs);
                            }
                            return;
                        }
                    }
                    let Some(now) = crate::sys::system_network_counters() else {
                        continue;
                    };
                    let secs = prev_at.elapsed().as_secs_f64().max(0.001);
                    record_peaks(&s, delta(now, prev), secs);
                    prev = now;
                    prev_at = Instant::now();
                }
            })
            .ok();
        Some(Self {
            start,
            shared,
            thread,
        })
    }

    /// Stops sampling and returns the totals since `start`.
    pub(crate) fn finish(mut self) -> Option<SystemNetworkStats> {
        {
            *self.shared.stop.lock().unwrap() = true;
            self.shared.cv.notify_all();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let end = crate::sys::system_network_counters()?;
        let d = delta(end, self.start);
        let mut stats = *self.shared.peaks.lock().unwrap();
        stats.bytes_recv = d.bytes_recv;
        stats.bytes_sent = d.bytes_sent;
        stats.packets_recv = d.packets_recv;
        stats.packets_sent = d.packets_sent;
        Some(stats)
    }
}

impl Drop for NetworkUsage {
    fn drop(&mut self) {
        // A command that never builds metrics still stops the sampler thread.
        *self.shared.stop.lock().unwrap() = true;
        self.shared.cv.notify_all();
    }
}
