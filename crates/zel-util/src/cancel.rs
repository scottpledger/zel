//! Server-wide command cancellation.
//!
//! A single flag shared by everything a command runs: the `Cancel` RPC, a client interrupt and
//! preemption of a `--preemptible` command by a newer one all set it, and the next command clears
//! it. Spawn runners, persistent workers, package loading, analysis and query evaluation poll it so
//! that a cancelled command releases the command lock promptly instead of running to completion.

use std::sync::atomic::{AtomicBool, Ordering};

static GLOBAL_CANCEL: AtomicBool = AtomicBool::new(false);

/// Message of the error returned by cancellation poll points.
pub const INTERRUPTED_MESSAGE: &str = "command interrupted";

/// Cancels whatever is running: every spawn gets its process group killed, workers stop waiting,
/// and no new spawn starts until [`clear_global_cancel`] (at the start of the next command).
pub fn request_global_cancel() {
    GLOBAL_CANCEL.store(true, Ordering::SeqCst);
}

/// Called when a command acquires the command lock.
pub fn clear_global_cancel() {
    GLOBAL_CANCEL.store(false, Ordering::SeqCst);
}

pub fn global_cancel_requested() -> bool {
    GLOBAL_CANCEL.load(Ordering::SeqCst)
}

/// `Err` with [`INTERRUPTED_MESSAGE`] when the running command has been cancelled; meant for
/// `?` at cheap poll points in long CPU-bound loops.
pub fn check_interrupted() -> Result<(), &'static str> {
    if global_cancel_requested() {
        Err(INTERRUPTED_MESSAGE)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_interrupted_follows_the_global_flag() {
        // Only test in this crate touching the flag.
        clear_global_cancel();
        assert_eq!(check_interrupted(), Ok(()));
        request_global_cancel();
        assert_eq!(check_interrupted(), Err(INTERRUPTED_MESSAGE));
        clear_global_cancel();
        assert_eq!(check_interrupted(), Ok(()));
    }
}
