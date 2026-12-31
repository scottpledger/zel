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

//! `RemoteSpawnRunner` + `RemoteExecutionService` + `CombinedCache`: executes a [`Spawn`]
//! through the disk cache, the remote action cache (gRPC REAPI or HTTP/1.1 REST) and/or a remote
//! executor, falling back to a local [`SpawnRunner`].

use crate::action_filesystem::{RemoteActionFileSystem, RemoteOutput, SubtreeMaterializer};
use crate::disk_cache::{set_executable, DiskCache};
use crate::http_cache::HttpCacheClient;
use crate::merkle::{
    flatten_tree, tree_from_local_dir_ext, BlobSource, InputKind, MerkleInput, MerkleTree,
    MerkleTreeComputer, TreeEntry,
};
use crate::options::{DownloadMode, RemoteOptions};
use crate::reapi_client::{is_missing_blobs_failure, ActionMeta, ReapiClient, RemoteError};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, UNIX_EPOCH};
use zel_proto::reapi::*;
use zel_sandbox::{Spawn, SpawnResult, SpawnStatus};
use zel_util::java_regex::Regex;
use zel_vfs::{FileSystem, PathFragment};

/// Bazel `ExitCode.REMOTE_ERROR`.
pub const REMOTE_ERROR_EXIT_CODE: i32 = 34;
/// POSIX `128 + SIGALRM` timeout exit code returned for timed-out spawns.
pub const TIMEOUT_EXIT_CODE: i32 = 142;

/// A strategy that can execute spawns (`SpawnRunner` in Bazel).
pub trait SpawnRunner: Send + Sync {
    fn name(&self) -> &str;
    fn can_exec(&self, spawn: &Spawn) -> bool;
    fn exec(
        &self,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
    ) -> io::Result<SpawnResult>;
}

/// How one `exec` call behaves (the integration points of `RemoteSpawnStrategy`, the
/// `SpawnCache` role of a remote cache wrapped around a local strategy, and the remote branch of
/// dynamic execution).
#[derive(Clone)]
pub struct ExecMode<'a> {
    /// Execute cache misses on the remote executor (when one is configured). `false` gives the
    /// `RemoteSpawnCache` behaviour: lookup, run `fallback` on a miss, upload the result.
    pub allow_remote_exec: bool,
    /// Runner used for local execution of cache misses / fallbacks (default: the runner given at
    /// construction).
    pub fallback: Option<&'a dyn SpawnRunner>,
    /// Permit falling back to local execution when remote execution fails (disabled for the remote
    /// branch of dynamic execution, where the local branch is racing anyway).
    pub allow_local: bool,
    /// Dynamic-execution lock: consulted before any output is written into the exec root.
    pub hooks: zel_sandbox::ExecHooks,
}

impl Default for ExecMode<'_> {
    fn default() -> Self {
        Self {
            allow_remote_exec: true,
            fallback: None,
            allow_local: true,
            hooks: Default::default(),
        }
    }
}

/// Local execution (`zel_sandbox::execute_spawn_local`).
pub struct LocalSpawnRunner;

impl SpawnRunner for LocalSpawnRunner {
    fn name(&self) -> &str {
        "local"
    }
    fn can_exec(&self, _spawn: &Spawn) -> bool {
        true
    }
    fn exec(
        &self,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
    ) -> io::Result<SpawnResult> {
        zel_sandbox::execute_spawn_local(spawn, execroot, fs)
    }
}

// ---- `Spawns.*` execution-requirement predicates -------------------------------------------

fn has(spawn: &Spawn, key: &str) -> bool {
    spawn.execution_info.contains_key(key)
}

/// `Spawns.mayBeCached`.
pub fn may_be_cached(spawn: &Spawn) -> bool {
    !has(spawn, "no-cache") && !has(spawn, "local")
}
/// `Spawns.mayBeCachedRemotely` (`!no-cache && !no-remote-cache && !no-remote && !local`).
pub fn may_be_cached_remotely(spawn: &Spawn) -> bool {
    may_be_cached(spawn)
        && !has(spawn, "no-remote-cache")
        && !has(spawn, "no-remote")
        && !has(spawn, "local")
}
/// `Spawns.mayBeExecutedRemotely`.
pub fn may_be_executed_remotely(spawn: &Spawn) -> bool {
    !has(spawn, "no-remote") && !has(spawn, "no-remote-exec") && !has(spawn, "local")
}

const TREE_OUTPUT_PREFIX: &str = "zel-tree-output:";

/// Marks `path` (relative to the exec root) as a directory (tree artifact) output of `spawn`.
pub fn mark_tree_output(spawn: &mut Spawn, path: &str) {
    spawn
        .execution_info
        .insert(format!("{TREE_OUTPUT_PREFIX}{path}"), "1".into());
}

fn tree_outputs(spawn: &Spawn) -> Vec<String> {
    let mut out: Vec<String> = spawn
        .execution_info
        .keys()
        .filter_map(|k| k.strip_prefix(TREE_OUTPUT_PREFIX).map(str::to_string))
        .collect();
    for d in &spawn.output_dirs {
        let s = d.path_string().to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

// ---- `--experimental_remote_scrubbing_config` (`scrubber/ConfigParser.java`) ----------------

#[derive(Debug)]
struct CompiledArgReplacement {
    source: Regex,
    target: String,
}

#[derive(Debug)]
struct CompiledScrubRule {
    kind: Option<Regex>,
    label: Option<Regex>,
    mnemonic: Option<Regex>,
    match_tools: bool,
    omitted_inputs: Vec<Regex>,
    arg_replacements: Vec<CompiledArgReplacement>,
    salt: String,
}

#[derive(Debug, Default)]
struct Scrubber {
    rules: Vec<CompiledScrubRule>,
}

impl Scrubber {
    fn from_path(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            format!(
                "Failed to read --experimental_remote_scrubbing_config {}: {e}",
                path.display()
            )
        })?;
        Self::parse_textproto(&text).map_err(|e| {
            format!(
                "Failed to parse --experimental_remote_scrubbing_config {}: {e}",
                path.display()
            )
        })
    }

    fn parse_textproto(input: &str) -> Result<Self, String> {
        let mut p = TextProtoScanner::new(input);
        let mut rules = Vec::new();
        while let Some(ident) = p.next_ident()? {
            if ident != "rules" {
                return Err(format!("unknown top-level field `{ident}`"));
            }
            p.skip_optional_colon();
            let open = p.expect_block_open()?;
            rules.push(parse_scrub_rule(&mut p, close_delim(open))?);
        }
        Ok(Self { rules })
    }

    /// Evaluates rules in reverse order and returns the last matching rule.
    fn match_spawn(&self, spawn: &Spawn) -> Option<&CompiledScrubRule> {
        let target_kind = spawn
            .execution_info
            .get("target-kind")
            .map(String::as_str)
            .unwrap_or("");
        let for_tool = spawn
            .execution_info
            .get("for-tool")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        self.rules.iter().rev().find(|r| {
            if for_tool && !r.match_tools {
                return false;
            }
            if let Some(re) = &r.kind {
                if !re.is_match(target_kind) {
                    return false;
                }
            }
            if let Some(re) = &r.label {
                if !re.is_match(&spawn.owner_label) {
                    return false;
                }
            }
            if let Some(re) = &r.mnemonic {
                if !re.is_match(&spawn.mnemonic) {
                    return false;
                }
            }
            true
        })
    }
}

impl CompiledScrubRule {
    fn omits_input(&self, path: &str) -> bool {
        self.omitted_inputs.iter().any(|re| re.is_match(path))
    }

    fn scrub_arg(&self, arg: &str) -> String {
        let mut cur = arg.to_string();
        for rep in &self.arg_replacements {
            cur = rep.source.replace_all(&cur, &rep.target);
        }
        cur
    }
}

fn compile_full_match_regex(pat: &str) -> Result<Regex, String> {
    Regex::new(&format!("(?s)^(?:{pat})$")).map_err(|e| format!("invalid regex `{pat}`: {e}"))
}

fn close_delim(open: u8) -> u8 {
    if open == b'<' {
        b'>'
    } else {
        b'}'
    }
}

fn parse_scrub_rule(p: &mut TextProtoScanner<'_>, end: u8) -> Result<CompiledScrubRule, String> {
    let mut kind = None;
    let mut label = None;
    let mut mnemonic = None;
    let mut match_tools = false;
    let mut omitted_inputs = Vec::new();
    let mut arg_replacements = Vec::new();
    let mut salt = String::new();

    while !p.consume_char(end) {
        let field = p
            .next_ident()?
            .ok_or_else(|| "unexpected EOF in `rules` block".to_string())?;
        p.skip_optional_colon();
        match field.as_str() {
            "matcher" => {
                let open = p.expect_block_open()?;
                let c = close_delim(open);
                while !p.consume_char(c) {
                    let mf = p
                        .next_ident()?
                        .ok_or_else(|| "unexpected EOF in `matcher` block".to_string())?;
                    p.skip_optional_colon();
                    match mf.as_str() {
                        "kind" => {
                            let s = p.expect_string()?;
                            if !s.is_empty() {
                                kind = Some(compile_full_match_regex(&s)?);
                            }
                        }
                        "label" => {
                            let s = p.expect_string()?;
                            if !s.is_empty() {
                                label = Some(compile_full_match_regex(&s)?);
                            }
                        }
                        "mnemonic" => {
                            let s = p.expect_string()?;
                            if !s.is_empty() {
                                mnemonic = Some(compile_full_match_regex(&s)?);
                            }
                        }
                        "match_tools" => {
                            match_tools = p.expect_bool()?;
                        }
                        other => return Err(format!("unknown matcher field `{other}`")),
                    }
                }
            }
            "transform" => {
                let open = p.expect_block_open()?;
                let c = close_delim(open);
                while !p.consume_char(c) {
                    let tf = p
                        .next_ident()?
                        .ok_or_else(|| "unexpected EOF in `transform` block".to_string())?;
                    p.skip_optional_colon();
                    match tf.as_str() {
                        "omitted_inputs" => {
                            if p.consume_char(b'[') {
                                while !p.consume_char(b']') {
                                    let s = p.expect_string()?;
                                    omitted_inputs.push(compile_full_match_regex(&s)?);
                                    let _ = p.consume_char(b',');
                                }
                            } else {
                                let s = p.expect_string()?;
                                omitted_inputs.push(compile_full_match_regex(&s)?);
                            }
                        }
                        "arg_replacements" => {
                            let ro = p.expect_block_open()?;
                            let rc = close_delim(ro);
                            let mut source = String::new();
                            let mut target = String::new();
                            while !p.consume_char(rc) {
                                let rf = p.next_ident()?.ok_or_else(|| {
                                    "unexpected EOF in `arg_replacements`".to_string()
                                })?;
                                p.skip_optional_colon();
                                match rf.as_str() {
                                    "source" => source = p.expect_string()?,
                                    "target" => target = p.expect_string()?,
                                    other => {
                                        return Err(format!(
                                            "unknown arg_replacements field `{other}`"
                                        ))
                                    }
                                }
                            }
                            let re = Regex::new(&source)
                                .map_err(|e| format!("invalid regex `{source}`: {e}"))?;
                            arg_replacements.push(CompiledArgReplacement { source: re, target });
                        }
                        "salt" => {
                            salt = p.expect_string()?;
                        }
                        other => return Err(format!("unknown transform field `{other}`")),
                    }
                }
            }
            other => return Err(format!("unknown rule field `{other}`")),
        }
    }

    Ok(CompiledScrubRule {
        kind,
        label,
        mnemonic,
        match_tools,
        omitted_inputs,
        arg_replacements,
        salt,
    })
}

struct TextProtoScanner<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> TextProtoScanner<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            b: s.as_bytes(),
            i: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.i < self.b.len() {
            let c = self.b[self.i];
            if c.is_ascii_whitespace() || c == b',' || c == b';' {
                self.i += 1;
            } else if c == b'#' {
                while self.i < self.b.len() && self.b[self.i] != b'\n' {
                    self.i += 1;
                }
            } else {
                break;
            }
        }
    }

    fn consume_char(&mut self, ch: u8) -> bool {
        self.skip_ws();
        if self.i < self.b.len() && self.b[self.i] == ch {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn skip_optional_colon(&mut self) {
        let _ = self.consume_char(b':');
    }

    fn expect_block_open(&mut self) -> Result<u8, String> {
        self.skip_ws();
        if self.i < self.b.len() && (self.b[self.i] == b'{' || self.b[self.i] == b'<') {
            let ch = self.b[self.i];
            self.i += 1;
            Ok(ch)
        } else {
            Err("expected `{` or `<`".into())
        }
    }

    fn next_ident(&mut self) -> Result<Option<String>, String> {
        self.skip_ws();
        if self.i >= self.b.len() {
            return Ok(None);
        }
        let start = self.i;
        while self.i < self.b.len()
            && (self.b[self.i].is_ascii_alphanumeric() || self.b[self.i] == b'_')
        {
            self.i += 1;
        }
        if self.i == start {
            return Err(format!("unexpected character `{}`", self.b[self.i] as char));
        }
        Ok(Some(
            std::str::from_utf8(&self.b[start..self.i])
                .unwrap()
                .to_string(),
        ))
    }

    fn expect_bool(&mut self) -> Result<bool, String> {
        match self.next_ident()?.as_deref() {
            Some("true" | "True" | "1") => Ok(true),
            Some("false" | "False" | "0") => Ok(false),
            other => Err(format!("expected boolean, got {other:?}")),
        }
    }

    fn expect_string(&mut self) -> Result<String, String> {
        self.skip_ws();
        let mut out = Vec::new();
        let mut saw_any = false;
        while self.i < self.b.len() && (self.b[self.i] == b'"' || self.b[self.i] == b'\'') {
            saw_any = true;
            let quote = self.b[self.i];
            self.i += 1;
            while self.i < self.b.len() && self.b[self.i] != quote {
                if self.b[self.i] == b'\\' {
                    self.i += 1;
                    if self.i >= self.b.len() {
                        return Err("unterminated escape in string literal".into());
                    }
                    match self.b[self.i] {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'\\' => out.push(b'\\'),
                        b'"' => out.push(b'"'),
                        b'\'' => out.push(b'\''),
                        other => {
                            out.push(b'\\');
                            out.push(other);
                        }
                    }
                    self.i += 1;
                } else {
                    out.push(self.b[self.i]);
                    self.i += 1;
                }
            }
            if self.i >= self.b.len() {
                return Err("unterminated string literal".into());
            }
            self.i += 1;
            self.skip_ws();
        }
        if !saw_any {
            return Err("expected quoted string literal".into());
        }
        String::from_utf8(out).map_err(|e| format!("invalid UTF-8 in string literal: {e}"))
    }
}

// ---------------------------------------------------------------------------

/// Counters for the "N processes: ..." summary.
#[derive(Default)]
pub struct RemoteStats {
    pub disk_cache_hits: AtomicUsize,
    pub remote_cache_hits: AtomicUsize,
    pub remote_executions: AtomicUsize,
    pub local_executions: AtomicUsize,
    pub cache_uploads: AtomicUsize,
    pub bytes_downloaded: AtomicUsize,
    pub fallbacks: AtomicUsize,
}

impl RemoteStats {
    /// `INFO: N processes: ...`-style summary (Bazel's SpawnStats output).
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        for (n, label) in [
            (
                self.disk_cache_hits.load(Ordering::SeqCst),
                "disk cache hit",
            ),
            (
                self.remote_cache_hits.load(Ordering::SeqCst),
                "remote cache hit",
            ),
            (self.remote_executions.load(Ordering::SeqCst), "remote"),
            (self.local_executions.load(Ordering::SeqCst), "local"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {label}"));
            }
        }
        let total: usize = [
            &self.disk_cache_hits,
            &self.remote_cache_hits,
            &self.remote_executions,
            &self.local_executions,
        ]
        .iter()
        .map(|c| c.load(Ordering::SeqCst))
        .sum();
        format!(
            "{total} process{}: {}",
            if total == 1 { "" } else { "es" },
            parts.join(", ")
        )
    }
}

