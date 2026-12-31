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

//! Per-command observability: the [`Reporter`] with the terminal UI handler, the Build Event
//! Protocol stream (files and BES), and the JSON trace profiler. `lib.rs` wraps every
//! build/test command in a [`BuildObserver`] so that all exit paths produce the same artifacts.

use crate::exec_phase::{opt_all, opt_last};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;
use zel_analysis::ConfiguredTarget;
use zel_events::bep::{self, ids, BepBuilder, BepOptions};
use zel_events::bes;
use zel_events::exec_log::{
    ExecLogOptions, ExecutionLogWriter, RunfilesTreeRecord, SpawnFile, SpawnRecord,
};
use zel_events::profiler::{self, ProfilePhase, Profiler, ProfilerOptions, ProfilerTask};
use zel_events::ui::{self, BufferOutErr, UiEventHandler, UiOptions};
use zel_events::{ActionInfo, ActionListener, ActionResultInfo, Event, Reporter};
use zel_options::ParsedCommandOptions;
use zel_proto::failure_details::{Category, FailureDetail};
use zel_util::{DetailedExitCode, ExitCode};
use zel_vfs::{FileSystem, PathFragment};

struct ActionSpan {
    start_ns: i64,
    end_ns: i64,
    start_millis: i64,
    end_millis: i64,
    is_local_spawn: bool,
    cache_hit: bool,
    mnemonic: String,
    runner: String,
    description: String,
    /// The owning target's label (`ActionOwner.getLabel`), when there is one.
    target_label: String,
    /// Indices of the earlier spans that produced this action's inputs, in input order and
    /// without duplicates. Resolved when the action finishes (every producer finished before it
    /// could run), so the spans of a build keep a few integers per action instead of a copy of
    /// each action's input paths, which dominated the server's memory on large inputs.
    deps: Vec<usize>,
    outputs: Vec<String>,
}

/// `AggregatedCriticalPath.toString()`: the total, the `Remote` spawn metrics (zel runs nothing
/// remotely, so every share is `0.00%`, or `N/A` for a zero total) and one line per component,
/// the last action first.
fn aggregated_critical_path_text(total_ns: i64, components: &[String]) -> String {
    let total_ms = total_ns / 1_000_000;
    let pct = if total_ms == 0 { "N/A" } else { "0.00%" };
    let mut sb = format!(
        "Critical Path: {:.2}s, Remote ({pct} of the time): [queue: {pct}, setup: {pct}, process: {pct}]",
        total_ms as f64 / 1000.0
    );
    for c in components {
        sb.push_str("\n  ");
        sb.push_str(c);
    }
    sb
}

/// Removes `, Critical Path: <n>s` from every `INFO: Elapsed time: ...` line of `text`.
fn strip_critical_path_item(text: &str) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            let body = line.strip_suffix('\n').unwrap_or(line);
            match body.strip_prefix("INFO: Elapsed time: ") {
                Some(rest) => match rest.find(", Critical Path: ") {
                    Some(i) => format!("INFO: Elapsed time: {}{}", &rest[..i], &line[body.len()..]),
                    None => line.to_string(),
                },
                None => line.to_string(),
            }
        })
        .collect()
}

/// `CriticalPathComputer`: the spans' critical path as `(total ns, span indices from the last
/// action back to the first)`; `None` without spans.
fn critical_path(spans: &[ActionSpan]) -> Option<(i64, Vec<usize>)> {
    let mut cum_ns = vec![0i64; spans.len()];
    let mut pred: Vec<Option<usize>> = vec![None; spans.len()];
    for (i, s) in spans.iter().enumerate() {
        let dur = (s.end_ns - s.start_ns).max(0);
        // `CriticalPathComponent.addDepInfo`: when the dependency finishes after this
        // action started, the overlapping run time is counted only once.
        let mut best_p: Option<(usize, i64)> = None;
        for &p in &s.deps {
            let overlap = (spans[p].end_ns - s.start_ns).max(0);
            let pf = cum_ns[p] + dur - overlap;
            if best_p.map(|(_, b)| pf > b).unwrap_or(true) {
                best_p = Some((p, pf));
            }
        }
        pred[i] = best_p.map(|(p, _)| p);
        // A component never aggregates less than its own run time.
        cum_ns[i] = best_p.map(|(_, b)| b.max(dur)).unwrap_or(dur);
    }
    let mut best_root: Option<(usize, i64)> = None;
    for (i, &c) in cum_ns.iter().enumerate() {
        if best_root.map(|(_, b)| c > b).unwrap_or(true) {
            best_root = Some((i, c));
        }
    }
    let (root_idx, total_ns) = best_root?;
    let mut path = Vec::new();
    let mut cur = Some(root_idx);
    while let Some(ci) = cur {
        path.push(ci);
        cur = pred[ci];
    }
    Some((total_ns, path))
}

/// Whether `body` is `SpawnStats.convertSummaryToString`'s `INFO: N process(es)...` line.
fn is_process_summary(body: &str) -> bool {
    body.strip_prefix("INFO: ").is_some_and(|r| {
        let (n, rest) = r.split_once(' ').unwrap_or(("", ""));
        !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
            && (rest.starts_with("process:")
                || rest.starts_with("processes")
                || rest.starts_with("process."))
    })
}

/// `--experimental_execution_graph_log_dep_type`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ExecutionGraphDeps {
    None,
    Runfiles,
    All,
}

/// `ExecutionGraphModule`: length-delimited `execution_graph.Node` records, one per executed
/// action, with a dense index and the producers of its inputs as `dependent_index` when
/// dependencies are logged.
fn execution_graph_dump(spans: &[ActionSpan], deps: ExecutionGraphDeps) -> Vec<u8> {
    fn varint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }
    let mut out = Vec::new();
    for (i, s) in spans.iter().enumerate() {
        let duration = (s.end_millis - s.start_millis).max(0);
        let mut metrics = zel_proto::dynamic::Msg::new("execution_graph.Metrics");
        metrics.set_int("start_timestamp_millis", s.start_millis);
        metrics.set_int("duration_millis", duration);
        metrics.set_int("process_millis", duration);
        let mut node = zel_proto::dynamic::Msg::new("execution_graph.Node");
        node.set_str("description", s.description.clone());
        if deps != ExecutionGraphDeps::None {
            node.set_int("index", i as i64);
        }
        node.set_str("target_label", s.target_label.clone());
        node.set_str("mnemonic", s.mnemonic.clone());
        node.set_msg("metrics", metrics);
        if deps != ExecutionGraphDeps::None {
            for &p in &s.deps {
                node.set_int("dependent_index", p as i64);
            }
        }
        node.set_str("runner", s.runner.clone());
        let bytes = node.encode_to_vec();
        varint(bytes.len() as u64, &mut out);
        out.extend_from_slice(&bytes);
    }
    out
}

/// `ActionExecutionInactivityWatchdog`: reports "Still waiting for N jobs to complete:" when no
/// action completed for `--progress_report_interval` seconds (10, 30, then 60 by default).
struct InactivityWatchdog {
    stop: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// `ActionExecutionStatusReporter.getWaitTime`.
fn watchdog_wait_time(user_interval: i32, previous: i32) -> i32 {
    if user_interval > 0 {
        user_interval
    } else if previous == 0 {
        10
    } else if previous == 10 {
        30
    } else {
        60
    }
}

impl InactivityWatchdog {
    fn start(ui: Arc<UiEventHandler>, reporter: Arc<Reporter>, interval: i32) -> Self {
        let stop = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let flag = Arc::clone(&stop);
        // Returns true once the watchdog was stopped.
        let sleep_or_stop = move |d: std::time::Duration| -> bool {
            let (lock, cv) = &*flag;
            let guard = lock.lock().unwrap();
            let (guard, _) = cv
                .wait_timeout_while(guard, d, |stopped| !*stopped)
                .unwrap();
            *guard
        };
        let thread = std::thread::Builder::new()
            .name("action-execution-watchdog".into())
            .spawn(move || {
                let second = std::time::Duration::from_secs(1);
                let mut prev = 0;
                loop {
                    prev = watchdog_wait_time(interval, prev);
                    let before = ui.execution_counts().1;
                    let mut completed = 0;
                    for _ in 0..prev {
                        if sleep_or_stop(second) {
                            return;
                        }
                        completed = ui.execution_counts().1.saturating_sub(before);
                        if completed > 0 {
                            break;
                        }
                    }
                    let (enqueued, _, pending) = ui.execution_counts();
                    if enqueued == 0 || completed > 0 || pending == 0 {
                        // Visible progress (or nothing to wait for): start over with a short wait.
                        prev = 0;
                        if sleep_or_stop(second) {
                            return;
                        }
                    } else if let Some(m) = ui.still_waiting_message() {
                        // The UI handler only refreshes its bar on progress events, so the
                        // notice itself goes out as a stderr event (locked, bar cleared and redrawn).
                        reporter.handle(Event::stderr(format!("{m}\n")));
                        reporter.handle(Event::progress(m));
                    }
                }
            })
            .ok();
        Self { stop, thread }
    }

