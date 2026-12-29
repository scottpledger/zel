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

//! Persistent workers (`src/main/java/com/google/devtools/build/lib/worker`): `WorkerParser`
//! (flag-file splitting, `--persistent_worker`, key creation), `WorkerKey`, `WorkerPool`
//! (per-key pools bounded by `--worker_max_instances`), singleplex and multiplex workers
//! (`WorkerMultiplexer`), proto (varint-delimited) and JSON protocols, worker sandboxing and
//! `WorkerSpawnRunner`.

use crate::sandbox::{
    rewrite_local_env_for_current_os, SandboxContents, SandboxHelpers, SandboxInputs,
    SandboxOutputs,
};
use crate::{
    cancelled_error, delete_tree, delete_trees_below, ExecHooks, ExecutedCommand,
    RunfilesTreeUpdater, Spawn, SpawnResult, SpawnStatus,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::Duration;
use zel_proto::wire;
use zel_proto::worker_protocol::{Input, WorkRequest, WorkResponse};
use zel_vfs::PathFragment;

// ---------------------------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------------------------

/// `WorkerOptions` (the parts that affect execution).
#[derive(Debug, Clone)]
pub struct WorkerOptions {
    /// `--worker_max_instances` entries (`""` is the default key).
    pub max_instances: Vec<(String, usize)>,
    pub max_multiplex_instances: Vec<(String, usize)>,
    pub verbose: bool,
    pub quit_after_build: bool,
    /// `--worker_sandboxing` is a boolean; `--experimental_worker_...` per-mnemonic not modeled.
    pub sandboxing: bool,
    pub multiplex: bool,
    pub multiplex_sandboxing: bool,
    pub strict_flagfiles: bool,
    /// `--worker_extra_flag=Mnemonic=flag`.
    pub extra_flags: Vec<(String, String)>,
    pub cancellation: bool,
    /// `--experimental_worker_allowlist`: if non-empty, only mnemonics in this list may use workers.
    pub allowlist: Vec<String>,
    /// `--experimental_worker_sandbox_inmemory_tracking`: mnemonics whose sandboxed worker exec
    /// root contents are tracked in memory across requests (`SandboxedWorker`).
    pub in_memory_tracking: Vec<String>,
    /// `--experimental_total_worker_memory_limit_mb` in KB (`* 1000` as Bazel); 0 disables.
    pub total_memory_limit_kb: u64,
    /// `--experimental_worker_memory_limit_mb` in KB (`* 1000` as Bazel); 0 disables.
    pub memory_limit_kb: u64,
    /// `--experimental_shrink_worker_pool`.
    pub shrink_pool: bool,
    /// `--experimental_worker_metrics_poll_interval`.
    pub metrics_poll_interval: Duration,
    /// `--experimental_worker_sandbox_hardening`, resolved (None when off).
    pub hardening: Option<HardenedSandbox>,
    /// `--experimental_worker_use_cgroups_on_linux`.
    pub use_cgroups_on_linux: bool,
}

impl WorkerOptions {
    /// The options a pool is built from: `WorkerPoolConfig` (instance limits) and `WorkerFactory`
    /// (verbosity). Changing any other worker flag keeps the pool and its live workers.
    pub fn pool_signature(&self) -> String {
        format!(
            "{:?}|{:?}|{}|{:?}|{}",
            self.max_instances,
            self.max_multiplex_instances,
            self.verbose,
            self.hardening,
            self.use_cgroups_on_linux
        )
    }
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            max_instances: Vec::new(),
            max_multiplex_instances: Vec::new(),
            verbose: false,
            quit_after_build: false,
            sandboxing: false,
            // `--worker_multiplex` defaults to true.
            multiplex: true,
            multiplex_sandboxing: false,
            strict_flagfiles: false,
            extra_flags: Vec::new(),
            cancellation: false,
            allowlist: Vec::new(),
            in_memory_tracking: Vec::new(),
            total_memory_limit_kb: 0,
            memory_limit_kb: 0,
            shrink_pool: false,
            metrics_poll_interval: Duration::from_secs(5),
            hardening: None,
            use_cgroups_on_linux: false,
        }
    }
}

/// `SandboxedWorker.WorkerSandboxOptions`: `--experimental_worker_sandbox_hardening` runs
/// sandboxed singleplex workers under `linux-sandbox`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HardenedSandbox {
    pub sandbox_binary: String,
    pub fake_hostname: bool,
    pub fake_username: bool,
    pub tmpfs_paths: Vec<String>,
    pub writable_paths: Vec<String>,
    /// Paths hidden by `--sandbox_block_path` (bind-mounted over with an inaccessible helper).
    pub inaccessible_paths: Vec<String>,
    /// `(source, target)` pairs from `--sandbox_add_mount_pair`.
    pub additional_mounts: Vec<(String, String)>,
    /// Cgroup limits (`memory` in MB, `cpu` in cores) applied to each worker's cgroup.
    pub limits: BTreeMap<String, f64>,
}

/// `--worker_max_instances` / `--worker_max_multiplex_instances` value `[name=]value`
/// (`WorkerOptions.MultiResourceConverter`), returning `Ok(None)` when `"null"` or bare `"auto"`
/// is passed without `=` so the empty-key default is not overwritten.
pub fn parse_instances_flag_opt(
    input: &str,
    default_auto: usize,
) -> Result<Option<(String, usize)>, String> {
    if input == "null" || input == "auto" {
        return Ok(None);
    }
    let (name, value) = match input.split_once('=') {
        Some((n, v)) => (n.to_string(), v),
        None => (String::new(), input),
    };
    if value == "auto" || value == "null" {
        return Ok(Some((name, default_auto)));
    }
    let converted =
        zel_util::resource_converter::IntegerSpec::WORKER_VALUE.convert_detected(value)?;
    Ok(Some((name, usize::try_from(converted).unwrap_or(0))))
}

/// `--worker_max_instances` / `--worker_max_multiplex_instances` value `[name=]value`.
/// (`Converter`: `WorkerOptions.MultiResourceConverter`.)
pub fn parse_instances_flag(input: &str) -> Result<(String, usize), String> {
    parse_instances_flag_opt(input, 4).map(|opt| opt.unwrap_or_else(|| (String::new(), 4)))
}

impl WorkerOptions {
    pub fn max_instances_for(&self, mnemonic: &str) -> usize {
        lookup(&self.max_instances, mnemonic, 4)
    }
    pub fn max_multiplex_instances_for(&self, mnemonic: &str) -> usize {
        lookup(&self.max_multiplex_instances, mnemonic, 8)
    }
}

fn lookup(v: &[(String, usize)], mnemonic: &str, default: usize) -> usize {
    // Later flags override earlier ones (last value of the multimap entry wins).
    v.iter()
        .rev()
        .find(|(n, _)| n == mnemonic)
        .or_else(|| v.iter().rev().find(|(n, _)| n.is_empty()))
        .map(|(_, c)| *c)
        .unwrap_or(default)
}

// ---------------------------------------------------------------------------------------------
// Worker key & parser
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtocolFormat {
    Proto,
    Json,
}

#[derive(Debug, Clone)]
pub struct WorkerKey {
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub exec_root: PathBuf,
    pub mnemonic: String,
    /// Combined hash of tool inputs; kept out of pool identity so stale workers are invalidated
    /// and logged when tool files change on disk.
    pub worker_files_hash: String,
    /// Per-file digests of tool inputs (`WorkerKey.getWorkerFilesWithDigests()`), excluded from
    /// `Eq`/`Hash` and used to log exact file diffs when invalidating a pooled worker.
    pub worker_files_with_digests: BTreeMap<PathFragment, Vec<u8>>,
    pub sandboxed: bool,
    pub multiplex: bool,
    pub cancellable: bool,
    /// Whether the worker's sandbox contents are tracked in memory
    /// (`--experimental_worker_sandbox_inmemory_tracking` lists its mnemonic).
    pub use_in_memory_tracking: bool,
    pub protocol: ProtocolFormat,
}

impl PartialEq for WorkerKey {
    fn eq(&self, other: &Self) -> bool {
        self.args == other.args
            && self.env == other.env
            && self.exec_root == other.exec_root
            && self.mnemonic == other.mnemonic
            && self.sandboxed == other.sandboxed
            && self.multiplex == other.multiplex
            && self.cancellable == other.cancellable
            && self.use_in_memory_tracking == other.use_in_memory_tracking
            && self.protocol == other.protocol
    }
}

impl Eq for WorkerKey {}

impl std::hash::Hash for WorkerKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.args.hash(state);
        self.env.hash(state);
        self.exec_root.hash(state);
        self.mnemonic.hash(state);
        self.sandboxed.hash(state);
        self.multiplex.hash(state);
        self.cancellable.hash(state);
        self.use_in_memory_tracking.hash(state);
        self.protocol.hash(state);
    }
}

const ERROR_MESSAGE_PREFIX: &str = "Worker strategy cannot execute this ";
const REASON_NO_FLAGFILE: &str =
    "because the command-line arguments do not contain exactly one @flagfile or --flagfile=";
const REASON_EXCESS_FLAGFILE: &str =
    "because the command-line arguments has a @flagfile or --flagfile= argument before the end";
const REASON_NO_FINAL_FLAGFILE: &str =
    "because the command-line arguments does not end with a @flagfile or --flagfile= argument";

static LIVE_WORKERS: OnceLock<Mutex<Vec<std::sync::Weak<WorkerProcess>>>> = OnceLock::new();

fn live_worker_set() -> &'static Mutex<Vec<std::sync::Weak<WorkerProcess>>> {
    LIVE_WORKERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Process IDs of persistent workers currently owned by the worker pools.
pub fn live_worker_pids() -> Vec<u32> {
    let mut workers = live_worker_set().lock().unwrap();
    let mut pids = Vec::new();
    workers.retain(|worker| {
        let Some(worker) = worker.upgrade() else {
            return false;
        };
        if worker.is_alive() {
            pids.push(worker.pid());
            true
        } else {
            false
        }
    });
    pids
}

/// `(?:@|--?flagfile=)(.+)` full match.
fn flag_file_arg(arg: &str) -> bool {
    for p in ["@", "-flagfile=", "--flagfile="] {
        if let Some(rest) = arg.strip_prefix(p) {
            return !rest.is_empty();
        }
    }
    false
}

fn throw_flag_file_failure(reason: &str, spawn: &Spawn) -> String {
    format!(
        "{ERROR_MESSAGE_PREFIX}{} action, {reason}\n{}",
        spawn.mnemonic,
        java_list(&spawn.argv)
    )
}

/// `List.toString()`.
fn java_list(v: &[String]) -> String {
    format!("[{}]", v.join(", "))
}

/// `WorkerParser.splitSpawnArgsIntoWorkerArgsAndFlagFiles`: returns `(worker_args, flag_files)`.
pub fn split_spawn_args(
    spawn: &Spawn,
    opts: &WorkerOptions,
) -> Result<(Vec<String>, Vec<String>), String> {
    let args = &spawn.argv;
    let mut worker_args = Vec::new();
    let mut flag_files = Vec::new();
    if args.is_empty() {
        return Err(throw_flag_file_failure(REASON_NO_FLAGFILE, spawn));
    }
    let is_ff = |a: &str| flag_file_arg(a) && !a.starts_with("@@");
    if opts.strict_flagfiles {
        let last = args.last().unwrap();
        if !is_ff(last) {
            return Err(throw_flag_file_failure(REASON_NO_FINAL_FLAGFILE, spawn));
        }
        flag_files.push(last.clone());
        for a in &args[..args.len() - 1] {
            if is_ff(a) {
                return Err(throw_flag_file_failure(REASON_EXCESS_FLAGFILE, spawn));
            }
            worker_args.push(a.clone());
        }
    } else {
        for a in args {
            if flag_file_arg(a) {
                flag_files.push(a.clone());
            } else {
                worker_args.push(a.clone());
            }
        }
        if flag_files.is_empty() {
            return Err(throw_flag_file_failure(REASON_NO_FLAGFILE, spawn));
        }
    }
    worker_args.push("--persistent_worker".to_string());
    let key_mnemonic = worker_key_mnemonic(spawn);
    for (m, f) in &opts.extra_flags {
        if *m == key_mnemonic {
            worker_args.push(f.clone());
        }
    }
    Ok((worker_args, flag_files))
}

/// `Spawns.getWorkerKeyMnemonic`: the `worker-key-mnemonic` requirement or the mnemonic.
pub fn worker_key_mnemonic(spawn: &Spawn) -> String {
    spawn
        .execution_info
        .get("worker-key-mnemonic")
        .cloned()
        .unwrap_or_else(|| spawn.mnemonic.clone())
}

pub fn supports_workers(info: &BTreeMap<String, String>) -> bool {
    info.get("supports-workers")
        .map(|v| v == "1")
        .unwrap_or(false)
}
pub fn supports_multiplex_workers(info: &BTreeMap<String, String>) -> bool {
    info.get("supports-multiplex-workers")
        .map(|v| v == "1")
        .unwrap_or(false)
}
pub fn supports_multiplex_sandboxing(info: &BTreeMap<String, String>) -> bool {
    info.get("supports-multiplex-sandboxing")
        .map(|v| v == "1")
        .unwrap_or(false)
}
pub fn supports_worker_cancellation(info: &BTreeMap<String, String>) -> bool {
    info.get("supports-worker-cancellation")
        .map(|v| v == "1")
        .unwrap_or(false)
}
/// `requires-worker-protocol` named a protocol other than `json` or `proto`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0} is not a supported worker protocol")]
pub struct UnsupportedWorkerProtocol(pub String);

/// `Spawns.getWorkerProtocolFormat`: `requires-worker-protocol` = `json` | `proto`.
pub fn worker_protocol_format(
    info: &BTreeMap<String, String>,
) -> Result<ProtocolFormat, UnsupportedWorkerProtocol> {
    match info.get("requires-worker-protocol").map(String::as_str) {
        None | Some("proto") => Ok(ProtocolFormat::Proto),
        Some("json") => Ok(ProtocolFormat::Json),
        Some(o) => Err(UnsupportedWorkerProtocol(o.to_string())),
    }
}

/// `WorkerParser.createWorkerKey`.
#[allow(clippy::too_many_arguments)]
pub fn create_worker_key(
    spawn: &Spawn,
    worker_args: Vec<String>,
    env: BTreeMap<String, String>,
    exec_root: &Path,
    files_hash: String,
    opts: &WorkerOptions,
    dynamic: bool,
    protocol: ProtocolFormat,
) -> WorkerKey {
    let mnemonic = worker_key_mnemonic(spawn);
    let must_sandbox = dynamic || spawn.uses_path_mapping();
    let should_multiplex = opts.multiplex && supports_multiplex_workers(&spawn.execution_info);
    let can_sandbox_multiplex =
        opts.multiplex_sandboxing && supports_multiplex_sandboxing(&spawn.execution_info);
    let (sandboxed, multiplex) = if must_sandbox {
        (true, should_multiplex && can_sandbox_multiplex)
    } else if should_multiplex {
        (can_sandbox_multiplex, true)
    } else {
        (opts.sandboxing, false)
    };
    let use_in_memory_tracking = opts.in_memory_tracking.contains(&mnemonic);
    WorkerKey {
        args: worker_args,
        env,
        exec_root: exec_root.to_path_buf(),
        mnemonic,
        worker_files_hash: files_hash,
        worker_files_with_digests: BTreeMap::new(),
        sandboxed,
        multiplex,
        cancellable: opts.cancellation && supports_worker_cancellation(&spawn.execution_info),
        use_in_memory_tracking,
        protocol,
    }
}

// ---------------------------------------------------------------------------------------------
// Message framing
// ---------------------------------------------------------------------------------------------

/// Proto: `writeDelimitedTo` (varint length prefix).
pub fn write_delimited(w: &mut dyn Write, payload: &[u8]) -> std::io::Result<()> {
    let mut buf = Vec::new();
    wire::encode_varint(payload.len() as u64, &mut buf);
    buf.extend_from_slice(payload);
    w.write_all(&buf)?;
    w.flush()
}

/// Proto: `parseDelimitedFrom` (`CodedInputStream.readRawVarint32` 32-bit semantics);
/// `Ok(None)` at clean EOF, and a non-positive 32-bit length yields `Ok(Some(Vec::new()))`.
pub fn read_delimited(r: &mut dyn Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut len: u64 = 0;
    let mut shift = 0;
    let mut first = true;
    loop {
        let mut b = [0u8; 1];
        if r.read(&mut b)? == 0 {
            return if first {
                Ok(None)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated varint",
                ))
            };
        }
        first = false;
        if shift < 35 {
            len |= ((b[0] & 0x7f) as u64) << shift;
        }
        if b[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift >= 70 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "varint overflow",
            ));
        }
    }
    let len32 = (len as u32) as i32;
    if len32 <= 0 {
        return Ok(Some(Vec::new()));
    }
    let mut buf = vec![0u8; len32 as usize];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

const RECORDING_MAX_BYTES: usize = 4096;

/// `RecordingInputStream`: captures up to `4096` raw bytes read while decoding a worker response
/// so parse failures include a printable UTF-8 or 64-line hex dump of the corrupt stream prefix.
struct RecordingReader<'a, R: ?Sized> {
    inner: &'a mut R,
    recorded: Vec<u8>,
}

impl<'a, R: Read + ?Sized> RecordingReader<'a, R> {
    fn new(inner: &'a mut R) -> Self {
        Self {
            inner,
            recorded: Vec::new(),
        }
    }

    fn formatted_data(&self) -> String {
        if self.recorded.is_empty() {
            return String::new();
        }
        if let Ok(utf8) = std::str::from_utf8(&self.recorded) {
            return utf8
                .chars()
                .map(|c| {
                    if (c as u32) < 0x20 && !matches!(c, '\n' | '\r' | '\t') {
                        '?'
                    } else {
                        c
                    }
                })
                .collect();
        }
        let mut out = String::new();
        for chunk in self.recorded.chunks(16).take(64) {
            for (idx, b) in chunk.iter().enumerate() {
                if idx > 0 {
                    out.push(' ');
                }
                let _ = write!(out, "{b:02x}");
            }
            out.push('\n');
        }
        out
    }
}