#[derive(Debug)]
pub struct MaterializeError {
    pub message: String,
    pub lost_path: Option<String>,
}

/// An in-flight execution of an action key; later concurrent spawns with the same key wait for
/// it to finish (and upload its result) instead of executing again.
struct InFlight {
    /// Set once the first spawn missed the cache and is really executing (its result will be
    /// uploaded); waiters only count as `deduplicated` in that case.
    executed: std::sync::atomic::AtomicBool,
    done: Mutex<bool>,
    cv: std::sync::Condvar,
}

/// Registers the first execution of an action key; dropping it (after the result was uploaded
/// or the execution failed) wakes up the deduplicated waiters.
struct InFlightGuard<'a> {
    runner: &'a RemoteSpawnRunner,
    key: String,
    entry: Arc<InFlight>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        {
            let mut map = self.runner.in_flight.lock().unwrap();
            if map
                .get(&self.key)
                .is_some_and(|e| Arc::ptr_eq(e, &self.entry))
            {
                map.remove(&self.key);
            }
        }
        *self.entry.done.lock().unwrap() = true;
        self.entry.cv.notify_all();
    }
}

struct RemoteAction {
    command_bytes: Vec<u8>,
    action_bytes: Vec<u8>,
    action_digest: Digest,
    command_digest: Digest,
    tree: MerkleTree,
    meta: ActionMeta,
    scrubbed: bool,
}

impl RemoteAction {
    /// All positive-size blobs the executor/cache needs: input tree + command + action.
    fn all_blobs(&self) -> BTreeMap<Digest, BlobSource> {
        let mut b = self.tree.all_blobs();
        if self.command_digest.size_bytes > 0 {
            b.insert(
                self.command_digest.clone(),
                BlobSource::Bytes(self.command_bytes.clone()),
            );
        }
        if self.action_digest.size_bytes > 0 {
            b.insert(
                self.action_digest.clone(),
                BlobSource::Bytes(self.action_bytes.clone()),
            );
        }
        b
    }
}

enum CacheHit {
    Disk(ActionResult),
    Remote(ActionResult),
}

/// A remote-only output as stored in the persisted action cache: its digest and the time (Unix
/// epoch milliseconds) until which the remote cache is trusted to still hold it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedRemoteOutput {
    pub hash: String,
    pub size_bytes: i64,
    pub executable: bool,
    pub expires_at_ms: u64,
}

