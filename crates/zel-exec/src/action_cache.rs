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

//! `CompactPersistentActionCache` / `ActionCacheChecker` semantics.
//!
//! One entry per *primary output* exec path (`ActionCache.Entry`):
//!
//! * `action_key`: fingerprint of everything that defines the action itself — mnemonic, command
//!   line, environment, execution requirements, declared inputs/outputs, and for non-spawn
//!   actions their payload — computed with the configured `--digest_function`,
//! * `used_client_env_digest`: digest of the client environment variables the action used,
//! * `md_digest`: digest over `(input path, input content digest)` for all inputs *including
//!   discovered inputs* (so input content changes re-execute the action),
//! * `files`: digest of every output file as it was after the action ran (a modified output is
//!   re-created),
//! * `discovered_inputs`: paths discovered during execution (e.g. from `.d` files).
//!
//! `ActionCacheChecker.mustExecute` reports why an action must run (`MustExecuteReason`).
//! Persistence: a versioned binary file with an interned string table, written atomically on
//! `save`; a file that is unreadable, from another version or written with a different digest
//! function is discarded (Bazel: "Failed to load action cache ... cache will be rebuilt").

use crate::digest::DigestFunction;
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use zel_vfs::{FileSystem, PathFragment};

const MAGIC: &[u8; 8] = b"ZELACv2\0";
/// The previous format, without remote output metadata; still readable.
const MAGIC_V1: &[u8; 8] = b"ZELACv1\0";

/// `ActionCacheStatistics.MissReason` in proto enum order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissReason {
    DifferentActionKey = 0,
    DifferentDeps = 1,
    DifferentEnvironment = 2,
    DifferentFiles = 3,
    CorruptedCacheEntry = 4,
    NotCached = 5,
    UnconditionalExecution = 6,
    DigestMismatch = 7,
}

impl MissReason {
    pub const ALL: [MissReason; 8] = [
        MissReason::DifferentActionKey,
        MissReason::DifferentDeps,
        MissReason::DifferentEnvironment,
        MissReason::DifferentFiles,
        MissReason::CorruptedCacheEntry,
        MissReason::NotCached,
        MissReason::UnconditionalExecution,
        MissReason::DigestMismatch,
    ];

    pub fn proto_name(self) -> &'static str {
        match self {
            MissReason::DifferentActionKey => "DIFFERENT_ACTION_KEY",
            MissReason::DifferentDeps => "DIFFERENT_DEPS",
            MissReason::DifferentEnvironment => "DIFFERENT_ENVIRONMENT",
            MissReason::DifferentFiles => "DIFFERENT_FILES",
            MissReason::CorruptedCacheEntry => "CORRUPTED_CACHE_ENTRY",
            MissReason::NotCached => "NOT_CACHED",
            MissReason::UnconditionalExecution => "UNCONDITIONAL_EXECUTION",
            MissReason::DigestMismatch => "DIGEST_MISMATCH",
        }
    }
}

/// `ActionCacheStatistics` collected for the current build (`PostableActionCacheStats`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionCacheStats {
    pub size_in_bytes: u64,
    pub save_time_in_ms: u64,
    /// Reported only for the invocation that loaded the cache (`getLoadTime` resets it).
    pub load_time_in_ms: u64,
    pub hits: i32,
    pub misses: [i32; 8],
}

static PENDING_STATS: Mutex<ActionCacheStats> = Mutex::new(ActionCacheStats {
    size_in_bytes: 0,
    save_time_in_ms: 0,
    load_time_in_ms: 0,
    hits: 0,
    misses: [0; 8],
});

fn pending() -> std::sync::MutexGuard<'static, ActionCacheStats> {
    PENDING_STATS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `ActionCache.accountHit`.
pub fn account_hit() {
    pending().hits += 1;
}

/// `ActionCache.accountMiss`.
pub fn account_miss(reason: MissReason) {
    pending().misses[reason as usize] += 1;
}

/// `ActionCache.resetStatistics`: clears the hit/miss counters at the start of a command.
pub fn reset_statistics() {
    // The load time stays: it is reported once, by the invocation after the load.
    let mut p = pending();
    p.hits = 0;
    p.misses = [0; 8];
    p.size_in_bytes = 0;
    p.save_time_in_ms = 0;
}

/// Takes the statistics gathered since the last call (hit/miss counters, size and save time of
/// the last save, and the load time if the cache was loaded by this invocation).
pub fn take_statistics() -> ActionCacheStats {
    let mut p = pending();
    let out = p.clone();
    *p = ActionCacheStats::default();
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionCacheEntry {
    pub action_key: String,
    pub used_client_env_digest: String,
    pub md_digest: String,
    pub files: BTreeMap<String, String>,
    pub discovered_inputs: Vec<String>,
    /// Outputs known only by digest (`--remote_download_outputs=minimal`/`toplevel`) with the time
    /// their remote lease is trusted until (`ActionCache.Entry`'s remote file metadata).
    pub remote_outputs: BTreeMap<String, zel_remote::spawn_runner::PersistedRemoteOutput>,
}

/// Why `ActionCacheChecker.mustExecute` decided to run an action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MustExecuteReason {
    NotCached,
    DifferentActionKey,
    DifferentEnvironment,
    DifferentFiles,
    DifferentDeps,
    OutputsMissing,
    /// Cache hit: nothing to execute.
    UpToDate,
}

