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

//! Spawn execution logs (`--execution_log_json_file`, `--execution_log_binary_file`,
//! `--execution_log_compact_file` and the `--experimental_execution_log_*` aliases).
//!
//! * JSON: one `SpawnExec` (spawn.proto) per line in canonical protobuf JSON.
//! * Binary: varint-delimited `SpawnExec` messages.
//! * Compact: varint-delimited `ExecLogEntry` messages (an `Invocation` entry, interned `File`
//!   / `InputSet` entries, then one `Spawn` entry per spawn) inside a zstd frame. The frame uses
//!   raw (stored) blocks: a valid zstd stream that any decoder accepts, without compression.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;
use std::sync::Mutex;
use zel_proto::dynamic::{Msg, Value};

/// Flag values for the execution log outputs.
#[derive(Debug, Clone, Default)]
pub struct ExecLogOptions {
    pub json_file: Option<String>,
    pub binary_file: Option<String>,
    pub compact_file: Option<String>,
    pub include_spawn_metrics: bool,
    /// `--execution_log_sort` (default true): sort the JSON/binary logs with `StableSort`.
    pub sort: bool,
    pub hash_function_name: String,
    /// `--remote_default_exec_properties`, which `PlatformUtils.getPlatformProto` applies.
    pub default_exec_properties: Vec<(String, String)>,
}

impl ExecLogOptions {
    /// Reads `--execution_log_{json,binary,compact}_file` and the `--experimental_` spellings
    /// (`--experimental_execution_log_file` is the binary log).
    pub fn from_flags(get: &dyn Fn(&str) -> Option<String>) -> Self {
        let ne = |n: &str| get(n).filter(|s| !s.is_empty());
        Self {
            json_file: ne("execution_log_json_file")
                .or_else(|| ne("experimental_execution_log_json_file")),
            binary_file: ne("execution_log_binary_file")
                .or_else(|| ne("experimental_execution_log_file"))
                .or_else(|| ne("experimental_execution_log_binary_file")),
            compact_file: ne("execution_log_compact_file")
                .or_else(|| ne("experimental_execution_log_compact_file")),
            include_spawn_metrics: !is_false(
                get("experimental_execution_log_spawn_metrics").as_deref(),
            ),
            sort: !is_false(get("execution_log_sort").as_deref()),
            hash_function_name: get("digest_function")
                .unwrap_or_else(|| "SHA256".to_string())
                .to_ascii_uppercase(),
            default_exec_properties: Vec::new(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.json_file.is_some() || self.binary_file.is_some() || self.compact_file.is_some()
    }
}

/// Whether a boolean option value is one of the spellings Bazel's converter reads as false.
fn is_false(v: Option<&str>) -> bool {
    v.is_some_and(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "false" | "f" | "0" | "no" | "n"
        )
    })
}

/// One input or output file of a spawn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnFile {
    pub path: String,
    pub hash: String,
    pub size: i64,
    pub symlink_target: String,
    pub is_tool: bool,
    /// For a directory (tree artifact or source directory): the files it contains, with paths
    /// relative to the directory.
    pub dir_files: Option<Vec<SpawnFile>>,
}

impl SpawnFile {
    /// The file itself, or for a directory every contained file under its full path (the
    /// expanded `SpawnExec` format lists tree artifacts as individual files).
    fn expanded(&self) -> Vec<SpawnFile> {
        match &self.dir_files {
            None => vec![self.clone()],
            Some(files) => files
                .iter()
                .map(|f| SpawnFile {
                    path: format!("{}/{}", self.path, f.path),
                    is_tool: self.is_tool,
                    dir_files: None,
                    ..f.clone()
                })
                .collect(),
        }
    }
}

/// The runfiles tree of a tool (`ExecLogEntry.RunfilesTree`).
#[derive(Debug, Clone, Default)]
pub struct RunfilesTreeRecord {
    /// Exec path of the tree (`<executable>.runfiles`).
    pub path: String,
    pub workspace: String,
    pub is_tool: bool,
    /// `(path relative to the tree root, target)` of every non-empty entry.
    pub files: Vec<(String, SpawnFile)>,
    /// Paths of the empty files, relative to the tree root.
    pub empty_files: Vec<String>,
}

/// The runfiles path of an artifact at its canonical location (`SpawnLogReconstructor
/// .getRunfilesPaths`): generated files lose `bazel-out/<config>/<root>/`, external repositories
/// lose `external/`, and everything else lives below the workspace directory.
pub fn canonical_runfiles_path(exec: &str, workspace: &str) -> String {
    const ROOTS: [&str; 4] = ["bin", "genfiles", "testlogs", "coverage-metadata"];
    let mut path = exec;
    if let Some(rest) = path
        .strip_prefix("bazel-out/")
        .or_else(|| path.strip_prefix("blaze-out/"))
    {
        let parts: Vec<&str> = rest.splitn(3, '/').collect();
        if parts.len() == 3 && ROOTS.contains(&parts[1]) {
            path = parts[2];
        }
    }
    match path.strip_prefix("external/") {
        Some(external) => external.to_string(),
        None => format!("{workspace}/{path}"),
    }
}

/// One executed spawn.
#[derive(Debug, Clone, Default)]
pub struct SpawnRecord {
    /// Runfiles trees among the spawn's inputs; compact logs record them as `RunfilesTree`
    /// entries instead of the files below the tree path.
    pub runfiles_trees: Vec<RunfilesTreeRecord>,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub platform: Vec<(String, String)>,
    pub inputs: Vec<SpawnFile>,
    pub listed_outputs: Vec<String>,
    pub actual_outputs: Vec<SpawnFile>,
    pub remotable: bool,
    pub cacheable: bool,
    pub remote_cacheable: bool,
    pub timeout_millis: i64,
    pub mnemonic: String,
    pub target_label: String,
    pub runner: String,
    pub cache_hit: bool,
    /// `SpawnResult.Status` when not `SUCCESS` (e.g. `NON_ZERO_EXIT`), `None` on success.
    pub status: Option<zel_util::spawn_status::SpawnFailureStatus>,
    pub exit_code: i32,
    pub action_digest: Option<(String, i64)>,
    pub total_time_ms: Option<i64>,
    /// `SpawnMetrics.execution_wall_time`: wall time of the process itself; only runners that
    /// execute the spawn locally report it (`LocalSpawnRunner`, the sandboxed runners).
    pub execution_wall_time_ms: Option<i64>,
    /// `SpawnResult.getStartTime` in milliseconds since the epoch.
    pub start_millis: Option<i64>,
    /// Host that executed the spawn (`SpawnResult.getExecutorHostName`).
    pub executor_hostname: String,
}

/// Derives `(remotable, cacheable, remote_cacheable)` from spawn execution requirements,
/// matching `Spawns.mayBeExecutedRemotely`, `mayBeCached`, and `mayBeCachedRemotely`.
pub fn execution_flags(
    exec_info: &std::collections::BTreeMap<String, String>,
) -> (bool, bool, bool) {
    let no_remote = exec_info.contains_key("no-remote") || exec_info.contains_key("local");
    let no_remote_exec = exec_info.contains_key("no-remote-exec");
    let no_cache = exec_info.contains_key("no-cache");
    let no_remote_cache = exec_info.contains_key("no-remote-cache");
    let remotable = !no_remote && !no_remote_exec;
    let cacheable = !no_cache;
    let remote_cacheable = cacheable && !no_remote && !no_remote_cache;
    (remotable, cacheable, remote_cacheable)
}