fn epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The remote-only outputs of the last finished build of this server (see
/// [`RemoteSpawnRunner::carry_outputs`]).
struct CarriedOutputs {
    scope: String,
    outputs: BTreeMap<String, RemoteOutput>,
}

static CARRIED_OUTPUTS: Mutex<Option<CarriedOutputs>> = Mutex::new(None);

/// Forgets the remote-only outputs carried between builds (`clean`, `clean --expunge`).
pub fn clear_carried_remote_outputs() {
    *CARRIED_OUTPUTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

pub struct RemoteSpawnRunner {
    pub opts: RemoteOptions,
    client: Option<Arc<ReapiClient>>,
    http_cache: Option<Arc<HttpCacheClient>>,
    disk: Option<DiskCache>,
    pub(crate) merkle: MerkleTreeComputer,
    scrubber: Scrubber,
    download_regexes: Vec<Regex>,
    fallback: Arc<dyn SpawnRunner>,
    lazy: Arc<RwLock<BTreeMap<String, RemoteOutput>>>,
    lease_extension: crate::lease_extension::LeaseExtension,
    output_service: std::sync::OnceLock<crate::output_service::OutputServiceSession>,
    toplevel_paths: Mutex<HashSet<String>>,
    skip_download: Mutex<HashSet<String>>,
    /// Action keys whose first execution is still running (`RemoteSpawnCache.inFlightExecutions`).
    in_flight: Mutex<HashMap<String, Arc<InFlight>>>,
    command_mode: Mutex<Option<String>>,
    warnings: Mutex<Vec<String>>,
    pub stats: RemoteStats,
}

impl RemoteSpawnRunner {
    /// Builds the runner from parsed options (`RemoteModule.beforeCommand` equivalent):
    /// opens the disk cache, connects the REAPI or HTTP REST cache client, and checks server
    /// capabilities.
    pub fn from_options(
        opts: RemoteOptions,
        invocation_id: &str,
        fallback: Arc<dyn SpawnRunner>,
    ) -> Result<Self, String> {
        let http_cache = {
            let _span = zel_util::phase_timing::span("remote_setup:build_http_cache");
            opts.build_http_cache()?
        };
        let client = if http_cache.is_some() {
            None
        } else {
            let _span = zel_util::phase_timing::span("remote_setup:build_client");
            opts.build_client(invocation_id)?.map(Arc::new)
        };
        Self::with_backends(opts, client, http_cache, fallback)
    }

    pub fn new(
        opts: RemoteOptions,
        client: Option<Arc<ReapiClient>>,
        fallback: Arc<dyn SpawnRunner>,
    ) -> Result<Self, String> {
        Self::with_backends(opts, client, None, fallback)
    }

    pub fn with_http_cache(
        opts: RemoteOptions,
        http_cache: Option<Arc<HttpCacheClient>>,
        fallback: Arc<dyn SpawnRunner>,
    ) -> Result<Self, String> {
        Self::with_backends(opts, None, http_cache, fallback)
    }

    fn with_backends(
        opts: RemoteOptions,
        client: Option<Arc<ReapiClient>>,
        http_cache: Option<Arc<HttpCacheClient>>,
        fallback: Arc<dyn SpawnRunner>,
    ) -> Result<Self, String> {
        let disk = match &opts.disk_cache {
            Some(p) => {
                let _span = zel_util::phase_timing::span("remote_setup:open_disk_cache");
                Some(
                    DiskCache::open(Path::new(p), opts.digest_fn, true)
                        .map_err(|e| format!("Failed to open disk cache {p}: {e}"))?,
                )
            }
            None => None,
        };
        let scrubber = match &opts.scrubbing_config {
            Some(p) => Scrubber::from_path(Path::new(p))?,
            None => Scrubber::default(),
        };
        let mut download_regexes = Vec::with_capacity(opts.download_regex.len());
        for pat in &opts.download_regex {
            let re = Regex::new(&format!("(?s)^(?:{pat})$"))
                .map_err(|e| format!("Invalid --remote_download_regex '{pat}': {e}"))?;
            download_regexes.push(re);
        }
        let mut warnings = Vec::new();
        if let Some(c) = &client {
            let _span = zel_util::phase_timing::span("remote_setup:check_compatibility");
            let need_exec = c.executor.is_some();
            c.check_compatibility(need_exec)
                .map_err(|e| e.to_string())?;
            warnings.extend(c.take_warnings());
        }
        if let Some(hc) = &http_cache {
            warnings.extend(hc.take_warnings());
        }
        Ok(Self {
            merkle: MerkleTreeComputer::new(opts.digest_fn),
            opts,
            client,
            http_cache,
            disk,
            scrubber,
            download_regexes,
            fallback,
            lazy: Arc::new(RwLock::new(BTreeMap::new())),
            lease_extension: Default::default(),
            output_service: std::sync::OnceLock::new(),
            toplevel_paths: Mutex::new(HashSet::new()),
            skip_download: Mutex::new(HashSet::new()),
            in_flight: Mutex::new(HashMap::new()),
            command_mode: Mutex::new(None),
            warnings: Mutex::new(warnings),
            stats: RemoteStats::default(),
        })
    }

    /// `StartBuild` on the configured output service (no-op without
    /// `--experimental_remote_output_service`): mounts the service's output tree at
    /// `<execroot>/bazel-out` and drops remote-output metadata the service reports as modified.
    /// Returns the mounted directory.
    pub fn start_output_service(
        &self,
        execroot: &Path,
        invocation_id: &str,
    ) -> Result<Option<PathBuf>, String> {
        let Some(service) = self.opts.build_output_service()? else {
            return Ok(None);
        };
        let output_base_id = execroot
            .parent()
            .and_then(Path::parent)
            .unwrap_or(execroot)
            .to_string_lossy()
            .into_owned();
        let output_base_id = self.opts.digest_fn.hash(output_base_id.as_bytes());
        let (session, modified) = crate::output_service::OutputServiceSession::start(
            service,
            &self.opts,
            invocation_id,
            &output_base_id,
        )
        .map_err(|e| format!("Bazel output service StartBuild failed: {e}"))?;
        crate::output_service::mount_output_tree(execroot, session.output_path())?;
        {
            let mut lazy = self.lazy.write().unwrap();
            for prefix in modified {
                let prefix = format!(
                    "{}/{}",
                    crate::output_service::OUTPUT_TREE_LINK,
                    prefix.trim_matches('/')
                );
                let prefix = prefix.trim_end_matches('/').to_string();
                let children = format!("{prefix}/");
                let nested: Vec<String> = crate::action_filesystem::entries_under(&lazy, &children)
                    .map(|(k, _)| k.clone())
                    .collect();
                lazy.remove(&prefix);
                for k in nested {
                    lazy.remove(&k);
                }
            }
        }
        let path = session.output_path().to_path_buf();
        self.output_service
            .set(session)
            .map_err(|_| "Output service already started".to_string())?;
        Ok(Some(path))
    }

    /// Whether an output-service session is mounted for this build.
    pub fn output_service_active(&self) -> bool {
        self.output_service.get().is_some()
    }

    /// Stages and finalizes every output known only by digest, then `FinalizeBuild`.
    /// No-op unless [`Self::start_output_service`] started a session.
    pub fn finalize_output_service(&self, build_successful: bool) -> Result<(), String> {
        let Some(session) = self.output_service.get() else {
            return Ok(());
        };
        let prefix = format!("{}/", crate::output_service::OUTPUT_TREE_LINK);
        let mut files: Vec<(String, Digest)> = self
            .lazy
            .read()
            .unwrap()
            .iter()
            .filter_map(|(key, output)| {
                key.strip_prefix(&prefix)
                    .map(|rel| (rel.to_string(), output.digest.clone()))
            })
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        session
            .finalize(&files, build_successful)
            .map_err(|e| format!("Bazel output service finalization failed: {e}"))
    }

    pub fn client(&self) -> Option<&Arc<ReapiClient>> {
        self.client.as_ref()
    }

    pub fn close(&self) {
        if let Some(c) = &self.client {
            c.close();
        }
    }

    pub fn take_warnings(&self) -> Vec<String> {
        let mut out = std::mem::take(&mut *self.warnings.lock().unwrap());
        if let Some(c) = &self.client {
            out.extend(c.take_warnings());
        }
        if let Some(hc) = &self.http_cache {
            out.extend(hc.take_warnings());
        }
        out
    }

    pub fn warn(&self, w: String) {
        self.warnings.lock().unwrap().push(w);
    }

    pub fn set_command_mode(&self, cmd: &str) {
        *self.command_mode.lock().unwrap() = Some(cmd.to_string());
    }

    pub fn mark_toplevel_outputs(&self, paths: impl IntoIterator<Item = String>) {
        self.toplevel_paths.lock().unwrap().extend(paths);
    }

    pub fn skip_download_outputs(&self, paths: impl IntoIterator<Item = String>) {
        self.skip_download.lock().unwrap().extend(paths);
    }

    pub fn is_scrubbed(&self, spawn: &Spawn) -> bool {
        self.scrubber.match_spawn(spawn).is_some()
    }

    fn exec_remotely_enabled(&self) -> bool {
        self.client
            .as_ref()
            .map(|c| c.executor.is_some())
            .unwrap_or(false)
    }

    fn has_remote_cache(&self) -> bool {
        self.client.is_some() || self.http_cache.is_some()
    }

    /// A disk cache or remote cache is configured (`RemoteSpawnCache` has something to consult).
    pub fn has_cache(&self) -> bool {
        self.has_remote_cache() || self.disk.is_some()
    }

    /// Whether the exec-root-relative `path` (or a child under `path/` for a tree artifact) is
    /// known by remote metadata (`RemoteActionFileSystem.exists`), independent of TTL.
    pub fn is_pending_output(&self, path: &str) -> bool {
        let lazy = self.lazy.read().unwrap();
        if lazy.contains_key(path) {
            return true;
        }
        let prefix = format!("{path}/");
        let found = crate::action_filesystem::entries_under(&lazy, &prefix)
            .next()
            .is_some();
        found
    }

    /// Returns `(digest_hash, ttl_valid)` for an unmaterialized regular-file output at `path`
    /// (`RemoteActionFileSystem.statIfFound` + `RemoteOutputChecker.shouldTrustMetadata`).
    pub fn remote_file_entry(&self, path: &str) -> Option<(String, bool)> {
        let now = Instant::now();
        self.lazy
            .read()
            .unwrap()
            .get(path)
            .map(|o| (o.digest.hash.clone(), now < o.expires_at))
    }

    /// Returns `(tree_relative_path, digest_hash, ttl_valid)` for all unmaterialized remote files
    /// nested under directory `path/` (`RemoteActionFileSystem.getDirectoryContents`).
    pub fn remote_tree_entries(&self, path: &str) -> Vec<(String, String, bool)> {
        let now = Instant::now();
        let prefix = format!("{path}/");
        let lazy = self.lazy.read().unwrap();
        crate::action_filesystem::entries_under(&lazy, &prefix)
            .map(|(k, o)| {
                (
                    k[prefix.len()..].to_string(),
                    o.digest.hash.clone(),
                    now < o.expires_at,
                )
            })
            .collect()
    }

    /// The remote-only outputs at or under the exec-root-relative `paths` in the form stored in
    /// the persisted action cache (`ActionCache.Entry.outputFile/outputTrees` with their
    /// expiration time).
    pub fn persisted_remote_outputs<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> BTreeMap<String, PersistedRemoteOutput> {
        let paths: Vec<(&str, String)> = paths.into_iter().map(|p| (p, format!("{p}/"))).collect();
        let (now, now_ms) = (Instant::now(), epoch_millis());
        let lazy = self.lazy.read().unwrap();
        let mut out = BTreeMap::new();
        for (k, o) in lazy.iter() {
            if paths
                .iter()
                .any(|(p, prefix)| k == p || k.starts_with(prefix.as_str()))
            {
                let remaining = o.expires_at.saturating_duration_since(now).as_millis() as u64;
                out.insert(
                    k.clone(),
                    PersistedRemoteOutput {
                        hash: o.digest.hash.clone(),
                        size_bytes: o.digest.size_bytes,
                        executable: o.executable,
                        expires_at_ms: now_ms + remaining,
                    },
                );
            }
        }
        out
    }

    /// Re-learns outputs recorded in the persisted action cache by an earlier server (or run) that
    /// are not on disk, as long as their lease has not expired (`ActionCacheChecker` trusting a
    /// `RemoteFileArtifactValue` with a future expiration time). Existing entries are kept.
    /// Returns how many outputs were restored.
    pub fn restore_remote_outputs(
        &self,
        entries: &BTreeMap<String, PersistedRemoteOutput>,
    ) -> usize {
        let (now, now_ms) = (Instant::now(), epoch_millis());
        let mut restored = 0;
        {
            let mut lazy = self.lazy.write().unwrap();
            for (path, o) in entries {
                if o.expires_at_ms <= now_ms || lazy.contains_key(path) {
                    continue;
                }
                lazy.insert(
                    path.clone(),
                    RemoteOutput {
                        digest: Digest {
                            hash: o.hash.clone(),
                            size_bytes: o.size_bytes,
                        },
                        executable: o.executable,
                        expires_at: now
                            + std::time::Duration::from_millis(o.expires_at_ms - now_ms),
                    },
                );
                restored += 1;
            }
        }
        // `LeaseService`: restored outputs are known to the build, so their leases are extended
        // right away.
        if restored > 0 && self.opts.remote_cache_lease_extension {
            if let Some(client) = &self.client {
                self.lease_extension.start(
                    self.lazy.clone(),
                    client.clone(),
                    self.opts.remote_cache_ttl,
                );
            }
        }
        restored
    }

    /// What identifies the build state remote output metadata belongs to: the output base and
    /// every remote option (cache endpoint, instance, TTL, ...). Metadata is only carried to a
    /// build with the same scope.
    fn carry_scope(&self, execroot: &Path) -> String {
        // Per-command state (request id, shared log sink, circuit breaker) is not part of what
        // the metadata depends on.
        let mut opts = self.opts.clone();
        opts.build_request_id = None;
        opts.circuit_breaker = None;
        opts.grpc_log_sink = Default::default();
        format!("{}\0{:?}", execroot.display(), opts)
    }

    /// Start of a build: re-adopts the remote-only outputs the previous build of this server left
    /// behind (Bazel keeps them in the Skyframe graph between builds), unless their lease has
    /// expired. Anything doubtful is simply not adopted: the persisted action cache re-teaches
    /// the runner when each action is checked. The carried state is always taken, so a build that
    /// is interrupted before it finishes leaves nothing for the next one to trust.
    /// Returns how many outputs were adopted.
    pub fn adopt_carried_outputs(&self, execroot: &Path) -> usize {
        let carried = CARRIED_OUTPUTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(carried) = carried else { return 0 };
        if self.output_service_active() || carried.scope != self.carry_scope(execroot) {
            return 0;
        }
        let now = Instant::now();
        let mut adopted = 0;
        {
            let mut lazy = self.lazy.write().unwrap();
            for (path, o) in carried.outputs {
                if o.expires_at <= now || lazy.contains_key(&path) {
                    continue;
                }
                lazy.insert(path, o);
                adopted += 1;
            }
        }
        if adopted > 0 && self.opts.remote_cache_lease_extension {
            if let Some(client) = &self.client {
                self.lease_extension.start(
                    self.lazy.clone(),
                    client.clone(),
                    self.opts.remote_cache_ttl,
                );
            }
        }
        adopted
    }

    /// End of a build: keeps the remote-only outputs for the next build of this server, when this
    /// one succeeded. After a failure nothing is kept (what failed actions left is not trusted).
    pub fn carry_outputs(&self, execroot: &Path, build_successful: bool) {
        if !build_successful || self.output_service_active() {
            *CARRIED_OUTPUTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return;
        }
        let outputs = self.lazy.read().unwrap().clone();
        *CARRIED_OUTPUTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CarriedOutputs {
            scope: self.carry_scope(execroot),
            outputs,
        });
    }

    /// Whether the output at the exec-root-relative `path` (or, for a tree artifact, a file in it)
    /// is known only by digest.
    pub fn has_remote_only_output(&self, path: &str, is_tree: bool) -> bool {
        let lazy = self.lazy.read().unwrap();
        lazy.contains_key(path) || (is_tree && Self::any_below(&lazy, path))
    }

    /// Whether the file at `path` is known only by digest and its lease is still good. A
    /// directory is never vouched for: files whose lease ran out are forgotten, so what is left
    /// below it says nothing about them.
    pub fn remote_lease_valid(&self, path: &str) -> bool {
        let now = Instant::now();
        self.lazy
            .read()
            .unwrap()
            .get(path)
            .is_some_and(|o| now < o.expires_at)
    }

    /// Whether the lease of some file known only by digest has run out.
    pub fn any_remote_lease_expired(&self) -> bool {
        let now = Instant::now();
        self.lazy
            .read()
            .unwrap()
            .values()
            .any(|o| now >= o.expires_at)
    }

    /// Whether the lease of some file known only by digest below the directory `dir` has run out.
    pub fn remote_lease_expired_below(&self, dir: &str) -> bool {
        let now = Instant::now();
        let lazy = self.lazy.read().unwrap();
        if lazy.is_empty() {
            return false;
        }
        let prefix = format!("{dir}/");
        lazy.range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .any(|(_, o)| now >= o.expires_at)
    }

    /// Whether some file below the directory `dir` is known only by digest
    /// (`remote_tree_entries` would return something).
    pub fn has_remote_tree_entries(&self, dir: &str) -> bool {
        Self::any_below(&self.lazy.read().unwrap(), dir)
    }

    fn any_below(lazy: &BTreeMap<String, RemoteOutput>, dir: &str) -> bool {
        if lazy.is_empty() {
            return false;
        }
        let prefix = format!("{dir}/");
        lazy.range(prefix.clone()..)
            .next()
            .is_some_and(|(k, _)| k.starts_with(&prefix))
    }

    /// Number of outputs currently known only by digest (not downloaded).
    pub fn pending_remote_outputs(&self) -> usize {
        self.lazy.read().unwrap().len()
    }

    // ------------------------------------------------------------------- remote backend dispatch

    fn remote_supports_update(&self) -> bool {
        if let Some(c) = &self.client {
            c.remote_cache_supports_update()
        } else {
            self.http_cache.is_some()
        }
    }

    fn allows_absolute_symlinks(&self) -> bool {
        self.client
            .as_ref()
            .map(|c| c.allows_absolute_symlinks())
            .unwrap_or(false)
    }

    fn remote_get_action_result(
        &self,
        action_digest: &Digest,
        meta: &ActionMeta,
    ) -> Result<Option<ActionResult>, RemoteError> {
        if let Some(c) = &self.client {
            c.get_action_result(action_digest, meta)
        } else if let Some(hc) = &self.http_cache {
            hc.get_action_result(action_digest)
        } else {
            Ok(None)
        }
    }

    fn remote_download_blob(&self, d: &Digest, meta: &ActionMeta) -> Result<Vec<u8>, RemoteError> {
        if let Some(c) = &self.client {
            c.download_blob(d, meta)
        } else if let Some(hc) = &self.http_cache {
            hc.download_blob(d)
        } else {
            Err(RemoteError::NotFound)
        }
    }

    fn remote_upload_action_result(
        &self,
        action_digest: &Digest,
        ar: &ActionResult,
        blobs: &BTreeMap<Digest, BlobSource>,
        meta: &ActionMeta,
    ) -> Result<(), RemoteError> {
        if let Some(c) = &self.client {
            c.ensure_blobs_present(blobs, meta)?;
            c.update_action_result(action_digest, ar, meta)
        } else if let Some(hc) = &self.http_cache {
            for (d, src) in blobs {
                if d.size_bytes > 0 {
                    let bytes = src.read()?;
                    hc.upload_blob(d, &bytes)?;
                }
            }
            hc.update_action_result(action_digest, ar)
        } else {
            Ok(())
        }
    }

    // ------------------------------------------------------------------- action building

    fn collect_inputs(
        &self,
        spawn: &Spawn,
        execroot: &Path,
        scrub_rule: Option<&CompiledScrubRule>,
    ) -> Result<(Vec<MerkleInput>, Vec<crate::merkle::Graft>), ActionBuildError> {
        // The read side is held for the whole walk of the inputs, which can take long enough for
        // a writer to queue and every other reader to wait behind it; with no remote metadata
        // there is nothing to look up and no lock to hold.
        static NO_LAZY: BTreeMap<String, RemoteOutput> = BTreeMap::new();
        let guard;
        let lazy: &BTreeMap<String, RemoteOutput> = if self.lazy.read().unwrap().is_empty() {
            &NO_LAZY
        } else {
            guard = self.lazy.read().unwrap();
            &guard
        };
        let mut out = Vec::new();
        let mut grafts: Vec<crate::merkle::Graft> = Vec::new();
        // Tools are listed by file (node properties, worker key), so their directories are
        // always expanded; so is everything when inputs are renamed.
        let tool_paths: Vec<String> = if spawn.path_mapper.is_noop() {
            spawn
                .tool_inputs
                .iter()
                .map(|p| p.path_string().to_string())
                .chain(
                    spawn
                        .tool_tree_inputs
                        .keys()
                        .map(|p| p.path_string().to_string()),
                )
                .collect()
        } else {
            Vec::new()
        };
        let may_graft = |rel: &str| {
            spawn.path_mapper.is_noop()
                && !tool_paths.iter().any(|t| {
                    t == rel
                        || t.strip_prefix(rel).is_some_and(|r| r.starts_with('/'))
                        || rel
                            .strip_prefix(t.as_str())
                            .is_some_and(|r| r.starts_with('/'))
                })
        };
        let mut missing = Vec::new();
        // The inputs that are named as such, to leave out of the declared output directories
        // staged as empty ones (only looked at when there are any).
        let has_tree_outputs = !tree_outputs(spawn).is_empty();
        let mut covered_roots: HashSet<String> = HashSet::new();
        let symlink_inputs: HashSet<&str> = spawn
            .symlink_inputs
            .iter()
            .map(zel_vfs::PathFragment::path_string)
            .collect();
        for inp in &spawn.inputs {
            let rel = inp.path_string().to_string();
            if scrub_rule.is_some_and(|r| r.omits_input(&rel)) {
                continue;
            }
            if has_tree_outputs {
                covered_roots.insert(rel.clone());
            }
            if lazy.is_empty() {
                // No remote outputs are held back: nothing to look up for this input.
            } else if let Some(r) = lazy.get(&rel) {
                out.push(MerkleInput {
                    path: rel,
                    kind: InputKind::Remote {
                        digest: r.digest.clone(),
                        executable: INPUT_FILES_ARE_EXECUTABLE,
                    },
                    node_properties: None,
                });
                continue;
            }
            // Lazy outputs nested under a directory input.
            let prefix = if lazy.is_empty() {
                String::new()
            } else {
                format!("{rel}/")
            };
            let mut had_nested = false;
            for (k, r) in crate::action_filesystem::entries_under(lazy, &prefix) {
                if scrub_rule.is_some_and(|sr| sr.omits_input(k)) {
                    continue;
                }
                had_nested = true;
                out.push(MerkleInput {
                    path: k.clone(),
                    kind: InputKind::Remote {
                        digest: r.digest.clone(),
                        executable: INPUT_FILES_ARE_EXECUTABLE,
                    },
                    node_properties: None,
                });
            }
            let full = execroot.join(&rel);
            if symlink_inputs.contains(rel.as_str()) {
                match std::fs::read_link(&full) {
                    Ok(target) => {
                        let norm_target = crate::merkle::normalize_read_link_target(&target);
                        out.push(MerkleInput::symlink(&rel, &norm_target));
                        continue;
                    }
                    Err(_) => {
                        missing.push(rel);
                        continue;
                    }
                }
            }
            if self.merkle.is_trusted_file(&full) {
                out.push(MerkleInput::file(&rel, full, INPUT_FILES_ARE_EXECUTABLE));
                continue;
            }
            // A directory walked before, with nothing since that could have changed it.
            let reusable = scrub_rule.is_none() && !had_nested;
            if reusable {
                if let Some(files) = self.merkle.cached_dir_files(&full, &rel) {
                    if may_graft(&rel) {
                        grafts.push(crate::merkle::Graft { rel, walk: files });
                    } else {
                        out.extend(files.files.iter().cloned());
                    }
                    continue;
                }
            }
            match std::fs::metadata(&full) {
                Ok(md) if md.is_dir() => {
                    let mut ancestors = crate::merkle::AncestorDirs::for_root(&full)
                        .map_err(ActionBuildError::Io)?;
                    let first = out.len();
                    expand_dir(&full, &rel, &mut out, lazy, scrub_rule, &mut ancestors)
                        .map_err(ActionBuildError::Io)?;
                    if reusable
                        && !ancestors.saw_link
                        // Remote outputs not yet written could appear at what a link leads to.
                        && (ancestors.link_targets.is_empty() || lazy.is_empty())
                        && crate::action_filesystem::entries_under(lazy, &format!("{rel}/"))
                            .next()
                            .is_none()
                    {
                        self.merkle.remember_dir_files(
                            &full,
                            &rel,
                            out[first..].to_vec(),
                            std::mem::take(&mut ancestors.link_targets),
                        );
                    }
                }
                Ok(_) => {
                    out.push(MerkleInput::file(&rel, full, INPUT_FILES_ARE_EXECUTABLE));
                }
                Err(_) if had_nested => {}
                Err(_) => missing.push(rel),
            }
        }
        // Declared output directories (tree artifacts) are staged as empty directories in the
        // input Merkle tree (`MerkleTreeComputer.buildForSpawn`).
        for tree_out in tree_outputs(spawn) {
            let under = format!("{tree_out}/");
            let is_input = |i: &MerkleInput| i.path == tree_out || i.path.starts_with(&under);
            // Files of a grafted directory count too (looked at only where the paths meet).
            let in_graft = |g: &crate::merkle::Graft| {
                (tree_out == g.rel
                    || tree_out.starts_with(&format!("{}/", g.rel))
                    || g.rel.starts_with(&under))
                    && g.walk.files.iter().any(is_input)
            };
            if !covered_roots.contains(&tree_out)
                && !out.iter().any(is_input)
                && !grafts.iter().any(in_graft)
            {
                out.push(MerkleInput::empty_dir(&tree_out));
            }
        }
        if !missing.is_empty() {
            return Err(ActionBuildError::MissingInputs(missing));
        }
        if !spawn.path_mapper.is_noop() {
            // Config-stripped paths: virtual inputs (rewritten parameter files) are part of the
            // input tree, and every input is staged at its mapped path. Colliding inputs were
            // checked to be identical when the mapper was created, so duplicates are dropped.
            for v in &spawn.virtual_inputs {
                let data = v.bytes().map_err(ActionBuildError::Io)?;
                let executable = matches!(
                    v,
                    zel_sandbox::VirtualInput::Bytes {
                        executable: true,
                        ..
                    } | zel_sandbox::VirtualInput::Path {
                        executable: true,
                        ..
                    }
                );
                out.push(MerkleInput::bytes(
                    v.exec_path().path_string(),
                    data,
                    executable,
                ));
            }
            let mut seen = HashSet::new();
            out.retain_mut(|i| {
                i.path = map_exec_path(&spawn.path_mapper, &i.path);
                seen.insert(i.path.clone())
            });
        }
        Ok((out, grafts))
    }

    /// `RemoteExecutionService.getToolSignature`: for worker-capable spawns with tools (and
    /// `--experimental_remote_mark_tool_inputs`), the persistent worker key and the tool paths.
    fn tool_signature(
        &self,
        spawn: &Spawn,
        inputs: &[MerkleInput],
    ) -> Result<Option<ToolSignature>, ActionBuildError> {
        use zel_sandbox::worker::{
            split_spawn_args, supports_workers, WorkerFilesHash, WorkerOptions,
        };
        if !self.opts.mark_tool_inputs
            || !supports_workers(&spawn.execution_info)
            || !spawn.has_tools()
        {
            return Ok(None);
        }
        // Hash the tool files from the already-collected inputs, so remote-only tools (known
        // only by digest) and directory tools (expanded into child files) are covered.
        let mut tool_paths: Vec<String> = spawn
            .tool_inputs
            .iter()
            .map(|p| spawn.path_mapper.map(p).path_string().to_string())
            .collect();
        tool_paths.extend(
            spawn
                .tool_tree_inputs
                .keys()
                .map(|p| spawn.path_mapper.map(p).path_string().to_string()),
        );
        let is_tool = |path: &str| {
            tool_paths.iter().any(|t| {
                path == t
                    || path
                        .strip_prefix(t.as_str())
                        .is_some_and(|r| r.starts_with('/'))
            })
        };
        // All kinds use the configured digest function, so the key doesn't depend on whether
        // a tool is present locally or known only by its remote digest.
        let hash_bytes =
            |b: &[u8]| zel_util::from_hex(&self.opts.digest_fn.digest(b).hash).unwrap_or_default();
        let mut files = BTreeMap::new();
        for i in inputs.iter().filter(|i| is_tool(&i.path)) {
            let digest = match &i.kind {
                InputKind::File { local, .. } => match std::fs::read(local) {
                    Ok(b) => hash_bytes(&b),
                    Err(_) => return Ok(None),
                },
                InputKind::Bytes { data, .. } => hash_bytes(data),
                InputKind::Remote { digest, .. } => {
                    zel_util::from_hex(&digest.hash).unwrap_or_default()
                }
                InputKind::Symlink { target } => hash_bytes(target.as_bytes()),
                InputKind::EmptyDirectory => continue,
            };
            files.insert(PathFragment::create(&i.path), digest);
        }
        if files.is_empty() {
            return Ok(None);
        }
        let combined =
            zel_util::from_hex(&WorkerFilesHash::get_combined_hash(&files)).unwrap_or_default();
        // A spawn that is not a well-formed worker request is simply not marked.
        let Ok((worker_args, _)) = split_spawn_args(spawn, &WorkerOptions::default()) else {
            return Ok(None);
        };
        // `computePersistentWorkerSignature`.
        let mut fp = zel_util::Fingerprint::new();
        fp.add_bytes(&combined);
        fp.add_strings(&worker_args);
        fp.add_string_map(&spawn.env);
        Ok(Some(ToolSignature {
            key: fp.hex_digest_and_reset(),
            tool_inputs: files.keys().map(|p| p.path_string().to_string()).collect(),
        }))
    }

    fn build_action(
        &self,
        spawn: &Spawn,
        execroot: &Path,
    ) -> Result<RemoteAction, ActionBuildError> {
        let scrub_rule = self.scrubber.match_spawn(spawn);
        let collect_span = zel_util::phase_timing::span("spawn.collect_inputs");
        let inputs = self.collect_inputs(spawn, execroot, scrub_rule);
        drop(collect_span);
        let (mut inputs, grafts) = inputs?;
        let tool_signature = self.tool_signature(spawn, &inputs)?;
        if let Some(sig) = &tool_signature {
            // `MerkleTreeComputer.TOOL_NODE_PROPERTIES`.
            let tool_props = NodeProperties {
                properties: vec![NodeProperty {
                    name: "bazel_tool_input".into(),
                    value: String::new(),
                }],
                ..Default::default()
            };
            for i in inputs
                .iter_mut()
                .filter(|i| sig.tool_inputs.contains(&i.path))
            {
                i.node_properties = Some(tool_props.clone());
            }
        }
        let merkle_span = zel_util::phase_timing::span("spawn.merkle_build");
        let tree = self.merkle.build_with_grafts(&inputs, &grafts);
        drop(merkle_span);
        let tree = tree.map_err(|e| ActionBuildError::MissingInputs(vec![e.to_string()]))?;
        let trees = tree_outputs(spawn);
        let out_dir_set: std::collections::BTreeSet<String> = spawn
            .output_dirs
            .iter()
            .map(|d| d.path_string().to_string())
            .chain(trees)
            .collect();
        let mut files: Vec<String> = Vec::new();
        let mut dirs: Vec<String> = Vec::new();
        for o in &spawn.outputs {
            let p = o.path_string().to_string();
            if out_dir_set.contains(&p) {
                dirs.push(map_exec_path(&spawn.path_mapper, &p))
            } else {
                files.push(map_exec_path(&spawn.path_mapper, &p))
            }
        }
        for d in out_dir_set {
            let d = map_exec_path(&spawn.path_mapper, &d);
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
        files.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        dirs.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        let use_paths = self
            .client
            .as_ref()
            .map(|c| c.supports_output_paths())
            .unwrap_or(true);
        let arguments: Vec<String> = match scrub_rule {
            Some(sr) => spawn.argv.iter().map(|a| sr.scrub_arg(a)).collect(),
            None => spawn.argv.clone(),
        };
        let mut env_vars: Vec<EnvironmentVariable> = spawn
            .env
            .iter()
            .map(|(k, v)| EnvironmentVariable {
                name: k.clone(),
                value: v.clone(),
            })
            .collect();
        env_vars.sort_by(|a, b| a.name.encode_utf16().cmp(b.name.encode_utf16()));
        let working_directory = spawn
            .execution_info
            .get("working-directory")
            .cloned()
            .unwrap_or_default();
        let mut command = Command {
            arguments,
            environment_variables: env_vars,
            working_directory,
            ..Default::default()
        };
        if use_paths {
            let mut all = files.clone();
            all.extend(dirs.clone());
            all.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            command.output_paths = all;
        } else {
            command.output_files = files;
            command.output_directories = dirs;
        }
        let mut props: BTreeMap<String, String> = self.opts.default_exec_properties.clone();
        for (k, v) in &spawn.execution_info {
            if let Some(name) = k.strip_prefix("exec-property:") {
                props.insert(name.to_string(), v.clone());
            }
        }
        if let Some(sig) = &tool_signature {
            // `PlatformProperties.PERSISTENT_WORKER_KEY` / `PERSISTENT_WORKER_PROTOCOL`.
            props.insert("persistentWorkerKey".into(), sig.key.clone());
            if let Some(p) = spawn.execution_info.get("requires-worker-protocol") {
                props.insert("persistentWorkerProtocol".into(), p.clone());
            }
        }
        let platform = if !props.is_empty() {
            let mut properties: Vec<PlatformProperty> = props
                .into_iter()
                .map(|(name, value)| PlatformProperty { name, value })
                .collect();
            // Sort by UTF-16 code units (Java String.compareTo).
            properties.sort_by(|a, b| a.name.encode_utf16().cmp(b.name.encode_utf16()));
            Some(Platform { properties })
        } else {
            None
        };
        command.platform = platform.clone();
        let command_bytes = command.encode_to_vec();
        let command_digest = self.opts.digest_fn.digest(&command_bytes);
        let salt = CacheSalt {
            may_be_executed_remotely: may_be_executed_remotely(spawn),
            workspace: spawn
                .execution_info
                .get("diff-workspace-cache")
                .cloned()
                .unwrap_or_default(),
            scrub_salt: scrub_rule.map(|sr| ScrubSalt {
                salt: sr.salt.clone(),
            }),
        }
        .encode_to_vec();
        // Bazel sets whole-second Duration (`Duration.fromSeconds(timeout.toSeconds())`), omitting
        // timeout when `<= 0`.
        let timeout = spawn
            .timeout_secs()
            .map(|s| s.floor() as i64)
            .filter(|&secs| secs > 0)
            .map(|seconds| Duration { seconds, nanos: 0 });
        let action = Action {
            command_digest: Some(command_digest.clone()),
            input_root_digest: Some(tree.root_digest.clone()),
            timeout,
            do_not_cache: !may_be_cached_remotely(spawn),
            salt,
            platform,
        };
        let action_bytes = action.encode_to_vec();
        let action_digest = self.opts.digest_fn.digest(&action_bytes);
        if let Some(dir) = std::env::var_os("ZEL_DUMP_ACTION_KEYS") {
            Self::dump_action_key(
                Path::new(&dir),
                spawn,
                &command,
                &action,
                &action_digest,
                &tree,
            );
        }
        Ok(RemoteAction {
            meta: ActionMeta {
                action_id: action_digest.hash.clone(),
                mnemonic: spawn.mnemonic.clone(),
                target_id: spawn.owner_label.clone(),
                cancel: None,
            },
            command_bytes,
            action_bytes,
            action_digest,
            command_digest,
            tree,
            scrubbed: scrub_rule.is_some(),
        })
    }

    // ------------------------------------------------------------------- cache reads

    /// `ZEL_DUMP_ACTION_KEYS=<dir>`: writes what makes up the key of every cacheable spawn
    /// (command line, environment, outputs, platform and the flat input tree with file digests)
    /// to `<dir>/<mnemonic>-<action digest>.txt`, to diff against Bazel's action. Debugging aid.
    fn dump_action_key(
        dir: &Path,
        spawn: &Spawn,
        command: &Command,
        action: &Action,
        action_digest: &Digest,
        tree: &MerkleTree,
    ) {
        use std::fmt::Write as _;
        let mut text = String::new();
        let _ = writeln!(
            text,
            "action {}/{}",
            action_digest.hash, action_digest.size_bytes
        );
        let _ = writeln!(
            text,
            "input_root {}/{}",
            tree.root_digest.hash, tree.root_digest.size_bytes
        );
        let _ = writeln!(text, "owner {}", spawn.owner_label);
        // The rest of what the action digest covers besides the command and the input root.
        let _ = writeln!(
            text,
            "timeout {:?}",
            action.timeout.as_ref().map(|t| t.seconds)
        );
        let _ = writeln!(text, "do_not_cache {}", action.do_not_cache);
        let salt_hex: String = action.salt.iter().map(|b| format!("{b:02x}")).collect();
        let _ = writeln!(text, "salt {salt_hex}");
        for a in &command.arguments {
            let _ = writeln!(text, "arg {a}");
        }
        for e in &command.environment_variables {
            let _ = writeln!(text, "env {}={}", e.name, e.value);
        }
        for o in command.output_paths.iter().chain(&command.output_files) {
            let _ = writeln!(text, "output {o}");
        }
        for o in &command.output_directories {
            let _ = writeln!(text, "output_dir {o}");
        }
        let _ = writeln!(text, "working_directory {}", command.working_directory);
        if let Some(p) = &command.platform {
            for prop in &p.properties {
                let _ = writeln!(text, "platform {}={}", prop.name, prop.value);
            }
        }
        text.push_str("--- inputs\n");
        text.push_str(&tree.describe());
        let _ = std::fs::create_dir_all(dir);
        let name = format!("{}-{}.txt", spawn.mnemonic, action_digest.hash);
        let _ = std::fs::write(dir.join(name), text);
    }

    fn read_policy(&self, spawn: &Spawn) -> (bool, bool) {
        if has(spawn, "zel-rewind") {
            return (false, false);
        }
        let remote =
            self.has_remote_cache() && self.opts.accept_cached && may_be_cached_remotely(spawn);
        let disk = self.disk.is_some() && may_be_cached(spawn);
        (remote, disk)
    }

    fn write_policy(&self, spawn: &Spawn) -> (bool, bool) {
        let remote = self.has_remote_cache()
            && self.opts.upload_local_results
            && may_be_cached_remotely(spawn)
            && !has(spawn, "no-remote-cache-upload")
            && self.remote_supports_update();
        let disk = self.disk.is_some() && may_be_cached(spawn);
        (remote, disk)
    }

    fn lookup_cache(
        &self,
        ra: &RemoteAction,
        spawn: &Spawn,
    ) -> Result<Option<CacheHit>, RemoteError> {
        let (remote, disk) = self.read_policy(spawn);
        if disk {
            if let Some(dc) = &self.disk {
                match dc.try_get_action_result(&ra.action_digest) {
                    Ok(Some(r)) => return Ok(Some(CacheHit::Disk(r))),
                    Ok(None) => {}
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                        // Corrupted disk AC entry was evicted; continue to remote cache.
                    }
                    Err(e) => return Err(RemoteError::Io(e)),
                }
            }
        }
        if remote {
            if let Some(r) = self.remote_get_action_result(&ra.action_digest, &ra.meta)? {
                return Ok(Some(CacheHit::Remote(r)));
            }
        }
        Ok(None)
    }

    /// Fetches a blob from the disk cache first, trying the remote cache only on disk cache
    /// `NotFound`, and staging downloaded remote blobs into the disk cache (`CombinedCache`).
    /// Downloads `digests` concurrently into `out` (see [`crate::reapi_client::run_transfers`]).
    fn fetch_blobs_into(
        &self,
        digests: &[Digest],
        limit: usize,
        meta: &ActionMeta,
        out: &mut HashMap<Digest, Vec<u8>>,
    ) -> Result<(), RemoteError> {
        let fetched =
            crate::reapi_client::run_transfers(digests, limit, |d| self.fetch_blob(d, meta))?;
        out.extend(digests.iter().cloned().zip(fetched));
        Ok(())
    }

    fn fetch_blob(&self, d: &Digest, meta: &ActionMeta) -> Result<Vec<u8>, RemoteError> {
        if d.size_bytes == 0 {
            return Ok(Vec::new());
        }
        if let Some(disk) = &self.disk {
            match disk.get_blob_strict(d) {
                Ok(Some(b)) => return Ok(b),
                Ok(None) => {}
                Err(e) => return Err(RemoteError::Io(e)),
            }
        }
        if self.has_remote_cache() {
            let b = self.remote_download_blob(d, meta)?;
            self.stats
                .bytes_downloaded
                .fetch_add(b.len(), Ordering::SeqCst);
            if let Some(disk) = &self.disk {
                disk.put_blob(d, &b).map_err(RemoteError::Io)?;
            }
            return Ok(b);
        }
        Err(RemoteError::NotFound)
    }

    // ------------------------------------------------------------------- output handling

    fn matches_download_regex(&self, path: &str, tree_root: Option<&str>) -> bool {
        if self.download_regexes.is_empty() {
            return false;
        }
        if self.download_regexes.iter().any(|re| re.is_match(path)) {
            return true;
        }
        if let Some(root) = tree_root {
            if self.download_regexes.iter().any(|re| re.is_match(root)) {
                return true;
            }
        }
        false
    }

    fn should_download_output(
        &self,
        spawn: &Spawn,
        path: &str,
        tree_root: Option<&str>,
        exit_code: i32,
        cached: bool,
    ) -> bool {
        // A non-cached failed remote action downloads every output (`RemoteExecutionService`).
        if exit_code != 0 && !cached {
            return true;
        }
        if self.skip_download.lock().unwrap().contains(path) {
            return false;
        }
        match self.opts.download_mode {
            DownloadMode::All => true,
            DownloadMode::TopLevel => {
                let cmd = self.command_mode.lock().unwrap().clone();
                let is_test_cmd = matches!(cmd.as_deref(), None | Some("test") | Some("coverage"));
                if spawn.mnemonic == "TestRunner" && is_test_cmd {
                    return true;
                }
                if self.toplevel_paths.lock().unwrap().contains(path) {
                    return true;
                }
                if let Some(root) = tree_root {
                    if self.toplevel_paths.lock().unwrap().contains(root) {
                        return true;
                    }
                }
                self.matches_download_regex(path, tree_root)
            }
            DownloadMode::Minimal => {
                let cmd = self.command_mode.lock().unwrap().clone();
                if spawn.mnemonic == "TestRunner"
                    && cmd.as_deref() == Some("coverage")
                    && (path == "coverage.dat" || path.ends_with("/coverage.dat"))
                {
                    return true;
                }
                self.matches_download_regex(path, tree_root)
            }
        }
    }

    fn validate_mandatory_outputs(r: &ActionResult, spawn: &Spawn) -> Result<(), String> {
        if r.exit_code != 0 {
            return Ok(());
        }
        let have: HashSet<&str> = r
            .output_files
            .iter()
            .map(|f| f.path.as_str())
            .chain(r.output_directories.iter().map(|d| d.path.as_str()))
            .chain(
                r.output_symlinks
                    .iter()
                    .chain(&r.output_file_symlinks)
                    .chain(&r.output_directory_symlinks)
                    .map(|s| s.path.as_str()),
            )
            .collect();
        let optional: HashSet<&str> = spawn
            .optional_outputs
            .iter()
            .map(|o| o.path_string())
            .collect();
        for o in &spawn.outputs {
            let p = o.path_string();
            if !optional.contains(p) && !have.contains(p) {
                return Err(format!("Output {p} was not created by the remote action"));
            }
        }
        Ok(())
    }
}

/// Expands `{hash}` and `{size_bytes}` in `--remote_download_symlink_template`.
pub(crate) fn expand_symlink_template(template: &str, d: &Digest) -> String {
    template
        .replace("{hash}", &d.hash)
        .replace("{size_bytes}", &d.size_bytes.to_string())
}

struct StagedTreeOutput {
    rel_dir: String,
    subdirs: Vec<String>,
    files: Vec<(String, Vec<u8>, bool)>,
    symlinks: Vec<(String, String)>,
}

/// Distinct digests in first-seen order.
fn unique_digests<'a>(it: impl Iterator<Item = &'a Digest>) -> Vec<Digest> {
    let mut seen = HashSet::new();
    it.filter(|d| seen.insert((*d).clone())).cloned().collect()
}

