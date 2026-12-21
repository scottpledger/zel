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

//! Bazel Server runtime, `CommandDispatcher`, `BlazeDirectories`, and `CommandServer` RPC daemon.
//! Mirrors `src/main/java/com/google/devtools/build/lib/server` and `build/lib/runtime`.

//! Skyframe introspection: Skyfocus active-directory pruning (`SkyfocusExecutor`), the
//! `--experimental_skyframe_memory_dump` / `dump --memory` node accounting and the periodic
//! thread dumps of `ThreadDumpModule`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zel_skyframe::{InMemoryMemoizingEvaluator, SkyFunctionName, SkyKey};

/// Skyfocus state kept between commands (`SkyfocusState`).
#[derive(Debug, Default, Clone)]
pub struct FocusState {
    /// Workspace-root-relative active directories, normalized without leading `//` or trailing `/`.
    pub active_directories: Vec<String>,
    /// Whether the graph has been focused on `active_directories`.
    pub focused: bool,
    pub working_set: Vec<SkyKey>,
    pub frontier: Vec<SkyKey>,
}

/// `FrontierViolationCheckConverter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontierViolationCheck {
    Strict,
    Warn,
    Disabled,
}

/// `SkyfocusDumpEnumConverter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkyfocusDump {
    None,
    Count,
    Verbose,
}

pub fn normalize_active_directory(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("//")
        .trim_matches('/')
        .to_string()
}

pub fn parse_active_directories(raw: &str) -> Vec<String> {
    let mut dirs: Vec<String> = raw
        .split(',')
        .map(normalize_active_directory)
        .filter(|d| !d.is_empty())
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Whether `key` is a file-system node of the workspace beneath one of `dirs`.
pub fn is_active_leaf(key: &SkyKey, workspace: &str, dirs: &[String]) -> bool {
    let rp = match key {
        SkyKey::FileState(rp) | SkyKey::File(rp) | SkyKey::DirectoryListingState(rp) => rp,
        _ => return false,
    };
    if rp.root().path_string() != workspace {
        return false;
    }
    let rel = rp.root_relative_path().path_string();
    dirs.iter().any(|d| {
        rel == d
            || rel
                .strip_prefix(d.as_str())
                .is_some_and(|r| r.starts_with('/'))
    })
}

/// Changed file-system nodes in the workspace that are outside of every active directory.
pub fn frontier_violations(
    changed: &[SkyKey],
    workspace: &str,
    dirs: &[String],
    frontier: &[SkyKey],
) -> Vec<SkyKey> {
    let mut v: Vec<SkyKey> = changed
        .iter()
        .filter(|k| {
            matches!(k, SkyKey::FileState(_) | SkyKey::DirectoryListingState(_))
                && !is_active_leaf(k, workspace, dirs)
                && frontier.contains(k)
        })
        .cloned()
        .collect();
    v.sort();
    v
}

/// `FrontierViolationChecker`: `Err` carries the error text under `strict`.
pub fn check_frontier_violations(
    mode: FrontierViolationCheck,
    violations: &[SkyKey],
) -> (Option<String>, Option<String>) {
    if violations.is_empty() || mode == FrontierViolationCheck::Disabled {
        return (None, None);
    }
    let list: Vec<String> = violations
        .iter()
        .take(10)
        .map(|k| format!("  {k}"))
        .collect();
    let msg = format!(
        "Skyfocus detected {} change(s) outside of the active directories:\n{}\n\
         Run 'clean' or change --experimental_active_directories to pick them up.",
        violations.len(),
        list.join("\n")
    );
    match mode {
        FrontierViolationCheck::Strict => (Some(msg), None),
        _ => (None, Some(msg)),
    }
}

pub fn parse_violation_check(raw: Option<&str>) -> FrontierViolationCheck {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        Some("warn") => FrontierViolationCheck::Warn,
        Some("disabled") => FrontierViolationCheck::Disabled,
        _ => FrontierViolationCheck::Strict,
    }
}

pub fn parse_focus_dump(raw: Option<&str>) -> SkyfocusDump {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        Some("count") => SkyfocusDump::Count,
        Some("verbose") => SkyfocusDump::Verbose,
        _ => SkyfocusDump::None,
    }
}