/// `Spawns.getTimeout`: the `timeout` execution requirement in seconds, as milliseconds (0 when
/// absent or unparsable).
pub fn timeout_millis(exec_info: &std::collections::BTreeMap<String, String>) -> i64 {
    exec_info
        .get("timeout")
        .and_then(|t| t.trim().parse::<i32>().ok())
        .map_or(0, |secs| i64::from(secs) * 1000)
}

fn digest(hash: &str, size: i64, fname: &str) -> Msg {
    let mut d = Msg::new("tools.protos.Digest");
    d.set_str("hash", hash);
    d.set_int("size_bytes", size);
    if !fname.is_empty() {
        d.set_str("hash_function_name", fname);
    }
    d
}

fn file_msg(f: &SpawnFile, fname: &str) -> Msg {
    let mut m = Msg::new("tools.protos.File");
    m.set_str("path", f.path.clone());
    if !f.symlink_target.is_empty() {
        m.set_str("symlink_target_path", f.symlink_target.clone());
    } else if !f.hash.is_empty() {
        m.set_msg("digest", digest(&f.hash, f.size, fname));
    }
    if f.is_tool {
        m.set_bool("is_tool", true);
    }
    m
}

impl SpawnRecord {
    /// `SpawnLogContext.getSpawnMetricsProto`: only the metrics zel measures are filled in (the
    /// per-phase times, memory figures and resource limits stay unset, as proto3 defaults).
    fn metrics_msg(&self) -> Option<Msg> {
        fn duration(m: &mut Msg, name: &str, ms: i64) {
            let mut d = m.new_child(name);
            d.set_int("seconds", ms.div_euclid(1000));
            d.set_int("nanos", ms.rem_euclid(1000) * 1_000_000);
            m.set_msg(name, d);
        }
        let mut m = Msg::new("tools.protos.SpawnMetrics");
        let mut any = false;
        if let Some(ms) = self.total_time_ms.filter(|&ms| ms != 0) {
            duration(&mut m, "total_time", ms);
            any = true;
        }
        if let Some(ms) = self.execution_wall_time_ms.filter(|&ms| ms != 0) {
            duration(&mut m, "execution_wall_time", ms);
            any = true;
        }
        // `SpawnMetrics.inputFiles/inputBytes`: every file the spawn reads, directories expanded.
        let (mut files, mut bytes) = (0i64, 0i64);
        for f in self.inputs.iter().flat_map(SpawnFile::expanded) {
            files += 1;
            bytes += f.size;
        }
        if files != 0 {
            m.set_int("input_files", files);
            any = true;
        }
        if bytes != 0 {
            m.set_int("input_bytes", bytes);
            any = true;
        }
        if self.timeout_millis != 0 {
            duration(&mut m, "time_limit", self.timeout_millis);
            any = true;
        }
        if let Some(ms) = self.start_millis {
            let mut t = m.new_child("start_time");
            t.set_int("seconds", ms.div_euclid(1000));
            t.set_int("nanos", ms.rem_euclid(1000) * 1_000_000);
            m.set_msg("start_time", t);
            any = true;
        }
        any.then_some(m)
    }

    /// The `SpawnExec` proto for this spawn.
    pub fn to_spawn_exec(&self, opts: &ExecLogOptions) -> Msg {
        let mut s = Msg::new("tools.protos.SpawnExec");
        for a in &self.args {
            s.set_str("command_args", a.clone());
        }
        let mut env = self.env.clone();
        env.sort();
        for (k, v) in &env {
            let mut e = Msg::new("tools.protos.EnvironmentVariable");
            e.set_str("name", k.clone());
            e.set_str("value", v.clone());
            s.set_msg("environment_variables", e);
        }
        if !self.platform.is_empty() {
            let mut p = Msg::new("tools.protos.Platform");
            for (k, v) in &self.platform {
                let mut pr = Msg::new("tools.protos.Platform.Property");
                pr.set_str("name", k.clone());
                pr.set_str("value", v.clone());
                p.set_msg("properties", pr);
            }
            s.set_msg("platform", p);
        }
        let mut inputs: Vec<SpawnFile> = self.inputs.iter().flat_map(SpawnFile::expanded).collect();
        inputs.sort_by(|a, b| a.path.cmp(&b.path));
        for f in &inputs {
            s.set_msg("inputs", file_msg(f, &opts.hash_function_name));
        }
        let mut listed = self.listed_outputs.clone();
        listed.sort();
        for o in &listed {
            s.set_str("listed_outputs", o.clone());
        }
        s.set_bool("remotable", self.remotable);
        s.set_bool("cacheable", self.cacheable);
        if self.timeout_millis != 0 {
            s.set_int("timeout_millis", self.timeout_millis);
        }
        s.set_str("mnemonic", self.mnemonic.clone());
        let mut outs: Vec<SpawnFile> = self
            .actual_outputs
            .iter()
            .flat_map(SpawnFile::expanded)
            .collect();
        outs.sort_by(|a, b| a.path.cmp(&b.path));
        for f in &outs {
            s.set_msg("actual_outputs", file_msg(f, &opts.hash_function_name));
        }
        s.set_str("runner", self.runner.clone());
        s.set_bool("cache_hit", self.cache_hit);
        s.set_str(
            "status",
            self.status.map(|s| s.to_string()).unwrap_or_default(),
        );
        s.set_int("exit_code", self.exit_code as i64);
        s.set_bool("remote_cacheable", self.remote_cacheable);
        s.set_str("target_label", self.target_label.clone());
        if let Some((h, sz)) = &self.action_digest {
            s.set_msg("digest", digest(h, *sz, &opts.hash_function_name));
        }
        if !self.executor_hostname.is_empty() {
            s.set_str("executor_hostname", self.executor_hostname.clone());
        }
        if opts.include_spawn_metrics {
            if let Some(m) = self.metrics_msg() {
                s.set_msg("metrics", m);
            }
        }
        s
    }
}

