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

//! A package-loader-backed, memoizing configured-target analyzer ([`TargetResolver`]) that
//! implements [`DepResolver`], including cycle detection and visibility/testonly checks
//! (`CommonPrerequisiteValidator`).

use crate::analyze_target_with;
use crate::per_thread::PerThread;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, Weak};
use zel_analysis::starlark_rule::DepResolver;
use zel_analysis::{Artifact, BuildConfigurationKey, ConfiguredTarget, DefaultInfo};
use zel_cmdline::{Label, PackageIdentifier};
use zel_packages::{AttrValue, Package, PackageLoader, RuleInstance, Target};

/// A registered `toolchain()` target discovered by expanding a toolchain pattern, along with its
/// statically-known raw `toolchain_type` label attribute (when not a `select()`).
#[derive(Debug, Clone)]
pub struct RegisteredToolchain {
    pub label: Label,
    pub raw_toolchain_type: Option<Label>,
}

#[derive(Debug, Default)]
struct ExpansionCache {
    toolchain_patterns: HashMap<String, Vec<RegisteredToolchain>>,
    all_toolchains: Option<(Vec<Label>, Vec<String>, Vec<Label>)>,
    all_exec_platforms: Option<(Vec<Label>, Vec<String>, Vec<Label>)>,
    resolved_toolchain_types: HashMap<Label, Label>,
    /// `ToolchainContextKey` -> resolution result (`ToolchainResolutionFunction` memo).
    toolchain_resolutions:
        HashMap<String, HashMap<BuildConfigurationKey, crate::toolchain::ResolvedToolchains>>,
    toolchain_resolution_hits: u64,
    toolchain_resolution_misses: u64,
}

/// Analysis-wide configuration (registered toolchains, platforms, ...).
#[derive(Debug, Clone, Default)]
pub struct AnalysisConfig {
    /// Registered `toolchain()` targets in priority order (`register_toolchains`,
    /// `--extra_toolchains`).
    pub registered_toolchains: Vec<Label>,
    /// `--extra_execution_platforms`.
    pub extra_execution_platforms: Vec<Label>,
    /// Toolchain target patterns (`--extra_toolchains` first, then `register_toolchains` of the
    /// module graph) expanded lazily by `expander` on the first toolchain resolution.
    pub toolchain_patterns: Vec<String>,
    /// Number of leading entries in `toolchain_patterns` from `--extra_toolchains` (always
    /// eagerly validated before lazy external-module pattern expansion).
    pub extra_toolchain_pattern_count: usize,
    /// Execution platform patterns (`--extra_execution_platforms`, then
    /// `register_execution_platforms`), expanded lazily like `toolchain_patterns`.
    pub execution_platform_patterns: Vec<String>,
    /// Workspace platform mappings, applied after configuration transitions.
    pub platform_mapping: crate::platform_mapping::PlatformMapping,
    pub expander: Option<Arc<dyn PatternExpander>>,
    pub allow_unresolved_symlinks: bool,
    /// `--noincompatible_compact_repo_mapping_manifest`.
    pub no_compact_repo_mapping: bool,
    /// `--check_visibility` (default true).
    pub check_visibility: bool,
    /// `--host_platform` (default: the auto-detected host platform).
    pub host_platform: Option<Label>,
    /// Canonical name of the `platforms` repository as resolved by Bzlmod (default `platforms`).
    pub platforms_repo: String,
    /// `--shell_executable` (`ShellConfiguration`): the shell genrules run under.
    pub shell_executable: Option<String>,
    /// `--experimental_sibling_repository_layout`.
    pub sibling_repository_layout: bool,
    /// Main repository name used for runfiles location expansion.
    pub workspace_name: String,
    /// Packages selected by `--experimental_lazy_macro_expansion_packages`.
    pub lazy_macro_expansion_packages: Vec<String>,
    expansion_cache: Arc<Mutex<ExpansionCache>>,
}

/// Expands registered toolchain / execution-platform target patterns into rule labels.
pub trait PatternExpander: Send + Sync + std::fmt::Debug {
    /// Targets of rule class `rule_class` matched by `patterns`, in order.
    fn expand(&self, patterns: &[String], rule_class: &str) -> Result<Vec<Label>, String>;

    /// Hint that `patterns` are about to be expanded one by one: lets an implementation load the
    /// packages they name together instead of one after the other.
    fn prefetch_toolchain_patterns(&self, _patterns: &[String]) {}

    /// Expands a single `toolchain` pattern, also returning each matched `toolchain()` rule's
    /// statically-known `toolchain_type` label attribute when available.
    fn expand_toolchain_pattern(&self, pattern: &str) -> Result<Vec<RegisteredToolchain>, String> {
        self.expand(std::slice::from_ref(&pattern.to_string()), "toolchain")
            .map(|ls| {
                ls.into_iter()
                    .map(|label| RegisteredToolchain {
                        label,
                        raw_toolchain_type: None,
                    })
                    .collect()
            })
    }

    /// Applies exclusions in registration order, retaining positive-pattern groups for priority.
    fn expand_toolchain_patterns(
        &self,
        patterns: &[String],
    ) -> Result<Vec<Vec<RegisteredToolchain>>, String> {
        let mut groups: Vec<Vec<RegisteredToolchain>> = Vec::new();
        for pattern in patterns {
            if let Some(exclusion) = pattern.strip_prefix('-') {
                let excluded = self.expand_toolchain_pattern(exclusion)?;
                for group in &mut groups {
                    group.retain(|tc| !excluded.iter().any(|other| other.label == tc.label));
                }
                groups.push(Vec::new());
            } else {
                groups.push(self.expand_toolchain_pattern(pattern)?);
            }
        }
        Ok(groups)
    }

    /// True only for the default `LoaderExpander` installed automatically by
    /// [`TargetResolver::new`] when `AnalysisConfig::expander` is `None`.
    fn is_default_loader_expander(&self) -> bool {
        false
    }
}

impl AnalysisConfig {
    pub fn workspace_name(&self) -> &str {
        if self.workspace_name.is_empty() {
            "_main"
        } else {
            &self.workspace_name
        }
    }

    /// Loads the packages of all registered toolchain patterns together, ahead of expanding them
    /// one at a time (memoized expansions are skipped).
    pub fn prefetch_toolchain_patterns(&self) {
        let Some(e) = &self.expander else { return };
        let pending: Vec<String> = {
            let cache = self.expansion_cache.lock().unwrap();
            self.toolchain_patterns
                .iter()
                .filter(|p| !cache.toolchain_patterns.contains_key(p.as_str()))
                .cloned()
                .collect()
        };
        if pending.len() > 1 {
            static REPORTED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if zel_util::phase_timing::enabled()
                && !REPORTED.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                zel_util::phase_timing::mark(&format!(
                    "prefetch {} registered toolchain patterns [{}]",
                    pending.len(),
                    pending.join(", ")
                ));
            }
            e.prefetch_toolchain_patterns(&pending);
        }
    }

    /// Expands one registered toolchain target pattern (memoized per pattern string).
    pub fn expand_toolchain_pattern(
        &self,
        pattern: &str,
    ) -> Result<Vec<RegisteredToolchain>, String> {
        if let Some(cached) = self
            .expansion_cache
            .lock()
            .unwrap()
            .toolchain_patterns
            .get(pattern)
        {
            return Ok(cached.clone());
        }
        let Some(e) = &self.expander else {
            return Ok(Vec::new());
        };
        let started = std::time::Instant::now();
        let expanded = e.expand_toolchain_pattern(pattern);
        let elapsed = started.elapsed();
        if elapsed >= std::time::Duration::from_secs(1) && zel_util::phase_timing::enabled() {
            let end = zel_util::phase_timing::epoch_secs();
            eprintln!(
                "zel: slow toolchain pattern expansion: {pattern} took {:.1}s ({:.3} to {end:.3})",
                elapsed.as_secs_f64(),
                end - elapsed.as_secs_f64()
            );
        }
        let expanded = expanded?;
        self.expansion_cache
            .lock()
            .unwrap()
            .toolchain_patterns
            .insert(pattern.to_string(), expanded.clone());
        Ok(expanded)
    }

    pub(crate) fn cached_toolchain_type(&self, raw: &Label) -> Option<Label> {
        self.expansion_cache
            .lock()
            .unwrap()
            .resolved_toolchain_types
            .get(raw)
            .cloned()
    }

    pub(crate) fn cache_toolchain_type(&self, raw: Label, resolved: Label) {
        self.expansion_cache
            .lock()
            .unwrap()
            .resolved_toolchain_types
            .insert(raw, resolved);
    }

    /// Looks up a memoized toolchain resolution (counts a hit or a miss).
    pub(crate) fn cached_toolchain_resolution(
        &self,
        key: &str,
        cfg: &BuildConfigurationKey,
    ) -> Option<crate::toolchain::ResolvedToolchains> {
        let mut cache = self.expansion_cache.lock().unwrap();
        let found = cache
            .toolchain_resolutions
            .get(key)
            .and_then(|m| m.get(cfg))
            .cloned();
        if found.is_some() {
            cache.toolchain_resolution_hits += 1;
        } else {
            cache.toolchain_resolution_misses += 1;
        }
        found
    }

    pub(crate) fn cache_toolchain_resolution(
        &self,
        key: String,
        cfg: &BuildConfigurationKey,
        resolved: crate::toolchain::ResolvedToolchains,
    ) {
        self.expansion_cache
            .lock()
            .unwrap()
            .toolchain_resolutions
            .entry(key)
            .or_default()
            .insert(cfg.clone(), resolved);
    }

    /// `(hits, misses)` of the toolchain resolution memo since the last command started.
    pub fn toolchain_resolution_memo_stats(&self) -> (u64, u64) {
        let cache = self.expansion_cache.lock().unwrap();
        (
            cache.toolchain_resolution_hits,
            cache.toolchain_resolution_misses,
        )
    }

    pub(crate) fn clear_caches(&self) {
        let mut cache = self.expansion_cache.lock().unwrap();
        cache.toolchain_resolutions.clear();
        cache.toolchain_resolution_hits = 0;
        cache.toolchain_resolution_misses = 0;
        cache.toolchain_patterns.clear();
        cache.all_toolchains = None;
        cache.all_exec_platforms = None;
        cache.resolved_toolchain_types.clear();
    }

    /// All registered toolchains in priority order: explicit labels, then expanded patterns
    /// (memoized).
    pub fn all_registered_toolchains(&self) -> Result<Vec<Label>, String> {
        {
            let cache = self.expansion_cache.lock().unwrap();
            if let Some((explicit, patterns, res)) = &cache.all_toolchains {
                if *explicit == self.registered_toolchains && *patterns == self.toolchain_patterns {
                    return Ok(res.clone());
                }
            }
        }
        let mut out = self.registered_toolchains.clone();
        if let (Some(expander), false) = (&self.expander, self.toolchain_patterns.is_empty()) {
            let groups = if self.toolchain_patterns.iter().any(|p| p.starts_with('-')) {
                let count = self
                    .extra_toolchain_pattern_count
                    .min(self.toolchain_patterns.len());
                let mut ordered = self.toolchain_patterns.clone();
                ordered[..count].reverse();
                let mut groups = expander.expand_toolchain_patterns(&ordered)?;
                groups[..count].reverse();
                groups
            } else {
                self.toolchain_patterns
                    .iter()
                    .map(|p| self.expand_toolchain_pattern(p))
                    .collect::<Result<Vec<_>, _>>()?
            };
            for group in groups {
                for tc in group {
                    if !out.contains(&tc.label) {
                        out.push(tc.label);
                    }
                }
            }
        }
        if self.expander.is_some() || self.toolchain_patterns.is_empty() {
            self.expansion_cache.lock().unwrap().all_toolchains = Some((
                self.registered_toolchains.clone(),
                self.toolchain_patterns.clone(),
                out.clone(),
            ));
        }
        Ok(out)
    }

    /// Label of the execution platform used for `cfg = "exec"` dependencies of rules that do not
    /// resolve toolchains: the first registered execution platform, else the host platform.
    pub fn default_exec_platform(&self) -> String {
        if let Ok(v) = self.all_execution_platforms() {
            if let Some(f) = v.first() {
                return f.canonical_form();
            }
        }
        match &self.host_platform {
            Some(h) => h.canonical_form(),
            None => format!(
                "@@{}//host:host",
                self.platforms_repo.trim_start_matches('@')
            ),
        }
    }

    /// All registered execution platforms in priority order (excluding the host fallback),
    /// memoized.
    pub fn all_execution_platforms(&self) -> Result<Vec<Label>, String> {
        {
            let cache = self.expansion_cache.lock().unwrap();
            if let Some((explicit, patterns, res)) = &cache.all_exec_platforms {
                if *explicit == self.extra_execution_platforms
                    && *patterns == self.execution_platform_patterns
                {
                    return Ok(res.clone());
                }
            }
        }
        let mut out = self.extra_execution_platforms.clone();
        if let (Some(e), false) = (&self.expander, self.execution_platform_patterns.is_empty()) {
            for l in e.expand(&self.execution_platform_patterns, "platform")? {
                if !out.contains(&l) {
                    out.push(l);
                }
            }
        }
        if self.expander.is_some() || self.execution_platform_patterns.is_empty() {
            self.expansion_cache.lock().unwrap().all_exec_platforms = Some((
                self.extra_execution_platforms.clone(),
                self.execution_platform_patterns.clone(),
                out.clone(),
            ));
        }
        Ok(out)
    }

    pub fn new() -> Self {
        Self {
            allow_unresolved_symlinks: true,
            check_visibility: true,
            platforms_repo: "platforms".to_string(),
            workspace_name: "_main".to_string(),
            ..Default::default()
        }
    }

    /// Deterministic digest of the analysis-affecting settings compared by
    /// [`matches_for_reuse`](Self::matches_for_reuse); two configs with equal digests analyze
    /// identically. Part of the remote analysis cache's version fingerprint.
    pub fn fingerprint(&self) -> [u8; 32] {
        let Self {
            registered_toolchains,
            extra_execution_platforms,
            toolchain_patterns,
            extra_toolchain_pattern_count,
            execution_platform_patterns,
            platform_mapping,
            expander: _,
            allow_unresolved_symlinks,
            no_compact_repo_mapping,
            check_visibility,
            host_platform,
            platforms_repo,
            shell_executable,
            sibling_repository_layout,
            workspace_name,
            expansion_cache: _,
            lazy_macro_expansion_packages,
        } = self;
        let text = format!(
            "{registered_toolchains:?}|{extra_execution_platforms:?}|{toolchain_patterns:?}|\
             {extra_toolchain_pattern_count}|{execution_platform_patterns:?}|{platform_mapping:?}|\
             {allow_unresolved_symlinks}|{no_compact_repo_mapping}|{check_visibility}|\
             {host_platform:?}|{platforms_repo}|{shell_executable:?}|{sibling_repository_layout}|\
             {workspace_name}|{lazy_macro_expansion_packages:?}"
        );
        zel_util::sha256::digest(text.as_bytes())
    }

    /// Whether another command's `AnalysisConfig` has identical analysis-affecting settings,
    /// allowing an existing `TargetResolver` (and its toolchain/platform expansion caches) to be
    /// reused across commands when no inputs changed.
    ///
    /// Uses exhaustive struct destructuring so adding any field to `AnalysisConfig` forces a
    /// compile-time decision on how it participates in cache compatibility.
    pub fn matches_for_reuse(&self, other: &Self) -> bool {
        let Self {
            registered_toolchains,
            extra_execution_platforms,
            toolchain_patterns,
            extra_toolchain_pattern_count,
            execution_platform_patterns,
            platform_mapping,
            expander,
            allow_unresolved_symlinks,
            no_compact_repo_mapping,
            check_visibility,
            host_platform,
            platforms_repo,
            shell_executable,
            sibling_repository_layout,
            workspace_name,
            lazy_macro_expansion_packages,
            // Derived memoization cache invalidated via `state_generation` whenever inputs change.
            expansion_cache: _,
        } = self;
        let Self {
            registered_toolchains: o_registered_toolchains,
            extra_execution_platforms: o_extra_execution_platforms,
            toolchain_patterns: o_toolchain_patterns,
            extra_toolchain_pattern_count: o_extra_toolchain_pattern_count,
            execution_platform_patterns: o_execution_platform_patterns,
            platform_mapping: o_platform_mapping,
            expander: o_expander,
            allow_unresolved_symlinks: o_allow_unresolved_symlinks,
            no_compact_repo_mapping: o_no_compact_repo_mapping,
            check_visibility: o_check_visibility,
            host_platform: o_host_platform,
            platforms_repo: o_platforms_repo,
            shell_executable: o_shell_executable,
            sibling_repository_layout: o_sibling_repository_layout,
            workspace_name: o_workspace_name,
            lazy_macro_expansion_packages: o_lazy_macro_expansion_packages,
            expansion_cache: _,
        } = other;
        let expander_matches = match (expander, o_expander) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                Arc::ptr_eq(a, b)
                    || (a.is_default_loader_expander() && b.is_default_loader_expander())
            }
            (Some(a), None) => a.is_default_loader_expander(),
            (None, Some(b)) => b.is_default_loader_expander(),
        };
        registered_toolchains == o_registered_toolchains
            && extra_execution_platforms == o_extra_execution_platforms
            && toolchain_patterns == o_toolchain_patterns
            && extra_toolchain_pattern_count == o_extra_toolchain_pattern_count
            && execution_platform_patterns == o_execution_platform_patterns
            && platform_mapping == o_platform_mapping
            && expander_matches
            && allow_unresolved_symlinks == o_allow_unresolved_symlinks
            && no_compact_repo_mapping == o_no_compact_repo_mapping
            && check_visibility == o_check_visibility
            && host_platform == o_host_platform
            && platforms_repo == o_platforms_repo
            && shell_executable == o_shell_executable
            && sibling_repository_layout == o_sibling_repository_layout
            && workspace_name == o_workspace_name
            && lazy_macro_expansion_packages == o_lazy_macro_expansion_packages
    }
}

mod analysis_cache;
pub use analysis_cache::{
    AnalysisCache, AnalysisKey, AnalysisNode, AnalysisNodeExport, RestoredAnalysis,
};

/// A list of dependency edges that rejects duplicates in O(1) per label instead of scanning the
/// whole list: a target with thousands of dependencies (a big `filegroup`) otherwise costs
/// quadratically many label and configuration comparisons.
#[derive(Debug, Clone)]
struct EdgeVec<E> {
    items: Vec<E>,
    /// Slots by label; built only once the list is long enough for a linear scan to hurt, because
    /// most targets have a handful of edges and a per-target hash map then costs more than the edges.
    by_label: Option<HashMap<Label, Vec<usize>>>,
}

/// Edges at or below this length are searched linearly.
const EDGE_INDEX_THRESHOLD: usize = 24;

impl<E> Default for EdgeVec<E> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            by_label: None,
        }
    }
}

impl<E> std::ops::Deref for EdgeVec<E> {
    type Target = Vec<E>;
    fn deref(&self) -> &Vec<E> {
        &self.items
    }
}

impl<E> IntoIterator for EdgeVec<E> {
    type Item = E;
    type IntoIter = std::vec::IntoIter<E>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}

impl<'a, E> IntoIterator for &'a EdgeVec<E> {
    type Item = &'a E;
    type IntoIter = std::slice::Iter<'a, E>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

/// The label an edge entry is about.
trait EdgeLabel {
    fn edge_label(&self) -> &Label;
}

impl EdgeLabel for (Label, Arc<BuildConfigurationKey>) {
    fn edge_label(&self) -> &Label {
        &self.0
    }
}

impl EdgeLabel for (Arc<str>, Label, Arc<BuildConfigurationKey>) {
    fn edge_label(&self) -> &Label {
        &self.1
    }
}

impl<E: EdgeLabel> EdgeVec<E> {
    fn from_vec(items: Vec<E>) -> Self {
        let mut edges = Self {
            items,
            by_label: None,
        };
        if edges.items.len() > EDGE_INDEX_THRESHOLD {
            let mut index: HashMap<Label, Vec<usize>> = HashMap::new();
            for (i, e) in edges.items.iter().enumerate() {
                index.entry(e.edge_label().clone()).or_default().push(i);
            }
            edges.by_label = Some(index);
        }
        edges
    }

