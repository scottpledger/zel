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

//! `AsynchronousTreeDeleter`: deletes sandbox trees in the background by first renaming them
//! into `<sandbox_base>/_moved_trash_dir/<n>` (`--experimental_sandbox_async_tree_delete_idle_threads`).

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// `AsynchronousTreeDeleter.MOVED_TRASH_DIR`.
pub const MOVED_TRASH_DIR: &str = "_moved_trash_dir";

#[derive(Default)]
struct State {
    queue: VecDeque<PathBuf>,
    /// Maximum number of concurrent deletion threads (`setThreads`).
    max_threads: usize,
    /// Number of live deletion threads.
    live: usize,
    shutdown: bool,
}

/// Executes file system tree deletions asynchronously. Starts with one thread; the number can be
/// raised with [`Self::set_threads`] once the build is done so the backlog drains quickly.
pub struct AsyncTreeDeleter {
    trash_base: PathBuf,
    trash_count: AtomicU64,
    trash_base_created: Mutex<bool>,
    state: Arc<(Mutex<State>, Condvar)>,
}

impl AsyncTreeDeleter {
    /// Constructs a deleter backed by (at most) one thread.
    pub fn new(trash_base: PathBuf) -> Self {
        Self {
            trash_base,
            trash_count: AtomicU64::new(0),
            trash_base_created: Mutex::new(false),
            state: Arc::new((
                Mutex::new(State {
                    max_threads: 1,
                    ..Default::default()
                }),
                Condvar::new(),
            )),
        }
    }

    pub fn trash_base(&self) -> &Path {
        &self.trash_base
    }

    /// Resizes the pool: more threads start immediately if work is queued; surplus threads exit
    /// as they become idle.
    pub fn set_threads(&self, threads: usize) {
        assert!(
            threads > 0,
            "Use synchronous deletion if no async behavior is desired"
        );
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        st.max_threads = threads;
        self.spawn_workers(&mut st);
    }

    fn spawn_workers(&self, st: &mut State) {
        while st.live < st.max_threads && st.live < st.queue.len() {
            st.live += 1;
            let state = Arc::clone(&self.state);
            let spawned = std::thread::Builder::new()
                .name("tree-deleter".into())
                .spawn(move || Self::worker(state));
            if spawned.is_err() {
                st.live -= 1;
                break;
            }
        }
    }

    fn worker(state: Arc<(Mutex<State>, Condvar)>) {
        loop {
            let path = {
                let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
                match st.queue.pop_front() {
                    Some(p) if st.live <= st.max_threads => Some(p),
                    Some(p) => {
                        // Pool shrank below the live count: hand the item back and exit.
                        st.queue.push_front(p);
                        None
                    }
                    None => None,
                }
                .or_else(|| {
                    st.live -= 1;
                    state.1.notify_all();
                    None
                })
            };
            let Some(path) = path else { return };
            if let Err(e) = crate::delete_tree(&path) {
                eprintln!(
                    "WARNING: Failed to delete tree {} asynchronously: {e}",
                    path.display()
                );
            }
        }
    }

    /// `deleteTree`: renames `path` into the trash directory and deletes it in the background,
    /// falling back to synchronous deletion when the rename fails (e.g. overlay filesystems) or
    /// the deleter was already shut down.
    pub fn delete_tree(&self, path: &Path) -> io::Result<()> {
        {
            let mut created = self
                .trash_base_created
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !*created {
                match std::fs::create_dir(&self.trash_base) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                *created = true;
            }
        }
        if std::fs::symlink_metadata(path).is_err() {
            return Ok(());
        }
        let trash_path = self
            .trash_base
            .join(self.trash_count.fetch_add(1, Ordering::SeqCst).to_string());
        if let Err(e) = std::fs::rename(path, &trash_path) {
            eprintln!(
                "WARNING: Failed to rename {} -> {} for asynchronous removal. Removing synchronously: {e}",
                path.display(),
                trash_path.display()
            );
            return crate::delete_tree(path);
        }
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        if st.shutdown {
            drop(st);
            return crate::delete_tree(&trash_path);
        }
        st.queue.push_back(trash_path);
        self.spawn_workers(&mut st);
        Ok(())
    }

    /// Blocks until every pending deletion has finished, then refuses further async work.
    pub fn shutdown(&self) {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.shutdown = true;
        // Make sure the backlog drains even if no worker is currently alive.
        st.max_threads = st.max_threads.max(1);
        self.spawn_workers(&mut st);
        while st.live > 0 || !st.queue.is_empty() {
            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

static SHARED: OnceLock<Mutex<Option<Arc<AsyncTreeDeleter>>>> = OnceLock::new();

fn shared_slot() -> &'static Mutex<Option<Arc<AsyncTreeDeleter>>> {
    SHARED.get_or_init(|| Mutex::new(None))
}

/// `SandboxModule.beforeCommand`: the server-wide deleter. Reused while the trash base is the
/// same; otherwise the previous one is left alone to finish its backlog (its deletions cannot
/// overlap the new directories) and a new one is created.
pub fn shared_for(trash_base: &Path) -> Arc<AsyncTreeDeleter> {
    let mut slot = shared_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(d) = slot.as_ref() {
        if d.trash_base() == trash_base {
            return Arc::clone(d);
        }
        let old = Arc::clone(d);
        std::thread::spawn(move || old.shutdown());
    }
    let d = Arc::new(AsyncTreeDeleter::new(trash_base.to_path_buf()));
    *slot = Some(Arc::clone(&d));
    d
}

/// `SandboxModule.afterCommand`: ramps the pool up to `threads` now that the build is over.
pub fn ramp_up_after_command(threads: usize) {
    if threads == 0 {
        return;
    }
    if let Some(d) = shared_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        d.set_threads(threads);
    }
}

/// `SandboxModule.commonShutdown`: blocks on pending deletions.
pub fn shutdown_shared() {
    let d = shared_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(d) = d {
        d.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zel-td-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn moves_into_trash_and_drains_on_shutdown() {
        let root = tmp("drain");
        let trash = root.join(MOVED_TRASH_DIR);
        let d = AsyncTreeDeleter::new(trash.clone());
        for i in 0..5 {
            let p = root.join(format!("t{i}"));
            std::fs::create_dir_all(p.join("a/b")).unwrap();
            std::fs::write(p.join("a/b/f"), b"x").unwrap();
            d.delete_tree(&p).unwrap();
            assert!(!p.exists());
        }
        d.set_threads(3);
        d.shutdown();
        assert!(std::fs::read_dir(&trash).unwrap().next().is_none());
        // After shutdown deletion falls back to synchronous.
        let p = root.join("late");
        std::fs::create_dir_all(&p).unwrap();
        d.delete_tree(&p).unwrap();
        assert!(!p.exists());
        assert!(std::fs::read_dir(&trash).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_path_is_a_no_op() {
        let root = tmp("missing");
        let d = AsyncTreeDeleter::new(root.join(MOVED_TRASH_DIR));
        d.delete_tree(&root.join("nope")).unwrap();
        d.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }
}