fn str_values(m: &Msg, name: &str) -> Vec<String> {
    m.values(name)
        .iter()
        .filter_map(|v| match v {
            zel_proto::dynamic::Value::Str(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

/// `StableSort.stableSort`: a producer of an input sorts before its consumer; otherwise spawns
/// sort by their first listed output (`1_<path>`), or by their stable content (`2_<text>`).
pub fn stable_sort(inputs: Vec<Msg>) -> Vec<Msg> {
    use std::cmp::Reverse;
    use std::collections::{BTreeSet, BinaryHeap};
    let key = |m: &Msg| -> String {
        if let Some(first) = str_values(m, "listed_outputs").into_iter().next() {
            return format!("1_{first}");
        }
        let mut stripped = Msg::new("tools.protos.SpawnExec");
        for a in str_values(m, "command_args") {
            stripped.set_str("command_args", a);
        }
        for e in m.get_msgs("environment_variables") {
            stripped.set_msg("environment_variables", e.clone());
        }
        if let Some(p) = m.get_msg("platform") {
            stripped.set_msg("platform", p.clone());
        }
        for i in m.get_msgs("inputs") {
            stripped.set_msg("inputs", i.clone());
        }
        stripped.set_str("mnemonic", m.get_str("mnemonic"));
        format!("2_{}", stripped.to_text())
    };
    let mut producers: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, m) in inputs.iter().enumerate() {
        for o in m.get_msgs("actual_outputs") {
            producers
                .entry(o.get_str("path").to_string())
                .or_default()
                .push(i);
        }
    }
    let keys: Vec<String> = inputs.iter().map(key).collect();
    let mut blocked_by: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); inputs.len()];
    let mut blocking: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); inputs.len()];
    let mut queue: BinaryHeap<Reverse<(String, usize)>> = BinaryHeap::new();
    for (i, m) in inputs.iter().enumerate() {
        let mut blocked = false;
        for f in m.get_msgs("inputs") {
            for &b in producers.get(f.get_str("path")).into_iter().flatten() {
                blocked_by[i].insert(b);
                blocking[b].insert(i);
                blocked = true;
            }
        }
        if !blocked {
            queue.push(Reverse((keys[i].clone(), i)));
        }
    }
    let mut order = Vec::with_capacity(inputs.len());
    while let Some(Reverse((_, cur))) = queue.pop() {
        order.push(cur);
        for &b in &blocking[cur].clone() {
            blocked_by[b].remove(&cur);
            if blocked_by[b].is_empty() {
                queue.push(Reverse((keys[b].clone(), b)));
            }
        }
    }
    // Spawns caught in a dependency cycle are never unblocked; keep them rather than drop them.
    let emitted: std::collections::HashSet<usize> = order.iter().copied().collect();
    order.extend((0..inputs.len()).filter(|i| !emitted.contains(i)));
    let mut slots: Vec<Option<Msg>> = inputs.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots[i].take()).collect()
}

fn delimited(m: &Msg) -> Vec<u8> {
    let body = m.encode_to_vec();
    let mut out = Vec::with_capacity(body.len() + 5);
    zel_proto::wire::encode_varint(body.len() as u64, &mut out);
    out.extend_from_slice(&body);
    out
}

/// Compresses `data` into a standard RFC 8878 zstd frame using native Rust zstd encoding.
pub fn zstd_store(data: &[u8]) -> Vec<u8> {
    ruzstd::encoding::compress_to_vec(data, ruzstd::encoding::CompressionLevel::Fastest)
}

/// Decompresses a standard RFC 8878 zstd frame (compressed, RLE, or raw blocks).
pub fn zstd_unstore(data: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut decoder = ruzstd::decoding::StreamingDecoder::new(data)
        .map_err(|e| format!("invalid zstd frame: {e}"))?;
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| format!("failed to decode zstd frame: {e}"))?;
    Ok(out)
}

/// `Invocation.workspace_runfiles_directory`.
const WORKSPACE_RUNFILES_DIRECTORY: &str = "_main";

struct Compact {
    entries: Vec<u8>,
    next_id: u32,
    files: HashMap<(String, String), u32>,
    started: bool,
}

/// Writes all enabled execution log formats.
pub struct ExecutionLogWriter {
    opts: ExecLogOptions,
    json: Mutex<Option<Box<dyn Write + Send>>>,
    binary: Mutex<Option<Box<dyn Write + Send>>>,
    compact: Mutex<Compact>,
    compact_path: Option<String>,
    /// Spawns held back for `StableSort` when `--execution_log_sort` is on.
    pending: Mutex<Vec<Msg>>,
    invocation_id: String,
    errors: Mutex<Vec<String>>,
}

impl ExecutionLogWriter {
    /// The execution platform properties of a spawn (`PlatformUtils.getPlatformProto`): the
    /// `exec-property:` entries of its execution info on top of the default exec properties,
    /// without the keys that only steer Bazel itself.
    pub fn platform_for(
        &self,
        exec_info: &std::collections::BTreeMap<String, String>,
    ) -> Vec<(String, String)> {
        let mut props: std::collections::BTreeMap<String, String> =
            self.opts.default_exec_properties.iter().cloned().collect();
        for (k, v) in exec_info {
            if let Some(name) = k.strip_prefix("exec-property:") {
                let bazel_only = name.starts_with("no-")
                    || name.starts_with("supports-")
                    || name.starts_with("disable-")
                    || name == "local"
                    || name == "worker-key-mnemonic";
                if !bazel_only {
                    props.insert(name.to_string(), v.clone());
                }
            }
        }
        props.into_iter().collect()
    }

    /// Opens the configured files (creating parent directories).
    pub fn open(opts: ExecLogOptions, invocation_id: &str) -> Result<Self, String> {
        let open = |p: &Option<String>| -> Result<Option<Box<dyn Write + Send>>, String> {
            match p {
                None => Ok(None),
                Some(p) => {
                    if let Some(parent) = std::path::Path::new(p).parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    std::fs::File::create(p)
                        .map(|f| Some(Box::new(f) as Box<dyn Write + Send>))
                        .map_err(|e| format!("Cannot open execution log file {p}: {e}"))
                }
            }
        };
        Ok(Self {
            json: Mutex::new(open(&opts.json_file)?),
            binary: Mutex::new(open(&opts.binary_file)?),
            compact_path: opts.compact_file.clone(),
            pending: Mutex::new(Vec::new()),
            compact: Mutex::new(Compact {
                entries: Vec::new(),
                next_id: 1,
                files: HashMap::new(),
                started: false,
            }),
            opts,
            invocation_id: invocation_id.to_string(),
            errors: Mutex::new(Vec::new()),
        })
    }

    fn err(&self, e: impl std::fmt::Display) {
        self.errors.lock().unwrap().push(e.to_string());
    }

    /// Logs one spawn to every enabled format.
    pub fn log(&self, rec: &SpawnRecord) {
        let exec = rec.to_spawn_exec(&self.opts);
        if self.opts.sort && (self.opts.json_file.is_some() || self.opts.binary_file.is_some()) {
            self.pending.lock().unwrap().push(exec);
        } else {
            self.write_expanded(&exec);
        }
        if self.compact_path.is_some() {
            self.log_compact(rec);
        }
    }

    /// Writes the `Invocation` entry the first time anything is logged.
    fn start_compact(&self, c: &mut Compact) {
        if !c.started {
            c.started = true;
            let mut inv = Msg::new("tools.protos.ExecLogEntry.Invocation");
            inv.set_str("hash_function_name", self.opts.hash_function_name.clone());
            inv.set_str("workspace_runfiles_directory", WORKSPACE_RUNFILES_DIRECTORY);
            inv.set_str("id", self.invocation_id.clone());
            let mut e = Msg::new("tools.protos.ExecLogEntry");
            e.set_msg("invocation", inv);
            // The invocation entry carries no id of its own.
            c.entries.extend(delimited(&e));
        }
    }

