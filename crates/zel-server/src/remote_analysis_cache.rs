//! Remote analysis caching ("Skycache"): `--experimental_remote_analysis_cache_mode`.
//!
//! Wires the serialization layer in `zel-skyframe` into the build: opens the backing store,
//! restores configured-target nodes before they are analyzed (download), serializes the analysis
//! frontier once analysis finishes (upload), and reports `RemoteAnalysisCacheStatistics` through
//! the build event stream.

use crate::exec_phase::{opt_last, ParsedSource};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use zel_analysis::BuildConfigurationKey;
use zel_options::ParsedCommandOptions;
use zel_proto::reapi::{ActionResult, Digest, OutputFile};
use zel_remote::digest::DigestFn;
use zel_remote::options::RemoteOptions;
use zel_remote::reapi_client::{ActionMeta, ReapiClient};
use zel_rules::resolver::AnalysisKey;
use zel_rules::{AnalysisConfig, TargetResolver};
use zel_skyframe::frontier::FrontierNodeVersion;
use zel_skyframe::serialization::{
    DiskFingerprintValueStore, FileSystemStateProvider, Fingerprint, FingerprintValueStore,
    FrontierSerializer, PathRelocator, SkyValueRetriever, StoreError, StoreStats, UploadSummary,
};
use zel_vfs::{FileSystem, PathFragment};

/// `RemoteAnalysisCacheMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheMode {
    Off,
    DumpUploadManifestOnly,
    Upload,
    Download,
}

impl CacheMode {
    fn parse(raw: &str) -> Option<Self> {
        Some(match raw.to_ascii_lowercase().as_str() {
            "off" => Self::Off,
            "dump_upload_manifest_only" => Self::DumpUploadManifestOnly,
            "upload" => Self::Upload,
            "download" => Self::Download,
            _ => return None,
        })
    }

    /// Restores nodes from the cache while analyzing (`isRetrievalEnabled`).
    pub(crate) fn retrieves(self) -> bool {
        self == Self::Download
    }

    /// Serializes and uploads the frontier (`isUploadEnabled`).
    pub(crate) fn uploads(self) -> bool {
        self == Self::Upload
    }

    fn needs_backend(self) -> bool {
        self.retrieves() || self.uploads()
    }
}

pub(crate) fn cache_mode(parsed: &ParsedCommandOptions) -> CacheMode {
    opt_last(parsed, "experimental_remote_analysis_cache_mode")
        .and_then(|raw| CacheMode::parse(&raw))
        .unwrap_or(CacheMode::Off)
}

// ------------------------------------------------------------------------------- stores

/// Fingerprint store on a REAPI cache: the entry bytes are a CAS blob and the fingerprint is an
/// Action Cache key whose `ActionResult` points at that blob. Uses only standard REAPI calls, so
/// any remote cache that supports `--remote_cache` can serve as an analysis cache.
struct ReapiFingerprintStore {
    client: ReapiClient,
    digest: DigestFn,
    stats: zel_skyframe::serialization::store::StatsRecorder,
}

const ENTRY_PATH: &str = "skyframe_analysis_node";

impl ReapiFingerprintStore {
    fn meta() -> ActionMeta {
        ActionMeta {
            action_id: "skycache".into(),
            mnemonic: "SkycacheNode".into(),
            target_id: String::new(),
            cancel: None,
        }
    }

    fn key(fingerprint: &Fingerprint) -> Digest {
        Digest {
            hash: fingerprint.to_hex(),
            size_bytes: 32,
        }
    }
}

impl FingerprintValueStore for ReapiFingerprintStore {
    fn put(&self, fingerprint: &Fingerprint, bytes: &[u8]) -> Result<(), StoreError> {
        let meta = Self::meta();
        let blob = self.digest.digest(bytes);
        self.client
            .write_blob_bytestream(&blob, bytes, &meta)
            .map_err(|e| StoreError::Remote(e.to_string()))?;
        let result = ActionResult {
            output_files: vec![OutputFile {
                path: ENTRY_PATH.into(),
                digest: Some(blob),
                is_executable: false,
                ..Default::default()
            }],
            ..Default::default()
        };
        self.client
            .update_action_result(&Self::key(fingerprint), &result, &meta)
            .map_err(|e| StoreError::Remote(e.to_string()))?;
        self.stats.record_put(bytes.len());
        Ok(())
    }

    fn get(&self, fingerprint: &Fingerprint) -> Result<Option<Vec<u8>>, StoreError> {
        let meta = Self::meta();
        let found = self
            .client
            .get_action_result(&Self::key(fingerprint), &meta)
            .map_err(|e| StoreError::Remote(e.to_string()))?;
        let Some(result) = found else {
            self.stats.record_get(None);
            return Ok(None);
        };
        let Some(blob) = result
            .output_files
            .iter()
            .find(|f| f.path == ENTRY_PATH)
            .and_then(|f| f.digest.clone())
        else {
            self.stats.record_get(None);
            return Ok(None);
        };
        let bytes = self
            .client
            .download_blob(&blob, &meta)
            .map_err(|e| StoreError::Remote(e.to_string()))?;
        self.stats.record_get(Some(bytes.len()));
        Ok(Some(bytes))
    }

