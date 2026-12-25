//! Integration points for remote analysis caching (Bazel's Skycache).
//!
//! `TargetResolver` is where zel analyzes configured targets, so this is where Bazel's
//! `SkyValueRetriever` (restore a node instead of computing it) and `FrontierSerializer` (export
//! computed nodes) attach. The wire format, stores and validation live in `zel-skyframe`; this
//! module only exposes what the resolver knows: its node graph and the packages each node's
//! analysis consulted.

use super::*;

/// `(canonical label, configuration cache key)`: the identity of a configured-target node.
use super::NodeKey;

pub type AnalysisKey = (String, String);

/// One configured-target node together with the resolver bookkeeping that must be restored with
/// it for the rest of the build (and `cquery`) to behave as if the node had been analyzed.
#[derive(Clone)]
pub struct AnalysisNode {
    pub key: AnalysisKey,
    pub target: Arc<ConfiguredTarget>,
    /// Dependency edges recorded for root-scoped graph queries (`all_deps`).
    pub all_deps: Vec<AnalysisKey>,
    /// Direct edges as seen by `check_dependency` (`edges`).
    pub edges: Vec<(Label, BuildConfigurationKey)>,
}

/// A node closure returned by a cache: dependencies come before dependents, the requested node
/// last. `link_deps` carries `all_deps` entries of keys that never own a node of their own
/// (rule-level transition links).
#[derive(Clone, Default)]
pub struct RestoredAnalysis {
    pub nodes: Vec<AnalysisNode>,
    pub link_deps: Vec<(AnalysisKey, Vec<AnalysisKey>)>,
}

/// Source of previously analyzed nodes (`SkyValueRetriever`).
pub trait AnalysisCache: Send + Sync {
    /// Returns the closure for `key`, or `None` on a miss (including invalid dependencies, which
    /// must make the whole closure a miss).
    fn retrieve(&self, key: &AnalysisKey) -> Option<RestoredAnalysis>;
}

/// What an exporter needs to serialize one node.
pub struct AnalysisNodeExport {
    pub node: AnalysisNode,
    /// `all_deps` entries of the node's dependency keys that have no node of their own.
    pub link_deps: Vec<(AnalysisKey, Vec<AnalysisKey>)>,
    /// Packages whose contents the node's analysis depends on (transitive dependency packages and
    /// the toolchain/platform resolution environment).
    pub packages: Vec<PackageIdentifier>,
    /// The subset of `packages` the analysis necessarily loaded: the node's own package and its
    /// transitive dependency packages. Upload refuses a node when one has no recorded load (for
    /// example because its dependencies were restored from the cache in this process).
    pub required_packages: Vec<PackageIdentifier>,
    /// Files (present or absent) read while scoping configuration, e.g. `PROJECT.scl` lookups.
    /// Recorded per resolver, so every node conservatively depends on all of them.
    pub project_inputs: Vec<(zel_vfs::PathFragment, super::ProjectInput)>,
}

impl TargetResolver {
    /// Installs (or removes) the cache consulted before a node is analyzed.
    pub fn set_analysis_cache(&self, cache: Option<Arc<dyn AnalysisCache>>) {
        *self.analysis_cache.lock().unwrap() = cache;
    }

    /// Whether any aspect state exists; aspect-decorated graphs are not serializable because
    /// decorated targets live outside the node cache.
    pub fn has_aspect_state(&self) -> bool {
        self.has_cli_aspects() || !self.aspects.lock().unwrap().is_empty()
    }

    /// Cache keys of every node in analysis order (dependencies first).
    pub fn analysis_keys(&self) -> Vec<AnalysisKey> {
        let cache = self.cache.lock().unwrap();
        let by_ptr: HashMap<*const ConfiguredTarget, &NodeKey> =
            cache.iter().map(|(k, ct)| (Arc::as_ptr(ct), k)).collect();
        self.order
            .lock()
            .unwrap()
            .iter()
            .filter_map(|ct| by_ptr.get(&Arc::as_ptr(ct)).map(|k| k.strings()))
            .collect()
    }

