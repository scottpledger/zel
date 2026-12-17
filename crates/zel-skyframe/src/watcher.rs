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

//! OS-native filesystem change detection (`WatchFsDiffAwareness`).
//!
//! Linux uses inotify, macOS uses FSEvents with kqueue to cover immediate vnode changes,
//! and Windows uses overlapped `ReadDirectoryChangesW`. Watches are installed before filesystem
//! nodes are read. Incomplete event streams trigger full reconciliation; non-OS filesystems and
//! unsupported platforms use the stat checker.

use std::collections::BTreeSet;
use zel_vfs::PathFragment;

#[cfg(target_os = "macos")]
mod kqueue;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(any(target_os = "windows", test))]
mod windows_events;

/// Snapshot of filesystem events drained by [`WatchFsDiffAwareness::get_current_view`],
/// analogous to Bazel's `DiffAwareness.View`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchView {
    /// Files or directories directly modified, created, deleted, moved, or whose metadata changed.
    pub modified_paths: BTreeSet<PathFragment>,
    /// Directories whose entry listings changed (create, delete, or move).
    pub dirty_directories: BTreeSet<PathFragment>,
    /// Newly created or structurally changed directory subtrees; all descendants are affected.
    pub dirty_subtrees: Vec<PathFragment>,
    /// Directories whose entries changed without identifying the affected names.
    pub reconcile_subtrees: Vec<PathFragment>,
    /// Paths reported asynchronously that require reconciliation.
    pub reconcile_paths: BTreeSet<PathFragment>,
    /// Set when the watcher could not guarantee completeness (overflow, unmount, watch limit,
    /// directory move, unexpected watch removal, or unsupported platform) and a full stat-based
    /// reconciliation must run.
    pub requires_full_fallback: bool,
}