impl MustExecuteReason {
    /// The `--explain` text (`ActionCacheChecker.Token` / `MissReason` descriptions).
    pub fn explanation(&self) -> &'static str {
        match self {
            MustExecuteReason::NotCached => "no entry in the cache (action is new)",
            MustExecuteReason::DifferentActionKey => "action command has changed",
            MustExecuteReason::DifferentEnvironment => "action environment has changed",
            MustExecuteReason::DifferentFiles => "one of the files has changed",
            MustExecuteReason::DifferentDeps => "the set of input files has changed",
            MustExecuteReason::OutputsMissing => "output file(s) missing",
            MustExecuteReason::UpToDate => "up to date",
        }
    }
}

#[derive(Debug)]
pub struct CompactPersistentActionCache {
    entries: Mutex<BTreeMap<String, Arc<ActionCacheEntry>>>,
    digest: DigestFunction,
    /// Set when `load_from_disk` discarded an unusable cache file.
    pub load_warning: Mutex<Option<String>>,
    /// Whether hits/misses against this cache feed `ActionCacheStatistics`; false for the
    /// throwaway cache used with `--nouse_action_cache`.
    track_statistics: bool,
    /// Entries changed since the cache was loaded from or saved to `persisted`.
    dirty: std::sync::atomic::AtomicBool,
    /// The file the cache was last loaded from or saved to, and the size it had.
    persisted: Mutex<Option<(String, u64)>>,
    /// Held for a whole `save_to_disk`: saves run one at a time, so a snapshot encoded earlier
    /// can never be renamed over a later one (which would leave `dirty` clear on a stale file).
    save_lock: Mutex<()>,
}

impl Default for CompactPersistentActionCache {
    fn default() -> Self {
        Self::with_digest(DigestFunction::default())
    }
}

// ----- binary encoding helpers -----

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        if v < 0x80 {
            out.push(v as u8);
            return;
        }
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
}