    /// Everything needed to serialize the node cached under `key`.
    pub fn export_analysis_node(&self, key: &AnalysisKey) -> Option<AnalysisNodeExport> {
        let node_key = NodeKey::from_strings(&key.0, &key.1)?;
        let target = self.cache.lock().unwrap().get(&node_key)?.clone();
        let all_deps: Vec<NodeKey> = self
            .all_deps
            .lock()
            .unwrap()
            .get(&node_key)
            .cloned()
            .unwrap_or_default();
        let edges = self
            .edges
            .lock()
            .unwrap()
            .get(&node_key)
            .map(|e| {
                e.items
                    .iter()
                    .map(|(l, c)| (l.clone(), (**c).clone()))
                    .collect()
            })
            .unwrap_or_default();
        let link_deps = {
            let cache = self.cache.lock().unwrap();
            let deps = self.all_deps.lock().unwrap();
            // Dependencies without a node of their own (platforms, toolchain types and rule-level
            // transition links) are carried as plain edges.
            all_deps
                .iter()
                .filter(|dep| !cache.contains_key(*dep))
                .map(|dep| {
                    (
                        dep.strings(),
                        deps.get(dep)
                            .map(|d| d.iter().map(|k| k.strings()).collect())
                            .unwrap_or_default(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let required_packages = self.required_packages(&target);
        let mut packages = self.dependency_packages(&target);
        for (dep, _) in &link_deps {
            if let Ok(label) = Label::parse_canonical(&dep.0) {
                let package = label.package_identifier().clone();
                if !packages.contains(&package) {
                    packages.push(package);
                }
            }
        }
        Some(AnalysisNodeExport {
            node: AnalysisNode {
                key: key.clone(),
                target,
                all_deps: all_deps.iter().map(|k| k.strings()).collect(),
                edges,
            },
            link_deps,
            packages,
            required_packages,
            project_inputs: self.project_input_states(),
        })
    }

    /// The node's own package and its transitive dependency packages.
    pub fn required_packages(&self, ct: &ConfiguredTarget) -> Vec<PackageIdentifier> {
        let mut packages = std::collections::BTreeSet::new();
        for meta in self
            .transitive_packages(&ct.label, &ct.configuration)
            .to_vec()
        {
            if let Some((repo, pkg)) = meta.package.split_once("//") {
                if let Ok(id) = PackageIdentifier::create(
                    zel_cmdline::RepositoryName::create_unvalidated(repo),
                    zel_vfs::PathFragment::create(pkg),
                ) {
                    packages.insert(id);
                }
            }
        }
        packages.insert(ct.label.package_identifier().clone());
        packages.into_iter().collect()
    }

    /// Packages whose files the node's analysis consulted: its transitive dependency packages
    /// (`getTransitivePackages`) plus the packages that decide toolchain and execution-platform
    /// resolution (every registered toolchain / execution platform, since a new or reordered
    /// registration changes the resolution of every toolchain-using target).
    pub fn dependency_packages(&self, ct: &ConfiguredTarget) -> Vec<PackageIdentifier> {
        let mut packages = std::collections::BTreeSet::new();
        let transitive = self.transitive_packages(&ct.label, &ct.configuration);
        for meta in transitive.to_vec() {
            if let Some((repo, pkg)) = meta.package.split_once("//") {
                if let Ok(id) = PackageIdentifier::create(
                    zel_cmdline::RepositoryName::create_unvalidated(repo),
                    zel_vfs::PathFragment::create(pkg),
                ) {
                    packages.insert(id);
                }
            }
        }
        packages.insert(ct.label.package_identifier().clone());
        let mut labels = Vec::new();
        labels.extend(self.config.all_registered_toolchains().unwrap_or_default());
        labels.extend(self.config.all_execution_platforms().unwrap_or_default());
        labels.extend(
            ct.configuration
                .platforms
                .iter()
                .filter_map(|p| Label::parse_canonical(p).ok()),
        );
        for label in &labels {
            packages.insert(label.package_identifier().clone());
        }
        for tool in ct.toolchain_targets.values().chain(
            ct.exec_group_toolchain_targets
                .values()
                .flat_map(|m| m.values()),
        ) {
            packages.insert(tool.label.package_identifier().clone());
        }
        packages.into_iter().collect()
    }

    /// Inserts restored nodes as if they had just been analyzed. All keys are converted first and
    /// nothing is inserted unless every one converts, so a restore is all or nothing (a key that
    /// does not round-trip, see [`NodeKey::from_strings`], makes the whole restore a miss).
    pub fn restore_analysis(&self, restored: RestoredAnalysis) {
        let node_key = |k: &AnalysisKey| -> Option<NodeKey> { NodeKey::from_strings(&k.0, &k.1) };
        let keys =
            |ks: &[AnalysisKey]| -> Option<Vec<NodeKey>> { ks.iter().map(node_key).collect() };
        let Some(link_deps) = restored
            .link_deps
            .iter()
            .map(|(k, children)| Some((node_key(k)?, keys(children)?)))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        let Some(nodes) = restored
            .nodes
            .into_iter()
            .map(|n| {
                let k = node_key(&n.key)?;
                let deps = keys(&n.all_deps)?;
                Some((k, deps, n))
            })
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        {
            let mut deps = self.all_deps.lock().unwrap();
            for (key, children) in link_deps {
                deps.entry(key).or_insert(children);
            }
        }
        for (node_key, all_deps, node) in nodes {
            if self.cache.lock().unwrap().contains_key(&node_key) {
                continue;
            }
            if !node.target.warnings.is_empty() {
                self.warnings
                    .lock()
                    .unwrap()
                    .extend(node.target.warnings.iter().cloned());
            }
            self.all_deps
                .lock()
                .unwrap()
                .entry(node_key)
                .or_insert(all_deps);
            self.edges
                .lock()
                .unwrap()
                .entry(node_key)
                .or_insert_with(|| {
                    EdgeVec::from_vec(
                        node.edges
                            .into_iter()
                            .map(|(l, c)| (l, self.intern_edge_config(&c)))
                            .collect(),
                    )
                });
            self.cache
                .lock()
                .unwrap()
                .insert(node_key, node.target.clone());
            self.order.lock().unwrap().push(node.target);
        }
    }

    /// Consults the installed cache for `key`; on a hit the closure is restored into this
    /// resolver and the node returned.
    pub(super) fn try_restore(&self, key: NodeKey) -> Option<Arc<ConfiguredTarget>> {
        // Aspects add providers and dependencies on top of the restored targets, and the cache
        // never holds aspect-decorated graphs.
        if self.has_aspect_state() {
            return None;
        }
        // A restore appends a whole closure to the analysis order at once; only the analysis
        // thread does that.
        if Self::is_worker() {
            return None;
        }
        let cache = self.analysis_cache.lock().unwrap().clone()?;
        let restored = cache.retrieve(&key.strings())?;
        self.restore_analysis(restored);
        self.cache.lock().unwrap().get(&key).cloned()
    }
}