/// Where a concurrently downloaded blob goes once it arrives.
enum DownloadSlot {
    File(usize),
    TreeFile(usize, usize),
}

struct StagedResult {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    all_downloaded: bool,
    files: Vec<(String, Vec<u8>, bool)>,
    unmaterialized_files: Vec<String>,
    trees: Vec<StagedTreeOutput>,
    symlinks: BTreeMap<String, (String, crate::merkle::SymlinkKindHint)>,
    lazy_updates: Vec<(String, RemoteOutput)>,
}

impl RemoteSpawnRunner {
    /// Downloads and validates all required blobs for an `ActionResult` without modifying
    /// `execroot` or `self.lazy` yet (so dynamic-execution output locking or mid-download CAS
    /// `NOT_FOUND` leaves `execroot` untouched).
    fn stage_result(
        &self,
        r: &ActionResult,
        spawn: &Spawn,
        meta: &ActionMeta,
        cached: bool,
    ) -> Result<StagedResult, RemoteError> {
        Self::validate_mandatory_outputs(r, spawn).map_err(RemoteError::Other)?;

        let stdout = self.inline_or_fetch(&r.stdout_raw, &r.stdout_digest, meta)?;
        let stderr = self.inline_or_fetch(&r.stderr_raw, &r.stderr_digest, meta)?;

        // Collect and deduplicate symlinks first so conflicting symlink paths fail before writes.
        // Merge hints across REAPI v2.1 (`output_symlinks`) and v2.0 (`output_file_symlinks` /
        // `output_directory_symlinks`) plus declared tree outputs so directory symlinks retain
        // `SymlinkKindHint::Dir` even when both fields are populated or targets are dangling.
        let declared_trees = tree_outputs(spawn);
        let mut symlinks_to_plant: BTreeMap<String, (String, crate::merkle::SymlinkKindHint)> =
            BTreeMap::new();
        let hinted_symlinks = r
            .output_symlinks
            .iter()
            .map(|s| {
                let h = if declared_trees.contains(&s.path) {
                    crate::merkle::SymlinkKindHint::Dir
                } else {
                    crate::merkle::SymlinkKindHint::Auto
                };
                (s, h)
            })
            .chain(
                r.output_file_symlinks
                    .iter()
                    .map(|s| (s, crate::merkle::SymlinkKindHint::File)),
            )
            .chain(
                r.output_directory_symlinks
                    .iter()
                    .map(|s| (s, crate::merkle::SymlinkKindHint::Dir)),
            );
        for (s, hint) in hinted_symlinks {
            if let Some((prev_target, prev_hint)) = symlinks_to_plant.get_mut(&s.path) {
                if prev_target != &s.target {
                    return Err(RemoteError::Other(format!(
                        "Conflicting output symlinks for {}: '{}' vs '{}'",
                        s.path, prev_target, s.target
                    )));
                }
                if *prev_hint == crate::merkle::SymlinkKindHint::Auto {
                    *prev_hint = hint;
                }
            } else {
                symlinks_to_plant.insert(s.path.clone(), (s.target.clone(), hint));
            }
        }

        let expires_at = Instant::now() + self.opts.remote_cache_ttl;
        let mut lazy_updates: Vec<(String, RemoteOutput)> = Vec::new();
        let mut all_downloaded = true;
        let mut files: Vec<(String, Vec<u8>, bool)> = Vec::new();
        let mut unmaterialized_files: Vec<String> = Vec::new();
        let mut trees: Vec<StagedTreeOutput> = Vec::new();

        // Blobs to download, started concurrently once all outputs are classified
        // (`RemoteExecutionService.downloadOutputs`).
        let mut file_jobs: Vec<(DownloadSlot, Digest)> = Vec::new();
        let inline_outputs: HashSet<&str> = spawn
            .execution_info
            .get("internal-inline-outputs")
            .map(|s| s.split(',').filter(|p| !p.is_empty()).collect())
            .unwrap_or_default();

        for f in &r.output_files {
            let digest = f.digest.clone().unwrap_or_default();
            let dl = inline_outputs.contains(f.path.as_str())
                || self.should_download_output(spawn, &f.path, None, r.exit_code, cached);
            if !f.contents.is_empty() {
                files.push((f.path.clone(), f.contents.clone(), f.is_executable));
                continue;
            }
            if dl && digest.size_bytes > 0 && !self.opts.download_symlink_template.is_empty() {
                // `--remote_download_symlink_template`: link instead of downloading.
                unmaterialized_files.push(f.path.clone());
                symlinks_to_plant.insert(
                    f.path.clone(),
                    (
                        expand_symlink_template(&self.opts.download_symlink_template, &digest),
                        crate::merkle::SymlinkKindHint::File,
                    ),
                );
            } else if dl || digest.size_bytes == 0 {
                if digest.size_bytes != 0 {
                    file_jobs.push((DownloadSlot::File(files.len()), digest));
                }
                files.push((f.path.clone(), Vec::new(), f.is_executable));
            } else {
                all_downloaded = false;
                unmaterialized_files.push(f.path.clone());
                lazy_updates.push((
                    f.path.clone(),
                    RemoteOutput {
                        digest,
                        executable: f.is_executable,
                        expires_at,
                    },
                ));
            }
        }

        let mut tree_digests: Vec<Digest> = Vec::new();
        for od in &r.output_directories {
            tree_digests.push(od.tree_digest.clone().ok_or_else(|| {
                RemoteError::Other("output directory without tree digest".into())
            })?);
        }
        let transfer_limit = crate::reapi_client::transfer_parallelism(
            self.opts.max_connections,
            self.opts.max_concurrency_per_connection,
        );
        // First batch: the top-level output files together with every output tree blob, so a
        // failure among them is aggregated and a missing blob is never hidden by a tree error.
        // Files inside trees are only known once the trees are decoded (second batch).
        let mut blobs: HashMap<Digest, Vec<u8>> = HashMap::new();
        let first: Vec<Digest> =
            unique_digests(file_jobs.iter().map(|(_, d)| d).chain(tree_digests.iter()));
        self.fetch_blobs_into(&first, transfer_limit, meta, &mut blobs)?;

        for (od, td) in r.output_directories.iter().zip(&tree_digests) {
            let tree_bytes = blobs.get(td).cloned().unwrap_or_default();
            let tree = Tree::decode(&tree_bytes)?;
            let entries = flatten_tree(&tree, self.opts.digest_fn).map_err(RemoteError::Other)?;
            let mut subdirs = Vec::new();
            let mut tree_files = Vec::new();
            let mut tree_symlinks = Vec::new();
            for e in entries {
                match e {
                    TreeEntry::Directory { path } => subdirs.push(path),
                    TreeEntry::Symlink { path, target } => {
                        tree_symlinks.push((path, target));
                    }
                    TreeEntry::File {
                        path,
                        digest,
                        executable,
                    } => {
                        let full_rel = format!("{}/{path}", od.path);
                        let dl = self.should_download_output(
                            spawn,
                            &full_rel,
                            Some(&od.path),
                            r.exit_code,
                            cached,
                        );
                        if dl
                            && digest.size_bytes > 0
                            && !self.opts.download_symlink_template.is_empty()
                        {
                            tree_symlinks.push((
                                path,
                                expand_symlink_template(
                                    &self.opts.download_symlink_template,
                                    &digest,
                                ),
                            ));
                        } else if dl || digest.size_bytes == 0 {
                            if digest.size_bytes != 0 {
                                file_jobs.push((
                                    DownloadSlot::TreeFile(trees.len(), tree_files.len()),
                                    digest,
                                ));
                            }
                            tree_files.push((path, Vec::new(), executable));
                        } else {
                            all_downloaded = false;
                            lazy_updates.push((
                                full_rel,
                                RemoteOutput {
                                    digest,
                                    executable,
                                    expires_at,
                                },
                            ));
                        }
                    }
                }
            }
            trees.push(StagedTreeOutput {
                rel_dir: od.path.clone(),
                subdirs,
                files: tree_files,
                symlinks: tree_symlinks,
            });
        }

        // Second batch: files inside output trees. Identical digests are fetched once, and each
        // blob is moved (not copied) into its last consumer.
        let second: Vec<Digest> = unique_digests(
            file_jobs
                .iter()
                .filter(|(slot, _)| matches!(slot, DownloadSlot::TreeFile(..)))
                .map(|(_, d)| d)
                .filter(|d| !blobs.contains_key(*d)),
        );
        self.fetch_blobs_into(&second, transfer_limit, meta, &mut blobs)?;
        let mut uses: HashMap<Digest, usize> = HashMap::new();
        for (_, d) in &file_jobs {
            *uses.entry(d.clone()).or_default() += 1;
        }
        for (slot, d) in file_jobs {
            let left = uses.get_mut(&d).expect("counted above");
            *left -= 1;
            let b = if *left == 0 {
                blobs.remove(&d).unwrap_or_default()
            } else {
                blobs.get(&d).cloned().unwrap_or_default()
            };
            match slot {
                DownloadSlot::File(i) => files[i].1 = b,
                DownloadSlot::TreeFile(t, i) => trees[t].files[i].1 = b,
            }
        }

        Ok(StagedResult {
            stdout,
            stderr,
            all_downloaded,
            files,
            unmaterialized_files,
            trees,
            symlinks: symlinks_to_plant,
            lazy_updates,
        })
    }

