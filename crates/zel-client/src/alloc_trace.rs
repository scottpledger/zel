//! `--features alloc-trace`: logs every large allocation of the process (the daemon included) to
//! stderr, with a call stack, so the sources of large short-lived blocks can be found. Each line is
//! `ALLOC <ms> <alloc|realloc|zeroed> <bytes> :: <frames>`, and `FREE <ms> <bytes>` for frees.
//! The threshold is `$ZEL_ALLOC_TRACE_MIN_MB` (default 4).

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Instant;

pub struct Tracing<A>(pub A);

thread_local! { static BUSY: Cell<bool> = const { Cell::new(false) }; }

fn config() -> &'static (usize, Instant) {
    static C: OnceLock<(usize, Instant)> = OnceLock::new();
    C.get_or_init(|| {
        let mb = std::env::var("ZEL_ALLOC_TRACE_MIN_MB")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(4);
        (mb << 20, Instant::now())
    })
}

fn log_alloc(kind: &str, size: usize) {
    if BUSY.with(|b| b.replace(true)) {
        return;
    }
    let (min, start) = config();
    if size >= *min {
        let bt = std::backtrace::Backtrace::force_capture().to_string();
        let frames: Vec<&str> = bt
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with(|c: char| c.is_ascii_digit()))
            .skip(3)
            .take(9)
            .collect();
        eprintln!(
            "ALLOC {} {kind} {size} :: {}",
            start.elapsed().as_millis(),
            frames.join(" | ")
        );
    }
    BUSY.with(|b| b.set(false));
}

fn log_free(size: usize) {
    if BUSY.with(|b| b.replace(true)) {
        return;
    }
    let (min, start) = config();
    if size >= *min {
        eprintln!("FREE {} {size}", start.elapsed().as_millis());
    }
    BUSY.with(|b| b.set(false));
}

// SAFETY: every call is forwarded unchanged to the wrapped allocator.
unsafe impl<A: GlobalAlloc> GlobalAlloc for Tracing<A> {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        log_alloc("alloc", l.size());
        unsafe { self.0.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        log_alloc("zeroed", l.size());
        unsafe { self.0.alloc_zeroed(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        log_free(l.size());
        unsafe { self.0.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new_size: usize) -> *mut u8 {
        log_alloc("realloc", new_size);
        log_free(l.size());
        unsafe { self.0.realloc(p, l, new_size) }
    }
}
