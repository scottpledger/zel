//! Serializes and uploads the analysis frontier (`FrontierSerializer`).

use super::node::{encode_entry, NodeHeader, StoredNode};
use super::retriever::node_fingerprint;
use super::state::{
    collect_package_dependencies_diagnosed, DependencyKind, FileDependency, FileStateProvider,
    PathRelocator,
};
use super::store::{FingerprintValueStore, StoreStats};
use crate::engine::GraphSnapshotEntry;
use crate::frontier::FrontierNodeVersion;
use crate::SkyKey;
use std::collections::HashMap;
use std::sync::Arc;
use zel_rules::resolver::{AnalysisKey, TargetResolver};
use zel_util::serialization::SerializationError;

/// Outcome of an upload pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UploadSummary {
    pub uploaded: u64,
    /// Nodes whose values contain process-local data (closures, host handles).
    pub skipped_no_codec: u64,
    /// Nodes whose file dependencies the graph could not vouch for.
    pub skipped_no_dependency_data: u64,
    /// Nodes not selected for upload (active set).
    pub skipped_active: u64,
    /// Nodes already present with identical content.
    pub skipped_already_stored: u64,
    pub failed: u64,
    /// Human-readable reasons, for `--serialized_frontier_profile`-style diagnostics.
    pub notes: Vec<String>,
    /// `(label, serialized entry bytes)` of every uploaded node.
    pub entries: Vec<(String, usize)>,
}

pub struct FrontierSerializer {
    store: Arc<dyn FingerprintValueStore>,
    version: FrontierNodeVersion,
    relocator: PathRelocator,
    states: Arc<dyn FileStateProvider>,
}

impl FrontierSerializer {
    pub fn new(
        store: Arc<dyn FingerprintValueStore>,
        version: FrontierNodeVersion,
        relocator: PathRelocator,
        states: Arc<dyn FileStateProvider>,
    ) -> Self {
        Self {
            store,
            version,
            relocator,
            states,
        }
    }

    pub fn store_stats(&self) -> StoreStats {
        self.store.stats()
    }

    /// Uploads every analyzed node for which `is_active` is false.
    ///
    /// `graph` must be a snapshot taken after analysis so the packages' `PACKAGE_LOAD` nodes carry
    /// the file dependencies recorded while loading.
    pub fn serialize_and_upload(
        &self,
        resolver: &TargetResolver,
        graph: &HashMap<SkyKey, GraphSnapshotEntry>,
        is_active: &dyn Fn(&AnalysisKey) -> bool,
    ) -> UploadSummary {
        let mut summary = UploadSummary::default();
        if resolver.has_aspect_state() {
            summary
                .notes
                .push("aspects are applied: skipping upload of aspect-decorated graph".into());
            return summary;
        }
        for key in resolver.analysis_keys() {
            if is_active(&key) {
                summary.skipped_active += 1;
                continue;
            }
            let Some(export) = resolver.export_analysis_node(&key) else {
                continue;
            };
            let own_package = zel_cmdline::Label::parse_canonical(&key.0)
                .ok()
                .map(|l| l.package_identifier().clone());
            if let Some(pkg) = own_package {
                if !graph.contains_key(&zel_skyframe_key(pkg.clone())) {
                    summary.skipped_no_dependency_data += 1;
                    summary
                        .notes
                        .push(format!("{}: its package load is not in the graph", key.0));
                    continue;
                }
            }
            let mut file_deps = match collect_package_dependencies_diagnosed(
                graph,
                &export.packages,
                &self.relocator,
            ) {
                Ok(deps) => deps,
                Err(why) => {
                    summary.skipped_no_dependency_data += 1;
                    summary.notes.push(format!("{}: {why}", key.0));
                    continue;
                }
            };
            // Files read while scoping configuration are not part of any package load.
            let mut unreadable = false;
            for path in &export.project_inputs {
                let (root, relative) = self.relocator.relocate(path);
                let mut dep = FileDependency {
                    root,
                    relative,
                    kind: DependencyKind::FileState,
                    fingerprint: Vec::new(),
                };
                match self.states.current_fingerprint(&dep) {
                    Some(fingerprint) => {
                        dep.fingerprint = fingerprint;
                        if !file_deps.contains(&dep) {
                            file_deps.push(dep);
                        }
                    }
                    None => unreadable = true,
                }
            }
            if unreadable {
                summary.skipped_no_dependency_data += 1;
                summary.notes.push(format!(
                    "{}: cannot read a configuration scoping input",
                    key.0
                ));
                continue;
            }
            let stored = StoredNode {
                header: NodeHeader {
                    key: key.clone(),
                    all_deps: export.node.all_deps,
                    edges: export.node.edges,
                    link_deps: export.link_deps,
                    file_deps,
                },
                target: export.node.target,
            };
            let bytes = match encode_entry(&stored) {
                Ok(bytes) => bytes,
                Err(SerializationError::NoCodec(what)) => {
                    summary.skipped_no_codec += 1;
                    summary
                        .notes
                        .push(format!("{}: no codec for {what}", key.0));
                    continue;
                }
                Err(e) => {
                    summary.failed += 1;
                    summary.notes.push(format!("{}: {e}", key.0));
                    continue;
                }
            };
            let fingerprint = node_fingerprint(&self.version, &key);
            match self.store.put(&fingerprint, &bytes) {
                Ok(()) => {
                    summary.uploaded += 1;
                    summary.entries.push((key.0.clone(), bytes.len()));
                }
                Err(e) => {
                    summary.failed += 1;
                    summary.notes.push(format!("{}: upload failed: {e}", key.0));
                }
            }
        }
        summary
    }
}

fn zel_skyframe_key(package: zel_cmdline::PackageIdentifier) -> crate::SkyKey {
    crate::SkyKey::PackageLoad(package)
}