    /// Appends `entry` unless an already recorded entry for `label` satisfies `same`.
    fn push_unique(&mut self, label: &Label, entry: E, same: impl Fn(&E) -> bool) {
        match &mut self.by_label {
            None => {
                if self
                    .items
                    .iter()
                    .any(|e| e.edge_label() == label && same(e))
                {
                    return;
                }
                self.items.push(entry);
                if self.items.len() > EDGE_INDEX_THRESHOLD {
                    let mut index: HashMap<Label, Vec<usize>> = HashMap::new();
                    for (i, e) in self.items.iter().enumerate() {
                        index.entry(e.edge_label().clone()).or_default().push(i);
                    }
                    self.by_label = Some(index);
                }
            }
            Some(index) => {
                let slots = index.entry(label.clone()).or_default();
                if slots.iter().any(|&i| same(&self.items[i])) {
                    return;
                }
                slots.push(self.items.len());
                self.items.push(entry);
            }
        }
    }
}

pub struct TargetResolver {
    /// Remote analysis cache consulted before a node is analyzed (see [`AnalysisCache`]).
    analysis_cache: Mutex<Option<Arc<dyn AnalysisCache>>>,
    loader: Arc<PackageLoader>,
    pub config: AnalysisConfig,
    packages: Mutex<HashMap<PackageIdentifier, Arc<Package>>>,
    project_inputs: Mutex<HashMap<zel_vfs::PathFragment, ProjectInput>>,
    project_directories: Mutex<HashMap<Label, Option<Vec<String>>>>,
    /// `scoped_configuration` of each configuration, when the result does not depend on the
    /// target (no flag has `PROJECT` scope). It runs for every dependency lookup, including
    /// cache hits, and walks every Starlark flag of the configuration.
    scoped_memo: Mutex<HashMap<BuildConfigurationKey, Option<BuildConfigurationKey>>>,
    package_pieces: Mutex<HashMap<(PackageIdentifier, String), Arc<Package>>>,
    cache: Mutex<HashMap<NodeKey, Arc<ConfiguredTarget>>>,
    stack: PerThread<NodeKey>,
    /// The configurations of `stack` (for the full checksums printed in cycle reports).
    stack_cfg: PerThread<BuildConfigurationKey>,
    /// Memo of Starlark transition results (`StarlarkTransitionCache`).
    transition_cache: zel_analysis::transition::TransitionCache,
    pkg_sets: Mutex<HashMap<NodeKey, zel_analysis::nested_set::NSet<zel_analysis::PkgMeta>>>,
    /// Interned repository mappings, shared by every `PkgMeta` with equal content (see `pkg_meta`).
    #[allow(clippy::type_complexity)]
    repo_mappings:
        Mutex<HashMap<Vec<(String, String)>, zel_util::shared_map::Shared<Vec<(String, String)>>>>,
    /// The interned mapping `pkg_meta` last built for each repository, with the repository
    /// mapping it was built from: an equal mapping (usually the same shared one) is reused
    /// without listing its entries again.
    #[allow(clippy::type_complexity)]
    pkg_meta_mappings: Mutex<
        HashMap<
            String,
            (
                zel_cmdline::RepositoryMapping,
                zel_util::shared_map::Shared<Vec<(String, String)>>,
            ),
        >,
    >,
    /// `CyclesReporter`: cycles (as sorted `label (config)` sets) already printed in full.
    reported_cycles: Mutex<std::collections::HashSet<Vec<String>>>,
    /// Post-analysis queries print cycles in key-hash order themselves: report every cycle in full.
    defer_cycle_dedup: std::sync::atomic::AtomicBool,
    /// Analysis completion order (dependencies before dependents).
    order: Mutex<Vec<Arc<ConfiguredTarget>>>,
    /// Bumped (after the change is visible) whenever `order`, `all_deps` or `aspects` change, so
    /// [`reachable_targets`](Self::reachable_targets) can reuse its last answer.
    reach_epoch: std::sync::atomic::AtomicU64,
    /// Bumped whenever analyzed targets are removed or replaced (not when the graph only grows):
    /// per-target memo entries stay valid across growth because an analyzed target and its
    /// dependencies never change.
    ct_memo_gen: std::sync::atomic::AtomicU64,
    reach_cache: Mutex<Vec<ReachCache>>,
    graph_memo: Mutex<HashMap<&'static str, GraphMemoEntry>>,
    /// Per configured target derived values (see [`ct_memo_get`](Self::ct_memo_get)), valid for
    /// the graph epoch in the first field.
    ct_memo: Mutex<CtMemo>,
    /// Memoized aspect applications (see `DepResolver::aspect_cache_get`).
    aspects: Mutex<HashMap<String, Arc<ConfiguredTarget>>>,
    exec_aspects: Mutex<(Vec<zel_starlark::Value>, BTreeMap<String, String>)>,
    active_exec_aspects: PerThread<NodeKey>,
    /// Set once top-level CLI `--aspects` have been applied via `analyze_with_aspects`.
    /// Resolvers with CLI aspects must not be reused by subsequent commands without those aspects.
    has_cli_aspects: std::sync::atomic::AtomicBool,
    /// Active `(owner_key, rule_stack_depth)` stack while evaluating aspects, so extra
    /// dependencies pulled in by aspects are recorded in `all_deps` under the aspected target
    /// without mutating `stack` or `edges`.
    #[allow(clippy::type_complexity)]
    aspect_owners: PerThread<(NodeKey, usize)>,
    /// Direct dependency edges of configured targets as seen by `check_dependency` (consumer
    /// key -> deps in attribute order); used by `cquery`.
    #[allow(clippy::type_complexity)]
    edges: Mutex<HashMap<NodeKey, EdgeVec<(Label, Arc<BuildConfigurationKey>)>>>,
    /// Direct dependency edges with their attribute names for environment refinement.
    #[allow(clippy::type_complexity)]
    constraint_edges:
        Mutex<HashMap<NodeKey, EdgeVec<(Arc<str>, Label, Arc<BuildConfigurationKey>)>>>,
    /// Attribute prerequisites of each analyzed target, excluding pseudo attributes
    /// (`$toolchains`, `[toolchain dependency: ...]`, ...) and edges added by aspects. Used for
    /// `--analysis_testing_deps_limit`.
    #[allow(clippy::type_complexity)]
    prerequisite_edges: Mutex<HashMap<NodeKey, EdgeVec<(Label, Arc<BuildConfigurationKey>)>>>,
    /// All analysis dependency edges recorded across `analyze()` calls (including toolchains,
    /// output files, aliases, transitions, and aspect targets) for root-scoped graph queries.
    #[allow(clippy::type_complexity)]
    all_deps: Mutex<HashMap<NodeKey, Vec<NodeKey>>>,
    /// Distinct configurations and attribute names seen on recorded edges, so the three edge maps
    /// share one copy of each instead of cloning a configuration per edge.
    /// Shared copies of the configurations edge records refer to, by content hash.
    edge_configs: Mutex<HashMap<u64, Vec<Arc<BuildConfigurationKey>>>>,
    edge_attrs: Mutex<HashSet<Arc<str>>>,
    /// Analysis-time rule warnings (`ruleContext.ruleWarning`), in the order they were reported.
    warnings: Mutex<Vec<String>>,
    /// Deprecated-prerequisite warnings reported while a consumer's edges were validated, keyed by
    /// the consumer's label; folded into that configured target's `warnings` so cached and
    /// remotely restored analysis replays them.
    edge_warnings: Mutex<HashMap<NodeKey, Vec<String>>>,
    me: Weak<TargetResolver>,
    par: parallel::ParallelAnalysis,
}

/// What a file read while scoping configuration (`PROJECT.scl`, `BUILD` probes, observed
/// `.bzl` files) looked like, following symlinks.
#[derive(Clone, PartialEq, Eq)]
pub enum ProjectInput {
    Missing,
    File(Vec<u8>),
    Other,
}

impl ProjectInput {
    /// Observes `path` exactly as project scoping does.
    pub fn read(
        fs: &dyn zel_vfs::FileSystem,
        path: &zel_vfs::PathFragment,
    ) -> Result<Self, String> {
        match fs.stat_if_found(path, true).map_err(|e| e.to_string())? {
            None => Ok(Self::Missing),
            Some(status) if status.is_file => fs
                .read_file(path)
                .map(Self::File)
                .map_err(|e| e.to_string()),
            Some(_) => Ok(Self::Other),
        }
    }

    /// Stable digest of the observation, for dependency validation.
    pub fn fingerprint(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        match self {
            Self::Missing => bytes.push(0),
            Self::File(content) => {
                bytes.push(1);
                bytes.extend_from_slice(content);
            }
            Self::Other => bytes.push(2),
        }
        zel_util::sha256::digest(&bytes).to_vec()
    }
}

/// Key under which a target's `TransitiveVisibilityProvider` (a list of package group labels) is
/// stored in [`ConfiguredTarget::providers`].
const TRANSITIVE_VISIBILITY_PROVIDER: &str = "TransitiveVisibilityProvider";

fn transitive_visibility_groups(ct: &ConfiguredTarget) -> Vec<String> {
    match ct.providers.get(TRANSITIVE_VISIBILITY_PROVIDER) {
        Some(zel_starlark::Value::List(l)) => l
            .lock()
            .unwrap()
            .elements
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

type CtMemoEntry = (Arc<ConfiguredTarget>, Arc<dyn std::any::Any + Send + Sync>);

/// Values derived from one configured target, keyed by the target's address. Each entry holds
/// the target, so the address cannot be reused while the entry exists.
#[derive(Default)]
struct CtMemo {
    epoch: u64,
    entries: HashMap<(&'static str, usize), CtMemoEntry>,
}

/// A derived value cached by [`TargetResolver::graph_memo_put`].
struct GraphMemoEntry {
    epoch: u64,
    shape: (usize, usize, usize),
    fingerprint: Vec<usize>,
    value: Arc<dyn std::any::Any + Send + Sync>,
}

/// Entries [`TargetResolver::ct_memo_put`] tolerates beyond a few per graph target (the stale
/// copies of top-level targets a command leaves behind) before it starts over.
const CT_MEMO_SLACK: usize = 4096;
/// Memo names per configured target times aspect and per-command clones: a generous upper bound
/// so that a normal fill never reaches the limit.
const CT_MEMO_PER_TARGET: usize = 8;

/// How many [`TargetResolver::reachable_targets`] answers are kept.
const REACH_CACHE_SLOTS: usize = 16;

/// A recent [`TargetResolver::reachable_targets`] answer, valid while `epoch` is current.
struct ReachCache {
    epoch: u64,
    /// `(order, all_deps, aspects)` lengths: a cheap second guard for code that changes the graph
    /// without bumping `epoch`.
    shape: (usize, usize, usize),
    roots: Vec<NodeKey>,
    result: Vec<Arc<ConfiguredTarget>>,
}

mod invalidation;
mod parallel;
pub use invalidation::PackageInvalidation;

type NodeKey = zel_analysis::serialization::NodeKey;

fn key(label: &Label, cfg: &BuildConfigurationKey) -> NodeKey {
    NodeKey::new(label, cfg)
}

/// [`PatternExpander`] backed by a [`PackageLoader`] (`PatternResolver` semantics: `:all`,
/// `/...`, single labels; canonical `@@repo//...` patterns as produced by Bzlmod).
struct LoaderExpander {
    loader: Arc<PackageLoader>,
}

impl std::fmt::Debug for LoaderExpander {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoaderExpander")
    }
}

/// The toolchain types a registered non-`toolchain` rule target requires, when it requires any.
fn misconfigured_toolchain_types(t: &Target) -> Option<Vec<Label>> {
    let Target::Rule(r) = t else { return None };
    let spec = r.extra.rule_class.as_ref()?.starlark.as_ref()?;
    let mut types = crate::toolchain_requests(spec.kwargs.get("toolchains"));
    // Subrules and exec groups declare toolchains that analysis resolves too.
    let subrules = spec
        .kwargs
        .get("subrules")
        .and_then(|v| zel_starlark::eval::builtins::value_to_sequence(v).ok())
        .unwrap_or_default();
    crate::merge_subrule_toolchain_requests(&mut types, &subrules);
    if let Some(zel_starlark::Value::Dict(d)) = spec.kwargs.get("exec_groups") {
        for (_, g) in d.lock().unwrap().items() {
            if let zel_starlark::Value::Struct(gs) = &g {
                for req in crate::toolchain_requests(gs.fields.get("toolchains")) {
                    if !types.iter().any(|x| x.toolchain_type == req.toolchain_type) {
                        types.push(req);
                    }
                }
            }
        }
    }
    if types.is_empty() {
        None
    } else {
        Some(types.into_iter().map(|t| t.toolchain_type).collect())
    }
}

impl LoaderExpander {
    /// The alias chain (the registered target first) ending in a rule that requires toolchains,
    /// with the toolchain types it requires. Only plain-label `actual`s are followed.
    fn misconfigured_platform_chain(&self, t: &Target) -> Option<(Vec<Label>, Vec<Label>)> {
        use zel_packages::attr::AttrValue;
        let mut chain = vec![t.label().clone()];
        let mut cur = t.clone();
        for _ in 0..16 {
            if let Some(types) = misconfigured_toolchain_types(&cur) {
                return Some((chain, types));
            }
            let Target::Rule(r) = &cur else { return None };
            if r.rule_class != "alias" {
                return None;
            }
            let Some(AttrValue::Label(Some(next))) = r.attr_or_default("actual") else {
                return None;
            };
            let pkg = self.loader.load_package(next.package_identifier()).ok()?;
            cur = pkg.targets.get(next.name())?.clone();
            if chain.contains(cur.label()) {
                return None;
            }
            chain.push(cur.label().clone());
        }
        None
    }
}

impl LoaderExpander {
    fn expand_one(
        &self,
        p: &str,
        rule_class: &str,
        negative: bool,
    ) -> Result<Vec<(Label, Label, Option<Label>)>, String> {
        let pr =
            zel_packages::PatternResolver::new(self.loader.clone(), zel_vfs::PathFragment::empty());
        let explicit = !(p.ends_with(":all")
            || p.ends_with("/...")
            || p.ends_with(":*")
            || p.ends_with(":all-targets"));
        let outcome = pr.resolve_patterns(std::slice::from_ref(&p.to_string()));
        if let Some(e) = outcome.errors.first() {
            let summary = format!(
                "invalid registered {} '{}': {}",
                if rule_class == "toolchain" {
                    "toolchain"
                } else {
                    "execution platform"
                },
                p,
                e.message
            );
            let mut lines: Vec<String> = outcome
                .events
                .iter()
                .filter(|ev| ev.kind == zel_packages::lookup::EventKind::Error)
                .map(zel_packages::PackageEvent::render)
                .collect();
            if lines.is_empty() {
                return Err(summary);
            }
            lines.push(format!("ERROR: {summary}"));
            return Err(lines.join("\n"));
        }
        if explicit && outcome.targets.is_empty() {
            if let Ok(l) = Label::parse_canonical(p)
                .or_else(|_| Label::parse_canonical(&format!("//{}", p.trim_start_matches("//"))))
            {
                if let Ok(pkg) = self.loader.load_package(l.package_identifier()) {
                    if let Err(msg) = pkg.get_target(l.name(), &*self.loader.config().lookup.fs) {
                        return Err(format!(
                            "invalid registered {} '{}': {}",
                            if rule_class == "toolchain" {
                                "toolchain"
                            } else {
                                "execution platform"
                            },
                            p,
                            msg
                        ));
                    }
                }
            }
        }
        let mut out = Vec::new();
        // Registered labels already in `out`: a registered pattern such as `@go_toolchains//:all`
        // names thousands of targets, so a linear scan of `out` per target is quadratic.
        let mut registered: std::collections::HashSet<Label> = std::collections::HashSet::new();
        for t in outcome.targets {
            let original = t.label().clone();
            if negative {
                out.push((original.clone(), original, None));
                continue;
            }
            let mut resolved_rule: Option<RuleInstance> = match &t {
                Target::Rule(r) => Some(r.clone()),
                _ => None,
            };
            // `RegisteredToolchainsFunction` resolves the patterns with
            // `FilteringPolicies.ruleTypeExplicit("toolchain")`: a wildcard pattern keeps only
            // targets whose rule class is exactly the wanted one, so an `alias` that matched
            // `:all` is dropped and its `actual` package is never loaded. Only an explicitly
            // named target is kept and followed.
            if let Some(ref r0) = resolved_rule {
                if r0.rule_class == "alias" && !explicit {
                    resolved_rule = None;
                } else if r0.rule_class == "alias" {
                    let mut cur_r = r0.clone();
                    let mut visited = std::collections::HashSet::new();
                    resolved_rule = None;
                    for _ in 0..16 {
                        if !visited.insert(cur_r.label.clone()) {
                            break;
                        }
                        if cur_r.rule_class == rule_class {
                            resolved_rule = Some(cur_r);
                            break;
                        }
                        if cur_r.rule_class != "alias" {
                            break;
                        }
                        let Some(AttrValue::Label(Some(next))) = cur_r.attr_or_default("actual")
                        else {
                            break;
                        };
                        let Ok(npkg) = self.loader.load_package(next.package_identifier()) else {
                            break;
                        };
                        let Some(Target::Rule(nr)) = npkg.targets.get(next.name()) else {
                            break;
                        };
                        cur_r = nr.clone();
                    }
                }
            }
            match resolved_rule {
                Some(r) if r.rule_class == rule_class => {
                    if registered.insert(original.clone()) {
                        let raw_ty = if rule_class == "toolchain" {
                            match r.attr_or_default("toolchain_type") {
                                Some(AttrValue::Label(Some(tl))) => Some(tl),
                                _ => None,
                            }
                        } else {
                            None
                        };
                        out.push((original, r.label, raw_ty));
                    }
                }
                _ if explicit
                    && rule_class == "toolchain"
                    && misconfigured_toolchain_types(&t).is_some() =>
                {
                    // `RegisteredToolchainsCycleReporter`: analysing the registered target itself
                    // requires toolchains, which requires `RegisteredToolchains` again.
                    let types = misconfigured_toolchain_types(&t).unwrap_or_default();
                    let joined = types
                        .iter()
                        .map(Label::canonical_form)
                        .collect::<Vec<_>>()
                        .join(", ");
                    let mut msg = format!(
                        "Misconfigured toolchains: {} is declared as a toolchain but has inappropriate dependencies. Declared toolchains should be created with the 'toolchain' rule and should not have dependencies that themselves require toolchains.\n.-> RegisteredToolchains\n|   {}\n|   toolchain types {joined}",
                        t.label().canonical_form(),
                        t.label().canonical_form()
                    );
                    for ty in &types {
                        let _ = write!(msg, "\n|   toolchain type {}", ty.canonical_form());
                    }
                    msg.push_str("\n`-- RegisteredToolchains");
                    return Err(msg);
                }
                _ if explicit
                    && rule_class == "platform"
                    && let Some((chain, types)) = self.misconfigured_platform_chain(&t) =>
                {
                    // `RegisteredExecutionPlatformsCycleReporter`: a registered platform target
                    // (or an alias chain ending in one) that itself requires toolchain
                    // resolution.
                    let joined = types
                        .iter()
                        .map(Label::canonical_form)
                        .collect::<Vec<_>>()
                        .join(", ");
                    let mut msg = format!(
                        "Misconfigured execution platforms: {} is declared as a platform but has inappropriate dependencies. Execution platforms should not have dependencies that themselves require toolchain resolution.\n.-> toolchain types {joined}\n|   RegisteredExecutionPlatforms",
                        chain[0].canonical_form()
                    );
                    for label in &chain {
                        let _ = write!(msg, "\n|   {}", label.canonical_form());
                    }
                    let _ = write!(msg, "\n`-- toolchain types {joined}");
                    return Err(msg);
                }
                _ if explicit => {
                    return Err(format!(
                        "invalid registered {} '{}': target '{}' is not a {}",
                        if rule_class == "toolchain" {
                            "toolchain"
                        } else {
                            "execution platform"
                        },
                        p,
                        t.label().canonical_form(),
                        rule_class
                    ));
                }
                _ => {}
            }
        }
        Ok(out)
    }
}

impl PatternExpander for LoaderExpander {
    fn prefetch_toolchain_patterns(&self, patterns: &[String]) {
        // Parsed exactly as the expansion parses them (main repository mapping applied), so a
        // mapped `@apparent//pkg` prefetches the repository the expansion will load. Only patterns
        // naming one package are batched; `/...` and exclusion patterns are left to the normal
        // expansion.
        let mapping = self
            .loader
            .config()
            .lookup
            .resolver
            .mapping(&zel_cmdline::RepositoryName::main());
        let mut ids: Vec<PackageIdentifier> = Vec::new();
        // Every repository a registered pattern names, `/...` ones included: Bazel requests all
        // the patterns at once (`RegisteredToolchainsFunction`), so their repositories are
        // fetched together instead of one when its pattern is reached.
        let mut repos: Vec<zel_cmdline::RepositoryName> = Vec::new();
        for p in patterns {
            let Ok(parsed) = zel_cmdline::SignedTargetPattern::parse_with(
                p,
                &zel_vfs::PathFragment::empty(),
                &zel_cmdline::RepositoryName::main(),
                &mapping,
            ) else {
                continue;
            };
            if parsed.sign != zel_cmdline::PatternSign::Positive {
                continue;
            }
            let id = match parsed.pattern {
                zel_cmdline::TargetPattern::SingleTarget(l) => l.package_identifier().clone(),
                zel_cmdline::TargetPattern::TargetsInPackage { package, .. } => package,
                zel_cmdline::TargetPattern::TargetsBelowDirectory { directory, .. } => {
                    let repo = directory.repository();
                    if !repo.is_main() && !repos.contains(repo) {
                        repos.push(repo.clone());
                    }
                    continue;
                }
                _ => continue,
            };
            let repo = id.repository();
            if !repo.is_main() && !repos.contains(repo) {
                repos.push(repo.clone());
            }
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let resolver = self.loader.config().lookup.resolver.clone();
        if repos.len() < 2 || !resolver.can_prefetch_concurrently() {
            self.loader.prefetch_packages(&ids);
            return;
        }
        // Fetch the repositories on a bounded set of helper threads while this thread loads the
        // single-package patterns' packages.
        const MAX_CONCURRENT_FETCHES: usize = 16;
        let context = zel_util::phase_timing::context_snapshot();
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..repos.len().min(MAX_CONCURRENT_FETCHES) {
                scope.spawn(|| {
                    let _ctx = zel_util::phase_timing::adopt_context(&context);
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let Some(repo) = repos.get(i) else { break };
                        resolver.prefetch_repo(repo);
                    }
                });
            }
            self.loader.prefetch_packages(&ids);
        });
    }

    fn expand(&self, patterns: &[String], rule_class: &str) -> Result<Vec<Label>, String> {
        if rule_class == "toolchain" && patterns.iter().any(|p| p.starts_with('-')) {
            let mut labels = Vec::new();
            for tc in self
                .expand_toolchain_patterns(patterns)?
                .into_iter()
                .flatten()
            {
                if !labels.contains(&tc.label) {
                    labels.push(tc.label);
                }
            }
            return Ok(labels);
        }
        let mut out: Vec<(Label, Label)> = Vec::new();
        for p in patterns {
            let (negative, pattern) = if rule_class == "platform" {
                match p.strip_prefix('-') {
                    Some(pattern) => (true, pattern),
                    None => (false, p.as_str()),
                }
            } else {
                (false, p.as_str())
            };
            for (original, resolved, _) in self.expand_one(pattern, rule_class, negative)? {
                if negative {
                    out.retain(|(existing, _)| existing != &original);
                } else if !out.iter().any(|(existing, _)| existing == &original) {
                    out.push((original, resolved));
                }
            }
        }
        let mut resolved = Vec::new();
        for (_, label) in out {
            if !resolved.contains(&label) {
                resolved.push(label);
            }
        }
        Ok(resolved)
    }

    fn expand_toolchain_pattern(&self, pattern: &str) -> Result<Vec<RegisteredToolchain>, String> {
        Ok(self
            .expand_one(pattern, "toolchain", false)?
            .into_iter()
            .map(|(_, label, raw_toolchain_type)| RegisteredToolchain {
                label,
                raw_toolchain_type,
            })
            .collect())
    }

    fn expand_toolchain_patterns(
        &self,
        patterns: &[String],
    ) -> Result<Vec<Vec<RegisteredToolchain>>, String> {
        let mut groups: Vec<Vec<(Label, Label, Option<Label>)>> = Vec::new();
        for pattern in patterns {
            if let Some(exclusion) = pattern.strip_prefix('-') {
                let excluded = self.expand_one(exclusion, "toolchain", true)?;
                for group in &mut groups {
                    group.retain(|(original, _, _)| {
                        !excluded.iter().any(|(other, _, _)| other == original)
                    });
                }
                groups.push(Vec::new());
            } else {
                groups.push(self.expand_one(pattern, "toolchain", false)?);
            }
        }
        Ok(groups
            .into_iter()
            .map(|group| {
                group
                    .into_iter()
                    .map(|(_, label, raw_toolchain_type)| RegisteredToolchain {
                        label,
                        raw_toolchain_type,
                    })
                    .collect()
            })
            .collect())
    }

    fn is_default_loader_expander(&self) -> bool {
        true
    }
}

impl TargetResolver {
    pub fn new(loader: Arc<PackageLoader>, mut config: AnalysisConfig) -> Arc<Self> {
        if config.expander.is_none() {
            config.expander = Some(Arc::new(LoaderExpander {
                loader: loader.clone(),
            }));
        }
        Arc::new_cyclic(|me| Self {
            analysis_cache: Mutex::new(None),
            loader,
            config,
            packages: Mutex::new(HashMap::new()),
            project_inputs: Mutex::new(HashMap::new()),
            project_directories: Mutex::new(HashMap::new()),
            scoped_memo: Mutex::new(HashMap::new()),
            package_pieces: Mutex::new(HashMap::new()),
            cache: Mutex::new(HashMap::new()),
            stack: PerThread::default(),
            stack_cfg: PerThread::default(),
            transition_cache: zel_analysis::transition::TransitionCache::default(),
            pkg_sets: Mutex::new(HashMap::new()),
            repo_mappings: Mutex::new(HashMap::new()),
            pkg_meta_mappings: Mutex::new(HashMap::new()),
            reported_cycles: Mutex::new(Default::default()),
            defer_cycle_dedup: std::sync::atomic::AtomicBool::new(false),
            order: Mutex::new(Vec::new()),
            reach_epoch: std::sync::atomic::AtomicU64::new(0),
            ct_memo_gen: std::sync::atomic::AtomicU64::new(0),
            reach_cache: Mutex::new(Vec::new()),
            graph_memo: Mutex::new(HashMap::new()),
            ct_memo: Mutex::new(CtMemo::default()),
            aspects: Mutex::new(HashMap::new()),
            exec_aspects: Mutex::new((Vec::new(), BTreeMap::new())),
            active_exec_aspects: PerThread::default(),
            has_cli_aspects: std::sync::atomic::AtomicBool::new(false),
            aspect_owners: PerThread::default(),
            edges: Mutex::new(HashMap::new()),
            constraint_edges: Mutex::new(HashMap::new()),
            edge_configs: Mutex::new(HashMap::new()),
            edge_attrs: Mutex::new(HashSet::new()),
            prerequisite_edges: Mutex::new(HashMap::new()),
            all_deps: Mutex::new(HashMap::new()),
            warnings: Mutex::new(Vec::new()),
            edge_warnings: Mutex::new(HashMap::new()),
            me: me.clone(),
            par: parallel::ParallelAnalysis::from_env(),
        })
    }

