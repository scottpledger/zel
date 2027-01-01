//! End-to-end tests of [`RemoteSpawnRunner`] against the in-process fake REAPI server, using
//! real local processes (`sh -c`) for the local runner.

use crate::fake_server::{ExecContext, FakeReapiServer};
use crate::options::{options_from_args, RemoteOptions};
use crate::spawn_runner::*;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use zel_proto::reapi::*;
use zel_sandbox::{Spawn, SpawnResult, SpawnStatus};
use zel_vfs::{FileSystem, LocalFileSystem, PathFragment};

struct Counting {
    n: AtomicUsize,
    inner: LocalSpawnRunner,
}

impl SpawnRunner for Counting {
    fn name(&self) -> &str {
        "counting-local"
    }
    fn can_exec(&self, s: &Spawn) -> bool {
        self.inner.can_exec(s)
    }
    fn exec(&self, s: &Spawn, r: &PathFragment, fs: &dyn FileSystem) -> io::Result<SpawnResult> {
        self.n.fetch_add(1, Ordering::SeqCst);
        self.inner.exec(s, r, fs)
    }
}

fn counting() -> Arc<Counting> {
    Arc::new(Counting {
        n: AtomicUsize::new(0),
        inner: LocalSpawnRunner,
    })
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zel-sr-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn spawn(argv: &[&str], inputs: &[&str], outputs: &[&str]) -> Spawn {
    Spawn {
        mnemonic: "Gen".into(),
        owner_label: "//t:t".into(),
        argv: argv.iter().map(std::string::ToString::to_string).collect(),
        env: BTreeMap::from([("LANG".to_string(), "C".to_string())]),
        inputs: inputs.iter().map(|s| PathFragment::create(s)).collect(),
        outputs: outputs.iter().map(|s| (*s).into()).collect(),
        ..Default::default()
    }
}

/// Finds a file by path inside the input root of an action stored in the fake CAS.
fn read_input(ctx: &ExecContext<'_>, path: &str) -> Option<Vec<u8>> {
    let mut dir = Directory::decode(
        &ctx.server
            .get_blob(ctx.action.input_root_digest.as_ref()?)?,
    )
    .ok()?;
    let segs: Vec<&str> = path.split('/').collect();
    for (i, seg) in segs.iter().enumerate() {
        if i + 1 == segs.len() {
            let f = dir.files.iter().find(|f| f.name == *seg)?;
            return ctx.server.get_blob(f.digest.as_ref()?);
        }
        let d = dir.directories.iter().find(|d| d.name == *seg)?;
        dir = Directory::decode(&ctx.server.get_blob(d.digest.as_ref()?)?).ok()?;
    }
    None
}

/// `upper IN OUT`: writes the upper-cased contents of IN as OUT.
fn install_upper(server: &FakeReapiServer) {
    server.set_executor(|ctx| {
        let a = &ctx.command.arguments;
        assert_eq!(a[0], "upper");
        let input = read_input(ctx, &a[1]).ok_or_else(|| {
            crate::grpc::GrpcStatus::new(3, format!("input {} not in tree", a[1]))
        })?;
        let out = ctx.server.put_blob(&input.to_ascii_uppercase());
        Ok(ActionResult {
            output_files: vec![OutputFile {
                path: a[2].clone(),
                digest: Some(out),
                ..Default::default()
            }],
            stdout_raw: b"did-upper\n".to_vec(),
            ..Default::default()
        })
    });
}

fn runner(
    server: &FakeReapiServer,
    exec: bool,
    args: &[&str],
    fb: Arc<Counting>,
) -> RemoteSpawnRunner {
    let opts = RemoteOptions::from_source(&options_from_args(args)).unwrap();
    RemoteSpawnRunner::new(opts, Some(Arc::new(server.client(exec))), fb).unwrap()
}

fn root(p: &Path) -> PathFragment {
    PathFragment::create(p.to_str().unwrap())
}

fn run(r: &RemoteSpawnRunner, s: &Spawn, execroot: &Path) -> SpawnResult {
    r.exec(s, &root(execroot), &LocalFileSystem::default())
        .unwrap()
}

#[test]
fn remote_execution_then_remote_cache_hit() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("rexec");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/a.txt"), "hello").unwrap();
    let fb = counting();
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=all"],
        fb.clone(),
    );
    let s = spawn(
        &["upper", "src/a.txt", "out/a.txt"],
        &["src/a.txt"],
        &["out/a.txt"],
    );
    let res = run(&r, &s, &ws);
    assert_eq!(
        res.status,
        SpawnStatus::Success,
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(res.runner_name, "remote");
    assert_eq!(
        std::fs::read_to_string(ws.join("out/a.txt")).unwrap(),
        "HELLO"
    );
    assert_eq!(res.stdout, b"did-upper\n");
    assert_eq!(server.executions(), 1);
    assert_eq!(fb.n.load(Ordering::SeqCst), 0, "nothing ran locally");

    std::fs::remove_file(ws.join("out/a.txt")).unwrap();
    let res = run(&r, &s, &ws);
    assert_eq!(res.runner_name, "remote cache hit");
    assert_eq!(
        std::fs::read_to_string(ws.join("out/a.txt")).unwrap(),
        "HELLO"
    );
    assert_eq!(server.executions(), 1);

    // Changing the input changes the action digest → a new execution (different size avoids mtime-based digest cache hit in the same millisecond).
    std::fs::write(ws.join("src/a.txt"), "different").unwrap();
    // A runner serves one command and trusts what it read of an input for that command (as
    // Bazel does); the edit is seen once the digest is forgotten, as a new command would.
    r.merkle.forget_under(&ws.join("src/a.txt"));
    let res = run(&r, &s, &ws);
    assert_eq!(res.runner_name, "remote");
    assert_eq!(
        std::fs::read_to_string(ws.join("out/a.txt")).unwrap(),
        "DIFFERENT"
    );
    assert_eq!(server.executions(), 2);
    assert_eq!(
        r.stats.summary(),
        "3 processes: 1 remote cache hit, 2 remote"
    );
}

#[test]
fn local_execution_uploads_and_other_runner_hits_cache() {
    let server = FakeReapiServer::new();
    let ws1 = tmp("up1");
    let ws2 = tmp("up2");
    for ws in [&ws1, &ws2] {
        std::fs::write(ws.join("in.txt"), "data").unwrap();
    }
    let s = spawn(
        &["sh", "-c", "tr a-z A-Z < in.txt > out.txt; echo hi"],
        &["in.txt"],
        &["out.txt"],
    );
    let fb1 = counting();
    let r1 = runner(
        &server,
        false,
        &["--remote_download_outputs=all"],
        fb1.clone(),
    );
    let res = run(&r1, &s, &ws1);
    assert_eq!(res.runner_name, "local");
    assert!(res.is_ok(), "{}", String::from_utf8_lossy(&res.stderr));
    assert_eq!(fb1.n.load(Ordering::SeqCst), 1);
    assert_eq!(server.ac_count(), 1, "result uploaded to the action cache");
    assert!(server.blob_count() >= 2);

    // A different machine (workspace) with the same inputs gets a remote cache hit.
    let fb2 = counting();
    let r2 = runner(
        &server,
        false,
        &["--remote_download_outputs=all"],
        fb2.clone(),
    );
    let res = run(&r2, &s, &ws2);
    assert_eq!(res.runner_name, "remote cache hit");
    assert_eq!(fb2.n.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_to_string(ws2.join("out.txt")).unwrap(),
        "DATA"
    );
    assert_eq!(res.stdout, b"hi\n");
}

#[test]
fn upload_and_accept_flags_and_execution_requirements() {
    let server = FakeReapiServer::new();
    let ws = tmp("flags");
    std::fs::write(ws.join("i"), "x").unwrap();
    let s = spawn(&["sh", "-c", "echo r > o"], &["i"], &["o"]);

    let fb = counting();
    let r = runner(
        &server,
        false,
        &["--noremote_upload_local_results"],
        fb.clone(),
    );
    run(&r, &s, &ws);
    assert_eq!(server.ac_count(), 0, "--noremote_upload_local_results");

    let r = runner(&server, false, &[], fb);
    let lookups_before_tagged = server.request_count("GetActionResult");
    let mut tagged = s.clone();
    tagged
        .execution_info
        .insert("no-remote-cache".into(), String::new());
    run(&r, &tagged, &ws);
    assert_eq!(server.ac_count(), 0, "no-remote-cache must not upload");
    let mut tagged = s.clone();
    tagged
        .execution_info
        .insert("no-cache".into(), String::new());
    run(&r, &tagged, &ws);
    assert_eq!(server.ac_count(), 0);
    assert_eq!(
        server.request_count("GetActionResult"),
        lookups_before_tagged,
        "no-cache spawns do no lookup"
    );
    run(&r, &s, &ws);
    assert_eq!(server.ac_count(), 1);

    // --noremote_accept_cached: lookup is skipped even though the entry exists.
    let before = server.request_count("GetActionResult");
    let fb2 = counting();
    let r = runner(&server, false, &["--noremote_accept_cached"], fb2.clone());
    let res = run(&r, &s, &ws);
    assert_eq!(res.runner_name, "local");
    assert_eq!(server.request_count("GetActionResult"), before);
    assert_eq!(fb2.n.load(Ordering::SeqCst), 1);
}

