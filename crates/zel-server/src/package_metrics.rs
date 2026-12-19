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

//! `PackageMetricsModule`: `ExtremaPackageMetricsRecorder` / `CompletePackageMetricsRecorder`.
//!
//! `--log_top_n_packages=N` keeps the N most extreme packages per metric,
//! `--record_metrics_for_all_packages` keeps every package, and
//! `--experimental_publish_package_metrics_in_bep` publishes what was recorded in
//! `BuildMetrics.PackageMetrics.package_load_metrics`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use zel_packages::metrics::PackageLoadMetrics;
use zel_proto::dynamic::Msg;

/// The metrics `ExtremaPackageMetricsRecorder` tracks, in the order of
/// `ExtremaPackageMetricsRecorder.getPackageLoadMetrics`.
const METRIC_COUNT: usize = 6;

/// `ExtremaPackageMetricsRecorder.loadingFinished`: the INFO line prefix of each metric, in
/// logging order, as `(index into the metrics above, prefix)`.
const LOG_LINES: [(usize, &str); METRIC_COUNT] = [
    (0, "Slowest packages (ms)"),
    (1, "Packages with highest glob filesystem operation cost"),
    (3, "Largest packages (num targets)"),
    (2, "Packages with most computation steps"),
    (4, "Packages with most transitive loads (num bzl files)"),
    (5, "Packages with most overhead"),
];

/// The value of metric `which` for `m`; `None` when the package doesn't have it (only
/// `package_overhead` can be absent).
fn metric(m: &PackageLoadMetrics, which: usize) -> Option<u128> {
    Some(match which {
        0 => m.load_duration.as_nanos(),
        1 => m.glob_filesystem_operation_cost as u128,
        2 => m.computation_steps as u128,
        3 => m.num_targets as u128,
        4 => m.num_transitive_loads as u128,
        _ => m.package_overhead? as u128,
    })
}

pub(crate) enum PackageMetricsRecorder {
    /// Keeps the `n` most extreme packages for each metric.
    Extrema {
        n: usize,
        /// Per metric, sorted from most to least extreme.
        top: [Vec<PackageLoadMetrics>; METRIC_COUNT],
    },
    /// Keeps all metrics of all packages, by package name.
    Complete(BTreeMap<String, PackageLoadMetrics>),
}

impl PackageMetricsRecorder {
    pub(crate) fn new(record_all: bool, top_n: i64) -> Self {
        if record_all {
            Self::Complete(BTreeMap::new())
        } else {
            Self::Extrema {
                n: top_n.max(0) as usize,
                top: Default::default(),
            }
        }
    }

    pub(crate) fn record(&mut self, m: &PackageLoadMetrics) {
        match self {
            Self::Complete(all) => {
                all.insert(m.name.clone(), m.clone());
            }
            Self::Extrema { n, top } => {
                if *n == 0 {
                    return;
                }
                for (which, list) in top.iter_mut().enumerate() {
                    let Some(value) = metric(m, which) else {
                        continue;
                    };
                    if list.len() == *n && metric(&list[*n - 1], which) >= Some(value) {
                        continue;
                    }
                    // Insert after every element at least as extreme, keeping the sort stable.
                    let at = list.partition_point(|e| metric(e, which) >= Some(value));
                    list.insert(at, m.clone());
                    list.truncate(*n);
                }
            }
        }
    }

    /// `ExtremaPackageMetricsRecorder.loadingFinished`: the INFO server-log lines for the
    /// extreme packages (`--log_top_n_packages`). The complete recorder logs nothing.
    pub(crate) fn log_lines(&self) -> Vec<String> {
        let Self::Extrema { top, .. } = self else {
            return Vec::new();
        };
        LOG_LINES
            .iter()
            .filter(|(which, _)| !top[*which].is_empty())
            .map(|(which, prefix)| {
                let items: Vec<String> = top[*which]
                    .iter()
                    .map(|m| format!("{} ({})", m.name, display_value(m, *which)))
                    .collect();
                format!("I {prefix}: {}", items.join(", "))
            })
            .collect()
    }

    /// `PackageMetricsRecorder.getPackageLoadMetrics`: the distinct recorded packages. Extrema
    /// recorders publish at most five times the tracked count (`MetricsCollector`).
    pub(crate) fn package_load_metrics(&self) -> Vec<PackageLoadMetrics> {
        match self {
            Self::Complete(all) => all.values().cloned().collect(),
            Self::Extrema { n, top } => {
                let mut out: Vec<PackageLoadMetrics> = Vec::new();
                for m in top.iter().flatten() {
                    if !out.contains(m) {
                        out.push(m.clone());
                    }
                }
                out.truncate(5 * *n);
                out
            }
        }
    }
}

