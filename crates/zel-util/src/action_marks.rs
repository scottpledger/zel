//! Low-overhead per-action timestamps for finding where an action's time goes.
//!
//! Off unless `ZEL_ACTION_MARKS=<file>` is set. Each worker thread keeps a few `Instant` readings
//! for the action it runs and writes one line when the action ends, so unlike
//! [`crate::phase_timing`] there is no shared lock on the hot path.
//!
//! A line is `label\tname=seconds ...` (seconds since the first mark of the process).

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Instant;

struct Sink {
    file: Mutex<std::fs::File>,
    ready: Mutex<HashMap<String, f64>>,
}

static SINK: LazyLock<Option<Sink>> = LazyLock::new(|| {
    let path = std::env::var_os("ZEL_ACTION_MARKS")?;
    let file = std::fs::File::create(path).ok()?;
    Some(Sink {
        file: Mutex::new(file),
        ready: Mutex::new(HashMap::new()),
    })
});

static START: OnceLock<Instant> = OnceLock::new();

thread_local! {
    static CURRENT: RefCell<Option<(String, Vec<(&'static str, f64)>)>> = const { RefCell::new(None) };
}

/// Whether marks are being recorded.
pub fn enabled() -> bool {
    SINK.is_some()
}

fn now() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// An action became ready to run (all its inputs are produced).
pub fn ready(label: &str) {
    let Some(s) = SINK.as_ref() else { return };
    let t = now();
    if let Ok(mut m) = s.ready.lock() {
        m.entry(label.to_string()).or_insert(t);
    }
}

/// This thread starts running the action with `label`.
pub fn begin(label: String) {
    if SINK.is_none() {
        return;
    }
    let t = now();
    CURRENT.with(|c| *c.borrow_mut() = Some((label, vec![("start", t)])));
}

/// Records a named point in the action this thread is running.
pub fn mark(name: &'static str) {
    if SINK.is_none() {
        return;
    }
    let t = now();
    CURRENT.with(|c| {
        if let Some((_, v)) = c.borrow_mut().as_mut() {
            v.push((name, t));
        }
    });
}

/// The action ended: writes its line.
pub fn finish() {
    let Some(s) = SINK.as_ref() else { return };
    let t = now();
    let Some((label, mut marks)) = CURRENT.with(|c| c.borrow_mut().take()) else {
        return;
    };
    marks.push(("end", t));
    let ready = s.ready.lock().ok().and_then(|m| m.get(&label).copied());
    let mut line = label;
    if let Some(r) = ready {
        line.push_str(&format!("\tready={r:.4}"));
    }
    for (n, v) in marks {
        line.push_str(&format!("\t{n}={v:.4}"));
    }
    line.push('\n');
    if let Ok(mut f) = s.file.lock() {
        let _ = f.write_all(line.as_bytes());
    }
}
