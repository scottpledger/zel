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

//! A `Vec` per calling thread behind the usual `lock()` shape.
//!
//! `TargetResolver` models "the analysis call stack" (the keys being analyzed, their
//! configurations, the aspect owners) as plain `Vec`s. That is only meaningful for one thread: a
//! shared stack would interleave when two threads analyze at once and produce false cycles and
//! wrong dependency-edge owners. Giving each thread its own `Vec` keeps the single-threaded
//! behavior byte for byte and makes the stacks safe to use from analysis worker threads.

use std::collections::HashMap;
use std::convert::Infallible;
use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;

pub(crate) struct PerThread<T> {
    stacks: Mutex<HashMap<ThreadId, Vec<T>>>,
}

impl<T> Default for PerThread<T> {
    fn default() -> Self {
        Self {
            stacks: Mutex::new(HashMap::new()),
        }
    }
}

/// Exclusive access to the calling thread's `Vec` (and, while held, to the map of all threads).
pub(crate) struct PerThreadGuard<'a, T> {
    all: MutexGuard<'a, HashMap<ThreadId, Vec<T>>>,
    id: ThreadId,
}

impl<T> PerThread<T> {
    /// The calling thread's `Vec`. The `Result` mirrors `Mutex::lock` so call sites read the same;
    /// it is never an error (a poisoned map is still valid).
    pub(crate) fn lock(&self) -> Result<PerThreadGuard<'_, T>, Infallible> {
        let id = std::thread::current().id();
        let mut all = if zel_util::phase_timing::enabled() {
            match self.stacks.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let _wait = zel_util::phase_timing::span("lock:per_thread_stacks");
                    self.stacks.lock().unwrap_or_else(PoisonError::into_inner)
                }
            }
        } else {
            self.stacks.lock().unwrap_or_else(PoisonError::into_inner)
        };
        all.entry(id).or_default();
        Ok(PerThreadGuard { all, id })
    }

    /// Empties the stacks of every thread.
    pub(crate) fn clear_all(&self) {
        self.stacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

impl<T> Drop for PerThreadGuard<'_, T> {
    /// Forgets the thread's entry once its stack is empty, so threads that have exited (command
    /// threads are never reused) do not leave entries behind.
    fn drop(&mut self) {
        if self.all.get(&self.id).is_some_and(Vec::is_empty) {
            self.all.remove(&self.id);
        }
    }
}

impl<T> Deref for PerThreadGuard<'_, T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Vec<T> {
        &self.all[&self.id]
    }
}

impl<T> DerefMut for PerThreadGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        self.all.get_mut(&self.id).expect("entry created by lock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_thread_sees_only_its_own_stack() {
        let s = PerThread::<u32>::default();
        s.lock().unwrap().push(1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                assert!(s.lock().unwrap().is_empty());
                s.lock().unwrap().push(2);
                assert_eq!(*s.lock().unwrap(), vec![2]);
            });
        });
        assert_eq!(*s.lock().unwrap(), vec![1]);
        s.clear_all();
        assert!(s.lock().unwrap().is_empty());
        // Empty stacks leave no per-thread entry behind.
        assert!(s.stacks.lock().unwrap().is_empty());
    }
}
