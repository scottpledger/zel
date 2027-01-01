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

//! Core Bazel utilities (`ExitCode`, `DetailedExitCode`, `Os`, `Clock`, `Md5`, `Sha256`).

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zel_proto::failure_details::FailureDetail;

/// The Bazel release whose behavior Zel emulates (the spec is the Bazel 9.3.2 source tree).
/// Bazel semantic version checks (`native.bazel_version`, Bzlmod `bazel_compatibility`,
/// `.bazelrc` `try-import-if-bazel-version`, BEP `build_tool_version`, and `.bazelversion`
/// compatibility matching) always use this in-repo version, independent of Zel's own release
/// label (`ZEL_EMBED_LABEL`, e.g., `0.2.0`) and not overridable via environment variables.
pub const BAZEL_COMPAT_VERSION: &str = "9.3.2";
/// `BlazeVersionInfo.getReleaseName()` of [`BAZEL_COMPAT_VERSION`].
pub const BAZEL_COMPAT_RELEASE_NAME: &str = "release 9.3.2";

/// Returns [`BAZEL_COMPAT_VERSION`], the fixed in-repo Bazel version that this build of Zel
/// emulates (not overridable via environment variables).
pub fn default_bazel_version() -> String {
    BAZEL_COMPAT_VERSION.to_string()
}

pub mod action_env;
pub mod blocking;
pub mod cancel;
pub mod classfile;
pub mod compact_map;
pub mod deflate;
pub mod field_key;
pub mod file_type;
pub mod ijar;
pub mod interner;
pub mod invalid_value;
pub mod jar;
pub mod java_regex;
pub mod json;
pub mod param_escaper;
pub mod percent;
pub mod phase_timing;
pub mod resource_converter;
pub mod scratch;
pub mod serialization;
pub mod shared_map;
pub mod shared_vec;
pub mod shell_escaper;
pub mod singlejar;
pub mod spawn_status;
pub mod spellcheck;
pub mod terminal;
pub mod zip;
pub mod zstd;

/// Exit codes shared by Bazel client and server, matching `ExitCode.java`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExitCode {
    pub code: i32,
    pub name: &'static str,
    pub infrastructure_failure: bool,
}

impl ExitCode {
    pub const SUCCESS: Self = Self::new(0, "SUCCESS", false);
    pub const BUILD_FAILURE: Self = Self::new(1, "BUILD_FAILURE", false);
    pub const PARSING_FAILURE: Self = Self::new(1, "PARSING_FAILURE", false);
    pub const COMMAND_LINE_ERROR: Self = Self::new(2, "COMMAND_LINE_ERROR", false);
    pub const TESTS_FAILED: Self = Self::new(3, "TESTS_FAILED", false);
    pub const PARTIAL_ANALYSIS_FAILURE: Self = Self::new(3, "PARTIAL_ANALYSIS_FAILURE", false);
    pub const NO_TESTS_FOUND: Self = Self::new(4, "NO_TESTS_FOUND", false);
    pub const RUN_FAILURE: Self = Self::new(6, "RUN_FAILURE", false);
    pub const ANALYSIS_FAILURE: Self = Self::new(7, "ANALYSIS_FAILURE", false);
    pub const INTERRUPTED: Self = Self::new(8, "INTERRUPTED", false);
    pub const LOCK_HELD_NOBLOCK_FOR_LOCK: Self = Self::new(9, "LOCK_HELD_NOBLOCK_FOR_LOCK", false);
    pub const REMOTE_ENVIRONMENTAL_ERROR: Self = Self::new(32, "REMOTE_ENVIRONMENTAL_ERROR", true);
    pub const OOM_ERROR: Self = Self::new(33, "OOM_ERROR", true);
    pub const REMOTE_ERROR: Self = Self::new(34, "REMOTE_ERROR", true);
    pub const LOCAL_ENVIRONMENTAL_ERROR: Self = Self::new(36, "LOCAL_ENVIRONMENTAL_ERROR", true);
    pub const BLAZE_INTERNAL_ERROR: Self = Self::new(37, "BLAZE_INTERNAL_ERROR", true);
    pub const PUBLISH_ERROR: Self = Self::new(38, "PUBLISH_ERROR", true);
    pub const REMOTE_CACHE_EVICTED: Self = Self::new(39, "REMOTE_CACHE_EVICTED", true);
    /// `TRANSIENT_BUILD_EVENT_SERVICE_UPLOAD_ERROR` in `ExitCode.java` (name `PUBLISH_ERROR`).
    pub const TRANSIENT_BUILD_EVENT_SERVICE_UPLOAD_ERROR: Self = Self::PUBLISH_ERROR;
    pub const PERSISTENT_BUILD_EVENT_SERVICE_UPLOAD_ERROR: Self =
        Self::new(45, "PERSISTENT_BUILD_EVENT_SERVICE_UPLOAD_ERROR", false);
    pub const EXTERNAL_DEPS_ERROR: Self = Self::new(48, "EXTERNAL_DEPS_ERROR", false);