#[test]
fn disk_cache_hit_and_combined_population() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("disk");
    let dc = tmp("disk-cache");
    std::fs::write(ws.join("a.txt"), "abc").unwrap();
    let s = spawn(&["upper", "a.txt", "o.txt"], &["a.txt"], &["o.txt"]);
    let dcs = format!("--disk_cache={}", dc.display());

    // Remote execution with a disk cache: result is also stored on disk.
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=all", &dcs],
        counting(),
    );
    assert_eq!(run(&r, &s, &ws).runner_name, "remote");
    assert!(dc.join("ac").is_dir() && dc.join("cas").is_dir());

    // A disk-only runner (no remote) now hits the disk cache, without touching the server.
    std::fs::remove_file(ws.join("o.txt")).unwrap();
    let opts =
        RemoteOptions::from_source(&options_from_args(&["--remote_download_outputs=all", &dcs]))
            .unwrap();
    let fb = counting();
    let r2 = RemoteSpawnRunner::new(opts, None, fb.clone()).unwrap();
    let res = run(&r2, &s, &ws);
    assert_eq!(res.runner_name, "disk cache hit");
    assert_eq!(std::fs::read_to_string(ws.join("o.txt")).unwrap(), "ABC");
    assert_eq!(fb.n.load(Ordering::SeqCst), 0);
    assert_eq!(server.executions(), 1);

    // Local execution populates the disk cache; a second run hits it.
    let ws2 = tmp("disk2");
    let dc2 = tmp("disk-cache2");
    std::fs::write(ws2.join("i"), "z").unwrap();
    let s2 = spawn(&["sh", "-c", "echo built > out"], &["i"], &["out"]);
    let opts = RemoteOptions::from_source(&options_from_args(&[
        "--remote_download_outputs=all",
        &format!("--disk_cache={}", dc2.display()),
    ]))
    .unwrap();
    let fb = counting();
    let r3 = RemoteSpawnRunner::new(opts, None, fb.clone()).unwrap();
    assert_eq!(run(&r3, &s2, &ws2).runner_name, "local");
    std::fs::remove_file(ws2.join("out")).unwrap();
    assert_eq!(run(&r3, &s2, &ws2).runner_name, "disk cache hit");
    assert_eq!(std::fs::read_to_string(ws2.join("out")).unwrap(), "built\n");
    assert_eq!(fb.n.load(Ordering::SeqCst), 1);
    assert_eq!(r3.stats.summary(), "2 processes: 1 disk cache hit, 1 local");
}

#[test]
fn remote_cache_hit_populates_disk_cache_on_download() {
    let server = FakeReapiServer::new();
    let ws = tmp("pop");
    let dc = tmp("pop-dc");
    std::fs::write(ws.join("i"), "q").unwrap();
    let s = spawn(&["sh", "-c", "echo remote-made > o"], &["i"], &["o"]);
    let r = runner(&server, false, &[], counting());
    run(&r, &s, &ws); // uploads
    std::fs::remove_file(ws.join("o")).unwrap();
    let dcs = format!("--disk_cache={}", dc.display());
    let r2 = runner(
        &server,
        false,
        &["--remote_download_outputs=all", &dcs],
        counting(),
    );
    assert_eq!(run(&r2, &s, &ws).runner_name, "remote cache hit");
    let d = crate::digest::DigestFn::Sha256.digest(b"remote-made\n");
    assert!(
        dc.join("cas").join(&d.hash[..2]).join(&d.hash).is_file(),
        "downloaded blob lands in disk cache"
    );
}

#[test]
fn lazy_outputs_toplevel_mode_and_materialization() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("lazy");
    std::fs::write(ws.join("a.txt"), "lazy").unwrap();
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=toplevel"],
        counting(),
    );
    let s1 = spawn(&["upper", "a.txt", "mid.txt"], &["a.txt"], &["mid.txt"]);
    let res = run(&r, &s1, &ws);
    assert_eq!(res.status, SpawnStatus::Success);
    assert!(
        !ws.join("mid.txt").exists(),
        "intermediate output must not be downloaded"
    );
    assert_eq!(r.pending_remote_outputs(), 1);
    // A dependent remote action consumes it by digest only.
    let s2 = spawn(
        &["upper", "mid.txt", "final.txt"],
        &["mid.txt"],
        &["final.txt"],
    );
    let res = run(&r, &s2, &ws);
    assert_eq!(
        res.status,
        SpawnStatus::Success,
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert!(!ws.join("mid.txt").exists());
    assert!(!ws.join("final.txt").exists());
    // Top-level target: download on demand.
    assert_eq!(r.materialize(&["final.txt".to_string()], &ws).unwrap(), 1);
    assert_eq!(
        std::fs::read_to_string(ws.join("final.txt")).unwrap(),
        "LAZY"
    );
    assert_eq!(r.pending_remote_outputs(), 1);
    // A local spawn needing the lazy intermediate triggers materialization first.
    let fb = counting();
    let r_local = runner(&server, false, &["--remote_download_outputs=toplevel"], fb);
    let _ = r_local; // (lazy state is per-runner; use the same runner with a no-exec spawn instead)
    let mut s3 = spawn(
        &["sh", "-c", "cat mid.txt > copy.txt"],
        &["mid.txt"],
        &["copy.txt"],
    );
    s3.execution_info.insert("local".into(), String::new());
    let res = run(&r, &s3, &ws);
    assert_eq!(
        res.status,
        SpawnStatus::Success,
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("copy.txt")).unwrap(),
        "LAZY"
    );
    assert_eq!(r.pending_remote_outputs(), 0);
}

#[test]
fn download_all_mode_downloads_everything_minimal_does_not() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("modes");
    std::fs::write(ws.join("a"), "m").unwrap();
    let s = spawn(&["upper", "a", "o"], &["a"], &["o"]);
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=minimal"],
        counting(),
    );
    run(&r, &s, &ws);
    assert!(!ws.join("o").exists());
    // In minimal mode, TestRunner outputs are NOT downloaded (unlike toplevel mode).
    let mut t = spawn(&["upper", "a", "t.log"], &["a"], &["t.log"]);
    t.mnemonic = "TestRunner".into();
    run(&r, &t, &ws);
    assert!(!ws.join("t.log").exists());

    // In toplevel mode, TestRunner outputs ARE downloaded.
    let r_top = runner(
        &server,
        true,
        &["--remote_download_outputs=toplevel"],
        counting(),
    );
    run(&r_top, &t, &ws);
    assert!(ws.join("t.log").exists());

    // --remote_download_regex forces download even in minimal mode.
    let r_re = runner(
        &server,
        true,
        &[
            "--remote_download_outputs=minimal",
            "--remote_download_regex=.*\\.keep",
        ],
        counting(),
    );
    let sk = spawn(&["upper", "a", "kept.keep"], &["a"], &["kept.keep"]);
    run(&r_re, &sk, &ws);
    assert!(ws.join("kept.keep").exists());
}

#[test]
fn remote_failures_fallback_and_errors() {
    let server = FakeReapiServer::new();
    server.set_executor(|_| Err(crate::grpc::GrpcStatus::new(13, "boom")));
    let ws = tmp("fail");
    std::fs::write(ws.join("i"), "x").unwrap();
    let s = spawn(&["sh", "-c", "echo local > o"], &["i"], &["o"]);

    let fb = counting();
    let r = runner(&server, true, &[], fb.clone());
    let res = run(&r, &s, &ws);
    assert_eq!(res.status, SpawnStatus::ExecutionFailed);
    assert!(String::from_utf8_lossy(&res.stderr).contains("Remote execution failed"));
    assert_eq!(fb.n.load(Ordering::SeqCst), 0);

    let fb = counting();
    let r = runner(&server, true, &["--remote_local_fallback"], fb.clone());
    let res = run(&r, &s, &ws);
    assert!(res.is_ok());
    assert_eq!(res.runner_name, "local");
    assert_eq!(fb.n.load(Ordering::SeqCst), 1);
    assert!(r.take_warnings().iter().any(|w| w.contains("falling back")));

    // Deadline exceeded is reported as a timeout, not retried locally.
    server.set_executor(|_| Err(crate::grpc::GrpcStatus::new(4, "too slow")));
    let fb = counting();
    let r = runner(&server, true, &["--remote_local_fallback"], fb.clone());
    let s_slow = spawn(&["sh", "-c", "echo slow > o"], &["i"], &["o"]);
    let res = run(&r, &s_slow, &ws);
    assert_eq!(res.status, SpawnStatus::Timeout);
    assert_eq!(fb.n.load(Ordering::SeqCst), 0);
}