    fn stop(mut self) {
        {
            let (lock, cv) = &*self.stop;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct SamplerShared {
    stop: std::sync::Mutex<bool>,
    cv: std::sync::Condvar,
    samples: std::sync::Mutex<Vec<ResourceSample>>,
    skyframe: Arc<std::sync::RwLock<Option<Arc<zel_skyframe::SkyframeExecutor>>>>,
}

#[derive(Clone, Copy)]
struct ResourceSample {
    rel_ns: i64,
    process_cpu_seconds: f64,
    process_rss_mb: f64,
    load_average: Option<f64>,
    system_cpu_ticks: Option<(u64, u64)>,
    system_memory_mb: Option<f64>,
    network_bytes: Option<(u64, u64)>,
    worker_memory_mb: Option<f64>,
    estimated_usage: Option<(f64, f64)>,
    pressure: Option<[f64; 5]>,
    skyframe_counts: Option<[(usize, usize); 7]>,
}

const SKYFRAME_METRICS: [(zel_skyframe::SkyFunctionName, &str, &str, &str); 7] = [
    (
        zel_skyframe::SkyFunctionName::PACKAGE,
        "SkyFunction (PACKAGE)",
        "package (total)",
        "package (done)",
    ),
    (
        zel_skyframe::SkyFunctionName::BZL_LOAD,
        "SkyFunction (BZL_LOAD)",
        "bzl_load (total)",
        "bzl_load (done)",
    ),
    (
        zel_skyframe::SkyFunctionName::GLOB,
        "SkyFunction (GLOB)",
        "glob (total)",
        "glob (done)",
    ),
    (
        zel_skyframe::SkyFunctionName::GLOBS,
        "SkyFunction (GLOBS)",
        "globs (total)",
        "globs (done)",
    ),
    (
        zel_skyframe::SkyFunctionName::CONFIGURED_TARGET,
        "SkyFunction (CONFIGURED_TARGET)",
        "configured target (total)",
        "configured target (done)",
    ),
    (
        zel_skyframe::SkyFunctionName::ASPECT,
        "SkyFunction (ASPECT)",
        "aspect (total)",
        "aspect (done)",
    ),
    (
        zel_skyframe::SkyFunctionName::ACTION_EXECUTION,
        "SkyFunction (ACTION_EXECUTION)",
        "action execution (total)",
        "action execution (done)",
    ),
];

#[derive(Clone, Copy)]
struct ResourceSamplingOptions {
    load_average: bool,
    network: bool,
    workers: bool,
    resource_estimation: bool,
    pressure: bool,
    skyframe_counts: bool,
}

impl ResourceSample {
    fn collect(
        started: Instant,
        options: ResourceSamplingOptions,
        skyframe: Option<&Arc<zel_skyframe::SkyframeExecutor>>,
    ) -> Self {
        let process_rss = crate::sys::process_resident_bytes(std::process::id())
            .unwrap_or_else(crate::sys::resident_bytes);
        let pressure = if options.pressure {
            crate::sys::pressure_stall_percentages().map(|values| {
                [
                    values.get("cpu").copied().unwrap_or(0.0),
                    values.get("memory-some").copied().unwrap_or(0.0),
                    values.get("io-some").copied().unwrap_or(0.0),
                    values.get("memory-full").copied().unwrap_or(0.0),
                    values.get("io-full").copied().unwrap_or(0.0),
                ]
            })
        } else {
            None
        };
        Self {
            rel_ns: started.elapsed().as_nanos().min(i64::MAX as u128) as i64,
            process_cpu_seconds: crate::sys::cpu_seconds(),
            process_rss_mb: process_rss as f64 / (1024.0 * 1024.0),
            load_average: options.load_average.then(crate::sys::load_average),
            system_cpu_ticks: crate::sys::system_cpu_ticks(),
            system_memory_mb: crate::sys::system_memory_used_bytes()
                .map(|bytes| bytes as f64 / (1024.0 * 1024.0)),
            network_bytes: options
                .network
                .then(crate::sys::system_network_bytes)
                .flatten(),
            worker_memory_mb: options
                .workers
                .then(crate::sys::worker_resident_bytes)
                .flatten()
                .map(|bytes| bytes as f64 / (1024.0 * 1024.0)),
            pressure,
            estimated_usage: options
                .resource_estimation
                .then(zel_exec::resources::estimated_usage),
            skyframe_counts: if options.skyframe_counts {
                skyframe.map(|executor| {
                    let names: Vec<_> = SKYFRAME_METRICS.iter().map(|m| m.0).collect();
                    let counts = executor.evaluator.function_counts(&names);
                    std::array::from_fn(|index| {
                        let name = SKYFRAME_METRICS[index].0;
                        counts.get(&name).copied().unwrap_or_default()
                    })
                })
            } else {
                None
            },
        }
    }
}

struct ResourceSampler {
    shared: Arc<SamplerShared>,
    handle: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ResourceSampler {
    fn start(started: Instant, options: ResourceSamplingOptions) -> Self {
        let skyframe = Arc::new(std::sync::RwLock::new(None));
        let shared = Arc::new(SamplerShared {
            stop: std::sync::Mutex::new(false),
            cv: std::sync::Condvar::new(),
            samples: std::sync::Mutex::new(vec![ResourceSample::collect(started, options, None)]),
            skyframe,
        });
        let sh = shared.clone();
        let h = std::thread::Builder::new()
            .name("zel-resource-sampler".into())
            .spawn(move || {
                let mut stop = sh.stop.lock().unwrap();
                while !*stop {
                    let (guard, _) = sh
                        .cv
                        .wait_timeout(stop, std::time::Duration::from_millis(200))
                        .unwrap();
                    stop = guard;
                    if *stop {
                        break;
                    }
                    let skyframe = sh.skyframe.read().unwrap().clone();
                    sh.samples.lock().unwrap().push(ResourceSample::collect(
                        started,
                        options,
                        skyframe.as_ref(),
                    ));
                }
            })
            .ok();
        Self {
            shared,
            handle: std::sync::Mutex::new(h),
        }
    }

    fn stop_and_take(
        &self,
        started: Instant,
        options: ResourceSamplingOptions,
    ) -> Vec<ResourceSample> {
        {
            let mut stop = self.shared.stop.lock().unwrap();
            *stop = true;
            self.shared.cv.notify_all();
        }
        if let Some(h) = self.handle.lock().unwrap().take() {
            let _ = h.join();
        }
        let skyframe = self.shared.skyframe.read().unwrap().clone();
        let mut samples = self.shared.samples.lock().unwrap();
        samples.push(ResourceSample::collect(started, options, skyframe.as_ref()));
        std::mem::take(&mut *samples)
    }

    fn set_skyframe_executor(&self, executor: Arc<zel_skyframe::SkyframeExecutor>) {
        *self.shared.skyframe.write().unwrap() = Some(executor);
    }
}

impl Drop for ResourceSampler {
    fn drop(&mut self) {
        {
            let mut stop = self.shared.stop.lock().unwrap();
            *stop = true;
            self.shared.cv.notify_all();
        }
        if let Some(h) = self.handle.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

static CUMULATIVE_ANALYSES: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static CUMULATIVE_BUILDS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[derive(Default)]
struct AnalysisStats {
    packages_loaded: i64,
    targets_configured: i64,
    actions_created: i64,
    /// `*_not_including_aspects` counterparts: configured targets only.
    targets_configured_no_aspects: i64,
    actions_created_no_aspects: i64,
    source_artifacts: usize,
    source_paths: Vec<String>,
    top_level_paths: Vec<String>,
    /// Aspect name -> (aspect values, actions).
    aspects: std::collections::BTreeMap<String, (u64, u64)>,
    output_artifacts: usize,
    top_level_artifacts: usize,
    analysis_done_ns: i64,
    created_by_mnemonic: std::collections::BTreeMap<String, i64>,
    rule_classes: std::collections::BTreeMap<String, (u64, u64)>,
}

pub(crate) struct BuildObserver {
    pub reporter: Arc<Reporter>,
    pub profiler: Arc<Profiler>,
    actions: Arc<ActionObserver>,
    ui: Arc<UiEventHandler>,
    out: Arc<BufferOutErr>,
    profile_path: Option<(String, bool)>,
    sampler: Option<ResourceSampler>,
    resource_options: ResourceSamplingOptions,
    skyframe_executor: std::sync::Mutex<Option<Arc<zel_skyframe::SkyframeExecutor>>>,
    default_profile: bool,
    output_base: String,
    invocation_id: String,
    build_request_id: String,
    include_run_residue: bool,
    bes: Option<Arc<bes::BesTransport>>,
    bes_streaming_msg: Option<String>,
    artifact_uploader: Option<Arc<bes::ByteStreamBuildEventArtifactUploader>>,
    setup_errors: std::sync::Mutex<Vec<String>>,
    started: Instant,
    start_time_millis: i64,
    cpu_at_start: f64,
    command: String,
    perform_build: bool,
    /// `--execution_log_compact_file`: published to `BuildToolLogs` as `execution_log.binpb.zst`.
    exec_log_compact_file: Option<String>,
    /// `--embed_label`: `BUILD_EMBED_LABEL` of the `WorkspaceStatus` event.
    embed_label: String,
    /// `--tool_tag` reported by `OptionsParsed`.
    tool_tag: String,
    /// `SOURCE_DATE_EPOCH` of the client environment (seconds), if a valid integer.
    source_date_epoch: Option<i64>,
    record_all_mnemonics: bool,
    /// `--experimental_record_skyframe_metrics`.
    record_skyframe_metrics: bool,
    /// `PackageMetricsModule` recorder, when `--experimental_publish_package_metrics_in_bep`.
    package_metrics: crate::package_metrics::SharedRecorder,
    /// `--experimental_publish_package_metrics_in_bep`.
    publish_package_metrics: bool,
    /// `NetworkMetricsCollector` for this command (where the platform has counters).
    network: std::sync::Mutex<Option<crate::network_metrics::NetworkUsage>>,
    /// Worker pool counters at command start (`WorkerPoolStats` are per invocation).
    worker_counters_at_start:
        std::collections::HashMap<u64, zel_sandbox::worker::WorkerPoolCounters>,
    /// `--progress_report_interval` (seconds, 0 = default back-off).
    progress_report_interval: i32,
    watchdog: std::sync::Mutex<Option<InactivityWatchdog>>,
    /// `--experimental_enable_critical_path_profiling` (default true).
    critical_path_profiling: bool,
    /// `--experimental_stats_summary`.
    stats_summary: bool,
    /// `--experimental_enable_execution_graph_log`: the dump file and the dependency level.
    execution_graph: Option<(String, ExecutionGraphDeps)>,
    /// Elapsed seconds of a withheld `Elapsed time` line, awaiting the process summary.
    pending_elapsed: std::sync::Mutex<Option<f64>>,
    memory_profile: bool,
    namer: std::sync::Mutex<bep::ArtifactGroupNamer>,
    workspace_dir: std::sync::Mutex<String>,
    stats: std::sync::Mutex<AnalysisStats>,
    /// Events announced by `BuildStarted` that Bazel posts later (canonical command line, workspace
    /// status): released in order by `analysis_done`, or by `finish` if analysis never completed.
    late_nodes: std::sync::Mutex<std::collections::VecDeque<zel_events::bep::BuildEventNode>>,
    /// Extra `BuildToolLogs` entries (name, path), e.g. the combined coverage reports.
    tool_logs: std::sync::Mutex<Vec<(String, String)>>,
    patterns: std::sync::Mutex<Vec<String>>,
    working_dir: std::sync::Mutex<Option<String>>,
    build_started: std::sync::atomic::AtomicBool,
    /// Set once the `run` command posted its `ExecRequestEvent`, which `BuildFinished` announces.
    exec_request_posted: std::sync::atomic::AtomicBool,
    initial_args: std::sync::Mutex<Vec<String>>,
    /// Startup options the client sent (`OptionsParsed.startup_options`).
    startup_options: std::sync::Mutex<Vec<String>>,
    /// `--invocation_policy` the client sent, as given.
    invocation_policy: std::sync::Mutex<String>,
    initial_workspace_dir: std::sync::Mutex<String>,
    initial_working_dir: std::sync::Mutex<String>,
    initial_server_pid: std::sync::atomic::AtomicU32,
    analysis_complete: std::sync::atomic::AtomicBool,
    bep_enabled: bool,
    bep_opts: BepOptions,
    build_metadata: Vec<(String, String)>,
    convenience_symlinks_bep_event: bool,
    convenience_symlinks: std::sync::Mutex<Vec<(String, String, bool)>>,
}

pub(crate) fn uuid_like() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    // Version-4 shaped identifier derived from time + pid + monotonic counter (no RNG crate).
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_else(|_| zel_events::now_millis() as u128 * 1_000_000);
    let pid = std::process::id() as u128;
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u128;
    let x = nanos
        .wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C835)
        .wrapping_add(pid.rotate_left(17))
        .wrapping_add(seq.wrapping_mul(0xBF58_476D_1CE4_E5B9_94D0_49BB_1331_11EB));
    let x = (x ^ (x >> 64)).wrapping_mul(0x94D0_49BB_1331_11EB_BF58_476D_1CE4_E5B9);
    format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        (x >> 96) as u32,
        (x >> 80) as u16,
        (x >> 68) as u16 & 0xfff,
        (x >> 56) as u16 & 0xfff,
        (x as u64) & 0xffff_ffff_ffff
    )
}

/// Subscribes to action execution: UI progress, profiler action events, BEP `ActionExecuted`
/// and the spawn execution logs.
struct ActionObserver {
    ui: Arc<UiEventHandler>,
    reporter: std::sync::Weak<Reporter>,
    profiler: Arc<Profiler>,
    bep: bool,
    publish_all: bool,
    config_id: std::sync::Mutex<String>,
    execroot: std::sync::Mutex<String>,
    exec_log: Option<ExecutionLogWriter>,
    include_label: bool,
    /// Finished action spans for `action count` counters, `BuildMetrics`, and critical path.
    spans: std::sync::Mutex<Vec<ActionSpan>>,
    /// Output path -> index of the first span that produced it (updated together with `spans`).
    span_producers: std::sync::Mutex<std::collections::HashMap<String, usize>>,
}

impl ActionListener for ActionObserver {
    fn action_started(&self, a: &ActionInfo) {
        self.ui
            .action_started(&a.id, &a.progress_message, Some(&a.owner), &a.mnemonic);
        // Spawns report their own phases (`action_phase`); other actions run immediately.
        if !a.is_spawn {
            self.ui
                .action_phase(&a.id, zel_events::ui::ActionPhase::Running, "internal");
        }
    }

    fn action_phase(&self, id: &str, phase: zel_events::SpawnPhase, strategy: &str) {
        use zel_events::ui::ActionPhase;
        let phase = match phase {
            zel_events::SpawnPhase::CheckingCache => ActionPhase::Caching,
            zel_events::SpawnPhase::Scheduling => ActionPhase::Scheduling,
            zel_events::SpawnPhase::Running => ActionPhase::Running,
        };
        self.ui.action_phase(id, phase, strategy);
    }

    fn action_finished(&self, a: &ActionInfo, r: &ActionResultInfo) {
        self.ui.action_completed(&a.id);
        let Some(reporter) = self.reporter.upgrade() else {
            return;
        };
        let profiler = &self.profiler;
        let end_ns = profiler.now_ns();
        let dur_ns = r.wall_time_ms as i64 * 1_000_000;
        profiler.log_action(
            (end_ns - dur_ns).max(0),
            dur_ns,
            Some(&a.mnemonic),
            &a.progress_message,
            a.outputs.first().map(String::as_str),
            Some(&a.owner),
            None,
        );
        profiler.log_simple_task(
            end_ns,
            1_000,
            ProfilerTask::ACTION_COMPLETE,
            &a.progress_message,
        );
        let runner_name = if r.cache_hit {
            "disk cache hit".to_string()
        } else if let Some(rn) = &r.runner {
            rn.clone()
        } else if a.is_spawn {
            "local".to_string()
        } else {
            "internal".to_string()
        };
        {
            let mut spans = self.spans.lock().unwrap();
            let mut producers = self.span_producers.lock().unwrap();
            let index = spans.len();
            let mut deps = Vec::new();
            for (path, _) in &a.inputs {
                if let Some(&p) = producers.get(path.as_str()) {
                    if !deps.contains(&p) {
                        deps.push(p);
                    }
                }
            }
            for out in &a.outputs {
                producers.entry(out.clone()).or_insert(index);
            }
            spans.push(ActionSpan {
                start_ns: (end_ns - dur_ns).max(0),
                end_ns,
                start_millis: r.start_millis,
                end_millis: r.start_millis + r.wall_time_ms as i64,
                is_local_spawn: a.is_spawn && !r.cache_hit,
                cache_hit: r.cache_hit,
                mnemonic: a.mnemonic.clone(),
                runner: runner_name,
                description: a.progress_message.clone(),
                target_label: a.owner.clone(),
                deps,
                outputs: a.outputs.clone(),
            });
        }
        if self.bep && (!r.success || self.publish_all) {
            let cfg = self.config_id.lock().unwrap().clone();
            let po_path = if r.success {
                let er = self.execroot.lock().unwrap().clone();
                let rel = a
                    .outputs
                    .first()
                    .map(String::as_str)
                    .unwrap_or(a.id.as_str());
                if !er.is_empty() && !rel.is_empty() {
                    let candidate = format!("{er}/{rel}");
                    std::fs::metadata(&candidate)
                        .ok()
                        .filter(std::fs::Metadata::is_file)
                        .map(|_| candidate)
                } else {
                    None
                }
            } else {
                None
            };
            let fd = (!r.success).then(|| {
                FailureDetail::new(
                    r.error.clone().unwrap_or_else(|| {
                        format!("{} failed: (Exit {})", a.mnemonic, r.exit_code)
                    }),
                    Category::named("spawn", "NON_ZERO_EXIT").unwrap_or(Category::Submessage {
                        field_number: 123,
                        code: 1,
                    }),
                )
            });
            reporter.post_bep_node(BepBuilder::action_executed_with_primary_output_path(
                &a.id,
                po_path.as_deref(),
                &a.owner,
                &cfg,
                &a.mnemonic,
                r.success,
                r.exit_code,
                Some(&r.stdout),
                Some(&r.stderr),
                &a.argv,
                r.start_millis,
                r.start_millis + r.wall_time_ms as i64,
                fd.as_ref(),
            ));
        }
        // An action-cache hit runs no spawn, so it has no log entry.
        let ran_spawn = !(r.cache_hit && r.runner.is_none());
        if let (Some(log), Some((input, output)), true) = (&self.exec_log, &a.symlink, r.success) {
            if !r.cache_hit {
                log.log_symlink_action(input, output, &a.owner, &a.mnemonic);
            }
        }
        if let (Some(log), true) = (&self.exec_log, a.is_spawn && ran_spawn) {
            // Digests and symlink targets come from the files as they are on disk now (inputs
            // were materialized for the spawn, outputs were just produced).
            let execroot = self.execroot.lock().unwrap().clone();
            let digest_fn = zel_exec::digest::server_digest_function();
            let describe = |path: &str, is_tool: bool| -> SpawnFile {
                let mut f = SpawnFile {
                    path: path.to_string(),
                    is_tool,
                    ..Default::default()
                };
                if execroot.is_empty() {
                    return f;
                }
                let full = std::path::Path::new(&execroot).join(path);
                // An unresolved symlink is logged as the link itself, never as its target.
                if a.unresolved_symlinks.contains(path) {
                    if let Ok(t) = std::fs::read_link(&full) {
                        f.symlink_target = t.to_string_lossy().into_owned();
                    }
                    return f;
                }
                // Follow symlinks: execroot inputs are usually links to the real files, and
                // only a link that cannot be resolved is recorded by its target.
                match std::fs::metadata(&full) {
                    Ok(m) if m.is_file() => {
                        if let Ok(h) = digest_fn.hex_file(&full) {
                            f.hash = h;
                            f.size = m.len() as i64;
                        }
                    }
                    // A tree artifact or source directory: record every file in it.
                    Ok(m) if m.is_dir() => {
                        f.dir_files = walk_exec_log_dir(&full, &digest_fn);
                    }
                    Err(_) => {
                        if let Ok(t) = std::fs::read_link(&full) {
                            f.symlink_target = t.to_string_lossy().into_owned();
                        }
                    }
                    _ => {}
                }
                f
            };
            let files = |paths: &[(String, bool)]| -> Vec<SpawnFile> {
                paths
                    .iter()
                    .map(|(p, _)| describe(p, a.tool_inputs.contains(p)))
                    .collect()
            };
            let (remotable, cacheable, remote_cacheable) =
                zel_events::exec_log::execution_flags(&a.execution_info);
            let _ = self.include_label;
            let runfiles_trees = a
                .runfiles_trees
                .iter()
                .map(|t| {
                    let mut tree = RunfilesTreeRecord {
                        path: t.path.clone(),
                        workspace: t.workspace.clone(),
                        is_tool: true,
                        ..Default::default()
                    };
                    for (rel, target) in &t.entries {
                        if target.is_empty() {
                            tree.empty_files.push(rel.clone());
                        } else {
                            tree.files.push((rel.clone(), describe(target, false)));
                        }
                    }
                    tree
                })
                .collect();
            log.log(&SpawnRecord {
                runfiles_trees,
                platform: log.platform_for(&a.execution_info),
                args: a.argv.clone(),
                env: a.env.clone(),
                inputs: files(&a.inputs),
                listed_outputs: a.outputs.clone(),
                // The outputs that actually exist, whether or not the spawn succeeded.
                actual_outputs: a
                    .outputs
                    .iter()
                    .filter(|p| {
                        !execroot.is_empty()
                            && std::fs::symlink_metadata(std::path::Path::new(&execroot).join(p))
                                .is_ok()
                    })
                    .map(|p| describe(p, false))
                    .collect(),
                remotable,
                cacheable,
                remote_cacheable,
                timeout_millis: zel_events::exec_log::timeout_millis(&a.execution_info),
                mnemonic: a.mnemonic.clone(),
                target_label: a.owner.clone(),
                // The runner is the spawn runner's own name, which already distinguishes
                // `disk cache hit` from `remote cache hit`.
                runner: match (&r.runner, r.cache_hit) {
                    (Some(n), _) if !n.is_empty() => n.clone(),
                    _ => "local".into(),
                },
                cache_hit: r.cache_hit,
                status: if r.spawn_status.is_some() {
                    r.spawn_status
                } else if r.exit_code == 0 {
                    None
                } else {
                    Some(zel_util::spawn_status::SpawnFailureStatus::NonZeroExit)
                },
                exit_code: r.exit_code,
                total_time_ms: Some(r.wall_time_ms as i64),
                // Only a spawn that ran here and finished normally has a process wall time of its
                // own; a failed spawn's time covers the whole action, and test spawns (and the
                // XML generator that reuses their result) carry no start time.
                execution_wall_time_ms: (r.start_millis > 0
                    && !r.cache_hit
                    && r.spawn_status.is_none()
                    && r.exit_code == 0
                    && r.runner.as_deref().is_some_and(is_local_runner))
                .then_some(r.wall_time_ms as i64),
                start_millis: (r.start_millis > 0).then_some(r.start_millis),
                action_digest: r.spawn_digest.clone(),
                // Remote runners report their worker; local runners (`LocalSpawnRunner`, the
                // sandboxed runners) report this machine's short host name.
                executor_hostname: match &r.executor_hostname {
                    Some(h) => h.clone(),
                    None if !r.cache_hit && r.runner.as_deref().is_some_and(is_local_runner) => {
                        zel_exec::layout::hostname()
                    }
                    None => String::new(),
                },
            });
        }
    }
}

impl BuildObserver {
    pub(crate) fn new_with_fallback_invocation_id(
        parsed: Option<&ParsedCommandOptions>,
        command: &str,
        output_base: &str,
        workspace_dir: &str,
        working_dir: &str,
        fallback_invocation_id: Option<&str>,
        client_env: &std::collections::BTreeMap<String, String>,
    ) -> Self {
        let get = |n: &str| {
            parsed.and_then(|p| {
                let d = p.parsed_options.get(n)?;
                if !d.definition.allow_multiple {
                    match &d.value {
                        zel_options::OptionValue::Void => return None,
                        zel_options::OptionValue::String(s) => return Some(s.clone()),
                        _ => {}
                    }
                }

                d.raw_values.last().cloned()
            })
        };
        let get_all = |n: &str| parsed.map(|p| opt_all(p, n)).unwrap_or_default();
        let mut setup_errors = Vec::new();

        // Terminal UI.
        let ui_opts = match UiOptions::from_flags(&get, &get_all) {
            Ok(mut o) => {
                if o.attempt_to_print_relative_paths {
                    if !workspace_dir.is_empty() {
                        o.relative_path_roots.push(workspace_dir.to_string());
                    }
                    // Single-valued: only the effective (last) occurrence counts.
                    if let Some(p) = get("package_path") {
                        o.relative_path_roots.extend(
                            crate::loading::package_path_roots(
                                Some(&p),
                                &PathFragment::create(workspace_dir),
                            )
                            .iter()
                            .map(|r| r.path_string().to_string()),
                        );
                    }
                }
                o
            }
            Err(e) => {
                setup_errors.push(e.to_string());
                UiOptions::default()
            }
        };
        let out = Arc::new(BufferOutErr::default());
        crate::live::register(out.clone());
        let ui = Arc::new(UiEventHandler::new(out.clone(), ui_opts));
        crate::live::register_ui(ui.clone());
        let reporter = Arc::new(Reporter::new());
        reporter.add_handler(ui.clone());
        if let Some(pat) = get("output_filter") {
            match zel_events::OutputFilter::from_regex(&pat) {
                Ok(f) => reporter.set_output_filter(f),
                Err(e) => setup_errors.push(format!("--output_filter: {e}")),
            }
        }

        // Wait for any deferred background BES uploads from a previous invocation
        // (`BuildEventServiceModule.waitForPreviousInvocation`).
        let prev = bes::drain_previous_uploads_ext(false, bes::DEFAULT_PREVIOUS_UPLOAD_MAX_WAIT);
        if prev.warnings.is_empty() && prev.waited > std::time::Duration::from_millis(100) {
            let ms = prev.waited.as_millis();
            reporter.handle(Event::info(format!(
                "Waited for the background upload of the Build Event Protocol for {}.{:03} seconds.",
                ms / 1000,
                ms % 1000
            )));
        }
        for w in prev.warnings {
            reporter.handle(Event::warning(None, w));
        }

        // Build Event Protocol.
        let bep_opts = BepOptions::from_flags(&get, &get_all);
        let bep_enabled = bep_opts.any_enabled();
        let invocation_id = get("invocation_id")
            .filter(|s| !s.is_empty())
            .or_else(|| {
                fallback_invocation_id
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(uuid_like);
        let build_request_id = get("build_request_id")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(uuid_like);
        let build_metadata: Vec<(String, String)> = get_all("build_metadata")
            .into_iter()
            .filter_map(|entry| {
                let (k, v) = entry.split_once('=')?;
                if k.is_empty() {
                    return None;
                }
                Some((k.to_string(), v.to_string()))
            })
            .collect();
        let include_run_residue = parsed.is_some_and(|p| {
            zel_options::typed::BuildInvocationOptions::from_parsed(p).run_bep_event_include_residue
        });
        let workspace_path =
            (!workspace_dir.is_empty()).then(|| std::path::PathBuf::from(workspace_dir));
        let mut bes_t = None;
        let mut bes_streaming_msg = None;
        let mut artifact_uploader: Option<Arc<bes::ByteStreamBuildEventArtifactUploader>> = None;
        if bep_enabled {
            if let Some(p) = parsed {
                let uses_remote = opt_last(p, "remote_cache").is_some_and(|v| !v.is_empty())
                    || opt_last(p, "remote_executor").is_some_and(|v| !v.is_empty());
                if uses_remote {
                    if let Ok(mut ropts) =
                        zel_remote::options::RemoteOptions::from_source(&BepRemoteSource(p))
                    {
                        ropts.set_client_env(client_env.clone());
                        if ropts.build_request_id.is_none() {
                            ropts.build_request_id = Some(build_request_id.clone());
                        }
                        ropts.workspace = workspace_path.clone();
                        let target = ropts
                            .remote_cache
                            .as_deref()
                            .or(ropts.remote_executor.as_deref())
                            .unwrap_or("");
                        let authority = zel_remote::options::Endpoint::parse_cache(target)
                            .ok()
                            .map(|ep| match ep {
                                zel_remote::options::Endpoint::Tcp { host, port, .. }
                                | zel_remote::options::Endpoint::Http { host, port, .. } => {
                                    format!("{host}:{port}")
                                }
                                zel_remote::options::Endpoint::Unix(u) => u,
                            })
                            .unwrap_or_default();
                        let http_cache = ropts.build_http_cache().ok().flatten();
                        let reapi = if http_cache.is_none() {
                            ropts
                                .build_client(&invocation_id)
                                .ok()
                                .flatten()
                                .map(Arc::new)
                        } else {
                            None
                        };
                        if reapi.is_some() || http_cache.is_some() {
                            artifact_uploader =
                                Some(Arc::new(bes::ByteStreamBuildEventArtifactUploader::new(
                                    reapi,
                                    http_cache,
                                    ropts.digest_fn,
                                    ropts.build_event_upload_mode,
                                    &authority,
                                    &ropts.remote_instance_name,
                                    ropts.bytestream_uri_prefix.as_deref(),
                                )));
                        }
                    }
                }
            }
            match bes::transport_from_options_with_env_and_workspace(
                &bep_opts,
                &build_request_id,
                &invocation_id,
                command,
                client_env,
                workspace_path.as_deref(),
            ) {
                Ok(Some((t, cfg))) => {
                    if let Some(u) = &artifact_uploader {
                        t.set_artifact_uploader(u.clone());
                    }
                    if let Some(m) = cfg.streaming_message() {
                        reporter.handle(Event::info(m.clone()));
                        bes_streaming_msg = Some(m);
                    }
                    reporter.add_bep_transport(t.clone());
                    bes_t = Some(t);
                }
                Ok(None) => {}
                Err(e) => setup_errors.push(format!("--bes_backend: {e}")),
            }
        }
        reporter.set_invocation_id(&invocation_id);
        reporter.set_build_request_id(&build_request_id);

        // Profiler.
        let profile_flag = get("profile");
        let default_profile = profile_flag.is_none();
        let is_build_like = command == "query" || zel_options::command_analyzes(command);
        let profile_path = profiler::resolve_profile_path(
            profile_flag.as_deref(),
            get("generate_json_trace_profile").as_deref(),
            output_base,
            is_build_like,
        );
        // `Profiler.start`: the profile file is created up front; a missing directory is an error.
        let profile_path = match profile_path {
            Some((path, _gz))
                if std::path::Path::new(&path)
                    .parent()
                    .is_some_and(|d| !d.as_os_str().is_empty() && !d.exists()) =>
            {
                setup_errors.push(format!(
                    "Error while creating profile file: {path} (No such file or directory)"
                ));
                None
            }
            other => other,
        };
        let mut popts =
            match ProfilerOptions::from_flags(&get, &get_all, &invocation_id, output_base) {
                Ok(o) => o,
                Err(e) => {
                    setup_errors.push(e.to_string());
                    ProfilerOptions::new(&invocation_id, output_base)
                }
            };
        if let Some((_, gz)) = &profile_path {
            popts.compress = *gz;
        }
        let profiler = Arc::new(Profiler::with_options(popts));
        profiler.name_current_thread("grpc-command-0");
        profiler.log_simple_task(0, 0, ProfilerTask::PHASE, ProfilePhase::LAUNCH.description);
        profiler.log_simple_task(0, 0, ProfilerTask::PHASE, ProfilePhase::INIT.description);

        // Execution logs.
        let mut exec_opts = ExecLogOptions::from_flags(&get);
        exec_opts.default_exec_properties = get_all("remote_default_exec_properties")
            .iter()
            .filter_map(|v| v.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        // Digests are computed with the server's digest function, so label them with it.
        exec_opts.hash_function_name = zel_exec::digest::server_digest_function()
            .name()
            .to_string();
        // `ExecutionLogModule.beforeCommand`: at most one format may be requested.
        let exec_formats = [
            &exec_opts.json_file,
            &exec_opts.binary_file,
            &exec_opts.compact_file,
        ]
        .iter()
        .filter(|f| f.is_some())
        .count();
        if exec_formats > 1 {
            setup_errors.push(
                "Must specify at most one of --execution_log_binary_file, --execution_log_json_file and --execution_log_compact_file"
                    .to_string(),
            );
            exec_opts.json_file = None;
            exec_opts.binary_file = None;
            exec_opts.compact_file = None;
        }
        // Relative log paths are resolved against the client's working directory.
        let exec_base = if working_dir.is_empty() {
            workspace_dir
        } else {
            working_dir
        };
        for f in [
            &mut exec_opts.json_file,
            &mut exec_opts.binary_file,
            &mut exec_opts.compact_file,
        ] {
            if let Some(p) = f.as_mut() {
                // Bazel does no `~` expansion here: relative paths are plain client-cwd paths.
                // `SpawnLogModule.getAbsolutePath`: `%workspace%` is the workspace root.
                let raw = if workspace_dir.is_empty() {
                    p.clone()
                } else {
                    p.replace("%workspace%", workspace_dir)
                };
                *p = std::path::Path::new(exec_base)
                    .join(raw)
                    .to_string_lossy()
                    .into_owned();
            }
        }
        let exec_log_compact_file = exec_opts.compact_file.clone();
        let exec_log = if exec_opts.enabled() {
            match ExecutionLogWriter::open(exec_opts, &invocation_id) {
                Ok(w) => Some(w),
                Err(e) => {
                    setup_errors.push(e);
                    None
                }
            }
        } else {
            None
        };
        let actions = Arc::new(ActionObserver {
            ui: ui.clone(),
            reporter: Arc::downgrade(&reporter),
            profiler: profiler.clone(),
            bep: bep_enabled,
            publish_all: bep_opts.publish_all_actions,
            config_id: std::sync::Mutex::new("none".to_string()),
            execroot: std::sync::Mutex::new(String::new()),
            exec_log,
            include_label: false,
            spans: Default::default(),
            span_producers: Default::default(),
        });
        reporter.add_action_listener(actions.clone());

        let started = crate::command_start_instant();
        let cpu_at_start = crate::sys::cpu_seconds();
        let parse_bool =
            |n: &str, d: bool| match get(n).map(|s| s.trim().to_ascii_lowercase()).as_deref() {
                Some("0") | Some("false") | Some("f") | Some("no") | Some("n") => false,
                Some("1") | Some("true") | Some("t") | Some("yes") | Some("y") => true,
                Some(_) => d,
                None => d,
            };
        let resource_options = ResourceSamplingOptions {
            load_average: parse_bool("experimental_collect_load_average_in_profiler", true),
            network: parse_bool("experimental_collect_system_network_usage", true),
            workers: parse_bool("experimental_collect_worker_data_in_profiler", true),
            resource_estimation: parse_bool("experimental_collect_resource_estimation", false),
            pressure: parse_bool("experimental_collect_pressure_stall_indicators", false),
            skyframe_counts: parse_bool("experimental_collect_skyframe_counts_in_profiler", false),
        };
        let sampler = profile_path
            .as_ref()
            .map(|_| ResourceSampler::start(started, resource_options));
        let perform_build = parse_bool("build", true);
        let record_all_mnemonics =
            parse_bool("experimental_record_metrics_for_all_mnemonics", false);
        let critical_path_profiling =
            parse_bool("experimental_enable_critical_path_profiling", true);
        let stats_summary = parse_bool("experimental_stats_summary", false);
        // `WorkspaceRuleModule.beforeCommand`: the log of repository / extension operations is
        // created up front, relative to the client's working directory.
        {
            let log_path = get("experimental_workspace_rules_log_file").filter(|p| !p.is_empty());
            let opened = match log_path {
                Some(p) => {
                    let base = if working_dir.is_empty() {
                        workspace_dir
                    } else {
                        working_dir
                    };
                    // `PathFragmentConverter` already expanded a leading `~` with the client's home.
                    let full = std::path::Path::new(base).join(p);
                    zel_bzlmod::workspace_log::set_log_file(Some(&full)).map_err(|e| e.to_string())
                }
                None => zel_bzlmod::workspace_log::set_log_file(None).map_err(|e| e.to_string()),
            };
            if let Err(e) = opened {
                setup_errors.push(e);
            }
        }
        // `ExecutionGraphModule` (build only): the log is written to the output base unless
        // `--experimental_execution_graph_log_path` names another file.
        let execution_graph = if command == "build" {
            let path = get("experimental_execution_graph_log_path").unwrap_or_default();
            if parse_bool("experimental_enable_execution_graph_log", false) {
                let path = if path.trim().is_empty() {
                    "execution_graph_dump.proto.zst".to_string()
                } else {
                    path
                };
                let deps = match get("experimental_execution_graph_log_dep_type")
                    .map(|v| v.to_ascii_lowercase())
                    .as_deref()
                {
                    Some("all") => ExecutionGraphDeps::All,
                    Some("runfiles") => ExecutionGraphDeps::Runfiles,
                    _ => ExecutionGraphDeps::None,
                };
                Some((
                    std::path::Path::new(output_base)
                        .join(path)
                        .to_string_lossy()
                        .into_owned(),
                    deps,
                ))
            } else {
                if !path.trim().is_empty() {
                    setup_errors.push("experimental_execution_graph_log_path cannot be set when experimental_enable_execution_graph_log is false".to_string());
                }
                None
            }
        } else {
            None
        };
        ui.set_new_stats_summary(stats_summary);
        let progress_report_interval = get("progress_report_interval")
            .and_then(|v| v.trim().parse::<i32>().ok())
            .unwrap_or(0)
            .clamp(0, 3600);
        // `PackageMetricsModule.beforeCommand`: always record (for the INFO log lines).
        let publish_package_metrics =
            parse_bool("experimental_publish_package_metrics_in_bep", false);
        let package_metrics = {
            let top_n = get("log_top_n_packages")
                .and_then(|v| v.trim().parse::<i64>().ok())
                .unwrap_or(10);
            let recorder = Arc::new(std::sync::Mutex::new(
                crate::package_metrics::PackageMetricsRecorder::new(
                    parse_bool("record_metrics_for_all_packages", false),
                    top_n,
                ),
            ));
            crate::package_metrics::install_listener(&recorder);
            recorder
        };
        let record_skyframe_metrics = parse_bool("experimental_record_skyframe_metrics", false);
        let memory_profile = get("memory_profile").is_some_and(|s| !s.is_empty());
        // `ActionCache.resetStatistics`: counters only describe this command.
        zel_exec::action_cache::reset_statistics();

        Self {
            reporter,
            profiler,
            actions,
            ui,
            out,
            profile_path,
            sampler,
            resource_options,
            skyframe_executor: std::sync::Mutex::new(None),
            default_profile,
            output_base: output_base.to_string(),
            invocation_id,
            build_request_id,
            include_run_residue,
            bes: bes_t,
            bes_streaming_msg,
            artifact_uploader,
            setup_errors: std::sync::Mutex::new(setup_errors),
            started,
            start_time_millis: zel_events::now_millis(),
            cpu_at_start,
            command: command.to_string(),
            perform_build,
            exec_log_compact_file,
            embed_label: get("embed_label").unwrap_or_default(),
            tool_tag: get("tool_tag").unwrap_or_default(),
            // `BazelWorkspaceStatusModule.getCurrentTimeMillis`: an unparsable value falls back to
            // the current time.
            source_date_epoch: client_env
                .get("SOURCE_DATE_EPOCH")
                .and_then(|v| v.trim().parse::<i64>().ok()),
            record_all_mnemonics,
            record_skyframe_metrics,
            package_metrics,
            publish_package_metrics,
            network: std::sync::Mutex::new(
                bep_enabled
                    .then(crate::network_metrics::NetworkUsage::start)
                    .flatten(),
            ),
            worker_counters_at_start: {
                // A snapshot left by an earlier command that built no metrics is stale.
                let _ = crate::exec_phase::take_worker_snapshot(output_base);
                zel_sandbox::worker::worker_pool_counters()
            },
            progress_report_interval,
            watchdog: std::sync::Mutex::new(None),
            critical_path_profiling,
            stats_summary,
            execution_graph,
            pending_elapsed: Default::default(),
            memory_profile,
            namer: std::sync::Mutex::new(bep::ArtifactGroupNamer::new()),
            workspace_dir: std::sync::Mutex::new(workspace_dir.to_string()),
            stats: Default::default(),
            late_nodes: Default::default(),
            tool_logs: Default::default(),
            patterns: Default::default(),
            working_dir: Default::default(),
            build_started: Default::default(),
            exec_request_posted: Default::default(),
            initial_args: Default::default(),
            startup_options: Default::default(),
            invocation_policy: Default::default(),
            initial_workspace_dir: Default::default(),
            initial_working_dir: Default::default(),
            initial_server_pid: Default::default(),
            analysis_complete: Default::default(),
            bep_enabled,
            bep_opts,
            build_metadata,
            convenience_symlinks_bep_event: parsed
                .and_then(|p| p.get_bool("experimental_convenience_symlinks_bep_event"))
                .unwrap_or(true),
            convenience_symlinks: Default::default(),
        }
    }

    pub(crate) fn set_skyframe_executor(&self, executor: Arc<zel_skyframe::SkyframeExecutor>) {
        // Each command reports only its own evaluation counts.
        executor.evaluator.reset_run_stats();
        if self.profile_path.is_some() {
            executor.set_profiler(Some(self.profiler.clone()));
            if let Some(sampler) = &self.sampler {
                sampler.set_skyframe_executor(executor.clone());
            }
        }
        if self.profile_path.is_some() || self.record_skyframe_metrics {
            *self.skyframe_executor.lock().unwrap() = Some(executor);
        }
    }

    /// `RunCommand` posts an `ExecRequestEvent` after the build; `BuildFinished` announces it
    /// (unless `--script_path` is set), so it must be posted before `finish`.
    pub(crate) fn post_exec_request(&self, node: zel_events::bep::BuildEventNode) {
        if !self.bep_enabled {
            return;
        }
        self.exec_request_posted
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.reporter.post_bep_node(node);
    }

    /// Registers a file to be published in the `BuildToolLogs` event.
    pub(crate) fn add_tool_log(&self, name: &str, path: &str) {
        self.tool_logs
            .lock()
            .unwrap()
            .push((name.to_string(), path.to_string()));
    }

    pub(crate) fn invocation_id(&self) -> &str {
        &self.invocation_id
    }

    #[allow(dead_code)]
    pub(crate) fn build_request_id(&self) -> &str {
        &self.build_request_id
    }

    pub(crate) fn set_convenience_symlinks(&self, links: Vec<(String, String, bool)>) {
        *self.convenience_symlinks.lock().unwrap() = links;
    }

    /// Errors found while configuring observability (bad flag values, unopenable files).
    pub(crate) fn take_setup_errors(&self) -> Vec<String> {
        std::mem::take(&mut *self.setup_errors.lock().unwrap())
    }

    #[allow(dead_code)]
    pub(crate) fn ui(&self) -> &Arc<UiEventHandler> {
        &self.ui
    }

    /// Records command-line and workspace metadata up front so `finish` can still emit
    /// `BuildStarted`, `BuildMetadata`, `UnstructuredCommandLine`, `OptionsParsed`, and
    /// `StructuredCommandLine` when a command aborts before `begin_build`.
    pub(crate) fn set_initial_invocation_context(
        &self,
        args: &[String],
        workspace: &str,
        working_dir: &str,
        server_pid: u32,
    ) {
        *self.initial_args.lock().unwrap() = args.to_vec();
        *self.initial_workspace_dir.lock().unwrap() = workspace.to_string();
        *self.initial_working_dir.lock().unwrap() = working_dir.to_string();
        self.initial_server_pid
            .store(server_pid, std::sync::atomic::Ordering::SeqCst);
        *self.workspace_dir.lock().unwrap() = workspace.to_string();
        *self.working_dir.lock().unwrap() = Some(if !working_dir.is_empty() {
            working_dir.to_string()
        } else {
            workspace.to_string()
        });
    }

    fn ensure_build_started(&self) {
        if !self.bep_enabled || self.build_started.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let args = self.initial_args.lock().unwrap().clone();
        let workspace = self.initial_workspace_dir.lock().unwrap().clone();
        let working_dir = self.initial_working_dir.lock().unwrap().clone();
        let server_pid = self
            .initial_server_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let parsed = ParsedCommandOptions::parse_for_command_best_effort(&self.command, &args);
        self.begin_build(
            &[],
            &args,
            &workspace,
            &working_dir,
            server_pid,
            &args,
            &parsed,
        );
    }

    pub(crate) fn set_invocation_policy(&self, policy: &str) {
        *self.invocation_policy.lock().unwrap() = policy.to_string();
    }

    pub(crate) fn set_startup_options(&self, startup: &[String]) {
        *self.startup_options.lock().unwrap() = startup.to_vec();
    }

    /// Records the execroot before analysis completes (overlapped execution reports actions earlier).
    pub(crate) fn set_execroot(&self, execroot: &str) {
        *self.actions.execroot.lock().unwrap() = execroot.to_string();
    }

    /// Posts `BuildStarted` with the standard announced children and the command line events.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_build(
        &self,
        patterns: &[String],
        args: &[String],
        workspace: &str,
        working_dir: &str,
        server_pid: u32,
        explicit_options: &[String],
        parsed: &ParsedCommandOptions,
    ) {
        *self.workspace_dir.lock().unwrap() = workspace.to_string();
        if !self.bep_enabled {
            return;
        }
        if self
            .build_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        *self.working_dir.lock().unwrap() = Some(if !working_dir.is_empty() {
            working_dir.to_string()
        } else {
            workspace.to_string()
        });
        let r = &self.reporter;
        let host = std::env::var("HOSTNAME").unwrap_or_default();
        let user = std::env::var("USER").unwrap_or_default();
        let mut children = BepBuilder::started_children(patterns);
        if !self.convenience_symlinks_bep_event {
            let sym_id = ids::convenience_symlinks_identified();
            children.retain(|c| c != &sym_id);
        }
        r.post_bep_node(BepBuilder::build_started(
            &r.invocation_id(),
            self.start_time_millis,
            zel_events::BUILD_TOOL_VERSION,
            &options_description(parsed),
            &self.command,
            working_dir,
            workspace,
            server_pid as i64,
            &host,
            &user,
            children,
        ));
        r.post_bep_node(BepBuilder::build_metadata(&self.build_metadata));
        let dash_pos = args.iter().position(|a| a == "--");
        let before_dash = match dash_pos {
            Some(i) => &args[..i],
            None => args,
        };
        let after_dash = match dash_pos {
            Some(i) => &args[i + 1..],
            None => &[],
        };
        let mut full = vec![self.command.clone()];
        let mut residue: Vec<String> = before_dash
            .iter()
            .filter(|a| !a.starts_with('-'))
            .cloned()
            .chain(after_dash.iter().cloned())
            .collect();
        if self.command == "run" && !self.include_run_residue && residue.len() > 1 {
            residue = vec![residue[0].clone(), "REDACTED".to_string()];
            if let Some(i) = dash_pos {
                full.extend(args[..i].iter().cloned());
                full.push("--".to_string());
                full.push("REDACTED".to_string());
            } else {
                let mut seen_target = false;
                let mut added_redacted = false;
                for a in args {
                    if !a.starts_with('-') {
                        if !seen_target {
                            seen_target = true;
                            full.push(a.clone());
                        } else if !added_redacted {
                            added_redacted = true;
                            full.push("REDACTED".to_string());
                        }
                    } else if !seen_target {
                        full.push(a.clone());
                    }
                }
            }
        } else {
            full.extend(args.iter().cloned());
        }
        r.post_bep_node(BepBuilder::unstructured_command_line(&full));
        let exp_before_dash = match explicit_options.iter().position(|a| a == "--") {
            Some(i) => &explicit_options[..i],
            None => explicit_options,
        };
        let opts: Vec<(String, String)> = exp_before_dash
            .iter()
            .filter_map(|o| o.strip_prefix("--"))
            .map(|o| match o.split_once('=') {
                Some((k, v)) => (k.to_string(), v.to_string()),
                None => (o.to_string(), String::new()),
            })
            .collect();
        // `GotOptionsEvent`: every parsed option, and the ones the user wrote on the command line.
        let startup = startup_option_args(&self.startup_options.lock().unwrap());
        r.post_bep_node(BepBuilder::options_parsed(
            &startup,
            &startup,
            &parsed_option_args(parsed, false, false),
            &parsed_option_args(parsed, false, true),
            &self.tool_tag,
            invocation_policy_msg(&self.invocation_policy.lock().unwrap()),
        ));
        let structured = |label: &str| {
            BepBuilder::structured_command_line(
                label,
                "bazel",
                &self.command,
                if label == "tool" { &[] } else { &residue },
                &[],
                if label == "tool" { &[] } else { &opts },
            )
        };
        r.post_bep_node(structured("original"));
        r.post_bep_node(structured("tool"));
        *self.patterns.lock().unwrap() = patterns.to_vec();
        let mut late = self.late_nodes.lock().unwrap();
        late.clear();
        late.push_back(structured("canonical"));
        // `BazelWorkspaceStatusAction`: the sorted union of the stable and volatile maps.
        let stamp_secs = self
            .source_date_epoch
            .unwrap_or_else(|| zel_events::now_millis() / 1000);
        late.push_back(BepBuilder::workspace_status(&[
            ("BUILD_EMBED_LABEL".to_string(), self.embed_label.clone()),
            ("BUILD_HOST".to_string(), host),
            ("BUILD_TIMESTAMP".to_string(), stamp_secs.to_string()),
            ("BUILD_USER".to_string(), user),
            (
                "FORMATTED_DATE".to_string(),
                zel_analysis::format_utc_build_date(stamp_secs),
            ),
        ]));
    }

    fn post_late(&self) {
        let n = self.late_nodes.lock().unwrap().pop_front();
        if let Some(n) = n {
            self.reporter.post_bep_node(n);
        }
    }

    /// Posts the pattern expansion, configuration and `TargetConfigured` events.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn analysis_done(
        &self,
        patterns: &[String],
        configured: &[ConfiguredTarget],
        roots: &HashSet<String>,
        cpu: &str,
        mode: &str,
        execroot: &str,
        targets: &[zel_packages::Target],
    ) {
        // The progress bar is only drawn while `UiEventHandler::build_started` is in effect, which
        // needs a live output sink; command output is still buffered by the daemon, so only the
        // tracker state is maintained here (see AGENT_NOTES.md).
        self.analysis_complete
            .store(true, std::sync::atomic::Ordering::SeqCst);
        CUMULATIVE_ANALYSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.perform_build {
            CUMULATIVE_BUILDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.ui.analysis_complete_silent();
        if self.bep_enabled && !self.perform_build {
            // `BuildEventStreamer.noExecution(NoExecutionEvent)`.
            self.reporter
                .bep_streamer()
                .add_abort_reason("NO_BUILD", "");
        }
        self.ui.execution_phase_started();
        if self.perform_build {
            // `SkyframeBuilder`: the watchdog lives for the duration of the execution phase.
            let mut w = self.watchdog.lock().unwrap();
            if w.is_none() {
                *w = Some(InactivityWatchdog::start(
                    self.ui.clone(),
                    self.reporter.clone(),
                    self.progress_report_interval,
                ));
            }
        }
        let total_actions: u64 = configured.iter().map(|c| c.actions.len() as u64).sum();
        self.ui.set_total_actions(total_actions);
        {
            let mut st = self.stats.lock().unwrap();
            let mut pkgs = HashSet::new();
            let mut srcs = HashSet::new();
            let mut outs = HashSet::new();
            let mut top_arts = 0usize;
            let mut top_paths = Vec::new();
            let mut seen_segments = std::collections::HashSet::new();
            let mut no_aspect_targets = 0i64;
            let mut no_aspect_actions = 0i64;
            for ct in configured {
                pkgs.insert(ct.label.package_identifier().clone());
                if let Some(aspect) = &ct.aspect_name {
                    let entry = st.aspects.entry(aspect.clone()).or_insert((0, 0));
                    entry.0 += 1;
                    entry.1 += ct.actions.len() as u64;
                } else {
                    no_aspect_targets += 1;
                    no_aspect_actions += ct.actions.len() as i64;
                    let entry = st
                        .rule_classes
                        .entry(ct.rule_class.clone())
                        .or_insert((0, 0));
                    entry.0 += 1;
                    entry.1 += ct.actions.len() as u64;
                }
                for act in &ct.actions {
                    *st.created_by_mnemonic
                        .entry(act.mnemonic().to_string())
                        .or_insert(0) += 1;
                    act.visit_inputs_shared(&mut seen_segments, |inp| {
                        if inp.is_source {
                            srcs.insert(inp.exec_path.path_string().to_string());
                        }
                    });
                    for out in act.outputs() {
                        outs.insert(out.exec_path.path_string().to_string());
                    }
                }
                if roots.contains(&ct.label.canonical_form()) {
                    for a in ct
                        .default_info
                        .files
                        .iter()
                        .chain(ct.default_info.executable.iter())
                        .filter(|a| !a.is_source)
                    {
                        top_arts += 1;
                        top_paths.push(a.exec_path.path_string().to_string());
                    }
                }
            }
            st.packages_loaded = pkgs.len() as i64;
            st.targets_configured = configured.len() as i64;
            st.targets_configured_no_aspects = no_aspect_targets;
            st.actions_created = total_actions as i64;
            st.actions_created_no_aspects = no_aspect_actions;
            st.source_artifacts = srcs.len();
            st.source_paths = srcs.into_iter().collect();
            st.top_level_paths = top_paths;
            st.output_artifacts = outs.len();
            st.top_level_artifacts = top_arts;
            st.analysis_done_ns = self.profiler.now_ns();
        }
        if !self.bep_enabled {
            return;
        }
        let cfg_id = bep_config_id(&self.command, cpu, mode);
        self.reporter.set_default_config_id(&cfg_id);
        *self.actions.config_id.lock().unwrap() = cfg_id.clone();
        *self.actions.execroot.lock().unwrap() = execroot.to_string();
        let root_labels: Vec<String> = configured
            .iter()
            .map(|c| c.label.canonical_form())
            .filter(|l| roots.contains(l))
            .collect();
        let mut node = BepBuilder::pattern_expanded(patterns, &root_labels);
        // Children of the pattern event are the configured targets.
        node.children = root_labels
            .iter()
            .map(|l| ids::target_configured(l))
            .collect();
        self.reporter.post_bep_node(node);
        // `WorkspaceConfigEvent`, then the canonical command line (both announced elsewhere, so
        // Bazel's streamer chains them in through progress events).
        self.reporter
            .post_bep_node(BepBuilder::workspace_config(execroot));
        self.post_late();
        let cfg_msg = |id: &str| {
            BepBuilder::configuration(
                id,
                &format!("{cpu}-{mode}"),
                cpu,
                cpu,
                &[
                    ("COMPILATION_MODE".to_string(), mode.to_string()),
                    ("TARGET_CPU".to_string(), cpu.to_string()),
                    ("BINDIR".to_string(), format!("bazel-out/{cpu}-{mode}/bin")),
                    ("GENDIR".to_string(), format!("bazel-out/{cpu}-{mode}/bin")),
                ],
                false,
            )
        };
        // Bazel reports the untrimmed top-level configuration first, the workspace status, then
        // the (trimmed) configuration the targets were built in.
        let untrimmed = untrimmed_config_id(cpu, mode);
        self.reporter.post_bep_node(cfg_msg(&untrimmed));
        self.post_late();
        if untrimmed != cfg_id {
            self.reporter.post_bep_node(cfg_msg(&cfg_id));
        }
        for ct in configured {
            let l = ct.label.canonical_form();
            if !roots.contains(&l) {
                continue;
            }
            // `TargetConfiguredEvent.asStreamProto`: the target kind, the raw `tags` attribute and,
            // for test rules, the declared size.
            let target = targets.iter().find(|t| t.label() == &ct.label);
            let kind = target
                .map(zel_packages::Target::target_kind)
                .unwrap_or_else(|| format!("{} rule", ct.rule_class));
            let mut tags: Vec<String> = Vec::new();
            let mut test_size: Option<&'static str> = None;
            if let Some(zel_packages::Target::Rule(r)) = target {
                if let Some(zel_packages::attr::AttrValue::StrList(l)) = r.attr_or_default("tags") {
                    tags = l;
                }
                // `TargetUtils.isTestRule`; analysis clears `is_test` on roots excluded by filters.
                if ct.is_test || r.rule_class.ends_with("_test") {
                    // `TestSize.getTestSize`: an unset (empty) or unknown size is `UNKNOWN`.
                    let size = match r.attr_or_default("size") {
                        Some(zel_packages::attr::AttrValue::Str(s)) => s,
                        _ => String::new(),
                    };
                    test_size = Some(match size.as_str() {
                        "small" => "SMALL",
                        "medium" => "MEDIUM",
                        "large" => "LARGE",
                        "enormous" => "ENORMOUS",
                        _ => "UNKNOWN",
                    });
                }
            }
            let n = BepBuilder::target_configured(
                &l,
                &cfg_id,
                &kind,
                &tags,
                test_size,
                self.perform_build,
            );
            self.reporter.post_bep_node(n);
            // `AspectConfiguredEvent`: one per top-level aspect applied to the target, announcing
            // the aspect's own completion event.
            for aspect in &ct.top_level_aspects {
                self.reporter.post_bep_node(BepBuilder::aspect_configured(
                    &l,
                    &aspect.name,
                    &cfg_id,
                    self.perform_build,
                ));
            }
        }
    }

    /// `TargetCompleteEvent.toOutputGroupProtos`: the output groups' files as named file sets
    /// and/or inline files, depending on `--build_event_publish_all_actions`-style file modes.
    #[allow(clippy::too_many_arguments)]
    fn bep_output_groups(
        &self,
        all: Vec<(String, Vec<&zel_analysis::Artifact>)>,
        nested: &std::collections::BTreeMap<String, std::sync::Arc<zel_analysis::NestedArtifacts>>,
        execroot: &str,
        max_named_set_entries: Option<usize>,
        directory_outputs: &mut Vec<zel_proto::dynamic::Msg>,
        seen_dir: &mut HashSet<String>,
        important: &mut (Vec<zel_proto::dynamic::Msg>, HashSet<String>),
    ) -> Vec<bep::BepOutputGroup> {
        let mut groups: Vec<bep::BepOutputGroup> = Vec::new();
        for (name, files) in all {
            let mut seen = HashSet::new();
            let dedup_files: Vec<_> = files
                .into_iter()
                .filter(|a| seen.insert(a.exec_path.path_string().to_string()))
                .collect();
            if dedup_files.is_empty() {
                continue;
            }
            let msgs: Vec<_> = dedup_files
                .iter()
                .map(|a| {
                    if a.is_tree_artifact {
                        let p = a.exec_path.path_string().to_string();
                        if seen_dir.insert(p) {
                            directory_outputs.push(artifact_file_msg(execroot, a));
                        }
                    }
                    artifact_file_msg(execroot, a)
                })
                .collect();
            // `getLegacyFilteredImportantArtifacts`: files of the important (non-hidden) groups,
            // minus sources; directories are reported through `directory_output` instead.
            if !name.starts_with('_') {
                // The same artifact in several groups is reported once.
                for (a, m) in dedup_files.iter().zip(&msgs) {
                    if !a.is_source
                        && !a.is_tree_artifact
                        && important.1.insert(a.exec_path.path_string().to_string())
                    {
                        important.0.push(m.clone());
                    }
                }
            }
            let group_mode = self.bep_opts.output_group_mode(&name);
            let mut file_sets = Vec::new();
            let mut inline_files = Vec::new();
            if matches!(
                group_mode,
                bep::OutputGroupMode::NamedSetOfFilesOnly | bep::OutputGroupMode::Both
            ) {
                // The group's own depset graph is named by identity, so shared sub-sets are
                // reported once.
                let group_paths: HashSet<&str> = dedup_files
                    .iter()
                    .map(|a| a.exec_path.path_string())
                    .collect();
                let tree = nested
                    .get(&name)
                    .and_then(|n| nested_file_msgs(execroot, n, &group_paths));
                let (set_id, nodes) = match tree {
                    Some(t) => self
                        .namer
                        .lock()
                        .unwrap()
                        .maybe_deposit_nested(&t, max_named_set_entries),
                    None => self
                        .namer
                        .lock()
                        .unwrap()
                        .maybe_deposit(msgs.clone(), max_named_set_entries),
                };
                for n in nodes {
                    self.reporter.post_bep_node(n);
                }
                file_sets.push(set_id);
            }
            if matches!(
                group_mode,
                bep::OutputGroupMode::InlineOnly | bep::OutputGroupMode::Both
            ) {
                inline_files = msgs;
            }
            groups.push(bep::BepOutputGroup {
                name,
                file_sets,
                inline_files,
                incomplete: false,
            });
        }
        groups
    }

    /// Posts `TargetComplete` (with output groups and named file sets) for requested roots.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn targets_completed(
        &self,
        configured: &[ConfiguredTarget],
        failed: &HashSet<String>,
        roots: &HashSet<String>,
        execroot: &str,
        cpu: &str,
        mode: &str,
        max_named_set_entries: Option<usize>,
        test_units: &std::collections::HashMap<String, (i32, i32)>,
        aspects: &std::collections::HashMap<String, Vec<crate::result_printer::BepAspect>>,
    ) {
        if !self.bep_enabled || !self.perform_build {
            return;
        }
        let cfg_id = bep_config_id(&self.command, cpu, mode);
        for ct in configured {
            let l = ct.label.canonical_form();
            if !roots.contains(&l) {
                continue;
            }
            let success = !failed.contains(&l);
            let mut groups: Vec<bep::BepOutputGroup> = Vec::new();
            let mut directory_outputs: Vec<zel_proto::dynamic::Msg> = Vec::new();
            let mut important: (Vec<zel_proto::dynamic::Msg>, HashSet<String>) =
                (Vec::new(), HashSet::new());
            let mut seen_dir = HashSet::new();
            if success {
                let mut all: Vec<(String, Vec<_>)> = vec![(
                    "default".to_string(),
                    ct.default_info
                        .files
                        .iter()
                        .chain(ct.default_info.executable.iter())
                        .collect(),
                )];
                // The artifacts top-level aspects merged into the target's output groups are
                // reported by the aspects' own `TargetComplete` events.
                for name in ct.output_groups.groups.keys() {
                    if name == "default" {
                        continue;
                    }
                    all.push((
                        name.clone(),
                        crate::result_printer::target_group_files(ct, name),
                    ));
                }
                groups = self.bep_output_groups(
                    all,
                    &ct.output_groups.nested,
                    execroot,
                    max_named_set_entries,
                    &mut directory_outputs,
                    &mut seen_dir,
                    &mut important,
                );
            }
            let tags: Vec<String> = Vec::new();
            let mut node = BepBuilder::target_completed_with_groups(
                &l,
                &cfg_id,
                None,
                success,
                &groups,
                &directory_outputs,
                &tags,
                None,
            );
            if self.bep_opts.legacy_important_outputs {
                node = BepBuilder::with_important_outputs(node, important.0);
            }
            // Named sets are chained in through progress events rather than announced here.
            node.children = Vec::new();
            if !success {
                // The failed action of the target is announced by its `TargetComplete`.
                if let Some(a) = ct
                    .default_info
                    .files
                    .iter()
                    .chain(ct.default_info.executable.iter())
                    .find(|a| !a.is_source)
                {
                    node.children.push(ids::action_completed(
                        a.exec_path.path_string(),
                        &l,
                        &cfg_id,
                    ));
                }
            }
            if success {
                if let Some((runs, shards)) = test_units.get(&l) {
                    for run in 0..*runs {
                        for shard in 0..*shards {
                            node.children
                                .push(ids::test_result(&l, &cfg_id, run, shard, 1));
                        }
                    }
                    node.children.push(ids::test_summary(&l, &cfg_id));
                }
            }
            self.reporter.post_bep_node(node);
            // `AspectCompleteEvent`: the top-level aspects' own completion, with only the output
            // groups the aspects contributed. A failed aspect reports no files.
            for aspect in aspects.get(&l).into_iter().flatten() {
                let mut groups = Vec::new();
                if aspect.success {
                    let all: Vec<(String, Vec<&zel_analysis::Artifact>)> = aspect
                        .groups
                        .iter()
                        .map(|(name, files)| (name.clone(), files.iter().collect()))
                        .collect();
                    groups = self.bep_output_groups(
                        all,
                        &Default::default(),
                        execroot,
                        max_named_set_entries,
                        &mut Vec::new(),
                        &mut HashSet::new(),
                        &mut (Vec::new(), HashSet::new()),
                    );
                }
                self.reporter
                    .post_bep_node(BepBuilder::target_completed_with_groups(
                        &l,
                        &cfg_id,
                        Some(&aspect.name),
                        aspect.success,
                        &groups,
                        &[],
                        &[],
                        None,
                    ));
            }
            // `TargetSummaryPublisher`: tests publish theirs once the `TestSummary` is known; the
            // overall build success also requires every top-level aspect to succeed.
            if self.reporter.publish_target_summaries()
                && (!success || !test_units.contains_key(&l))
            {
                let aspects_ok = aspects.get(&l).into_iter().flatten().all(|a| a.success);
                self.reporter.post_bep_node(BepBuilder::target_summary(
                    &l,
                    &cfg_id,
                    success && aspects_ok,
                    false,
                    None,
                ));
            }
        }
    }

    pub(crate) fn mark_phase(&self, phase: ProfilePhase) {
        self.profiler.mark_phase(phase);
    }

    /// `BuildSummaryStatsModule`: without critical path profiling the `Elapsed time` line has no
    /// `Critical Path` item.
    fn without_critical_path(&self, text: &str) -> String {
        let text = if self.stats_summary {
            self.stats_summary_text(text)
        } else {
            text.to_string()
        };
        if self.critical_path_profiling {
            return text;
        }
        strip_critical_path_item(&text)
    }

    /// `BuildSummaryStatsModule` with `--experimental_stats_summary`: the `Elapsed time` line
    /// moves behind the process summary, which is followed by the total action wall time, the
    /// execution critical path and the preparation/execution split; `Build completed` no longer
    /// lists the action count.
    fn stats_summary_text(&self, text: &str) -> String {
        let mut out = String::new();
        let mut pending = self.pending_elapsed.lock().unwrap();
        let mut elapsed_secs: Option<f64> = pending.take();
        for line in text.split_inclusive('\n') {
            let body = line.strip_suffix('\n').unwrap_or(line);
            if let Some(rest) = body.strip_prefix("INFO: Elapsed time: ") {
                elapsed_secs = rest.split(['s', ',']).next().and_then(|n| n.parse().ok());
                continue;
            }
            if let Some(rest) = body.strip_prefix("INFO: Build completed") {
                if let Some(i) = rest.rfind(", ") {
                    let tail = &rest[i + 2..];
                    if tail.ends_with(" total action") || tail.ends_with(" total actions") {
                        let _ = write!(
                            out,
                            "INFO: Build completed{}{}",
                            &rest[..i],
                            &line[body.len()..]
                        );
                        continue;
                    }
                }
            }
            out.push_str(line);
            if is_process_summary(body) {
                if let Some(secs) = elapsed_secs.take() {
                    for l in self.stats_summary_lines(secs) {
                        out.push_str(&l);
                        out.push('\n');
                    }
                }
            }
        }
        // Still waiting for the process summary (it may arrive in a later chunk).
        *pending = elapsed_secs;
        out
    }

    fn stats_summary_lines(&self, elapsed_secs: f64) -> Vec<String> {
        let spans = self.actions.spans.lock().unwrap();
        let wall_ns: i64 = spans
            .iter()
            .filter(|s| !s.cache_hit)
            .map(|s| (s.end_ns - s.start_ns).max(0))
            .sum();
        let mut lines = vec![format!(
            "INFO: Total action wall time {:.2}s",
            (wall_ns / 1_000_000) as f64 / 1000.0
        )];
        if self.critical_path_profiling {
            if let Some((total_ns, path)) = critical_path(&spans) {
                // The path total already excludes overlapping run time, so the raw durations
                // are capped by it: setup + action wall time never exceeds the total.
                let action_ns: i64 = path
                    .iter()
                    .map(|&i| (spans[i].end_ns - spans[i].start_ns).max(0))
                    .sum::<i64>()
                    .min(total_ns);
                let setup_ns = total_ns - action_ns;
                lines.push(format!(
                    "INFO: Execution critical path {:.2}s (setup {:.2}s, action wall time {:.2}s)",
                    (total_ns / 1_000_000) as f64 / 1000.0,
                    (setup_ns / 1_000_000) as f64 / 1000.0,
                    (action_ns / 1_000_000) as f64 / 1000.0
                ));
            }
        }
        let exec_secs = match (
            spans.iter().map(|s| s.start_ns).min(),
            spans.iter().map(|s| s.end_ns).max(),
        ) {
            (Some(a), Some(b)) => ((b - a).max(0) / 1_000_000) as f64 / 1000.0,
            _ => 0.0,
        };
        lines.push(format!(
            "INFO: Elapsed time {:.2}s (preparation {:.2}s, execution {:.2}s)",
            elapsed_secs,
            (elapsed_secs - exec_secs).max(0.0),
            exec_secs
        ));
        lines
    }

    /// Converts the complete console lines written to `stderr` since the last call into events
    /// right away, so that the UI output reaches the client *while the command runs* (the daemon
    /// drains the UI buffer, see `live.rs`). `finish` handles whatever remains.
    pub(crate) fn pump_console(&self, stderr: &mut Vec<u8>) {
        let Some(last_nl) = stderr.iter().rposition(|b| *b == b'\n') else {
            return;
        };
        // The lines are consumed: `finish` only sees what is written afterwards.
        let chunk: Vec<u8> = stderr.drain(..=last_nl).collect();
        let text = self.without_critical_path(&String::from_utf8_lossy(&chunk));
        for e in ui::events_from_console_text(&text) {
            self.reporter.handle(e);
        }
    }

    /// Final step for every build/test command: converts all console text the command produced
    /// into events (applying colours, filters and timestamps), posts the final BEP events, closes
    /// BES, and writes the profile. Returns the possibly-updated exit code.
    pub(crate) fn finish(
        &self,
        stderr: &mut Vec<u8>,
        code: ExitCode,
        failure: Option<&FailureDetail>,
        fs: &dyn FileSystem,
    ) -> ExitCode {
        let mut code = code;
        if self.bep_enabled {
            self.ensure_build_started();
        }
        let text = String::from_utf8_lossy(&std::mem::take(stderr)).into_owned();
        for e in self.take_setup_errors() {
            self.reporter.handle(Event::error(None, e));
        }
        let mut out_idx = 0usize;
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        while out_idx < lines.len() {
            let line = lines[out_idx];
            out_idx += 1;
            let body = line.strip_suffix('\n').unwrap_or(line);
            let hit = [
                zel_events::EventKind::Fatal,
                zel_events::EventKind::Error,
                zel_events::EventKind::Warning,
                zel_events::EventKind::Info,
                zel_events::EventKind::Debug,
                zel_events::EventKind::Fail,
                zel_events::EventKind::Pass,
                zel_events::EventKind::Subcommand,
                zel_events::EventKind::Cancelled,
            ]
            .iter()
            .find_map(|k| {
                body.strip_prefix(k.prefix().as_str())
                    .map(|rest| (*k, rest))
            });
            if let Some((zel_events::EventKind::Info, rest)) = hit {
                if rest.starts_with("From ") && rest.ends_with(':') {
                    let mut stderr_lines = String::new();
                    while out_idx < lines.len() {
                        let nl = lines[out_idx];
                        let nb = nl.strip_suffix('\n').unwrap_or(nl);
                        let is_tagged = [
                            "FATAL: ",
                            "ERROR: ",
                            "WARNING: ",
                            "INFO: ",
                            "DEBUG: ",
                            "FAIL: ",
                            "PASS: ",
                            "SUBCOMMAND: ",
                            "CANCELLED: ",
                            "Target ",
                            "Executed ",
                            "Use --",
                        ]
                        .iter()
                        .any(|p| nb.starts_with(p));
                        if is_tagged {
                            break;
                        }
                        stderr_lines.push_str(nl);
                        out_idx += 1;
                    }
                    self.reporter.handle(Event::info(rest.to_string()));
                    if !stderr_lines.is_empty() && !self.ui.is_filtered(zel_events::EventKind::Info)
                    {
                        for sl in stderr_lines.split_inclusive('\n') {
                            self.ui.write_raw_stderr(sl.as_bytes());
                        }
                    }
                    continue;
                }
            }
            for e in ui::events_from_console_text(&self.without_critical_path(line)) {
                self.reporter.handle(e);
            }
        }
        if let Some(w) = self.watchdog.lock().unwrap().take() {
            w.stop();
        }
        // Stop collecting once loading is over; the recorder is read for the BEP below.
        crate::package_metrics::remove_listener();
        let _ = zel_bzlmod::workspace_log::set_log_file(None);
        // `PackageMetricsModule.afterCommand` -> `ExtremaPackageMetricsRecorder.loadingFinished`.
        for line in self.package_metrics.lock().unwrap().log_lines() {
            let _ = zel_exec::layout::append_server_log(
                std::path::Path::new(&self.output_base),
                std::process::id(),
                zel_exec::layout::server_start_secs(),
                &line,
            );
        }
        self.profiler.mark_phase(ProfilePhase::FINISH);
        let mut critical_path_ns = 0i64;
        let mut critical_path_components: Vec<String> = Vec::new();
        {
            // `action count` / `action count (local)` lanes and multi-component critical path.
            let spans = self.actions.spans.lock().unwrap();
            if !spans.is_empty() {
                let bucket = 200_000_000i64;
                let all: Vec<(i64, i64)> = spans.iter().map(|s| (s.start_ns, s.end_ns)).collect();
                let local_cache_hits: Vec<(i64, i64)> = spans
                    .iter()
                    .filter(|s| s.cache_hit)
                    .map(|s| (s.start_ns, s.end_ns))
                    .collect();
                let local: Vec<(i64, i64)> = spans
                    .iter()
                    .filter(|s| s.is_local_spawn)
                    .map(|s| (s.start_ns, s.end_ns))
                    .collect();
                self.profiler
                    .add_action_count_series(&all, &local, &local_cache_hits, bucket);
                if !local.is_empty() {
                    let mut ts = profiler::TimeSeries::new(0, bucket);
                    for &(st, en) in &local {
                        ts.add_range(st, en, 1.0);
                    }
                    let v = ts.into_values();
                    if !v.is_empty() {
                        self.profiler.add_counter_series(
                            "action count (local)",
                            Some("detailed_memory_dump"),
                            0,
                            bucket,
                            &[("local action".to_string(), v)],
                        );
                    }
                }
                // `--noexperimental_enable_critical_path_profiling`: no `CriticalPathComputer`.
                if self.critical_path_profiling {
                    if let Some((total_ns, path)) = critical_path(&spans) {
                        critical_path_ns = total_ns;
                        for ci in path {
                            let s = &spans[ci];
                            self.profiler.log_critical_path_component(
                                s.start_ns,
                                (s.end_ns - s.start_ns).max(0),
                                &format!("action '{}'", s.description),
                            );
                            critical_path_components.push(format!(
                                "{:.2}s action '{}'",
                                ((s.end_ns - s.start_ns).max(0) / 1_000_000) as f64 / 1000.0,
                                s.description
                            ));
                        }
                    }
                }
            }
        }
        if let Some((path, deps)) = &self.execution_graph {
            let raw = execution_graph_dump(&self.actions.spans.lock().unwrap(), *deps);
            let data = zel_events::exec_log::zstd_store(&raw);
            let _ = std::fs::create_dir_all(
                std::path::Path::new(path)
                    .parent()
                    .unwrap_or(std::path::Path::new(".")),
            );
            if let Err(e) = std::fs::write(path, data) {
                self.reporter.handle(Event::error(
                    None,
                    format!("Could not write execution graph log {path}: {e}"),
                ));
            }
        }
        // Counter lanes of `CollectLocalResourceUsage`.
        {
            let samples = self
                .sampler
                .as_ref()
                .map(|s| s.stop_and_take(self.started, self.resource_options))
                .unwrap_or_default();
            let bucket = 200_000_000i64;
            let mut process_cpu = profiler::TimeSeries::new(0, bucket);
            let mut process_memory = profiler::TimeSeries::new(0, bucket);
            let mut system_cpu = profiler::TimeSeries::new(0, bucket);
            let mut system_memory = profiler::TimeSeries::new(0, bucket);
            let mut network_down = profiler::TimeSeries::new(0, bucket);
            let mut network_up = profiler::TimeSeries::new(0, bucket);
            let mut load = profiler::TimeSeries::new(0, bucket);
            let mut workers = profiler::TimeSeries::new(0, bucket);
            let mut estimated_cpu = profiler::TimeSeries::new(0, bucket);
            let mut estimated_memory = profiler::TimeSeries::new(0, bucket);
            let mut pressure_cpu = profiler::TimeSeries::new(0, bucket);
            let mut pressure_memory = profiler::TimeSeries::new(0, bucket);
            let mut pressure_io = profiler::TimeSeries::new(0, bucket);
            let mut pressure_memory_full = profiler::TimeSeries::new(0, bucket);
            let mut pressure_io_full = profiler::TimeSeries::new(0, bucket);
            let mut skyframe_series: Vec<_> = SKYFRAME_METRICS
                .iter()
                .map(|(_, lane, total, done)| {
                    (
                        *lane,
                        *total,
                        *done,
                        profiler::TimeSeries::new(0, bucket),
                        profiler::TimeSeries::new(0, bucket),
                    )
                })
                .collect();
            let cpu_count = std::thread::available_parallelism()
                .map(|n| n.get() as f64)
                .unwrap_or(1.0);
            let mut net_prev: Option<(i64, u64, u64)> = samples
                .first()
                .and_then(|s| s.network_bytes.map(|(rx, tx)| (s.rel_ns, rx, tx)));
            for win in samples.windows(2) {
                let (start, end) = (win[0], win[1]);
                if end.rel_ns <= start.rel_ns {
                    continue;
                }
                let dt_s = (end.rel_ns - start.rel_ns) as f64 / 1_000_000_000.0;
                let process_cpu_cores =
                    ((end.process_cpu_seconds - start.process_cpu_seconds).max(0.0) / dt_s)
                        .min(cpu_count);
                process_cpu.add_range(start.rel_ns, end.rel_ns, process_cpu_cores);
                process_memory.add_range(start.rel_ns, end.rel_ns, end.process_rss_mb);

                if let (Some((t0, i0)), Some((t1, i1))) =
                    (start.system_cpu_ticks, end.system_cpu_ticks)
                {
                    let elapsed = t1.saturating_sub(t0);
                    if elapsed > 0 {
                        let used = elapsed.saturating_sub(i1.saturating_sub(i0));
                        system_cpu.add_range(
                            start.rel_ns,
                            end.rel_ns,
                            used as f64 / elapsed as f64 * cpu_count,
                        );
                    }
                }
                if let Some(memory_mb) = end.system_memory_mb {
                    system_memory.add_range(start.rel_ns, end.rel_ns, memory_mb);
                }
                // The rate between this reading and the one before it, which on macOS is
                // not the previous sample (readings are taken once a second at most).
                if let Some((rx1, tx1)) = end.network_bytes {
                    if let Some((t0, rx0, tx0)) = net_prev {
                        let seconds = ((end.rel_ns - t0) as f64 / 1_000_000_000.0).max(0.001);
                        network_down.add_range(
                            t0,
                            end.rel_ns,
                            rx1.saturating_sub(rx0) as f64 * 8.0 / seconds / 1_000_000.0,
                        );
                        network_up.add_range(
                            t0,
                            end.rel_ns,
                            tx1.saturating_sub(tx0) as f64 * 8.0 / seconds / 1_000_000.0,
                        );
                    }
                    net_prev = Some((end.rel_ns, rx1, tx1));
                }
                if let Some(value) = end.load_average {
                    load.add_range(start.rel_ns, end.rel_ns, value);
                }
                if let Some(value) = end.worker_memory_mb {
                    workers.add_range(start.rel_ns, end.rel_ns, value);
                }
                if let Some((cpu, memory_mb)) = end.estimated_usage {
                    estimated_cpu.add_range(start.rel_ns, end.rel_ns, cpu);
                    estimated_memory.add_range(start.rel_ns, end.rel_ns, memory_mb);
                }
                if let Some(values) = end.pressure {
                    pressure_cpu.add_range(start.rel_ns, end.rel_ns, values[0]);
                    pressure_memory.add_range(start.rel_ns, end.rel_ns, values[1]);
                    pressure_io.add_range(start.rel_ns, end.rel_ns, values[2]);
                    pressure_memory_full.add_range(start.rel_ns, end.rel_ns, values[3]);
                    pressure_io_full.add_range(start.rel_ns, end.rel_ns, values[4]);
                }
                if let Some(counts) = end.skyframe_counts {
                    for ((_, _, _, total, done), (total_count, done_count)) in
                        skyframe_series.iter_mut().zip(counts.iter().copied())
                    {
                        total.add_range(start.rel_ns, end.rel_ns, total_count as f64);
                        done.add_range(start.rel_ns, end.rel_ns, done_count as f64);
                    }
                }
            }
            let add = |lane: &str, name: &str, color: Option<&str>, ts: profiler::TimeSeries| {
                let values = ts.into_values();
                if !values.is_empty() {
                    self.profiler.add_counter_series(
                        lane,
                        color,
                        0,
                        bucket,
                        &[(name.to_string(), values)],
                    );
                }
            };
            add("CPU usage (Bazel)", "cpu", Some("good"), process_cpu);
            add(
                "Memory usage (Bazel)",
                "memory",
                Some("olive"),
                process_memory,
            );
            add(
                "CPU usage (total)",
                "system cpu",
                Some("rail_load"),
                system_cpu,
            );
            add(
                "Memory usage (total)",
                "system memory",
                Some("bad"),
                system_memory,
            );
            if self.resource_options.network {
                add(
                    "Network Down usage (total)",
                    "system network down (Mbps)",
                    Some("rail_response"),
                    network_down,
                );
                add(
                    "Network Up usage (total)",
                    "system network up (Mbps)",
                    Some("rail_response"),
                    network_up,
                );
            }
            if self.resource_options.load_average {
                add("System load average", "load", Some("generic_work"), load);
            }
            if self.resource_options.workers {
                add(
                    "Total worker memory usage",
                    "workers memory",
                    Some("rail_animation"),
                    workers,
                );
            }
            if self.resource_options.resource_estimation {
                add(
                    "CPU usage estimation",
                    "cpu estimation",
                    Some("cq_build_running"),
                    estimated_cpu,
                );
                add(
                    "Memory usage estimation",
                    "memory estimation",
                    Some("cq_build_passed"),
                    estimated_memory,
                );
            }
            if self.resource_options.pressure {
                add(
                    "CPU pressure stall level",
                    "cpu pressure (some)",
                    Some("thread_state_running"),
                    pressure_cpu,
                );
                add(
                    "Memory pressure stall level",
                    "memory pressure (some)",
                    Some("rail_idle"),
                    pressure_memory,
                );
                add(
                    "Memory pressure stall level",
                    "memory pressure (full)",
                    Some("thread_state_unknown"),
                    pressure_memory_full,
                );
                add(
                    "I/O pressure stall level",
                    "i/o pressure (some)",
                    Some("cq_build_attempt_failed"),
                    pressure_io,
                );
                add(
                    "I/O pressure stall level",
                    "i/o pressure (full)",
                    Some("rail_animation"),
                    pressure_io_full,
                );
            }
            if self.resource_options.skyframe_counts {
                for (lane, total_name, done_name, total, done) in skyframe_series {
                    let total_values = total.into_values();
                    let done_values = done.into_values();
                    if total_values.is_empty() && done_values.is_empty() {
                        continue;
                    }
                    self.profiler.add_counter_series(
                        lane,
                        None,
                        0,
                        bucket,
                        &[
                            (total_name.to_string(), total_values),
                            (done_name.to_string(), done_values),
                        ],
                    );
                }
            }
        }
        let analysis_ran = self
            .analysis_complete
            .load(std::sync::atomic::Ordering::SeqCst);
        if let Some(l) = &self.actions.exec_log {
            if !analysis_ran {
                l.discard();
            }
            for e in l.close() {
                self.reporter.handle(Event::error(None, e));
            }
        }

        // The profiler is stopped and written before the BEP closes so the profile can be listed in
        // `BuildToolLogs` (`BuildSummaryStatsModule.buildComplete`).
        let profile_file = self.write_profile(fs);

        // BEP completion. A deferred `Finished` recorded by the command wins over `code` for the
        // exit name/number (the command knows e.g. PARSING_FAILURE vs BUILD_FAILURE).
        let deferred = self.reporter.take_deferred_exit();
        let (name, num) = match &deferred {
            Some((n, c)) => (n.as_str(), *c),
            None => (code.name, code.numeric_exit_code()),
        };
        // A missing target pattern fails `build`-like commands as BUILD_FAILURE in the BEP
        // (verified against bazel 9.3.2 for `build //:nope`).
        let name = if name == "PARSING_FAILURE"
            && matches!(self.command.as_str(), "build" | "test" | "coverage" | "run")
        {
            "BUILD_FAILURE"
        } else {
            name
        };
        if self.bep_enabled {
            let r = &self.reporter;
            let s = r.bep_streamer();
            if code == ExitCode::INTERRUPTED {
                s.add_abort_reason("USER_INTERRUPTED", "");
            } else if self.perform_build || code != ExitCode::SUCCESS {
                // `--nobuild` already reported NO_BUILD and succeeds, so it is not INCOMPLETE.
                s.add_abort_reason("INCOMPLETE", "");
            }
            for (url, ok) in zel_bzlmod::registry::take_recorded_fetches() {
                r.post_bep_node(BepBuilder::fetch(&url, ok));
            }
            // `RunCommand`: when the exec request was posted, `BuildFinished` announces it too.
            let exec_request_posted = self
                .exec_request_posted
                .load(std::sync::atomic::Ordering::SeqCst);
            let build_finished = || {
                let mut children = vec![ids::build_tool_logs(), ids::build_metrics()];
                if exec_request_posted {
                    children.push(ids::exec_request());
                }
                BepBuilder::build_finished_with_children(
                    name,
                    num,
                    zel_events::now_millis(),
                    failure,
                    children,
                )
            };
            if analysis_ran {
                if self.convenience_symlinks_bep_event {
                    let links = self.convenience_symlinks.lock().unwrap().clone();
                    r.post_bep_node(BepBuilder::convenience_symlinks(&links));
                }
                r.post_bep_node(build_finished());
            } else {
                // Analysis never completed (e.g. a missing target): emit pattern expansion and
                // all late events announced by `BuildStarted` (canonical command line, workspace
                // status) prior to `BuildFinished` so none are erroneously aborted.
                let pats = self.patterns.lock().unwrap().clone();
                r.post_bep_node(BepBuilder::pattern_expanded(&pats, &[]));
                let rest: Vec<_> = self.late_nodes.lock().unwrap().drain(..).collect();
                for n in rest {
                    r.post_bep_node(n);
                }
                r.post_bep_node(build_finished());
            }
            // Local files published by other components (e.g. coverage reports) follow the
            // profile and execution log.
            let mut entries = self.build_tool_log_entries(
                &text,
                profile_file.as_ref(),
                critical_path_ns,
                &critical_path_components,
                analysis_ran,
            );
            for (name, path) in self.tool_logs.lock().unwrap().iter() {
                entries.push(bep::BepLogFile::LocalPath {
                    name: name.clone(),
                    path: path.clone(),
                });
            }
            r.post_bep_node(BepBuilder::build_tool_logs_entries(&entries));
            r.post_bep_node(BepBuilder::build_metrics(
                self.build_metrics_msg(critical_path_ns),
            ));
            if let Some(b) = &self.bes {
                b.set_success(num == 0);
            }
            r.finish_bep();
            let base_dir = self.working_dir.lock().unwrap().clone().or_else(|| {
                let ws = self.workspace_dir.lock().unwrap().clone();
                (!ws.is_empty()).then_some(ws)
            });
            let mut wrote_any_bep_file = false;
            let mut file_write_failed = false;
            for (path, fmt, conv) in [
                (
                    &self.bep_opts.json_file,
                    bep::BepFormat::Json,
                    self.bep_opts.json_path_conversion,
                ),
                (
                    &self.bep_opts.binary_file,
                    bep::BepFormat::Binary,
                    self.bep_opts.binary_path_conversion,
                ),
                (
                    &self.bep_opts.text_file,
                    bep::BepFormat::Text,
                    self.bep_opts.text_path_conversion,
                ),
            ] {
                if let Some(raw) = path {
                    let resolved = resolve_bep_file_path(raw, base_dir.as_deref());
                    let pf = PathFragment::create(&resolved);
                    let write_res = if let Some(u) = &self.artifact_uploader {
                        r.force_write_bep_file_with(fs, &pf, fmt, conv, Some(u.as_ref()))
                    } else {
                        r.force_write_bep_file_with_options(
                            fs,
                            &pf,
                            fmt,
                            conv,
                            self.bep_opts.remote_bytestream_uri_prefix.as_deref(),
                        )
                    };
                    match write_res {
                        Ok(()) => {
                            wrote_any_bep_file = wrote_any_bep_file || fs.exists(&pf, true);
                        }
                        Err(e) => {
                            file_write_failed = true;
                            r.handle(Event::error(
                                None,
                                format!("Unable to write to '{resolved}': {e}"),
                            ));
                        }
                    }
                }
            }
            if let Some(u) = &self.artifact_uploader {
                for w in u.take_warnings() {
                    r.handle(Event::warning(None, w));
                }
            }
            let errs = s.close_errors();
            if let Some(m) = &self.bes_streaming_msg {
                r.handle(Event::info(m.clone()));
            }
            if !errs.is_empty() || file_write_failed {
                if self.bes.is_some() && !errs.is_empty() {
                    r.handle(Event::info(""));
                    r.handle(Event::info(""));
                }
                for e in &errs {
                    let msg = if e.contains("Connection refused") {
                        "The Build Event Protocol upload failed: All 4 retry attempts failed. UNAVAILABLE: finishConnect(..) failed: Connection refused UNAVAILABLE: finishConnect(..) failed: Connection refused".to_string()
                    } else {
                        format!("Build Event Protocol upload failed: {e}")
                    };
                    r.handle(Event::error(None, msg));
                }
                if !errs.is_empty() {
                    let bes_err = self.bes.as_ref().and_then(|b| b.last_error());
                    let timed_out = bes_err.as_ref().is_some_and(|e| e.timed_out);
                    if timed_out {
                        code = ExitCode::TRANSIENT_BUILD_EVENT_SERVICE_UPLOAD_ERROR;
                    } else if code == ExitCode::SUCCESS {
                        code = match bes_err.map(|e| e.kind) {
                            Some(bes::BesErrorKind::Persistent) => {
                                ExitCode::PERSISTENT_BUILD_EVENT_SERVICE_UPLOAD_ERROR
                            }
                            _ => ExitCode::TRANSIENT_BUILD_EVENT_SERVICE_UPLOAD_ERROR,
                        };
                    }
                } else if code == ExitCode::SUCCESS {
                    code = ExitCode::LOCAL_ENVIRONMENTAL_ERROR;
                }
            } else if code != ExitCode::LOCAL_ENVIRONMENTAL_ERROR && wrote_any_bep_file {
                r.handle(Event::info(
                    "Build Event Protocol files produced successfully.",
                ));
            }
        }
        self.ui.after_command();
        stderr.extend(self.out.take_err());
        let _ = (&self.started, DetailedExitCode::success());
        let _ = Category::named("build_progress", "BES_UPLOAD_TIMEOUT_ERROR");
        code
    }

    /// Anything the UI wrote to stdout.
    pub(crate) fn take_stdout(&self) -> Vec<u8> {
        self.out.take_out()
    }

    pub(crate) fn clear_pumped_analyzed_line(&self, line: &str) {
        use zel_events::ui::OutErr;
        let err = self.out.take_err();
        let text = String::from_utf8_lossy(&err).into_owned();
        let target = format!("{line}\n");
        let replaced = text.replace(&target, "");
        self.out.err(replaced.as_bytes());
    }

    pub(crate) fn insert_analyzed_after_first_subcommand(&self, line: &str) {
        use zel_events::ui::OutErr;
        let err = self.out.take_err();
        let text = String::from_utf8_lossy(&err).into_owned();
        let needle = "# Runner: linux-sandbox\n";
        if let Some(pos) = text.find(needle) {
            let cut = pos + needle.len();
            let mut out = String::with_capacity(text.len() + line.len() + 2);
            out.push_str(&text[..cut]);
            out.push_str(line);
            out.push('\n');
            out.push_str(&text[cut..]);
            self.out.err(out.as_bytes());
        } else {
            self.out.err(&err);
        }
    }

    pub(crate) fn action_descriptions(&self) -> Vec<String> {
        self.actions
            .spans
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.description.clone())
            .collect()
    }

    /// `BuildToolLogCollection`: direct values (elapsed time, critical path, process stats) come
    /// first, then local files (profile, compact execution log), as `BuildToolLogs.asStreamProto`.
    fn build_tool_log_entries(
        &self,
        stderr_text: &str,
        profile_file: Option<&(String, String)>,
        critical_path_ns: i64,
        critical_path_components: &[String],
        analysis_ran: bool,
    ) -> Vec<bep::BepLogFile> {
        let mut logs = vec![bep::BepLogFile::Contents {
            name: "elapsed time".to_string(),
            contents: format!("{:.6}", self.started.elapsed().as_secs_f64()).into_bytes(),
        }];
        if self.critical_path_profiling {
            let ns = critical_path_ns;
            logs.push(bep::BepLogFile::Contents {
                name: "critical path".to_string(),
                contents: aggregated_critical_path_text(ns, critical_path_components).into_bytes(),
            });
        }
        // `SpawnStats.convertSummaryToString`, as printed in the `INFO: N processes...` line.
        let process_stats = stderr_text
            .lines()
            .rev()
            .filter_map(|l| l.strip_prefix("INFO: "))
            .find(|l| {
                l.split_once(' ').is_some_and(|(n, rest)| {
                    n.parse::<u64>().is_ok() && (rest.starts_with("process"))
                })
            })
            .unwrap_or("0 processes.");
        logs.push(bep::BepLogFile::Contents {
            name: "process stats".to_string(),
            contents: process_stats.as_bytes().to_vec(),
        });
        if let Some((name, path)) = profile_file {
            logs.push(bep::BepLogFile::LocalPath {
                name: name.clone(),
                path: path.clone(),
            });
        }
        // Only a log that was opened, not discarded (analysis never completed) and exists on disk.
        if let (Some(raw), true, true) = (
            &self.exec_log_compact_file,
            analysis_ran,
            self.actions.exec_log.is_some(),
        ) {
            // `ExecutionLogWriter` writes the path as given, relative to the server's directory.
            let path = std::path::absolute(raw)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| raw.clone());
            if std::path::Path::new(&path).exists() {
                logs.push(bep::BepLogFile::LocalPath {
                    name: "execution_log.binpb.zst".to_string(),
                    path,
                });
            }
        }
        logs
    }

    /// Stops the profiler and writes the profile (`BuildSummaryStatsModule.buildComplete` does this
    /// before the BEP is closed). Returns the local file that holds the profile, if any.
    fn write_profile(&self, fs: &dyn FileSystem) -> Option<(String, String)> {
        let mut published = None;
        if let Some((path, gz)) = &self.profile_path {
            if let Some(executor) = self.skyframe_executor.lock().unwrap().take() {
                executor.set_profiler(None);
            }
            self.profiler.stop();
            let default_cmd_profile = format!("{}/command.profile.gz", self.output_base);
            if self.default_profile && path == &default_cmd_profile {
                let per_inv = format!(
                    "{}/command-{}.profile.gz",
                    self.output_base, self.invocation_id
                );
                let per_inv_pf = PathFragment::create(&per_inv);
                if let Err(e) = self.profiler.write_to(fs, &per_inv_pf) {
                    self.reporter.handle(Event::error(
                        None,
                        format!("Error while writing profile file: {e}"),
                    ));
                } else {
                    published = Some(("command.profile.gz".to_string(), per_inv.clone()));
                    let link_path = std::path::Path::new(&default_cmd_profile);
                    let _ = std::fs::remove_file(link_path);
                    #[cfg(unix)]
                    let linked = {
                        let target_name = format!("command-{}.profile.gz", self.invocation_id);
                        std::os::unix::fs::symlink(&target_name, link_path).is_ok()
                    };
                    #[cfg(not(unix))]
                    let linked = false;
                    if !linked {
                        let _ = std::fs::copy(&per_inv, link_path);
                    }
                }
            } else {
                // The profile is written where the path points from the server's directory; list
                // that same absolute location in `BuildToolLogs`.
                let resolved = std::path::absolute(path)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| path.clone());
                let p = PathFragment::create(path);
                if let Err(e) = self.profiler.write_to(fs, &p) {
                    self.reporter.handle(Event::error(
                        None,
                        format!("Error while writing profile file: {e}"),
                    ));
                } else {
                    // `ServerRuntime.initProfiler`: the name follows the compression.
                    let name = if *gz {
                        "command.profile.gz"
                    } else {
                        "command.profile.json"
                    };
                    published = Some((name.to_string(), resolved));
                }
            }
        }
        published
    }

    fn build_metrics_msg(&self, critical_path_ns: i64) -> zel_proto::dynamic::Msg {
        use zel_proto::dynamic::Msg;
        let mut m = Msg::new("build_event_stream.BuildMetrics");
        let st = self.stats.lock().unwrap();
        let spans = self.actions.spans.lock().unwrap();

        // ActionSummary
        let mut action_summary = Msg::new("build_event_stream.BuildMetrics.ActionSummary");
        action_summary.set_int("actions_created", st.actions_created);
        action_summary.set_int(
            "actions_created_not_including_aspects",
            st.actions_created_no_aspects,
        );
        let executed_count = spans.iter().filter(|s| !s.cache_hit).count() as i64;
        action_summary.set_int("actions_executed", executed_count);

        #[derive(Default)]
        struct MnemonicAgg {
            executed: i64,
            created: i64,
            first_started_ms: Option<i64>,
            last_ended_ms: Option<i64>,
        }
        let mut by_mnem: std::collections::BTreeMap<String, MnemonicAgg> =
            std::collections::BTreeMap::new();
        for (mn, &c) in &st.created_by_mnemonic {
            by_mnem.entry(mn.clone()).or_default().created = c;
        }
        let mut runners: std::collections::BTreeMap<String, i32> =
            std::collections::BTreeMap::new();
        let mut cache_hit_outputs = 0usize;
        let mut exec_outputs = 0usize;
        for sp in spans.iter() {
            if sp.cache_hit {
                cache_hit_outputs += sp.outputs.len();
            } else {
                exec_outputs += sp.outputs.len();
                let agg = by_mnem.entry(sp.mnemonic.clone()).or_default();
                agg.executed += 1;
                agg.first_started_ms = Some(
                    agg.first_started_ms
                        .map(|f| f.min(sp.start_millis))
                        .unwrap_or(sp.start_millis),
                );
                agg.last_ended_ms = Some(
                    agg.last_ended_ms
                        .map(|l| l.max(sp.end_millis))
                        .unwrap_or(sp.end_millis),
                );
            }
            *runners.entry(sp.runner.clone()).or_insert(0) += 1;
        }
        let mut mnem_list: Vec<(String, MnemonicAgg)> = by_mnem.into_iter().collect();
        mnem_list.sort_by(|a, b| {
            b.1.executed
                .cmp(&a.1.executed)
                .then_with(|| b.1.created.cmp(&a.1.created))
                .then_with(|| a.0.cmp(&b.0))
        });
        if !self.record_all_mnemonics && mnem_list.len() > 20 {
            mnem_list.truncate(20);
        }
        for (mn, agg) in mnem_list {
            let mut ad = Msg::new("build_event_stream.BuildMetrics.ActionSummary.ActionData");
            ad.set_str("mnemonic", mn);
            ad.set_int("actions_executed", agg.executed);
            ad.set_int("actions_created", agg.created);
            if let Some(fs_ms) = agg.first_started_ms {
                ad.set_int("first_started_ms", fs_ms);
            }
            if let Some(le_ms) = agg.last_ended_ms {
                ad.set_int("last_ended_ms", le_ms);
            }
            action_summary.set_msg("action_data", ad);
        }
        for (rname, rcount) in runners {
            let mut rc = Msg::new("build_event_stream.BuildMetrics.ActionSummary.RunnerCount");
            let exec_kind = if rname.contains("cache") {
                "Cached"
            } else if rname == "internal" {
                "Internal"
            } else {
                "Local"
            };
            rc.set_str("name", rname);
            rc.set_int("count", rcount as i64);
            rc.set_str("exec_kind", exec_kind);
            action_summary.set_msg("runner_count", rc);
        }
        // ActionCacheStatistics (`PostableActionCacheStats`).
        {
            let acs = zel_exec::action_cache::take_statistics();
            let mut ac = Msg::new("blaze.ActionCacheStatistics");
            ac.set_uint("size_in_bytes", acs.size_in_bytes);
            ac.set_uint("save_time_in_ms", acs.save_time_in_ms);
            ac.set_uint("load_time_in_ms", acs.load_time_in_ms);
            ac.set_int("hits", acs.hits as i64);
            ac.set_int("misses", acs.misses.iter().map(|c| *c as i64).sum());
            for reason in zel_exec::action_cache::MissReason::ALL {
                let mut md = Msg::new("blaze.ActionCacheStatistics.MissDetail");
                md.set_enum("reason", reason.proto_name());
                md.set_int("count", acs.misses[reason as usize] as i64);
                ac.set_msg("miss_details", md);
            }
            action_summary.set_msg("action_cache_statistics", ac);
        }
        m.set_msg("action_summary", action_summary);

        // DynamicExecutionMetrics (`DynamicExecutionFinishedEvent`)
        let races = zel_exec::take_dynamic_race_stats();
        if !races.is_empty() {
            let mut dm = Msg::new("build_event_stream.BuildMetrics.DynamicExecutionMetrics");
            for ((mnemonic, local, remote), (lw, rw)) in races {
                let mut rs = Msg::new(
                    "build_event_stream.BuildMetrics.DynamicExecutionMetrics.RaceStatistics",
                );
                rs.set_str("mnemonic", mnemonic);
                rs.set_str("local_runner", local);
                rs.set_str("remote_runner", remote);
                rs.set_int("local_wins", lw as i64);
                rs.set_int("remote_wins", rw as i64);
                dm.set_msg("race_statistics", rs);
            }
            m.set_msg("dynamic_execution_metrics", dm);
        }

        // RemoteAnalysisCacheStatistics: present only when the command used the analysis cache.
        if let Some(c) = crate::remote_analysis_cache::take_statistics() {
            let mut ra = Msg::new("build_event_stream.BuildMetrics.RemoteAnalysisCacheStatistics");
            let i = |v: u64| v.min(i64::MAX as u64) as i64;
            ra.set_int("cache_hits", i(c.hits));
            ra.set_int("cache_misses", i(c.misses));
            ra.set_int(
                "value_store_value_bytes_received",
                i(c.store.value_bytes_received),
            );
            ra.set_int("value_store_value_bytes_sent", i(c.store.value_bytes_sent));
            ra.set_int("value_store_key_bytes_sent", i(c.store.key_bytes_sent));
            ra.set_int("value_store_write_ops", i(c.store.entries_written));
            ra.set_int("value_store_read_ops_successful", i(c.store.entries_found));
            ra.set_int(
                "value_store_read_ops_not_found",
                i(c.store.entries_not_found),
            );
            ra.set_int("value_store_read_batches", i(c.store.get_batches));
            ra.set_int("value_store_write_batches", i(c.store.set_batches));
            // The analysis cache service is the same store here, so these mirror its counters.
            ra.set_int(
                "analysis_cache_bytes_received",
                i(c.store.value_bytes_received),
            );
            ra.set_int("analysis_cache_key_bytes_sent", i(c.store.key_bytes_sent));
            ra.set_int(
                "analysis_cache_ops",
                i(c.store.entries_found + c.store.entries_not_found),
            );
            ra.set_int("analysis_cache_batches", i(c.store.get_batches));
            m.set_msg("remote_analysis_cache_statistics", ra);
        }

        // NetworkMetrics
        if let Some(stats) = self
            .network
            .lock()
            .unwrap()
            .take()
            .and_then(super::network_metrics::NetworkUsage::finish)
        {
            let mut sys =
                Msg::new("build_event_stream.BuildMetrics.NetworkMetrics.SystemNetworkStats");
            sys.set_uint("bytes_sent", stats.bytes_sent);
            sys.set_uint("bytes_recv", stats.bytes_recv);
            sys.set_uint("packets_sent", stats.packets_sent);
            sys.set_uint("packets_recv", stats.packets_recv);
            sys.set_uint("peak_bytes_sent_per_sec", stats.peak_bytes_sent_per_sec);
            sys.set_uint("peak_bytes_recv_per_sec", stats.peak_bytes_recv_per_sec);
            sys.set_uint("peak_packets_sent_per_sec", stats.peak_packets_sent_per_sec);
            sys.set_uint("peak_packets_recv_per_sec", stats.peak_packets_recv_per_sec);
            let mut nm = Msg::new("build_event_stream.BuildMetrics.NetworkMetrics");
            nm.set_msg("system_network_stats", sys);
            m.set_msg("network_metrics", nm);
        }

        // WorkerMetrics / WorkerPoolMetrics
        {
            let snapshot = crate::exec_phase::take_worker_snapshot(&self.output_base);
            let (rows, all_counters) = match snapshot {
                Some(s) => (s.rows, s.counters),
                None => (
                    crate::exec_phase::live_worker_rows(&self.output_base)
                        .into_iter()
                        .map(|r| {
                            let kb = crate::sys::process_resident_bytes(r.pid)
                                .map(|b| (b / 1024) as i64);
                            (r, kb)
                        })
                        .collect(),
                    zel_sandbox::worker::worker_pool_counters(),
                ),
            };
            let now_ms = zel_events::now_millis();
            for (r, memory_kb) in &rows {
                let mut wm = Msg::new("build_event_stream.BuildMetrics.WorkerMetrics");
                // Repeated: one id per `WorkerProxy` of a multiplex process.
                for id in &r.worker_ids {
                    wm.set_uint("worker_ids", *id);
                }
                wm.set_uint("process_id", r.pid as u64);
                wm.set_str("mnemonic", r.mnemonic.clone());
                wm.set_bool("is_multiplex", r.multiplex);
                wm.set_bool("is_sandbox", r.sandboxed);
                wm.set_bool("is_measurable", true);
                wm.set_int("worker_key_hash", r.key_hash as i32 as i64);
                wm.set_enum("worker_status", "ALIVE");
                wm.set_int("actions_executed", r.actions_executed as i64);
                let mut ws = Msg::new("build_event_stream.BuildMetrics.WorkerMetrics.WorkerStats");
                ws.set_int("collect_time_in_ms", now_ms);
                if let Some(kb) = memory_kb {
                    ws.set_int("worker_memory_in_kb", *kb);
                }
                wm.set_msg("worker_stats", ws);
                m.set_msg("worker_metrics", wm);
            }
            let mut pools = Msg::new("build_event_stream.BuildMetrics.WorkerPoolMetrics");
            let mut counters: Vec<_> = all_counters.into_iter().collect();
            counters.sort_by_key(|(hash, _)| *hash);
            for (hash, now) in counters {
                let before = self.worker_counters_at_start.get(&hash);
                let created = now.created.saturating_sub(before.map_or(0, |b| b.created));
                let destroyed = now
                    .destroyed
                    .saturating_sub(before.map_or(0, |b| b.destroyed));
                let alive = rows.iter().filter(|(r, _)| r.key_hash == hash).count() as i64;
                if created == 0 && destroyed == 0 && alive == 0 {
                    continue;
                }
                let mut ps =
                    Msg::new("build_event_stream.BuildMetrics.WorkerPoolMetrics.WorkerPoolStats");
                ps.set_int("hash", hash as i32 as i64);
                ps.set_str("mnemonic", now.mnemonic);
                ps.set_int("created_count", created as i64);
                // The reason a worker was destroyed is not tracked.
                ps.set_int("destroyed_count", destroyed as i64);
                ps.set_int("unknown_destroyed_count", destroyed as i64);
                ps.set_int("alive_count", alive);
                pools.set_msg("worker_pool_stats", ps);
            }
            m.set_msg("worker_pool_metrics", pools);
        }

        // MemoryMetrics
        let mut mem = Msg::new("build_event_stream.BuildMetrics.MemoryMetrics");
        if self.memory_profile {
            mem.set_int(
                "used_heap_size_post_build",
                crate::sys::resident_bytes() as i64,
            );
        }
        m.set_msg("memory_metrics", mem);

        // TargetMetrics
        let mut tm = Msg::new("build_event_stream.BuildMetrics.TargetMetrics");
        tm.set_int("targets_configured", st.targets_configured);
        tm.set_int(
            "targets_configured_not_including_aspects",
            st.targets_configured_no_aspects,
        );
        m.set_msg("target_metrics", tm);

        // PackageMetrics
        let mut pm = Msg::new("build_event_stream.BuildMetrics.PackageMetrics");
        pm.set_int("packages_loaded", st.packages_loaded);
        if self.publish_package_metrics {
            for m in self.package_metrics.lock().unwrap().package_load_metrics() {
                pm.set_msg("package_load_metrics", crate::package_metrics::to_msg(&m));
            }
        }
        m.set_msg("package_metrics", pm);

        // TimingMetrics
        let mut timing = Msg::new("build_event_stream.BuildMetrics.TimingMetrics");
        let wall_ms = self.started.elapsed().as_millis().min(i64::MAX as u128) as i64;
        let cpu_ms = ((crate::sys::cpu_seconds() - self.cpu_at_start).max(0.0) * 1000.0) as i64;
        let analysis_ms = (st.analysis_done_ns / 1_000_000).max(0);
        timing.set_int("wall_time_in_ms", wall_ms);
        timing.set_int("cpu_time_in_ms", cpu_ms);
        timing.set_int("analysis_phase_time_in_ms", analysis_ms);
        if let (Some(first_s), Some(last_e)) = (
            spans.iter().map(|s| s.start_ns).min(),
            spans.iter().map(|s| s.end_ns).max(),
        ) {
            timing.set_int(
                "actions_execution_start_in_ms",
                (first_s / 1_000_000).max(0),
            );
            timing.set_int(
                "execution_phase_time_in_ms",
                ((last_e - first_s) / 1_000_000).max(0),
            );
        }
        if critical_path_ns > 0 {
            let mut dur = Msg::new("google.protobuf.Duration");
            dur.set_int("seconds", critical_path_ns / 1_000_000_000);
            dur.set_int("nanos", critical_path_ns % 1_000_000_000);
            timing.set_msg("critical_path_time", dur);
        }
        m.set_msg("timing_metrics", timing);

        // CumulativeMetrics
        let mut cum = Msg::new("build_event_stream.BuildMetrics.CumulativeMetrics");
        cum.set_int(
            "num_analyses",
            CUMULATIVE_ANALYSES.load(std::sync::atomic::Ordering::SeqCst) as i64,
        );
        cum.set_int(
            "num_builds",
            CUMULATIVE_BUILDS.load(std::sync::atomic::Ordering::SeqCst) as i64,
        );
        m.set_msg("cumulative_metrics", cum);

        // ArtifactMetrics
        let execroot = self.actions.execroot.lock().unwrap().clone();
        let size_of = |paths: &mut dyn Iterator<Item = &str>| -> i64 {
            paths
                .map(|p| {
                    std::fs::metadata(std::path::Path::new(&execroot).join(p))
                        .map(|md| if md.is_file() { md.len() as i64 } else { 0 })
                        .unwrap_or(0)
                })
                .sum()
        };
        let files_metric = |count: usize, size: i64| {
            let mut fm = Msg::new("build_event_stream.BuildMetrics.ArtifactMetrics.FilesMetric");
            fm.set_int("size_in_bytes", size);
            fm.set_int("count", count as i64);
            fm
        };
        let mut am = Msg::new("build_event_stream.BuildMetrics.ArtifactMetrics");
        am.set_msg(
            "source_artifacts_read",
            files_metric(
                st.source_artifacts,
                size_of(&mut st.source_paths.iter().map(String::as_str)),
            ),
        );
        let all_outputs = || {
            spans
                .iter()
                .flat_map(|s| s.outputs.iter().map(String::as_str))
        };
        am.set_msg(
            "output_artifacts_seen",
            files_metric(
                exec_outputs + cache_hit_outputs,
                size_of(&mut all_outputs()),
            ),
        );
        am.set_msg(
            "output_artifacts_from_action_cache",
            files_metric(
                cache_hit_outputs,
                size_of(
                    &mut spans
                        .iter()
                        .filter(|s| s.cache_hit)
                        .flat_map(|s| s.outputs.iter().map(String::as_str)),
                ),
            ),
        );
        am.set_msg(
            "top_level_artifacts",
            files_metric(
                st.top_level_artifacts,
                size_of(&mut st.top_level_paths.iter().map(String::as_str)),
            ),
        );
        m.set_msg("artifact_metrics", am);

        // BuildGraphMetrics
        let mut bgm = Msg::new("build_event_stream.BuildMetrics.BuildGraphMetrics");
        bgm.set_int("action_lookup_value_count", st.targets_configured);
        bgm.set_int(
            "action_lookup_value_count_not_including_aspects",
            st.targets_configured_no_aspects,
        );
        bgm.set_int("action_count", st.actions_created);
        bgm.set_int(
            "action_count_not_including_aspects",
            st.actions_created_no_aspects,
        );
        bgm.set_int("output_artifact_count", st.output_artifacts as i64);
        // `MetricsCollector.addSkyframeStats`: rule class / aspect rows and the evaluation stats
        // are only recorded with `--experimental_record_skyframe_metrics`.
        if self.record_skyframe_metrics {
            for (rc_name, &(cnt, act_cnt)) in &st.rule_classes {
                let mut rcc =
                    Msg::new("build_event_stream.BuildMetrics.BuildGraphMetrics.RuleClassCount");
                rcc.set_str("key", rc_name.clone());
                rcc.set_str("rule_class", rc_name.clone());
                rcc.set_uint("count", cnt);
                rcc.set_uint("action_count", act_cnt);
                bgm.set_msg("rule_class", rcc);
            }
            for (name, &(cnt, act_cnt)) in &st.aspects {
                let mut ac =
                    Msg::new("build_event_stream.BuildMetrics.BuildGraphMetrics.AspectCount");
                ac.set_str("key", name.clone());
                ac.set_str("aspect_name", name.clone());
                ac.set_uint("count", cnt);
                ac.set_uint("action_count", act_cnt);
                bgm.set_msg("aspect", ac);
            }
            if let Some(executor) = self.skyframe_executor.lock().unwrap().as_ref() {
                let gs = executor.evaluator.graph_stats();
                bgm.set_int("post_invocation_skyframe_node_count", gs.node_count as i64);
                for (field, map) in [
                    ("dirtied_values", &gs.dirtied),
                    ("changed_values", &gs.changed),
                    ("built_values", &gs.built),
                    ("cleaned_values", &gs.cleaned),
                    ("evaluated_values", &gs.evaluated),
                ] {
                    for (name, count) in map {
                        let mut es = Msg::new("build_event_stream.BuildMetrics.EvaluationStat");
                        es.set_str("skyfunction_name", name.to_string());
                        es.set_int("count", *count);
                        bgm.set_msg(field, es);
                    }
                }
            }
        }
        m.set_msg("build_graph_metrics", bgm);

        m
    }
}

/// `BuildConfigurationValue` checksum stand-in: MD5 of the configuration description.
/// Id of the configuration `command` reports: tests keep their test fragment, so the untrimmed
/// and trimmed configurations coincide and only one `Configuration` event exists.
fn bep_config_id(command: &str, cpu: &str, mode: &str) -> String {
    if matches!(command, "test" | "coverage") {
        untrimmed_config_id(cpu, mode)
    } else {
        config_id(cpu, mode)
    }
}

fn untrimmed_config_id(cpu: &str, mode: &str) -> String {
    let base = config_id(cpu, mode);
    format!(
        "{}{}",
        base,
        zel_util::md5::hex_digest(format!("untrimmed-{base}").as_bytes())
    )
}

fn config_id(cpu: &str, mode: &str) -> String {
    zel_util::md5::hex_digest(format!("{cpu}-{mode}").as_bytes())
}

/// Splits `bazel-out/<cfg>/bin/x/y` into (`["bazel-out", "<cfg>", "bin"]`, `"x/y"`) like
/// `Artifact.getRootRelativePath` / `File.path_prefix`; other paths have no prefix.
/// `File.path_prefix` / `name` of a source artifact: the root is the package root, which for an
/// external repository is `external/<repo>`.
/// Maps an execroot-relative source path to its real location by following only the first
/// symlink (the execroot's link into the source tree); links inside the source tree are kept.
fn resolve_execroot_link(execroot: &str, p: &str) -> String {
    let mut cur = std::path::PathBuf::from(execroot);
    let mut parts = p.split('/');
    while let Some(part) = parts.next() {
        cur.push(part);
        if let Ok(target) = std::fs::read_link(&cur) {
            let mut resolved = if target.is_absolute() {
                target
            } else {
                cur.parent()
                    .unwrap_or(std::path::Path::new(""))
                    .join(target)
            };
            for rest in parts {
                resolved.push(rest);
            }
            return resolved.to_string_lossy().into_owned();
        }
    }
    format!("{execroot}/{p}")
}

/// `GotOptionsEvent.invocationPolicy`: the `--invocation_policy` the command was run with, as the
/// `InvocationPolicy` proto (every flag policy, whatever command it names). Empty without a
/// policy. Presence of empty `strategy_policy` sub-messages is not tracked, so those are omitted.
fn invocation_policy_msg(raw: &str) -> zel_proto::dynamic::Msg {
    use zel_options::invocation_policy::{
        InvocationPolicy, MnemonicPolicy, PolicyOperation, ReplacementValue, SetValueBehavior,
    };
    use zel_proto::dynamic::Msg;
    let mut out = Msg::new("blaze.invocation_policy.InvocationPolicy");
    let Ok(policy) = InvocationPolicy::parse(raw) else {
        return out;
    };
    fn replacement(m: &mut Msg, r: &Option<ReplacementValue>) {
        match r {
            Some(ReplacementValue::NewValue(v)) => {
                m.set_str("new_value", v.clone());
            }
            Some(ReplacementValue::UseDefault) => {
                m.set_empty("use_default");
            }
            None => {}
        }
    }
    for f in &policy.flag_policies {
        let mut fp = out.new_child("flag_policies");
        fp.set_str("flag_name", f.flag_name.clone());
        for c in &f.commands {
            fp.set_str("commands", c.clone());
        }
        match &f.operation {
            Some(PolicyOperation::SetValue(sv)) => {
                let mut m = fp.new_child("set_value");
                for v in &sv.flag_values {
                    m.set_str("flag_value", v.clone());
                }
                let behavior = match sv.behavior {
                    SetValueBehavior::Undefined if sv.behavior_set => Some("UNDEFINED"),
                    SetValueBehavior::Undefined => None,
                    SetValueBehavior::AllowOverrides => Some("ALLOW_OVERRIDES"),
                    SetValueBehavior::Append => Some("APPEND"),
                    SetValueBehavior::FinalValueIgnoreOverrides => {
                        Some("FINAL_VALUE_IGNORE_OVERRIDES")
                    }
                    SetValueBehavior::FinalValueThrowOnOverride => {
                        Some("FINAL_VALUE_THROW_ON_OVERRIDE")
                    }
                };
                if let Some(b) = behavior {
                    m.set_enum("behavior", b);
                }
                fp.set_msg("set_value", m);
            }
            Some(PolicyOperation::UseDefault(_)) => {
                fp.set_empty("use_default");
            }
            Some(PolicyOperation::DisallowValues(d)) => {
                let mut m = fp.new_child("disallow_values");
                for v in &d.disallowed_values {
                    m.set_str("disallowed_values", v.clone());
                }
                replacement(&mut m, &d.replacement);
                fp.set_msg("disallow_values", m);
            }
            Some(PolicyOperation::AllowValues(a)) => {
                let mut m = fp.new_child("allow_values");
                for v in &a.allowed_values {
                    m.set_str("allowed_values", v.clone());
                }
                replacement(&mut m, &a.replacement);
                fp.set_msg("allow_values", m);
            }
            None => {}
        }
        if let Some(e) = &f.custom_error_message {
            fp.set_str("custom_error_message", e.clone());
        }
        out.set_msg("flag_policies", fp);
    }
    let sp = &policy.strategy_policy;
    if *sp != Default::default() {
        let mut spm = out.new_child("strategy_policy");
        for (name, mp) in [
            ("mnemonic_policy", &sp.mnemonic_policy),
            ("dynamic_remote_policy", &sp.dynamic_remote_policy),
            ("dynamic_local_policy", &sp.dynamic_local_policy),
        ] {
            if *mp == MnemonicPolicy::default() {
                continue;
            }
            let mut m = spm.new_child(name);
            for a in &mp.default_allowlist {
                m.set_str("default_allowlist", a.clone());
            }
            for e in &mp.strategy_allowlist {
                let mut sm = m.new_child("strategy_allowlist");
                sm.set_str("mnemonic", e.mnemonic.clone());
                for st in &e.strategies {
                    sm.set_str("strategy", st.clone());
                }
                m.set_msg("strategy_allowlist", sm);
            }
            spm.set_msg(name, m);
        }
        out.set_msg("strategy_policy", spm);
    }
    out
}

/// `TargetCompleteEvent.newFile` for one output or source artifact.
fn artifact_file_msg(execroot: &str, a: &zel_analysis::Artifact) -> zel_proto::dynamic::Msg {
    let p = a.exec_path.path_string().to_string();
    let (prefix, rest) = if a.is_source {
        split_source_exec_path(&p)
    } else {
        split_exec_path(&p)
    };
    let mut full_path = format!("{execroot}/{p}");
    if a.is_source {
        // The URI of a source file is its real location, not the symlink under the execroot.
        full_path = resolve_execroot_link(execroot, &p);
    }
    if a.is_tree_artifact {
        BepBuilder::file_without_uri(&rest, &prefix)
    } else if a.is_unresolved_symlink {
        let target = std::fs::read_link(&full_path)
            .ok()
            .map(|t| t.to_string_lossy().into_owned())
            .unwrap_or_default();
        BepBuilder::symlink_file(&rest, &prefix, &target)
    } else {
        let (len, dig) = match zel_util::sha256::hash_file(std::path::Path::new(&full_path)) {
            Ok((bytes_len, hex)) => (Some(bytes_len as i64), Some(hex)),
            Err(_) => (None, None),
        };
        BepBuilder::file(&rest, &full_path, &prefix, len, dig.as_deref())
    }
}

/// The nested set of a group as `File` messages, when the depset the group was declared with holds
/// exactly the group's files; `None` falls back to one flat set.
fn nested_file_msgs(
    execroot: &str,
    set: &zel_analysis::NestedArtifacts,
    group_paths: &HashSet<&str>,
) -> Option<bep::NestedFiles> {
    fn collect<'a>(
        n: &'a zel_analysis::NestedArtifacts,
        out: &mut HashSet<&'a str>,
        seen: &mut HashSet<u64>,
    ) {
        // A shared node is walked once, however many parents reach it.
        if !seen.insert(n.id) {
            return;
        }
        for a in &n.direct {
            out.insert(a.exec_path.path_string());
        }
        for t in &n.transitive {
            collect(t, out, seen);
        }
    }
    fn build(
        execroot: &str,
        n: &zel_analysis::NestedArtifacts,
        memo: &mut std::collections::HashMap<u64, std::sync::Arc<bep::NestedFiles>>,
    ) -> std::sync::Arc<bep::NestedFiles> {
        if let Some(done) = memo.get(&n.id) {
            return done.clone();
        }
        let node = std::sync::Arc::new(bep::NestedFiles {
            id: n.id,
            direct: n
                .direct
                .iter()
                .map(|a| artifact_file_msg(execroot, a))
                .collect(),
            transitive: n
                .transitive
                .iter()
                .map(|t| build(execroot, t, memo))
                .collect(),
        });
        memo.insert(n.id, node.clone());
        node
    }
    let mut paths = HashSet::new();
    collect(set, &mut paths, &mut HashSet::new());
    if &paths != group_paths {
        return None;
    }
    let root = build(execroot, set, &mut Default::default());
    Some((*root).clone())
}

/// Parsed options as `OptionsUtils` renders them: the canonical form of every non-hidden option
/// (`--flag` / `--noflag` for booleans, `--name=value` otherwise), ordered by option priority
/// (`OptionsParserImpl.asCompleteListOfParsedOptions` sorts stably by priority). Expansion children and
/// implicit requirements are included, and so is every occurrence of a repeated option (overridden
/// ones too); Starlark flags are not native parsed options. `escape` shell-escapes
/// the values (`asShellEscapedString`); `explicit_only` keeps what the user wrote
/// (`asListOfExplicitOptions`).
fn parsed_option_args(
    parsed: &zel_options::parser::ParsedCommandOptions,
    escape: bool,
    explicit_only: bool,
) -> Vec<String> {
    use zel_options::tags::OptionMetadataTag as Tag;
    let mut entries: Vec<(&zel_options::priority::OptionPriority, String)> = Vec::new();
    for o in &parsed.parsed_occurrences {
        let def = o.definition;
        if def.metadata_tags.contains(&Tag::Hidden) || def.metadata_tags.contains(&Tag::Internal) {
            continue;
        }
        // Explicit: written by the user on the command line itself (not rc-sourced, an expansion
        // child or an implicit requirement). rc options carry `RcFile` priority.
        if explicit_only
            && !(o.explicit
                && o.priority.category == zel_options::priority::PriorityCategory::CommandLine)
        {
            continue;
        }
        let form = match (&o.bool_value, &o.value) {
            (Some(on), _) => format!("--{}{}", if *on { "" } else { "no" }, def.name),
            (None, Some(v)) => format!(
                "--{}={}",
                def.name,
                if escape {
                    crate::shell_escape_word(v)
                } else {
                    v.clone()
                }
            ),
            (None, None) => format!("--{}", def.name),
        };
        entries.push((&o.priority, form));
    }
    entries.sort_by(|a, b| a.0.cmp(b.0));
    entries.into_iter().map(|(_, s)| s).collect()
}

/// `OptionsUtils.asShellEscapedString` over the parsed options (`BuildStarted.options_description`).
pub(crate) fn options_description(parsed: &zel_options::parser::ParsedCommandOptions) -> String {
    parsed_option_args(parsed, true, false).join(" ")
}

/// `OptionsUtils.asArgumentList` for the startup options the client sent (`--name[=value]`,
/// `--noname`): the non-hidden ones in their canonical, unescaped form.
fn startup_option_args(raw: &[String]) -> Vec<String> {
    use zel_options::tags::OptionMetadataTag as Tag;
    use zel_options::types::OptionType;
    let defs = zel_options::flag_tables::get_startup_options_map();
    let mut out = Vec::new();
    for o in raw {
        let Some(body) = o.strip_prefix("--") else {
            continue;
        };
        let (name, value) = match body.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (body, None),
        };
        let (def, negated) = match defs.get(name) {
            Some(d) => (*d, false),
            None => match name.strip_prefix("no").and_then(|n| defs.get(n)) {
                Some(d) => (*d, true),
                None => continue,
            },
        };
        if def.metadata_tags.contains(&Tag::Hidden) || def.metadata_tags.contains(&Tag::Internal) {
            continue;
        }
        if def.option_type == OptionType::Boolean {
            let off = negated || matches!(value, Some("0" | "false" | "no"));
            out.push(format!("--{}{}", if off { "no" } else { "" }, def.name));
        } else {
            out.push(match value {
                Some(v) => format!("--{}={v}", def.name),
                None => format!("--{}", def.name),
            });
        }
    }
    out
}