    pub const fn new(code: i32, name: &'static str, infrastructure_failure: bool) -> Self {
        Self {
            code,
            name,
            infrastructure_failure,
        }
    }

    pub const fn numeric_exit_code(&self) -> i32 {
        self.code
    }

    pub const fn is_infrastructure_failure(&self) -> bool {
        self.infrastructure_failure
    }

    /// Every *registered* exit code (`ExitCode.values()`); excludes `PARSING_FAILURE` and
    /// `PARTIAL_ANALYSIS_FAILURE`, which duplicate numeric codes and are unregistered in Java.
    pub fn values() -> &'static [ExitCode] {
        &[
            Self::SUCCESS,
            Self::BUILD_FAILURE,
            Self::COMMAND_LINE_ERROR,
            Self::TESTS_FAILED,
            Self::NO_TESTS_FOUND,
            Self::RUN_FAILURE,
            Self::ANALYSIS_FAILURE,
            Self::INTERRUPTED,
            Self::LOCK_HELD_NOBLOCK_FOR_LOCK,
            Self::REMOTE_ENVIRONMENTAL_ERROR,
            Self::OOM_ERROR,
            Self::REMOTE_ERROR,
            Self::LOCAL_ENVIRONMENTAL_ERROR,
            Self::BLAZE_INTERNAL_ERROR,
            Self::TRANSIENT_BUILD_EVENT_SERVICE_UPLOAD_ERROR,
            Self::REMOTE_CACHE_EVICTED,
            Self::PERSISTENT_BUILD_EVENT_SERVICE_UPLOAD_ERROR,
            Self::EXTERNAL_DEPS_ERROR,
        ]
    }

    /// `ExitCode.forCode(int)`: only registered codes are returned.
    pub fn for_code(code: i32) -> Option<ExitCode> {
        Self::values().iter().copied().find(|c| c.code == code)
    }

    /// Maps a numeric code to the best-known `ExitCode`, falling back to an anonymous one.
    pub fn from_numeric(code: i32) -> ExitCode {
        Self::for_code(code).unwrap_or(ExitCode::new(code, "UNKNOWN", false))
    }
}

impl fmt::Display for ExitCode {
    /// Java's `ExitCode.toString()` is the bare name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)
    }
}

/// Combines an [`ExitCode`] with an optional [`FailureDetail`] proto message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailedExitCode {
    pub exit_code: ExitCode,
    pub failure_detail: Option<FailureDetail>,
}

impl DetailedExitCode {
    pub const fn success() -> Self {
        Self {
            exit_code: ExitCode::SUCCESS,
            failure_detail: None,
        }
    }

    pub fn of(exit_code: ExitCode, failure_detail: FailureDetail) -> Self {
        Self {
            exit_code,
            failure_detail: Some(failure_detail),
        }
    }

    pub fn from_exit_code(exit_code: ExitCode) -> Self {
        Self {
            exit_code,
            failure_detail: None,
        }
    }

    pub fn is_success(&self) -> bool {
        self.exit_code == ExitCode::SUCCESS
    }

