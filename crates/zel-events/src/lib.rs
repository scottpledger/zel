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

//! Bazel Event reporting (`Event`, `EventKind`, `Reporter`, `EventBus`, and Build Event Protocol).
//! Mirrors `src/main/java/com/google/devtools/build/lib/events` and `buildeventstream`.

pub mod bep;
pub mod bes;
pub mod exec_log;
pub mod profiler;
pub mod ui;

use bep::{
    ids, BepBuilder, BuildEventNode, BuildEventStreamer, BuildEventTransport, MemoryTransport,
};
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex};
use zel_proto::dynamic::Msg;
use zel_vfs::{FileSystem, PathFragment};

/// `EventKind.java`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventKind {
    Fatal,
    Error,
    Warning,
    Info,
    Debug,
    Progress,
    Start,
    Finish,
    Subcommand,
    Stdout,
    Stderr,
    Pass,
    Fail,
    Timeout,
    Cancelled,
    Depchecker,
}

impl EventKind {
    /// `EventKind.ALL_EVENTS`.
    pub const ALL: [EventKind; 16] = [
        Self::Fatal,
        Self::Error,
        Self::Warning,
        Self::Info,
        Self::Debug,
        Self::Progress,
        Self::Start,
        Self::Finish,
        Self::Subcommand,
        Self::Stdout,
        Self::Stderr,
        Self::Pass,
        Self::Fail,
        Self::Timeout,
        Self::Cancelled,
        Self::Depchecker,
    ];

    /// Upper-case enum name (what `toString()` prints before `": "`).
    pub fn name(&self) -> &'static str {
        match self {
            Self::Fatal => "FATAL",
            Self::Error => "ERROR",
            Self::Warning => "WARNING",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Progress => "PROGRESS",
            Self::Start => "START",
            Self::Finish => "FINISH",
            Self::Subcommand => "SUBCOMMAND",
            Self::Stdout => "STDOUT",
            Self::Stderr => "STDERR",
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Timeout => "TIMEOUT",
            Self::Cancelled => "CANCELLED",
            Self::Depchecker => "DEPCHECKER",
        }
    }

    /// Console prefix including the trailing `": "` (empty for stdout/stderr).
    pub fn prefix(&self) -> String {
        match self {
            Self::Stdout | Self::Stderr => String::new(),
            k => format!("{k}: "),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub file: String,
    pub line: usize,
    pub column: usize,
}

impl fmt::Display for EventKind {
    /// The upper-case enum name, as Java's `Enum.toString()`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for EventKind {
    type Err = zel_util::invalid_value::InvalidValue;

    /// Case-insensitive inverse of `Display`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let u = s.to_ascii_uppercase();
        Self::ALL
            .into_iter()
            .find(|k| k.name() == u)
            .ok_or(zel_util::invalid_value::InvalidValue)
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.file)?;
        if self.line != 0 {
            write!(f, ":{}", self.line)?;
            if self.column != 0 {
                write!(f, ":{}", self.column)?;
            }
        }
        Ok(())
    }
}

/// Regex-based filter for `--output_filter` (`OutputFilter.java`).
#[derive(Debug, Clone, Default)]
pub enum OutputFilter {
    #[default]
    OutputEverything,
    OutputNothing,
    Regex(zel_util::java_regex::Regex),
}

impl OutputFilter {
    /// Compiles a Java regex with `DOTALL` (`(?s)`), matching `RegexOutputFilter.forPattern`.
    pub fn from_regex(pattern: &str) -> Result<Self, zel_util::java_regex::RegexError> {
        let re = zel_util::java_regex::Regex::new(&format!("(?s){pattern}"))?;
        Ok(Self::Regex(re))
    }

    pub fn show_output(&self, tag: &str) -> bool {
        match self {
            Self::OutputEverything => true,
            Self::OutputNothing => false,
            Self::Regex(re) => re.find(tag).is_some(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub kind: EventKind,
    pub location: Option<Location>,
    pub message: String,
    pub message_bytes: Option<Vec<u8>>,
    pub tag: Option<String>,
    pub detailed_exit_code: Option<zel_util::DetailedExitCode>,
    /// `Event.getProcessOutput()`: the stdout/stderr of the action that produced this event.
    pub process_output: Option<ProcessOutput>,
}

/// `ProcessOutput`: captured stdout/stderr attached to an event (empty means none).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl fmt::Display for Event {
    /// `Event.toString()`: `KIND: location: message`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_console_line())
    }
}

impl Event {
    fn of(kind: EventKind, location: Option<Location>, message: impl Into<String>) -> Self {
        Self {
            kind,
            location,
            message: message.into(),
            message_bytes: None,
            tag: None,
            detailed_exit_code: None,
            process_output: None,
        }
    }

