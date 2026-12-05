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
use std::collections::BTreeMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::Mutex;
use zel_vfs::PathFragment;

const MUST_RESCAN: u32 =
    0x0000_0001 | 0x0000_0002 | 0x0000_0004 | 0x0000_0008 | 0x0000_0020 | 0x0000_0040 | 0x0000_0080;
const ENTRY_CHANGED: u32 = 0x0000_0100 | 0x0000_0200 | 0x0000_0800;
const ITEM_IS_DIR: u32 = 0x0002_0000;

#[repr(C)]
struct Context {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

type Callback =
    unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_void, *const u32, *const u64);

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        string: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFArrayCreate(
        allocator: *const c_void,
        values: *const *const c_void,
        count: isize,
        callbacks: *const c_void,
    ) -> *const c_void;
    fn CFRelease(value: *const c_void);
}

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn FSEventStreamCreate(
        allocator: *const c_void,
        callback: Callback,
        context: *mut Context,
        paths: *const c_void,
        since: u64,
        latency: f64,
        flags: u32,
    ) -> *mut c_void;
    fn FSEventStreamSetDispatchQueue(stream: *mut c_void, queue: *mut c_void);
    fn FSEventStreamStart(stream: *mut c_void) -> u8;
    fn FSEventStreamFlushSync(stream: *mut c_void);
    fn FSEventStreamStop(stream: *mut c_void);
    fn FSEventStreamInvalidate(stream: *mut c_void);
    fn FSEventStreamRelease(stream: *mut c_void);
}

extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_sync_f(
        queue: *mut c_void,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
    fn dispatch_release(object: *mut c_void);
}

#[derive(Default)]
struct Events {
    paths: Vec<(String, u32)>,
    incomplete: bool,
}

unsafe extern "C" fn callback(
    _stream: *mut c_void,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const u32,
    _ids: *const u64,
) {
    let state = &*(info as *const Mutex<Events>);
    let mut state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let paths = paths as *const *const c_char;
    for index in 0..count {
        let flag = *flags.add(index);
        if flag & MUST_RESCAN != 0 {
            state.incomplete = true;
        }
        let path = *paths.add(index);
        if path.is_null() {
            state.incomplete = true;
        } else if let Ok(path) = CStr::from_ptr(path).to_str() {
            state.paths.push((path.to_owned(), flag));
        } else {
            state.incomplete = true;
        }
    }
}

unsafe extern "C" fn barrier(_context: *mut c_void) {}

struct Watch {
    stream: *mut c_void,
    queue: *mut c_void,
    events: Box<Mutex<Events>>,
    physical_root: PathFragment,
}

// The stream is exclusively managed through the outer watcher mutex; callbacks only use `events`.
unsafe impl Send for Watch {}

impl Watch {
    fn new(root: &PathFragment) -> Result<Self, String> {
        let physical = std::fs::canonicalize(root.path_string())
            .map_err(|error| format!("resolve watch root {root}: {error}"))?;
        let physical = physical
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 watch root {root}"))?;
        let path = CString::new(physical).map_err(|error| error.to_string())?;
        let mut events = Box::new(Mutex::new(Events::default()));
        let mut context = Context {
            version: 0,
            info: (&mut *events as *mut Mutex<Events>).cast(),
            retain: std::ptr::null(),
            release: std::ptr::null(),
            copy_description: std::ptr::null(),
        };
        let string =
            unsafe { CFStringCreateWithCString(std::ptr::null(), path.as_ptr(), 0x0800_0100) };
        if string.is_null() {
            return Err("cannot create FSEvents root string".into());
        }
        let array = unsafe { CFArrayCreate(std::ptr::null(), &string, 1, std::ptr::null()) };
        if array.is_null() {
            unsafe { CFRelease(string) };
            return Err("cannot create FSEvents root array".into());
        }
        let stream = unsafe {
            FSEventStreamCreate(
                std::ptr::null(),
                callback,
                &mut context,
                array,
                u64::MAX,
                0.01,
                0x16,
            )
        };
        unsafe {
            CFRelease(array);
            CFRelease(string);
        }
        if stream.is_null() {
            return Err("cannot create FSEvents stream".into());
        }
        let queue = unsafe { dispatch_queue_create(c"zel.watchfs".as_ptr(), std::ptr::null()) };
        if queue.is_null() {
            unsafe { FSEventStreamRelease(stream) };
            return Err("cannot create FSEvents dispatch queue".into());
        }
        unsafe { FSEventStreamSetDispatchQueue(stream, queue) };
        if unsafe { FSEventStreamStart(stream) } == 0 {
            unsafe {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                dispatch_release(queue);
            }
            return Err(format!("cannot start FSEvents stream for {root}"));
        }
        Ok(Self {
            stream,
            queue,
            events,
            physical_root: PathFragment::create(physical),
        })
    }

