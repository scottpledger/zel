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

//! `--disk_cache` (`remote/disk/DiskCacheClient.java`) and `CachePolicy`:
//! `<root>[/<digest fn>]/{ac,cas}/<first two hex chars>/<hash>` plus `<root>/tmp`.
//! Only `<root>` and `<root>/tmp` are created on startup; `ac/` and `cas/` shard directories are
//! created lazily when entries are written via fsynced temp files and atomic rename.
//! The `<digest fn>` directory is omitted for old-style digest functions (`enum <= 7`: SHA-256,
//! SHA-1, MD5, SHA-384, SHA-512) and included for newer functions (`blake3`).

use crate::digest::DigestFn;
use crate::merkle::{flatten_tree, BlobSource};
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};
use zel_proto::reapi::{ActionResult, Digest, Message, Tree};
use zel_vfs::PathFragment;

/// Mirrors Bazel's `CombinedCache.CachePolicy` (`NO_CACHE`, `REMOTE_CACHE_ONLY`,
/// `DISK_CACHE_ONLY`, `ANY_CACHE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CachePolicy {
    pub allow_remote_cache: bool,
    pub allow_disk_cache: bool,
}

impl CachePolicy {
    pub const NO_CACHE: Self = Self {
        allow_remote_cache: false,
        allow_disk_cache: false,
    };
    pub const REMOTE_CACHE_ONLY: Self = Self {
        allow_remote_cache: true,
        allow_disk_cache: false,
    };
    pub const DISK_CACHE_ONLY: Self = Self {
        allow_remote_cache: false,
        allow_disk_cache: true,
    };
    pub const ANY_CACHE: Self = Self {
        allow_remote_cache: true,
        allow_disk_cache: true,
    };

    pub const fn create(allow_remote_cache: bool, allow_disk_cache: bool) -> Self {
        Self {
            allow_remote_cache,
            allow_disk_cache,
        }
    }

    pub const fn add_remote_cache(self) -> Self {
        Self {
            allow_remote_cache: true,
            allow_disk_cache: self.allow_disk_cache,
        }
    }

    pub const fn allow_any_cache(self) -> bool {
        self.allow_remote_cache || self.allow_disk_cache
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Store {
    Ac,
    Cas,
}

/// Garbage collection policy for [`DiskCache`], mirroring Bazel's `CollectionPolicy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiskCacheGcPolicy {
    /// Maximum total cache size in bytes (`--experimental_disk_cache_gc_max_size`); `0` = unlimited.
    pub max_size: u64,
    /// Maximum entry age (`--experimental_disk_cache_gc_max_age`); `None` or zero = unlimited.
    pub max_age: Option<Duration>,
}

impl DiskCacheGcPolicy {
    pub fn is_enabled(&self) -> bool {
        self.max_size > 0 || self.max_age.is_some_and(|d| !d.is_zero())
    }
}

/// Summary statistics from a [`DiskCache::garbage_collect`] run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiskCacheGcStats {
    pub deleted_entries: u64,
    pub deleted_bytes: u64,
    pub remaining_entries: u64,
    pub remaining_bytes: u64,
    /// True if GC was skipped because another process or thread holds `<disk_cache>/gc.lock`.
    pub skipped_locked: bool,
}

/// RAII guard holding a non-blocking exclusive lock on `<disk_cache>/gc.lock`.
#[derive(Debug)]
pub struct GcLockGuard {
    _file: File,
}

#[cfg(unix)]
impl Drop for GcLockGuard {
    fn drop(&mut self) {
        // A forked child may still hold a duplicate descriptor until it execs.
        let _ = self._file.unlock();
    }
}

#[derive(Debug)]
pub struct DiskCache {
    root: PathBuf,
    ac_root: PathBuf,
    cas_root: PathBuf,
    tmp_root: PathBuf,
    pub digest_fn: DigestFn,
    check_ac_integrity: bool,
    verify_downloads: bool,
    capture_corrupted_dir: Option<PathBuf>,
}

impl DiskCache {
    /// SHA-256 layout, with action-result integrity checking.
    pub fn new(root: PathFragment) -> Self {
        Self::open(Path::new(root.path_string()), DigestFn::Sha256, true).unwrap_or_else(|_| {
            Self::unopened(Path::new(root.path_string()), DigestFn::Sha256, true)
        })
    }

    fn unopened(root: &Path, f: DigestFn, check: bool) -> Self {
        let fn_root = match f.resource_name() {
            Some(n) => root.join(n),
            None => root.to_path_buf(),
        };
        Self {
            root: root.to_path_buf(),
            ac_root: fn_root.join("ac"),
            cas_root: fn_root.join("cas"),
            tmp_root: root.join("tmp"),
            digest_fn: f,
            check_ac_integrity: check,
            verify_downloads: true,
            capture_corrupted_dir: None,
        }
    }

    pub fn open(root: &Path, f: DigestFn, check_ac_integrity: bool) -> io::Result<Self> {
        let c = Self::unopened(root, f, check_ac_integrity);
        // Bazel creates only `<root>` and `<root>/tmp` on startup; `ac/` and `cas/` are created lazily.
        std::fs::create_dir_all(&c.root)?;
        std::fs::create_dir_all(&c.tmp_root)?;
        Ok(c)
    }

    /// Creates a handle targeting `root` without creating directories on disk (used by idle GC
    /// so a missing or removed cache directory is not recreated).
    pub fn for_gc(root: &Path, f: DigestFn) -> Self {
        Self::unopened(root, f, true)
    }