#[test]
fn nonzero_remote_exit_code_is_reported() {
    let server = FakeReapiServer::new();
    server.set_executor(|_| {
        Ok(ActionResult {
            exit_code: 3,
            stderr_raw: b"bad\n".to_vec(),
            ..Default::default()
        })
    });
    let ws = tmp("exit3");
    std::fs::write(ws.join("i"), "x").unwrap();
    let s = spawn(&["tool"], &["i"], &["o"]);
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=all"],
        counting(),
    );
    let res = run(&r, &s, &ws);
    assert_eq!((res.status, res.exit_code), (SpawnStatus::NonZeroExit, 3));
    assert_eq!(res.stderr, b"bad\n");
    assert_eq!(server.ac_count(), 0, "failed results are never cached");
}

#[test]
fn missing_declared_output_is_an_error() {
    let server = FakeReapiServer::new();
    server.set_executor(|_| Ok(ActionResult::default()));
    let ws = tmp("noout");
    std::fs::write(ws.join("i"), "x").unwrap();
    let s = spawn(&["tool"], &["i"], &["expected"]);
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=all"],
        counting(),
    );
    let res = run(&r, &s, &ws);
    assert_eq!(res.status, SpawnStatus::ExecutionFailed);
    assert!(String::from_utf8_lossy(&res.stderr).contains("was not created"));
}

#[test]
fn lost_cas_blob_triggers_reupload_and_retry() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("lost");
    std::fs::write(ws.join("a"), "reupload-me").unwrap();
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=all"],
        counting(),
    );
    let s = spawn(&["upper", "a", "o"], &["a"], &["o"]);
    let d = crate::digest::DigestFn::Sha256.digest(b"reupload-me");
    // Server claims to have the input, then loses it.
    server.put_blob(b"reupload-me");
    server.forget_after_next_find_missing(&d.hash);
    let res = run(&r, &s, &ws);
    assert_eq!(
        res.status,
        SpawnStatus::Success,
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("o")).unwrap(),
        "REUPLOAD-ME"
    );
    assert_eq!(
        server.request_count("Execute"),
        2,
        "execute was retried after re-upload"
    );
}

#[test]
fn output_directories_roundtrip_through_tree_blobs() {
    let server = FakeReapiServer::new();
    let ws1 = tmp("tree1");
    let ws2 = tmp("tree2");
    std::fs::write(ws1.join("i"), "x").unwrap();
    std::fs::write(ws2.join("i"), "x").unwrap();
    let mut s = spawn(
        &["sh", "-c", "mkdir -p outdir/sub && echo 1 > outdir/a && echo 2 > outdir/sub/b && ln -s a outdir/lnk"],
        &["i"],
        &["outdir"],
    );
    mark_tree_output(&mut s, "outdir");
    let r1 = runner(&server, false, &[], counting());
    let res = run(&r1, &s, &ws1);
    assert!(res.is_ok(), "{}", String::from_utf8_lossy(&res.stderr));
    let r2 = runner(
        &server,
        false,
        &["--remote_download_outputs=all"],
        counting(),
    );
    let res = run(&r2, &s, &ws2);
    assert_eq!(res.runner_name, "remote cache hit");
    assert_eq!(
        std::fs::read_to_string(ws2.join("outdir/a")).unwrap(),
        "1\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws2.join("outdir/sub/b")).unwrap(),
        "2\n"
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_link(ws2.join("outdir/lnk")).unwrap(),
        Path::new("a")
    );
}

#[test]
fn a_directory_input_reused_from_an_earlier_spawn_gives_the_same_input_root() {
    let server = FakeReapiServer::new();
    let roots: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let roots2 = roots.clone();
    server.set_executor(move |ctx| {
        let d = ctx.action.input_root_digest.clone().unwrap();
        roots2.lock().unwrap().push(d.hash);
        Ok(ActionResult::default())
    });
    let ws = tmp("graft-reuse");
    std::fs::create_dir_all(ws.join("d/sub")).unwrap();
    std::fs::write(ws.join("d/a"), "a").unwrap();
    std::fs::write(ws.join("d/sub/t"), "t").unwrap();
    std::fs::write(ws.join("i"), "i").unwrap();
    let plain = spawn(&["tool", "1"], &["d", "i"], &["o1"]);
    // An output directory that is a file inside the input directory.
    let mut with_tree = spawn(&["tool", "2"], &["d", "i"], &["o2"]);
    mark_tree_output(&mut with_tree, "d/sub/t");
    let warm = runner(&server, true, &[], counting());
    for s in [&plain, &with_tree, &with_tree] {
        // The fake server produces no outputs, so the spawns fail after the input root is seen.
        run(&warm, s, &ws);
    }
    // The same spawns on a runner that never walked the directory before.
    for s in [&plain, &with_tree] {
        let cold = runner(&server, true, &[], counting());
        run(&cold, s, &ws);
    }
    let roots = roots.lock().unwrap().clone();
    assert_eq!(roots.len(), 5, "{roots:?}");
    assert_eq!(roots[0], roots[3], "plain spawn");
    assert_eq!(
        roots[1], roots[4],
        "spawn with a tree output inside the input"
    );
    assert_eq!(roots[1], roots[2]);
}

#[test]
fn command_proto_matches_bazel_conventions() {
    let server = FakeReapiServer::new();
    let seen: Arc<std::sync::Mutex<Option<(Command, Action)>>> =
        Arc::new(std::sync::Mutex::new(None));
    let seen2 = seen.clone();
    server.set_executor(move |ctx| {
        *seen2.lock().unwrap() = Some((ctx.command.clone(), ctx.action.clone()));
        Ok(ActionResult::default())
    });
    let ws = tmp("cmdproto");
    std::fs::write(ws.join("i"), "x").unwrap();
    let mut s = spawn(&["tool", "--flag"], &["i"], &["z.out", "a.out"]);
    s.env.insert("B".into(), "2".into());
    s.env.insert("A".into(), "1".into());
    s.execution_info.insert("timeout".into(), "30".into());
    s.execution_info
        .insert("exec-property:Pool".into(), "large".into());
    let r = runner(
        &server,
        true,
        &[
            "--remote_default_exec_properties=OSFamily=linux",
            "--remote_default_exec_properties=Arch=x86",
        ],
        counting(),
    );
    let _ = run(&r, &s, &ws);
    let (cmd, action) = seen.lock().unwrap().clone().unwrap();
    assert_eq!(cmd.arguments, ["tool", "--flag"]);
    let env: Vec<_> = cmd
        .environment_variables
        .iter()
        .map(|e| (e.name.as_str(), e.value.as_str()))
        .collect();
    assert_eq!(
        env,
        [("A", "1"), ("B", "2"), ("LANG", "C")],
        "env sorted by name"
    );
    assert_eq!(
        cmd.output_paths,
        ["a.out", "z.out"],
        "REAPI 2.1+ output_paths sorted"
    );
    assert!(cmd.output_files.is_empty());
    let cmd_platform = cmd.platform.clone().expect("Command.platform set");
    let action_platform = action.platform.clone().expect("Action.platform set");
    assert_eq!(
        action_platform, cmd_platform,
        "Action.platform mirrors Command.platform for REAPI v2.2+ servers"
    );
    let props: Vec<_> = cmd_platform
        .properties
        .iter()
        .map(|p| (p.name.clone(), p.value.clone()))
        .collect();
    assert_eq!(
        props,
        [
            ("Arch".to_string(), "x86".to_string()),
            ("OSFamily".to_string(), "linux".to_string()),
            ("Pool".to_string(), "large".to_string()),
        ]
    );
    assert_eq!(action.timeout.unwrap().seconds, 30);
    assert!(!action.do_not_cache);
    let salt = CacheSalt::decode(&action.salt).unwrap();
    assert!(salt.may_be_executed_remotely);

    // Older servers (< 2.1) get output_files / output_directories instead; with no platform
    // properties at all, both Command.platform and Action.platform remain None.
    server.configure(|c| {
        c.high_api_version = SemVer {
            major: 2,
            minor: 0,
            ..Default::default()
        }
    });
    let r = runner(&server, true, &[], counting());
    let mut s2 = s.clone();
    s2.execution_info.remove("exec-property:Pool");
    s2.env.insert("C".into(), "3".into());
    let _ = run(&r, &s2, &ws);
    let (cmd, action2) = seen.lock().unwrap().clone().unwrap();
    assert_eq!(cmd.output_files, ["a.out", "z.out"]);
    assert!(cmd.output_paths.is_empty());
    assert!(cmd.platform.is_none());
    assert!(action2.platform.is_none());
}