impl<R: Read + ?Sized> Read for RecordingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 && self.recorded.len() < RECORDING_MAX_BYTES {
            let take = (RECORDING_MAX_BYTES - self.recorded.len()).min(n);
            self.recorded.extend_from_slice(&buf[..take]);
        }
        Ok(n)
    }
}

impl<R: BufRead + ?Sized> BufRead for RecordingReader<'_, R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.inner.fill_buf()
    }
    fn consume(&mut self, amt: usize) {
        if self.recorded.len() < RECORDING_MAX_BYTES {
            if let Ok(buf) = self.inner.fill_buf() {
                let take = (RECORDING_MAX_BYTES - self.recorded.len())
                    .min(amt)
                    .min(buf.len());
                self.recorded.extend_from_slice(&buf[..take]);
            }
        }
        self.inner.consume(amt);
    }
}

// -- minimal JSON (enough for protobuf JSON of the worker messages) --

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

pub fn json_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(o, "\\u{:04x}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

struct JParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl JParser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && (self.b[self.i] as char).is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn value(&mut self) -> Result<Json, String> {
        self.ws();
        match self.b.get(self.i) {
            None => Err("unexpected end of JSON".into()),
            Some(b'{') => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.ws();
                    if self.b.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        return Ok(Json::Obj(v));
                    }
                    if !v.is_empty() {
                        if self.b.get(self.i) != Some(&b',') {
                            return Err("expected ','".into());
                        }
                        self.i += 1;
                        self.ws();
                    }
                    let Json::Str(k) = self.value()? else {
                        return Err("expected string key".into());
                    };
                    self.ws();
                    if self.b.get(self.i) != Some(&b':') {
                        return Err("expected ':'".into());
                    }
                    self.i += 1;
                    v.push((k, self.value()?));
                }
            }
            Some(b'[') => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.ws();
                    if self.b.get(self.i) == Some(&b']') {
                        self.i += 1;
                        return Ok(Json::Arr(v));
                    }
                    if !v.is_empty() {
                        if self.b.get(self.i) != Some(&b',') {
                            return Err("expected ','".into());
                        }
                        self.i += 1;
                    }
                    v.push(self.value()?);
                }
            }
            Some(b'"') => {
                self.i += 1;
                let mut out: Vec<u8> = Vec::new();
                loop {
                    let c = *self.b.get(self.i).ok_or("unterminated string")?;
                    self.i += 1;
                    match c {
                        b'"' => break,
                        b'\\' => {
                            let e = *self.b.get(self.i).ok_or("bad escape")?;
                            self.i += 1;
                            match e {
                                b'n' => out.push(b'\n'),
                                b'r' => out.push(b'\r'),
                                b't' => out.push(b'\t'),
                                b'b' => out.push(8),
                                b'f' => out.push(12),
                                b'u' => {
                                    let h = std::str::from_utf8(
                                        self.b.get(self.i..self.i + 4).ok_or("bad \\u")?,
                                    )
                                    .map_err(|e| e.to_string())?;
                                    let mut cp =
                                        u32::from_str_radix(h, 16).map_err(|e| e.to_string())?;
                                    self.i += 4;
                                    if (0xD800..0xDC00).contains(&cp)
                                        && self.b.get(self.i) == Some(&b'\\')
                                    {
                                        let h2 = std::str::from_utf8(
                                            self.b.get(self.i + 2..self.i + 6).ok_or("bad \\u")?,
                                        )
                                        .map_err(|e| e.to_string())?;
                                        let lo = u32::from_str_radix(h2, 16)
                                            .map_err(|e| e.to_string())?;
                                        cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                        self.i += 6;
                                    }
                                    let ch = char::from_u32(cp).unwrap_or('\u{fffd}');
                                    let mut tmp = [0u8; 4];
                                    out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                                }
                                o => out.push(o),
                            }
                        }
                        c => out.push(c),
                    }
                }
                Ok(Json::Str(String::from_utf8_lossy(&out).into_owned()))
            }
            Some(b't') if self.b[self.i..].starts_with(b"true") => {
                self.i += 4;
                Ok(Json::Bool(true))
            }
            Some(b'f') if self.b[self.i..].starts_with(b"false") => {
                self.i += 5;
                Ok(Json::Bool(false))
            }
            Some(b'n') if self.b[self.i..].starts_with(b"null") => {
                self.i += 4;
                Ok(Json::Null)
            }
            Some(_) => {
                let s = self.i;
                while self.i < self.b.len()
                    && matches!(
                        self.b[self.i],
                        b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
                    )
                {
                    self.i += 1;
                }
                std::str::from_utf8(&self.b[s..self.i])
                    .ok()
                    .and_then(|t| t.parse().ok())
                    .map(Json::Num)
                    .ok_or_else(|| format!("invalid JSON at offset {s}"))
            }
        }
    }
}

pub fn parse_json(s: &str) -> Result<Json, String> {
    let mut p = JParser {
        b: s.as_bytes(),
        i: 0,
    };
    let v = p.value()?;
    p.ws();
    if p.i != s.len() {
        return Err("trailing characters after JSON value".into());
    }
    Ok(v)
}

pub fn base64_encode(data: &[u8]) -> String {
    zel_util::base64_encode(data)
}

/// Lenient decoder for JSON `bytes` fields: standard alphabet, everything from the first `=` on
/// ignored, a lone trailing sextet dropped, `None` on any other non-alphabet byte.
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
    use base64::Engine as _;
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_encode_padding(false)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone)
            .with_decode_allow_trailing_bits(true),
    );
    let body = s.split('=').next().unwrap_or("").as_bytes();
    if !body
        .iter()
        .all(|c| c.is_ascii_alphanumeric() || *c == b'+' || *c == b'/')
    {
        return None;
    }
    let body = if body.len() % 4 == 1 {
        &body[..body.len() - 1]
    } else {
        body
    };
    LENIENT.decode(body).ok()
}

/// protobuf-JSON of a `WorkRequest` (`JsonFormat.printer().omittingInsignificantWhitespace()`,
/// default-valued fields omitted).
pub fn work_request_to_json(r: &WorkRequest) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !r.arguments.is_empty() {
        let a: Vec<String> = r.arguments.iter().map(|s| json_escape(s)).collect();
        parts.push(format!("\"arguments\":[{}]", a.join(",")));
    }
    if !r.inputs.is_empty() {
        let a: Vec<String> = r
            .inputs
            .iter()
            .map(|i| {
                let mut f = Vec::new();
                if !i.path.is_empty() {
                    f.push(format!("\"path\":{}", json_escape(&i.path)));
                }
                if !i.digest.is_empty() {
                    f.push(format!("\"digest\":\"{}\"", base64_encode(&i.digest)));
                }
                format!("{{{}}}", f.join(","))
            })
            .collect();
        parts.push(format!("\"inputs\":[{}]", a.join(",")));
    }
    if r.request_id != 0 {
        parts.push(format!("\"requestId\":{}", r.request_id));
    }
    if r.cancel {
        parts.push("\"cancel\":true".into());
    }
    if r.verbosity != 0 {
        parts.push(format!("\"verbosity\":{}", r.verbosity));
    }
    if !r.sandbox_dir.is_empty() {
        parts.push(format!("\"sandboxDir\":{}", json_escape(&r.sandbox_dir)));
    }
    format!("{{{}}}", parts.join(","))
}

fn field<'a>(o: &'a [(String, Json)], camel: &str, snake: &str) -> Option<&'a Json> {
    o.iter()
        .find(|(k, _)| k == camel || k == snake)
        .map(|(_, v)| v)
}

fn json_int(j: &Json) -> i32 {
    match j {
        Json::Num(n) => *n as i32,
        Json::Str(s) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

/// Parses the JSON form of a `WorkResponse` (accepts camelCase and snake_case, like protobuf).
pub fn work_response_from_json(s: &str) -> Result<WorkResponse, String> {
    let Json::Obj(o) = parse_json(s)? else {
        return Err("WorkResponse must be a JSON object".into());
    };
    let mut r = WorkResponse::default();
    if let Some(v) = field(&o, "exitCode", "exit_code") {
        r.exit_code = json_int(v);
    }
    if let Some(Json::Str(v)) = field(&o, "output", "output") {
        r.output = v.clone();
    }
    if let Some(v) = field(&o, "requestId", "request_id") {
        r.request_id = json_int(v);
    }
    if let Some(Json::Bool(b)) = field(&o, "wasCancelled", "was_cancelled") {
        r.was_cancelled = *b;
    }
    Ok(r)
}

pub fn work_request_from_json(s: &str) -> Result<WorkRequest, String> {
    let Json::Obj(o) = parse_json(s)? else {
        return Err("WorkRequest must be a JSON object".into());
    };
    let mut r = WorkRequest::default();
    if let Some(Json::Arr(a)) = field(&o, "arguments", "arguments") {
        for x in a {
            if let Json::Str(s) = x {
                r.arguments.push(s.clone());
            }
        }
    }
    if let Some(Json::Arr(a)) = field(&o, "inputs", "inputs") {
        for x in a {
            if let Json::Obj(io) = x {
                let mut i = Input::default();
                if let Some(Json::Str(p)) = field(io, "path", "path") {
                    i.path = p.clone();
                }
                if let Some(Json::Str(d)) = field(io, "digest", "digest") {
                    i.digest = base64_decode(d).unwrap_or_default();
                }
                r.inputs.push(i);
            }
        }
    }
    if let Some(v) = field(&o, "requestId", "request_id") {
        r.request_id = json_int(v);
    }
    if let Some(Json::Bool(b)) = field(&o, "cancel", "cancel") {
        r.cancel = *b;
    }
    if let Some(v) = field(&o, "verbosity", "verbosity") {
        r.verbosity = json_int(v);
    }
    if let Some(Json::Str(s)) = field(&o, "sandboxDir", "sandbox_dir") {
        r.sandbox_dir = s.clone();
    }
    Ok(r)
}

/// Reads one complete top-level JSON object from a byte stream (messages are not delimited).
pub fn read_json_object(r: &mut dyn BufRead) -> std::io::Result<Option<String>> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    loop {
        let mut b = [0u8; 1];
        if r.read(&mut b)? == 0 {
            return if out.is_empty() {
                Ok(None)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated JSON message",
                ))
            };
        }
        let c = b[0];
        if depth == 0 && !in_str && c != b'{' {
            continue; // whitespace between messages
        }
        out.push(c);
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(Some(String::from_utf8_lossy(&out).into_owned()));
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Worker processes
// ---------------------------------------------------------------------------------------------

static WORKER_IDS: AtomicU64 = AtomicU64::new(1);
static PROXY_IDS: AtomicI32 = AtomicI32::new(1);

/// `poll(2)` on one fd for readability (or hangup/error) for at most `timeout_ms`.
#[cfg(unix)]
fn poll_fd_wait(fd: std::os::unix::io::RawFd, timeout_ms: i32) -> io::Result<bool> {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    const POLLIN: i16 = 0x0001;
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    }
    let mut pfd = PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    // SAFETY: `poll` reads one `pollfd` from the live local `pfd` and the count passed is 1.
    let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };
    if rc < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(e);
    }
    Ok(rc > 0 && pfd.revents != 0)
}

use std::io;

struct Io {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

/// `WorkerExecRoot`: creates and manages the working directory of a persistent worker.
pub struct WorkerExecRoot {
    pub work_dir: PathBuf,
    pub extra_dirs: Vec<PathFragment>,
    pub use_in_memory_tracking: bool,
    pub sandbox_contents: Option<SandboxContents>,
}

impl WorkerExecRoot {
    pub fn new(
        work_dir: PathBuf,
        extra_dirs: Vec<PathFragment>,
        use_in_memory_tracking: bool,
    ) -> Self {
        Self {
            work_dir,
            extra_dirs,
            use_in_memory_tracking,
            sandbox_contents: None,
        }
    }

    pub fn create_file_system(
        &mut self,
        worker_files: &BTreeSet<PathFragment>,
        inputs: &SandboxInputs,
        outputs: &SandboxOutputs,
        cancel: Option<&crate::process_wrapper::CancelFlag>,
    ) -> io::Result<()> {
        std::fs::create_dir_all(&self.work_dir)?;
        let mut inputs_to_create = BTreeSet::new();
        let mut dirs_to_create: BTreeSet<PathFragment> = self.extra_dirs.iter().cloned().collect();
        let all_inputs: Vec<&PathFragment> = worker_files
            .iter()
            .chain(inputs.files.keys())
            .chain(inputs.symlinks.keys())
            .collect();
        SandboxHelpers::populate_inputs_and_dirs_to_create(
            &BTreeSet::new(),
            &mut inputs_to_create,
            &mut dirs_to_create,
            all_inputs.into_iter(),
            outputs,
        );
        let mut merged_inputs = inputs.clone();
        let parent = self.work_dir.parent().unwrap_or(&self.work_dir);
        for wf in worker_files {
            if !merged_inputs.files.contains_key(wf) && !merged_inputs.symlinks.contains_key(wf) {
                let existing = self.work_dir.join(wf.path_string());
                if let Ok(target) = std::fs::read_link(&existing) {
                    merged_inputs
                        .symlinks
                        .insert(wf.clone(), PathFragment::create(&target.to_string_lossy()));
                }
            }
        }
        SandboxHelpers::clean_existing(
            parent,
            &merged_inputs,
            &mut inputs_to_create,
            &mut dirs_to_create,
            &self.work_dir,
            self.sandbox_contents.as_ref(),
            cancel,
        )?;
        SandboxHelpers::create_directories(&dirs_to_create, &self.work_dir, false, cancel)?;
        Self::create_inputs(&inputs_to_create, &merged_inputs, &self.work_dir, cancel)?;
        if self.use_in_memory_tracking {
            self.sandbox_contents = Some(SandboxHelpers::create_content_map(
                &self.work_dir,
                &merged_inputs,
                outputs,
            ));
        }
        Ok(())
    }

    pub fn create_inputs(
        inputs_to_create: &BTreeSet<PathFragment>,
        inputs: &SandboxInputs,
        dir: &Path,
        cancel: Option<&crate::process_wrapper::CancelFlag>,
    ) -> io::Result<()> {
        for fragment in inputs_to_create {
            if crate::process_wrapper::is_cancelled(cancel) {
                return Err(cancelled_error());
            }
            let key = dir.join(fragment.path_string());
            if let Some(par) = key.parent() {
                std::fs::create_dir_all(par)?;
            }
            if let Some(file_dest) = inputs.files.get(fragment) {
                match file_dest {
                    Some(src) => {
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(src, &key)?;
                        #[cfg(not(unix))]
                        std::fs::copy(src, &key)?;
                    }
                    None => {
                        std::fs::write(&key, b"")?;
                    }
                }
            } else if let Some(symlink_dest) = inputs.symlinks.get(fragment) {
                #[cfg(unix)]
                std::os::unix::fs::symlink(symlink_dest.path_string(), &key)?;
                #[cfg(not(unix))]
                let _ = symlink_dest;
            }
        }
        Ok(())
    }

    pub fn copy_outputs(&self, exec_root: &Path, outputs: &SandboxOutputs) -> io::Result<()> {
        SandboxHelpers::move_outputs(outputs, &self.work_dir, exec_root)
    }
}

/// `WorkerFilesHash`: hashes tool files (expanding tree artifacts and runfiles trees, applying
/// `PathMapper`) for the worker key.
pub struct WorkerFilesHash;

impl WorkerFilesHash {
    pub fn get_worker_files_with_digests(
        spawn: &Spawn,
        exec_root: &Path,
        digest_fn: fn(&[u8]) -> Vec<u8>,
    ) -> Result<BTreeMap<PathFragment, Vec<u8>>, String> {
        let mut map = BTreeMap::new();
        for tool in &spawn.tool_inputs {
            if spawn.tool_tree_inputs.contains_key(tool)
                || spawn
                    .tool_runfiles_trees
                    .iter()
                    .any(|r| &r.exec_path == tool)
            {
                continue;
            }
            let p = exec_root.join(tool.path_string());
            let md = std::fs::metadata(&p)
                .map_err(|_| format!("Missing input metadata for: '{}'", tool.path_string()))?;
            let d = if md.is_dir() {
                Vec::new()
            } else {
                let bytes = std::fs::read(&p)
                    .map_err(|_| format!("Missing input metadata for: '{}'", tool.path_string()))?;
                digest_fn(&bytes)
            };
            map.insert(spawn.path_mapper.map(tool), d);
        }
        // Tree artifacts: expand children; empty tree artifacts are dropped.
        for (parent, children) in &spawn.tool_tree_inputs {
            if children.is_empty() {
                continue;
            }
            for child_rel in children {
                let exec_path = parent.get_relative(child_rel);
                let p = exec_root.join(exec_path.path_string());
                let bytes = std::fs::read(&p).map_err(|_| {
                    format!("Missing input metadata for: '{}'", exec_path.path_string())
                })?;
                let mapped = spawn.path_mapper.map(parent).get_relative(child_rel);
                map.insert(mapped, digest_fn(&bytes));
            }
        }
        // Runfiles trees: keepRunfilesTrees = true.
        for rf in &spawn.tool_runfiles_trees {
            if rf.exec_path.is_absolute() {
                return Err(format!(
                    "IllegalStateException: runfiles root must be relative: {}",
                    rf.exec_path
                ));
            }
            for (rel_key, target) in &rf.mapping {
                let Some(target) = target else { continue };
                match target {
                    crate::RunfilesTarget::File { exec_path, .. } => {
                        let p = exec_root.join(exec_path.path_string());
                        let md = std::fs::metadata(&p).map_err(|_| {
                            format!("Missing input metadata for: '{}'", exec_path.path_string())
                        })?;
                        if md.is_dir() {
                            continue;
                        }
                        let bytes = std::fs::read(&p).map_err(|_| {
                            format!("Missing input metadata for: '{}'", exec_path.path_string())
                        })?;
                        let mapped = crate::map_for_runfiles(
                            &spawn.path_mapper,
                            &rf.exec_path,
                            &rf.exec_path.get_relative(rel_key),
                        );
                        map.insert(mapped, digest_fn(&bytes));
                    }
                    crate::RunfilesTarget::TreeArtifact {
                        exec_path,
                        children,
                    } => {
                        for child_rel in children {
                            let child_exec = exec_path.get_relative(child_rel);
                            let p = exec_root.join(child_exec.path_string());
                            let bytes = std::fs::read(&p).map_err(|_| {
                                format!(
                                    "Missing input metadata for: '{}'",
                                    child_exec.path_string()
                                )
                            })?;
                            let mapped = crate::map_for_runfiles(
                                &spawn.path_mapper,
                                &rf.exec_path,
                                &rf.exec_path.get_relative(rel_key).get_relative(child_rel),
                            );
                            map.insert(mapped, digest_fn(&bytes));
                        }
                    }
                    crate::RunfilesTarget::Fileset { .. }
                    | crate::RunfilesTarget::NestedRunfilesTree => {}
                }
            }
        }
        Ok(map)
    }

