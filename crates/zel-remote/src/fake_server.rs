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

//! An in-process fake Remote Execution API v2 server (Capabilities, ContentAddressableStorage,
//! ByteStream including zstd `compressed-blobs`, ActionCache, Execution, Operations) speaking
//! real gRPC over real HTTP/2 framing, via either an in-memory pipe or TCP / Unix / TLS.

use crate::digest::DigestFn;
use crate::grpc::{frame_message, percent_encode, GrpcStatus, MessageParser};
use crate::hpack::Header;
use crate::http2::{Conn, Event, LocalSettings, Stream};
use crate::transport::{memory_pair, Connector, Transport};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};
use zel_proto::reapi::*;
use zel_util::{base64_encode, sha256};

pub const CAS: &str = "/build.bazel.remote.execution.v2.ContentAddressableStorage/";
pub const AC: &str = "/build.bazel.remote.execution.v2.ActionCache/";
pub const EXEC: &str = "/build.bazel.remote.execution.v2.Execution/";
pub const CAPS: &str = "/build.bazel.remote.execution.v2.Capabilities/GetCapabilities";
pub const BYTESTREAM: &str = "/google.bytestream.ByteStream/";

pub const EXECUTE_RESPONSE_TYPE: &str =
    "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteResponse";
pub const EXECUTE_METADATA_TYPE: &str =
    "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteOperationMetadata";
pub const PRECONDITION_FAILURE_TYPE: &str = "type.googleapis.com/google.rpc.PreconditionFailure";

/// Inputs handed to a fake executor.
pub struct ExecContext<'a> {
    pub server: &'a FakeReapiServer,
    pub action: &'a Action,
    pub command: &'a Command,
    pub action_digest: &'a Digest,
}