    /// Commits a previously staged `ActionResult` to `execroot` and `self.lazy` after output
    /// locks have been acquired.
    fn commit_staged_result(
        &self,
        staged: StagedResult,
        spawn: &Spawn,
        execroot: &Path,
    ) -> Result<(Vec<u8>, Vec<u8>, bool), RemoteError> {
        let mut known_dirs: HashSet<String> = tree_outputs(spawn).into_iter().collect();
        known_dirs.insert(String::new());
        let mut known_files: HashSet<String> = HashSet::new();

        for (rel, bytes, executable) in &staged.files {
            crate::merkle::record_ancestors_as_dirs(rel, &mut known_dirs);
            known_files.insert(rel.clone());
            write_atomic_output(&execroot.join(rel), bytes, *executable)?;
        }
        for rel in &staged.unmaterialized_files {
            crate::merkle::record_ancestors_as_dirs(rel, &mut known_dirs);
            known_files.insert(rel.clone());
            let _ = crate::merkle::remove_existing_entry(&execroot.join(rel));
        }
        // Pass 1: materialize all output directory trees (directories and files) BEFORE planting
        // any symlinks (`RemoteExecutionService.downloadOutputs` / `createSymlinks`), so cross-tree
        // and cross-output directory targets already exist on disk when Windows classifies links.
        let mut all_symlinks_for_inference: Vec<(String, String)> = Vec::new();
        for t in &staged.trees {
            crate::merkle::record_ancestors_as_dirs(&t.rel_dir, &mut known_dirs);
            known_dirs.insert(t.rel_dir.clone());
            let base = execroot.join(&t.rel_dir);
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base)?;
            for sd in &t.subdirs {
                let full_sd = format!("{}/{sd}", t.rel_dir);
                crate::merkle::record_ancestors_as_dirs(&full_sd, &mut known_dirs);
                known_dirs.insert(full_sd);
                std::fs::create_dir_all(base.join(sd))?;
            }
            for (path, bytes, executable) in &t.files {
                let full_f = format!("{}/{path}", t.rel_dir);
                crate::merkle::record_ancestors_as_dirs(&full_f, &mut known_dirs);
                known_files.insert(full_f);
                write_atomic_output(&base.join(path), bytes, *executable)?;
            }
            for (path, target) in &t.symlinks {
                let full_s = format!("{}/{path}", t.rel_dir);
                crate::merkle::record_ancestors_as_dirs(&full_s, &mut known_dirs);
                all_symlinks_for_inference.push((full_s, target.clone()));
            }
        }
        for (rel_path, (target, explicit_hint)) in &staged.symlinks {
            crate::merkle::record_ancestors_as_dirs(rel_path, &mut known_dirs);
            match explicit_hint {
                crate::merkle::SymlinkKindHint::Dir => {
                    known_dirs.insert(rel_path.clone());
                }
                crate::merkle::SymlinkKindHint::File => {
                    known_files.insert(rel_path.clone());
                }
                crate::merkle::SymlinkKindHint::Auto => {}
            }
            all_symlinks_for_inference.push((rel_path.clone(), target.clone()));
        }

        crate::merkle::propagate_symlink_kinds(
            &all_symlinks_for_inference,
            execroot,
            &mut known_dirs,
            &mut known_files,
        );

        // Pass 2: plant all in-tree and top-level symlinks after files and directories exist.
        for t in &staged.trees {
            let base = execroot.join(&t.rel_dir);
            for (path, target) in &t.symlinks {
                let full_s = format!("{}/{path}", t.rel_dir);
                let hint = crate::merkle::infer_root_relative_symlink_hint(
                    &full_s,
                    target,
                    execroot,
                    &known_dirs,
                    &known_files,
                );
                crate::merkle::plant_symlink(&base.join(path), target, hint)?;
            }
        }
        for (rel_path, (target, explicit_hint)) in &staged.symlinks {
            let hint = match *explicit_hint {
                crate::merkle::SymlinkKindHint::Auto => {
                    crate::merkle::infer_root_relative_symlink_hint(
                        rel_path,
                        target,
                        execroot,
                        &known_dirs,
                        &known_files,
                    )
                }
                other => other,
            };
            crate::merkle::plant_symlink(&execroot.join(rel_path), target, hint)?;
        }

