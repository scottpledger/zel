//! An analysis error produced while the command is cancelled must not be cached as persistent.
//! Own test binary: the cancel flag is process-wide.

use zel_skyframe::analysis_error;

#[test]
fn analysis_errors_are_transient_only_while_cancelled() {
    zel_util::cancel::clear_global_cancel();
    assert!(!analysis_error("boom".into()).transient);

    zel_util::cancel::request_global_cancel();
    let e = analysis_error(zel_util::cancel::INTERRUPTED_MESSAGE.into());
    assert!(e.transient && !e.catastrophic);
    zel_util::cancel::clear_global_cancel();
}
