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

use super::WatchView;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_char, c_void, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use zel_vfs::PathFragment;

const EVFILT_VNODE: i16 = -4;
const EV_ADD: u16 = 0x0001;
const EV_CLEAR: u16 = 0x0020;
const EV_ERROR: u16 = 0x4000;
const NOTE_DELETE: u32 = 0x0001;
const NOTE_WRITE: u32 = 0x0002;
const NOTE_EXTEND: u32 = 0x0004;
const NOTE_ATTRIB: u32 = 0x0008;
const NOTE_LINK: u32 = 0x0010;
const NOTE_RENAME: u32 = 0x0020;
const NOTE_REVOKE: u32 = 0x0040;
const O_EVTONLY: i32 = 0x8000;
const O_SYMLINK: i32 = 0x0020_0000;
const O_CLOEXEC: i32 = 0x0100_0000;

#[repr(C)]
#[derive(Clone, Copy)]
struct Event {
    ident: usize,
    filter: i16,
    flags: u16,
    fflags: u32,
    data: isize,
    udata: *mut c_void,
}

#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

extern "C" {
    fn kqueue() -> i32;
    fn kevent(
        fd: i32,
        changes: *const Event,
        change_count: i32,
        events: *mut Event,
        event_count: i32,
        timeout: *const Timespec,
    ) -> i32;
    fn open(path: *const c_char, flags: i32, ...) -> i32;
    fn close(fd: i32) -> i32;
    fn fcntl(fd: i32, command: i32, ...) -> i32;
}

struct Entry {
    path: PathFragment,
    directory: bool,
    children: BTreeSet<PathFragment>,
}

fn directory_children(path: &PathFragment) -> Result<BTreeSet<PathFragment>, String> {
    match std::fs::read_dir(path.path_string()) {
        Ok(entries) => entries
            .map(|entry| {
                let entry = entry.map_err(|error| format!("read {path}: {error}"))?;
                let name = entry.file_name();
                let name = name
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 directory entry in {path}"))?;
                Ok(path.get_relative_str(name))
            })
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(format!("read {path}: {error}")),
    }
}

pub(super) struct Queue {
    fd: i32,
    by_fd: BTreeMap<i32, Entry>,
    by_path: BTreeMap<PathFragment, i32>,
}

impl Queue {
    pub fn new() -> Result<Self, String> {
        let fd = unsafe { kqueue() };
        if fd < 0 {
            return Err(format!(
                "create kqueue: {}",
                std::io::Error::last_os_error()
            ));
        }
        if unsafe { fcntl(fd, 2, 1) } < 0 {
            let error = std::io::Error::last_os_error();
            unsafe { close(fd) };
            return Err(format!("set close-on-exec on kqueue: {error}"));
        }
        Ok(Self {
            fd,
            by_fd: BTreeMap::new(),
            by_path: BTreeMap::new(),
        })
    }