    fn stats(&self) -> StoreStats {
        self.stats.snapshot()
    }
}

/// Opens the store named by `--experimental_remote_analysis_cache`: a directory (`file://` URL
/// or plain path) or a gRPC REAPI cache (`grpc://`, `grpcs://`).
fn open_store(
    parsed: &ParsedCommandOptions,
    url: &str,
    server_digest: &str,
) -> Result<Arc<dyn FingerprintValueStore>, String> {
    if url.starts_with("grpc://") || url.starts_with("grpcs://") {
        let mut options = RemoteOptions::from_source(&ParsedSource {
            parsed,
            digest_function: Some(server_digest.to_string()),
        })?;
        options.remote_cache = Some(url.to_string());
        options.remote_executor = None;
        let digest = options.digest_fn;
        let client = options
            .build_client("analysis-cache")?
            .ok_or_else(|| format!("cannot connect to remote analysis cache {url}"))?;
        return Ok(Arc::new(ReapiFingerprintStore {
            client,
            digest,
            stats: Default::default(),
        }));
    }
    let path = url.strip_prefix("file://").unwrap_or(url);
    if path.is_empty() || path.contains("://") {
        return Err(format!(
            "unsupported --experimental_remote_analysis_cache '{url}': use a directory, a file:// \
             URL, or a grpc(s):// cache endpoint"
        ));
    }
    let store = DiskFingerprintValueStore::open(path)
        .map_err(|e| format!("cannot open remote analysis cache directory '{path}': {e}"))?;
    Ok(Arc::new(store))
}

// ------------------------------------------------------------------------------ session

/// Statistics of one command, reported as `RemoteAnalysisCacheStatistics`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CacheStatistics {
    pub hits: u64,
    pub misses: u64,
    pub store: StoreStats,
}

static LAST_STATISTICS: Mutex<Option<CacheStatistics>> = Mutex::new(None);

/// Takes the statistics published by the last command that used the cache.
pub(crate) fn take_statistics() -> Option<CacheStatistics> {
    LAST_STATISTICS.lock().unwrap().take()
}

pub(crate) struct CacheSession {
    pub mode: CacheMode,
    store: Arc<dyn FingerprintValueStore>,
    version: FrontierNodeVersion,
    relocator: PathRelocator,
    fs: Arc<dyn FileSystem>,
    retriever: Mutex<Option<Arc<SkyValueRetriever>>>,
    profile_path: Option<String>,
}

impl CacheSession {
    /// Installs (or clears) the retriever so the resolver restores nodes before analyzing them.
    ///
    /// Builds that apply command-line aspects never restore: a hit would skip the aspect
    /// propagation that decorates the targets, and the cache holds no aspect-decorated graphs.
    pub(crate) fn attach(&self, resolver: &TargetResolver, aspects_requested: bool) {
        if !self.mode.retrieves() || aspects_requested {
            resolver.set_analysis_cache(None);
            return;
        }
        let retriever = SkyValueRetriever::new(
            self.store.clone(),
            self.version.clone(),
            Arc::new(FileSystemStateProvider::new(
                self.fs.clone(),
                self.relocator.clone(),
            )),
        );
        resolver.set_analysis_cache(Some(retriever.clone()));
        *self.retriever.lock().unwrap() = Some(retriever);
    }

    /// Serializes and uploads the analyzed frontier: every node outside `active_directories`.
    pub(crate) fn upload(
        &self,
        resolver: &TargetResolver,
        graph: &HashMap<zel_skyframe::SkyKey, zel_skyframe::engine::GraphSnapshotEntry>,
        is_active: &dyn Fn(&AnalysisKey) -> bool,
    ) -> UploadSummary {
        let serializer = FrontierSerializer::new(
            self.store.clone(),
            self.version.clone(),
            self.relocator.clone(),
        );
        let summary = serializer.serialize_and_upload(resolver, graph, is_active);
        if let Some(path) = &self.profile_path {
            let mut report = format!(
                "uploaded={} skipped_no_codec={} skipped_no_dependency_data={} skipped_active={} \
                 failed={}\n",
                summary.uploaded,
                summary.skipped_no_codec,
                summary.skipped_no_dependency_data,
                summary.skipped_active,
                summary.failed
            );
            for (label, bytes) in &summary.entries {
                let _ = writeln!(report, "{bytes}\t{label}");
            }
            for note in &summary.notes {
                let _ = writeln!(report, "# {note}");
            }
            let _ = std::fs::write(path, report);
        }
        summary
    }

