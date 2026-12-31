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

//! `ResourceConverter` (`--jobs`, `--local_test_jobs`, `--local_resources`), host capacity
//! (`LocalHostCapacity`) and `ResourceManager` (acquisition of CPU / RAM / extra resources and
//! local-test slots with Bazel's "allow one action when resources are unavailable" rule).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Condvar, Mutex};

/// Process-wide predicted usage (thousandths of a CPU / of an MB) summed over every live
/// `ResourceHandle`; the profiler samples it like Bazel's `ResourceEstimator`
/// (`getUsedCPU` / `getUsedMemoryInMb`) without depending on a particular manager.
static GLOBAL_CPU_MILLI: AtomicI64 = AtomicI64::new(0);
static GLOBAL_MEM_MILLI_MB: AtomicI64 = AtomicI64::new(0);

/// `(estimated CPUs, estimated memory in MB)` currently reserved by running local actions.
pub fn estimated_usage() -> (f64, f64) {
    (
        GLOBAL_CPU_MILLI.load(Ordering::Relaxed) as f64 / 1000.0,
        GLOBAL_MEM_MILLI_MB.load(Ordering::Relaxed) as f64 / 1000.0,
    )
}

use zel_util::resource_converter::{self as rc, IntegerSpec};
pub use zel_util::resource_converter::{HostResources, FLAG_SYNTAX};

/// `BuildRequestOptions.MAX_JOBS`.
pub const MAX_JOBS: i64 = rc::MAX_JOBS as i64;

/// `BuildRequestOptions.JobsConverter` (`--jobs`): `auto`/`HOST_CPUS`/`HOST_RAM` keywords with an
/// optional `[-|*]<float>` operation, or an integer; must be at least 1 and is capped at
/// `MAX_JOBS` (Bazel logs a warning). Errors are Bazel's exact converter messages. This is the
/// same converter `zel-options` runs at flag-parse time (the raw flag string is preserved in
/// `OptionValueDescription::raw_values`, and evaluated again here against `host`).
pub fn convert_jobs(input: &str, host: &HostResources) -> Result<usize, String> {
    IntegerSpec::JOBS
        .convert_with_host(input, host)
        .map(|v| v as usize)
}

/// `ExecutionOptions.LocalTestJobsConverter`: `0..=i32::MAX`; `auto` is 0 (= limited by local
/// resources rather than by a slot count).
pub fn convert_local_test_jobs(input: &str, host: &HostResources) -> Result<usize, String> {
    IntegerSpec::LOCAL_TEST_JOBS
        .convert_with_host(input, host)
        .map(|v| v as usize)
}

/// `--local_resources=name=value` assignment (`ResourceConverter.AssignmentConverter`).
pub fn convert_assignment(input: &str, host: &HostResources) -> Result<(String, f64), String> {
    rc::convert_resource_assignment(input, &|| *host)
}

/// `ResourceSet`: what an action asks for.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ResourceSet {
    pub memory_mb: f64,
    pub cpu: f64,
    pub local_test_count: i32,
    pub extra: BTreeMap<String, f64>,
}

impl ResourceSet {
    /// `AbstractAction.DEFAULT_RESOURCE_SET`: 250 MB, 1 CPU.
    pub fn default_action() -> Self {
        Self {
            memory_mb: 250.0,
            cpu: 1.0,
            ..Default::default()
        }
    }

    /// Converts the analysis-time request of a spawn (`ctx.actions.run(resource_set=...)`).
    pub fn from_analysis(rs: &zel_analysis::action::ResourceSet) -> Self {
        Self {
            memory_mb: rs.memory_mb,
            cpu: rs.cpu,
            local_test_count: rs.local_test_count,
            extra: BTreeMap::new(),
        }
    }

    /// `ResourceSet.getResources()`: `cpu` (cores), `memory` (MB) and the extra resources.
    /// The inverse of [`Self::to_map`] (what `Spawn::local_resources` carries).
    pub fn from_map(m: &BTreeMap<String, f64>) -> Self {
        let mut rs = Self::default_action();
        let mut extra = m.clone();
        if let Some(c) = extra.remove("cpu") {
            rs.cpu = c;
        }
        if let Some(mem) = extra.remove("memory") {
            rs.memory_mb = mem;
        }
        rs.extra = extra;
        rs
    }

    pub fn to_map(&self) -> BTreeMap<String, f64> {
        let mut m = self.extra.clone();
        m.insert("cpu".to_string(), self.cpu);
        m.insert("memory".to_string(), self.memory_mb);
        m
    }

    /// Applies one `cpu:<n>` / `resources:<name>:<amount>` execution requirement (a test tag, an
    /// `execution_requirements` key or an `exec_properties` key of the same form). Anything that does
    /// not start with one of the two prefixes is ignored; malformed or negative values are errors
    /// (`ExecutionRequirements.CPU` / `ExecutionRequirements.RESOURCES` parsing).
    pub fn apply_requirement(&mut self, tag: &str) -> Result<(), String> {
        if let Some(n) = tag.strip_prefix("cpu:") {
            // `cpu:<n>` is a whole number of CPUs, at least 1.
            match n.parse::<u32>() {
                Ok(v) if v >= 1 => self.cpu = v as f64,
                _ => {
                    return Err(format!(
                        "Invalid CPU requirement '{tag}': the number of CPUs must be a positive integer"
                    ))
                }
            }
        } else if let Some(r) = tag.strip_prefix("resources:") {
            let bad = || {
                format!(
                    "Invalid resource requirement '{tag}': expected resources:<name>:<non-negative number>"
                )
            };
            let (name, amount) = r.split_once(':').ok_or_else(bad)?;
            let v = amount.parse::<f64>().map_err(|_| bad())?;
            if name.is_empty() || !v.is_finite() || v < 0.0 {
                return Err(bad());
            }
            match name {
                "cpu" => self.cpu = v,
                "memory" => self.memory_mb = v,
                other => {
                    self.extra.insert(other.to_string(), v);
                }
            }
        }
        Ok(())
    }

