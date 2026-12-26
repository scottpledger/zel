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

//! Starlark debugger: an evaluation hook plus a TCP server speaking Bazel's
//! `starlark_debugging.proto` (varint length-delimited `DebugRequest` /
//! `DebugEvent` messages, see `DebugServerTransport.java`).
//!
//! The server supports breakpoints (optionally conditional), stepping (into / over / out),
//! pausing, frame listing, value inspection (`GetChildren`) and expression evaluation in a
//! paused frame. The protobuf wire format is hand-coded to avoid a codegen dependency.

use crate::syntax::ast::Stmt;
use crate::{EvalContext, Lexer, Location, Parser, Value};
use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};

/// Hook invoked by the evaluator before every statement.
pub trait Debugger: Send + Sync {
    /// May block (a paused thread waits here for the client to resume it).
    fn before_statement(&self, ctx: &mut EvalContext, loc: &Location);
}

// ---------------------------------------------------------------------------------------------
// Protobuf wire helpers
// ---------------------------------------------------------------------------------------------

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_tag(out: &mut Vec<u8>, field: u32, wire: u8) {
    put_varint(out, (u64::from(field) << 3) | u64::from(wire));
}

fn put_int(out: &mut Vec<u8>, field: u32, v: i64) {
    if v != 0 {
        put_tag(out, field, 0);
        put_varint(out, v as u64);
    }
}

fn put_bool(out: &mut Vec<u8>, field: u32, v: bool) {
    if v {
        put_tag(out, field, 0);
        out.push(1);
    }
}

fn put_bytes(out: &mut Vec<u8>, field: u32, v: &[u8]) {
    put_tag(out, field, 2);
    put_varint(out, v.len() as u64);
    out.extend_from_slice(v);
}

fn put_str(out: &mut Vec<u8>, field: u32, v: &str) {
    if !v.is_empty() {
        put_bytes(out, field, v.as_bytes());
    }
}

enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let b = *buf.get(*pos)?;
        *pos += 1;
        v |= u64::from(b & 0x7f).checked_shl(shift)?;
        if b & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

fn parse_fields(buf: &[u8]) -> Option<Vec<(u32, Field<'_>)>> {
    let mut pos = 0;
    let mut out = Vec::new();
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = (key >> 3) as u32;
        match key & 7 {
            0 => out.push((field, Field::Varint(read_varint(buf, &mut pos)?))),
            1 => pos = pos.checked_add(8).filter(|p| *p <= buf.len())?,
            2 => {
                let len = read_varint(buf, &mut pos)? as usize;
                let end = pos.checked_add(len).filter(|e| *e <= buf.len())?;
                out.push((field, Field::Bytes(&buf[pos..end])));
                pos = end;
            }
            5 => pos = pos.checked_add(4).filter(|p| *p <= buf.len())?,
            _ => return None,
        }
    }
    Some(out)
}

fn int_field(fields: &[(u32, Field<'_>)], number: u32) -> i64 {
    fields
        .iter()
        .find_map(|(n, f)| match f {
            Field::Varint(v) if *n == number => Some(*v as i64),
            _ => None,
        })
        .unwrap_or(0)
}

fn bytes_field<'a>(fields: &[(u32, Field<'a>)], number: u32) -> Option<&'a [u8]> {
    fields.iter().find_map(|(n, f)| match f {
        Field::Bytes(b) if *n == number => Some(*b),
        _ => None,
    })
}