fn get_varint(b: &[u8], pos: &mut usize) -> Option<u64> {
    let mut r = 0u64;
    let mut shift = 0;
    loop {
        let c = *b.get(*pos)?;
        *pos += 1;
        r |= ((c & 0x7f) as u64) << shift;
        if c & 0x80 == 0 {
            return Some(r);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

struct Indexer<'a> {
    ids: std::collections::HashMap<&'a str, u64>,
    list: Vec<&'a str>,
}

impl<'a> Indexer<'a> {
    fn id(&mut self, s: &'a str) -> u64 {
        if let Some(i) = self.ids.get(s) {
            return *i;
        }
        let i = self.list.len() as u64;
        self.ids.insert(s, i);
        self.list.push(s);
        i
    }
}

impl CompactPersistentActionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_digest(digest: DigestFunction) -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            digest,
            load_warning: Mutex::new(None),
            track_statistics: true,
            dirty: std::sync::atomic::AtomicBool::new(true),
            persisted: Mutex::new(None),
            save_lock: Mutex::new(()),
        }
    }

    /// A cache whose lookups are not accounted in `ActionCacheStatistics`.
    pub fn without_statistics(mut self) -> Self {
        self.track_statistics = false;
        self
    }

    /// `ActionCache.accountHit`.
    pub fn account_hit(&self) {
        if self.track_statistics {
            account_hit();
        }
    }

    /// `ActionCache.accountMiss`.
    pub fn account_miss(&self, reason: MissReason) {
        if self.track_statistics {
            account_miss(reason);
        }
    }

    pub fn digest_function(&self) -> DigestFunction {
        self.digest
    }

    /// Loads the cache; an unusable file yields an empty cache and sets `load_warning`.
    pub fn load_from_disk(fs: &dyn FileSystem, cache_file: &PathFragment) -> Self {
        Self::load_from_disk_with(fs, cache_file, DigestFunction::default())
    }

    pub fn load_from_disk_with(
        fs: &dyn FileSystem,
        cache_file: &PathFragment,
        digest: DigestFunction,
    ) -> Self {
        let cache = Self::with_digest(digest);
        let started = std::time::Instant::now();
        let Ok(bytes) = fs.read_file(cache_file) else {
            return cache;
        };
        let decoded = Self::decode(&bytes, digest);
        pending().load_time_in_ms = started.elapsed().as_millis() as u64;
        match decoded {
            Ok(map) => {
                *cache.entries.lock().unwrap() = map;
                *cache.persisted.lock().unwrap() =
                    Some((cache_file.path_string().to_string(), bytes.len() as u64));
                cache.dirty.store(false, Ordering::Release);
            }
            Err(e) => {
                *cache.load_warning.lock().unwrap() = Some(format!(
                    "Failed to load action cache: {e}. Cache will be rebuilt (all actions will re-execute)."
                ));
            }
        }
        cache
    }

    fn decode(
        b: &[u8],
        digest: DigestFunction,
    ) -> Result<BTreeMap<String, Arc<ActionCacheEntry>>, String> {
        let v2 = b.len() >= MAGIC.len() && &b[..MAGIC.len()] == MAGIC;
        if !v2 && (b.len() < MAGIC_V1.len() || &b[..MAGIC_V1.len()] != MAGIC_V1) {
            return Err("bad magic / unsupported action cache version".into());
        }
        let mut pos = MAGIC.len();
        let trunc = || "truncated action cache".to_string();
        let name_len = get_varint(b, &mut pos).ok_or_else(trunc)? as usize;
        let name = std::str::from_utf8(b.get(pos..pos + name_len).ok_or_else(trunc)?)
            .map_err(|e| e.to_string())?;
        pos += name_len;
        if name != digest.name() {
            return Err(format!(
                "action cache was written with digest function {name}, current is {}",
                digest.name()
            ));
        }
        let n_strings = get_varint(b, &mut pos).ok_or_else(trunc)? as usize;
        let mut strings = Vec::with_capacity(n_strings);
        for _ in 0..n_strings {
            let l = get_varint(b, &mut pos).ok_or_else(trunc)? as usize;
            let s = std::str::from_utf8(b.get(pos..pos + l).ok_or_else(trunc)?)
                .map_err(|e| e.to_string())?;
            pos += l;
            strings.push(s.to_string());
        }
        let s = |i: u64| {
            strings
                .get(i as usize)
                .cloned()
                .ok_or_else(|| "bad string index".to_string())
        };
        let n_entries = get_varint(b, &mut pos).ok_or_else(trunc)? as usize;
        let mut map = BTreeMap::new();
        for _ in 0..n_entries {
            let key = s(get_varint(b, &mut pos).ok_or_else(trunc)?)?;
            let mut e = ActionCacheEntry {
                action_key: s(get_varint(b, &mut pos).ok_or_else(trunc)?)?,
                used_client_env_digest: s(get_varint(b, &mut pos).ok_or_else(trunc)?)?,
                md_digest: s(get_varint(b, &mut pos).ok_or_else(trunc)?)?,
                ..Default::default()
            };
            let nf = get_varint(b, &mut pos).ok_or_else(trunc)?;
            for _ in 0..nf {
                let p = s(get_varint(b, &mut pos).ok_or_else(trunc)?)?;
                let d = s(get_varint(b, &mut pos).ok_or_else(trunc)?)?;
                e.files.insert(p, d);
            }
            let nd = get_varint(b, &mut pos).ok_or_else(trunc)?;
            for _ in 0..nd {
                e.discovered_inputs
                    .push(s(get_varint(b, &mut pos).ok_or_else(trunc)?)?);
            }
            if v2 {
                let nr = get_varint(b, &mut pos).ok_or_else(trunc)?;
                for _ in 0..nr {
                    let p = s(get_varint(b, &mut pos).ok_or_else(trunc)?)?;
                    let hash = s(get_varint(b, &mut pos).ok_or_else(trunc)?)?;
                    let size_bytes = get_varint(b, &mut pos).ok_or_else(trunc)? as i64;
                    let executable = get_varint(b, &mut pos).ok_or_else(trunc)? != 0;
                    let expires_at_ms = get_varint(b, &mut pos).ok_or_else(trunc)?;
                    e.remote_outputs.insert(
                        p,
                        zel_remote::spawn_runner::PersistedRemoteOutput {
                            hash,
                            size_bytes,
                            executable,
                            expires_at_ms,
                        },
                    );
                }
            }
            map.insert(key, Arc::new(e));
        }
        // Trailing checksum guards against partial writes.
        let body_end = pos;
        let want = b.get(pos..pos + 8).ok_or_else(trunc)?;
        let got = crate::digest::sha1(&b[..body_end]);
        if want != &got[..8] {
            return Err("checksum mismatch".into());
        }
        Ok(map)
    }

    pub fn encode(&self) -> Vec<u8> {
        let entries = self.entries.lock().unwrap();
        let mut ix = Indexer {
            ids: std::collections::HashMap::new(),
            list: Vec::new(),
        };
        let mut body = Vec::new();
        put_varint(&mut body, entries.len() as u64);
        for (k, e) in entries.iter() {
            put_varint(&mut body, ix.id(k));
            put_varint(&mut body, ix.id(&e.action_key));
            put_varint(&mut body, ix.id(&e.used_client_env_digest));
            put_varint(&mut body, ix.id(&e.md_digest));
            put_varint(&mut body, e.files.len() as u64);
            for (p, d) in &e.files {
                put_varint(&mut body, ix.id(p));
                put_varint(&mut body, ix.id(d));
            }
            put_varint(&mut body, e.discovered_inputs.len() as u64);
            for d in &e.discovered_inputs {
                put_varint(&mut body, ix.id(d));
            }
            put_varint(&mut body, e.remote_outputs.len() as u64);
            for (p, o) in &e.remote_outputs {
                put_varint(&mut body, ix.id(p));
                put_varint(&mut body, ix.id(&o.hash));
                put_varint(&mut body, o.size_bytes.max(0) as u64);
                put_varint(&mut body, o.executable as u64);
                put_varint(&mut body, o.expires_at_ms);
            }
        }
        let mut out = MAGIC.to_vec();
        put_varint(&mut out, self.digest.name().len() as u64);
        out.extend_from_slice(self.digest.name().as_bytes());
        put_varint(&mut out, ix.list.len() as u64);
        for s in &ix.list {
            put_varint(&mut out, s.len() as u64);
            out.extend_from_slice(s.as_bytes());
        }
        out.extend_from_slice(&body);
        let sum = crate::digest::sha1(&out);
        out.extend_from_slice(&sum[..8]);
        out
    }

    /// Atomic save (write to a temp file, then rename).
    pub fn save_to_disk(&self, fs: &dyn FileSystem, cache_file: &PathFragment) -> io::Result<()> {
        if let Some(parent) = cache_file.parent_directory() {
            fs.create_directory_and_parents(&parent)?;
        }
        let _one_save_at_a_time = self
            .save_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Nothing changed since the file was loaded or written (a build in which every action
        // was up to date): it is still what the cache holds.
        if !self.dirty.load(Ordering::Acquire) {
            let kept = self
                .persisted
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(path, _)| path == cache_file.path_string())
                .map(|(_, size)| *size);
            if let Some(size) = kept.filter(|_| fs.exists(cache_file, false)) {
                let mut p = pending();
                p.size_in_bytes = size;
                p.save_time_in_ms = 0;
                return Ok(());
            }
        }
        let started = std::time::Instant::now();
        let tmp = PathFragment::create(&format!("{}.tmp", cache_file.path_string()));
        // Changes made while the cache is encoded and written are saved by the next call.
        self.dirty.store(false, Ordering::Release);
        let bytes = self.encode();
        let result = fs
            .write_file(&tmp, &bytes)
            .and_then(|_| fs.rename(&tmp, cache_file));
        if result.is_ok() {
            *self.persisted.lock().unwrap() =
                Some((cache_file.path_string().to_string(), bytes.len() as u64));
        } else {
            self.dirty.store(true, Ordering::Release);
        }
        let mut p = pending();
        p.size_in_bytes = if result.is_ok() {
            bytes.len() as u64
        } else {
            0
        };
        p.save_time_in_ms = started.elapsed().as_millis() as u64;
        result
    }

    /// `bazel dump --action_cache` (`CompactPersistentActionCache.dump`): the record count and
    /// every record sorted by key, in Bazel's textual layout.
    pub fn dump(&self, out: &mut Vec<u8>) {
        use std::io::Write;
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = writeln!(out, "Action cache ({} records):", entries.len());
        for (i, (key, e)) in entries.iter().enumerate() {
            let _ = writeln!(out, "  {i} -> {key}");
            let _ = writeln!(out, "  digest = {}", e.action_key);
            if !e.discovered_inputs.is_empty() {
                let _ = writeln!(out, "  discoveredInputPaths =");
                let mut d = e.discovered_inputs.clone();
                d.sort();
                for p in d {
                    let _ = writeln!(out, "    {p}");
                }
            }
            if !e.files.is_empty() {
                let _ = writeln!(out, "  outputFileMetadata =");
                for (p, m) in &e.files {
                    let _ = writeln!(out, "    {p} = {m}");
                }
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Shared handle to the entry; the lock is held only for the map lookup, with no deep clone.
    pub fn get_entry(&self, primary_output: &str) -> Option<Arc<ActionCacheEntry>> {
        self.entries.lock().unwrap().get(primary_output).cloned()
    }

    /// Whether an entry for `primary_output` exists and was recorded with `action_key`.
    pub fn entry_matches_key(&self, primary_output: &str, action_key: &str) -> bool {
        self.entries
            .lock()
            .unwrap()
            .get(primary_output)
            .is_some_and(|e| e.action_key == action_key)
    }

    /// Snapshot of `(primary_output_exec_path -> discovered_inputs)` for `aquery --noinclude_pruned_inputs`.
    pub fn discovered_inputs_by_output(&self) -> BTreeMap<String, Vec<String>> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .map(|(k, e)| (k.clone(), e.discovered_inputs.clone()))
            .collect()
    }

    pub fn put_entry(&self, primary_output: &str, entry: ActionCacheEntry) {
        self.entries
            .lock()
            .unwrap()
            .insert(primary_output.to_string(), Arc::new(entry));
        // After the change: a save that clears the flag while this runs still writes it later.
        self.dirty.store(true, Ordering::Release);
    }

    pub fn remove(&self, output_exec_path: &str) {
        if self
            .entries
            .lock()
            .unwrap()
            .remove(output_exec_path)
            .is_some()
        {
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Removes the entries keyed by each of `output_exec_paths` (`ActionCacheChecker` eviction
    /// across every output key of an action, not only the primary one).
    pub fn remove_all<'a>(&self, output_exec_paths: impl IntoIterator<Item = &'a str>) {
        let mut entries = self.entries.lock().unwrap();
        for p in output_exec_paths {
            if entries.remove(p).is_some() {
                self.dirty.store(true, Ordering::Release);
            }
        }
    }

    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
        self.dirty.store(true, Ordering::Release);
    }

    // -- legacy simple-string API (kept for existing callers) --

    pub fn get(&self, output_exec_path: &str) -> Option<String> {
        self.get_entry(output_exec_path)
            .map(|e| e.action_key.clone())
    }

    pub fn put(&self, output_exec_path: String, fingerprint: String) {
        let mut e = self
            .get_entry(&output_exec_path)
            .map(|e| (*e).clone())
            .unwrap_or_default();
        e.action_key = fingerprint;
        self.put_entry(&output_exec_path, e);
    }

    // ------------------------------------------------------------------ ActionCacheChecker

    /// Fingerprints the parts of an action that define it (`Action.computeKey`).
    pub fn compute_action_key(&self, parts: &ActionKeyParts) -> String {
        let mut b = Vec::new();
        let mut add = |s: &str| {
            b.extend_from_slice(&(s.len() as u64).to_le_bytes());
            b.extend_from_slice(s.as_bytes());
        };
        add("zel-action-key-v1");
        add(&parts.mnemonic);
        add(parts.kind.as_str());
        for a in &parts.command_line {
            add(a);
        }
        add("|env");
        for (k, v) in &parts.env {
            add(k);
            add(v);
        }
        if !parts.inherited_env.is_empty() || !parts.unset_env.is_empty() {
            add("|inherited_env");
            for n in &parts.inherited_env {
                add(n);
            }
            add("|unset_env");
            for n in &parts.unset_env {
                add(n);
            }
        }
        add("|exec_info");
        for (k, v) in &parts.execution_info {
            add(k);
            add(v);
        }
        add("|inputs");
        for i in &parts.input_paths {
            add(i);
        }
        add("|outputs");
        for o in &parts.output_paths {
            add(o);
        }
        if !parts.action_execution_salt.is_empty() {
            add("|action_execution_salt");
            add(&parts.action_execution_salt);
        }
        if let Some(guid) = &parts.path_mapping_guid {
            // `PathMappers.addToFingerprint`: path mapping changes the executed command line.
            add("|path_mapping");
            add(guid);
        }
        if parts.remote_cache_enabled {
            add("|remote_cache_enabled");
        }
        if !parts.remote_default_exec_properties.is_empty() {
            add("|remote_default_exec_properties");
            for (k, v) in &parts.remote_default_exec_properties {
                add(k);
                add(v);
            }
        }
        add("|payload");
        b.extend_from_slice(&parts.payload);
        self.digest.hex(&b)
    }

    /// `ActionCacheChecker` metadata digest: over sorted `(path, content digest)` of all inputs
    /// (declared + discovered). Missing/unreadable inputs (`None`) contribute only their exec path
    /// without any literal placeholder string (`ActionCacheChecker.addInputFileMetadata`).
    pub fn compute_md_digest(&self, inputs: &[(String, Option<String>)]) -> String {
        let mut v: Vec<&(String, Option<String>)> = inputs.iter().collect();
        v.sort();
        self.compute_md_digest_sorted(v.into_iter().map(|(p, d)| (p.as_str(), d.as_deref())))
    }

    /// Same bytes as [`Self::compute_md_digest`], for entries the caller has already sorted
    /// (by path, then digest) and deduplicated. Borrows everything, so no per-entry clones.
    pub fn compute_md_digest_sorted<'a>(
        &self,
        sorted: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    ) -> String {
        let mut b = Vec::new();
        for (p, d) in sorted {
            b.extend_from_slice(p.as_bytes());
            b.push(0);
            match d {
                Some(dig) => {
                    b.push(1);
                    b.extend_from_slice(dig.as_bytes());
                    b.push(0);
                }
                None => {
                    b.push(0);
                }
            }
        }
        self.digest.hex(&b)
    }

    pub fn client_env_digest(&self, used: &BTreeMap<String, String>) -> String {
        let mut b = Vec::new();
        for (k, v) in used {
            b.extend_from_slice(k.as_bytes());
            b.push(b'=');
            b.extend_from_slice(v.as_bytes());
            b.push(0);
        }
        self.digest.hex(&b)
    }

    /// `ActionCacheChecker.mustExecute`. `current_inputs` must contain declared inputs and (from
    /// the recorded entry) discovered inputs; `current_outputs` maps each output path to its
    /// current digest (`None` = missing).
    pub fn must_execute(
        &self,
        primary_output: &str,
        action_key: &str,
        client_env_digest: &str,
        md_digest_of: &dyn Fn(&[String]) -> String,
        current_outputs: &[(String, Option<String>)],
    ) -> MustExecuteReason {
        let Some(e) = self.get_entry(primary_output) else {
            return MustExecuteReason::NotCached;
        };
        if e.action_key != action_key {
            return MustExecuteReason::DifferentActionKey;
        }
        if e.used_client_env_digest != client_env_digest {
            return MustExecuteReason::DifferentEnvironment;
        }
        if current_outputs.iter().any(|(_, d)| d.is_none()) {
            return MustExecuteReason::OutputsMissing;
        }
        if md_digest_of(&e.discovered_inputs) != e.md_digest {
            return MustExecuteReason::DifferentDeps;
        }
        for (p, d) in current_outputs {
            if e.files.get(p) != d.as_ref() {
                return MustExecuteReason::DifferentFiles;
            }
        }
        MustExecuteReason::UpToDate
    }
}

/// The kind of action being fingerprinted by `compute_action_key`; its name is part of the key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ActionKind {
    #[default]
    Spawn,
    FileWrite,
    SourceSymlinkManifest,
    Symlink,
    Template,
    BuildInfoTranslate,
    MapDirectory,
}

