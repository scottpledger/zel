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

//! Remote Execution API v2 client over [`crate::grpc`]: Capabilities (`ClientApiVersion`,
//! `RemoteServerCapabilities`), ContentAddressableStorage (`FindMissingBlobs`,
//! `BatchUpdateBlobs`, `BatchReadBlobs`, `GetTree`), ByteStream (`Read`/`Write`, `Chunker`, zstd
//! `compressed-blobs`), ActionCache (`Get`/`Update`), and Execution (`Execute`/`WaitExecution`).

use crate::digest::DigestFn;
use crate::grpc::{CallOptions, Channel, GrpcStatus, RetryPolicy};
use crate::merkle::BlobSource;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use zel_proto::reapi::*;

const CAS: &str = "/build.bazel.remote.execution.v2.ContentAddressableStorage/";
const AC: &str = "/build.bazel.remote.execution.v2.ActionCache/";
const EXEC: &str = "/build.bazel.remote.execution.v2.Execution/";
const CAPS: &str = "/build.bazel.remote.execution.v2.Capabilities/GetCapabilities";
const BS: &str = "/google.bytestream.ByteStream/";
pub const REQUEST_METADATA_HEADER: &str = "build.bazel.remote.execution.v2.requestmetadata-bin";

/// ByteStream chunk size for uploads (64 KiB).
pub const WRITE_CHUNK: usize = 64 * 1024;
/// Default maximum total size of a batch when the server does not advertise one (Bazel: 4 MiB
/// minus protocol overhead).
const DEFAULT_MAX_BATCH: i64 = 4 * 1024 * 1024 - 1024;
const FIND_MISSING_CHUNK: usize = 1000;
/// gRPC default max message size; `FindMissingBlobs` requests are split to fit (Bazel's
/// `maxOutboundMessageSize`).
const MAX_OUTBOUND_MESSAGE_SIZE: usize = 4 * 1024 * 1024;

/// ZSTD enum value in `build.bazel.remote.execution.v2.Compressor.Value`.
pub const COMPRESSOR_ZSTD: i32 = 1;

#[derive(Debug)]
pub enum RemoteError {
    Grpc(GrpcStatus),
    /// Remote execution finished with a non-OK `ExecuteResponse.status` (excluding action timeout).
    Exec(RpcStatus),
    /// `ExecuteResponse.status` had `DEADLINE_EXCEEDED` (action timed out on worker; never retried).
    ActionTimeout(RpcStatus),
    /// Capabilities check or query failed (`RemoteExecutionCapabilitiesException`).
    Capabilities(String),
    Io(io::Error),
    NotFound,
    Other(String),
    /// `BulkTransferException`: several concurrent transfers failed. Never holds fewer than two
    /// errors (a single failure is returned as itself).
    BulkTransfer(Vec<RemoteError>),
}

impl RemoteError {
    /// Aggregates the failures of concurrent transfers like `BulkTransferException`: none is
    /// success, a single failure is returned unchanged, several are combined.
    pub fn aggregate(mut errors: Vec<RemoteError>) -> Option<RemoteError> {
        match errors.len() {
            0 => None,
            1 => errors.pop(),
            _ => Some(Self::BulkTransfer(errors)),
        }
    }

    pub fn is_credential_helper_error(&self) -> bool {
        match self {
            Self::Grpc(g) => g.credential_helper_error,
            Self::BulkTransfer(es) => es.iter().any(Self::is_credential_helper_error),
            _ => false,
        }
    }

    /// The call was aborted because its caller was cancelled.
    pub fn is_cancelled_by_caller(&self) -> bool {
        match self {
            Self::Grpc(g) => g.cancelled_by_caller,
            Self::BulkTransfer(es) => es.iter().any(Self::is_cancelled_by_caller),
            _ => false,
        }
    }

    pub fn is_capabilities_error(&self) -> bool {
        matches!(self, Self::Capabilities(_))
    }

    pub fn is_action_timeout(&self) -> bool {
        matches!(self, Self::ActionTimeout(_))
    }

    pub fn is_cache_not_found(&self) -> bool {
        match self {
            Self::NotFound => true,
            Self::Grpc(g) => g.code == code::NOT_FOUND,
            // A missing blob among several concurrent failures still means the cache lost
            // outputs, so the action must be re-executed.
            Self::BulkTransfer(es) => es.iter().any(Self::is_cache_not_found),
            _ => false,
        }
    }
}

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Grpc(s) => write!(f, "{s}"),
            Self::Exec(s) => write!(
                f,
                "{}",
                crate::status_details::format_execution_status(s).trim_end()
            ),
            Self::ActionTimeout(s) => {
                if s.message.is_empty() {
                    write!(f, "Action timed out")
                } else {
                    write!(f, "Action timed out: {}", s.message)
                }
            }
            Self::Capabilities(m) => write!(f, "{m}"),
            Self::Io(e) => write!(f, "{e}"),
            Self::NotFound => write!(f, "not found in remote cache"),
            Self::Other(s) => write!(f, "{s}"),
            Self::BulkTransfer(es) => {
                write!(f, "Multiple errors during bulk transfer:")?;
                // Unique messages in sorted order, so the text is stable across runs.
                let msgs: std::collections::BTreeSet<String> =
                    es.iter().map(ToString::to_string).collect();
                for m in msgs {
                    write!(f, "\n{m}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for RemoteError {}

impl From<GrpcStatus> for RemoteError {
    fn from(s: GrpcStatus) -> Self {
        if s.code == code::NOT_FOUND {
            Self::NotFound
        } else {
            Self::Grpc(s)
        }
    }
}
impl From<io::Error> for RemoteError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<zel_proto::DecodeError> for RemoteError {
    fn from(e: zel_proto::DecodeError) -> Self {
        Self::Other(format!("malformed response: {e}"))
    }
}

pub type Result<T> = std::result::Result<T, RemoteError>;

// ---------------------------------------------------------------------------
// Chunker (mirrors Bazel's `com.google.devtools.build.lib.remote.Chunker`)
// ---------------------------------------------------------------------------

enum ChunkerState {
    Unopened,
    Memory { buf: Vec<u8>, pos: usize },
    FileStream { file: File, remaining: u64 },
    Exhausted,
}

/// Lazily-opened chunk iterator over in-memory bytes or a file on disk, optionally zstd-compressed.
pub struct Chunker {
    source: BlobSource,
    chunk_size: usize,
    compressed: bool,
    offset: i64,
    state: ChunkerState,
}

impl Chunker {
    pub fn new(source: BlobSource, chunk_size: usize, compressed: bool) -> Self {
        Self {
            source,
            chunk_size: chunk_size.max(1),
            compressed,
            offset: 0,
            state: ChunkerState::Unopened,
        }
    }

    pub fn is_compressed(&self) -> bool {
        self.compressed
    }

    pub fn offset(&self) -> i64 {
        self.offset
    }

    pub fn reset(&mut self) {
        self.offset = 0;
        self.state = ChunkerState::Unopened;
    }

    fn ensure_open(&mut self) -> io::Result<()> {
        if !matches!(self.state, ChunkerState::Unopened) {
            return Ok(());
        }
        if self.compressed {
            let raw = self.source.read()?;
            let z = zel_util::zstd::compress(&raw);
            self.state = if z.is_empty() {
                ChunkerState::Exhausted
            } else {
                ChunkerState::Memory { buf: z, pos: 0 }
            };
            return Ok(());
        }
        match &self.source {
            BlobSource::Bytes(b) => {
                self.state = if b.is_empty() {
                    ChunkerState::Exhausted
                } else {
                    ChunkerState::Memory {
                        buf: b.clone(),
                        pos: 0,
                    }
                };
            }
            BlobSource::File(p) => {
                let f = File::open(p)?;
                let len = f.metadata()?.len();
                self.state = if len == 0 {
                    ChunkerState::Exhausted
                } else {
                    ChunkerState::FileStream {
                        file: f,
                        remaining: len,
                    }
                };
            }
        }
        Ok(())
    }

    pub fn seek(&mut self, to_offset: i64) -> io::Result<()> {
        if to_offset < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek"));
        }
        if to_offset < self.offset || matches!(self.state, ChunkerState::Exhausted) {
            self.reset();
        }
        self.ensure_open()?;
        let mut to_skip = (to_offset - self.offset) as usize;
        while to_skip > 0 {
            match &mut self.state {
                ChunkerState::Memory { buf, pos } => {
                    let avail = buf.len().saturating_sub(*pos);
                    if to_skip > avail {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "seek past end of chunker",
                        ));
                    }
                    *pos += to_skip;
                    self.offset += to_skip as i64;
                    if *pos >= buf.len() {
                        self.state = ChunkerState::Exhausted;
                    }
                    break;
                }
                ChunkerState::FileStream { file, remaining } => {
                    let mut scratch = vec![0u8; to_skip.min(64 * 1024)];
                    let n = file.read(&mut scratch)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "seek past EOF",
                        ));
                    }
                    to_skip -= n;
                    *remaining = remaining.saturating_sub(n as u64);
                    self.offset += n as i64;
                    if *remaining == 0 {
                        self.state = ChunkerState::Exhausted;
                    }
                }
                ChunkerState::Exhausted => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "seek past exhausted chunker",
                    ));
                }
                ChunkerState::Unopened => unreachable!(),
            }
        }
        Ok(())
    }

    /// Returns `Ok(Some((chunk_offset, data, is_last)))`, or `Ok(None)` once finished.
    pub fn next_chunk(&mut self) -> io::Result<Option<(i64, Vec<u8>, bool)>> {
        if matches!(self.state, ChunkerState::Exhausted) {
            return Ok(None);
        }
        let was_unopened = matches!(self.state, ChunkerState::Unopened);
        self.ensure_open()?;
        if matches!(self.state, ChunkerState::Exhausted) {
            if was_unopened && self.offset == 0 {
                return Ok(Some((0, Vec::new(), true)));
            }
            return Ok(None);
        }

        let start_offset = self.offset;
        match &mut self.state {
            ChunkerState::Memory { buf, pos } => {
                let end = (*pos + self.chunk_size).min(buf.len());
                let slice = buf[*pos..end].to_vec();
                *pos = end;
                self.offset += slice.len() as i64;
                let last = *pos >= buf.len();
                if last {
                    self.state = ChunkerState::Exhausted;
                }
                Ok(Some((start_offset, slice, last)))
            }
            ChunkerState::FileStream { file, remaining } => {
                let want = self.chunk_size.min(*remaining as usize);
                let mut out = vec![0u8; want];
                let mut read_total = 0usize;
                while read_total < want {
                    let n = file.read(&mut out[read_total..])?;
                    if n == 0 {
                        break;
                    }
                    read_total += n;
                }
                out.truncate(read_total);
                *remaining = remaining.saturating_sub(read_total as u64);
                self.offset += read_total as i64;
                let last = *remaining == 0 || read_total == 0;
                if last {
                    // Close underlying file handle immediately upon exhaustion.
                    self.state = ChunkerState::Exhausted;
                }
                Ok(Some((start_offset, out, last)))
            }
            ChunkerState::Exhausted | ChunkerState::Unopened => unreachable!(),
        }
    }
}

// ---------------------------------------------------------------------------
// ClientApiVersion (`[2.0.0, 2.11.0]`, UTF-16 prerelease ordering)
// ---------------------------------------------------------------------------

pub const CLIENT_LOW_API: SemVer = SemVer {
    major: 2,
    minor: 0,
    patch: 0,
    prerelease: String::new(),
};
pub const CLIENT_HIGH_API: SemVer = SemVer {
    major: 2,
    minor: 11,
    patch: 0,
    prerelease: String::new(),
};

/// Compares two `SemVer` instances matching Bazel's `ApiVersion.compareTo`:
/// - any non-empty `prerelease` sorts older than every release (`prerelease.is_empty()`);
/// - two non-empty `prerelease` values compare by UTF-16 code units (ignoring major/minor/patch);
/// - two releases compare by `(major, minor, patch)`.
pub fn compare_semver(a: &SemVer, b: &SemVer) -> Ordering {
    match (a.prerelease.is_empty(), b.prerelease.is_empty()) {
        (false, true) => Ordering::Less,
        (true, false) => Ordering::Greater,
        (false, false) => a.prerelease.encode_utf16().cmp(b.prerelease.encode_utf16()),
        (true, true) => (a.major, a.minor, a.patch).cmp(&(b.major, b.minor, b.patch)),
    }
}

pub fn format_semver(v: &SemVer) -> String {
    if !v.prerelease.is_empty() {
        v.prerelease.clone()
    } else if v.patch != 0 {
        format!("{}.{}.{}", v.major, v.minor, v.patch)
    } else {
        format!("{}.{}", v.major, v.minor)
    }
}

fn max_semver<'a>(a: &'a SemVer, b: &'a SemVer) -> &'a SemVer {
    if compare_semver(a, b) >= Ordering::Equal {
        a
    } else {
        b
    }
}

fn min_semver<'a>(a: &'a SemVer, b: &'a SemVer) -> &'a SemVer {
    if compare_semver(a, b) <= Ordering::Equal {
        a
    } else {
        b
    }
}