    pub fn with_verification(
        mut self,
        verify_downloads: bool,
        capture_corrupted_dir: Option<PathBuf>,
    ) -> Self {
        self.verify_downloads = verify_downloads;
        self.capture_corrupted_dir = capture_corrupted_dir;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self, store: Store, hash: &str) -> PathBuf {
        let base = match store {
            Store::Ac => &self.ac_root,
            Store::Cas => &self.cas_root,
        };
        let prefix = if hash.len() >= 2 { &hash[..2] } else { "00" };
        base.join(prefix).join(hash)
    }

    pub fn temp_path(&self) -> PathBuf {
        self.tmp_root.join(zel_util::uuid_v4())
    }

    /// Updates the entry's mtime; returns whether it exists.
    pub fn refresh(&self, path: &Path) -> io::Result<bool> {
        #[cfg(windows)]
        {
            match std::fs::symlink_metadata(path) {
                Ok(_) => {
                    if let Ok(f) = open_for_mtime(path) {
                        let _ = f.set_modified(SystemTime::now());
                    }
                    Ok(true)
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            }
        }
        #[cfg(not(windows))]
        {
            touch_now(path)
        }
    }

    pub fn contains_blob(&self, d: &Digest) -> bool {
        if d.size_bytes == 0 {
            return true;
        }
        self.refresh(&self.path(Store::Cas, &d.hash))
            .unwrap_or(false)
    }

    fn save(
        &self,
        store: Store,
        hash: &str,
        write_fn: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let path = self.path(store, hash);
        if store == Store::Cas && self.refresh(&path)? {
            return Ok(());
        }
        let tmp = self.temp_path();
        if let Some(p) = tmp.parent() {
            std::fs::create_dir_all(p)?;
        }
        // The guard removes the temp file on every early exit (including a panic in `write_fn`)
        // and is disarmed once the file has been renamed into place.
        let guard = zel_util::scratch::ScratchPath::new(&tmp);
        write_fn(&tmp)?;
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::rename(&tmp, &path)?;
        guard.persist();
        Ok(())
    }

    pub fn put_blob(&self, d: &Digest, data: &[u8]) -> io::Result<()> {
        if d.size_bytes == 0 {
            return Ok(());
        }
        self.save(Store::Cas, &d.hash, |tmp| {
            let mut f = File::create(tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
            drop(f);
            set_mode_0644(tmp);
            Ok(())
        })
    }

    pub fn put_file(&self, d: &Digest, file: &Path) -> io::Result<()> {
        if d.size_bytes == 0 {
            return Ok(());
        }
        self.save(Store::Cas, &d.hash, |tmp| {
            std::fs::copy(file, tmp)?;
            if let Ok(f) = File::open(tmp) {
                let _ = f.sync_all();
            }
            set_mode_0644(tmp);
            Ok(())
        })
    }

    pub fn put_source(&self, d: &Digest, s: &BlobSource) -> io::Result<()> {
        match s {
            BlobSource::Bytes(b) => self.put_blob(d, b),
            BlobSource::File(p) => self.put_file(d, p),
        }
    }

    fn maybe_capture_corrupted(&self, hash: &str, data: &[u8]) {
        if let Some(dir) = &self.capture_corrupted_dir {
            if std::fs::create_dir_all(dir).is_ok() {
                let dest = dir.join(format!("{hash}-{}", zel_util::uuid_v4()));
                let _ = std::fs::write(dest, data);
            }
        }
    }

    /// Reads a blob (verifying size and optionally digest) and refreshes its mtime.
    /// Corrupted disk entries are evicted and reported as an error so callers know disk was corrupt
    /// (or can distinguish missing vs corrupt).
    pub fn get_blob_strict(&self, d: &Digest) -> io::Result<Option<Vec<u8>>> {
        if d.size_bytes == 0 {
            return Ok(Some(Vec::new()));
        }
        let p = self.path(Store::Cas, &d.hash);
        match std::fs::read(&p) {
            Ok(b) => {
                if b.len() as i64 != d.size_bytes {
                    self.maybe_capture_corrupted(&d.hash, &b);
                    let _ = std::fs::remove_file(&p);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "Disk cache entry {}/{} size mismatch (got {})",
                            d.hash,
                            d.size_bytes,
                            b.len()
                        ),
                    ));
                }
                if self.verify_downloads {
                    let actual = self.digest_fn.hash(&b);
                    if actual != d.hash {
                        self.maybe_capture_corrupted(&d.hash, &b);
                        let _ = std::fs::remove_file(&p);
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "Disk cache entry {}/{} digest mismatch (got {actual})",
                                d.hash, d.size_bytes
                            ),
                        ));
                    }
                }
                let _ = self.refresh(&p);
                Ok(Some(b))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Reads a blob (treating size/digest mismatch as a miss `Ok(None)`).
    pub fn get_blob(&self, d: &Digest) -> io::Result<Option<Vec<u8>>> {
        match self.get_blob_strict(d) {
            Ok(v) => Ok(v),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Copies a blob to `dest` via an atomic temp file, optionally marking it executable.
    pub fn copy_blob_to(&self, d: &Digest, dest: &Path, executable: bool) -> io::Result<bool> {
        if !self.verify_downloads && d.size_bytes > 0 {
            // Like Bazel, copy the entry file to its destination without reading it into memory
            // (`std::fs::copy` can clone or `copy_file_range` it). A size mismatch falls back to
            // the verifying path below, which evicts the corrupt entry.
            let src = self.path(Store::Cas, &d.hash);
            match std::fs::metadata(&src) {
                Ok(m) if m.is_file() && m.len() as i64 == d.size_bytes => {
                    if let Some(done) = self.copy_entry_to(&src, dest, executable)? {
                        return Ok(done);
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        let Some(data) = self.get_blob(d)? else {
            return Ok(false);
        };
        write_atomic_output(dest, &data, executable)?;
        Ok(true)
    }

    /// Refreshes `src` and copies it atomically to `dest`. Returns `Ok(None)` when the entry
    /// vanished mid-copy (for example removed by a concurrent GC) so the caller can fall back.
    fn copy_entry_to(&self, src: &Path, dest: &Path, executable: bool) -> io::Result<Option<bool>> {
        if !self.refresh(src)? {
            return Ok(Some(false));
        }
        if let Some(p) = dest.parent() {
            std::fs::create_dir_all(p)?;
        }
        let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("out");
        let tmp = dest.with_file_name(format!(".{file_name}.zel-tmp-{}", zel_util::uuid_v4()));
        let guard = zel_util::scratch::ScratchPath::new(&tmp);
        match std::fs::copy(src, &tmp) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound && !src.exists() => return Ok(None),
            Err(e) => return Err(e),
        }
        set_executable(&tmp, executable);
        let _ = crate::merkle::remove_existing_entry(dest);
        std::fs::rename(&tmp, dest)?;
        guard.persist();
        Ok(Some(true))
    }

    pub fn put_action_result(&self, action: &Digest, r: &ActionResult) -> io::Result<()> {
        let bytes = r.encode_to_vec();
        self.save(Store::Ac, &action.hash, |tmp| {
            let mut f = File::create(tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            set_mode_0644(tmp);
            Ok(())
        })
    }

    /// Strict AC lookup that surfaces disk I/O / protobuf corruption errors.
    pub fn try_get_action_result(&self, action: &Digest) -> io::Result<Option<ActionResult>> {
        let p = self.path(Store::Ac, &action.hash);
        let bytes = match std::fs::read(&p) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let r = ActionResult::decode(&bytes).map_err(|e| {
            let _ = std::fs::remove_file(&p);
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Corrupt ActionResult in disk cache {}: {e}", action.hash),
            )
        })?;
        if self.check_ac_integrity && !self.action_result_complete(&r) {
            return Ok(None);
        }
        let _ = self.refresh(&p);
        Ok(Some(r))
    }

    /// Looks up an action result; with integrity checking the result is only returned if all
    /// blobs it references are present in the CAS (a partially evicted entry is a miss).
    pub fn get_action_result(&self, action: &Digest) -> Option<ActionResult> {
        self.try_get_action_result(action).ok().flatten()
    }

    fn action_result_complete(&self, r: &ActionResult) -> bool {
        for f in &r.output_files {
            if let Some(d) = &f.digest {
                if !self.contains_blob(d) {
                    return false;
                }
            }
        }
        for d in [&r.stdout_digest, &r.stderr_digest].into_iter().flatten() {
            if !self.contains_blob(d) {
                return false;
            }
        }
        for od in &r.output_directories {
            let Some(td) = &od.tree_digest else {
                return false;
            };
            let Ok(Some(bytes)) = self.get_blob(td) else {
                return false;
            };
            let Ok(tree) = Tree::decode(&bytes) else {
                return false;
            };
            let Ok(entries) = flatten_tree(&tree, self.digest_fn) else {
                return false;
            };
            for e in entries {
                if let crate::merkle::TreeEntry::File { digest, .. } = e {
                    if !self.contains_blob(&digest) {
                        return false;
                    }
                }
            }
        }
        true
    }

    pub fn gc_lock_path(&self) -> PathBuf {
        self.root.join("gc.lock")
    }

    /// Acquires a non-blocking exclusive lock on `<disk_cache>/gc.lock` so concurrent daemons
    /// sharing one `--disk_cache` do not thrash garbage collection simultaneously.
    /// Returns `Ok(None)` when another process or thread currently holds the lock.
    pub fn try_acquire_gc_lock(&self) -> io::Result<Option<GcLockGuard>> {
        let lock_path = self.gc_lock_path();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        if try_lock_exclusive(&file)? {
            Ok(Some(GcLockGuard { _file: file }))
        } else {
            Ok(None)
        }
    }

    /// Runs Bazel-compatible disk cache garbage collection (`DiskCacheGarbageCollector`):
    /// evicts entries older than `policy.max_age` first, then evicts the oldest remaining entries
    /// (by mtime ascending, path ascending for deterministic tie-breaking) until total size
    /// `<= policy.max_size`.
    pub fn garbage_collect(&self, policy: &DiskCacheGcPolicy) -> io::Result<DiskCacheGcStats> {
        self.garbage_collect_cancellable(policy, None)
    }

    /// Like [`Self::garbage_collect`], but checks `cancel` periodically so background idle GC
    /// can abort promptly when a new build starts or the daemon shuts down.
    pub fn garbage_collect_cancellable(
        &self,
        policy: &DiskCacheGcPolicy,
        cancel: Option<&AtomicBool>,
    ) -> io::Result<DiskCacheGcStats> {
        let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
        if !policy.is_enabled() || cancelled() {
            return Ok(DiskCacheGcStats::default());
        }
        match std::fs::metadata(&self.root) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(DiskCacheGcStats::default()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(DiskCacheGcStats::default());
            }
            Err(e) => return Err(e),
        }

        let _lock = match self.try_acquire_gc_lock() {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                return Ok(DiskCacheGcStats {
                    skipped_locked: true,
                    ..Default::default()
                });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(DiskCacheGcStats::default());
            }
            Err(e) => return Err(e),
        };

        let now = SystemTime::now();
        let mut store_roots: BTreeSet<PathBuf> = BTreeSet::new();
        store_roots.insert(self.ac_root.clone());
        store_roots.insert(self.cas_root.clone());
        store_roots.insert(self.root.join("ac"));
        store_roots.insert(self.root.join("cas"));
        store_roots.insert(self.root.join("blake3").join("ac"));
        store_roots.insert(self.root.join("blake3").join("cas"));

        struct GcEntry {
            path: PathBuf,
            size: u64,
            mtime: SystemTime,
        }

        // List level by level; the directories of one level are read concurrently (Bazel's
        // `DiskCacheGarbageCollector` also lists in parallel).
        let mut entries: Vec<GcEntry> = Vec::new();
        let mut level: Vec<PathBuf> = store_roots.into_iter().collect();
        while !level.is_empty() {
            if cancelled() {
                return Ok(DiskCacheGcStats::default());
            }
            let listed = par_map(&level, |dir| {
                let mut files = Vec::new();
                let mut dirs = Vec::new();
                if cancelled() {
                    return (files, dirs);
                }
                let Ok(read_dir) = std::fs::read_dir(dir) else {
                    return (files, dirs);
                };
                for entry in read_dir {
                    let Ok(entry) = entry else { continue };
                    let Ok(ft) = entry.file_type() else { continue };
                    let path = entry.path();
                    if ft.is_dir() {
                        dirs.push(path);
                    } else if ft.is_file() {
                        let Ok(meta) = std::fs::symlink_metadata(&path) else {
                            continue;
                        };
                        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                        files.push(GcEntry {
                            path,
                            size: meta.len(),
                            mtime,
                        });
                    }
                }
                (files, dirs)
            });
            level = Vec::new();
            for (files, dirs) in listed {
                entries.extend(files);
                level.extend(dirs);
            }
        }
        if cancelled() {
            return Ok(DiskCacheGcStats::default());
        }

        let mut deleted_entries: u64 = 0;
        let mut deleted_bytes: u64 = 0;
        let mut undeletable_entries: u64 = 0;
        let mut undeletable_bytes: u64 = 0;

        // Phase 1: age-based eviction (`--experimental_disk_cache_gc_max_age`).
        let mut kept: Vec<GcEntry> = if let Some(max_age) = policy.max_age.filter(|d| !d.is_zero())
        {
            let cutoff = now.checked_sub(max_age).unwrap_or(SystemTime::UNIX_EPOCH);
            let mut expired: Vec<GcEntry> = Vec::new();
            let mut fresh: Vec<GcEntry> = Vec::with_capacity(entries.len());
            for e in entries {
                if e.mtime < cutoff {
                    expired.push(e);
                } else {
                    fresh.push(e);
                }
            }
            expired.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.path.cmp(&b.path)));
            // Delete in chunks (in sorted order), concurrently within a chunk, checking for
            // cancellation between chunks.
            for (ci, chunk) in expired.chunks(GC_DELETE_CHUNK).enumerate() {
                if cancelled() {
                    let unvisited = &expired[ci * GC_DELETE_CHUNK..];
                    let unvisited_bytes = unvisited
                        .iter()
                        .fold(0u64, |acc, item| acc.saturating_add(item.size));
                    let fresh_bytes = fresh
                        .iter()
                        .fold(0u64, |acc, item| acc.saturating_add(item.size));
                    return Ok(DiskCacheGcStats {
                        deleted_entries,
                        deleted_bytes,
                        remaining_entries: undeletable_entries
                            .saturating_add(unvisited.len() as u64)
                            .saturating_add(fresh.len() as u64),
                        remaining_bytes: undeletable_bytes
                            .saturating_add(unvisited_bytes)
                            .saturating_add(fresh_bytes),
                        skipped_locked: false,
                    });
                }
                let results = par_map(chunk, |e| std::fs::remove_file(&e.path));
                for (e, res) in chunk.iter().zip(results) {
                    match res {
                        Ok(()) => {
                            deleted_entries = deleted_entries.saturating_add(1);
                            deleted_bytes = deleted_bytes.saturating_add(e.size);
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(_) => {
                            undeletable_entries = undeletable_entries.saturating_add(1);
                            undeletable_bytes = undeletable_bytes.saturating_add(e.size);
                        }
                    }
                }
            }
            fresh
        } else {
            entries
        };

        // Phase 2: size-based LRU eviction (`--experimental_disk_cache_gc_max_size`).
        let kept_bytes = kept
            .iter()
            .fold(0u64, |acc, item| acc.saturating_add(item.size));
        let mut remaining_bytes = undeletable_bytes.saturating_add(kept_bytes);
        let mut remaining_entries = undeletable_entries.saturating_add(kept.len() as u64);

        if policy.max_size > 0 && remaining_bytes > policy.max_size {
            kept.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.path.cmp(&b.path)));
            // Delete the oldest entries until under the limit. Each round takes the shortest
            // prefix that would reach the limit if every deletion succeeded, deletes it
            // concurrently, and continues if failures left the cache over the limit.
            let mut next = 0usize;
            while next < kept.len() && !cancelled() && remaining_bytes > policy.max_size {
                let mut need = remaining_bytes - policy.max_size;
                let mut end = next;
                while end < kept.len() && need > 0 {
                    need = need.saturating_sub(kept[end].size);
                    end += 1;
                }
                let batch = &kept[next..end];
                next = end;
                let results = par_map(batch, |e| std::fs::remove_file(&e.path));
                for (e, res) in batch.iter().zip(results) {
                    match res {
                        Ok(()) => {
                            deleted_entries = deleted_entries.saturating_add(1);
                            deleted_bytes = deleted_bytes.saturating_add(e.size);
                            remaining_bytes = remaining_bytes.saturating_sub(e.size);
                            remaining_entries = remaining_entries.saturating_sub(1);
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {
                            remaining_bytes = remaining_bytes.saturating_sub(e.size);
                            remaining_entries = remaining_entries.saturating_sub(1);
                        }
                        Err(_) => {}
                    }
                }
            }
        }

        Ok(DiskCacheGcStats {
            deleted_entries,
            deleted_bytes,
            remaining_entries,
            remaining_bytes,
            skipped_locked: false,
        })
    }
}

