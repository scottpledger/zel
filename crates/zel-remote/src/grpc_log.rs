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

//! `--remote_grpc_log`: a binary log of the REAPI and ByteStream gRPC calls, written as
//! length-delimited `remote_logging.LogEntry` messages.
//! Mirrors `lib/remote/logging/LoggingInterceptor` and its per-method handlers.

use crate::grpc::GrpcStatus;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use zel_proto::wire::*;

/// Destination of the log: one file shared by every channel of a command.
#[derive(Debug)]
pub struct GrpcLog {
    file: Mutex<File>,
}

impl GrpcLog {
    /// Creates (truncating) the log file, like Bazel's `AsynchronousFileOutputStream`.
    pub fn create(path: &Path) -> io::Result<Self> {
        Ok(Self {
            file: Mutex::new(File::create(path)?),
        })
    }

    /// Appends one length-delimited entry (`writeDelimitedTo`).
    fn write_entry(&self, entry: &[u8]) {
        let mut framed = Vec::with_capacity(entry.len() + 5);
        encode_varint(entry.len() as u64, &mut framed);
        framed.extend_from_slice(entry);
        // Like Bazel, a write failure only loses the entry; it never fails the RPC.
        let _ = self.file.lock().unwrap().write_all(&framed);
    }
}

/// How a method's `RpcCallDetails` is built.
#[derive(Clone, Copy)]
enum Kind {
    /// `{request = 1, response = 2}` details; the field is the `RpcCallDetails` oneof number.
    Unary(u32),
    /// `{request = 1, repeated responses = 2}` (Execute, WaitExecution).
    Streaming(u32),
    Read,
    Write,
}

fn kind_for(method: &str) -> Option<Kind> {
    Some(match method {
        "build.bazel.remote.execution.v2.Execution/Execute" => Kind::Streaming(7),
        "build.bazel.remote.execution.v2.Execution/WaitExecution" => Kind::Streaming(9),
        "build.bazel.remote.execution.v2.ActionCache/GetActionResult" => Kind::Unary(8),
        "build.bazel.remote.execution.v2.ActionCache/UpdateActionResult" => Kind::Unary(13),
        "build.bazel.remote.execution.v2.ContentAddressableStorage/FindMissingBlobs" => {
            Kind::Unary(10)
        }
        "build.bazel.remote.execution.v2.ContentAddressableStorage/SplitBlob" => Kind::Unary(15),
        "build.bazel.remote.execution.v2.ContentAddressableStorage/SpliceBlob" => Kind::Unary(16),
        "build.bazel.remote.execution.v2.Capabilities/GetCapabilities" => Kind::Unary(12),
        "google.bytestream.ByteStream/Read" => Kind::Read,
        "google.bytestream.ByteStream/Write" => Kind::Write,
        "google.bytestream.ByteStream/QueryWriteStatus" => Kind::Unary(14),
        _ => return None,
    })
}

/// State of one in-flight call, filled in as messages are sent and received.
pub(crate) struct CallLog<'a> {
    sink: &'a GrpcLog,
    method: String,
    kind: Kind,
    start: SystemTime,
    metadata: Option<Vec<u8>>,
    request: Option<Vec<u8>>,
    response: Option<Vec<u8>>,
    responses: Vec<Vec<u8>>,
    // Read
    num_reads: i64,
    bytes_read: i64,
    // Write
    resources: Vec<String>,
    offsets: Vec<i64>,
    finish_writes: Vec<i64>,
    num_writes: i64,
    bytes_sent: i64,
    bytes_sent_in_sequence: i64,
}

impl<'a> CallLog<'a> {
    /// Returns `None` for methods Bazel does not log.
    pub(crate) fn start(
        sink: &'a GrpcLog,
        path: &str,
        metadata_header: Option<&str>,
    ) -> Option<Self> {
        let method = path.strip_prefix('/').unwrap_or(path);
        let kind = kind_for(method)?;
        Some(Self {
            sink,
            method: method.to_string(),
            kind,
            start: SystemTime::now(),
            metadata: metadata_header.and_then(|v| zel_util::base64_decode(v).ok()),
            request: None,
            response: None,
            responses: Vec::new(),
            num_reads: 0,
            bytes_read: 0,
            resources: Vec::new(),
            offsets: Vec::new(),
            finish_writes: Vec::new(),
            num_writes: 0,
            bytes_sent: 0,
            bytes_sent_in_sequence: 0,
        })
    }

