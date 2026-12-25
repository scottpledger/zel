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

//! `SyscallCache` / `DefaultSyscallCache`: a per-build cache of `stat` and `readdir` results,
//! flushed with [`SyscallCachingFileSystem::clear`] before each command.
//!
//! Like Bazel's `DefaultSyscallCache`, it must only be used for paths that do not change during
//! a build (source files). [`SyscallCachingFileSystem`] therefore caches only paths under its
//! `cached_root` (the workspace) and skips top-level `bazel-*` convenience symlinks; everything
//! else (outputs, external repositories) goes straight to the wrapped file system.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::{DigestHashFunction, Dirent, FileStatus, FileSystem, PathFragment};

/// A cached failure: the OS error (or error kind) is replayed so messages stay identical.
#[derive(Clone, Copy)]
struct CachedErr {
    kind: io::ErrorKind,
    raw: Option<i32>,
}

impl CachedErr {
    fn of(e: &io::Error) -> Option<Self> {
        // Only "does not exist" style failures are stable enough to cache.
        matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
        .then(|| Self {
            kind: e.kind(),
            raw: e.raw_os_error(),
        })
    }

    fn to_error(self) -> io::Error {
        match self.raw {
            Some(code) => io::Error::from_raw_os_error(code),
            None => io::Error::from(self.kind),
        }
    }
}

type StatKey = (PathFragment, bool);

#[derive(Default)]
struct Cache {
    /// Real directories outside the cached root (see [`SyscallCachingFileSystem::cacheable_dir`]).
    stable_dirs: HashMap<PathFragment, FileStatus>,
    stats: HashMap<StatKey, Result<FileStatus, CachedErr>>,
    dirs: HashMap<PathFragment, Vec<Dirent>>,
}