#[test]
fn no_cache_tag_sets_do_not_cache_and_missing_input_goes_to_local() {
    let server = FakeReapiServer::new();
    let seen: Arc<std::sync::Mutex<Vec<bool>>> = Arc::new(std::sync::Mutex::new(vec![]));
    let seen2 = seen.clone();
    server.set_executor(move |ctx| {
        seen2.lock().unwrap().push(ctx.action.do_not_cache);
        Ok(ActionResult::default())
    });
    let ws = tmp("nocache");
    std::fs::write(ws.join("i"), "x").unwrap();
    let r = runner(&server, true, &[], counting());
    let mut s = spawn(&["t"], &["i"], &[]);
    s.execution_info.insert("no-cache".into(), String::new());
    run(&r, &s, &ws);
    assert_eq!(*seen.lock().unwrap(), vec![true]);
    assert_eq!(server.ac_count(), 0);

    // A missing declared input: the local runner produces the canonical diagnostics.
    let fb = counting();
    let r = runner(&server, true, &[], fb.clone());
    let res = run(&r, &spawn(&["t"], &["does-not-exist"], &[]), &ws);
    assert_eq!(res.status, SpawnStatus::MissingInputs);
    assert_eq!(fb.n.load(Ordering::SeqCst), 1);
}

#[test]
fn execute_response_without_action_result_fails_instead_of_default_exit_0() {
    let server = FakeReapiServer::new();
    server.configure(|c| c.omit_action_result = true);
    let ws = tmp("no_ar");
    std::fs::write(ws.join("i"), "x").unwrap();

    // Without local fallback, an ExecuteResponse missing ActionResult must fail (never default exit 0).
    let fb = counting();
    let r = runner(&server, true, &["--noremote_local_fallback"], fb.clone());
    let res = run(&r, &spawn(&["t"], &["i"], &[]), &ws);
    assert_eq!(res.status, SpawnStatus::ExecutionFailed);
    assert_eq!(res.exit_code, REMOTE_ERROR_EXIT_CODE);
    assert!(
        String::from_utf8_lossy(&res.stderr).contains("no result"),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(fb.n.load(Ordering::SeqCst), 0);
}

#[test]
fn local_spawns_bypass_cache_nonzero_cache_entries_ignored_and_reapi_v2_range() {
    let server = FakeReapiServer::new();
    // Server advertising REAPI 2.2..=2.10 must be accepted within client 2.0..=2.11 range.
    server.configure(|c| {
        c.low_api_version = zel_proto::reapi::SemVer {
            major: 2,
            minor: 2,
            patch: 0,
            prerelease: String::new(),
        };
        c.high_api_version = zel_proto::reapi::SemVer {
            major: 2,
            minor: 10,
            patch: 0,
            prerelease: String::new(),
        };
    });
    let ws = tmp("local_nocache");
    let dc = tmp("local_nocache_dc");
    std::fs::write(ws.join("in.txt"), "hello").unwrap();

    // `local` execution requirement must not read or populate disk/remote caches.
    let dcs = format!("--disk_cache={}", dc.display());
    let fb = counting();
    let r = runner(
        &server,
        false,
        &["--remote_download_outputs=all", &dcs],
        fb.clone(),
    );
    let mut local_spawn = spawn(&["sh", "-c", "echo v > out.txt"], &["in.txt"], &["out.txt"]);
    local_spawn
        .execution_info
        .insert("local".into(), String::new());
    assert!(!crate::spawn_runner::may_be_cached(&local_spawn));
    assert_eq!(run(&r, &local_spawn, &ws).runner_name, "local");
    assert_eq!(run(&r, &local_spawn, &ws).runner_name, "local");
    assert_eq!(fb.n.load(Ordering::SeqCst), 2);
    assert_eq!(server.ac_count(), 0);

    // Remote cache hit with `--disk_cache` populates the disk action cache so an offline runner hits disk.
    let cacheable = spawn(
        &["sh", "-c", "echo cached > c.txt"],
        &["in.txt"],
        &["c.txt"],
    );
    let r_seed = runner(
        &server,
        false,
        &["--remote_download_outputs=all"],
        counting(),
    );
    assert_eq!(run(&r_seed, &cacheable, &ws).runner_name, "local");
    std::fs::remove_file(ws.join("c.txt")).unwrap();
    assert_eq!(run(&r, &cacheable, &ws).runner_name, "remote cache hit");
    std::fs::remove_file(ws.join("c.txt")).unwrap();
    let offline_opts =
        RemoteOptions::from_source(&options_from_args(&["--remote_download_outputs=all", &dcs]))
            .unwrap();
    let r_offline = RemoteSpawnRunner::new(offline_opts, None, counting()).unwrap();
    assert_eq!(
        run(&r_offline, &cacheable, &ws).runner_name,
        "disk cache hit"
    );
}

#[test]
fn cached_nonzero_exit_or_missing_output_reruns_with_skip_cache_lookup() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("stale-ac");
    std::fs::write(ws.join("a.txt"), "fresh").unwrap();
    let s = spawn(&["upper", "a.txt", "out.txt"], &["a.txt"], &["out.txt"]);

    // Run once to populate AC, then poison AC with exit_code = 7.
    let fb = counting();
    let r = runner(&server, true, &["--remote_download_outputs=all"], fb);
    assert_eq!(run(&r, &s, &ws).status, SpawnStatus::Success);
    assert_eq!(server.executions(), 1);

    server.poison_all_ac(ActionResult {
        exit_code: 7,
        stderr_raw: b"poisoned\n".to_vec(),
        ..Default::default()
    });
    std::fs::remove_file(ws.join("out.txt")).unwrap();

    // Cached non-zero exit_code must be treated as a silent cache miss and re-executed with
    // skip_cache_lookup = true!
    let res = run(&r, &s, &ws);
    assert_eq!(res.status, SpawnStatus::Success);
    assert_eq!(res.runner_name, "remote");
    assert_eq!(
        std::fs::read_to_string(ws.join("out.txt")).unwrap(),
        "FRESH"
    );
    assert_eq!(server.executions(), 2);

    // Poison AC with exit_code = 0 but missing declared output -> also silent cache miss!
    server.poison_all_ac(ActionResult {
        exit_code: 0,
        output_files: vec![],
        ..Default::default()
    });
    std::fs::remove_file(ws.join("out.txt")).unwrap();
    let res2 = run(&r, &s, &ws);
    assert_eq!(res2.status, SpawnStatus::Success);
    assert_eq!(
        std::fs::read_to_string(ws.join("out.txt")).unwrap(),
        "FRESH"
    );
    assert_eq!(server.executions(), 3);
}

#[test]
fn failed_non_cached_remote_action_downloads_all_outputs_even_in_minimal_mode_and_timeout_is_142() {
    let server = FakeReapiServer::new();
    server.set_executor(|ctx| {
        let out = ctx.server.put_blob(b"diagnostic-data");
        Ok(ActionResult {
            exit_code: 2,
            output_files: vec![OutputFile {
                path: "diag.out".into(),
                digest: Some(out),
                ..Default::default()
            }],
            ..Default::default()
        })
    });
    let ws = tmp("fail-min");
    std::fs::write(ws.join("i"), "x").unwrap();
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=minimal"],
        counting(),
    );
    let s = spawn(&["tool"], &["i"], &["diag.out"]);
    let res = run(&r, &s, &ws);
    assert_eq!((res.status, res.exit_code), (SpawnStatus::NonZeroExit, 2));
    assert_eq!(
        std::fs::read_to_string(ws.join("diag.out")).unwrap(),
        "diagnostic-data",
        "failed non-cached remote action must download all outputs even in minimal mode"
    );

    // Action timeout returns exit code 142 (128 + SIGALRM).
    server.set_executor(|_| Err(crate::grpc::GrpcStatus::new(4, "timed out")));
    let res_to = run(&r, &s, &ws);
    assert_eq!(
        (res_to.status, res_to.exit_code),
        (SpawnStatus::Timeout, TIMEOUT_EXIT_CODE)
    );
}