    /// `DetailedExitCode.of(FailureDetail)`: derives the exit code from the detail's metadata.
    /// Returns `None` if the detail has no category/known code.
    pub fn of_detail(failure_detail: FailureDetail) -> Option<Self> {
        let n = failure_detail.exit_code()?;
        Some(Self {
            exit_code: ExitCode::from_numeric(n),
            failure_detail: Some(failure_detail),
        })
    }

    /// Priority per `DetailedExitCodeComparator.getPriority`: infrastructure (4) > ordinary (2) >
    /// null (0), +1 when a failure detail is attached.
    pub fn priority(code: Option<&DetailedExitCode>) -> i32 {
        match code {
            None => 0,
            Some(c) => {
                (if c.exit_code.infrastructure_failure {
                    4
                } else {
                    2
                }) + i32::from(c.failure_detail.is_some())
            }
        }
    }

    /// `chooseMoreImportantWithFirstIfTie`.
    pub fn choose_more_important(
        first: Option<DetailedExitCode>,
        second: Option<DetailedExitCode>,
    ) -> Option<DetailedExitCode> {
        if Self::priority(first.as_ref()) >= Self::priority(second.as_ref()) {
            first
        } else {
            second
        }
    }

    /// Serialized `FailureDetail` proto for `--failure_detail_out` / `failure_detail.rawproto`.
    pub fn failure_detail_rawproto(&self) -> Option<Vec<u8>> {
        self.failure_detail
            .as_ref()
            .map(FailureDetail::encode_to_vec)
    }
}

/// Host operating system enumeration matching `com.google.devtools.build.lib.util.OS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Os {
    Darwin,
    Linux,
    Windows,
    FreeBsd,
    OpenBsd,
    Unknown,
}

impl Os {
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Darwin
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "freebsd") {
            Self::FreeBsd
        } else if cfg!(target_os = "openbsd") {
            Self::OpenBsd
        } else {
            Self::Unknown
        }
    }

    pub const fn canonical_name(&self) -> &'static str {
        match self {
            Self::Darwin => "osx",
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::FreeBsd => "freebsd",
            Self::OpenBsd => "openbsd",
            Self::Unknown => "unknown",
        }
    }
}

/// Abstract clock interface matching `com.google.devtools.build.lib.clock.Clock`.
pub trait Clock: Send + Sync {
    fn current_time_millis(&self) -> u64;
    fn nano_time(&self) -> u128;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct JavaClock;

impl Clock for JavaClock {
    fn current_time_millis(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis() as u64
    }

    fn nano_time(&self) -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_nanos()
    }
}

/// RFC 1321 MD5 (used by Bazel for `$OUTPUT_BASE` directory names and `Fingerprint`), backed by
/// the RustCrypto `md-5` crate.
pub mod md5 {
    use ::md5::Digest;

    pub fn digest(data: &[u8]) -> [u8; 16] {
        ::md5::Md5::digest(data).into()
    }

    pub fn hex_digest(data: &[u8]) -> String {
        super::to_hex(&digest(data))
    }
}

/// FIPS 180-4 SHA-1 (git object ids, gitsha1 checksums), backed by the RustCrypto `sha1` crate.
pub mod sha1 {
    use ::sha1::Digest;

    pub fn digest(data: &[u8]) -> [u8; 20] {
        ::sha1::Sha1::digest(data).into()
    }

    pub fn hex_digest(data: &[u8]) -> String {
        super::to_hex(&digest(data))
    }
}

/// SHA-256 for content digests and action caching, backed by the RustCrypto `sha2` crate
/// (pure Rust; uses SHA-NI / ARMv8 SHA2 instructions when the CPU supports them).
pub mod sha256 {
    #[cfg(not(target_os = "macos"))]
    use sha2::Digest;

    /// Streaming SHA-256 hasher for large artifacts and logs without buffering whole files.
    #[cfg(not(target_os = "macos"))]
    #[derive(Clone, Default)]
    pub struct Hasher(sha2::Sha256);

