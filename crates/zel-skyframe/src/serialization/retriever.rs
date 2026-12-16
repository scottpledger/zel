//! Restores analysis nodes from a fingerprint store (`SkyValueRetriever`).
//!
//! A lookup follows Bazel's retrieval state machine collapsed into synchronous steps: derive the
//! node's fingerprint from the frontier version and key, fetch the bytes, decode and verify the
//! entry, validate its file dependencies against the current file system, then do the same for
//! every dependency node. Any failure anywhere in the closure is a miss for the requested node, and
//! misses are remembered so a failed closure is not fetched again within the build
//! (`NoCachedData` is a terminal state).

use super::node::{decode_raw_entry, RawEntry, StoredNode};
use super::state::{FileDependency, FileStateProvider};
use super::store::{Fingerprint, FingerprintValueStore, StoreStats};
use crate::frontier::FrontierNodeVersion;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use zel_analysis::serialization::{analysis_node_key, TargetLookup};
use zel_analysis::ConfiguredTarget;
use zel_rules::resolver::{AnalysisCache, AnalysisKey, RestoredAnalysis};
use zel_util::serialization::SerializationError;

/// The store key of a node (`FrontierNodeVersion.concat(serializedKey)` fingerprinted).
pub fn node_fingerprint(version: &FrontierNodeVersion, key: &AnalysisKey) -> Fingerprint {
    let mut suffix = Vec::with_capacity(key.0.len() + key.1.len() + 2);
    suffix.extend_from_slice(key.0.as_bytes());
    suffix.push(0);
    suffix.extend_from_slice(key.1.as_bytes());
    Fingerprint::of(&version.concat(&suffix))
}

/// Why a retrieval did not produce a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissReason {
    /// Nothing is stored under the node's fingerprint.
    NotFound,
    /// The stored bytes were unreadable (corrupt, wrong version, or a store error).
    Unreadable(String),
    /// A recorded file or directory no longer matches.
    StaleDependency(String),
    /// A dependency node could not be retrieved.
    DependencyMissing(String),
}

/// Cache statistics (`RemoteAnalysisCacheStatistics.cache_hits` / `cache_misses`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetrievalStats {
    /// Nodes restored from the cache.
    pub hits: u64,
    /// Lookups that returned nothing and fell back to analysis.
    pub misses: u64,
    /// Of the misses, those caused by unreadable entries.
    pub errors: u64,
}

enum Memo {
    Hit(Arc<RawEntry>),
    Miss(MissReason),
}

/// Targets restored so far, addressable by their cache key and by the key of their final
/// configuration (rule-level transitions make the two differ).
#[derive(Default)]
struct RestoredTargets(Mutex<HashMap<AnalysisKey, Arc<ConfiguredTarget>>>);

impl TargetLookup for RestoredTargets {
    fn lookup(&self, label: &str, configuration: &str) -> Option<Arc<ConfiguredTarget>> {
        self.0
            .lock()
            .unwrap()
            .get(&(label.to_string(), configuration.to_string()))
            .cloned()
    }
}

/// `SkyValueRetriever` over a [`FingerprintValueStore`].
pub struct SkyValueRetriever {
    store: Arc<dyn FingerprintValueStore>,
    version: FrontierNodeVersion,
    state: Arc<dyn FileStateProvider>,
    nodes: Mutex<HashMap<AnalysisKey, Memo>>,
    decoded: Mutex<HashMap<AnalysisKey, Arc<StoredNode>>>,
    restored: Arc<RestoredTargets>,
    files: Mutex<HashMap<FileDependency, bool>>,
    hits: AtomicU64,
    misses: AtomicU64,
    errors: AtomicU64,
}