pub type Executor = dyn Fn(&ExecContext<'_>) -> Result<ActionResult, GrpcStatus> + Send + Sync;

/// Server behaviour knobs.
#[derive(Clone)]
pub struct FakeConfig {
    pub exec_enabled: bool,
    pub update_enabled: bool,
    pub omit_update_capabilities: bool,
    pub max_batch_total_size_bytes: i64,
    pub high_api_version: SemVer,
    pub low_api_version: SemVer,
    pub deprecated_api_version: Option<SemVer>,
    pub omit_api_versions: bool,
    pub instance_name: String,
    /// ByteStream read chunk size.
    pub read_chunk: usize,
    /// When set, Execute closes its stream (UNAVAILABLE) after sending the first operation so
    /// the client has to resume with WaitExecution.
    pub drop_execute_stream_after_first_op: bool,
    /// When set, `GetTree` splits each page into streamed `GetTreeResponse` batches of this size.
    pub get_tree_stream_batch_size: usize,
    /// When set, Execute ends cleanly (OK status) after sending the first incomplete operation.
    pub clean_eof_after_first_op: bool,
    /// When set, Execute ends cleanly (OK status) with zero operations.
    pub clean_eof_without_op: bool,
    pub get_tree_page_size: usize,
    pub advertise_digest_functions: Vec<i32>,
    pub supported_compressors: Vec<i32>,
    /// Optional symlink_absolute_path_strategy value on CacheCapabilities.
    pub symlink_absolute_path_strategy: i32,
    /// When set, Execute returns an `ExecuteResponse` with `result: None` and OK status.
    pub omit_action_result: bool,
    /// Delay before answering `ByteStream.Read` (to exercise idle timeouts).
    pub read_delay: std::time::Duration,
    /// `ExecuteResponse.message` attached to executed (non-cached) responses.
    pub execute_message: String,
    pub fast_cdc_2020_params: Option<FastCdc2020Params>,
    pub rep_max_cdc_params: Option<RepMaxCdcParams>,
    pub split_blob_support: bool,
    pub splice_blob_support: bool,
    /// Encoded unary responses for testing companion services on the same transport.
    pub unary_responses: HashMap<String, Vec<u8>>,
}

impl Default for FakeConfig {
    fn default() -> Self {
        Self {
            exec_enabled: true,
            update_enabled: true,
            omit_update_capabilities: false,
            max_batch_total_size_bytes: 4 << 20,
            high_api_version: SemVer {
                major: 2,
                minor: 3,
                patch: 0,
                prerelease: String::new(),
            },
            low_api_version: SemVer {
                major: 2,
                minor: 0,
                patch: 0,
                prerelease: String::new(),
            },
            deprecated_api_version: None,
            omit_api_versions: false,
            instance_name: String::new(),
            read_chunk: 64 * 1024,
            drop_execute_stream_after_first_op: false,
            get_tree_stream_batch_size: 0,
            clean_eof_after_first_op: false,
            clean_eof_without_op: false,
            get_tree_page_size: 0,
            advertise_digest_functions: vec![
                digest_function::SHA256,
                digest_function::SHA1,
                digest_function::MD5,
                digest_function::SHA384,
                digest_function::SHA512,
                digest_function::BLAKE3,
            ],
            supported_compressors: vec![0, 1], // IDENTITY, ZSTD
            symlink_absolute_path_strategy: 0,
            omit_action_result: false,
            read_delay: std::time::Duration::ZERO,
            execute_message: String::new(),
            fast_cdc_2020_params: None,
            rep_max_cdc_params: None,
            split_blob_support: false,
            splice_blob_support: false,
            unary_responses: HashMap::new(),
        }
    }
}

#[derive(Default)]
struct Inner {
    cas: HashMap<String, Vec<u8>>,
    ac: HashMap<String, ActionResult>,
    ops: HashMap<String, Vec<Operation>>,
    counts: HashMap<String, usize>,
    last_headers: HashMap<String, Vec<Header>>,
    last_get_action_result: Option<GetActionResultRequest>,
    faults: VecDeque<(String, GrpcStatus)>,
    next_op: u64,
    executions: usize,
    cas_writes: usize,
    compressed_bytestream_writes: usize,
    compressed_bytestream_reads: usize,
    /// Digests (hash) whose next BatchRead/Read is reported missing (to simulate eviction).
    evict_on_read: Vec<String>,
    /// Blobs reported present by the next FindMissingBlobs but dropped right afterwards.
    forget_after_find_missing: Vec<String>,
    /// Uncommitted ByteStream upload bytes by resource name (for `QueryWriteStatus`).
    partial_writes: HashMap<String, Vec<u8>>,
    /// The next Write commits only this many bytes, then fails with UNAVAILABLE.
    fail_next_write_after: Option<usize>,
    query_write_status_unimplemented: bool,
    /// Remote Asset API: content served for a URI by `FetchBlob`.
    assets: HashMap<String, Vec<u8>>,
    fetch_blob_requests: Vec<FetchBlobRequest>,
}

struct Shared {
    inner: Mutex<Inner>,
    cfg: Mutex<FakeConfig>,
    executor: Mutex<Option<Arc<Executor>>>,
}

/// Handle to the fake server.
#[derive(Clone)]
pub struct FakeReapiServer {
    sh: Arc<Shared>,
}

impl Default for FakeReapiServer {
    fn default() -> Self {
        Self::new()
    }
}

fn verify_blob_hash(hash: &str, data: &[u8], df_proto: i32) -> bool {
    if let Ok(df) = DigestFn::try_from(df_proto) {
        if df.hash(data) == hash {
            return true;
        }
    }
    for df in [
        DigestFn::Sha256,
        DigestFn::Md5,
        DigestFn::Sha1,
        DigestFn::Blake3,
        DigestFn::Sha384,
        DigestFn::Sha512,
        DigestFn::Vso,
        DigestFn::Murmur3,
        DigestFn::Sha256Tree,
    ] {
        if hash.len() == df.hex_len() && df.hash(data) == hash {
            return true;
        }
    }
    false
}

impl FakeReapiServer {
    pub fn new() -> Self {
        Self {
            sh: Arc::new(Shared {
                inner: Mutex::new(Inner::default()),
                cfg: Mutex::new(FakeConfig::default()),
                executor: Mutex::new(None),
            }),
        }
    }

    pub fn configure(&self, f: impl FnOnce(&mut FakeConfig)) {
        f(&mut self.sh.cfg.lock().unwrap());
    }

    /// Sets `ExecuteResponse.message` on executed responses.
    pub fn set_execute_message(&self, msg: &str) {
        self.sh.cfg.lock().unwrap().execute_message = msg.to_string();
    }

    pub fn set_executor(
        &self,
        f: impl Fn(&ExecContext<'_>) -> Result<ActionResult, GrpcStatus> + Send + Sync + 'static,
    ) {
        *self.sh.executor.lock().unwrap() = Some(Arc::new(f));
    }

    /// Makes the next call whose method path contains `method_substr` fail with `status`.
    /// The next ByteStream.Write keeps its first `bytes` bytes as a partial upload and fails.
    pub fn fail_next_write_after(&self, bytes: usize) {
        self.sh.inner.lock().unwrap().fail_next_write_after = Some(bytes);
    }

    /// Makes `QueryWriteStatus` answer `UNIMPLEMENTED`.
    pub fn disable_query_write_status(&self) {
        self.sh
            .inner
            .lock()
            .unwrap()
            .query_write_status_unimplemented = true;
    }

    pub fn inject_fault(&self, method_substr: &str, status: GrpcStatus) {
        self.sh
            .inner
            .lock()
            .unwrap()
            .faults
            .push_back((method_substr.to_string(), status));
    }

    pub fn evict_on_next_read(&self, hash: &str) {
        self.sh
            .inner
            .lock()
            .unwrap()
            .evict_on_read
            .push(hash.to_string());
    }

    /// The next FindMissingBlobs reports `hash` as present, then the CAS silently drops it.
    pub fn forget_after_next_find_missing(&self, hash: &str) {
        self.sh
            .inner
            .lock()
            .unwrap()
            .forget_after_find_missing
            .push(hash.to_string());
    }

    /// Makes the Remote Asset `Fetch` service serve `data` for `uri`.
    pub fn put_asset(&self, uri: &str, data: &[u8]) {
        self.sh
            .inner
            .lock()
            .unwrap()
            .assets
            .insert(uri.to_string(), data.to_vec());
    }

    /// The `FetchBlob` requests received so far.
    pub fn fetch_blob_requests(&self) -> Vec<FetchBlobRequest> {
        self.sh.inner.lock().unwrap().fetch_blob_requests.clone()
    }

    pub fn put_blob(&self, data: &[u8]) -> Digest {
        let d = Digest {
            hash: sha256::hex_digest(data),
            size_bytes: data.len() as i64,
        };
        self.sh
            .inner
            .lock()
            .unwrap()
            .cas
            .insert(d.hash.clone(), data.to_vec());
        d
    }

    pub fn put_blob_with(&self, df: DigestFn, data: &[u8]) -> Digest {
        let d = df.digest(data);
        self.sh
            .inner
            .lock()
            .unwrap()
            .cas
            .insert(d.hash.clone(), data.to_vec());
        d
    }

    pub fn get_blob(&self, d: &Digest) -> Option<Vec<u8>> {
        self.sh.inner.lock().unwrap().cas.get(&d.hash).cloned()
    }

    pub fn remove_blob(&self, d: &Digest) {
        self.sh.inner.lock().unwrap().cas.remove(&d.hash);
    }

    pub fn poison_all_ac(&self, bad: ActionResult) {
        for v in self.sh.inner.lock().unwrap().ac.values_mut() {
            *v = bad.clone();
        }
    }

    pub fn blob_count(&self) -> usize {
        self.sh.inner.lock().unwrap().cas.len()
    }

    pub fn ac_count(&self) -> usize {
        self.sh.inner.lock().unwrap().ac.len()
    }

    /// All stored action results.
    pub fn action_results(&self) -> Vec<ActionResult> {
        self.sh.inner.lock().unwrap().ac.values().cloned().collect()
    }

    pub fn get_action_result(&self, d: &Digest) -> Option<ActionResult> {
        self.sh.inner.lock().unwrap().ac.get(&d.hash).cloned()
    }

    pub fn last_get_action_result_request(&self) -> Option<GetActionResultRequest> {
        self.sh.inner.lock().unwrap().last_get_action_result.clone()
    }

    pub fn put_action_result(&self, d: &Digest, r: ActionResult) {
        self.sh.inner.lock().unwrap().ac.insert(d.hash.clone(), r);
    }

    /// Number of calls seen for a method (full path or suffix, e.g. "FindMissingBlobs").
    pub fn request_count(&self, method_suffix: &str) -> usize {
        self.sh
            .inner
            .lock()
            .unwrap()
            .counts
            .iter()
            .filter(|(k, _)| k.ends_with(method_suffix))
            .map(|(_, v)| *v)
            .sum()
    }

    pub fn executions(&self) -> usize {
        self.sh.inner.lock().unwrap().executions
    }

    pub fn cas_write_count(&self) -> usize {
        self.sh.inner.lock().unwrap().cas_writes
    }

    pub fn compressed_bytestream_writes(&self) -> usize {
        self.sh.inner.lock().unwrap().compressed_bytestream_writes
    }

    pub fn compressed_bytestream_reads(&self) -> usize {
        self.sh.inner.lock().unwrap().compressed_bytestream_reads
    }

    /// Request headers of the last call to `method_suffix`.
    pub fn last_headers(&self, method_suffix: &str) -> Option<Vec<Header>> {
        self.sh
            .inner
            .lock()
            .unwrap()
            .last_headers
            .iter()
            .find(|(k, _)| k.ends_with(method_suffix))
            .map(|(_, v)| v.clone())
    }

    /// Creates a new in-memory connection served by this server.
    pub fn connect_memory(&self) -> Transport {
        let (c, s) = memory_pair();
        self.serve_transport(s);
        c
    }

    /// Serves one accepted transport on a background thread.
    pub fn serve_transport(&self, t: Transport) {
        let me = self.clone();
        let _ = std::thread::Builder::new()
            .name("fake-reapi-conn".into())
            .spawn(move || {
                let Ok((_conn, rx)) = Conn::server_from(t, LocalSettings::default()) else {
                    return;
                };
                while let Ok(stream) = rx.recv() {
                    let me = me.clone();
                    let _ = std::thread::spawn(move || me.handle_stream(stream));
                }
            });
    }

    /// Accepts TCP connections forever on `listener` (spawns a thread).
    pub fn serve_tcp(&self, listener: std::net::TcpListener) {
        let me = self.clone();
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let _ = s.set_nodelay(true);
                let (Ok(r), Ok(w)) = (s.try_clone(), s.try_clone()) else {
                    continue;
                };
                me.serve_transport(Transport {
                    reader: Box::new(r),
                    writer: Box::new(w),
                    shutdown: Box::new(move || {
                        let _ = s.shutdown(std::net::Shutdown::Both);
                    }),
                });
            }
        });
    }

    /// A ready-to-use REAPI client talking to this server over in-memory connections.
    pub fn client(&self, exec: bool) -> crate::reapi_client::ReapiClient {
        use crate::grpc::{Channel, RetryPolicy};
        use crate::reapi_client::{ReapiClient, ReapiConfig};
        let ch = Arc::new(Channel::new(self.connector(), 4, vec![]));
        let cfg = ReapiConfig {
            retry: RetryPolicy {
                initial_delay: std::time::Duration::from_millis(1),
                max_retries: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        ReapiClient::new(ch.clone(), if exec { Some(ch) } else { None }, cfg)
    }

    /// A [`Connector`] producing in-memory connections to this server.
    pub fn connector(&self) -> Arc<dyn Connector> {
        Arc::new(FakeConnector(self.clone()))
    }

    fn handle_stream(&self, st: Stream) {
        let mut headers: Vec<Header> = Vec::new();
        let mut parser = MessageParser::default();
        let mut msgs: Vec<Vec<u8>> = Vec::new();
        loop {
            match st.recv(None) {
                Ok(Event::Headers(h)) => headers = h,
                Ok(Event::Data(d)) => {
                    parser.push(&d);
                    while let Ok(Some(m)) = parser.next() {
                        msgs.push(m);
                    }
                }
                Ok(Event::End) => break,
                _ => return,
            }
        }
        let path = headers
            .iter()
            .find(|h| h.0 == ":path")
            .map(|h| h.1.clone())
            .unwrap_or_default();
        let fault = {
            let mut g = self.sh.inner.lock().unwrap();
            *g.counts.entry(path.clone()).or_insert(0) += 1;
            g.last_headers.insert(path.clone(), headers);
            match g.faults.iter().position(|(m, _)| path.contains(m.as_str())) {
                Some(i) => g.faults.remove(i).map(|f| f.1),
                None => None,
            }
        };
        if let Some(f) = fault {
            let _ = respond(&st, Err(f));
            return;
        }
        let res = self.dispatch(&path, &msgs, &st);
        let _ = respond(&st, res);
    }

    fn dispatch(
        &self,
        path: &str,
        msgs: &[Vec<u8>],
        st: &Stream,
    ) -> Result<Vec<Vec<u8>>, GrpcStatus> {
        let first = msgs.first().map(std::vec::Vec::as_slice).unwrap_or(&[]);
        let bad = |e: zel_proto::DecodeError| GrpcStatus::new(3, format!("bad request: {e}"));
        let cfg = self.sh.cfg.lock().unwrap().clone();
        if let Some(response) = cfg.unary_responses.get(path) {
            return Ok(vec![response.clone()]);
        }
        if path == CAPS {
            let _ = GetCapabilitiesRequest::decode(first).map_err(bad)?;
            let caps = ServerCapabilities {
                cache_capabilities: Some(CacheCapabilities {
                    digest_functions: cfg.advertise_digest_functions.clone(),
                    action_cache_update_capabilities: if cfg.omit_update_capabilities {
                        None
                    } else {
                        Some(ActionCacheUpdateCapabilities {
                            update_enabled: cfg.update_enabled,
                        })
                    },
                    max_batch_total_size_bytes: cfg.max_batch_total_size_bytes,
                    supported_compressors: cfg.supported_compressors.clone(),
                    symlink_absolute_path_strategy: cfg.symlink_absolute_path_strategy,
                    fast_cdc_2020_params: cfg.fast_cdc_2020_params.clone(),
                    rep_max_cdc_params: cfg.rep_max_cdc_params.clone(),
                    split_blob_support: cfg.split_blob_support,
                    splice_blob_support: cfg.splice_blob_support,
                    ..Default::default()
                }),
                execution_capabilities: Some(ExecutionCapabilities {
                    digest_function: *cfg
                        .advertise_digest_functions
                        .first()
                        .unwrap_or(&digest_function::SHA256),
                    digest_functions: cfg.advertise_digest_functions.clone(),
                    exec_enabled: cfg.exec_enabled,
                    ..Default::default()
                }),
                deprecated_api_version: cfg.deprecated_api_version.clone(),
                low_api_version: if cfg.omit_api_versions {
                    None
                } else {
                    Some(cfg.low_api_version.clone())
                },
                high_api_version: if cfg.omit_api_versions {
                    None
                } else {
                    Some(cfg.high_api_version.clone())
                },
            };
            return Ok(vec![caps.encode_to_vec()]);
        }
        if path == "/build.bazel.remote.asset.v1.Fetch/FetchBlob" {
            let r = FetchBlobRequest::decode(first).map_err(bad)?;
            let mut g = self.sh.inner.lock().unwrap();
            g.fetch_blob_requests.push(r.clone());
            let found = r
                .uris
                .iter()
                .find_map(|u| g.assets.get(u).map(|d| (u.clone(), d.clone())));
            let resp = match found {
                Some((uri, data)) => {
                    let d = DigestFn::try_from(r.digest_function)
                        .ok()
                        .unwrap_or(DigestFn::Sha256)
                        .digest(&data);
                    g.cas.insert(d.hash.clone(), data);
                    FetchBlobResponse {
                        status: Some(RpcStatus::default()),
                        uri,
                        blob_digest: Some(d),
                        digest_function: r.digest_function,
                        ..Default::default()
                    }
                }
                None => FetchBlobResponse {
                    status: Some(RpcStatus {
                        code: code::NOT_FOUND,
                        message: "asset not found".into(),
                        details: Vec::new(),
                    }),
                    ..Default::default()
                },
            };
            return Ok(vec![resp.encode_to_vec()]);
        }
        match path.strip_prefix(CAS) {
            Some("SplitBlob") => {
                if !cfg.split_blob_support {
                    return Err(GrpcStatus::new(code::UNIMPLEMENTED, "SplitBlob disabled"));
                }
                let r = SplitBlobRequest::decode(first).map_err(bad)?;
                let d = r
                    .blob_digest
                    .ok_or_else(|| GrpcStatus::new(code::INVALID_ARGUMENT, "missing digest"))?;
                let df = DigestFn::try_from(r.digest_function)
                    .ok()
                    .ok_or_else(|| GrpcStatus::new(code::INVALID_ARGUMENT, "digest function"))?;
                let c = crate::chunking::Chunker::negotiate(
                    &CacheCapabilities {
                        fast_cdc_2020_params: cfg.fast_cdc_2020_params,
                        rep_max_cdc_params: cfg.rep_max_cdc_params,
                        ..Default::default()
                    },
                    match r.chunking_function {
                        chunking_function::FAST_CDC_2020 => {
                            crate::chunking::ChunkingFunction::FastCdc2020
                        }
                        chunking_function::REP_MAX_CDC => {
                            crate::chunking::ChunkingFunction::RepMaxCdc
                        }
                        _ => crate::chunking::ChunkingFunction::Auto,
                    },
                )
                .ok_or_else(|| GrpcStatus::new(code::INVALID_ARGUMENT, "chunking function"))?;
                let mut g = self.sh.inner.lock().unwrap();
                let data = g
                    .cas
                    .get(&d.hash)
                    .cloned()
                    .ok_or_else(|| GrpcStatus::new(code::NOT_FOUND, "blob"))?;
                let mut chunks = Vec::new();
                let mut rest = data.as_slice();
                while !rest.is_empty() {
                    let n = c.cut(rest);
                    let digest = df.digest(&rest[..n]);
                    g.cas.insert(digest.hash.clone(), rest[..n].to_vec());
                    chunks.push(digest);
                    rest = &rest[n..];
                }
                return Ok(vec![SplitBlobResponse {
                    chunk_digests: chunks,
                    chunking_function: c.function(),
                }
                .encode_to_vec()]);
            }
            Some("SpliceBlob") => {
                if !cfg.splice_blob_support {
                    return Err(GrpcStatus::new(code::UNIMPLEMENTED, "SpliceBlob disabled"));
                }
                let r = SpliceBlobRequest::decode(first).map_err(bad)?;
                let d = r
                    .blob_digest
                    .ok_or_else(|| GrpcStatus::new(code::INVALID_ARGUMENT, "missing digest"))?;
                let df = DigestFn::try_from(r.digest_function)
                    .ok()
                    .ok_or_else(|| GrpcStatus::new(code::INVALID_ARGUMENT, "digest function"))?;
                let mut g = self.sh.inner.lock().unwrap();
                let mut data = Vec::new();
                for chunk in r.chunk_digests {
                    data.extend_from_slice(
                        g.cas
                            .get(&chunk.hash)
                            .ok_or_else(|| GrpcStatus::new(code::NOT_FOUND, "chunk"))?,
                    );
                }
                if df.digest(&data) != d {
                    return Err(GrpcStatus::new(
                        code::INVALID_ARGUMENT,
                        "blob digest mismatch",
                    ));
                }
                g.cas.insert(d.hash.clone(), data);
                return Ok(vec![SpliceBlobResponse {
                    blob_digest: Some(d),
                }
                .encode_to_vec()]);
            }
            Some("FindMissingBlobs") => {
                let r = FindMissingBlobsRequest::decode(first).map_err(bad)?;
                let mut g = self.sh.inner.lock().unwrap();
                let missing: Vec<Digest> = r
                    .blob_digests
                    .iter()
                    .filter(|d| d.size_bytes > 0 && !g.cas.contains_key(&d.hash))
                    .cloned()
                    .collect();
                let forget: Vec<String> = g.forget_after_find_missing.clone();
                for d in &r.blob_digests {
                    if let Some(i) = forget.iter().position(|h| *h == d.hash) {
                        if g.cas.remove(&d.hash).is_some() {
                            g.forget_after_find_missing.retain(|h| *h != forget[i]);
                        }
                    }
                }
                return Ok(vec![FindMissingBlobsResponse {
                    missing_blob_digests: missing,
                }
                .encode_to_vec()]);
            }
            Some("BatchUpdateBlobs") => {
                let r = BatchUpdateBlobsRequest::decode(first).map_err(bad)?;
                let total: i64 = r.requests.iter().map(|x| x.data.len() as i64).sum();
                if cfg.max_batch_total_size_bytes > 0 && total > cfg.max_batch_total_size_bytes {
                    return Err(GrpcStatus::new(3, "batch too large"));
                }
                let df_proto = r.digest_function;
                let mut resp = BatchUpdateBlobsResponse::default();
                let mut g = self.sh.inner.lock().unwrap();
                for item in r.requests {
                    let d = item.digest.clone().unwrap_or_default();
                    let decoded = if item.compressor == 1 {
                        zel_util::zstd::decompress(&item.data)
                            .map_err(|e| GrpcStatus::new(3, format!("bad zstd: {e}")))?
                    } else {
                        item.data
                    };
                    let ok = decoded.len() as i64 == d.size_bytes
                        && verify_blob_hash(&d.hash, &decoded, df_proto);
                    let status = if ok {
                        g.cas.insert(d.hash.clone(), decoded);
                        g.cas_writes += 1;
                        RpcStatus::default()
                    } else {
                        RpcStatus {
                            code: 3,
                            message: "digest mismatch".into(),
                            details: vec![],
                        }
                    };
                    resp.responses.push(BatchUpdateBlobsResponseItem {
                        digest: Some(d),
                        status: Some(status),
                    });
                }
                return Ok(vec![resp.encode_to_vec()]);
            }
            Some("BatchReadBlobs") => {
                let r = BatchReadBlobsRequest::decode(first).map_err(bad)?;
                let want_zstd = r.acceptable_compressors.contains(&1);
                let mut resp = BatchReadBlobsResponse::default();
                let mut g = self.sh.inner.lock().unwrap();
                for d in r.digests {
                    let evicted = g
                        .evict_on_read
                        .iter()
                        .position(|h| *h == d.hash)
                        .map(|i| g.evict_on_read.remove(i))
                        .is_some();
                    let (data, compressor, status) = match g.cas.get(&d.hash) {
                        Some(b) if !evicted => {
                            if want_zstd && !b.is_empty() {
                                (zel_util::zstd::compress(b), 1, RpcStatus::default())
                            } else {
                                (b.clone(), 0, RpcStatus::default())
                            }
                        }
                        _ => (
                            vec![],
                            0,
                            RpcStatus {
                                code: 5,
                                message: "not found".into(),
                                details: vec![],
                            },
                        ),
                    };
                    resp.responses.push(BatchReadBlobsResponseItem {
                        digest: Some(d),
                        data,
                        compressor,
                        status: Some(status),
                    });
                }
                return Ok(vec![resp.encode_to_vec()]);
            }
            Some("GetTree") => {
                let r = GetTreeRequest::decode(first).map_err(bad)?;
                let root = r.root_digest.unwrap_or_default();
                let g = self.sh.inner.lock().unwrap();
                let mut dirs = Vec::new();
                let mut stack = vec![root];
                while let Some(d) = stack.pop() {
                    let empty = Vec::new();
                    let blob = match g.cas.get(&d.hash) {
                        Some(b) => b,
                        None if d.size_bytes == 0 => &empty,
                        None => {
                            return Err(GrpcStatus::new(5, format!("missing directory {}", d.hash)))
                        }
                    };
                    let dir = Directory::decode(blob).map_err(bad)?;
                    for sub in &dir.directories {
                        stack.push(sub.digest.clone().unwrap_or_default());
                    }
                    dirs.push(dir);
                }
                let page = if cfg.get_tree_page_size > 0 {
                    cfg.get_tree_page_size
                } else {
                    usize::MAX
                };
                let start: usize = r.page_token.parse().unwrap_or(0);
                let end = start.saturating_add(page).min(dirs.len());
                let next = if end < dirs.len() {
                    end.to_string()
                } else {
                    String::new()
                };
                let slice = &dirs[start..end];
                if cfg.get_tree_stream_batch_size > 0 && !slice.is_empty() {
                    let chunks: Vec<&[Directory]> =
                        slice.chunks(cfg.get_tree_stream_batch_size).collect();
                    let last = chunks.len() - 1;
                    let frames = chunks
                        .into_iter()
                        .enumerate()
                        .map(|(i, chunk)| {
                            GetTreeResponse {
                                directories: chunk.to_vec(),
                                next_page_token: if i == last {
                                    next.clone()
                                } else {
                                    String::new()
                                },
                            }
                            .encode_to_vec()
                        })
                        .collect();
                    return Ok(frames);
                }
                return Ok(vec![GetTreeResponse {
                    directories: slice.to_vec(),
                    next_page_token: next,
                }
                .encode_to_vec()]);
            }
            Some(_) => return Err(GrpcStatus::new(12, "unknown CAS method")),
            None => {}
        }
        match path.strip_prefix(AC) {
            Some("GetActionResult") => {
                let r = GetActionResultRequest::decode(first).map_err(bad)?;
                let d = r.action_digest.clone().unwrap_or_default();
                let mut g = self.sh.inner.lock().unwrap();
                g.last_get_action_result = Some(r);
                return match g.ac.get(&d.hash) {
                    Some(ar) => Ok(vec![ar.encode_to_vec()]),
                    None => Err(GrpcStatus::new(5, "action result not found")),
                };
            }
            Some("UpdateActionResult") => {
                if !cfg.update_enabled || cfg.omit_update_capabilities {
                    return Err(GrpcStatus::new(7, "action cache updates disabled"));
                }
                let r = UpdateActionResultRequest::decode(first).map_err(bad)?;
                let d = r.action_digest.unwrap_or_default();
                let ar = r.action_result.unwrap_or_default();
                self.sh.inner.lock().unwrap().ac.insert(d.hash, ar.clone());
                return Ok(vec![ar.encode_to_vec()]);
            }
            Some(_) => return Err(GrpcStatus::new(12, "unknown AC method")),
            None => {}
        }
        match path.strip_prefix(BYTESTREAM) {
            Some("Read") => {
                let r = ReadRequest::decode(first).map_err(bad)?;
                let (_inst, hash, size, compressed) = parse_blob_resource(&r.resource_name, false)?;
                let mut g = self.sh.inner.lock().unwrap();
                let evicted = g
                    .evict_on_read
                    .iter()
                    .position(|h| *h == hash)
                    .map(|i| g.evict_on_read.remove(i))
                    .is_some();
                let blob = match g.cas.get(&hash) {
                    Some(b) if !evicted => b.clone(),
                    _ => return Err(GrpcStatus::new(5, "blob not found")),
                };
                if blob.len() as i64 != size {
                    return Err(GrpcStatus::new(5, "size mismatch"));
                }
                let wire_bytes = if compressed {
                    g.compressed_bytestream_reads += 1;
                    zel_util::zstd::compress(&blob)
                } else {
                    blob
                };
                drop(g);
                if !cfg.read_delay.is_zero() {
                    std::thread::sleep(cfg.read_delay);
                }
                let off = r.read_offset.max(0) as usize;
                if off > wire_bytes.len() {
                    return Err(GrpcStatus::new(11, "offset out of range"));
                }
                let mut data = &wire_bytes[off..];
                if r.read_limit > 0 && (r.read_limit as usize) < data.len() {
                    data = &data[..r.read_limit as usize];
                }
                let mut out = Vec::new();
                for ch in data.chunks(cfg.read_chunk.max(1)) {
                    out.push(ReadResponse { data: ch.to_vec() }.encode_to_vec());
                }
                if data.is_empty() {
                    out.push(ReadResponse::default().encode_to_vec());
                }
                return Ok(out);
            }
            Some("QueryWriteStatus") => {
                let r = QueryWriteStatusRequest::decode(first).map_err(bad)?;
                let g = self.sh.inner.lock().unwrap();
                if g.query_write_status_unimplemented {
                    return Err(GrpcStatus::new(12, "QueryWriteStatus unimplemented"));
                }
                return match g.partial_writes.get(&r.resource_name) {
                    Some(p) => Ok(vec![QueryWriteStatusResponse {
                        committed_size: p.len() as i64,
                        complete: false,
                    }
                    .encode_to_vec()]),
                    None => Err(GrpcStatus::new(5, "unknown write")),
                };
            }
            Some("Write") => {
                let mut data = Vec::new();
                let mut resource = String::new();
                let mut finished = false;
                let mut expected_off = 0i64;
                for m in msgs {
                    let w = WriteRequest::decode(m).map_err(bad)?;
                    if resource.is_empty() {
                        resource = w.resource_name.clone();
                        let g = self.sh.inner.lock().unwrap();
                        if let Some(p) = g.partial_writes.get(&resource) {
                            data = p.clone();
                            expected_off = p.len() as i64;
                        }
                    }
                    if w.write_offset != expected_off {
                        return Err(GrpcStatus::new(3, "unexpected write offset"));
                    }
                    expected_off += w.data.len() as i64;
                    data.extend(w.data);
                    finished = w.finish_write;
                }
                {
                    let mut g = self.sh.inner.lock().unwrap();
                    if let Some(n) = g.fail_next_write_after.take() {
                        let keep = n.min(data.len());
                        g.partial_writes.insert(resource, data[..keep].to_vec());
                        return Err(GrpcStatus::new(14, "injected mid-stream failure"));
                    }
                    g.partial_writes.remove(&resource);
                }
                let (_inst, hash, size, compressed) = parse_blob_resource(&resource, true)?;
                if !finished {
                    return Err(GrpcStatus::new(3, "missing finish_write"));
                }
                let raw_data = if compressed {
                    zel_util::zstd::decompress(&data)
                        .map_err(|e| GrpcStatus::new(3, format!("bad zstd upload: {e}")))?
                } else {
                    data
                };
                if raw_data.len() as i64 != size || !verify_blob_hash(&hash, &raw_data, 0) {
                    return Err(GrpcStatus::new(3, "digest mismatch"));
                }
                let mut g = self.sh.inner.lock().unwrap();
                g.cas.insert(hash, raw_data);
                g.cas_writes += 1;
                if compressed {
                    g.compressed_bytestream_writes += 1;
                }
                // REAPI servers return -1 for compressed uploads and full size for uncompressed.
                let committed = if compressed { -1 } else { size };
                return Ok(vec![WriteResponse {
                    committed_size: committed,
                }
                .encode_to_vec()]);
            }
            Some(_) => return Err(GrpcStatus::new(12, "unknown ByteStream method")),
            None => {}
        }
        match path.strip_prefix(EXEC) {
            Some("Execute") => {
                if !cfg.exec_enabled {
                    return Err(GrpcStatus::new(12, "execution disabled"));
                }
                let r = ExecuteRequest::decode(first).map_err(bad)?;
                self.execute(r, &cfg, st)
            }
            Some("WaitExecution") => {
                let r = WaitExecutionRequest::decode(first).map_err(bad)?;
                let g = self.sh.inner.lock().unwrap();
                match g.ops.get(&r.name) {
                    Some(ops) => Ok(vec![ops.last().unwrap().encode_to_vec()]),
                    None => Err(GrpcStatus::new(5, "unknown operation")),
                }
            }
            _ => Err(GrpcStatus::new(12, format!("unimplemented: {path}"))),
        }
    }

    fn execute(
        &self,
        r: ExecuteRequest,
        cfg: &FakeConfig,
        st: &Stream,
    ) -> Result<Vec<Vec<u8>>, GrpcStatus> {
        if cfg.clean_eof_without_op {
            return Ok(vec![]);
        }
        let action_digest = r.action_digest.clone().unwrap_or_default();
        let name = {
            let mut g = self.sh.inner.lock().unwrap();
            g.next_op += 1;
            format!("operations/{}", g.next_op)
        };
        let meta = |stage: i32| AnyMsg {
            type_url: EXECUTE_METADATA_TYPE.into(),
            value: ExecuteOperationMetadata {
                stage,
                action_digest: Some(action_digest.clone()),
                ..Default::default()
            }
            .encode_to_vec(),
        };
        let mut ops: Vec<Operation> = vec![Operation {
            name: name.clone(),
            metadata: Some(meta(execution_stage::QUEUED)),
            ..Default::default()
        }];
        let cached = if r.skip_cache_lookup {
            None
        } else {
            self.sh
                .inner
                .lock()
                .unwrap()
                .ac
                .get(&action_digest.hash)
                .cloned()
        };
        let done_resp = if cfg.omit_action_result {
            ExecuteResponse {
                status: Some(RpcStatus {
                    code: 0,
                    message: String::new(),
                    details: vec![],
                }),
                ..Default::default()
            }
        } else if let Some(ar) = cached {
            ExecuteResponse {
                result: Some(ar),
                cached_result: true,
                ..Default::default()
            }
        } else {
            ops.push(Operation {
                name: name.clone(),
                metadata: Some(meta(execution_stage::EXECUTING)),
                ..Default::default()
            });
            let mut resp = self.run_action(&action_digest);
            resp.message = cfg.execute_message.clone();
            resp
        };
        ops.push(Operation {
            name: name.clone(),
            metadata: Some(meta(execution_stage::COMPLETED)),
            done: true,
            response: Some(AnyMsg {
                type_url: EXECUTE_RESPONSE_TYPE.into(),
                value: done_resp.encode_to_vec(),
            }),
            ..Default::default()
        });
        self.sh.inner.lock().unwrap().ops.insert(name, ops.clone());
        if cfg.clean_eof_after_first_op {
            return Ok(vec![ops[0].encode_to_vec()]);
        }
        if cfg.drop_execute_stream_after_first_op {
            let _ = st.send_headers(
                &[
                    (":status".into(), "200".into()),
                    ("content-type".into(), "application/grpc".into()),
                ],
                false,
            );
            let _ = st.send_data(&frame_message(&ops[0].encode_to_vec()), false, None);
            return Err(GrpcStatus::new(14, "stream interrupted"));
        }
        Ok(ops
            .iter()
            .map(zel_proto::reapi::Message::encode_to_vec)
            .collect())
    }

    fn run_action(&self, action_digest: &Digest) -> ExecuteResponse {
        let missing = |what: &str, d: &Digest| ExecuteResponse {
            status: Some(RpcStatus {
                code: 9,
                message: format!("missing {what}"),
                details: vec![AnyMsg {
                    type_url: PRECONDITION_FAILURE_TYPE.into(),
                    value: PreconditionFailure {
                        violations: vec![PreconditionViolation {
                            r#type: "MISSING".into(),
                            subject: format!("blobs/{}/{}", d.hash, d.size_bytes),
                            description: what.into(),
                        }],
                    }
                    .encode_to_vec(),
                }],
            }),
            ..Default::default()
        };
        let (action, command) = {
            let g = self.sh.inner.lock().unwrap();
            let Some(ab) = g.cas.get(&action_digest.hash) else {
                return missing("action", action_digest);
            };
            let Ok(action) = Action::decode(ab) else {
                return ExecuteResponse {
                    status: Some(RpcStatus {
                        code: 3,
                        message: "bad action".into(),
                        details: vec![],
                    }),
                    ..Default::default()
                };
            };
            let cd = action.command_digest.clone().unwrap_or_default();
            let Some(cb) = g.cas.get(&cd.hash) else {
                return missing("command", &cd);
            };
            let Ok(command) = Command::decode(cb) else {
                return ExecuteResponse {
                    status: Some(RpcStatus {
                        code: 3,
                        message: "bad command".into(),
                        details: vec![],
                    }),
                    ..Default::default()
                };
            };
            let rd = action.input_root_digest.clone().unwrap_or_default();
            let mut stack = vec![rd];
            while let Some(d) = stack.pop() {
                let empty = Vec::new();
                let b = match g.cas.get(&d.hash) {
                    Some(b) => b,
                    None if d.size_bytes == 0 => &empty,
                    None => return missing("input directory", &d),
                };
                let Ok(dir) = Directory::decode(b) else {
                    return ExecuteResponse {
                        status: Some(RpcStatus {
                            code: 3,
                            message: "bad directory".into(),
                            details: vec![],
                        }),
                        ..Default::default()
                    };
                };
                for f in &dir.files {
                    let fd = f.digest.clone().unwrap_or_default();
                    if fd.size_bytes > 0 && !g.cas.contains_key(&fd.hash) {
                        return missing("input file", &fd);
                    }
                }
                for sub in &dir.directories {
                    stack.push(sub.digest.clone().unwrap_or_default());
                }
            }
            (action, command)
        };
        let exec = self.sh.executor.lock().unwrap().clone();
        let Some(exec) = exec else {
            return ExecuteResponse {
                status: Some(RpcStatus {
                    code: 12,
                    message: "no executor".into(),
                    details: vec![],
                }),
                ..Default::default()
            };
        };
        self.sh.inner.lock().unwrap().executions += 1;
        let ctx = ExecContext {
            server: self,
            action: &action,
            command: &command,
            action_digest,
        };
        match exec(&ctx) {
            Ok(ar) => {
                if !action.do_not_cache && ar.exit_code == 0 {
                    self.sh
                        .inner
                        .lock()
                        .unwrap()
                        .ac
                        .insert(action_digest.hash.clone(), ar.clone());
                }
                ExecuteResponse {
                    result: Some(ar),
                    ..Default::default()
                }
            }
            Err(e) => ExecuteResponse {
                status: Some(RpcStatus {
                    code: e.code,
                    message: e.message,
                    details: e.details,
                }),
                ..Default::default()
            },
        }
    }
}

/// Parses `[instance/]uploads/{uuid}/(blobs|compressed-blobs/{comp})/[{fn}/]{hash}/{size}` or
/// `[instance/](blobs|compressed-blobs/{comp})/[{fn}/]{hash}/{size}`.
fn parse_blob_resource(res: &str, write: bool) -> Result<(String, String, i64, bool), GrpcStatus> {
    let parts: Vec<&str> = res.split('/').collect();
    if write {
        let pos = parts
            .iter()
            .position(|p| *p == "uploads")
            .ok_or_else(|| GrpcStatus::new(3, format!("bad resource name {res}")))?;
        let inst = parts[..pos].join("/");
        let rest = &parts[pos + 1..];
        if rest.len() < 4 {
            return Err(GrpcStatus::new(3, "bad upload resource"));
        }
        let (compressed, after_kind) = if rest[1] == "blobs" {
            (false, &rest[2..])
        } else if rest[1] == "compressed-blobs" {
            if rest.len() < 5 || rest[2] != "zstd" {
                return Err(GrpcStatus::new(3, "unsupported upload compressor"));
            }
            (true, &rest[3..])
        } else {
            return Err(GrpcStatus::new(3, "bad upload resource kind"));
        };
        let (hash, size_str) = extract_hash_and_size(after_kind)?;
        let size: i64 = size_str
            .parse()
            .map_err(|_| GrpcStatus::new(3, "bad size"))?;
        Ok((inst, hash, size, compressed))
    } else {
        let pos = parts
            .iter()
            .position(|p| *p == "blobs" || *p == "compressed-blobs")
            .ok_or_else(|| GrpcStatus::new(3, format!("bad resource name {res}")))?;
        let inst = parts[..pos].join("/");
        let (compressed, after_kind) = if parts[pos] == "blobs" {
            (false, &parts[pos + 1..])
        } else {
            if parts.len() < pos + 4 || parts[pos + 1] != "zstd" {
                return Err(GrpcStatus::new(3, "unsupported read compressor"));
            }
            (true, &parts[pos + 2..])
        };
        let (hash, size_str) = extract_hash_and_size(after_kind)?;
        let size: i64 = size_str
            .parse()
            .map_err(|_| GrpcStatus::new(3, "bad size"))?;
        Ok((inst, hash, size, compressed))
    }
}

fn extract_hash_and_size<'a>(seg: &'a [&'a str]) -> Result<(String, &'a str), GrpcStatus> {
    if seg.len() < 2 {
        return Err(GrpcStatus::new(3, "bad blob resource"));
    }
    // Optional non-old-style digest function prefix (`blake3/{hash}/{size}`).
    if seg.len() >= 3 && seg[0] == "blake3" {
        Ok((seg[1].to_string(), seg[2]))
    } else {
        Ok((seg[0].to_string(), seg[1]))
    }
}

/// Writes a complete gRPC response (headers + messages + trailers) onto `st`.
fn respond(st: &Stream, res: Result<Vec<Vec<u8>>, GrpcStatus>) -> io::Result<()> {
    match res {
        Ok(msgs) => {
            st.send_headers(
                &[
                    (":status".into(), "200".into()),
                    ("content-type".into(), "application/grpc".into()),
                ],
                false,
            )?;
            for m in msgs {
                st.send_data(&frame_message(&m), false, None)?;
            }
            st.send_headers(&[("grpc-status".into(), "0".into())], true)
        }
        Err(e) => {
            let mut hdrs: Vec<Header> = vec![
                (":status".into(), "200".into()),
                ("content-type".into(), "application/grpc".into()),
                ("grpc-status".into(), e.code.to_string()),
                ("grpc-message".into(), percent_encode(&e.message)),
            ];
            if !e.details.is_empty() {
                let rpc_st = RpcStatus {
                    code: e.code,
                    message: e.message.clone(),
                    details: e.details,
                };
                hdrs.push((
                    "grpc-status-details-bin".into(),
                    base64_encode(&rpc_st.encode_to_vec()),
                ));
            }
            st.send_headers(&hdrs, true)
        }
    }
}

struct FakeConnector(FakeReapiServer);

impl Connector for FakeConnector {
    fn connect(&self) -> io::Result<Transport> {
        Ok(self.0.connect_memory())
    }
    fn authority(&self) -> String {
        "fake-reapi.local".into()
    }
}
