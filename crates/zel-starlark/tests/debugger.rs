//! End-to-end test of the debugger server over a real TCP connection, speaking the
//! length-delimited `starlark_debugging.proto` wire format.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use zel_starlark::debug::DebugServer;
use zel_starlark::EvalContext;

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn field_bytes(out: &mut Vec<u8>, field: u32, b: &[u8]) {
    varint(out, (u64::from(field) << 3) | 2);
    varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn field_int(out: &mut Vec<u8>, field: u32, v: u64) {
    varint(out, u64::from(field) << 3);
    varint(out, v);
}

fn request(stream: &mut TcpStream, seq: u64, kind: u32, payload: &[u8]) {
    let mut msg = Vec::new();
    field_int(&mut msg, 1, seq);
    field_bytes(&mut msg, kind, payload);
    let mut framed = Vec::new();
    varint(&mut framed, msg.len() as u64);
    framed.extend(msg);
    stream.write_all(&framed).unwrap();
}

/// Reads one `DebugEvent`: `(sequence_number, payload field, payload bytes)`.
fn event(stream: &mut TcpStream) -> (u64, u32, Vec<u8>) {
    let mut len = 0u64;
    let mut shift = 0;
    loop {
        let mut b = [0u8];
        stream.read_exact(&mut b).unwrap();
        len |= u64::from(b[0] & 0x7f) << shift;
        shift += 7;
        if b[0] & 0x80 == 0 {
            break;
        }
    }
    let mut buf = vec![0u8; len as usize];
    stream.read_exact(&mut buf).unwrap();
    let (mut seq, mut kind, mut payload) = (0, 0, Vec::new());
    let mut pos = 0;
    let read = |buf: &[u8], pos: &mut usize| {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let b = buf[*pos];
            *pos += 1;
            v |= u64::from(b & 0x7f) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                return v;
            }
        }
    };
    while pos < buf.len() {
        let key = read(&buf, &mut pos);
        if key & 7 == 0 {
            seq = read(&buf, &mut pos);
        } else {
            let n = read(&buf, &mut pos) as usize;
            kind = (key >> 3) as u32;
            payload = buf[pos..pos + n].to_vec();
            pos += n;
        }
    }
    (seq, kind, payload)
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

fn breakpoint(file: &str, line: u64, condition: &str) -> Vec<u8> {
    let mut loc = Vec::new();
    field_bytes(&mut loc, 1, file.as_bytes());
    field_int(&mut loc, 2, line);
    let mut bp = Vec::new();
    field_bytes(&mut bp, 1, &loc);
    if !condition.is_empty() {
        field_bytes(&mut bp, 2, condition.as_bytes());
    }
    let mut req = Vec::new();
    field_bytes(&mut req, 1, &bp);
    req
}

fn thread_req(thread: u64, extra: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut req = Vec::new();
    field_int(&mut req, 1, thread);
    extra(&mut req);
    req
}

const SOURCE: &str = "def f(n):\n    total = n * 2\n    return total\n\nitems = [1, 2, 3]\nx = f(21)\ny = f(x)\nprint(y)\n";

#[test]
fn breakpoints_frames_evaluate_children_and_stepping() {
    let server = Arc::new(DebugServer::bind(0).unwrap());
    let port = server.port();
    let client = std::thread::spawn(move || {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // Breakpoint inside f, only when n == 42.
        request(&mut s, 1, 101, &breakpoint("prog.star", 2, "n == 42"));
        assert_eq!(event(&mut s).1, 101);
        request(&mut s, 2, 105, &[]);
        assert_eq!(event(&mut s).1, 105);

        let (_, kind, paused) = event(&mut s);
        assert_eq!(kind, 1001, "expected ThreadPausedEvent");
        assert!(contains(&paused, "main"));
        // pause_reason = HIT_BREAKPOINT (4)
        assert!(paused.windows(2).any(|w| w == [0x18, 0x04]));

        request(&mut s, 3, 104, &thread_req(1, |_| {}));
        let (seq, kind, frames) = event(&mut s);
        assert_eq!((seq, kind), (3, 104));
        assert!(contains(&frames, "f"));
        assert!(contains(&frames, "<toplevel>"));
        assert!(contains(&frames, "n"));

        request(
            &mut s,
            4,
            103,
            &thread_req(1, |r| field_bytes(r, 2, b"n + 1")),
        );
        let (_, kind, eval) = event(&mut s);
        assert_eq!(kind, 103);
        assert!(contains(&eval, "43"));

        request(
            &mut s,
            5,
            103,
            &thread_req(1, |r| field_bytes(r, 2, b"items")),
        );
        let (_, kind, eval) = event(&mut s);
        assert_eq!(kind, 103);
        assert!(contains(&eval, "[1, 2, 3]"));
        // The Value carries has_children=true and an id (fields 4 and 5 of the Value).
        let id = {
            let value = &eval[2..];
            let at = value.windows(2).position(|w| w == [0x20, 0x01]).unwrap();
            u64::from(value[at + 3])
        };
        request(&mut s, 6, 107, &thread_req(1, |r| field_int(r, 2, id)));
        let (_, kind, children) = event(&mut s);
        assert_eq!(kind, 107);
        assert!(contains(&children, "[0]") && contains(&children, "[2]"));

        request(
            &mut s,
            7,
            103,
            &thread_req(1, |r| field_bytes(r, 2, b"nope")),
        );
        assert_eq!(event(&mut s).1, 99, "evaluation errors come back as Error");

        // Step over: next pause is the following statement of f.
        request(&mut s, 8, 102, &thread_req(1, |r| field_int(r, 2, 2)));
        assert_eq!(event(&mut s).1, 102);
        assert_eq!(event(&mut s).1, 1002, "ThreadContinuedEvent");
        let (_, kind, paused) = event(&mut s);
        assert_eq!(kind, 1001);
        // pause_reason = STEPPING (1)
        assert!(paused.windows(2).any(|w| w == [0x18, 0x01]));

        // Drop the breakpoint set and run to completion.
        request(&mut s, 9, 101, &[]);
        assert_eq!(event(&mut s).1, 101);
        request(&mut s, 10, 102, &thread_req(1, |_| {}));
        assert_eq!(event(&mut s).1, 102);
        assert_eq!(event(&mut s).1, 1002);
    });

    server.wait_for_client().unwrap();
    let mut ctx = EvalContext {
        strict_names: true,
        file_name: "prog.star".into(),
        debugger: Some(server.new_thread_debugger("main")),
        ..EvalContext::default()
    };
    ctx.eval_str(SOURCE).unwrap();
    client.join().unwrap();
}

#[test]
fn disconnect_resumes_paused_thread() {
    let server = Arc::new(DebugServer::bind(0).unwrap());
    let port = server.port();
    let client = std::thread::spawn(move || {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        request(&mut s, 1, 101, &breakpoint("prog.star", 1, ""));
        event(&mut s);
        request(&mut s, 2, 105, &[]);
        event(&mut s);
        assert_eq!(event(&mut s).1, 1001);
        // Drop the connection while paused.
    });
    server.wait_for_client().unwrap();
    let mut ctx = EvalContext {
        file_name: "prog.star".into(),
        debugger: Some(server.new_thread_debugger("main")),
        ..EvalContext::default()
    };
    ctx.eval_str("x = 1\n").unwrap();
    client.join().unwrap();
}