/// `DefaultSyscallCache` as a [`FileSystem`] wrapper.
pub struct SyscallCachingFileSystem {
    inner: Arc<dyn FileSystem>,
    cached_root: PathFragment,
    cache: Mutex<Cache>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl SyscallCachingFileSystem {
    /// Caches `stat`/`readdir` for paths below `cached_root` only.
    pub fn new(inner: Arc<dyn FileSystem>, cached_root: PathFragment) -> Self {
        Self {
            inner,
            cached_root,
            cache: Mutex::new(Cache::default()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// `SyscallCache.clear`: called before each build.
    pub fn clear(&self) {
        let mut c = self.cache.lock().unwrap();
        c.stats.clear();
        c.dirs.clear();
        c.stable_dirs.clear();
    }

    /// `(hits, misses)` of cached lookups, for tests and statistics.
    pub fn counters(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    fn cacheable(&self, path: &PathFragment) -> bool {
        let root = self.cached_root.path_string().trim_end_matches('/');
        let Some(rest) = path.path_string().strip_prefix(root) else {
            return false;
        };
        if !rest.is_empty() && !rest.starts_with('/') {
            return false; // a sibling that merely shares the prefix
        }
        // `bazel-out` and friends are symlinks into the output base.
        let first = rest.trim_start_matches('/').split('/').next().unwrap_or("");
        !first.starts_with("bazel-")
    }

    /// Whether a real directory at `path` outside the cached root may be remembered.
    ///
    /// Resolving a path stats every ancestor, and a package in an external repository sits
    /// below a long chain of them (`<output_base>/external/<repo>` is a symlink into the
    /// repository cache, whose own ancestors are resolved again for every lookup). Those
    /// ancestors are real directories that stay directories for the rest of the command, so
    /// only an `lstat` that found a directory is remembered. Nothing at or below
    /// `external/<repo>` is, because a fetch replaces what is there, and neither is anything
    /// that was not found.
    fn cacheable_dir(&self, path: &PathFragment) -> bool {
        let mut after_external = false;
        for segment in path.path_string().split('/') {
            if after_external {
                return false;
            }
            after_external = segment == "external";
        }
        true
    }

    /// Any mutation through this file system flushes the cache: a change to `path` can alter
    /// the cached result of any descendant (a not-found stat under a directory just created) or
    /// of its parent listing. Source trees are not written during a build, so this is rare.
    fn invalidate(&self, _path: &PathFragment) {
        self.clear();
    }

    fn invalidate_all(&self) {
        self.clear();
    }
}

impl FileSystem for SyscallCachingFileSystem {
    fn digest_hash_function(&self) -> DigestHashFunction {
        self.inner.digest_hash_function()
    }
    fn is_os_filesystem(&self) -> bool {
        self.inner.is_os_filesystem()
    }
    fn stat(&self, path: &PathFragment, follow_symlinks: bool) -> io::Result<FileStatus> {
        if !self.cacheable(path) {
            if follow_symlinks || !self.cacheable_dir(path) {
                return self.inner.stat(path, follow_symlinks);
            }
            if let Some(hit) = self.cache.lock().unwrap().stable_dirs.get(path) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(hit.clone());
            }
            let st = self.inner.stat(path, follow_symlinks)?;
            if st.is_directory && !st.is_symlink {
                self.cache
                    .lock()
                    .unwrap()
                    .stable_dirs
                    .insert(path.clone(), st.clone());
            }
            return Ok(st);
        }
        let key = (path.clone(), follow_symlinks);
        if let Some(hit) = self.cache.lock().unwrap().stats.get(&key) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return match hit {
                Ok(st) => Ok(st.clone()),
                Err(e) => Err(e.to_error()),
            };
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let r = self.inner.stat(path, follow_symlinks);
        match &r {
            Ok(st) => {
                self.cache.lock().unwrap().stats.insert(key, Ok(st.clone()));
            }
            Err(e) => {
                if let Some(ce) = CachedErr::of(e) {
                    self.cache.lock().unwrap().stats.insert(key, Err(ce));
                }
            }
        }
        r
    }
    fn read_file(&self, path: &PathFragment) -> io::Result<Vec<u8>> {
        self.inner.read_file(path)
    }
    fn write_file(&self, path: &PathFragment, content: &[u8]) -> io::Result<()> {
        self.invalidate(path);
        self.inner.write_file(path, content)
    }
    fn create_directory(&self, path: &PathFragment) -> io::Result<bool> {
        self.invalidate(path);
        self.inner.create_directory(path)
    }
    fn create_directory_and_parents(&self, path: &PathFragment) -> io::Result<()> {
        self.invalidate_all();
        self.inner.create_directory_and_parents(path)
    }
    fn readdir(&self, path: &PathFragment) -> io::Result<Vec<Dirent>> {
        if !self.cacheable(path) {
            return self.inner.readdir(path);
        }
        if let Some(hit) = self.cache.lock().unwrap().dirs.get(path) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit.clone());
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let r = self.inner.readdir(path)?;
        self.cache
            .lock()
            .unwrap()
            .dirs
            .insert(path.clone(), r.clone());
        Ok(r)
    }
    fn delete(&self, path: &PathFragment) -> io::Result<bool> {
        self.invalidate(path);
        self.inner.delete(path)
    }
    fn delete_tree(&self, path: &PathFragment) -> io::Result<bool> {
        self.invalidate_all();
        self.inner.delete_tree(path)
    }
    fn rename(&self, source: &PathFragment, target: &PathFragment) -> io::Result<()> {
        self.invalidate_all();
        self.inner.rename(source, target)
    }
    fn create_symbolic_link(
        &self,
        link_path: &PathFragment,
        target: &PathFragment,
    ) -> io::Result<()> {
        self.invalidate(link_path);
        self.inner.create_symbolic_link(link_path, target)
    }
    fn create_symbolic_link_raw(
        &self,
        link_path: &PathFragment,
        raw_target: &str,
    ) -> io::Result<()> {
        self.invalidate(link_path);
        self.inner.create_symbolic_link_raw(link_path, raw_target)
    }
    fn read_symbolic_link(&self, link_path: &PathFragment) -> io::Result<PathFragment> {
        self.inner.read_symbolic_link(link_path)
    }
    fn read_symbolic_link_raw(&self, link_path: &PathFragment) -> io::Result<String> {
        self.inner.read_symbolic_link_raw(link_path)
    }
    fn chmod(&self, path: &PathFragment, mode: u32) -> io::Result<()> {
        self.invalidate(path);
        self.inner.chmod(path, mode)
    }
    fn set_last_modified_time(&self, path: &PathFragment, time_ms: i64) -> io::Result<()> {
        self.invalidate(path);
        self.inner.set_last_modified_time(path, time_ms)
    }
    fn create_hard_link(
        &self,
        link_path: &PathFragment,
        original_path: &PathFragment,
    ) -> io::Result<()> {
        self.invalidate(link_path);
        self.inner.create_hard_link(link_path, original_path)
    }
    fn get_xattr(
        &self,
        path: &PathFragment,
        name: &str,
        follow_symlinks: bool,
    ) -> io::Result<Option<Vec<u8>>> {
        self.inner.get_xattr(path, name, follow_symlinks)
    }
    fn get_fast_digest(&self, path: &PathFragment) -> io::Result<Option<Vec<u8>>> {
        self.inner.get_fast_digest(path)
    }
    fn get_digest(&self, path: &PathFragment) -> io::Result<Vec<u8>> {
        self.inner.get_digest(path)
    }
    fn sha256_streaming(&self, path: &PathFragment) -> io::Result<Option<[u8; 32]>> {
        self.inner.sha256_streaming(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LocalFileSystem;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("zel-syscall-cache-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn make(root: &std::path::Path) -> SyscallCachingFileSystem {
        SyscallCachingFileSystem::new(
            Arc::new(LocalFileSystem::default()),
            PathFragment::create(root.to_str().unwrap()),
        )
    }

    #[test]
    fn caches_stat_and_readdir_until_cleared() {
        let root = tmp("basic");
        std::fs::write(root.join("a.txt"), "a").unwrap();
        let fs = make(&root);
        let a = PathFragment::create(root.join("a.txt").to_str().unwrap());
        let b = PathFragment::create(root.join("b.txt").to_str().unwrap());
        let dir = PathFragment::create(root.to_str().unwrap());
        assert!(fs.stat(&a, true).is_ok());
        assert!(fs.stat(&b, true).is_err());
        assert_eq!(fs.readdir(&dir).unwrap().len(), 1);
        assert_eq!(fs.counters(), (0, 3));
        // The new file is invisible until the cache is cleared (source files don't change
        // mid-build); repeated lookups are served from the cache.
        std::fs::write(root.join("b.txt"), "b").unwrap();
        assert!(fs.stat(&b, true).is_err());
        assert_eq!(fs.readdir(&dir).unwrap().len(), 1);
        assert!(fs.stat(&a, true).is_ok());
        assert_eq!(fs.counters(), (3, 3));
        fs.clear();
        assert!(fs.stat(&b, true).is_ok());
        assert_eq!(fs.readdir(&dir).unwrap().len(), 2);
    }

    #[test]
    fn real_directories_outside_the_root_are_remembered_except_below_external() {
        let root = tmp("stable-root");
        let outside = tmp("stable-outside");
        std::fs::create_dir_all(outside.join("external/repo/sub")).unwrap();
        std::fs::write(outside.join("file"), "f").unwrap();
        let fs = make(&root);
        let p = |rel: &str| PathFragment::create(outside.join(rel).to_str().unwrap());
        // A directory is remembered: removing it is not noticed until `clear`.
        assert!(fs.stat(&p("external"), false).unwrap().is_directory);
        std::fs::remove_dir_all(outside.join("external/repo")).unwrap();
        assert!(fs.stat(&p("external"), false).unwrap().is_directory);
        assert_eq!(fs.counters().0, 1);
        // Nothing at or below `external/<repo>`, no file, and no followed stat is remembered.
        std::fs::create_dir_all(outside.join("external/repo2")).unwrap();
        assert!(fs.stat(&p("external/repo2"), false).is_ok());
        std::fs::remove_dir_all(outside.join("external/repo2")).unwrap();
        assert!(fs.stat(&p("external/repo2"), false).is_err());
        assert!(fs.stat(&p("file"), false).is_ok());
        std::fs::remove_file(outside.join("file")).unwrap();
        assert!(fs.stat(&p("file"), false).is_err());
        assert!(fs.stat(&p("external"), true).is_ok());
        fs.clear();
        assert!(fs.stat(&p("external"), false).unwrap().is_directory);
        assert_eq!(fs.counters().0, 1);
    }

    #[test]
    #[cfg(unix)]
    fn a_remembered_directory_replaced_by_a_symlink_is_noticed_after_clear() {
        let root = tmp("replace-root");
        let outside = tmp("replace-outside");
        let elsewhere = tmp("replace-elsewhere");
        std::fs::create_dir_all(outside.join("cache")).unwrap();
        let fs = make(&root);
        let cache = PathFragment::create(outside.join("cache").to_str().unwrap());
        assert!(fs.stat(&cache, false).unwrap().is_directory);
        // A new command starts with `clear`, which is what bounds the remembered entries.
        std::fs::remove_dir_all(outside.join("cache")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, outside.join("cache")).unwrap();
        fs.clear();
        let st = fs.stat(&cache, false).unwrap();
        assert!(st.is_symlink && !st.is_directory);
    }

    #[test]
    fn missing_file_error_matches_the_uncached_error() {
        let root = tmp("err");
        let fs = make(&root);
        let p = PathFragment::create(root.join("nope").to_str().unwrap());
        let first = fs.stat(&p, true).unwrap_err();
        let second = fs.stat(&p, true).unwrap_err();
        assert_eq!(first.kind(), second.kind());
        assert_eq!(first.to_string(), second.to_string());
    }

    #[test]
    fn writes_through_the_cache_are_visible_and_other_paths_are_not_cached() {
        let root = tmp("writes");
        let fs = make(&root);
        let p = PathFragment::create(root.join("x").to_str().unwrap());
        assert!(fs.stat(&p, true).is_err());
        fs.write_file(&p, b"x").unwrap();
        assert!(fs.stat(&p, true).is_ok());
        // A cached not-found below a path is dropped when an ancestor appears.
        let child = PathFragment::create(root.join("d/f").to_str().unwrap());
        assert!(fs.stat(&child, true).is_err());
        fs.create_directory(&PathFragment::create(root.join("d").to_str().unwrap()))
            .unwrap();
        fs.write_file(&child, b"y").unwrap();
        assert!(fs.stat(&child, true).is_ok());
        // Outside the cached root and under `bazel-*` nothing is cached.
        let out = PathFragment::create(root.join("bazel-out").to_str().unwrap());
        assert!(fs.stat(&out, false).is_err());
        let elsewhere = PathFragment::create(std::env::temp_dir().to_str().unwrap());
        let _ = fs.stat(&elsewhere, true);
        let (_, misses) = fs.counters();
        assert_eq!(misses, 4); // `x` and `d/f`, each before and after their write
    }
}