/// Entries deleted per cancellation check (and per concurrent round) during garbage collection.
const GC_DELETE_CHUNK: usize = 512;

/// Maps `f` over `items` on up to a few threads, returning results in item order. Falls back to
/// the calling thread for small inputs or when threads cannot be started.
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(8)
        .min(items.len());
    if workers <= 1 || items.len() < 16 {
        return items.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: std::sync::Mutex<Vec<Option<R>>> =
        std::sync::Mutex::new((0..items.len()).map(|_| None).collect());
    let work = || loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= items.len() {
            break;
        }
        let r = f(&items[i]);
        slots.lock().unwrap()[i] = Some(r);
    };
    std::thread::scope(|scope| {
        for _ in 1..workers {
            let _ = std::thread::Builder::new().spawn_scoped(scope, work);
        }
        work();
    });
    slots
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|r| r.expect("every item is processed"))
        .collect()
}

/// Writes `data` to a sibling temp file, applies `0755` / `0644` permissions (Bazel `0555` /
/// `0644`-compatible executable bit), and atomically renames over `dest`.
pub fn write_atomic_output(dest: &Path, data: &[u8], executable: bool) -> io::Result<()> {
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("out");
    let tmp = dest.with_file_name(format!(".{file_name}.zel-tmp-{}", zel_util::uuid_v4()));
    let guard = zel_util::scratch::ScratchPath::new(&tmp);
    let mut f = File::create(&tmp)?;
    f.write_all(data)?;
    drop(f);
    set_executable(&tmp, executable);
    let _ = crate::merkle::remove_existing_entry(dest);
    std::fs::rename(&tmp, dest)?;
    guard.persist();
    Ok(())
}