impl SkyValueRetriever {
    pub fn new(
        store: Arc<dyn FingerprintValueStore>,
        version: FrontierNodeVersion,
        state: Arc<dyn FileStateProvider>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            version,
            state,
            nodes: Mutex::new(HashMap::new()),
            decoded: Mutex::new(HashMap::new()),
            restored: Arc::new(RestoredTargets::default()),
            files: Mutex::new(HashMap::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            errors: AtomicU64::new(0),
        })
    }

    pub fn stats(&self) -> RetrievalStats {
        RetrievalStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
        }
    }

    pub fn store_stats(&self) -> StoreStats {
        self.store.stats()
    }

    /// Why `key` last missed, for diagnostics.
    pub fn miss_reason(&self, key: &AnalysisKey) -> Option<MissReason> {
        match self.nodes.lock().unwrap().get(key) {
            Some(Memo::Miss(reason)) => Some(reason.clone()),
            _ => None,
        }
    }

    fn dependency_is_current(&self, dependency: &FileDependency) -> bool {
        if let Some(known) = self.files.lock().unwrap().get(dependency) {
            return *known;
        }
        let current = self
            .state
            .current_fingerprint(dependency)
            .is_some_and(|fingerprint| fingerprint == dependency.fingerprint);
        self.files
            .lock()
            .unwrap()
            .insert(dependency.clone(), current);
        current
    }

    fn fetch(&self, key: &AnalysisKey) -> Result<Arc<RawEntry>, MissReason> {
        if let Some(memo) = self.nodes.lock().unwrap().get(key) {
            return match memo {
                Memo::Hit(node) => Ok(node.clone()),
                Memo::Miss(reason) => Err(reason.clone()),
            };
        }
        let result = self.fetch_uncached(key);
        self.nodes.lock().unwrap().insert(
            key.clone(),
            match &result {
                Ok(node) => Memo::Hit(node.clone()),
                Err(reason) => Memo::Miss(reason.clone()),
            },
        );
        result
    }

    fn fetch_uncached(&self, key: &AnalysisKey) -> Result<Arc<RawEntry>, MissReason> {
        let fingerprint = node_fingerprint(&self.version, key);
        let bytes = match self.store.get(&fingerprint) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Err(MissReason::NotFound),
            Err(e) => return Err(MissReason::Unreadable(e.to_string())),
        };
        let node = decode_raw_entry(&bytes, key).map_err(|e: SerializationError| {
            MissReason::Unreadable(e.to_string())
        })?;
        for dependency in &node.header.file_deps {
            if !self.dependency_is_current(dependency) {
                return Err(MissReason::StaleDependency(format!(
                    "{:?} {}",
                    dependency.root, dependency.relative
                )));
            }
        }
        Ok(Arc::new(node))
    }

    /// Restores the dependency-ordered closure of `key`: every dependency is fetched, validated
    /// and decoded before the node that references it, because decoding resolves nested target
    /// references against the already restored dependencies.
    fn closure(
        &self,
        key: &AnalysisKey,
        visited: &mut HashSet<AnalysisKey>,
        out: &mut Vec<Arc<StoredNode>>,
        links: &mut Vec<(AnalysisKey, Vec<AnalysisKey>)>,
    ) -> Result<(), MissReason> {
        if !visited.insert(key.clone()) {
            return Ok(());
        }
        let raw = self.fetch(key)?;
        links.extend(raw.header.link_deps.iter().cloned());
        for dependency in &raw.header.all_deps {
            if raw.header.link_deps.iter().any(|(k, _)| k == dependency) {
                continue;
            }
            self.closure(dependency, visited, out, links)
                .map_err(|reason| {
                    MissReason::DependencyMissing(format!("{}: {reason:?}", dependency.0))
                })?;
        }
        let cached = self.decoded.lock().unwrap().get(key).cloned();
        let node = match cached {
            Some(node) => node,
            None => {
                let target = raw
                    .decode_target(self.restored.clone())
                    .map_err(|e| MissReason::Unreadable(e.to_string()))?;
                {
                    let mut restored = self.restored.0.lock().unwrap();
                    restored.insert(key.clone(), target.clone());
                    restored.insert(
                        analysis_node_key(&target.label, &target.configuration),
                        target.clone(),
                    );
                }
                let node = Arc::new(StoredNode {
                    header: raw.header.clone(),
                    target,
                });
                self.decoded
                    .lock()
                    .unwrap()
                    .insert(key.clone(), node.clone());
                node
            }
        };
        out.push(node);
        Ok(())
    }
}

impl AnalysisCache for SkyValueRetriever {
    fn retrieve(&self, key: &AnalysisKey) -> Option<RestoredAnalysis> {
        let mut out = Vec::new();
        let mut links = Vec::new();
        match self.closure(key, &mut HashSet::new(), &mut out, &mut links) {
            Ok(()) => {
                self.hits.fetch_add(out.len() as u64, Ordering::Relaxed);
                Some(RestoredAnalysis {
                    nodes: out
                        .into_iter()
                        .map(|node| (*node).clone().into_analysis_node())
                        .collect(),
                    link_deps: links,
                })
            }
            Err(reason) => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                if matches!(reason, MissReason::Unreadable(_)) {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                }
                self.nodes
                    .lock()
                    .unwrap()
                    .entry(key.clone())
                    .or_insert(Memo::Miss(reason));
                None
            }
        }
    }
}