    pub fn package(&self, id: &PackageIdentifier) -> Result<Arc<Package>, String> {
        if let Some(p) = zel_util::phase_timing::locked(&self.packages, "lock:packages").get(id) {
            return Ok(p.clone());
        }
        let started = std::time::Instant::now();
        let load = {
            let _t = zel_util::phase_timing::span("package_load");
            self.loader.load_package(id)
        };
        report_slow_package_load(id, started);
        let pkg = load.map_err(|e| {
            // The events (with locations and Starlark tracebacks) precede the summary message.
            let mut lines: Vec<String> = e
                .events
                .iter()
                .filter(|ev| ev.kind == zel_packages::lookup::EventKind::Error)
                .map(zel_packages::PackageEvent::render)
                .collect();
            lines.push(e.message);
            lines.join("\n")
        })?;
        if pkg.contains_errors {
            let msgs: Vec<String> = pkg
                .events
                .iter()
                .filter(|e| e.kind == zel_packages::lookup::EventKind::Error)
                .map(zel_packages::PackageEvent::render)
                .collect();
            return Err(format!(
                "error loading package '{}': {}",
                id.package_fragment(),
                msgs.join("\n")
            ));
        }
        let pkg = Arc::new(pkg);
        zel_util::phase_timing::locked(&self.packages, "lock:packages")
            .insert(id.clone(), pkg.clone());
        Ok(pkg)
    }

    fn package_for_target(&self, label: &Label) -> Result<Arc<Package>, String> {
        if let Some(package) = zel_util::phase_timing::locked(&self.packages, "lock:packages")
            .get(label.package_identifier())
        {
            return Ok(package.clone());
        }
        let piece_key = (label.package_identifier().clone(), label.name().to_string());
        if let Some(package) = self.package_pieces.lock().unwrap().get(&piece_key) {
            return Ok(package.clone());
        }
        let started = std::time::Instant::now();
        let loaded = self
            .loader
            .load_package_for_target(label.package_identifier(), label.name());
        report_slow_package_load(label.package_identifier(), started);
        let package = loaded.map_err(|error| {
            let mut lines: Vec<String> = error
                .events
                .iter()
                .filter(|event| event.kind == zel_packages::lookup::EventKind::Error)
                .map(zel_packages::PackageEvent::render)
                .collect();
            lines.push(error.message);
            lines.join("\n")
        })?;
        if package.contains_errors {
            let messages: Vec<String> = package
                .events
                .iter()
                .filter(|event| event.kind == zel_packages::lookup::EventKind::Error)
                .map(zel_packages::PackageEvent::render)
                .collect();
            return Err(format!(
                "error loading package '{}': {}",
                label.package_identifier().package_fragment(),
                messages.join("\n")
            ));
        }
        let package = Arc::new(package);
        self.package_pieces
            .lock()
            .unwrap()
            .insert(piece_key, package.clone());
        Ok(package)
    }

    fn me(&self) -> Arc<TargetResolver> {
        self.me.upgrade().expect("resolver alive")
    }

    fn apply_platform_flags(
        &self,
        cfg: &BuildConfigurationKey,
    ) -> Result<Option<BuildConfigurationKey>, String> {
        let Some(plat_raw) = cfg.platforms.first() else {
            return Ok(None);
        };
        let resolver: Arc<dyn DepResolver> = self.me();
        let plat_ct = crate::toolchain::target_platform(cfg, &resolver, &self.config)?
            .ok_or_else(|| format!("No platform found for {plat_raw}"))?;
        let Some(zel_starlark::Value::ProviderInstance { fields, .. }) =
            plat_ct.providers.get("PlatformInfo")
        else {
            return Err(format!("Target {plat_raw} does not provide PlatformInfo"));
        };
        let Some(zel_starlark::Value::List(fl)) = fields.get("flags") else {
            return Ok(None);
        };
        let flag_strs: Vec<String> = fl
            .lock()
            .unwrap()
            .elements
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        if flag_strs.is_empty() {
            return Ok(None);
        }
        let pkg = plat_ct.actual_target_label().package_identifier().clone();
        let mapping = self
            .loader
            .config()
            .lookup
            .resolver
            .mapping(pkg.repository());
        let mut out = cfg.clone();
        let canonical = |raw: &str| {
            Label::parse_with_package_context(raw, &pkg, &mapping)
                .map(|l| l.canonical_form())
                .map_err(|e| e.to_string())
        };
        let flags = crate::platform_mapping::MappingFlags::parse(
            &flag_strs,
            &self.loader,
            pkg.package_fragment(),
            &canonical,
        )?;
        flags.apply(&mut out)?;
        Ok(Some(out))
    }

    fn project_input(&self, path: &zel_vfs::PathFragment) -> Result<ProjectInput, String> {
        ProjectInput::read(self.loader.config().lookup.fs.as_ref(), path)
    }

    fn record_project_input(&self, path: &zel_vfs::PathFragment) -> Result<ProjectInput, String> {
        let input = self.project_input(path)?;
        self.project_inputs
            .lock()
            .unwrap()
            .insert(path.clone(), input.clone());
        Ok(input)
    }

    /// What was read while scoping configuration, as observed during analysis.
    pub fn project_input_states(&self) -> Vec<(zel_vfs::PathFragment, ProjectInput)> {
        let mut states: Vec<_> = self
            .project_inputs
            .lock()
            .unwrap()
            .iter()
            .map(|(path, input)| (path.clone(), input.clone()))
            .collect();
        states.sort_by(|a, b| a.0.cmp(&b.0));
        states
    }