        let mut lazy = self.lazy.write().unwrap();
        // Fresh outputs supersede any stale lazy entries with the same prefix.
        for o in &spawn.outputs {
            let p = o.path_string();
            crate::action_filesystem::remove_tree(&mut lazy, p);
        }
        for (k, v) in staged.lazy_updates {
            lazy.insert(k, v);
        }
        drop(lazy);
        // `LeaseService.finalizeAction`: the first finished action starts the lease extension.
        if self.opts.remote_cache_lease_extension {
            if let Some(client) = &self.client {
                self.lease_extension.start(
                    self.lazy.clone(),
                    client.clone(),
                    self.opts.remote_cache_ttl,
                );
            }
        }
        Ok((staged.stdout, staged.stderr, staged.all_downloaded))
    }

    fn inline_or_fetch(
        &self,
        raw: &[u8],
        digest: &Option<Digest>,
        meta: &ActionMeta,
    ) -> Result<Vec<u8>, RemoteError> {
        if !raw.is_empty() {
            return Ok(raw.to_vec());
        }
        match digest {
            Some(d) if d.size_bytes > 0 => self.fetch_blob(d, meta),
            _ => Ok(Vec::new()),
        }
    }

    /// Downloads outputs that are only known by digest (e.g. top-level targets in
    /// `--remote_download_outputs=toplevel` mode), iteratively following symlink chains up to
    /// 32 hops within `execroot`.
    pub fn materialize(&self, paths: &[String], execroot: &Path) -> Result<usize, String> {
        self.materialize_with_lost(paths, execroot)
            .map_err(|error| error.message)
    }

    pub fn materialize_with_lost(
        &self,
        paths: &[String],
        execroot: &Path,
    ) -> Result<usize, MaterializeError> {
        let meta = ActionMeta::default();
        let fetch = |d: &Digest| {
            self.fetch_blob(d, &meta).map_err(|e| {
                io::Error::new(
                    if e.is_cache_not_found() {
                        io::ErrorKind::NotFound
                    } else {
                        io::ErrorKind::Other
                    },
                    e.to_string(),
                )
            })
        };
        self.materialize_subtree(paths, execroot, fetch)
    }

    fn materialize_subtree(
        &self,
        paths: &[String],
        execroot: &Path,
        fetch: impl Fn(&Digest) -> io::Result<Vec<u8>> + Send + Sync,
    ) -> Result<usize, MaterializeError> {
        SubtreeMaterializer::new(
            PathFragment::create(&execroot.to_string_lossy()),
            self.lazy.clone(),
            &fetch,
        )
        .with_symlink_template(self.opts.download_symlink_template.clone())
        .materialize(paths)
    }

    pub fn action_filesystem(
        self: &Arc<Self>,
        root: PathFragment,
        local: Arc<dyn FileSystem>,
    ) -> RemoteActionFileSystem {
        let runner = Arc::downgrade(self);
        RemoteActionFileSystem::new(
            local,
            root,
            self.lazy.clone(),
            Arc::new(move |digest| {
                let runner = runner
                    .upgrade()
                    .ok_or_else(|| io::Error::other("Remote runner closed"))?;
                runner
                    .fetch_blob(digest, &ActionMeta::default())
                    .map_err(|e| {
                        io::Error::new(
                            if e.is_cache_not_found() {
                                io::ErrorKind::NotFound
                            } else {
                                io::ErrorKind::Other
                            },
                            e.to_string(),
                        )
                    })
            }),
        )
        .with_symlink_template(self.opts.download_symlink_template.clone())
    }

    fn materialize_inputs(&self, spawn: &Spawn, execroot: &Path) -> Result<(), MaterializeError> {
        // Without remote metadata there is nothing to fetch, and looking at every component of
        // every input (for links to resolve) is a lot of system calls for a spawn with many inputs.
        if self.lazy.read().unwrap().is_empty() {
            return Ok(());
        }
        let paths: Vec<String> = spawn
            .inputs
            .iter()
            .map(|p| p.path_string().to_string())
            .collect();
        self.materialize_with_lost(&paths, execroot).map(|_| ())
    }

    /// Forget stale remote metadata before a producer is rerun.
    pub fn invalidate_outputs(&self, outputs: &[String]) {
        // Taking the write side for nothing would make every spawn wait for the readers (and
        // every new reader wait behind it), so look first.
        if self.lazy.read().unwrap().is_empty() {
            return;
        }
        let mut lazy = self.lazy.write().unwrap();
        for path in outputs {
            crate::action_filesystem::remove_tree(&mut lazy, path);
        }
    }

    // ------------------------------------------------------------------- cache writes

    /// Uploads a locally produced result (`exit_code == 0`) to the disk and/or remote cache
    /// (`UploadManifest` + `CombinedCache`).
    fn upload_result(
        &self,
        ra: &RemoteAction,
        spawn: &Spawn,
        execroot: &Path,
        res: &SpawnResult,
        finished_at: std::time::SystemTime,
    ) {
        if res.exit_code != 0 || res.status != SpawnStatus::Success {
            return;
        }
        let (remote, disk) = self.write_policy(spawn);
        if !remote && !disk {
            return;
        }
        let mut blobs: BTreeMap<Digest, BlobSource> = BTreeMap::new();
        if ra.command_digest.size_bytes > 0 {
            blobs.insert(
                ra.command_digest.clone(),
                BlobSource::Bytes(ra.command_bytes.clone()),
            );
        }
        if ra.action_digest.size_bytes > 0 {
            blobs.insert(
                ra.action_digest.clone(),
                BlobSource::Bytes(ra.action_bytes.clone()),
            );
        }
        let mut ar = ActionResult {
            exit_code: res.exit_code,
            ..Default::default()
        };
        // `UploadManifest.create`: when the wall time is known, the local execution window is
        // recorded as the worker/execution start and completion timestamps. The window ends when
        // the execution returned and spans the reported wall time, so sandbox setup or retries
        // before the measured run don't push the completion into the past.
        if res.wall_time_ms != 0 {
            let to_ts = |t: std::time::SystemTime| {
                let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
                Timestamp {
                    seconds: d.as_secs() as i64,
                    nanos: d.subsec_nanos() as i32,
                }
            };
            let wall = std::time::Duration::from_millis(res.wall_time_ms);
            let start = to_ts(finished_at.checked_sub(wall).unwrap_or(finished_at));
            let done = to_ts(finished_at);
            ar.execution_metadata = Some(ExecutedActionMetadata {
                worker_start_timestamp: Some(start.clone()),
                execution_start_timestamp: Some(start),
                execution_completed_timestamp: Some(done.clone()),
                worker_completed_timestamp: Some(done),
                ..Default::default()
            });
        }
        let f = self.opts.digest_fn;
        let allow_abs = self.allows_absolute_symlinks();
        let trees = tree_outputs(spawn);
        let mut outs: Vec<String> = spawn
            .outputs
            .iter()
            .map(|o| o.path_string().to_string())
            .collect();
        outs.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));

        for o in outs {
            let full = execroot.join(&o);
            let Ok(md) = std::fs::symlink_metadata(&full) else {
                continue;
            };
            let ft = md.file_type();
            if ft.is_symlink() || zel_vfs::is_junction_or_symlink(&full) {
                let Ok(t_pb) = std::fs::read_link(&full) else {
                    continue;
                };
                let t_str = crate::merkle::normalize_read_link_target(&t_pb);
                if crate::merkle::is_absolute_symlink_target(&t_pb) {
                    match std::fs::metadata(&full) {
                        Ok(t_md) if t_md.is_dir() => {
                            match tree_from_local_dir_ext(&full, f, allow_abs, &mut blobs) {
                                Ok(t) => {
                                    let tb = t.encode_to_vec();
                                    let td = f.digest(&tb);
                                    if td.size_bytes > 0 {
                                        blobs.insert(td.clone(), BlobSource::Bytes(tb));
                                    }
                                    ar.output_directories.push(OutputDirectory {
                                        path: o,
                                        tree_digest: Some(td),
                                        is_topologically_sorted: true,
                                        ..Default::default()
                                    });
                                }
                                Err(e) => {
                                    self.warn(format!(
                                        "Failed to upload output directory {o}: {e}"
                                    ));
                                    return;
                                }
                            }
                            continue;
                        }
                        Ok(t_md) if t_md.is_file() => {
                            let Some((data, d)) = self.read_file_for_upload(
                                &full,
                                &o,
                                self.opts.guard_against_concurrent_changes,
                            ) else {
                                return;
                            };
                            let _ = data;
                            if d.size_bytes > 0 {
                                blobs.insert(d.clone(), BlobSource::File(full));
                            }
                            ar.output_files.push(OutputFile {
                                path: o,
                                digest: Some(d),
                                is_executable: true,
                                ..Default::default()
                            });
                            continue;
                        }
                        Ok(_) => {
                            self.warn(format!("Illegal special output file {o}"));
                            return;
                        }
                        Err(_) if !allow_abs => {
                            self.warn(format!(
                                "Output {o} is a dangling absolute symbolic link (-> {t_str}), disallowed by remote cache"
                            ));
                            return;
                        }
                        Err(_) => {}
                    }
                }
                let sym = OutputSymlink {
                    path: o.clone(),
                    target: t_str,
                    node_properties: None,
                };
                let is_dir_sym = trees.contains(&o)
                    || std::fs::metadata(&full)
                        .map(|m| m.is_dir())
                        .unwrap_or(false);
                if is_dir_sym {
                    ar.output_directory_symlinks.push(sym.clone());
                } else {
                    ar.output_file_symlinks.push(sym.clone());
                }
                ar.output_symlinks.push(sym);
            } else if ft.is_dir() {
                match tree_from_local_dir_ext(&full, f, allow_abs, &mut blobs) {
                    Ok(t) => {
                        let tb = t.encode_to_vec();
                        let td = f.digest(&tb);
                        if td.size_bytes > 0 {
                            blobs.insert(td.clone(), BlobSource::Bytes(tb));
                        }
                        ar.output_directories.push(OutputDirectory {
                            path: o,
                            tree_digest: Some(td),
                            is_topologically_sorted: true,
                            ..Default::default()
                        });
                    }
                    Err(e) => {
                        self.warn(format!("Failed to upload output directory {o}: {e}"));
                        return;
                    }
                }
            } else if ft.is_file() {
                let Some((_data, d)) = self.read_file_for_upload(
                    &full,
                    &o,
                    self.opts.guard_against_concurrent_changes,
                ) else {
                    return;
                };
                if d.size_bytes > 0 {
                    blobs.insert(d.clone(), BlobSource::File(full));
                }
                // UploadManifest sets `is_executable = true` on all uploaded regular files.
                ar.output_files.push(OutputFile {
                    path: o,
                    digest: Some(d),
                    is_executable: true,
                    ..Default::default()
                });
            } else {
                self.warn(format!("Illegal special output file {o}"));
                return;
            }
        }
        for (bytes, slot) in [(&res.stdout, 0), (&res.stderr, 1)] {
            if !bytes.is_empty() {
                let d = f.digest(bytes);
                if d.size_bytes > 0 {
                    blobs.insert(d.clone(), BlobSource::Bytes(bytes.clone()));
                }
                if slot == 0 {
                    ar.stdout_digest = Some(d)
                } else {
                    ar.stderr_digest = Some(d)
                }
            }
        }
        // Config-stripped paths: the cached result names the mapped output paths.
        let ar = rewrite_result_paths(ar, |p| map_exec_path(&spawn.path_mapper, p));
        if disk {
            let dc = self.disk.as_ref().unwrap();
            let mut disk_ok = true;
            for (d, s) in &blobs {
                if let Err(e) = dc.put_source(d, s) {
                    self.warn(format!("Disk Cache: {e}"));
                    disk_ok = false;
                }
            }
            if disk_ok {
                if let Err(e) = dc.put_action_result(&ra.action_digest, &ar) {
                    self.warn(format!("Disk Cache: {e}"));
                }
            }
        }
        if remote {
            match self.remote_upload_action_result(&ra.action_digest, &ar, &blobs, &ra.meta) {
                Ok(()) => {
                    self.stats.cache_uploads.fetch_add(1, Ordering::SeqCst);
                }
                Err(e) => self.warn(format!("Remote Cache: Upload failed: {e}")),
            }
        }
    }

    fn read_file_for_upload(
        &self,
        full: &Path,
        rel: &str,
        guard_concurrent_changes: bool,
    ) -> Option<(Vec<u8>, Digest)> {
        let stat_stamp = |p: &Path| -> Option<(u64, u128)> {
            let md = std::fs::metadata(p).ok()?;
            let mtime = md
                .modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            Some((md.len(), mtime))
        };
        let before = if guard_concurrent_changes {
            stat_stamp(full)
        } else {
            None
        };
        let Ok(data) = std::fs::read(full) else {
            return None;
        };
        if guard_concurrent_changes {
            let after = stat_stamp(full);
            if before.is_some() && before != after {
                self.warn(format!(
                    "Skipping upload of {rel}: file was modified during upload"
                ));
                return None;
            }
        }
        let d = self.opts.digest_fn.digest(&data);
        Some((data, d))
    }

    // ------------------------------------------------------------------- remote execution

    fn execute_remotely(
        &self,
        ra: &RemoteAction,
        force_skip_cache_lookup: bool,
    ) -> Result<ExecuteResponse, RemoteError> {
        let c = self.client.as_ref().unwrap();
        let all = ra.all_blobs();
        c.ensure_blobs_present(&all, &ra.meta)?;
        let skip = !self.opts.accept_cached || force_skip_cache_lookup;
        match c.execute(&ra.action_digest, skip, &ra.meta, &mut |_| {}) {
            Err(RemoteError::Exec(st)) if is_missing_blobs_failure(&st) => {
                // The CAS lost some blobs after our check: force re-upload of everything.
                let digests: Vec<Digest> =
                    all.keys().filter(|d| d.size_bytes > 0).cloned().collect();
                c.upload_blobs(&digests, &all, &ra.meta)?;
                c.execute(&ra.action_digest, skip, &ra.meta, &mut |_| {})
            }
            other => other,
        }
    }

    fn failed_with_code(
        &self,
        msg: String,
        start: Instant,
        status: SpawnStatus,
        exit_code: i32,
    ) -> SpawnResult {
        SpawnResult {
            status,
            exit_code,
            stderr: format!("{msg}\n").into_bytes(),
            wall_time_ms: start.elapsed().as_millis() as u64,
            runner_name: "remote".into(),
            failure_message: Some(msg),
            ..Default::default()
        }
    }

    fn run_local(
        &self,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        ra: Option<&RemoteAction>,
        mode: &ExecMode,
    ) -> io::Result<SpawnResult> {
        if let Err(e) = self.materialize_inputs(spawn, Path::new(execroot.path_string())) {
            let mut result = self.failed_with_code(
                e.message,
                Instant::now(),
                if e.lost_path.is_some() {
                    SpawnStatus::RemoteCacheEvicted
                } else {
                    SpawnStatus::ExecutionFailed
                },
                REMOTE_ERROR_EXIT_CODE,
            );
            result.missing.extend(e.lost_path);
            return Ok(result);
        }
        self.stats.local_executions.fetch_add(1, Ordering::SeqCst);
        let res = match mode.fallback {
            Some(f) => f.exec(spawn, execroot, fs)?,
            None => self.fallback.exec(spawn, execroot, fs)?,
        };
        if res.status == SpawnStatus::Success && res.exit_code == 0 {
            if !self.lazy.read().unwrap().is_empty() {
                let mut lazy = self.lazy.write().unwrap();
                for o in &spawn.outputs {
                    let p = o.path_string();
                    crate::action_filesystem::remove_tree(&mut lazy, p);
                }
            }
            if let Some(ra) = ra {
                self.upload_result(
                    ra,
                    spawn,
                    Path::new(execroot.path_string()),
                    &res,
                    std::time::SystemTime::now(),
                );
            }
        }
        Ok(res)
    }
}

impl SpawnRunner for RemoteSpawnRunner {
    fn name(&self) -> &str {
        if self.exec_remotely_enabled() {
            "remote"
        } else {
            "remote-cache"
        }
    }

    fn can_exec(&self, spawn: &Spawn) -> bool {
        if self.exec_remotely_enabled() {
            may_be_executed_remotely(spawn) && !self.is_scrubbed(spawn)
        } else {
            true
        }
    }

    fn exec(
        &self,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
    ) -> io::Result<SpawnResult> {
        self.exec_ext(spawn, execroot, fs, &ExecMode::default())
    }
}