    /// `ExecutionRequirements.parseResources`: the `cpu:<n>` / `resources:<name>:<amount>` entries
    /// of a map. An entry with a value is normalized to tag form (`resources:cpu` = `4` is
    /// `resources:cpu:4`; `cpu` = `4` is `cpu:4`). Invalid values and duplicate resources are errors.
    pub fn parse_resources(
        map: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, f64>, String> {
        let mut out: BTreeMap<String, f64> = BTreeMap::new();
        for (k, v) in map {
            let tag = if v.is_empty() {
                k.clone()
            } else {
                format!("{k}:{v}")
            };
            if !(tag.starts_with("cpu:") || tag.starts_with("resources:")) {
                continue;
            }
            ResourceSet::default().apply_requirement(&tag)?; // validates the entry
            let (name, amount) = if let Some(n) = tag.strip_prefix("cpu:") {
                ("cpu".to_string(), n.parse::<f64>().unwrap_or(0.0))
            } else {
                let r = tag.strip_prefix("resources:").unwrap_or_default();
                let (n, a) = r.split_once(':').unwrap_or((r, "0"));
                (n.to_string(), a.parse::<f64>().unwrap_or(0.0))
            };
            if out.insert(name.clone(), amount).is_some() {
                return Err(format!(
                    "'{tag}' has more than one entry for resource '{name}', but duplicates aren't allowed"
                ));
            }
        }
        Ok(out)
    }

    /// `ResourceSet.withResourceOverrides(parseResources(executionInfo), parseResources(execProperties))`:
    /// execution requirements first, then `exec_properties` (the later one wins).
    pub fn apply_execution_info(&mut self, info: &BTreeMap<String, String>) -> Result<(), String> {
        let mut requirements = BTreeMap::new();
        let mut properties = BTreeMap::new();
        for (k, v) in info {
            match k.strip_prefix("exec-property:") {
                Some(prop) => properties.insert(prop.to_string(), v.clone()),
                None => requirements.insert(k.clone(), v.clone()),
            };
        }
        for overrides in [
            Self::parse_resources(&requirements)?,
            Self::parse_resources(&properties)?,
        ] {
            for (name, amount) in overrides {
                match name.as_str() {
                    "cpu" => self.cpu = amount,
                    "memory" => self.memory_mb = amount,
                    _ => {
                        self.extra.insert(name, amount);
                    }
                }
            }
        }
        Ok(())
    }

    /// Resources of a spawn: the action's `resource_set` with its execution info overrides.
    pub fn for_spawn(
        base: &zel_analysis::action::ResourceSet,
        info: &BTreeMap<String, String>,
    ) -> Result<Self, String> {
        let mut rs = Self::from_analysis(base);
        rs.apply_execution_info(info)?;
        Ok(rs)
    }

    /// `--default_test_resources=<name>=<v>[,<v>,<v>,<v>]` overrides for `size`
    /// (`TestResourcesConverter` / `TestConfiguration.getTestResources`): one value applies to
    /// every size, four apply to small/medium/large/enormous. Returns `(name, amount)` pairs.
    pub fn default_test_resource_overrides(
        flags: &[String],
        size: &str,
        host: &HostResources,
    ) -> Result<Vec<(String, f64)>, String> {
        let idx = match size {
            "small" => 0,
            "medium" => 1,
            "large" => 2,
            _ => 3,
        };
        let mut out = Vec::new();
        for f in flags {
            let (name, vals) = f.split_once('=').ok_or_else(|| {
                format!("Invalid value for --default_test_resources: '{f}': Variable definition must be in the form of a 'name=value' assignment")
            })?;
            let parts: Vec<&str> = vals.split(',').collect();
            let mut amounts = Vec::new();
            for p in &parts {
                let (_, v) = convert_assignment(&format!("{name}={p}"), host)?;
                amounts.push(v);
            }
            if amounts.len() != 1 && amounts.len() != 4 {
                return Err(format!(
                    "Invalid value for --default_test_resources: 'Invalid number of comma-separated entries in {f}'"
                ));
            }
            out.push((name.to_string(), amounts[idx.min(amounts.len() - 1)]));
        }
        Ok(out)
    }

    /// Applies [`Self::default_test_resource_overrides`] results (later flags win).
    pub fn apply_overrides(&mut self, overrides: &[(String, f64)]) {
        for (name, v) in overrides {
            match name.as_str() {
                "cpu" => self.cpu = *v,
                "memory" => self.memory_mb = *v,
                other => {
                    self.extra.insert(other.to_string(), *v);
                }
            }
        }
    }

    /// `TestTargetProperties`: resources by test size, adjusted by `cpu:N` and
    /// `resources:<name>:<amount>` tags. Invalid tags are rejected.
    pub fn try_for_test(size: &str, tags: &[String]) -> Result<Self, String> {
        Self::try_for_test_with(size, tags, &[])
    }

    /// [`Self::try_for_test`] with `--default_test_resources` overrides applied before tags.
    pub fn try_for_test_with(
        size: &str,
        tags: &[String],
        overrides: &[(String, f64)],
    ) -> Result<Self, String> {
        let (ram, cpu) = match size {
            "small" => (20.0, 1.0),
            "medium" => (100.0, 1.0),
            "large" => (300.0, 1.0),
            "enormous" => (800.0, 1.0),
            _ => (100.0, 1.0),
        };
        let mut rs = ResourceSet {
            memory_mb: ram,
            cpu,
            local_test_count: 1,
            extra: BTreeMap::new(),
        };
        rs.apply_overrides(overrides);
        for t in tags {
            rs.apply_requirement(t)?;
        }
        Ok(rs)
    }

    /// Like [`Self::try_for_test`] but falls back to the size defaults when a tag is invalid.
    pub fn for_test(size: &str, tags: &[String]) -> Self {
        Self::try_for_test(size, tags)
            .unwrap_or_else(|_| Self::try_for_test(size, &[]).expect("size defaults are valid"))
    }
}

/// `ResourceManager.ResourcePriority`: local requests queue FIFO, dynamic-execution requests LIFO
/// (newer actions are more likely to win the race); queues are served in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResourcePriority {
    Local,
    DynamicWorker,
    DynamicStandalone,
}

