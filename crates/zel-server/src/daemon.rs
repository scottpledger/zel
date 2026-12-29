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

//! Persistent `CommandServer` daemon speaking the real Bazel `command_server.CommandServer` gRPC
//! protocol (`Run` / `Ping` / `Cancel`) over HTTP/2 (h2c) on a loopback TCP port, using the pure
//! Rust stack in `zel-remote`.  Mirrors `GrpcServerImpl.java` / `CommandManager.java` /
//! `BlazeCommandDispatcher` command locking.

use crate::ServerRuntime;
use std::collections::HashMap;
use std::io;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use zel_proto::command_server::{
    CancelRequest, CancelResponse, PingRequest, PingResponse, RunRequest, RunResponse,
    TerminalSizeRequest, TerminalSizeResponse,
};
use zel_proto::failure_details::{
    Category, CommandCode, FailureDetail, GrpcServerCode, InterruptedCode,
};
use zel_remote::grpc::{frame_message, percent_encode, MessageParser};
use zel_remote::hpack::Header;
use zel_remote::http2::{Conn, Event, LocalSettings, Stream};
use zel_remote::transport::Transport;
use zel_util::ExitCode;

pub const SERVICE: &str = "/command_server.CommandServer/";

/// Chunk size for streamed stdout/stderr (`RunResponse.standard_output`).
const OUTPUT_CHUNK: usize = 8192;

/// Daemon configuration (from the server startup options).
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub request_cookie: String,
    pub response_cookie: String,
    /// `--max_idle_secs`; 0 means never shut down.
    pub max_idle_secs: u64,
    /// `--shutdown_on_low_sys_mem`: exit when idle and the system is low on free memory.
    pub shutdown_on_low_sys_mem: bool,
    /// `--idle_server_tasks`: housekeeping while idle (dropping the in-memory action cache
    /// once the server has been idle for a while, the native analog of the idle GC).
    pub idle_server_tasks: bool,
}

struct Daemon {
    rt: Arc<ServerRuntime>,
    cfg: DaemonConfig,
    /// Description of the client currently holding the command lock (`pid=N`).
    current: Mutex<Option<String>>,
    cv: Condvar,
    cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    sinks: Mutex<HashMap<String, Arc<crate::live::LiveSink>>>,
    next_id: AtomicU64,
    last_activity: Mutex<Instant>,
    activity_epoch: AtomicU64,
    active_connections: AtomicUsize,
    active_gc_cancel: Mutex<Option<Arc<AtomicBool>>>,
    running: Mutex<usize>,
    shutdown: AtomicBool,
    /// Cancel flag of the running command when it was started with `RunRequest.preemptible`
    /// (`CommandManager.preemptEligibleCommands`).
    preemptible: Mutex<Option<Arc<AtomicBool>>>,
    /// Set by the `PidFileWatcher` thread once `server.pid.txt` no longer names this server.
    pid_lost: AtomicBool,
}

/// Returned by [`serve_grpc`] when `server.pid.txt` vanished or no longer names this server
/// (`PidFileWatcher`): the caller must exit with `BLAZE_INTERNAL_ERROR` (37) and must not touch
/// the status files, which now belong to somebody else.
#[derive(Debug)]
pub struct PidFileLost;

impl std::fmt::Display for PidFileLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "server.pid.txt is missing or does not match this server's pid"
        )
    }
}

impl std::error::Error for PidFileLost {}

impl Daemon {
    /// Interrupts the running command if it is preemptible (a new command arrived).
    fn preempt_eligible_commands(&self) {
        if let Some(flag) = self.preemptible.lock().unwrap().as_ref() {
            flag.store(true, Ordering::SeqCst);
            // Even when the flag was already set (e.g. the client disconnected), the command's
            // spawns may still be in flight.
            zel_sandbox::process_wrapper::request_global_cancel();
        }
    }
}

/// RAII guard tracking an accepted client transport or in-flight RPC stream so idle background
/// tasks (such as disk cache GC) never start while a client is connecting, handshaking, or running.
struct ActiveConnGuard {
    daemon: Arc<Daemon>,
}

impl ActiveConnGuard {
    fn enter(daemon: &Arc<Daemon>) -> Self {
        daemon.active_connections.fetch_add(1, Ordering::SeqCst);
        Self {
            daemon: Arc::clone(daemon),
        }
    }
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.daemon
            .active_connections
            .fetch_sub(1, Ordering::SeqCst);
    }
}

impl Daemon {
    fn touch(&self) {
        *self.last_activity.lock().unwrap() = Instant::now();
        self.activity_epoch.fetch_add(1, Ordering::SeqCst);
    }