    /// Logs a `SymlinkAction` (compact format only; the expanded formats do not record them).
    pub fn log_symlink_action(&self, input: &str, output: &str, label: &str, mnemonic: &str) {
        if self.compact_path.is_none() {
            return;
        }
        let mut c = self.compact.lock().unwrap();
        self.start_compact(&mut c);
        let mut sa = Msg::new("tools.protos.ExecLogEntry.SymlinkAction");
        sa.set_str("input_path", input);
        sa.set_str("output_path", output);
        sa.set_str("target_label", label);
        sa.set_str("mnemonic", mnemonic);
        let mut e = Msg::new("tools.protos.ExecLogEntry");
        e.set_msg("symlink_action", sa);
        // `SymlinkAction` entries carry no id.
        c.entries.extend(delimited(&e));
    }

    fn write_expanded(&self, exec: &Msg) {
        if let Some(w) = self.json.lock().unwrap().as_mut() {
            let mut line = exec.to_json();
            line.push('\n');
            if let Err(e) = w.write_all(line.as_bytes()).and_then(|_| w.flush()) {
                self.err(e);
            }
        }
        if let Some(w) = self.binary.lock().unwrap().as_mut() {
            if let Err(e) = w.write_all(&delimited(exec)).and_then(|_| w.flush()) {
                self.err(e);
            }
        }
    }

    fn push_entry(c: &mut Compact, mut e: Msg) -> u32 {
        let id = c.next_id;
        c.next_id += 1;
        e.set_int("id", id as i64);
        c.entries.extend(delimited(&e));
        id
    }

    fn file_entry(&self, c: &mut Compact, f: &SpawnFile) -> u32 {
        let content = match &f.dir_files {
            Some(files) => files
                .iter()
                .map(|d| format!("{}={}", d.path, d.hash))
                .collect::<Vec<_>>()
                .join("\0"),
            None => format!("{}\0{}", f.hash, f.symlink_target),
        };
        let key = (f.path.clone(), content);
        if let Some(id) = c.files.get(&key) {
            return *id;
        }
        if let Some(files) = &f.dir_files {
            let mut dir = Msg::new("tools.protos.ExecLogEntry.Directory");
            dir.set_str("path", f.path.clone());
            for d in files {
                let mut fe = Msg::new("tools.protos.ExecLogEntry.File");
                fe.set_str("path", d.path.clone());
                if !d.hash.is_empty() {
                    fe.set_msg(
                        "digest",
                        digest(&d.hash, d.size, &self.opts.hash_function_name),
                    );
                }
                dir.set_msg("files", fe);
            }
            let mut e = Msg::new("tools.protos.ExecLogEntry");
            e.set_msg("directory", dir);
            let id = Self::push_entry(c, e);
            c.files.insert(key, id);
            return id;
        }
        if f.hash.is_empty() && !f.symlink_target.is_empty() {
            let mut sl = Msg::new("tools.protos.ExecLogEntry.UnresolvedSymlink");
            sl.set_str("path", f.path.clone());
            sl.set_str("target_path", f.symlink_target.clone());
            let mut e = Msg::new("tools.protos.ExecLogEntry");
            e.set_msg("unresolved_symlink", sl);
            let id = Self::push_entry(c, e);
            c.files.insert(key, id);
            return id;
        }
        let mut fe = Msg::new("tools.protos.ExecLogEntry.File");
        fe.set_str("path", f.path.clone());
        if !f.hash.is_empty() {
            fe.set_msg(
                "digest",
                digest(&f.hash, f.size, &self.opts.hash_function_name),
            );
        }
        let mut e = Msg::new("tools.protos.ExecLogEntry");
        e.set_msg("file", fe);
        let id = Self::push_entry(c, e);
        c.files.insert(key, id);
        id
    }

    fn input_set_entry(c: &mut Compact, ids: &[u32]) -> u32 {
        let mut s = Msg::new("tools.protos.ExecLogEntry.InputSet");
        for i in ids {
            s.set_uint("input_ids", *i as u64);
        }
        let mut e = Msg::new("tools.protos.ExecLogEntry");
        e.set_msg("input_set", s);
        Self::push_entry(c, e)
    }

    fn symlink_entry_set(c: &mut Compact, entries: &[(String, u32)]) -> u32 {
        if entries.is_empty() {
            return 0;
        }
        let mut s = Msg::new("tools.protos.ExecLogEntry.SymlinkEntrySet");
        for (path, id) in entries {
            s.put_map(
                "direct_entries",
                Value::Str(path.clone()),
                Value::UInt(*id as u64),
            );
        }
        let mut e = Msg::new("tools.protos.ExecLogEntry");
        e.set_msg("symlink_entry_set", s);
        Self::push_entry(c, e)
    }

    /// `CompactSpawnLogContext.logRunfilesTree`: files at their canonical location form the input
    /// set, the others are symlinks (below the workspace directory, or at the tree root).
    fn runfiles_tree_entry(&self, c: &mut Compact, tree: &RunfilesTreeRecord) -> u32 {
        let key = {
            let mut k = format!("{}\0{}", tree.workspace, tree.path);
            for (rel, f) in &tree.files {
                let _ = write!(k, "\0{rel}={}={}={}", f.path, f.hash, f.symlink_target);
            }
            for e in &tree.empty_files {
                let _ = write!(k, "\0empty:{e}");
            }
            (tree.path.clone(), k)
        };
        if let Some(id) = c.files.get(&key) {
            return *id;
        }
        let ws_prefix = format!("{}/", tree.workspace);
        let mut canonical = Vec::new();
        let mut symlinks = Vec::new();
        let mut root_symlinks = Vec::new();
        let mut repo_mapping = None;
        for (rel, f) in &tree.files {
            if rel == "_repo_mapping" {
                repo_mapping = Some(f.clone());
                continue;
            }
            let id = self.file_entry(c, f);
            if canonical_runfiles_path(&f.path, &tree.workspace) == *rel {
                canonical.push(id);
            } else if let Some(r) = rel.strip_prefix(&ws_prefix) {
                symlinks.push((r.to_string(), id));
            } else {
                root_symlinks.push((rel.clone(), id));
            }
        }
        let mut t = Msg::new("tools.protos.ExecLogEntry.RunfilesTree");
        t.set_str("path", tree.path.clone());
        if !canonical.is_empty() {
            let id = Self::input_set_entry(c, &canonical);
            t.set_uint("input_set_id", id as u64);
        }
        let id = Self::symlink_entry_set(c, &symlinks);
        if id != 0 {
            t.set_uint("symlinks_id", id as u64);
        }
        let id = Self::symlink_entry_set(c, &root_symlinks);
        if id != 0 {
            t.set_uint("root_symlinks_id", id as u64);
        }
        for e in &tree.empty_files {
            let rel = e.strip_prefix(&ws_prefix).map(str::to_string);
            t.set_str("empty_files", rel.unwrap_or_else(|| format!("../{e}")));
        }
        if let Some(f) = repo_mapping.filter(|f| !f.hash.is_empty()) {
            let mut fe = Msg::new("tools.protos.ExecLogEntry.File");
            fe.set_msg(
                "digest",
                digest(&f.hash, f.size, &self.opts.hash_function_name),
            );
            t.set_msg("repo_mapping_manifest", fe);
        }
        let mut e = Msg::new("tools.protos.ExecLogEntry");
        e.set_msg("runfiles_tree", t);
        let id = Self::push_entry(c, e);
        c.files.insert(key, id);
        id
    }

