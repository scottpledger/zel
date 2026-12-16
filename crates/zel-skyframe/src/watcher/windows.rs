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

use super::{windows_events, WatchView};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use zel_vfs::PathFragment;

const FILE_LIST_DIRECTORY: u32 = 1;
const FILE_SHARE_ALL: u32 = 7;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const NOTIFY_FILTER: u32 = 0x0000_001f;
const ERROR_IO_INCOMPLETE: i32 = 996;
const ERROR_IO_PENDING: i32 = 997;
const INVALID_HANDLE_VALUE: usize = usize::MAX;

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: usize,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut c_void,
        creation: u32,
        flags: u32,
        template: usize,
    ) -> usize;
    fn CreateEventW(
        security: *mut c_void,
        manual_reset: i32,
        initial: i32,
        name: *const u16,
    ) -> usize;
    fn ResetEvent(event: usize) -> i32;
    fn ReadDirectoryChangesW(
        directory: usize,
        buffer: *mut c_void,
        length: u32,
        subtree: i32,
        filter: u32,
        bytes_returned: *mut u32,
        overlapped: *mut Overlapped,
        completion: *mut c_void,
    ) -> i32;
    fn GetOverlappedResult(
        directory: usize,
        overlapped: *mut Overlapped,
        bytes: *mut u32,
        wait: i32,
    ) -> i32;
    fn CancelIoEx(handle: usize, overlapped: *mut Overlapped) -> i32;
    fn CloseHandle(handle: usize) -> i32;
}

struct Watch {
    handle: usize,
    overlapped: Box<Overlapped>,
    buffer: Box<[u32; 16384]>,
    pending: bool,
    subtree: bool,
}

impl Watch {
    fn new(root: &PathFragment, subtree: bool) -> Result<Self, String> {
        let name: Vec<u16> = Path::new(root.path_string())
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_ALL,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(format!(
                "open {}: {}",
                root,
                std::io::Error::last_os_error()
            ));
        }
        let event = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        if event == 0 {
            let error = std::io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(format!("create watch event: {error}"));
        }
        let mut watch = Self {
            handle,
            overlapped: Box::new(Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                event,
            }),
            buffer: Box::new([0; 16384]),
            pending: false,
            subtree,
        };
        watch.start()?;
        Ok(watch)
    }

    fn start(&mut self) -> Result<(), String> {
        if unsafe { ResetEvent(self.overlapped.event) } == 0 {
            return Err(format!(
                "reset watch event: {}",
                std::io::Error::last_os_error()
            ));
        }
        let result = unsafe {
            ReadDirectoryChangesW(
                self.handle,
                self.buffer.as_mut_ptr().cast(),
                (self.buffer.len() * std::mem::size_of::<u32>()) as u32,
                i32::from(self.subtree),
                NOTIFY_FILTER,
                std::ptr::null_mut(),
                self.overlapped.as_mut(),
                std::ptr::null_mut(),
            )
        };
        if result == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING) {
                return Err(format!("start directory watch: {error}"));
            }
        }
        self.pending = true;
        Ok(())
    }

    fn drain(
        &mut self,
        root: &PathFragment,
        view: &mut WatchView,
        protected_root: Option<&PathFragment>,
    ) -> Result<(), String> {
        loop {
            let mut bytes = 0;
            if unsafe { GetOverlappedResult(self.handle, self.overlapped.as_mut(), &mut bytes, 0) }
                == 0
            {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_IO_INCOMPLETE) {
                    return Ok(());
                }
                self.pending = false;
                return Err(format!("read directory changes: {error}"));
            }
            self.pending = false;
            if bytes as usize > self.buffer.len() * std::mem::size_of::<u32>() {
                return Err("directory watch returned an oversized buffer".into());
            }
            // The request is complete and the backing u32 allocation is DWORD-aligned.
            let data = unsafe {
                std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), bytes as usize)
            };
            let events = windows_events::parse(data).map_err(|error| error.to_string());
            self.start()?;
            for change in events? {
                let path = root.get_relative_str(&change.name.replace('\\', "/"));
                if let Some(protected_root) = protected_root {
                    if change.action != 3
                        && path.starts_with_ignoring_case(protected_root)
                        && protected_root.starts_with_ignoring_case(&path)
                    {
                        return Err(format!("watch root {protected_root} changed"));
                    }
                    continue;
                }
                if change.action != 3 {
                    if let Some(parent) = path.parent_directory() {
                        view.dirty_directories.insert(parent);
                    }
                    view.dirty_subtrees.push(path.clone());
                }
                // NTFS reports FILE_ACTION_MODIFIED (3) on a directory itself whenever a child's
                // metadata changes (e.g. a write inside `sub` yields a `sub` event). That does not
                // change the directory's listing: adds, removes and renames arrive as other
                // actions and already dirty the parent. Recording it would spuriously invalidate
                // `DirectoryListingState(sub)`. `symlink_metadata` keeps symlinks and junctions to
                // directories, whose own state can change, from being treated as plain directories.
                if change.action == 3
                    && std::fs::symlink_metadata(path.path_string()).is_ok_and(|m| m.is_dir())
                {
                    continue;
                }
                view.modified_paths.insert(path);
            }
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        unsafe {
            if self.pending {
                CancelIoEx(self.handle, self.overlapped.as_mut());
                let mut bytes = 0;
                GetOverlappedResult(self.handle, self.overlapped.as_mut(), &mut bytes, 1);
            }
            CloseHandle(self.overlapped.event);
            CloseHandle(self.handle);
        }
    }
}

struct RootWatch {
    directory: Watch,
    parent: Option<(PathFragment, Watch)>,
}