#[test]
fn scrubbing_config_omits_inputs_rewrites_args_salts_key_and_forces_local_with_cross_ws_hit() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let cfg_dir = tmp("scrub-cfg");
    let cfg_path = cfg_dir.join("scrub.textproto");
    std::fs::write(
        &cfg_path,
        r#"
        rules {
          matcher { mnemonic: "Gen" }
          transform {
            omitted_inputs: "secret\\.txt"
            arg_replacements { source: "/ws[12]/" target: "/scrubbed/" }
            salt: "v1-salt"
          }
        }
        "#,
    )
    .unwrap();
    let scrub_flag = format!(
        "--experimental_remote_scrubbing_config={}",
        cfg_path.display()
    );

    let ws1 = tmp("scrub-ws1");
    let ws2 = tmp("scrub-ws2");
    std::fs::write(ws1.join("in.txt"), "shared").unwrap();
    std::fs::write(ws2.join("in.txt"), "shared").unwrap();
    // Different secret.txt contents and different /ws1/ vs /ws2/ arg paths!
    std::fs::write(ws1.join("secret.txt"), "machine-1-secret").unwrap();
    std::fs::write(ws2.join("secret.txt"), "machine-2-different-secret").unwrap();

    let s1 = spawn(
        &["sh", "-c", "echo /ws1/ && cat in.txt > out.txt"],
        &["in.txt", "secret.txt"],
        &["out.txt"],
    );
    let s2 = spawn(
        &["sh", "-c", "echo /ws2/ && cat in.txt > out.txt"],
        &["in.txt", "secret.txt"],
        &["out.txt"],
    );

    let fb1 = counting();
    let r1 = runner(
        &server,
        true,
        &["--remote_download_outputs=all", &scrub_flag],
        fb1.clone(),
    );
    assert!(!r1.can_exec(&s1), "scrubbed spawn cannot execute remotely");
    let res1 = run(&r1, &s1, &ws1);
    assert_eq!(res1.status, SpawnStatus::Success);
    assert_eq!(
        fb1.n.load(Ordering::SeqCst),
        1,
        "scrubbed spawn ran locally"
    );
    assert_eq!(server.executions(), 0);
    assert!(r1.take_warnings().iter().any(|w| w.contains("scrubbed")));

    // Second workspace with different secret.txt and /ws2/ arg hits the remote cache!
    let fb2 = counting();
    let r2 = runner(
        &server,
        false,
        &["--remote_download_outputs=all", &scrub_flag],
        fb2.clone(),
    );
    let res2 = run(&r2, &s2, &ws2);
    assert_eq!(res2.runner_name, "remote cache hit");
    assert_eq!(fb2.n.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_to_string(ws2.join("out.txt")).unwrap(),
        "shared"
    );
}

#[cfg(unix)]
#[test]
fn bwob_materializes_symlink_chains_up_to_32_hops_and_rejects_loops() {
    let server = FakeReapiServer::new();
    server.set_executor(|ctx| {
        let d = ctx.server.put_blob(b"chain-payload");
        Ok(ActionResult {
            output_files: vec![OutputFile {
                path: "real.bin".into(),
                digest: Some(d),
                is_executable: true,
                ..Default::default()
            }],
            output_symlinks: vec![
                OutputSymlink {
                    path: "hop1.bin".into(),
                    target: "real.bin".into(),
                    node_properties: None,
                },
                OutputSymlink {
                    path: "hop2.bin".into(),
                    target: "hop1.bin".into(),
                    node_properties: None,
                },
            ],
            ..Default::default()
        })
    });
    let ws = tmp("sym-hops");
    std::fs::write(ws.join("i"), "x").unwrap();
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=minimal"],
        counting(),
    );
    let s = spawn(&["tool"], &["i"], &["real.bin", "hop1.bin", "hop2.bin"]);
    let res = run(&r, &s, &ws);
    assert_eq!(res.status, SpawnStatus::Success);
    assert!(!ws.join("real.bin").exists());
    assert!(ws
        .join("hop2.bin")
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());

    // Materializing `hop2.bin` follows `hop2.bin -> hop1.bin -> real.bin` and downloads `real.bin`!
    assert_eq!(r.materialize(&["hop2.bin".to_string()], &ws).unwrap(), 1);
    assert_eq!(
        std::fs::read_to_string(ws.join("real.bin")).unwrap(),
        "chain-payload"
    );

    // Self-looping symlink fails after 32 hops instead of infinite recursion.
    std::os::unix::fs::symlink("loop.bin", ws.join("loop.bin")).unwrap();
    let err = r.materialize(&["loop.bin".to_string()], &ws).unwrap_err();
    assert!(err.contains("Too many levels of symbolic links"), "{err}");
}