    #[cfg(not(target_os = "macos"))]
    impl Hasher {
        pub fn new() -> Self {
            Self(sha2::Sha256::new())
        }

        pub fn update(&mut self, data: &[u8]) {
            self.0.update(data);
        }

        pub fn finish(self) -> [u8; 32] {
            self.0.finalize().into()
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn digest(data: &[u8]) -> [u8; 32] {
        sha2::Sha256::digest(data).into()
    }

    /// macOS: the system's CommonCrypto (always linked through libSystem), which uses the CPU's
    /// SHA-256 instructions. The `sha2` crate only does on aarch64 with its `asm` feature, which
    /// pulls in an assembler build dependency; without it Apple Silicon hashes at about a third
    /// of the speed.
    #[cfg(target_os = "macos")]
    mod common_crypto {
        use std::os::raw::{c_int, c_void};

        /// `CC_SHA256_CTX`.
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct Ctx {
            count: [u32; 2],
            hash: [u32; 8],
            wbuf: [u32; 16],
        }

        extern "C" {
            fn CC_SHA256_Init(c: *mut Ctx) -> c_int;
            fn CC_SHA256_Update(c: *mut Ctx, data: *const c_void, len: u32) -> c_int;
            fn CC_SHA256_Final(md: *mut u8, c: *mut Ctx) -> c_int;
        }

        impl Ctx {
            pub fn new() -> Self {
                let mut c = Ctx {
                    count: [0; 2],
                    hash: [0; 8],
                    wbuf: [0; 16],
                };
                // SAFETY: `c` is a valid, writable `CC_SHA256_CTX`.
                unsafe { CC_SHA256_Init(&mut c) };
                c
            }

            pub fn update(&mut self, data: &[u8]) {
                // `CC_LONG` is 32 bits wide.
                for chunk in data.chunks(1 << 30) {
                    // SAFETY: the pointer and length describe `chunk`; `self` was initialised.
                    unsafe { CC_SHA256_Update(self, chunk.as_ptr().cast(), chunk.len() as u32) };
                }
            }

            pub fn finish(mut self) -> [u8; 32] {
                let mut out = [0u8; 32];
                // SAFETY: `out` has the 32 bytes `CC_SHA256_Final` writes; `self` was initialised.
                unsafe { CC_SHA256_Final(out.as_mut_ptr(), &mut self) };
                out
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[derive(Clone)]
    pub struct Hasher(common_crypto::Ctx);

    #[cfg(target_os = "macos")]
    impl Default for Hasher {
        fn default() -> Self {
            Self::new()
        }
    }

    #[cfg(target_os = "macos")]
    impl Hasher {
        pub fn new() -> Self {
            Self(common_crypto::Ctx::new())
        }

        pub fn update(&mut self, data: &[u8]) {
            self.0.update(data);
        }

        pub fn finish(self) -> [u8; 32] {
            self.0.finish()
        }
    }

    #[cfg(target_os = "macos")]
    pub fn digest(data: &[u8]) -> [u8; 32] {
        let mut h = Hasher::new();
        h.update(data);
        h.finish()
    }

    impl Hasher {
        pub fn finish_hex(self) -> String {
            super::to_hex(&self.finish())
        }
    }

    pub fn hex_digest(data: &[u8]) -> String {
        super::to_hex(&digest(data))
    }

    /// REAPI SHA256TREE: SHA-256 leaves and domain-separated, unpadded parent blocks.
    pub fn tree_digest(data: &[u8]) -> [u8; 32] {
        if data.len() <= 1024 {
            return digest(data);
        }
        let split = 1usize << (usize::BITS - 1 - (data.len() - 1).leading_zeros());
        let mut block = [0u8; 64];
        block[..32].copy_from_slice(&tree_digest(&data[..split]));
        block[32..].copy_from_slice(&tree_digest(&data[split..]));
        let initial = [
            0xcbbb9d5du32,
            0x629a292a,
            0x9159015a,
            0x152fecd8,
            0x67332667,
            0x8eb44a87,
            0xdb0c2e0d,
            0x47b5481d,
        ];
        let mut state = initial;
        sha2::compress256(&mut state, &[block.into()]);
        let mut out = [0u8; 32];
        for (i, word) in state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.wrapping_sub(initial[i]).to_be_bytes());
        }
        out
    }

    /// Streams a regular file on disk in 64 KiB chunks, returning `(byte_length, sha256_hex)`.
    /// Rejects directories and non-regular files.
    pub fn hash_file(path: &std::path::Path) -> std::io::Result<(u64, String)> {
        use std::io::Read;
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let mut f = std::fs::File::open(path)?;
        let mut hasher = Hasher::new();
        let mut buf = [0u8; 65536];
        let mut total = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            total += n as u64;
        }
        Ok((total, hasher.finish_hex()))
    }
}

pub fn to_hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

/// Decodes hex (either case); `None` on odd length or a non-hex digit.
pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    hex::decode(s).ok()
}

/// Standard-alphabet base64 with `=` padding.
pub fn base64_encode(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// Lenient base64 decoder: accepts the standard or URL-safe alphabet (even
/// mixed), with or without trailing `=` padding, and non-canonical trailing bits.
pub fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
    use base64::Engine as _;
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_encode_padding(false)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone)
            .with_decode_allow_trailing_bits(true),
    );
    let normalized: Vec<u8> = s
        .trim_end_matches('=')
        .bytes()
        .map(|c| match c {
            b'-' => b'+',
            b'_' => b'/',
            c => c,
        })
        .collect();
    LENIENT.decode(&normalized).map_err(|e| match e {
        base64::DecodeError::InvalidByte(_, c) => {
            format!("invalid base64 character '{}'", c as char)
        }
        _ => "invalid base64 length".to_string(),
    })
}