#[derive(Default)]
struct WatchState {
    watches: BTreeMap<PathFragment, RootWatch>,
}

impl WatchState {
    fn watch(&mut self, root: &PathFragment) -> Result<bool, String> {
        if self.watches.contains_key(root) {
            return Ok(false);
        }

        // A directory handle does not report changes to the watched directory itself.
        let parent = match root.parent_directory().filter(|parent| parent != root) {
            Some(parent) => {
                let watch = Watch::new(&parent, false)?;
                Some((parent, watch))
            }
            None => None,
        };
        let directory = Watch::new(root, true)?;
        self.watches
            .insert(root.clone(), RootWatch { directory, parent });
        Ok(true)
    }

    fn drain(&mut self) -> Result<WatchView, String> {
        let mut view = WatchView::default();
        for (root, watch) in &mut self.watches {
            if let Some((parent, sentinel)) = &mut watch.parent {
                sentinel.drain(parent, &mut view, Some(root))?;
            }
            watch.directory.drain(root, &mut view, None)?;
        }
        Ok(view)
    }
}

enum Command {
    Watch(PathFragment, mpsc::SyncSender<Result<bool, String>>),
    Drain(mpsc::SyncSender<Result<WatchView, String>>),
}

struct Worker {
    commands: mpsc::Sender<Command>,
    thread: JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct Backend {
    worker: Option<Worker>,
    count: usize,
}

impl Backend {
    pub fn watch(&mut self, root: &PathFragment) -> Result<bool, String> {
        if self.worker.is_none() {
            let (commands, receiver) = mpsc::channel();
            // Windows cancels outstanding asynchronous I/O when its initiating thread exits.
            // Keep every watch request, rearm, and cancellation on this backend's owner thread.
            let thread = thread::Builder::new()
                .name("zel-watchfs-windows".into())
                .spawn(move || {
                    let mut state = WatchState::default();
                    while let Ok(command) = receiver.recv() {
                        match command {
                            Command::Watch(root, reply) => {
                                let _ = reply.send(state.watch(&root));
                            }
                            Command::Drain(reply) => {
                                let _ = reply.send(state.drain());
                            }
                        }
                    }
                })
                .map_err(|error| format!("start watch thread: {error}"))?;
            self.worker = Some(Worker { commands, thread });
        }
        let (reply, result) = mpsc::sync_channel(0);
        self.worker
            .as_ref()
            .unwrap()
            .commands
            .send(Command::Watch(root.clone(), reply))
            .map_err(|_| "watch thread stopped".to_string())?;
        let added = result
            .recv()
            .map_err(|_| "watch thread stopped".to_string())??;
        if added {
            self.count += 1;
        }
        Ok(added)
    }

    pub fn drain(&mut self) -> Result<WatchView, String> {
        let Some(worker) = &self.worker else {
            return Ok(WatchView::default());
        };
        let (reply, result) = mpsc::sync_channel(0);
        worker
            .commands
            .send(Command::Drain(reply))
            .map_err(|_| "watch thread stopped".to_string())?;
        result
            .recv()
            .map_err(|_| "watch thread stopped".to_string())?
    }

    pub fn watch_node(&mut self, _path: &PathFragment) -> Result<(), String> {
        Ok(())
    }

    pub fn count(&self) -> usize {
        self.count
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            drop(worker.commands);
            let _ = worker.thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetProcessHandleCount(process: usize, count: *mut u32) -> i32;
        fn GetCurrentProcess() -> usize;
    }

    #[test]
    fn repeated_drop_releases_directory_and_event_handles() {
        let path = std::env::temp_dir().join(format!("zel-watch-drop-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let root = PathFragment::create(path.to_str().unwrap());
        let count = || {
            let mut count = 0;
            assert_ne!(
                unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) },
                0
            );
            count
        };
        let before = count();
        for _ in 0..64 {
            let mut backend = Backend::default();
            backend.watch(&root).unwrap();
            backend.drain().unwrap();
        }
        let after = count();
        assert!(
            after <= before + 16,
            "handle count grew from {before} to {after}"
        );
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn replacing_watch_root_requests_a_rescan() {
        let parent = std::env::temp_dir().join(format!("zel-watch-root-{}", std::process::id()));
        let path = parent.join("root");
        let moved = parent.join("old");
        std::fs::create_dir_all(&path).unwrap();
        let root = PathFragment::create(path.to_str().unwrap());
        let mut backend = Backend::default();
        backend.watch(&root).unwrap();
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(backend.drain().is_err());
        drop(backend);
        std::fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn requests_survive_registering_and_draining_threads_exiting() {
        let path =
            std::env::temp_dir().join(format!("zel-watch-thread-test-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let file = path.join("input.txt");
        std::fs::write(&file, "initial").unwrap();
        let root = PathFragment::create(path.to_str().unwrap());
        let expected = root.get_relative_str("input.txt");
        let root_for_thread = root.clone();
        let mut backend = std::thread::spawn(move || {
            let mut backend = Backend::default();
            backend.watch(&root_for_thread).unwrap();
            backend
        })
        .join()
        .unwrap();

        for content in ["first edit", "second edit"] {
            std::fs::write(&file, content).unwrap();
            // Each drain rearms the request; the caller also exits before the next edit.
            let expected = expected.clone();
            backend = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let view = backend.drain().unwrap();
                    if view.affects_path(&expected, false) {
                        break;
                    }
                    assert!(std::time::Instant::now() < deadline, "edit not reported");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                backend
            })
            .join()
            .unwrap();
        }
        drop(backend);
        std::fs::remove_dir_all(path).unwrap();
    }
}