    pub(crate) fn on_request(&mut self, msg: &[u8]) {
        match self.kind {
            Kind::Write => self.on_write_request(msg),
            _ => self.request = Some(msg.to_vec()),
        }
    }

    pub(crate) fn on_response(&mut self, msg: &[u8]) {
        match self.kind {
            Kind::Unary(_) | Kind::Write => self.response = Some(msg.to_vec()),
            Kind::Streaming(_) => self.responses.push(msg.to_vec()),
            Kind::Read => {
                self.num_reads += 1;
                self.bytes_read += scan(msg).data_len;
            }
        }
    }

    /// `WriteHandler.handleReq`.
    fn on_write_request(&mut self, msg: &[u8]) {
        let f = scan(msg);
        let size = f.data_len;
        if !self.resources.contains(&f.resource_name) {
            self.resources.push(f.resource_name);
        }
        if self.num_writes == 0
            || self.offsets.last().copied().unwrap_or(0) + self.bytes_sent_in_sequence
                != f.write_offset
        {
            self.offsets.push(f.write_offset);
            self.bytes_sent_in_sequence = 0;
        }
        if f.finish_write {
            self.finish_writes.push(f.write_offset + size);
        }
        self.num_writes += 1;
        self.bytes_sent += size;
        self.bytes_sent_in_sequence += size;
    }

    /// Writes the `LogEntry` for the closed call (`LoggingForwardingCall.onClose`).
    pub(crate) fn finish(self, result: &Result<(), GrpcStatus>) {
        let end = SystemTime::now();
        let mut details_inner = Vec::new();
        let field = match self.kind {
            Kind::Unary(n) => {
                if let Some(r) = &self.request {
                    encode_bytes_always(1, r, &mut details_inner);
                }
                if let Some(r) = &self.response {
                    encode_bytes_always(2, r, &mut details_inner);
                }
                n
            }
            Kind::Streaming(n) => {
                if let Some(r) = &self.request {
                    encode_bytes_always(1, r, &mut details_inner);
                }
                for r in &self.responses {
                    encode_bytes_always(2, r, &mut details_inner);
                }
                n
            }
            Kind::Read => {
                if let Some(r) = &self.request {
                    encode_bytes_always(1, r, &mut details_inner);
                }
                encode_int64(2, self.num_reads, &mut details_inner);
                encode_int64(3, self.bytes_read, &mut details_inner);
                5
            }
            Kind::Write => {
                for r in &self.resources {
                    encode_bytes_always(1, r.as_bytes(), &mut details_inner);
                }
                encode_int64(2, self.num_writes, &mut details_inner);
                encode_int64(3, self.bytes_sent, &mut details_inner);
                if let Some(r) = &self.response {
                    encode_bytes_always(4, r, &mut details_inner);
                }
                encode_packed_int64(5, &self.offsets, &mut details_inner);
                encode_packed_int64(6, &self.finish_writes, &mut details_inner);
                6
            }
        };
        let mut details = Vec::new();
        encode_bytes_always(field, &details_inner, &mut details);

        let (code, message) = match result {
            Ok(()) => (0, String::new()),
            Err(s) => (s.code, s.message.clone()),
        };
        let mut status = Vec::new();
        encode_int32(1, code, &mut status);
        encode_string(2, &message, &mut status);

        let mut entry = Vec::new();
        if let Some(m) = &self.metadata {
            encode_bytes_always(1, m, &mut entry);
        }
        encode_bytes_always(2, &status, &mut entry);
        encode_string(3, &self.method, &mut entry);
        encode_bytes_always(4, &details, &mut entry);
        encode_bytes_always(5, &timestamp(self.start), &mut entry);
        encode_bytes_always(6, &timestamp(end), &mut entry);
        self.sink.write_entry(&entry);
    }
}

fn timestamp(t: SystemTime) -> Vec<u8> {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let mut out = Vec::new();
    encode_int64(1, d.as_secs() as i64, &mut out);
    encode_int32(2, d.subsec_nanos() as i32, &mut out);
    out
}