fn str_field(fields: &[(u32, Field<'_>)], number: u32) -> String {
    bytes_field(fields, number)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default()
}

fn encode_location(loc: &Location) -> Vec<u8> {
    let mut out = Vec::new();
    put_str(&mut out, 1, &loc.file);
    put_int(&mut out, 2, loc.line as i64);
    put_int(&mut out, 3, loc.column as i64);
    out
}

// `DebugEvent` payload field numbers.
const EV_ERROR: u32 = 99;
const EV_SET_BREAKPOINTS: u32 = 101;
const EV_CONTINUE: u32 = 102;
const EV_EVALUATE: u32 = 103;
const EV_LIST_FRAMES: u32 = 104;
const EV_START_DEBUGGING: u32 = 105;
const EV_PAUSE_THREAD: u32 = 106;
const EV_GET_CHILDREN: u32 = 107;
const EV_THREAD_PAUSED: u32 = 1001;
const EV_THREAD_CONTINUED: u32 = 1002;

// `PauseReason` values.
const PAUSE_STEPPING: i64 = 1;
const PAUSE_THREAD_REQUEST: i64 = 3;
const PAUSE_BREAKPOINT: i64 = 4;
const PAUSE_CONDITION_ERROR: i64 = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stepping {
    None,
    Into,
    Over,
    Out,
}

impl Stepping {
    fn from_i64(v: i64) -> Self {
        match v {
            1 => Self::Into,
            2 => Self::Over,
            3 => Self::Out,
            _ => Self::None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Shared server state
// ---------------------------------------------------------------------------------------------

struct Breakpoint {
    file: String,
    line: usize,
    condition: String,
}

enum Command {
    Continue(Stepping),
    Evaluate { seq: i64, statement: String },
    ListFrames { seq: i64 },
    GetChildren { seq: i64, value_id: i64 },
}

struct ThreadShared {
    id: i64,
    name: String,
    pause_requested: AtomicBool,
    paused: AtomicBool,
    tx: Mutex<Sender<Command>>,
}

#[derive(Default)]
struct Session {
    writer: Option<TcpStream>,
    started: bool,
    closed: bool,
}

struct Shared {
    session: Mutex<Session>,
    session_cv: Condvar,
    breakpoints: Mutex<Vec<Breakpoint>>,
    threads: Mutex<HashMap<i64, Arc<ThreadShared>>>,
    next_thread_id: AtomicI64,
    /// True while a client is attached and has started debugging.
    active: AtomicBool,
    /// Log every request to stderr (`--experimental_skylark_debug_verbose_logging`).
    verbose: AtomicBool,
}

impl Shared {
    fn send(&self, seq: i64, field: u32, payload: &[u8]) {
        let mut event = Vec::new();
        put_int(&mut event, 1, seq);
        put_bytes(&mut event, field, payload);
        let mut framed = Vec::new();
        put_varint(&mut framed, event.len() as u64);
        framed.extend_from_slice(&event);
        let mut session = self.session.lock().unwrap();
        if let Some(writer) = session.writer.as_mut() {
            if writer
                .write_all(&framed)
                .and_then(|_| writer.flush())
                .is_err()
            {
                session.writer = None;
            }
        }
    }

    fn send_error(&self, seq: i64, message: &str) {
        let mut err = Vec::new();
        put_str(&mut err, 1, message);
        self.send(seq, EV_ERROR, &err);
    }

    fn thread(&self, id: i64) -> Option<Arc<ThreadShared>> {
        self.threads.lock().unwrap().get(&id).cloned()
    }

    fn handle_request(&self, buf: &[u8]) {
        let Some(fields) = parse_fields(buf) else {
            self.send_error(0, "malformed DebugRequest");
            return;
        };
        let seq = int_field(&fields, 1);
        if self.verbose.load(Ordering::Relaxed) {
            eprintln!("starlark debugger: request seq={seq} ({} bytes)", buf.len());
        }
        let Some((kind, payload)) = fields.iter().find_map(|(n, f)| match f {
            Field::Bytes(b) if *n >= 101 => Some((*n, *b)),
            _ => None,
        }) else {
            self.send_error(seq, "DebugRequest has no payload");
            return;
        };
        let Some(body) = parse_fields(payload) else {
            self.send_error(seq, "malformed request payload");
            return;
        };
        match kind {
            101 => {
                let mut bps = Vec::new();
                for (n, f) in &body {
                    let (1, Field::Bytes(b)) = (*n, f) else {
                        continue;
                    };
                    let Some(bp) = parse_fields(b) else { continue };
                    let Some(loc) = bytes_field(&bp, 1).and_then(parse_fields) else {
                        continue;
                    };
                    bps.push(Breakpoint {
                        file: str_field(&loc, 1),
                        line: int_field(&loc, 2) as usize,
                        condition: str_field(&bp, 2),
                    });
                }
                *self.breakpoints.lock().unwrap() = bps;
                self.send(seq, EV_SET_BREAKPOINTS, &[]);
            }
            102 | 103 | 104 | 107 => {
                let id = int_field(&body, 1);
                let Some(thread) = self.thread(id) else {
                    self.send_error(seq, &format!("no such thread: {id}"));
                    return;
                };
                if !thread.paused.load(Ordering::SeqCst) {
                    self.send_error(seq, &format!("thread {id} is not paused"));
                    return;
                }
                let command = match kind {
                    102 => Command::Continue(Stepping::from_i64(int_field(&body, 2))),
                    103 => Command::Evaluate {
                        seq,
                        statement: str_field(&body, 2),
                    },
                    104 => Command::ListFrames { seq },
                    _ => Command::GetChildren {
                        seq,
                        value_id: int_field(&body, 2),
                    },
                };
                // The response must precede the thread's `ThreadContinuedEvent`, which it emits
                // as soon as it receives the command, so reply before handing the command over.
                if matches!(command, Command::Continue(_)) {
                    self.send(seq, EV_CONTINUE, &[]);
                }
                if thread.tx.lock().unwrap().send(command).is_err() {
                    self.send_error(seq, "thread has ended");
                }
            }
            105 => {
                // Reply before releasing `wait_for_client`: once evaluation starts, the eval thread
                // can emit `ThreadPausedEvent` at any moment, and the response must precede it.
                self.send(seq, EV_START_DEBUGGING, &[]);
                self.session.lock().unwrap().started = true;
                self.active.store(true, Ordering::SeqCst);
                self.session_cv.notify_all();
            }
            106 => {
                let id = int_field(&body, 1);
                let targets: Vec<Arc<ThreadShared>> = if id == 0 {
                    self.threads.lock().unwrap().values().cloned().collect()
                } else {
                    self.thread(id).into_iter().collect()
                };
                if targets.is_empty() {
                    self.send_error(seq, &format!("no such thread: {id}"));
                    return;
                }
                for t in targets {
                    t.pause_requested.store(true, Ordering::SeqCst);
                }
                self.send(seq, EV_PAUSE_THREAD, &[]);
            }
            _ => self.send_error(seq, &format!("unsupported request: {kind}")),
        }
    }

    /// The client went away: forget breakpoints and let every thread run to completion.
    fn disconnect(&self) {
        self.active.store(false, Ordering::SeqCst);
        self.breakpoints.lock().unwrap().clear();
        for thread in self.threads.lock().unwrap().values() {
            thread.pause_requested.store(false, Ordering::SeqCst);
            let _ = thread
                .tx
                .lock()
                .unwrap()
                .send(Command::Continue(Stepping::None));
        }
        let mut session = self.session.lock().unwrap();
        session.writer = None;
        session.closed = true;
        self.session_cv.notify_all();
    }
}

fn read_delimited(reader: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = 0u64;
    let mut shift = 0;
    loop {
        let mut byte = [0u8; 1];
        if reader.read(&mut byte)? == 0 {
            return if shift == 0 {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        len |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 35 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad length"));
        }
    }
    if len > 64 << 20 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut buf = vec![0u8; len as usize];
    reader.read_exact(&mut buf)?;
    Ok(Some(buf))
}

// ---------------------------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------------------------

/// A debug server bound to a local TCP port.
pub struct DebugServer {
    listener: TcpListener,
    shared: Arc<Shared>,
}

impl DebugServer {
    /// Binds `127.0.0.1:port` (`0` picks a free port, see [`DebugServer::port`]).
    pub fn bind(port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))?;
        Ok(Self {
            listener,
            shared: Arc::new(Shared {
                session: Mutex::new(Session::default()),
                session_cv: Condvar::new(),
                breakpoints: Mutex::new(Vec::new()),
                threads: Mutex::new(HashMap::new()),
                next_thread_id: AtomicI64::new(1),
                active: AtomicBool::new(false),
                verbose: AtomicBool::new(false),
            }),
        })
    }

    /// Logs each request to stderr.
    pub fn set_verbose_logging(&self, verbose: bool) {
        self.shared.verbose.store(verbose, Ordering::Relaxed);
    }

    pub fn port(&self) -> u16 {
        self.listener.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    /// Blocks until a client connects and sends `StartDebugging`. Breakpoints set before then
    /// are in force from the first statement, as with Bazel's `--experimental_skylark_debug`.
    pub fn wait_for_client(&self) -> io::Result<()> {
        let (stream, _) = self.listener.accept()?;
        stream.set_nodelay(true)?;
        let reader = BufReader::new(stream.try_clone()?);
        {
            let mut session = self.shared.session.lock().unwrap();
            *session = Session {
                writer: Some(stream),
                ..Session::default()
            };
        }
        let shared = self.shared.clone();
        std::thread::Builder::new()
            .name("starlark-debug-server".into())
            .spawn(move || {
                let mut reader = reader;
                while let Ok(Some(msg)) = read_delimited(&mut reader) {
                    shared.handle_request(&msg);
                }
                shared.disconnect();
            })?;
        let mut session = self.shared.session.lock().unwrap();
        while !session.started {
            if session.closed {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "debugger disconnected before StartDebugging",
                ));
            }
            session = self.shared.session_cv.wait(session).unwrap();
        }
        Ok(())
    }

    /// Registers an evaluation thread and returns the hook to install in its [`EvalContext`].
    pub fn new_thread_debugger(&self, name: &str) -> Arc<dyn Debugger> {
        let (tx, rx) = channel();
        let id = self.shared.next_thread_id.fetch_add(1, Ordering::SeqCst);
        let thread = Arc::new(ThreadShared {
            id,
            name: name.to_string(),
            pause_requested: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            tx: Mutex::new(tx),
        });
        self.shared
            .threads
            .lock()
            .unwrap()
            .insert(id, thread.clone());
        Arc::new(ThreadDebugger {
            shared: self.shared.clone(),
            thread,
            rx: Mutex::new(rx),
            state: Mutex::new(StepState {
                mode: Stepping::None,
                depth: 0,
                last_pause: None,
            }),
        })
    }
}

static GLOBAL: Mutex<Option<Arc<DebugServer>>> = Mutex::new(None);

/// Installs `server` process-wide: every [`EvalContext`] created afterwards (on any thread)
/// gets a debugger registered under the creating thread's name. Returns `false` if a server
/// is already installed.
pub fn install_global(server: Arc<DebugServer>) -> bool {
    let mut global = GLOBAL.lock().unwrap();
    if global.is_some() {
        return false;
    }
    *global = Some(server);
    true
}

/// The port of the installed global server, if any.
pub fn global_port() -> Option<u16> {
    GLOBAL.lock().unwrap().as_ref().map(|s| s.port())
}

/// Debugger for a new [`EvalContext`] on the current thread when a global server is installed.
pub(crate) fn global_debugger() -> Option<Arc<dyn Debugger>> {
    let server = GLOBAL.lock().unwrap().clone()?;
    let current = std::thread::current();
    Some(server.new_thread_debugger(current.name().unwrap_or("starlark")))
}

struct StepState {
    mode: Stepping,
    depth: usize,
    /// `(file, line, depth)` of the most recent pause, so resuming does not re-hit it.
    last_pause: Option<(String, usize, usize)>,
}

struct ThreadDebugger {
    shared: Arc<Shared>,
    thread: Arc<ThreadShared>,
    rx: Mutex<Receiver<Command>>,
    state: Mutex<StepState>,
}

impl Drop for ThreadDebugger {
    fn drop(&mut self) {
        self.shared.threads.lock().unwrap().remove(&self.thread.id);
    }
}

fn evaluate(ctx: &mut EvalContext, source: &str) -> Result<Value, String> {
    let saved = ctx.debugger.take();
    let result = (|| {
        let tokens = Lexer::new(&ctx.file_name, source)
            .lex_all()
            .map_err(|e| e.to_string())?;
        let stmts = Parser::new(tokens).parse_module().map_err(|e| e.0)?;
        let mut last = Value::None;
        for stmt in &stmts {
            last = match stmt {
                Stmt::Expr(expr) => ctx.eval_expr(expr).map_err(|e| e.0)?,
                other => {
                    ctx.exec_stmt(other).map_err(|e| e.0)?;
                    Value::None
                }
            };
        }
        Ok(last)
    })();
    ctx.debugger = saved;
    result
}

fn has_children(value: &Value) -> bool {
    match value {
        Value::List(l) => !l.lock().unwrap().elements.is_empty(),
        Value::Tuple(t) => !t.is_empty(),
        Value::Dict(d) => !d.lock().unwrap().entries.is_empty(),
        Value::Struct(s) => !s.fields.is_empty(),
        Value::ProviderInstance { fields, .. } => !fields.is_empty(),
        _ => false,
    }
}

fn children(value: &Value) -> Vec<(String, Value)> {
    match value {
        Value::List(l) => l
            .lock()
            .unwrap()
            .elements
            .iter()
            .enumerate()
            .map(|(i, v)| (format!("[{i}]"), v.clone()))
            .collect(),
        Value::Tuple(t) => t
            .iter()
            .enumerate()
            .map(|(i, v)| (format!("[{i}]"), v.clone()))
            .collect(),
        Value::Dict(d) => d
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|(k, v)| (k.repr(), v.clone()))
            .collect(),
        Value::Struct(s) => s
            .fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        Value::ProviderInstance { fields, .. } => fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

/// Values handed to the client during one pause; `Value.id` indexes into this.
#[derive(Default)]
struct Registry(Vec<Value>);

impl Registry {
    fn encode(&mut self, label: &str, value: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        put_str(&mut out, 1, label);
        put_str(&mut out, 2, &value.repr());
        put_str(&mut out, 3, value.type_name());
        let expandable = has_children(value);
        put_bool(&mut out, 4, expandable);
        if expandable {
            self.0.push(value.clone());
            put_int(&mut out, 5, self.0.len() as i64);
        }
        out
    }
}

fn scope_message(name: &str, bindings: Vec<(String, Value)>, reg: &mut Registry) -> Vec<u8> {
    let mut out = Vec::new();
    put_str(&mut out, 1, name);
    for (label, value) in bindings {
        let encoded = reg.encode(&label, &value);
        put_bytes(&mut out, 2, &encoded);
    }
    out
}

fn list_frames(ctx: &EvalContext, current: &Location, reg: &mut Registry) -> Vec<u8> {
    let globals: Vec<(String, Value)> = ctx
        .globals
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let frames = &ctx.thread.frames;
    let mut out = Vec::new();
    for (i, frame) in frames.iter().enumerate().rev() {
        let at = frames.get(i + 1).map_or(current, |next| &next.location);
        let locals: Vec<(String, Value)> = frame
            .locals
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut msg = Vec::new();
        put_str(&mut msg, 1, &frame.function_name);
        put_bytes(&mut msg, 2, &scope_message("local", locals, reg));
        put_bytes(&mut msg, 2, &scope_message("global", globals.clone(), reg));
        put_bytes(&mut msg, 3, &encode_location(at));
        put_bytes(&mut out, 1, &msg);
    }
    let top_at = frames.first().map_or(current, |f| &f.location);
    let mut msg = Vec::new();
    put_str(&mut msg, 1, "<toplevel>");
    put_bytes(&mut msg, 2, &scope_message("global", globals, reg));
    put_bytes(&mut msg, 3, &encode_location(top_at));
    put_bytes(&mut out, 1, &msg);
    out
}

impl ThreadDebugger {
    fn pause_reason(
        &self,
        ctx: &mut EvalContext,
        loc: &Location,
        depth: usize,
    ) -> Option<(i64, Option<String>)> {
        if self.thread.pause_requested.swap(false, Ordering::SeqCst) {
            return Some((PAUSE_THREAD_REQUEST, None));
        }
        let (mode, step_depth, repeat) = {
            let mut st = self.state.lock().unwrap();
            let key = (loc.file.to_string(), loc.line, depth);
            let repeat = st.last_pause.as_ref() == Some(&key);
            if !repeat {
                st.last_pause = None;
            }
            (st.mode, st.depth, repeat)
        };
        if !repeat {
            let candidates: Vec<String> = self
                .shared
                .breakpoints
                .lock()
                .unwrap()
                .iter()
                .filter(|bp| bp.line == loc.line && bp.file.as_str() == &*loc.file)
                .map(|bp| bp.condition.clone())
                .collect();
            for condition in candidates {
                if condition.trim().is_empty() {
                    return Some((PAUSE_BREAKPOINT, None));
                }
                match evaluate(ctx, &condition) {
                    Ok(v) if v.is_truthy() => return Some((PAUSE_BREAKPOINT, None)),
                    Ok(_) => {}
                    Err(e) => return Some((PAUSE_CONDITION_ERROR, Some(e))),
                }
            }
        }
        let stepping = match mode {
            Stepping::None => false,
            Stepping::Into => true,
            Stepping::Over => depth <= step_depth,
            Stepping::Out => depth < step_depth,
        };
        stepping.then_some((PAUSE_STEPPING, None))
    }

    fn pause(&self, ctx: &mut EvalContext, loc: &Location, reason: i64, cond_err: Option<String>) {
        let rx = self.rx.lock().unwrap();
        while rx.try_recv().is_ok() {}
        let mut paused = Vec::new();
        put_int(&mut paused, 1, self.thread.id);
        put_str(&mut paused, 2, &self.thread.name);
        put_int(&mut paused, 3, reason);
        put_bytes(&mut paused, 4, &encode_location(loc));
        if let Some(message) = cond_err {
            let mut err = Vec::new();
            put_str(&mut err, 1, &message);
            put_bytes(&mut paused, 5, &err);
        }
        let mut event = Vec::new();
        put_bytes(&mut event, 1, &paused);
        self.thread.paused.store(true, Ordering::SeqCst);
        self.shared.send(0, EV_THREAD_PAUSED, &event);

        let mut registry = Registry::default();
        let mut resume = Stepping::None;
        while let Ok(command) = rx.recv() {
            match command {
                Command::Continue(step) => {
                    resume = step;
                    break;
                }
                Command::ListFrames { seq } => {
                    let frames = list_frames(ctx, loc, &mut registry);
                    self.shared.send(seq, EV_LIST_FRAMES, &frames);
                }
                Command::Evaluate { seq, statement } => match evaluate(ctx, &statement) {
                    Ok(value) => {
                        let mut out = Vec::new();
                        put_bytes(&mut out, 1, &registry.encode("", &value));
                        self.shared.send(seq, EV_EVALUATE, &out);
                    }
                    Err(e) => self.shared.send_error(seq, &e),
                },
                Command::GetChildren { seq, value_id } => {
                    let value = usize::try_from(value_id - 1)
                        .ok()
                        .and_then(|i| registry.0.get(i).cloned());
                    match value {
                        Some(value) => {
                            let mut out = Vec::new();
                            for (label, child) in children(&value) {
                                put_bytes(&mut out, 1, &registry.encode(&label, &child));
                            }
                            self.shared.send(seq, EV_GET_CHILDREN, &out);
                        }
                        None => self.shared.send_error(seq, "unknown value id"),
                    }
                }
            }
        }
        self.thread.paused.store(false, Ordering::SeqCst);
        {
            let mut st = self.state.lock().unwrap();
            st.mode = resume;
            st.depth = ctx.thread.frames.len();
            st.last_pause = Some((loc.file.to_string(), loc.line, ctx.thread.frames.len()));
        }
        let mut continued = Vec::new();
        put_int(&mut continued, 1, self.thread.id);
        self.shared.send(0, EV_THREAD_CONTINUED, &continued);
    }
}

impl Debugger for ThreadDebugger {
    fn before_statement(&self, ctx: &mut EvalContext, loc: &Location) {
        if !self.shared.active.load(Ordering::SeqCst) {
            return;
        }
        let depth = ctx.thread.frames.len();
        if let Some((reason, err)) = self.pause_reason(ctx, loc, depth) {
            self.pause(ctx, loc, reason, err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        for v in [0u64, 1, 127, 128, 300, u64::from(u32::MAX), u64::MAX] {
            let mut buf = Vec::new();
            put_varint(&mut buf, v);
            let mut pos = 0;
            assert_eq!(read_varint(&buf, &mut pos), Some(v));
            assert_eq!(pos, buf.len());
        }
    }

    #[test]
    fn fields_roundtrip() {
        let mut buf = Vec::new();
        put_int(&mut buf, 1, 7);
        put_str(&mut buf, 2, "hi");
        put_bytes(&mut buf, 101, b"\x08\x05");
        let fields = parse_fields(&buf).unwrap();
        assert_eq!(int_field(&fields, 1), 7);
        assert_eq!(str_field(&fields, 2), "hi");
        assert_eq!(bytes_field(&fields, 101), Some(&b"\x08\x05"[..]));
        assert!(parse_fields(&[0x12, 0x05, 0x01]).is_none());
    }
}