    pub fn project_inputs_changed(&self) -> Result<bool, String> {
        for (path, previous) in self.project_inputs.lock().unwrap().iter() {
            if self.project_input(path)? != *previous {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn project_directories(&self, flag: &Label) -> Result<Option<Vec<String>>, String> {
        let mut cached = self.project_directories.lock().unwrap();
        if let Some(directories) = cached.get(flag) {
            return Ok(directories.clone());
        }
        let directories = self.load_project_directories(flag)?;
        cached.insert(flag.clone(), directories.clone());
        Ok(directories)
    }

    fn load_project_directories(&self, flag: &Label) -> Result<Option<Vec<String>>, String> {
        let package = flag.package_identifier();
        let root = self
            .loader
            .config()
            .lookup
            .resolver
            .repo_root(package.repository())
            .ok_or_else(|| format!("Cannot find repository for {}", flag.canonical_form()))?;
        let mut dir = Some(package.package_fragment().clone());
        let mut project = None;
        while let Some(path) = dir {
            let package_dir = root.get_relative(&path);
            let has_build = ["BUILD.bazel", "BUILD"]
                .iter()
                .try_fold(false, |found, name| {
                    let is_file = matches!(
                        self.record_project_input(&package_dir.get_relative_str(name))?,
                        ProjectInput::File(_)
                    );
                    Ok::<_, String>(found || is_file)
                })?;
            let file = package_dir.get_relative_str("PROJECT.scl");
            let project_file = self.record_project_input(&file)?;
            if has_build && project_file == ProjectInput::Other {
                return Err(format!("{file} is not a file"));
            }
            if has_build && matches!(project_file, ProjectInput::File(_)) {
                let pkg = PackageIdentifier::create(package.repository().clone(), path)
                    .map_err(|e| e.to_string())?;
                project = Some(Label::create(pkg, "PROJECT.scl").map_err(|e| e.to_string())?);
                break;
            }
            dir = path.parent_directory();
        }
        let Some(mut label) = project else {
            return Ok(None);
        };
        let mut seen = std::collections::BTreeSet::new();
        loop {
            if !seen.insert(label.clone()) {
                return Err(format!(
                    "PROJECT.scl alias cycle at {}",
                    label.canonical_form()
                ));
            }
            let root = self
                .loader
                .config()
                .lookup
                .resolver
                .repo_root(label.repository())
                .ok_or_else(|| format!("Cannot find repository for {}", label.canonical_form()))?;
            let path = root
                .get_relative(label.package_identifier().package_fragment())
                .get_relative_str(label.name());
            self.record_project_input(&path)?;
            let project = self.loader.load_bzl_export(&label, "project")?;
            for path in self.loader.bzl_observed_files(&label)? {
                self.record_project_input(&path)?;
            }
            let entries = match project {
                zel_starlark::Value::Dict(project) => project.lock().unwrap().items(),
                zel_starlark::Value::Struct(project) => {
                    let Some(zel_starlark::Value::List(units)) =
                        project.fields.get("buildable_units")
                    else {
                        return Err(format!(
                            "{}: buildable_units must be a list",
                            label.canonical_form()
                        ));
                    };
                    let mut names = std::collections::BTreeSet::new();
                    for unit in &units.lock().unwrap().elements {
                        let zel_starlark::Value::Struct(unit) = unit else {
                            return Err(format!(
                                "{}: buildable_units entries must be structured objects",
                                label.canonical_form()
                            ));
                        };
                        let Some(name) = unit.fields.get("name").and_then(|v| v.as_str()) else {
                            return Err(format!(
                                "{}: buildable_unit names must be strings",
                                label.canonical_form()
                            ));
                        };
                        if !names.insert(name.to_string()) {
                            return Err(format!(
                                "{}: duplicate buildable_unit name '{name}'",
                                label.canonical_form()
                            ));
                        }
                        if unit
                            .fields
                            .get("description")
                            .is_some_and(|v| v.as_str().is_none())
                            || unit
                                .fields
                                .get("is_default")
                                .is_some_and(|v| !matches!(v, zel_starlark::Value::Bool(_)))
                        {
                            return Err(format!(
                                "{}: invalid buildable_unit metadata",
                                label.canonical_form()
                            ));
                        }
                        for key in ["target_patterns", "flags"] {
                            if let Some(value) = unit.fields.get(key) {
                                let zel_starlark::Value::List(items) = value else {
                                    return Err(format!(
                                        "{}: buildable_unit {key} must be a list of strings",
                                        label.canonical_form()
                                    ));
                                };
                                if items
                                    .lock()
                                    .unwrap()
                                    .elements
                                    .iter()
                                    .any(|v| v.as_str().is_none())
                                {
                                    return Err(format!(
                                        "{}: buildable_unit {key} must be a list of strings",
                                        label.canonical_form()
                                    ));
                                }
                            }
                        }
                    }
                    project
                        .fields
                        .get("project_directories")
                        .map(|value| {
                            vec![(
                                zel_starlark::Value::String("active_directories".to_string()),
                                value.clone(),
                            )]
                        })
                        .unwrap_or_default()
                }
                _ => {
                    return Err(format!(
                        "{}: project must be a dictionary or structured object",
                        label.canonical_form()
                    ));
                }
            };
            let find = |name: &str| {
                entries
                    .iter()
                    .find(|(k, _)| k.as_str() == Some(name))
                    .map(|(_, v)| v)
            };
            if entries.iter().any(|(key, _)| key.as_str().is_none()) {
                return Err(format!(
                    "{}: project keys must be strings",
                    label.canonical_form()
                ));
            }
            if let Some(actual) = find("actual") {
                if entries.len() != 1 {
                    return Err(format!(
                        "{}: project alias cannot contain other keys",
                        label.canonical_form()
                    ));
                }
                let raw = actual.as_str().ok_or_else(|| {
                    format!(
                        "{}: project actual must be a string",
                        label.canonical_form()
                    )
                })?;
                let mapping = self
                    .loader
                    .config()
                    .lookup
                    .resolver
                    .mapping(label.repository());
                label =
                    Label::parse_with_package_context(raw, label.package_identifier(), &mapping)
                        .map_err(|e| e.to_string())?;
                continue;
            }
            let Some(directories) = find("active_directories") else {
                return Ok(None);
            };
            if matches!(directories, zel_starlark::Value::None) {
                return Ok(None);
            }
            if let zel_starlark::Value::List(directories) = directories {
                let mut result = Vec::new();
                for value in &directories.lock().unwrap().elements {
                    result.push(
                        value
                            .as_str()
                            .ok_or_else(|| {
                                format!(
                                    "{}: active_directories must contain strings",
                                    label.canonical_form()
                                )
                            })?
                            .to_string(),
                    );
                }
                return Ok((!result.is_empty()).then_some(result));
            }
            let zel_starlark::Value::Dict(directories) = directories else {
                return Err(format!(
                    "{}: active_directories must be a dictionary",
                    label.canonical_form()
                ));
            };
            let entries = directories.lock().unwrap().items();
            if entries.is_empty() {
                return Ok(None);
            }
            for (name, value) in &entries {
                if name.as_str().is_none() {
                    return Err(format!(
                        "{}: active_directories keys must be strings",
                        label.canonical_form()
                    ));
                }
                let zel_starlark::Value::List(dirs) = value else {
                    return Err(format!(
                        "{}: active_directories must contain lists of strings",
                        label.canonical_form()
                    ));
                };
                if dirs
                    .lock()
                    .unwrap()
                    .elements
                    .iter()
                    .any(|item| item.as_str().is_none())
                {
                    return Err(format!(
                        "{}: active_directories must contain strings",
                        label.canonical_form()
                    ));
                }
            }
            let Some((_, default)) = entries.iter().find(|(k, _)| k.as_str() == Some("default"))
            else {
                return Err(format!(
                    "{}: active_directories must contain 'default'",
                    label.canonical_form()
                ));
            };
            let zel_starlark::Value::List(directories) = default else {
                return Err(format!(
                    "{}: active_directories must contain lists of strings",
                    label.canonical_form()
                ));
            };
            let mut result = Vec::new();
            for value in &directories.lock().unwrap().elements {
                result.push(
                    value
                        .as_str()
                        .ok_or_else(|| {
                            format!(
                                "{}: active_directories must contain strings",
                                label.canonical_form()
                            )
                        })?
                        .to_string(),
                );
            }
            return Ok((!result.is_empty()).then_some(result));
        }
    }

    fn scoped_configuration(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Result<BuildConfigurationKey, String> {
        if cfg.core_only {
            return Ok(cfg.clone());
        }
        if let Some(Some(scoped)) = self.scoped_memo.lock().unwrap().get(cfg) {
            return Ok(scoped.clone());
        }
        let mut saw_project_scope = false;
        let mut out = cfg.clone();
        let flags: std::collections::BTreeSet<String> = cfg
            .flag_values
            .keys()
            .chain(cfg.flag_transition_baseline.keys())
            .cloned()
            .collect();
        for key in flags {
            let flag = Label::parse_canonical(&key).map_err(|e| e.to_string())?;
            let pkg = self.package(flag.package_identifier())?;
            let Some(Target::Rule(rule)) = pkg.targets.get(flag.name()) else {
                return Err(format!("No build setting found for {key}"));
            };
            let scope = match rule.extra.attr_values.get("scope") {
                Some(AttrValue::Str(scope)) => match scope.to_ascii_uppercase().as_str() {
                    "UNIVERSAL" => "UNIVERSAL",
                    "TARGET" => "TARGET",
                    "PROJECT" => "PROJECT",
                    _ => return Err(format!("{key}: invalid scope '{scope}'")),
                },
                _ => continue,
            };
            if scope == "PROJECT" {
                saw_project_scope = true;
                let in_scope = self.project_directories(&flag)?.is_some_and(|dirs| {
                    let target = label.canonical_form();
                    dirs.iter().any(|path| target.starts_with(path))
                });
                if !in_scope {
                    if let Some(baseline) = cfg.flag_transition_baseline.get(&key) {
                        match baseline {
                            Some((value, ty, items)) => {
                                out.flag_values.insert(key.clone(), value.clone());
                                out.flag_types.insert(key.clone(), *ty);
                                if let Some(items) = items {
                                    out.flag_list_values.insert(key.clone(), items.clone());
                                } else {
                                    out.flag_list_values.remove(&key);
                                }
                            }
                            None => {
                                out.flag_values.remove(&key);
                                out.flag_list_values.remove(&key);
                                out.flag_types.remove(&key);
                            }
                        }
                        out.transition_changes.remove(&key);
                        out.flag_transition_baseline.remove(&key);
                    }
                }
            }
            if out.flag_values.contains_key(&key) {
                out.flag_scopes.insert(key, scope.to_string());
            } else {
                out.flag_scopes.remove(&key);
            }
        }
        // Without a `PROJECT` flag the result is the same for every target.
        self.scoped_memo
            .lock()
            .unwrap()
            .insert(cfg.clone(), (!saw_project_scope).then(|| out.clone()));
        Ok(out)
    }

    /// Analyses `label` in `cfg` (memoized).
    pub fn analyze(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Result<Arc<ConfiguredTarget>, String> {
        // Everything up to the cache lookup runs on every call, including cache hits; its count
        // is the number of dependency lookups and its self time is the cost of the hit path.
        let mut prologue = Some(zel_util::phase_timing::span("analyze_lookup"));
        // Covers the loads this call makes itself (its package, flag packages) as well as the
        // analysis proper, for the requester shown with slow repository fetches.
        let _ctx =
            zel_util::phase_timing::context(|| format!("analyze {}", label.canonical_form()));
        // The target is only inspected here, so borrow it from the package instead of cloning
        // the `RuleInstance` on every call (this runs for cache hits too).
        let loaded_package = self.package(label.package_identifier()).ok();
        let loaded_target = loaded_package
            .as_ref()
            .and_then(|p| p.targets.get(label.name()));
        let is_noconfig = loaded_target.as_ref().is_some_and(|t| match t {
            Target::Rule(r) => {
                if matches!(
                    r.rule_class.as_str(),
                    "platform" | "constraint_value" | "constraint_setting"
                ) {
                    return true;
                }
                r.extra
                    .rule_class
                    .as_ref()
                    .and_then(|rc| rc.starlark.as_ref())
                    .and_then(|sp| sp.kwargs.get("cfg"))
                    .is_some_and(|v| match v {
                        zel_starlark::Value::Struct(ts) => {
                            ts.fields.get("_build_setting").and_then(|x| x.as_str()) == Some("none")
                                && !ts.fields.contains_key("implementation")
                        }
                        _ => false,
                    })
            }
            // `Target.isConfigurable()` is false for `InputFile`, `PackageGroup` and
            // `EnvironmentGroup`: Bazel analyzes them once with the null configuration
            // (`TargetAndConfigurationProducer.determineConfiguration`), not once per
            // configuration a dependent happens to use.
            Target::PackageGroup { .. }
            | Target::InputFile { .. }
            | Target::EnvironmentGroup { .. } => true,
            _ => false,
        }) || (loaded_package.is_some() && loaded_target.is_none());
        let mut adj_cfg;
        let mapped_cfg;
        let cfg = if is_noconfig {
            adj_cfg = cfg.to_core_only();
            &adj_cfg
        } else {
            mapped_cfg = if cfg.platform_mapping_applied {
                cfg.clone()
            } else {
                self.map_platform_configuration(cfg)?
            };
            let cfg = &mapped_cfg;
            let scoped = self.scoped_configuration(label, cfg)?;
            adj_cfg = scoped;
            let cfg = &adj_cfg;
            if !cfg.is_exec && !cfg.core_only {
                let keep =
                    loaded_target
                        .map(|t| match t {
                            Target::Rule(r) => r.is_test_rule()
                                || matches!(r.rule_class.as_str(), "alias" | "label_flag" | "label_setting")
                                || (r.rule_class == "config_setting"
                                    && matches!(r.attr_or_default("values"), Some(AttrValue::StrDict(ref values))
                                        if values.iter().map(|(name, _)| name).any(|name| {
                                            zel_analysis::build_options::find_option(name.trim_start_matches("--"))
                                                .is_some_and(|(fragment, _)| fragment == zel_analysis::build_options::TEST_OPTIONS)
                                        })))
                                || matches!(r.attr_or_default("transitive_configs"), Some(AttrValue::StrList(ref values))
                                    if values.iter().any(|v| v == "//command_line_option/fragment:test"))
                                || matches!(r.attr_or_default("transitive_configs"), Some(AttrValue::LabelList(ref values))
                                    if values.iter().any(|v| v.canonical_form() == "//command_line_option/fragment:test"))
                                || (r.testonly
                                    && cfg.bool_option(
                                        "experimental_retain_test_configuration_across_testonly",
                                        false,
                                    )),
                            _ => false,
                        })
                        .unwrap_or(false);
                let already_trimmed = cfg.test_options_trimmed;
                let trimmed =
                    already_trimmed || (!keep && cfg.bool_option("trim_test_configuration", true));
                adj_cfg.keep_test = keep && !already_trimmed;
                adj_cfg.test_options_trimmed = trimmed;
                &adj_cfg
            } else {
                cfg
            }
        };
        let k = key(label, cfg);
        let owner = {
            let st = self.stack.lock().unwrap();
            let ao = self.aspect_owners.lock().unwrap();
            match ao.last() {
                Some((aspect_owner, depth)) if st.len() == *depth => Some(*aspect_owner),
                _ => st.last().copied(),
            }
        };
        if let Some(owner) = owner {
            let mut deps = zel_util::phase_timing::locked(&self.all_deps, "lock:all_deps");
            let entry = deps.entry(owner).or_default();
            if !entry.contains(&k) {
                entry.push(k);
                self.bump_reach_epoch();
            }
        }
        Self::record_lookup(k);
        let hit = zel_util::phase_timing::locked(&self.cache, "lock:cache")
            .get(&k)
            .cloned();
        if let Some(c) = hit {
            self.replay_outputs(k);
            return Ok(c);
        }
        if let Some(restored) = self.try_restore(k) {
            return Ok(restored);
        }
        // Another thread may be analyzing this key: wait for it instead of analyzing it twice.
        let mut claim = parallel::InflightClaim {
            resolver: self,
            key: k,
            held: false,
        };
        if self.parallel_enabled() {
            match self.claim_inflight(&k) {
                parallel::Claim::Mine => claim.held = true,
                parallel::Claim::Ready => {
                    let hit = self.cache.lock().unwrap().get(&k).cloned();
                    if let Some(c) = hit {
                        self.replay_outputs(k);
                        return Ok(c);
                    }
                }
                parallel::Claim::Refused if Self::is_worker() => {
                    // Waiting would never end; the analysis thread analyzes this itself.
                    Self::note_abort();
                    return Err("cycle (speculative)".to_string());
                }
                parallel::Claim::Refused => {}
            }
        }
        {
            let mut st = self.stack.lock().unwrap();
            if let Some(pos) = st.iter().position(|x| *x == k) {
                if Self::is_worker() {
                    // A speculative walk that meets a cycle is dropped; the analysis thread
                    // reports the cycle itself.
                    Self::note_abort();
                    return Err("cycle (speculative)".to_string());
                }
                if SPECULATIVE_LOOKUP.with(std::cell::Cell::get) {
                    // A prefetch resolving a select early: the lookup that follows reports the
                    // cycle, which must still be unreported then. The walk is given up, so no
                    // analysis below the lookup keeps its result (an analysis failure).
                    Self::note_abort();
                    return Err("cycle (speculative)".to_string());
                }
                let cfgs = self.stack_cfg.lock().unwrap().clone();
                let cycle_labels: Vec<String> = st[pos..]
                    .iter()
                    .map(|x| x.label().canonical_form())
                    .collect();
                let is_pkg_group = |lbl: &str| {
                    Label::parse_canonical(lbl)
                        .ok()
                        .and_then(|l| {
                            self.package(l.package_identifier()).ok().map(|p| {
                                matches!(p.targets.get(l.name()), Some(Target::PackageGroup { .. }))
                            })
                        })
                        .unwrap_or(false)
                };
                let hash = |i: usize| {
                    if is_pkg_group(&st[i].label().canonical_form()) {
                        "null".to_string()
                    } else {
                        cfgs.get(i)
                            .map(zel_analysis::BuildConfigurationKey::checksum)
                            .unwrap_or_default()
                    }
                };
                // `CycleInfo` printing (`SkyframeErrorProcessor`/`CycleUtils`): the path from the
                // top-level key (whose configuration is still the pre-trimming one), then the cycle.
                let mut path: Vec<String> = Vec::new();
                if let Some(root_cfg) = cfgs.first() {
                    let pre = root_cfg.untrimmed_build_options().checksum();
                    let trimmed = root_cfg.checksum();
                    if pre != trimmed {
                        path.push(format!("    {} ({pre})", st[0].label().canonical_form()));
                    }
                }
                for i in 0..pos {
                    path.push(format!(
                        "    {} ({})",
                        st[i].label().canonical_form(),
                        hash(i)
                    ));
                }
                let cyc: Vec<String> = (pos..st.len())
                    .map(|i| format!("{} ({})", st[i].label().canonical_form(), hash(i)))
                    .collect();
                let first = cyc.first().cloned().unwrap_or_default();
                let first_label = cycle_labels.first().cloned().unwrap_or_default();
                let top_label = st[0].label().canonical_form();
                drop(st);
                let mut identity = cyc.clone();
                identity.sort();
                let first_report = self.reported_cycles.lock().unwrap().insert(identity);
                let already = !first_report
                    && !self
                        .defer_cycle_dedup
                        .load(std::sync::atomic::Ordering::Relaxed);
                let rule_head = |lbl: &str| {
                    Label::parse_canonical(lbl).ok().and_then(|l| {
                        let pkg = self.package(l.package_identifier()).ok()?;
                        match pkg.targets.get(l.name())? {
                            Target::Rule(r) => Some(format!(
                                "{}in {} rule {}: ",
                                r.extra
                                    .location
                                    .clone()
                                    .map(|x| format!("{x}: "))
                                    .unwrap_or_default(),
                                r.rule_class,
                                lbl
                            )),
                            _ => None,
                        }
                    })
                };
                if already {
                    let head = rule_head(&top_label).unwrap_or_else(|| "in cycle: ".to_string());
                    return Err(format!("{head}cycle in dependency graph: target depends on an already-reported cycle"));
                }
                // `in <kind> rule <label>:` of the first target of the cycle.
                let head = Label::parse_canonical(&first_label)
                    .ok()
                    .and_then(|l| {
                        let pkg = self.package(l.package_identifier()).ok()?;
                        match pkg.targets.get(l.name())? {
                            Target::Rule(r) => Some(format!(
                                "{}in {} rule {}: ",
                                r.extra
                                    .location
                                    .clone()
                                    .map(|x| format!("{x}: "))
                                    .unwrap_or_default(),
                                r.rule_class,
                                first_label
                            )),
                            _ => None,
                        }
                    })
                    .unwrap_or_else(|| "in cycle: ".to_string());
                let mut lines = vec![format!("{head}cycle in dependency graph:")];
                lines.extend(path);
                if cyc.len() == 1 {
                    // `AbstractLabelCycleReporter.printCycle`: a one-node cycle is a self-edge.
                    lines.push(format!(".-> {first} [self-edge]"));
                    lines.push("`--".to_string());
                } else {
                    lines.push(format!(".-> {first}"));
                    for c in cyc.iter().skip(1) {
                        lines.push(format!("|   {c}"));
                    }
                    lines.push(format!("`-- {first}"));
                }
                return Err(lines.join("\n"));
            }
            st.push(k);
            self.stack_cfg.lock().unwrap().push(cfg.clone());
        }
        prologue.take();
        Self::begin_frame();
        let r = {
            let _t = zel_util::phase_timing::span("analyze_target");
            self.analyze_uncached(label, cfg)
        };
        // A failed analysis must not leave staged warnings for a later analysis of this target.
        self.edge_warnings.lock().unwrap().remove(&k);
        self.stack.lock().unwrap().pop();
        self.stack_cfg.lock().unwrap().pop();
        let (outputs, aborted) = Self::end_frame();
        // A walk that gave up below this target may have turned the abort into an analysis
        // failure of this one (`--allow_analysis_failures`); such a result is not kept.
        let r = if aborted {
            Err("cycle (speculative)".to_string())
        } else {
            r
        };
        let ct = r.map(Arc::new)?;
        let actual_k = key(&ct.label, &ct.configuration);
        if actual_k != k {
            // Incoming rule-level transitions (e.g. `process_wrapper` in `rules_rust`) change
            // `ct.configuration` relative to the lookup key `k`. Link `k <-> actual_k` in both
            // directions so `reachable_keys` reaches `actual_k` when this target is a dependency
            // (reached via `k`) and reaches its child deps (recorded under `k`) when it is a root.
            let mut deps = zel_util::phase_timing::locked(&self.all_deps, "lock:all_deps");
            let fwd = deps.entry(k).or_default();
            if !fwd.contains(&actual_k) {
                fwd.push(actual_k);
                self.bump_reach_epoch();
            }
            let rev = deps.entry(actual_k).or_default();
            if !rev.contains(&k) {
                rev.push(k);
                self.bump_reach_epoch();
            }
        }
        let worker = Self::is_worker();
        // An analysis that ran without the claim (a refused wait) must not replace an entry
        // made meanwhile; a worker's outputs are parked together with its entry.
        let existing = if worker {
            self.publish_from_worker(k, &ct, outputs)
        } else {
            let mut cache = zel_util::phase_timing::locked(&self.cache, "lock:cache");
            match cache.get(&k) {
                Some(e) => Some(e.clone()),
                None => {
                    cache.insert(k, ct.clone());
                    None
                }
            }
        };
        if let Some(existing) = existing {
            self.replay_outputs(k);
            return Ok(existing);
        }
        if !worker {
            self.order.lock().unwrap().push(ct.clone());
        }
        self.bump_reach_epoch();
        Ok(ct)
    }

    /// Every configured target analysed so far, dependencies before dependents (the transitive
    /// closure of everything that was requested, including exec-configuration dependencies).
    /// Drains the analysis-time rule warnings reported so far.
    pub fn take_warnings(&self) -> Vec<String> {
        std::mem::take(&mut *self.warnings.lock().unwrap())
    }

    /// Changes whenever the analysed set may have changed (targets pushed, aspect entries replaced, order
    /// pruned), so callers can cache `analyzed_targets()` without cloning it to check. Every mutation of
    /// `order`/`aspects` bumps the reach epoch; the lengths are included as a cheap second guard.
    pub fn analyzed_version(&self) -> (u64, usize) {
        (
            self.reach_epoch.load(std::sync::atomic::Ordering::SeqCst),
            self.order.lock().unwrap().len() + self.aspects.lock().unwrap().len(),
        )
    }

    pub fn analyzed_targets(&self) -> Vec<Arc<ConfiguredTarget>> {
        let mut v = self.order.lock().unwrap().clone();
        // Targets decorated by aspects applied along dependency edges carry the aspects' actions
        // (appended last: producers are found first in the undecorated targets, then here).
        v.extend(self.aspects.lock().unwrap().values().cloned());
        v
    }

    /// Number of configured targets cached in this resolver.
    pub fn analyzed_count(&self) -> usize {
        zel_util::phase_timing::locked(&self.cache, "lock:cache").len()
    }

    /// Collects the set of `(label, cfg)` keys transitively reachable from `roots`.
    fn reachable_keys(
        &self,
        roots: &[Arc<ConfiguredTarget>],
    ) -> std::collections::HashSet<NodeKey> {
        let deps = zel_util::phase_timing::locked(&self.all_deps, "lock:all_deps");
        let mut visited: std::collections::HashSet<NodeKey> = std::collections::HashSet::new();
        let mut work: Vec<NodeKey> = Vec::with_capacity(roots.len());
        for r in roots {
            let k = key(&r.label, &r.configuration);
            if visited.insert(k) {
                work.push(k);
            }
        }
        while let Some(cur) = work.pop() {
            if let Some(children) = deps.get(&cur) {
                for ch in children {
                    if visited.insert(*ch) {
                        work.push(*ch);
                    }
                }
            }
        }
        visited
    }

    /// Every configured target transitively reachable from `roots`, in analysis order, plus
    /// aspect-decorated targets attached to reachable nodes.
    /// Drops everything this resolver caches about the analysis (configured targets, edges,
    /// packages, transitions, the reachability cache).
    ///
    /// A configured target's actions hold deferred `Args` snapshots, which hold this resolver, so
    /// every configured target is in a strong reference cycle with the resolver. Dropping the last
    /// outside handle therefore frees nothing; call this when the analysis is discarded to cut the
    /// cycle (the resolver is unusable for analysis afterwards).
    pub fn release_analysis_state(&self) {
        self.quiesce_workers();
        self.cache.lock().unwrap().clear();
        self.order.lock().unwrap().clear();
        self.edges.lock().unwrap().clear();
        self.constraint_edges.lock().unwrap().clear();
        self.prerequisite_edges.lock().unwrap().clear();
        self.edge_configs.lock().unwrap().clear();
        self.edge_attrs.lock().unwrap().clear();
        self.all_deps.lock().unwrap().clear();
        self.aspects.lock().unwrap().clear();
        self.pkg_sets.lock().unwrap().clear();
        self.packages.lock().unwrap().clear();
        self.package_pieces.lock().unwrap().clear();
        self.edge_warnings.lock().unwrap().clear();
        self.config.clear_caches();
        self.transition_cache.clear();
        self.reach_cache.lock().unwrap().clear();
        self.bump_ct_memo_gen();
        // The entries pin configured targets, which keep this resolver alive.
        let mut memo = self.ct_memo.lock().unwrap();
        memo.entries.clear();
        self.graph_memo.lock().unwrap().clear();
        drop(memo);
    }

    pub fn reachable_targets(&self, roots: &[Arc<ConfiguredTarget>]) -> Vec<Arc<ConfiguredTarget>> {
        // A command asks for the same closure several times (analysis result, platform checks,
        // action-graph checks) and a warm server asks again on every command, while the graph is
        // unchanged. Re-deriving it is O(graph) with a String key per node, so keep the last answer
        // until the graph changes.
        let epoch = self.reach_epoch.load(std::sync::atomic::Ordering::SeqCst);
        let root_keys: Vec<NodeKey> = roots
            .iter()
            .map(|r| key(&r.label, &r.configuration))
            .collect();
        let shape = (
            self.order.lock().unwrap().len(),
            zel_util::phase_timing::locked(&self.all_deps, "lock:all_deps").len(),
            self.aspects.lock().unwrap().len(),
        );
        if let Some(c) = self
            .reach_cache
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.epoch == epoch && c.shape == shape && c.roots == root_keys)
        {
            return c.result.clone();
        }
        let reachable = self.reachable_keys(roots);
        let mut v: Vec<Arc<ConfiguredTarget>> = self
            .order
            .lock()
            .unwrap()
            .iter()
            .filter(|ct| reachable.contains(&key(&ct.label, &ct.configuration)))
            .cloned()
            .collect();
        for ct in self.aspects.lock().unwrap().values() {
            if reachable.contains(&key(&ct.label, &ct.configuration)) {
                v.push(ct.clone());
            }
        }
        // Only keep the answer if nothing changed while it was being computed.
        if self.reach_epoch.load(std::sync::atomic::Ordering::SeqCst) == epoch {
            // Streaming analysis asks for each root's closure in turn, and again on the next
            // command: keep the last few answers, not just one.
            let mut cache = self.reach_cache.lock().unwrap();
            cache.retain(|c| c.epoch == epoch && c.shape == shape);
            if cache.len() >= REACH_CACHE_SLOTS {
                cache.remove(0);
            }
            cache.push(ReachCache {
                epoch,
                shape,
                roots: root_keys,
                result: v.clone(),
            });
        }
        v
    }

    /// Identity of a slice of configured targets for [`graph_memo_get`](Self::graph_memo_get):
    /// its length and a content hash of every target's label, configuration, action outputs and
    /// extra-action artifacts. Content (not `Arc` addresses) because callers rebuild targets as
    /// temporary copies (top-level aspects, extra-action shadows) whose addresses may be reused.
    pub fn slice_fingerprint(targets: &[Arc<ConfiguredTarget>]) -> [usize; 3] {
        use std::hash::{Hash, Hasher};
        let mut h1 = std::collections::hash_map::DefaultHasher::new();
        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        for ct in targets {
            ct.label.canonical_form().hash(&mut h1);
            ct.configuration.checksum().hash(&mut h1);
            ct.typed_actions.len().hash(&mut h2);
            for action in &ct.typed_actions {
                action.outputs.len().hash(&mut h2);
                for out in &action.outputs {
                    out.exec_path.path_string().hash(&mut h2);
                }
            }
            ct.extra_action_artifacts.is_some().hash(&mut h2);
        }
        [targets.len(), h1.finish() as usize, h2.finish() as usize]
    }

    /// Current analysis-graph epoch; pass it to [`graph_memo_put`](Self::graph_memo_put) so a value
    /// computed while the graph changed is not stored.
    pub fn graph_epoch(&self) -> u64 {
        self.reach_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn graph_shape(&self) -> (usize, usize, usize) {
        (
            self.order.lock().unwrap().len(),
            zel_util::phase_timing::locked(&self.all_deps, "lock:all_deps").len(),
            self.aspects.lock().unwrap().len(),
        )
    }

    /// A value derived from the whole analysis graph (post-analysis checks that walk every
    /// reachable target), cached under `name` while the graph is unchanged and `fingerprint`
    /// matches. Bazel keeps such results in the graph node of each configured target, so a
    /// no-change build does not redo them.
    pub fn graph_memo_get<T: std::any::Any + Send + Sync>(
        &self,
        name: &'static str,
        fingerprint: &[usize],
    ) -> Option<Arc<T>> {
        let epoch = self.graph_epoch();
        let shape = self.graph_shape();
        let memo = self.graph_memo.lock().unwrap();
        let e = memo.get(name)?;
        if e.epoch != epoch || e.shape != shape || e.fingerprint != fingerprint {
            return None;
        }
        e.value.clone().downcast::<T>().ok()
    }

    /// Stores `value` for [`graph_memo_get`](Self::graph_memo_get) unless the graph changed since
    /// `epoch_at_start`.
    pub fn graph_memo_put<T: std::any::Any + Send + Sync>(
        &self,
        name: &'static str,
        fingerprint: &[usize],
        epoch_at_start: u64,
        value: Arc<T>,
    ) {
        if self.graph_epoch() != epoch_at_start {
            return;
        }
        let shape = self.graph_shape();
        self.graph_memo.lock().unwrap().insert(
            name,
            GraphMemoEntry {
                epoch: epoch_at_start,
                shape,
                fingerprint: fingerprint.to_vec(),
                value,
            },
        );
    }

    /// A value derived from one configured target and what it depends on (a pure function of the
    /// unchanged graph), cached under `name` until the graph changes. `ct` must be an instance this
    /// resolver handed out: the key is its address.
    pub fn ct_memo_epoch(&self) -> u64 {
        self.ct_memo_gen.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn ct_memo_get<T: std::any::Any + Send + Sync>(
        &self,
        name: &'static str,
        ct: &Arc<ConfiguredTarget>,
    ) -> Option<Arc<T>> {
        let epoch = self.ct_memo_epoch();
        let memo = self.ct_memo.lock().unwrap();
        if memo.epoch != epoch {
            return None;
        }
        let (_, v) = memo.entries.get(&(name, Arc::as_ptr(ct) as usize))?;
        v.clone().downcast::<T>().ok()
    }

    /// Stores `value` for [`ct_memo_get`](Self::ct_memo_get) unless the graph changed since
    /// `epoch_at_start`.
    pub fn ct_memo_put<T: std::any::Any + Send + Sync>(
        &self,
        name: &'static str,
        ct: &Arc<ConfiguredTarget>,
        epoch_at_start: u64,
        value: Arc<T>,
    ) {
        let mut memo = self.ct_memo.lock().unwrap();
        if self.ct_memo_epoch() != epoch_at_start {
            return;
        }
        // Top-level targets are cloned for every command, so their entries are never found again:
        // start over once there are clearly more entries than the graph has targets.
        let graph_len = self.order.lock().unwrap().len();
        if memo.epoch != epoch_at_start
            || memo.entries.len() > CT_MEMO_PER_TARGET * graph_len + CT_MEMO_SLACK
        {
            memo.entries.clear();
            memo.epoch = epoch_at_start;
        }
        memo.entries
            .insert((name, Arc::as_ptr(ct) as usize), (ct.clone(), value));
    }

    fn bump_reach_epoch(&self) {
        self.reach_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Drops the per-target memo entries of the targets at these addresses.
    pub(crate) fn ct_memo_forget(&self, ptrs: &std::collections::HashSet<usize>) {
        if ptrs.is_empty() {
            return;
        }
        self.ct_memo
            .lock()
            .unwrap()
            .entries
            .retain(|(_, p), _| !ptrs.contains(p));
    }

    /// Analyzed targets were removed or replaced: forget the per-target memo.
    pub(crate) fn bump_ct_memo_gen(&self) {
        self.ct_memo_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Resets per-command transient bookkeeping while preserving cached configured targets,
    /// loaded packages, dependency edges, and toolchain/platform expansion caches.
    pub fn prepare_for_reuse(&self) {
        self.quiesce_workers();
        self.stack.clear_all();
        self.stack_cfg.clear_all();
        self.package_pieces.lock().unwrap().clear();
        self.aspect_owners.clear_all();
        self.repo_mappings.lock().unwrap().clear();
        self.pkg_meta_mappings.lock().unwrap().clear();
        self.reported_cycles.lock().unwrap().clear();
        self.clear_parallel_state();
        self.warnings.lock().unwrap().clear();
        self.defer_cycle_dedup
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether top-level CLI `--aspects` were applied to any target in this resolver.
    pub fn has_cli_aspects(&self) -> bool {
        self.has_cli_aspects
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn set_exec_aspects(
        &self,
        aspects: Vec<zel_starlark::Value>,
        params: BTreeMap<String, String>,
    ) {
        if !aspects.is_empty() {
            self.has_cli_aspects
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        *self.exec_aspects.lock().unwrap() = (aspects, params);
    }

    /// Analyses `label` in `cfg` and applies the top-level `aspects` (`--aspects`, values as
    /// returned by [`PackageLoader::load_bzl_export`]) in order; `params` are the raw
    /// `--aspects_parameters` values.
    pub fn analyze_with_aspects(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
        aspects: &[zel_starlark::Value],
        params: &BTreeMap<String, String>,
    ) -> Result<Arc<ConfiguredTarget>, String> {
        let mut ct = <Self as DepResolver>::configured_target(self, label, cfg)?;
        if aspects.is_empty() {
            return Ok(ct);
        }
        self.has_cli_aspects
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let me: Arc<dyn DepResolver> = self.me();
        struct RootAspectOwnerGuard<'a>(&'a TargetResolver);
        impl Drop for RootAspectOwnerGuard<'_> {
            fn drop(&mut self) {
                <TargetResolver as DepResolver>::pop_aspect_owner(self.0);
            }
        }
        <TargetResolver as DepResolver>::push_aspect_owner(self, &ct.label, &ct.configuration);
        let _root_owner_guard = RootAspectOwnerGuard(self);
        let mut inputs = zel_analysis::starlark_rule::AnalysisInputs::new(me);
        inputs.nested_set_depth_limit = self.loader.config().semantics.nested_set_depth_limit;
        inputs.workspace_name = self.config.workspace_name().to_string();
        inputs.target_cpu = Some(crate::toolchain::target_cpu(
            cfg,
            &inputs.resolver,
            &self.config,
        )?);
        inputs.sibling_repository_layout =
            self.config.sibling_repository_layout || self.loader.config().sibling_repository_layout;
        inputs.exec_platform = Some(self.config.default_exec_platform());
        for a in aspects {
            ct = zel_analysis::starlark_rule::apply_aspect_cli(&inputs, ct, a, params)?;
        }
        // Keep what each aspect applied to this root (or to the rule generating it) contributed,
        // for the `Aspect <name> of <label>` result lines. Steps on dependencies are not top-level.
        let generating = <Self as DepResolver>::generating_rule(self, ct.actual_target_label())
            .ok()
            .flatten();
        let steps: Vec<_> = inputs
            .aspect_steps
            .lock()
            .unwrap()
            .iter()
            .filter(|(label, _)| {
                *label == ct.label
                    || *label == *ct.actual_target_label()
                    || generating.as_ref() == Some(label)
            })
            .map(|(_, step)| step.clone())
            .collect();
        if !steps.is_empty() {
            let mut decorated = (*ct).clone();
            decorated.top_level_aspects = steps;
            ct = Arc::new(decorated);
        }
        Ok(ct)
    }

    /// The global action graph of everything analysed so far plus `extra` (e.g. targets decorated
    /// by top-level aspects): registers every typed action, reporting conflicting generating
    /// actions with Bazel's `file '...' is generated by these conflicting actions` text.
    pub fn action_graph(
        &self,
        extra: &[Arc<ConfiguredTarget>],
    ) -> Result<zel_analysis::ActionGraph, zel_analysis::ActionConflict> {
        let mut g = zel_analysis::ActionGraph::new();
        for ct in self.order.lock().unwrap().iter().chain(extra.iter()) {
            for a in &ct.typed_actions {
                g.register(a)?;
            }
        }
        // Actions registered by aspects that were applied along dependency edges (their targets
        // carry the base target's actions again; identical registrations are idempotent).
        for ct in self.aspects.lock().unwrap().values() {
            for a in &ct.typed_actions {
                g.register(a)?;
            }
        }
        Ok(g)
    }

    /// Action graph built from a precomputed slice of reachable configured targets plus `extra`
    /// (e.g. roots decorated by top-level aspects).
    pub fn action_graph_for_targets(
        targets: &[Arc<ConfiguredTarget>],
        extra: &[Arc<ConfiguredTarget>],
    ) -> Result<zel_analysis::ActionGraph, zel_analysis::ActionConflict> {
        let mut g = zel_analysis::ActionGraph::new();
        for ct in targets.iter().chain(extra.iter()) {
            for a in &ct.typed_actions {
                g.register(a)?;
            }
        }
        Ok(g)
    }

    /// Action graph scoped to configured targets transitively reachable from `roots` (plus
    /// `roots` themselves, which may carry top-level aspects), so unrelated targets cached from
    /// previous commands in a reused resolver cannot cause spurious action conflicts.
    pub fn action_graph_for_roots(
        &self,
        roots: &[Arc<ConfiguredTarget>],
    ) -> Result<zel_analysis::ActionGraph, zel_analysis::ActionConflict> {
        let targets = self.reachable_targets(roots);
        Self::action_graph_for_targets(&targets, roots)
    }

    /// Direct dependencies (label and configuration) of the configured target `label` in `cfg`,
    /// in attribute order, as recorded during its analysis.
    /// `Package.Metadata` of the package of `label` (repository name + the repository mapping).
    fn pkg_meta(&self, label: &Label) -> zel_analysis::PkgMeta {
        let repo = label.repository().name().to_string();
        let package = format!("{}//{}", repo, label.package_name());
        // Recomputed on every call (a repository's mapping can still change while module
        // extensions are being evaluated), but identical mappings are interned so that every
        // package and configured target of a repository shares one copy.
        let owner = if repo.is_empty() {
            zel_cmdline::RepositoryName::main()
        } else {
            zel_cmdline::RepositoryName::create_unvalidated(&repo)
        };
        let current = self.loader.config().lookup.resolver.mapping(&owner);
        let cached = self
            .pkg_meta_mappings
            .lock()
            .unwrap()
            .get(&repo)
            .filter(|(from, _)| *from == current)
            .map(|(_, shared)| shared.clone());
        let mapping = match cached {
            Some(shared) => shared,
            None => {
                let entries = <Self as DepResolver>::repo_mapping_entries(self, &repo);
                let shared = {
                    let mut cache = self.repo_mappings.lock().unwrap();
                    match cache.get(&entries) {
                        Some(m) => m.clone(),
                        None => {
                            let m: zel_util::shared_map::Shared<Vec<(String, String)>> =
                                entries.clone().into();
                            cache.insert(entries, m.clone());
                            m
                        }
                    }
                };
                self.pkg_meta_mappings
                    .lock()
                    .unwrap()
                    .insert(repo.clone(), (current, shared.clone()));
                shared
            }
        };
        zel_analysis::PkgMeta {
            package,
            mapping,
            repo,
        }
    }

    /// `ConfiguredObjectValue.getTransitivePackages` (`TransitiveDependencyState.PackageCollector`):
    /// the target's own package, then the transitive packages of its direct dependencies ordered by
    /// `ConfiguredTargetKey` (label, then configuration checksum).
    pub fn transitive_packages(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> zel_analysis::nested_set::NSet<zel_analysis::PkgMeta> {
        let mut visiting = Vec::new();
        self.transitive_packages_rec(label, cfg, &mut visiting)
    }

    fn transitive_packages_rec(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
        visiting: &mut Vec<NodeKey>,
    ) -> zel_analysis::nested_set::NSet<zel_analysis::PkgMeta> {
        use zel_analysis::nested_set::{NSet, STABLE_ORDER};
        let k = key(label, cfg);
        if let Some(s) = self.pkg_sets.lock().unwrap().get(&k) {
            return s.clone();
        }
        let own = self.pkg_meta(label);
        if visiting.contains(&k) {
            return NSet::build(STABLE_ORDER, vec![own], vec![]);
        }
        visiting.push(k);
        let mut deps = self.direct_deps(label, cfg);
        // Platform, constraint and toolchain-type targets are looked up by the platform/toolchain
        // resolution functions, not configured as prerequisites: they add no packages.
        deps.retain(|(l, _)| !self.is_platform_like(l, 0));
        let ckey = |l: &Label, c: &BuildConfigurationKey| {
            (
                l.repository().name().to_string(),
                l.package_name().to_string(),
                l.name().to_string(),
                c.checksum(),
            )
        };
        deps.sort_by_key(|a| ckey(&a.0, &a.1));
        deps.dedup_by(|a, b| ckey(&a.0, &a.1) == ckey(&b.0, &b.1));
        let children: Vec<_> = deps
            .iter()
            .map(|(l, c)| self.transitive_packages_rec(l, c, visiting))
            .collect();
        visiting.pop();
        let set = NSet::build(STABLE_ORDER, vec![own], children);
        self.pkg_sets.lock().unwrap().insert(k, set.clone());
        set
    }

    /// Platform / toolchain-type targets (looking through aliases): resolved by the platform and
    /// toolchain resolution functions, not configured as prerequisites.
    fn is_platform_like(&self, l: &Label, depth: usize) -> bool {
        let Ok(pkg) = self.package(l.package_identifier()) else {
            return false;
        };
        match pkg.targets.get(l.name()) {
            Some(Target::Rule(r)) => match r.rule_class.as_str() {
                "platform" | "toolchain_type" | "toolchain" | "empty_toolchain" => true,
                "alias" if depth < 8 => match r.attr_or_default("actual") {
                    Some(AttrValue::Label(Some(a))) => self.is_platform_like(&a, depth + 1),
                    _ => false,
                },
                _ => false,
            },
            _ => false,
        }
    }

    pub fn set_defer_cycle_dedup(&self, v: bool) {
        self.defer_cycle_dedup
            .store(v, std::sync::atomic::Ordering::Relaxed);
    }

    /// The shared copy of `cfg` for edge records.
    fn intern_edge_config(&self, cfg: &BuildConfigurationKey) -> Arc<BuildConfigurationKey> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        cfg.hash(&mut hasher);
        let h = hasher.finish();
        let mut all = self.edge_configs.lock().unwrap();
        let bucket = all.entry(h).or_default();
        if let Some(found) = bucket.iter().find(|c| ***c == *cfg) {
            return found.clone();
        }
        let shared = Arc::new(cfg.clone());
        bucket.push(shared.clone());
        shared
    }

    /// Drops interned configurations and attribute names no edge record refers to any more, so a
    /// reused resolver does not keep discarded configurations alive.
    fn prune_edge_configs(&self) {
        let mut configs = self.edge_configs.lock().unwrap();
        for bucket in configs.values_mut() {
            bucket.retain(|c| Arc::strong_count(c) > 1);
        }
        configs.retain(|_, bucket| !bucket.is_empty());
        drop(configs);
        self.edge_attrs
            .lock()
            .unwrap()
            .retain(|a| Arc::strong_count(a) > 1);
    }

    /// The shared copy of an attribute name for edge records.
    fn intern_edge_attr(&self, attr: &str) -> Arc<str> {
        let mut all = self.edge_attrs.lock().unwrap();
        if let Some(found) = all.get(attr) {
            return found.clone();
        }
        let shared: Arc<str> = Arc::from(attr);
        all.insert(shared.clone());
        shared
    }

    pub fn copy_exec_from(&self, other: &TargetResolver) {
        let mut cache = zel_util::phase_timing::locked(&self.cache, "lock:cache");
        let mut order = self.order.lock().unwrap();
        let mut edges = self.edges.lock().unwrap();
        let mut constraint_edges = self.constraint_edges.lock().unwrap();
        let mut all_deps = zel_util::phase_timing::locked(&self.all_deps, "lock:all_deps");
        let mut pkg_sets = self.pkg_sets.lock().unwrap();
        for (k, ct) in zel_util::phase_timing::locked(&other.cache, "lock:cache").iter() {
            if (ct.configuration.is_exec && ct.configuration.short_hash() == "04bf134")
                || ct.configuration.core_only
            {
                cache.insert(*k, ct.clone());
                order.push(ct.clone());
                if let Some(e) = other.edges.lock().unwrap().get(k) {
                    edges.insert(*k, e.clone());
                }
                if let Some(e) = other.constraint_edges.lock().unwrap().get(k) {
                    constraint_edges.insert(*k, e.clone());
                }
                let actual_k = key(&ct.label, &ct.configuration);
                let other_all_deps =
                    zel_util::phase_timing::locked(&other.all_deps, "lock:all_deps");
                if let Some(d) = other_all_deps.get(k) {
                    all_deps.insert(*k, d.clone());
                }
                if actual_k != *k {
                    if let Some(d) = other_all_deps.get(&actual_k) {
                        all_deps.insert(actual_k, d.clone());
                    }
                }
                drop(other_all_deps);
                if let Some(p) = other.pkg_sets.lock().unwrap().get(k) {
                    pkg_sets.insert(*k, p.clone());
                }
            }
        }
        self.bump_reach_epoch();
        self.bump_ct_memo_gen();
    }

    pub fn clear_exec(&self) {
        self.quiesce_workers();
        let mut cache = zel_util::phase_timing::locked(&self.cache, "lock:cache");
        cache.retain(|_, ct| ct.configuration.core_only);
        let mut kept_keys: std::collections::HashSet<NodeKey> = cache.keys().copied().collect();
        for ct in cache.values() {
            kept_keys.insert(key(&ct.label, &ct.configuration));
        }
        drop(cache);
        self.order
            .lock()
            .unwrap()
            .retain(|ct| ct.configuration.core_only);
        self.edges
            .lock()
            .unwrap()
            .retain(|k, _| kept_keys.contains(k));
        self.constraint_edges
            .lock()
            .unwrap()
            .retain(|k, _| kept_keys.contains(k));
        self.prerequisite_edges
            .lock()
            .unwrap()
            .retain(|k, _| kept_keys.contains(k));
        self.prune_edge_configs();
        zel_util::phase_timing::locked(&self.all_deps, "lock:all_deps")
            .retain(|k, _| kept_keys.contains(k));
        self.pkg_sets
            .lock()
            .unwrap()
            .retain(|k, _| kept_keys.contains(k));
        self.bump_reach_epoch();
        self.bump_ct_memo_gen();
    }

    pub fn retain_exec_only(&self) {
        self.quiesce_workers();
        let mut cache = zel_util::phase_timing::locked(&self.cache, "lock:cache");
        cache.retain(|_, ct| {
            (ct.configuration.is_exec && ct.configuration.short_hash() == "04bf134")
                || ct.configuration.core_only
        });
        let mut kept_keys: std::collections::HashSet<NodeKey> = cache.keys().copied().collect();
        for ct in cache.values() {
            kept_keys.insert(key(&ct.label, &ct.configuration));
        }
        drop(cache);
        self.order.lock().unwrap().retain(|ct| {
            (ct.configuration.is_exec && ct.configuration.short_hash() == "04bf134")
                || ct.configuration.core_only
        });
        self.edges
            .lock()
            .unwrap()
            .retain(|k, _| kept_keys.contains(k));
        self.constraint_edges
            .lock()
            .unwrap()
            .retain(|k, _| kept_keys.contains(k));
        self.prerequisite_edges
            .lock()
            .unwrap()
            .retain(|k, _| kept_keys.contains(k));
        self.prune_edge_configs();
        zel_util::phase_timing::locked(&self.all_deps, "lock:all_deps")
            .retain(|k, _| kept_keys.contains(k));
        self.pkg_sets
            .lock()
            .unwrap()
            .retain(|k, _| kept_keys.contains(k));
        self.reported_cycles.lock().unwrap().clear();
        self.clear_parallel_state();
        self.warnings.lock().unwrap().clear();
        self.aspects.lock().unwrap().clear();
        self.bump_reach_epoch();
        self.bump_ct_memo_gen();
    }

    pub fn update_for_command(&self, mut config: AnalysisConfig) {
        self.quiesce_workers();
        if config.expander.is_none() {
            config.expander = Some(Arc::new(LoaderExpander {
                loader: self.loader.clone(),
            }));
        }
        self.config.clear_caches();
        self.transition_cache.clear();
        if !self.config.matches_for_reuse(&config) {
            self.retain_exec_only();
            if config.sibling_repository_layout != self.config.sibling_repository_layout {
                self.clear_exec();
            }
            return;
        }
        self.reported_cycles.lock().unwrap().clear();
        self.clear_parallel_state();
        self.warnings.lock().unwrap().clear();
    }

    pub fn direct_deps(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Vec<(Label, BuildConfigurationKey)> {
        self.direct_deps_known(label, cfg).unwrap_or_default()
    }

    /// Whether any edges are recorded for `label` under `cfg`.
    pub fn has_recorded_edges(&self, label: &Label, cfg: &BuildConfigurationKey) -> bool {
        self.edges.lock().unwrap().contains_key(&key(label, cfg))
    }

    /// Like [`direct_deps`](Self::direct_deps), but `None` while no edges are recorded under this
    /// configuration. A target whose incoming transition changed its configuration has its edges
    /// recorded under the lookup key until the changed configuration is analyzed itself.
    pub fn direct_deps_known(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Option<Vec<(Label, BuildConfigurationKey)>> {
        self.edges.lock().unwrap().get(&key(label, cfg)).map(|e| {
            e.items
                .iter()
                .map(|(l, c)| (l.clone(), (**c).clone()))
                .collect()
        })
    }

    /// Aspects applied to `label` recorded in the aspect cache.
    pub fn aspects_for(&self, label: &Label) -> Vec<Arc<ConfiguredTarget>> {
        self.aspects
            .lock()
            .unwrap()
            .values()
            .filter(|ct| ct.label == *label)
            .cloned()
            .collect()
    }

    /// The loader used for package lookups.
    pub fn loader(&self) -> &Arc<PackageLoader> {
        &self.loader
    }

    fn analyze_uncached(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Result<ConfiguredTarget, String> {
        let pkg = match self.package_for_target(label) {
            Ok(p) => p,
            Err(e) => {
                // `NoSuchPackageException` for a dependency: reported plain and once more at the
                // referencing rule (`... and referenced by '//x:y'`).
                let st = self.stack.lock().unwrap().clone();
                if e.starts_with("no such package") && st.len() >= 2 {
                    let parent = st[st.len() - 2].label().canonical_form();
                    let loc = Label::parse_canonical(&parent).ok().and_then(|l| {
                        let p = self.package(l.package_identifier()).ok()?;
                        match p.targets.get(l.name())? {
                            Target::Rule(r) => r.extra.location.clone(),
                            _ => None,
                        }
                    });
                    if let Some(loc) = loc {
                        return Err(format!(
                            "{e}\nERROR: {loc}: {e} and referenced by '{parent}'"
                        ));
                    }
                }
                return Err(e);
            }
        };
        let target = match pkg.targets.get(label.name()) {
            Some(t) => t.clone(),
            None => {
                // A source file that is not declared by a rule.
                let root = self
                    .loader
                    .config()
                    .lookup
                    .resolver
                    .repo_root(label.repository())
                    .ok_or_else(|| {
                        format!(
                            "no such package '{}': repository is not defined",
                            label.package_identifier().package_fragment()
                        )
                    })?;
                let path = root
                    .get_relative(label.package_identifier().package_fragment())
                    .get_relative_str(label.name());
                let is_prereq = self.stack.lock().unwrap().len() > 1;
                if self.loader.config().lookup.fs.exists(&path, true) || is_prereq {
                    Target::InputFile {
                        label: label.clone(),
                    }
                } else {
                    return Err(pkg
                        .get_target(label.name(), self.loader.config().lookup.fs.as_ref())
                        .unwrap_err());
                }
            }
        };
        if let Some(macro_name) = pkg.macro_namespace_violating_targets.get(label.name()) {
            return Err(format!(
                "Target {} declared in symbolic macro '{}' violates macro naming rules and cannot be built. Name must be the same as the macro's name, or the macro's name followed by '_' (recommended), '-', or '.', and a non-empty string.",
                label.canonical_form(), macro_name
            ));
        }
        let mut ct = {
            let _t = zel_util::phase_timing::span(match &target {
                Target::Rule(_) => "analyze_with:rule",
                Target::InputFile { .. } => "analyze_with:input_file",
                Target::OutputFile { .. } => "analyze_with:output_file",
                _ => "analyze_with:other",
            });
            analyze_target_with(
                &target,
                cfg,
                self.me() as Arc<dyn DepResolver>,
                &self.config,
            )?
        };
        match &target {
            Target::Rule(_) => self.attach_transitive_visibility(label, cfg, &pkg, &mut ct)?,
            // A generated file carries its generating rule's requirement.
            Target::OutputFile {
                generating_rule, ..
            } if cfg.bool_option("experimental_enforce_transitive_visibility", false) => {
                let gen = self.analyze(generating_rule, cfg)?;
                if let Some(v) = gen.providers.get(TRANSITIVE_VISIBILITY_PROVIDER) {
                    ct.providers
                        .insert(TRANSITIVE_VISIBILITY_PROVIDER.to_string(), v.clone());
                }
            }
            _ => {}
        }
        if let Some(w) = self.edge_warnings.lock().unwrap().remove(&key(label, cfg)) {
            for w in w {
                if !ct.warnings.contains(&w) {
                    ct.warnings.push(w);
                }
            }
        }
        if !ct.warnings.is_empty() {
            self.report_warnings(ct.warnings.iter().cloned());
        }
        if ct.incompatible.is_none() {
            if let Target::Rule(r) = &target {
                if r.rule_class != "alias" && r.rule_class != "package_group" {
                    let dep_edges = self
                        .edges
                        .lock()
                        .unwrap()
                        .get(&key(label, cfg))
                        .cloned()
                        .unwrap_or_default();
                    let cache_guard = zel_util::phase_timing::locked(&self.cache, "lock:cache");
                    for (dl, dc) in dep_edges {
                        if let Some(dct) = cache_guard.get(&key(&dl, &dc)) {
                            if let Some(inc) = &dct.incompatible {
                                let mut new_inc = inc.clone();
                                new_inc.dependency_chain.insert(0, label.clone());
                                ct.incompatible = Some(new_inc);
                                ct.actions.clear();
                                ct.typed_actions.clear();
                                break;
                            }
                        }
                    }
                }
            }
        }
        if let Target::Rule(r) = &target {
            if r.rule_class == "config_setting" && label.repository().is_main() {
                // `ConfigSetting.checkOptionValue`: `DEPRECATED_PRE_PLATFORMS_FLAGS` (main repo only).
                if let Some(AttrValue::StrDict(values)) = r.attr_or_default("values") {
                    for (k, _) in values {
                        let opt = k.trim_start_matches("--");
                        if matches!(opt, "cpu" | "host_cpu" | "crosstool_top") {
                            let loc = r.extra.location.clone().unwrap_or_default();
                            self.report_warnings([format!(
                                "WARNING: {loc}: in config_setting rule {}: select() on {opt} is deprecated. Use platform constraints instead: https://bazel.build/docs/configurable-attributes#platforms.",
                                label.canonical_form().trim_start_matches("@@")
                            )]);
                        }
                    }
                }
            }
        }
        if let Target::Rule(r) = &target {
            if r.rule_class == "config_setting" {
                // `config_setting` configures its `constraint_values` (`NoConfigTransition`
                // prerequisites): they are dependency edges of the configured target.
                if let Some(AttrValue::LabelList(cvs)) = r.attr_or_default("constraint_values") {
                    if let Some(owner) = self.stack.lock().unwrap().last().copied() {
                        let dcfg = self.intern_edge_config(&cfg.to_core_only());
                        let mut e = self.edges.lock().unwrap();
                        let v = e.entry(owner).or_default();
                        for l in cvs {
                            let entry = (l.clone(), dcfg.clone());
                            v.push_unique(&l, entry, |(x, c)| *x == l && **c == *dcfg);
                        }
                    }
                }
            }
        }
        ct.visibility = match &target {
            Target::Rule(r) => r.extra.effective_visibility.clone(),
            Target::InputFile { label } => {
                let src: Vec<String> = pkg
                    .exported_files
                    .get(label.name())
                    .map(|v| v.iter().map(zel_cmdline::Label::canonical_form).collect())
                    .unwrap_or_default();
                if pkg.exported_files.contains_key(label.name()) {
                    pkg.exported_files[label.name()].clone()
                } else {
                    let _ = src;
                    pkg.default_visibility
                        .iter()
                        .filter_map(|s| Label::parse_canonical(s).ok())
                        .collect()
                }
            }
            Target::OutputFile { .. } => ct.visibility.clone(),
            _ => Vec::new(),
        };
        match &target {
            Target::Rule(rule) => {
                ct.created_in_symbolic_macro = rule.extra.macro_instance.is_some();
                ct.for_dependency_resolution = rule
                    .extra
                    .rule_class
                    .as_ref()
                    .and_then(|rc| rc.starlark.as_ref())
                    .and_then(|sp| sp.kwargs.get("dependency_resolution_rule"))
                    .is_some_and(|v| matches!(v, zel_starlark::Value::Bool(true)));
            }
            Target::InputFile { .. } => {
                ct.created_in_symbolic_macro = pkg.macro_created_sources.contains(label.name());
            }
            _ => {}
        }
        static PHASE_TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *PHASE_TRACE.get_or_init(|| std::env::var_os("ZEL_PHASE_TRACE").is_some()) {
            eprintln!(
                "ANALYZE_UNCACHED exit {} ({})",
                label.canonical_form(),
                cfg.short_hash()
            );
        }
        Ok(ct)
    }

    /// Expands a `test_suite` label into its member test targets (`TestSuiteExpansionFunction`):
    /// explicit `tests` (nested suites expand recursively), or, if empty, every non-`manual`
    /// test rule of the package. Suite `tags` and `--test_tag_filters` select members; `manual`
    /// tests are only included when listed explicitly or when the filters name `manual`.
    /// Non-suite labels are returned unchanged.
    pub fn expand_test_suites(
        &self,
        label: &Label,
        tag_filters: &[String],
    ) -> Result<Vec<Label>, String> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut visiting = Vec::new();
        self.expand_suite_into(label, tag_filters, &mut out, &mut seen, &mut visiting, true)?;
        Ok(out)
    }

    fn expand_suite_into(
        &self,
        label: &Label,
        filters: &[String],
        out: &mut Vec<Label>,
        seen: &mut std::collections::HashSet<String>,
        visiting: &mut Vec<Label>,
        top: bool,
    ) -> Result<(), String> {
        if let Some(pos) = visiting.iter().position(|x| x == label) {
            let mut cyc: Vec<String> = visiting[pos..]
                .iter()
                .map(zel_cmdline::Label::canonical_form)
                .collect();
            cyc.push(label.canonical_form());
            return Err(format!(
                "cycles detected during target parsing: in test_suite rule {}: cycle in dependency graph: {}",
                label.canonical_form(),
                cyc.join(" -> ")
            ));
        }
        let pkg = self.package(label.package_identifier())?;
        let rule = match pkg.targets.get(label.name()) {
            Some(Target::Rule(r)) if r.rule_class == "test_suite" => r.clone(),
            _ => {
                if seen.insert(label.canonical_form()) {
                    out.push(label.clone());
                }
                return Ok(());
            }
        };
        visiting.push(label.clone());
        let strs = |r: &RuleInstance, n: &str| match r.extra.attr_values.get(n) {
            Some(zel_packages::AttrValue::StrList(l)) => l.clone(),
            _ => Vec::new(),
        };
        let test_tags_with_size = |r: &RuleInstance| -> Vec<String> {
            let mut tags = strs(r, "tags");
            let size = match r.attr_or_default("size") {
                Some(AttrValue::Str(s)) if !s.is_empty() => s,
                _ => "medium".to_string(),
            };
            if !tags.contains(&size) {
                tags.push(size);
            }
            tags
        };
        let suite_tags = strs(&rule, "tags");
        let tag_ok = |tags: &[String], f: &[String]| {
            let pos: Vec<&str> = f
                .iter()
                .filter(|x| !x.starts_with('-'))
                .map(|x| x.strip_prefix('+').unwrap_or(x.as_str()))
                .collect();
            let neg: Vec<&str> = f.iter().filter_map(|x| x.strip_prefix('-')).collect();
            (pos.is_empty() || tags.iter().any(|t| pos.contains(&t.as_str())))
                && !tags.iter().any(|t| neg.contains(&t.as_str()))
        };
        let suite_tag_ok = |tags: &[String], sf: &[String]| {
            sf.iter().all(|t| match t.strip_prefix('-') {
                Some(ex) => !tags.iter().any(|x| x == ex),
                None => {
                    let req = t.strip_prefix('+').unwrap_or(t.as_str());
                    tags.iter().any(|x| x == req)
                }
            })
        };
        let explicit = match rule.extra.attr_values.get("tests") {
            Some(zel_packages::AttrValue::LabelList(l)) if !l.is_empty() => Some(l.clone()),
            _ => None,
        };
        // The suite's own tags are filters (excluding the pseudo-tag `manual`, which only
        // keeps the suite itself out of wildcards).
        let suite_filters: Vec<String> = suite_tags.into_iter().filter(|t| t != "manual").collect();
        let manual_requested = filters.iter().any(|f| f == "manual");
        let members: Vec<(Label, bool)> = match explicit {
            Some(l) => l.into_iter().map(|l| (l, true)).collect(),
            None => pkg
                .targets
                .values()
                .filter_map(|t| match t {
                    Target::Rule(r) if r.is_test_rule() && r.rule_class != "test_suite" => {
                        Some((r.label.clone(), false))
                    }
                    _ => None,
                })
                .collect(),
        };
        for (m, is_explicit) in members {
            // Follow alias chains for explicit members (`AliasTest.java`).
            let mut cur_m = m.clone();
            let mut resolved_rule: Option<RuleInstance> = None;
            let mut alias_seen = std::collections::HashSet::new();
            for _ in 0..32 {
                if !alias_seen.insert(cur_m.clone()) {
                    break;
                }
                let mpkg = self.package(cur_m.package_identifier())?;
                if let Some(Target::Rule(r)) = mpkg.targets.get(cur_m.name()) {
                    if r.rule_class == "alias" {
                        if let Some(AttrValue::Label(Some(next))) = r.attr_or_default("actual") {
                            cur_m = next;
                            continue;
                        }
                    }
                    resolved_rule = Some(r.clone());
                }
                break;
            }
            if let Some(r) = resolved_rule {
                if r.rule_class == "test_suite" {
                    self.expand_suite_into(&cur_m, filters, out, seen, visiting, false)?;
                    continue;
                }
                let tags = test_tags_with_size(&r);
                if !is_explicit && tags.iter().any(|t| t == "manual") && !manual_requested {
                    continue;
                }
                if !suite_tag_ok(&tags, &suite_filters) || !tag_ok(&tags, filters) {
                    continue;
                }
                if seen.insert(m.canonical_form()) {
                    out.push(m);
                }
            } else {
                visiting.pop();
                return Err(format!(
                    "in test_suite rule {}: '{}' is not a test",
                    label.canonical_form(),
                    m.canonical_form()
                ));
            }
        }
        visiting.pop();
        let _ = top;
        Ok(())
    }

    fn is_visible(&self, spec: &Label, from: &PackageIdentifier) -> Result<bool, String> {
        self.is_visible_rec(spec, from)
    }

    fn is_visible_rec(&self, spec: &Label, from: &PackageIdentifier) -> Result<bool, String> {
        let name = spec.name();
        if spec.repository().is_main() && spec.package_name() == "visibility" {
            match name {
                "public" => return Ok(true),
                "private" => return Ok(false),
                _ => {}
            }
        }
        if name == "__pkg__" || name == "__subpackages__" {
            let package = spec.package_identifier();
            return Ok(if name == "__pkg__" {
                package == from
            } else {
                zel_packages::pkg_spec::PackageSpec::AllBeneath(package.clone())
                    .matches_positive(from)
            });
        }
        Ok(self.package_group_contents(spec)?.contains(from))
    }

    /// `RuleConfiguredTargetBuilder` / `ConfiguredTargetFactory`: with
    /// `--experimental_enforce_transitive_visibility`, gathers the package's `transitive_visibility`
    /// group and those of the dependencies into a `TransitiveVisibilityProvider` (stored as the
    /// list of package group labels under [`TRANSITIVE_VISIBILITY_PROVIDER`]).
    fn attach_transitive_visibility(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
        pkg: &Package,
        ct: &mut ConfiguredTarget,
    ) -> Result<(), String> {
        if !cfg.bool_option("experimental_enforce_transitive_visibility", false) {
            return Ok(());
        }
        let mut groups: Vec<String> = Vec::new();
        if let Some(tv) = &pkg.args.transitive_visibility {
            let is_group = matches!(
                self.package(tv.package_identifier())?
                    .targets
                    .get(tv.name()),
                Some(Target::PackageGroup { .. })
            );
            if !is_group {
                return Err(format!(
                    "Label '{}' in transitive_visibility does not refer to a package group",
                    tv.canonical_form()
                ));
            }
            groups.push(tv.canonical_form());
        }
        let dep_edges = self
            .edges
            .lock()
            .unwrap()
            .get(&key(label, cfg))
            .cloned()
            .unwrap_or_default();
        {
            let cache = zel_util::phase_timing::locked(&self.cache, "lock:cache");
            for (dl, dc) in dep_edges {
                if let Some(dct) = cache.get(&key(&dl, &dc)) {
                    for g in transitive_visibility_groups(dct) {
                        if !groups.contains(&g) {
                            groups.push(g);
                        }
                    }
                }
            }
        }
        if !groups.is_empty() {
            ct.providers.insert(
                TRANSITIVE_VISIBILITY_PROVIDER.to_string(),
                zel_starlark::Value::List(Arc::new(Mutex::new(zel_starlark::StarlarkList::new(
                    groups
                        .into_iter()
                        .map(zel_starlark::Value::String)
                        .collect(),
                )))),
            );
        }
        Ok(())
    }

    /// `CommonPrerequisiteValidator.validateTransitiveVisibility`.
    fn validate_transitive_visibility(
        &self,
        consumer: &RuleInstance,
        dep: &ConfiguredTarget,
    ) -> Result<bool, String> {
        for group in transitive_visibility_groups(dep) {
            let group = Label::parse_canonical(&group)
                .map_err(|e| format!("invalid transitive visibility group '{group}': {e}"))?;
            if !self
                .package_group_contents(&group)?
                .contains(consumer.label.package_identifier())
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `RuleConfiguredTargetBuilder`: evaluates the rule class's `AllowlistChecker`s against the
    /// allowlist package groups (`$allowlist_<name>` / `$whitelist_<name>` attribute defaults).
    fn evaluate_rule_allowlists(&self, r: &zel_packages::RuleInstance) -> Result<(), String> {
        let Some(rc) = r.extra.rule_class.as_ref() else {
            return Ok(());
        };
        let Some(spec) = rc.starlark.as_ref() else {
            return Ok(());
        };
        if spec.allowlist_checkers.is_empty() {
            return Ok(());
        }
        // Analysis tests are defined in their `BUILD` file, which has no `.bzl` label.
        let definition =
            Label::parse_canonical(&spec.defined_in).unwrap_or_else(|_| r.label.clone());
        for checker in &spec.allowlist_checkers {
            let group = zel_packages::allowlist::allowlist_attr_names(&checker.allowlist_attr)
                .into_iter()
                .find_map(|n| {
                    let a = rc.attrs.get(n.replace('$', "_").as_str())?;
                    match &a.default {
                        Some(AttrValue::Label(Some(l))) => Some(l.clone()),
                        _ => None,
                    }
                })
                .or_else(|| {
                    (checker.allowlist_attr
                        == zel_packages::allowlist::FUNCTION_TRANSITION_ALLOWLIST_NAME)
                        .then(|| {
                            Label::parse_canonical(&format!(
                                "@bazel_tools{}",
                                zel_packages::allowlist::FUNCTION_TRANSITION_ALLOWLIST_LABEL
                            ))
                            .ok()
                        })
                        .flatten()
                });
            // The rule extension allowlists default to groups in `@bazel_tools`.
            let group = group.or_else(|| {
                zel_packages::allowlist::rule_extension_allowlist_label(&checker.allowlist_attr)
                    .and_then(|l| Label::parse_canonical(&format!("@bazel_tools{l}")).ok())
            });
            let Some(group) = group else {
                continue;
            };
            let is_function_transition = checker.allowlist_attr
                == zel_packages::allowlist::FUNCTION_TRANSITION_ALLOWLIST_NAME;
            let declared = rc
                .attrs
                .keys()
                .any(|k| k.contains("allowlist_function_transition"));
            let contents = match self.package_group_contents(&group) {
                Ok(c) => c,
                // The implicit default lives in `@bazel_tools`; analyses without that repository
                // (minimal test workspaces) have no allowlist to enforce.
                Err(_) if is_function_transition && !declared => continue,
                // Without a bundled group (open-source `@bazel_tools` defines none for the rule
                // extension allowlists) nothing is allowlisted.
                Err(_) if !is_function_transition => {
                    zel_packages::pkg_spec::PackageGroupContents::default()
                }
                Err(e) => return Err(e),
            };
            checker
                .check(
                    &|_| true,
                    std::slice::from_ref(&contents),
                    &r.label,
                    &definition,
                )
                .map_err(|msg| {
                    format!(
                        "{}in {} rule {}: {msg}",
                        r.extra
                            .location
                            .clone()
                            .map(|l| format!("{l}: "))
                            .unwrap_or_default(),
                        r.rule_class,
                        r.label.canonical_form()
                    )
                })?;
        }
        Ok(())
    }

    fn package_group_contents(
        &self,
        group: &Label,
    ) -> Result<zel_packages::pkg_spec::PackageGroupContents, String> {
        zel_packages::pkg_spec::resolve_package_group(group, &mut |label: &Label| {
            let package = self.package(label.package_identifier())?;
            let Some(Target::PackageGroup { packages, .. }) = package.targets.get(label.name())
            else {
                return Err(format!(
                    "Label '{}' does not refer to a package group",
                    label.canonical_form()
                ));
            };
            let mapping = self
                .loader
                .config()
                .lookup
                .resolver
                .mapping(label.repository());
            let specs = packages
                .iter()
                .map(|raw| {
                    zel_packages::pkg_spec::PackageSpec::parse(&mapping, label.repository(), raw)
                        .map_err(|e| format!("package group '{}': {e}", label.canonical_form()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let includes = package
                .group_includes
                .get(label.name())
                .cloned()
                .unwrap_or_default();
            Ok((specs, includes))
        })
    }
}

fn merge_execution_properties(
    platform: &BTreeMap<String, String>,
    target: &BTreeMap<String, String>,
    group: Option<&str>,
) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();
    for (properties, scope) in [
        (platform, None),
        (platform, group),
        (target, None),
        (target, group),
    ] {
        for (key, value) in properties {
            let (entry_group, name) = match key.split_once('.') {
                Some((prefix, name)) => (Some(prefix), name),
                None => (None, key.as_str()),
            };
            if entry_group == scope {
                if value.is_empty() {
                    result.remove(name);
                } else {
                    result.insert(name.to_string(), value.clone());
                }
            }
        }
    }
    result
}

pub(crate) fn validate_execution_property_groups(
    rule: &RuleInstance,
    cfg: &BuildConfigurationKey,
    resolver: &dyn DepResolver,
    groups: impl IntoIterator<Item = String>,
) -> Result<(), String> {
    let groups: std::collections::BTreeSet<String> = groups.into_iter().collect();
    if let Some(value) = rule.attr_or_default("exec_properties") {
        if let AttrValue::StrDict(properties) =
            zel_analysis::select::resolve_select(&value, "exec_properties", rule, cfg, resolver)?
        {
            for (key, _) in properties {
                if let Some((group, _)) = key.split_once('.') {
                    if !groups.contains(group) {
                        return Err(format!(
                            "in exec_properties attribute of {}: unknown execution group '{group}'",
                            rule.label.canonical_form()
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

impl TargetResolver {
    /// `CommonPrerequisiteValidator.validateDirectPrerequisiteForDeprecation`: a rule warning when
    /// a rule that is not itself deprecated depends, from another package, on a deprecated rule
    /// (or on an output file of one).
    fn warn_if_deprecated_prerequisite(&self, consumer: &RuleInstance, dep: &ConfiguredTarget) {
        use zel_packages::attr::AttrValue;
        let deprecation_of = |r: &RuleInstance| match r.extra.attr_values.get("deprecation") {
            Some(AttrValue::Str(d)) => Some(d.clone()),
            _ => None,
        };
        if deprecation_of(consumer).is_some() {
            return;
        }
        let target_label = dep.dependency_label();
        if target_label.package_identifier() == consumer.label.package_identifier() {
            return;
        }
        // The resolver's memo skips a clone of the package for the common case; a package that is
        // not memoized (including one with errors, whose targets are still readable here) goes
        // through the loader as before.
        let memoized = zel_util::phase_timing::locked(&self.packages, "lock:packages")
            .get(target_label.package_identifier())
            .cloned();
        let pkg = match memoized {
            Some(pkg) => pkg,
            None => match self.loader.load_package(target_label.package_identifier()) {
                Ok(pkg) => Arc::new(pkg),
                Err(_) => return,
            },
        };
        let (generating, rule) = match pkg.targets.get(target_label.name()) {
            Some(zel_packages::Target::Rule(r)) => (None, r),
            Some(zel_packages::Target::OutputFile {
                generating_rule, ..
            }) => match pkg.targets.get(generating_rule.name()) {
                Some(zel_packages::Target::Rule(r)) => (Some(generating_rule.clone()), r),
                _ => return,
            },
            _ => return,
        };
        let Some(msg) = deprecation_of(rule) else {
            return;
        };
        let loc = consumer
            .extra
            .location
            .clone()
            .map(|l| format!("{l}: "))
            .unwrap_or_default();
        let head = format!(
            "WARNING: {loc}in {} rule {}: target '{}' depends on",
            consumer.rule_class,
            consumer.label.canonical_form(),
            consumer.label.canonical_form()
        );
        let warning = match generating {
            Some(g) => format!(
                "{head} the output file {} of a deprecated rule {}': {msg}",
                target_label.canonical_form(),
                g.canonical_form()
            ),
            None => format!(
                "{head} deprecated target '{}': {msg}",
                target_label.canonical_form()
            ),
        };
        // Keyed by the configured target under analysis (the top of the stack), so nested
        // analyses of the same label in another configuration keep their own warnings.
        let Some(owner) = self.stack.lock().unwrap().last().copied() else {
            return;
        };
        let mut edge_warnings = self.edge_warnings.lock().unwrap();
        let warnings = edge_warnings.entry(owner).or_default();
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
}

thread_local! {
    /// Set while [`DepResolver::speculatively`] runs on this thread.
    static SPECULATIVE_LOOKUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Abort count of the thread when the outermost speculative lookup began: only walks given
    /// up since then belong to it.
    pub(super) static SPECULATIVE_ABORT_BASE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl DepResolver for TargetResolver {
    fn prefetches_dependencies(&self) -> bool {
        self.parallel_enabled()
    }

    fn prefetch_configured_targets(&self, labels: &[Label], cfg: &BuildConfigurationKey) {
        if self.parallel_enabled() {
            self.queue_dependencies(labels, cfg);
        }
    }

    fn speculatively(&self, f: &mut dyn FnMut()) {
        let previous = SPECULATIVE_LOOKUP.with(|s| s.replace(true));
        let base = SPECULATIVE_ABORT_BASE.with(std::cell::Cell::get);
        if !previous {
            SPECULATIVE_ABORT_BASE.with(|b| b.set(Self::aborts_so_far()));
        }
        f();
        SPECULATIVE_ABORT_BASE.with(|b| b.set(base));
        SPECULATIVE_LOOKUP.with(|s| s.set(previous));
    }

    fn check_rule_allowlists(&self, rule: &RuleInstance) -> Result<(), String> {
        self.evaluate_rule_allowlists(rule)
    }

    fn map_platform_configuration(
        &self,
        cfg: &BuildConfigurationKey,
    ) -> Result<BuildConfigurationKey, String> {
        if cfg.core_only {
            return Ok(cfg.clone());
        }
        let initial = if cfg.platforms.is_empty() {
            self.config.platform_mapping.map(cfg)?
        } else {
            cfg.clone()
        };
        let mut out = match self.apply_platform_flags(&initial)? {
            Some(with_flags) => with_flags,
            None => self.config.platform_mapping.map(&initial)?,
        };
        out.platform_mapping_applied = true;
        Ok(out)
    }

    fn scope_configuration(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Result<BuildConfigurationKey, String> {
        self.scoped_configuration(label, cfg)
    }

    fn execution_properties(
        &self,
        rule: &RuleInstance,
        cfg: &BuildConfigurationKey,
        platform: Option<&str>,
        group: Option<&str>,
    ) -> Result<BTreeMap<String, String>, String> {
        let resolver: Arc<dyn DepResolver> = self.me();
        let platform = platform
            .map(str::to_string)
            .unwrap_or_else(|| self.config.default_exec_platform());
        let default_host = format!(
            "@@{}//host:host",
            self.config.platforms_repo.trim_start_matches('@')
        );
        let ct = if platform == default_host {
            crate::toolchain::configured_host_platform(cfg, &resolver, &self.config)?
        } else {
            let label = Label::parse_canonical(&platform).map_err(|e| e.to_string())?;
            resolver.configured_target(&label, &cfg.to_core_only())?
        };
        let mut platform_properties = BTreeMap::new();
        let Some(zel_starlark::Value::ProviderInstance { fields, .. }) =
            ct.providers.get("PlatformInfo")
        else {
            return Err(format!("{platform} does not provide PlatformInfo"));
        };
        if let Some(zel_starlark::Value::Dict(properties)) = fields.get("exec_properties") {
            for (key, value) in properties.lock().unwrap().items() {
                if let (zel_starlark::Value::String(key), zel_starlark::Value::String(value)) =
                    (key, value)
                {
                    platform_properties.insert(key, value);
                }
            }
        }
        let target_properties = match rule.attr_or_default("exec_properties") {
            Some(value) => match zel_analysis::select::resolve_select(
                &value,
                "exec_properties",
                rule,
                cfg,
                self,
            )? {
                AttrValue::StrDict(properties) => properties.into_iter().collect(),
                _ => BTreeMap::new(),
            },
            None => BTreeMap::new(),
        };
        Ok(merge_execution_properties(
            &platform_properties,
            &target_properties,
            group,
        ))
    }

    fn package_loader(&self) -> Option<Arc<PackageLoader>> {
        Some(self.loader.clone())
    }

    fn transition_cache(&self) -> Option<&zel_analysis::transition::TransitionCache> {
        Some(&self.transition_cache)
    }

    fn constraint_dependency_targets(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Vec<(String, Arc<ConfiguredTarget>)> {
        let dependencies = self
            .constraint_edges
            .lock()
            .unwrap()
            .get(&key(label, cfg))
            .cloned()
            .unwrap_or_default();
        let cache = zel_util::phase_timing::locked(&self.cache, "lock:cache");
        dependencies
            .iter()
            .filter_map(|(attr, dep_label, dep_cfg)| {
                cache
                    .get(&key(dep_label, dep_cfg))
                    .cloned()
                    .map(|dependency| (attr.to_string(), dependency))
            })
            .collect()
    }

    fn transitive_analysis_test_label_count(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Option<usize> {
        // `RuleConfiguredTargetBuilder.transitiveLabels`: the labels of every attribute
        // prerequisite that carries a `TransitiveLabelsInfo`, i.e. that was analyzed with
        // `--evaluating_for_analysis_test`, plus the rule's own label.
        let edges = self.prerequisite_edges.lock().unwrap();
        // A rule transition records a target's edges under its pre-transition lookup key, while
        // the edges to it carry the transitioned configuration: index lookup keys by the
        // configured target they produced.
        let mut lookup_keys: HashMap<NodeKey, Vec<NodeKey>> = HashMap::new();
        for (k, ct) in zel_util::phase_timing::locked(&self.cache, "lock:cache").iter() {
            lookup_keys
                .entry(key(&ct.label, &ct.configuration))
                .or_default()
                .push(*k);
        }
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut visited: std::collections::HashSet<NodeKey> = std::collections::HashSet::new();
        seen.insert(label.canonical_form());
        let mut work = vec![(label.clone(), cfg.clone(), false)];
        while let Some((l, c, inherited)) = work.pop() {
            let k = key(&l, &c);
            if !visited.insert(k) {
                continue;
            }
            let mut keys = lookup_keys.get(&k).cloned().unwrap_or_default();
            keys.push(k);
            for lk in keys {
                let Some(deps) = edges.get(&lk) else {
                    continue;
                };
                for (dl, dc) in deps {
                    // Generated files are analyzed in a configuration without the dependencies'
                    // transitions; they and the rule generating them stand in for the
                    // prerequisite of the (flagged) consumer.
                    let generator = match self.generating_rule(dl) {
                        Ok(Some(rule)) => Some(rule),
                        _ => None,
                    };
                    let flagged = dc.bool_option("evaluating_for_analysis_test", false)
                        || (inherited && **dc == c)
                        || generator.is_some()
                            && (c.bool_option("evaluating_for_analysis_test", false) || inherited);
                    if !flagged {
                        continue;
                    }
                    let is_file = generator.is_some();
                    let dl = generator.unwrap_or_else(|| dl.clone());
                    seen.insert(dl.canonical_form());
                    work.push((dl, (**dc).clone(), inherited || is_file));
                }
            }
        }
        Some(seen.len())
    }

    fn root_module_repo_name(&self) -> Option<String> {
        self.loader.config().lookup.resolver.root_module_repo_name()
    }

    fn repo_mapping_entries(&self, repo: &str) -> Vec<(String, String)> {
        let owner = if repo.is_empty() {
            zel_cmdline::RepositoryName::main()
        } else {
            zel_cmdline::RepositoryName::create_unvalidated(repo)
        };
        let m = self.loader.config().lookup.resolver.mapping(&owner);
        m.entries()
            .map(|(a, c)| (a.clone(), c.name().to_string()))
            .collect()
    }

    fn loaded_package_repos(&self, label: &Label, cfg: &BuildConfigurationKey) -> Vec<String> {
        // Must be a pure function of the configured target: the global set of loaded
        // packages/.bzl files grows during a build, which made the same target's
        // `.repo_mapping` content differ between analyses ("conflicting actions").
        let mut repos = std::collections::BTreeSet::new();
        repos.insert(label.repository().name().to_string());
        // Do not go through `transitive_packages(label, cfg)` itself: the target is mid-analysis,
        // so its own entry in `pkg_sets` must not be cached from a partial edge list. Its direct
        // dependencies are fully analysed.
        // While `label` is being analyzed, its direct dependencies are recorded under its lookup
        // key at the top of the analysis stack. Incoming rule-level transitions change the
        // configuration after that key was recorded, so `cfg` may not match it; an entry under
        // `cfg` could then belong to another (possibly unfinished) analysis of the same label.
        let top = self.stack.lock().unwrap().last().copied();
        let top_cfg = self.stack_cfg.lock().unwrap().last().cloned();
        // Only a transitioned configuration (differing from the one the stack entry was pushed
        // with) needs the stack lookup; otherwise `cfg` is the recorded key.
        let transitioned = top_cfg
            .as_ref()
            .is_some_and(|c| key(label, c) != key(label, cfg));
        let mut deps = match top.filter(|k| transitioned && k.label() == *label) {
            Some(top) => self
                .edges
                .lock()
                .unwrap()
                .get(&top)
                .map(|e| {
                    e.items
                        .iter()
                        .map(|(l, c)| (l.clone(), (**c).clone()))
                        .collect()
                })
                .unwrap_or_default(),
            None => self.direct_deps(label, cfg),
        };
        deps.retain(|(l, _)| !self.is_platform_like(l, 0));
        for (l, c) in deps {
            for m in self.transitive_packages(&l, &c).to_vec() {
                repos.insert(m.repo);
            }
        }
        repos.into_iter().collect()
    }

    fn rule_instance(&self, label: &Label) -> Result<Option<RuleInstance>, String> {
        let pkg = self.package(label.package_identifier())?;
        Ok(match pkg.targets.get(label.name()) {
            Some(Target::Rule(r)) => Some(r.clone()),
            // Aspects applied to a generated file apply to its generating rule's target only
            // with `apply_to_generating_rules`; plain files have no rule.
            _ => None,
        })
    }

    fn generating_rule(&self, label: &Label) -> Result<Option<Label>, String> {
        let pkg = self.package(label.package_identifier())?;
        Ok(match pkg.targets.get(label.name()) {
            Some(Target::OutputFile {
                generating_rule, ..
            }) => Some(generating_rule.clone()),
            _ => None,
        })
    }

    fn target_platform_has_constraint(
        &self,
        cfg: &BuildConfigurationKey,
        value: &Label,
    ) -> Result<bool, String> {
        let me: Arc<dyn DepResolver> = self.me();
        let platform =
            crate::toolchain::target_platform(cfg, &me, &self.config)?.expect("platform");
        let cv = self.analyze(value, cfg)?;
        Ok(crate::toolchain::platform_has_value(&platform, &cv))
    }

    fn aspect_cache_get(&self, key: &str) -> Option<Arc<ConfiguredTarget>> {
        self.aspects.lock().unwrap().get(key).cloned()
    }

    fn aspect_cache_put(&self, key: String, value: Arc<ConfiguredTarget>) {
        if Self::walk_given_up() {
            return;
        }
        self.aspects.lock().unwrap().insert(key, value);
        self.bump_reach_epoch();
    }

    fn push_aspect_owner(&self, label: &Label, cfg: &BuildConfigurationKey) {
        let depth = self.stack.lock().unwrap().len();
        self.aspect_owners
            .lock()
            .unwrap()
            .push((key(label, cfg), depth));
    }

    fn pop_aspect_owner(&self) {
        self.aspect_owners.lock().unwrap().pop();
    }

    fn aspect_toolchains(
        &self,
        owner: &Label,
        toolchains: &[zel_starlark::Value],
        exec_compatible_with: &[String],
        cfg: &BuildConfigurationKey,
    ) -> Result<
        (
            BTreeMap<String, zel_starlark::Value>,
            BTreeMap<String, String>,
        ),
        String,
    > {
        let list = zel_starlark::Value::List(Arc::new(Mutex::new(
            zel_starlark::StarlarkList::new(toolchains.to_vec()),
        )));
        let types = crate::toolchain_requests(Some(&list));
        let ecw: Vec<Label> = exec_compatible_with
            .iter()
            .filter_map(|s| Label::parse_canonical(s).ok())
            .collect();
        let me: Arc<dyn DepResolver> = self.me();
        let tc = crate::resolve_ctx_toolchains(owner, &types, &ecw, cfg, &self.config, &me)?;
        Ok((tc.toolchains, tc.make_variables))
    }

    fn resolve_aspect_exec_context(
        &self,
        owner: &Label,
        def: &zel_packages::aspect::AspectDef,
        cfg: &BuildConfigurationKey,
    ) -> Result<Option<zel_analysis::starlark_rule::AspectExecResolution>, String> {
        let list = zel_starlark::Value::List(Arc::new(Mutex::new(
            zel_starlark::StarlarkList::new(def.toolchains.clone()),
        )));
        let mut types = crate::toolchain_requests(Some(&list));
        crate::merge_subrule_toolchain_requests(&mut types, &def.subrules);
        let ecw: Vec<Label> = def
            .exec_compatible_with
            .iter()
            .filter_map(|s| Label::parse_canonical(s).ok())
            .collect();
        let me: Arc<dyn DepResolver> = self.me();
        let mut out = zel_analysis::starlark_rule::AspectExecResolution {
            exec_platform: Some(self.config.default_exec_platform()),
            ..Default::default()
        };
        if !types.is_empty() || !ecw.is_empty() {
            let tc = crate::resolve_ctx_toolchains(owner, &types, &ecw, cfg, &self.config, &me)?;
            out.exec_platform = Some(tc.exec_platform);
            out.toolchains = tc.toolchains;
            out.toolchain_targets = tc.targets_by_type;
            out.extra_make_variables = tc.make_variables;

            let auto_eg = def
                .attrs
                .iter()
                .find(|a| a.name == "_use_auto_exec_groups")
                .and_then(|a| match &a.default {
                    Some(AttrValue::Bool(b)) => Some(*b),
                    _ => None,
                })
                .unwrap_or_else(|| cfg.bool_option("incompatible_auto_exec_groups", false));
            if auto_eg {
                for t in &types {
                    let gname = t.toolchain_type.canonical_form();
                    let gtc = crate::resolve_ctx_toolchains(
                        owner,
                        std::slice::from_ref(t),
                        &ecw,
                        cfg,
                        &self.config,
                        &me,
                    )?;
                    out.exec_group_platforms
                        .insert(gname.clone(), gtc.exec_platform);
                    out.exec_group_toolchain_targets
                        .insert(gname.clone(), gtc.targets_by_type);
                    out.exec_group_toolchains.insert(gname, gtc.toolchains);
                }
            }
        }
        if let Some(zel_starlark::Value::Dict(d)) = &def.exec_groups {
            for (name, g) in d.lock().unwrap().items() {
                let Some(name) = name.as_str().map(str::to_string) else {
                    continue;
                };
                let zel_starlark::Value::Struct(gs) = &g else {
                    continue;
                };
                let copy = matches!(
                    gs.fields.get("copy_from_rule"),
                    Some(zel_starlark::Value::Bool(true))
                );
                let mut gtypes = crate::toolchain_requests(gs.fields.get("toolchains"));
                let mut gecw: Vec<Label> = gs
                    .fields
                    .get("exec_compatible_with")
                    .map(crate::label_list)
                    .unwrap_or_default();
                if copy {
                    gtypes.extend(types.clone());
                    gecw.extend(ecw.clone());
                }
                let tc =
                    crate::resolve_ctx_toolchains(owner, &gtypes, &gecw, cfg, &self.config, &me)?;
                out.exec_group_platforms
                    .insert(name.clone(), tc.exec_platform);
                out.exec_group_toolchain_targets
                    .insert(name.clone(), tc.targets_by_type);
                out.exec_group_toolchains.insert(name, tc.toolchains);
            }
        }
        Ok(Some(out))
    }

    fn configured_target(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Result<Arc<ConfiguredTarget>, String> {
        let mut ct = self.analyze(label, cfg)?;
        if !ct.configuration.is_exec {
            return Ok(ct);
        }
        let (aspects, params) = self.exec_aspects.lock().unwrap().clone();
        if aspects.is_empty() {
            return Ok(ct);
        }
        let target_key = key(&ct.label, &ct.configuration);
        {
            let mut active = self.active_exec_aspects.lock().unwrap();
            if active.contains(&target_key) {
                return Err(format!(
                    "cycle while applying execution aspects to {}",
                    ct.label.canonical_form()
                ));
            }
            active.push(target_key);
        }
        struct ExecAspectGuard<'a>(&'a TargetResolver);
        impl Drop for ExecAspectGuard<'_> {
            fn drop(&mut self) {
                self.0.active_exec_aspects.lock().unwrap().pop();
            }
        }
        let _guard = ExecAspectGuard(self);
        let mut inputs = zel_analysis::starlark_rule::AnalysisInputs::new(self.me());
        inputs.sibling_repository_layout =
            self.config.sibling_repository_layout || self.loader.config().sibling_repository_layout;
        inputs.exec_platform = Some(self.config.default_exec_platform());
        for aspect in &aspects {
            ct = zel_analysis::starlark_rule::apply_aspect_cli(&inputs, ct, aspect, &params)?;
        }
        Ok(ct)
    }

    fn check_dependency(
        &self,
        consumer: &RuleInstance,
        attr: &str,
        dep: &ConfiguredTarget,
    ) -> Result<(), String> {
        self.check_dependency_with_private_attr_origin(consumer, attr, dep, None)
    }

    fn check_dependency_with_private_attr_origin(
        &self,
        consumer: &RuleInstance,
        attr: &str,
        dep: &ConfiguredTarget,
        private_attr_visibility_origin: Option<&Label>,
    ) -> Result<(), String> {
        let (stack_owner, stack_depth) = {
            let st = self.stack.lock().unwrap();
            (st.last().copied(), st.len())
        };
        // `RuleContext.Builder.forAspect()`: edges requested by an aspect never warn about
        // deprecation (the base target already did).
        let mut for_aspect = false;
        if let Some(owner) = stack_owner {
            let edge_cfg = self.intern_edge_config(&dep.configuration);
            {
                let mut e = self.edges.lock().unwrap();
                let v = e.entry(owner).or_default();
                v.push_unique(
                    &dep.label,
                    (dep.label.clone(), edge_cfg.clone()),
                    |(l, c)| *l == dep.label && (Arc::ptr_eq(c, &edge_cfg) || **c == *edge_cfg),
                );
            }
            let in_aspect = {
                let ao = self.aspect_owners.lock().unwrap();
                matches!(ao.last(), Some((_, depth)) if stack_depth == *depth)
            };
            for_aspect = in_aspect;
            if !in_aspect && !attr.starts_with('[') && !attr.starts_with('$') {
                let mut pe = self.prerequisite_edges.lock().unwrap();
                let v = pe.entry(owner).or_default();
                v.push_unique(
                    &dep.label,
                    (dep.label.clone(), edge_cfg.clone()),
                    |(l, c)| *l == dep.label && (Arc::ptr_eq(c, &edge_cfg) || **c == *edge_cfg),
                );
            }
            let edge_attr = self.intern_edge_attr(attr);
            let mut e = self.constraint_edges.lock().unwrap();
            let v = e.entry(owner).or_default();
            v.push_unique(
                &dep.label,
                (edge_attr.clone(), dep.label.clone(), edge_cfg.clone()),
                |(a, l, c)| {
                    (Arc::ptr_eq(a, &edge_attr) || **a == *edge_attr)
                        && *l == dep.label
                        && (Arc::ptr_eq(c, &edge_cfg) || **c == *edge_cfg)
                },
            );
        }
        let prefix = || {
            let loc = consumer
                .extra
                .location
                .clone()
                .map(|l| format!("{l}: "))
                .unwrap_or_default();
            format!(
                "{loc}in {attr} attribute of {} rule {}: ",
                consumer.rule_class,
                consumer.label.canonical_form()
            )
        };
        // `RuleContext.validateDirectPrerequisiteType`: a label that is not a rule, names no
        // existing file and is not allowed as a file -> a misspelled rule.
        if dep.rule_class == "source file" {
            let def = consumer
                .extra
                .rule_class
                .as_ref()
                .and_then(|rc| rc.attr_or_implicit(attr));
            let file_disallowed = def
                .map(|a| {
                    matches!(
                        a.ty,
                        zel_packages::attr::AttrType::Label
                            | zel_packages::attr::AttrType::LabelList
                            | zel_packages::attr::AttrType::LabelKeyedStringDict
                            | zel_packages::attr::AttrType::StringKeyedLabelDict
                    ) && match &a.allowed_files {
                        zel_packages::attr::FileTypes::Any => a.files_unspecified,
                        zel_packages::attr::FileTypes::NoFiles => true,
                        zel_packages::attr::FileTypes::Extensions(exts) => {
                            !exts.iter().any(|e| dep.label.name().ends_with(e))
                        }
                    }
                })
                .unwrap_or(false);
            if file_disallowed {
                let missing = self
                    .loader
                    .config()
                    .lookup
                    .resolver
                    .repo_root(dep.label.repository())
                    .map(|root| {
                        let path = root
                            .get_relative(dep.label.package_identifier().package_fragment())
                            .get_relative_str(dep.label.name());
                        !self.loader.config().lookup.fs.exists(&path, true)
                    })
                    .unwrap_or(false);
                if missing {
                    let kind = if dep.label.name().contains('.') {
                        "target"
                    } else {
                        "rule"
                    };
                    return Err(format!(
                        "{}{kind} '{}' does not exist",
                        prefix(),
                        dep.label.canonical_form()
                    ));
                } else if def.is_some_and(|a| !a.files_unspecified) {
                    let expected = match def.map(|a| &a.allowed_files) {
                        Some(zel_packages::attr::FileTypes::Extensions(exts))
                            if !exts.is_empty() =>
                        {
                            format!(" (expected {})", exts.join(", "))
                        }
                        _ => " (expected no files)".to_string(),
                    };
                    return Err(format!(
                        "{}source file '{}' is misplaced here{expected}",
                        prefix(),
                        dep.label.canonical_form()
                    ));
                }
            }
        }
        if !self.validate_transitive_visibility(consumer, dep)? {
            return Err(format!(
                "{}Transitive visibility error: {} is not transitively visible from {}. {} inherits a transitive_visibility declaration from its package or one of its dependencies that does not allow {}",
                prefix(),
                dep.label.canonical_form(),
                consumer.label.canonical_form(),
                dep.label.canonical_form(),
                consumer.label.canonical_form()
            ));
        }
        // `package_group` prerequisite check (`CommonPrerequisiteValidator.validateDirectPrerequisiteForLocalFiles`):
        // a `package_group` may only appear in `visibility`, `includes`, or an attribute expecting
        // `PackageSpecificationProvider`.
        if dep.rule_class == "package_group"
            && !matches!(attr, "visibility" | "includes" | "transitive_visibility")
            && !attr.starts_with("_allowlist_")
        {
            let allows_pkg_spec = consumer
                .extra
                .rule_class
                .as_ref()
                .and_then(|rc| rc.attr_or_implicit(attr))
                .is_some_and(|a| {
                    a.providers
                        .iter()
                        .any(|g| g.iter().any(|p| p.contains("PackageSpecification")))
                });
            if !allows_pkg_spec {
                return Err(format!(
                    "{}in {} attribute of {} rule {}: misplaced package_group '{}' (package_group targets can only be referenced in visibility attributes)",
                    consumer.extra.location.clone().map(|l| format!("{l}: ")).unwrap_or_default(),
                    attr,
                    consumer.rule_class,
                    consumer.label.canonical_form(),
                    dep.label.canonical_form()
                ));
            }
        }
        let is_late_bound = consumer
            .extra
            .rule_class
            .as_ref()
            .and_then(|rc| rc.attr_or_implicit(attr))
            .is_some_and(|a| a.late_bound.is_some());
        // Visibility for late-bound and internal toolchain dependencies is checked elsewhere.
        let skip_vis = is_late_bound
            || matches!(
                attr,
                "$toolchains"
                    | "$target_platform"
                    | "$exec_platform"
                    | "$genrule_setup"
                    | "[toolchain dependency: test]"
            );
        let skip_config_setting_visibility = dep.rule_class == "config_setting"
            && !self
                .loader
                .config()
                .incompatible_enforce_config_setting_visibility;
        let mut errors = Vec::new();
        if self.config.check_visibility && !skip_vis && !skip_config_setting_visibility {
            // Visibility of a private (underscore) attribute's default is checked from the
            // package of the rule's definition (--incompatible_visibility_private_attributes_at_definition),
            // with fallback to the consuming target's package.
            let def_label = if attr.starts_with('_') && !is_late_bound {
                private_attr_visibility_origin.cloned().or_else(|| {
                    consumer
                        .extra
                        .rule_class
                        .as_ref()
                        .and_then(|rc| rc.starlark.as_ref())
                        .and_then(|sp| Label::parse_canonical(&sp.defined_in).ok())
                })
            } else {
                None
            };
            let consumer_pkg = consumer.label.package_identifier();
            let dep_pkg = dep.dependency_label().package_identifier();
            let check_from = |from: &PackageIdentifier| -> Result<bool, String> {
                if dep_pkg == from && !dep.created_in_symbolic_macro {
                    return Ok(true);
                }
                for spec in &dep.visibility {
                    if self.is_visible(spec, from)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            // `package_group` targets are always visible (their visibility is implicitly public).
            if dep.rule_class != "package_group" {
                let mut visible = false;
                let mut visibility_error = None;
                if let Some(l) = &def_label {
                    match check_from(l.package_identifier()) {
                        Ok(v) => visible = v,
                        Err(e) => visibility_error = Some(e),
                    }
                }
                if !visible && visibility_error.is_none() {
                    let mut chain = consumer.extra.macro_visibility_chain.as_slice();
                    while let Some((inner, outer)) = chain.split_last() {
                        if !inner.delegated_labels.contains(dep.dependency_label()) {
                            break;
                        }
                        chain = outer;
                    }
                    let declaration = chain.last();
                    if declaration.is_some_and(|m| m.is_finalizer) {
                        match check_from(consumer_pkg) {
                            Ok(v) => visible = v,
                            Err(e) => visibility_error = Some(e),
                        }
                    }
                    if !visible && visibility_error.is_none() {
                        match check_from(
                            declaration.map_or(consumer_pkg, |m| &m.definition_package),
                        ) {
                            Ok(v) => visible = v,
                            Err(e) => visibility_error = Some(e),
                        }
                    }
                }
                if let Some(e) = visibility_error {
                    errors.push(e);
                } else if !visible {
                    let reported_from = def_label
                        .as_ref()
                        .map(zel_cmdline::Label::canonical_form)
                        .unwrap_or_else(|| consumer.label.canonical_form());
                    let mut msg = format!(
                        "Visibility error:\n{} is not visible from\ntarget '{reported_from}'\nRecommendation: modify the visibility declaration if you think the dependency is legitimate. For more info see https://bazel.build/concepts/visibility",
                        dep.describe_with_aliases(false),
                    );
                    if dep.actual_rule_class_name() == "source file" {
                        msg.push_str(". To set the visibility of that source file target, use the exports_files() function");
                    }
                    // `RuleContext.reportError` without the attribute: `in <kind> rule <label>: `.
                    let loc = consumer
                        .extra
                        .location
                        .clone()
                        .map(|l| format!("{l}: "))
                        .unwrap_or_default();
                    errors.push(format!(
                        "{loc}in {} rule {}: {msg}",
                        consumer.rule_class,
                        consumer.label.canonical_form()
                    ));
                }
            }
        }
        // testonly (skipped when consumer is an alias since alias advertises any provider and the
        // consumer of the alias checks both the alias and the underlying target's testonly).
        let dep_is_testonly = dep.testonly || dep.actual_testonly.unwrap_or(false);
        let output_file_testonly_enabled = if dep.actual_rule_class_name() == "generated file" {
            self.stack_cfg
                .lock()
                .unwrap()
                .last()
                .and_then(|cfg| {
                    cfg.native
                        .get("incompatible_check_testonly_for_output_files")
                })
                .is_some_and(|setting| {
                    matches!(
                        &setting.value,
                        zel_analysis::build_options::ConfigValue::Scalar(value)
                            if value == "true"
                    )
                })
        } else {
            true
        };
        if dep_is_testonly
            && output_file_testonly_enabled
            && !consumer.testonly
            && !matches!(
                consumer.rule_class.as_str(),
                "alias" | "label_flag" | "label_setting"
            )
        {
            let head = if attr.starts_with('$') {
                let loc = consumer
                    .extra
                    .location
                    .clone()
                    .map(|l| format!("{l}: "))
                    .unwrap_or_default();
                format!(
                    "{loc}in {} rule {}: ",
                    consumer.rule_class,
                    consumer.label.canonical_form()
                )
            } else {
                prefix()
            };
            errors.push(format!(
                "{head}non-test target '{}' depends on testonly {} and doesn't have testonly attribute set",
                consumer.label.canonical_form(),
                dep.describe_with_aliases(false)
            ));
        }
        if !for_aspect {
            self.warn_if_deprecated_prerequisite(consumer, dep);
        }
        let enforce_constraints = self
            .stack_cfg
            .lock()
            .unwrap()
            .last()
            .map(|config| config.bool_option("enforce_constraints", true))
            .unwrap_or_else(|| dep.configuration.bool_option("enforce_constraints", true));
        if enforce_constraints
            && !matches!(
                attr,
                "compatible_with"
                    | "restricted_to"
                    | "fulfills"
                    | "visibility"
                    | "includes"
                    | "transitive_visibility"
                    | "target_compatible_with"
                    | "exec_compatible_with"
                    | "exec_group_compatible_with"
            )
            && !attr.starts_with('$')
            && !attr.starts_with("[toolchain dependency:")
        {
            crate::constraints::check_dependency(consumer, attr, dep, &self.loader)?;
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        }
    }
}

/// Source-file configured target.
#[allow(dead_code)]
pub(crate) fn source_file_target(label: &Label, cfg: &BuildConfigurationKey) -> ConfiguredTarget {
    source_file_target_with_layout(label, cfg, false)
}

pub(crate) fn source_file_target_with_layout(
    label: &Label,
    cfg: &BuildConfigurationKey,
    sibling_repository_layout: bool,
) -> ConfiguredTarget {
    let rel = label
        .package_identifier()
        .package_fragment()
        .get_relative_str(label.name());
    let art = Artifact::source_with_layout(rel, label.clone(), sibling_repository_layout);
    let mut ct = ConfiguredTarget::new(label.clone(), cfg.clone(), "source file".to_string());
    ct.default_info = DefaultInfo {
        files: vec![art.clone()],
        executable: Some(art.clone()),
        ..Default::default()
    };
    ct.providers.insert(
        "DefaultInfo".into(),
        zel_analysis::starlark_rule::// FilesToRunProvider.fromSingleExecutableArtifact: a source file is its own executable.
        default_info_provider(
            std::slice::from_ref(&art),
            Default::default(),
            Default::default(),
            Some(art.clone()),
        ),
    );
    let mut groups = BTreeMap::new();
    groups.insert("default".to_string(), vec![art]);
    ct.output_groups = zel_analysis::OutputGroupInfo {
        groups,
        ..Default::default()
    };
    ct
}

#[cfg(test)]
mod visibility_tests {
    use super::*;
    use zel_cmdline::RepositoryName;
    use zel_packages::{LoaderConfig, SimpleRepoResolver};
    use zel_vfs::{FileSystem, InMemoryFileSystem, PathFragment};

    #[test]
    fn subpackage_visibility_label_keeps_unresolved_repository_identity() {
        let fs = Arc::new(InMemoryFileSystem::default());
        let root = PathFragment::create("/ws");
        fs.create_directory_and_parents(&root).unwrap();
        let loader = PackageLoader::new(LoaderConfig::new(
            fs,
            Arc::new(SimpleRepoResolver::new(root)),
        ));
        let resolver = TargetResolver::new(loader, AnalysisConfig::new());

        let owner = RepositoryName::create_unvalidated("protobuf+");
        let repository = RepositoryName::create_non_visible("io_kythe", &owner);
        let group =
            PackageIdentifier::create(repository.clone(), PathFragment::create("kythe/cxx/tools"))
                .unwrap();
        let subpackages = Label::create(group, "__subpackages__").unwrap();
        let descendant =
            PackageIdentifier::create(repository, PathFragment::create("kythe/cxx/tools/compiler"))
                .unwrap();

        assert!(resolver.is_visible(&subpackages, &descendant).unwrap());
    }
}

#[cfg(test)]
mod wildcard_toolchain_tests {
    use super::*;
    use zel_packages::{LoaderConfig, SimpleRepoResolver};
    use zel_vfs::{FileSystem, InMemoryFileSystem, PathFragment};

    fn expander(files: &[(&str, &str)]) -> LoaderExpander {
        let fs = Arc::new(InMemoryFileSystem::default());
        let root = PathFragment::create("/ws");
        for (path, content) in files {
            let full = root.get_relative(&PathFragment::create(path));
            fs.create_directory_and_parents(&full.parent_directory().unwrap())
                .unwrap();
            fs.write_file(&full, content.as_bytes()).unwrap();
        }
        LoaderExpander {
            loader: PackageLoader::new(LoaderConfig::new(
                fs,
                Arc::new(SimpleRepoResolver::new(root)),
            )),
        }
    }

    const FILES: &[(&str, &str)] = &[
        ("MODULE.bazel", ""),
        (
            "tc/BUILD",
            "toolchain_type(name = \"type\")\n\
             toolchain(name = \"tc\", toolchain_type = \":type\", toolchain = \":impl\")\n\
             alias(name = \"alias\", actual = \"//other:target\")\n",
        ),
        ("other/BUILD", "load(\":m.bzl\", \"x\")\n"),
        ("other/m.bzl", "x = 1\n"),
    ];

    /// `RegisteredToolchainsFunction` resolves its patterns with
    /// `FilteringPolicies.ruleTypeExplicit("toolchain")`, so an `alias` matched by `:all` is
    /// dropped and the package it points to is never loaded.
    #[test]
    fn a_wildcard_pattern_does_not_follow_an_alias_into_another_package() {
        let e = expander(FILES);
        let tc = Label::parse_canonical("//tc:tc").unwrap();
        e.loader.load_package(tc.package_identifier()).unwrap();
        let before = e.loader.bzl_evaluations();
        let found = e.expand_one("//tc:all", "toolchain", false).unwrap();
        let labels: Vec<_> = found.iter().map(|(l, _, _)| l.canonical_form()).collect();
        assert_eq!(labels, ["//tc:tc"]);
        assert_eq!(e.loader.bzl_evaluations(), before, "loaded //other");
    }

    /// An explicitly named alias is kept and followed to the toolchain it stands for.
    #[test]
    fn an_explicit_alias_still_resolves_to_its_toolchain() {
        let mut files = FILES.to_vec();
        files[1].1 = "toolchain_type(name = \"type\")\n\
             alias(name = \"alias\", actual = \"//other:target\")\n";
        files[2].1 = "load(\":m.bzl\", \"x\")\n\
             toolchain(name = \"target\", toolchain_type = \"//tc:type\", toolchain = \":impl\")\n";
        let e = expander(&files);
        let found = e.expand_one("//tc:alias", "toolchain", false).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.canonical_form(), "//other:target");
    }
}

#[cfg(test)]
mod reuse_tests {
    use super::*;

    #[test]
    fn execution_properties_merge_platform_and_group_overrides() {
        let platform = BTreeMap::from([
            ("shared".into(), "platform".into()),
            ("remove".into(), "platform".into()),
            ("worker.shared".into(), "platform-group".into()),
            ("worker.only".into(), "group-only".into()),
        ]);
        let target = BTreeMap::from([
            ("shared".into(), "target".into()),
            ("remove".into(), String::new()),
            ("worker.shared".into(), "target-group".into()),
        ]);
        assert_eq!(
            merge_execution_properties(&platform, &target, None),
            BTreeMap::from([("shared".into(), "target".into())])
        );
        assert_eq!(
            merge_execution_properties(&platform, &target, Some("worker")),
            BTreeMap::from([
                ("shared".into(), "target-group".into()),
                ("only".into(), "group-only".into()),
            ])
        );
    }

    #[derive(Debug)]
    struct CustomExpander;

    impl PatternExpander for CustomExpander {
        fn expand(&self, _patterns: &[String], _rule_class: &str) -> Result<Vec<Label>, String> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn analysis_config_matches_for_reuse_checks_all_fields() {
        let base = AnalysisConfig::new();
        assert!(base.matches_for_reuse(&AnalysisConfig::new()));

        let mut c = base.clone();
        c.registered_toolchains
            .push(Label::parse_canonical("//:tc").unwrap());
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.extra_execution_platforms
            .push(Label::parse_canonical("//:ep").unwrap());
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.toolchain_patterns.push("//:tc".to_string());
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.extra_toolchain_pattern_count = 1;
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.execution_platform_patterns.push("//:ep".to_string());
        assert!(!base.matches_for_reuse(&c));

        let custom: Arc<dyn PatternExpander> = Arc::new(CustomExpander);
        let mut c = base.clone();
        c.expander = Some(Arc::clone(&custom));
        assert!(!base.matches_for_reuse(&c));
        assert!(!c.matches_for_reuse(&base));
        let mut c_same = base.clone();
        c_same.expander = Some(Arc::clone(&custom));
        assert!(c.matches_for_reuse(&c_same));

        // Two distinct default `LoaderExpander` instances (as created by `TargetResolver::new`
        // and `TargetResolver::update_for_command`) are compatible with each other and with `None`,
        // but never with a custom `PatternExpander`.
        let fs = Arc::new(zel_vfs::InMemoryFileSystem::default());
        let loader = zel_packages::PackageLoader::new(zel_packages::LoaderConfig::new(
            fs,
            Arc::new(zel_packages::SimpleRepoResolver::new(
                zel_vfs::PathFragment::create("/ws"),
            )),
        ));
        let mut def_a = base.clone();
        def_a.expander = Some(Arc::new(LoaderExpander {
            loader: loader.clone(),
        }));
        let mut def_b = base.clone();
        def_b.expander = Some(Arc::new(LoaderExpander { loader }));
        assert!(def_a.matches_for_reuse(&def_b));
        assert!(def_a.matches_for_reuse(&base));
        assert!(base.matches_for_reuse(&def_a));
        assert!(!def_a.matches_for_reuse(&c));
        assert!(!c.matches_for_reuse(&def_a));

        let mut c = base.clone();
        c.allow_unresolved_symlinks = false;
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.no_compact_repo_mapping = true;
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.check_visibility = false;
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.host_platform = Some(Label::parse_canonical("//:host").unwrap());
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.platforms_repo = "other_platforms".to_string();
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.shell_executable = Some("/bin/zsh".to_string());
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.sibling_repository_layout = true;
        assert!(!base.matches_for_reuse(&c));

        let mut c = base.clone();
        c.lazy_macro_expansion_packages.push("*".to_string());
        assert!(!base.matches_for_reuse(&c));
    }
}

/// With `ZEL_ANALYSIS_TIMING` set, names packages whose load took over a second, so a long
/// stall in the `package_load` span can be traced to the package behind it. The time is the
/// whole call, so a load that waited on the evaluator while another package was being
/// evaluated is reported too; the package that held the evaluator is the one with the longest
/// time.
fn report_slow_package_load(id: &PackageIdentifier, started: std::time::Instant) {
    let elapsed = started.elapsed();
    if elapsed >= std::time::Duration::from_secs(1) && zel_util::phase_timing::enabled() {
        let end = zel_util::phase_timing::epoch_secs();
        eprintln!(
            "zel: slow package load: {id} took {:.1}s ({:.3} to {end:.3})",
            elapsed.as_secs_f64(),
            end - elapsed.as_secs_f64()
        );
    }
}