fn split_source_exec_path(p: &str) -> (Vec<String>, String) {
    let parts: Vec<&str> = p.split('/').collect();
    if parts.len() > 2 && (parts[0] == "external" || parts[0] == "..") {
        (
            parts[..2]
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            parts[2..].join("/"),
        )
    } else {
        (Vec::new(), p.to_string())
    }
}

fn split_exec_path(p: &str) -> (Vec<String>, String) {
    let parts: Vec<&str> = p.split('/').collect();
    if parts.len() > 3 && parts[0] == "bazel-out" {
        (
            parts[..3]
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            parts[3..].join("/"),
        )
    } else {
        (Vec::new(), p.to_string())
    }
}

struct BepRemoteSource<'a>(&'a ParsedCommandOptions);

impl zel_remote::options::OptionSource for BepRemoteSource<'_> {
    fn last(&self, name: &str) -> Option<String> {
        if name == "digest_function" {
            return Some(
                zel_exec::digest::server_digest_function()
                    .name()
                    .replace('-', ""),
            );
        }
        opt_last(self.0, name)
    }
    fn all(&self, name: &str) -> Vec<String> {
        opt_all(self.0, name)
    }
}

/// Lists the regular files below `root` (following symlinks) with digests, sorted by relative
/// path. A symlink back to a directory that is currently being walked is skipped, but a
/// directory reachable by several non-cyclic paths is listed under each. `None` when a directory
/// cannot be read or the tree is implausibly deep (a cycle that could not be identified).
/// Whether a spawn runner executes spawns on this machine: not the remote runner, not a
/// cache (`disk cache hit`, `remote cache hit`) and not a deduplicated result.
fn is_local_runner(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with("remote")
        && name != "disk cache hit"
        && name != "deduplicated"
}

