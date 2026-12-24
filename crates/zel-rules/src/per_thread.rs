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

//! A `Vec` per calling thread behind the usual `lock()` shape, stored in thread-local memory so
//! that using it takes no shared lock (a shared map made every analysis thread contend on every
//! call-stack operation) and dead threads take their stacks with them.
//!
//! `TargetResolver` models "the analysis call stack" (the keys being analyzed, their
//! configurations, the aspect owners) as plain `Vec`s. That is only meaningful for one thread: a
//! shared stack would interleave when two threads analyze at once and produce false cycles and
//! wrong dependency-edge owners. Giving each thread its own `Vec` keeps the single-threaded
//! behavior byte for byte and makes the stacks safe to use from analysis worker threads.

use std::any::Any;
use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::HashMap;
use std::convert::Infallible;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// The calling thread's stacks, by `PerThread` instance id.
    static SLOTS: RefCell<HashMap<usize, Rc<dyn Any>>> = RefCell::new(HashMap::new());
}

/// One thread's `Vec`, plus whether a guard is currently open on it (like `RefCell`).
struct Slot<T> {
    open: Cell<bool>,
    items: UnsafeCell<Vec<T>>,
}

pub(crate) struct PerThread<T> {
    id: usize,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Default for PerThread<T> {
    fn default() -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            _marker: PhantomData,
        }
    }
}

/// Exclusive access to the calling thread's `Vec`. Not `Send`: it must be dropped on the thread
/// that took it.
pub(crate) struct PerThreadGuard<T> {
    slot: Rc<Slot<T>>,
    id: usize,
}

impl<T: 'static> PerThread<T> {
    fn slot(&self) -> Rc<Slot<T>> {
        SLOTS.with(|slots| {
            let mut slots = slots.borrow_mut();
            let any = slots.entry(self.id).or_insert_with(|| {
                Rc::new(Slot::<T> {
                    open: Cell::new(false),
                    items: UnsafeCell::new(Vec::new()),
                })
            });
            any.clone()
                .downcast::<Slot<T>>()
                .unwrap_or_else(|_| unreachable!("PerThread ids are unique per element type"))
        })
    }

    /// The calling thread's `Vec`. The `Result` mirrors `Mutex::lock` so call sites read the same;
    /// it is never an error. Like a `Mutex`, locking it again while a guard is alive on this thread
    /// is a bug (it panics instead of deadlocking).
    pub(crate) fn lock(&self) -> Result<PerThreadGuard<T>, Infallible> {
        let slot = self.slot();
        assert!(
            !slot.open.replace(true),
            "per-thread analysis stack locked twice on one thread"
        );
        Ok(PerThreadGuard { slot, id: self.id })
    }

    /// Empties the calling thread's stack. Other threads' stacks live in their own thread-local
    /// memory and go away with those threads.
    pub(crate) fn clear_all(&self) {
        SLOTS.with(|slots| {
            slots.borrow_mut().remove(&self.id);
        });
    }
}

impl<T> Drop for PerThreadGuard<T> {
    fn drop(&mut self) {
        self.slot.open.set(false);
        // Forget an empty stack so short-lived `PerThread`s do not leave entries behind.
        // SAFETY: the guard is the only access to `items` (`open` was set, and it is `!Send`).
        if unsafe { (*self.slot.items.get()).is_empty() } {
            let id = self.id;
            let _ = SLOTS.try_with(|slots| {
                if let Ok(mut slots) = slots.try_borrow_mut() {
                    slots.remove(&id);
                }
            });
        }
    }
}

impl<T> Deref for PerThreadGuard<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Vec<T> {
        // SAFETY: see `Drop`; this guard has exclusive access to `items` on this thread.
        unsafe { &*self.slot.items.get() }
    }
}

impl<T> DerefMut for PerThreadGuard<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        // SAFETY: as above.
        unsafe { &mut *self.slot.items.get() }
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
    }

    #[test]
    #[should_panic(expected = "locked twice")]
    fn nested_lock_panics_instead_of_deadlocking() {
        let s = PerThread::<u32>::default();
        let _a = s.lock().unwrap();
        let _b = s.lock().unwrap();
    }

    #[test]
    fn instances_do_not_share_stacks() {
        let a = PerThread::<u32>::default();
        let b = PerThread::<u32>::default();
        a.lock().unwrap().push(1);
        assert!(b.lock().unwrap().is_empty());
    }
}