#[cfg(windows)]
fn open_for_mtime(path: &Path) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    std::fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .open(path)
}

#[cfg(all(not(windows), test))]
fn open_for_mtime(path: &Path) -> io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// Sets the mtime of `path` to now with a single `utimensat(UTIME_NOW)` call (no open), like
/// Bazel's `setLastModifiedTime(NOW_SENTINEL_TIME)`. Returns whether the entry exists. `UTIME_NOW`
/// succeeds for any user with write access; a refusal is ignored only when a stat confirms the
/// entry exists (a shared cache owned by another user).
#[cfg(unix)]
fn touch_now(path: &Path) -> io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return Ok(false);
    };
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        },
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        },
    ];
    // SAFETY: `c_path` is a valid NUL-terminated string and `times` has two initialized entries.
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENOENT | libc::ENOTDIR) => Ok(false),
        // The entry may exist but belong to another user (shared cache), or a parent directory
        // may be unsearchable: only a successful stat proves the entry is there.
        Some(libc::EPERM | libc::EACCES | libc::EROFS) => match std::fs::metadata(path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err(err),
        },
        _ => Err(err),
    }
}

#[cfg(unix)]
fn set_mode_0644(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644));
}
#[cfg(not(unix))]
fn set_mode_0644(_p: &Path) {}