    pub fn watch(&mut self, path: &PathFragment) -> Result<(), String> {
        if self.by_path.contains_key(path) {
            return Ok(());
        }
        let metadata = match std::fs::symlink_metadata(path.path_string()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("inspect {path}: {error}")),
        };
        // The link itself is always watched so repointing it is noticed. A link to a directory
        // is also watched through its target so edits inside it surface synchronously.
        let symlink = metadata.file_type().is_symlink();
        self.register(path, symlink, metadata.is_dir())?;
        if symlink
            && std::fs::metadata(path.path_string())
                .map(|target| target.is_dir())
                .unwrap_or(false)
        {
            self.register(path, false, true)?;
        }
        Ok(())
    }

    fn register(
        &mut self,
        path: &PathFragment,
        no_follow: bool,
        is_dir: bool,
    ) -> Result<(), String> {
        let children = if is_dir {
            directory_children(path)?
        } else {
            BTreeSet::new()
        };
        let name = CString::new(Path::new(path.path_string()).as_os_str().as_bytes())
            .map_err(|error| error.to_string())?;
        let flags = O_EVTONLY | O_CLOEXEC | if no_follow { O_SYMLINK } else { 0 };
        let fd = unsafe { open(name.as_ptr(), flags) };
        if fd < 0 {
            return Err(format!(
                "open {path} for kqueue: {}",
                std::io::Error::last_os_error()
            ));
        }
        let change = Event {
            ident: fd as usize,
            filter: EVFILT_VNODE,
            flags: EV_ADD | EV_CLEAR,
            fflags: NOTE_DELETE
                | NOTE_WRITE
                | NOTE_EXTEND
                | NOTE_ATTRIB
                | NOTE_LINK
                | NOTE_RENAME
                | NOTE_REVOKE,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        if unsafe {
            kevent(
                self.fd,
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        } < 0
        {
            let error = std::io::Error::last_os_error();
            unsafe { close(fd) };
            return Err(format!("register {path} with kqueue: {error}"));
        }
        self.by_fd.insert(
            fd,
            Entry {
                path: path.clone(),
                directory: is_dir,
                children,
            },
        );
        self.by_path.entry(path.clone()).or_insert(fd);
        Ok(())
    }

    pub fn drain(&mut self, view: &mut WatchView) -> Result<(), String> {
        let blank = Event {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let mut events = [blank; 128];
        let timeout = Timespec { sec: 0, nsec: 0 };
        let mut replaced = Vec::new();
        loop {
            let count = unsafe {
                kevent(
                    self.fd,
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as i32,
                    &timeout,
                )
            };
            if count < 0 {
                return Err(format!("drain kqueue: {}", std::io::Error::last_os_error()));
            }
            if count == 0 {
                break;
            }
            for event in &events[..count as usize] {
                if event.flags & EV_ERROR != 0 {
                    return Err(format!("kqueue watch error: {}", event.data));
                }
                let fd = event.ident as i32;
                let Some(entry) = self.by_fd.get_mut(&fd) else {
                    return Err("unknown kqueue watch".into());
                };
                view.modified_paths.insert(entry.path.clone());
                if entry.directory {
                    view.dirty_directories.insert(entry.path.clone());
                    if event.fflags & NOTE_WRITE != 0 {
                        let children = directory_children(&entry.path)?;
                        // A parent write identifies changed entries, not every cached descendant.
                        // New entries cover missing descendants created before vnode watches exist.
                        view.reconcile_subtrees
                            .extend(entry.children.symmetric_difference(&children).cloned());
                        entry.children = children;
                    }
                    if event.fflags & (NOTE_DELETE | NOTE_RENAME | NOTE_REVOKE) != 0 {
                        view.dirty_subtrees.push(entry.path.clone());
                    }
                } else if event.fflags & (NOTE_DELETE | NOTE_RENAME | NOTE_REVOKE) != 0 {
                    view.dirty_subtrees.push(entry.path.clone());
                }
                if event.fflags & (NOTE_DELETE | NOTE_RENAME | NOTE_REVOKE) != 0 {
                    replaced.push(entry.path.clone());
                }
            }
        }
        let stale: Vec<_> = self
            .by_fd
            .iter()
            .filter_map(|(fd, entry)| {
                replaced
                    .iter()
                    .any(|path| entry.path.starts_with(path))
                    .then_some((*fd, entry.path.clone()))
            })
            .collect();
        for (fd, path) in &stale {
            self.by_fd.remove(fd);
            self.by_path.remove(path);
            unsafe { close(*fd) };
        }
        for (_, path) in stale {
            self.watch(&path)?;
        }
        Ok(())
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        for fd in self.by_fd.keys() {
            unsafe { close(*fd) };
        }

        unsafe { close(self.fd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlinked_directories_report_edits_inside_the_target() {
        let dir = std::env::temp_dir().join(format!("zel-kqueue-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let link = PathFragment::create(dir.join("link").to_str().unwrap());
        let mut queue = Queue::new().unwrap();
        queue.watch(&link).unwrap();

        std::fs::write(dir.join("real/input"), "new").unwrap();
        let mut view = WatchView::default();
        queue.drain(&mut view).unwrap();
        assert_eq!(
            view.reconcile_subtrees,
            vec![link.get_relative_str("input")]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn directory_writes_reconcile_changed_children_including_missing_descendants() {
        let dir = std::env::temp_dir().join(format!("zel-kqueue-children-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("unchanged/deep")).unwrap();
        std::fs::write(dir.join("unchanged/deep/input"), "unchanged").unwrap();
        let root = PathFragment::create(dir.to_str().unwrap());
        let mut queue = Queue::new().unwrap();
        queue.watch(&root).unwrap();
        let missing = root.get_relative_str("new/nested/input");
        queue.watch(&missing).unwrap();

        std::fs::write(dir.join("unrelated"), "new").unwrap();
        let mut view = WatchView::default();
        queue.drain(&mut view).unwrap();
        assert_eq!(
            view.reconcile_subtrees,
            vec![root.get_relative_str("unrelated")]
        );
        assert!(!view
            .reconcile_subtrees
            .iter()
            .any(|p| missing.starts_with(p)));

        std::fs::create_dir_all(dir.join("new/nested")).unwrap();
        std::fs::write(dir.join("new/nested/input"), "created").unwrap();
        let mut view = WatchView::default();
        queue.drain(&mut view).unwrap();
        assert_eq!(view.reconcile_subtrees, vec![root.get_relative_str("new")]);
        assert!(view
            .reconcile_subtrees
            .iter()
            .any(|p| missing.starts_with(p)));

        std::fs::rename(dir.join("new"), dir.join("renamed")).unwrap();
        let mut view = WatchView::default();
        queue.drain(&mut view).unwrap();
        assert_eq!(
            view.reconcile_subtrees,
            vec![
                root.get_relative_str("new"),
                root.get_relative_str("renamed")
            ]
        );
        std::fs::remove_dir_all(dir.join("renamed")).unwrap();
        let mut view = WatchView::default();
        queue.drain(&mut view).unwrap();
        assert_eq!(
            view.reconcile_subtrees,
            vec![root.get_relative_str("renamed")]
        );
        drop(queue);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn drop_closes_vnode_descriptor() {
        const F_GETPATH: i32 = 50;
        const F_GETFD: i32 = 1;
        let path = std::env::temp_dir().join(format!("zel-kqueue-drop-{}", std::process::id()));
        std::fs::write(&path, "x").unwrap();
        let fragment = PathFragment::create(path.to_str().unwrap());
        let fd = {
            let mut queue = Queue::new().unwrap();
            queue.watch(&fragment).unwrap();
            let fd = queue.by_path[&fragment];
            assert_ne!(unsafe { fcntl(fd, F_GETFD) } & 1, 0);
            assert_ne!(unsafe { fcntl(queue.fd, F_GETFD) } & 1, 0);
            fd
        };
        let mut buffer = [0u8; 1024];
        let result = unsafe { fcntl(fd, F_GETPATH, buffer.as_mut_ptr()) };
        if result == 0 {
            let actual = unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr().cast()) };
            assert_ne!(
                actual.to_string_lossy(),
                std::fs::canonicalize(&path).unwrap().to_string_lossy()
            );
        }
        std::fs::remove_file(path).unwrap();
    }
}