#[cfg(unix)]
#[test]
fn credential_helper_failure_aborts_spawn_even_in_remote_spawn_cache_mode() {
    let server = FakeReapiServer::new();
    let ws = tmp("cred-fail");
    std::fs::write(ws.join("i"), "x").unwrap();
    let bad_helper = ws.join("bad-helper.sh");
    std::fs::write(&bad_helper, "#!/bin/sh\necho 'auth broken' >&2\nexit 1\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bad_helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let creds: Arc<dyn crate::credentials::CallCredentialsProvider> =
        Arc::new(crate::credentials::CredentialHelperProvider::from_specs(
            &[bad_helper.to_string_lossy().into_owned()],
            None,
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(60),
        ));
    let ch = Arc::new(crate::grpc::Channel::with_config(
        server.connector(),
        crate::grpc::ChannelConfig {
            tls: false,
            max_connections: 1,
            max_concurrency_per_connection: 100,
            default_metadata: vec![],
            credentials: Some(creds),
            auth_uri: "grpc://fake.reapi.local:443".into(),
        },
    ));
    let client = Arc::new(crate::reapi_client::ReapiClient::new(
        ch,
        None,
        Default::default(),
    ));
    let opts = RemoteOptions::from_source(&options_from_args(&[])).unwrap();
    // Construct runner directly without pre-check so lookup_cache exercises credential helper failure.
    let mut no_check_opts = opts;
    no_check_opts.accept_cached = true;
    // check_compatibility itself also fails with CredentialHelper error:
    let init_err = RemoteSpawnRunner::new(no_check_opts, Some(client), counting())
        .err()
        .unwrap();
    assert!(init_err.contains("Credential helper"), "{init_err}");
}

#[test]
fn materialize_action_result_plants_cross_tree_and_dangling_directory_symlinks() {
    use crate::digest::DigestFn;

    let server = FakeReapiServer::new();
    server.set_executor(|ctx| {
        let leaf_dg = ctx.server.put_blob(b"from-out-b");

        // `out_a` has an intra-action cross-tree symlink `to_b -> ../out_b/sub` even though
        // `out_a` precedes `out_b` in `output_directories`.
        let dir_a_root = Directory {
            symlinks: vec![SymlinkNode {
                name: "to_b".into(),
                target: "../out_b/sub".into(),
                node_properties: None,
            }],
            ..Default::default()
        };
        let tree_a_dg = ctx.server.put_blob(
            &Tree {
                root: Some(dir_a_root),
                children: vec![],
            }
            .encode_to_vec(),
        );

        let dir_b_sub = Directory {
            files: vec![FileNode {
                name: "inside.txt".into(),
                digest: Some(leaf_dg),
                is_executable: false,
                node_properties: None,
            }],
            ..Default::default()
        };
        let dir_b_sub_dg = DigestFn::Sha256.digest(&dir_b_sub.encode_to_vec());
        let dir_b_root = Directory {
            directories: vec![DirectoryNode {
                name: "sub".into(),
                digest: Some(dir_b_sub_dg),
            }],
            ..Default::default()
        };
        let tree_b_dg = ctx.server.put_blob(
            &Tree {
                root: Some(dir_b_root),
                children: vec![dir_b_sub],
            }
            .encode_to_vec(),
        );

        Ok(ActionResult {
            exit_code: 0,
            output_directories: vec![
                OutputDirectory {
                    path: "out_a".into(),
                    tree_digest: Some(tree_a_dg),
                    ..Default::default()
                },
                OutputDirectory {
                    path: "out_b".into(),
                    tree_digest: Some(tree_b_dg),
                    ..Default::default()
                },
            ],
            // Populate both `output_symlinks` and `output_directory_symlinks` (like UploadManifest)
            // for `dangling_dir_sym -> future_dir`, plus a multi-hop chain `a_chain -> z_top_dir -> out_b/sub`.
            output_symlinks: vec![
                OutputSymlink {
                    path: "a_chain".into(),
                    target: "z_top_dir".into(),
                    node_properties: None,
                },
                OutputSymlink {
                    path: "z_top_dir".into(),
                    target: "out_b/sub".into(),
                    node_properties: None,
                },
                OutputSymlink {
                    path: "dangling_dir_sym".into(),
                    target: "future_dir".into(),
                    node_properties: None,
                },
                OutputSymlink {
                    path: "trailing_dir_sym".into(),
                    target: "future_dir_2/".into(),
                    node_properties: None,
                },
            ],
            output_directory_symlinks: vec![OutputSymlink {
                path: "dangling_dir_sym".into(),
                target: "future_dir".into(),
                node_properties: None,
            }],
            ..Default::default()
        })
    });

    let ws = tmp("xtree-dir-sym");
    std::fs::write(ws.join("i"), "x").unwrap();
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=all"],
        counting(),
    );
    let s = spawn(
        &["tool"],
        &["i"],
        &[
            "out_a",
            "out_b",
            "a_chain",
            "z_top_dir",
            "dangling_dir_sym",
            "trailing_dir_sym",
        ],
    );
    let res = LocalFileSystem::default();
    let exec_res = r
        .exec(&s, &PathFragment::create(&ws.to_string_lossy()), &res)
        .unwrap();
    assert_eq!(exec_res.status, SpawnStatus::Success);

    // 1. Cross-tree symlink `out_a/to_b -> ../out_b/sub` traverses as a directory.
    assert_eq!(
        std::fs::read_to_string(ws.join("out_a/to_b/inside.txt")).unwrap(),
        "from-out-b"
    );
    // 2. Multi-hop out-of-order top-level symlink chain `a_chain -> z_top_dir -> out_b/sub` traverses.
    assert_eq!(
        std::fs::read_to_string(ws.join("a_chain/inside.txt")).unwrap(),
        "from-out-b"
    );
    // 3. `dangling_dir_sym` and trailing-slash `trailing_dir_sym` were planted as directory symlinks
    // even though `future_dir` / `future_dir_2` did not exist yet; creating them afterwards makes
    // both traversable on Windows too.
    std::fs::create_dir_all(ws.join("future_dir")).unwrap();
    std::fs::write(ws.join("future_dir/later.txt"), "dangling-ok").unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.join("dangling_dir_sym/later.txt")).unwrap(),
        "dangling-ok"
    );
    std::fs::create_dir_all(ws.join("future_dir_2")).unwrap();
    std::fs::write(ws.join("future_dir_2/later2.txt"), "trailing-ok").unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.join("trailing_dir_sym/later2.txt")).unwrap(),
        "trailing-ok"
    );

    // 4. Re-uploading `out_a` via `tree_from_local_dir` normalizes `SymlinkNode.target` back to POSIX `/`.
    let mut blobs = BTreeMap::new();
    let reuploaded =
        crate::merkle::tree_from_local_dir(&ws.join("out_a"), DigestFn::Sha256, &mut blobs)
            .unwrap();
    let reuploaded_root = reuploaded.root.unwrap();
    if !reuploaded_root.symlinks.is_empty() {
        assert_eq!(reuploaded_root.symlinks.len(), 1);
        assert_eq!(reuploaded_root.symlinks[0].target, "../out_b/sub");
    } else {
        assert_eq!(reuploaded_root.directories.len(), 1);
    }

    let _ = crate::merkle::remove_existing_entry(&ws.join("a_chain"));
    let _ = crate::merkle::remove_existing_entry(&ws.join("z_top_dir"));
    let _ = crate::merkle::remove_existing_entry(&ws.join("dangling_dir_sym"));
    let _ = crate::merkle::remove_existing_entry(&ws.join("trailing_dir_sym"));
    let _ = crate::merkle::remove_existing_entry(&ws.join("out_a/to_b"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn require_cached_denies_uncached_actions() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("require_cached");
    std::fs::write(ws.join("i"), "x").unwrap();
    let s = spawn(&["upper", "i", "o"], &["i"], &["o"]);
    let r = runner(
        &server,
        true,
        &["--experimental_remote_require_cached"],
        counting(),
    );
    let res = run(&r, &s, &ws);
    assert_eq!(res.status, SpawnStatus::ExecutionDenied);
    assert_eq!(res.exit_code, 1);
    assert!(res
        .failure_message
        .unwrap()
        .contains("--experimental_remote_require_cached"));
    assert_eq!(server.request_count("Execute"), 0);

    // Once cached, the action is served without executing.
    let r2 = runner(&server, true, &[], counting());
    assert_eq!(run(&r2, &s, &ws).status, SpawnStatus::Success);
    let res = run(&r, &s, &ws);
    assert_eq!(res.status, SpawnStatus::Success);
    assert_eq!(res.runner_name, "remote cache hit");
}

#[test]
fn print_execution_messages_modes() {
    let ws = tmp("print_msgs");
    std::fs::write(ws.join("i"), "x").unwrap();
    for (mode, exit_code, expect) in [
        (None, 0, false),
        (None, 3, true),
        (Some("success"), 0, true),
        (Some("success"), 3, false),
        (Some("all"), 0, true),
    ] {
        let server = FakeReapiServer::new();
        server.set_executor(move |_| {
            Ok(ActionResult {
                exit_code,
                ..Default::default()
            })
        });
        server.set_execute_message("hello from server");
        let s = spawn(&["tool"], &["i"], &[]);
        let flag = mode.map(|m| format!("--remote_print_execution_messages={m}"));
        let args: Vec<&str> = flag.iter().map(String::as_str).collect();
        let r = runner(&server, true, &args, counting());
        let res = run(&r, &s, &ws);
        let printed = String::from_utf8_lossy(&res.stderr)
            .contains("Remote server execution message: hello from server\n");
        assert_eq!(printed, expect, "mode={mode:?} exit={exit_code}");
    }
}

#[test]
fn path_mapped_actions_hit_the_remote_cache_across_configurations() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("pathmap");
    for cfg in ["k8-fastbuild", "k8-opt"] {
        std::fs::create_dir_all(ws.join(format!("bazel-out/{cfg}/bin"))).unwrap();
        std::fs::write(ws.join(format!("bazel-out/{cfg}/bin/in.txt")), "same").unwrap();
    }
    let fb = counting();
    let r = runner(&server, true, &["--remote_download_outputs=all"], fb);
    let mapped = |cfg: &str| {
        let mut s = spawn(
            // `StrippingPathMapper` already rewrote the command line.
            &[
                "upper",
                "bazel-out/cfg/bin/in.txt",
                "bazel-out/cfg/bin/out.txt",
            ],
            &[&format!("bazel-out/{cfg}/bin/in.txt")],
            &[&format!("bazel-out/{cfg}/bin/out.txt")],
        );
        s.path_mapper = zel_sandbox::PathMapper::Stripping {
            output_root: PathFragment::create("bazel-out"),
        };
        s
    };
    let res = run(&r, &mapped("k8-fastbuild"), &ws);
    assert_eq!(
        res.status,
        SpawnStatus::Success,
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(res.runner_name, "remote");
    assert_eq!(
        std::fs::read_to_string(ws.join("bazel-out/k8-fastbuild/bin/out.txt")).unwrap(),
        "SAME"
    );
    assert!(
        !ws.join("bazel-out/cfg").exists(),
        "mapped paths exist only remotely"
    );
    // The other configuration maps to the identical action: no second execution.
    let res = run(&r, &mapped("k8-opt"), &ws);
    assert_eq!(res.runner_name, "remote cache hit");
    assert_eq!(
        std::fs::read_to_string(ws.join("bazel-out/k8-opt/bin/out.txt")).unwrap(),
        "SAME"
    );
    assert_eq!(server.executions(), 1);
    // A disk cache populated by one configuration serves the other (results are stored with
    // mapped output paths).
    let dc = tmp("pathmap-disk");
    let dcs = format!("--disk_cache={}", dc.display());
    let r_disk = runner(
        &server,
        true,
        &["--remote_download_outputs=all", &dcs],
        counting(),
    );
    std::fs::remove_file(ws.join("bazel-out/k8-fastbuild/bin/out.txt")).unwrap();
    assert_eq!(
        run(&r_disk, &mapped("k8-fastbuild"), &ws).runner_name,
        "remote cache hit"
    );
    std::fs::remove_file(ws.join("bazel-out/k8-opt/bin/out.txt")).unwrap();
    let disk_only = RemoteSpawnRunner::new(
        RemoteOptions::from_source(&options_from_args(&["--remote_download_outputs=all", &dcs]))
            .unwrap(),
        None,
        counting(),
    )
    .unwrap();
    assert_eq!(
        run(&disk_only, &mapped("k8-opt"), &ws).runner_name,
        "disk cache hit"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("bazel-out/k8-opt/bin/out.txt")).unwrap(),
        "SAME"
    );
}

#[cfg(unix)]
#[test]
fn download_symlink_template_links_instead_of_downloading() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("symlink_template");
    std::fs::write(ws.join("i"), "x").unwrap();
    let s = spawn(&["upper", "i", "o"], &["i"], &["o"]);
    let r = runner(
        &server,
        true,
        &[
            "--remote_download_outputs=all",
            "--remote_download_symlink_template=/cas/{hash}/{size_bytes}",
        ],
        counting(),
    );
    let res = run(&r, &s, &ws);
    assert_eq!(res.status, SpawnStatus::Success);
    let d = FakeReapiServer::new().put_blob(b"X");
    let target = std::fs::read_link(ws.join("o")).unwrap();
    assert_eq!(
        target.to_str().unwrap(),
        format!("/cas/{}/{}", d.hash, d.size_bytes)
    );
}