/// proto3 packed encoding of a `repeated int64`.
fn encode_packed_int64(field: u32, vals: &[i64], buf: &mut Vec<u8>) {
    if vals.is_empty() {
        return;
    }
    let mut packed = Vec::new();
    for v in vals {
        encode_varint(*v as u64, &mut packed);
    }
    encode_bytes_always(field, &packed, buf);
}

/// The fields of `WriteRequest` / `ReadResponse` that the handlers read.
#[derive(Default)]
struct Scanned {
    resource_name: String,
    write_offset: i64,
    finish_write: bool,
    data_len: i64,
}

/// `WriteRequest` is `{resource_name = 1, write_offset = 2, finish_write = 3, data = 10}` and
/// `ReadResponse` is `{data = 10}`.
fn scan(msg: &[u8]) -> Scanned {
    let mut out = Scanned::default();
    let mut pos = 0;
    while pos < msg.len() {
        let Ok((field, wt)) = decode_tag(msg, &mut pos) else {
            break;
        };
        match wt {
            WIRE_TYPE_VARINT => {
                let Ok(v) = decode_varint(msg, &mut pos) else {
                    break;
                };
                match field {
                    2 => out.write_offset = v as i64,
                    3 => out.finish_write = v != 0,
                    _ => {}
                }
            }
            WIRE_TYPE_LENGTH_DELIMITED => {
                let Ok(b) = decode_bytes(msg, &mut pos) else {
                    break;
                };
                match field {
                    1 => out.resource_name = String::from_utf8_lossy(b).into_owned(),
                    10 => out.data_len += b.len() as i64,
                    _ => {}
                }
            }
            WIRE_TYPE_64BIT => pos += 8,
            WIRE_TYPE_32BIT => pos += 4,
            _ => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delimited_entries(buf: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < buf.len() {
            let len = decode_varint(buf, &mut pos).unwrap() as usize;
            out.push(buf[pos..pos + len].to_vec());
            pos += len;
        }
        out
    }

    fn field_bytes(msg: &[u8], want: u32) -> Vec<Vec<u8>> {
        let mut pos = 0;
        let mut out = Vec::new();
        while pos < msg.len() {
            let (f, wt) = decode_tag(msg, &mut pos).unwrap();
            match wt {
                WIRE_TYPE_VARINT => {
                    let v = decode_varint(msg, &mut pos).unwrap();
                    if f == want {
                        out.push(v.to_le_bytes().to_vec());
                    }
                }
                WIRE_TYPE_LENGTH_DELIMITED => {
                    let b = decode_bytes(msg, &mut pos).unwrap();
                    if f == want {
                        out.push(b.to_vec());
                    }
                }
                _ => panic!("unexpected wire type"),
            }
        }
        out
    }

    fn temp_log(name: &str) -> (std::path::PathBuf, GrpcLog) {
        let p = std::env::temp_dir().join(format!("zel-grpc-log-{name}-{}", std::process::id()));
        let log = GrpcLog::create(&p).unwrap();
        (p, log)
    }

    fn write_request(resource: &str, offset: i64, finish: bool, data: &[u8]) -> Vec<u8> {
        let mut m = Vec::new();
        encode_string(1, resource, &mut m);
        encode_int64(2, offset, &mut m);
        encode_bool(3, finish, &mut m);
        encode_bytes(10, data, &mut m);
        m
    }

    #[test]
    fn unlogged_methods_have_no_handler() {
        let (p, log) = temp_log("unlogged");
        assert!(CallLog::start(&log, "/some.Service/Method", None).is_none());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn unary_entry_carries_request_response_status_and_metadata() {
        let (p, log) = temp_log("unary");
        let md = zel_util::base64_encode(b"meta");
        let mut call = CallLog::start(
            &log,
            "/build.bazel.remote.execution.v2.ActionCache/GetActionResult",
            Some(&md),
        )
        .unwrap();
        call.on_request(b"req");
        call.on_response(b"resp");
        call.finish(&Ok(()));
        call_err(&log);
        let entries = delimited_entries(&std::fs::read(&p).unwrap());
        assert_eq!(entries.len(), 2);
        let e = &entries[0];
        assert_eq!(field_bytes(e, 1), vec![b"meta".to_vec()]);
        assert_eq!(
            field_bytes(e, 3),
            vec![b"build.bazel.remote.execution.v2.ActionCache/GetActionResult".to_vec()]
        );
        let details = field_bytes(e, 4).remove(0);
        let get_action_result = field_bytes(&details, 8).remove(0);
        assert_eq!(field_bytes(&get_action_result, 1), vec![b"req".to_vec()]);
        assert_eq!(field_bytes(&get_action_result, 2), vec![b"resp".to_vec()]);
        assert_eq!(field_bytes(e, 5).len(), 1);
        assert_eq!(field_bytes(e, 6).len(), 1);
        // The second entry has a non-OK status.
        let status = field_bytes(&entries[1], 2).remove(0);
        assert_eq!(field_bytes(&status, 1)[0][0], 5);
        assert_eq!(field_bytes(&status, 2), vec![b"nope".to_vec()]);
        let _ = std::fs::remove_file(p);
    }

    fn call_err(log: &GrpcLog) {
        let call = CallLog::start(
            log,
            "/build.bazel.remote.execution.v2.ActionCache/GetActionResult",
            None,
        )
        .unwrap();
        call.finish(&Err(GrpcStatus::new(5, "nope")));
    }

    #[test]
    fn execute_logs_every_operation() {
        let (p, log) = temp_log("execute");
        let mut call = CallLog::start(
            &log,
            "/build.bazel.remote.execution.v2.Execution/Execute",
            None,
        )
        .unwrap();
        call.on_request(b"r");
        call.on_response(b"op1");
        call.on_response(b"op2");
        call.finish(&Ok(()));
        let e = delimited_entries(&std::fs::read(&p).unwrap()).remove(0);
        let details = field_bytes(&field_bytes(&e, 4).remove(0), 7).remove(0);
        assert_eq!(field_bytes(&details, 1), vec![b"r".to_vec()]);
        assert_eq!(
            field_bytes(&details, 2),
            vec![b"op1".to_vec(), b"op2".to_vec()]
        );
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn read_counts_reads_and_bytes() {
        let (p, log) = temp_log("read");
        let mut call = CallLog::start(&log, "/google.bytestream.ByteStream/Read", None).unwrap();
        call.on_request(b"rr");
        for n in [3usize, 5] {
            let mut m = Vec::new();
            encode_bytes(10, &vec![7u8; n], &mut m);
            call.on_response(&m);
        }
        call.finish(&Ok(()));
        let e = delimited_entries(&std::fs::read(&p).unwrap()).remove(0);
        let read = field_bytes(&field_bytes(&e, 4).remove(0), 5).remove(0);
        assert_eq!(field_bytes(&read, 1), vec![b"rr".to_vec()]);
        assert_eq!(field_bytes(&read, 2)[0][0], 2);
        assert_eq!(field_bytes(&read, 3)[0][0], 8);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn write_tracks_resources_offsets_and_sizes() {
        let (p, log) = temp_log("write");
        let mut call = CallLog::start(&log, "/google.bytestream.ByteStream/Write", None).unwrap();
        call.on_request(&write_request("uploads/x", 0, false, &[1; 4]));
        call.on_request(&write_request("", 4, false, &[1; 2]));
        // Non-sequential offset starts a new sequence.
        call.on_request(&write_request("", 100, true, &[1; 1]));
        call.on_response(b"wr");
        call.finish(&Ok(()));
        let e = delimited_entries(&std::fs::read(&p).unwrap()).remove(0);
        let w = field_bytes(&field_bytes(&e, 4).remove(0), 6).remove(0);
        assert_eq!(field_bytes(&w, 1), vec![b"uploads/x".to_vec(), Vec::new()]);
        assert_eq!(field_bytes(&w, 2)[0][0], 3);
        assert_eq!(field_bytes(&w, 3)[0][0], 7);
        assert_eq!(field_bytes(&w, 4), vec![b"wr".to_vec()]);
        // Packed varints: offsets [0, 100] and finish_writes [101].
        assert_eq!(field_bytes(&w, 5), vec![vec![0u8, 100]]);
        assert_eq!(field_bytes(&w, 6), vec![vec![101u8]]);
        let _ = std::fs::remove_file(p);
    }
}