    fn drain(&mut self, root: &PathFragment, view: &mut WatchView) -> Result<(), String> {
        unsafe { FSEventStreamFlushSync(self.stream) };
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if std::mem::take(&mut events.incomplete) {
            events.paths.clear();
            return Err("FSEvents reported dropped events or a changed root".into());
        }
        for (physical, flags) in events.paths.drain(..) {
            let physical = PathFragment::create(&physical);
            let Ok(relative) = physical.relative_to(&self.physical_root) else {
                return Err("FSEvents reported a path outside its root".into());
            };
            let path = root.get_relative(&relative);
            if flags & ENTRY_CHANGED != 0 {
                if let Some(parent) = path.parent_directory() {
                    view.reconcile_paths.insert(parent);
                }
            }
            if flags & 0x800 != 0 || flags & ITEM_IS_DIR != 0 && flags & ENTRY_CHANGED != 0 {
                view.reconcile_subtrees.push(path.clone());
            }
            view.reconcile_paths.insert(path);
        }
        Ok(())
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            dispatch_sync_f(self.queue, std::ptr::null_mut(), barrier);
            FSEventStreamRelease(self.stream);
            dispatch_release(self.queue);
        }
    }
}

#[derive(Default)]
pub(super) struct Backend {
    watches: BTreeMap<PathFragment, Watch>,
    queue: Option<super::kqueue::Queue>,
}

impl Backend {
    pub fn watch(&mut self, root: &PathFragment) -> Result<bool, String> {
        if self.watches.contains_key(root) {
            return Ok(false);
        }
        self.watches.insert(root.clone(), Watch::new(root)?);
        Ok(true)
    }

    pub fn drain(&mut self) -> Result<WatchView, String> {
        let mut view = WatchView::default();
        // FSEvents delivery can lag a completed write even after FlushSync. Vnode watches
        // are installed before graph reads and surface completed changes without that delay.
        if let Some(queue) = &mut self.queue {
            queue.drain(&mut view)?;
        }
        for (root, watch) in &mut self.watches {
            watch.drain(root, &mut view)?;
        }
        Ok(view)
    }

    pub fn watch_node(&mut self, path: &PathFragment) -> Result<(), String> {
        if self.queue.is_none() {
            self.queue = Some(super::kqueue::Queue::new()?);
        }
        self.queue.as_mut().unwrap().watch(path)
    }

    pub fn count(&self) -> usize {
        self.watches.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_flag_marks_stream_incomplete() {
        let mut events = Box::new(Mutex::new(Events::default()));
        let path = CString::new("/workspace/file").unwrap();
        let mut paths = [path.as_ptr()];
        let flags = [1u32];
        unsafe {
            callback(
                std::ptr::null_mut(),
                (&mut *events as *mut Mutex<Events>).cast(),
                1,
                paths.as_mut_ptr().cast(),
                flags.as_ptr(),
                std::ptr::null(),
            );
        }
        assert!(events.lock().unwrap().incomplete);
    }

    #[test]
    fn native_streams_detect_edits_and_stop_on_drop() {
        let dir = std::env::temp_dir().join(format!("zel-fsevents-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("input");
        std::fs::write(&path, "a").unwrap();
        let root = PathFragment::create(dir.to_str().unwrap());
        let file = PathFragment::create(path.to_str().unwrap());
        for i in 0..8 {
            let mut backend = Backend::default();
            backend.watch(&root).unwrap();
            backend.watch_node(&file).unwrap();
            std::fs::write(&path, format!("{i}")).unwrap();
            let view = backend.drain().unwrap();
            assert!(view.modified_paths.contains(&file));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
