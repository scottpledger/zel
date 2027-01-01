//! Lets a thread of a bounded pool say that it is about to block (on a download, an evaluator
//! lock, another thread's work), so the pool can let another thread run meanwhile. A thread
//! outside such a pool has no hook and the calls do nothing.

use std::cell::{Cell, RefCell};
use std::sync::Arc;

/// Called with `true` when the thread is about to block and `false` when it resumes.
pub type Hook = Arc<dyn Fn(bool) + Send + Sync>;

thread_local! {
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Installs (or removes) this thread's hook.
pub fn set_hook(hook: Option<Hook>) {
    HOOK.with(|h| *h.borrow_mut() = hook);
    DEPTH.with(|d| d.set(0));
}

fn call(blocking: bool) {
    let hook = HOOK.with(|h| h.borrow().clone());
    if let Some(hook) = hook {
        hook(blocking);
    }
}

/// The thread is about to block. Nested calls count once.
pub fn enter() {
    let first = DEPTH.with(|d| {
        d.set(d.get() + 1);
        d.get() == 1
    });
    if first {
        call(true);
    }
}

/// The thread resumes after a matching [`enter`].
pub fn exit() {
    let last = DEPTH.with(|d| {
        d.set(d.get().saturating_sub(1));
        d.get() == 0
    });
    if last {
        call(false);
    }
}

/// Runs `f`, which blocks, as a region the pool knows about.
pub fn scope<R>(f: impl FnOnce() -> R) -> R {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            exit();
        }
    }
    enter();
    let _guard = Guard;
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicIsize, Ordering::SeqCst};

    #[test]
    fn nested_regions_call_the_hook_once() {
        let blocked = Arc::new(AtomicIsize::new(0));
        let b = blocked.clone();
        set_hook(Some(Arc::new(move |blocking| {
            b.fetch_add(if blocking { 1 } else { -1 }, SeqCst);
        })));
        scope(|| {
            assert_eq!(blocked.load(SeqCst), 1);
            scope(|| assert_eq!(blocked.load(SeqCst), 1));
            assert_eq!(blocked.load(SeqCst), 1);
        });
        assert_eq!(blocked.load(SeqCst), 0);
        set_hook(None);
        scope(|| {});
    }
}