impl RemoteSpawnRunner {
    /// `exec` with an explicit [`ExecMode`].
    pub fn exec_ext(
        &self,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        mode: &ExecMode,
    ) -> io::Result<SpawnResult> {
        let deduplicated = std::cell::Cell::new(false);
        let in_flight = std::cell::RefCell::new(None);
        let result = self.exec_ext_impl(spawn, execroot, fs, mode, &deduplicated, &in_flight);
        // Whatever the spawn wrote is no longer what later spawns saw before it ran.
        {
            let root = std::path::Path::new(execroot.path_string());
            for o in spawn.outputs.iter().chain(&spawn.output_dirs) {
                self.merkle.forget_under(&root.join(o.path_string()));
            }
        }
        let mut result = result?;
        // The spawn really executed (and uploads its result) unless it was served from a
        // cache; only then may waiters reuse it as `deduplicated`.
        if let Some(g) = in_flight.borrow_mut().take() {
            if !result.runner_name.contains("cache hit") {
                g.entry.executed.store(true, Ordering::SeqCst);
            }
        }
        // A spawn that waited for an identical in-flight execution and then hit the result it
        // uploaded reports `deduplicated` (`RemoteSpawnCache`).
        if deduplicated.get()
            && result.status == SpawnStatus::Success
            && result.runner_name.contains("cache hit")
        {
            result.runner_name = "deduplicated".into();
        }
        Ok(result)
    }