/// Focuses the graph on `state.active_directories`, recording the working set and frontier.
/// Returns the INFO lines to print (`--experimental_skyfocus_dump_keys`).
pub fn run_skyfocus(
    ev: &InMemoryMemoizingEvaluator,
    workspace: &str,
    state: &mut FocusState,
    dump: SkyfocusDump,
) -> Vec<String> {
    let before = ev.node_count();
    let dirs = state.active_directories.clone();
    let r = ev.focus(|k| is_active_leaf(k, workspace, &dirs));
    state.focused = true;
    state.working_set = r.working_set;
    state.frontier = r.frontier;
    let mut lines = vec![format!(
        "INFO: Skyfocus: {} node(s) in the working set, {} in the frontier; {} of {} node(s) swept.",
        state.working_set.len(),
        state.frontier.len(),
        r.removed,
        before
    )];
    match dump {
        SkyfocusDump::None => {}
        SkyfocusDump::Count => {
            lines.push(format!("Working set: {}", state.working_set.len()));
            lines.push(format!("Frontier: {}", state.frontier.len()));
        }
        SkyfocusDump::Verbose => {
            lines.push("Working set:".into());
            lines.extend(state.working_set.iter().map(|k| format!("  {k}")));
            lines.push("Frontier:".into());
            lines.extend(state.frontier.iter().map(|k| format!("  {k}")));
        }
    }
    lines
}

/// `dump --skyframe=changed` over the accumulated change log.
pub fn render_changed(ev: &InMemoryMemoizingEvaluator, out: &mut Vec<u8>) {
    use std::io::Write;
    let log = ev.change_log();
    let mut changed: Vec<&zel_skyframe::EvaluationChange> = log.changed.iter().collect();
    changed.sort_by_key(|c| c.key.to_string());
    let _ = writeln!(out, "Values created or changed by the last command:");
    for c in &changed {
        let _ = writeln!(out, "  {}", c.key);
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Values re-evaluated to an equal value, which stopped the invalidation:"
    );
    let mut pruned: Vec<String> = log
        .pruned
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    pruned.sort();
    for k in pruned {
        let _ = writeln!(out, "  {k}");
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Changed values without changed dependencies, the origins of the changes:"
    );
    for c in changed.iter().filter(|c| c.changed_deps.is_empty()) {
        let _ = writeln!(out, "  {}", c.key);
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Changed values and the changed dependencies that caused them:"
    );
    for c in changed.iter().filter(|c| !c.changed_deps.is_empty()) {
        let _ = writeln!(out, "  {}", c.key);
        for d in &c.changed_deps {
            let _ = writeln!(out, "    {d}");
        }
    }
}

/// Options of `dump --memory` and `--experimental_skyframe_memory_dump`.
#[derive(Debug, Default, Clone)]
pub struct MemoryDumpOptions {
    pub needle: Option<String>,
    /// `<node type>:<node>` of a non-`full` `dump --memory` (e.g. `PACKAGE:src`).
    pub subject: Option<(String, String)>,
    pub no_precomputed: bool,
    pub bytes: bool,
    pub count: bool,
}

/// Per-function node accounting. Native values are not object graphs, so the "size" of a node is
/// the length of its debug rendering, a stable proxy that ranks nodes the way retained size would.
pub fn memory_stats(
    ev: &InMemoryMemoizingEvaluator,
    functions: &[SkyFunctionName],
    opts: &MemoryDumpOptions,
) -> BTreeMap<String, (usize, usize)> {
    let mut rows: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (k, v) in ev.snapshot_values(functions) {
        if opts.no_precomputed && k.function_name() == SkyFunctionName::PRECOMPUTED {
            continue;
        }
        if let Some((ty, node)) = &opts.subject {
            if !k.function_name().to_string().starts_with(ty.as_str())
                || !k.to_string().contains(node.as_str())
            {
                continue;
            }
        }
        if let Some(n) = &opts.needle {
            if !k.to_string().contains(n.as_str()) {
                continue;
            }
        }
        let e = rows.entry(k.function_name().to_string()).or_default();
        e.0 += 1;
        e.1 += format!("{v:?}").len();
    }
    rows
}