#[cfg(unix)]
#[test]
fn download_symlink_template_applies_to_lazy_materialization() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("symlink_template_lazy");
    std::fs::write(ws.join("i"), "x").unwrap();
    let s = spawn(&["upper", "i", "o"], &["i"], &["o"]);
    let r = runner(
        &server,
        true,
        &[
            "--remote_download_minimal",
            "--remote_download_symlink_template=/cas/{hash}/{size_bytes}",
        ],
        counting(),
    );
    run(&r, &s, &ws);
    assert!(!ws.join("o").exists());
    r.materialize(&["o".to_string()], &ws).unwrap();
    let d = FakeReapiServer::new().put_blob(b"X");
    assert_eq!(
        std::fs::read_link(ws.join("o")).unwrap().to_str().unwrap(),
        format!("/cas/{}/{}", d.hash, d.size_bytes)
    );
}

#[cfg(unix)]
#[test]
fn concurrent_path_mapped_spawns_with_one_action_key_are_deduplicated() {
    let server = FakeReapiServer::new();
    let ws = tmp("dedup");
    for cfg in ["k8-fastbuild", "k8-opt"] {
        std::fs::create_dir_all(ws.join(format!("bazel-out/{cfg}/bin"))).unwrap();
        std::fs::write(ws.join(format!("bazel-out/{cfg}/bin/in.txt")), "same").unwrap();
    }
    let fb = counting();
    let r = runner(
        &server,
        false,
        &["--remote_download_outputs=all"],
        fb.clone(),
    );
    let mapped = |cfg: &str| {
        let mut s = spawn(
            &[
                "sh",
                "-c",
                "sleep 0.4; for d in bazel-out/*/bin; do echo SAME > $d/out.txt; done",
            ],
            &[&format!("bazel-out/{cfg}/bin/in.txt")],
            &[&format!("bazel-out/{cfg}/bin/out.txt")],
        );
        s.path_mapper = zel_sandbox::PathMapper::Stripping {
            output_root: PathFragment::create("bazel-out"),
        };
        s
    };
    let (a, b) = (mapped("k8-fastbuild"), mapped("k8-opt"));
    let (ra, rb) = std::thread::scope(|sc| {
        let ha = sc.spawn(|| run(&r, &a, &ws));
        std::thread::sleep(std::time::Duration::from_millis(100));
        let hb = sc.spawn(|| run(&r, &b, &ws));
        (ha.join().unwrap(), hb.join().unwrap())
    });
    assert_eq!(
        fb.n.load(Ordering::SeqCst),
        1,
        "second spawn must not execute"
    );
    assert_eq!(ra.runner_name, "local");
    assert_eq!(rb.runner_name, "deduplicated");
    for cfg in ["k8-fastbuild", "k8-opt"] {
        assert_eq!(
            std::fs::read_to_string(ws.join(format!("bazel-out/{cfg}/bin/out.txt"))).unwrap(),
            "SAME\n"
        );
    }
}

#[cfg(unix)]
#[test]
fn local_execution_upload_records_execution_metadata_timestamps() {
    let server = FakeReapiServer::new();
    let ws = tmp("exec_metadata");
    std::fs::write(ws.join("i"), "x").unwrap();
    let s = spawn(&["sh", "-c", "sleep 0.05; echo r > o"], &["i"], &["o"]);
    let r = runner(&server, false, &[], counting());
    let res = run(&r, &s, &ws);
    assert!(res.wall_time_ms > 0);
    assert_eq!(server.ac_count(), 1);
    let ar = server.action_results().pop().unwrap();
    let m = ar.execution_metadata.expect("execution metadata");
    let (ws_ts, we_ts) = (
        m.execution_start_timestamp.unwrap(),
        m.execution_completed_timestamp.unwrap(),
    );
    assert_eq!(m.worker_start_timestamp.as_ref(), Some(&ws_ts));
    assert_eq!(m.worker_completed_timestamp.as_ref(), Some(&we_ts));
    let ms = |t: &Timestamp| t.seconds * 1000 + i64::from(t.nanos) / 1_000_000;
    assert_eq!(ms(&we_ts) - ms(&ws_ts), res.wall_time_ms as i64);
}

#[test]
fn mark_tool_inputs_adds_node_property_and_worker_key() {
    for enabled in [false, true] {
        let server = FakeReapiServer::new();
        let seen: Arc<std::sync::Mutex<Option<(Command, Directory)>>> =
            Arc::new(std::sync::Mutex::new(None));
        let seen2 = seen.clone();
        server.set_executor(move |ctx| {
            let root = Directory::decode(
                &ctx.server
                    .get_blob(ctx.action.input_root_digest.as_ref().unwrap())
                    .unwrap(),
            )
            .unwrap();
            *seen2.lock().unwrap() = Some((ctx.command.clone(), root));
            Ok(ActionResult::default())
        });
        let ws = tmp("tool_inputs");
        std::fs::write(ws.join("tool"), "t").unwrap();
        std::fs::write(ws.join("i"), "x").unwrap();
        std::fs::create_dir_all(ws.join("tdir")).unwrap();
        std::fs::write(ws.join("tdir/lib"), "l").unwrap();
        let mut s = spawn(&["tool", "--flag", "@i"], &["tool", "i", "tdir"], &["o"]);
        s.tool_inputs.push(PathFragment::create("tool"));
        s.tool_inputs.push(PathFragment::create("tdir"));
        s.execution_info
            .insert("supports-workers".into(), "1".into());
        s.execution_info
            .insert("requires-worker-protocol".into(), "json".into());
        let flags: &[&str] = if enabled {
            &["--experimental_remote_mark_tool_inputs"]
        } else {
            &[]
        };
        let r = runner(&server, true, flags, counting());
        let _ = run(&r, &s, &ws);
        let (cmd, root) = seen.lock().unwrap().clone().unwrap();
        let tool = root.files.iter().find(|f| f.name == "tool").unwrap();
        let other = root.files.iter().find(|f| f.name == "i").unwrap();
        let names: Vec<_> = cmd
            .platform
            .iter()
            .flat_map(|p| p.properties.iter().map(|p| p.name.as_str()))
            .collect();
        if enabled {
            let np = tool.node_properties.as_ref().expect("tool marked");
            assert_eq!(np.properties[0].name, "bazel_tool_input");
            assert!(other.node_properties.is_none());
            let lib = Directory::decode(
                &server
                    .get_blob(
                        root.directories
                            .iter()
                            .find(|d| d.name == "tdir")
                            .unwrap()
                            .digest
                            .as_ref()
                            .unwrap(),
                    )
                    .unwrap(),
            )
            .unwrap();
            assert!(
                lib.files[0].node_properties.is_some(),
                "children of directory tools are marked"
            );
            assert!(names.contains(&"persistentWorkerKey"), "{names:?}");
            assert!(names.contains(&"persistentWorkerProtocol"), "{names:?}");
        } else {
            assert!(tool.node_properties.is_none());
            assert!(!names.contains(&"persistentWorkerKey"));
        }
        let _ = std::fs::remove_dir_all(&ws);
    }
}

#[test]
fn lazy_metadata_lookups_by_directory_ignore_siblings_with_a_common_prefix() {
    let server = FakeReapiServer::new();
    install_upper(&server);
    let ws = tmp("lazy-prefix");
    std::fs::write(ws.join("a.txt"), "lazy").unwrap();
    let r = runner(
        &server,
        true,
        &["--remote_download_outputs=toplevel"],
        counting(),
    );
    let s1 = spawn(&["upper", "a.txt", "mid.txt"], &["a.txt"], &["mid.txt"]);
    assert_eq!(run(&r, &s1, &ws).status, SpawnStatus::Success);
    assert_eq!(r.pending_remote_outputs(), 1);
    // Paths that sort next to `mid.txt` (before and after the `mid.txt/` range) are not under it.
    for other in [
        "mid",
        "mid.tx",
        "mid.txt.bak",
        "mid.txt-",
        "mid.txt0",
        "zzz",
    ] {
        assert!(!r.is_pending_output(other), "{other}");
        assert!(r.remote_tree_entries(other).is_empty(), "{other}");
    }
    assert!(r.is_pending_output("mid.txt"));
    // A file has no children, however many other outputs there are.
    assert!(r.remote_tree_entries("mid.txt").is_empty());
    assert!(r.remote_file_entry("mid.txt").is_some());
    r.invalidate_outputs(&["mid.txt".to_string()]);
    assert_eq!(r.pending_remote_outputs(), 0);
    assert!(!r.is_pending_output("mid.txt"));
}