    fn log_compact(&self, rec: &SpawnRecord) {
        let mut c = self.compact.lock().unwrap();
        self.start_compact(&mut c);
        let mut input_ids = Vec::new();
        let mut tool_ids = Vec::new();
        let mut sorted = rec.inputs.clone();
        // The invocation names a single workspace runfiles directory, which the reconstructor
        // applies to every tree; a tree of another workspace is listed as plain files.
        let (trees, other): (Vec<&RunfilesTreeRecord>, Vec<&RunfilesTreeRecord>) = rec
            .runfiles_trees
            .iter()
            .partition(|t| t.workspace == WORKSPACE_RUNFILES_DIRECTORY);
        for t in other {
            for (rel, f) in &t.files {
                sorted.push(SpawnFile {
                    path: format!("{}/{rel}", t.path),
                    is_tool: t.is_tool,
                    ..f.clone()
                });
            }
            for rel in &t.empty_files {
                sorted.push(SpawnFile {
                    path: format!("{}/{rel}", t.path),
                    is_tool: t.is_tool,
                    ..Default::default()
                });
            }
        }
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        sorted.dedup_by(|a, b| a.path == b.path);
        for tree in &trees {
            let id = self.runfiles_tree_entry(&mut c, tree);
            input_ids.push(id);
            if tree.is_tool {
                tool_ids.push(id);
            }
        }
        for f in &sorted {
            if trees.iter().any(|t| {
                f.path
                    .strip_prefix(&t.path)
                    .is_some_and(|r| r.is_empty() || r.starts_with('/'))
            }) {
                continue;
            }
            let id = self.file_entry(&mut c, f);
            // `SpawnLogReconstructor` intersects the tool set with the input set, so tools are
            // listed in both.
            input_ids.push(id);
            if f.is_tool {
                tool_ids.push(id);
            }
        }
        let set = |ids: &[u32], c: &mut Compact| -> u32 {
            if ids.is_empty() {
                return 0;
            }
            let mut s = Msg::new("tools.protos.ExecLogEntry.InputSet");
            for i in ids {
                s.set_uint("input_ids", *i as u64);
            }
            let mut e = Msg::new("tools.protos.ExecLogEntry");
            e.set_msg("input_set", s);
            Self::push_entry(c, e)
        };
        let input_set = set(&input_ids, &mut c);
        let tool_set = set(&tool_ids, &mut c);
        let mut sp = Msg::new("tools.protos.ExecLogEntry.Spawn");
        for a in &rec.args {
            sp.set_str("args", a.clone());
        }
        let mut env = rec.env.clone();
        env.sort();
        for (k, v) in &env {
            let mut ev = Msg::new("tools.protos.EnvironmentVariable");
            ev.set_str("name", k.clone());
            ev.set_str("value", v.clone());
            sp.set_msg("env_vars", ev);
        }
        if input_set != 0 {
            sp.set_uint("input_set_id", input_set as u64);
        }
        if tool_set != 0 {
            sp.set_uint("tool_set_id", tool_set as u64);
        }
        if !rec.platform.is_empty() {
            let mut p = Msg::new("tools.protos.Platform");
            for (k, v) in &rec.platform {
                let mut pr = Msg::new("tools.protos.Platform.Property");
                pr.set_str("name", k.clone());
                pr.set_str("value", v.clone());
                p.set_msg("properties", pr);
            }
            sp.set_msg("platform", p);
        }
        let mut outs = rec.actual_outputs.clone();
        outs.sort_by(|a, b| a.path.cmp(&b.path));
        for o in &outs {
            let id = self.file_entry(&mut c, o);
            let mut om = Msg::new("tools.protos.ExecLogEntry.Output");
            om.set_uint("output_id", id as u64);
            sp.set_msg("outputs", om);
        }
        for o in &rec.listed_outputs {
            if !outs.iter().any(|f| &f.path == o) {
                let mut om = Msg::new("tools.protos.ExecLogEntry.Output");
                om.set_str("invalid_output_path", o.clone());
                sp.set_msg("outputs", om);
            }
        }
        sp.set_str("target_label", rec.target_label.clone());
        sp.set_str("mnemonic", rec.mnemonic.clone());
        sp.set_int("exit_code", rec.exit_code as i64);
        sp.set_str(
            "status",
            rec.status.map(|s| s.to_string()).unwrap_or_default(),
        );
        sp.set_str("runner", rec.runner.clone());
        sp.set_bool("cache_hit", rec.cache_hit);
        sp.set_bool("remotable", rec.remotable);
        sp.set_bool("cacheable", rec.cacheable);
        sp.set_bool("remote_cacheable", rec.remote_cacheable);
        if let Some((h, sz)) = &rec.action_digest {
            // `CompactSpawnLogContext` clears the hash function name of the action digest.
            sp.set_msg("digest", digest(h, *sz, ""));
        }
        if rec.timeout_millis != 0 {
            sp.set_int("timeout_millis", rec.timeout_millis);
        }
        if self.opts.include_spawn_metrics {
            if let Some(m) = rec.metrics_msg() {
                sp.set_msg("metrics", m);
            }
        }
        if !rec.executor_hostname.is_empty() {
            sp.set_str("executor_hostname", rec.executor_hostname.clone());
        }
        let mut e = Msg::new("tools.protos.ExecLogEntry");
        e.set_msg("spawn", sp);
        // `Spawn` entries carry no id of their own (as with `Invocation` and `SymlinkAction`).
        c.entries.extend(delimited(&e));
    }