    pub fn of_bytes(
        kind: EventKind,
        location: Option<Location>,
        bytes: impl Into<Vec<u8>>,
    ) -> Self {
        let raw = bytes.into();
        let message = String::from_utf8_lossy(&raw).into_owned();
        Self {
            kind,
            location,
            message,
            message_bytes: Some(raw),
            tag: None,
            detailed_exit_code: None,
            process_output: None,
        }
    }

    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into());
        self
    }

    /// `Event.withProcessOutput`.
    pub fn with_process_output(
        mut self,
        stdout: impl Into<Vec<u8>>,
        stderr: impl Into<Vec<u8>>,
    ) -> Self {
        self.process_output = Some(ProcessOutput {
            stdout: stdout.into(),
            stderr: stderr.into(),
        });
        self
    }

    pub fn with_detailed_exit_code(mut self, code: zel_util::DetailedExitCode) -> Self {
        self.detailed_exit_code = Some(code);
        self
    }

    pub fn raw_bytes(&self) -> &[u8] {
        self.message_bytes
            .as_deref()
            .unwrap_or(self.message.as_bytes())
    }

    pub fn error(location: Option<Location>, message: impl Into<String>) -> Self {
        Self::of(EventKind::Error, location, message)
    }

    pub fn warning(location: Option<Location>, message: impl Into<String>) -> Self {
        Self::of(EventKind::Warning, location, message)
    }

    pub fn info(message: impl Into<String>) -> Self {
        Self::of(EventKind::Info, None, message)
    }

    pub fn info_with_location(location: Option<Location>, message: impl Into<String>) -> Self {
        Self::of(EventKind::Info, location, message)
    }

    pub fn debug(message: impl Into<String>) -> Self {
        Self::of(EventKind::Debug, None, message)
    }

    pub fn debug_with_location(location: Option<Location>, message: impl Into<String>) -> Self {
        Self::of(EventKind::Debug, location, message)
    }

    pub fn fail(location: Option<Location>, message: impl Into<String>) -> Self {
        Self::of(EventKind::Fail, location, message)
    }

    pub fn pass(message: impl Into<String>) -> Self {
        Self::of(EventKind::Pass, None, message)
    }

    pub fn progress(message: impl Into<String>) -> Self {
        Self::of(EventKind::Progress, None, message)
    }

    pub fn subcommand(message: impl Into<String>) -> Self {
        Self::of(EventKind::Subcommand, None, message)
    }

    pub fn stdout(message: impl Into<String>) -> Self {
        Self::of(EventKind::Stdout, None, message)
    }

    pub fn stdout_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self::of_bytes(EventKind::Stdout, None, bytes)
    }

    pub fn stderr(message: impl Into<String>) -> Self {
        Self::of(EventKind::Stderr, None, message)
    }

    pub fn stderr_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self::of_bytes(EventKind::Stderr, None, bytes)
    }

    pub fn format_console_line(&self) -> String {
        match &self.location {
            Some(loc) => format!("{}{}: {}", self.kind.prefix(), loc, self.message),
            None => format!("{}{}", self.kind.prefix(), self.message),
        }
    }
}

/// What an executed action looked like (a plain-data mirror of the analysis action, so this crate
/// does not depend on the analysis crate).
#[derive(Debug, Clone, Default)]
pub struct ActionInfo {
    /// Primary output exec path (the action's identity in the UI and in BEP).
    pub id: String,
    pub owner: String,
    pub mnemonic: String,
    pub progress_message: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    /// `(exec path, is_source)`.
    pub inputs: Vec<(String, bool)>,
    pub outputs: Vec<String>,
    pub is_spawn: bool,
    pub execution_info: std::collections::BTreeMap<String, String>,
    pub tool_inputs: std::collections::BTreeSet<String>,
    /// For a `SymlinkAction`: `(input path, output path)`, as logged by the compact execution log.
    pub symlink: Option<(String, String)>,
    /// Exec paths of the inputs that are unresolved symlinks (`Artifact.isSymlink`).
    pub unresolved_symlinks: std::collections::BTreeSet<String>,
    /// The runfiles trees (`<executable>.runfiles`) of the tools of a spawn.
    /// Shared: every action using a tool reuses the one tree description.
    pub runfiles_trees: Vec<Arc<RunfilesTreeInfo>>,
}

/// The mapping of a tool's runfiles tree, as logged by the compact execution log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunfilesTreeInfo {
    /// Exec path of the tree (`<executable>.runfiles`).
    pub path: String,
    pub workspace: String,
    /// `(path relative to the tree root, exec path of the target)`; an empty target is an empty file.
    pub entries: Vec<(String, String)>,
}

/// Outcome of an executed action.
#[derive(Debug, Clone, Default)]
pub struct ActionResultInfo {
    pub cache_hit: bool,
    pub success: bool,
    pub exit_code: i32,
    pub runner: Option<String>,
    pub wall_time_ms: u64,
    pub start_millis: i64,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub error: Option<String>,
    /// Bazel `SpawnResult.Status` of the spawn (`None` when it succeeded or none ran).
    pub spawn_status: Option<zel_util::spawn_status::SpawnFailureStatus>,
    /// Digest of the remote action of the spawn, if it ran or hit the cache remotely.
    pub spawn_digest: Option<(String, i64)>,
    /// Host that ran the spawn remotely.
    pub executor_hostname: Option<String>,
}

/// Observes action execution (UI progress, BEP `ActionExecuted`, execution logs, profiling).
pub trait ActionListener: Send + Sync {
    fn action_started(&self, _action: &ActionInfo) {}
    /// A spawn of the action moved to a new phase (`SpawnCheckingCacheEvent`,
    /// `SpawnSchedulingEvent`, `SpawnExecutingEvent`); `strategy` may be empty if not yet known.
    fn action_phase(&self, _action_id: &str, _phase: SpawnPhase, _strategy: &str) {}
    fn action_finished(&self, _action: &ActionInfo, _result: &ActionResultInfo) {}
}

/// Phases a spawn goes through, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnPhase {
    CheckingCache,
    Scheduling,
    Running,
}

/// Receives events as they are reported (`EventHandler`).
pub trait EventHandler: Send + Sync {
    fn handle(&self, event: &Event);
    /// Flushes any buffered output (partial lines, progress bar).
    fn flush(&self) {}
    /// `AnnounceBuildEventTransportsEvent`: the transports as `(identity, name)`.
    fn bep_transports_announced(&self, _transports: &[(usize, String)]) {}
    /// `BuildEventTransportClosedEvent`: matched by transport identity.
    fn bep_transport_closed(&self, _id: usize) {}
}