    fn cancel_disk_cache_gc(&self) {
        if let Some(flag) = self.active_gc_cancel.lock().unwrap().as_ref() {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

struct ActiveDiskCacheGc {
    cancel: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

fn run_repo_contents_cache_gc_task(
    cfg: &zel_bzlmod::repo_contents_cache::IdleGcConfig,
    cancel: &AtomicBool,
    output_base: &std::path::Path,
    server_pid: u32,
) -> bool {
    let started = Instant::now();
    let cache = zel_bzlmod::repo_contents_cache::RepoContentsCache::new(&cfg.cache_path);
    let mut skipped = false;
    let msg = match cache.run_gc_cancellable(cfg.max_age, Some(cancel)) {
        Ok(outcome) => {
            use zel_bzlmod::repo_contents_cache::GcOutcome;
            skipped = outcome == GcOutcome::Skipped;
            let status = match outcome {
                GcOutcome::Completed => "completed",
                GcOutcome::Cancelled => "cancelled",
                GcOutcome::Skipped => "skipped (cache busy or absent)",
            };
            format!(
                "I Repo contents cache GC of {} {} in {:.3}s.",
                cfg.cache_path.display(),
                status,
                started.elapsed().as_secs_f64()
            )
        }
        Err(e) => format!(
            "W Repo contents cache GC of {} failed: {e}",
            cfg.cache_path.display()
        ),
    };
    let _ = zel_exec::layout::append_server_log(
        output_base,
        server_pid,
        zel_exec::layout::server_start_secs(),
        &msg,
    );
    skipped
}

fn run_disk_cache_gc_task(
    cfg: &crate::exec_phase::DiskCacheGcTaskConfig,
    cancel: &AtomicBool,
    output_base: &str,
    server_pid: u32,
) {
    let started = Instant::now();
    let dc = zel_remote::disk_cache::DiskCache::for_gc(&cfg.root, cfg.digest_fn);
    match dc.garbage_collect_cancellable(&cfg.policy, Some(cancel)) {
        Ok(stats) if stats.skipped_locked => {
            let _ = zel_exec::layout::append_server_log(
                std::path::Path::new(output_base),
                server_pid,
                zel_exec::layout::server_start_secs(),
                "I Disk cache GC skipped: another process holds gc.lock.",
            );
        }
        Ok(stats) => {
            let status = if cancel.load(Ordering::SeqCst) {
                "cancelled"
            } else {
                "completed"
            };
            let _ = zel_exec::layout::append_server_log(
                std::path::Path::new(output_base),
                server_pid,
                zel_exec::layout::server_start_secs(),
                &format!(
                    "I Disk cache GC {status} in {:.3}s: deleted {} entries ({} bytes), remaining {} entries ({} bytes).",
                    started.elapsed().as_secs_f64(),
                    stats.deleted_entries,
                    stats.deleted_bytes,
                    stats.remaining_entries,
                    stats.remaining_bytes,
                ),
            );
        }
        Err(e) => {
            let _ = zel_exec::layout::append_server_log(
                std::path::Path::new(output_base),
                server_pid,
                zel_exec::layout::server_start_secs(),
                &format!("W Disk cache GC failed: {e}"),
            );
        }
    }
}

fn header<'a>(h: &'a [Header], name: &str) -> Option<&'a str> {
    h.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn send_ok_headers(st: &Stream) -> io::Result<()> {
    st.send_headers(
        &[
            (":status".into(), "200".into()),
            ("content-type".into(), "application/grpc".into()),
        ],
        false,
    )
}

fn finish_ok(st: &Stream) -> io::Result<()> {
    st.send_headers(&[("grpc-status".into(), "0".into())], true)
}

fn finish_err(st: &Stream, code: i32, msg: &str) -> io::Result<()> {
    st.send_headers(
        &[
            (":status".into(), "200".into()),
            ("content-type".into(), "application/grpc".into()),
            ("grpc-status".into(), code.to_string()),
            ("grpc-message".into(), percent_encode(msg)),
        ],
        true,
    )
}

fn send_msg(st: &Stream, bytes: &[u8]) -> io::Result<()> {
    st.send_data(&frame_message(bytes), false, None)
}

/// Serves one accepted transport on a background thread.
fn serve_transport(d: &Arc<Daemon>, t: Transport) {
    let d = Arc::clone(d);
    let conn_guard = ActiveConnGuard::enter(&d);
    let _ = std::thread::Builder::new()
        .name("zel-grpc-conn".into())
        .spawn(move || {
            let _conn_guard = conn_guard;
            let Ok((conn, rx)) = Conn::server_from(t, LocalSettings::default()) else {
                return;
            };
            while let Ok(stream) = rx.recv() {
                let d = Arc::clone(&d);
                let stream_guard = ActiveConnGuard::enter(&d);
                let _ = std::thread::spawn(move || {
                    let _stream_guard = stream_guard;
                    let _ = handle_stream(&d, stream);
                });
            }
            // Peer went away: release the socket instead of leaving it in CLOSE_WAIT.
            conn.close();
        });
}

fn handle_stream(d: &Arc<Daemon>, st: Stream) -> io::Result<()> {
    let mut headers: Vec<Header> = Vec::new();
    let mut parser = MessageParser::default();
    let mut msgs: Vec<Vec<u8>> = Vec::new();
    loop {
        match st.recv(None)? {
            Event::Headers(h) => headers = h,
            Event::Data(data) => {
                parser.push(&data);
                while let Ok(Some(m)) = parser.next() {
                    msgs.push(m);
                }
            }
            Event::End => break,
            Event::Trailers(_) => {}
            Event::Reset(_) => return Ok(()),
        }
    }
    let path = header(&headers, ":path").unwrap_or("").to_string();
    let first = msgs.first().cloned().unwrap_or_default();
    d.touch();
    let r = match path.strip_prefix(SERVICE) {
        Some("Ping") => handle_ping(d, &st, &first),
        Some("Cancel") => handle_cancel(d, &st, &first),
        Some("UpdateTerminalSize") => handle_update_terminal_size(d, &st, &first),
        Some("Run") => handle_run(d, &st, &first),
        _ => finish_err(&st, 12, &format!("unknown method {path}")),
    };
    d.touch();
    r
}

fn handle_ping(d: &Daemon, st: &Stream, payload: &[u8]) -> io::Result<()> {
    let Ok(req) = PingRequest::decode(payload) else {
        return finish_err(st, 3, "bad PingRequest");
    };
    if req.cookie != d.cfg.request_cookie {
        return finish_err(st, 7, "bad cookie");
    }
    send_ok_headers(st)?;
    let resp = PingResponse {
        cookie: d.cfg.response_cookie.clone(),
    };
    send_msg(st, &resp.encode_to_vec())?;
    finish_ok(st)
}

fn handle_cancel(d: &Daemon, st: &Stream, payload: &[u8]) -> io::Result<()> {
    let Ok(req) = CancelRequest::decode(payload) else {
        return finish_err(st, 3, "bad CancelRequest");
    };
    if req.cookie != d.cfg.request_cookie {
        return finish_err(st, 7, "bad cookie");
    }
    if let Some(flag) = d.cancels.lock().unwrap().get(&req.command_id) {
        flag.store(true, Ordering::SeqCst);
        // `BlazeCommandDispatcher`: the running command's thread is interrupted; spawns in flight die.
        zel_sandbox::process_wrapper::request_global_cancel();
    }
    d.cv.notify_all();
    send_ok_headers(st)?;
    send_msg(
        st,
        &CancelResponse {
            cookie: d.cfg.response_cookie.clone(),
        }
        .encode_to_vec(),
    )?;
    finish_ok(st)
}

fn handle_update_terminal_size(d: &Daemon, st: &Stream, payload: &[u8]) -> io::Result<()> {
    let Ok(req) = TerminalSizeRequest::decode(payload) else {
        return finish_err(st, 3, "bad TerminalSizeRequest");
    };
    if req.cookie != d.cfg.request_cookie {
        return finish_err(st, 7, "bad cookie");
    }
    if req.columns > 0 {
        let cols = req.columns as usize;
        let rows = req.rows.max(0) as usize;
        let sink = d.sinks.lock().unwrap().get(&req.command_id).cloned();
        let ui_width = if let Some(sink) = sink {
            sink.notify_terminal_size_changed(cols, rows);
            sink.ui_terminal_width()
        } else {
            None
        };
        *d.rt.last_terminal_size.lock().unwrap() = Some(crate::TerminalSizeUpdate {
            command_id: req.command_id,
            columns: cols,
            rows,
            ui_width,
        });
    }
    send_ok_headers(st)?;
    send_msg(
        st,
        &TerminalSizeResponse {
            cookie: d.cfg.response_cookie.clone(),
        }
        .encode_to_vec(),
    )?;
    finish_ok(st)
}

fn run_response(d: &Daemon, id: &str) -> RunResponse {
    RunResponse {
        cookie: d.cfg.response_cookie.clone(),
        command_id: id.to_string(),
        ..Default::default()
    }
}

fn final_failure(d: &Daemon, id: &str, code: ExitCode, msg: &str, cat: Category) -> RunResponse {
    RunResponse {
        finished: true,
        exit_code: code.numeric_exit_code(),
        failure_detail: Some(FailureDetail::new(msg, cat)),
        ..run_response(d, id)
    }
}

fn handle_run(d: &Arc<Daemon>, st: &Stream, payload: &[u8]) -> io::Result<()> {
    let req = match RunRequest::decode(payload) {
        Ok(r) => r,
        Err(e) => return finish_err(st, 3, &format!("bad RunRequest: {e}")),
    };
    send_ok_headers(st)?;
    if req.cookie != d.cfg.request_cookie {
        let bad = RunResponse {
            cookie: d.cfg.response_cookie.clone(),
            finished: true,
            exit_code: ExitCode::LOCAL_ENVIRONMENTAL_ERROR.numeric_exit_code(),
            failure_detail: Some(FailureDetail::new(
                "Invalid RunRequest: bad cookie",
                Category::GrpcServer(GrpcServerCode::BadCookie),
            )),
            ..Default::default()
        };
        send_msg(st, &bad.encode_to_vec())?;
        return finish_ok(st);
    }

    let id = format!(
        "{}-{}",
        d.rt.server_pid,
        d.next_id.fetch_add(1, Ordering::SeqCst)
    );
    let cancel = Arc::new(AtomicBool::new(false));
    let sink = Arc::new(crate::live::LiveSink::default());
    d.cancels
        .lock()
        .unwrap()
        .insert(id.clone(), Arc::clone(&cancel));
    d.sinks
        .lock()
        .unwrap()
        .insert(id.clone(), Arc::clone(&sink));
    // First message announces the command id (`GrpcServerImpl.run`).
    if let Err(e) = send_msg(st, &run_response(d, &id).encode_to_vec()) {
        d.cancels.lock().unwrap().remove(&id);
        d.sinks.lock().unwrap().remove(&id);
        return Err(e);
    }

    *d.running.lock().unwrap() += 1;
    d.cancel_disk_cache_gc();
    let ran = AtomicBool::new(false);
    let result = run_locked(d, st, &req, &id, &cancel, &sink, &ran);
    d.cancels.lock().unwrap().remove(&id);
    d.sinks.lock().unwrap().remove(&id);
    *d.running.lock().unwrap() -= 1;
    d.touch();
    // A requested shutdown (e.g. async expunge) completes whether or not the response (or the
    // stream) survives.
    // Only the handler that actually ran the command (it holds the lock, so it is the one that
    // requested the shutdown) completes it.
    if ran.load(Ordering::SeqCst) && d.rt.shutdown_requested.load(Ordering::SeqCst) {
        d.shutdown.store(true, Ordering::SeqCst);
    }
    let (final_resp, shut) = match result {
        Ok(v) => v,
        Err(e) => {
            let _ = finish_err(st, 13, &e.to_string());
            return Err(e);
        }
    };
    send_msg(st, &final_resp.encode_to_vec())?;
    if shut {
        d.shutdown.store(true, Ordering::SeqCst);
    }
    finish_ok(st)
}

/// Takes the server-wide command lock exactly like `BlazeCommandDispatcher.execExclusively`, runs
/// the command on a worker thread (so Cancel / RST_STREAM can interrupt the wait) and streams
/// the output back.  Returns the final response and whether the server must shut down.
fn run_locked(
    d: &Arc<Daemon>,
    st: &Stream,
    req: &RunRequest,
    id: &str,
    cancel: &Arc<AtomicBool>,
    sink: &Arc<crate::live::LiveSink>,
    ran: &AtomicBool,
) -> io::Result<(RunResponse, bool)> {
    let desc = if req.client_description.is_empty() {
        "unknown".to_string()
    } else {
        req.client_description.clone()
    };
    let interrupted = |d: &Daemon| {
        let mut r = final_failure(
            d,
            id,
            ExitCode::INTERRUPTED,
            "Build interrupted",
            Category::Interrupted(InterruptedCode::Interrupted),
        );
        r.standard_error = b"Build interrupted\n".to_vec();
        r
    };
    // ---- lock acquisition
    {
        let timeout: Option<Duration> = if req.block_for_lock {
            None
        } else {
            Some(Duration::ZERO)
        };
        let mut announced = String::new();
        let mut cur = d.current.lock().unwrap();
        while let Some(other) = cur.clone() {
            if cancel.load(Ordering::SeqCst) {
                return Ok((interrupted(d), false));
            }
            // The client may give up while it waits for the lock.
            match st.recv(Some(Instant::now())) {
                Ok(Event::Reset(_)) => {
                    cancel.store(true, Ordering::SeqCst);
                    return Ok((interrupted(d), false));
                }
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                Err(_) => {
                    cancel.store(true, Ordering::SeqCst);
                    return Ok((interrupted(d), false));
                }
                _ => {}
            }
            // Only a waiter whose client is still connected may preempt the running command.
            if req.block_for_lock {
                d.preempt_eligible_commands();
            }
            if timeout == Some(Duration::ZERO) {
                let msg = format!("Another command ({other}) is running. Exiting immediately.");
                let mut r = final_failure(
                    d,
                    id,
                    ExitCode::LOCK_HELD_NOBLOCK_FOR_LOCK,
                    &msg,
                    Category::Command(CommandCode::AnotherCommandRunning),
                );
                r.standard_error = format!("{msg}\n").into_bytes();
                return Ok((r, false));
            }
            let wait = Duration::from_millis(500);
            if announced != other {
                let m = format!(
                    "Another command ({other}) is running. Waiting for it to complete on the \
                     server (server_pid={})...\n",
                    d.rt.server_pid
                );
                let mut r = run_response(d, id);
                r.standard_error = m.into_bytes();
                send_msg(st, &r.encode_to_vec())?;
                announced = other;
            }
            cur = d.cv.wait_timeout(cur, wait).unwrap().0;
        }
        // A reset / cancel that arrived while we waited must not claim the lock.
        if cancel.load(Ordering::SeqCst) {
            return Ok((interrupted(d), false));
        }
        match st.recv(Some(Instant::now())) {
            Ok(Event::Reset(_)) => {
                cancel.store(true, Ordering::SeqCst);
                return Ok((interrupted(d), false));
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => {
                cancel.store(true, Ordering::SeqCst);
                return Ok((interrupted(d), false));
            }
            _ => {}
        }
        *cur = Some(desc);
        *d.preemptible.lock().unwrap() = req.preemptible.then(|| Arc::clone(cancel));
        zel_sandbox::process_wrapper::clear_global_cancel();
        ran.store(true, Ordering::SeqCst);
    }

    // ---- run
    struct CommandLockGuard(Arc<Daemon>);
    impl Drop for CommandLockGuard {
        fn drop(&mut self) {
            *self.0.preemptible.lock().unwrap() = None;
            *self.0.current.lock().unwrap() = None;
            self.0.cv.notify_all();
        }
    }

    let (tx, rx) = mpsc::channel::<RunResponse>();
    {
        let sink = Arc::clone(sink);
        let d2 = Arc::clone(d);
        let req2 = req.clone();
        // Starlark analysis (e.g. `@rules_shell` under `--instrument_test_targets`) recurses deeply: the command
        // thread gets a large stack instead of the 2 MiB default. On Windows, `CreateThread` eagerly commits
        // `stack_size` bytes from the pagefile, so cap it to 16 MiB there.
        #[cfg(unix)]
        const COMMAND_STACK_BYTES: usize = 512 << 20;
        #[cfg(not(unix))]
        const COMMAND_STACK_BYTES: usize = 16 << 20;
        std::thread::Builder::new()
            .name("zel-command".into())
            .stack_size(COMMAND_STACK_BYTES)
            .spawn(move || {
                let _guard = CommandLockGuard(Arc::clone(&d2));
                crate::live::set_current(Some(sink));
                let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if req2.arg.iter().any(|a| a == b"--test_force_command_panic")
                        || std::env::var("ZEL_TEST_FORCE_PANIC").is_ok()
                    {
                        panic!("test forced command panic");
                    }
                    let resp = d2.rt.dispatch_command(&req2, &d2.cfg.response_cookie);
                    // Early failures return before the command writes its log: record their
                    // output now (no-op once the log was finished normally).
                    let _ = crate::live::finish_command_log(
                        &resp.standard_error,
                        &resp.standard_output,
                    );
                    resp
                }));
                crate::live::set_current(None);
                match panic_res {
                    Ok(resp) => {
                        let _ = tx.send(resp);
                    }
                    Err(err) => {
                        let msg = if let Some(s) = err.downcast_ref::<&str>() {
                            format!("command panicked: {s}")
                        } else if let Some(s) = err.downcast_ref::<String>() {
                            format!("command panicked: {s}")
                        } else {
                            "command thread panicked".to_string()
                        };
                        let mut resp = final_failure(
                            &d2,
                            "panic",
                            ExitCode::BLAZE_INTERNAL_ERROR,
                            &msg,
                            Category::Command(CommandCode::CommandFailureUnknown),
                        );
                        resp.standard_error = format!("INTERNAL ERROR: {msg}\n").into_bytes();
                        let _ = tx.send(resp);
                    }
                }
            })?;
    }
    let mut cancelled_at: Option<Instant> = None;
    let mut out = loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(r) => break r,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Ok((
                    final_failure(
                        d,
                        id,
                        ExitCode::BLAZE_INTERNAL_ERROR,
                        "command thread panicked",
                        Category::Command(CommandCode::CommandFailureUnknown),
                    ),
                    false,
                ));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        // Live streaming of whatever the command's UI produced so far.
        let (so, se) = sink.drain();
        for (c, is_err) in [(se, true), (so, false)] {
            for chunk in c.chunks(OUTPUT_CHUNK) {
                let mut r = run_response(d, id);
                if is_err {
                    r.standard_error = chunk.to_vec();
                } else {
                    r.standard_output = chunk.to_vec();
                }
                send_msg(st, &r.encode_to_vec())?;
            }
        }
        if cancel.load(Ordering::SeqCst) {
            // `Cancel`: spawns in flight were signalled; keep waiting for the command thread to
            // unwind and release the command lock rather than returning early while the lock is
            // still held. Log once if cancellation takes longer than 10s.
            let newly_cancelled = cancelled_at.is_none();
            let since = *cancelled_at.get_or_insert_with(Instant::now);
            if !newly_cancelled && since.elapsed() > Duration::from_secs(10) {
                let _ = zel_exec::layout::append_server_log(
                    std::path::Path::new(d.rt.dirs.output_base.path_string()),
                    d.rt.server_pid,
                    zel_exec::layout::server_start_secs(),
                    "W Cancelled command is still unwinding after 10s; waiting for command lock release.",
                );
                cancelled_at = Some(Instant::now());
            }
            // Still detect if the client itself disconnects while waiting for unwind.
            match st.recv(Some(Instant::now())) {
                Ok(Event::Reset(_)) => return Ok((interrupted(d), false)),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                Err(_) => return Ok((interrupted(d), false)),
                _ => {}
            }
            continue;
        }
        // A client that dies / cancels resets the Run stream.
        match st.recv(Some(Instant::now())) {
            Ok(Event::Reset(_)) => {
                cancel.store(true, Ordering::SeqCst);
                return Ok((interrupted(d), false));
            }
            // No event within the (immediate) deadline: the client is still waiting.
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            // Connection gone: the client died, treat like cancellation.
            Err(_) => {
                cancel.store(true, Ordering::SeqCst);
                return Ok((interrupted(d), false));
            }
            _ => {}
        }
    };
    d.touch();
    if cancel.load(Ordering::SeqCst) || cancelled_at.is_some() {
        out.exit_code = ExitCode::INTERRUPTED.numeric_exit_code();
        // The killed spawn's error is not reported by Bazel (`build interrupted` is the only error).
        let text = String::from_utf8_lossy(&out.standard_error).into_owned();
        out.standard_error = text
            .split_inclusive('\n')
            .filter(|l| l.trim_end() != "ERROR: spawn cancelled")
            .collect::<String>()
            .into_bytes();
    }