impl ActionKind {
    /// The name hashed into the action key (stable: changing it invalidates action caches).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::FileWrite => "file_write",
            Self::SourceSymlinkManifest => "source_symlink_manifest",
            Self::Symlink => "symlink",
            Self::Template => "template",
            Self::BuildInfoTranslate => "build_info_translate",
            Self::MapDirectory => "map_directory",
        }
    }
}

/// Inputs to `compute_action_key`.
#[derive(Debug, Clone, Default)]
pub struct ActionKeyParts {
    pub mnemonic: String,
    pub kind: ActionKind,
    pub command_line: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Names of the variables inherited from the client environment (their values are tracked by
    /// the used-client-env digest) and of the explicitly unset ones (`ActionEnvironment.addTo`).
    pub inherited_env: Vec<String>,
    pub unset_env: Vec<String>,
    pub execution_info: BTreeMap<String, String>,
    pub input_paths: Vec<String>,
    pub output_paths: Vec<String>,
    pub remote_cache_enabled: bool,
    pub remote_default_exec_properties: BTreeMap<String, String>,
    pub payload: Vec<u8>,
    pub action_execution_salt: String,
    /// `StrippingPathMapper.GUID` when `--experimental_output_paths=strip` applies to the action.
    pub path_mapping_guid: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_vfs::InMemoryFileSystem;

    #[test]
    fn concurrent_saves_leave_a_file_holding_every_entry() {
        let fs = InMemoryFileSystem::default();
        let file = PathFragment::create("/ob/action_cache.bin");
        let c = CompactPersistentActionCache::new();
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (c, fs, file) = (&c, &fs, &file);
                scope.spawn(move || {
                    c.put(format!("{i}.o"), format!("k{i}"));
                    c.save_to_disk(fs, file).unwrap();
                });
            }
        });
        // Saves run one at a time, so the last one encoded after every put.
        let loaded = CompactPersistentActionCache::load_from_disk(&fs, &file);
        for i in 0..8 {
            assert_eq!(loaded.get(&format!("{i}.o")), Some(format!("k{i}")));
        }
    }

    #[test]
    fn the_cache_is_written_again_only_when_it_changed() {
        let fs = InMemoryFileSystem::default();
        let file = PathFragment::create("/ob/action_cache.bin");
        let c = CompactPersistentActionCache::new();
        c.put("a.o".into(), "k1".into());
        c.save_to_disk(&fs, &file).unwrap();
        let written = fs.read_file(&file).unwrap();
        assert!(!written.is_empty());
        // Nothing changed: the file is left alone, and the size it had is still known (the
        // process-wide statistics are not read here: other tests reset them).
        fs.write_file(&file, b"left alone").unwrap();
        c.save_to_disk(&fs, &file).unwrap();
        assert_eq!(fs.read_file(&file).unwrap(), b"left alone");
        assert_eq!(
            c.persisted.lock().unwrap().as_ref().map(|(_, size)| *size),
            Some(written.len() as u64)
        );
        // A changed entry is saved, so is a removed one, and a file that went missing.
        c.put("b.o".into(), "k2".into());
        c.save_to_disk(&fs, &file).unwrap();
        let loaded = CompactPersistentActionCache::load_from_disk(&fs, &file);
        assert_eq!(loaded.get("b.o").as_deref(), Some("k2"));
        // A cache loaded from the file does not write it back until it changes.
        fs.write_file(&file, b"left alone").unwrap();
        loaded.save_to_disk(&fs, &file).unwrap();
        assert_eq!(fs.read_file(&file).unwrap(), b"left alone");
        loaded.remove("a.o");
        loaded.save_to_disk(&fs, &file).unwrap();
        let again = CompactPersistentActionCache::load_from_disk(&fs, &file);
        assert!(again.get("a.o").is_none() && again.get("b.o").is_some());
        fs.delete(&file).unwrap();
        again.save_to_disk(&fs, &file).unwrap();
        assert!(fs.exists(&file, false));
        // Saving somewhere else writes there.
        let other = PathFragment::create("/ob2/action_cache.bin");
        again.save_to_disk(&fs, &other).unwrap();
        assert!(fs.exists(&other, false));
    }

    #[test]
    fn statistics_count_hits_and_misses_per_reason() {
        reset_statistics();
        let _ = take_statistics();
        account_hit();
        account_hit();
        account_miss(MissReason::NotCached);
        account_miss(MissReason::DigestMismatch);
        account_miss(MissReason::DigestMismatch);
        let s = take_statistics();
        // The counters are process-wide, so concurrently running tests may add to them.
        assert!(s.hits >= 2);
        assert!(s.misses[MissReason::NotCached as usize] >= 1);
        assert!(s.misses[MissReason::DigestMismatch as usize] >= 2);
    }

    fn parts() -> ActionKeyParts {
        ActionKeyParts {
            mnemonic: "CppCompile".into(),
            kind: ActionKind::Spawn,
            command_line: vec!["gcc".into(), "-c".into(), "a.c".into()],
            env: [("A".to_string(), "1".to_string())].into(),
            inherited_env: vec![],
            unset_env: vec![],
            execution_info: BTreeMap::new(),
            remote_cache_enabled: false,
            remote_default_exec_properties: BTreeMap::new(),
            input_paths: vec!["a.c".into()],
            output_paths: vec!["a.o".into()],
            payload: vec![],
            action_execution_salt: String::new(),
            path_mapping_guid: None,
        }
    }

    #[test]
    fn action_key_covers_command_line_env_exec_info_and_digest_function() {
        let c = CompactPersistentActionCache::new();
        let base = c.compute_action_key(&parts());
        let mut p = parts();
        p.command_line.push("-O2".into());
        assert_ne!(c.compute_action_key(&p), base, "command line");
        let mut p = parts();
        p.env.insert("A".into(), "2".into());
        assert_ne!(c.compute_action_key(&p), base, "env");
        let mut p = parts();
        p.execution_info.insert("local".into(), "1".into());
        assert_ne!(c.compute_action_key(&p), base, "execution requirements");
        let mut p = parts();
        p.remote_cache_enabled = true;
        assert_ne!(c.compute_action_key(&p), base, "remote_cache_enabled");
        let mut p = parts();
        p.remote_default_exec_properties
            .insert("OSFamily".into(), "Linux".into());
        assert_ne!(
            c.compute_action_key(&p),
            base,
            "remote_default_exec_properties"
        );
        let mut p = parts();
        p.path_mapping_guid = Some("guid".into());
        assert_ne!(c.compute_action_key(&p), base, "path mapping");
        let mut p = parts();
        p.mnemonic = "X".into();
        assert_ne!(c.compute_action_key(&p), base);
        assert_eq!(c.compute_action_key(&parts()), base, "deterministic");
        for f in DigestFunction::ALL {
            let k = CompactPersistentActionCache::with_digest(f).compute_action_key(&parts());
            assert_eq!(k.len(), f.digest_length() * 2, "{f:?}");
        }
        assert_ne!(
            CompactPersistentActionCache::with_digest(DigestFunction::Sha1)
                .compute_action_key(&parts()),
            base
        );
    }

    #[test]
    fn md_digest_depends_on_discovered_inputs_and_contents() {
        let c = CompactPersistentActionCache::new();
        let a = c.compute_md_digest(&[
            ("a.c".into(), Some("d1".into())),
            ("a.h".into(), Some("d2".into())),
        ]);
        let reordered = c.compute_md_digest(&[
            ("a.h".into(), Some("d2".into())),
            ("a.c".into(), Some("d1".into())),
        ]);
        assert_eq!(a, reordered);
        let changed = c.compute_md_digest(&[
            ("a.c".into(), Some("d1".into())),
            ("a.h".into(), Some("d3".into())),
        ]);
        assert_ne!(a, changed);
        let fewer = c.compute_md_digest(&[("a.c".into(), Some("d1".into()))]);
        assert_ne!(a, fewer);
    }

    #[test]
    fn md_digest_sorted_matches_owned_and_is_pinned() {
        let c = CompactPersistentActionCache::new();
        let owned = [
            ("b.h".to_string(), None),
            ("a.c".to_string(), Some("d1".to_string())),
            ("a.c".to_string(), None),
        ];
        let mut sorted: Vec<(&str, Option<&str>)> = owned
            .iter()
            .map(|(p, d)| (p.as_str(), d.as_deref()))
            .collect();
        sorted.sort();
        assert_eq!(
            c.compute_md_digest(&owned),
            c.compute_md_digest_sorted(sorted)
        );
        // Wire format pinned independently of the helper: path NUL (1 digest NUL | 0).
        let expected = c.digest.hex(b"a.c\0\0a.c\0\x01d1\0b.h\0\0");
        assert_eq!(c.compute_md_digest(&owned), expected);
    }

    #[test]
    fn must_execute_reasons() {
        let c = CompactPersistentActionCache::new();
        let md = |paths: &[String]| paths.join(",");
        let out = vec![("a.o".to_string(), Some("od".to_string()))];
        assert_eq!(
            c.must_execute("a.o", "k", "e", &md, &out),
            MustExecuteReason::NotCached
        );
        c.put_entry(
            "a.o",
            ActionCacheEntry {
                action_key: "k".into(),
                used_client_env_digest: "e".into(),
                md_digest: "a.h".into(),
                files: [("a.o".to_string(), "od".to_string())].into(),
                discovered_inputs: vec!["a.h".into()],
                ..Default::default()
            },
        );
        assert_eq!(
            c.must_execute("a.o", "k", "e", &md, &out),
            MustExecuteReason::UpToDate
        );
        assert_eq!(
            c.must_execute("a.o", "k2", "e", &md, &out),
            MustExecuteReason::DifferentActionKey
        );
        assert_eq!(
            c.must_execute("a.o", "k", "e2", &md, &out),
            MustExecuteReason::DifferentEnvironment
        );
        assert_eq!(
            c.must_execute("a.o", "k", "e", &|_| "other".to_string(), &out),
            MustExecuteReason::DifferentDeps
        );
        assert_eq!(
            c.must_execute(
                "a.o",
                "k",
                "e",
                &md,
                &[("a.o".into(), Some("tampered".into()))]
            ),
            MustExecuteReason::DifferentFiles
        );
        assert_eq!(
            c.must_execute("a.o", "k", "e", &md, &[("a.o".into(), None)]),
            MustExecuteReason::OutputsMissing
        );
    }

    #[test]
    fn persistence_round_trip_and_corruption_handling() {
        let fs = InMemoryFileSystem::default();
        let file = PathFragment::create("/ob/action_cache/action_cache.blaze");
        let c = CompactPersistentActionCache::new();
        c.put_entry(
            "bazel-out/x/bin/a.o",
            ActionCacheEntry {
                action_key: "key".into(),
                used_client_env_digest: "env".into(),
                md_digest: "md".into(),
                files: [
                    ("bazel-out/x/bin/a.o".to_string(), "dig".to_string()),
                    ("bazel-out/x/bin/b.d".to_string(), "dig2".to_string()),
                ]
                .into(),
                discovered_inputs: vec!["x.h".into(), "y.h".into()],
                remote_outputs: [(
                    "bazel-out/x/bin/a.o".to_string(),
                    zel_remote::spawn_runner::PersistedRemoteOutput {
                        hash: "abc".into(),
                        size_bytes: 12,
                        executable: true,
                        expires_at_ms: 1_700_000_000_000,
                    },
                )]
                .into(),
            },
        );
        c.save_to_disk(&fs, &file).unwrap();
        let loaded = CompactPersistentActionCache::load_from_disk(&fs, &file);
        assert_eq!(
            loaded.get_entry("bazel-out/x/bin/a.o"),
            c.get_entry("bazel-out/x/bin/a.o")
        );
        assert!(loaded.load_warning.lock().unwrap().is_none());
        // Wrong digest function discards the cache.
        let other =
            CompactPersistentActionCache::load_from_disk_with(&fs, &file, DigestFunction::Blake3);
        assert!(other.is_empty());
        assert!(other
            .load_warning
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .contains("digest function SHA-256"));
        // Corrupt file.
        let mut bytes = fs.read_file(&file).unwrap();
        let n = bytes.len();
        bytes[n / 2] ^= 0xff;
        fs.write_file(&file, &bytes).unwrap();
        let bad = CompactPersistentActionCache::load_from_disk(&fs, &file);
        assert!(bad.is_empty());
        assert!(bad.load_warning.lock().unwrap().is_some());
        fs.write_file(&file, b"junk").unwrap();
        assert!(CompactPersistentActionCache::load_from_disk(&fs, &file)
            .load_warning
            .lock()
            .unwrap()
            .is_some());
    }
}