    /// Removes the files again: Bazel creates its execution log when the execution phase starts,
    /// so a build that fails before that (e.g. a missing target) leaves no file behind.
    pub fn discard(&self) {
        *self.json.lock().unwrap() = None;
        *self.binary.lock().unwrap() = None;
        self.pending.lock().unwrap().clear();
        for p in [
            &self.opts.json_file,
            &self.opts.binary_file,
            &self.opts.compact_file,
        ]
        .into_iter()
        .flatten()
        {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Flushes everything; the compact log is written (zstd framed) on close. Returns errors.
    pub fn close(&self) -> Vec<String> {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for exec in stable_sort(pending) {
            self.write_expanded(&exec);
        }
        if let Some(p) = &self.compact_path {
            let c = self.compact.lock().unwrap();
            if let Err(e) = std::fs::write(p, zstd_store(&c.entries)) {
                self.err(format!("Cannot write execution log file {p}: {e}"));
            }
        }
        self.errors.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(label: &str, input_hash: &str) -> SpawnRecord {
        SpawnRecord {
            args: vec!["/bin/bash".into(), "-c".into(), "echo hi > out".into()],
            env: vec![("PATH".into(), "/bin".into()), ("A".into(), "1".into())],
            platform: vec![("os".into(), "linux".into())],
            inputs: vec![
                SpawnFile {
                    path: "p/in.txt".into(),
                    hash: input_hash.into(),
                    size: 3,
                    ..Default::default()
                },
                SpawnFile {
                    path: "tools/t".into(),
                    hash: "ff".into(),
                    size: 9,
                    is_tool: true,
                    ..Default::default()
                },
            ],
            listed_outputs: vec!["bazel-out/k8-fastbuild/bin/p/out".into()],
            actual_outputs: vec![SpawnFile {
                path: "bazel-out/k8-fastbuild/bin/p/out".into(),
                hash: "aa".into(),
                size: 3,
                ..Default::default()
            }],
            remotable: true,
            cacheable: true,
            remote_cacheable: true,
            timeout_millis: 1500,
            mnemonic: "Genrule".into(),
            target_label: label.into(),
            runner: "processwrapper-sandbox".into(),
            exit_code: 0,
            action_digest: Some(("dd".into(), 100)),
            total_time_ms: Some(1234),
            ..Default::default()
        }
    }

    fn tmp(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("zel-execlog-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d.join(name).to_str().unwrap().to_string()
    }

    #[test]
    fn stable_sort_orders_producers_first_then_by_first_output() {
        let spawn = |out: &str, input: Option<&str>, produces: &str| {
            let mut m = Msg::new("tools.protos.SpawnExec");
            m.set_str("listed_outputs", out);
            if let Some(i) = input {
                let mut f = Msg::new("tools.protos.File");
                f.set_str("path", i);
                m.set_msg("inputs", f);
            }
            let mut f = Msg::new("tools.protos.File");
            f.set_str("path", produces);
            m.set_msg("actual_outputs", f);
            m
        };
        let sorted = stable_sort(vec![
            spawn("b", Some("z"), "b"),
            spawn("z", None, "z"),
            spawn("a", None, "a"),
        ]);
        let order: Vec<String> = sorted
            .iter()
            .map(|m| str_values(m, "listed_outputs")[0].clone())
            .collect();
        // `b` consumes `z`, so it follows it even though it sorts before it.
        assert_eq!(order, ["a", "z", "b"]);
    }

    #[test]
    fn json_binary_and_compact_logs() {
        let opts = ExecLogOptions {
            json_file: Some(tmp("l.json")),
            binary_file: Some(tmp("l.bin")),
            compact_file: Some(tmp("l.zst")),
            include_spawn_metrics: true,
            sort: true,
            hash_function_name: "SHA256".into(),
            ..Default::default()
        };
        let w = ExecutionLogWriter::open(opts, "inv-1").unwrap();
        w.log(&rec("//p:a", "11"));
        w.log(&rec("//p:b", "11"));
        assert!(w.close().is_empty());

        // JSON: one SpawnExec per line, inputs sorted, int64 as strings.
        let json = std::fs::read_to_string(tmp("l.json")).unwrap();
        let lines: Vec<&str> = json.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("{\"commandArgs\":[\"/bin/bash\",\"-c\",\"echo hi \\u003e out\"],\"environmentVariables\":[{\"name\":\"A\",\"value\":\"1\"},{\"name\":\"PATH\",\"value\":\"/bin\"}]"), "{}", lines[0]);
        assert!(lines[0].contains("\"timeoutMillis\":\"1500\""));
        assert!(lines[0].contains(
            "\"digest\":{\"hash\":\"dd\",\"sizeBytes\":\"100\",\"hashFunctionName\":\"SHA256\"}"
        ));
        assert!(
            lines[0].contains("\"metrics\":{\"totalTime\":\"1.234s\",\"inputBytes\":\"12\",\"inputFiles\":\"2\",\"timeLimit\":\"1.500s\"}"),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("\"isTool\":true"));

        // Binary: delimited SpawnExec that round-trips to the same JSON.
        let bin = std::fs::read(tmp("l.bin")).unwrap();
        let mut pos = 0;
        let mut n = 0;
        while pos < bin.len() {
            let len = zel_proto::wire::decode_varint(&bin, &mut pos).unwrap() as usize;
            let m = Msg::decode("tools.protos.SpawnExec", &bin[pos..pos + len]).unwrap();
            assert_eq!(m.to_json(), lines[n]);
            pos += len;
            n += 1;
        }
        assert_eq!(n, 2);

        // Compact: zstd framed ExecLogEntry stream; the shared input file is interned once.
        let z = std::fs::read(tmp("l.zst")).unwrap();
        assert_eq!(&z[..4], &[0x28, 0xB5, 0x2F, 0xFD]);
        let raw = zstd_unstore(&z).unwrap();
        let mut pos = 0;
        let mut entries = Vec::new();
        while pos < raw.len() {
            let len = zel_proto::wire::decode_varint(&raw, &mut pos).unwrap() as usize;
            entries.push(Msg::decode("tools.protos.ExecLogEntry", &raw[pos..pos + len]).unwrap());
            pos += len;
        }
        assert!(entries[0].has("invocation"));
        assert_eq!(
            entries[0].get_msg("invocation").unwrap().get_str("id"),
            "inv-1"
        );
        let files = entries.iter().filter(|e| e.has("file")).count();
        // tools/t, p/in.txt, out (shared across the two spawns) => 3 distinct files.
        assert_eq!(files, 3);
        let spawns: Vec<_> = entries.iter().filter(|e| e.has("spawn")).collect();
        assert_eq!(spawns.len(), 2);
        let s0 = spawns[0].get_msg("spawn").unwrap();
        assert_eq!(s0.get_str("target_label"), "//p:a");
        assert!(s0.get_i64("input_set_id") > 0 && s0.get_i64("tool_set_id") > 0);
        // Spawn and Invocation entries carry no id; the tool is in both the input and tool sets.
        for e in &spawns {
            assert!(!e.has("id"), "spawn entries must not carry an id");
        }
        assert!(!entries[0].has("id"));
        let set_ids = |set_id: i64| -> Vec<u64> {
            let set = entries
                .iter()
                .filter(|e| e.has("input_set"))
                .find(|e| e.get_i64("id") == set_id)
                .expect("input set entry");
            set.get_msg("input_set")
                .unwrap()
                .values("input_ids")
                .iter()
                .map(|v| match v {
                    zel_proto::dynamic::Value::UInt(u) => *u,
                    zel_proto::dynamic::Value::Int(i) => *i as u64,
                    other => panic!("unexpected input id {other:?}"),
                })
                .collect()
        };
        let inputs = set_ids(s0.get_i64("input_set_id"));
        let tools = set_ids(s0.get_i64("tool_set_id"));
        assert_eq!(inputs.len(), 2);
        assert!(tools.iter().all(|t| inputs.contains(t)));
        // Remove only this test's files: the directory is shared with tests running in parallel.
        for f in ["l.json", "l.bin", "l.zst"] {
            let _ = std::fs::remove_file(tmp(f));
        }
    }

    #[test]
    fn zstd_roundtrip_and_compression() {
        let repetitive = b"tools.protos.ExecLogEntry repeated payload data ".repeat(4_000);
        for data in [
            Vec::new(),
            b"hello".to_vec(),
            vec![7u8; 300_000],
            repetitive.clone(),
        ] {
            let z = zstd_store(&data);
            assert_eq!(&z[..4], &[0x28, 0xB5, 0x2F, 0xFD]);
            assert_eq!(zstd_unstore(&z).unwrap(), data);
        }
        let compressed = zstd_store(&repetitive);
        assert!(
            compressed.len() < repetitive.len() / 10,
            "expected native zstd compression on repetitive payload, got {} vs {} bytes",
            compressed.len(),
            repetitive.len()
        );
        assert!(zstd_unstore(b"not a zstd frame").is_err());
    }

    #[test]
    fn directories_expand_in_json_and_become_directory_entries_in_compact() {
        let mut r = rec("//p:d", "11");
        r.inputs.push(SpawnFile {
            path: "p/tree".into(),
            dir_files: Some(vec![SpawnFile {
                path: "sub/a.txt".into(),
                hash: "ab".into(),
                size: 2,
                ..Default::default()
            }]),
            ..Default::default()
        });
        let opts = ExecLogOptions {
            json_file: Some(tmp("dir.json")),
            sort: true,
            hash_function_name: "SHA256".into(),
            ..Default::default()
        };
        let w = ExecutionLogWriter::open(opts, "inv-d").unwrap();
        w.log(&r);
        assert!(w.close().is_empty());
        let json = std::fs::read_to_string(tmp("dir.json")).unwrap();
        assert!(json.contains("\"path\":\"p/tree/sub/a.txt\""), "{json}");

        let opts = ExecLogOptions {
            compact_file: Some(tmp("dir.zst")),
            hash_function_name: "SHA256".into(),
            ..Default::default()
        };
        let w = ExecutionLogWriter::open(opts, "inv-d").unwrap();
        w.log(&r);
        assert!(w.close().is_empty());
        let raw = zstd_unstore(&std::fs::read(tmp("dir.zst")).unwrap()).unwrap();
        let mut pos = 0;
        let mut dirs = 0;
        while pos < raw.len() {
            let len = zel_proto::wire::decode_varint(&raw, &mut pos).unwrap() as usize;
            let m = Msg::decode("tools.protos.ExecLogEntry", &raw[pos..pos + len]).unwrap();
            pos += len;
            if let Some(d) = m.get_msg("directory") {
                dirs += 1;
                assert_eq!(d.get_str("path"), "p/tree");
                assert_eq!(d.get_msgs("files")[0].get_str("path"), "sub/a.txt");
            }
        }
        assert_eq!(dirs, 1);
    }

    #[test]
    fn symlink_actions_are_logged_in_the_compact_log_only() {
        let opts = ExecLogOptions {
            compact_file: Some(tmp("sym.zst")),
            hash_function_name: "SHA256".into(),
            ..Default::default()
        };
        let w = ExecutionLogWriter::open(opts, "inv-s").unwrap();
        w.log_symlink_action("p/in", "p/out", "//p:t", "Symlink");
        assert!(w.close().is_empty());
        let raw = zstd_unstore(&std::fs::read(tmp("sym.zst")).unwrap()).unwrap();
        let mut pos = 0;
        let mut kinds = Vec::new();
        while pos < raw.len() {
            let len = zel_proto::wire::decode_varint(&raw, &mut pos).unwrap() as usize;
            let m = Msg::decode("tools.protos.ExecLogEntry", &raw[pos..pos + len]).unwrap();
            pos += len;
            if let Some(sa) = m.get_msg("symlink_action") {
                assert_eq!(m.get_i64("id"), 0);
                assert_eq!(sa.get_str("input_path"), "p/in");
                assert_eq!(sa.get_str("output_path"), "p/out");
            }
            kinds.push(m.which_oneof("type").unwrap_or("?"));
        }
        assert_eq!(kinds, ["invocation", "symlink_action"]);
    }

    #[test]
    fn runfiles_trees_are_logged_as_trees_and_reconstruct_to_their_files() {
        let opts = ExecLogOptions {
            compact_file: Some(tmp("rf.zst")),
            hash_function_name: "SHA256".into(),
            ..Default::default()
        };
        let w = ExecutionLogWriter::open(opts, "inv-rf").unwrap();
        let file = |p: &str, h: &str| SpawnFile {
            path: p.into(),
            hash: h.into(),
            size: 1,
            ..Default::default()
        };
        let mut r = rec("//p:t", "aa");
        r.inputs = vec![
            file("tool", "01"),
            file("tool.runfiles/_main/pkg/f", "02"),
            file("data/in", "03"),
        ];
        r.runfiles_trees = vec![RunfilesTreeRecord {
            path: "tool.runfiles".into(),
            workspace: "_main".into(),
            is_tool: true,
            files: vec![
                ("_main/pkg/f".into(), file("pkg/f", "02")),
                (
                    "_main/renamed".into(),
                    file("bazel-out/k8/bin/pkg/gen", "04"),
                ),
                ("dep/x".into(), file("external/dep/x", "05")),
                ("other/y".into(), file("pkg/y", "06")),
            ],
            empty_files: vec!["_main/pkg/__init__.py".into()],
        }];
        w.log(&r);
        assert!(w.close().is_empty());
        let mut f = std::fs::File::open(tmp("rf.zst")).unwrap();
        let recs = zel_proto::exec_log::read_compact(&mut f).unwrap();
        let spawn = recs.last().unwrap();
        let mut paths: Vec<String> = spawn
            .get_msgs("inputs")
            .iter()
            .map(|i| i.get_str("path").to_string())
            .collect();
        paths.sort();
        assert!(paths.contains(&"data/in".to_string()), "{paths:?}");
        for p in [
            "tool.runfiles/_main/pkg/f",
            "tool.runfiles/_main/renamed",
            "tool.runfiles/dep/x",
            "tool.runfiles/other/y",
            "tool.runfiles/_main/pkg/__init__.py",
        ] {
            assert!(paths.contains(&p.to_string()), "{p} missing in {paths:?}");
        }
    }

    #[test]
    fn trees_of_other_workspaces_are_listed_as_plain_files() {
        let opts = ExecLogOptions {
            compact_file: Some(tmp("rf2.zst")),
            hash_function_name: "SHA256".into(),
            ..Default::default()
        };
        let w = ExecutionLogWriter::open(opts, "inv-rf2").unwrap();
        let mut r = rec("//p:t", "aa");
        r.inputs = Vec::new();
        r.runfiles_trees = vec![RunfilesTreeRecord {
            path: "tool.runfiles".into(),
            workspace: "my_ws".into(),
            is_tool: true,
            files: vec![(
                "my_ws/pkg/f".into(),
                SpawnFile {
                    path: "pkg/f".into(),
                    hash: "02".into(),
                    size: 1,
                    ..Default::default()
                },
            )],
            empty_files: vec!["my_ws/e".into()],
        }];
        w.log(&r);
        assert!(w.close().is_empty());
        let mut f = std::fs::File::open(tmp("rf2.zst")).unwrap();
        let recs = zel_proto::exec_log::read_compact(&mut f).unwrap();
        let mut paths: Vec<String> = recs
            .last()
            .unwrap()
            .get_msgs("inputs")
            .iter()
            .map(|i| i.get_str("path").to_string())
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            ["tool.runfiles/my_ws/e", "tool.runfiles/my_ws/pkg/f"]
        );
    }

    #[test]
    fn platform_comes_from_exec_properties_and_defaults() {
        let opts = ExecLogOptions {
            compact_file: Some(tmp("pl.zst")),
            hash_function_name: "SHA256".into(),
            default_exec_properties: vec![("pool".into(), "default".into())],
            ..Default::default()
        };
        let w = ExecutionLogWriter::open(opts, "inv-pl").unwrap();
        let mut info = std::collections::BTreeMap::new();
        assert_eq!(
            w.platform_for(&info),
            [("pool".to_string(), "default".to_string())]
        );
        info.insert("exec-property:pool".to_string(), "big".to_string());
        info.insert("exec-property:OSFamily".to_string(), "linux".to_string());
        info.insert("exec-property:no-remote".to_string(), "1".to_string());
        info.insert("timeout".to_string(), "5".to_string());
        let platform = w.platform_for(&info);
        assert_eq!(
            platform,
            [
                ("OSFamily".to_string(), "linux".to_string()),
                ("pool".to_string(), "big".to_string())
            ]
        );
        let mut r = rec("//p:t", "aa");
        r.platform = platform;
        w.log(&r);
        assert!(w.close().is_empty());
        let mut f = std::fs::File::open(tmp("pl.zst")).unwrap();
        let recs = zel_proto::exec_log::read_compact(&mut f).unwrap();
        let props = recs
            .last()
            .unwrap()
            .get_msg("platform")
            .unwrap()
            .get_msgs("properties");
        assert_eq!(props.len(), 2);
        assert_eq!(props[1].get_str("name"), "pool");
        assert_eq!(props[1].get_str("value"), "big");
    }

    #[test]
    fn spawn_metrics_report_the_measured_values_only() {
        let mut r = rec("//p:t", "aa");
        r.inputs = vec![
            SpawnFile {
                path: "a".into(),
                size: 10,
                ..Default::default()
            },
            SpawnFile {
                path: "dir".into(),
                dir_files: Some(vec![
                    SpawnFile {
                        path: "x".into(),
                        size: 5,
                        ..Default::default()
                    },
                    SpawnFile {
                        path: "y".into(),
                        size: 7,
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            },
        ];
        r.total_time_ms = Some(1500);
        r.execution_wall_time_ms = Some(1200);
        r.timeout_millis = 60_000;
        r.start_millis = Some(1_700_000_000_250);
        let m = r.metrics_msg().unwrap();
        assert_eq!(m.get_i64("input_files"), 3);
        assert_eq!(m.get_i64("input_bytes"), 22);
        assert_eq!(
            m.get_msg("total_time").unwrap().get_i64("nanos"),
            500_000_000
        );
        assert_eq!(
            m.get_msg("execution_wall_time").unwrap().get_i64("seconds"),
            1
        );
        assert_eq!(m.get_msg("time_limit").unwrap().get_i64("seconds"), 60);
        let t = m.get_msg("start_time").unwrap();
        assert_eq!(
            (t.get_i64("seconds"), t.get_i64("nanos")),
            (1_700_000_000, 250_000_000)
        );
        // A cache hit has no execution wall time.
        r.execution_wall_time_ms = None;
        assert!(r
            .metrics_msg()
            .unwrap()
            .get_msg("execution_wall_time")
            .is_none());
    }

    #[test]
    fn compact_spawns_carry_digest_hostname_and_metrics() {
        let opts = ExecLogOptions {
            compact_file: Some(tmp("dg.zst")),
            hash_function_name: "SHA256".into(),
            include_spawn_metrics: true,
            ..Default::default()
        };
        let w = ExecutionLogWriter::open(opts, "inv-dg").unwrap();
        let mut r = rec("//p:t", "aa");
        r.action_digest = Some(("abc".into(), 42));
        r.executor_hostname = "worker1".into();
        r.total_time_ms = Some(1500);
        w.log(&r);
        assert!(w.close().is_empty());
        let raw = zstd_unstore(&std::fs::read(tmp("dg.zst")).unwrap()).unwrap();
        let mut pos = 0;
        let mut spawn = None;
        while pos < raw.len() {
            let len = zel_proto::wire::decode_varint(&raw, &mut pos).unwrap() as usize;
            let m = Msg::decode("tools.protos.ExecLogEntry", &raw[pos..pos + len]).unwrap();
            pos += len;
            if let Some(s) = m.get_msg("spawn") {
                spawn = Some(s.clone());
            }
        }
        let s = spawn.unwrap();
        assert_eq!(s.get_str("executor_hostname"), "worker1");
        let d = s.get_msg("digest").unwrap();
        assert_eq!(d.get_str("hash"), "abc");
        assert_eq!(d.get_str("hash_function_name"), "");
        let t = s.get_msg("metrics").unwrap().get_msg("total_time").unwrap();
        assert_eq!((t.get_i64("seconds"), t.get_i64("nanos")), (1, 500_000_000));
    }

    #[test]
    fn canonical_runfiles_paths() {
        assert_eq!(canonical_runfiles_path("pkg/f", "_main"), "_main/pkg/f");
        assert_eq!(
            canonical_runfiles_path("bazel-out/k8-fastbuild/bin/pkg/g", "_main"),
            "_main/pkg/g"
        );
        assert_eq!(canonical_runfiles_path("external/dep/x", "_main"), "dep/x");
        assert_eq!(
            canonical_runfiles_path("bazel-out/k8-fastbuild/bin/external/dep/x", "_main"),
            "dep/x"
        );
    }

    #[test]
    fn timeout_comes_from_execution_info_seconds() {
        let mut m = std::collections::BTreeMap::new();
        assert_eq!(timeout_millis(&m), 0);
        m.insert("timeout".to_string(), "30".to_string());
        assert_eq!(timeout_millis(&m), 30_000);
        m.insert("timeout".to_string(), "soon".to_string());
        assert_eq!(timeout_millis(&m), 0);
    }

    #[test]
    fn boolean_false_spellings() {
        for v in ["False", "f", "N", "0", "no", "FALSE"] {
            let o =
                ExecLogOptions::from_flags(&|n| (n == "execution_log_sort").then(|| v.to_string()));
            assert!(!o.sort, "{v}");
        }
        assert!(ExecLogOptions::from_flags(&|_| None).sort);
    }

    #[test]
    fn option_aliases() {
        let m: std::collections::HashMap<&str, &str> = [
            ("experimental_execution_log_file", "/a.bin"),
            ("execution_log_compact_file", "/c.zst"),
        ]
        .into_iter()
        .collect();
        let o = ExecLogOptions::from_flags(&|n| m.get(n).map(std::string::ToString::to_string));
        assert_eq!(o.binary_file.as_deref(), Some("/a.bin"));
        assert_eq!(o.compact_file.as_deref(), Some("/c.zst"));
        assert!(o.json_file.is_none() && o.enabled());
    }
}