    // ---- stream output in chunks, then the terminal message
    let stdout = std::mem::take(&mut out.standard_output);
    let stderr = std::mem::take(&mut out.standard_error);
    for c in stderr.chunks(OUTPUT_CHUNK) {
        let mut r = run_response(d, id);
        r.standard_error = c.to_vec();
        send_msg(st, &r.encode_to_vec())?;
    }
    for c in stdout.chunks(OUTPUT_CHUNK) {
        let mut r = run_response(d, id);
        r.standard_output = c.to_vec();
        send_msg(st, &r.encode_to_vec())?;
    }
    out.command_id = id.to_string();
    out.finished = true;
    let shut = out.termination_expected || d.rt.shutdown_requested.load(Ordering::SeqCst);
    Ok((out, shut))
}

const PID_FILE_CHECK_INTERVAL: Duration = Duration::from_secs(3);

/// `PidFileWatcher`: every few seconds `server.pid.txt` must still name this server. Runs on its
/// own thread so blocking idle work (action cache save, GC) cannot delay it; if the serve loop
/// does not exit promptly after ownership is lost, halt like Bazel (exit 37) without touching any
/// status file.
fn spawn_pid_file_watcher(
    d: &Arc<Daemon>,
    pid_file: zel_vfs::PathFragment,
    done: Arc<AtomicBool>,
) -> io::Result<()> {
    let d = Arc::clone(d);
    std::thread::Builder::new()
        .name("zel-pid-watcher".into())
        .spawn(move || {
            let sleep_until = |dur: Duration| {
                let t = Instant::now();
                while t.elapsed() < dur && !done.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(50));
                }
            };
            while !done.load(Ordering::SeqCst) {
                sleep_until(PID_FILE_CHECK_INTERVAL);
                if done.load(Ordering::SeqCst) {
                    return;
                }
                let shutting_down = |d: &Daemon| {
                    d.shutdown.load(Ordering::SeqCst)
                        || d.rt.shutdown_requested.load(Ordering::SeqCst)
                        || d.rt.expunge_requested.load(Ordering::SeqCst)
                };
                // The shutdown flags are re-read after the pid read: an async expunge sets them
                // before it moves the output base (and the pid file) away.
                if !pid_file_matches(&d, &pid_file) && !shutting_down(&d)
                {
                    eprintln!(
                        "E server.pid.txt is missing or does not match this server's pid (pid {}); exiting.",
                        d.rt.server_pid
                    );
                    d.pid_lost.store(true, Ordering::SeqCst);
                    sleep_until(Duration::from_secs(10));
                    if !done.load(Ordering::SeqCst) {
                        std::process::exit(37);
                    }
                    return;
                }
            }
        })
        .map(|_| ())
}