/// `ResourceManager.MIN_NECESSARY_RATIO` for CPU: a request is admitted when this fraction of it
/// fits next to the CPU already in use (the full amount is still charged once running).
pub const MIN_NECESSARY_CPU_RATIO: f64 = 0.6;

struct Waiter {
    id: u64,
    priority: ResourcePriority,
    rs: ResourceSet,
    /// Wakes only this waiter, so a release does not wake every queued request.
    wake: std::sync::Arc<Condvar>,
}

struct Used {
    cpu: f64,
    mem: f64,
    tests: i32,
    extra: BTreeMap<String, f64>,
    active: usize,
    /// `ResourceManager.windowEstimationCpu`: CPU requested by actions started in this window.
    window_cpu: f64,
    /// Waiter ids acquired during the current window (`windowRequestIds`).
    window_ids: std::collections::HashSet<u64>,
    window_start: Option<std::time::Instant>,
    waiters: Vec<Waiter>,
    next_waiter: u64,
    /// The waiter that is served next (`ResourceManager.processAllWaitingRequests` picks the
    /// head of the queue); decided once per change instead of by every waiter on every wake.
    chosen: Option<u64>,
}

/// `ResourceManager.MAX_ACTIONS_PER_CPU`.
const MAX_ACTIONS_PER_CPU: f64 = 3.0;

/// `MachineLoadProvider.getCurrentCpuUsage`: recent host CPU load as a number of cores
/// (0..=cpus). Sampled from `/proc/stat` deltas on Linux; other platforms report 0, which
/// leaves only the window estimate and the `3 * cpu` action ceiling in force.
pub fn machine_cpu_usage() -> f64 {
    #[cfg(target_os = "linux")]
    {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};
        static LAST: Mutex<Option<(Instant, u64, u64, f64)>> = Mutex::new(None);
        fn read() -> Option<(u64, u64)> {
            let s = std::fs::read_to_string("/proc/stat").ok()?;
            let line = s.lines().next()?;
            let v: Vec<u64> = line
                .split_whitespace()
                .skip(1)
                .filter_map(|x| x.parse().ok())
                .collect();
            if v.len() < 4 {
                return None;
            }
            let idle = v[3] + v.get(4).copied().unwrap_or(0);
            Some((v.iter().take(8).sum(), idle))
        }
        let mut last = LAST.lock().unwrap();
        let now = Instant::now();
        let Some((total, idle)) = read() else {
            return 0.0;
        };
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(1.0);
        match *last {
            Some((t, pt, pi, v)) if now.duration_since(t) < Duration::from_millis(250) => {
                let _ = (pt, pi);
                v
            }
            Some((_, pt, pi, _)) => {
                let dt = total.saturating_sub(pt);
                let load = if dt == 0 {
                    0.0
                } else {
                    1.0 - idle.saturating_sub(pi) as f64 / dt as f64
                };
                let v = load.clamp(0.0, 1.0) * cpus;
                *last = Some((now, total, idle, v));
                v
            }
            None => {
                *last = Some((now, total, idle, 0.0));
                0.0
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        0.0
    }
}

/// `ResourceManager`.
pub struct ResourceManager {
    pub available_cpu: f64,
    pub available_mem_mb: f64,
    pub available_extra: BTreeMap<String, f64>,
    /// `--local_test_jobs`; 0 = unlimited by count (resources limit instead).
    pub local_test_jobs: usize,
    pub allow_one_when_unavailable: bool,
    pub cpu_load_scheduling: bool,
    pub memory_load_scheduling: bool,
    /// Fixed host CPU usage in cores instead of sampling the machine (tests).
    pub host_cpu_usage_override: Option<f64>,
    /// `--experimental_cpu_load_scheduling_window_size` (default 5s).
    pub cpu_load_window: std::time::Duration,
    used: Mutex<Used>,
}

pub struct ResourceHandle<'a> {
    mgr: &'a ResourceManager,
    rs: ResourceSet,
    id: u64,
}

impl Drop for ResourceHandle<'_> {
    fn drop(&mut self) {
        self.mgr.release(&self.rs, self.id);
    }
}