impl WatchView {
    pub fn is_empty(&self) -> bool {
        self.modified_paths.is_empty()
            && self.dirty_directories.is_empty()
            && self.dirty_subtrees.is_empty()
            && self.reconcile_subtrees.is_empty()
            && self.reconcile_paths.is_empty()
            && !self.requires_full_fallback
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
    fn affects_path(&self, path: &PathFragment, directory_listing: bool) -> bool {
        let matches = |paths: &BTreeSet<PathFragment>| {
            #[cfg(target_os = "windows")]
            {
                paths.iter().any(|candidate| {
                    path.starts_with_ignoring_case(candidate)
                        && candidate.starts_with_ignoring_case(path)
                })
            }
            #[cfg(not(target_os = "windows"))]
            {
                paths.contains(path)
            }
        };
        matches(&self.modified_paths)
            || (directory_listing && matches(&self.dirty_directories))
            || self.dirty_subtrees.iter().any(|subtree| {
                #[cfg(target_os = "windows")]
                {
                    path.starts_with_ignoring_case(subtree)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    path.starts_with(subtree)
                }
            })
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::WatchView;
    use crate::diff::{is_dirty, DiffAwareness, ModifiedFileSet, StatDiffAwareness};
    use crate::engine::InMemoryMemoizingEvaluator;
    use crate::{DirectoryListingStateValue, FileStateValue, SkyFunctionName, SkyKey};
    use std::collections::{HashMap, HashSet};
    use std::ffi::{c_void, CString};
    use std::io::ErrorKind;
    use std::os::raw::c_char;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use zel_vfs::{FileSystem, PathFragment};

    // Linux asm-generic flags (`<sys/inotify.h>` / `<asm-generic/fcntl.h>`).
    const IN_NONBLOCK: i32 = 0o000_4000;
    const IN_CLOEXEC: i32 = 0o200_0000;

    pub(crate) const IN_MODIFY: u32 = 0x0000_0002;
    pub(crate) const IN_ATTRIB: u32 = 0x0000_0004;
    pub(crate) const IN_CLOSE_WRITE: u32 = 0x0000_0008;
    pub(crate) const IN_MOVED_FROM: u32 = 0x0000_0040;
    pub(crate) const IN_MOVED_TO: u32 = 0x0000_0080;
    pub(crate) const IN_CREATE: u32 = 0x0000_0100;
    pub(crate) const IN_DELETE: u32 = 0x0000_0200;
    pub(crate) const IN_DELETE_SELF: u32 = 0x0000_0400;
    pub(crate) const IN_MOVE_SELF: u32 = 0x0000_0800;
    pub(crate) const IN_UNMOUNT: u32 = 0x0000_2000;
    pub(crate) const IN_Q_OVERFLOW: u32 = 0x0000_4000;
    pub(crate) const IN_IGNORED: u32 = 0x0000_8000;
    const IN_ONLYDIR: u32 = 0x0100_0000;
    pub(crate) const IN_ISDIR: u32 = 0x4000_0000;

    const WATCH_MASK: u32 = IN_MODIFY
        | IN_ATTRIB
        | IN_CLOSE_WRITE
        | IN_MOVED_FROM
        | IN_MOVED_TO
        | IN_CREATE
        | IN_DELETE
        | IN_DELETE_SELF
        | IN_MOVE_SELF
        | IN_ONLYDIR;

    const DIR_ENTRY_EVENTS: u32 = IN_CREATE | IN_DELETE | IN_MOVED_FROM | IN_MOVED_TO;

    const ENOENT: i32 = 2;
    const EINTR: i32 = 4;
    const EAGAIN: i32 = 11;
    const ENOTDIR: i32 = 20;

    const EVENT_HEADER_SIZE: usize = 16;
    const READ_BUF_SIZE: usize = 65_536;
    const MAX_WATCH_TREE_DEPTH: usize = 64;

    extern "C" {
        fn inotify_init1(flags: i32) -> i32;
        fn inotify_add_watch(fd: i32, pathname: *const c_char, mask: u32) -> i32;
        fn inotify_rm_watch(fd: i32, wd: i32) -> i32;
        fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
        fn close(fd: i32) -> i32;
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct RawInotifyEvent {
        pub(crate) wd: i32,
        pub(crate) mask: u32,
        pub(crate) cookie: u32,
        pub(crate) name: Vec<u8>,
    }

    /// Parses one `read(2)` buffer of `struct inotify_event` records without unsafe pointer casts.
    pub(crate) fn parse_inotify_buffer(buf: &[u8]) -> Result<Vec<RawInotifyEvent>, ()> {
        let mut events = Vec::new();
        let mut off = 0usize;
        while off < buf.len() {
            let hdr_end = off.checked_add(EVENT_HEADER_SIZE).ok_or(())?;
            if hdr_end > buf.len() {
                return Err(());
            }
            let wd = i32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            let mask = u32::from_ne_bytes([buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]]);
            let cookie =
                u32::from_ne_bytes([buf[off + 8], buf[off + 9], buf[off + 10], buf[off + 11]]);
            let len =
                u32::from_ne_bytes([buf[off + 12], buf[off + 13], buf[off + 14], buf[off + 15]])
                    as usize;
            let rec_end = hdr_end.checked_add(len).ok_or(())?;
            if rec_end > buf.len() {
                return Err(());
            }
            let raw_name = &buf[hdr_end..rec_end];
            let nul_pos = raw_name
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(raw_name.len());
            events.push(RawInotifyEvent {
                wd,
                mask,
                cookie,
                name: raw_name[..nul_pos].to_vec(),
            });
            off = rec_end;
        }
        Ok(events)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum WatchErr {
        NotDirOrNotFound,
        LimitOrFatal,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum WatchOutcome {
        AlreadyCovered,
        NewlyWatched,
        FallbackRequired,
    }

    pub(crate) struct InotifyState {
        fd: i32,
        /// One watch descriptor may represent multiple logical paths (e.g. symlinked directories
        /// pointing to the same underlying inode).
        wd_to_dirs: HashMap<i32, Vec<PathFragment>>,
        dir_to_wd: HashMap<PathFragment, i32>,
        /// Non-existent directories covered by a watch on their nearest existing ancestor.
        watched_missing_dirs: HashMap<PathFragment, PathFragment>,
        /// Watch descriptors explicitly removed via `inotify_rm_watch` so their trailing
        /// `IN_IGNORED` notifications do not trigger spurious fallbacks.
        explicitly_removed_wds: HashSet<i32>,
        /// Root directory boundaries (e.g. workspace root) used to bound ancestor watches for
        /// `AbsoluteRoot` (`/`) keys so the watcher never escapes above a workspace into `$HOME`
        /// or `/tmp`. Preserved across `reset()`.
        root_boundaries: Vec<PathFragment>,
        needs_full_fallback: bool,
    }

    impl Drop for InotifyState {
        fn drop(&mut self) {
            if self.fd >= 0 {
                // SAFETY: `self.fd` is an open inotify descriptor uniquely owned by `self`.
                unsafe {
                    close(self.fd);
                }
                self.fd = -1;
            }
        }
    }

    impl InotifyState {
        fn new() -> Self {
            // SAFETY: `inotify_init1` takes only flag bits and returns a new fd or -1.
            let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
            Self {
                fd,
                wd_to_dirs: HashMap::new(),
                dir_to_wd: HashMap::new(),
                watched_missing_dirs: HashMap::new(),
                explicitly_removed_wds: HashSet::new(),
                root_boundaries: Vec::new(),
                needs_full_fallback: fd < 0,
            }
        }

        fn effective_root(
            &self,
            root: &PathFragment,
            target_dir: &PathFragment,
        ) -> Option<PathFragment> {
            let is_fs_root = root.path_string().len() == root.drive_str_length();
            if !is_fs_root {
                return Some(root.clone());
            }
            self.root_boundaries
                .iter()
                .filter(|b| {
                    b.path_string().len() > b.drive_str_length() && target_dir.starts_with(b)
                })
                .max_by_key(|b| b.path_string().len())
                .cloned()
        }

        fn add_watch_exact(&mut self, dir: &PathFragment) -> Result<bool, WatchErr> {
            if self.dir_to_wd.contains_key(dir) {
                return Ok(true);
            }
            if self.fd < 0 {
                return Err(WatchErr::LimitOrFatal);
            }
            let Ok(c_path) = CString::new(dir.path_string().as_bytes()) else {
                return Err(WatchErr::LimitOrFatal);
            };
            // SAFETY: `self.fd` is a valid inotify fd owned by `self`, and `c_path` is a valid
            // NUL-terminated C string alive for the duration of the syscall.
            let wd = unsafe { inotify_add_watch(self.fd, c_path.as_ptr(), WATCH_MASK) };
            if wd < 0 {
                let err = std::io::Error::last_os_error();
                let raw = err.raw_os_error().unwrap_or(0);
                if raw == ENOENT || raw == ENOTDIR || err.kind() == ErrorKind::NotFound {
                    return Err(WatchErr::NotDirOrNotFound);
                }
                return Err(WatchErr::LimitOrFatal);
            }
            self.explicitly_removed_wds.remove(&wd);
            self.dir_to_wd.insert(dir.clone(), wd);
            let dirs = self.wd_to_dirs.entry(wd).or_default();
            if !dirs.contains(dir) {
                dirs.push(dir.clone());
            }
            Ok(false)
        }

        fn ensure_watched(
            &mut self,
            target_dir: &PathFragment,
            expect_exists: bool,
        ) -> WatchOutcome {
            self.ensure_watched_bounded(target_dir, expect_exists, None)
        }

        fn ensure_watched_bounded(
            &mut self,
            target_dir: &PathFragment,
            expect_exists: bool,
            boundary: Option<&PathFragment>,
        ) -> WatchOutcome {
            if self.fd < 0 {
                return WatchOutcome::FallbackRequired;
            }
            if self.dir_to_wd.contains_key(target_dir) {
                return WatchOutcome::AlreadyCovered;
            }
            if !expect_exists {
                if let Some(ancestor) = self.watched_missing_dirs.get(target_dir) {
                    if self.dir_to_wd.contains_key(ancestor) {
                        return WatchOutcome::AlreadyCovered;
                    }
                }
            }
            match self.add_watch_exact(target_dir) {
                Ok(already) => {
                    self.watched_missing_dirs.remove(target_dir);
                    if already {
                        WatchOutcome::AlreadyCovered
                    } else {
                        WatchOutcome::NewlyWatched
                    }
                }
                Err(WatchErr::NotDirOrNotFound) => {
                    let mut cur = target_dir.parent_directory();
                    while let Some(ancestor) = cur {
                        if ancestor.path_string().len() <= ancestor.drive_str_length() {
                            break;
                        }
                        if let Some(bound) = boundary {
                            if !ancestor.starts_with(bound) {
                                break;
                            }
                        }
                        if self.dir_to_wd.contains_key(&ancestor) {
                            self.watched_missing_dirs
                                .insert(target_dir.clone(), ancestor);
                            return WatchOutcome::NewlyWatched;
                        }
                        match self.add_watch_exact(&ancestor) {
                            Ok(_) => {
                                self.watched_missing_dirs
                                    .insert(target_dir.clone(), ancestor);
                                return WatchOutcome::NewlyWatched;
                            }
                            Err(WatchErr::NotDirOrNotFound) => {
                                cur = ancestor.parent_directory();
                            }
                            Err(WatchErr::LimitOrFatal) => {
                                self.needs_full_fallback = true;
                                return WatchOutcome::FallbackRequired;
                            }
                        }
                    }
                    self.needs_full_fallback = true;
                    WatchOutcome::FallbackRequired
                }
                Err(WatchErr::LimitOrFatal) => {
                    self.needs_full_fallback = true;
                    WatchOutcome::FallbackRequired
                }
            }
        }

        fn ensure_watched_with_ancestors(
            &mut self,
            root: &PathFragment,
            target_dir: &PathFragment,
            expect_exists: bool,
        ) -> WatchOutcome {
            let boundary = self.effective_root(root, target_dir);
            let mut outcome =
                self.ensure_watched_bounded(target_dir, expect_exists, boundary.as_ref());
            if matches!(outcome, WatchOutcome::FallbackRequired) {
                return outcome;
            }
            // Watch ancestor directories up to the effective root boundary so that replacing an
            // intermediate symlink or renaming a parent directory inside the root delivers an
            // inotify event on its parent. For unrooted `AbsoluteRoot` (`/`) keys with no matching
            // root boundary, do not walk up to `target_dir.parent_directory()` (which could be
            // `$HOME` or `/tmp`).
            let Some(bound) = boundary else {
                return outcome;
            };
            if target_dir == &bound || !target_dir.starts_with(&bound) {
                return outcome;
            }
            let mut cur = target_dir.parent_directory();
            while let Some(ancestor) = cur {
                if !ancestor.starts_with(&bound) {
                    break;
                }
                if self.dir_to_wd.contains_key(&ancestor) {
                    break;
                }
                match self.ensure_watched_bounded(&ancestor, false, Some(&bound)) {
                    WatchOutcome::AlreadyCovered => break,
                    WatchOutcome::NewlyWatched => {
                        outcome = WatchOutcome::NewlyWatched;
                    }
                    WatchOutcome::FallbackRequired => return WatchOutcome::FallbackRequired,
                }
                if ancestor == bound {
                    break;
                }
                cur = ancestor.parent_directory();
            }
            outcome
        }

        fn watch_tree_locked(&mut self, root: &PathFragment, max_depth: usize) {
            if self.fd < 0 {
                return;
            }
            let mut stack = vec![(root.clone(), 0usize)];
            while let Some((dir, depth)) = stack.pop() {
                match self.add_watch_exact(&dir) {
                    Ok(_) => {
                        self.watched_missing_dirs.remove(&dir);
                    }
                    Err(WatchErr::NotDirOrNotFound) => continue,
                    Err(WatchErr::LimitOrFatal) => {
                        self.needs_full_fallback = true;
                        return;
                    }
                }
                if depth >= max_depth {
                    continue;
                }
                let Ok(entries) = std::fs::read_dir(dir.path_string()) else {
                    continue;
                };
                for entry in entries.flatten() {
                    // `DirEntry::file_type` does not follow symlinks, avoiding symlink cycles.
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if !ft.is_dir() {
                        continue;
                    }
                    if let Some(name) = entry.file_name().to_str() {
                        stack.push((dir.get_relative_str(name), depth + 1));
                    }
                }
            }
        }

        fn remove_watch_wd_only(&mut self, wd: i32) -> Vec<PathFragment> {
            let dirs = self.wd_to_dirs.remove(&wd).unwrap_or_default();
            for d in &dirs {
                self.dir_to_wd.remove(d);
            }
            self.watched_missing_dirs
                .retain(|_, ancestor| !dirs.contains(ancestor));
            dirs
        }

        fn has_watches_or_missing_under(&self, prefix: &PathFragment) -> bool {
            self.dir_to_wd.keys().any(|d| d.starts_with(prefix))
                || self
                    .watched_missing_dirs
                    .keys()
                    .any(|d| d.starts_with(prefix))
        }

        fn remove_watches_under(&mut self, prefix: &PathFragment) {
            let matching: Vec<(PathFragment, i32)> = self
                .dir_to_wd
                .iter()
                .filter(|(dir, _)| dir.starts_with(prefix))
                .map(|(dir, &wd)| (dir.clone(), wd))
                .collect();
            for (dir, wd) in matching {
                self.dir_to_wd.remove(&dir);
                let should_rm = if let Some(list) = self.wd_to_dirs.get_mut(&wd) {
                    list.retain(|d| d != &dir);
                    if list.is_empty() {
                        self.wd_to_dirs.remove(&wd);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if should_rm && self.fd >= 0 {
                    // SAFETY: `self.fd` is a valid inotify fd and `wd` was returned by
                    // `inotify_add_watch` on `self.fd`.
                    unsafe {
                        inotify_rm_watch(self.fd, wd);
                    }
                    self.explicitly_removed_wds.insert(wd);
                }
            }
            self.watched_missing_dirs.retain(|missing, ancestor| {
                !missing.starts_with(prefix) && !ancestor.starts_with(prefix)
            });
        }

        fn prune_missing_under(&mut self, prefix: &PathFragment) {
            self.watched_missing_dirs
                .retain(|missing, _| !missing.starts_with(prefix));
        }

        fn drain_raw_events(&mut self) -> Result<Vec<RawInotifyEvent>, ()> {
            if self.fd < 0 {
                return Err(());
            }
            let mut all_events = Vec::new();
            let mut buf = vec![0u8; READ_BUF_SIZE];
            loop {
                // SAFETY: `self.fd` is a valid non-blocking inotify fd owned by `self`, and `buf`
                // provides `READ_BUF_SIZE` writable bytes.
                let n = unsafe { read(self.fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
                match n.cmp(&0) {
                    std::cmp::Ordering::Greater => {
                        let parsed = parse_inotify_buffer(&buf[..n as usize])?;
                        all_events.extend(parsed);
                    }
                    std::cmp::Ordering::Equal => break,
                    std::cmp::Ordering::Less => {
                        let err = std::io::Error::last_os_error();
                        let raw = err.raw_os_error().unwrap_or(0);
                        if raw == EAGAIN || err.kind() == ErrorKind::WouldBlock {
                            break;
                        }
                        if raw == EINTR || err.kind() == ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(());
                    }
                }
            }
            Ok(all_events)
        }

        pub(crate) fn process_raw_events(
            &mut self,
            events: &[RawInotifyEvent],
            view: &mut WatchView,
        ) {
            let mut new_subdirs: Vec<PathFragment> = Vec::new();

            for ev in events {
                if (ev.mask & IN_Q_OVERFLOW) != 0 {
                    // Kernel events (including `IN_IGNORED` / `IN_DELETE_SELF`) may have been
                    // dropped during overflow. Reset all watch mappings so `get_diff` re-attaches
                    // fresh watches against current inodes before falling back to stat.
                    self.reset();
                    view.requires_full_fallback = true;
                    return;
                }
                if (ev.mask & IN_UNMOUNT) != 0 {
                    let dirs = self.remove_watch_wd_only(ev.wd);
                    view.dirty_subtrees.extend(dirs);
                    view.requires_full_fallback = true;
                    continue;
                }
                if (ev.mask & IN_IGNORED) != 0 {
                    if self.explicitly_removed_wds.remove(&ev.wd) {
                        continue;
                    }
                    let dirs = self.remove_watch_wd_only(ev.wd);
                    view.dirty_subtrees.extend(dirs);
                    view.requires_full_fallback = true;
                    continue;
                }
                if (ev.mask & IN_DELETE_SELF) != 0 {
                    let dirs = self.remove_watch_wd_only(ev.wd);
                    for d in dirs {
                        if let Some(parent) = d.parent_directory() {
                            view.dirty_directories.insert(parent);
                        }
                        view.dirty_subtrees.push(d);
                    }
                    view.requires_full_fallback = true;
                    continue;
                }
                if (ev.mask & IN_MOVE_SELF) != 0 {
                    let dirs = self.wd_to_dirs.get(&ev.wd).cloned().unwrap_or_default();
                    for d in dirs {
                        self.remove_watches_under(&d);
                        if let Some(parent) = d.parent_directory() {
                            view.dirty_directories.insert(parent);
                        }
                        view.dirty_subtrees.push(d);
                    }
                    view.requires_full_fallback = true;
                    continue;
                }

                let Some(dirs) = self.wd_to_dirs.get(&ev.wd).cloned() else {
                    if !self.explicitly_removed_wds.contains(&ev.wd) {
                        view.requires_full_fallback = true;
                    }
                    continue;
                };

                let is_dir = (ev.mask & IN_ISDIR) != 0;
                if ev.name.is_empty() {
                    for dir in dirs {
                        view.modified_paths.insert(dir.clone());
                        view.dirty_directories.insert(dir);
                    }
                    if (ev.mask & (IN_MOVED_FROM | IN_MOVED_TO)) != 0 {
                        view.requires_full_fallback = true;
                    }
                    continue;
                }

                let Ok(name) = std::str::from_utf8(&ev.name) else {
                    view.requires_full_fallback = true;
                    continue;
                };

                for dir in dirs {
                    let child = dir.get_relative_str(name);
                    view.modified_paths.insert(child.clone());
                    if (ev.mask & DIR_ENTRY_EVENTS) != 0 {
                        view.dirty_directories.insert(dir.clone());
                    }
                    if is_dir {
                        if (ev.mask & IN_CREATE) != 0 {
                            view.dirty_subtrees.push(child.clone());
                            self.prune_missing_under(&child);
                            new_subdirs.push(child.clone());
                        }
                        if (ev.mask & IN_MOVED_TO) != 0 {
                            view.dirty_subtrees.push(child.clone());
                            self.prune_missing_under(&child);
                            new_subdirs.push(child.clone());
                            view.requires_full_fallback = true;
                        }
                        if (ev.mask & IN_MOVED_FROM) != 0 {
                            view.dirty_subtrees.push(child.clone());
                            self.remove_watches_under(&child);
                            view.requires_full_fallback = true;
                        }
                        if (ev.mask & IN_DELETE) != 0 {
                            view.dirty_subtrees.push(child.clone());
                            self.prune_missing_under(&child);
                        }
                        if (ev.mask & IN_ATTRIB) != 0 {
                            view.dirty_directories.insert(child);
                        }
                    } else if (ev.mask & (DIR_ENTRY_EVENTS | IN_ATTRIB)) != 0 {
                        // Inotify does not set `IN_ISDIR` on symlinks (including directory
                        // symlinks). Only invalidate subtrees for paths that were already watched
                        // (or had missing descendants tracked) or for newly created/moved symlinks
                        // that resolve to a directory. Never recursively watch followed symlink
                        // targets (e.g. workspace convenience links like `bazel-out`); tracked
                        // nodes under directory symlinks are re-watched on demand by
                        // `prepare_watch` / `ensure_watched_with_ancestors`.
                        let was_watched = self.has_watches_or_missing_under(&child);
                        let is_dir_symlink_now = (ev.mask & (IN_CREATE | IN_MOVED_TO)) != 0
                            && std::fs::symlink_metadata(child.path_string())
                                .map(|m| m.file_type().is_symlink())
                                .unwrap_or(false)
                            && std::fs::metadata(child.path_string())
                                .map(|m| m.is_dir())
                                .unwrap_or(false);
                        if was_watched {
                            view.dirty_subtrees.push(child.clone());
                            self.remove_watches_under(&child);
                            self.prune_missing_under(&child);
                            view.requires_full_fallback = true;
                        } else if is_dir_symlink_now {
                            view.dirty_subtrees.push(child);
                        }
                    }
                }
            }

            for subdir in new_subdirs {
                self.watch_tree_locked(&subdir, MAX_WATCH_TREE_DEPTH);
            }
        }

        fn drain_to_view(&mut self) -> WatchView {
            let mut view = WatchView::default();
            if self.fd < 0 {
                view.requires_full_fallback = true;
                return view;
            }
            match self.drain_raw_events() {
                Ok(events) => self.process_raw_events(&events, &mut view),
                Err(()) => {
                    self.reset();
                    view.requires_full_fallback = true;
                }
            }
            if self.needs_full_fallback {
                view.requires_full_fallback = true;
                self.needs_full_fallback = false;
            }
            view
        }

        fn reset(&mut self) {
            if self.fd >= 0 {
                let wds: Vec<i32> = self.wd_to_dirs.keys().copied().collect();
                for wd in wds {
                    // SAFETY: `self.fd` is a valid inotify fd and `wd` was registered on it.
                    unsafe {
                        inotify_rm_watch(self.fd, wd);
                    }
                }
                // Drain trailing `IN_IGNORED` notifications from the watches we just removed.
                let _ = self.drain_raw_events();
            }
            self.wd_to_dirs.clear();
            self.dir_to_wd.clear();
            self.watched_missing_dirs.clear();
            self.explicitly_removed_wds.clear();
            self.needs_full_fallback = self.fd < 0;
        }
    }

    /// OS-native Linux `inotify` implementation of [`DiffAwareness`] with automatic fallback to
    /// [`StatDiffAwareness`] on overflow, watch-limit errors, or structural hazards.
    pub struct WatchFsDiffAwareness {
        pub(crate) state: Mutex<InotifyState>,
        fallback: StatDiffAwareness,
        fallback_count: AtomicU64,
        incremental_diffs: AtomicU64,
    }

    impl Default for WatchFsDiffAwareness {
        fn default() -> Self {
            Self::new()
        }
    }

    impl WatchFsDiffAwareness {
        pub fn new() -> Self {
            Self::with_fallback(StatDiffAwareness::default())
        }

        pub fn with_fallback(fallback: StatDiffAwareness) -> Self {
            Self {
                state: Mutex::new(InotifyState::new()),
                fallback,
                fallback_count: AtomicU64::new(0),
                incremental_diffs: AtomicU64::new(0),
            }
        }

        /// Creates a watcher configured with root directory boundaries (without eagerly walking
        /// them) so ancestor watches for `AbsoluteRoot` (`/`) keys never escape above those roots.
        pub fn with_root_boundaries(roots: &[PathFragment]) -> Self {
            let watcher = Self::new();
            {
                let mut state = watcher.state.lock().unwrap();
                state.root_boundaries = roots.to_vec();
            }
            watcher
        }

        pub fn with_root_boundaries_and_exclusions(
            roots: &[PathFragment],
            _excluded: &[PathFragment],
        ) -> Self {
            Self::with_root_boundaries(roots)
        }

        /// Creates a watcher and recursively watches every existing directory under `roots`.
        pub fn with_roots(roots: &[PathFragment]) -> Self {
            let watcher = Self::with_root_boundaries(roots);
            for root in roots {
                watcher.watch_tree(root);
            }
            watcher
        }

        /// Returns `true` if `dir` is currently registered with `inotify`.
        pub fn is_directory_watched(&self, dir: &PathFragment) -> bool {
            self.state.lock().unwrap().dir_to_wd.contains_key(dir)
        }

        /// Returns `true` if the underlying `inotify` descriptor initialized successfully.
        pub fn is_native_active(&self) -> bool {
            self.state.lock().unwrap().fd >= 0
        }

        /// Watches a single directory (or its nearest existing ancestor if absent).
        pub fn watch_directory(&self, dir: &PathFragment) -> bool {
            let mut state = self.state.lock().unwrap();
            !matches!(
                state.ensure_watched(dir, true),
                WatchOutcome::FallbackRequired
            )
        }

        /// Recursively watches `root` and all existing subdirectories beneath it.
        pub fn watch_tree(&self, root: &PathFragment) {
            let mut state = self.state.lock().unwrap();
            state.watch_tree_locked(root, MAX_WATCH_TREE_DEPTH);
        }

        /// Number of distinct directory paths currently registered with `inotify`.
        pub fn watched_directory_count(&self) -> usize {
            self.state.lock().unwrap().dir_to_wd.len()
        }

        /// Number of `get_diff` calls that fell back to [`StatDiffAwareness`].
        pub fn fallback_count(&self) -> u64 {
            self.fallback_count.load(Ordering::Relaxed)
        }

        /// Number of `get_diff` calls served incrementally from `inotify` events.
        pub fn incremental_diff_count(&self) -> u64 {
            self.incremental_diffs.load(Ordering::Relaxed)
        }

        /// Forces the next `get_diff` call to perform a full stat reconciliation.
        pub fn mark_needs_full_fallback(&self) {
            self.state.lock().unwrap().needs_full_fallback = true;
        }

        /// Drains all pending `inotify` events non-blockingly and returns a [`WatchView`].
        pub fn get_current_view(&self) -> WatchView {
            self.state.lock().unwrap().drain_to_view()
        }

        /// Ensures every directory referenced by `FILE_STATE` and `DIRECTORY_LISTING_STATE` keys
        /// in `evaluator` has an active watch. Returns `true` if all were already watched.
        pub fn sync_watches(&self, evaluator: &InMemoryMemoizingEvaluator) -> bool {
            let nodes = evaluator.snapshot_values(&[
                SkyFunctionName::FILE_STATE,
                SkyFunctionName::DIRECTORY_LISTING_STATE,
            ]);
            let mut state = self.state.lock().unwrap();
            let mut all_already_covered = true;
            for (k, v) in &nodes {
                let Some((root, target, expect_exists)) = watch_target_for_node(k, v.as_ref())
                else {
                    continue;
                };
                if !matches!(
                    state.ensure_watched_with_ancestors(&root, &target, expect_exists),
                    WatchOutcome::AlreadyCovered
                ) {
                    all_already_covered = false;
                }
            }
            all_already_covered
        }

        #[cfg(test)]
        pub(crate) fn raw_fd(&self) -> i32 {
            self.state.lock().unwrap().fd
        }
    }

    fn watch_target_for_node(
        key: &SkyKey,
        value: &dyn crate::SkyValue,
    ) -> Option<(PathFragment, PathFragment, bool)> {
        match key {
            SkyKey::FileState(rp) => {
                let p = rp.as_path();
                let target = p.parent_directory().unwrap_or(p);
                let expect_exists = !matches!(
                    value.as_any().downcast_ref::<FileStateValue>(),
                    Some(FileStateValue::NonExistent)
                );
                Some((rp.root().clone(), target, expect_exists))
            }
            SkyKey::DirectoryListingState(rp) => {
                let target = rp.as_path();
                let expect_exists = value
                    .as_any()
                    .downcast_ref::<DirectoryListingStateValue>()
                    .map(|d| d.exists)
                    .unwrap_or(true);
                Some((rp.root().clone(), target, expect_exists))
            }
            _ => None,
        }
    }

    impl DiffAwareness for WatchFsDiffAwareness {
        fn name(&self) -> &'static str {
            "watchfs"
        }

        fn prepare_watch(&self, root: &PathFragment, path: &PathFragment, is_dir: bool) {
            let target = if is_dir {
                path.clone()
            } else {
                path.parent_directory().unwrap_or_else(|| path.clone())
            };
            let mut state = self.state.lock().unwrap();
            // Always try watching `target` itself first (`expect_exists = true`) so that a
            // directory previously tracked as missing via an ancestor is upgraded to a direct
            // watch before the node reads its contents, and ensure ancestors up to `root` are
            // watched so symlink repointing or parent renames are observed.
            let _ = state.ensure_watched_with_ancestors(root, &target, true);
        }

        fn on_attached(&self, has_existing_nodes: bool) {
            if has_existing_nodes {
                self.mark_needs_full_fallback();
            }
        }

        fn reset(&self) {
            self.state.lock().unwrap().reset();
        }

        fn get_diff(
            &self,
            evaluator: &InMemoryMemoizingEvaluator,
            fs: &dyn FileSystem,
        ) -> ModifiedFileSet {
            if !fs.is_os_filesystem() {
                self.fallback_count.fetch_add(1, Ordering::Relaxed);
                return self.fallback.get_diff(evaluator, fs);
            }

            let nodes = evaluator.snapshot_values(&[
                SkyFunctionName::FILE_STATE,
                SkyFunctionName::DIRECTORY_LISTING_STATE,
            ]);

            let (view, unwatched_indices) = {
                let mut state = self.state.lock().unwrap();
                let mut view = state.drain_to_view();
                if nodes.is_empty() {
                    return ModifiedFileSet::Nothing;
                }
                let mut unwatched = Vec::new();
                // Track directories newly watched during this pass so every node sharing a newly
                // watched directory is reconciled once, not just the first node that added it.
                let mut newly_watched_targets: HashSet<PathFragment> = HashSet::new();
                for (idx, (k, v)) in nodes.iter().enumerate() {
                    let Some((root, target, expect_exists)) = watch_target_for_node(k, v.as_ref())
                    else {
                        continue;
                    };
                    if newly_watched_targets.contains(&target) {
                        unwatched.push(idx);
                        continue;
                    }
                    match state.ensure_watched_with_ancestors(&root, &target, expect_exists) {
                        WatchOutcome::AlreadyCovered => {}
                        WatchOutcome::NewlyWatched => {
                            newly_watched_targets.insert(target);
                            unwatched.push(idx);
                        }
                        WatchOutcome::FallbackRequired => {
                            view.requires_full_fallback = true;
                        }
                    }
                }
                (view, unwatched)
            };

            if view.requires_full_fallback {
                self.fallback_count.fetch_add(1, Ordering::Relaxed);
                return self.fallback.get_diff(evaluator, fs);
            }

            self.incremental_diffs.fetch_add(1, Ordering::Relaxed);

            let mut dirty_keys = Vec::new();
            for idx in unwatched_indices {
                let (k, v) = &nodes[idx];
                if is_dirty(k, v.as_ref(), fs) {
                    dirty_keys.push(k.clone());
                }
            }

            if !view.is_empty() {
                for (k, _) in &nodes {
                    match k {
                        SkyKey::FileState(rp) => {
                            let p = rp.as_path();
                            if view.affects_path(&p, false) {
                                dirty_keys.push(k.clone());
                            }
                        }
                        SkyKey::DirectoryListingState(rp) => {
                            let d = rp.as_path();
                            if view.affects_path(&d, true) {
                                dirty_keys.push(k.clone());
                            }
                        }
                        _ => {}
                    }
                }
            }

            ModifiedFileSet::from_keys(dirty_keys)
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod fallback {
    use super::WatchView;
    use crate::diff::{DiffAwareness, ModifiedFileSet, StatDiffAwareness};
    use crate::engine::InMemoryMemoizingEvaluator;
    use std::sync::atomic::{AtomicU64, Ordering};
    use zel_vfs::{FileSystem, PathFragment};

    /// Non-Linux fallback for [`WatchFsDiffAwareness`]: delegates all diff checks cleanly to
    /// [`StatDiffAwareness`].
    pub struct WatchFsDiffAwareness {
        fallback: StatDiffAwareness,
        fallback_count: AtomicU64,
    }

    impl Default for WatchFsDiffAwareness {
        fn default() -> Self {
            Self::new()
        }
    }

    impl WatchFsDiffAwareness {
        pub fn new() -> Self {
            Self::with_fallback(StatDiffAwareness::default())
        }

        pub fn with_fallback(fallback: StatDiffAwareness) -> Self {
            Self {
                fallback,
                fallback_count: AtomicU64::new(0),
            }
        }

        pub fn with_root_boundaries(_roots: &[PathFragment]) -> Self {
            Self::new()
        }

        pub fn with_root_boundaries_and_exclusions(
            roots: &[PathFragment],
            _excluded: &[PathFragment],
        ) -> Self {
            Self::with_root_boundaries(roots)
        }

        pub fn with_roots(_roots: &[PathFragment]) -> Self {
            Self::new()
        }

        pub fn is_directory_watched(&self, _dir: &PathFragment) -> bool {
            false
        }

        pub fn is_native_active(&self) -> bool {
            false
        }

        pub fn watch_directory(&self, _dir: &PathFragment) -> bool {
            false
        }

        pub fn watch_tree(&self, _root: &PathFragment) {}

        pub fn watched_directory_count(&self) -> usize {
            0
        }

        pub fn fallback_count(&self) -> u64 {
            self.fallback_count.load(Ordering::Relaxed)
        }

        pub fn incremental_diff_count(&self) -> u64 {
            0
        }

        pub fn mark_needs_full_fallback(&self) {}

        pub fn get_current_view(&self) -> WatchView {
            WatchView {
                requires_full_fallback: true,
                ..Default::default()
            }
        }

        pub fn sync_watches(&self, _evaluator: &InMemoryMemoizingEvaluator) -> bool {
            false
        }
    }

    impl DiffAwareness for WatchFsDiffAwareness {
        fn name(&self) -> &'static str {
            "watchfs"
        }

        fn get_diff(
            &self,
            evaluator: &InMemoryMemoizingEvaluator,
            fs: &dyn FileSystem,
        ) -> ModifiedFileSet {
            self.fallback_count.fetch_add(1, Ordering::Relaxed);
            self.fallback.get_diff(evaluator, fs)
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub use fallback::WatchFsDiffAwareness;
#[cfg(target_os = "linux")]
pub use linux::WatchFsDiffAwareness;
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub use native::WatchFsDiffAwareness;

#[cfg(all(test, target_os = "linux"))]
pub(crate) use linux::{
    parse_inotify_buffer, RawInotifyEvent, IN_IGNORED, IN_ISDIR, IN_MOVED_FROM, IN_MOVED_TO,
    IN_MOVE_SELF, IN_Q_OVERFLOW, IN_UNMOUNT,
};

#[cfg(test)]
mod view_tests {
    use super::*;

    #[test]
    fn directory_events_and_subtrees_only_affect_their_relevant_nodes() {
        let mut view = WatchView::default();
        view.dirty_directories
            .insert(PathFragment::create("/ws/pkg"));
        view.dirty_subtrees.push(PathFragment::create("/ws/moved"));
        view.modified_paths.insert(PathFragment::create("/ws/file"));

        assert!(view.affects_path(&PathFragment::create("/ws/pkg"), true));
        assert!(!view.affects_path(&PathFragment::create("/ws/pkg"), false));
        assert!(view.affects_path(&PathFragment::create("/ws/moved/child"), false));
        assert!(!view.affects_path(&PathFragment::create("/ws/moved-other"), false));
        assert!(view.affects_path(&PathFragment::create("/ws/file"), false));
        assert!(view.affects_path(&PathFragment::create("/ws/file"), true));
    }
}