/// Checks `ServerCapabilities` API range against Bazel's `[2.0.0, 2.11.0]` window.
/// Returns `Ok((negotiated_high, optional_deprecation_warning))` or `Err(unsupported_msg)`.
pub fn check_api_version(
    caps: &ServerCapabilities,
) -> std::result::Result<(SemVer, Option<String>), String> {
    let default_zero = SemVer::default();
    let client_low = CLIENT_LOW_API;
    let client_high = CLIENT_HIGH_API;
    let st_low = caps.low_api_version.as_ref().unwrap_or(&default_zero);
    let st_high = caps.high_api_version.as_ref().unwrap_or(&default_zero);

    let overlap_low = max_semver(&client_low, st_low);
    let overlap_high = min_semver(&client_high, st_high);
    if compare_semver(overlap_low, overlap_high) <= Ordering::Equal {
        return Ok((overlap_high.clone(), None));
    }

    if let Some(dep) = &caps.deprecated_api_version {
        let dep_low = max_semver(&client_low, dep);
        let dep_high = min_semver(&client_high, st_high);
        if compare_semver(dep_low, dep_high) <= Ordering::Equal {
            let warn = format!(
                "The highest API version Bazel support {} is deprecated by the server. Please upgrade to server's recommended version: {} to {}.",
                format_semver(dep_high),
                format_semver(st_low),
                format_semver(st_high),
            );
            return Ok((dep_high.clone(), Some(warn)));
        }
    }

    Err(format!(
        "The client supported API versions, {} to {}, is not supported by the server, {} to {}. Please switch to a different server or upgrade Bazel.",
        format_semver(&client_low),
        format_semver(&client_high),
        format_semver(st_low),
        format_semver(st_high),
    ))
}

/// Splits `digests` into consecutive slices whose encoded `blob_digests` fit in `max_bytes`.
fn split_by_encoded_size(digests: &[Digest], max_bytes: usize) -> Vec<&[Digest]> {
    let mut out = Vec::new();
    let (mut start, mut bytes) = (0usize, 0usize);
    for (i, d) in digests.iter().enumerate() {
        // tag + length varint (<= 5) + the encoded digest.
        let n = d.encode_to_vec().len() + 6;
        if i > start && bytes + n > max_bytes {
            out.push(&digests[start..i]);
            start = i;
            bytes = 0;
        }
        bytes += n;
    }
    if start < digests.len() {
        out.push(&digests[start..]);
    }
    out
}

/// Client configuration.
#[derive(Debug, Clone)]
pub struct ReapiConfig {
    pub instance_name: String,
    pub digest_fn: DigestFn,
    /// `--remote_timeout` (applied to every non-execution call).
    pub timeout: Duration,
    /// `--remote_grpc_download_idle_timeout`: max gap between `ByteStream.Read` responses
    /// (zero disables).
    pub download_idle_timeout: Duration,
    /// `--remote_grpc_service_config` replaces the `--remote_timeout` deadline with the
    /// channel's per-method timeouts.
    pub service_config_timeouts: bool,
    pub retry: RetryPolicy,
    pub tool_invocation_id: String,
    pub correlated_invocations_id: String,
    pub cache_compression: bool,
    pub cache_chunking: bool,
    pub cache_chunking_function: crate::chunking::ChunkingFunction,
    pub compression_threshold: usize,
    pub verify_downloads: bool,
    pub execution_priority: i32,
    pub result_cache_priority: i32,
    /// `--remote_max_connections` (`0` = unlimited).
    pub max_connections: usize,
    /// `--remote_max_concurrency_per_connection` (`0` = unlimited).
    pub max_concurrency_per_connection: usize,
}

/// Upper bound on worker threads used for concurrent blob transfers. Bazel multiplexes up to
/// `--remote_max_connections * --remote_max_concurrency_per_connection` requests over async
/// channels; Zel uses one thread per in-flight transfer, so the product is capped.
pub const MAX_TRANSFER_THREADS: usize = 256;

/// Number of concurrent blob transfers allowed by `--remote_max_connections` and
/// `--remote_max_concurrency_per_connection` (`0` = unlimited for either), capped at
/// [`MAX_TRANSFER_THREADS`].
pub fn transfer_parallelism(
    max_connections: usize,
    max_concurrency_per_connection: usize,
) -> usize {
    let conns = if max_connections == 0 {
        usize::MAX
    } else {
        max_connections
    };
    let per = if max_concurrency_per_connection == 0 {
        usize::MAX
    } else {
        max_concurrency_per_connection
    };
    conns.saturating_mul(per).clamp(1, MAX_TRANSFER_THREADS)
}

/// A process-wide budget of helper threads shared by every concurrent batch, so many actions
/// transferring at once cannot multiply thread counts. Acquisition never blocks: a batch whose
/// request cannot be met simply runs with fewer helpers, since the calling thread always works.
pub(crate) struct WorkerBudget(std::sync::atomic::AtomicUsize);

impl WorkerBudget {
    pub(crate) const fn new(n: usize) -> Self {
        Self(std::sync::atomic::AtomicUsize::new(n))
    }

    /// Takes up to `want` helper slots and returns how many were granted.
    pub(crate) fn acquire_up_to(&self, want: usize) -> usize {
        use std::sync::atomic::Ordering::SeqCst;
        let mut cur = self.0.load(SeqCst);
        loop {
            let take = cur.min(want);
            if take == 0 {
                return 0;
            }
            match self.0.compare_exchange(cur, cur - take, SeqCst, SeqCst) {
                Ok(_) => return take,
                Err(c) => cur = c,
            }
        }
    }

    /// Like [`Self::acquire_up_to`], but the slots return to the budget when the grant drops,
    /// including during a panic unwind.
    pub(crate) fn grant_up_to(&self, want: usize) -> WorkerGrant<'_> {
        WorkerGrant {
            budget: self,
            helpers: self.acquire_up_to(want),
        }
    }
}

pub(crate) struct WorkerGrant<'a> {
    budget: &'a WorkerBudget,
    pub(crate) helpers: usize,
}

impl Drop for WorkerGrant<'_> {
    fn drop(&mut self) {
        self.budget
            .0
            .fetch_add(self.helpers, std::sync::atomic::Ordering::SeqCst);
    }
}

static TRANSFER_BUDGET: WorkerBudget = WorkerBudget::new(MAX_TRANSFER_THREADS);

/// Runs `f` on every item with at most `limit` transfers in flight (the calling thread counts as
/// one; helpers come from a process-wide budget) and returns the results in item order. Every
/// item is attempted; failures are aggregated like `BulkTransferException`.
pub fn run_transfers<T: Sync, R: Send>(
    items: &[T],
    limit: usize,
    f: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let grant = TRANSFER_BUDGET.grant_up_to(if items.len() <= 1 || limit <= 1 {
        0
    } else {
        limit.min(items.len()) - 1
    });
    let helpers = grant.helpers;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Result<R>>>> =
        Mutex::new((0..items.len()).map(|_| None).collect());
    let work = || loop {
        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if i >= items.len() {
            break;
        }
        let r = f(&items[i]);
        results.lock().unwrap()[i] = Some(r);
    };
    std::thread::scope(|s| {
        for _ in 0..helpers {
            // A failed spawn only costs parallelism: the remaining threads drain the queue.
            let _ = std::thread::Builder::new().spawn_scoped(s, work);
        }
        work();
    });
    drop(grant);
    let mut out = Vec::with_capacity(items.len());
    let mut errors = Vec::new();
    for r in results.into_inner().unwrap() {
        match r.expect("every item is processed") {
            Ok(v) => out.push(v),
            Err(e) => errors.push(e),
        }
    }
    match RemoteError::aggregate(errors) {
        Some(e) => Err(e),
        None => Ok(out),
    }
}

impl Default for ReapiConfig {
    fn default() -> Self {
        Self {
            instance_name: String::new(),
            digest_fn: DigestFn::Sha256,
            timeout: Duration::from_secs(60),
            download_idle_timeout: Duration::from_secs(60),
            service_config_timeouts: false,
            retry: RetryPolicy::default(),
            tool_invocation_id: String::new(),
            correlated_invocations_id: String::new(),
            cache_compression: false,
            cache_chunking: false,
            cache_chunking_function: crate::chunking::ChunkingFunction::Auto,
            compression_threshold: 100,
            verify_downloads: true,
            execution_priority: 0,
            result_cache_priority: 0,
            max_connections: 100,
            max_concurrency_per_connection: 100,
        }
    }
}

/// Metadata attached to calls about the action they belong to.
#[derive(Debug, Clone, Default)]
pub struct ActionMeta {
    pub action_id: String,
    pub mnemonic: String,
    pub target_id: String,
    /// Cancels the in-flight RPCs made for this action (the losing branch of a dynamic race).
    pub cancel: Option<zel_sandbox::process_wrapper::CancelFlag>,
}

#[derive(Default)]
struct UploadTracker {
    present: HashSet<Digest>,
    inflight: HashSet<Digest>,
}

pub struct ReapiClient {
    pub cache: Arc<Channel>,
    pub executor: Option<Arc<Channel>>,
    pub cfg: ReapiConfig,
    cache_caps: Mutex<Option<Arc<ServerCapabilities>>>,
    exec_caps: Mutex<Option<Arc<ServerCapabilities>>>,
    warnings: Mutex<Vec<String>>,
    uploads: Mutex<UploadTracker>,
    upload_cv: Condvar,
    chunk_upload_disabled: std::sync::atomic::AtomicBool,
    chunk_download_disabled: std::sync::atomic::AtomicBool,
    query_write_status_disabled: std::sync::atomic::AtomicBool,
}

pub fn base64_encode(data: &[u8]) -> String {
    zel_util::base64_encode(data)
}