/// Generates a standard RFC 4122 version-4 UUID string (`xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx`).
pub fn uuid_v4() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let mut seed = Vec::with_capacity(32);
    seed.extend_from_slice(&nanos.to_le_bytes());
    seed.extend_from_slice(&pid.to_le_bytes());
    seed.extend_from_slice(&seq.to_le_bytes());
    let mut b = sha256::digest(&seed);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{}-{}-{}-{}-{}",
        to_hex(&b[0..4]),
        to_hex(&b[4..6]),
        to_hex(&b[6..8]),
        to_hex(&b[8..10]),
        to_hex(&b[10..16]),
    )
}

/// FIPS 180-4 SHA-384 and SHA-512, backed by the RustCrypto `sha2` crate.
pub mod sha512 {
    use sha2::Digest;

    pub fn digest(data: &[u8]) -> [u8; 64] {
        sha2::Sha512::digest(data).into()
    }

    pub fn digest384(data: &[u8]) -> [u8; 48] {
        sha2::Sha384::digest(data).into()
    }

    pub fn hex_digest(data: &[u8]) -> String {
        super::to_hex(&digest(data))
    }

    pub fn hex_digest384(data: &[u8]) -> String {
        super::to_hex(&digest384(data))
    }
}

/// BLAKE3 (pure-Rust build of the reference `blake3` crate; no C or assembly).
pub mod blake3 {
    pub fn digest(data: &[u8]) -> [u8; 32] {
        ::blake3::hash(data).into()
    }

    pub fn hex_digest(data: &[u8]) -> String {
        super::to_hex(&digest(data))
    }
}

/// Incremental fingerprint builder matching `com.google.devtools.build.lib.util.Fingerprint`.
#[derive(Debug, Clone, Default)]
pub struct Fingerprint {
    buffer: Vec<u8>,
}