/// Identity of a transport (its allocation address), as Bazel matches closed transports.
pub(crate) fn transport_id(t: &Arc<dyn BuildEventTransport>) -> usize {
    Arc::as_ptr(t) as *const () as usize
}

struct BepState {
    streamer: Option<Arc<BuildEventStreamer>>,
    history: Arc<MemoryTransport>,
    transports: Vec<Arc<dyn BuildEventTransport>>,
    publish_all_actions: bool,
    publish_target_summary: bool,
    outerr_chunk_size: usize,
    outerr_buffer_size: Option<usize>,
}

/// Collects events, dispatches them to handlers while the build progresses, and owns the
/// Build Event Protocol stream.
pub struct Reporter {
    events: Mutex<Vec<Event>>,
    error_sensing: Mutex<(bool, Option<zel_util::DetailedExitCode>)>,
    handlers: Arc<Mutex<Vec<Arc<dyn EventHandler>>>>,
    output_filter: Mutex<OutputFilter>,
    bep: Mutex<BepState>,
    invocation_id: Mutex<String>,
    build_request_id: Mutex<Option<String>>,
    config_id: Mutex<String>,
    deferred_finish: std::sync::atomic::AtomicBool,
    deferred_exit: Mutex<Option<(String, i32)>>,
    /// Copy-on-write snapshot, so each event clones one `Arc` instead of the whole vector.
    action_listeners: Mutex<Arc<Vec<Arc<dyn ActionListener>>>>,
    /// While `Some`, action events are queued instead of delivered
    /// ([`Reporter::defer_action_events`]).
    deferred_action_events: Mutex<Option<Vec<DeferredActionEvent>>>,
}

#[derive(Debug)]
enum DeferredActionEvent {
    Started(Arc<ActionInfo>),
    Phase(String, SpawnPhase, String),
    Finished(Arc<ActionInfo>, ActionResultInfo),
}

impl Default for Reporter {
    fn default() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            error_sensing: Mutex::new((false, None)),
            handlers: Arc::new(Mutex::new(Vec::new())),
            output_filter: Mutex::new(OutputFilter::OutputEverything),
            bep: Mutex::new(BepState {
                streamer: None,
                history: Arc::new(MemoryTransport::default()),
                transports: Vec::new(),
                publish_all_actions: false,
                publish_target_summary: false,
                outerr_chunk_size: 0,
                outerr_buffer_size: None,
            }),
            invocation_id: Mutex::new("cmd-0".to_string()),
            build_request_id: Mutex::new(None),
            config_id: Mutex::new("none".to_string()),
            deferred_finish: std::sync::atomic::AtomicBool::new(false),
            deferred_exit: Mutex::new(None),
            action_listeners: Mutex::new(Arc::default()),
            deferred_action_events: Mutex::new(None),
        }
    }
}

/// Value of `build_tool_version` in `BuildStarted`.
pub const BUILD_TOOL_VERSION: &str = zel_util::BAZEL_COMPAT_RELEASE_NAME;

impl fmt::Debug for Reporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reporter").finish_non_exhaustive()
    }
}