impl ResourceManager {
    /// Builds the manager like `ResourceManager.setAvailableResources(getLocalResources())`:
    /// cpu = host CPUs, memory = 0.67 × host RAM, overridden by `--local_resources`.
    pub fn from_options(
        local_resources: &[String],
        local_test_jobs: usize,
        host: &HostResources,
    ) -> Result<Self, String> {
        let mut avail: BTreeMap<String, f64> = BTreeMap::new();
        avail.insert("cpu".into(), host.cpus);
        avail.insert("memory".into(), 0.67 * host.memory_mb);
        for a in local_resources {
            let (n, v) = convert_assignment(a, host)?;
            avail.insert(n, v);
        }
        let cpu = avail.remove("cpu").unwrap();
        let mem = avail.remove("memory").unwrap();
        Ok(Self::new(cpu, mem, avail, local_test_jobs))
    }

    pub fn new(cpu: f64, mem: f64, extra: BTreeMap<String, f64>, local_test_jobs: usize) -> Self {
        Self {
            available_cpu: cpu,
            available_mem_mb: mem,
            available_extra: extra,
            local_test_jobs,
            allow_one_when_unavailable: true,
            cpu_load_scheduling: false,
            memory_load_scheduling: false,
            host_cpu_usage_override: None,
            cpu_load_window: std::time::Duration::from_secs(5),
            used: Mutex::new(Used {
                cpu: 0.0,
                mem: 0.0,
                tests: 0,
                extra: BTreeMap::new(),
                active: 0,
                window_cpu: 0.0,
                window_ids: Default::default(),
                window_start: None,
                waiters: Vec::new(),
                next_waiter: 0,
                chosen: None,
            }),
        }
    }

    /// `ResourceManager.areResourcesAvailable`: each resource is checked on its own; one that is
    /// not in use at all is always available when `allow_one_when_unavailable` is set (so an
    /// over-sized request still runs when that resource is idle).
    fn fits(&self, u: &Used, rs: &ResourceSet) -> bool {
        if self.cpu_load_scheduling {
            // `ResourceManager.isCpuAvailable`: CPU usage is the host's current load plus the
            // CPU requested by actions started during this window, and at most
            // `MAX_ACTIONS_PER_CPU * cpu` actions run at once.
            let requested = rs.cpu * MIN_NECESSARY_CPU_RATIO;
            if requested != 0.0 {
                let usage = self.host_cpu_usage() + u.window_cpu;
                let ceiling = u.active as f64 >= MAX_ACTIONS_PER_CPU * self.available_cpu;
                // With nothing of ours running, one action may always start (the
                // `allow_one_action_on_resource_unavailable` rule): foreign host load must not
                // block it forever, and a zero-CPU budget must not either.
                let alone = self.allow_one_when_unavailable && u.active == 0;
                if !alone && (ceiling || usage + requested > self.available_cpu) {
                    return false;
                }
            }
        }
        if self.memory_load_scheduling && u.active > 0 && u.mem >= self.available_mem_mb {
            return false;
        }
        let allow_one = self.allow_one_when_unavailable;
        let ok = |requested: f64, used: f64, available: f64| {
            // Usage is a running float sum: treat rounding residue as idle.
            requested == 0.0 || (allow_one && used.abs() < 1e-9) || used + requested <= available
        };
        let test_ok = rs.local_test_count == 0
            || self.local_test_jobs == 0
            || ok(
                rs.local_test_count as f64,
                u.tests as f64,
                self.local_test_jobs as f64,
            );
        let extra_ok = rs.extra.iter().all(|(k, v)| {
            ok(
                *v,
                u.extra.get(k).copied().unwrap_or(0.0),
                self.available_extra.get(k).copied().unwrap_or(0.0),
            )
        });
        test_ok
            && extra_ok
            && (self.cpu_load_scheduling
                || ok(rs.cpu * MIN_NECESSARY_CPU_RATIO, u.cpu, self.available_cpu))
            && ok(rs.memory_mb, u.mem, self.available_mem_mb)
    }

    /// Requests that can never run: untracked resources (`UNTRACKED_RESOURCE`) and, when
    /// `--noallow_one_action_on_resource_unavailable`, requests above total capacity
    /// (`NOT_ENOUGH_LOCAL_RESOURCE`).
    fn check_request(&self, rs: &ResourceSet) -> Result<(), String> {
        for k in rs.extra.keys() {
            if !self.available_extra.contains_key(k) {
                let mut tracked = vec!["cpu".to_string(), "memory".to_string()];
                tracked.extend(self.available_extra.keys().cloned());
                return Err(format!(
                    "UNTRACKED_RESOURCE: resource '{k}' is not tracked; tracked resources: {}",
                    tracked.join(", ")
                ));
            }
        }
        if !self.allow_one_when_unavailable {
            let over = |what: &str, req: f64, cap: f64| {
                (req > cap).then(|| {
                    format!(
                        "NOT_ENOUGH_LOCAL_RESOURCE: requested {req} of '{what}' but only {cap} is available"
                    )
                })
            };
            let tests = (self.local_test_jobs != 0
                && rs.local_test_count as i64 > self.local_test_jobs as i64)
                .then(|| {
                    format!(
                        "NOT_ENOUGH_LOCAL_RESOURCE: requested {} local test slots but only {} are available",
                        rs.local_test_count, self.local_test_jobs
                    )
                });
            if let Some(e) = tests
                .or_else(|| over("cpu", rs.cpu, self.available_cpu))
                .or_else(|| over("memory", rs.memory_mb, self.available_mem_mb))
                .or_else(|| {
                    rs.extra
                        .iter()
                        .find_map(|(k, v)| over(k, *v, self.available_extra[k]))
                })
            {
                return Err(e);
            }
        }
        Ok(())
    }

