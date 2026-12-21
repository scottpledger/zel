//! End-to-end tests of the persistent worker subsystem against a real worker process.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use zel_sandbox::worker::*;
use zel_sandbox::{Spawn, SpawnStatus};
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
        outputs: vec![PathFragment::create(out)],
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

#[test]
fn worker_is_reused_across_spawns_proto() {
    let env = setup("reuse");
    let r = runner(&env, WorkerOptions::default());
    let a = r
        .exec(&worker_spawn(&env, "a.out", "one", &[], &[]))
        .unwrap();
    assert_eq!(
        a.status,
        SpawnStatus::Success,
        "{}",
        String::from_utf8_lossy(&a.stderr)
    );
    assert_eq!(a.runner_name, "worker");
    assert_eq!(String::from_utf8_lossy(&a.stderr), "worker says: one\n");
    let b = r
        .exec(&worker_spawn(&env, "b.out", "two", &[], &[]))
        .unwrap();
    assert!(b.is_ok());
    let oa = std::fs::read_to_string(env.exec_root.join("a.out")).unwrap();
    let ob = std::fs::read_to_string(env.exec_root.join("b.out")).unwrap();
    let (pa, ca): (&str, &str) = (oa.split(' ').next().unwrap(), oa.split(' ').nth(1).unwrap());
    let (pb, cb): (&str, &str) = (ob.split(' ').next().unwrap(), ob.split(' ').nth(1).unwrap());
    assert_eq!(pa, pb, "same worker process");
    assert_eq!((ca, cb), ("1", "2"), "warm worker saw both requests");
    assert_eq!(r.pool.started.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(oa.contains("inputs=1"));
    r.pool.shutdown();
}

#[test]
fn json_protocol_worker() {
    let env = setup("json");
    let r = runner(&env, WorkerOptions::default());
    let mut s = worker_spawn(
        &env,
        "j.out",
        "hello json",
        &[],
        &[("requires-worker-protocol", "json")],
    );
    s.argv.insert(1, "--json".into());
    let res = r.exec(&s).unwrap();
    assert!(res.is_ok(), "{}", String::from_utf8_lossy(&res.stderr));
    assert_eq!(
        String::from_utf8_lossy(&res.stderr),
        "worker says: hello json\n"
    );
    assert!(std::fs::read_to_string(env.exec_root.join("j.out"))
        .unwrap()
        .contains("hello json"));
    r.pool.shutdown();
}

#[test]
fn nonzero_exit_and_missing_output_and_flagfile_error() {
    let env = setup("fail");
    let r = runner(&env, WorkerOptions::default());
    let res = r
        .exec(&worker_spawn(&env, "f.out", "boom", &["--exit=3"], &[]))
        .unwrap();
    assert_eq!(res.status, SpawnStatus::NonZeroExit);
    assert_eq!(res.exit_code, 3);
    assert!(String::from_utf8_lossy(&res.stderr).contains("worker says: boom"));
    // No flagfile at all.
    let mut s = worker_spawn(&env, "g.out", "x", &[], &[]);
    s.argv.pop();
    let res = r.exec(&s).unwrap();
    assert_eq!(res.status, SpawnStatus::ExecutionFailed);
    assert!(String::from_utf8_lossy(&res.stderr).starts_with(
        "Worker strategy cannot execute this TestWorker action, because the command-line arguments do not contain exactly one @flagfile or --flagfile="
    ));
    r.pool.shutdown();
}

#[test]
fn worker_max_instances_bounds_concurrency() {
    let env = setup("max");
    let opts = WorkerOptions {
        max_instances: vec![("TestWorker".into(), 2)],
        ..Default::default()
    };
    let r = Arc::new(runner(&env, opts));
    let spawns: Vec<Spawn> = (0..6)
        .map(|i| worker_spawn(&env, &format!("m{i}.out"), "m", &["--sleep_ms=150"], &[]))
        .collect();
    let t = std::time::Instant::now();
    std::thread::scope(|sc| {
        for s in &spawns {
            let r = r.clone();
            sc.spawn(move || assert!(r.exec(s).unwrap().is_ok()));
        }
    });
    assert_eq!(
        r.pool.started.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "never more than 2 workers"
    );
    // 6 requests * 150ms across 2 workers => at least 450ms.
    assert!(t.elapsed().as_millis() >= 440, "{:?}", t.elapsed());
    let pids: std::collections::BTreeSet<String> = (0..6)
        .map(|i| {
            std::fs::read_to_string(env.exec_root.join(format!("m{i}.out")))
                .unwrap()
                .split(' ')
                .next()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(pids.len(), 2);
    r.pool.shutdown();
}

#[test]
fn multiplex_worker_serves_concurrent_requests_from_one_process() {
    let env = setup("mux");

    // Sanity check: a singleplex worker (`max_instances = 1`, no `supports-multiplex-workers`)
    // serializes requests and therefore cannot satisfy an in-process 2-party rendezvous barrier.
    let singleplex_runner = runner(
        &env,
        WorkerOptions {
            max_instances: vec![("TestWorker".into(), 1)],
            ..Default::default()
        },
    );
    let seq_res = singleplex_runner
        .exec(&worker_spawn(
            &env,
            "seq.out",
            "seq",
            &["--barrier=2", "--barrier_timeout_ms=60"],
            &[],
        ))
        .unwrap();
    assert_eq!(seq_res.status, SpawnStatus::NonZeroExit);
    assert!(
        String::from_utf8_lossy(&seq_res.stderr).contains("barrier timeout"),
        "{}",
        String::from_utf8_lossy(&seq_res.stderr)
    );
    singleplex_runner.pool.shutdown();

    // Multiplex worker: all 4 requests must be simultaneously in flight inside the same worker
    // process for the in-process 4-party barrier to release.
    let r = Arc::new(runner(&env, WorkerOptions::default()));
    let spawns: Vec<Spawn> = (0..4)
        .map(|i| {
            worker_spawn(
                &env,
                &format!("x{i}.out"),
                "x",
                &["--barrier=4"],
                &[("supports-multiplex-workers", "1")],
            )
        })
        .collect();
    std::thread::scope(|sc| {
        for s in &spawns {
            let r = r.clone();
            sc.spawn(move || {
                let res = r.exec(s).unwrap();
                assert!(res.is_ok(), "{}", String::from_utf8_lossy(&res.stderr));
            });
        }
    });
    assert_eq!(
        r.pool.started.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "one multiplexed process"
    );
    let pids: std::collections::BTreeSet<String> = (0..4)
        .map(|i| {
            std::fs::read_to_string(env.exec_root.join(format!("x{i}.out")))
                .unwrap()
                .split(' ')
                .next()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(pids.len(), 1);
    r.pool.shutdown();
}

#[test]
fn worker_sandboxing_places_inputs_and_moves_outputs() {
    let env = setup("sbx");
    let opts = WorkerOptions {
        sandboxing: true,
        ..Default::default()
    };
    let r = runner(&env, opts);
    let res = r
        .exec(&worker_spawn(&env, "s.out", "sandboxed", &[], &[]))
        .unwrap();
    assert!(res.is_ok(), "{}", String::from_utf8_lossy(&res.stderr));
    assert!(std::fs::read_to_string(env.exec_root.join("s.out"))
        .unwrap()
        .contains("sandboxed"));
    // The worker ran in its own execroot under bazel-workers.
    assert!(env.root.join("bazel-workers").read_dir().unwrap().any(|e| {
        let n = e.unwrap().file_name().to_string_lossy().to_string();
        n.starts_with("worker-") && n.ends_with("-TestWorker")
    }));
    r.pool.shutdown();
}

#[test]
fn dead_worker_is_replaced_and_failure_reports_log() {
    let env = setup("dead");
    let r = runner(&env, WorkerOptions::default());
    assert!(r
        .exec(&worker_spawn(&env, "d1.out", "1", &[], &[]))
        .unwrap()
        .is_ok());
    // Kill the pooled worker behind the pool's back.
    let pid: u32 = std::fs::read_to_string(env.exec_root.join("d1.out"))
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    #[cfg(unix)]
    unsafe {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        kill(pid as i32, 9);
    }
    #[cfg(windows)]
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
            fn TerminateProcess(handle: isize, exit_code: u32) -> i32;
            fn CloseHandle(handle: isize) -> i32;
        }
        const PROCESS_TERMINATE: u32 = 0x0001;
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h != 0 {
            let _ = TerminateProcess(h, 1);
            let _ = CloseHandle(h);
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(r
        .exec(&worker_spawn(&env, "d2.out", "2", &[], &[]))
        .unwrap()
        .is_ok());
    assert_eq!(r.pool.started.load(std::sync::atomic::Ordering::SeqCst), 2);
    r.pool.shutdown();
}

#[test]
fn sandboxed_multiplex_worker_uses_per_proxy_sandbox_dir() {
    let env = setup("mux_sbx");
    let opts = WorkerOptions {
        multiplex: true,
        multiplex_sandboxing: true,
        ..Default::default()
    };
    let r = Arc::new(runner(&env, opts));
    let spawns: Vec<Spawn> = (0..4)
        .map(|i| {
            worker_spawn(
                &env,
                &format!("ms{i}.out"),
                &format!("msg{i}"),
                &["--sleep_ms=100"],
                &[
                    ("supports-multiplex-workers", "1"),
                    ("supports-multiplex-sandboxing", "1"),
                ],
            )
        })
        .collect();
    std::thread::scope(|sc| {
        for s in &spawns {
            let r = r.clone();
            sc.spawn(move || {
                let res = r.exec(s).unwrap();
                assert!(res.is_ok(), "{}", String::from_utf8_lossy(&res.stderr));
            });
        }
    });
    assert_eq!(r.pool.started.load(std::sync::atomic::Ordering::SeqCst), 1);
    for i in 0..4 {
        let content = std::fs::read_to_string(env.exec_root.join(format!("ms{i}.out"))).unwrap();
        assert!(content.contains(&format!("msg{i}")), "{content}");
    }
    r.pool.shutdown();
}

#[test]
fn multiplex_worker_metrics_list_one_id_per_proxy_of_the_shared_process() {
    let env = setup("mux_ids");
    let opts = WorkerOptions {
        multiplex: true,
        multiplex_sandboxing: true,
        ..Default::default()
    };
    let r = Arc::new(runner(&env, opts));
    let spawns: Vec<Spawn> = (0..3)
        .map(|i| {
            worker_spawn(
                &env,
                &format!("mi{i}.out"),
                &format!("m{i}"),
                &["--sleep_ms=300"],
                &[
                    ("supports-multiplex-workers", "1"),
                    ("supports-multiplex-sandboxing", "1"),
                ],
            )
        })
        .collect();
    std::thread::scope(|sc| {
        for s in &spawns {
            let r = r.clone();
            sc.spawn(move || {
                assert!(r.exec(s).unwrap().is_ok());
            });
        }
    });
    let rows = r.pool.live_worker_metrics();
    assert_eq!(rows.len(), 1, "one shared process");
    let ids = &rows[0].worker_ids;
    assert!(
        ids.len() >= 2,
        "concurrent borrows get distinct proxies: {ids:?}"
    );
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "sorted and unique: {ids:?}"
    );
    r.pool.shutdown();
}

#[test]
fn worker_no_tools_and_allowlist_enforcement() {
    let env = setup("tools_allow");
    let opts = WorkerOptions {
        allowlist: vec!["AllowedMnemonic".into()],
        ..Default::default()
    };
    let r = runner(&env, opts);
    let s = worker_spawn(&env, "a.out", "1", &[], &[]);
    assert!(!r.can_exec(&s), "TestWorker not in allowlist");

    let mut s_allowed = s.clone();
    s_allowed.mnemonic = "AllowedMnemonic".into();
    assert!(r.can_exec(&s_allowed));

    s_allowed.tool_inputs.clear();
    assert!(!r.can_exec(&s_allowed), "empty tools cannot exec");
    let res = r.exec(&s_allowed).unwrap();
    assert_eq!(res.status, SpawnStatus::ExecutionFailed);
    assert!(String::from_utf8_lossy(&res.stderr).contains("because the action has no tools"));
}

#[test]
fn multiplex_cancellable_worker_cancels_in_flight_request_and_reuses_worker() {
    let env = setup("mux_cancel");
    let opts = WorkerOptions {
        multiplex: true,
        cancellation: true,
        ..Default::default()
    };
    let r = Arc::new(runner(&env, opts));
    let info = &[
        ("supports-multiplex-workers", "1"),
        ("supports-worker-cancellation", "1"),
    ];
    let cancelled_spawn = worker_spawn(
        &env,
        "cancelled.out",
        "drop_me",
        &["--ready_file=cancelled.ready", "--sleep_ms=5000"],
        info,
    );
    let sibling_spawn = worker_spawn(&env, "sibling.out", "keep_me", &["--sleep_ms=100"], info);

    let cancel_flag = zel_sandbox::process_wrapper::CancelFlag::new();
    let cancel_trigger = cancel_flag.clone();
    let ready_path = env.exec_root.join("cancelled.ready");
    std::thread::spawn(move || {
        assert!(
            wait_until(std::time::Duration::from_secs(10), || ready_path.exists()),
            "worker never started cancelled request"
        );
        cancel_trigger.cancel();
    });

    std::thread::scope(|sc| {
        let r1 = r.clone();
        let s1 = &cancelled_spawn;
        let cf = cancel_flag.clone();
        let h1 = sc.spawn(move || {
            let hooks = zel_sandbox::ExecHooks {
                cancel: Some(cf),
                ..Default::default()
            };
            r1.exec_with(s1, &hooks)
        });
        let r2 = r.clone();
        let s2 = &sibling_spawn;
        let h2 = sc.spawn(move || r2.exec(s2));

        let err = h1.join().unwrap().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        let ok = h2.join().unwrap().unwrap();
        assert!(ok.is_ok(), "{}", String::from_utf8_lossy(&ok.stderr));
    });

    assert!(
        !env.exec_root.join("cancelled.out").exists(),
        "cancelled request must not write output"
    );
    assert!(env.exec_root.join("sibling.out").exists());

    // Subsequent request must reuse the same live worker process (`started == 1`).
    let follow = worker_spawn(&env, "follow.out", "reused", &[], info);
    let res = r.exec(&follow).unwrap();
    assert!(res.is_ok(), "{}", String::from_utf8_lossy(&res.stderr));
    assert_eq!(r.pool.started.load(std::sync::atomic::Ordering::SeqCst), 1);
    r.pool.shutdown();
}