#[cfg(unix)]
pub fn set_executable(p: &Path, exec: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if exec { 0o755 } else { 0o644 };
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
}
#[cfg(not(unix))]
pub fn set_executable(_p: &Path, _exec: bool) {}

#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(err))
            if matches!(err.raw_os_error(), Some(11 | 13 | 35)) =>
        {
            Ok(false)
        }
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

#[cfg(windows)]
fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut core::ffi::c_void,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            h_file: *mut core::ffi::c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_low: u32,
            n_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
    }
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 1;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 2;
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_FAIL_IMMEDIATELY | LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut ov,
        )
    };
    if ok != 0 {
        Ok(true)
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(33) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn try_lock_exclusive(_file: &File) -> io::Result<bool> {
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_proto::reapi::OutputFile;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zel-dc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn layout_matches_bazel_lazy_dirs_and_roundtrips() {
        let root = tmpdir("layout");
        let dc = DiskCache::open(&root, DigestFn::Sha256, true).unwrap();
        // Only root and tmp exist before any writes.
        assert!(root.join("tmp").is_dir());
        assert!(!root.join("ac").exists());
        assert!(!root.join("cas").exists());

        let d = DigestFn::Sha256.digest(b"hello world");
        dc.put_blob(&d, b"hello world").unwrap();
        let expect = root.join("cas").join(&d.hash[..2]).join(&d.hash);
        assert_eq!(std::fs::read(&expect).unwrap(), b"hello world");
        assert_eq!(dc.get_blob(&d).unwrap().unwrap(), b"hello world");
        assert!(dc
            .get_blob(&DigestFn::Sha256.digest(b"nope"))
            .unwrap()
            .is_none());

        let ad = DigestFn::Sha256.digest(b"action");
        let ar = ActionResult {
            exit_code: 0,
            output_files: vec![OutputFile {
                path: "o".into(),
                digest: Some(d),
                ..Default::default()
            }],
            ..Default::default()
        };
        dc.put_action_result(&ad, &ar).unwrap();
        assert!(root.join("ac").join(&ad.hash[..2]).join(&ad.hash).is_file());
        assert_eq!(dc.get_action_result(&ad).unwrap(), ar);
        // Evict the blob: integrity check turns the AC entry into a miss.
        std::fs::remove_file(&expect).unwrap();
        assert!(dc.get_action_result(&ad).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn old_style_md5_omits_subdir_and_blake3_uses_function_subdirectory() {
        let root_md5 = tmpdir("md5");
        let dc_md5 = DiskCache::open(&root_md5, DigestFn::Md5, true).unwrap();
        let d_md5 = DigestFn::Md5.digest(b"x");
        dc_md5.put_blob(&d_md5, b"x").unwrap();
        // MD5 is an old-style hash function (<= 7) in Bazel: stored directly under <root>/cas/!
        assert!(root_md5
            .join("cas")
            .join(&d_md5.hash[..2])
            .join(&d_md5.hash)
            .is_file());
        let empty = DigestFn::Md5.digest(b"");
        assert!(dc_md5.contains_blob(&empty));
        assert_eq!(dc_md5.get_blob(&empty).unwrap().unwrap(), Vec::<u8>::new());
        let _ = std::fs::remove_dir_all(&root_md5);

        let root_b3 = tmpdir("blake3");
        let dc_b3 = DiskCache::open(&root_b3, DigestFn::Blake3, true).unwrap();
        let d_b3 = DigestFn::Blake3.digest(b"x");
        dc_b3.put_blob(&d_b3, b"x").unwrap();
        // BLAKE3 (> 7) uses <root>/blake3/cas/!
        assert!(root_b3
            .join("blake3")
            .join("cas")
            .join(&d_b3.hash[..2])
            .join(&d_b3.hash)
            .is_file());
        let _ = std::fs::remove_dir_all(&root_b3);
    }

    #[test]
    fn put_file_copy_and_refresh_mtime() {
        let root = tmpdir("file");
        let dc = DiskCache::open(&root, DigestFn::Sha256, true).unwrap();
        let src = root.join("src.txt");
        std::fs::write(&src, b"content").unwrap();
        let d = DigestFn::Sha256.digest(b"content");
        dc.put_file(&d, &src).unwrap();
        let p = dc.path(Store::Cas, &d.hash);
        let old = SystemTime::now() - std::time::Duration::from_secs(3600);
        open_for_mtime(&p).unwrap().set_modified(old).unwrap();
        assert!(dc.contains_blob(&d));
        let m = std::fs::metadata(&p).unwrap().modified().unwrap();
        assert!(
            m > old + std::time::Duration::from_secs(60),
            "mtime must be refreshed on access"
        );
        let out = root.join("out/x.bin");
        assert!(dc.copy_blob_to(&d, &out, true).unwrap());
        assert_eq!(std::fs::read(&out).unwrap(), b"content");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&out).unwrap().permissions().mode() & 0o111,
                0o111
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    fn set_age(path: &Path, age: Duration) {
        let target = SystemTime::now() - age;
        open_for_mtime(path).unwrap().set_modified(target).unwrap();
    }

    #[test]
    fn gc_max_size_lru_eviction() {
        let root = tmpdir("gc-max-size");
        let dc = DiskCache::open(&root, DigestFn::Sha256, true).unwrap();

        let b1 = vec![b'a'; 100];
        let b2 = vec![b'b'; 100];
        let b3 = vec![b'c'; 100];
        let d1 = DigestFn::Sha256.digest(&b1);
        let d2 = DigestFn::Sha256.digest(&b2);
        let d3 = DigestFn::Sha256.digest(&b3);
        dc.put_blob(&d1, &b1).unwrap();
        dc.put_blob(&d2, &b2).unwrap();
        dc.put_blob(&d3, &b3).unwrap();

        let ad = DigestFn::Sha256.digest(b"action-old");
        let ar = ActionResult {
            exit_code: 0,
            ..Default::default()
        };
        dc.put_action_result(&ad, &ar).unwrap();
        let ac_path = dc.path(Store::Ac, &ad.hash);
        let ac_size = std::fs::metadata(&ac_path).unwrap().len();

        // Also place an in-progress temp file in `tmp/` — GC must never delete it.
        let tmp_file = root.join("tmp").join("in-flight");
        std::fs::write(&tmp_file, vec![0u8; 500]).unwrap();

        // Ages: ac_path (oldest, 400s) -> d1 (300s) -> d2 (200s) -> d3 (100s, newest).
        set_age(&ac_path, Duration::from_secs(400));
        set_age(&dc.path(Store::Cas, &d1.hash), Duration::from_secs(300));
        set_age(&dc.path(Store::Cas, &d2.hash), Duration::from_secs(200));
        set_age(&dc.path(Store::Cas, &d3.hash), Duration::from_secs(100));

        // Allow 200 bytes: ac_path and d1 must be evicted; d2 and d3 (200 bytes total) survive.
        let stats = dc
            .garbage_collect(&DiskCacheGcPolicy {
                max_size: 200,
                max_age: None,
            })
            .unwrap();
        assert!(!stats.skipped_locked);
        assert_eq!(stats.deleted_entries, 2);
        assert_eq!(stats.deleted_bytes, ac_size + 100);
        assert_eq!(stats.remaining_entries, 2);
        assert_eq!(stats.remaining_bytes, 200);
        assert!(!ac_path.exists());
        assert!(!dc.path(Store::Cas, &d1.hash).exists());
        assert!(dc.path(Store::Cas, &d2.hash).exists());
        assert!(dc.path(Store::Cas, &d3.hash).exists());
        assert!(tmp_file.exists(), "tmp/ files must be skipped by GC");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_with_many_entries_evicts_the_oldest_exactly() {
        // Enough entries to exercise the concurrent listing and deletion paths.
        let root = tmpdir("gc-many");
        let dc = DiskCache::open(&root, DigestFn::Sha256, true).unwrap();
        let mut digests = Vec::new();
        for i in 0..300u32 {
            let b = format!("blob-{i:04}-{}", "x".repeat(90)).into_bytes();
            let d = DigestFn::Sha256.digest(&b);
            dc.put_blob(&d, &b).unwrap();
            // Higher index = newer.
            set_age(
                &dc.path(Store::Cas, &d.hash),
                Duration::from_secs(100_000 - 100 * u64::from(i)),
            );
            digests.push((d, b.len() as u64));
        }
        let keep = 100usize;
        let max_size: u64 = digests[300 - keep..].iter().map(|(_, n)| n).sum();
        let stats = dc
            .garbage_collect(&DiskCacheGcPolicy {
                max_size,
                max_age: None,
            })
            .unwrap();
        assert_eq!(stats.deleted_entries, 200);
        assert_eq!(stats.remaining_entries, 100);
        for (i, (d, _)) in digests.iter().enumerate() {
            assert_eq!(dc.path(Store::Cas, &d.hash).exists(), i >= 200, "entry {i}");
        }
        // Age-based eviction over the same many entries.
        let stats = dc
            .garbage_collect(&DiskCacheGcPolicy {
                max_size: 0,
                // Entries 250.. are younger than 75_000 s + slack; 200..250 are older.
                max_age: Some(Duration::from_secs(75_050)),
            })
            .unwrap();
        assert_eq!(stats.deleted_entries, 50);
        assert_eq!(stats.remaining_entries, 50);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_blob_to_treats_a_wrong_size_entry_as_corrupt_and_misses_absent_ones() {
        let root = tmpdir("copy-size");
        let dc = DiskCache::open(&root, DigestFn::Sha256, true).unwrap();
        let d = DigestFn::Sha256.digest(b"content");
        let out = root.join("o/x.bin");
        assert!(!dc.copy_blob_to(&d, &out, false).unwrap());
        dc.put_blob(&d, b"content").unwrap();
        std::fs::write(dc.path(Store::Cas, &d.hash), b"short").unwrap();
        assert!(!dc.copy_blob_to(&d, &out, false).unwrap());
        assert!(
            !dc.path(Store::Cas, &d.hash).exists(),
            "corrupt entry evicted"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_max_age_eviction() {
        let root = tmpdir("gc-max-age");
        let dc = DiskCache::open(&root, DigestFn::Sha256, true).unwrap();

        let old_blob = vec![1u8; 64];
        let fresh_blob = vec![2u8; 80];
        let d_old = DigestFn::Sha256.digest(&old_blob);
        let d_fresh = DigestFn::Sha256.digest(&fresh_blob);
        dc.put_blob(&d_old, &old_blob).unwrap();
        dc.put_blob(&d_fresh, &fresh_blob).unwrap();

        set_age(&dc.path(Store::Cas, &d_old.hash), Duration::from_secs(7200));
        set_age(&dc.path(Store::Cas, &d_fresh.hash), Duration::from_secs(60));

        let stats = dc
            .garbage_collect(&DiskCacheGcPolicy {
                max_size: 0,
                max_age: Some(Duration::from_secs(3600)),
            })
            .unwrap();
        assert!(!stats.skipped_locked);
        assert_eq!(stats.deleted_entries, 1);
        assert_eq!(stats.deleted_bytes, 64);
        assert_eq!(stats.remaining_entries, 1);
        assert_eq!(stats.remaining_bytes, 80);
        assert!(!dc.path(Store::Cas, &d_old.hash).exists());
        assert!(dc.path(Store::Cas, &d_fresh.hash).exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_combined_max_age_and_max_size() {
        let root = tmpdir("gc-combined");
        let dc = DiskCache::open(&root, DigestFn::Sha256, true).unwrap();

        let blobs: Vec<(Digest, Vec<u8>)> = (0u8..4)
            .map(|i| {
                let data = vec![i + 10; 100];
                (DigestFn::Sha256.digest(&data), data)
            })
            .collect();
        for (d, data) in &blobs {
            dc.put_blob(d, data).unwrap();
        }
        // Entry 0: 7200s old (evicted by max_age=3600s)
        // Entry 1: 1800s old (evicted by max_size=200 after age pass leaves 300 bytes)
        // Entry 2: 600s old (survives)
        // Entry 3: 60s old (survives)
        set_age(
            &dc.path(Store::Cas, &blobs[0].0.hash),
            Duration::from_secs(7200),
        );
        set_age(
            &dc.path(Store::Cas, &blobs[1].0.hash),
            Duration::from_secs(1800),
        );
        set_age(
            &dc.path(Store::Cas, &blobs[2].0.hash),
            Duration::from_secs(600),
        );
        set_age(
            &dc.path(Store::Cas, &blobs[3].0.hash),
            Duration::from_secs(60),
        );

        let stats = dc
            .garbage_collect(&DiskCacheGcPolicy {
                max_size: 200,
                max_age: Some(Duration::from_secs(3600)),
            })
            .unwrap();
        assert_eq!(stats.deleted_entries, 2);
        assert_eq!(stats.deleted_bytes, 200);
        assert_eq!(stats.remaining_entries, 2);
        assert_eq!(stats.remaining_bytes, 200);
        assert!(!dc.path(Store::Cas, &blobs[0].0.hash).exists());
        assert!(!dc.path(Store::Cas, &blobs[1].0.hash).exists());
        assert!(dc.path(Store::Cas, &blobs[2].0.hash).exists());
        assert!(dc.path(Store::Cas, &blobs[3].0.hash).exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_mtime_refresh_on_cache_hit_prevents_eviction_of_hot_entries() {
        let root = tmpdir("gc-hot-hit");
        let dc = DiskCache::open(&root, DigestFn::Sha256, true).unwrap();

        let hot_blob = vec![b'h'; 100];
        let cold_blob = vec![b'c'; 100];
        let d_hot = DigestFn::Sha256.digest(&hot_blob);
        let d_cold = DigestFn::Sha256.digest(&cold_blob);
        dc.put_blob(&d_hot, &hot_blob).unwrap();
        dc.put_blob(&d_cold, &cold_blob).unwrap();

        let ad_hot = DigestFn::Sha256.digest(b"hot-action");
        let ar_hot = ActionResult {
            exit_code: 0,
            output_files: vec![OutputFile {
                path: "hot.out".into(),
                digest: Some(d_hot.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        dc.put_action_result(&ad_hot, &ar_hot).unwrap();
        let ac_hot_size = std::fs::metadata(dc.path(Store::Ac, &ad_hot.hash))
            .unwrap()
            .len();

        // Make hot entries initially older than the cold blob.
        set_age(&dc.path(Store::Cas, &d_hot.hash), Duration::from_secs(3600));
        set_age(&dc.path(Store::Ac, &ad_hot.hash), Duration::from_secs(3600));
        set_age(&dc.path(Store::Cas, &d_cold.hash), Duration::from_secs(600));

        // Cache hits refresh mtime on both the AC entry and referenced CAS blob.
        assert_eq!(dc.get_action_result(&ad_hot).unwrap(), ar_hot);
        assert_eq!(dc.get_blob(&d_hot).unwrap().unwrap(), hot_blob);

        // Budget only fits the hot blob + hot action result, forcing the cold blob out.
        let budget = 100 + ac_hot_size;
        let stats = dc
            .garbage_collect(&DiskCacheGcPolicy {
                max_size: budget,
                max_age: None,
            })
            .unwrap();
        assert_eq!(stats.deleted_entries, 1);
        assert_eq!(stats.deleted_bytes, 100);
        assert_eq!(stats.remaining_entries, 2);
        assert_eq!(stats.remaining_bytes, budget);
        assert!(!dc.path(Store::Cas, &d_cold.hash).exists());
        assert!(dc.path(Store::Cas, &d_hot.hash).exists());
        assert!(dc.path(Store::Ac, &ad_hot.hash).exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_empty_and_missing_cache_dir_and_disabled_policy() {
        let missing = tmpdir("gc-missing");
        let dc_missing = DiskCache::for_gc(&missing, DigestFn::Sha256);
        let stats = dc_missing
            .garbage_collect(&DiskCacheGcPolicy {
                max_size: 1024,
                max_age: Some(Duration::from_secs(60)),
            })
            .unwrap();
        assert_eq!(stats, DiskCacheGcStats::default());
        assert!(
            !missing.exists(),
            "GC must not create a missing cache directory"
        );

        let empty = tmpdir("gc-empty");
        let dc_empty = DiskCache::open(&empty, DigestFn::Sha256, true).unwrap();
        let stats = dc_empty
            .garbage_collect(&DiskCacheGcPolicy {
                max_size: 1024,
                max_age: Some(Duration::from_secs(60)),
            })
            .unwrap();
        assert_eq!(stats, DiskCacheGcStats::default());

        // Disabled policy (max_size = 0, max_age = None) is a no-op even with entries present.
        let d = DigestFn::Sha256.digest(b"keep-me");
        dc_empty.put_blob(&d, b"keep-me").unwrap();
        let stats = dc_empty
            .garbage_collect(&DiskCacheGcPolicy::default())
            .unwrap();
        assert_eq!(stats, DiskCacheGcStats::default());
        assert!(dc_empty.path(Store::Cas, &d.hash).exists());

        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn gc_concurrent_lock_skips_when_held() {
        let root = tmpdir("gc-lock");
        let dc = DiskCache::open(&root, DigestFn::Sha256, true).unwrap();
        let data = vec![b'z'; 128];
        let d = DigestFn::Sha256.digest(&data);
        dc.put_blob(&d, &data).unwrap();

        let guard = dc.try_acquire_gc_lock().unwrap().expect("lock acquired");
        // While another daemon/thread holds gc.lock, GC skips cleanly without deleting anything.
        let skipped = dc
            .garbage_collect(&DiskCacheGcPolicy {
                max_size: 1,
                max_age: None,
            })
            .unwrap();
        assert!(skipped.skipped_locked);
        assert_eq!(skipped.deleted_entries, 0);
        assert!(dc.path(Store::Cas, &d.hash).exists());

        // Releasing the lock allows subsequent GC to proceed normally.
        drop(guard);
        let ran = dc
            .garbage_collect(&DiskCacheGcPolicy {
                max_size: 1,
                max_age: None,
            })
            .unwrap();
        assert!(!ran.skipped_locked);
        assert_eq!(ran.deleted_entries, 1);
        assert_eq!(ran.deleted_bytes, 128);
        assert!(!dc.path(Store::Cas, &d.hash).exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn gc_lock_is_released_when_an_inherited_descriptor_remains_open() {
        let root = tmpdir("gc-inherited-lock");
        let dc = DiskCache::open(&root, DigestFn::Sha256, true).unwrap();
        let guard = dc.try_acquire_gc_lock().unwrap().expect("lock acquired");
        let inherited = guard._file.try_clone().unwrap();

        drop(guard);
        let next = dc.try_acquire_gc_lock().unwrap();
        assert!(next.is_some());

        drop(next);
        drop(inherited);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_cancellation_and_blake3_layout() {
        let root = tmpdir("gc-cancel-b3");
        let dc = DiskCache::open(&root, DigestFn::Blake3, true).unwrap();
        let data = vec![b'k'; 200];
        let d = DigestFn::Blake3.digest(&data);
        dc.put_blob(&d, &data).unwrap();

        let cancel = AtomicBool::new(true);
        let stats = dc
            .garbage_collect_cancellable(
                &DiskCacheGcPolicy {
                    max_size: 1,
                    max_age: None,
                },
                Some(&cancel),
            )
            .unwrap();
        assert_eq!(stats.deleted_entries, 0);
        assert!(dc.path(Store::Cas, &d.hash).exists());

        cancel.store(false, Ordering::Relaxed);
        let stats = dc
            .garbage_collect_cancellable(
                &DiskCacheGcPolicy {
                    max_size: 1,
                    max_age: None,
                },
                Some(&cancel),
            )
            .unwrap();
        assert_eq!(stats.deleted_entries, 1);
        assert_eq!(stats.deleted_bytes, 200);
        assert!(!dc.path(Store::Cas, &d.hash).exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