impl Fingerprint {
    pub fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    pub fn add_bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.buffer
            .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        self.buffer.extend_from_slice(bytes);
        self
    }

    pub fn add_str(&mut self, s: &str) -> &mut Self {
        self.add_bytes(s.as_bytes())
    }

    pub fn add_bool(&mut self, b: bool) -> &mut Self {
        self.buffer.push(u8::from(b));
        self
    }

    pub fn add_i32(&mut self, v: i32) -> &mut Self {
        self.buffer.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn add_u64(&mut self, v: u64) -> &mut Self {
        self.buffer.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn add_strings<I, S>(&mut self, iter: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let items: Vec<S> = iter.into_iter().collect();
        self.add_i32(items.len() as i32);
        for item in items {
            self.add_str(item.as_ref());
        }
        self
    }

    /// `Fingerprint.addStringMap`: the entry count followed by each key and value.
    pub fn add_string_map<'a, I>(&mut self, map: I) -> &mut Self
    where
        I: IntoIterator<Item = (&'a String, &'a String)>,
        I::IntoIter: ExactSizeIterator,
    {
        let it = map.into_iter();
        self.add_i32(it.len() as i32);
        for (k, v) in it {
            self.add_str(k);
            self.add_str(v);
        }
        self
    }

    pub fn digest_and_reset(&mut self) -> [u8; 32] {
        let d = sha256::digest(&self.buffer);
        self.buffer.clear();
        d
    }

    pub fn hex_digest_and_reset(&mut self) -> String {
        to_hex(&self.digest_and_reset())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip_and_edges() {
        assert_eq!(to_hex(&[0, 0xab, 0xff]), "00abff");
        assert_eq!(from_hex("00ABff").unwrap(), vec![0, 0xab, 0xff]);
        assert_eq!(from_hex(""), Some(vec![]));
        assert!(from_hex("abc").is_none());
        assert!(from_hex("zz").is_none());
    }

    #[test]
    fn base64_lenient_decode_semantics() {
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_decode("Zm9vYg==").unwrap(), b"foob");
        assert_eq!(base64_decode("Zm9vYg").unwrap(), b"foob");
        // URL-safe, mixed alphabets, unpadded.
        assert_eq!(
            base64_decode("-_-_").unwrap(),
            base64_decode("+/+/").unwrap()
        );
        assert_eq!(base64_decode("-/").unwrap(), base64_decode("+_").unwrap());
        // Non-canonical trailing bits are tolerated.
        assert_eq!(base64_decode("Zh").unwrap(), b"f");
        assert_eq!(base64_decode("").unwrap(), b"");
        assert_eq!(base64_decode("Z").unwrap_err(), "invalid base64 length");
        assert_eq!(
            base64_decode("Z$").unwrap_err(),
            "invalid base64 character '$'"
        );
        assert_eq!(
            base64_decode("Zm=9").unwrap_err(),
            "invalid base64 character '='"
        );
    }

    #[test]
    fn test_md5_test_vectors() {
        assert_eq!(md5::hex_digest(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5::hex_digest(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5::hex_digest(b"The quick brown fox jumps over the lazy dog"),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
    }

    #[test]
    fn test_sha256_test_vectors() {
        assert_eq!(
            sha256::hex_digest(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256::hex_digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn test_sha1_test_vectors() {
        assert_eq!(
            sha1::hex_digest(b""),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            sha1::hex_digest(b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            sha1::hex_digest(b"The quick brown fox jumps over the lazy dog"),
            "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12"
        );
    }

    #[test]
    fn test_sha256_streaming_and_hash_file() {
        for len in [0usize, 1, 55, 56, 57, 63, 64, 65, 130_000] {
            let data: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
                .collect();
            let mut h = sha256::Hasher::new();
            for chunk in data.chunks(17) {
                h.update(chunk);
            }
            assert_eq!(h.finish_hex(), sha256::hex_digest(&data), "len={len}");
        }
        let dir = std::env::temp_dir().join(format!("zel-sha256-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("payload.bin");
        let payload = b"streaming sha256 verification payload";
        std::fs::write(&file, payload).unwrap();
        let (sz, hex) = sha256::hash_file(&file).unwrap();
        assert_eq!(sz, payload.len() as u64);
        assert_eq!(hex, sha256::hex_digest(payload));
        assert!(sha256::hash_file(&dir).is_err());
        assert!(sha256::hash_file(&dir.join("missing.bin")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sha1_sha384_sha512_blake3_vectors() {
        assert_eq!(
            sha1::hex_digest(b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            sha512::hex_digest384(b"abc"),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
        assert_eq!(
            sha512::hex_digest(b"abc"),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        // Official BLAKE3 test vectors (len 0, 3, 65, 1025, 4096)
        let seq = |n: usize| -> Vec<u8> { (0..n).map(|i| (i % 251) as u8).collect() };
        assert_eq!(
            blake3::hex_digest(&seq(0)),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            blake3::hex_digest(&seq(3)),
            "e1be4d7a8ab5560aa4199eea339849ba8e293d55ca0a81006726d184519e647f"
        );
        assert_eq!(
            blake3::hex_digest(&seq(65)),
            "de1e5fa0be70df6d2be8fffd0e99ceaa8eb6e8c93a63f2d8d1c30ecb6b263dee"
        );
        assert_eq!(
            blake3::hex_digest(&seq(1025)),
            "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444"
        );
        assert_eq!(
            blake3::hex_digest(&seq(2049)),
            "5f4d72f40d7a5f82b15ca2b2e44b1de3c2ef86c426c95c1af0b6879522563030"
        );
        assert_eq!(
            blake3::hex_digest(&seq(4096)),
            "015094013f57a5277b59d8475c0501042c0b642e531b0a1c8f58d2163229e969"
        );
        let u = uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
    }
}

#[cfg(test)]
mod exit_code_tests {
    use super::*;
    use zel_proto::failure_details::{Category, FailureDetail, InterruptedCode};

    #[test]
    fn registry_matches_java() {
        assert_eq!(ExitCode::values().len(), 18);
        assert_eq!(ExitCode::for_code(1), Some(ExitCode::BUILD_FAILURE));
        assert_eq!(ExitCode::for_code(3), Some(ExitCode::TESTS_FAILED));
        assert_eq!(ExitCode::for_code(38).unwrap().name, "PUBLISH_ERROR");
        assert_eq!(ExitCode::for_code(5), None);
        assert_eq!(ExitCode::BUILD_FAILURE.to_string(), "BUILD_FAILURE");
    }

    #[test]
    fn priority_ordering() {
        let infra = DetailedExitCode::from_exit_code(ExitCode::OOM_ERROR);
        let plain = DetailedExitCode::of(
            ExitCode::BUILD_FAILURE,
            FailureDetail::new("x", Category::Interrupted(InterruptedCode::Interrupted)),
        );
        assert_eq!(DetailedExitCode::priority(None), 0);
        assert_eq!(DetailedExitCode::priority(Some(&infra)), 4);
        assert_eq!(DetailedExitCode::priority(Some(&plain)), 3);
        let c = DetailedExitCode::choose_more_important(Some(plain), Some(infra.clone()));
        assert_eq!(c, Some(infra));
        // Ties keep the first.
        let a = DetailedExitCode::from_exit_code(ExitCode::BUILD_FAILURE);
        let b = DetailedExitCode::from_exit_code(ExitCode::TESTS_FAILED);
        assert_eq!(
            DetailedExitCode::choose_more_important(Some(a.clone()), Some(b)),
            Some(a)
        );
    }

    #[test]
    fn exit_code_from_detail_metadata() {
        let fd = FailureDetail::new("m", Category::named("spawn", "TIMEOUT").unwrap());
        let d = DetailedExitCode::of_detail(fd).unwrap();
        assert_eq!(d.exit_code.code, 1);
        let fd = FailureDetail::new("m", Category::Interrupted(InterruptedCode::Interrupted));
        assert_eq!(
            DetailedExitCode::of_detail(fd).unwrap().exit_code,
            ExitCode::INTERRUPTED
        );
        assert!(d.failure_detail_rawproto().is_some());
    }

    #[test]
    fn default_bazel_version_returns_in_repo_bazel_compat_version() {
        assert_eq!(default_bazel_version(), BAZEL_COMPAT_VERSION);
        assert_eq!(BAZEL_COMPAT_VERSION, "9.3.2");
    }
}