pub fn render_memory(rows: &BTreeMap<String, (usize, usize)>, opts: &MemoryDumpOptions) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let mut sorted: Vec<(&String, &(usize, usize))> = rows.iter().collect();
    sorted.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(b.0)));
    for (f, (n, b)) in sorted {
        let _ = match (opts.count, opts.bytes) {
            (true, false) => writeln!(s, "{n:>12} {f}"),
            (false, true) => writeln!(s, "{b:>12} {f}"),
            _ => writeln!(s, "{n:>12} {b:>12} {f}"),
        };
    }
    s
}

/// `<output_base>/skyframe_memory.json` (`--experimental_skyframe_memory_dump=json`).
pub fn write_memory_json(
    output_base: &Path,
    rows: &BTreeMap<String, (usize, usize)>,
) -> std::io::Result<PathBuf> {
    let entries: Vec<String> = rows
        .iter()
        .map(|(f, (n, b))| format!("  {{\"function\": \"{f}\", \"count\": {n}, \"bytes\": {b}}}"))
        .collect();
    let path = output_base.join("skyframe_memory.json");
    std::fs::write(&path, format!("[\n{}\n]\n", entries.join(",\n")))?;
    Ok(path)
}

/// Parses the comma-separated words of `dump --memory=...` / `--experimental_skyframe_memory_dump`.
pub fn parse_memory_words(spec: &str) -> MemoryDumpOptions {
    let mut o = MemoryDumpOptions::default();
    let mut parts = spec.splitn(3, ':');
    let words = parts.next().unwrap_or("");
    if let (Some(ty), Some(node)) = (parts.next(), parts.next()) {
        o.subject = Some((ty.to_ascii_uppercase(), node.to_string()));
    }
    for w in words.split(',') {
        match w {
            "count" => o.count = true,
            "bytes" => o.bytes = true,
            "noprecomputed" => o.no_precomputed = true,
            w => {
                if let Some(n) = w.strip_prefix("needle=") {
                    o.needle = Some(n.to_string());
                }
            }
        }
    }
    o
}

/// Periodic thread dumps (`ThreadDumpModule`) into `<output_base>/server/thread_dumps/`.
///
/// A dump is written every `interval`, and also once whenever no activity was reported through
/// [`ThreadDumper::note_activity`] for `inactivity` (the analog of the action execution
/// inactivity trigger). A zero duration disables the corresponding trigger.
pub struct ThreadDumper {
    running: Mutex<Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>>,
    last_activity: Arc<Mutex<std::time::Instant>>,
}

impl ThreadDumper {
    pub fn new() -> Self {
        Self {
            running: Mutex::new(None),
            last_activity: Arc::new(Mutex::new(std::time::Instant::now())),
        }
    }

    pub fn note_activity(&self) {
        *self.last_activity.lock().unwrap() = std::time::Instant::now();
    }

    /// (Re)configures the dumper for one command; a disabled configuration stops it.
    pub fn configure(&self, enabled: bool, interval: Duration, inactivity: Duration, dir: PathBuf) {
        self.shutdown();
        if !enabled || (interval.is_zero() && inactivity.is_zero()) {
            return;
        }
        let _ = std::fs::create_dir_all(&dir);
        self.note_activity();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let last = self.last_activity.clone();
        let handle = std::thread::spawn(move || {
            let nonzero = [interval, inactivity]
                .into_iter()
                .filter(|d| !d.is_zero())
                .min()
                .unwrap_or(Duration::from_millis(20));
            let tick = Duration::from_millis(10).min(nonzero);
            let mut since_dump = std::time::Instant::now();
            let mut inactivity_fired = false;
            while !flag.load(Ordering::SeqCst) {
                std::thread::sleep(tick);
                let idle = last.lock().unwrap().elapsed();
                if idle < inactivity {
                    inactivity_fired = false;
                }
                let periodic = !interval.is_zero() && since_dump.elapsed() >= interval;
                let inactive = !inactivity.is_zero() && idle >= inactivity && !inactivity_fired;
                if periodic || inactive {
                    since_dump = std::time::Instant::now();
                    inactivity_fired = inactive;
                    let _ = write_thread_dump(&dir);
                }
            }
        });
        *self.running.lock().unwrap() = Some((stop, handle));
    }

    pub fn shutdown(&self) {
        if let Some((stop, handle)) = self.running.lock().unwrap().take() {
            stop.store(true, Ordering::SeqCst);
            let _ = handle.join();
        }
    }
}

