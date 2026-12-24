//! A server-wide cancel (`Cancel` RPC / preempted command) reaches a persistent worker even when the
//! spawn carries no per-spawn cancel flag. Separate test binary: the global flag is process-wide.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use zel_sandbox::worker::*;
use zel_sandbox::Spawn;
use zel_vfs::PathFragment;

fn digest(b: &[u8]) -> String {
    zel_util::sha256::hex_digest(b)
}

struct Env {
    root: PathBuf,
    exec_root: PathBuf,
}

fn setup(name: &str) -> Env {
    let root = std::env::temp_dir().join(format!("zel-wk-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let exec_root = root.join("execroot/ws");
    std::fs::create_dir_all(exec_root.join("pkg")).unwrap();
    Env {
        root: std::fs::canonicalize(&root).unwrap(),
        exec_root: std::fs::canonicalize(&exec_root).unwrap(),
    }
}

fn worker_spawn(env: &Env, out: &str, text: &str, extra: &[&str], info: &[(&str, &str)]) -> Spawn {
    let tool = "pkg/worker.tool";
    let tool_abs = env.exec_root.join(tool);
    if !tool_abs.exists() {
        std::fs::write(&tool_abs, b"tool-v1").unwrap();
    }
    let params = format!("pkg/{out}.params");
    let mut body = format!("--out={out}\n--text={text}\n");
    for e in extra {
        body.push_str(e);
        body.push('\n');
    }
    std::fs::write(env.exec_root.join(&params), body).unwrap();
    let mut s = Spawn {
        mnemonic: "TestWorker".into(),
        owner_label: "//pkg:x".into(),
        argv: vec![
            env!("CARGO_BIN_EXE_zel-test-worker").to_string(),
            "--persistent_worker_placeholder_removed".to_string(),
            format!("@{params}"),
        ],
        inputs: vec![PathFragment::create(&params)],
        tool_inputs: vec![PathFragment::create(tool)],
        outputs: vec![zel_vfs::typed_paths::ExecPath::from_fragment(
            PathFragment::create(out),
        )],
        ..Default::default()
    };
    // Real tools receive --persistent_worker from the runner; drop the placeholder.
    s.argv.remove(1);
    s.execution_info
        .insert("supports-workers".into(), "1".into());
    for (k, v) in info {
        s.execution_info.insert(k.to_string(), v.to_string());
    }
    s
}

fn runner(env: &Env, opts: WorkerOptions) -> WorkerSpawnRunner {
    let pool = Arc::new(WorkerPool::new(opts, &env.root.join("bazel-workers"), "ws"));
    WorkerSpawnRunner::new(&env.exec_root, pool, BTreeMap::new(), digest)
}

fn wait_until(limit: std::time::Duration, f: impl Fn() -> bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < limit {
        if f() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    f()
}

/// The global flag is process-wide, so the tests in this binary must not overlap.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn global_cancel_interrupts_a_running_worker_request(
    name: &str,
    opts: WorkerOptions,
    info: &[(&str, &str)],
) {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = setup(name);
    let r = runner(&env, opts);
    let spawn = worker_spawn(
        &env,
        "slow.out",
        "slow",
        &["--ready_file=slow.ready", "--sleep_ms=30000"],
        info,
    );
    let ready = env.exec_root.join("slow.ready");
    let canceller = std::thread::spawn(move || {
        assert!(
            wait_until(std::time::Duration::from_secs(10), || ready.exists()),
            "worker never started the request"
        );
        zel_sandbox::process_wrapper::request_global_cancel();
    });
    let started = std::time::Instant::now();
    // No `ExecHooks::cancel`: only the global cancel can stop this request.
    let err = r.exec(&spawn).unwrap_err();
    canceller.join().unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "cancel did not interrupt the 30s request"
    );
    zel_sandbox::process_wrapper::clear_global_cancel();
    r.pool.shutdown();
}

/// Singleplex workers poll for cancellation only on unix (no portable non-blocking pipe read).
#[cfg(unix)]
#[test]
fn global_cancel_interrupts_singleplex_worker() {
    global_cancel_interrupts_a_running_worker_request("gc_single", WorkerOptions::default(), &[]);
}

#[test]
fn global_cancel_interrupts_multiplex_worker() {
    let opts = WorkerOptions {
        multiplex: true,
        ..Default::default()
    };
    global_cancel_interrupts_a_running_worker_request(
        "gc_mux",
        opts,
        &[("supports-multiplex-workers", "1")],
    );
}