/// The logged value of metric `which` (the load time is logged in milliseconds).
fn display_value(m: &PackageLoadMetrics, which: usize) -> u128 {
    match which {
        0 => m.load_duration.as_millis(),
        _ => metric(m, which).unwrap_or(0),
    }
}

/// A recorder shared between the loader's listener and the observer.
pub(crate) type SharedRecorder = Arc<Mutex<PackageMetricsRecorder>>;

/// Installs the loading listener feeding `recorder`.
pub(crate) fn install_listener(recorder: &SharedRecorder) {
    let recorder = Arc::clone(recorder);
    zel_packages::metrics::set_listener(Some(Arc::new(move |m| {
        recorder.lock().unwrap().record(m);
    })));
}

pub(crate) fn remove_listener() {
    zel_packages::metrics::set_listener(None);
}

/// `PackageLoadMetrics` proto message.
pub(crate) fn to_msg(m: &PackageLoadMetrics) -> Msg {
    let mut msg = Msg::new("devtools.build.lib.packages.metrics.PackageLoadMetrics");
    msg.set_str("name", m.name.clone());
    let mut dur = Msg::new("google.protobuf.Duration");
    dur.set_int("seconds", m.load_duration.as_secs() as i64);
    dur.set_int("nanos", m.load_duration.subsec_nanos() as i64);
    msg.set_msg("load_duration", dur);
    msg.set_uint("num_targets", m.num_targets);
    msg.set_uint("computation_steps", m.computation_steps);
    msg.set_uint("num_transitive_loads", m.num_transitive_loads);
    if let Some(overhead) = m.package_overhead {
        msg.set_uint("package_overhead", overhead);
    }
    msg.set_uint(
        "glob_filesystem_operation_cost",
        m.glob_filesystem_operation_cost,
    );
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn pkg(name: &str, ms: u64, targets: u64, steps: u64, loads: u64) -> PackageLoadMetrics {
        PackageLoadMetrics {
            name: name.into(),
            load_duration: Duration::from_millis(ms),
            num_targets: targets,
            computation_steps: steps,
            num_transitive_loads: loads,
            package_overhead: None,
            glob_filesystem_operation_cost: 0,
        }
    }

    #[test]
    fn extrema_keeps_top_n_per_metric_and_dedups() {
        let mut r = PackageMetricsRecorder::new(false, 1);
        r.record(&pkg("//a", 10, 1, 5, 1));
        r.record(&pkg("//b", 5, 9, 1, 1));
        r.record(&pkg("//c", 1, 1, 1, 7));
        r.record(&pkg("//d", 1, 1, 9, 1));
        let names: Vec<_> = r
            .package_load_metrics()
            .into_iter()
            .map(|m| m.name)
            .collect();
        // Bazel order: load time, glob cost, computation steps, targets, transitive loads.
        assert_eq!(names, ["//a", "//d", "//b", "//c"]);
    }

    #[test]
    fn extrema_logs_info_lines_and_skips_absent_overhead() {
        let mut r = PackageMetricsRecorder::new(false, 2);
        let mut a = pkg("//a", 10, 1, 5, 1);
        a.glob_filesystem_operation_cost = 7;
        r.record(&a);
        r.record(&pkg("@@r//b", 20, 9, 1, 3));
        let lines = r.log_lines();
        assert_eq!(
            lines,
            [
                "I Slowest packages (ms): @@r//b (20), //a (10)",
                "I Packages with highest glob filesystem operation cost: //a (7), @@r//b (0)",
                "I Largest packages (num targets): @@r//b (9), //a (1)",
                "I Packages with most computation steps: //a (5), @@r//b (1)",
                "I Packages with most transitive loads (num bzl files): @@r//b (3), //a (1)",
            ]
        );
        let mut o = pkg("//o", 1, 1, 1, 1);
        o.package_overhead = Some(42);
        r.record(&o);
        assert_eq!(
            r.log_lines().last().unwrap(),
            "I Packages with most overhead: //o (42)"
        );
        assert!(PackageMetricsRecorder::new(true, 2).log_lines().is_empty());
    }

    #[test]
    fn extrema_with_zero_tracked_records_nothing() {
        let mut r = PackageMetricsRecorder::new(false, 0);
        r.record(&pkg("//a", 10, 1, 5, 1));
        assert!(r.package_load_metrics().is_empty());
        let mut r = PackageMetricsRecorder::new(false, -3);
        r.record(&pkg("//a", 10, 1, 5, 1));
        assert!(r.package_load_metrics().is_empty());
    }

    #[test]
    fn complete_recorder_keeps_every_package() {
        let mut r = PackageMetricsRecorder::new(true, 1);
        r.record(&pkg("//b", 1, 1, 1, 1));
        r.record(&pkg("//a", 2, 2, 2, 2));
        r.record(&pkg("//a", 3, 3, 3, 3));
        let all = r.package_load_metrics();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "//a");
        assert_eq!(all[0].num_targets, 3);
    }
}