impl Drop for ThreadDumper {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Default for ThreadDumper {
    fn default() -> Self {
        Self::new()
    }
}

/// Writes one dump file and returns its path. Linux lists every thread with its name and state;
/// elsewhere the dump records the thread count only.
pub fn write_thread_dump(dir: &Path) -> std::io::Result<PathBuf> {
    use std::fmt::Write;
    std::fs::create_dir_all(dir)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut text = String::new();
    let _ = writeln!(text, "Thread dump at {stamp} ms since the epoch");
    let _ = writeln!(text, "pid: {}", std::process::id());
    let mut listed = false;
    if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
        let mut rows = Vec::new();
        for t in tasks.flatten() {
            let p = t.path();
            let name = std::fs::read_to_string(p.join("comm")).unwrap_or_default();
            let state = std::fs::read_to_string(p.join("status"))
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("State:").map(|v| v.trim().to_string()))
                })
                .unwrap_or_default();
            rows.push(format!(
                "\"{}\" tid={} state={}",
                name.trim(),
                t.file_name().to_string_lossy(),
                state
            ));
        }
        rows.sort();
        let _ = writeln!(text, "threads: {}", rows.len());
        for r in rows {
            let _ = writeln!(text, "{r}");
        }
        listed = true;
    }
    if !listed {
        let n = std::thread::available_parallelism()
            .map(std::num::NonZero::get)
            .unwrap_or(1);
        let _ = writeln!(text, "threads: unavailable on this platform (cpus: {n})");
    }
    let path = dir.join(format!("threads-{stamp}.txt"));
    std::fs::write(&path, text)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_directory_parsing_and_matching() {
        assert_eq!(
            parse_active_directories("//b/c/, a ,,a"),
            vec!["a".to_string(), "b/c".to_string()]
        );
        assert_eq!(
            parse_violation_check(Some("WARN")),
            FrontierViolationCheck::Warn
        );
        assert_eq!(parse_violation_check(None), FrontierViolationCheck::Strict);
        assert_eq!(parse_focus_dump(Some("verbose")), SkyfocusDump::Verbose);
    }

    #[test]
    fn violations_follow_the_mode() {
        let key = SkyKey::Precomputed("x".into());
        assert_eq!(
            check_frontier_violations(FrontierViolationCheck::Strict, &[]),
            (None, None)
        );
        let (err, warn) =
            check_frontier_violations(FrontierViolationCheck::Strict, std::slice::from_ref(&key));
        assert!(err.is_some() && warn.is_none());
        let (err, warn) =
            check_frontier_violations(FrontierViolationCheck::Warn, std::slice::from_ref(&key));
        assert!(err.is_none() && warn.is_some());
        assert_eq!(
            check_frontier_violations(FrontierViolationCheck::Disabled, &[key]),
            (None, None)
        );
    }

    #[test]
    fn memory_words_and_json() {
        let o = parse_memory_words("deep,count,needle=foo,noprecomputed:PACKAGE:src");
        assert!(o.count && o.no_precomputed && !o.bytes);
        assert_eq!(o.needle.as_deref(), Some("foo"));
        assert_eq!(o.subject, Some(("PACKAGE".into(), "src".into())));
        let dir = std::env::temp_dir().join(format!("zel-intro-mem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut rows = BTreeMap::new();
        rows.insert("FILE".to_string(), (2usize, 40usize));
        let p = write_memory_json(&dir, &rows).unwrap();
        let text = std::fs::read_to_string(p).unwrap();
        assert!(text.contains("\"function\": \"FILE\", \"count\": 2, \"bytes\": 40"));
        assert!(render_memory(&rows, &o).contains("2 FILE"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn periodic_and_inactivity_thread_dumps_are_written() {
        let dir = std::env::temp_dir().join(format!("zel-intro-td-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let d = ThreadDumper::new();
        d.configure(
            false,
            Duration::from_millis(10),
            Duration::ZERO,
            dir.clone(),
        );
        assert!(!dir.exists());
        d.configure(true, Duration::from_millis(30), Duration::ZERO, dir.clone());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::fs::read_dir(&dir)
            .map(std::iter::Iterator::count)
            .unwrap_or(0)
            == 0
        {
            assert!(
                std::time::Instant::now() < deadline,
                "no thread dump written"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        d.shutdown();
        let f = std::fs::read_dir(&dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(std::fs::read_to_string(f).unwrap().contains("threads"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