    pub fn get_combined_hash(worker_files_map: &BTreeMap<PathFragment, Vec<u8>>) -> String {
        let mut buf = Vec::new();
        for (exec_path, digest) in worker_files_map {
            let path_bytes = exec_path.path_string().as_bytes();
            buf.push(0u8);
            buf.extend_from_slice(&(path_bytes.len() as i32).to_be_bytes());
            buf.extend_from_slice(path_bytes);
            buf.extend_from_slice(&(digest.len() as i32).to_be_bytes());
            buf.extend_from_slice(digest);
        }
        zel_util::sha256::hex_digest(&buf)
    }
}

/// In-process registry of cancelled persistent-worker request IDs, matching Bazel's
/// `com.google.devtools.build.buildjar.javac.WorkerCancellationRegistry`.
#[derive(Debug, Clone, Default)]
pub struct WorkerCancellationRegistry {
    cancelled_requests: Arc<Mutex<HashSet<i32>>>,
}

impl WorkerCancellationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_request(&self, request_id: i32) {
        self.cancelled_requests.lock().unwrap().insert(request_id);
    }

    pub fn check_if_request_is_cancelled(&self, request_id: i32) -> bool {
        self.cancelled_requests
            .lock()
            .unwrap()
            .contains(&request_id)
    }

    pub fn unregister_request(&self, request_id: i32) -> bool {
        self.cancelled_requests.lock().unwrap().remove(&request_id)
    }
}

/// A running worker process (`SingleplexWorker` / the process behind a `WorkerMultiplexer`).
pub struct WorkerProcess {
    pub id: u64,
    pub key: WorkerKey,
    pub log_file: PathBuf,
    pub exec_root: PathBuf,
    pub work_dir_root: Option<PathBuf>,
    child: Mutex<Child>,
    io: Mutex<Option<Io>>,
    /// Singleplex sandboxed root (`SandboxedWorker`).
    worker_exec_root: Mutex<Option<WorkerExecRoot>>,
    /// Multiplex sandboxed startup flag (`WorkerMultiplexer.createSandboxedProcess`).
    sandbox_initialized: Mutex<bool>,
    /// Multiplex: FIFO writer channel so concurrent requests and cancellations serialize in order.
    multiplex_tx: Mutex<Option<Sender<WorkRequest>>>,
    /// Multiplex: pending request id -> responder.
    #[allow(clippy::type_complexity)]
    pending: Arc<Mutex<HashMap<i32, Sender<Result<WorkResponse, String>>>>>,
    /// Multiplex: receiver stashed when `exec_with_cancel` exits early on cancellation so
    /// `drain_cancelled_response` can await the in-flight response without sending a duplicate request.
    #[allow(clippy::type_complexity)]
    cancelled_receivers: Mutex<HashMap<i32, Receiver<Result<WorkResponse, String>>>>,
    /// Marked true when the process or its reader thread has died/been destroyed.
    dead: Arc<AtomicBool>,
    /// Number of `WorkRequest`s this process has served (`WorkerMetrics.actions_executed`).
    actions_executed: AtomicU64,
    /// Wall-clock time (ms since the epoch) the worker was registered or last acquired
    /// (`WorkerProcessMetricsCollector` last-call time, `WorkerStats.last_action_start_time_in_ms`).
    last_action_start_ms: AtomicU64,
    /// Whether `destroy` already counted this process in the pool statistics.
    destroy_counted: AtomicBool,
    /// `PENDING_KILL_DUE_TO_MEMORY_PRESSURE`: destroyed (and its key's pool shrunk) when returned.
    pending_kill: AtomicBool,
    /// The factory whose cgroup (keyed by this worker's id) holds this process, if any.
    cgroup_factory: Option<Arc<crate::cgroups::VirtualCgroupFactory>>,
}

/// Drops the cgroup of worker `id` when a start fails before the worker takes ownership.
struct CgroupCleanup {
    factory: Option<Arc<crate::cgroups::VirtualCgroupFactory>>,
    id: u64,
}

impl Drop for CgroupCleanup {
    fn drop(&mut self) {
        if let Some(f) = self.factory.take() {
            f.remove(self.id);
        }
    }
}

/// Per-start options derived from the pool (`WorkerFactory`).
#[derive(Default)]
pub struct StartOptions<'a> {
    pub use_in_memory_tracking: bool,
    pub hardening: Option<&'a HardenedSandbox>,
    pub cgroups: Option<Arc<crate::cgroups::VirtualCgroupFactory>>,
}

/// `WorkerPoolStats` counters of one worker key (`WorkerProcessMetricsCollector`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerPoolCounters {
    pub mnemonic: String,
    pub created: u64,
    pub destroyed: u64,
}

static POOL_COUNTERS: OnceLock<Mutex<HashMap<u64, WorkerPoolCounters>>> = OnceLock::new();

fn pool_counters() -> std::sync::MutexGuard<'static, HashMap<u64, WorkerPoolCounters>> {
    POOL_COUNTERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `SandboxedWorker.createProcess` (hardened): `linux-sandbox` command line for a sandboxed
/// singleplex worker whose exec root is `exec_root` and whose helper files live under `base`.
fn hardened_command(
    h: &HardenedSandbox,
    exec_root: &Path,
    base: &Path,
    cgroup: Option<&crate::cgroups::VirtualCgroup>,
    args: &[String],
) -> Result<Vec<String>, String> {
    let sandbox_tmp = SandboxHelpers::get_tmp_dir_path(exec_root);
    std::fs::create_dir_all(&sandbox_tmp).map_err(|e| e.to_string())?;
    let path_str = |p: &Path| p.to_string_lossy().into_owned();
    // `getWritableDirs`: the exec root, user-writable paths (and their symlink targets),
    // `/dev/shm`, and `/tmp` (bind-mounted to the sandbox tmp below).
    let mut writable = vec![path_str(exec_root)];
    for w in &h.writable_paths {
        writable.push(w.clone());
        if std::fs::symlink_metadata(w).is_ok_and(|m| m.file_type().is_symlink()) {
            if let Ok(r) = std::fs::canonicalize(w) {
                writable.push(path_str(&r));
            }
        }
    }
    if let Ok(shm) = std::fs::canonicalize("/dev/shm") {
        writable.push(path_str(&shm));
    }
    writable.push("/tmp".to_string());
    // `getBindMounts`: (target, source) pairs.
    let mut mounts: Vec<(String, String)> = vec![("/tmp".to_string(), path_str(&sandbox_tmp))];
    for (source, target) in &h.additional_mounts {
        mounts.push((target.clone(), source.clone()));
    }
    if !h.inaccessible_paths.is_empty() {
        let file = crate::linux::inaccessible_helper_file(base).map_err(|e| e.to_string())?;
        let dir = crate::linux::inaccessible_helper_dir(base).map_err(|e| e.to_string())?;
        for p in &h.inaccessible_paths {
            // Follows symlinks: bind-mount validation sees the target's type.
            let is_dir = std::fs::metadata(p).is_ok_and(|m| m.is_dir());
            mounts.push((p.clone(), path_str(if is_dir { &dir } else { &file })));
        }
    }
    crate::linux::validate_bind_mounts(&mounts)?;
    let mut b = crate::linux::LinuxSandboxCommandLineBuilder::new(&h.sandbox_binary);
    b.writable_files_and_directories = writable;
    b.tmpfs_directories = h.tmpfs_paths.clone();
    b.persistent_process = true;
    b.bind_mounts = mounts;
    b.use_fake_hostname = h.fake_hostname;
    b.use_fake_username = h.fake_username;
    b.create_network_namespace = crate::linux::NetworkNamespace::Netns;
    if let Some(c) = cgroup {
        b.cgroups_dirs = c.paths().iter().map(|p| path_str(p)).collect();
    }
    b.build_for_command(args)
}

/// `WorkerModule.buildStarting`: the cgroup factory for workers (Linux only). With hardening the
/// sandbox limits apply; `--experimental_worker_use_cgroups_on_linux` forces a cgroup per worker.
fn worker_cgroup_factory(
    opts: &WorkerOptions,
) -> Option<Arc<crate::cgroups::VirtualCgroupFactory>> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let limits = opts
        .hardening
        .as_ref()
        .map(|h| h.limits.clone())
        .unwrap_or_default();
    if limits.is_empty() && !opts.use_cgroups_on_linux {
        return None;
    }
    Some(Arc::new(crate::cgroups::VirtualCgroupFactory::new(
        "worker_",
        crate::cgroups::instance(),
        limits,
        opts.use_cgroups_on_linux,
    )))
}

/// Memory sample of one live worker process (`WorkerProcessMetrics`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerMemory {
    pub worker_id: u64,
    pub pid: u32,
    pub mnemonic: String,
    pub used_kb: u64,
}

/// `WorkerLifecycleManager.getCandidates`: workers with the most memory first, until the rest fit
/// under `limit_kb`.
pub fn eviction_candidates(
    mut metrics: Vec<WorkerMemory>,
    limit_kb: u64,
    used_kb: u64,
) -> Vec<WorkerMemory> {
    metrics.sort_by(|a, b| {
        b.used_kb
            .cmp(&a.used_kb)
            .then(a.worker_id.cmp(&b.worker_id))
    });
    let mut freed = 0;
    let mut out = Vec::new();
    for m in metrics {
        freed += m.used_kb;
        out.push(m);
        if used_kb.saturating_sub(freed) <= limit_kb {
            break;
        }
    }
    out
}