impl ReapiClient {
    pub fn new(cache: Arc<Channel>, executor: Option<Arc<Channel>>, cfg: ReapiConfig) -> Self {
        Self {
            cache,
            executor,
            cfg,
            cache_caps: Mutex::new(None),
            exec_caps: Mutex::new(None),
            warnings: Mutex::new(Vec::new()),
            uploads: Mutex::new(UploadTracker::default()),
            upload_cv: Condvar::new(),
            chunk_upload_disabled: std::sync::atomic::AtomicBool::new(false),
            chunk_download_disabled: std::sync::atomic::AtomicBool::new(false),
            query_write_status_disabled: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn take_warnings(&self) -> Vec<String> {
        std::mem::take(&mut *self.warnings.lock().unwrap())
    }

    pub fn opts(&self, meta: &ActionMeta, with_timeout: bool) -> CallOptions {
        let rm = RequestMetadata {
            tool_details: Some(ToolDetails {
                tool_name: "bazel".into(),
                tool_version: zel_util::BAZEL_COMPAT_VERSION.into(),
            }),
            action_id: meta.action_id.clone(),
            tool_invocation_id: self.cfg.tool_invocation_id.clone(),
            correlated_invocations_id: self.cfg.correlated_invocations_id.clone(),
            action_mnemonic: meta.mnemonic.clone(),
            target_id: meta.target_id.clone(),
            configuration_id: String::new(),
        };
        CallOptions {
            timeout: if with_timeout && !self.cfg.service_config_timeouts {
                Some(self.cfg.timeout)
            } else {
                None
            },
            idle_timeout: None,
            metadata: vec![(
                REQUEST_METADATA_HEADER.into(),
                base64_encode(&rm.encode_to_vec()),
            )],
            cancel: meta.cancel.clone(),
        }
    }

    fn unary<M: Message, R: Message>(
        &self,
        ch: &Channel,
        method: &str,
        req: &M,
        meta: &ActionMeta,
    ) -> Result<R> {
        let bytes = req.encode_to_vec();
        let opts = self.opts(meta, true);
        let resp = self.cfg.retry.run(|| ch.unary(method, &bytes, &opts))?;
        Ok(R::decode(&resp)?)
    }

    /// A unary call on a channel other than the cache's (for example the Remote Asset endpoint),
    /// with this client's retry policy and request metadata plus `extra_metadata`.
    pub fn call_unary<M: Message, R: Message>(
        &self,
        ch: &Channel,
        method: &str,
        req: &M,
        meta: &ActionMeta,
        extra_metadata: &[(String, String)],
    ) -> Result<R> {
        let bytes = req.encode_to_vec();
        let mut opts = self.opts(meta, true);
        opts.metadata.extend(extra_metadata.iter().cloned());
        let resp = self.cfg.retry.run(|| ch.unary(method, &bytes, &opts))?;
        Ok(R::decode(&resp)?)
    }

    /// The channel of the cache endpoint.
    pub fn cache_channel(&self) -> &Arc<Channel> {
        &self.cache
    }

    fn exec_channel(&self) -> Result<&Arc<Channel>> {
        self.executor
            .as_ref()
            .ok_or_else(|| RemoteError::Other("no --remote_executor configured".into()))
    }

    pub fn close(&self) {
        self.cache.close();
        if let Some(e) = &self.executor {
            e.close();
        }
    }

    // ------------------------------------------------------------------ capabilities

    fn fetch_caps(&self, ch: &Channel) -> Result<ServerCapabilities> {
        let req = GetCapabilitiesRequest {
            instance_name: self.cfg.instance_name.clone(),
        };
        let meta = ActionMeta {
            action_id: "capabilities".into(),
            ..Default::default()
        };
        self.unary(ch, CAPS, &req, &meta).map_err(|e| match e {
            RemoteError::Grpc(g) if g.credential_helper_error => RemoteError::Grpc(g),
            other => RemoteError::Capabilities(other.to_string()),
        })
    }

    /// Queries and caches capabilities for the cache channel.
    pub fn cache_capabilities(&self) -> Result<Arc<ServerCapabilities>> {
        if let Some(c) = self.cache_caps.lock().unwrap().clone() {
            return Ok(c);
        }
        let caps = Arc::new(self.fetch_caps(&self.cache)?);
        if let Some(ex) = &self.executor {
            if Arc::ptr_eq(&self.cache, ex) {
                *self.exec_caps.lock().unwrap() = Some(Arc::clone(&caps));
            }
        }
        *self.cache_caps.lock().unwrap() = Some(Arc::clone(&caps));
        Ok(caps)
    }

    /// Queries and caches capabilities for the executor channel (or cache channel when unset).
    pub fn capabilities(&self) -> Result<Arc<ServerCapabilities>> {
        if let Some(ex) = &self.executor {
            if Arc::ptr_eq(&self.cache, ex) {
                return self.cache_capabilities();
            }
            if let Some(c) = self.exec_caps.lock().unwrap().clone() {
                return Ok(c);
            }
            let caps = Arc::new(self.fetch_caps(ex)?);
            *self.exec_caps.lock().unwrap() = Some(Arc::clone(&caps));
            Ok(caps)
        } else {
            self.cache_capabilities()
        }
    }

    fn check_cache_caps(&self, caps: &ServerCapabilities, want_upload: bool) -> Result<()> {
        let (_ver, warn) = check_api_version(caps).map_err(RemoteError::Capabilities)?;
        if let Some(w) = warn {
            self.warnings.lock().unwrap().push(w);
        }
        let want = self.cfg.digest_fn.enum_value();
        let cc = caps.cache_capabilities.clone().unwrap_or_default();
        if !cc.digest_functions.contains(&want) {
            return Err(RemoteError::Capabilities(format!(
                "Remote cache does not support the digest function {:?} (supports {:?})",
                self.cfg.digest_fn, cc.digest_functions
            )));
        }
        if self.cfg.cache_compression && !cc.supported_compressors.contains(&COMPRESSOR_ZSTD) {
            return Err(RemoteError::Capabilities(
                "Remote cache does not support ZSTD compression (--remote_cache_compression)"
                    .into(),
            ));
        }
        if cc.action_cache_update_capabilities.is_none() && want_upload {
            self.warnings.lock().unwrap().push(
                "Remote Action Cache is set to read-only (action_cache_update_capabilities omitted by server); local results will not be uploaded."
                    .into(),
            );
        }
        if self.cfg.result_cache_priority != 0 {
            if let Some(pr) = &cc.cache_priority_capabilities {
                if !pr.priorities.is_empty()
                    && !pr.priorities.iter().any(|r| {
                        self.cfg.result_cache_priority >= r.min_priority
                            && self.cfg.result_cache_priority <= r.max_priority
                    })
                {
                    return Err(RemoteError::Capabilities(format!(
                        "--remote_result_cache_priority={} is outside server's supported range",
                        self.cfg.result_cache_priority
                    )));
                }
            }
        }
        Ok(())
    }

    fn check_exec_caps(&self, caps: &ServerCapabilities) -> Result<()> {
        let (_ver, warn) = check_api_version(caps).map_err(RemoteError::Capabilities)?;
        if let Some(w) = warn {
            self.warnings.lock().unwrap().push(w);
        }
        let ec = caps.execution_capabilities.clone().unwrap_or_default();
        if !ec.exec_enabled {
            return Err(RemoteError::Capabilities(
                "Remote execution is not enabled on the server".into(),
            ));
        }
        let want = self.cfg.digest_fn.enum_value();
        let fns: Vec<i32> = if ec.digest_functions.is_empty() {
            if ec.digest_function == 0 {
                Vec::new()
            } else {
                vec![ec.digest_function]
            }
        } else {
            ec.digest_functions
        };
        if !fns.contains(&want) {
            return Err(RemoteError::Capabilities(format!(
                "Remote executor does not support the digest function {:?}",
                self.cfg.digest_fn
            )));
        }
        if self.cfg.execution_priority != 0 {
            if let Some(pr) = &ec.execution_priority_capabilities {
                if !pr.priorities.is_empty()
                    && !pr.priorities.iter().any(|r| {
                        self.cfg.execution_priority >= r.min_priority
                            && self.cfg.execution_priority <= r.max_priority
                    })
                {
                    return Err(RemoteError::Capabilities(format!(
                        "--remote_execution_priority={} is outside server's supported range",
                        self.cfg.execution_priority
                    )));
                }
            }
        }
        Ok(())
    }

    /// `RemoteServerCapabilities.checkClientServerCompatibility`:
    /// checks the cache endpoint with cache rules, and when `need_exec` is true also checks the
    /// executor endpoint (sharing a single `GetCapabilities` RPC when both endpoints share a
    /// channel, or checking each independently when separate).
    pub fn check_compatibility(&self, need_exec: bool) -> Result<()> {
        self.check_compatibility_ext(need_exec, true)
    }

    pub fn check_compatibility_ext(&self, need_exec: bool, want_upload: bool) -> Result<()> {
        let c_caps = self.cache_capabilities()?;
        if need_exec {
            if let Some(ex) = &self.executor {
                if Arc::ptr_eq(&self.cache, ex) {
                    // Shared channel: check execution enabled first, then cache rules.
                    self.check_exec_caps(&c_caps)?;
                    self.check_cache_caps(&c_caps, want_upload)?;
                    return Ok(());
                }
            }
            self.check_cache_caps(&c_caps, want_upload)?;
            let e_caps = self.capabilities()?;
            self.check_exec_caps(&e_caps)?;
        } else {
            self.check_cache_caps(&c_caps, want_upload)?;
        }
        Ok(())
    }

    /// Returns `true` only when `cache_capabilities.action_cache_update_capabilities.update_enabled`
    /// is explicitly `true` (missing `action_cache_update_capabilities` defaults to `false`).
    pub fn remote_cache_supports_update(&self) -> bool {
        // Re-read fresh capabilities if uncached; never default to true on missing message or error.
        let caps = self
            .cache_caps
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.cache_capabilities().ok());
        caps.and_then(|c| {
            c.cache_capabilities
                .as_ref()?
                .action_cache_update_capabilities
                .as_ref()
                .map(|u| u.update_enabled)
        })
        .unwrap_or(false)
    }

    pub fn allows_absolute_symlinks(&self) -> bool {
        self.cache_capabilities()
            .ok()
            .and_then(|c| {
                c.cache_capabilities.as_ref().map(|c| {
                    c.symlink_absolute_path_strategy == symlink_absolute_path_strategy::ALLOWED
                })
            })
            .unwrap_or(false)
    }

    /// Server's negotiated REAPI version supports `Command.output_paths` (>= 2.1).
    pub fn supports_output_paths(&self) -> bool {
        match self
            .capabilities()
            .ok()
            .and_then(|c| check_api_version(&c).ok())
        {
            Some((negotiated, _)) => (negotiated.major, negotiated.minor) >= (2, 1),
            None => true,
        }
    }

    pub fn max_batch_size(&self) -> i64 {
        let m = self
            .cache_capabilities()
            .ok()
            .and_then(|c| {
                c.cache_capabilities
                    .as_ref()
                    .map(|c| c.max_batch_total_size_bytes)
            })
            .unwrap_or(0);
        if m > 0 {
            m
        } else {
            DEFAULT_MAX_BATCH
        }
    }

    fn should_compress(&self, uncompressed_size: i64) -> bool {
        self.cfg.cache_compression
            && uncompressed_size > 0
            && (uncompressed_size as usize) >= self.cfg.compression_threshold
    }

    // ------------------------------------------------------------------ resource names

    fn blob_prefix(&self) -> String {
        if self.cfg.instance_name.is_empty() {
            String::new()
        } else {
            format!("{}/", self.cfg.instance_name)
        }
    }

    pub fn read_resource_name(&self, d: &Digest) -> String {
        self.read_resource_name_ext(d, false)
    }

    pub fn read_resource_name_ext(&self, d: &Digest, compressed: bool) -> String {
        let kind = if compressed {
            "compressed-blobs/zstd"
        } else {
            "blobs"
        };
        match self.cfg.digest_fn.resource_name() {
            Some(f) => format!(
                "{}{kind}/{f}/{}/{}",
                self.blob_prefix(),
                d.hash,
                d.size_bytes
            ),
            None => format!("{}{kind}/{}/{}", self.blob_prefix(), d.hash, d.size_bytes),
        }
    }

    pub fn write_resource_name(&self, uuid: &str, d: &Digest) -> String {
        self.write_resource_name_ext(uuid, d, false)
    }

    pub fn write_resource_name_ext(&self, uuid: &str, d: &Digest, compressed: bool) -> String {
        let kind = if compressed {
            "compressed-blobs/zstd"
        } else {
            "blobs"
        };
        match self.cfg.digest_fn.resource_name() {
            Some(f) => format!(
                "{}uploads/{uuid}/{kind}/{f}/{}/{}",
                self.blob_prefix(),
                d.hash,
                d.size_bytes
            ),
            None => format!(
                "{}uploads/{uuid}/{kind}/{}/{}",
                self.blob_prefix(),
                d.hash,
                d.size_bytes
            ),
        }
    }

    // ------------------------------------------------------------------ CAS

    pub fn find_missing_blobs(&self, digests: &[Digest], meta: &ActionMeta) -> Result<Vec<Digest>> {
        // Deduplicate (preserving order) and drop empty blobs.
        let mut seen = HashSet::new();
        let non_empty: Vec<Digest> = digests
            .iter()
            .filter(|d| d.size_bytes > 0 && seen.insert((*d).clone()))
            .cloned()
            .collect();
        if non_empty.is_empty() {
            return Ok(Vec::new());
        }
        let chunks: Vec<&[Digest]> = split_by_encoded_size(
            &non_empty,
            MAX_OUTBOUND_MESSAGE_SIZE.saturating_sub(self.cfg.instance_name.len() + 64),
        );
        let limit = transfer_parallelism(
            self.cfg.max_connections,
            self.cfg.max_concurrency_per_connection,
        );
        // Chunks are independent queries; results come back in chunk order.
        let per_chunk = run_transfers(&chunks, limit, |chunk| {
            let req = FindMissingBlobsRequest {
                instance_name: self.cfg.instance_name.clone(),
                blob_digests: chunk.to_vec(),
                digest_function: self.cfg.digest_fn.proto_value(),
            };
            let r: FindMissingBlobsResponse =
                self.unary(&self.cache, &format!("{CAS}FindMissingBlobs"), &req, meta)?;
            // Only trust responses naming digests that were actually queried in this chunk.
            let mut queried: HashSet<&Digest> = chunk.iter().collect();
            let mut missing = Vec::new();
            for d in r.missing_blob_digests {
                // `remove` also drops duplicate entries in the response.
                if queried.remove(&d) {
                    missing.push(d);
                }
            }
            Ok(missing)
        })?;
        let missing: Vec<Digest> = per_chunk.into_iter().flatten().collect();
        // Any queried digest NOT reported missing is currently present on the server.
        let missing_set: HashSet<&Digest> = missing.iter().collect();
        let mut trk = self.uploads.lock().unwrap();
        for d in &non_empty {
            if !missing_set.contains(d) {
                trk.present.insert(d.clone());
            }
        }
        Ok(missing)
    }

    /// `BatchUpdateBlobs`; the caller guarantees the total size fits the server's limit.
    pub fn batch_update_blobs(&self, blobs: &[(Digest, Vec<u8>)], meta: &ActionMeta) -> Result<()> {
        let non_empty: Vec<&(Digest, Vec<u8>)> =
            blobs.iter().filter(|(d, _)| d.size_bytes > 0).collect();
        if non_empty.is_empty() {
            return Ok(());
        }
        let req = BatchUpdateBlobsRequest {
            instance_name: self.cfg.instance_name.clone(),
            requests: non_empty
                .iter()
                .map(|(d, data)| {
                    if self.should_compress(d.size_bytes) {
                        BatchUpdateBlobsRequestItem {
                            digest: Some(d.clone()),
                            data: zel_util::zstd::compress(data),
                            compressor: COMPRESSOR_ZSTD,
                        }
                    } else {
                        BatchUpdateBlobsRequestItem {
                            digest: Some(d.clone()),
                            data: data.clone(),
                            compressor: 0,
                        }
                    }
                })
                .collect(),
            digest_function: self.cfg.digest_fn.proto_value(),
        };
        let r: BatchUpdateBlobsResponse =
            self.unary(&self.cache, &format!("{CAS}BatchUpdateBlobs"), &req, meta)?;
        for item in r.responses {
            if let Some(s) = item.status {
                if s.code != code::OK {
                    let d = item.digest.unwrap_or_default();
                    self.uploads.lock().unwrap().present.remove(&d);
                    return Err(RemoteError::Grpc(GrpcStatus::new(
                        s.code,
                        format!(
                            "failed to upload blob {}/{}: {}",
                            d.hash, d.size_bytes, s.message
                        ),
                    )));
                }
            }
        }
        let mut trk = self.uploads.lock().unwrap();
        for (d, _) in non_empty {
            trk.present.insert(d.clone());
        }
        Ok(())
    }

    pub fn batch_read_blobs(
        &self,
        digests: &[Digest],
        meta: &ActionMeta,
    ) -> Result<HashMap<Digest, Vec<u8>>> {
        let mut out = HashMap::new();
        let mut non_empty = Vec::new();
        for d in digests {
            if d.size_bytes == 0 {
                out.insert(d.clone(), Vec::new());
            } else {
                non_empty.push(d.clone());
            }
        }
        let accept = if self.cfg.cache_compression {
            vec![0, COMPRESSOR_ZSTD]
        } else {
            vec![]
        };
        let chunks: Vec<&[Digest]> = non_empty.chunks(FIND_MISSING_CHUNK).collect();
        let limit = transfer_parallelism(
            self.cfg.max_connections,
            self.cfg.max_concurrency_per_connection,
        );
        let per_chunk = run_transfers(&chunks, limit, |chunk| {
            let mut got = Vec::with_capacity(chunk.len());
            let req = BatchReadBlobsRequest {
                instance_name: self.cfg.instance_name.clone(),
                digests: chunk.to_vec(),
                acceptable_compressors: accept.clone(),
                digest_function: self.cfg.digest_fn.proto_value(),
            };
            let r: BatchReadBlobsResponse =
                self.unary(&self.cache, &format!("{CAS}BatchReadBlobs"), &req, meta)?;
            for item in r.responses {
                let d = item.digest.unwrap_or_default();
                let st = item.status.unwrap_or_default();
                if st.code == code::NOT_FOUND {
                    return Err(RemoteError::NotFound);
                }
                if st.code != code::OK {
                    return Err(RemoteError::Grpc(GrpcStatus::new(st.code, st.message)));
                }
                let raw = if item.compressor == COMPRESSOR_ZSTD {
                    zel_util::zstd::decompress(&item.data).map_err(|e| {
                        RemoteError::Other(format!(
                            "Failed to decompress zstd BatchReadBlobs item {}/{}: {e}",
                            d.hash, d.size_bytes
                        ))
                    })?
                } else {
                    item.data
                };
                self.verify(&d, &raw)?;
                got.push((d, raw));
            }
            Ok(got)
        })?;
        out.extend(per_chunk.into_iter().flatten());
        Ok(out)
    }

    fn verify(&self, d: &Digest, data: &[u8]) -> Result<()> {
        if (data.len() as i64) != d.size_bytes {
            return Err(RemoteError::Other(format!(
                "Download of {}/{} failed: size mismatch (got {})",
                d.hash,
                d.size_bytes,
                data.len()
            )));
        }
        if !self.cfg.verify_downloads {
            return Ok(());
        }
        let actual = self.cfg.digest_fn.digest(data);
        if actual.hash != d.hash || actual.size_bytes != d.size_bytes {
            return Err(RemoteError::Other(format!(
                "Download of {}/{} failed: digest mismatch (got {}/{})",
                d.hash, d.size_bytes, actual.hash, actual.size_bytes
            )));
        }
        Ok(())
    }

    /// `ByteStream.Write` of a blob source via [`Chunker`], supporting zstd `compressed-blobs`
    /// and Bazel's `committed_size` rules (`-1` allowed only when compressed).
    pub fn write_source_bytestream(
        &self,
        d: &Digest,
        source: &BlobSource,
        meta: &ActionMeta,
    ) -> Result<()> {
        if d.size_bytes == 0 {
            return Ok(());
        }
        let compress = self.should_compress(d.size_bytes);
        let opts = self.opts(meta, true);
        let mut refreshed_auth = false;
        // The same upload resource is reused across retries so `QueryWriteStatus` can report
        // how much the server already committed (uncompressed uploads only).
        let mut uuid = zel_util::uuid_v4();
        let mut attempt = 0usize;
        let res = self.cfg.retry.run(|| {
            attempt += 1;
            let mut resource = self.write_resource_name_ext(&uuid, d, compress);
            let mut resume_from: i64 = 0;
            if attempt > 1
                && !compress
                && !self
                    .query_write_status_disabled
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                // Transient status errors get their own retry budget, so the write itself is
                // still attempted on this retry.
                match self
                    .cfg
                    .retry
                    .run(|| self.query_write_status(&resource, &opts))
                {
                    Ok(st) if st.complete && st.committed_size == d.size_bytes => return Ok(()),
                    Ok(st) if st.complete => {
                        return Err(GrpcStatus::new(
                            code::INTERNAL,
                            format!(
                                "ByteStream upload reported complete with committed_size {} but expected {}",
                                st.committed_size, d.size_bytes
                            ),
                        ))
                    }
                    Ok(st) => resume_from = st.committed_size.clamp(0, d.size_bytes),
                    Err(e) if e.code == code::UNIMPLEMENTED || e.code == code::NOT_FOUND => {
                        if e.code == code::UNIMPLEMENTED {
                            self.query_write_status_disabled
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        // Unknown stream state: restart from zero on a fresh upload id.
                        uuid = zel_util::uuid_v4();
                        resource = self.write_resource_name_ext(&uuid, d, compress);
                    }
                    // Still failing after its own retries: start over on a fresh id so this
                    // attempt is not wasted.
                    Err(e)
                        if (e.code == code::CANCELLED && self.cfg.retry.is_caller_cancelled())
                            || e.circuit_breaker_rejected
                            || e.cancelled_by_caller =>
                    {
                        return Err(e)
                    }
                    Err(_) => {
                        uuid = zel_util::uuid_v4();
                        resource = self.write_resource_name_ext(&uuid, d, compress);
                    }
                }
            } else if attempt > 1 {
                uuid = zel_util::uuid_v4();
                resource = self.write_resource_name_ext(&uuid, d, compress);
            }
            let mut chunker = Chunker::new(source.clone(), WRITE_CHUNK, compress);
            let mut msgs: Vec<Vec<u8>> = Vec::new();
            let mut total_wire: i64 = 0;
            let mut sent_first = false;
            while let Some((off, mut bytes, is_last)) = chunker
                .next_chunk()
                .map_err(|e| GrpcStatus::new(code::INTERNAL, e.to_string()))?
            {
                total_wire += bytes.len() as i64;
                let end = off + bytes.len() as i64;
                let mut off = off;
                if end <= resume_from && !is_last {
                    continue;
                }
                if off < resume_from {
                    let skip = ((resume_from - off) as usize).min(bytes.len());
                    bytes.drain(..skip);
                    off += skip as i64;
                }
                let first = !sent_first;
                sent_first = true;
                msgs.push(
                    WriteRequest {
                        resource_name: if first {
                            resource.clone()
                        } else {
                            String::new()
                        },
                        write_offset: off,
                        finish_write: is_last,
                        data: bytes,
                    }
                    .encode_to_vec(),
                );
                if is_last {
                    break;
                }
            }
            let mut chunks = msgs.into_iter();
            let mut committed: Option<i64> = None;
            let r = self
                .cache
                .call(&format!("{BS}Write"), &mut chunks, &opts, &mut |m| {
                    committed = Some(
                        WriteResponse::decode(&m)
                            .map_err(|e| GrpcStatus::new(code::INTERNAL, e.to_string()))?
                            .committed_size,
                    );
                    Ok(())
                });
            let check = |committed: Option<i64>, total_wire: i64| -> std::result::Result<(), GrpcStatus> {
                match committed {
                    Some(c) if compress && (c == -1 || c == total_wire || c == d.size_bytes) => {
                        Ok(())
                    }
                    Some(c) if !compress && c == d.size_bytes => Ok(()),
                    Some(c) => Err(GrpcStatus::new(
                        code::INTERNAL,
                        format!(
                            "ByteStream.Write committed_size {c} did not match expected size {}",
                            d.size_bytes
                        ),
                    )),
                    None => Err(GrpcStatus::new(code::INTERNAL, "no WriteResponse")),
                }
            };
            match r {
                Ok(()) => check(committed, total_wire),
                Err(e) if e.code == code::ALREADY_EXISTS => Ok(()),
                Err(e)
                    if e.code == code::UNAUTHENTICATED
                        && !e.credential_helper_error
                        && !refreshed_auth
                        && self.cache.has_refreshable_credentials() =>
                {
                    refreshed_auth = true;
                    self.cache.refresh_credentials()?;
                    // Trigger immediate retry via ABORTED/UNAVAILABLE? No, rerun once inline!
                    let uuid2 = zel_util::uuid_v4();
                    let resource2 = self.write_resource_name_ext(&uuid2, d, compress);
                    // Later retries must query the upload that is actually in flight.
                    uuid = uuid2;
                    chunker.reset();
                    let mut msgs2 = Vec::new();
                    let mut total_wire2: i64 = 0;
                    while let Some((off, bytes, is_last)) = chunker
                        .next_chunk()
                        .map_err(|ie| GrpcStatus::new(code::INTERNAL, ie.to_string()))?
                    {
                        total_wire2 += bytes.len() as i64;
                        msgs2.push(
                            WriteRequest {
                                resource_name: if off == 0 {
                                    resource2.clone()
                                } else {
                                    String::new()
                                },
                                write_offset: off,
                                finish_write: is_last,
                                data: bytes,
                            }
                            .encode_to_vec(),
                        );
                        if is_last {
                            break;
                        }
                    }
                    let mut it2 = msgs2.into_iter();
                    let mut c2 = None;
                    let r2 = self
                        .cache
                        .call(&format!("{BS}Write"), &mut it2, &opts, &mut |m| {
                            c2 = Some(
                                WriteResponse::decode(&m)
                                    .map_err(|de| GrpcStatus::new(code::INTERNAL, de.to_string()))?
                                    .committed_size,
                            );
                            Ok(())
                        });
                    match r2 {
                        Ok(()) => check(c2, total_wire2),
                        Err(e) if e.code == code::ALREADY_EXISTS => Ok(()),
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            }
        });
        match res {
            Ok(()) => {
                self.uploads.lock().unwrap().present.insert(d.clone());
                Ok(())
            }
            Err(e) => {
                self.uploads.lock().unwrap().present.remove(d);
                Err(e.into())
            }
        }
    }

    fn query_write_status(
        &self,
        resource: &str,
        opts: &CallOptions,
    ) -> std::result::Result<QueryWriteStatusResponse, GrpcStatus> {
        let bytes = QueryWriteStatusRequest {
            resource_name: resource.to_string(),
        }
        .encode_to_vec();
        let resp = self
            .cache
            .unary(&format!("{BS}QueryWriteStatus"), &bytes, opts)?;
        QueryWriteStatusResponse::decode(&resp)
            .map_err(|e| GrpcStatus::new(code::INTERNAL, e.to_string()))
    }

    /// `ByteStream.Write` of an in-memory blob.
    pub fn write_blob_bytestream(&self, d: &Digest, data: &[u8], meta: &ActionMeta) -> Result<()> {
        self.write_source_bytestream(d, &BlobSource::Bytes(data.to_vec()), meta)
    }

    /// `ByteStream.Read` of a whole blob (resuming from `read_offset` across retries when
    /// uncompressed, supporting zstd `compressed-blobs`, rejecting extra trailing bytes, and
    /// falling back to `BatchReadBlobs` on `UNIMPLEMENTED`).
    pub fn download_blob(&self, d: &Digest, meta: &ActionMeta) -> Result<Vec<u8>> {
        if let Some(chunker) = self.negotiated_chunker(d, false)? {
            match self.download_chunked_blob(d, meta, chunker.function()) {
                Err(RemoteError::Grpc(e)) if e.code == code::UNIMPLEMENTED => {
                    self.chunk_download_disabled
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                result => return result,
            }
        }
        self.download_blob_unchunked(d, meta)
    }

    fn negotiated_chunker(
        &self,
        d: &Digest,
        upload: bool,
    ) -> Result<Option<crate::chunking::Chunker>> {
        let disabled = if upload {
            &self.chunk_upload_disabled
        } else {
            &self.chunk_download_disabled
        };
        if !self.cfg.cache_chunking || disabled.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(None);
        }
        let caps = self
            .cache_capabilities()?
            .cache_capabilities
            .clone()
            .unwrap_or_default();
        if if upload {
            !caps.splice_blob_support
        } else {
            !caps.split_blob_support
        } {
            return Ok(None);
        }
        Ok(
            crate::chunking::Chunker::negotiate(&caps, self.cfg.cache_chunking_function)
                .filter(|c| d.size_bytes >= c.threshold() as i64),
        )
    }

    pub fn split_blob(
        &self,
        d: &Digest,
        function: i32,
        meta: &ActionMeta,
    ) -> Result<SplitBlobResponse> {
        self.unary(
            &self.cache,
            &format!("{CAS}SplitBlob"),
            &SplitBlobRequest {
                instance_name: self.cfg.instance_name.clone(),
                blob_digest: Some(d.clone()),
                digest_function: self.cfg.digest_fn.proto_value(),
                chunking_function: function,
            },
            meta,
        )
    }

    pub fn splice_blob(
        &self,
        d: &Digest,
        chunks: Vec<Digest>,
        function: i32,
        meta: &ActionMeta,
    ) -> Result<()> {
        let response: SpliceBlobResponse = self.unary(
            &self.cache,
            &format!("{CAS}SpliceBlob"),
            &SpliceBlobRequest {
                instance_name: self.cfg.instance_name.clone(),
                blob_digest: Some(d.clone()),
                chunk_digests: chunks,
                digest_function: self.cfg.digest_fn.proto_value(),
                chunking_function: function,
            },
            meta,
        )?;
        if response.blob_digest.as_ref() != Some(d) {
            return Err(GrpcStatus::new(
                code::DATA_LOSS,
                "SpliceBlob returned an unexpected digest",
            )
            .into());
        }
        self.uploads.lock().unwrap().present.insert(d.clone());
        Ok(())
    }

    fn download_chunked_blob(
        &self,
        d: &Digest,
        meta: &ActionMeta,
        function: i32,
    ) -> Result<Vec<u8>> {
        let response = self.split_blob(d, function, meta)?;
        let total = response.chunk_digests.iter().try_fold(0i64, |n, c| {
            if c.size_bytes <= 0 {
                None
            } else {
                n.checked_add(c.size_bytes)
            }
        });
        if total != Some(d.size_bytes) {
            return Err(GrpcStatus::new(
                code::DATA_LOSS,
                "SplitBlob returned invalid chunk lengths",
            )
            .into());
        }
        let mut data = Vec::new();
        for chunk in response.chunk_digests {
            let bytes = self.download_blob_unchunked(&chunk, meta)?;
            if self.cfg.digest_fn.digest(&bytes) != chunk {
                return Err(GrpcStatus::new(code::DATA_LOSS, "Chunk digest mismatch").into());
            }
            data.extend(bytes);
        }
        if self.cfg.digest_fn.digest(&data) != *d {
            return Err(GrpcStatus::new(code::DATA_LOSS, "Spliced blob digest mismatch").into());
        }
        Ok(data)
    }

    fn upload_chunked_blob(
        &self,
        d: &Digest,
        source: &BlobSource,
        meta: &ActionMeta,
        c: &crate::chunking::Chunker,
    ) -> Result<()> {
        let mut input: Box<dyn Read + '_> = match source {
            BlobSource::File(path) => Box::new(File::open(path)?),
            BlobSource::Bytes(data) => Box::new(data.as_slice()),
        };
        let mut buffer = Vec::new();
        let mut chunks = Vec::new();
        let mut length = 0i64;
        loop {
            let bytes = c.read_chunk(&mut input, &mut buffer)?;
            if bytes.is_empty() {
                break;
            }
            length += bytes.len() as i64;
            if length > d.size_bytes {
                return Err(RemoteError::Other("Blob grew while chunking".into()));
            }
            let digest = self.cfg.digest_fn.digest(&bytes);
            if !self
                .find_missing_blobs(std::slice::from_ref(&digest), meta)?
                .is_empty()
            {
                self.write_blob_bytestream(&digest, &bytes, meta)?;
            }
            chunks.push(digest);
        }
        if length != d.size_bytes {
            return Err(RemoteError::Other(
                "Blob changed size while chunking".into(),
            ));
        }
        self.splice_blob(d, chunks, c.function(), meta)
    }

    fn download_blob_unchunked(&self, d: &Digest, meta: &ActionMeta) -> Result<Vec<u8>> {
        if d.size_bytes == 0 {
            return Ok(Vec::new());
        }
        let compress = self.should_compress(d.size_bytes);
        let mut opts = self.opts(meta, true);
        opts.idle_timeout =
            (!self.cfg.download_idle_timeout.is_zero()).then_some(self.cfg.download_idle_timeout);

        let res = if compress {
            let req = ReadRequest {
                resource_name: self.read_resource_name_ext(d, true),
                read_offset: 0,
                read_limit: 0,
            }
            .encode_to_vec();
            let mut wire = Vec::new();
            let stream_res = self.cfg.retry.run(|| {
                let req_now = ReadRequest {
                    resource_name: self.read_resource_name_ext(d, true),
                    read_offset: wire.len() as i64,
                    read_limit: 0,
                }
                .encode_to_vec();
                self.cache
                    .server_stream(&format!("{BS}Read"), &req_now, &opts, &mut |m| {
                        let r = ReadResponse::decode(&m)
                            .map_err(|e| GrpcStatus::new(code::INTERNAL, e.to_string()))?;
                        wire.extend(r.data);
                        Ok(())
                    })
            });
            let _ = req;
            stream_res.and_then(|()| {
                zel_util::zstd::decompress(&wire).map_err(|e| {
                    GrpcStatus::new(
                        code::DATA_LOSS,
                        format!(
                            "zstd decompression failed for {}/{}: {e}",
                            d.hash, d.size_bytes
                        ),
                    )
                })
            })
        } else {
            let expected = d.size_bytes.max(0) as usize;
            let mut data = Vec::with_capacity(expected);
            let stream_res = self.cfg.retry.run(|| {
                let req = ReadRequest {
                    resource_name: self.read_resource_name_ext(d, false),
                    read_offset: data.len() as i64,
                    read_limit: 0,
                }
                .encode_to_vec();
                let r = self
                    .cache
                    .server_stream(&format!("{BS}Read"), &req, &opts, &mut |m| {
                        let r = ReadResponse::decode(&m)
                            .map_err(|e| GrpcStatus::new(code::INTERNAL, e.to_string()))?;
                        if data.len() + r.data.len() > expected {
                            return Err(GrpcStatus::new(
                                code::DATA_LOSS,
                                format!(
                                    "ByteStream.Read returned more than {} bytes for {}",
                                    expected, d.hash
                                ),
                            ));
                        }
                        data.extend(r.data);
                        Ok(())
                    });
                match r {
                    // Bazel ignores a trailing stream error once all expected bytes were received.
                    Err(_) if data.len() == expected => Ok(()),
                    other => other,
                }
            });
            stream_res.map(|()| data)
        };

        match res {
            Ok(data) => {
                self.verify(d, &data)?;
                Ok(data)
            }
            Err(e) if e.code == code::UNIMPLEMENTED => {
                let mut m = self.batch_read_blobs(std::slice::from_ref(d), meta)?;
                m.remove(d).ok_or(RemoteError::NotFound)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Ensures all `blobs` exist in the CAS, skipping size-0 and already-known-present digests
    /// (unless `force` is true), coalescing concurrent uploads of the same digest.
    pub fn ensure_blobs_present(
        &self,
        blobs: &BTreeMap<Digest, BlobSource>,
        meta: &ActionMeta,
    ) -> Result<usize> {
        self.ensure_blobs_present_ext(blobs, meta, false)
    }

    pub fn ensure_blobs_present_ext(
        &self,
        blobs: &BTreeMap<Digest, BlobSource>,
        meta: &ActionMeta,
        force: bool,
    ) -> Result<usize> {
        let mut to_query = Vec::new();
        {
            let mut trk = self.uploads.lock().unwrap();
            for d in blobs.keys() {
                if d.size_bytes <= 0 {
                    continue;
                }
                if force {
                    trk.present.remove(d);
                    to_query.push(d.clone());
                } else if !trk.present.contains(d) {
                    to_query.push(d.clone());
                }
            }
        }
        if to_query.is_empty() {
            return Ok(0);
        }
        let missing = if force {
            to_query
        } else {
            self.find_missing_blobs(&to_query, meta)?
        };
        if missing.is_empty() {
            return Ok(0);
        }
        self.upload_blobs_coalesced(&missing, blobs, meta, force)?;
        Ok(missing.len())
    }

    fn upload_blobs_coalesced(
        &self,
        digests: &[Digest],
        blobs: &BTreeMap<Digest, BlobSource>,
        meta: &ActionMeta,
        force: bool,
    ) -> Result<()> {
        let mut claimed = Vec::new();
        {
            let mut trk = self.uploads.lock().unwrap();
            for d in digests {
                if d.size_bytes <= 0 {
                    continue;
                }
                while trk.inflight.contains(d) {
                    trk = self.upload_cv.wait(trk).unwrap();
                }
                if !force && trk.present.contains(d) {
                    continue;
                }
                trk.inflight.insert(d.clone());
                claimed.push(d.clone());
            }
        }
        let res = self.upload_blobs(&claimed, blobs, meta);
        {
            let mut trk = self.uploads.lock().unwrap();
            for d in &claimed {
                trk.inflight.remove(d);
            }
            self.upload_cv.notify_all();
        }
        res
    }

    /// Uploads the given digests directly (`BatchUpdateBlobs` for small, `ByteStream.Write` for
    /// large).
    pub fn upload_blobs(
        &self,
        digests: &[Digest],
        blobs: &BTreeMap<Digest, BlobSource>,
        meta: &ActionMeta,
    ) -> Result<()> {
        let max_batch = self.max_batch_size();
        // Small blobs are grouped into batches that fit the server's limit; batches and large
        // blobs are then transferred concurrently. Batch contents are read inside the worker so
        // memory stays bounded by the number of transfers in flight.
        enum Work {
            Batch(Vec<(Digest, BlobSource)>),
            Large(Digest, BlobSource),
        }
        let mut work: Vec<Work> = Vec::new();
        let mut batch: Vec<(Digest, BlobSource)> = Vec::new();
        let mut batch_bytes = 0i64;
        for d in digests {
            if d.size_bytes <= 0 {
                continue;
            }
            let src = blobs.get(d).ok_or_else(|| {
                RemoteError::Other(format!(
                    "missing local source for blob {}/{}",
                    d.hash, d.size_bytes
                ))
            })?;
            if let Some(chunker) = self.negotiated_chunker(d, true)? {
                match self.upload_chunked_blob(d, src, meta, &chunker) {
                    Ok(()) => continue,
                    Err(RemoteError::Grpc(e)) if e.code == code::UNIMPLEMENTED => {
                        self.chunk_upload_disabled
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(e) => return Err(e),
                }
            }
            if d.size_bytes >= max_batch {
                work.push(Work::Large(d.clone(), src.clone()));
                continue;
            }
            if batch_bytes + d.size_bytes > max_batch && !batch.is_empty() {
                work.push(Work::Batch(std::mem::take(&mut batch)));
                batch_bytes = 0;
            }
            batch_bytes += d.size_bytes;
            batch.push((d.clone(), src.clone()));
        }
        if !batch.is_empty() {
            work.push(Work::Batch(batch));
        }
        // Every transfer is attempted; failures are aggregated (`BulkTransferException`)
        // instead of stopping at the first one.
        let limit = transfer_parallelism(
            self.cfg.max_connections,
            self.cfg.max_concurrency_per_connection,
        );
        run_transfers(&work, limit, |w| match w {
            Work::Batch(items) => {
                let mut loaded = Vec::with_capacity(items.len());
                for (d, src) in items {
                    loaded.push((d.clone(), src.read()?));
                }
                self.batch_update_blobs(&loaded, meta)
            }
            Work::Large(d, src) => self.write_source_bytestream(d, src, meta),
        })
        .map(|_| ())
    }

    /// `GetTree` server-streaming RPC with pagination. Returns a `Tree` whose root is the
    /// directory with `root` digest.
    pub fn fetch_tree(&self, root: &Digest, meta: &ActionMeta) -> Result<Tree> {
        if root.size_bytes == 0 {
            return Ok(Tree {
                root: Some(Directory::default()),
                children: Vec::new(),
            });
        }
        let opts = self.opts(meta, true);
        let mut dirs: Vec<Directory> = Vec::new();
        let mut token = String::new();
        loop {
            let req = GetTreeRequest {
                instance_name: self.cfg.instance_name.clone(),
                root_digest: Some(root.clone()),
                page_size: 0,
                page_token: token.clone(),
                digest_function: self.cfg.digest_fn.proto_value(),
            }
            .encode_to_vec();
            let (call_dirs, next_token) = self.cfg.retry.run(|| {
                let mut stream_dirs = Vec::new();
                let mut last_token = String::new();
                self.cache
                    .server_stream(&format!("{CAS}GetTree"), &req, &opts, &mut |m| {
                        let r = GetTreeResponse::decode(&m)
                            .map_err(|e| GrpcStatus::new(code::INTERNAL, e.to_string()))?;
                        stream_dirs.extend(r.directories);
                        if !r.next_page_token.is_empty() {
                            last_token = r.next_page_token;
                        }
                        Ok(())
                    })?;
                Ok((stream_dirs, last_token))
            })?;
            let made_progress = !call_dirs.is_empty();
            dirs.extend(call_dirs);
            if next_token.is_empty() || (!made_progress && next_token == token) {
                break;
            }
            token = next_token;
        }
        let pos = dirs
            .iter()
            .position(|d| self.cfg.digest_fn.hash(&d.encode_to_vec()) == root.hash)
            .ok_or_else(|| {
                RemoteError::Other("GetTree response did not contain the root directory".into())
            })?;
        let root_dir = dirs.remove(pos);
        Ok(Tree {
            root: Some(root_dir),
            children: dirs,
        })
    }

    // ------------------------------------------------------------------ action cache

    pub fn get_action_result(
        &self,
        action: &Digest,
        meta: &ActionMeta,
    ) -> Result<Option<ActionResult>> {
        self.get_action_result_inlined(action, &[], meta)
    }

    pub fn get_action_result_inlined(
        &self,
        action: &Digest,
        inline_output_files: &[String],
        meta: &ActionMeta,
    ) -> Result<Option<ActionResult>> {
        let req = GetActionResultRequest {
            instance_name: self.cfg.instance_name.clone(),
            action_digest: Some(action.clone()),
            inline_stdout: true,
            inline_stderr: true,
            inline_output_files: inline_output_files.to_vec(),
            digest_function: self.cfg.digest_fn.proto_value(),
        };
        match self.unary::<_, ActionResult>(
            &self.cache,
            &format!("{AC}GetActionResult"),
            &req,
            meta,
        ) {
            Ok(r) => Ok(Some(r)),
            Err(RemoteError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn update_action_result(
        &self,
        action: &Digest,
        result: &ActionResult,
        meta: &ActionMeta,
    ) -> Result<()> {
        let results_cache_policy =
            (self.cfg.result_cache_priority != 0).then_some(ResultsCachePolicy {
                priority: self.cfg.result_cache_priority,
            });
        let req = UpdateActionResultRequest {
            instance_name: self.cfg.instance_name.clone(),
            action_digest: Some(action.clone()),
            action_result: Some(result.clone()),
            results_cache_policy,
            digest_function: self.cfg.digest_fn.proto_value(),
        };
        let _: ActionResult =
            self.unary(&self.cache, &format!("{AC}UpdateActionResult"), &req, meta)?;
        Ok(())
    }

    // ------------------------------------------------------------------ execution

    /// `Execution.Execute`, resuming with `WaitExecution` when the stream breaks before the
    /// operation is done, and retrying transient `ExecuteResponse.status` / `Operation.error`
    /// via fresh `Execute` (matching `GrpcRemoteExecutor` + `ExecuteRetrier`).
    /// `ExecuteResponse.status` with `DEADLINE_EXCEEDED` is an action timeout and is NEVER retried.
    pub fn execute(
        &self,
        action: &Digest,
        skip_cache_lookup: bool,
        meta: &ActionMeta,
        on_stage: &mut dyn FnMut(i32),
    ) -> Result<ExecuteResponse> {
        // `ExecuteRetrier` shares the failure-rate circuit breaker with the cache clients: an open breaker rejects
        // the call, and the outcome of the whole execute (retries included) counts as one call.
        if let Some(rejected) = self.cfg.retry.circuit_rejection() {
            return Err(RemoteError::Grpc(rejected));
        }
        let res = self.execute_with_retries(action, skip_cache_lookup, meta, on_stage);
        match &res {
            Ok(_) => self.cfg.retry.record_call_success(),
            Err(RemoteError::Grpc(g)) => self.cfg.retry.record_call_error(g),
            Err(RemoteError::Exec(st)) => self
                .cfg
                .retry
                .record_call_error(&GrpcStatus::from_rpc_status(st.clone())),
            // gRPC NOT_FOUND is surfaced as `NotFound`; the retry policy classifies it as a success.
            Err(RemoteError::NotFound) => self.cfg.retry.record_call_success(),
            // Everything else is a non-gRPC exception, which `RemoteRetrier` classifies as a permanent failure.
            Err(_) => self.cfg.retry.record_call_failure(),
        }
        res
    }

    fn execute_with_retries(
        &self,
        action: &Digest,
        skip_cache_lookup: bool,
        meta: &ActionMeta,
        on_stage: &mut dyn FnMut(i32),
    ) -> Result<ExecuteResponse> {
        let ch = self.exec_channel()?.clone();
        let execution_policy = (self.cfg.execution_priority != 0).then_some(ExecutionPolicy {
            priority: self.cfg.execution_priority,
        });
        let results_cache_policy =
            (self.cfg.result_cache_priority != 0).then_some(ResultsCachePolicy {
                priority: self.cfg.result_cache_priority,
            });
        let req = ExecuteRequest {
            instance_name: self.cfg.instance_name.clone(),
            skip_cache_lookup,
            action_digest: Some(action.clone()),
            execution_policy,
            results_cache_policy,
            digest_function: self.cfg.digest_fn.proto_value(),
        }
        .encode_to_vec();
        let opts = self.opts(meta, false);
        let mut op_name: Option<String> = None;
        let mut attempt = 0u32;
        let mut empty_wait_eofs = 0u32;
        loop {
            if self.cfg.retry.is_caller_cancelled() {
                return Err(RemoteError::Grpc(GrpcStatus::new(
                    code::CANCELLED,
                    "Interrupted",
                )));
            }
            if opts
                .cancel
                .as_ref()
                .is_some_and(|c| zel_sandbox::process_wrapper::is_cancelled(Some(c)))
            {
                return Err(RemoteError::Grpc(GrpcStatus::cancelled_by_caller()));
            }
            let mut done: Option<Operation> = None;
            let current = op_name.clone();
            let mut seen_name: Option<String> = None;
            let mut saw_any_op = false;
            let mut handle = |m: Vec<u8>| -> std::result::Result<(), GrpcStatus> {
                let op = Operation::decode(&m)
                    .map_err(|e| GrpcStatus::new(code::INTERNAL, e.to_string()))?;
                saw_any_op = true;
                if !op.name.is_empty() {
                    seen_name = Some(op.name.clone());
                }
                if let Some(md) = &op.metadata {
                    if md.type_url.ends_with("ExecuteOperationMetadata") {
                        if let Ok(m) = ExecuteOperationMetadata::decode(&md.value) {
                            on_stage(m.stage);
                        }
                    }
                }
                if op.done {
                    done = Some(op);
                }
                Ok(())
            };
            let res = match &current {
                None => ch.server_stream(&format!("{EXEC}Execute"), &req, &opts, &mut handle),
                Some(n) => {
                    let wait = WaitExecutionRequest { name: n.clone() }.encode_to_vec();
                    ch.server_stream(&format!("{EXEC}WaitExecution"), &wait, &opts, &mut handle)
                }
            };
            if seen_name.is_some() {
                op_name = seen_name.take();
            }
            match (res, done) {
                (_, Some(op)) => {
                    match self.finish_operation(op) {
                        Ok(resp) => return Ok(resp),
                        Err(RemoteError::ActionTimeout(st)) => {
                            // Action timeout on worker: NEVER retried.
                            return Err(RemoteError::ActionTimeout(st));
                        }
                        Err(RemoteError::Exec(st)) => {
                            // Missing blobs must surface immediately so RemoteSpawnRunner can
                            // force-upload missing inputs and re-run.
                            if is_missing_blobs_failure(&st) {
                                return Err(RemoteError::Exec(st));
                            }
                            let as_grpc = GrpcStatus::from_rpc_status(st.clone());
                            if RetryPolicy::is_retriable_with_cancel(
                                &as_grpc,
                                self.cfg.retry.is_caller_cancelled(),
                            ) && attempt < self.cfg.retry.max_retries
                            {
                                op_name = None;
                                std::thread::sleep(self.cfg.retry.delay(attempt));
                                attempt += 1;
                                continue;
                            }
                            return Err(RemoteError::Exec(st));
                        }
                        Err(RemoteError::Grpc(g)) => {
                            // Operation.error (LRO RPC error, including DEADLINE_EXCEEDED) is
                            // retried via fresh Execute!
                            if RetryPolicy::is_retriable_with_cancel(
                                &g,
                                self.cfg.retry.is_caller_cancelled(),
                            ) && attempt < self.cfg.retry.max_retries
                            {
                                op_name = None;
                                std::thread::sleep(self.cfg.retry.delay(attempt));
                                attempt += 1;
                                continue;
                            }
                            return Err(RemoteError::Grpc(g));
                        }
                        Err(other) => return Err(other),
                    }
                }
                (Ok(()), None) => {
                    // Clean EOF on initial Execute with no Operation fails immediately
                    // (`GrpcRemoteExecutor`: no retry).
                    if op_name.is_none() {
                        return Err(RemoteError::Other(
                            "Execution stream closed without returning an Operation".into(),
                        ));
                    }
                    // Clean EOF after receiving an in-progress Operation resumes via
                    // WaitExecution without consuming retry budget!
                    if saw_any_op {
                        empty_wait_eofs = 0;
                    } else {
                        empty_wait_eofs += 1;
                        if empty_wait_eofs > 32 {
                            return Err(RemoteError::Other(
                                "WaitExecution repeatedly closed without yielding an Operation"
                                    .into(),
                            ));
                        }
                    }
                    continue;
                }
                (Err(e), None) => {
                    // WaitExecution NOT_FOUND clears op_name and retries fresh Execute!
                    if e.code == code::NOT_FOUND && current.is_some() {
                        op_name = None;
                        if attempt >= self.cfg.retry.max_retries {
                            return Err(e.into());
                        }
                    } else if !RetryPolicy::is_retriable_with_cancel(
                        &e,
                        self.cfg.retry.is_caller_cancelled(),
                    ) || attempt >= self.cfg.retry.max_retries
                    {
                        return Err(e.into());
                    }
                    std::thread::sleep(self.cfg.retry.delay(attempt));
                    attempt += 1;
                }
            }
        }
    }

    fn finish_operation(&self, op: Operation) -> Result<ExecuteResponse> {
        if let Some(e) = op.error {
            if e.code != code::OK {
                // Operation.error is an LRO RPC-level error (retriable even for DEADLINE_EXCEEDED).
                return Err(RemoteError::Grpc(GrpcStatus::from_rpc_status(e)));
            }
        }
        let any = op.response.ok_or_else(|| {
            RemoteError::Other("done operation has neither response nor error".into())
        })?;
        if !any.type_url.ends_with("ExecuteResponse") {
            return Err(RemoteError::Other(format!(
                "unexpected operation response type {}",
                any.type_url
            )));
        }
        let resp = ExecuteResponse::decode(&any.value)?;
        if let Some(s) = &resp.status {
            if s.code == code::DEADLINE_EXCEEDED {
                return Err(RemoteError::ActionTimeout(s.clone()));
            }
            if s.code != code::OK {
                return Err(RemoteError::Exec(s.clone()));
            }
        }
        if resp.result.is_none() {
            return Err(RemoteError::Other(
                "Unexpected result of remote execution: no result".into(),
            ));
        }
        Ok(resp)
    }
}

/// Strict REAPI "missing blobs" precondition check matching `GrpcRemoteExecutor.isMissingBlobs`:
/// `FAILED_PRECONDITION` with non-empty `PreconditionFailure.violations` all of type `"MISSING"`,
/// and no unexpected sibling detail types.
pub fn is_missing_blobs_failure(s: &RpcStatus) -> bool {
    GrpcStatus::from_rpc_status(s.clone()).is_missing_blobs_error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_server::FakeReapiServer;

    pub(crate) fn client_for(server: &FakeReapiServer, exec: bool) -> ReapiClient {
        let ch = Arc::new(Channel::new(server.connector(), 4, vec![]));
        let cfg = ReapiConfig {
            retry: RetryPolicy {
                initial_delay: Duration::from_millis(1),
                ..Default::default()
            },
            ..Default::default()
        };
        ReapiClient::new(ch.clone(), if exec { Some(ch) } else { None }, cfg)
    }

    #[test]
    fn transfer_parallelism_follows_flags_and_is_capped() {
        assert_eq!(transfer_parallelism(1, 1), 1);
        assert_eq!(transfer_parallelism(2, 3), 6);
        assert_eq!(transfer_parallelism(100, 100), MAX_TRANSFER_THREADS);
        assert_eq!(transfer_parallelism(0, 0), MAX_TRANSFER_THREADS);
        assert_eq!(transfer_parallelism(0, 5), MAX_TRANSFER_THREADS);
    }

    #[test]
    fn run_transfers_is_concurrent_bounded_ordered_and_aggregates_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (cur, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let items: Vec<usize> = (0..12).collect();
        let out = run_transfers(&items, 3, |i| {
            let n = cur.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(n, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(20));
            cur.fetch_sub(1, Ordering::SeqCst);
            Ok(*i * 2)
        })
        .unwrap();
        assert_eq!(out, (0..12).map(|i| i * 2).collect::<Vec<_>>());
        assert!(peak.load(Ordering::SeqCst) > 1 && peak.load(Ordering::SeqCst) <= 3);

        let attempted = AtomicUsize::new(0);
        let err = run_transfers(&items, 4, |i| {
            attempted.fetch_add(1, Ordering::SeqCst);
            if i % 5 == 0 {
                Err(RemoteError::Other(format!("boom {i}")))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(attempted.load(Ordering::SeqCst), 12);
        assert!(matches!(err, RemoteError::BulkTransfer(ref es) if es.len() == 3));
        let miss =
            RemoteError::aggregate(vec![RemoteError::Other("x".into()), RemoteError::NotFound])
                .unwrap();
        assert!(miss.is_cache_not_found());
    }

    #[test]
    fn grpc_log_records_calls_made_through_a_logged_channel() {
        let s = FakeReapiServer::new();
        let d = s.put_blob(b"logged payload");
        s.configure(|cfg| cfg.max_batch_total_size_bytes = 1);
        let path = std::env::temp_dir().join(format!("zel-grpc-log-e2e-{}", std::process::id()));
        let log = Arc::new(crate::grpc_log::GrpcLog::create(&path).unwrap());
        let ch = Arc::new(Channel::new(s.connector(), 4, vec![]).with_grpc_log(Some(log)));
        let c = ReapiClient::new(ch, None, ReapiConfig::default());
        assert_eq!(c.download_blob(&d, &meta()).unwrap(), b"logged payload");
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        // Entries are length-delimited and carry the ByteStream method name.
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("google.bytestream.ByteStream/Read"), "{text}");
    }

    #[test]
    fn cancelling_a_call_aborts_it_mid_rpc_without_retries() {
        let s = FakeReapiServer::new();
        let d = s.put_blob(b"slow blob");
        s.configure(|cfg| {
            cfg.read_delay = Duration::from_secs(5);
            cfg.max_batch_total_size_bytes = 1;
        });
        let c = client_for(&s, false);
        let cancel = zel_sandbox::process_wrapper::CancelFlag::new();
        let m = ActionMeta {
            cancel: Some(cancel.clone()),
            ..meta()
        };
        let canceller = {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                cancel.cancel();
            })
        };
        let started = std::time::Instant::now();
        let err = c.download_blob(&d, &m).unwrap_err();
        canceller.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cancel took {:?}",
            started.elapsed()
        );
        assert!(
            matches!(&err, RemoteError::Grpc(g) if g.cancelled_by_caller),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn download_idle_timeout_cancels_stalled_reads_and_zero_disables() {
        let s = FakeReapiServer::new();
        let d = s.put_blob(b"hello world");
        s.configure(|cfg| {
            cfg.read_delay = Duration::from_secs(5);
            cfg.max_batch_total_size_bytes = 1;
        });
        let mut c = client_for(&s, false);
        c.cfg.retry.max_retries = 0;
        c.cfg.download_idle_timeout = Duration::from_millis(100);
        let started = std::time::Instant::now();
        let r = c.download_blob(&d, &meta());
        let err = r.unwrap_err();
        assert!(
            err.to_string().contains("download_idle_timeout"),
            "unexpected error: {err}"
        );
        // The read stalls for 5 s; giving up well before that shows the idle timeout (100 ms)
        // cut it, and leaves seconds of slack for a loaded machine.
        assert!(started.elapsed() < Duration::from_secs(4));
        // Zero disables the idle timeout: the slow read completes.
        s.configure(|cfg| cfg.read_delay = Duration::from_millis(600));
        c.cfg.download_idle_timeout = Duration::ZERO;
        assert_eq!(c.download_blob(&d, &meta()).unwrap(), b"hello world");
    }

    #[test]
    fn chunked_cas_roundtrip_and_deduplication() {
        for function in [
            crate::chunking::ChunkingFunction::FastCdc2020,
            crate::chunking::ChunkingFunction::RepMaxCdc,
        ] {
            let s = FakeReapiServer::new();
            s.configure(|cfg| {
                cfg.fast_cdc_2020_params = Some(FastCdc2020Params {
                    avg_chunk_size_bytes: 1024,
                    seed: 666,
                });
                cfg.rep_max_cdc_params = Some(RepMaxCdcParams {
                    min_chunk_size_bytes: 256,
                    horizon_size_bytes: 2048,
                });
                cfg.split_blob_support = true;
                cfg.splice_blob_support = true;
            });
            let mut c = client_for(&s, false);
            c.cfg.cache_chunking = true;
            c.cfg.cache_chunking_function = function;
            let data: Vec<_> = (0..16_001).map(|i| (i % 251) as u8).collect();
            let d = c.cfg.digest_fn.digest(&data);
            let blobs = BTreeMap::from([(d.clone(), BlobSource::Bytes(data.clone()))]);
            c.upload_blobs(std::slice::from_ref(&d), &blobs, &meta())
                .unwrap();
            assert_eq!(s.request_count("SpliceBlob"), 1);
            let writes = s.cas_write_count();
            assert!(writes > 1);
            c.upload_blobs(std::slice::from_ref(&d), &blobs, &meta())
                .unwrap();
            assert_eq!(
                s.cas_write_count(),
                writes,
                "existing chunks must be reused"
            );
            assert_eq!(c.download_blob(&d, &meta()).unwrap(), data);
            assert_eq!(s.request_count("SplitBlob"), 1);
        }
    }

    #[test]
    fn chunked_cas_unimplemented_falls_back_and_disables_rpc() {
        let s = FakeReapiServer::new();
        s.configure(|cfg| {
            cfg.fast_cdc_2020_params = Some(FastCdc2020Params {
                avg_chunk_size_bytes: 1024,
                seed: 0,
            });
            cfg.split_blob_support = true;
            cfg.splice_blob_support = true;
        });
        let mut c = client_for(&s, false);
        c.cfg.cache_chunking = true;
        let data = vec![42; 8192];
        let d = c.cfg.digest_fn.digest(&data);
        let blobs = BTreeMap::from([(d.clone(), BlobSource::Bytes(data.clone()))]);
        s.inject_fault(
            "SpliceBlob",
            GrpcStatus::new(code::UNIMPLEMENTED, "legacy server"),
        );
        c.upload_blobs(std::slice::from_ref(&d), &blobs, &meta())
            .unwrap();
        c.upload_blobs(std::slice::from_ref(&d), &blobs, &meta())
            .unwrap();
        assert_eq!(s.request_count("SpliceBlob"), 1);
        s.inject_fault(
            "SplitBlob",
            GrpcStatus::new(code::UNIMPLEMENTED, "legacy server"),
        );
        assert_eq!(c.download_blob(&d, &meta()).unwrap(), data);
        assert_eq!(c.download_blob(&d, &meta()).unwrap(), data);
        assert_eq!(s.request_count("SplitBlob"), 1);
    }

    #[test]
    fn chunking_not_negotiated_and_permission_errors_are_not_hidden() {
        let s = FakeReapiServer::new();
        let mut c = client_for(&s, false);
        c.cfg.cache_chunking = true;
        let data = vec![42; 8192];
        let d = s.put_blob(&data);
        assert_eq!(c.download_blob(&d, &meta()).unwrap(), data);
        assert_eq!(s.request_count("SplitBlob"), 0);
        s.configure(|cfg| {
            cfg.fast_cdc_2020_params = Some(FastCdc2020Params {
                avg_chunk_size_bytes: 1024,
                seed: 0,
            });
            cfg.split_blob_support = true;
        });
        let mut c = client_for(&s, false);
        c.cfg.cache_chunking = true;
        s.inject_fault(
            "SplitBlob",
            GrpcStatus::new(code::PERMISSION_DENIED, "denied"),
        );
        assert!(
            matches!(c.download_blob(&d, &meta()), Err(RemoteError::Grpc(e)) if e.code == code::PERMISSION_DENIED)
        );
    }

    #[test]
    fn chunked_download_rejects_invalid_manifests_and_corruption() {
        let s = FakeReapiServer::new();
        let data = vec![42; 8192];
        let d = s.put_blob(&data);
        s.configure(|cfg| {
            cfg.fast_cdc_2020_params = Some(FastCdc2020Params {
                avg_chunk_size_bytes: 1024,
                seed: 0,
            });
            cfg.split_blob_support = true;
            cfg.unary_responses.insert(
                format!("{CAS}SplitBlob"),
                SplitBlobResponse {
                    chunk_digests: vec![
                        Digest {
                            hash: d.hash.clone(),
                            size_bytes: i64::MAX,
                        },
                        d.clone(),
                    ],
                    chunking_function: chunking_function::FAST_CDC_2020,
                }
                .encode_to_vec(),
            );
        });
        let mut c = client_for(&s, false);
        c.cfg.cache_chunking = true;
        c.cfg.verify_downloads = false;
        assert!(
            matches!(c.download_blob(&d, &meta()), Err(RemoteError::Grpc(e)) if e.code == code::DATA_LOSS)
        );
        s.configure(|cfg| {
            cfg.unary_responses.insert(
                format!("{CAS}SplitBlob"),
                SplitBlobResponse {
                    chunk_digests: vec![d.clone()],
                    chunking_function: chunking_function::UNKNOWN,
                }
                .encode_to_vec(),
            );
            cfg.unary_responses.insert(
                format!("{BS}Read"),
                ReadResponse {
                    data: vec![43; 8192],
                }
                .encode_to_vec(),
            );
        });
        assert!(
            matches!(c.download_blob(&d, &meta()), Err(RemoteError::Grpc(e)) if e.code == code::DATA_LOSS)
        );
    }

    fn meta() -> ActionMeta {
        ActionMeta::default()
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn bytestream_upload_resumes_from_committed_size() {
        let s = FakeReapiServer::new();
        let c = client_for(&s, false);
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let d = c.cfg.digest_fn.digest(&data);
        s.fail_next_write_after(2 * WRITE_CHUNK + 5);
        c.write_blob_bytestream(&d, &data, &meta()).unwrap();
        assert_eq!(s.request_count("QueryWriteStatus"), 1);
        assert_eq!(s.request_count("Write"), 2);
        assert_eq!(c.find_missing_blobs(&[d], &meta()).unwrap().len(), 0);
    }

    #[test]
    fn bulk_transfer_aggregates_only_multiple_failures() {
        assert!(RemoteError::aggregate(Vec::new()).is_none());
        let one = RemoteError::aggregate(vec![RemoteError::Other("a".into())]).unwrap();
        assert!(matches!(one, RemoteError::Other(ref m) if m == "a"));
        let many = RemoteError::aggregate(vec![
            RemoteError::NotFound,
            RemoteError::Other("a".into()),
            RemoteError::Other("a".into()),
        ])
        .unwrap();
        assert_eq!(
            many.to_string(),
            "Multiple errors during bulk transfer:\na\nnot found in remote cache"
        );
        assert!(!many.is_cancelled_by_caller());
    }

    #[test]
    fn query_write_status_unimplemented_falls_back_to_full_rewrite() {
        let s = FakeReapiServer::new();
        s.disable_query_write_status();
        let c = client_for(&s, false);
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 241) as u8).collect();
        let d = c.cfg.digest_fn.digest(&data);
        s.fail_next_write_after(WRITE_CHUNK);
        c.write_blob_bytestream(&d, &data, &meta()).unwrap();
        assert!(c
            .query_write_status_disabled
            .load(std::sync::atomic::Ordering::Relaxed));
        assert!(c.find_missing_blobs(&[d], &meta()).unwrap().is_empty());
    }

    #[test]
    fn find_missing_blobs_dedups_and_splits_by_encoded_size() {
        let s = FakeReapiServer::new();
        let c = client_for(&s, false);
        let ds: Vec<Digest> = (0..3u8)
            .map(|i| c.cfg.digest_fn.digest(&[i, 1, 2]))
            .collect();
        let mut input = ds.clone();
        input.extend(ds.clone());
        let missing = c.find_missing_blobs(&input, &meta()).unwrap();
        assert_eq!(missing, ds);
        assert_eq!(s.request_count("FindMissingBlobs"), 1);
        let chunks = split_by_encoded_size(&ds, 2 * (ds[0].encode_to_vec().len() + 6));
        assert_eq!(
            chunks.iter().map(|c| c.len()).collect::<Vec<_>>(),
            vec![2, 1]
        );
    }

    #[test]
    fn action_cache_requests_inline_stdout_and_stderr() {
        let s = FakeReapiServer::new();
        let c = client_for(&s, false);
        let action = c.cfg.digest_fn.digest(b"action");
        s.put_action_result(&action, ActionResult::default());
        let files = vec!["out.txt".to_string()];
        assert!(c
            .get_action_result_inlined(&action, &files, &meta())
            .unwrap()
            .is_some());
        let request = s.last_get_action_result_request().unwrap();
        assert!(request.inline_stdout);
        assert!(request.inline_stderr);
        assert_eq!(request.inline_output_files, files);
    }

    #[test]
    fn capabilities_semver_deprecation_and_compatibility() {
        let s = FakeReapiServer::new();
        let c = client_for(&s, true);
        let caps = c.capabilities().unwrap();
        assert!(caps.execution_capabilities.as_ref().unwrap().exec_enabled);
        c.check_compatibility(true).unwrap();
        assert!(c.supports_output_paths());
        assert_eq!(c.max_batch_size(), 4 << 20);
        assert_eq!(s.request_count("GetCapabilities"), 1);
        c.capabilities().unwrap();
        assert_eq!(
            s.request_count("GetCapabilities"),
            1,
            "capabilities are cached per channel"
        );

        // Server speaking 2.1..2.11 (having dropped 2.0) IS supported!
        let s_21 = FakeReapiServer::new();
        s_21.configure(|c| {
            c.low_api_version = SemVer {
                major: 2,
                minor: 1,
                patch: 0,
                prerelease: String::new(),
            };
            c.high_api_version = SemVer {
                major: 2,
                minor: 11,
                patch: 0,
                prerelease: String::new(),
            };
        });
        assert!(client_for(&s_21, false).check_compatibility(false).is_ok());

        // Missing low/high API versions default to 0.0.0 -> unsupported!
        let s_empty = FakeReapiServer::new();
        s_empty.configure(|c| c.omit_api_versions = true);
        assert!(client_for(&s_empty, false)
            .check_compatibility(false)
            .is_err());

        // Missing action_cache_update_capabilities defaults to read-only (false) + warning!
        let s_ro = FakeReapiServer::new();
        s_ro.configure(|c| c.omit_update_capabilities = true);
        let c_ro = client_for(&s_ro, false);
        c_ro.check_compatibility(false).unwrap();
        assert!(!c_ro.remote_cache_supports_update());
        assert_eq!(c_ro.take_warnings().len(), 1);

        let s2 = FakeReapiServer::new();
        s2.configure(|c| c.exec_enabled = false);
        assert!(client_for(&s2, true).check_compatibility(true).is_err());
        let s3 = FakeReapiServer::new();
        s3.configure(|c| c.advertise_digest_functions = vec![digest_function::BLAKE3]);
        let e = client_for(&s3, false)
            .check_compatibility(false)
            .unwrap_err();
        assert!(e.to_string().contains("digest function"));
        let s4 = FakeReapiServer::new();
        s4.configure(|c| {
            c.high_api_version = SemVer {
                major: 2,
                minor: 0,
                ..Default::default()
            }
        });
        assert!(!client_for(&s4, false).supports_output_paths());
    }

    #[test]
    fn cas_roundtrip_batch_bytestream_and_zstd_compressed_blobs() {
        let s = FakeReapiServer::new();
        s.configure(|c| {
            c.max_batch_total_size_bytes = 1000;
            c.read_chunk = 100;
        });
        let mut c = client_for(&s, false);
        c.cfg.cache_compression = true;
        c.cfg.compression_threshold = 10;
        c.check_compatibility(false).unwrap();

        let small = b"small compressible blob small compressible blob".to_vec();
        let big: Vec<u8> = (0..200_000u32).map(|i| (i / 16 % 256) as u8).collect();
        let mut blobs = BTreeMap::new();
        let sd = c.cfg.digest_fn.digest(&small);
        let bd = c.cfg.digest_fn.digest(&big);
        blobs.insert(sd.clone(), BlobSource::Bytes(small.clone()));
        blobs.insert(bd.clone(), BlobSource::Bytes(big.clone()));
        assert_eq!(c.ensure_blobs_present(&blobs, &meta()).unwrap(), 2);
        assert_eq!(s.request_count("BatchUpdateBlobs"), 1);
        assert_eq!(s.request_count("ByteStream/Write"), 1);
        assert_eq!(s.compressed_bytestream_writes(), 1);
        assert_eq!(s.get_blob(&bd).unwrap(), big);
        // Second time: tracked in present set -> zero FindMissingBlobs and zero writes!
        let writes = s.cas_write_count();
        assert_eq!(c.ensure_blobs_present(&blobs, &meta()).unwrap(), 0);
        assert_eq!(s.cas_write_count(), writes);
        assert_eq!(c.download_blob(&bd, &meta()).unwrap(), big);
        assert_eq!(s.compressed_bytestream_reads(), 1);
        assert_eq!(c.download_blob(&sd, &meta()).unwrap(), small);
        let m = c
            .batch_read_blobs(std::slice::from_ref(&sd), &meta())
            .unwrap();
        assert_eq!(m[&sd], small);
        // Missing blob -> NotFound.
        let nd = c.cfg.digest_fn.digest(b"never uploaded");
        assert!(matches!(
            c.download_blob(&nd, &meta()),
            Err(RemoteError::NotFound)
        ));
        // Empty blob needs no round trip.
        assert!(c
            .download_blob(&c.cfg.digest_fn.digest(b""), &meta())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn bytestream_resource_names_and_instance() {
        let s = FakeReapiServer::new();
        let mut c = client_for(&s, false);
        c.cfg.instance_name = "projects/x/instances/y".into();
        let d = Digest {
            hash: "ab".repeat(32),
            size_bytes: 5,
        };
        assert_eq!(
            c.read_resource_name(&d),
            format!("projects/x/instances/y/blobs/{}/5", d.hash)
        );
        assert_eq!(
            c.read_resource_name_ext(&d, true),
            format!("projects/x/instances/y/compressed-blobs/zstd/{}/5", d.hash)
        );
        assert_eq!(
            c.write_resource_name("u", &d),
            format!("projects/x/instances/y/uploads/u/blobs/{}/5", d.hash)
        );
        // MD5 is old-style in Bazel: NO /md5/ segment!
        c.cfg.digest_fn = DigestFn::Md5;
        assert_eq!(
            c.read_resource_name(&d),
            format!("projects/x/instances/y/blobs/{}/5", d.hash)
        );
        // BLAKE3 (> 7) includes /blake3/ segment!
        c.cfg.digest_fn = DigestFn::Blake3;
        c.cfg.instance_name.clear();
        assert!(c.read_resource_name(&d).starts_with("blobs/blake3/"));
        assert!(c
            .read_resource_name_ext(&d, true)
            .starts_with("compressed-blobs/zstd/blake3/"));
    }

    #[test]
    fn action_cache_get_update() {
        let s = FakeReapiServer::new();
        let c = client_for(&s, false);
        let ad = c.cfg.digest_fn.digest(b"action");
        assert!(c.get_action_result(&ad, &meta()).unwrap().is_none());
        let ar = ActionResult {
            exit_code: 0,
            stdout_raw: b"out".to_vec(),
            ..Default::default()
        };
        c.update_action_result(&ad, &ar, &meta()).unwrap();
        assert_eq!(c.get_action_result(&ad, &meta()).unwrap().unwrap(), ar);
        s.configure(|c| c.update_enabled = false);
        assert!(c.update_action_result(&ad, &ar, &meta()).is_err());
    }

    #[test]
    fn get_tree_with_pagination() {
        let s = FakeReapiServer::new();
        s.configure(|c| c.get_tree_page_size = 1);
        let c = client_for(&s, false);
        let comp = crate::merkle::MerkleTreeComputer::new(DigestFn::Sha256);
        let t = comp
            .build(&[
                crate::merkle::MerkleInput::bytes("a/b/c.txt", b"c".to_vec(), false),
                crate::merkle::MerkleInput::bytes("a/d.txt", b"d".to_vec(), false),
            ])
            .unwrap();
        c.ensure_blobs_present(&t.blobs, &meta()).unwrap();
        let tree = c.fetch_tree(&t.root_digest, &meta()).unwrap();
        assert!(
            s.request_count("GetTree") >= 3,
            "pagination issued multiple requests"
        );
        let entries = crate::merkle::flatten_tree(&tree, DigestFn::Sha256).unwrap();
        assert!(entries.iter().any(
            |e| matches!(e, crate::merkle::TreeEntry::File { path, .. } if path == "a/b/c.txt")
        ));
        assert_eq!(tree.root.unwrap(), t.root);
    }

    #[test]
    fn get_tree_streams_multiple_responses_per_call_and_paginates() {
        let s = FakeReapiServer::new();
        // Single RPC stream yielding multiple GetTreeResponse frames (no next_page_token).
        s.configure(|c| {
            c.get_tree_stream_batch_size = 1;
            c.get_tree_page_size = 0;
        });
        let c = client_for(&s, false);
        let comp = crate::merkle::MerkleTreeComputer::new(DigestFn::Sha256);
        let t = comp
            .build(&[
                crate::merkle::MerkleInput::bytes("a/b/c.txt", b"c".to_vec(), false),
                crate::merkle::MerkleInput::bytes("a/d/e.txt", b"e".to_vec(), false),
                crate::merkle::MerkleInput::bytes("f.txt", b"f".to_vec(), false),
            ])
            .unwrap();
        c.ensure_blobs_present(&t.blobs, &meta()).unwrap();
        let tree = c.fetch_tree(&t.root_digest, &meta()).unwrap();
        assert_eq!(
            s.request_count("GetTree"),
            1,
            "single server-streaming RPC delivered all directories across multiple frames"
        );
        assert_eq!(tree.root.as_ref().unwrap(), &t.root);
        let entries = crate::merkle::flatten_tree(&tree, DigestFn::Sha256).unwrap();
        let file_count = entries
            .iter()
            .filter(|e| matches!(e, crate::merkle::TreeEntry::File { .. }))
            .count();
        assert_eq!(file_count, 3);
        assert_eq!(tree.children.len(), 3);

        // Combined multi-frame streaming + next_page_token pagination + transient retry.
        s.configure(|c| {
            c.get_tree_stream_batch_size = 1;
            c.get_tree_page_size = 2;
        });
        s.inject_fault("GetTree", GrpcStatus::new(code::UNAVAILABLE, "flaky"));
        let tree2 = c.fetch_tree(&t.root_digest, &meta()).unwrap();
        assert!(
            s.request_count("GetTree") >= 4,
            "multi-frame streaming combined with next_page_token pagination and retry"
        );
        let entries2 = crate::merkle::flatten_tree(&tree2, DigestFn::Sha256).unwrap();
        assert_eq!(entries2, entries);
    }

    #[test]
    fn retries_transient_errors_but_not_permanent_ones() {
        let s = FakeReapiServer::new();
        let c = client_for(&s, false);
        s.inject_fault(
            "FindMissingBlobs",
            GrpcStatus::new(code::UNAVAILABLE, "flaky"),
        );
        s.inject_fault("FindMissingBlobs", GrpcStatus::new(code::ABORTED, "flaky"));
        let d = c.cfg.digest_fn.digest(b"zz");
        assert_eq!(
            c.find_missing_blobs(std::slice::from_ref(&d), &meta())
                .unwrap(),
            vec![d.clone()]
        );
        assert_eq!(s.request_count("FindMissingBlobs"), 3);
        s.inject_fault(
            "FindMissingBlobs",
            GrpcStatus::new(code::PERMISSION_DENIED, "no"),
        );
        let e = c.find_missing_blobs(&[d], &meta()).unwrap_err();
        assert!(matches!(e, RemoteError::Grpc(ref g) if g.code == code::PERMISSION_DENIED));
        assert_eq!(s.request_count("FindMissingBlobs"), 4);
    }

    #[test]
    fn execute_streams_operations_resumes_wait_execution_and_never_retries_action_timeout() {
        let s = FakeReapiServer::new();
        s.configure(|c| c.drop_execute_stream_after_first_op = true);
        s.set_executor(|ctx| {
            let out = ctx.server.put_blob(b"built");
            Ok(ActionResult {
                exit_code: 0,
                output_files: vec![OutputFile {
                    path: "out.txt".into(),
                    digest: Some(out),
                    ..Default::default()
                }],
                stdout_raw: ctx.command.arguments.join(" ").into_bytes(),
                ..Default::default()
            })
        });
        let c = client_for(&s, true);
        let cmd = Command {
            arguments: vec!["tool".into(), "arg".into()],
            output_paths: vec!["out.txt".into()],
            ..Default::default()
        };
        let cb = cmd.encode_to_vec();
        let cd = c.cfg.digest_fn.digest(&cb);
        let root = s.put_blob(b"");
        s.put_blob(&cb);
        let action = Action {
            command_digest: Some(cd),
            input_root_digest: Some(root),
            ..Default::default()
        };
        let ab = action.encode_to_vec();
        let ad = c.cfg.digest_fn.digest(&ab);
        s.put_blob(&ab);

        let mut stages = Vec::new();
        let resp = c
            .execute(&ad, true, &meta(), &mut |st| stages.push(st))
            .unwrap();
        assert_eq!(resp.result.unwrap().stdout_raw, b"tool arg");
        assert!(s.request_count("WaitExecution") >= 1);

        // Clean EOF on initial Execute with zero operations fails immediately without retrying!
        let s_eof = FakeReapiServer::new();
        s_eof.configure(|c| c.clean_eof_without_op = true);
        let c_eof = client_for(&s_eof, true);
        assert!(c_eof.execute(&ad, true, &meta(), &mut |_| {}).is_err());
        assert_eq!(s_eof.request_count("Execute"), 1);

        // Action timeout (ExecuteResponse.status == DEADLINE_EXCEEDED) is NEVER retried!
        let s_to = FakeReapiServer::new();
        s_to.set_executor(|_| Err(GrpcStatus::new(code::DEADLINE_EXCEEDED, "timed out")));
        let d_root = s_to.put_blob(b"");
        let cmd_b = cmd.encode_to_vec();
        let cmd_d = DigestFn::Sha256.digest(&cmd_b);
        s_to.put_blob(&cmd_b);
        let act2 = Action {
            command_digest: Some(cmd_d),
            input_root_digest: Some(d_root),
            ..Default::default()
        };
        let act2_b = act2.encode_to_vec();
        let act2_d = DigestFn::Sha256.digest(&act2_b);
        s_to.put_blob(&act2_b);
        let c_to = client_for(&s_to, true);
        let err = c_to
            .execute(&act2_d, true, &meta(), &mut |_| {})
            .unwrap_err();
        assert!(matches!(err, RemoteError::ActionTimeout(_)));
        assert_eq!(s_to.executions(), 1);
    }
}
