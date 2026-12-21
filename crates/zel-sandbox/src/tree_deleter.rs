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
        let mut st = self
            .state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                let mut st = state
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let mut st = self
            .state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.shutdown {
            drop(st);
            return crate::delete_tree(&trash_path);
        }
        st.queue.push_back(trash_path);
        self.spawn_workers(&mut st);
        Ok(())
    }

    /// Blocks until every queued deletion has finished (without refusing further async work).
    pub fn wait_idle(&self) {
        let (lock, cv) = &*self.state;
        let mut st = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.spawn_workers(&mut st);
        loop {
            if st.live == 0 {
                // No worker alive (e.g. thread creation failed): drain the backlog right here.
                match st.queue.pop_front() {
                    Some(p) => {
                        drop(st);
                        if let Err(e) = crate::delete_tree(&p) {
                            eprintln!(
                                "WARNING: Failed to delete tree {} asynchronously: {e}",
                                p.display()
                            );
                        }
                        st = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        continue;
                    }
                    None => return,
                }
            }
            st = cv
                .wait(st)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Blocks until every pending deletion has finished, then refuses further async work.
    pub fn shutdown(&self) {
        {
            let mut st = self
                .state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.shutdown = true;
        }
        self.wait_idle();
    }
}

#[derive(Default)]
struct Registry {
    current: Option<Arc<AsyncTreeDeleter>>,
    /// Deleters replaced by a command with another sandbox base; they keep draining their own
    /// backlog and are waited for at shutdown.
    retired: Vec<Arc<AsyncTreeDeleter>>,
}

static SHARED: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    SHARED
        .get_or_init(|| Mutex::new(Registry::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `SandboxModule.beforeCommand`: the server-wide deleter. Reused while the trash base is the
/// same; otherwise the previous one is left alone to finish its backlog (its deletions cannot
/// overlap the new directories) and a new one is created. Returning to an earlier trash base
/// reuses that base's deleter so two deleters never share a trash directory.
pub fn shared_for(trash_base: &Path) -> Arc<AsyncTreeDeleter> {
    let mut reg = registry();
    if let Some(d) = reg.current.as_ref() {
        if d.trash_base() == trash_base {
            return Arc::clone(d);
        }
    }
    let next = match reg
        .retired
        .iter()
        .position(|d| d.trash_base() == trash_base)
    {
        Some(i) => reg.retired.swap_remove(i),
        None => Arc::new(AsyncTreeDeleter::new(trash_base.to_path_buf())),
    };
    if let Some(old) = reg.current.replace(Arc::clone(&next)) {
        reg.retired.push(old);
    }
    next
}

/// `SandboxModule.afterCommand`: ramps the pool up to `threads` now that the build is over.
pub fn ramp_up_after_command(threads: usize) {
    if threads == 0 {
        return;
    }
    if let Some(d) = registry().current.as_ref() {
        d.set_threads(threads);
    }
}

fn all_deleters() -> Vec<Arc<AsyncTreeDeleter>> {
    let reg = registry();
    reg.current
        .iter()
        .chain(reg.retired.iter())
        .cloned()
        .collect()
}

/// Blocks until every background sandbox deletion has finished (e.g. before the output base is
/// removed by `clean --expunge`).
pub fn wait_idle_shared() {
    for d in all_deleters() {
        d.wait_idle();
    }
}

/// `SandboxModule.commonShutdown`: blocks on pending deletions.
pub fn shutdown_shared() {
    let ds = {
        let mut reg = registry();
        let mut v: Vec<_> = reg.current.take().into_iter().collect();
        v.append(&mut reg.retired);
        v
    };
    for d in ds {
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
    fn shared_registry_reuses_deleter_per_trash_base_and_drains_all() {
        let root = tmp("shared");
        let a = root.join("a").join(MOVED_TRASH_DIR);
        let b = root.join("b").join(MOVED_TRASH_DIR);
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        let da = shared_for(&a);
        let db = shared_for(&b);
        assert!(!Arc::ptr_eq(&da, &db));
        // Returning to an earlier base reuses its deleter (no shared trash numbering).
        assert!(Arc::ptr_eq(&da, &shared_for(&a)));
        let p = root.join("a").join("tree");
        std::fs::create_dir_all(p.join("x")).unwrap();
        da.delete_tree(&p).unwrap();
        wait_idle_shared();
        assert!(std::fs::read_dir(&a).unwrap().next().is_none());
        shutdown_shared();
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
