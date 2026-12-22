//! `print()` output of rule and aspect implementations.
//!
//! Bazel reports it as `DEBUG: <file>:<line>:<col>: <msg>` events while the target is analyzed
//! (`StarlarkThread.setPrintHandler` → `Event.debug` in `StarlarkRuleConfiguredTargetUtil` and
//! `StarlarkAspect`). The analysis phase has no event handler of its own, so the lines are
//! buffered here and flushed to the client by the server after each analyzed root.

use std::sync::{Arc, Mutex};

use zel_starlark::{EvalContext, Location};

static DEBUG_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Formats a `print()` call the way the client shows it.
pub fn format_debug_line(loc: &Location, msg: &str) -> String {
    format!("DEBUG: {}:{}:{}: {msg}", loc.file, loc.line, loc.column)
}

/// Routes `print()` calls of `ctx` into the buffer.
pub fn install_print_handler(ctx: &mut EvalContext) {
    ctx.print_handler = Some(Arc::new(|loc, msg| {
        DEBUG_LINES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format_debug_line(loc, msg));
    }));
}

/// Drains the buffered lines, oldest first.
pub fn take_debug_lines() -> Vec<String> {
    std::mem::take(
        &mut *DEBUG_LINES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}