// --- Remote-only outputs carried from one build to the next ------------------------------------

/// The carried state is process-wide: tests that use it take turns.
static CARRY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn persisted(lease_ms: i64) -> BTreeMap<String, PersistedRemoteOutput> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    BTreeMap::from([(
        "out/a.o".to_string(),
        PersistedRemoteOutput {
            hash: "a".repeat(64),
            size_bytes: 3,
            executable: false,
            expires_at_ms: (now + lease_ms) as u64,
        },
    )])
}

fn carry_runner(server: &FakeReapiServer, args: &[&str]) -> RemoteSpawnRunner {
    runner(server, true, args, counting())
}

#[test]
fn remote_only_outputs_carry_to_the_next_build() {
    let _g = CARRY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    clear_carried_remote_outputs();
    let server = FakeReapiServer::new();
    let ws = tmp("carry-basic");
    let first = carry_runner(&server, &[]);
    assert_eq!(first.restore_remote_outputs(&persisted(3_600_000)), 1);
    first.carry_outputs(&ws, true);
    let second = carry_runner(&server, &[]);
    assert_eq!(second.adopt_carried_outputs(&ws), 1);
    assert!(second.is_pending_output("out/a.o"));
    assert_eq!(
        second.remote_file_entry("out/a.o").map(|(h, _)| h),
        Some("a".repeat(64))
    );
    // The same state is not handed out twice: a build that never finishes leaves nothing.
    let third = carry_runner(&server, &[]);
    assert_eq!(third.adopt_carried_outputs(&ws), 0);
    assert_eq!(third.pending_remote_outputs(), 0);
}

#[test]
fn per_command_options_do_not_change_the_carry_scope() {
    let _g = CARRY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    clear_carried_remote_outputs();
    let server = FakeReapiServer::new();
    let ws = tmp("carry-per-command");
    let mut first = carry_runner(&server, &[]);
    first.opts.build_request_id = Some("request-1".to_string());
    assert_eq!(first.restore_remote_outputs(&persisted(3_600_000)), 1);
    first.carry_outputs(&ws, true);
    let mut second = carry_runner(&server, &[]);
    second.opts.build_request_id = Some("request-2".to_string());
    assert_eq!(second.adopt_carried_outputs(&ws), 1);
}

#[test]
fn carried_outputs_are_dropped_when_unsure() {
    let _g = CARRY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let server = FakeReapiServer::new();
    let ws = tmp("carry-drop");
    let seed = |args: &[&str]| {
        let r = carry_runner(&server, args);
        assert_eq!(r.restore_remote_outputs(&persisted(3_600_000)), 1);
        r
    };
    // A failed build carries nothing.
    seed(&[]).carry_outputs(&ws, false);
    assert_eq!(carry_runner(&server, &[]).adopt_carried_outputs(&ws), 0);
    // A different output base.
    seed(&[]).carry_outputs(&ws, true);
    let other_ws = tmp("carry-drop-other");
    assert_eq!(
        carry_runner(&server, &[]).adopt_carried_outputs(&other_ws),
        0
    );
    // Different remote options (instance name, TTL).
    seed(&[]).carry_outputs(&ws, true);
    assert_eq!(
        carry_runner(&server, &["--remote_instance_name=other"]).adopt_carried_outputs(&ws),
        0
    );
    seed(&[]).carry_outputs(&ws, true);
    assert_eq!(
        carry_runner(&server, &["--experimental_remote_cache_ttl=1m"]).adopt_carried_outputs(&ws),
        0
    );
    // `clean`.
    seed(&[]).carry_outputs(&ws, true);
    clear_carried_remote_outputs();
    assert_eq!(carry_runner(&server, &[]).adopt_carried_outputs(&ws), 0);
    // An expired lease is not adopted.
    let r = carry_runner(&server, &[]);
    assert_eq!(r.restore_remote_outputs(&persisted(400)), 1);
    r.carry_outputs(&ws, true);
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(carry_runner(&server, &[]).adopt_carried_outputs(&ws), 0);
}

#[test]
fn carried_outputs_do_not_override_what_the_build_already_knows() {
    let _g = CARRY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    clear_carried_remote_outputs();
    let server = FakeReapiServer::new();
    let ws = tmp("carry-existing");
    let first = carry_runner(&server, &[]);
    first.restore_remote_outputs(&persisted(3_600_000));
    first.carry_outputs(&ws, true);
    let second = carry_runner(&server, &[]);
    // An action that reran in this build and produced new metadata for the path keeps it.
    let mut newer = persisted(3_600_000);
    newer.get_mut("out/a.o").unwrap().hash = "b".repeat(64);
    second.restore_remote_outputs(&newer);
    assert_eq!(second.adopt_carried_outputs(&ws), 0);
    assert_eq!(
        second.remote_file_entry("out/a.o").map(|(h, _)| h),
        Some("b".repeat(64))
    );
    // And invalidating the outputs of a rerun action forgets what was carried.
    let third = carry_runner(&server, &[]);
    first.carry_outputs(&ws, true);
    assert_eq!(third.adopt_carried_outputs(&ws), 1);
    third.invalidate_outputs(&["out/a.o".to_string()]);
    assert!(!third.is_pending_output("out/a.o"));
}

#[test]
fn what_a_spawn_writes_is_digested_again_for_the_next_one() {
    // The first spawn's output `out` is an input of the second; the second sees what the first
    // wrote even though a digest of an earlier `out` was remembered.
    let ws = tmp("forget-outputs");
    let dc = tmp("forget-outputs-dc");
    std::fs::write(ws.join("seed"), "s").unwrap();
    let opts = RemoteOptions::from_source(&options_from_args(&[
        "--remote_download_outputs=all",
        &format!("--disk_cache={}", dc.display()),
    ]))
    .unwrap();
    let r = RemoteSpawnRunner::new(opts, None, counting()).unwrap();
    let make = |text: &str| {
        spawn(
            &["sh", "-c", &format!("echo {text} > out")],
            &["seed"],
            &["out"],
        )
    };
    let read = spawn(&["sh", "-c", "cp out copy"], &["out"], &["copy"]);
    assert_eq!(run(&r, &make("one"), &ws).runner_name, "local");
    assert_eq!(run(&r, &read, &ws).runner_name, "local");
    assert_eq!(std::fs::read_to_string(ws.join("copy")).unwrap(), "one\n");
    // `out` is rewritten by a spawn (a different command line, so it is not a cache hit).
    assert_eq!(run(&r, &make("two"), &ws).runner_name, "local");
    std::fs::remove_file(ws.join("copy")).unwrap();
    assert_eq!(
        run(&r, &read, &ws).runner_name,
        "local",
        "inputs changed, so no cache hit"
    );
    assert_eq!(std::fs::read_to_string(ws.join("copy")).unwrap(), "two\n");
}

#[cfg(unix)]
#[test]
fn an_input_reached_through_a_link_follows_what_a_spawn_wrote_at_its_target() {
    let ws = tmp("alias-inputs");
    let dc = tmp("alias-inputs-dc");
    std::fs::create_dir_all(ws.join("real")).unwrap();
    std::os::unix::fs::symlink("real", ws.join("alias")).unwrap();
    std::fs::write(ws.join("real/f"), "old").unwrap();
    let opts = RemoteOptions::from_source(&options_from_args(&[
        "--remote_download_outputs=all",
        &format!("--disk_cache={}", dc.display()),
    ]))
    .unwrap();
    let r = RemoteSpawnRunner::new(opts, None, counting()).unwrap();
    let read_file = spawn(&["sh", "-c", "cp alias/f copy1"], &["alias/f"], &["copy1"]);
    let read_dir = spawn(&["sh", "-c", "cp alias/f copy2"], &["alias"], &["copy2"]);
    assert_eq!(run(&r, &read_file, &ws).runner_name, "local");
    assert_eq!(run(&r, &read_dir, &ws).runner_name, "local");
    let write = spawn(&["sh", "-c", "echo new > real/f"], &[], &["real/f"]);
    assert_eq!(run(&r, &write, &ws).runner_name, "local");
    std::fs::remove_file(ws.join("copy1")).unwrap();
    std::fs::remove_file(ws.join("copy2")).unwrap();
    // New contents, so neither is a cache hit of the earlier run.
    assert_eq!(run(&r, &read_file, &ws).runner_name, "local");
    assert_eq!(run(&r, &read_dir, &ws).runner_name, "local");
    assert_eq!(std::fs::read_to_string(ws.join("copy1")).unwrap(), "new\n");
    assert_eq!(std::fs::read_to_string(ws.join("copy2")).unwrap(), "new\n");
}