    /// Waits for an identical in-flight execution, or registers this spawn as the in-flight one.
    /// Only spawns with path mapping can share an action key (`LocalExecution.createIfDeduplicatable`).
    fn begin_in_flight<'a>(
        &'a self,
        spawn: &Spawn,
        ra: &RemoteAction,
        mode: &ExecMode,
        waited: &std::cell::Cell<bool>,
    ) -> Option<InFlightGuard<'a>> {
        let (remote_write, disk_write) = self.write_policy(spawn);
        if spawn.path_mapper.is_noop() || !self.opts.accept_cached || !(remote_write || disk_write)
        {
            return None;
        }
        let key = ra.action_digest.hash.clone();
        loop {
            let existing = {
                let mut map = self.in_flight.lock().unwrap();
                match map.get(&key) {
                    Some(e) => e.clone(),
                    None => {
                        let entry = Arc::new(InFlight {
                            executed: std::sync::atomic::AtomicBool::new(false),
                            done: Mutex::new(false),
                            cv: std::sync::Condvar::new(),
                        });
                        map.insert(key.clone(), entry.clone());
                        return Some(InFlightGuard {
                            runner: self,
                            key,
                            entry,
                        });
                    }
                }
            };
            let mut done = existing.done.lock().unwrap();
            while !*done {
                if mode.hooks.is_cancelled() {
                    return None;
                }
                done = existing
                    .cv
                    .wait_timeout(done, std::time::Duration::from_millis(100))
                    .unwrap()
                    .0;
            }
            if existing.executed.load(Ordering::SeqCst) {
                waited.set(true);
            }
        }
    }

    fn exec_ext_impl<'a>(
        &'a self,
        spawn: &Spawn,
        execroot: &PathFragment,
        fs: &dyn FileSystem,
        mode: &ExecMode,
        deduplicated: &std::cell::Cell<bool>,
        in_flight_slot: &std::cell::RefCell<Option<InFlightGuard<'a>>>,
    ) -> io::Result<SpawnResult> {
        let start = Instant::now();
        let root = PathBuf::from(execroot.path_string());
        if !self.has_cache() {
            return self.run_local(spawn, execroot, fs, None, mode);
        }
        let build_span = zel_util::phase_timing::span("spawn.build_action");
        let built = self.build_action(spawn, &root);
        drop(build_span);
        let mut ra = match built {
            Ok(ra) => ra,
            Err(ActionBuildError::MissingInputs(_missing)) => {
                // Let the local runner produce the canonical missing-inputs diagnostics.
                return self.run_local(spawn, execroot, fs, None, mode);
            }
            Err(ActionBuildError::Io(e)) => return Err(e),
        };
        // RPCs made for this spawn abort mid-flight when its branch is cancelled (the losing
        // side of a dynamic-execution race, or the command itself).
        ra.meta.cancel = mode.hooks.cancel.clone();
        let will_exec_remotely = mode.allow_remote_exec
            && self.exec_remotely_enabled()
            && may_be_executed_remotely(spawn)
            && !ra.scrubbed;
        // `RemoteSpawnCache` (local execution + cache) deduplicates; remote execution leaves
        // that to the executor.
        if !will_exec_remotely {
            *in_flight_slot.borrow_mut() = self.begin_in_flight(spawn, &ra, mode, deduplicated);
        }

        if ra.scrubbed
            && mode.allow_remote_exec
            && self.exec_remotely_enabled()
            && may_be_executed_remotely(spawn)
        {
            self.warn(format!(
                "Action {} ({}) was scrubbed and cannot be executed remotely; running locally",
                spawn.mnemonic, spawn.owner_label
            ));
        }

        let mut force_skip_cache_lookup = false;

        // 1. ActionCache lookup (disk first, then remote).
        let lookup_span = zel_util::phase_timing::span("spawn.cache_lookup");
        let looked_up = self.lookup_cache(&ra, spawn);
        drop(lookup_span);
        match looked_up {
            Ok(Some(hit)) => {
                let (r, is_remote_hit, runner) = match hit {
                    CacheHit::Disk(r) => (r, false, "disk cache hit"),
                    CacheHit::Remote(r) => (r, true, "remote cache hit"),
                };
                let r = unmap_result_paths(r, spawn);
                // Cached non-zero exit codes or missing mandatory outputs are silent cache misses!
                if r.exit_code != 0 || Self::validate_mandatory_outputs(&r, spawn).is_err() {
                    force_skip_cache_lookup = true;
                } else {
                    let stage_span = zel_util::phase_timing::span("spawn.hit_stage_result");
                    let staged = self.stage_result(&r, spawn, &ra.meta, true);
                    drop(stage_span);
                    match staged {
                        Ok(staged) => {
                            // CombinedCache: populate disk AC on remote AC hit when disk writes
                            // are allowed (failing the lookup if disk write errors).
                            let mut disk_sync_err = None;
                            if is_remote_hit && staged.all_downloaded && self.write_policy(spawn).1
                            {
                                if let Some(dc) = &self.disk {
                                    if let Err(e) = dc.put_action_result(
                                        &ra.action_digest,
                                        &map_result_paths(&r, spawn),
                                    ) {
                                        disk_sync_err = Some(RemoteError::Io(e));
                                    }
                                }
                            }
                            if let Some(err) = disk_sync_err {
                                if will_exec_remotely {
                                    if self.opts.local_fallback && mode.allow_local {
                                        self.warn(format!("Remote Cache: {err}"));
                                        return self.run_local(
                                            spawn,
                                            execroot,
                                            fs,
                                            Some(&ra),
                                            mode,
                                        );
                                    }
                                    return Ok(self.failed_with_code(
                                        format!("Remote cache error: {err}"),
                                        start,
                                        SpawnStatus::ExecutionFailed,
                                        REMOTE_ERROR_EXIT_CODE,
                                    ));
                                } else {
                                    self.warn(format!("Remote Cache: {err}"));
                                    return self.run_local(spawn, execroot, fs, Some(&ra), mode);
                                }
                            }
                            if mode.hooks.is_cancelled() || !mode.hooks.lock(r.exit_code) {
                                return Err(zel_sandbox::cancelled_error());
                            }
                            let commit_span =
                                zel_util::phase_timing::span("spawn.hit_commit_result");
                            let committed = self.commit_staged_result(staged, spawn, &root);
                            drop(commit_span);
                            let (stdout, stderr, _all_downloaded) = match committed {
                                Ok(v) => v,
                                Err(e) => {
                                    if self.opts.local_fallback && mode.allow_local {
                                        self.warn(format!("Remote Cache: {e}"));
                                        return self.run_local(
                                            spawn,
                                            execroot,
                                            fs,
                                            Some(&ra),
                                            mode,
                                        );
                                    }
                                    return Ok(self.failed_with_code(
                                        format!("Failed to write cached outputs: {e}"),
                                        start,
                                        SpawnStatus::ExecutionFailed,
                                        REMOTE_ERROR_EXIT_CODE,
                                    ));
                                }
                            };
                            if let Some(cb) = &mode.hooks.stream_out {
                                if !stdout.is_empty() {
                                    cb(&stdout);
                                }
                                if !stderr.is_empty() {
                                    cb(&stderr);
                                }
                            }
                            if is_remote_hit {
                                self.stats.remote_cache_hits.fetch_add(1, Ordering::SeqCst);
                            } else {
                                self.stats.disk_cache_hits.fetch_add(1, Ordering::SeqCst);
                            }
                            return Ok(SpawnResult {
                                status: SpawnStatus::Success,
                                exit_code: 0,
                                stdout,
                                stderr,
                                wall_time_ms: start.elapsed().as_millis() as u64,
                                runner_name: runner.to_string(),
                                digest: Some((
                                    ra.action_digest.hash.clone(),
                                    ra.action_digest.size_bytes,
                                )),
                                executor_hostname: executor_hostname(&r),
                                ..Default::default()
                            });
                        }
                        Err(e) if e.is_cancelled_by_caller() => {
                            return Err(zel_sandbox::cancelled_error())
                        }
                        Err(e) if e.is_credential_helper_error() => {
                            return Ok(self.failed_with_code(
                                format!("Credential helper failed: {e}"),
                                start,
                                SpawnStatus::ExecutionFailed,
                                REMOTE_ERROR_EXIT_CODE,
                            ));
                        }
                        Err(e) if e.is_cache_not_found() => {
                            // Evicted CAS blob on cache hit: silent miss -> re-execute with
                            // `skip_cache_lookup = true`.
                            force_skip_cache_lookup = true;
                        }
                        Err(e) => {
                            if will_exec_remotely {
                                if self.opts.local_fallback && mode.allow_local {
                                    self.stats.fallbacks.fetch_add(1, Ordering::SeqCst);
                                    self.warn(format!(
                                        "Remote cache download for {} failed, falling back to local execution: {e}",
                                        spawn.mnemonic
                                    ));
                                    return self.run_local(spawn, execroot, fs, Some(&ra), mode);
                                }
                                return Ok(self.failed_with_code(
                                    format!("Failed to download cached outputs: {e}"),
                                    start,
                                    SpawnStatus::ExecutionFailed,
                                    REMOTE_ERROR_EXIT_CODE,
                                ));
                            } else {
                                self.warn(format!("Remote Cache: {e}"));
                                return self.run_local(spawn, execroot, fs, Some(&ra), mode);
                            }
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(e) if e.is_cancelled_by_caller() => return Err(zel_sandbox::cancelled_error()),
            Err(e) if e.is_credential_helper_error() => {
                return Ok(self.failed_with_code(
                    format!("Credential helper failed: {e}"),
                    start,
                    SpawnStatus::ExecutionFailed,
                    REMOTE_ERROR_EXIT_CODE,
                ));
            }
            Err(e) => {
                self.warn(format!("Remote Cache: {e}"));
            }
        }

        // 2. Remote execution (if enabled and permitted for this spawn).
        if will_exec_remotely {
            if self.opts.require_cached {
                return Ok(self.failed_with_code(
                    "Action must be cached due to --experimental_remote_require_cached but it is not"
                        .into(),
                    start,
                    SpawnStatus::ExecutionDenied,
                    1,
                ));
            }
            let mut skip_cache = force_skip_cache_lookup
                || !may_be_cached_remotely(spawn)
                || has(spawn, "zel-rewind");
            let mut retried_stale_exec_cache = false;
            loop {
                match self.execute_remotely(&ra, skip_cache) {
                    Ok(resp) => {
                        let Some(r) = resp.result.clone() else {
                            let e = RemoteError::Other(
                                "Unexpected result of remote execution: no result".into(),
                            );
                            if self.opts.local_fallback && mode.allow_local {
                                self.stats.fallbacks.fetch_add(1, Ordering::SeqCst);
                                self.warn(format!(
                                    "Remote execution of {} failed, falling back to local execution: {e}",
                                    spawn.mnemonic
                                ));
                                return self.run_local(spawn, execroot, fs, Some(&ra), mode);
                            }
                            if mode.hooks.is_cancelled() || !mode.hooks.lock(REMOTE_ERROR_EXIT_CODE)
                            {
                                return Err(zel_sandbox::cancelled_error());
                            }
                            return Ok(self.failed_with_code(
                                format!("Remote execution failed: {e}"),
                                start,
                                SpawnStatus::ExecutionFailed,
                                REMOTE_ERROR_EXIT_CODE,
                            ));
                        };
                        let r = unmap_result_paths(r, spawn);
                        let print_message = !resp.message.is_empty()
                            && self
                                .opts
                                .print_execution_messages
                                .should_print_messages(r.exit_code == 0);
                        let cached = resp.cached_result;
                        // Cached non-zero exit code or missing mandatory output from Execute
                        // (`cached_result == true`) -> re-run once with `skip_cache_lookup = true`.
                        if cached
                            && !retried_stale_exec_cache
                            && (r.exit_code != 0
                                || Self::validate_mandatory_outputs(&r, spawn).is_err())
                        {
                            retried_stale_exec_cache = true;
                            skip_cache = true;
                            continue;
                        }
                        // Best-effort download of server_logs on failed non-cached execution.
                        if r.exit_code != 0 && !resp.server_logs.is_empty() {
                            for log_entry in &resp.server_logs {
                                if let Some(lf) = &log_entry.value {
                                    if let Some(d) = &lf.digest {
                                        let _ = self.fetch_blob(d, &ra.meta);
                                    }
                                }
                            }
                        }
                        match self.stage_result(&r, spawn, &ra.meta, cached) {
                            Ok(staged) => {
                                if mode.hooks.is_cancelled() || !mode.hooks.lock(r.exit_code) {
                                    return Err(zel_sandbox::cancelled_error());
                                }
                                let (stdout, mut stderr, all_downloaded) =
                                    match self.commit_staged_result(staged, spawn, &root) {
                                        Ok(v) => v,
                                        Err(e) => {
                                            return Ok(self.failed_with_code(
                                                format!("Failed to write remote outputs: {e}"),
                                                start,
                                                SpawnStatus::ExecutionFailed,
                                                REMOTE_ERROR_EXIT_CODE,
                                            ));
                                        }
                                    };
                                if print_message {
                                    stderr.extend_from_slice(
                                        format!(
                                            "Remote server execution message: {}\n",
                                            resp.message
                                        )
                                        .as_bytes(),
                                    );
                                }
                                if let Some(cb) = &mode.hooks.stream_out {
                                    if !stdout.is_empty() {
                                        cb(&stdout);
                                    }
                                    if !stderr.is_empty() {
                                        cb(&stderr);
                                    }
                                }
                                if cached {
                                    self.stats.remote_cache_hits.fetch_add(1, Ordering::SeqCst);
                                } else {
                                    self.stats.remote_executions.fetch_add(1, Ordering::SeqCst);
                                }
                                // Populate the disk cache from successful remote results when all
                                // outputs were downloaded (`CombinedCache`).
                                if r.exit_code == 0 && all_downloaded && self.write_policy(spawn).1
                                {
                                    if let Some(dc) = &self.disk {
                                        let _ = dc.put_action_result(
                                            &ra.action_digest,
                                            &map_result_paths(&r, spawn),
                                        );
                                    }
                                }
                                return Ok(SpawnResult {
                                    status: if r.exit_code == 0 {
                                        SpawnStatus::Success
                                    } else {
                                        SpawnStatus::NonZeroExit
                                    },
                                    exit_code: r.exit_code,
                                    stdout,
                                    stderr,
                                    wall_time_ms: start.elapsed().as_millis() as u64,
                                    runner_name: if cached {
                                        "remote cache hit".to_string()
                                    } else {
                                        "remote".to_string()
                                    },
                                    digest: Some((
                                        ra.action_digest.hash.clone(),
                                        ra.action_digest.size_bytes,
                                    )),
                                    executor_hostname: executor_hostname(&r),
                                    ..Default::default()
                                });
                            }
                            Err(e) if e.is_cancelled_by_caller() => {
                                return Err(zel_sandbox::cancelled_error())
                            }
                            Err(e)
                                if cached
                                    && !retried_stale_exec_cache
                                    && e.is_cache_not_found() =>
                            {
                                retried_stale_exec_cache = true;
                                skip_cache = true;
                                continue;
                            }
                            Err(e) if e.is_cancelled_by_caller() => {
                                return Err(zel_sandbox::cancelled_error())
                            }
                            Err(e) => {
                                if self.opts.local_fallback
                                    && !e.is_credential_helper_error()
                                    && mode.allow_local
                                {
                                    self.stats.fallbacks.fetch_add(1, Ordering::SeqCst);
                                    self.warn(format!(
                                        "Remote execution of {} failed, falling back to local execution: {e}",
                                        spawn.mnemonic
                                    ));
                                    return self.run_local(spawn, execroot, fs, Some(&ra), mode);
                                }
                                let evicted = e.is_cache_not_found();
                                let exit_code = if evicted { 39 } else { REMOTE_ERROR_EXIT_CODE };
                                if mode.hooks.is_cancelled() || !mode.hooks.lock(exit_code) {
                                    return Err(zel_sandbox::cancelled_error());
                                }
                                let mut sr = self.failed_with_code(
                                    format!("Failed to apply remote result: {e}"),
                                    start,
                                    if evicted {
                                        SpawnStatus::RemoteCacheEvicted
                                    } else {
                                        SpawnStatus::ExecutionFailed
                                    },
                                    exit_code,
                                );
                                sr.catastrophic = evicted;
                                if evicted {
                                    sr.missing.extend(
                                        spawn.outputs.iter().map(|p| p.path_string().to_string()),
                                    );
                                }
                                return Ok(sr);
                            }
                        }
                    }
                    Err(e) if e.is_cancelled_by_caller() => {
                        return Err(zel_sandbox::cancelled_error())
                    }
                    Err(e) => {
                        if let RemoteError::Exec(status) = &e {
                            if is_missing_blobs_failure(status) {
                                let grpc = crate::grpc::GrpcStatus::from_rpc_status(status.clone());
                                if let Some(failure) = grpc.precondition_failure() {
                                    let lazy = self.lazy.read().unwrap();
                                    let missing: Vec<String> = lazy
                                        .iter()
                                        .filter(|(path, output)| {
                                            spawn.inputs.iter().any(|input| {
                                                path.as_str() == input.path_string()
                                                    || path.starts_with(&format!(
                                                        "{}/",
                                                        input.path_string()
                                                    ))
                                            }) && failure.violations.iter().any(|violation| {
                                                violation.subject
                                                    == format!(
                                                        "blobs/{}/{}",
                                                        output.digest.hash,
                                                        output.digest.size_bytes
                                                    )
                                            })
                                        })
                                        .map(|(path, _)| path.clone())
                                        .collect();
                                    if !missing.is_empty() {
                                        let mut result = self.failed_with_code(
                                            format!("Remote execution lost inputs: {e}"),
                                            start,
                                            SpawnStatus::RemoteCacheEvicted,
                                            39,
                                        );
                                        result.missing = missing;
                                        return Ok(result);
                                    }
                                }
                            }
                        }
                        let timeout = e.is_action_timeout();
                        if self.opts.local_fallback
                            && !timeout
                            && !e.is_credential_helper_error()
                            && mode.allow_local
                        {
                            self.stats.fallbacks.fetch_add(1, Ordering::SeqCst);
                            self.warn(format!(
                                "Remote execution of {} failed, falling back to local execution: {e}",
                                spawn.mnemonic
                            ));
                            return self.run_local(spawn, execroot, fs, Some(&ra), mode);
                        }
                        let exit_code = if timeout {
                            TIMEOUT_EXIT_CODE
                        } else {
                            REMOTE_ERROR_EXIT_CODE
                        };
                        if mode.hooks.is_cancelled() || !mode.hooks.lock(exit_code) {
                            return Err(zel_sandbox::cancelled_error());
                        }
                        return Ok(self.failed_with_code(
                            format!("Remote execution failed: {e}"),
                            start,
                            if timeout {
                                SpawnStatus::Timeout
                            } else {
                                SpawnStatus::ExecutionFailed
                            },
                            exit_code,
                        ));
                    }
                }
            }
        }

        // 3. Local execution (`RemoteSpawnCache` or local-only spawn).
        self.run_local(spawn, execroot, fs, Some(&ra), mode)
    }
}

struct ToolSignature {
    key: String,
    tool_inputs: HashSet<String>,
}

enum ActionBuildError {
    MissingInputs(Vec<String>),
    Io(io::Error),
}

/// Bazel's `MerkleTreeComputer.addFile` marks every input file executable, whatever its mode on
/// disk ("Bazel will `chmod 555` on the output files of an action ... We can't use real
/// executable bit of the file until this behavior is changed", bazelbuild/bazel#13262). Using the
/// real mode would give a different input root, and so action digest, than Bazel for the same
/// action.
const INPUT_FILES_ARE_EXECUTABLE: bool = true;

fn expand_dir(
    full: &Path,
    rel: &str,
    out: &mut Vec<MerkleInput>,
    lazy: &BTreeMap<String, RemoteOutput>,
    scrub_rule: Option<&CompiledScrubRule>,
    ancestors: &mut crate::merkle::AncestorDirs,
) -> io::Result<()> {
    let Ok(rd) = std::fs::read_dir(full) else {
        return Ok(());
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    if entries.is_empty() {
        out.push(MerkleInput::empty_dir(rel));
    }
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let child_rel = format!("{rel}/{name}");
        if scrub_rule.is_some_and(|sr| sr.omits_input(&child_rel)) {
            continue;
        }
        let p = e.path();
        if lazy.contains_key(&child_rel) {
            continue;
        }
        // Junctions and other reparse points on Windows are not `is_symlink` to the standard
        // library but are followed all the same.
        // Elsewhere the directory entry already says, with no further lstat.
        let is_link = e.file_type().is_ok_and(|t| t.is_symlink())
            || (cfg!(windows) && zel_vfs::is_junction_or_symlink(&p));
        if is_link {
            match crate::merkle::link_chain_keys(&p) {
                Some(t) => ancestors.link_targets.extend(t),
                None => ancestors.saw_link = true,
            }
        }
        match std::fs::metadata(&p) {
            Ok(md) if md.is_dir() => {
                let id = ancestors.enter(&p)?;
                let res = expand_dir(&p, &child_rel, out, lazy, scrub_rule, ancestors);
                ancestors.leave(&id);
                res?;
            }
            Ok(_) => {
                out.push(MerkleInput::file(&child_rel, p, INPUT_FILES_ARE_EXECUTABLE));
            }
            Err(_) => {}
        }
    }
    Ok(())
}

static ATOMIC_OUT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Writes `dest` atomically via a sibling temporary file + permissions + `rename`.
pub(crate) fn write_atomic_output(dest: &Path, data: &[u8], executable: bool) -> io::Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let n = ATOMIC_OUT_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = dest
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out".into());
    let tmp = parent.join(format!(".zel-dl-{fname}-{}-{n}.tmp", std::process::id()));
    std::fs::write(&tmp, data)?;
    set_executable(&tmp, executable);
    let _ = crate::merkle::remove_existing_entry(dest);
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Resolves `target` relative to `link_rel`'s parent directory, returning an execroot-relative
/// `/`-separated path if it remains inside `execroot`.
pub(crate) fn resolve_execroot_symlink(
    link_rel: &str,
    target: &Path,
    execroot: &Path,
) -> Option<String> {
    #[cfg(windows)]
    {
        let target_s = crate::merkle::strip_windows_device_prefix(&target.to_string_lossy());
        if crate::merkle::is_windows_path_str_absolute(&target_s) {
            let root_s = crate::merkle::strip_windows_device_prefix(&execroot.to_string_lossy());
            let rel = crate::merkle::strip_windows_prefix_case_insensitive(&target_s, &root_s)?;
            if rel.is_empty() {
                return None;
            }
            return normalize_rel_components(Path::new(&rel.replace('\\', "/")));
        }
        let parent = Path::new(link_rel)
            .parent()
            .unwrap_or_else(|| Path::new(""));
        normalize_rel_components(&parent.join(target_s.replace('\\', "/")))
    }
    #[cfg(not(windows))]
    {
        if target.is_absolute() {
            let rel = target.strip_prefix(execroot).ok()?;
            return normalize_rel_components(rel);
        }
        let parent = Path::new(link_rel)
            .parent()
            .unwrap_or_else(|| Path::new(""));
        normalize_rel_components(&parent.join(target))
    }
}

fn normalize_rel_components(p: &Path) -> Option<String> {
    let mut stack: Vec<String> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(s) => stack.push(s.to_string_lossy().into_owned()),
            Component::ParentDir => {
                stack.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if stack.is_empty() {
        None
    } else {
        Some(stack.join("/"))
    }
}

#[cfg(test)]
mod expand_dir_cycle_tests {
    use super::*;

    fn make_dir_symlink(target: &Path, link: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(target, link)
        }
    }

    #[test]
    fn expand_dir_detects_relative_and_absolute_cycles_and_allows_dag_diamonds() {
        let base = std::env::temp_dir().join(format!("zel-expand-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("tree_in");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();

        // 1. Relative symlink cycle (`sub/rel_up -> ..`) must fail without recursing infinitely.
        let rel_loop = root.join("sub/rel_up");
        make_dir_symlink(Path::new(".."), &rel_loop).unwrap();
        let mut ancestors = crate::merkle::AncestorDirs::for_root(&root).unwrap();
        let mut out = Vec::new();
        let err = expand_dir(
            &root,
            "tree_in",
            &mut out,
            &BTreeMap::new(),
            None,
            &mut ancestors,
        )
        .expect_err("relative directory symlink cycle must return Err");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        crate::merkle::remove_existing_entry(&rel_loop).unwrap();

        // 2. Absolute symlink cycle (`sub/abs_up -> abs_root`) must fail without recursing infinitely.
        let abs_root = std::fs::canonicalize(&root).unwrap();
        let abs_loop = root.join("sub/abs_up");
        make_dir_symlink(&abs_root, &abs_loop).unwrap();
        let mut ancestors = crate::merkle::AncestorDirs::for_root(&root).unwrap();
        let mut out = Vec::new();
        let err = expand_dir(
            &root,
            "tree_in",
            &mut out,
            &BTreeMap::new(),
            None,
            &mut ancestors,
        )
        .expect_err("absolute directory symlink cycle must return Err");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        crate::merkle::remove_existing_entry(&abs_loop).unwrap();

        // 3. Sibling symlinks to the same external directory (DAG diamond) must succeed.
        let shared = base.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("v.txt"), b"val").unwrap();
        let abs_shared = std::fs::canonicalize(&shared).unwrap();
        let s1 = root.join("s1");
        let s2 = root.join("s2");
        make_dir_symlink(&abs_shared, &s1).unwrap();
        make_dir_symlink(&abs_shared, &s2).unwrap();

        let mut ancestors = crate::merkle::AncestorDirs::for_root(&root).unwrap();
        let mut out = Vec::new();
        expand_dir(
            &root,
            "tree_in",
            &mut out,
            &BTreeMap::new(),
            None,
            &mut ancestors,
        )
        .expect("sibling symlinks to the same non-ancestor directory must succeed");
        assert!(out.iter().any(|i| i.path == "tree_in/s1/v.txt"));
        assert!(out.iter().any(|i| i.path == "tree_in/s2/v.txt"));

        crate::merkle::remove_existing_entry(&s1).unwrap();
        crate::merkle::remove_existing_entry(&s2).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn expand_dir_marks_every_input_file_executable_like_bazel() {
        let base = std::env::temp_dir().join(format!("zel-expand-exec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("src_dir");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("plain.txt"), b"p").unwrap();
        let mut out = Vec::new();
        let mut ancestors = crate::merkle::AncestorDirs::for_root(&root).unwrap();
        expand_dir(
            &root,
            "src_dir",
            &mut out,
            &BTreeMap::new(),
            None,
            &mut ancestors,
        )
        .unwrap();
        let [input] = out.as_slice() else {
            panic!("expected one input, got {}", out.len());
        };
        assert!(matches!(
            &input.kind,
            InputKind::File {
                executable: true,
                ..
            }
        ));
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// Maps an exec-root relative path with `mapper` (identity for a no-op mapper).
fn map_exec_path(mapper: &zel_sandbox::PathMapper, path: &str) -> String {
    if mapper.is_noop() {
        path.to_string()
    } else {
        mapper
            .map(&zel_vfs::PathFragment::create(path))
            .path_string()
            .to_string()
    }
}

/// `r` (with real output paths) as stored in the caches: with the mapped output paths.
fn map_result_paths(r: &ActionResult, spawn: &Spawn) -> ActionResult {
    if spawn.path_mapper.is_noop() {
        return r.clone();
    }
    rewrite_result_paths(r.clone(), |p| map_exec_path(&spawn.path_mapper, p))
}

/// Applies `f` to every output path of `r`.
fn rewrite_result_paths(mut r: ActionResult, f: impl Fn(&str) -> String) -> ActionResult {
    for o in &mut r.output_files {
        o.path = f(&o.path);
    }
    for d in &mut r.output_directories {
        d.path = f(&d.path);
    }
    for s in r
        .output_symlinks
        .iter_mut()
        .chain(r.output_file_symlinks.iter_mut())
        .chain(r.output_directory_symlinks.iter_mut())
    {
        s.path = f(&s.path);
    }
    r
}

/// Inverse of the output mapping done when the action was built: results (cached or executed)
/// name the mapped output paths, the rest of the runner works with the real ones.
fn unmap_result_paths(r: ActionResult, spawn: &Spawn) -> ActionResult {
    if spawn.path_mapper.is_noop() {
        return r;
    }
    let reverse: HashMap<String, String> = spawn
        .outputs
        .iter()
        .map(|o| o.path_string().to_string())
        .chain(tree_outputs(spawn))
        .map(|real| (map_exec_path(&spawn.path_mapper, &real), real))
        .collect();
    rewrite_result_paths(r, |p| {
        reverse.get(p).cloned().unwrap_or_else(|| p.to_string())
    })
}

#[cfg(test)]
mod path_mapping_tests {
    use super::*;

    #[test]
    fn map_result_paths_is_identity_without_mapper() {
        let mut r = ActionResult::default();
        r.output_files.push(OutputFile {
            path: "bazel-out/k8-opt/bin/p/o.txt".into(),
            ..Default::default()
        });
        let got = map_result_paths(&r, &Spawn::default());
        assert_eq!(got.output_files[0].path, "bazel-out/k8-opt/bin/p/o.txt");
    }

    #[test]
    fn results_round_trip_through_the_output_mapping() {
        let mapper = zel_sandbox::PathMapper::Stripping {
            output_root: zel_vfs::PathFragment::create("bazel-out"),
        };
        let spawn = Spawn {
            outputs: vec!["bazel-out/k8-opt/bin/p/o.txt".into()],
            path_mapper: mapper.clone(),
            ..Default::default()
        };
        let mut r = ActionResult::default();
        r.output_files.push(OutputFile {
            path: "bazel-out/cfg/bin/p/o.txt".into(),
            ..Default::default()
        });
        let real = unmap_result_paths(r, &spawn);
        assert_eq!(real.output_files[0].path, "bazel-out/k8-opt/bin/p/o.txt");
        let mapped = rewrite_result_paths(real, |p| map_exec_path(&mapper, p));
        assert_eq!(mapped.output_files[0].path, "bazel-out/cfg/bin/p/o.txt");
    }
}

/// The worker that produced an action result (`ExecutedActionMetadata.worker`).
fn executor_hostname(r: &ActionResult) -> Option<String> {
    r.execution_metadata
        .as_ref()
        .map(|m| m.worker.clone())
        .filter(|w| !w.is_empty())
}