    /// The waiter served next: local requests in arrival order (FIFO), then dynamic ones newest
    /// first (LIFO); the first one that currently fits.
    fn next_waiter(&self, u: &Used) -> Option<u64> {
        let mut order: Vec<&Waiter> = u.waiters.iter().collect();
        order.sort_by_key(|w| {
            let seq = if w.priority == ResourcePriority::Local {
                w.id as i128
            } else {
                -(w.id as i128)
            };
            (w.priority, seq)
        });
        order
            .into_iter()
            .find(|w| self.fits(u, &w.rs))
            .map(|w| w.id)
    }

    /// Decides which waiter is served next and wakes just that one.
    fn reselect(&self, u: &mut Used) {
        if self.cpu_load_scheduling {
            // An expired window no longer counts against the CPU budget: roll it before deciding,
            // as every woken waiter did before.
            self.roll_window(u);
        }
        let next = self.next_waiter(u);
        u.chosen = next;
        if let Some(id) = next {
            if let Some(w) = u.waiters.iter().find(|w| w.id == id) {
                w.wake.notify_one();
            }
        }
    }

    /// Blocks until the resources can be granted (local, first-in-first-out).
    pub fn acquire(&self, rs: &ResourceSet) -> Result<ResourceHandle<'_>, String> {
        self.acquire_with(rs, ResourcePriority::Local)
    }

    /// `ResourceManager.acquireResources`: rejects untracked / impossible requests, then queues by
    /// `priority` until the resources fit.
    pub fn acquire_with(
        &self,
        rs: &ResourceSet,
        priority: ResourcePriority,
    ) -> Result<ResourceHandle<'_>, String> {
        self.check_request(rs)?;
        let mut u = self.used.lock().unwrap();
        let id = u.next_waiter;
        u.next_waiter += 1;
        let wake = std::sync::Arc::new(Condvar::new());
        u.waiters.push(Waiter {
            id,
            priority,
            rs: rs.clone(),
            wake: std::sync::Arc::clone(&wake),
        });
        self.reselect(&mut u);
        while u.chosen != Some(id) {
            if self.cpu_load_scheduling {
                // The host load changes without any release; re-check once per window
                // (`windowUpdate` -> `processAllWaitingRequests`).
                let (guard, timeout) = wake.wait_timeout(u, self.cpu_load_window).unwrap();
                u = guard;
                if timeout.timed_out() {
                    self.reselect(&mut u);
                }
            } else {
                u = wake.wait(u).unwrap();
            }
        }
        u.waiters.retain(|w| w.id != id);
        u.cpu += rs.cpu;
        u.mem += rs.memory_mb;
        u.tests += rs.local_test_count;
        for (k, v) in &rs.extra {
            *u.extra.entry(k.clone()).or_insert(0.0) += v;
        }
        u.active += 1;
        if self.cpu_load_scheduling {
            self.roll_window(&mut u);
            u.window_ids.insert(id);
            u.window_cpu += rs.cpu;
        }
        GLOBAL_CPU_MILLI.fetch_add((rs.cpu * 1000.0).round() as i64, Ordering::Relaxed);
        GLOBAL_MEM_MILLI_MB.fetch_add((rs.memory_mb * 1000.0).round() as i64, Ordering::Relaxed);
        // The queue head changed: the next waiter may fit as well.
        u.chosen = None;
        self.reselect(&mut u);
        Ok(ResourceHandle {
            mgr: self,
            rs: rs.clone(),
            id,
        })
    }

    /// Starts a new window once the current one has lasted `cpu_load_window`
    /// (`ResourceManager.windowUpdate`).
    fn host_cpu_usage(&self) -> f64 {
        self.host_cpu_usage_override
            .unwrap_or_else(machine_cpu_usage)
    }

    fn roll_window(&self, u: &mut Used) {
        let now = std::time::Instant::now();
        match u.window_start {
            Some(t) if now.duration_since(t) < self.cpu_load_window => {}
            _ => {
                u.window_start = Some(now);
                u.window_ids.clear();
                u.window_cpu = 0.0;
            }
        }
    }

    fn release(&self, rs: &ResourceSet, id: u64) {
        let mut u = self.used.lock().unwrap();
        if u.window_ids.remove(&id) {
            u.window_cpu -= rs.cpu;
        }
        u.cpu -= rs.cpu;
        u.mem -= rs.memory_mb;
        u.tests -= rs.local_test_count;
        for (k, v) in &rs.extra {
            if let Some(e) = u.extra.get_mut(k) {
                *e -= v;
            }
        }
        u.active -= 1;
        if u.active == 0 {
            // No live handles: drop accumulated floating-point residue.
            u.cpu = 0.0;
            u.mem = 0.0;
            u.tests = 0;
            u.extra.clear();
        }
        GLOBAL_CPU_MILLI.fetch_sub((rs.cpu * 1000.0).round() as i64, Ordering::Relaxed);
        GLOBAL_MEM_MILLI_MB.fetch_sub((rs.memory_mb * 1000.0).round() as i64, Ordering::Relaxed);
        self.reselect(&mut u);
    }

    pub fn in_use(&self) -> (f64, f64, i32) {
        let u = self.used.lock().unwrap();
        (u.cpu, u.mem, u.tests)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_test_resources_override_size_defaults_but_not_tags() {
        let h = HostResources::detect();
        let ov = ResourceSet::default_test_resource_overrides(
            &["memory=10,30,60,100".into(), "cpu=2".into()],
            "large",
            &h,
        )
        .unwrap();
        let rs = ResourceSet::try_for_test_with("large", &[], &ov).unwrap();
        assert_eq!((rs.memory_mb, rs.cpu), (60.0, 2.0));
        let rs = ResourceSet::try_for_test_with("large", &["cpu:4".into()], &ov).unwrap();
        assert_eq!(rs.cpu, 4.0);
        assert!(
            ResourceSet::default_test_resource_overrides(&["memory=1,2".into()], "small", &h)
                .is_err()
        );
    }

    #[test]
    fn cpu_load_scheduling_caps_running_actions_at_three_per_cpu() {
        let mut m = ResourceManager::new(1.0, 4096.0, BTreeMap::new(), 0);
        m.cpu_load_scheduling = true;
        m.host_cpu_usage_override = Some(0.0);
        m.cpu_load_window = std::time::Duration::from_secs(60);
        let rs = ResourceSet {
            cpu: 0.0001,
            ..Default::default()
        };
        let u = |active, window_cpu| Used {
            cpu: 0.0,
            mem: 0.0,
            tests: 0,
            extra: BTreeMap::new(),
            active,
            window_cpu,
            window_ids: Default::default(),
            window_start: None,
            waiters: Vec::new(),
            next_waiter: 0,
            chosen: None,
        };
        assert!(m.fits(&u(2, 0.0), &rs));
        // runningActions >= 3 * availableCpu is refused.
        assert!(!m.fits(&u(3, 0.0), &rs));
        // The window estimate counts against the CPU budget on top of host load.
        let big = ResourceSet {
            cpu: 1.0,
            ..Default::default()
        };
        assert!(!m.fits(&u(1, 5.0), &big));
        // Idle manager: one action always runs, even with zero CPU or foreign host load.
        m.host_cpu_usage_override = Some(8.0);
        assert!(m.fits(&u(0, 0.0), &big));
        m.available_cpu = 0.0;
        assert!(m.fits(&u(0, 0.0), &big));
        assert!(!m.fits(&u(1, 0.0), &big));
    }

    #[test]
    fn cpu_load_scheduling_window_tracks_and_releases() {
        let mut m = ResourceManager::new(64.0, 4096.0, BTreeMap::new(), 0);
        m.cpu_load_scheduling = true;
        m.host_cpu_usage_override = Some(0.0);
        m.cpu_load_window = std::time::Duration::from_secs(60);
        let rs = ResourceSet {
            cpu: 2.0,
            ..Default::default()
        };
        let h = m.acquire(&rs).unwrap();
        assert_eq!(m.used.lock().unwrap().window_cpu, 2.0);
        drop(h);
        assert_eq!(m.used.lock().unwrap().window_cpu, 0.0);
    }

    #[test]
    fn estimated_usage_tracks_live_handles() {
        let m = ResourceManager::new(8.0, 4096.0, BTreeMap::new(), 0);
        let h = m
            .acquire(&ResourceSet {
                cpu: 2.0,
                memory_mb: 100.0,
                ..Default::default()
            })
            .unwrap();
        let (c1, m1) = estimated_usage();
        // Parallel tests may add their own reservations, so only a lower bound is stable.
        assert!(c1 >= 2.0 - 1e-6 && m1 >= 100.0 - 1e-6);
        drop(h);
        assert_eq!(m.in_use().0, 0.0);
    }

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn host() -> HostResources {
        HostResources {
            cpus: 8.0,
            memory_mb: 16384.0,
        }
    }

    #[test]
    fn resource_expressions() {
        let h = host();
        assert_eq!(convert_jobs("auto", &h).unwrap(), 8);
        assert_eq!(convert_jobs("HOST_CPUS*.5", &h).unwrap(), 4);
        assert_eq!(convert_jobs("HOST_CPUS-2", &h).unwrap(), 6);
        assert_eq!(convert_jobs("12", &h).unwrap(), 12);
        assert_eq!(convert_jobs("99999", &h).unwrap(), 5000);
        assert_eq!(convert_jobs("HOST_RAM*.5", &h).unwrap(), 5000); // 8192 capped
        assert_eq!(
            convert_jobs("0", &h).unwrap_err(),
            "Value '(0)' must be at least 1."
        );
        assert!(convert_jobs("lots", &h).unwrap_err().starts_with("Parameter 'lots' does not follow correct syntax. This flag takes an integer, or a keyword"));
        assert!(convert_jobs("HOST_CPUS/2", &h).is_err());
        assert_eq!(convert_local_test_jobs("0", &h).unwrap(), 0);
        // `auto` is 0 for --local_test_jobs (not HOST_CPUS).
        assert_eq!(convert_local_test_jobs("auto", &h).unwrap(), 0);
        assert_eq!(convert_local_test_jobs("HOST_CPUS*.5", &h).unwrap(), 4);
        assert_eq!(
            convert_local_test_jobs("-1", &h).unwrap_err(),
            "Value '(-1.000000)' must be at least 0.000000."
        );
    }

    #[test]
    fn to_map_lists_cpu_memory_and_extras() {
        let mut rs = ResourceSet::default_action();
        rs.extra.insert("gpu".into(), 2.0);
        assert_eq!(
            rs.to_map(),
            BTreeMap::from([
                ("cpu".to_string(), 1.0),
                ("gpu".to_string(), 2.0),
                ("memory".to_string(), 250.0)
            ])
        );
    }

    #[test]
    fn local_resources_assignments_override_defaults() {
        let h = host();
        let m = ResourceManager::from_options(
            &["cpu=2".into(), "memory=HOST_RAM*.5".into(), "gpu=1".into()],
            0,
            &h,
        )
        .unwrap();
        assert_eq!(m.available_cpu, 2.0);
        assert_eq!(m.available_mem_mb, 8192.0);
        assert_eq!(m.available_extra["gpu"], 1.0);
        let d = ResourceManager::from_options(&[], 0, &h).unwrap();
        assert_eq!(d.available_cpu, 8.0);
        assert!((d.available_mem_mb - 0.67 * 16384.0).abs() < 1e-6);
        assert!(convert_assignment("cpu", &h).is_err());
        assert!(convert_assignment("=3", &h).is_err());
    }

    #[test]
    fn many_waiters_are_all_served_without_lost_wakeups() {
        let m = ResourceManager::new(2.0, 1e9, BTreeMap::new(), 0);
        let rs = ResourceSet {
            cpu: 1.0 / MIN_NECESSARY_CPU_RATIO,
            ..Default::default()
        };
        let running = std::sync::atomic::AtomicUsize::new(0);
        let peak = std::sync::atomic::AtomicUsize::new(0);
        let done = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..64 {
                s.spawn(|| {
                    let h = m.acquire(&rs).unwrap();
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    running.fetch_sub(1, Ordering::SeqCst);
                    drop(h);
                    done.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(done.load(Ordering::SeqCst), 64);
        assert!(peak.load(Ordering::SeqCst) <= 2);
    }

    #[test]
    fn manager_limits_concurrency_by_cpu_and_always_admits_one() {
        let m = Arc::new(ResourceManager::new(2.0, 10_000.0, BTreeMap::new(), 0));
        let peak = Arc::new(AtomicUsize::new(0));
        let cur = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|s| {
            for _ in 0..8 {
                let (m, peak, cur) = (m.clone(), peak.clone(), cur.clone());
                s.spawn(move || {
                    let _h = m
                        .acquire(&ResourceSet {
                            cpu: 1.0,
                            memory_mb: 10.0,
                            ..Default::default()
                        })
                        .unwrap();
                    let n = cur.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    cur.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        // An over-sized action still runs when idle.
        let _h = m
            .acquire(&ResourceSet {
                cpu: 100.0,
                memory_mb: 1e9,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(m.in_use().0, 100.0);
    }

    #[test]
    fn extra_resources_and_test_slots() {
        let mut extra = BTreeMap::new();
        extra.insert("gpu".to_string(), 1.0);
        let m = Arc::new(ResourceManager::new(100.0, 1e6, extra, 2));
        let cur = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|s| {
            for _ in 0..5 {
                let (m, cur, peak) = (m.clone(), cur.clone(), peak.clone());
                s.spawn(move || {
                    let rs = ResourceSet::for_test("small", &["resources:gpu:1".to_string()]);
                    let mut rs2 = rs;
                    rs2.extra.clear(); // slots only
                    let _h = m.acquire(&rs2).unwrap();
                    let n = cur.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(n, Ordering::SeqCst);
                    // Hold the slot until two holders overlapped (the cap), so the peak does not
                    // depend on how the threads happen to be scheduled.
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    while peak.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    cur.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "local_test_jobs=2 caps tests"
        );
        let gpu_peak = Arc::new(AtomicUsize::new(0));
        let gcur = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|s| {
            for _ in 0..4 {
                let (m, gcur, gpu_peak) = (m.clone(), gcur.clone(), gpu_peak.clone());
                s.spawn(move || {
                    let _h = m
                        .acquire(&ResourceSet::for_test(
                            "small",
                            &["resources:gpu:1".to_string()],
                        ))
                        .unwrap();
                    let n = gcur.fetch_add(1, Ordering::SeqCst) + 1;
                    gpu_peak.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    gcur.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(gpu_peak.load(Ordering::SeqCst), 1, "one gpu");
    }

    #[test]
    fn test_resource_tags() {
        let r = ResourceSet::for_test("large", &["cpu:4".into(), "resources:memory:1000".into()]);
        assert_eq!((r.cpu, r.memory_mb, r.local_test_count), (4.0, 1000.0, 1));
        assert_eq!(ResourceSet::for_test("small", &[]).memory_mb, 20.0);
    }

    #[test]
    fn requirement_tags_are_validated() {
        for bad in [
            "cpu:-1",
            "cpu:0",
            "cpu:1.5",
            "cpu:x",
            "cpu:",
            "resources:gpu",
            "resources:gpu:-1",
            "resources:gpu:nan",
            "resources:gpu:abc",
            "resources::1",
        ] {
            let mut rs = ResourceSet::default_action();
            assert!(rs.apply_requirement(bad).is_err(), "{bad} must be rejected");
            assert_eq!(
                rs,
                ResourceSet::default_action(),
                "{bad} must not change anything"
            );
        }
        assert!(ResourceSet::try_for_test("small", &["cpu:-2".into()]).is_err());
        let mut rs = ResourceSet::default_action();
        rs.apply_requirement("cpu:4").unwrap();
        rs.apply_requirement("resources:memory:1000").unwrap();
        rs.apply_requirement("resources:gpu:0.5").unwrap();
        rs.apply_requirement("local").unwrap(); // unrelated tags are ignored
        assert_eq!((rs.cpu, rs.memory_mb, rs.extra["gpu"]), (4.0, 1000.0, 0.5));
    }

    #[test]
    fn spawn_resources_apply_execution_info_overrides() {
        let base = zel_analysis::action::ResourceSet {
            memory_mb: 500.0,
            cpu: 2.0,
            local_test_count: 0,
        };
        let none = ResourceSet::for_spawn(&base, &BTreeMap::new()).unwrap();
        assert_eq!((none.cpu, none.memory_mb), (2.0, 500.0));
        let mut info = BTreeMap::new();
        // exec_properties: key is the resource prefix, value the amount.
        info.insert("exec-property:resources:cpu".to_string(), "3".to_string());
        info.insert("exec-property:resources:gpu".to_string(), "1".to_string());
        info.insert("resources:memory:900".to_string(), String::new());
        info.insert("no-sandbox".to_string(), String::new());
        info.insert("exec-property:OSFamily".to_string(), "linux".to_string());
        let rs = ResourceSet::for_spawn(&base, &info).unwrap();
        assert_eq!((rs.cpu, rs.memory_mb, rs.extra["gpu"]), (3.0, 900.0, 1.0));
        // exec_properties win over execution requirements (applied last).
        info.insert("cpu:6".to_string(), String::new());
        assert_eq!(ResourceSet::for_spawn(&base, &info).unwrap().cpu, 3.0);
        info.remove("exec-property:resources:cpu");
        assert_eq!(ResourceSet::for_spawn(&base, &info).unwrap().cpu, 6.0);
        info.insert("exec-property:cpu".to_string(), "4".to_string());
        assert_eq!(ResourceSet::for_spawn(&base, &info).unwrap().cpu, 4.0);
        // Invalid values and duplicates are rejected.
        let mut bad = BTreeMap::new();
        bad.insert("cpu:-1".to_string(), String::new());
        assert!(ResourceSet::for_spawn(&base, &bad).is_err());
        let mut dup = BTreeMap::new();
        dup.insert("cpu:2".to_string(), String::new());
        dup.insert("resources:cpu:3".to_string(), String::new());
        assert!(ResourceSet::for_spawn(&base, &dup).is_err());
    }

    #[test]
    fn untracked_and_oversized_requests_are_rejected() {
        let m = ResourceManager::new(2.0, 100.0, BTreeMap::new(), 0);
        let mut rs = ResourceSet::default_action();
        rs.extra.insert("gpu".into(), 1.0);
        let e = m.acquire(&rs).err().unwrap();
        assert!(e.starts_with("UNTRACKED_RESOURCE"), "{e}");

        let mut m = ResourceManager::new(2.0, 100.0, BTreeMap::new(), 0);
        let big = ResourceSet {
            cpu: 4.0,
            memory_mb: 10.0,
            ..Default::default()
        };
        assert!(m.acquire(&big).is_ok(), "allowed by default");
        m.allow_one_when_unavailable = false;
        let e = m.acquire(&big).err().unwrap();
        assert!(e.starts_with("NOT_ENOUGH_LOCAL_RESOURCE"), "{e}");
        assert!(m.acquire(&ResourceSet::default_action()).is_err()); // 250 MB > 100 MB

        let mut m = ResourceManager::new(8.0, 1e6, BTreeMap::new(), 1);
        m.allow_one_when_unavailable = false;
        let two_slots = ResourceSet {
            local_test_count: 2,
            ..ResourceSet::default_action()
        };
        assert!(m.acquire(&two_slots).is_err(), "must not wait forever");
    }

    #[test]
    fn cpu_admission_uses_min_necessary_ratio() {
        let m = ResourceManager::new(2.0, 1e6, BTreeMap::new(), 0);
        let rs = |cpu| ResourceSet {
            cpu,
            memory_mb: 1.0,
            ..Default::default()
        };
        let _a = m.acquire(&rs(1.5)).unwrap();
        // 1.5 + 0.6 * 0.8 = 1.98 <= 2: admitted although 1.5 + 0.8 > 2.
        let _b = m.acquire(&rs(0.8)).unwrap();
        assert!(m.in_use().0 > 2.0);
    }

    #[test]
    fn local_waiters_are_served_fifo_and_dynamic_lifo() {
        use std::sync::Mutex;
        for (priority, expected) in [
            (ResourcePriority::Local, vec![0, 1, 2]),
            (ResourcePriority::DynamicWorker, vec![2, 1, 0]),
        ] {
            let m = ResourceManager::new(1.0, 1e6, BTreeMap::new(), 0);
            let order = Mutex::new(Vec::new());
            let one = ResourceSet {
                cpu: 1.0,
                memory_mb: 1.0,
                ..Default::default()
            };
            let holder = m.acquire(&one).unwrap();
            std::thread::scope(|s| {
                for i in 0..3 {
                    let (m, order, one) = (&m, &order, &one);
                    s.spawn(move || {
                        let _h = m.acquire_with(one, priority).unwrap();
                        order.lock().unwrap().push(i);
                    });
                    // Make queue arrival order deterministic.
                    while m.used.lock().unwrap().waiters.len() < i + 1 {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
                drop(holder);
            });
            assert_eq!(*order.lock().unwrap(), expected, "{priority:?}");
        }
    }
}