    /// Publishes this command's counters for the build event stream.
    pub(crate) fn publish_statistics(&self) {
        let (hits, misses) = self
            .retriever
            .lock()
            .unwrap()
            .as_ref()
            .map(|r| {
                let s = r.stats();
                (s.hits, s.misses)
            })
            .unwrap_or((0, 0));
        *LAST_STATISTICS.lock().unwrap() = Some(CacheStatistics {
            hits,
            misses,
            store: self.store.stats(),
        });
    }
}

impl crate::ServerRuntime {
    /// Opens the analysis cache requested by the command, if any. Validation of the flag
    /// combination happens in `exec_config`, so a backend failure here is a real error.
    pub(crate) fn remote_analysis_cache_session(
        &self,
        parsed: &ParsedCommandOptions,
        acfg: &AnalysisConfig,
        top_level: &BuildConfigurationKey,
    ) -> Result<Option<Arc<CacheSession>>, String> {
        let mode = cache_mode(parsed);
        if !mode.needs_backend() {
            return Ok(None);
        }
        let url = opt_last(parsed, "experimental_remote_analysis_cache")
            .filter(|u| !u.is_empty())
            .ok_or_else(|| {
                format!(
                    "--experimental_remote_analysis_cache_mode={mode:?} requires \
                     --experimental_remote_analysis_cache"
                )
            })?;
        let server_digest = zel_exec::digest::server_digest_function()
            .name()
            .replace('-', "");
        let store = open_store(parsed, &url, &server_digest)?;

        // Everything that can change analysis results without changing a node's own inputs:
        // loading options and module files, analysis-wide configuration, the host, and the zel
        // build. Mixed into the version so incompatible environments never share entries.
        let option_parts = self
            .last_sync_option_parts
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_default();
        // The workspace location is not part of the version, so that a cache populated on one
        // machine serves another: it is masked out of the loading options.
        let workspace = self.dirs.workspace_dir.to_string();
        let option_parts: Vec<String> = option_parts
            .iter()
            .map(|part| part.replace(&workspace, "<workspace>"))
            .collect();
        let mut environment = zel_util::Fingerprint::new();
        environment
            .add_str(&zel_skyframe::executor::loading_signature(
                self.fs.as_ref(),
                &self.dirs.workspace_dir,
                &option_parts,
            ))
            .add_bytes(&acfg.fingerprint())
            .add_str(std::env::consts::OS)
            .add_str(std::env::consts::ARCH)
            .add_str(
                opt_last(
                    parsed,
                    "experimental_analysis_cache_key_distinguisher_for_testing",
                )
                .unwrap_or_default()
                .as_str(),
            );
        let install_md5 = opt_last(
            parsed,
            "experimental_analysis_cache_server_checksum_override",
        )
        .filter(|s| !s.is_empty())
        .unwrap_or_else(binary_identity);
        let version = FrontierNodeVersion::new(
            top_level.checksum(),
            zel_util::sha256::digest(install_md5.as_bytes()).to_vec(),
            0,
            environment.hex_digest_and_reset(),
            !parsed.get_bool("stamp").unwrap_or(false),
            None,
        );
        Ok(Some(Arc::new(CacheSession {
            mode,
            store,
            version,
            relocator: PathRelocator {
                workspace_root: self.dirs.workspace_dir.clone(),
                external_root: Some(self.dirs.output_base.get_relative_str("external")),
            },
            fs: self.fs.clone(),
            retriever: Mutex::new(None),
            profile_path: opt_last(parsed, "serialized_frontier_profile").filter(|p| !p.is_empty()),
        })))
    }
}

#[allow(dead_code)]
fn _assert_path_fragment_is_used(_: PathFragment) {}

/// Checksum of the running binary, the analogue of Bazel's install-base md5: entries written by
/// one build of zel are never served to a different build, whose analysis code may differ.
/// Falls back to the crate version when the executable cannot be read.
pub(crate) fn binary_identity() -> String {
    static IDENTITY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    IDENTITY
        .get_or_init(|| {
            // `/proc/self/exe` is the image this process is running even after the file at its
            // path was replaced; elsewhere the path is read as early as possible (see
            // `prime_binary_identity`).
            std::fs::read("/proc/self/exe")
                .or_else(|_| std::env::current_exe().and_then(std::fs::read))
                .map(|bytes| zel_skyframe::serialization::Fingerprint::of(&bytes).to_hex())
                .unwrap_or_else(|_| format!("zel-{}", env!("CARGO_PKG_VERSION")))
        })
        .clone()
}

/// Hashes the running binary in the background at startup, before it can be replaced on disk.
pub(crate) fn prime_binary_identity() {
    std::thread::spawn(|| {
        binary_identity();
    });
}