fn pid_file_matches(d: &Daemon, pid_file: &zel_vfs::PathFragment) -> bool {
    match d.rt.fs.read_file(pid_file) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).trim() == d.rt.server_pid.to_string(),
        Err(_) => false,
    }
}

/// Waits up to `timeout` for a client to connect, returning as soon as one does, so a command
/// does not wait out a sleep tick before the daemon notices its connection (the old fixed 20 ms
/// poll added 0-20 ms to each of the two connections a command makes). A signal also ends the wait,
/// so the loop looks at `LAST_SIGNAL` at once.
fn wait_for_connection(listener: &TcpListener, timeout: Duration) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut pfd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        // SAFETY: `pfd` is a valid pollfd for the duration of the call and `nfds` is 1.
        unsafe {
            libc::poll(&mut pfd, 1, ms);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = listener;
        std::thread::sleep(timeout);
    }
}

/// Writes `server/jvm.out`-style status files, then serves the gRPC `CommandServer` until
/// shutdown (the `shutdown`/`clean` commands), idle timeout, or SIGTERM-driven removal of the
/// pid file.  Returns when the server should exit.
pub fn serve_grpc(
    listener: TcpListener,
    runtime: Arc<ServerRuntime>,
    cfg: DaemonConfig,
) -> io::Result<()> {
    let addr = listener.local_addr()?.to_string();
    let server_dir = runtime.dirs.server_dir();
    crate::write_server_status_files(
        runtime.fs.as_ref(),
        &server_dir,
        runtime.server_pid as i32,
        &addr,
        &cfg.request_cookie,
        &cfg.response_cookie,
    )?;
    let d = Arc::new(Daemon {
        rt: runtime,
        cfg,
        current: Mutex::new(None),
        cv: Condvar::new(),
        cancels: Mutex::new(HashMap::new()),
        sinks: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        last_activity: Mutex::new(Instant::now()),
        activity_epoch: AtomicU64::new(0),
        active_connections: AtomicUsize::new(0),
        active_gc_cancel: Mutex::new(None),
        running: Mutex::new(0),
        shutdown: AtomicBool::new(false),
        preemptible: Mutex::new(None),
        pid_lost: AtomicBool::new(false),
    });
    listener.set_nonblocking(true)?;
    crate::sys::install_handler(crate::sys::SIGTERM);
    let pid_file = server_dir.get_relative_str("server.pid.txt");
    let mut last_mem_check = Instant::now();
    let mut idle_tasks_done = false;
    d.rt.module_gc_deferred
        .store(d.cfg.idle_server_tasks, Ordering::SeqCst);
    let mut active_disk_cache_gc: Option<ActiveDiskCacheGc> = None;
    let mut disk_cache_gc_done_epoch: Option<u64> = None;
    let mut repo_cache_gc: Option<(Arc<AtomicBool>, std::thread::JoinHandle<bool>)> = None;
    let mut repo_cache_gc_done_epoch: Option<u64> = None;
    let mut install_base_gc_done_epoch: Option<u64> = None;
    // A pass that found the cache busy is retried after this instant.
    let mut repo_cache_gc_retry_at: Option<Instant> = None;
    let mut pid_file_lost = false;
    let serve_done = Arc::new(AtomicBool::new(false));
    struct DoneGuard(Arc<AtomicBool>);
    impl Drop for DoneGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let _done_guard = DoneGuard(Arc::clone(&serve_done));
    // Without the watcher a replaced daemon would keep using someone else's output base.
    spawn_pid_file_watcher(&d, pid_file.clone(), Arc::clone(&serve_done))?;
    loop {
        let mut accepted_client = false;
        match listener.accept() {
            Ok((s, _)) => {
                accepted_client = true;
                // Refresh `last_activity` (without bumping `activity_epoch`) so a client
                // connecting right as `--max_idle_secs` expires is not dropped before its first
                // RPC reaches `handle_stream`, while an already-completed GC epoch is not re-armed.
                *d.last_activity.lock().unwrap() = Instant::now();
                d.cancel_disk_cache_gc();
                let _ = s.set_nonblocking(false);
                let _ = s.set_nodelay(true);
                if let (Ok(r), Ok(w)) = (s.try_clone(), s.try_clone()) {
                    serve_transport(
                        &d,
                        Transport {
                            reader: Box::new(r),
                            writer: Box::new(w),
                            shutdown: Box::new(move || {
                                let _ = s.shutdown(std::net::Shutdown::Both);
                            }),
                        },
                    );
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                wait_for_connection(&listener, Duration::from_millis(20));
            }
            Err(_) => {
                // e.g. EMFILE/ENFILE: do not spin at 100% CPU while the condition persists.
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        if let Some(ref gc) = active_disk_cache_gc {
            if gc.handle.is_finished() {
                let gc = active_disk_cache_gc.take().unwrap();
                let mut guard = d.active_gc_cancel.lock().unwrap();
                if guard
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(cur, &gc.cancel))
                {
                    *guard = None;
                }
                drop(guard);
                let _ = gc.handle.join();
            }
        }
        if crate::sys::LAST_SIGNAL.load(Ordering::SeqCst) == crate::sys::SIGTERM {
            let _ = zel_exec::layout::append_server_log(
                std::path::Path::new(d.rt.dirs.output_base.path_string()),
                d.rt.server_pid,
                zel_exec::layout::server_start_secs(),
                "I Received SIGTERM; shutting down.",
            );
            break;
        }
        if d.shutdown.load(Ordering::SeqCst) {
            // Let the final response flush to the client.
            std::thread::sleep(Duration::from_millis(100));
            break;
        }
        let no_running_cmd = !accepted_client && *d.running.lock().unwrap() == 0;
        if d.cfg.max_idle_secs > 0
            && no_running_cmd
            && d.last_activity.lock().unwrap().elapsed() >= Duration::from_secs(d.cfg.max_idle_secs)
        {
            let _ = zel_exec::layout::append_server_log(
                std::path::Path::new(d.rt.dirs.output_base.path_string()),
                d.rt.server_pid,
                zel_exec::layout::server_start_secs(),
                "I Shutting down due to idleness.",
            );
            break;
        }
        // `--shutdown_on_low_sys_mem`: only when `--max_idle_secs > 0`, nothing is running, and
        // the server has been idle for at least 5 minutes (`IdleServerTasks` / Bazel behavior).
        if d.cfg.shutdown_on_low_sys_mem
            && d.cfg.max_idle_secs > 0
            && no_running_cmd
            && d.last_activity.lock().unwrap().elapsed() >= Duration::from_secs(300)
            && last_mem_check.elapsed() >= Duration::from_secs(5)
        {
            last_mem_check = Instant::now();
            if crate::sys::is_low_sys_mem() {
                let _ = zel_exec::layout::append_server_log(
                    std::path::Path::new(d.rt.dirs.output_base.path_string()),
                    d.rt.server_pid,
                    zel_exec::layout::server_start_secs(),
                    "I Shutting down: the system is low on memory and the server is idle.",
                );
                break;
            }
        }
        // `--idle_server_tasks`: the module collection runs once the server has been idle for a
        // moment, off the commands' response path (Bazel's `GcAndInternerShrinkingIdleTask`). A
        // command that starts meanwhile only waits for the (short) exclusive collection.
        if d.cfg.idle_server_tasks
            && no_running_cmd
            && crate::module_gc_pending()
            && d.last_activity.lock().unwrap().elapsed() >= Duration::from_millis(250)
        {
            crate::spawn_idle_module_gc();
        }
        // `--idle_server_tasks`: persist the action cache once, after 10s of idleness.
        if d.cfg.idle_server_tasks
            && !idle_tasks_done
            && no_running_cmd
            && d.last_activity.lock().unwrap().elapsed() >= Duration::from_secs(10)
        {
            idle_tasks_done = true;
            {
                let cache = &*d.rt.action_cache;
                let _ = cache.save_to_disk(d.rt.fs.as_ref(), &d.rt.dirs.action_cache_file());
            }
        }
        if d.last_activity.lock().unwrap().elapsed() < Duration::from_secs(1) {
            idle_tasks_done = false;
        }
        // `--idle_server_tasks` + `--experimental_disk_cache_gc_*`: run disk cache GC in the
        // background once per idle period after `disk_cache_gc_idle_delay`.
        if d.cfg.idle_server_tasks
            && no_running_cmd
            && active_disk_cache_gc.is_none()
            && d.active_connections.load(Ordering::SeqCst) == 0
        {
            let epoch = d.activity_epoch.load(Ordering::SeqCst);
            if disk_cache_gc_done_epoch != Some(epoch) {
                if let Some(gc_cfg) =
                    crate::exec_phase::disk_cache_gc_config(d.rt.dirs.output_base.path_string())
                {
                    if d.last_activity.lock().unwrap().elapsed() >= gc_cfg.idle_delay {
                        let still_idle = d.active_connections.load(Ordering::SeqCst) == 0
                            && *d.running.lock().unwrap() == 0
                            && d.activity_epoch.load(Ordering::SeqCst) == epoch;
                        if still_idle {
                            let cancel = Arc::new(AtomicBool::new(false));
                            *d.active_gc_cancel.lock().unwrap() = Some(Arc::clone(&cancel));
                            let output_base = d.rt.dirs.output_base.path_string().to_string();
                            let server_pid = d.rt.server_pid;
                            let cancel_bg = Arc::clone(&cancel);
                            match std::thread::Builder::new()
                                .name("zel-disk-cache-gc".into())
                                .spawn(move || {
                                    run_disk_cache_gc_task(
                                        &gc_cfg,
                                        &cancel_bg,
                                        &output_base,
                                        server_pid,
                                    );
                                }) {
                                Ok(handle) => {
                                    disk_cache_gc_done_epoch = Some(epoch);
                                    active_disk_cache_gc =
                                        Some(ActiveDiskCacheGc { cancel, handle });
                                }
                                Err(err) => {
                                    *d.active_gc_cancel.lock().unwrap() = None;
                                    let _ = zel_exec::layout::append_server_log(
                                        std::path::Path::new(d.rt.dirs.output_base.path_string()),
                                        d.rt.server_pid,
                                        zel_exec::layout::server_start_secs(),
                                        &format!(
                                            "W Failed to spawn disk cache GC thread (will retry while idle): {err}"
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        // `--idle_server_tasks` + `--experimental_install_base_gc_max_age`: once per idle period
        // (after a minute of idleness) reclaim install bases unused for longer than the max age
        // (`InstallBaseGarbageCollector`).
        if d.cfg.idle_server_tasks
            && no_running_cmd
            && d.active_connections.load(Ordering::SeqCst) == 0
            && d.last_activity.lock().unwrap().elapsed() >= Duration::from_secs(60)
        {
            let epoch = d.activity_epoch.load(Ordering::SeqCst);
            if install_base_gc_done_epoch != Some(epoch) {
                install_base_gc_done_epoch = Some(epoch);
                if let Some(max_age) = crate::install_base_gc::max_age() {
                    let install_base =
                        std::path::PathBuf::from(d.rt.dirs.install_base.path_string());
                    let _ = std::thread::Builder::new()
                        .name("zel-install-base-gc".into())
                        .spawn(move || {
                            crate::install_base_gc::collect(
                                &install_base,
                                max_age,
                                std::time::SystemTime::now(),
                                &AtomicBool::new(false),
                            );
                        });
                }
            }
        }
        // `--idle_server_tasks` + `--repo_contents_cache_gc_*`: collect the repo contents cache once
        // per idle period after `repo_contents_cache_gc_idle_delay`.
        if repo_cache_gc.as_ref().is_some_and(|(_, h)| h.is_finished()) {
            if let Some((_, h)) = repo_cache_gc.take() {
                if h.join().unwrap_or(false) {
                    // Another server holds a lease on the cache: try again later this period.
                    repo_cache_gc_done_epoch = None;
                    repo_cache_gc_retry_at = Some(Instant::now() + Duration::from_secs(60));
                }
            }
        }
        // Renewed activity cancels a running pass so it never holds the cache lock against it.
        if let Some((cancel, _)) = &repo_cache_gc {
            if !no_running_cmd || d.active_connections.load(Ordering::SeqCst) > 0 {
                cancel.store(true, Ordering::SeqCst);
                // A cancelled pass did not finish: let the next idle period run it again.
                repo_cache_gc_done_epoch = None;
            }
        }
        if d.cfg.idle_server_tasks
            && no_running_cmd
            && repo_cache_gc.is_none()
            && d.active_connections.load(Ordering::SeqCst) == 0
            && repo_cache_gc_retry_at.is_none_or(|t| Instant::now() >= t)
        {
            let epoch = d.activity_epoch.load(Ordering::SeqCst);
            if repo_cache_gc_done_epoch != Some(epoch) {
                let output_base = std::path::PathBuf::from(d.rt.dirs.output_base.path_string());
                if let Some(gc_cfg) = zel_bzlmod::repo_contents_cache::idle_gc_config(&output_base)
                {
                    if d.last_activity.lock().unwrap().elapsed() >= gc_cfg.idle_delay
                        && *d.running.lock().unwrap() == 0
                    {
                        let server_pid = d.rt.server_pid;
                        let cancel = Arc::new(AtomicBool::new(false));
                        let cancel_bg = Arc::clone(&cancel);
                        match std::thread::Builder::new()
                            .name("zel-repo-contents-cache-gc".into())
                            .spawn(move || {
                                run_repo_contents_cache_gc_task(
                                    &gc_cfg,
                                    &cancel_bg,
                                    &output_base,
                                    server_pid,
                                )
                            }) {
                            Ok(handle) => {
                                repo_cache_gc_done_epoch = Some(epoch);
                                repo_cache_gc = Some((cancel, handle));
                            }
                            Err(err) => {
                                let _ = zel_exec::layout::append_server_log(
                                    std::path::Path::new(d.rt.dirs.output_base.path_string()),
                                    d.rt.server_pid,
                                    zel_exec::layout::server_start_secs(),
                                    &format!(
                                        "W Failed to spawn repo contents cache GC thread (will retry while idle): {err}"
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
        // `PidFileWatcher` runs on its own thread (it must not be delayed by idle work here).
        if d.pid_lost.load(Ordering::SeqCst) {
            pid_file_lost = true;
            break;
        }
    }
    // Idle/signal exits must not clean up after a successor either: re-validate ownership.
    if !pid_file_lost
        && !d.rt.expunge_requested.load(Ordering::SeqCst)
        && !d.rt.shutdown_requested.load(Ordering::SeqCst)
        && !pid_file_matches(&d, &pid_file)
    {
        pid_file_lost = true;
        eprintln!(
            "E server.pid.txt is missing or does not match this server's pid (pid {}); exiting.",
            d.rt.server_pid
        );
    }
    if let Some((cancel, h)) = repo_cache_gc.take() {
        cancel.store(true, Ordering::SeqCst);
        let _ = h.join();
    }
    zel_bzlmod::repo_contents_cache::release_gc_lease(std::path::Path::new(
        d.rt.dirs.output_base.path_string(),
    ));
    zel_bzlmod::repo_contents_cache::register_idle_gc(
        std::path::Path::new(d.rt.dirs.output_base.path_string()),
        None,
    );
    d.cancel_disk_cache_gc();
    if let Some(gc) = active_disk_cache_gc.take() {
        gc.cancel.store(true, Ordering::SeqCst);
        let _ = gc.handle.join();
    }
    *d.active_gc_cancel.lock().unwrap() = None;
    crate::exec_phase::clear_disk_cache_gc_config(d.rt.dirs.output_base.path_string());
    if pid_file_lost {
        // Exit like `PidFileWatcher` (halt): leave every status file alone, and do not touch
        // workers or sandboxes (Bazel halts without teardown; a successor may own them now).
        return Err(io::Error::other(PidFileLost));
    }
    crate::exec_phase::shutdown_worker_pools(d.rt.dirs.output_base.path_string());
    // `SandboxModule.commonShutdown`: block on pending asynchronous sandbox deletions.
    zel_sandbox::tree_deleter::shutdown_shared();
    if !pid_file_lost
        && !d.rt.expunge_requested.load(Ordering::SeqCst)
        && !d.rt.skip_action_cache_save.load(Ordering::SeqCst)
    {
        {
            let cache = &*d.rt.action_cache;
            let _ = cache.save_to_disk(d.rt.fs.as_ref(), &d.rt.dirs.action_cache_file());
        }
    }
    if !pid_file_lost && !d.rt.expunge_requested.load(Ordering::SeqCst) {
        crate::cleanup_server_status_files(d.rt.fs.as_ref(), &server_dir);
    }
    if d.rt.expunge_requested.load(Ordering::SeqCst) {
        // `clean --expunge` already deleted everything but the pid file; report (the client has
        // long since received the response) what still cannot be removed.
        let ob = d.rt.dirs.output_base.path_string();
        if let Err(e) = zel_sandbox::delete_tree(std::path::Path::new(ob)) {
            if e.kind() != io::ErrorKind::NotFound {
                eprintln!("E Cannot delete output base {ob}: {e}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_panic_releases_command_lock() {
        let current = Arc::new(Mutex::new(Some("test-panic".to_string())));
        let cv = Arc::new(Condvar::new());

        struct TestLockGuard {
            current: Arc<Mutex<Option<String>>>,
            cv: Arc<Condvar>,
        }
        impl Drop for TestLockGuard {
            fn drop(&mut self) {
                *self.current.lock().unwrap() = None;
                self.cv.notify_all();
            }
        }

        let cur_clone = Arc::clone(&current);
        let cv_clone = Arc::clone(&cv);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = TestLockGuard {
                current: cur_clone,
                cv: cv_clone,
            };
            panic!("intentional test panic inside command");
        }));

        assert_eq!(
            *current.lock().unwrap(),
            None,
            "command lock must be released after panic"
        );
    }

    #[test]
    fn test_daemon_idle_disk_cache_gc_runs_and_cleans_up() {
        let listener = match TcpListener::bind(("127.0.0.1", 0)) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("{e}"),
        };
        let base = std::env::temp_dir().join(format!(
            "zel-daemon-gc-{}-{}",
            std::process::id(),
            zel_util::uuid_v4()
        ));
        let ws = base.join("ws");
        let ob = base.join("ob");
        let ib = base.join("ib");
        let our = base.join("our");
        let dc_root = base.join("disk-cache");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&ob).unwrap();
        std::fs::create_dir_all(&ib).unwrap();
        std::fs::create_dir_all(&our).unwrap();

        let dc = zel_remote::disk_cache::DiskCache::open(
            &dc_root,
            zel_remote::digest::DigestFn::Sha256,
            true,
        )
        .unwrap();
        let b1 = vec![b'1'; 100];
        let b2 = vec![b'2'; 100];
        let d1 = zel_remote::digest::DigestFn::Sha256.digest(&b1);
        let d2 = zel_remote::digest::DigestFn::Sha256.digest(&b2);
        dc.put_blob(&d1, &b1).unwrap();
        dc.put_blob(&d2, &b2).unwrap();
        let p1 = dc.path(zel_remote::disk_cache::Store::Cas, &d1.hash);
        let p2 = dc.path(zel_remote::disk_cache::Store::Cas, &d2.hash);
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p1)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let ob_str = ob.to_string_lossy().into_owned();
        crate::exec_phase::register_disk_cache_gc_config(
            &ob_str,
            Some(crate::exec_phase::DiskCacheGcTaskConfig {
                root: dc_root,
                digest_fn: zel_remote::digest::DigestFn::Sha256,
                policy: zel_remote::disk_cache::DiskCacheGcPolicy {
                    max_size: 120,
                    max_age: None,
                },
                idle_delay: Duration::from_millis(50),
            }),
        );

        let rt = crate::create_default_runtime(
            zel_vfs::PathFragment::create(&ws.to_string_lossy()),
            zel_vfs::PathFragment::create(&ob_str),
            zel_vfs::PathFragment::create(&ib.to_string_lossy()),
            zel_vfs::PathFragment::create(&our.to_string_lossy()),
        );
        let cfg = DaemonConfig {
            request_cookie: "req".into(),
            response_cookie: "resp".into(),
            max_idle_secs: 0,
            shutdown_on_low_sys_mem: false,
            idle_server_tasks: true,
        };
        let handle = std::thread::spawn(move || serve_grpc(listener, rt, cfg));

        // Wait for background idle GC to evict the older blob. The wait ends as soon as it
        // happens; the deadline is only how long a loaded machine may take to start the daemon.
        let deadline = Instant::now() + Duration::from_secs(60);
        while p1.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !p1.exists(),
            "older blob should have been evicted by daemon idle GC"
        );
        assert!(p2.exists(), "newer blob within max_size should survive");

        // `PidFileWatcher`: removing server.pid.txt makes the daemon bail out (exit 37).
        let pid_file = ob.join("server").join("server.pid.txt");
        let _ = std::fs::remove_file(&pid_file);
        let err = handle.join().unwrap().unwrap_err();
        assert!(err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                PidFileLost,
            >
        ));

        assert!(
            crate::exec_phase::disk_cache_gc_config(&ob_str).is_none(),
            "GC config must be cleared on daemon shutdown"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