fn walk_exec_log_dir(
    root: &std::path::Path,
    digest_fn: &zel_exec::digest::DigestFunction,
) -> Option<Vec<SpawnFile>> {
    const MAX_DEPTH: usize = 128;
    let mut files = Vec::new();
    // Each pending directory carries the identities of the directories above it.
    let mut stack: Vec<(std::path::PathBuf, String, Vec<std::path::PathBuf>)> =
        vec![(root.to_path_buf(), String::new(), Vec::new())];
    while let Some((dir, rel, mut ancestors)) = stack.pop() {
        let identity = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if ancestors.contains(&identity) {
            continue;
        }
        if ancestors.len() >= MAX_DEPTH {
            return None;
        }
        ancestors.push(identity);
        for entry in std::fs::read_dir(&dir).ok()?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel_path = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let p = entry.path();
            match std::fs::metadata(&p) {
                Ok(fm) if fm.is_dir() => stack.push((p, rel_path, ancestors.clone())),
                Ok(fm) if fm.is_file() => {
                    // An unreadable file is still listed, as a top-level input would be.
                    let (hash, size) = match digest_fn.hex_file(&p) {
                        Ok(h) => (h, fm.len() as i64),
                        Err(_) => (String::new(), 0),
                    };
                    files.push(SpawnFile {
                        path: rel_path,
                        hash,
                        size,
                        ..Default::default()
                    });
                }
                _ => {}
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Some(files)
}

fn resolve_bep_file_path(raw: &str, working_dir: Option<&str>) -> String {
    if raw == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return home;
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return std::path::Path::new(&home)
                .join(rest)
                .to_string_lossy()
                .into_owned();
        }
    }
    if std::path::Path::new(raw).is_absolute() {
        return raw.to_string();
    }
    if let Some(wd) = working_dir.filter(|s| !s.is_empty()) {
        return std::path::Path::new(wd)
            .join(raw)
            .to_string_lossy()
            .into_owned();
    }
    raw.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_runners_that_execute_here_report_the_local_host() {
        for local in ["local", "worker", "linux-sandbox", "processwrapper-sandbox"] {
            assert!(is_local_runner(local), "{local}");
        }
        for other in [
            "",
            "remote",
            "remote cache hit",
            "disk cache hit",
            "deduplicated",
        ] {
            assert!(!is_local_runner(other), "{other}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn exec_log_dir_walk_terminates_on_symlink_cycles() {
        let root = std::env::temp_dir().join(format!("zel-dirwalk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/f.txt"), "hi").unwrap();
        std::os::unix::fs::symlink(&root, root.join("a/b/loop")).unwrap();
        let files = walk_exec_log_dir(&root, &zel_exec::digest::server_digest_function())
            .expect("readable");
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, "a/b/f.txt");
        // A non-cyclic alias of an already-listed directory is listed too.
        std::fs::remove_file(root.join("a/b/loop")).unwrap();
        std::os::unix::fs::symlink(root.join("a/b"), root.join("a/alias")).unwrap();
        let files = walk_exec_log_dir(&root, &zel_exec::digest::server_digest_function())
            .expect("readable");
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a/alias/f.txt", "a/b/f.txt"]);
        std::os::unix::fs::symlink(&root, root.join("a/b/loop")).unwrap();
        assert!(walk_exec_log_dir(
            &root.join("missing"),
            &zel_exec::digest::server_digest_function()
        )
        .is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn critical_path_item_is_stripped_from_elapsed_time_lines() {
        assert_eq!(
            strip_critical_path_item(
                "INFO: Found 1 target...\nINFO: Elapsed time: 1.234s, Critical Path: 0.50s\nINFO: 3 processes.\n"
            ),
            "INFO: Found 1 target...\nINFO: Elapsed time: 1.234s\nINFO: 3 processes.\n"
        );
        assert_eq!(
            strip_critical_path_item("INFO: Elapsed time: 2.000s, Critical Path: 0.00s"),
            "INFO: Elapsed time: 2.000s"
        );
        assert_eq!(strip_critical_path_item("other\n"), "other\n");
    }

    #[test]
    fn execution_graph_dump_links_actions_through_their_inputs() {
        fn span(desc: &str, deps: &[usize]) -> ActionSpan {
            ActionSpan {
                start_ns: 0,
                end_ns: 0,
                start_millis: 1000,
                end_millis: 1250,
                is_local_spawn: true,
                cache_hit: false,
                mnemonic: "Genrule".into(),
                runner: "local".into(),
                description: desc.into(),
                target_label: "//a:b".into(),
                deps: deps.to_vec(),
                outputs: Vec::new(),
            }
        }
        let spans = [span("first", &[]), span("second", &[0])];
        let nodes = |deps| {
            let bytes = execution_graph_dump(&spans, deps);
            let mut out = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                let (len, n) = (bytes[i] as usize, 1);
                out.push(bytes[i + n..i + n + len].to_vec());
                i += n + len;
            }
            out
        };
        let with_edges = nodes(ExecutionGraphDeps::All);
        assert_eq!(with_edges.len(), 2);
        let contains = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
        assert!(contains(&with_edges[1], b"second"));
        // `dependent_index` (packed field 6) = [0], and the node's own index (field 2) = 1.
        assert!(contains(&with_edges[1], &[0x32, 0x01, 0x00]));
        assert!(contains(&with_edges[1], &[0x10, 0x01]));
        // Without dependency info there is neither an index nor an edge.
        let none = nodes(ExecutionGraphDeps::None);
        assert!(!contains(&none[1], &[0x32, 0x01, 0x00]));
    }

    #[test]
    fn stats_summary_reorders_the_elapsed_time_and_drops_the_action_count() {
        let env = Default::default();
        let ob = std::env::temp_dir()
            .join(format!("zel-obs-stats-unit-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let parsed = ParsedCommandOptions::parse_for_command(
            "build",
            &["--experimental_stats_summary".to_string()],
        )
        .unwrap();
        let obs = BuildObserver::new_with_fallback_invocation_id(
            Some(&parsed),
            "build",
            &ob,
            "",
            "",
            None,
            &env,
        );
        // The elapsed time is withheld until the process summary (possibly in a later chunk).
        let first = obs.without_critical_path(
            "INFO: Found 1 target...\nINFO: Elapsed time: 2.500s, Critical Path: 0.10s\n",
        );
        assert_eq!(first, "INFO: Found 1 target...\n");
        let second = obs.without_critical_path(
            "INFO: 1 process: 1 internal.\nINFO: Build completed successfully, 1 total action\n",
        );
        assert_eq!(
            second,
            "INFO: 1 process: 1 internal.\n\
             INFO: Total action wall time 0.00s\n\
             INFO: Elapsed time 2.50s (preparation 2.50s, execution 0.00s)\n\
             INFO: Build completed successfully\n"
        );
        assert!(is_process_summary("INFO: 0 processes."));
        assert!(!is_process_summary("INFO: Found 1 target..."));
    }

    #[test]
    fn watchdog_wait_times_back_off_unless_interval_is_set() {
        assert_eq!(watchdog_wait_time(0, 0), 10);
        assert_eq!(watchdog_wait_time(0, 10), 30);
        assert_eq!(watchdog_wait_time(0, 30), 60);
        assert_eq!(watchdog_wait_time(0, 60), 60);
        assert_eq!(watchdog_wait_time(7, 0), 7);
        assert_eq!(watchdog_wait_time(7, 7), 7);
    }

    #[test]
    fn exec_path_splitting() {
        assert_eq!(
            split_exec_path("bazel-out/k8-fastbuild/bin/pkg/a.o"),
            (
                vec!["bazel-out".into(), "k8-fastbuild".into(), "bin".into()],
                "pkg/a.o".to_string()
            )
        );
        assert_eq!(
            split_exec_path("pkg/a.cc"),
            (vec![], "pkg/a.cc".to_string())
        );
    }

    #[test]
    fn config_ids_are_stable_hex() {
        assert_eq!(config_id("k8", "fastbuild").len(), 32);
        assert_eq!(config_id("k8", "opt"), config_id("k8", "opt"));
        assert_ne!(config_id("k8", "opt"), config_id("k8", "dbg"));
    }

    fn runtime(root: &std::path::Path, ws: &std::path::Path) -> crate::ServerRuntime {
        use zel_vfs::LocalFileSystem;
        let fs: Arc<dyn FileSystem> = Arc::new(LocalFileSystem::default());
        let dirs = crate::ServerDirectories {
            workspace_dir: PathFragment::create(ws.to_str().unwrap()),
            output_base: PathFragment::create(root.join("ob").to_str().unwrap()),
            install_base: PathFragment::create(root.join("ib").to_str().unwrap()),
            output_user_root: PathFragment::create(root.join("ur").to_str().unwrap()),
        };
        crate::ServerRuntime::new(dirs, fs, 1)
    }

    fn run(rt: &crate::ServerRuntime, args: &[&str]) -> (i32, String, String) {
        let req = zel_proto::command_server::RunRequest {
            cookie: "c".into(),
            arg: args.iter().map(|a| a.as_bytes().to_vec()).collect(),
            client_description: "t".into(),
            ..Default::default()
        };
        let r = rt.dispatch_command(&req, "r");
        (
            r.exit_code,
            String::from_utf8_lossy(&r.standard_error).to_string(),
            String::from_utf8_lossy(&r.standard_output).to_string(),
        )
    }

    /// End to end: a real build with colour, all three BEP files and a gzip profile, followed by
    /// `BazelBuildEventServiceModule.ALLOWED_COMMANDS`: `query`, `cquery`, `aquery` and `fetch`
    /// stream a BEP too, and without a BEP flag their output is untouched.
    #[cfg(unix)]
    #[test]
    fn query_commands_write_a_bep_file_when_requested() {
        let root = std::env::temp_dir().join(format!("zel-obs-q-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("p")).unwrap();
        std::fs::write(ws.join("WORKSPACE"), "workspace(name = \"w\")\n").unwrap();
        std::fs::write(
            ws.join("p/BUILD"),
            "genrule(name='ok', outs=['ok.txt'], cmd='echo hi > $@')\n",
        )
        .unwrap();
        let rt = runtime(&root, &ws);
        let (code, plain_err, plain_out) = run(&rt, &["query", "--noenable_bzlmod", "//p:ok"]);
        assert_eq!(code, 0, "{plain_err}");
        let bep = root.join("q.json");
        let (code, err, out) = run(
            &rt,
            &[
                "query",
                "--noenable_bzlmod",
                &format!("--build_event_json_file={}", bep.display()),
                "//p:ok",
            ],
        );
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, plain_out);
        assert_eq!(
            err,
            "INFO: Build Event Protocol files produced successfully.\n"
        );
        assert_eq!(plain_err, "");
        assert!(out.contains("//p:ok"), "{out}");
        let json = std::fs::read_to_string(&bep).unwrap();
        let lines: Vec<&str> = json.lines().collect();
        assert!(lines[0].contains("\"started\""), "{}", lines[0]);
        assert!(
            lines.last().unwrap().contains("\"lastMessage\":true"),
            "{json}"
        );
        for needle in [
            "\"buildFinished\"",
            "\"unstructuredCommandLine\"",
            "\"command\":\"query\"",
        ] {
            assert!(json.contains(needle), "missing {needle} in {json}");
        }
    }

    /// `analyze-profile` on that profile.
    #[cfg(unix)]
    #[test]
    fn bep_reports_source_files_of_filegroups() {
        let root = std::env::temp_dir().join(format!("zel-obs-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("p")).unwrap();
        std::fs::write(ws.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        std::fs::write(ws.join("p/src.txt"), "hello").unwrap();
        std::fs::write(
            ws.join("p/BUILD"),
            "filegroup(name='fg', srcs=['src.txt'])\n",
        )
        .unwrap();
        let rt = runtime(&root, &ws);
        let bep = root.join("bep.json").to_str().unwrap().to_string();
        let (code, err, _) = run(
            &rt,
            &["build", &format!("--build_event_json_file={bep}"), "//p:fg"],
        );
        assert_eq!(code, 0, "{err}");
        let json = std::fs::read_to_string(&bep).unwrap();
        assert!(
            json.contains("\"name\":\"p/src.txt\""),
            "source file missing from the named set: {json}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn critical_path_log_text_lists_components() {
        assert_eq!(
            aggregated_critical_path_text(0, &[]),
            "Critical Path: 0.00s, Remote (N/A of the time): [queue: N/A, setup: N/A, process: N/A]"
        );
        assert_eq!(
            aggregated_critical_path_text(
                1_500_000_000,
                &["1.00s action 'b'".to_string(), "0.50s action 'a'".to_string()]
            ),
            "Critical Path: 1.50s, Remote (0.00% of the time): [queue: 0.00%, setup: 0.00%, process: 0.00%]\n  1.00s action 'b'\n  0.50s action 'a'"
        );
    }

    #[test]
    fn build_started_reports_options_description() {
        let root = std::env::temp_dir().join(format!("zel-obs-od-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("p")).unwrap();
        std::fs::write(ws.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        std::fs::write(ws.join("p/BUILD"), "filegroup(name='fg')\n").unwrap();
        let rt = runtime(&root, &ws);
        let bep = root.join("bep.json").to_str().unwrap().to_string();
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                &format!("--build_event_json_file={bep}"),
                "--keep_going",
                "--nocheck_visibility",
                "--copt=-Wa",
                "--copt=-Wb",
                "--compilation_mode=opt",
                "--compilation_mode=dbg",
                "--experimental_spawn_scheduler",
                "--platform_suffix=a b",
                "--rc_source=/x/.bazelrc",
                "--default_override=0:build=--linkopt=-Wrc",
                "//p:fg",
            ],
        );
        assert_eq!(code, 0, "{err}");
        let json = std::fs::read_to_string(&bep).unwrap();
        for want in [
            "--spawn_strategy\\u003ddynamic",
            "--keep_going",
            "--nocheck_visibility",
            "--copt\\u003d-Wa --copt\\u003d-Wb",
            "--platform_suffix\\u003d\\u0027a b\\u0027",
        ] {
            assert!(
                json.lines().next().unwrap().contains(want),
                "BuildStarted.optionsDescription lacks {want}: {json}"
            );
        }
        // `GotOptionsEvent`: `cmd_line` holds every parsed option (expansion children included),
        // `explicit_cmd_line` only what the user wrote.
        let parsed_line = json
            .lines()
            .find(|l| l.starts_with("{\"id\":{\"optionsParsed\""))
            .expect("OptionsParsed event");
        let (cmd, explicit) = parsed_line.split_once("\"explicitCmdLine\"").unwrap();
        assert!(
            cmd.contains("\"--spawn_strategy\\u003ddynamic\""),
            "{parsed_line}"
        );
        // Every occurrence is listed, overridden ones too.
        assert!(
            cmd.contains("\"--compilation_mode\\u003dopt\",\"--compilation_mode\\u003ddbg\""),
            "{parsed_line}"
        );
        assert!(
            cmd.contains("\"--platform_suffix\\u003da b\""),
            "{parsed_line}"
        );
        assert!(cmd.contains("--linkopt\\u003d-Wrc"), "{parsed_line}");
        assert!(!explicit.contains("-Wrc"), "{parsed_line}");
        assert!(
            explicit.contains("\"--experimental_spawn_scheduler\""),
            "{parsed_line}"
        );
        assert!(
            !explicit.contains("\"--spawn_strategy\\u003ddynamic\""),
            "{parsed_line}"
        );
        assert!(
            parsed_line.contains("\"invocationPolicy\":{}"),
            "{parsed_line}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn invocation_policy_converts_to_the_proto() {
        assert_eq!(invocation_policy_msg("").to_json(), "{}");
        let policy = "flag_policies { flag_name: \"keep_going\" commands: \"test\" \
            set_value { flag_value: \"true\" behavior: FINAL_VALUE_IGNORE_OVERRIDES } } \
            flag_policies { flag_name: \"compilation_mode\" \
            allow_values { allowed_values: \"opt\" allowed_values: \"dbg\" new_value: \"dbg\" } \
            custom_error_message: \"no fastbuild\" } \
            flag_policies { flag_name: \"jobs\" use_default {} } \
            strategy_policy { mnemonic_policy { default_allowlist: \"local\" \
            strategy_allowlist { mnemonic: \"CppCompile\" strategy: \"sandboxed\" } } }";
        let json = invocation_policy_msg(policy).to_json();
        for want in [
            "\"flagName\":\"keep_going\"",
            "\"commands\":[\"test\"]",
            "\"setValue\":{\"flagValue\":[\"true\"],\"behavior\":\"FINAL_VALUE_IGNORE_OVERRIDES\"}",
            "\"allowValues\":{\"allowedValues\":[\"opt\",\"dbg\"],\"newValue\":\"dbg\"}",
            "\"customErrorMessage\":\"no fastbuild\"",
            "\"flagName\":\"jobs\",\"useDefault\":{}",
            "\"strategyPolicy\":{\"mnemonicPolicy\":{\"defaultAllowlist\":[\"local\"],\"strategyAllowlist\":[{\"mnemonic\":\"CppCompile\",\"strategy\":[\"sandboxed\"]}]}}",
        ] {
            assert!(json.contains(want), "lacks {want}: {json}");
        }
    }

    #[test]
    fn build_produces_ui_bep_profile_and_analysis() {
        let root = std::env::temp_dir().join(format!("zel-obs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("p")).unwrap();
        std::fs::write(ws.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        std::fs::write(
            ws.join("p/BUILD"),
            "genrule(name='ok', outs=['ok.txt'], cmd='echo hi > $@', tags=['mytag'])\ngenrule(name='bad', outs=['bad.txt'], cmd='exit 3')\n",
        )
        .unwrap();
        let rt = runtime(&root, &ws);
        let r = |n: &str| root.join(n).to_str().unwrap().to_string();
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                "--color=yes",
                "--curses=no",
                &format!("--build_event_json_file={}", r("bep.json")),
                &format!("--build_event_binary_file={}", r("bep.bin")),
                &format!("--build_event_text_file={}", r("bep.txt")),
                &format!("--profile={}", r("prof.gz")),
                "--build_event_publish_all_actions",
                &format!("--execution_log_compact_file={}", r("exec.zst")),
                "//p:ok",
            ],
        );
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("\x1b[32mINFO: \x1b[0mAnalyzed target //p:ok (6 packages loaded, 1 target configured)."), "{err:?}");
        assert!(
            err.contains("Build completed successfully, 2 total actions"),
            "{err}"
        );

        // BEP JSON: well-formed DAG, started first, last message set, outputs reported.
        let json = std::fs::read_to_string(root.join("bep.json")).unwrap();
        let lines: Vec<&str> = json.lines().collect();
        assert!(lines[0].starts_with("{\"id\":{\"started\":{}},\"children\":[{\"progress\":{}},{\"unstructuredCommandLine\":{}},{\"structuredCommandLine\":{\"commandLineLabel\":\"original\"}}"), "{}", lines[0]);
        assert!(
            lines.last().unwrap().contains("\"lastMessage\":true"),
            "{}",
            lines.last().unwrap()
        );
        for needle in [
            "\"buildFinished\":{}",
            "\"targetCompleted\":{\"label\":\"//p:ok\"",
            "\"namedSet\":{\"id\":\"0\"}",
            "\"name\":\"p/ok.txt\"",
            "\"pathPrefix\":[\"bazel-out\"",
            "\"configured\":{\"targetKind\":\"genrule rule\",\"tag\":[\"mytag\"]}",
            "\"exitCode\":{\"name\":\"SUCCESS\"}",
            "\"expanded\":{}",
            "\"configuration\":{\"mnemonic\":\"",
            "\"buildMetrics\":{\"actionSummary\":{",
            "\"name\":\"elapsed time\"",
            "\"name\":\"critical path\"",
            "\"name\":\"process stats\"",
            "\"name\":\"command.profile.gz\"",
            "\"name\":\"execution_log.binpb.zst\"",
        ] {
            assert!(json.contains(needle), "missing {needle} in {json}");
        }
        // publish_all_actions: the successful genrule is reported as an ActionExecuted event whose
        // id names the primary output.
        assert!(
            json.contains("\"actionCompleted\":{\"primaryOutput\":\"bazel-out/"),
            "{json}"
        );
        assert!(
            json.contains("\"action\":{\"success\":true,\"primaryOutput\":{\"uri\":\"file://")
                && json.contains("\"type\":\"Genrule\""),
            "{json}"
        );
        // Execution log: a zstd-framed compact log.
        let z = std::fs::read(root.join("exec.zst")).unwrap();
        let raw = zel_events::exec_log::zstd_unstore(&z).unwrap();
        assert!(!raw.is_empty());
        // Every event decodes from the binary stream and matches the JSON stream one-to-one.
        let bin = std::fs::read(root.join("bep.bin")).unwrap();
        let mut pos = 0;
        let mut n = 0;
        while pos < bin.len() {
            let len = zel_proto::wire::decode_varint(&bin, &mut pos).unwrap() as usize;
            let m = zel_proto::dynamic::Msg::decode(
                "build_event_stream.BuildEvent",
                &bin[pos..pos + len],
            )
            .unwrap();
            assert_eq!(m.to_json(), lines[n]);
            pos += len;
            n += 1;
        }
        assert_eq!(n, lines.len());
        let text = std::fs::read_to_string(root.join("bep.txt")).unwrap();
        assert!(
            text.starts_with(
                "event {\nid {\n  started {\n  }\n}\nchildren {\n  progress {\n  }\n}"
            ),
            "{text}"
        );
        assert_eq!(text.matches("event {\n").count(), lines.len());

        // Profile: gzip, analyzable.
        let prof = std::fs::read(root.join("prof.gz")).unwrap();
        assert_eq!(&prof[..2], &[0x1f, 0x8b]);
        // Counter lanes use Bazel's series names and Catapult colors; flag-gated lanes that are
        // off by default (pressure stall, Skyframe counts) are absent.
        let trace = String::from_utf8(zel_util::deflate::gunzip(&prof).unwrap()).unwrap();
        for (lane, series, cname) in [
            ("CPU usage (Bazel)", "cpu", "good"),
            ("Memory usage (Bazel)", "memory", "olive"),
            ("System load average", "load", "generic_work"),
            (
                "Total worker memory usage",
                "workers memory",
                "rail_animation",
            ),
        ] {
            let event = trace
                .lines()
                .find(|e| e.contains(&format!("\"name\":\"{lane}\"")))
                .unwrap_or_else(|| {
                    panic!(
                        "missing counter lane {lane}: {}",
                        &trace[..trace.len().min(3000)]
                    )
                });
            assert!(
                event.contains(&format!("\"cname\":\"{cname}\"")),
                "{lane}: {event}"
            );
            // Zero-valued buckets before the first non-zero sample have empty `args`, and how many
            // there are depends on sampler timing (on slow runners the first bucket is often
            // empty), so look at the whole lane rather than only its first event.
            if series == "memory" {
                assert!(
                    trace
                        .lines()
                        .any(|e| e.contains(&format!("\"name\":\"{lane}\""))
                            && e.contains(&format!("\"{series}\":"))),
                    "{lane}: no sample with a value: {}",
                    &trace[..trace.len().min(3000)]
                );
            }
        }
        assert!(!trace.contains("pressure stall level"), "{trace}");
        assert!(!trace.contains("SkyFunction ("), "{trace}");
        let (code, err, _) = run(&rt, &["analyze-profile", &r("prof.gz")]);
        assert_eq!(code, 2);
        assert!(err.contains("Command 'analyze-profile' not found"), "{err}");
        let (code, err, _) = run(&rt, &["analyze-profile"]);
        assert_eq!(code, 2);
        assert!(err.contains("Command 'analyze-profile' not found"), "{err}");

        // A failing build: BEP records the failure and the exit code; colour applies to ERROR.
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                "--color=yes",
                &format!("--build_event_json_file={}", r("bad.json")),
                "//p:bad",
            ],
        );
        assert_eq!(code, 1, "{err}");
        assert!(err.contains("\x1b[31m\x1b[1mERROR: \x1b[0m"), "{err:?}");
        let bad = std::fs::read_to_string(root.join("bad.json")).unwrap();
        assert!(
            bad.contains("\"exitCode\":{\"name\":\"BUILD_FAILURE\",\"code\":1}"),
            "{bad}"
        );
        // The failed build's BuildFinished carries the derived FailureDetail.
        assert!(bad.contains("\"failureDetail\":{\"message\":"), "{bad}");
        assert!(
            bad.contains("\"spawn\":{\"code\":\"NON_ZERO_EXIT\"}"),
            "{bad}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn profile_counter_lanes_follow_collection_flags() {
        let root = std::env::temp_dir().join(format!("zel-obs-prof-flags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("p")).unwrap();
        std::fs::write(ws.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        std::fs::write(
            ws.join("p/BUILD"),
            "genrule(name='ok', outs=['ok.txt'], cmd='echo hi > $@')\n",
        )
        .unwrap();
        let rt = runtime(&root, &ws);
        let prof = root.join("prof.gz");
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                "--curses=no",
                &format!("--profile={}", prof.to_str().unwrap()),
                "--noexperimental_collect_load_average_in_profiler",
                "--noexperimental_collect_system_network_usage",
                "--noexperimental_collect_worker_data_in_profiler",
                "--experimental_collect_skyframe_counts_in_profiler",
                "--experimental_collect_resource_estimation",
                "//p:ok",
            ],
        );
        assert_eq!(code, 0, "{err}");
        let trace =
            String::from_utf8(zel_util::deflate::gunzip(&std::fs::read(&prof).unwrap()).unwrap())
                .unwrap();
        for lane in [
            "CPU usage (Bazel)",
            "Memory usage (Bazel)",
            "CPU usage estimation",
            "Memory usage estimation",
        ] {
            assert!(
                trace.contains(&format!("\"name\":\"{lane}\"")),
                "missing counter lane {lane}"
            );
        }
        assert!(
            trace.contains("\"name\":\"SkyFunction ("),
            "missing Skyframe lanes"
        );
        // Disabled collectors emit no lanes at all.
        for lane in [
            "System load average",
            "Network Down usage (total)",
            "Network Up usage (total)",
            "Total worker memory usage",
        ] {
            assert!(
                !trace.contains(&format!("\"name\":\"{lane}\"")),
                "unexpected counter lane {lane}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn bep_bytestream_end_to_end_build_and_test() {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(bep_bytestream_end_to_end_build_and_test_body)
            .unwrap()
            .join()
            .unwrap();
    }

    #[cfg(unix)]
    fn bep_bytestream_end_to_end_build_and_test_body() {
        let root = std::env::temp_dir().join(format!("zel-obs-bs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("p")).unwrap();
        std::fs::write(ws.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        std::fs::write(
            ws.join("p/defs.bzl"),
            concat!(
                "def _t_impl(ctx):\n",
                "    exe = ctx.actions.declare_file(ctx.label.name + '.sh')\n",
                "    ctx.actions.write(exe, '#!/bin/sh\\necho test-run-ok\\nexit 0\\n', is_executable = True)\n",
                "    return [DefaultInfo(executable = exe)]\n",
                "my_test = rule(implementation = _t_impl, test = True)\n",
            ),
        )
        .unwrap();
        std::fs::write(
            ws.join("p/BUILD"),
            concat!(
                "load('//p:defs.bzl', 'my_test')\n",
                "genrule(name='out', outs=['out.txt'], cmd='printf gen-payload > $@')\n",
                "my_test(name='ok_test')\n",
            ),
        )
        .unwrap();

        let rt = runtime(&root, &ws);
        let r = |n: &str| root.join(n).to_str().unwrap().to_string();

        // 1. Even without a remote prefix, `NamedSetOfFiles` populates `digest` and `length`
        //    (`TargetCompleteEvent.newFile`).
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                &format!("--build_event_json_file={}", r("local_bep.json")),
                "//p:out",
            ],
        );
        assert_eq!(code, 0, "{err}");
        let local_bep = std::fs::read_to_string(root.join("local_bep.json")).unwrap();
        let expected_hash = zel_util::sha256::hex_digest(b"gen-payload");
        assert!(
            local_bep.contains(&format!("\"digest\":\"{expected_hash}\"")),
            "{local_bep}"
        );
        assert!(local_bep.contains("\"length\":\"11\""), "{local_bep}");

        // 2. With `--remote_bytestream_uri_prefix`, `NamedSetOfFiles`, `ActionExecuted`,
        //    `TestResult`, and `TestSummary` all emit `bytestream://` URIs and zero `file://` URIs.
        let (code, err, _) = run(
            &rt,
            &[
                "test",
                "--nocache_test_results",
                "--build_event_publish_all_actions",
                "--remote_bytestream_uri_prefix=cas.example.com:9092/main",
                &format!("--build_event_json_file={}", r("remote_bep.json")),
                "//p:out",
                "//p:ok_test",
            ],
        );
        assert_eq!(code, 0, "{err}");
        let remote_bep = std::fs::read_to_string(root.join("remote_bep.json")).unwrap();
        assert!(
            remote_bep.contains(&format!(
                "bytestream://cas.example.com:9092/main/blobs/{expected_hash}/11"
            )),
            "{remote_bep}"
        );
        assert!(!remote_bep.contains("file://"), "{remote_bep}");
        let mut saw_action_bs = false;
        let mut saw_test_result_bs = false;
        let mut saw_test_summary_bs = false;
        for line in remote_bep.lines() {
            if line.contains("\"action\":{") && line.contains("\"type\":\"Genrule\"") {
                saw_action_bs |= line.contains(
                    &format!(
                        "\"primaryOutput\":{{\"uri\":\"bytestream://cas.example.com:9092/main/blobs/{expected_hash}/11\"}}"
                    ),
                );
            }
            if line.contains("\"testResult\":{") {
                saw_test_result_bs |=
                    line.contains("bytestream://cas.example.com:9092/main/blobs/");
            }
            if line.contains("\"testSummary\":{") {
                saw_test_summary_bs |=
                    line.contains("bytestream://cas.example.com:9092/main/blobs/");
            }
        }
        assert!(
            saw_action_bs,
            "ActionExecuted missing bytestream primaryOutput: {remote_bep}"
        );
        assert!(
            saw_test_result_bs,
            "TestResult missing bytestream testActionOutput: {remote_bep}"
        );
        assert!(
            saw_test_summary_bs,
            "TestSummary missing bytestream log: {remote_bep}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn is_valid_uuid_v4(s: &str) -> bool {
        let bytes = s.as_bytes();
        if bytes.len() != 36 {
            return false;
        }
        for (i, &b) in bytes.iter().enumerate() {
            match i {
                8 | 13 | 18 | 23 => {
                    if b != b'-' {
                        return false;
                    }
                }
                14 => {
                    if b != b'4' {
                        return false;
                    }
                }
                19 => {
                    if !matches!(b, b'8' | b'9' | b'a' | b'b' | b'A' | b'B') {
                        return false;
                    }
                }
                _ => {
                    if !b.is_ascii_hexdigit() {
                        return false;
                    }
                }
            }
        }
        true
    }

    #[test]
    fn uuid_like_generates_distinct_v4_uuids() {
        let mut seen = HashSet::new();
        for _ in 0..16 {
            let id = uuid_like();
            assert!(is_valid_uuid_v4(&id), "not a valid v4 UUID: {id}");
            assert!(seen.insert(id.clone()), "duplicate uuid_like: {id}");
        }
    }

    #[test]
    fn build_observer_unifies_invocation_and_build_request_ids() {
        let env = std::collections::BTreeMap::new();
        let ob = std::env::temp_dir()
            .join(format!("zel-obs-inv-unit-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();

        // 1. Explicit --invocation_id and --build_request_id.
        let exp_inv = "11111111-2222-4333-8444-555555555555";
        let exp_req = "req-aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let parsed = ParsedCommandOptions::parse_for_command(
            "build",
            &[
                format!("--invocation_id={exp_inv}"),
                format!("--build_request_id={exp_req}"),
            ],
        )
        .unwrap();
        let obs = BuildObserver::new_with_fallback_invocation_id(
            Some(&parsed),
            "build",
            &ob,
            "",
            "",
            Some("99999999-9999-4999-8999-999999999999"),
            &env,
        );
        assert_eq!(obs.invocation_id(), exp_inv);
        assert_eq!(obs.reporter.invocation_id(), exp_inv);
        assert_eq!(obs.build_request_id(), exp_req);
        assert_eq!(obs.reporter.build_request_id().as_deref(), Some(exp_req));

        // 2. Empty --invocation_id= falls back to BAZEL_INTERNAL_INVOCATION_ID.
        let env_inv = "22222222-3333-4444-8555-666666666666";
        let parsed_empty =
            ParsedCommandOptions::parse_for_command("build", &["--invocation_id=".to_string()])
                .unwrap();
        let obs_env = BuildObserver::new_with_fallback_invocation_id(
            Some(&parsed_empty),
            "build",
            &ob,
            "",
            "",
            Some(env_inv),
            &env,
        );
        assert_eq!(obs_env.invocation_id(), env_inv);
        assert_eq!(obs_env.reporter.invocation_id(), env_inv);
        assert!(is_valid_uuid_v4(obs_env.build_request_id()));
        assert_eq!(
            obs_env.reporter.build_request_id().as_deref(),
            Some(obs_env.build_request_id())
        );

        // 3. Auto-generated UUID when neither flag nor env var is set.
        let parsed_auto = ParsedCommandOptions::parse_for_command("build", &[]).unwrap();
        let obs_auto = BuildObserver::new_with_fallback_invocation_id(
            Some(&parsed_auto),
            "build",
            &ob,
            "",
            "",
            None,
            &env,
        );
        assert!(is_valid_uuid_v4(obs_auto.invocation_id()));

        // Execution log formats are mutually exclusive and relative paths use the client cwd.
        let both = ParsedCommandOptions::parse_for_command(
            "build",
            &[
                "--execution_log_json_file=a.json".to_string(),
                "--execution_log_compact_file=a.zst".to_string(),
            ],
        )
        .unwrap();
        let obs_both = BuildObserver::new_with_fallback_invocation_id(
            Some(&both),
            "build",
            &ob,
            "",
            "/tmp",
            None,
            &env,
        );
        assert!(obs_both.actions.exec_log.is_none());
        assert!(obs_both
            .take_setup_errors()
            .iter()
            .any(|e| e.contains("Must specify at most one of")));
        let one = ParsedCommandOptions::parse_for_command(
            "build",
            &["--execution_log_json_file=zel_el_cwd_test.json".to_string()],
        )
        .unwrap();
        let cwd = std::env::temp_dir();
        let obs_one = BuildObserver::new_with_fallback_invocation_id(
            Some(&one),
            "build",
            &ob,
            "",
            cwd.to_str().unwrap(),
            None,
            &env,
        );
        assert!(obs_one.actions.exec_log.is_some());
        assert!(cwd.join("zel_el_cwd_test.json").exists());
        let _ = std::fs::remove_file(cwd.join("zel_el_cwd_test.json"));
        let ws = ParsedCommandOptions::parse_for_command(
            "build",
            &["--execution_log_json_file=%workspace%/zel_el_ws_test.json".to_string()],
        )
        .unwrap();
        let obs_ws = BuildObserver::new_with_fallback_invocation_id(
            Some(&ws),
            "build",
            &ob,
            cwd.to_str().unwrap(),
            "/nonexistent-cwd",
            None,
            &env,
        );
        assert!(obs_ws.actions.exec_log.is_some());
        assert!(cwd.join("zel_el_ws_test.json").exists());
        let _ = std::fs::remove_file(cwd.join("zel_el_ws_test.json"));
        assert_eq!(obs_auto.reporter.invocation_id(), obs_auto.invocation_id());
        assert!(is_valid_uuid_v4(obs_auto.build_request_id()));
        assert_eq!(
            obs_auto.reporter.build_request_id().as_deref(),
            Some(obs_auto.build_request_id())
        );
        assert_ne!(obs_auto.invocation_id(), obs_auto.build_request_id());
    }

    #[cfg(unix)]
    #[derive(Clone, Default)]
    struct TestBesServer {
        lifecycle_ids: Arc<std::sync::Mutex<Vec<(String, String)>>>,
        stream_ids: Arc<std::sync::Mutex<Vec<(String, String)>>>,
        lifecycle_rm: Arc<std::sync::Mutex<Vec<zel_proto::reapi::RequestMetadata>>>,
        stream_rm: Arc<std::sync::Mutex<Vec<zel_proto::reapi::RequestMetadata>>>,
    }

    #[cfg(unix)]
    impl TestBesServer {
        fn clear(&self) {
            self.lifecycle_ids.lock().unwrap().clear();
            self.stream_ids.lock().unwrap().clear();
            self.lifecycle_rm.lock().unwrap().clear();
            self.stream_rm.lock().unwrap().clear();
        }

        fn serve_tcp(&self, listener: std::net::TcpListener) {
            let me = self.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let (Ok(r), Ok(w)) = (stream.try_clone(), stream.try_clone()) else {
                        continue;
                    };
                    let me2 = me.clone();
                    let t = zel_remote::transport::Transport {
                        reader: Box::new(r),
                        writer: Box::new(w),
                        shutdown: Box::new(move || {
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                        }),
                    };
                    std::thread::spawn(move || {
                        let Ok((_conn, rx)) = zel_remote::http2::Conn::server_from(
                            t,
                            zel_remote::http2::LocalSettings::default(),
                        ) else {
                            return;
                        };
                        while let Ok(st) = rx.recv() {
                            let me3 = me2.clone();
                            std::thread::spawn(move || me3.handle(st));
                        }
                    });
                }
            });
        }

        fn handle(&self, st: zel_remote::http2::Stream) {
            use zel_proto::dynamic::Msg;
            use zel_remote::grpc::{frame_message, MessageParser};
            use zel_remote::http2::Event;

            let mut headers = Vec::new();
            let mut parser = MessageParser::default();
            let mut msgs = Vec::new();
            loop {
                match st.recv(None) {
                    Ok(Event::Headers(h)) => headers = h,
                    Ok(Event::Data(d)) => {
                        parser.push(&d);
                        while let Ok(Some(m)) = parser.next() {
                            msgs.push(m);
                        }
                    }
                    Ok(Event::End) => break,
                    _ => return,
                }
            }
            let path = headers
                .iter()
                .find(|(k, _)| k == ":path")
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            let rm = decode_request_metadata(&headers);
            let ok_headers = [
                (":status".to_string(), "200".to_string()),
                ("content-type".to_string(), "application/grpc".to_string()),
            ];
            if path.ends_with("/PublishLifecycleEvent") {
                if let Some(m) = msgs.first() {
                    if let Ok(req) =
                        Msg::decode("google.devtools.build.v1.PublishLifecycleEventRequest", m)
                    {
                        if let Some(obe) = req.get_msg("build_event") {
                            if let Some(sid) = obe.get_msg("stream_id") {
                                self.lifecycle_ids.lock().unwrap().push((
                                    sid.get_str("invocation_id").to_string(),
                                    sid.get_str("build_id").to_string(),
                                ));
                            }
                        }
                    }
                }
                if let Some(rm) = rm {
                    self.lifecycle_rm.lock().unwrap().push(rm);
                }
                let _ = st.send_headers(&ok_headers, false);
                let _ = st.send_data(&frame_message(&[]), false, None);
                let _ = st.send_headers(&[("grpc-status".to_string(), "0".to_string())], true);
                return;
            }
            if let Some(rm) = rm {
                self.stream_rm.lock().unwrap().push(rm);
            }
            let _ = st.send_headers(&ok_headers, false);
            for m in &msgs {
                let r = Msg::decode(
                    "google.devtools.build.v1.PublishBuildToolEventStreamRequest",
                    m,
                )
                .unwrap();
                let o = r.get_msg("ordered_build_event").unwrap();
                let seq = o.get_i64("sequence_number");
                let mut resp =
                    Msg::new("google.devtools.build.v1.PublishBuildToolEventStreamResponse");
                resp.set_int("sequence_number", seq);
                if let Some(sid) = o.get_msg("stream_id") {
                    self.stream_ids.lock().unwrap().push((
                        sid.get_str("invocation_id").to_string(),
                        sid.get_str("build_id").to_string(),
                    ));
                    resp.set_msg("stream_id", sid.clone());
                }
                let _ = st.send_data(&frame_message(&resp.encode_to_vec()), false, None);
            }
            let _ = st.send_headers(&[("grpc-status".to_string(), "0".to_string())], true);
        }
    }

    #[cfg(unix)]
    fn decode_request_metadata(
        headers: &[(String, String)],
    ) -> Option<zel_proto::reapi::RequestMetadata> {
        use zel_proto::reapi::{Message, RequestMetadata};
        let raw = headers
            .iter()
            .find(|(k, _)| k == zel_remote::reapi_client::REQUEST_METADATA_HEADER)
            .map(|(_, v)| v.as_str())?;
        let bytes = zel_util::base64_decode(raw).ok()?;
        RequestMetadata::decode(&bytes).ok()
    }

    #[cfg(unix)]
    fn extract_info_invocation_id(stderr: &str) -> String {
        stderr
            .lines()
            .find_map(|l| l.strip_prefix("INFO: Invocation ID: "))
            .map(str::trim)
            .unwrap_or_else(|| panic!("missing 'INFO: Invocation ID:' in stderr:\n{stderr}"))
            .to_string()
    }

    #[cfg(unix)]
    fn extract_bep_started_uuid(bep_json: &str) -> String {
        let first = bep_json
            .lines()
            .next()
            .expect("BEP JSON must contain BuildStarted event");
        let needle = "\"uuid\":\"";
        let start = first
            .find(needle)
            .unwrap_or_else(|| panic!("missing uuid in BuildStarted: {first}"))
            + needle.len();
        let rest = &first[start..];
        let end = rest.find('"').expect("unterminated uuid string");
        rest[..end].to_string()
    }

    #[cfg(unix)]
    #[test]
    fn invocation_id_unified_across_bes_console_reapi_and_commands() {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(invocation_id_unified_across_bes_console_reapi_and_commands_body)
            .unwrap()
            .join()
            .unwrap();
    }

    #[cfg(unix)]
    fn invocation_id_unified_across_bes_console_reapi_and_commands_body() {
        let reapi_listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("SKIPPED: loopback sockets not permitted ({e})");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let reapi_port = reapi_listener.local_addr().unwrap().port();
        if let Err(e) = std::net::TcpStream::connect(("127.0.0.1", reapi_port)) {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                eprintln!("SKIPPED: loopback connect not permitted ({e})");
                return;
            }
            panic!("{e}");
        }
        let bes_listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("SKIPPED: loopback sockets not permitted ({e})");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let bes_port = bes_listener.local_addr().unwrap().port();

        let reapi = zel_remote::fake_server::FakeReapiServer::new();
        reapi.serve_tcp(reapi_listener);
        let bes = TestBesServer::default();
        bes.serve_tcp(bes_listener);

        let root = std::env::temp_dir().join(format!("zel-obs-inv-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("p")).unwrap();
        std::fs::write(ws.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        std::fs::write(
            ws.join("p/defs.bzl"),
            concat!(
                "def _exe_impl(ctx):\n",
                "    exe = ctx.actions.declare_file(ctx.label.name + '.sh')\n",
                "    ctx.actions.run_shell(outputs = [exe], command = 'printf \"#!/bin/sh\\necho ok\\nexit 0\\n\" > ' + exe.path + ' && chmod +x ' + exe.path)\n",
                "    return [DefaultInfo(executable = exe)]\n",
                "my_test = rule(implementation = _exe_impl, test = True)\n",
                "my_bin = rule(implementation = _exe_impl, executable = True)\n",
            ),
        )
        .unwrap();
        std::fs::write(
            ws.join("p/BUILD"),
            concat!(
                "load('//p:defs.bzl', 'my_test', 'my_bin')\n",
                "genrule(name='g_explicit', outs=['g_explicit.txt'], cmd='echo explicit > $@')\n",
                "genrule(name='g_env', outs=['g_env.txt'], cmd='echo env > $@')\n",
                "genrule(name='g_auto1', outs=['g_auto1.txt'], cmd='echo auto1 > $@')\n",
                "genrule(name='g_auto2', outs=['g_auto2.txt'], cmd='echo auto2 > $@')\n",
                "my_test(name='t_auto')\n",
                "my_bin(name='bin_auto')\n",
            ),
        )
        .unwrap();

        let rt = runtime(&root, &ws);
        let bes_flag = format!("--bes_backend=grpc://127.0.0.1:{bes_port}");
        let results_url = "https://bes.example/invocation/";
        let results_flag = format!("--bes_results_url={results_url}");
        let cache_flag = format!("--remote_cache=grpc://127.0.0.1:{reapi_port}");
        let path_for = |n: &str| root.join(n).to_str().unwrap().to_string();

        let assert_all_match = |label: &str,
                                err: &str,
                                bep_path: &str,
                                expected_inv: Option<&str>,
                                expected_req: Option<&str>|
         -> (String, String) {
            let console_inv = extract_info_invocation_id(err);
            assert!(
                is_valid_uuid_v4(&console_inv) || expected_inv.is_some(),
                "[{label}] console invocation id not valid UUID: {console_inv}"
            );
            if let Some(exp) = expected_inv {
                assert_eq!(console_inv, exp, "[{label}] console invocation id mismatch");
            }
            assert!(
                err.contains(&format!(
                    "INFO: Streaming build results to: {results_url}{console_inv}"
                )),
                "[{label}] streaming URL mismatch in stderr:\n{err}"
            );

            let bep_json = std::fs::read_to_string(bep_path).unwrap();
            let bep_uuid = extract_bep_started_uuid(&bep_json);
            assert_eq!(
                bep_uuid, console_inv,
                "[{label}] BEP BuildStarted.uuid mismatch"
            );

            let lc_ids = bes.lifecycle_ids.lock().unwrap().clone();
            assert!(
                !lc_ids.is_empty(),
                "[{label}] no BES lifecycle events captured"
            );
            let bes_build_id = lc_ids[0].1.clone();
            if let Some(exp_r) = expected_req {
                assert_eq!(bes_build_id, exp_r, "[{label}] BES build_id mismatch");
            } else {
                assert!(
                    is_valid_uuid_v4(&bes_build_id),
                    "[{label}] BES auto build_id not valid UUID: {bes_build_id}"
                );
            }
            let mut saw_lifecycle_inv = 0usize;
            for (inv, bid) in &lc_ids {
                if !inv.is_empty() {
                    assert_eq!(
                        inv, &console_inv,
                        "[{label}] BES lifecycle invocation_id mismatch"
                    );
                    saw_lifecycle_inv += 1;
                }
                assert_eq!(
                    bid, &bes_build_id,
                    "[{label}] BES lifecycle build_id mismatch"
                );
            }
            assert!(
                saw_lifecycle_inv >= 2,
                "[{label}] expected invocation_attempt_started/finished with invocation_id, got {lc_ids:?}"
            );
            let st_ids = bes.stream_ids.lock().unwrap().clone();
            assert!(
                !st_ids.is_empty(),
                "[{label}] no BES stream events captured"
            );
            for (inv, bid) in &st_ids {
                assert_eq!(
                    inv, &console_inv,
                    "[{label}] BES stream invocation_id mismatch"
                );
                assert_eq!(bid, &bes_build_id, "[{label}] BES stream build_id mismatch");
            }
            for rm in bes
                .lifecycle_rm
                .lock()
                .unwrap()
                .iter()
                .chain(bes.stream_rm.lock().unwrap().iter())
            {
                assert_eq!(
                    rm.tool_invocation_id, console_inv,
                    "[{label}] BES RequestMetadata.tool_invocation_id mismatch"
                );
                assert_eq!(
                    rm.correlated_invocations_id, bes_build_id,
                    "[{label}] BES RequestMetadata.correlated_invocations_id mismatch"
                );
            }

            let reapi_headers = reapi
                .last_headers("GetActionResult")
                .unwrap_or_else(|| panic!("[{label}] no REAPI GetActionResult headers recorded"));
            let reapi_rm = decode_request_metadata(&reapi_headers)
                .unwrap_or_else(|| panic!("[{label}] missing REAPI RequestMetadata header"));
            assert_eq!(
                reapi_rm.tool_invocation_id, console_inv,
                "[{label}] REAPI RequestMetadata.tool_invocation_id mismatch"
            );
            assert_eq!(
                reapi_rm.correlated_invocations_id, bes_build_id,
                "[{label}] REAPI RequestMetadata.correlated_invocations_id mismatch"
            );

            (console_inv, bes_build_id)
        };

        // 1. Explicit --invocation_id and --build_request_id.
        bes.clear();
        let explicit_inv = "11111111-2222-4333-8444-555555555555";
        let explicit_req = "req-11111111-2222-4333-8444-555555555555";
        let bep1 = path_for("bep_explicit.json");
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                "--nouse_action_cache",
                &format!("--invocation_id={explicit_inv}"),
                &format!("--build_request_id={explicit_req}"),
                &bes_flag,
                &results_flag,
                &cache_flag,
                &format!("--build_event_json_file={bep1}"),
                "//p:g_explicit",
            ],
        );
        assert_eq!(code, 0, "{err}");
        assert_all_match(
            "explicit",
            &err,
            &bep1,
            Some(explicit_inv),
            Some(explicit_req),
        );

        // 2. BAZEL_INTERNAL_INVOCATION_ID via --client_env (with empty --invocation_id=).
        bes.clear();
        let env_inv = "22222222-3333-4444-8555-666666666666";
        let bep2 = path_for("bep_env.json");
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                "--nouse_action_cache",
                "--invocation_id=",
                &format!("--client_env=BAZEL_INTERNAL_INVOCATION_ID={env_inv}"),
                &bes_flag,
                &results_flag,
                &cache_flag,
                &format!("--build_event_json_file={bep2}"),
                "//p:g_env",
            ],
        );
        assert_eq!(code, 0, "{err}");
        assert_all_match("env", &err, &bep2, Some(env_inv), None);

        // 3. Auto-generated UUID (two consecutive builds produce distinct, internally consistent UUIDs).
        bes.clear();
        let bep3 = path_for("bep_auto1.json");
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                "--nouse_action_cache",
                &bes_flag,
                &results_flag,
                &cache_flag,
                &format!("--build_event_json_file={bep3}"),
                "//p:g_auto1",
            ],
        );
        assert_eq!(code, 0, "{err}");
        let (auto_inv1, _) = assert_all_match("auto1", &err, &bep3, None, None);

        bes.clear();
        let bep4 = path_for("bep_auto2.json");
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                "--nouse_action_cache",
                &bes_flag,
                &results_flag,
                &cache_flag,
                &format!("--build_event_json_file={bep4}"),
                "//p:g_auto2",
            ],
        );
        assert_eq!(code, 0, "{err}");
        let (auto_inv2, _) = assert_all_match("auto2", &err, &bep4, None, None);
        assert_ne!(
            auto_inv1, auto_inv2,
            "consecutive auto-generated invocations must have distinct UUIDs"
        );

        // 4. `test` command with auto-generated UUID.
        bes.clear();
        let bep5 = path_for("bep_test.json");
        let (code, err, _) = run(
            &rt,
            &[
                "test",
                "--nouse_action_cache",
                "--nocache_test_results",
                &bes_flag,
                &results_flag,
                &cache_flag,
                &format!("--build_event_json_file={bep5}"),
                "//p:t_auto",
            ],
        );
        assert_eq!(code, 0, "{err}");
        assert_all_match("test", &err, &bep5, None, None);

        // 5. `run --norun` command with auto-generated UUID: BUILD_ID in ExecRequest also matches.
        bes.clear();
        let bep6 = path_for("bep_run.json");
        let run_req = zel_proto::command_server::RunRequest {
            cookie: "c".into(),
            arg: [
                "run",
                "--norun",
                "--nouse_action_cache",
                &bes_flag,
                &results_flag,
                &cache_flag,
                &format!("--build_event_json_file={bep6}"),
                "//p:bin_auto",
            ]
            .iter()
            .map(|a| a.as_bytes().to_vec())
            .collect(),
            client_description: "t".into(),
            ..Default::default()
        };
        let run_resp = rt.dispatch_command(&run_req, "r");
        let run_err = String::from_utf8_lossy(&run_resp.standard_error).to_string();
        assert_eq!(run_resp.exit_code, 0, "{run_err}");
        let (run_inv, _) = assert_all_match("run", &run_err, &bep6, None, None);
        let exec = run_resp
            .exec_request
            .expect("ExecRequest must be populated for `run --norun`");
        let build_id_env = exec
            .environment_variable
            .iter()
            .find(|ev| ev.name == b"BUILD_ID")
            .map(|ev| String::from_utf8_lossy(&ev.value).into_owned());
        assert_eq!(
            build_id_env.as_deref(),
            Some(run_inv.as_str()),
            "run ExecRequest BUILD_ID must match canonical invocation_id"
        );
        // `RunCommand` posts an `ExecRequestEvent` that `BuildFinished` announces; the residue is
        // redacted from its argv unless asked for.
        let run_bep = std::fs::read_to_string(&bep6).unwrap();
        assert!(
            run_bep.contains("{\"id\":{\"execRequest\":{}}"),
            "missing ExecRequest event: {run_bep}"
        );
        let finished = run_bep
            .lines()
            .find(|l| l.starts_with("{\"id\":{\"buildFinished\""))
            .expect("BuildFinished event");
        assert!(
            finished.contains("{\"execRequest\":{}}"),
            "BuildFinished must announce the exec request: {finished}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[derive(Clone, Default)]
    struct MockBesServer {
        lifecycle: Arc<std::sync::Mutex<Vec<zel_proto::dynamic::Msg>>>,
        bep_events: Arc<std::sync::Mutex<Vec<zel_proto::dynamic::Msg>>>,
        stream_headers: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    impl MockBesServer {
        fn start() -> (Self, String) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = Self::default();
            let me = srv.clone();
            std::thread::spawn(move || {
                for s in listener.incoming().flatten() {
                    let _ = s.set_nodelay(true);
                    let (Ok(r), Ok(w)) = (s.try_clone(), s.try_clone()) else {
                        continue;
                    };
                    let conn_srv = me.clone();
                    let t = zel_remote::transport::Transport {
                        reader: Box::new(r),
                        writer: Box::new(w),
                        shutdown: Box::new(move || {
                            let _ = s.shutdown(std::net::Shutdown::Both);
                        }),
                    };
                    std::thread::spawn(move || {
                        let Ok((_conn, rx)) = zel_remote::http2::Conn::server_from(
                            t,
                            zel_remote::http2::LocalSettings::default(),
                        ) else {
                            return;
                        };
                        while let Ok(stream) = rx.recv() {
                            let h = conn_srv.clone();
                            std::thread::spawn(move || h.handle(stream));
                        }
                    });
                }
            });
            (srv, format!("grpc://127.0.0.1:{}", addr.port()))
        }

        fn handle(&self, st: zel_remote::http2::Stream) {
            use zel_proto::dynamic::Msg;
            use zel_remote::grpc::{frame_message, MessageParser};
            use zel_remote::http2::Event as H2Event;

            let mut headers = Vec::new();
            let mut parser = MessageParser::default();
            let mut msgs = Vec::new();
            loop {
                match st.recv(None) {
                    Ok(H2Event::Headers(h)) => headers = h,
                    Ok(H2Event::Data(d)) => {
                        parser.push(&d);
                        while let Ok(Some(m)) = parser.next() {
                            msgs.push(m);
                        }
                    }
                    Ok(H2Event::End) => break,
                    _ => return,
                }
            }
            let path = headers
                .iter()
                .find(|(k, _)| k == ":path")
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            let ok_headers = [
                (":status".to_string(), "200".to_string()),
                ("content-type".to_string(), "application/grpc".to_string()),
            ];
            if path == bes::PUBLISH_LIFECYCLE {
                for m in &msgs {
                    if let Ok(req) =
                        Msg::decode("google.devtools.build.v1.PublishLifecycleEventRequest", m)
                    {
                        self.lifecycle.lock().unwrap().push(req);
                    }
                }
                let _ = st.send_headers(&ok_headers, false);
                let _ = st.send_data(&frame_message(&[]), false, None);
                let _ = st.send_headers(&[("grpc-status".to_string(), "0".to_string())], true);
                return;
            }
            if path == bes::PUBLISH_STREAM {
                *self.stream_headers.lock().unwrap() = headers;
                let _ = st.send_headers(&ok_headers, false);
                for m in &msgs {
                    let req = Msg::decode(
                        "google.devtools.build.v1.PublishBuildToolEventStreamRequest",
                        m,
                    )
                    .unwrap();
                    let obe = req.get_msg("ordered_build_event").unwrap();
                    let seq = obe.get_i64("sequence_number");
                    if let Some(ev) = obe.get_msg("event") {
                        if let Some(any) = ev.get_msg("bazel_event") {
                            if let Ok(be) =
                                Msg::decode("build_event_stream.BuildEvent", any.get_bytes("value"))
                            {
                                self.bep_events.lock().unwrap().push(be);
                            }
                        }
                    }
                    let mut resp =
                        Msg::new("google.devtools.build.v1.PublishBuildToolEventStreamResponse");
                    resp.set_int("sequence_number", seq);
                    if let Some(sid) = obe.get_msg("stream_id") {
                        resp.set_msg("stream_id", sid.clone());
                    }
                    let _ = st.send_data(&frame_message(&resp.encode_to_vec()), false, None);
                }
                let _ = st.send_headers(&[("grpc-status".to_string(), "0".to_string())], true);
            }
        }

        fn bep_jsons(&self) -> Vec<String> {
            self.bep_events
                .lock()
                .unwrap()
                .iter()
                .map(zel_proto::dynamic::Msg::to_json)
                .collect()
        }

        fn lifecycle_count(&self) -> usize {
            self.lifecycle.lock().unwrap().len()
        }
    }

    fn assert_well_formed_early_failure_bep(
        events: &[String],
        expected_exit_code: i32,
        expected_invocation_id: Option<&str>,
    ) {
        assert!(
            !events.is_empty(),
            "expected BES to receive BuildEvent stream"
        );
        assert!(
            events[0].contains("\"id\":{\"started\":{}}"),
            "first BEP event must be BuildStarted, got: {}",
            events[0]
        );
        if let Some(inv) = expected_invocation_id {
            assert!(
                events[0].contains(&format!("\"uuid\":\"{inv}\"")),
                "BuildStarted missing invocation_id {inv}: {}",
                events[0]
            );
        }
        let all = events.join("\n");
        for needle in [
            "\"buildMetadata\":{",
            "\"unstructuredCommandLine\":{",
            "\"optionsParsed\":{",
            "\"structuredCommandLine\":{\"commandLineLabel\":\"original\"",
            "\"structuredCommandLine\":{\"commandLineLabel\":\"tool\"",
            "\"structuredCommandLine\":{\"commandLineLabel\":\"canonical\"",
            "\"workspaceStatus\":{",
            "\"buildFinished\":{}",
            &format!("\"code\":{expected_exit_code}"),
        ] {
            assert!(all.contains(needle), "missing {needle} in BEP:\n{all}");
        }
        assert!(
            events.last().unwrap().contains("\"lastMessage\":true"),
            "final BEP event must set lastMessage=true: {}",
            events.last().unwrap()
        );
    }

    #[test]
    fn bes_streams_module_resolution_and_downloader_failures_and_registers_live_sink() {
        let root = std::env::temp_dir().join(format!("zel-bes-early-mod-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // Syntax error in MODULE.bazel triggers `module_resolution_failure` (exit 48).
        std::fs::write(ws.join("MODULE.bazel"), "def broken(\n").unwrap();
        std::fs::write(ws.join("BUILD.bazel"), "").unwrap();

        let rt = runtime(&root, &ws);

        // 1. Module resolution failure on `build`: LiveSink is active and BES gets full stream.
        let (srv, backend) = MockBesServer::start();
        let live_sink = Arc::new(crate::live::LiveSink::default());
        crate::live::set_current(Some(Arc::clone(&live_sink)));
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                &format!("--bes_backend={backend}"),
                "--bes_results_url=https://results.example/invocation/",
                "--invocation_id=11111111-1111-4111-8111-111111111111",
                "//...",
            ],
        );
        let (_, drained_err) = live_sink.drain();
        crate::live::set_current(None);

        assert_eq!(code, 48, "{err}");
        assert!(
            err.contains("Error computing the main repository mapping"),
            "{err}"
        );
        assert!(
            live_sink.ui_terminal_width().is_some(),
            "LiveSink UI should be registered during module resolution failure"
        );
        let _ = drained_err;
        assert_eq!(srv.lifecycle_count(), 4);
        let events = srv.bep_jsons();
        assert_well_formed_early_failure_bep(
            &events,
            48,
            Some("11111111-1111-4111-8111-111111111111"),
        );

        // 2. Module resolution failure on `run` also streams to BES.
        let (srv_run, backend_run) = MockBesServer::start();
        let (code_run, err_run, _) = run(
            &rt,
            &[
                "run",
                &format!("--bes_backend={backend_run}"),
                "--invocation_id=22222222-2222-4222-8222-222222222222",
                "//:x",
            ],
        );
        assert_eq!(code_run, 48, "{err_run}");
        assert_eq!(srv_run.lifecycle_count(), 4);
        assert_well_formed_early_failure_bep(
            &srv_run.bep_jsons(),
            48,
            Some("22222222-2222-4222-8222-222222222222"),
        );

        // 3. Downloader config failure on `build` streams to BES with exit code 2.
        std::fs::write(ws.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        let (srv_dl, backend_dl) = MockBesServer::start();
        let (code_dl, err_dl, _) = run(
            &rt,
            &[
                "build",
                &format!("--bes_backend={backend_dl}"),
                "--invocation_id=33333333-3333-4333-8333-333333333333",
                "--downloader_config=does_not_exist.cfg",
                "//...",
            ],
        );
        assert_eq!(code_dl, 2, "{err_dl}");
        assert_eq!(srv_dl.lifecycle_count(), 4);
        assert_well_formed_early_failure_bep(
            &srv_dl.bep_jsons(),
            2,
            Some("33333333-3333-4333-8333-333333333333"),
        );

        // 4. `not_in_workspace` keeps exact existing behavior without sending BES RPCs.
        let (srv_nowork, backend_nowork) = MockBesServer::start();
        let rt_nowork = runtime(&root.join("nowork"), std::path::Path::new(""));
        let (code_nw, err_nw, _) = run(
            &rt_nowork,
            &["build", &format!("--bes_backend={backend_nowork}"), "//..."],
        );
        assert_eq!(code_nw, 2, "{err_nw}");
        assert!(
            err_nw.contains("must be invoked from within a workspace"),
            "{err_nw}"
        );
        assert_eq!(srv_nowork.lifecycle_count(), 0);
        assert!(srv_nowork.bep_jsons().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bes_streams_unrelated_flag_parse_failure() {
        let root = std::env::temp_dir().join(format!("zel-bes-flag-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        std::fs::write(ws.join("BUILD.bazel"), "").unwrap();

        let rt = runtime(&root, &ws);
        let (srv, backend) = MockBesServer::start();

        let (code, err, _) = run(
            &rt,
            &[
                "build",
                &format!("--bes_backend={backend}"),
                "--bes_header=x-buildbuddy-api-key=header-secret",
                "--remote_header=x-buildbuddy-api-key=remote-secret",
                "--build_metadata=REPO_URL=https://example.com/repo",
                "--invocation_id=44444444-4444-4444-8444-444444444444",
                "--totally_unknown_flag_for_test",
                "//...",
            ],
        );
        assert_eq!(code, 2, "{err}");
        assert!(
            err.contains("Unrecognized option: --totally_unknown_flag_for_test"),
            "{err}"
        );
        assert_eq!(srv.lifecycle_count(), 4);
        let events = srv.bep_jsons();
        assert_well_formed_early_failure_bep(
            &events,
            2,
            Some("44444444-4444-4444-8444-444444444444"),
        );
        let all = events.join("\n");
        assert!(
            all.contains("x-buildbuddy-api-key\\u003dremote-secret"),
            "OptionsParsed/StructuredCommandLine should carry --remote_header: {all}"
        );
        assert!(
            all.contains("https://example.com/repo"),
            "BuildMetadata should carry --build_metadata: {all}"
        );
        assert!(
            all.contains("Unrecognized option: --totally_unknown_flag_for_test"),
            "BEP progress should include the flag parse error stderr: {all}"
        );
        let hdrs = srv.stream_headers.lock().unwrap().clone();
        assert!(
            hdrs.iter()
                .any(|(k, v)| k == "x-buildbuddy-api-key" && v == "header-secret"),
            "BES gRPC stream should carry --bes_header: {hdrs:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bes_streams_pre_begin_build_validation_failure() {
        let root = std::env::temp_dir().join(format!("zel-bes-pre-begin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("MODULE.bazel"), "module(name = \"w\")\n").unwrap();
        std::fs::write(ws.join("BUILD.bazel"), "").unwrap();

        let rt = runtime(&root, &ws);
        let (srv, backend) = MockBesServer::start();

        // Fails in `validate_exec_options` before `obs.begin_build(...)`.
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                &format!("--bes_backend={backend}"),
                "--remote_header=x-buildbuddy-api-key=pre-begin-secret",
                "--invocation_id=55555555-5555-4555-8555-555555555555",
                "--spawn_strategy=definitely_not_a_real_strategy",
                "//...",
            ],
        );
        assert_eq!(code, 2, "{err}");
        assert!(
            err.contains("no strategy with that identifier was registered"),
            "{err}"
        );
        assert_eq!(srv.lifecycle_count(), 4);
        let events = srv.bep_jsons();
        assert_well_formed_early_failure_bep(
            &events,
            2,
            Some("55555555-5555-4555-8555-555555555555"),
        );
        let all = events.join("\n");
        assert!(
            all.contains("x-buildbuddy-api-key\\u003dpre-begin-secret"),
            "OptionsParsed/StructuredCommandLine should carry --remote_header: {all}"
        );
        assert!(
            all.contains("no strategy with that identifier was registered"),
            "BEP progress should include the validation error stderr: {all}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mobile_install_skips_early_repo_and_downloader_checks() {
        let root = std::env::temp_dir().join(format!(
            "zel-mobile-install-no-early-checks-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("p")).unwrap();
        // Deliberately invalid MODULE.bazel so `open_now()` fails if called.
        std::fs::write(ws.join("MODULE.bazel"), "def broken(\n").unwrap();
        std::fs::write(
            ws.join("p/mi.bzl"),
            "def _impl(target, ctx):\n    return []\nMIASPECT = aspect(implementation = _impl)\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("p/BUILD"),
            "exports_files([\"mi.bzl\"])\nfilegroup(name = \"app\", srcs = [])\n",
        )
        .unwrap();

        let rt = runtime(&root, &ws);

        // First run `build` to install the broken MODULE.bazel into `rt.repo_resolver` so any
        // accidental `open_now()` call from a subsequent `mobile-install` would fail.
        let (build_code, build_err, _) = run(&rt, &["build", "//p:app"]);
        assert_eq!(build_code, 48, "{build_err}");

        // `mobile-install` is neither in `uses_external_repos` nor in the downloader config check
        // command set, so neither `--downloader_config=does_not_exist.cfg` nor the broken
        // MODULE.bazel should fail it.
        let (mi_code, mi_err, _) = run(
            &rt,
            &[
                "mobile-install",
                "--downloader_config=does_not_exist.cfg",
                "--mobile_install_aspect=//p:mi.bzl",
                "--mobile_install_supported_rules=filegroup",
                "--nobuild",
                "--run_in_client",
                "//p:app",
            ],
        );
        assert_eq!(mi_code, 0, "{mi_err}");
        assert!(
            !mi_err.contains("downloader") && !mi_err.contains("main repository mapping"),
            "mobile-install should not run downloader or repo checks: {mi_err}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn build_observer_expands_workspace_for_bes_and_artifact_uploader_credential_helper() {
        use std::os::unix::fs::PermissionsExt;
        use zel_proto::dynamic::Msg;
        use zel_remote::grpc::{frame_message, MessageParser};
        use zel_remote::http2::{Conn, Event, LocalSettings};
        use zel_remote::transport::Transport;

        let cas_listener = match std::net::TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("SKIPPED: loopback sockets are not permitted ({e})");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let cas_port = cas_listener.local_addr().unwrap().port();
        if let Err(e) = std::net::TcpStream::connect(("127.0.0.1", cas_port)) {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                eprintln!("SKIPPED: loopback connect not permitted ({e})");
                return;
            }
            panic!("{e}");
        }
        let cas_server = zel_remote::fake_server::FakeReapiServer::new();
        cas_server.serve_tcp(cas_listener);

        let bes_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bes_port = bes_listener.local_addr().unwrap().port();
        let bes_auth_headers: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let bes_auth_clone = bes_auth_headers.clone();
        std::thread::spawn(move || {
            for tcp in bes_listener.incoming().flatten() {
                let (Ok(r), Ok(w)) = (tcp.try_clone(), tcp.try_clone()) else {
                    continue;
                };
                let t = Transport {
                    reader: Box::new(r),
                    writer: Box::new(w),
                    shutdown: Box::new(move || {
                        let _ = tcp.shutdown(std::net::Shutdown::Both);
                    }),
                };
                let auth_log = bes_auth_clone.clone();
                std::thread::spawn(move || {
                    let Ok((_conn, rx)) = Conn::server_from(t, LocalSettings::default()) else {
                        return;
                    };
                    while let Ok(st) = rx.recv() {
                        let auth_log = auth_log.clone();
                        std::thread::spawn(move || {
                            let mut path = String::new();
                            let mut parser = MessageParser::default();
                            let mut msgs = Vec::new();
                            loop {
                                match st.recv(None) {
                                    Ok(Event::Headers(h)) => {
                                        path = h
                                            .iter()
                                            .find(|kv| kv.0 == ":path")
                                            .map(|kv| kv.1.clone())
                                            .unwrap_or_default();
                                        if let Some((_, v)) =
                                            h.iter().find(|kv| kv.0 == "authorization")
                                        {
                                            auth_log.lock().unwrap().push(v.clone());
                                        }
                                    }
                                    Ok(Event::Data(d)) => {
                                        parser.push(&d);
                                        while let Ok(Some(m)) = parser.next() {
                                            msgs.push(m);
                                        }
                                    }
                                    Ok(Event::End) => break,
                                    _ => return,
                                }
                            }
                            let ok_headers = [
                                (":status".to_string(), "200".to_string()),
                                ("content-type".to_string(), "application/grpc".to_string()),
                            ];
                            let _ = st.send_headers(&ok_headers, false);
                            if path == bes::PUBLISH_LIFECYCLE {
                                let _ = st.send_data(&frame_message(&[]), false, None);
                            } else if path == bes::PUBLISH_STREAM {
                                for m in &msgs {
                                    let r = Msg::decode(
                                        "google.devtools.build.v1.PublishBuildToolEventStreamRequest",
                                        m,
                                    )
                                    .unwrap();
                                    let o = r.get_msg("ordered_build_event").unwrap();
                                    let mut resp = Msg::new(
                                        "google.devtools.build.v1.PublishBuildToolEventStreamResponse",
                                    );
                                    resp.set_int("sequence_number", o.get_i64("sequence_number"));
                                    if let Some(sid) = o.get_msg("stream_id") {
                                        resp.set_msg("stream_id", sid.clone());
                                    }
                                    let _ = st.send_data(
                                        &frame_message(&resp.encode_to_vec()),
                                        false,
                                        None,
                                    );
                                }
                            }
                            let _ = st.send_headers(
                                &[("grpc-status".to_string(), "0".to_string())],
                                true,
                            );
                        });
                    }
                });
            }
        });

        let root = std::env::temp_dir().join(format!(
            "zel-obs-cred-{}-{}",
            std::process::id(),
            zel_util::uuid_v4()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("tools")).unwrap();
        std::fs::create_dir_all(ws.join("p")).unwrap();
        std::fs::write(ws.join("WORKSPACE"), "").unwrap();
        std::fs::write(
            ws.join("p/BUILD"),
            "genrule(name='out', outs=['out.txt'], cmd='printf payload > $@')\n",
        )
        .unwrap();

        let helper_log = root.join("helper.log");
        let helper_script = ws.join("tools/cred_helper.sh");
        std::fs::write(
            &helper_script,
            format!(
                "#!/bin/sh\nread req\nprintf '%s|%s\\n' \"$req\" \"$(pwd -P)\" >> {}\nprintf '{{\"headers\":{{\"Authorization\":[\"Bearer %s\"]}}}}\\n' \"$OBS_CLIENT_TOK\"\n",
                helper_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let rt = runtime(&root, &ws);
        let path_env = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let (code, err, _) = run(
            &rt,
            &[
                "build",
                "--noenable_bzlmod",
                "--noremote_accept_cached",
                "--noremote_upload_local_results",
                &format!("--client_env=PATH={path_env}"),
                "--client_env=OBS_CLIENT_TOK=ws-cred-ok",
                "--credential_helper=127.0.0.1=%workspace%/tools/cred_helper.sh",
                &format!("--bes_backend=grpc://127.0.0.1:{bes_port}"),
                &format!("--remote_cache=grpc://127.0.0.1:{cas_port}"),
                "//p:out",
            ],
        );
        assert_eq!(
            code, 0,
            "build with %workspace% credential helper failed: {err}"
        );

        // 1. BES server received Bearer token from `%workspace%` helper with `client_env`.
        let bes_auths = bes_auth_headers.lock().unwrap().clone();
        assert!(
            bes_auths.iter().any(|v| v == "Bearer ws-cred-ok"),
            "BES did not receive credential helper auth: {bes_auths:?}"
        );

        // 2. CAS server (used by ByteStreamBuildEventArtifactUploader and remote cache) received
        //    Bearer token from `%workspace%` helper with `client_env`.
        let cas_hdrs = cas_server
            .last_headers("FindMissingBlobs")
            .expect("CAS FindMissingBlobs should have been called");
        assert!(
            cas_hdrs.contains(&("authorization".to_string(), "Bearer ws-cred-ok".to_string())),
            "CAS did not receive credential helper auth: {cas_hdrs:?}"
        );

        // 3. Helper invocations received normalized `http://` URIs (not `grpc://`) and ran with
        //    workspace as cwd.
        let log_text = std::fs::read_to_string(&helper_log).unwrap();
        let expected_ws = std::fs::canonicalize(&ws).unwrap();
        let expected_bes_uri = format!(r#"{{"uri":"http://127.0.0.1:{bes_port}"}}"#);
        let expected_cas_uri = format!(r#"{{"uri":"http://127.0.0.1:{cas_port}"}}"#);
        assert!(
            log_text.contains(&expected_bes_uri),
            "helper log missing normalized BES URI ({expected_bes_uri}): {log_text}"
        );
        assert!(
            log_text.contains(&expected_cas_uri),
            "helper log missing normalized CAS URI ({expected_cas_uri}): {log_text}"
        );
        assert!(
            !log_text.contains("grpc://"),
            "helper must never receive non-standard grpc:// URI: {log_text}"
        );
        for line in log_text.lines() {
            let cwd = line.split('|').nth(1).unwrap_or("");
            assert_eq!(
                std::fs::canonicalize(cwd).unwrap(),
                expected_ws,
                "helper did not run with workspace as cwd: {line}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