impl Reporter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an action execution listener.
    pub fn add_action_listener(&self, l: Arc<dyn ActionListener>) {
        Arc::make_mut(&mut self.action_listeners.lock().unwrap()).push(l);
    }

    pub fn has_action_listeners(&self) -> bool {
        !self.action_listeners.lock().unwrap().is_empty()
    }

    pub fn action_started(&self, a: &ActionInfo) {
        if self.defer(|| DeferredActionEvent::Started(Arc::new(a.clone()))) {
            return;
        }
        self.deliver_started(a);
    }

    /// Like [`Reporter::action_started`] for a shared info; deferring queues the `Arc`, not a copy.
    pub fn action_started_shared(&self, a: &Arc<ActionInfo>) {
        if self.defer(|| DeferredActionEvent::Started(a.clone())) {
            return;
        }
        self.deliver_started(a);
    }

    fn deliver_started(&self, a: &ActionInfo) {
        let ls = self.action_listeners.lock().unwrap().clone();
        for l in ls.iter() {
            l.action_started(a);
        }
    }

    pub fn action_phase(&self, action_id: &str, phase: SpawnPhase, strategy: &str) {
        if self.defer(|| {
            DeferredActionEvent::Phase(action_id.to_string(), phase, strategy.to_string())
        }) {
            return;
        }
        let ls = self.action_listeners.lock().unwrap().clone();
        for l in ls.iter() {
            l.action_phase(action_id, phase, strategy);
        }
    }

    pub fn action_finished(&self, a: &ActionInfo, r: &ActionResultInfo) {
        if self.defer(|| DeferredActionEvent::Finished(Arc::new(a.clone()), r.clone())) {
            return;
        }
        self.deliver_finished(a, r);
    }

    /// Like [`Reporter::action_finished`] for a shared info; deferring queues the `Arc`.
    pub fn action_finished_shared(&self, a: &Arc<ActionInfo>, r: &ActionResultInfo) {
        if self.defer(|| DeferredActionEvent::Finished(a.clone(), r.clone())) {
            return;
        }
        self.deliver_finished(a, r);
    }

    fn deliver_finished(&self, a: &ActionInfo, r: &ActionResultInfo) {
        let ls = self.action_listeners.lock().unwrap().clone();
        for l in ls.iter() {
            l.action_finished(a, r);
        }
    }

    /// Queues `event` if deferral is active; true when it was queued.
    fn defer(&self, event: impl FnOnce() -> DeferredActionEvent) -> bool {
        match self.deferred_action_events.lock().unwrap().as_mut() {
            Some(queue) => {
                queue.push(event());
                true
            }
            None => false,
        }
    }

    /// Starts queueing action events instead of delivering them. Under Skymeld actions can finish
    /// before analysis is reported; the listeners (UI, BEP, profile) need the analysis results
    /// first, so the events are replayed in order by [`flush_deferred_action_events`].
    ///
    /// [`flush_deferred_action_events`]: Reporter::flush_deferred_action_events
    pub fn defer_action_events(&self) {
        let mut queue = self.deferred_action_events.lock().unwrap();
        if queue.is_none() {
            *queue = Some(Vec::new());
        }
    }

    /// Stops deferring and drops the queued action events (the run that produced them is being
    /// discarded and redone, so reporting them would duplicate its actions).
    pub fn discard_deferred_action_events(&self) {
        *self.deferred_action_events.lock().unwrap() = None;
    }

    /// Stops deferring and delivers the queued action events, oldest first. Events that arrive
    /// while the queue is replayed are delivered after it, still in order.
    pub fn flush_deferred_action_events(&self) {
        loop {
            let batch = {
                let mut queue = self.deferred_action_events.lock().unwrap();
                match queue.as_mut() {
                    None => return,
                    Some(q) if q.is_empty() => {
                        *queue = None;
                        return;
                    }
                    Some(q) => std::mem::take(q),
                }
            };
            let ls = self.action_listeners.lock().unwrap().clone();
            for event in batch {
                for l in ls.iter() {
                    match &event {
                        DeferredActionEvent::Started(a) => l.action_started(a),
                        DeferredActionEvent::Phase(id, phase, strategy) => {
                            l.action_phase(id, *phase, strategy)
                        }
                        DeferredActionEvent::Finished(a, r) => l.action_finished(a, r),
                    }
                }
            }
        }
    }

    /// Sets the invocation id (`BuildStarted.uuid`, BES `invocation_id`).
    pub fn set_invocation_id(&self, id: &str) {
        *self.invocation_id.lock().unwrap() = id.to_string();
    }

    pub fn invocation_id(&self) -> String {
        self.invocation_id.lock().unwrap().clone()
    }

    /// Sets the build request id (BES `StreamId.build_id`, REAPI `correlated_invocations_id`).
    pub fn set_build_request_id(&self, id: &str) {
        *self.build_request_id.lock().unwrap() = (!id.is_empty()).then(|| id.to_string());
    }

    pub fn build_request_id(&self) -> Option<String> {
        self.build_request_id.lock().unwrap().clone()
    }

    /// When set, [`BepEvent::Finished`] only records the exit code and the BEP file writers are
    /// no-ops: the owner finalizes the stream (see `BuildObserver::finish` in `zel-server`).
    pub fn set_deferred_finish(&self, on: bool) {
        self.deferred_finish
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// Exit code recorded by a deferred [`BepEvent::Finished`], if any.
    pub fn take_deferred_exit(&self) -> Option<(String, i32)> {
        self.deferred_exit.lock().unwrap().take()
    }

    fn is_deferred(&self) -> bool {
        self.deferred_finish
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Configuration id used by the coarse [`BepEvent`] variants (`ConfigurationId.id`).
    pub fn set_default_config_id(&self, id: &str) {
        *self.config_id.lock().unwrap() = id.to_string();
    }

    pub fn default_config_id(&self) -> String {
        self.config_id.lock().unwrap().clone()
    }

    /// Installs the `--output_filter` applied to tagged non-ERROR, non-DEBUG events.
    pub fn set_output_filter(&self, filter: OutputFilter) {
        *self.output_filter.lock().unwrap() = filter;
    }

    pub fn show_output(&self, tag: &str) -> bool {
        self.output_filter.lock().unwrap().show_output(tag)
    }

    /// Registers a handler that receives every subsequently reported event immediately.
    pub fn add_handler(&self, h: Arc<dyn EventHandler>) {
        self.handlers.lock().unwrap().push(h);
    }

    /// Reports an event: records it and streams it to all handlers right away.
    pub fn handle(&self, event: Event) {
        if matches!(
            event.kind,
            EventKind::Error | EventKind::Fatal | EventKind::Fail | EventKind::Timeout
        ) {
            let mut sensed = self.error_sensing.lock().unwrap();
            sensed.0 = true;
            if sensed.1.is_none() {
                sensed.1 = event.detailed_exit_code.clone();
            }
        }
        if event.kind != EventKind::Error && event.kind != EventKind::Debug {
            if let Some(tag) = &event.tag {
                if !self.show_output(tag) {
                    return;
                }
            }
        }
        let handlers: Vec<Arc<dyn EventHandler>> = self.handlers.lock().unwrap().clone();
        for h in &handlers {
            h.handle(&event);
        }
        if event.kind == EventKind::Stdout || event.kind == EventKind::Stderr {
            if let Some(s) = self.bep.lock().unwrap().streamer.clone() {
                if event.kind == EventKind::Stdout {
                    s.report_stdout(&event.message);
                } else {
                    s.report_stderr(&event.message);
                }
            }
        } else if matches!(
            event.kind,
            EventKind::Error
                | EventKind::Warning
                | EventKind::Info
                | EventKind::Debug
                | EventKind::Fail
                | EventKind::Subcommand
                | EventKind::Cancelled
                | EventKind::Fatal
        ) {
            // The terminal text of these events also rides on BEP progress events.
            if let Some(s) = self.bep.lock().unwrap().streamer.clone() {
                let mut line = event.format_console_line();
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                s.report_stderr(&line);
            }
        }
        self.events.lock().unwrap().push(event);
    }

    pub fn flush_handlers(&self) {
        let handlers: Vec<Arc<dyn EventHandler>> = self.handlers.lock().unwrap().clone();
        for h in &handlers {
            h.flush();
        }
    }

    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    pub fn has_errors(&self) -> bool {
        self.error_sensing.lock().unwrap().0
    }

    pub fn first_detailed_exit_code(&self) -> Option<zel_util::DetailedExitCode> {
        self.error_sensing.lock().unwrap().1.clone()
    }

    // ------------------------------------------------------------------ BEP

    /// `--experimental_bep_target_summary`.
    pub fn publish_target_summaries(&self) -> bool {
        self.bep.lock().unwrap().publish_target_summary
    }

    /// Adds a BEP transport (must be called before the first BEP event).
    pub fn add_bep_transport(&self, t: Arc<dyn BuildEventTransport>) {
        self.bep.lock().unwrap().transports.push(t);
        self.announce_bep_transports();
    }

    /// `AnnounceBuildEventTransportsEvent`: tells the handlers which transports are open.
    fn announce_bep_transports(&self) {
        let announced: Vec<(usize, String)> = self
            .bep
            .lock()
            .unwrap()
            .transports
            .iter()
            .map(|t| (transport_id(t), t.name()))
            .collect();
        if announced.is_empty() {
            return;
        }
        for h in self.handlers.lock().unwrap().clone() {
            h.bep_transports_announced(&announced);
        }
    }

    /// Opens `--build_event_{json,binary,text}_file` transports; returns error messages for the
    /// files that could not be opened.
    pub fn configure_bep(&self, opts: &bep::BepOptions) -> Vec<String> {
        let mut errors = Vec::new();
        let mut st = self.bep.lock().unwrap();
        st.publish_all_actions = opts.publish_all_actions;
        st.publish_target_summary = opts.publish_target_summary;
        st.outerr_chunk_size = opts.bes_outerr_chunk_size;
        st.outerr_buffer_size = Some(opts.bes_outerr_buffer_size);
        for r in opts.open_file_transports() {
            match r {
                Ok(t) => st.transports.push(t),
                Err(e) => errors.push(e),
            }
        }
        drop(st);
        self.announce_bep_transports();
        errors
    }

    /// The BEP streamer, created on first use with the in-memory history transport and all
    /// configured transports.
    pub fn bep_streamer(&self) -> Arc<BuildEventStreamer> {
        let mut st = self.bep.lock().unwrap();
        if let Some(s) = &st.streamer {
            return s.clone();
        }
        let mut ts: Vec<Arc<dyn BuildEventTransport>> = vec![st.history.clone()];
        ts.extend(st.transports.iter().cloned());
        let s = Arc::new(BuildEventStreamer::new(ts, st.publish_all_actions));
        s.set_outerr_chunk_size(st.outerr_chunk_size);
        if let Some(n) = st.outerr_buffer_size {
            s.set_outerr_buffer_size(n);
        }
        let handlers = self.handlers.clone();
        s.set_transport_closed_listener(Arc::new(move |id| {
            for h in handlers.lock().unwrap().clone() {
                h.bep_transport_closed(id);
            }
        }));
        st.streamer = Some(s.clone());
        s
    }

    /// Posts a fully built BEP node.
    pub fn post_bep_node(&self, node: BuildEventNode) {
        self.bep_streamer().post(node);
    }

    /// Compatibility entry point mapping the coarse [`BepEvent`] variants onto real
    /// `build_event_stream.BuildEvent` protos.
    pub fn post_bep(&self, bep: BepEvent) {
        let s = self.bep_streamer();
        let cfg = self.default_config_id();
        match bep {
            BepEvent::Started {
                uuid,
                command,
                workspace_directory,
                server_pid,
            } => {
                let now = now_millis();
                let host = std::env::var("HOSTNAME").unwrap_or_default();
                let user = std::env::var("USER").unwrap_or_default();
                s.post(BepBuilder::build_started(
                    &uuid,
                    now,
                    BUILD_TOOL_VERSION,
                    "",
                    &command,
                    &workspace_directory,
                    &workspace_directory,
                    server_pid as i64,
                    &host,
                    &user,
                    vec![ids::progress(0), ids::build_finished()],
                ));
            }
            BepEvent::Progress { stdout, stderr } => {
                s.report_stdout(&stdout);
                s.report_stderr(&stderr);
            }
            BepEvent::TargetConfigured { label, rule_kind } => {
                s.post(BepBuilder::target_configured(
                    &label,
                    &cfg,
                    &format!("{rule_kind} rule"),
                    &[],
                    None,
                    true,
                ));
            }
            BepEvent::TargetComplete { label, success } => {
                s.post(BepBuilder::target_completed(
                    &label,
                    &cfg,
                    success,
                    &[],
                    &[],
                    None,
                ));
            }
            BepEvent::TestResult {
                label,
                status,
                duration_ms,
            } => {
                let st = if [
                    "NO_STATUS",
                    "PASSED",
                    "FLAKY",
                    "TIMEOUT",
                    "FAILED",
                    "INCOMPLETE",
                    "REMOTE_FAILURE",
                    "FAILED_TO_BUILD",
                    "TOOL_HALTED_BEFORE_TESTING",
                ]
                .contains(&status.as_str())
                {
                    status
                } else {
                    "NO_STATUS".to_string()
                };
                s.post(BepBuilder::test_result(
                    &label,
                    &cfg,
                    0,
                    0,
                    1,
                    &st,
                    false,
                    now_millis() - duration_ms as i64,
                    duration_ms as i64,
                    &[],
                    "local",
                    0,
                ));
            }
            BepEvent::Finished {
                exit_code_name,
                exit_code,
            } => {
                if self.is_deferred() {
                    *self.deferred_exit.lock().unwrap() = Some((exit_code_name, exit_code));
                    return;
                }
                s.post(BepBuilder::build_finished(
                    &exit_code_name,
                    exit_code,
                    now_millis(),
                    None,
                ));
                s.post(BepBuilder::build_metrics(Msg::new(
                    "build_event_stream.BuildMetrics",
                )));
                s.post(BepBuilder::build_tool_logs(&[]));
                s.post(BepBuilder::convenience_symlinks(&[]));
            }
        }
    }

    /// Closes the BEP stream (aborting unposted announced events) and its transports.
    pub fn finish_bep(&self) {
        let (s, transports) = {
            let st = self.bep.lock().unwrap();
            (st.streamer.clone(), st.transports.clone())
        };
        match s {
            Some(s) => s.close(),
            // No event ever created the streamer: close the transports directly.
            None => {
                let handlers = self.handlers.lock().unwrap().clone();
                for t in &transports {
                    let _ = t.close();
                    for h in &handlers {
                        h.bep_transport_closed(transport_id(t));
                    }
                }
            }
        }
    }

    /// All BEP events emitted so far, as full `BuildEvent` protos.
    pub fn bep_history(&self) -> Vec<Msg> {
        self.bep
            .lock()
            .unwrap()
            .history
            .events
            .lock()
            .unwrap()
            .clone()
    }

    /// Writes BEP JSON lines (`--build_event_json_file`) from the recorded history.
    pub fn write_bep_json_file(&self, fs: &dyn FileSystem, path: &PathFragment) -> io::Result<()> {
        if self.is_deferred() {
            return Ok(());
        }
        self.finish_bep();
        let mut out = Vec::new();
        for ev in self.bep_history() {
            out.extend(bep::serialize_event(bep::BepFormat::Json, &ev));
        }
        fs.write_file(path, &out)
    }

    /// Writes BEP lines regardless of deferral (after the stream has been finalized).
    pub fn force_write_bep_file(
        &self,
        fs: &dyn FileSystem,
        path: &PathFragment,
        format: bep::BepFormat,
    ) -> io::Result<()> {
        self.force_write_bep_file_with_conversion(fs, path, format, true)
    }

    /// Writes BEP lines regardless of deferral, honoring `path_conversion`.
    pub fn force_write_bep_file_with_conversion(
        &self,
        fs: &dyn FileSystem,
        path: &PathFragment,
        format: bep::BepFormat,
        path_conversion: bool,
    ) -> io::Result<()> {
        self.force_write_bep_file_with_options(fs, path, format, path_conversion, None)
    }

    /// Writes BEP lines regardless of deferral, honoring `path_conversion` and optional
    /// remote `bytestream_prefix`.
    pub fn force_write_bep_file_with_options(
        &self,
        fs: &dyn FileSystem,
        path: &PathFragment,
        format: bep::BepFormat,
        path_conversion: bool,
        bytestream_prefix: Option<&str>,
    ) -> io::Result<()> {
        self.finish_bep();
        let mut out = Vec::new();
        for ev in self.bep_history() {
            let ev = if !path_conversion {
                bes::rewrite_bep_event(&ev, false, None)
            } else {
                ev
            };
            out.extend(bep::serialize_event_with_options(
                format,
                &ev,
                path_conversion,
                bytestream_prefix,
            ));
        }
        if let Some(parent) = path.parent_directory() {
            let _ = fs.create_directory_and_parents(&parent);
        }
        fs.write_file(path, &out)
    }

    /// Writes a BEP file applying `--build_event_*_file_path_conversion` and optional
    /// [`bes::ByteStreamBuildEventArtifactUploader`].
    pub fn force_write_bep_file_with(
        &self,
        fs: &dyn FileSystem,
        path: &PathFragment,
        format: bep::BepFormat,
        path_conversion: bool,
        uploader: Option<&bes::ByteStreamBuildEventArtifactUploader>,
    ) -> io::Result<()> {
        self.finish_bep();
        let mut out = Vec::new();
        for ev in self.bep_history() {
            let transformed = if uploader.is_some() && path_conversion {
                let normalized = bep::apply_file_path_conversion(&ev, true, None);
                bes::rewrite_bep_event(&normalized, true, uploader)
            } else if !path_conversion {
                bes::rewrite_bep_event(&ev, false, None)
            } else {
                ev
            };
            out.extend(bep::serialize_event_with_options(
                format,
                &transformed,
                path_conversion,
                None,
            ));
        }
        if let Some(parent) = path.parent_directory() {
            let _ = fs.create_directory_and_parents(&parent);
        }
        fs.write_file(path, &out)
    }

    /// Writes the delimited binary BEP stream (`--build_event_binary_file`).
    pub fn write_bep_binary_file(
        &self,
        fs: &dyn FileSystem,
        path: &PathFragment,
    ) -> io::Result<()> {
        if self.is_deferred() {
            return Ok(());
        }
        self.finish_bep();
        let mut out = Vec::new();
        for ev in self.bep_history() {
            out.extend(bep::serialize_event(bep::BepFormat::Binary, &ev));
        }
        fs.write_file(path, &out)
    }

    /// Writes the text-format BEP stream (`--build_event_text_file`).
    pub fn write_bep_text_file(&self, fs: &dyn FileSystem, path: &PathFragment) -> io::Result<()> {
        if self.is_deferred() {
            return Ok(());
        }
        self.finish_bep();
        let mut out = Vec::new();
        for ev in self.bep_history() {
            out.extend(bep::serialize_event(bep::BepFormat::Text, &ev));
        }
        fs.write_file(path, &out)
    }
}

pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// High-level Build Event Protocol (`build_event_stream.proto`) event variants (compat layer).
/// New code should build events with [`bep::BepBuilder`] and call [`Reporter::post_bep_node`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BepEvent {
    Started {
        uuid: String,
        command: String,
        workspace_directory: String,
        server_pid: u32,
    },
    Progress {
        stdout: String,
        stderr: String,
    },
    TargetConfigured {
        label: String,
        rule_kind: String,
    },
    TargetComplete {
        label: String,
        success: bool,
    },
    TestResult {
        label: String,
        status: String,
        duration_ms: u64,
    },
    Finished {
        exit_code_name: String,
        exit_code: i32,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_vfs::InMemoryFileSystem;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    impl ActionListener for Recorder {
        fn action_started(&self, a: &ActionInfo) {
            self.0.lock().unwrap().push(format!("started {}", a.id));
        }
        fn action_phase(&self, id: &str, phase: SpawnPhase, _strategy: &str) {
            self.0.lock().unwrap().push(format!("{phase:?} {id}"));
        }
        fn action_finished(&self, a: &ActionInfo, _r: &ActionResultInfo) {
            self.0.lock().unwrap().push(format!("finished {}", a.id));
        }
    }

    fn info(id: &str) -> ActionInfo {
        ActionInfo {
            id: id.into(),
            ..Default::default()
        }
    }

    #[test]
    fn deferred_action_events_replay_in_order_after_flush() {
        let reporter = Reporter::new();
        let rec = Arc::new(Recorder::default());
        reporter.add_action_listener(rec.clone());
        reporter.action_started(&info("live"));
        reporter.defer_action_events();
        reporter.action_started(&info("a"));
        reporter.action_phase("a", SpawnPhase::Running, "local");
        reporter.action_finished(&info("a"), &ActionResultInfo::default());
        assert_eq!(*rec.0.lock().unwrap(), ["started live"]);
        reporter.flush_deferred_action_events();
        assert_eq!(
            *rec.0.lock().unwrap(),
            ["started live", "started a", "Running a", "finished a"]
        );
        // After the flush events are delivered directly again; a second flush is a no-op.
        reporter.action_started(&info("b"));
        reporter.flush_deferred_action_events();
        assert_eq!(rec.0.lock().unwrap().last().unwrap(), "started b");
        assert_eq!(rec.0.lock().unwrap().len(), 5);
    }

    #[test]
    fn discarded_deferred_action_events_are_never_delivered() {
        let reporter = Reporter::new();
        let rec = Arc::new(Recorder::default());
        reporter.add_action_listener(rec.clone());
        reporter.defer_action_events();
        reporter.action_started(&info("a"));
        reporter.discard_deferred_action_events();
        reporter.flush_deferred_action_events();
        reporter.action_started(&info("b"));
        assert_eq!(*rec.0.lock().unwrap(), ["started b"]);
    }

    #[test]
    fn reporter_json_file_uses_unresolvable_any_fallback() {
        let reporter = Reporter::new();
        let mut any = Msg::new("google.protobuf.Any");
        any.set_str("type_url", "type.googleapis.com/unknown.Message");
        let mut action = Msg::new("build_event_stream.ActionExecuted");
        action.set_msg("strategy_details", any);
        let mut event = Msg::new("build_event_stream.BuildEvent");
        event.set_msg("action", action);
        reporter.bep.lock().unwrap().history.send(&event);

        let fs = InMemoryFileSystem::default();
        let path = PathFragment::create("/bep.json");
        reporter.write_bep_json_file(&fs, &path).unwrap();
        assert_eq!(
            fs.read_file(&path).unwrap(),
            b"{\"id\":\"unknown\",\"exception\":\"InvalidProtocolBufferException\"}\n"
        );
    }

    #[test]
    fn test_reporter_and_bep_json() {
        let reporter = Reporter::new();
        reporter.handle(Event::info("Loading package //src"));
        reporter.post_bep(BepEvent::Started {
            uuid: "uuid-1".to_string(),
            command: "build".to_string(),
            workspace_directory: "/workspace".to_string(),
            server_pid: 1234,
        });
        reporter.post_bep(BepEvent::TargetConfigured {
            label: "//a:b".into(),
            rule_kind: "cc_library".into(),
        });
        reporter.post_bep(BepEvent::TargetComplete {
            label: "//a:b".into(),
            success: true,
        });
        reporter.post_bep(BepEvent::Finished {
            exit_code_name: "SUCCESS".to_string(),
            exit_code: 0,
        });

        let fs = InMemoryFileSystem::default();
        let bep_path = PathFragment::create("/bep.json");
        reporter.write_bep_json_file(&fs, &bep_path).unwrap();
        let content = String::from_utf8(fs.read_file(&bep_path).unwrap()).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert!(
            lines[0].starts_with("{\"id\":{\"started\":{}},\"children\":[{\"progress\":{}}"),
            "{}",
            lines[0]
        );
        assert!(content.contains("\"command\":\"build\""));
        assert!(
            content.contains("\"exitCode\":{\"name\":\"SUCCESS\"}"),
            "{content}"
        );
        assert!(content.contains("\"targetKind\":\"cc_library rule\""));
        assert!(lines.last().unwrap().contains("\"lastMessage\":true"));
    }

    #[test]
    fn handlers_stream_immediately() {
        let out = Arc::new(ui::BufferOutErr::default());
        let ui = ui::UiEventHandler::new(
            out.clone(),
            ui::UiOptions {
                color: ui::TriState::No,
                curses: ui::TriState::No,
                ..Default::default()
            },
        );
        let r = Reporter::new();
        r.add_handler(Arc::new(ui));
        r.handle(Event::info("first"));
        // Visible before the reporter is dropped or the command finishes: streaming.
        assert_eq!(out.err_string(), "INFO: first\n");
        r.handle(Event::error(None, "second"));
        assert_eq!(out.err_string(), "INFO: first\nERROR: second\n");
        assert_eq!(r.events().len(), 2);
        assert!(r.has_errors());
    }

    #[test]
    fn debug_all_events_prints_action_output_and_transport_events() {
        let out = Arc::new(ui::BufferOutErr::default());
        let ui = Arc::new(ui::UiEventHandler::new(
            out.clone(),
            ui::UiOptions {
                color: ui::TriState::No,
                curses: ui::TriState::No,
                debug_all_events: true,
                max_stdouterr_bytes: 8,
                ..Default::default()
            },
        ));
        let r = Reporter::new();
        r.add_handler(ui.clone());
        r.handle(Event::error(None, "boom").with_process_output("out", ""));
        r.handle(Event::error(None, "big").with_process_output("", "0123456789"));
        ui.bep_transports_announced(vec![(7, "T".into())]);
        ui.bep_transport_closed(7);
        let e = out.err_string();
        assert!(e.contains("ERROR: boom\n... with STDOUT: out\n"), "{e}");
        assert!(!e.contains("... with STDERR: \n"), "{e}");
        assert!(
            e.contains("... with STDERR: stderr (<inline>) 10 exceeds"),
            "{e}"
        );
        assert!(e.contains("INFO: Transports announced: T\n"), "{e}");
        assert!(e.contains("INFO: Transport T closed\n"), "{e}");
    }

    #[test]
    fn reporter_recognizes_all_error_kinds() {
        for kind in [
            EventKind::Error,
            EventKind::Fatal,
            EventKind::Fail,
            EventKind::Timeout,
        ] {
            let reporter = Reporter::new();
            reporter.handle(Event::of(kind, None, "failure"));
            assert!(reporter.has_errors(), "{kind:?}");
        }
        let reporter = Reporter::new();
        reporter.handle(Event::warning(None, "warning"));
        assert!(!reporter.has_errors());
    }

    #[test]
    fn reporter_retains_first_error_detailed_exit_code() {
        use zel_util::{DetailedExitCode, ExitCode};
        let reporter = Reporter::new();
        let first = DetailedExitCode::from_exit_code(ExitCode::BUILD_FAILURE);
        let second = DetailedExitCode::from_exit_code(ExitCode::TESTS_FAILED);
        reporter.handle(Event::info("ignored").with_detailed_exit_code(second.clone()));
        reporter.handle(Event::error(None, "without detail"));
        reporter.handle(
            Event::of(EventKind::Fatal, None, "first").with_detailed_exit_code(first.clone()),
        );
        reporter.handle(Event::error(None, "second").with_detailed_exit_code(second));
        assert_eq!(reporter.first_detailed_exit_code(), Some(first));
    }

    #[test]
    fn reporter_senses_filtered_error_events() {
        use zel_util::{DetailedExitCode, ExitCode};
        for kind in [EventKind::Fatal, EventKind::Fail, EventKind::Timeout] {
            let reporter = Reporter::new();
            reporter.set_output_filter(OutputFilter::OutputNothing);
            let code = DetailedExitCode::from_exit_code(ExitCode::BUILD_FAILURE);
            reporter.handle(
                Event::of(kind, None, "filtered")
                    .with_tag("//filtered")
                    .with_detailed_exit_code(code.clone()),
            );
            assert!(reporter.events().is_empty(), "{kind:?}");
            assert!(reporter.has_errors(), "{kind:?}");
            assert_eq!(reporter.first_detailed_exit_code(), Some(code));
        }
    }

    #[test]
    fn event_kind_names() {
        assert_eq!("warning".parse::<EventKind>(), Ok(EventKind::Warning));
        assert_eq!(EventKind::Subcommand.prefix(), "SUBCOMMAND: ");
        assert_eq!(
            Event::error(
                Some(Location {
                    file: "a".into(),
                    line: 1,
                    column: 2
                }),
                "m"
            )
            .to_string(),
            "ERROR: a:1:2: m"
        );
        assert_eq!(
            Location {
                file: "pkg/BUILD".into(),
                line: 0,
                column: 0,
            }
            .to_string(),
            "pkg/BUILD"
        );
        assert_eq!(
            Location {
                file: "pkg/BUILD".into(),
                line: 12,
                column: 0,
            }
            .to_string(),
            "pkg/BUILD:12"
        );

        // Raw non-UTF8 bytes pass verbatim to stdout/stderr, and OutputFilter drops non-matching
        // tagged warnings/output while keeping errors and debug events.
        let out = Arc::new(ui::BufferOutErr::default());
        let ui_h = ui::UiEventHandler::new(
            out.clone(),
            ui::UiOptions {
                color: ui::TriState::No,
                curses: ui::TriState::No,
                ..Default::default()
            },
        );
        let r = Reporter::new();
        r.add_handler(Arc::new(ui_h));
        r.set_output_filter(OutputFilter::from_regex("//keep/.*").unwrap());
        r.handle(Event::stdout_bytes(vec![0xff, 0xfe, b'\n']).with_tag("//keep/pkg:t"));
        r.handle(Event::warning(None, "drop me").with_tag("//drop/pkg:t"));
        r.handle(Event::warning(None, "keep me").with_tag("//keep/pkg:t"));
        r.handle(Event::error(None, "err always kept").with_tag("//drop/pkg:t"));
        assert_eq!(out.take_out(), vec![0xff, 0xfe, b'\n']);
        let err_s = out.err_string();
        assert!(!err_s.contains("drop me"), "{err_s}");
        assert!(
            err_s.contains("keep me") && err_s.contains("err always kept"),
            "{err_s}"
        );
    }
}
