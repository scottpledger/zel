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

//! Per-package load metrics (`PackageLoadMetrics` / `PackageLoadingListener`).
//!
//! The loader reports one [`PackageLoadMetrics`] per evaluated BUILD file to the listener that
//! the running command installed (`PackageMetricsPackageLoadingListener`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Metrics of one package load (`devtools.build.lib.packages.metrics.PackageLoadMetrics`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageLoadMetrics {
    /// `PackageIdentifier.toString()`: `//pkg` or `@@repo//pkg`.
    pub name: String,
    /// Wall-time duration it took to construct the package.
    pub load_duration: Duration,
    /// Number of targets created in the package.
    pub num_targets: u64,
    /// Number of Starlark computation steps required to create the package.
    pub computation_steps: u64,
    /// Number of transitive Starlark `load()`ed modules.
    pub num_transitive_loads: u64,
    /// Estimated memory/accounting cost of the package. `None` like Bazel's default
    /// `PackageOverheadEstimator.NOOP_ESTIMATOR`.
    pub package_overhead: Option<u64>,
    /// Cost of the filesystem operations of all `glob` calls (`stat` = 1, `readdir` = 1 + D).
    pub glob_filesystem_operation_cost: u64,
}

/// Receives the metrics of every loaded package.
pub type PackageLoadListener = Arc<dyn Fn(&PackageLoadMetrics) + Send + Sync>;

static LISTENER: Mutex<Option<PackageLoadListener>> = Mutex::new(None);

/// Installs (or removes) the listener for the running command.
pub fn set_listener(listener: Option<PackageLoadListener>) {
    *LISTENER.lock().unwrap_or_else(|e| e.into_inner()) = listener;
}

/// Whether a listener is installed (lets the loader skip collecting metrics).
pub fn has_listener() -> bool {
    LISTENER.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

pub(crate) fn notify(metrics: &PackageLoadMetrics) {
    let listener = LISTENER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(l) = listener {
        l(metrics);
    }
}