/// Deletes `*.log` files directly under `workers_dir` (logs of workers from earlier servers).
pub fn delete_stale_worker_logs(workers_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(workers_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_file = entry.file_type().is_ok_and(|t| t.is_file());
        if is_file && path.extension().is_some_and(|e| e == "log") {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Hash identifying a worker key (distinguishes pools with the same mnemonic).
pub fn worker_key_hash(key: &WorkerKey) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    h.finish()
}

/// Cumulative created/destroyed worker counts by key hash since the server started.
pub fn worker_pool_counters() -> HashMap<u64, WorkerPoolCounters> {
    pool_counters().clone()
}

impl WorkerProcess {
    /// Starts the worker (stderr goes to `worker-<id>-<mnemonic>.log`, like Bazel).
    pub fn start(
        key: &WorkerKey,
        workers_dir: &Path,
        workspace_dir_name: &str,
    ) -> std::io::Result<Arc<WorkerProcess>> {
        Self::start_with(
            key,
            workers_dir,
            workspace_dir_name,
            StartOptions::default(),
        )
    }

    pub fn start_with(
        key: &WorkerKey,
        workers_dir: &Path,
        workspace_dir_name: &str,
        start: StartOptions<'_>,
    ) -> std::io::Result<Arc<WorkerProcess>> {
        let use_in_memory_tracking = start.use_in_memory_tracking;
        let id = WORKER_IDS.fetch_add(1, Ordering::SeqCst);
        std::fs::create_dir_all(workers_dir)?;
        let log_file = workers_dir.join(format!("worker-{id}-{}.log", key.mnemonic));
        let (exec_root, work_dir_root) = if key.sandboxed {
            let base = workers_dir.join(format!("worker-{id}-{}", key.mnemonic));
            let p = base.join("execroot").join(workspace_dir_name);
            std::fs::create_dir_all(&p)?;
            // Pre-stage tool files in the sandboxed root before spawning the worker binary so a
            // relative tool argv[0] or tool runfile exists at process startup.
            let real_er = key.exec_root.as_path();
            for wf in key.worker_files_with_digests.keys() {
                let src = real_er.join(wf.path_string());
                let dst = p.join(wf.path_string());
                if std::fs::symlink_metadata(&src).is_ok()
                    && std::fs::symlink_metadata(&dst).is_err()
                {
                    if let Some(par) = dst.parent() {
                        std::fs::create_dir_all(par)?;
                    }
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(&src, &dst)?;
                    #[cfg(not(unix))]
                    let _ = std::fs::copy(&src, &dst);
                }
            }
            (p, Some(base))
        } else {
            (key.exec_root.clone(), None)
        };
        let log = std::fs::File::create(&log_file)?;
        let mut args = key.args.clone();
        // The rebased argv[0], kept as a `PathBuf` so a non-UTF-8 exec root is launched byte-exactly
        // (`args` is `String`-typed and only carries a lossy copy of it).
        let mut rebased_arg0: Option<PathBuf> = None;
        if let Some(arg0) = args.first_mut() {
            let p = Path::new(arg0.as_str());
            if !p.is_absolute() && p.parent().is_some_and(|par| !par.as_os_str().is_empty()) {
                let joined = exec_root.join(p);
                *arg0 = joined.to_string_lossy().into_owned();
                rebased_arg0 = Some(joined);
            }
        }
        // `VirtualCgroupFactory.create(workerId)`: one cgroup per worker, only if something is
        // limited or `--experimental_worker_use_cgroups_on_linux` asks for accounting.
        let cgroup = start
            .cgroups
            .as_ref()
            .and_then(|f| f.create(id, &BTreeMap::new()).ok())
            .filter(|c| c.exists());
        // Removes the registered cgroup if this start fails before a `WorkerProcess` owns it
        // (`remove` is a no-op for a null cgroup, which is never registered).
        let mut cgroup_cleanup = CgroupCleanup {
            factory: start.cgroups.clone(),
            id,
        };
        let cgroup_factory = start.cgroups.clone();
        if let (true, Some(h)) = (key.sandboxed && !key.multiplex, start.hardening) {
            // `SandboxedWorker.createProcess`: wrap the worker in linux-sandbox.
            let base = work_dir_root.clone().unwrap_or_else(|| exec_root.clone());
            args = hardened_command(h, &exec_root, &base, cgroup.as_deref(), &args)
                .map_err(std::io::Error::other)?;
            rebased_arg0 = None;
        }
        #[cfg(windows)]
        let prog = crate::process_wrapper::normalize_windows_argv0(&args[0]);
        #[cfg(not(windows))]
        let prog: std::ffi::OsString = rebased_arg0
            .map(PathBuf::into_os_string)
            .unwrap_or_else(|| args[0].clone().into());
        #[cfg(windows)]
        let _ = &rebased_arg0;
        let mut cmd = Command::new(&prog);
        cmd.args(&args[1..])
            .current_dir(&exec_root)
            .env_clear()
            .envs(&key.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = {
            let mut attempt = 0u32;
            loop {
                match cmd.spawn() {
                    Ok(c) => break c,
                    Err(e) if e.raw_os_error() == Some(26) && attempt < 10 => {
                        attempt += 1;
                        std::thread::sleep(std::time::Duration::from_millis(5 * attempt as u64));
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        if let Some(c) = &cgroup {
            // linux-sandbox moves its own children into the cgroup; the wrapper (or the worker
            // itself, when unhardened) is moved here.
            let _ = c.add_process(child.id() as i64);
        }
        let io = Io {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
        };
        let worker_exec_root = if key.sandboxed && !key.multiplex {
            let tmp_dir = SandboxHelpers::get_tmp_dir_path(&exec_root);
            let _ = std::fs::create_dir_all(&tmp_dir);
            Some(WorkerExecRoot::new(
                exec_root.clone(),
                vec![PathFragment::create(&tmp_dir.to_string_lossy())],
                use_in_memory_tracking,
            ))
        } else {
            None
        };
        let w = Arc::new(WorkerProcess {
            id,
            key: key.clone(),
            log_file,
            exec_root,
            work_dir_root,
            child: Mutex::new(child),
            io: Mutex::new(Some(io)),
            worker_exec_root: Mutex::new(worker_exec_root),
            sandbox_initialized: Mutex::new(false),
            multiplex_tx: Mutex::new(None),
            pending: Arc::new(Mutex::new(HashMap::new())),
            cancelled_receivers: Mutex::new(HashMap::new()),
            dead: Arc::new(AtomicBool::new(false)),
            actions_executed: AtomicU64::new(0),
            pending_kill: AtomicBool::new(false),
            cgroup_factory,
            last_action_start_ms: AtomicU64::new(now_epoch_ms()),
            destroy_counted: AtomicBool::new(false),
        });
        // The worker now owns the cgroup; `destroy` removes it.
        cgroup_cleanup.factory = None;
        live_worker_set().lock().unwrap().push(Arc::downgrade(&w));
        if key.multiplex {
            // Dedicated FIFO writer thread + reader thread (`WorkerMultiplexer`).
            let io = w.io.lock().unwrap().take().unwrap();
            let Io {
                mut stdin,
                mut stdout,
            } = io;
            *w.io.lock().unwrap() = None;
            let (req_tx, req_rx) = channel::<WorkRequest>();
            *w.multiplex_tx.lock().unwrap() = Some(req_tx);
            let proto = key.protocol;
            let dead_writer = w.dead.clone();
            std::thread::spawn(move || {
                while let Ok(req) = req_rx.recv() {
                    if dead_writer.load(Ordering::SeqCst) {
                        break;
                    }
                    if write_request(&mut stdin, &req, proto).is_err() {
                        dead_writer.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            });
            let w_weak = Arc::downgrade(&w);
            let pending = w.pending.clone();
            let dead = w.dead.clone();
            std::thread::spawn(move || loop {
                let msg = match read_response(&mut stdout, proto) {
                    Ok(Some(m)) => m,
                    Ok(None) => {
                        dead.store(true, Ordering::SeqCst);
                        if let Some(w_arc) = w_weak.upgrade() {
                            *w_arc.multiplex_tx.lock().unwrap() = None;
                            let mut c = w_arc.child.lock().unwrap();
                            crate::process_wrapper::signal_process_group(
                                c.id(),
                                crate::process_wrapper::SIGKILL,
                            );
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                        let mut p = pending.lock().unwrap();
                        for (_, tx) in p.drain() {
                            let _ =
                                tx.send(Err("Worker process terminated unexpectedly".to_string()));
                        }
                        return;
                    }
                    Err(e) => {
                        dead.store(true, Ordering::SeqCst);
                        if let Some(w_arc) = w_weak.upgrade() {
                            *w_arc.multiplex_tx.lock().unwrap() = None;
                            let mut c = w_arc.child.lock().unwrap();
                            crate::process_wrapper::signal_process_group(
                                c.id(),
                                crate::process_wrapper::SIGKILL,
                            );
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                        let err_msg =
                            format!("worker process returned an unparseable WorkResponse: {e}");
                        let mut p = pending.lock().unwrap();
                        for (_, tx) in p.drain() {
                            let _ = tx.send(Err(err_msg.clone()));
                        }
                        return;
                    }
                };
                if let Some(tx) = pending.lock().unwrap().remove(&msg.request_id) {
                    let _ = tx.send(Ok(msg));
                }
            });
        }
        {
            let mut c = pool_counters();
            let e = c.entry(worker_key_hash(&w.key)).or_default();
            e.mnemonic = w.key.mnemonic.clone();
            e.created += 1;
        }
        Ok(w)
    }

    pub fn pid(&self) -> u32 {
        self.child.lock().unwrap().id()
    }

    pub fn is_alive(&self) -> bool {
        let alive = !self.dead.load(Ordering::SeqCst)
            && matches!(self.child.lock().unwrap().try_wait(), Ok(None));
        if !alive {
            // A worker that exited on its own is dropped without `destroy`.
            self.count_destroyed();
        }
        alive
    }

    /// Ensures a sandboxed multiplex worker initializes `work_dir` once with only `worker_files`
    /// (`WorkerMultiplexer.createSandboxedProcess`).
    pub fn ensure_sandboxed_multiplex_root(
        &self,
        worker_files: &BTreeSet<PathFragment>,
        inputs: &SandboxInputs,
    ) -> io::Result<()> {
        let mut init = self.sandbox_initialized.lock().unwrap();
        if *init {
            return Ok(());
        }
        std::fs::create_dir_all(&self.exec_root)?;
        delete_trees_below(&self.exec_root)?;
        let mut inputs_to_create = BTreeSet::new();
        let mut dirs_to_create = BTreeSet::new();
        let empty_outs = SandboxOutputs::default();
        SandboxHelpers::populate_inputs_and_dirs_to_create(
            &BTreeSet::new(),
            &mut inputs_to_create,
            &mut dirs_to_create,
            worker_files.iter(),
            &empty_outs,
        );
        let parent = self.exec_root.parent().unwrap_or(&self.exec_root);
        SandboxHelpers::clean_existing(
            parent,
            inputs,
            &mut inputs_to_create,
            &mut dirs_to_create,
            &self.exec_root,
            None,
            None,
        )?;
        SandboxHelpers::create_directories(&dirs_to_create, &self.exec_root, false, None)?;
        let limited = inputs.limited_copy(worker_files);
        WorkerExecRoot::create_inputs(&inputs_to_create, &limited, &self.exec_root, None)?;
        *init = true;
        Ok(())
    }

    /// Sends `request` and waits for the matching response.
    pub fn exec(&self, request: &WorkRequest) -> Result<WorkResponse, String> {
        self.exec_with_cancel(request, None)
    }

    /// Sends `request` and waits for the matching response, honoring cancellation.
    pub fn exec_with_cancel(
        &self,
        request: &WorkRequest,
        cancel: Option<&crate::process_wrapper::CancelFlag>,
    ) -> Result<WorkResponse, String> {
        self.actions_executed.fetch_add(1, Ordering::Relaxed);
        if self.key.multiplex {
            if !self.is_alive() {
                return Err(format!("Worker process for {} has died", self.key.mnemonic));
            }
            let (tx, rx) = channel();
            self.pending.lock().unwrap().insert(request.request_id, tx);
            let req_tx = self
                .multiplex_tx
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| "worker stdin closed".to_string())?;
            if let Err(e) = req_tx.send(request.clone()) {
                self.pending.lock().unwrap().remove(&request.request_id);
                return Err(format!("could not send request: {e}"));
            }
            loop {
                if crate::process_wrapper::is_cancelled(cancel) {
                    self.cancelled_receivers
                        .lock()
                        .unwrap()
                        .insert(request.request_id, rx);
                    return Err("cancelled".to_string());
                }
                match rx.recv_timeout(Duration::from_millis(10)) {
                    Ok(res) => return res,
                    Err(RecvTimeoutError::Timeout) => {
                        if !self.is_alive() {
                            self.pending.lock().unwrap().remove(&request.request_id);
                            return Err(format!(
                                "Worker process for {} has died",
                                self.key.mnemonic
                            ));
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err(format!("Worker process for {} has died", self.key.mnemonic));
                    }
                }
            }
        }
        let mut guard = self.io.lock().unwrap();
        let io = guard.as_mut().ok_or("worker not running")?;
        write_request(&mut io.stdin, request, self.key.protocol)
            .map_err(|e| format!("could not send request: {e}"))?;
        // SingleplexWorker.getResponse: poll every 10ms while stdout has no bytes; fail if child dies.
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            loop {
                if crate::process_wrapper::is_cancelled(cancel) {
                    return Err("cancelled".to_string());
                }
                if !io.stdout.buffer().is_empty() {
                    break;
                }
                let fd = io.stdout.get_ref().as_raw_fd();
                // Blocks until output (or EOF/hangup) arrives, at most 10 ms (Bazel's poll
                // interval), so a response is seen at once instead of after the next sleep.
                if poll_fd_wait(fd, 10).unwrap_or(true) {
                    break;
                }
                if !self.is_alive() {
                    return Err(format!(
                        "Worker process for {} died while waiting for response",
                        self.key.mnemonic
                    ));
                }
            }
        }
        match read_response(&mut io.stdout, self.key.protocol) {
            Ok(Some(r)) => Ok(r),
            Ok(None) => Err(format!(
                "Worker process for {} died while waiting for response",
                self.key.mnemonic
            )),
            Err(e) => Err(format!(
                "worker process returned an unparseable WorkResponse: {e}"
            )),
        }
    }

    /// Sends a cancel request (`WorkRequest { request_id, cancel: true }`).
    pub fn send_cancel(&self, request_id: i32) {
        if !self.key.cancellable {
            return;
        }
        let req = WorkRequest {
            request_id,
            cancel: true,
            ..Default::default()
        };
        if self.key.multiplex {
            if let Some(tx) = self.multiplex_tx.lock().unwrap().clone() {
                let _ = tx.send(req);
            }
        } else if let Some(io) = self.io.lock().unwrap().as_mut() {
            let _ = write_request(&mut io.stdin, &req, self.key.protocol);
        }
    }

    /// Removes any pending multiplex responder/receiver for an abandoned request that will not be
    /// drained (e.g. when the worker is about to be destroyed).
    pub fn abandon_cancelled_request(&self, request_id: i32) {
        self.pending.lock().unwrap().remove(&request_id);
        self.cancelled_receivers.lock().unwrap().remove(&request_id);
    }

    /// Waits for the worker to finish replying to an already-dispatched cancelled request without
    /// sending a duplicate `WorkRequest`.
    pub fn drain_cancelled_response(&self, request_id: i32) -> Result<WorkResponse, String> {
        if self.key.multiplex {
            let Some(rx) = self.cancelled_receivers.lock().unwrap().remove(&request_id) else {
                return Err("missing cancelled request receiver".to_string());
            };
            loop {
                match rx.recv_timeout(Duration::from_millis(10)) {
                    Ok(res) => return res,
                    Err(RecvTimeoutError::Timeout) => {
                        if !self.is_alive() {
                            self.pending.lock().unwrap().remove(&request_id);
                            return Err(format!(
                                "Worker process for {} has died",
                                self.key.mnemonic
                            ));
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err(format!("Worker process for {} has died", self.key.mnemonic));
                    }
                }
            }
        }
        let mut guard = self.io.lock().unwrap();
        let io = guard.as_mut().ok_or("worker not running")?;
        match read_response(&mut io.stdout, self.key.protocol) {
            Ok(Some(r)) => Ok(r),
            Ok(None) => Err(format!(
                "Worker process for {} died while draining cancelled response",
                self.key.mnemonic
            )),
            Err(e) => Err(format!(
                "worker process returned an unparseable WorkResponse: {e}"
            )),
        }
    }

    /// Counts this worker as destroyed once, however it went away.
    fn count_destroyed(&self) {
        if !self.destroy_counted.swap(true, Ordering::SeqCst) {
            let mut c = pool_counters();
            let e = c.entry(worker_key_hash(&self.key)).or_default();
            e.mnemonic = self.key.mnemonic.clone();
            e.destroyed += 1;
        }
    }

    pub fn destroy(&self) {
        self.count_destroyed();
        self.dead.store(true, Ordering::SeqCst);
        *self.multiplex_tx.lock().unwrap() = None;
        *self.io.lock().unwrap() = None;
        {
            let mut c = self.child.lock().unwrap();
            crate::process_wrapper::signal_process_group(c.id(), crate::process_wrapper::SIGTERM);
            let deadline = std::time::Instant::now() + Duration::from_millis(50);
            let mut exited = false;
            while std::time::Instant::now() < deadline {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    exited = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if !exited {
                crate::process_wrapper::signal_process_group(
                    c.id(),
                    crate::process_wrapper::SIGKILL,
                );
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        let mut p = self.pending.lock().unwrap();
        for (_, tx) in p.drain() {
            let _ = tx.send(Err("worker destroyed".to_string()));
        }
        if let Some(f) = &self.cgroup_factory {
            // Cgroups must not linger: Linux limits the number of memory controllers.
            f.remove(self.id);
        }
        if self.key.sandboxed {
            if let Some(root) = &self.work_dir_root {
                let _ = delete_tree(root);
            }
            let tmp = SandboxHelpers::get_tmp_dir_path(&self.exec_root);
            let _ = delete_tree(&tmp);
        }
    }

    /// Contents of the worker log (stderr of the worker process).
    pub fn log_contents(&self) -> String {
        match std::fs::read(&self.log_file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(),
        }
    }

    /// Formats the Bazel `ErrorMessage` log block, truncating to the last `max_chars` characters
    /// with `"[... truncated ...]\n"` and reporting read errors instead of dropping them.
    pub fn format_log_section(&self, max_chars: usize) -> String {
        let body = match std::fs::read(&self.log_file) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if text.is_empty() {
                    return String::new();
                }
                let chars: Vec<char> = text.chars().collect();
                if chars.len() > max_chars {
                    let tail: String = chars[chars.len() - max_chars..].iter().collect();
                    format!("[... truncated ...]\n{tail}")
                } else {
                    text
                }
            }
            Err(e) => format!("ERROR: IOException while trying to read log file:\n{e}\n"),
        };
        let sep = if body.ends_with('\n') { "" } else { "\n" };
        format!(
            "---8<---8<--- Start of log, file at {} ---8<---8<---\n{body}{sep}---8<---8<--- End of log ---8<---8<---\n",
            self.log_file.display()
        )
    }
}

fn write_request(w: &mut dyn Write, r: &WorkRequest, proto: ProtocolFormat) -> std::io::Result<()> {
    match proto {
        ProtocolFormat::Proto => write_delimited(w, &r.encode_to_vec()),
        ProtocolFormat::Json => {
            w.write_all(work_request_to_json(r).as_bytes())?;
            w.write_all(b"\n")?;
            w.flush()
        }
    }
}

fn read_response(
    r: &mut BufReader<ChildStdout>,
    proto: ProtocolFormat,
) -> std::io::Result<Option<WorkResponse>> {
    let mut rec = RecordingReader::new(r);
    let res = match proto {
        ProtocolFormat::Proto => match read_delimited(&mut rec)? {
            None => Ok(None),
            Some(b) => WorkResponse::decode(&b)
                .map(Some)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())),
        },
        ProtocolFormat::Json => match read_json_object(&mut rec)? {
            None => Ok(None),
            Some(s) => work_response_from_json(&s)
                .map(Some)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        },
    };
    match res {
        Err(e) => {
            let dump = rec.formatted_data();
            if dump.is_empty() {
                Err(e)
            } else {
                Err(std::io::Error::new(
                    e.kind(),
                    format!("{e}\nRaw response prefix:\n{dump}"),
                ))
            }
        }
        ok => ok,
    }
}

// ---------------------------------------------------------------------------------------------
// Worker pool
// ---------------------------------------------------------------------------------------------

/// One live persistent worker (`WorkerMetrics` without the memory stats Zel does not sample).
#[derive(Debug, Clone)]
pub struct WorkerMetricsRow {
    pub pid: u32,
    pub mnemonic: String,
    pub key_hash: u64,
    pub worker_id: u64,
    /// Sorted worker ids of the process: one per `WorkerProxy` for a multiplex worker, else just
    /// `worker_id` (`WorkerMetrics.worker_ids`).
    pub worker_ids: Vec<u64>,
    pub actions_executed: u64,
    /// Start of the latest action in ms since the epoch, if the worker ran any.
    pub last_action_start_ms: Option<u64>,
    pub sandboxed: bool,
    pub multiplex: bool,
}

struct KeyPool {
    idle: Vec<Arc<WorkerProcess>>,
    /// Currently borrowed worker handles (so `shutdown()` destroys active as well as idle workers).
    borrowed: Vec<Arc<WorkerProcess>>,
    /// Number of currently borrowed workers/proxies (`SimpleWorkerPool.acquired`; idle workers are NOT counted).
    acquired: usize,
    /// Pool shrink count from memory pressure / failed return validation (`SimpleWorkerPool.shrunk`).
    shrunk: usize,
    /// Multiplex: the single shared process.
    shared: Option<Arc<WorkerProcess>>,
    /// Multiplex: ids of every `WorkerProxy` created for `shared` (all proxies share one process).
    proxy_ids: Vec<u64>,
    /// Multiplex: proxies of `shared` not currently borrowed.
    proxy_free: Vec<u64>,
    /// FIFO borrowing (`GenericKeyedObjectPool` fairness): the next ticket to hand out, and the
    /// ticket whose holder may try to borrow.
    next_ticket: u64,
    serving: u64,
    /// Identifies this `KeyPool` instance, so waiters notice when `shutdown` replaced it.
    epoch: u64,
}

fn format_worker_files_diff(old_key: &WorkerKey, new_key: &WorkerKey) -> String {
    let all_paths: BTreeSet<&PathFragment> = old_key
        .worker_files_with_digests
        .keys()
        .chain(new_key.worker_files_with_digests.keys())
        .collect();
    let mut lines = String::new();
    for path in all_paths {
        let old_d = old_key.worker_files_with_digests.get(path);
        let new_d = new_key.worker_files_with_digests.get(path);
        if old_d != new_d {
            let old_s = old_d
                .map(|b| zel_util::to_hex(b))
                .unwrap_or_else(|| "<none>".to_string());
            let new_s = new_d
                .map(|b| zel_util::to_hex(b))
                .unwrap_or_else(|| "<none>".to_string());
            let _ = write!(lines, "\n  {path}: {old_s} -> {new_s}");
        }
    }
    if lines.is_empty() {
        format!(
            "\n  hash: {} -> {}",
            old_key.worker_files_hash, new_key.worker_files_hash
        )
    } else {
        lines
    }
}

/// `WorkerPoolImpl`: per-key pools bounded by `--worker_max_instances`.
pub struct WorkerPool {
    opts: RwLock<WorkerOptions>,
    workers_dir: PathBuf,
    workspace_dir_name: String,
    state: Mutex<HashMap<WorkerKey, KeyPool>>,
    cv: Condvar,
    pub started: AtomicU64,
    /// Set by `shutdown` to stop the lifecycle manager thread.
    stopped: Arc<(Mutex<bool>, Condvar)>,
    /// Warnings from the lifecycle manager, reported by the next command.
    warnings: Mutex<Vec<String>>,
    /// Bumped by `reset`; a memory poll that sampled workers before a reset must not postpone
    /// evictions into the next command.
    generation: AtomicU64,
    /// Source of `KeyPool::epoch`.
    key_epochs: AtomicU64,
    /// `VirtualCgroupFactory("worker_", ...)`: Linux only, `None` when cgroups are not in use.
    cgroups: Option<Arc<crate::cgroups::VirtualCgroupFactory>>,
}

pub struct Borrowed {
    pub worker: Arc<WorkerProcess>,
    /// Multiplex: the proxy handed out for this borrow (`WorkerProxy.getWorkerId`); otherwise the
    /// worker's own id.
    pub proxy_id: u64,
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Borrowed {
    /// Hands out `worker`, recording the acquisition as its latest action start. `fetch_max`
    /// keeps concurrent multiplex acquisitions from moving the time backwards.
    fn acquire(worker: Arc<WorkerProcess>, proxy_id: u64) -> Self {
        worker
            .last_action_start_ms
            .fetch_max(now_epoch_ms(), Ordering::Relaxed);
        Borrowed { worker, proxy_id }
    }
}

impl KeyPool {
    /// Replaces the shared multiplex process, dropping the proxies of the old one.
    fn set_shared(&mut self, shared: Option<Arc<WorkerProcess>>) {
        self.shared = shared;
        self.proxy_ids.clear();
        self.proxy_free.clear();
    }

    /// Hands out an idle proxy of the shared process or creates one (`WorkerFactory.create`).
    fn take_proxy(&mut self) -> u64 {
        if let Some(id) = self.proxy_free.pop() {
            return id;
        }
        let id = match (&self.shared, self.proxy_ids.is_empty()) {
            (Some(w), true) => w.id,
            _ => WORKER_IDS.fetch_add(1, Ordering::SeqCst),
        };
        self.proxy_ids.push(id);
        id
    }
}

impl WorkerPool {
    pub fn new(opts: WorkerOptions, workers_dir: &Path, workspace_dir_name: &str) -> Self {
        let opts_for_cgroups = opts.clone();
        Self {
            opts: RwLock::new(opts),
            workers_dir: workers_dir.to_path_buf(),
            workspace_dir_name: workspace_dir_name.to_string(),
            state: Mutex::new(HashMap::new()),
            cv: Condvar::new(),
            started: AtomicU64::new(0),
            stopped: Arc::new((Mutex::new(false), Condvar::new())),
            warnings: Mutex::new(Vec::new()),
            generation: AtomicU64::new(0),
            key_epochs: AtomicU64::new(0),
            cgroups: worker_cgroup_factory(&opts_for_cgroups),
        }
    }

    /// A snapshot of the pool's current options.
    pub fn options(&self) -> WorkerOptions {
        self.opts
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Replaces the options of a pool that is being kept across commands. Only options outside
    /// `WorkerOptions::pool_signature` may differ (`WorkerPool` recycles on `WorkerPoolConfig` /
    /// `WorkerFactory` equality, not on every worker flag).
    pub fn set_options(&self, opts: WorkerOptions) {
        *self
            .opts
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = opts;
    }

    fn limit(&self, key: &WorkerKey) -> usize {
        let opts = self.options();
        let n = if key.multiplex {
            opts.max_multiplex_instances_for(&key.mnemonic)
        } else {
            opts.max_instances_for(&key.mnemonic)
        };
        n.max(1)
    }

    /// Blocks until a worker for `key` is available (starting one if under the limit).
    pub fn borrow(&self, key: &WorkerKey) -> std::io::Result<Borrowed> {
        let opts = self.options();
        let base_limit = self.limit(key);
        let mut st = self.state.lock().unwrap();
        // (epoch, ticket) of this borrower in the key's FIFO queue.
        let mut place: Option<(u64, u64)> = None;
        loop {
            let kp = st.entry(key.clone()).or_insert_with(|| KeyPool {
                idle: Vec::new(),
                borrowed: Vec::new(),
                acquired: 0,
                shrunk: 0,
                shared: None,
                proxy_ids: Vec::new(),
                proxy_free: Vec::new(),
                next_ticket: 0,
                serving: 0,
                epoch: self.key_epochs.fetch_add(1, Ordering::SeqCst),
            });
            if place.is_none_or(|(epoch, _)| epoch != kp.epoch) {
                place = Some((kp.epoch, kp.next_ticket));
                kp.next_ticket += 1;
            }
            let ticket = place.map_or(0, |(_, t)| t);
            if ticket != kp.serving {
                st = self.cv.wait(st).unwrap();
                continue;
            }
            let limit = base_limit.saturating_sub(kp.shrunk).max(1);
            if key.multiplex {
                if kp.acquired < limit {
                    // Head of the FIFO queue: hand the turn on, this borrower returns below.
                    kp.serving += 1;
                    self.cv.notify_all();
                    kp.acquired += 1;
                    if let Some(w) = kp.shared.clone() {
                        if w.is_alive() {
                            if w.key.worker_files_hash == key.worker_files_hash {
                                kp.borrowed.push(w.clone());
                                let proxy = kp.take_proxy();
                                return Ok(Borrowed::acquire(w, proxy));
                            }
                            let diff = format_worker_files_diff(&w.key, key);
                            eprintln!(
                                "WARNING: {} multiplex-worker (id {}) can no longer be used, because its files have changed on disk:{diff}",
                                w.key.mnemonic, w.id
                            );
                            w.destroy();
                            kp.set_shared(None);
                        } else {
                            kp.set_shared(None);
                        }
                    }
                    // Started under the pool lock so concurrent borrowers share one process.
                    return match WorkerProcess::start_with(
                        key,
                        &self.workers_dir,
                        &self.workspace_dir_name,
                        self.start_options(key, &opts),
                    ) {
                        Ok(w) => {
                            self.started.fetch_add(1, Ordering::SeqCst);
                            kp.set_shared(Some(w.clone()));
                            kp.borrowed.push(w.clone());
                            let proxy = kp.take_proxy();
                            Ok(Borrowed::acquire(w, proxy))
                        }
                        Err(e) => {
                            kp.acquired = kp.acquired.saturating_sub(1);
                            self.cv.notify_all();
                            Err(e)
                        }
                    };
                }
            } else if kp.acquired < limit {
                kp.serving += 1;
                self.cv.notify_all();
                while let Some(w) = kp.idle.pop() {
                    if w.is_alive() {
                        if w.key.worker_files_hash == key.worker_files_hash {
                            kp.acquired += 1;
                            kp.borrowed.push(w.clone());
                            let id = w.id;
                            return Ok(Borrowed::acquire(w, id));
                        }
                        let diff = format_worker_files_diff(&w.key, key);
                        eprintln!(
                            "WARNING: {} worker (id {}) can no longer be used, because its files have changed on disk:{diff}",
                            w.key.mnemonic, w.id
                        );
                        w.destroy();
                    }
                }
                kp.acquired += 1;
                let start_opts = self.start_options(key, &opts);
                drop(st);
                return match WorkerProcess::start_with(
                    key,
                    &self.workers_dir,
                    &self.workspace_dir_name,
                    start_opts,
                ) {
                    Ok(w) => {
                        self.started.fetch_add(1, Ordering::SeqCst);
                        let mut st2 = self.state.lock().unwrap();
                        if let Some(kp2) = st2.get_mut(key) {
                            kp2.borrowed.push(w.clone());
                        }
                        let id = w.id;
                        Ok(Borrowed::acquire(w, id))
                    }
                    Err(e) => {
                        let mut st2 = self.state.lock().unwrap();
                        if let Some(kp2) = st2.get_mut(key) {
                            kp2.acquired = kp2.acquired.saturating_sub(1);
                        }
                        self.cv.notify_all();
                        Err(e)
                    }
                };
            }
            st = self.cv.wait(st).unwrap();
        }
    }

    pub fn release(&self, b: Borrowed) {
        let mut st = self.state.lock().unwrap();
        if let Some(kp) = st.get_mut(&b.worker.key) {
            if let Some(pos) = kp.borrowed.iter().position(|w| w.id == b.worker.id) {
                kp.borrowed.swap_remove(pos);
            }
            kp.acquired = kp.acquired.saturating_sub(1);
            if b.worker.pending_kill.load(Ordering::SeqCst) {
                // Postponed memory-pressure eviction: kill on return and shrink the key's pool.
                kp.shrunk = kp.shrunk.saturating_add(1);
                b.worker.destroy();
            } else if b.worker.key.multiplex {
                if kp.shared.as_ref().is_some_and(|s| s.id == b.worker.id) {
                    kp.proxy_free.push(b.proxy_id);
                }
            } else if !b.worker.key.multiplex {
                if b.worker.is_alive() {
                    kp.idle.push(b.worker);
                } else {
                    b.worker.destroy();
                }
            }
        }
        self.cv.notify_all();
    }

    /// `invalidateObject`: destroys a worker that failed.
    pub fn invalidate(&self, b: Borrowed) {
        self.invalidate_with_shrink(b, false);
    }

    pub fn invalidate_with_shrink(&self, b: Borrowed, should_shrink: bool) {
        let key = b.worker.key.clone();
        let wid = b.worker.id;
        b.worker.destroy();
        let mut st = self.state.lock().unwrap();
        if let Some(kp) = st.get_mut(&key) {
            if let Some(pos) = kp.borrowed.iter().position(|w| w.id == wid) {
                kp.borrowed.swap_remove(pos);
            }
            kp.acquired = kp.acquired.saturating_sub(1);
            if should_shrink || b.worker.pending_kill.load(Ordering::SeqCst) {
                kp.shrunk = kp.shrunk.saturating_add(1);
            }
            if key.multiplex && kp.shared.as_ref().is_some_and(|s| s.id == wid) {
                kp.set_shared(None);
            }
        }
        self.cv.notify_all();
    }

    /// Clears pool shrink counters (`WorkerPoolImpl.reset`).
    pub fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        self.generation.fetch_add(1, Ordering::SeqCst);
        for kp in st.values_mut() {
            kp.shrunk = 0;
            // A pending memory-pressure kill belongs to the command that marked it; a late
            // return must not shrink the next command's pool.
            for w in kp.idle.iter().chain(&kp.borrowed).chain(&kp.shared) {
                w.pending_kill.store(false, Ordering::SeqCst);
            }
        }
        self.cv.notify_all();
    }

    /// Number of live worker processes (for tests and `--worker_verbose`).
    pub fn live_workers(&self) -> usize {
        let st = self.state.lock().unwrap();
        let mut ids = BTreeSet::new();
        for kp in st.values() {
            for w in kp
                .idle
                .iter()
                .chain(kp.borrowed.iter())
                .chain(kp.shared.iter())
            {
                if w.is_alive() {
                    ids.insert(w.id);
                }
            }
        }
        ids.len()
    }

    /// Live worker processes as `WorkerMetrics` rows (`WorkerProcessMetricsCollector.getLiveWorkerMetrics`).
    pub fn live_worker_metrics(&self) -> Vec<WorkerMetricsRow> {
        let st = self.state.lock().unwrap();
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        for (key, kp) in st.iter() {
            let procs = kp
                .idle
                .iter()
                .chain(kp.borrowed.iter())
                .chain(kp.shared.iter());
            for w in procs {
                if !w.is_alive() || !seen.insert(w.id) {
                    continue;
                }
                let mut worker_ids = if key.multiplex && !kp.proxy_ids.is_empty() {
                    kp.proxy_ids.clone()
                } else {
                    vec![w.id]
                };
                worker_ids.sort_unstable();
                rows.push(WorkerMetricsRow {
                    worker_ids,
                    pid: w.pid(),
                    mnemonic: key.mnemonic.clone(),
                    key_hash: worker_key_hash(key),
                    worker_id: w.id,
                    actions_executed: w.actions_executed.load(Ordering::Relaxed),
                    last_action_start_ms: Some(w.last_action_start_ms.load(Ordering::Relaxed))
                        .filter(|&ms| ms != 0),
                    sandboxed: key.sandboxed,
                    multiplex: key.multiplex,
                });
            }
        }
        rows.sort_by_key(|r| r.worker_id);
        rows
    }

    fn start_options<'a>(&self, key: &WorkerKey, opts: &'a WorkerOptions) -> StartOptions<'a> {
        StartOptions {
            use_in_memory_tracking: key.use_in_memory_tracking,
            hardening: opts.hardening.as_ref(),
            cgroups: self.cgroups.clone(),
        }
    }

    /// Ids of idle (returned, non-multiplex) workers (`WorkerPool.getIdleWorkers`).
    pub fn idle_worker_ids(&self) -> BTreeSet<u64> {
        let st = self.state.lock().unwrap();
        st.values()
            .flat_map(|kp| kp.idle.iter().map(|w| w.id))
            .collect()
    }

    /// Destroys the idle workers among `ids` and returns the ids evicted
    /// (`WorkerPool.evictWorkers`); borrowed workers are left alone.
    pub fn evict_idle_workers(&self, ids: &BTreeSet<u64>) -> BTreeSet<u64> {
        let mut evicted = BTreeSet::new();
        let mut st = self.state.lock().unwrap();
        for kp in st.values_mut() {
            let mut i = 0;
            while i < kp.idle.len() {
                if ids.contains(&kp.idle[i].id) {
                    let w = kp.idle.swap_remove(i);
                    evicted.insert(w.id);
                    w.destroy();
                } else {
                    i += 1;
                }
            }
        }
        self.cv.notify_all();
        evicted
    }

    /// Marks workers `PENDING_KILL_DUE_TO_MEMORY_PRESSURE`: they are destroyed, and their key's
    /// pool shrunk, when next returned.
    fn postpone_eviction(&self, ids: &BTreeSet<u64>, generation: u64) {
        let st = self.state.lock().unwrap();
        if self.generation.load(Ordering::SeqCst) != generation {
            return;
        }
        for kp in st.values() {
            // Multiplex workers are shared by concurrent requests and are not postponed.
            for w in kp.idle.iter().chain(&kp.borrowed) {
                if ids.contains(&w.id) && !w.key.multiplex {
                    w.pending_kill.store(true, Ordering::SeqCst);
                }
            }
        }
    }

    /// Kills live workers whose process id is in `pids` (`killLargeWorkers`).
    fn kill_workers_by_pid(&self, pids: &BTreeSet<u32>) {
        let st = self.state.lock().unwrap();
        for kp in st.values() {
            for w in kp.idle.iter().chain(&kp.borrowed).chain(&kp.shared) {
                if pids.contains(&w.pid()) {
                    w.destroy();
                }
            }
        }
    }

    /// Takes the warnings the lifecycle manager recorded since the last call.
    pub fn take_warnings(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .warnings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn warn(&self, msg: String) {
        self.warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(msg);
    }

    /// Starts the `WorkerLifecycleManager` thread: every poll interval it samples worker memory
    /// with `rss_kb` and applies the `--experimental_*worker_memory_limit_mb` limits. Options are
    /// read on every poll. The thread ends when the pool is shut down.
    pub fn start_lifecycle_manager(self: &Arc<Self>, rss_kb: fn(u32) -> Option<u64>) {
        let pool = Arc::downgrade(self);
        let stopped = self.stopped.clone();
        let _ = std::thread::Builder::new()
            .name("worker-lifecycle-manager".into())
            .spawn(move || loop {
                let Some(p) = pool.upgrade() else { return };
                let interval = p
                    .options()
                    .metrics_poll_interval
                    .max(Duration::from_secs(1));
                drop(p);
                let (lock, cv) = &*stopped;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (guard, _) = cv
                    .wait_timeout_while(guard, interval, |s| !*s)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *guard {
                    return;
                }
                drop(guard);
                let Some(p) = pool.upgrade() else { return };
                p.enforce_memory_limits(rss_kb);
            });
    }

    /// One `WorkerLifecycleManager` poll: `evictWorkers` for the total limit, then
    /// `killLargeWorkers` for the per-worker limit.
    pub fn enforce_memory_limits(&self, rss_kb: fn(u32) -> Option<u64>) {
        let generation = self.generation.load(Ordering::SeqCst);
        let opts = self.options();
        if opts.total_memory_limit_kb == 0 && opts.memory_limit_kb == 0 {
            return;
        }
        let metrics: Vec<WorkerMemory> = self
            .live_worker_metrics()
            .into_iter()
            .filter_map(|r| {
                Some(WorkerMemory {
                    worker_id: r.worker_id,
                    pid: r.pid,
                    mnemonic: r.mnemonic,
                    used_kb: rss_kb(r.pid)?,
                })
            })
            .collect();
        if opts.total_memory_limit_kb > 0 {
            self.evict_workers_over_total(&metrics, &opts, generation);
        }
        if opts.memory_limit_kb > 0 {
            let large: Vec<&WorkerMemory> = metrics
                .iter()
                .filter(|m| m.used_kb > opts.memory_limit_kb)
                .collect();
            for m in &large {
                self.warn(format!(
                    "Killing {} worker {} (pid {}) because it is using more memory than the limit ({} KB > {} KB)",
                    m.mnemonic, m.worker_id, m.pid, m.used_kb, opts.memory_limit_kb
                ));
            }
            self.kill_workers_by_pid(&large.iter().map(|m| m.pid).collect());
        }
    }

    fn evict_workers_over_total(
        &self,
        metrics: &[WorkerMemory],
        opts: &WorkerOptions,
        generation: u64,
    ) {
        let limit = opts.total_memory_limit_kb;
        let used: u64 = metrics.iter().map(|m| m.used_kb).sum();
        if used <= limit {
            return;
        }
        let idle = self.idle_worker_ids();
        let idle_metrics: Vec<WorkerMemory> = metrics
            .iter()
            .filter(|m| idle.contains(&m.worker_id))
            .cloned()
            .collect();
        let candidates = eviction_candidates(idle_metrics, limit, used);
        let ids: BTreeSet<u64> = candidates.iter().map(|m| m.worker_id).collect();
        let evicted = self.evict_idle_workers(&ids);
        if opts.shrink_pool {
            let remaining: Vec<WorkerMemory> = metrics
                .iter()
                .filter(|m| !evicted.contains(&m.worker_id))
                .cloned()
                .collect();
            let remaining_used: u64 = remaining.iter().map(|m| m.used_kb).sum();
            if remaining_used > limit {
                let postponed: BTreeSet<u64> =
                    eviction_candidates(remaining, limit, remaining_used)
                        .iter()
                        .map(|m| m.worker_id)
                        .collect();
                self.postpone_eviction(&postponed, generation);
            }
        }
    }

    /// Stops all idle and active workers (`--worker_quit_after_build` / `clean` / shutdown).
    pub fn shutdown(&self) {
        {
            let (lock, cv) = &*self.stopped;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            cv.notify_all();
        }
        let mut st = self.state.lock().unwrap();
        let mut destroyed = BTreeSet::new();
        for (_, kp) in st.drain() {
            for w in kp.idle.into_iter().chain(kp.borrowed).chain(kp.shared) {
                if destroyed.insert(w.id) {
                    w.destroy();
                }
            }
        }
        self.cv.notify_all();
    }
}

// ---------------------------------------------------------------------------------------------
// WorkerSpawnRunner
// ---------------------------------------------------------------------------------------------

static REQUEST_IDS: AtomicI32 = AtomicI32::new(1);

fn is_external_repo_arg(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('@') else {
        return false;
    };
    if rest.starts_with('@') {
        return true;
    }
    let Some((repo_part, _)) = rest.split_once("//") else {
        return false;
    };
    !repo_part
        .chars()
        .any(|c| matches!(c, '\r' | '\n' | '\u{0085}' | '\u{2028}' | '\u{2029}'))
}

fn split_java_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            lines.push(&text[start..i]);
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else if bytes[i] == b'\n' {
            lines.push(&text[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// `WorkerSpawnRunner.expandArgument`: `@file` arguments are replaced by the lines of the file
/// (which must be a declared input), recursively; `@@` escapes and external repo labels
/// (`@repo//x` with no line terminators before `//`) are left alone.
pub fn expand_argument(
    exec_root: &Path,
    declared_inputs: &[String],
    arg: &str,
    out: &mut Vec<String>,
) -> std::io::Result<()> {
    expand_argument_with_cancel(exec_root, declared_inputs, arg, out, None)
}

pub fn expand_argument_with_cancel(
    exec_root: &Path,
    declared_inputs: &[String],
    arg: &str,
    out: &mut Vec<String>,
    cancel: Option<&crate::process_wrapper::CancelFlag>,
) -> std::io::Result<()> {
    if crate::process_wrapper::is_cancelled(cancel) {
        return Err(cancelled_error());
    }
    let is_external = is_external_repo_arg(arg);
    let flagfile = if arg.starts_with('@') && !arg.starts_with("@@") && !is_external {
        Some(&arg[1..])
    } else {
        arg.strip_prefix("--flagfile=")
            .or_else(|| arg.strip_prefix("-flagfile="))
    };
    if let Some(value) = flagfile {
        if !declared_inputs.iter().any(|i| i == value) {
            return Err(std::io::Error::other(format!(
                "Failed to read @-argument '{value}': file is not a declared input"
            )));
        }
        let path = exec_root.join(value);
        let text = std::fs::read_to_string(&path).map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!(
                    "Failed to read @-argument '{value}' from file '{}'.",
                    path.display()
                ),
            )
        })?;
        for line in split_java_lines(&text) {
            expand_argument_with_cancel(exec_root, declared_inputs, line, out, cancel)?;
        }
    } else {
        out.push(arg.to_string());
    }
    Ok(())
}

/// What identifies a file's contents without reading them: the same stat fields Bazel's
/// `FileContentsProxy` compares (size, mtime, ctime, inode).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
struct FileStamp {
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    ino: u64,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl FileStamp {
    /// `None` where inode and ctime are unavailable: a same-size, same-mtime replacement could
    /// not be told apart there, so nothing is cached.
    fn of(md: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                size: md.len(),
                mtime_ns: i128::from(md.mtime()) * 1_000_000_000 + i128::from(md.mtime_nsec()),
                ctime_ns: i128::from(md.ctime()) * 1_000_000_000 + i128::from(md.ctime_nsec()),
                ino: md.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = md;
            None
        }
    }

    /// A file changed within this window of being hashed could change again without its stamp
    /// changing (coarse timestamps), so such a digest is not cached.
    fn is_racy(&self, window_ns: i128) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as i128);
        now - self.mtime_ns.max(self.ctime_ns) < window_ns
    }
}

/// Per-runner cache of file content digests, so a worker request does not read and hash every
/// tool and input file again (`WorkerFilesHash` / `WorkRequest.inputs`; Bazel reads these from
/// its input metadata cache).
#[cfg_attr(not(unix), allow(dead_code))]
struct FileDigestCache {
    entries: Mutex<HashMap<PathBuf, (FileStamp, String)>>,
    racy_window_ns: i128,
}

impl Default for FileDigestCache {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            racy_window_ns: 2_000_000_000,
        }
    }
}

impl FileDigestCache {
    fn get_or_compute(&self, path: &Path, digest: fn(&[u8]) -> String) -> std::io::Result<String> {
        let before = FileStamp::of(&std::fs::metadata(path)?);
        if let Some(before) = before {
            if let Some((stamp, hex)) = self.entries.lock().unwrap().get(path) {
                if *stamp == before {
                    return Ok(hex.clone());
                }
            }
        }
        let hex = digest(&std::fs::read(path)?);
        // Only keep it if the file did not change while it was being read.
        if let (Some(before), Ok(md)) = (before, std::fs::metadata(path)) {
            let after = FileStamp::of(&md);
            if after == Some(before) && !before.is_racy(self.racy_window_ns) {
                self.entries
                    .lock()
                    .unwrap()
                    .insert(path.to_path_buf(), (before, hex.clone()));
            }
        }
        Ok(hex)
    }
}

/// Executes spawns through the worker pool (`WorkerSpawnRunner`).
pub struct WorkerSpawnRunner {
    pub exec_root: PathBuf,
    pub pool: Arc<WorkerPool>,
    pub client_env: BTreeMap<String, String>,
    /// Digest of a file's contents as the hex bytes used in `WorkRequest.inputs[].digest`.
    pub digest: fn(&[u8]) -> String,
    /// Content digests of tool and input files, valid while the file's stat stamp is unchanged.
    digest_cache: FileDigestCache,
}

impl WorkerSpawnRunner {
    pub fn new(
        exec_root: &Path,
        pool: Arc<WorkerPool>,
        client_env: BTreeMap<String, String>,
        digest: fn(&[u8]) -> String,
    ) -> Self {
        Self {
            exec_root: exec_root.to_path_buf(),
            pool,
            client_env,
            digest,
            digest_cache: FileDigestCache::default(),
        }
    }

    /// Hex digest of the file's contents, re-read only when its stat stamp changed.
    fn file_digest_hex(&self, path: &Path) -> std::io::Result<String> {
        self.digest_cache.get_or_compute(path, self.digest)
    }

    /// `canExec`: supports workers/multiplex workers, has non-empty tool files, and passes allowlist.
    pub fn can_exec(&self, spawn: &Spawn) -> bool {
        if !supports_workers(&spawn.execution_info)
            && !supports_multiplex_workers(&spawn.execution_info)
        {
            return false;
        }
        let options = self.pool.options();
        let allowlist = &options.allowlist;
        if !allowlist.is_empty() && !allowlist.contains(&worker_key_mnemonic(spawn)) {
            return false;
        }
        spawn.has_tools()
    }

    /// Computes `WorkerFilesHash` over tool files and builds `WorkRequest.inputs` in expanded
    /// spawn-input order (virtual inputs included; empty tree artifacts & runfiles trees excluded).
    #[allow(clippy::type_complexity)]
    fn compute_files_and_request_inputs(
        &self,
        spawn: &Spawn,
        virtual_digests: &BTreeMap<PathFragment, Vec<u8>>,
    ) -> Result<
        (
            String,
            BTreeMap<PathFragment, Vec<u8>>,
            Vec<(String, Vec<u8>)>,
        ),
        String,
    > {
        let digest_bytes = |hex: String| -> Vec<u8> {
            if hex.len() >= 2
                && hex.len().is_multiple_of(2)
                && hex.bytes().all(|c| c.is_ascii_hexdigit())
            {
                let mut raw = Vec::with_capacity(hex.len() / 2);
                let mut i = 0;
                while i + 1 < hex.len() {
                    if let Ok(v) = u8::from_str_radix(&hex[i..i + 2], 16) {
                        raw.push(v);
                    }
                    i += 2;
                }
                raw
            } else {
                hex.into_bytes()
            }
        };
        // WorkerFilesHash over tool files using raw digest bytes.
        let mut tool_map: BTreeMap<PathFragment, Vec<u8>> = BTreeMap::new();
        for tool in &spawn.tool_inputs {
            if spawn.tool_tree_inputs.contains_key(tool)
                || spawn
                    .tool_runfiles_trees
                    .iter()
                    .any(|r| &r.exec_path == tool)
            {
                continue;
            }
            let p = self.exec_root.join(tool.path_string());
            let md = std::fs::metadata(&p)
                .map_err(|_| format!("Missing input metadata for: '{}'", tool.path_string()))?;
            let d = if md.is_dir() {
                Vec::new()
            } else {
                let hex = self
                    .file_digest_hex(&p)
                    .map_err(|_| format!("Missing input metadata for: '{}'", tool.path_string()))?;
                digest_bytes(hex)
            };
            tool_map.insert(spawn.path_mapper.map(tool), d);
        }
        for (parent, children) in &spawn.tool_tree_inputs {
            if children.is_empty() {
                continue;
            }
            for child_rel in children {
                let child_exec = parent.get_relative(child_rel);
                let p = self.exec_root.join(child_exec.path_string());
                let hex = self.file_digest_hex(&p).map_err(|_| {
                    format!("Missing input metadata for: '{}'", child_exec.path_string())
                })?;
                tool_map.insert(
                    spawn.path_mapper.map(parent).get_relative(child_rel),
                    digest_bytes(hex),
                );
            }
        }
        for rf in &spawn.tool_runfiles_trees {
            if rf.exec_path.is_absolute() {
                return Err(format!("runfiles root must be relative: {}", rf.exec_path));
            }
            for (rel_key, target) in &rf.mapping {
                let Some(target) = target else { continue };
                match target {
                    crate::RunfilesTarget::File { exec_path, .. } => {
                        let p = self.exec_root.join(exec_path.path_string());
                        let md = std::fs::metadata(&p).map_err(|_| {
                            format!("Missing input metadata for: '{}'", exec_path.path_string())
                        })?;
                        if md.is_dir() {
                            continue;
                        }
                        let hex = self.file_digest_hex(&p).map_err(|_| {
                            format!("Missing input metadata for: '{}'", exec_path.path_string())
                        })?;
                        let mapped = crate::map_for_runfiles(
                            &spawn.path_mapper,
                            &rf.exec_path,
                            &rf.exec_path.get_relative(rel_key),
                        );
                        tool_map.insert(mapped, digest_bytes(hex));
                    }
                    crate::RunfilesTarget::TreeArtifact {
                        exec_path,
                        children,
                    } => {
                        for child_rel in children {
                            let child_exec = exec_path.get_relative(child_rel);
                            let p = self.exec_root.join(child_exec.path_string());
                            let hex = self.file_digest_hex(&p).map_err(|_| {
                                format!(
                                    "Missing input metadata for: '{}'",
                                    child_exec.path_string()
                                )
                            })?;
                            let mapped = crate::map_for_runfiles(
                                &spawn.path_mapper,
                                &rf.exec_path,
                                &rf.exec_path.get_relative(rel_key).get_relative(child_rel),
                            );
                            tool_map.insert(mapped, digest_bytes(hex));
                        }
                    }
                    crate::RunfilesTarget::Fileset { .. }
                    | crate::RunfilesTarget::NestedRunfilesTree => {}
                }
            }
        }
        let hash = WorkerFilesHash::get_combined_hash(&tool_map);

        // WorkRequest.inputs in expanded spawn-input order (keepEmptyTreeArtifacts=false, keepRunfilesTrees=false).
        let mut request_inputs: Vec<(String, Vec<u8>)> = Vec::new();
        for inp in &spawn.inputs {
            if let Some(children) = spawn.tree_inputs.get(inp) {
                for child_rel in children {
                    let child_exec = inp.get_relative(child_rel);
                    let d = self
                        .file_digest_hex(&self.exec_root.join(child_exec.path_string()))
                        .map(String::into_bytes)
                        .unwrap_or_default();
                    request_inputs.push((child_exec.path_string().to_string(), d));
                }
                continue;
            }
            if spawn.runfiles_trees.iter().any(|r| &r.exec_path == inp) {
                continue;
            }
            let d = if let Some(vd) = virtual_digests.get(inp) {
                zel_util::to_hex(vd).into_bytes()
            } else {
                self.file_digest_hex(&self.exec_root.join(inp.path_string()))
                    .map(String::into_bytes)
                    .unwrap_or_default()
            };
            request_inputs.push((inp.path_string().to_string(), d));
        }
        // Include any virtual inputs not already listed in `spawn.inputs`.
        for v in &spawn.virtual_inputs {
            if !spawn.inputs.contains(v.exec_path()) {
                let d = virtual_digests
                    .get(v.exec_path())
                    .map(|vd| zel_util::to_hex(vd).into_bytes())
                    .unwrap_or_default();
                request_inputs.push((v.exec_path().path_string().to_string(), d));
            }
        }
        // Include any tree_inputs keys not listed in `spawn.inputs`.
        for (parent, children) in &spawn.tree_inputs {
            if !spawn.inputs.contains(parent) {
                for child_rel in children {
                    let child_exec = parent.get_relative(child_rel);
                    let d = self
                        .file_digest_hex(&self.exec_root.join(child_exec.path_string()))
                        .map(String::into_bytes)
                        .unwrap_or_default();
                    request_inputs.push((child_exec.path_string().to_string(), d));
                }
            }
        }
        Ok((hash, tool_map, request_inputs))
    }

    pub fn exec(&self, spawn: &Spawn) -> std::io::Result<SpawnResult> {
        self.exec_with(spawn, &ExecHooks::default())
    }

    pub fn exec_with(&self, spawn: &Spawn, hooks: &ExecHooks) -> std::io::Result<SpawnResult> {
        let started = std::time::Instant::now();
        let fail = |status, code, msg: String| SpawnResult {
            status,
            exit_code: code,
            stderr: msg.into_bytes(),
            wall_time_ms: started.elapsed().as_millis() as u64,
            runner_name: "worker".into(),
            ..Default::default()
        };
        if !spawn.has_tools() {
            return Ok(fail(
                SpawnStatus::ExecutionFailed,
                1,
                format!(
                    "{ERROR_MESSAGE_PREFIX}{} action, because the action has no tools\n",
                    spawn.mnemonic
                ),
            ));
        }
        let opts = self.pool.options();
        let (worker_args, flag_files) = match split_spawn_args(spawn, &opts) {
            Ok(x) => x,
            Err(m) => return Ok(fail(SpawnStatus::ExecutionFailed, 1, m + "\n")),
        };
        let protocol = match worker_protocol_format(&spawn.execution_info) {
            Ok(p) => p,
            Err(m) => return Ok(fail(SpawnStatus::ExecutionFailed, 1, m.to_string() + "\n")),
        };

        // Update runfiles trees for tool runfiles inputs (and spawn runfiles trees) before borrowing.
        let mut all_rf = spawn.tool_runfiles_trees.clone();
        all_rf.extend(spawn.runfiles_trees.iter().cloned());
        if !all_rf.is_empty() {
            if let Some(updater) = &hooks.runfiles_updater {
                updater.update_runfiles(&self.exec_root, &all_rf)?;
            } else {
                RunfilesTreeUpdater::new().update_runfiles(&self.exec_root, &all_rf)?;
            }
        }

        let input_map = spawn
            .build_input_mapping(&PathFragment::empty())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let (sandbox_inputs, _empty_dirs) = SandboxHelpers::process_input_files(
            &input_map,
            &self.exec_root,
            hooks.cancel.as_ref(),
        )?;
        let sandbox_outputs = SandboxHelpers::get_outputs(spawn);

        let missing: Vec<String> = spawn
            .inputs
            .iter()
            .filter(|i| {
                !spawn.empty_inputs.contains(i)
                    && !spawn.virtual_inputs.iter().any(|v| v.exec_path() == *i)
            })
            .filter(|i| std::fs::symlink_metadata(self.exec_root.join(i.path_string())).is_err())
            .map(|i| i.path_string().to_string())
            .collect();
        if !missing.is_empty() {
            let mut r = fail(SpawnStatus::MissingInputs, 1, String::new());
            r.missing = missing;
            return Ok(r);
        }
        let env =
            rewrite_local_env_for_current_os(&spawn.env, &self.client_env, &spawn.execution_info)?;
        let (hash, tool_map, input_digests) =
            match self.compute_files_and_request_inputs(spawn, &sandbox_inputs.virtual_inputs) {
                Ok(x) => x,
                Err(m) => return Ok(fail(SpawnStatus::ExecutionFailed, 1, m + "\n")),
            };
        let is_dynamic = hooks.lock_outputs.is_some();
        let mut key = create_worker_key(
            spawn,
            worker_args,
            env.clone(),
            &self.exec_root,
            hash,
            &opts,
            is_dynamic,
            protocol,
        );
        key.worker_files_with_digests = tool_map;
        // Build the WorkRequest (`expandArgument` checks `sandbox_inputs.files` + `spawn.inputs`).
        let mut declared: Vec<String> = spawn
            .inputs
            .iter()
            .map(|i| i.path_string().to_string())
            .collect();
        for sf in sandbox_inputs.files.keys() {
            let s = sf.path_string().to_string();
            if !declared.contains(&s) {
                declared.push(s);
            }
        }
        let mut arguments = Vec::new();
        for ff in &flag_files {
            expand_argument_with_cancel(
                &self.exec_root,
                &declared,
                ff,
                &mut arguments,
                hooks.cancel.as_ref(),
            )?;
        }
        let mut request = WorkRequest {
            arguments,
            inputs: input_digests
                .iter()
                .map(|(p, d)| Input {
                    path: p.clone(),
                    digest: d.clone(),
                })
                .collect(),
            request_id: 0,
            cancel: false,
            verbosity: if opts.verbose { 10 } else { 0 },
            sandbox_dir: String::new(),
        };
        if key.multiplex {
            request.request_id = REQUEST_IDS.fetch_add(1, Ordering::SeqCst);
        }

        if !key.sandboxed {
            // Non-sandboxed workers write directly into exec_root.
            if hooks.is_cancelled() || (!hooks.local_lockfree_output && !hooks.lock(0)) {
                return Err(cancelled_error());
            }
            for out in &spawn.outputs {
                let p = self.exec_root.join(out.path_string());
                if let Some(par) = p.parent() {
                    std::fs::create_dir_all(par)?;
                }
            }
            for dir in &spawn.output_dirs {
                let p = self.exec_root.join(dir.path_string());
                delete_tree(&p)?;
                std::fs::create_dir_all(&p)?;
            }
        }
        let b = match self.pool.borrow(&key) {
            Ok(b) => b,
            Err(e) => {
                return Ok(fail(
                    SpawnStatus::ExecutionFailed,
                    1,
                    format!(
                        "Could not start worker process '{}': {e}\n",
                        key.args.join(" ")
                    ),
                ))
            }
        };

        let mut worker_files: BTreeSet<PathFragment> = BTreeSet::new();
        for t in &spawn.tool_inputs {
            worker_files.insert(spawn.path_mapper.map(t));
        }

        let mut proxy_sandbox_dir: Option<PathBuf> = None;
        if key.sandboxed {
            if key.multiplex {
                b.worker
                    .ensure_sandboxed_multiplex_root(&worker_files, &sandbox_inputs)?;
                let proxy_id = PROXY_IDS.fetch_add(1, Ordering::SeqCst);
                let sandbox_name =
                    format!("__sandbox/{}/{}", proxy_id, self.pool.workspace_dir_name);
                let sbx_dir = b.worker.exec_root.join(&sandbox_name);
                std::fs::create_dir_all(&sbx_dir)?;
                let mut inputs_to_create = BTreeSet::new();
                let mut dirs_to_create = BTreeSet::new();
                let all_in: Vec<&PathFragment> = sandbox_inputs
                    .files
                    .keys()
                    .chain(sandbox_inputs.symlinks.keys())
                    .collect();
                SandboxHelpers::populate_inputs_and_dirs_to_create(
                    &BTreeSet::new(),
                    &mut inputs_to_create,
                    &mut dirs_to_create,
                    all_in.into_iter(),
                    &sandbox_outputs,
                );
                let parent = sbx_dir.parent().unwrap_or(&sbx_dir);
                SandboxHelpers::clean_existing(
                    parent,
                    &sandbox_inputs,
                    &mut inputs_to_create,
                    &mut dirs_to_create,
                    &sbx_dir,
                    None,
                    hooks.cancel.as_ref(),
                )?;
                SandboxHelpers::create_directories(
                    &dirs_to_create,
                    &sbx_dir,
                    false,
                    hooks.cancel.as_ref(),
                )?;
                WorkerExecRoot::create_inputs(
                    &inputs_to_create,
                    &sandbox_inputs,
                    &sbx_dir,
                    hooks.cancel.as_ref(),
                )?;
                request.sandbox_dir = sandbox_name;
                proxy_sandbox_dir = Some(sbx_dir);
            } else {
                let mut wer_guard = b.worker.worker_exec_root.lock().unwrap();
                if let Some(wer) = wer_guard.as_mut() {
                    wer.create_file_system(
                        &worker_files,
                        &sandbox_inputs,
                        &sandbox_outputs,
                        hooks.cancel.as_ref(),
                    )?;
                }
            }
        }

        let resp = b.worker.exec_with_cancel(&request, hooks.cancel.as_ref());
        if hooks.is_cancelled() {
            let can_cancel = opts.cancellation && key.cancellable;
            if can_cancel || key.sandboxed {
                let pool = self.pool.clone();
                let req_id = request.request_id;
                let sbx_to_clean = proxy_sandbox_dir.take();
                std::thread::spawn(move || {
                    if can_cancel {
                        b.worker.send_cancel(req_id);
                        if b.worker.drain_cancelled_response(req_id).is_ok() {
                            pool.release(b);
                        } else {
                            pool.invalidate(b);
                        }
                    } else if b.worker.key.multiplex {
                        if b.worker.drain_cancelled_response(req_id).is_ok() {
                            pool.release(b);
                        } else {
                            pool.invalidate(b);
                        }
                    } else {
                        b.worker.abandon_cancelled_request(req_id);
                        pool.invalidate(b);
                    }
                    if let Some(d) = sbx_to_clean {
                        let _ = delete_tree(&d);
                    }
                });
            } else {
                b.worker.abandon_cancelled_request(request.request_id);
                self.pool.invalidate(b);
            }
            return Err(cancelled_error());
        }

        let mut result;
        match resp {
            Ok(r) => {
                if r.was_cancelled {
                    self.pool.invalidate(b);
                    if let Some(d) = &proxy_sandbox_dir {
                        let _ = delete_tree(d);
                    }
                    return Ok(fail(
                        SpawnStatus::ExecutionFailed,
                        1,
                        format!(
                            "Received cancel response for {} without having cancelled\n",
                            r.request_id
                        ),
                    ));
                }
                if key.sandboxed && !hooks.lock(r.exit_code) {
                    self.pool.release(b);
                    if let Some(d) = &proxy_sandbox_dir {
                        let _ = delete_tree(d);
                    }
                    return Err(cancelled_error());
                }
                if key.sandboxed {
                    if let Some(sbx_dir) = &proxy_sandbox_dir {
                        SandboxHelpers::move_outputs(&sandbox_outputs, sbx_dir, &self.exec_root)?;
                        let _ = delete_tree(sbx_dir);
                    } else {
                        let wer_guard = b.worker.worker_exec_root.lock().unwrap();
                        if let Some(wer) = wer_guard.as_ref() {
                            wer.copy_outputs(&self.exec_root, &sandbox_outputs)?;
                        }
                    }
                }
                result = crate::worker_response_to_spawn_result(&r);
                self.pool.release(b);
            }
            Err(e) => {
                let log_section = b.worker.format_log_section(8192);
                self.pool.invalidate(b);
                if let Some(d) = &proxy_sandbox_dir {
                    let _ = delete_tree(d);
                }
                let mut msg = format!("{e}\n");
                msg.push_str(&log_section);
                result = fail(SpawnStatus::ExecutionFailed, 1, msg);
            }
        }
        result.wall_time_ms = started.elapsed().as_millis() as u64;
        result.executed_command = Some(ExecutedCommand {
            argv: key.args,
            env,
            cwd: self.exec_root.to_string_lossy().into_owned(),
            debug_output: None,
        });
        if result.status == SpawnStatus::Success {
            let missing: Vec<String> = spawn
                .mandatory_outputs()
                .filter(|o| {
                    std::fs::symlink_metadata(self.exec_root.join(o.path_string())).is_err()
                })
                .map(|o| o.path_string().to_string())
                .collect();
            if !missing.is_empty() {
                result.status = SpawnStatus::MissingOutputs;
                result.missing = missing;
            }
        }
        Ok(result)
    }
}

/// Convenience used by tests: waits at most `d` for a condition.
#[doc(hidden)]
pub fn wait_until(d: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t = std::time::Instant::now();
    while t.elapsed() < d {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    // One counter per test: unit tests run in parallel.
    static CACHE_TEST_CALLS: AtomicU64 = AtomicU64::new(0);
    static RACY_TEST_CALLS: AtomicU64 = AtomicU64::new(0);
    fn sum_digest(b: &[u8]) -> String {
        format!("{:08x}", b.iter().map(|&x| u32::from(x)).sum::<u32>())
    }
    fn counting_digest(b: &[u8]) -> String {
        CACHE_TEST_CALLS.fetch_add(1, Ordering::SeqCst);
        sum_digest(b)
    }
    fn racy_counting_digest(b: &[u8]) -> String {
        RACY_TEST_CALLS.fetch_add(1, Ordering::SeqCst);
        sum_digest(b)
    }

    #[cfg(unix)]
    #[test]
    fn file_digest_cache_rereads_only_when_the_stamp_changes() {
        let d = std::env::temp_dir().join(format!("zel-digcache-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("tool");
        std::fs::write(&f, b"abc").unwrap();
        let cache = FileDigestCache {
            racy_window_ns: 0,
            ..Default::default()
        };
        let before = CACHE_TEST_CALLS.load(Ordering::SeqCst);
        let first = cache.get_or_compute(&f, counting_digest).unwrap();
        let second = cache.get_or_compute(&f, counting_digest).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            CACHE_TEST_CALLS.load(Ordering::SeqCst) - before,
            1,
            "second call is cached"
        );
        // A different size is a different stamp, so the content is hashed again.
        std::fs::write(&f, b"abcd").unwrap();
        let third = cache.get_or_compute(&f, counting_digest).unwrap();
        assert_ne!(first, third);
        assert_eq!(CACHE_TEST_CALLS.load(Ordering::SeqCst) - before, 2);
        // A missing file is an error, not a stale hit.
        std::fs::remove_file(&f).unwrap();
        assert!(cache.get_or_compute(&f, counting_digest).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(not(unix))]
    #[test]
    fn file_digest_cache_never_caches_without_inode_and_ctime() {
        let d = std::env::temp_dir().join(format!("zel-digcache-nc-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("tool");
        std::fs::write(&f, b"abc").unwrap();
        let cache = FileDigestCache {
            racy_window_ns: 0,
            ..Default::default()
        };
        let before = CACHE_TEST_CALLS.load(Ordering::SeqCst);
        cache.get_or_compute(&f, counting_digest).unwrap();
        cache.get_or_compute(&f, counting_digest).unwrap();
        assert_eq!(CACHE_TEST_CALLS.load(Ordering::SeqCst) - before, 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn file_digest_cache_does_not_keep_freshly_written_files() {
        let d = std::env::temp_dir().join(format!("zel-digcache-racy-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("fresh");
        std::fs::write(&f, b"abc").unwrap();
        // Default window: a file written just now could change again within the same
        // timestamp tick, so it must be hashed on every call.
        let cache = FileDigestCache::default();
        let before = RACY_TEST_CALLS.load(Ordering::SeqCst);
        cache.get_or_compute(&f, racy_counting_digest).unwrap();
        cache.get_or_compute(&f, racy_counting_digest).unwrap();
        assert_eq!(RACY_TEST_CALLS.load(Ordering::SeqCst) - before, 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    use zel_vfs::PathFragment;

    fn sp(args: &[&str]) -> Spawn {
        Spawn {
            mnemonic: "Javac".into(),
            argv: args.iter().map(std::string::ToString::to_string).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn splits_flagfiles_and_adds_persistent_worker() {
        let o = WorkerOptions::default();
        let (w, f) = split_spawn_args(&sp(&["java", "-jar", "x.jar", "@params"]), &o).unwrap();
        assert_eq!(w, ["java", "-jar", "x.jar", "--persistent_worker"]);
        assert_eq!(f, ["@params"]);
        let o2 = WorkerOptions {
            extra_flags: vec![
                ("Javac".into(), "--foo".into()),
                ("Other".into(), "--bar".into()),
            ],
            ..Default::default()
        };
        let (w, _) = split_spawn_args(&sp(&["tool", "--flagfile=p"]), &o2).unwrap();
        assert_eq!(w, ["tool", "--persistent_worker", "--foo"]);
    }

    #[test]
    fn flagfile_errors_use_bazel_messages() {
        let o = WorkerOptions::default();
        let e = split_spawn_args(&sp(&["tool", "a"]), &o).unwrap_err();
        assert_eq!(
            e,
            "Worker strategy cannot execute this Javac action, because the command-line arguments do not contain exactly one @flagfile or --flagfile=\n[tool, a]"
        );
        let strict = WorkerOptions {
            strict_flagfiles: true,
            ..Default::default()
        };
        let e = split_spawn_args(&sp(&["tool", "@a", "b"]), &strict).unwrap_err();
        assert!(e.contains("does not end with a @flagfile or --flagfile= argument"));
        let e = split_spawn_args(&sp(&["tool", "@a", "@b"]), &strict).unwrap_err();
        assert!(e.contains("has a @flagfile or --flagfile= argument before the end"));
        assert!(split_spawn_args(&sp(&["tool", "@@esc", "@b"]), &strict).is_ok());
    }

    #[test]
    fn key_sandboxing_and_multiplex_decisions() {
        let mut s = sp(&["t", "@p"]);
        let mut o = WorkerOptions::default();
        let k = |s: &Spawn, o: &WorkerOptions, dynamic| {
            create_worker_key(
                s,
                vec![],
                BTreeMap::new(),
                Path::new("/er"),
                "h".into(),
                o,
                dynamic,
                ProtocolFormat::Proto,
            )
        };
        assert!(!k(&s, &o, false).multiplex && !k(&s, &o, false).sandboxed);
        s.execution_info
            .insert("supports-multiplex-workers".into(), "1".into());
        assert!(k(&s, &o, false).multiplex);
        assert!(!k(&s, &o, false).sandboxed);
        o.multiplex_sandboxing = true;
        assert!(
            !k(&s, &o, false).sandboxed,
            "needs supports-multiplex-sandboxing"
        );
        s.execution_info
            .insert("supports-multiplex-sandboxing".into(), "1".into());
        assert!(k(&s, &o, false).sandboxed);
        o.multiplex = false;
        o.sandboxing = true;
        let key = k(&s, &o, false);
        assert!(!key.multiplex && key.sandboxed);
        assert!(k(&s, &o, true).sandboxed);
        s.execution_info
            .insert("worker-key-mnemonic".into(), "Special".into());
        assert_eq!(k(&s, &o, false).mnemonic, "Special");
    }

    #[test]
    fn pool_signature_only_covers_pool_config_and_factory() {
        let base = WorkerOptions::default();
        let mut other = base.clone();
        other.allowlist = vec!["Javac".into()];
        other.cancellation = true;
        other.strict_flagfiles = true;
        other.extra_flags = vec![("Javac".into(), "-x".into())];
        other.in_memory_tracking = vec!["Javac".into()];
        assert_eq!(base.pool_signature(), other.pool_signature());
        other.max_instances = vec![(String::new(), 2)];
        assert_ne!(base.pool_signature(), other.pool_signature());
        let mut verbose = base.clone();
        verbose.verbose = true;
        assert_ne!(base.pool_signature(), verbose.pool_signature());

        let d = std::env::temp_dir().join(format!("zel-pool-sig-{}", std::process::id()));
        let pool = WorkerPool::new(base, &d, "ws");
        assert!(pool.options().allowlist.is_empty());
        pool.set_options(other);
        assert_eq!(pool.options().allowlist, ["Javac"]);
    }

    #[test]
    fn eviction_candidates_take_largest_until_under_limit() {
        let m = |id: u64, kb: u64| WorkerMemory {
            worker_id: id,
            pid: id as u32,
            mnemonic: "Javac".into(),
            used_kb: kb,
        };
        let metrics = vec![m(1, 100), m(2, 700), m(3, 300), m(4, 50)];
        // 1150 used, limit 400: evicting 700 leaves 450 (> 400), then 300 leaves 150.
        let ids: Vec<u64> = eviction_candidates(metrics.clone(), 400, 1150)
            .iter()
            .map(|c| c.worker_id)
            .collect();
        assert_eq!(ids, [2, 3]);
        // One eviction is enough when it brings usage under the limit.
        let ids: Vec<u64> = eviction_candidates(metrics, 500, 1150)
            .iter()
            .map(|c| c.worker_id)
            .collect();
        assert_eq!(ids, [2]);
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_manager_evicts_idle_workers_over_total_limit_and_kills_large_ones() {
        let d = std::env::temp_dir().join(format!("zel-wklife-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("er")).unwrap();
        let script = d.join("idle.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        crate::set_executable_mode(&script).unwrap();
        let key = |n: &str| WorkerKey {
            args: vec![script.to_string_lossy().into_owned(), n.into()],
            env: BTreeMap::new(),
            exec_root: d.join("er"),
            mnemonic: "Javac".into(),
            worker_files_hash: "h".into(),
            worker_files_with_digests: BTreeMap::new(),
            sandboxed: false,
            multiplex: false,
            cancellable: false,
            use_in_memory_tracking: false,
            protocol: ProtocolFormat::Proto,
        };
        let pool = WorkerPool::new(WorkerOptions::default(), &d.join("workers"), "ws");
        let (a, b) = (
            pool.borrow(&key("a")).unwrap(),
            pool.borrow(&key("b")).unwrap(),
        );
        pool.release(a);
        assert_eq!(pool.live_workers(), 2);
        // No limits: nothing happens.
        pool.enforce_memory_limits(|_| Some(10_000));
        assert_eq!(pool.live_workers(), 2);
        // Total limit: only the idle worker is evicted; the borrowed one survives.
        pool.set_options(WorkerOptions {
            total_memory_limit_kb: 15_000,
            ..Default::default()
        });
        pool.enforce_memory_limits(|_| Some(10_000));
        assert_eq!(pool.live_workers(), 1);
        // Per-worker limit: the remaining (borrowed) worker is killed and a warning recorded.
        pool.set_options(WorkerOptions {
            memory_limit_kb: 5_000,
            ..Default::default()
        });
        pool.enforce_memory_limits(|_| Some(10_000));
        assert_eq!(pool.live_workers(), 0);
        let warnings = pool.take_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("Killing Javac worker"), "{warnings:?}");
        assert!(pool.take_warnings().is_empty());
        pool.release(b);
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn shrink_postpones_eviction_of_borrowed_workers_until_returned() {
        let d = std::env::temp_dir().join(format!("zel-wkshrink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("er")).unwrap();
        let script = d.join("idle.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        crate::set_executable_mode(&script).unwrap();
        let key = WorkerKey {
            args: vec![script.to_string_lossy().into_owned()],
            env: BTreeMap::new(),
            exec_root: d.join("er"),
            mnemonic: "Javac".into(),
            worker_files_hash: "h".into(),
            worker_files_with_digests: BTreeMap::new(),
            sandboxed: false,
            multiplex: false,
            cancellable: false,
            use_in_memory_tracking: false,
            protocol: ProtocolFormat::Proto,
        };
        let pool = WorkerPool::new(
            WorkerOptions {
                total_memory_limit_kb: 5_000,
                shrink_pool: true,
                ..Default::default()
            },
            &d.join("workers"),
            "ws",
        );
        let b = pool.borrow(&key).unwrap();
        // Borrowed (not idle): nothing is evicted now, the worker is marked for the return.
        pool.enforce_memory_limits(|_| Some(10_000));
        assert_eq!(pool.live_workers(), 1);
        pool.release(b);
        assert_eq!(pool.live_workers(), 0);
        // `reset` forgets pending kills: a late return after the next command starts is kept.
        let b = pool.borrow(&key).unwrap();
        pool.enforce_memory_limits(|_| Some(10_000));
        pool.reset();
        pool.release(b);
        assert_eq!(pool.live_workers(), 1);
        // A poll that sampled before a reset cannot postpone evictions afterwards.
        let b = pool.borrow(&key).unwrap();
        let stale = pool.generation.load(Ordering::SeqCst);
        pool.reset();
        pool.postpone_eviction(&BTreeSet::from([b.worker.id]), stale);
        pool.release(b);
        assert_eq!(pool.live_workers(), 1);
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn borrowing_is_fifo_per_key() {
        let d = std::env::temp_dir().join(format!("zel-wkfifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("er")).unwrap();
        let script = d.join("idle.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        crate::set_executable_mode(&script).unwrap();
        let key = WorkerKey {
            args: vec![script.to_string_lossy().into_owned()],
            env: BTreeMap::new(),
            exec_root: d.join("er"),
            mnemonic: "Javac".into(),
            worker_files_hash: "h".into(),
            worker_files_with_digests: BTreeMap::new(),
            sandboxed: false,
            multiplex: false,
            cancellable: false,
            use_in_memory_tracking: false,
            protocol: ProtocolFormat::Proto,
        };
        let pool = Arc::new(WorkerPool::new(
            WorkerOptions {
                max_instances: vec![(String::new(), 1)],
                ..Default::default()
            },
            &d.join("workers"),
            "ws",
        ));
        let first = pool.borrow(&key).unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for n in 0..4 {
            let (pool, key, order) = (pool.clone(), key.clone(), order.clone());
            handles.push(std::thread::spawn(move || {
                let b = pool.borrow(&key).unwrap();
                order.lock().unwrap().push(n);
                pool.release(b);
            }));
            // Waiters queue up in spawn order.
            std::thread::sleep(Duration::from_millis(100));
        }
        pool.release(first);
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [0, 1, 2, 3]);
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn hardened_command_wraps_worker_in_linux_sandbox() {
        let d = std::env::temp_dir().join(format!("zel-wkhard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let base = d.join("worker-1-Javac");
        let exec_root = base.join("execroot").join("ws");
        std::fs::create_dir_all(&exec_root).unwrap();
        let blocked_dir = d.join("secret-dir");
        let blocked_file = d.join("secret-file");
        std::fs::create_dir_all(&blocked_dir).unwrap();
        std::fs::write(&blocked_file, "x").unwrap();
        // A symlink to a directory is classified by its target.
        let blocked_link = d.join("secret-link");
        std::os::unix::fs::symlink(&blocked_dir, &blocked_link).unwrap();
        let h = HardenedSandbox {
            sandbox_binary: "/bin/linux-sandbox".into(),
            fake_hostname: true,
            fake_username: true,
            tmpfs_paths: vec!["/scratch".into()],
            writable_paths: vec!["/extra".into()],
            inaccessible_paths: vec![
                blocked_dir.to_string_lossy().into_owned(),
                blocked_file.to_string_lossy().into_owned(),
                blocked_link.to_string_lossy().into_owned(),
            ],
            ..Default::default()
        };
        let args = vec!["/tool/javac".to_string(), "@flags".to_string()];
        let cmd = hardened_command(&h, &exec_root, &base, None, &args).unwrap();
        assert_eq!(cmd[0], "/bin/linux-sandbox");
        let tmp = SandboxHelpers::get_tmp_dir_path(&exec_root);
        let has = |flag: &str, value: &str| cmd.windows(2).any(|w| w[0] == flag && w[1] == value);
        assert!(has("-w", &exec_root.to_string_lossy()), "{cmd:?}");
        assert!(has("-w", "/extra") && has("-w", "/tmp"), "{cmd:?}");
        assert!(has("-e", "/scratch"), "{cmd:?}");
        // `/tmp` is bind-mounted from the sandbox tmp dir.
        assert!(
            has("-M", &tmp.to_string_lossy()) && has("-m", "/tmp"),
            "{cmd:?}"
        );
        // Blocked paths are covered by the inaccessible helpers.
        let helper_dir = base.join("inaccessibleHelperDir");
        let helper_file = base.join("inaccessibleHelperFile");
        assert!(has("-M", &helper_dir.to_string_lossy()), "{cmd:?}");
        assert!(has("-M", &helper_file.to_string_lossy()), "{cmd:?}");
        let link_mount = cmd
            .iter()
            .position(|a| *a == blocked_link.to_string_lossy())
            .unwrap();
        assert_eq!(cmd[link_mount - 3], "-M", "{cmd:?}");
        assert_eq!(cmd[link_mount - 2], helper_dir.to_string_lossy(), "{cmd:?}");
        for flag in ["-p", "-n", "-H", "-U"] {
            assert!(cmd.iter().any(|a| a == flag), "missing {flag}: {cmd:?}");
        }
        assert_eq!(&cmd[cmd.len() - 3..], ["--", "/tool/javac", "@flags"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn pool_signature_covers_hardening_and_cgroups() {
        let base = WorkerOptions::default();
        let hardened = WorkerOptions {
            hardening: Some(HardenedSandbox::default()),
            ..base.clone()
        };
        let cgroups = WorkerOptions {
            use_cgroups_on_linux: true,
            ..base.clone()
        };
        assert_ne!(base.pool_signature(), hardened.pool_signature());
        assert_ne!(base.pool_signature(), cgroups.pool_signature());
    }

    #[test]
    fn stale_worker_logs_are_deleted() {
        let d = std::env::temp_dir().join(format!("zel-stale-logs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("worker-3-Javac")).unwrap();
        std::fs::write(d.join("worker-1-Javac.log"), "x").unwrap();
        std::fs::write(d.join("worker-2-Turbine.log"), "x").unwrap();
        std::fs::write(d.join("keep.txt"), "x").unwrap();
        std::fs::write(d.join("worker-3-Javac/nested.log"), "x").unwrap();
        delete_stale_worker_logs(&d);
        assert!(!d.join("worker-1-Javac.log").exists());
        assert!(!d.join("worker-2-Turbine.log").exists());
        assert!(d.join("keep.txt").exists());
        assert!(d.join("worker-3-Javac/nested.log").exists());
        delete_stale_worker_logs(&d.join("missing"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn key_in_memory_tracking_is_per_mnemonic_and_part_of_identity() {
        let mut s = sp(&["t", "@p"]);
        s.execution_info
            .insert("worker-key-mnemonic".into(), "Javac".into());
        let mut o = WorkerOptions::default();
        let k = |s: &Spawn, o: &WorkerOptions| {
            create_worker_key(
                s,
                vec![],
                BTreeMap::new(),
                Path::new("/er"),
                "h".into(),
                o,
                false,
                ProtocolFormat::Proto,
            )
        };
        let untracked = k(&s, &o);
        assert!(!untracked.use_in_memory_tracking);
        o.in_memory_tracking = vec!["Other".into()];
        assert!(!k(&s, &o).use_in_memory_tracking);
        o.in_memory_tracking = vec!["Other".into(), "Javac".into()];
        let tracked = k(&s, &o);
        assert!(tracked.use_in_memory_tracking);
        assert_ne!(tracked, untracked);
        let hash = |key: &WorkerKey| {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            key.hash(&mut h);
            h.finish()
        };
        assert_ne!(hash(&tracked), hash(&untracked));
    }

    #[test]
    fn instances_flag_parsing() {
        assert_eq!(parse_instances_flag("3").unwrap(), (String::new(), 3));
        assert_eq!(
            parse_instances_flag("Javac=2").unwrap(),
            ("Javac".to_string(), 2)
        );
        assert!(parse_instances_flag("x").is_err());
        let o = WorkerOptions {
            max_instances: vec![(String::new(), 6), ("Javac".into(), 2)],
            ..Default::default()
        };
        assert_eq!(o.max_instances_for("Javac"), 2);
        assert_eq!(o.max_instances_for("Other"), 6);
        assert_eq!(WorkerOptions::default().max_instances_for("X"), 4);
        assert_eq!(WorkerOptions::default().max_multiplex_instances_for("X"), 8);
    }

    #[test]
    fn base64_decode_matches_hand_rolled_reference() {
        fn reference(s: &str) -> Option<Vec<u8>> {
            const T: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = Vec::new();
            let mut buf = 0u32;
            let mut bits = 0;
            for c in s.bytes() {
                if c == b'=' {
                    break;
                }
                let v = T.iter().position(|&x| x == c)? as u32;
                buf = (buf << 6) | v;
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    out.push((buf >> bits) as u8);
                    buf &= (1 << bits) - 1;
                }
            }
            Some(out)
        }
        let alphabet = ['A', 'Z', 'g', '9', '+', '/', '=', '-', '_', ' ', 'é'];
        let mut frontier = vec![String::new()];
        for _ in 0..6 {
            let mut next = Vec::new();
            for s in &frontier {
                for c in alphabet {
                    let mut t = s.clone();
                    t.push(c);
                    next.push(t);
                }
            }
            for s in &next {
                assert_eq!(base64_decode(s), reference(s), "input {s:?}");
            }
            frontier = next;
        }
        assert_eq!(base64_decode(""), Some(vec![]));
    }

    #[test]
    fn json_protocol_round_trip_and_base64() {
        let r = WorkRequest {
            arguments: vec!["a\"b".into(), "c\n".into()],
            inputs: vec![Input {
                path: "p".into(),
                digest: vec![0xde, 0xad, 0xbe, 0xef],
            }],
            request_id: 5,
            cancel: false,
            verbosity: 10,
            sandbox_dir: "sbx".into(),
        };
        let j = work_request_to_json(&r);
        assert!(
            j.contains("\"requestId\":5") && j.contains("\"digest\":\"3q2+7w==\""),
            "{j}"
        );
        assert_eq!(work_request_from_json(&j).unwrap(), r);
        let resp = work_response_from_json(
            "{\"exit_code\": 2, \"output\": \"x\\u00e9\", \"requestId\": 5}",
        )
        .unwrap();
        assert_eq!(
            (resp.exit_code, resp.output.as_str(), resp.request_id),
            (2, "xé", 5)
        );
        assert_eq!(
            base64_decode(&base64_encode(b"hello!?")).unwrap(),
            b"hello!?"
        );
        let mut rd = std::io::BufReader::new("  {\"a\":\"}\"}{\"b\":1}".as_bytes());
        assert_eq!(read_json_object(&mut rd).unwrap().unwrap(), "{\"a\":\"}\"}");
        assert_eq!(read_json_object(&mut rd).unwrap().unwrap(), "{\"b\":1}");
        assert!(read_json_object(&mut rd).unwrap().is_none());
    }

    #[test]
    fn delimited_framing_round_trip() {
        let mut buf = Vec::new();
        let msg = vec![7u8; 300];
        write_delimited(&mut buf, &msg).unwrap();
        write_delimited(&mut buf, b"").unwrap();
        let mut r: &[u8] = &buf;
        assert_eq!(read_delimited(&mut r).unwrap().unwrap(), msg);
        assert_eq!(read_delimited(&mut r).unwrap().unwrap(), b"");
        assert!(read_delimited(&mut r).unwrap().is_none());
    }

    #[test]
    fn expand_argument_recurses_and_requires_declared_inputs() {
        let d = std::env::temp_dir().join(format!("zel-wexp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("params"), "--a\n@inner\n@@lit\n").unwrap();
        std::fs::write(d.join("inner"), "--b\n").unwrap();
        let declared = vec!["params".to_string(), "inner".to_string()];
        let mut out = Vec::new();
        expand_argument(&d, &declared, "@params", &mut out).unwrap();
        assert_eq!(out, ["--a", "--b", "@@lit"]);
        let e =
            expand_argument(&d, &["params".to_string()], "@params", &mut Vec::new()).unwrap_err();
        assert!(
            e.to_string().contains("Failed to read @-argument 'inner'")
                || e.to_string().contains("not a declared input"),
            "{e}"
        );
        let mut o = Vec::new();
        expand_argument(&d, &[], "@repo//x:y", &mut o).unwrap();
        assert_eq!(o, ["@repo//x:y"]);
        let _ = PathFragment::create("x");
    }

    #[test]
    fn json_write_request_emits_ndjson_newline() {
        let req = WorkRequest {
            arguments: vec!["--a".into()],
            request_id: 3,
            ..Default::default()
        };
        let mut buf = Vec::new();
        write_request(&mut buf, &req, ProtocolFormat::Json).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.ends_with('\n'), "expected trailing newline in {s:?}");
        assert!(!s.contains(" \n"));
    }

    #[cfg(unix)]
    #[test]
    fn singleplex_worker_death_while_grandchild_holds_stdout_reports_promptly() {
        let d = std::env::temp_dir().join(format!("zel-wkdie-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("er")).unwrap();
        let script = d.join("die.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\ndd bs=1 count=1 >/dev/null 2>&1\nsleep 5 &\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        crate::set_executable_mode(&script).unwrap();
        let key = WorkerKey {
            args: vec![script.to_string_lossy().into_owned()],
            env: BTreeMap::new(),
            exec_root: d.join("er"),
            mnemonic: "Javac".into(),
            worker_files_hash: "h".into(),
            worker_files_with_digests: BTreeMap::new(),
            sandboxed: false,
            multiplex: false,
            cancellable: false,
            use_in_memory_tracking: false,
            protocol: ProtocolFormat::Proto,
        };
        let w = WorkerProcess::start(&key, &d.join("workers"), "ws").unwrap();
        let t = std::time::Instant::now();
        let err = w.exec(&WorkRequest::default()).unwrap_err();
        assert!(
            err.contains("Worker process for Javac died while waiting for response"),
            "unexpected error: {err}"
        );
        assert!(
            t.elapsed().as_secs() < 3,
            "should not wait for grandchild: {:?}",
            t.elapsed()
        );
        w.destroy();
    }

    #[test]
    fn worker_files_hash_expands_trees_and_runfiles_and_rejects_missing() {
        let d = std::env::temp_dir().join(format!("zel-wfh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let er = d.join("er");
        std::fs::create_dir_all(er.join("tree")).unwrap();
        std::fs::write(er.join("tree/a.jar"), b"jarA").unwrap();
        std::fs::write(er.join("rf_file"), b"rf").unwrap();

        let mut s = Spawn::default();
        s.tool_inputs.push(PathFragment::create("tree"));
        s.tool_tree_inputs.insert(
            PathFragment::create("tree"),
            vec![PathFragment::create("a.jar")],
        );
        s.tool_tree_inputs
            .insert(PathFragment::create("empty_tree"), vec![]);
        let mut rf_map = BTreeMap::new();
        rf_map.insert(
            PathFragment::create("_main/f"),
            Some(crate::RunfilesTarget::File {
                exec_path: PathFragment::create("rf_file"),
                is_symlink: false,
            }),
        );
        rf_map.insert(PathFragment::create("_main/empty"), None);
        s.tool_runfiles_trees.push(crate::RunfilesTreeData {
            exec_path: PathFragment::create("tool.runfiles"),
            workspace_name: "_main".into(),
            mapping: rf_map,
            ..Default::default()
        });
        let map = WorkerFilesHash::get_worker_files_with_digests(&s, &er, |b| {
            zel_util::sha256::digest(b).to_vec()
        })
        .unwrap();
        assert!(map.contains_key(&PathFragment::create("tree/a.jar")));
        assert!(!map.contains_key(&PathFragment::create("empty_tree")));
        assert!(map.contains_key(&PathFragment::create("tool.runfiles/_main/f")));
        assert!(!map.contains_key(&PathFragment::create("tool.runfiles/_main/empty")));
        let h = WorkerFilesHash::get_combined_hash(&map);
        assert_eq!(h.len(), 64);

        s.tool_inputs.push(PathFragment::create("missing.jar"));
        let err =
            WorkerFilesHash::get_worker_files_with_digests(&s, &er, <[u8]>::to_vec).unwrap_err();
        assert!(
            err.contains("Missing input metadata for: 'missing.jar'"),
            "{err}"
        );
    }

    #[test]
    fn worker_cancellation_registry_registers_checks_and_unregisters() {
        let reg = WorkerCancellationRegistry::new();
        assert!(!reg.check_if_request_is_cancelled(42));
        reg.register_request(42);
        assert!(reg.check_if_request_is_cancelled(42));
        assert!(!reg.check_if_request_is_cancelled(7));
        assert!(reg.unregister_request(42));
        assert!(!reg.check_if_request_is_cancelled(42));
        assert!(!reg.unregister_request(42));
    }

    #[test]
    fn expand_argument_supports_flagfile_equals_prefixes() {
        let d = std::env::temp_dir().join(format!("zel-wf-flagfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.flags"), "--one\n-flagfile=b.flags\n").unwrap();
        std::fs::write(d.join("b.flags"), "--two\n").unwrap();

        let declared = vec!["a.flags".to_string(), "b.flags".to_string()];
        let mut out = Vec::new();
        expand_argument(&d, &declared, "--flagfile=a.flags", &mut out).unwrap();
        assert_eq!(out, vec!["--one", "--two"]);
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod protocol_error_tests {
    use super::*;

    #[test]
    fn unsupported_protocol_message_is_unchanged() {
        let mut info = BTreeMap::new();
        info.insert("requires-worker-protocol".to_string(), "xml".to_string());
        assert_eq!(
            worker_protocol_format(&info).unwrap_err().to_string(),
            "xml is not a supported worker protocol"
        );
    }
}
