//! Per-package invalidation of a reused [`TargetResolver`] (#825).
//!
//! Bazel's Skyframe re-analyzes only the configured targets whose inputs changed. Zel keeps one
//! resolver and, until now, dropped all of it on any detected change. [`TargetResolver::
//! invalidate_packages`] handles the common case of edited `BUILD` files: it forgets the changed
//! packages and every configured target that (transitively) depends on a target in them, found
//! through the dependency edges recorded in `all_deps`.
//!
//! Must only run between commands, while no analysis is using the resolver. Locks are taken one
//! at a time, never while calling analysis or loader code.

use super::NodeKey;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use zel_cmdline::PackageIdentifier;

use super::{key, Target, TargetResolver};

/// Rule classes whose definitions are consulted without a recorded dependency edge (visibility
/// groups, `select()` conditions, toolchain/platform resolution). A changed package defining one
/// of them is never invalidated precisely.
const IMPLICIT_CONSUMED_RULE_CLASSES: &[&str] = &[
    "package_group",
    "config_setting",
    "platform",
    "toolchain",
    "toolchain_type",
    "empty_toolchain",
    "constraint_setting",
    "constraint_value",
    // Environment compatibility is loaded directly from packages.
    "environment_group",
    "environment",
    // Aliases may be followed by toolchain/platform registration without an edge.
    "alias",
];

/// Rule classes that are plain data: their analysis reads only their own attributes, never a
/// `.bzl` function. When an edited `.bzl` reloads a package and the evaluated contents compare
/// equal, targets of these classes are as they were (a changed macro would have changed the
/// attributes), so what depends on them need not be re-analyzed. Bazel gets the same effect from
/// Skyframe's change pruning of the configured target value.
const DATA_ONLY_RULE_CLASSES: &[&str] = &[
    "platform",
    "constraint_setting",
    "constraint_value",
    "toolchain_type",
    "config_setting",
    "filegroup",
    "alias",
    "package_group",
];

/// What [`TargetResolver::invalidate_packages`] forgot.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PackageInvalidation {
    /// `(label, configuration checksum)`, the `dump --rules` key parts, of every forgotten configured target.
    pub dirtied_targets: Vec<(String, String)>,
    /// Candidate packages whose reloaded contents were identical to the cached ones.
    pub unchanged_packages: usize,
}

impl TargetResolver {
    /// Whether a registered toolchain or execution platform (label or target pattern) of the
    /// main repository could name something in `id`.
    fn registration_may_cover(&self, id: &PackageIdentifier) -> bool {
        let pkg = id.package_fragment().path_string();
        let covers = |raw: &str| -> bool {
            let raw = raw
                .strip_prefix("@@")
                .or_else(|| raw.strip_prefix('@'))
                .unwrap_or(raw);
            let Some(body) = raw.strip_prefix("//") else {
                // `@repo//...` or a relative pattern: an external repository (or malformed);
                // only the main repository can contain the changed package.
                return !raw.starts_with('/') && !raw.contains("//");
            };
            if let Some(i) = body.find("...") {
                let prefix = body[..i].trim_end_matches('/');
                prefix.is_empty() || pkg == prefix || pkg.starts_with(&format!("{prefix}/"))
            } else {
                let target_pkg = body.split(':').next().unwrap_or(body);
                pkg == target_pkg
            }
        };
        let c = &self.config;
        c.registered_toolchains
            .iter()
            .any(|l| covers(&l.to_string()))
            || c.extra_execution_platforms
                .iter()
                .any(|l| covers(&l.to_string()))
            || c.toolchain_patterns.iter().any(|p| covers(p))
            || c.execution_platform_patterns.iter().any(|p| covers(p))
    }

    /// Whether any configured target of package `id` is cached.
    fn has_cached_nodes_in(&self, id: &PackageIdentifier) -> bool {
        self.cache
            .lock()
            .unwrap()
            .values()
            .any(|ct| ct.label.package_identifier() == id)
    }

    /// Forgets `pkgs` and every configured target depending on one of their targets. Returns
    /// `None` (leaving the resolver untouched) when that cannot be done soundly, in which case
    /// the caller must drop the whole resolver.
    pub fn invalidate_packages(
        &self,
        candidates: &HashSet<PackageIdentifier>,
    ) -> Option<PackageInvalidation> {
        self.invalidate_packages_forced(candidates, &HashSet::new(), false)
    }

    /// [`invalidate_packages`](Self::invalidate_packages) where the packages in `forced` (an
    /// edited `.bzl` file was loaded while evaluating them) are forgotten even when their
    /// evaluated contents compare equal: a rule implementation or helper function is not part of
    /// the comparison. `bzl_edited` says a `.bzl` file changed (whether or not a package loaded
    /// it), so cached modules are validated again before the candidates are reloaded.
    pub fn invalidate_packages_forced(
        &self,
        candidates: &HashSet<PackageIdentifier>,
        forced: &HashSet<PackageIdentifier>,
        bzl_edited: bool,
    ) -> Option<PackageInvalidation> {
        if self.has_cli_aspects() {
            return None;
        }
        self.quiesce_workers();
        let target_consumed_implicitly = |t: &Target| match t {
            Target::Rule(r) => IMPLICIT_CONSUMED_RULE_CLASSES.contains(&r.rule_class.as_str()),
            Target::PackageGroup { .. } | Target::EnvironmentGroup { .. } => true,
            Target::InputFile { .. } | Target::OutputFile { .. } => false,
        };
        let consumed_implicitly =
            |pkg: &zel_packages::Package| pkg.targets.values().any(target_consumed_implicitly);
        // A package that defines something consumed implicitly may still be invalidated when
        // every implicitly consumed target in it is identical before and after (an edited `.bzl`
        // reloads the rule definitions of unrelated targets in the same package) and nothing but
        // targets changed.
        let implicit_targets_unchanged =
            |old: &zel_packages::Package, new: &zel_packages::Package| {
                let mut rest = new.clone();
                rest.targets.clone_from(&old.targets);
                rest.events.clone_from(&old.events);
                if *old != rest {
                    return false;
                }
                old.targets
                    .iter()
                    .filter(|(_, t)| target_consumed_implicitly(t))
                    .all(|(k, t)| new.targets.get(k) == Some(t))
                    && new
                        .targets
                        .iter()
                        .filter(|(_, t)| target_consumed_implicitly(t))
                        .all(|(k, t)| old.targets.get(k) == Some(t))
            };
        // 1. Reload every candidate and keep only the packages whose evaluated contents really
        //    differ (Skyframe's change pruning, at package granularity: a changed directory
        //    listing or a comment-only edit leaves the package value, and so everything
        //    analyzed from it, as it was). Refuse when a changed package defines (before or
        //    after the edit) something consumed without a recorded edge. The caller also passes
        //    every directory enclosing a changed listing, which may not be packages at all: a
        //    load failure is only tolerated for packages this resolver never analyzed.
        let mut pkgs: HashSet<PackageIdentifier> = HashSet::new();
        let mut unaffected_by_forced: HashMap<PackageIdentifier, HashSet<String>> = HashMap::new();
        let mut unchanged = 0usize;
        if bzl_edited || !forced.is_empty() {
            // Modules validated earlier in the previous command are trusted until the next epoch;
            // the edited file must be looked at again.
            self.loader.begin_validation_epoch();
        }
        for id in candidates {
            let old = self.packages.lock().unwrap().get(id).cloned();
            let new = self.loader.load_package(id);
            // Load-order dependent messages (`print()` output is recorded only for the first
            // importer of a `.bzl`) are not part of the analyzed contents.
            let same = |old: &Arc<zel_packages::Package>, new: &zel_packages::Package| {
                let mut new = new.clone();
                new.events.clone_from(&old.events);
                **old == new
            };
            if let (Some(old), Ok(new)) = (&old, &new) {
                if forced.contains(id) && same(old, new) {
                    // Only forced because an edited `.bzl` was loaded: what a data-only rule
                    // evaluates to cannot have changed.
                    let data_only: HashSet<String> = new
                        .targets
                        .iter()
                        .filter_map(|(name, t)| match t {
                            zel_packages::Target::Rule(r)
                                if DATA_ONLY_RULE_CLASSES.contains(&r.rule_class.as_str())
                                    && r.attr_or_default("aspects").is_none()
                                    && r.attr_or_default("cfg").is_none()
                                    // Matching a Starlark flag converts its value by the type
                                    // its (edited) rule declares.
                                    && match r.attr_or_default("flag_values") {
                                        None => true,
                                        Some(zel_packages::attr::AttrValue::LabelKeyedStrDict(
                                            d,
                                        )) => d.is_empty(),
                                        Some(zel_packages::attr::AttrValue::StrDict(d)) => {
                                            d.is_empty()
                                        }
                                        Some(_) => false,
                                    } =>
                            {
                                Some(name.clone())
                            }
                            _ => None,
                        })
                        .collect();
                    let unaffected: HashSet<String> = new
                        .targets
                        .iter()
                        .filter_map(|(name, t)| match t {
                            zel_packages::Target::InputFile { .. } => Some(name.clone()),
                            zel_packages::Target::OutputFile {
                                generating_rule, ..
                            } if data_only.contains(generating_rule.name()) => Some(name.clone()),
                            _ => None,
                        })
                        .chain(data_only.iter().cloned())
                        .collect();
                    unaffected_by_forced.insert(id.clone(), unaffected);
                }
            }
            match (&old, &new) {
                (Some(old), Ok(new)) if !forced.contains(id) && same(old, new) => {
                    unchanged += 1;
                    continue;
                }
                (Some(old), Ok(new))
                    if (consumed_implicitly(old) || consumed_implicitly(new))
                        && !implicit_targets_unchanged(old, new) =>
                {
                    return None
                }
                (Some(old), Err(_)) if consumed_implicitly(old) => return None,
                (Some(_), Err(_)) => return None,
                (None, Ok(new)) if consumed_implicitly(new) => return None,
                _ => {}
            }
            if old.is_none() {
                // The old contents of a package this resolver never analyzed are unknown; it may
                // have been read only while expanding registered toolchain/platform patterns.
                if self.registration_may_cover(id) {
                    return None;
                }
                // A directory that is not a package (and was never analyzed) has nothing cached.
                if new.is_err() && !self.has_cached_nodes_in(id) {
                    continue;
                }
            }
            pkgs.insert(id.clone());
        }
        if pkgs.is_empty() {
            return Some(PackageInvalidation {
                dirtied_targets: Vec::new(),
                unchanged_packages: unchanged,
            });
        }
        // 2. Seeds: every recorded node in a changed package.
        let in_changed_package = |n: &NodeKey| {
            let l = n.label();
            let id = l.package_identifier();
            pkgs.contains(id)
                && !unaffected_by_forced
                    .get(id)
                    .is_some_and(|names| names.contains(l.name()))
        };
        let mut nodes: HashSet<NodeKey> = HashSet::new();
        let mut seeds: Vec<NodeKey> = Vec::new();
        // The node key of each cached target's own configuration, computed once: deriving it
        // hashes the whole configuration.
        let mut actual_keys: HashMap<usize, NodeKey> = HashMap::new();
        {
            let cache = self.cache.lock().unwrap();
            for (k, ct) in cache.iter() {
                let actual = *actual_keys
                    .entry(Arc::as_ptr(ct) as usize)
                    .or_insert_with(|| key(&ct.label, &ct.configuration));
                for n in [k, &actual] {
                    if in_changed_package(n) && nodes.insert(*n) {
                        seeds.push(*n);
                    }
                }
            }
        }
        // 3. Reverse closure over the recorded dependency edges.
        let mut reverse: HashMap<NodeKey, Vec<NodeKey>> = HashMap::new();
        {
            let deps = self.all_deps.lock().unwrap();
            for (consumer, children) in deps.iter() {
                if in_changed_package(consumer) && nodes.insert(*consumer) {
                    seeds.push(*consumer);
                }
                for c in children {
                    if in_changed_package(c) && nodes.insert(*c) {
                        seeds.push(*c);
                    }
                    reverse.entry(*c).or_default().push(*consumer);
                }
            }
        }
        while let Some(n) = seeds.pop() {
            if let Some(consumers) = reverse.get(&n) {
                for c in consumers {
                    if nodes.insert(*c) {
                        seeds.push(*c);
                    }
                }
            }
        }
        // 4. Forget them everywhere, one lock at a time.
        let mut dirtied: Vec<(String, String)> = Vec::new();
        let mut forgotten_ptrs: HashSet<usize> = HashSet::new();
        {
            let mut cache = self.cache.lock().unwrap();
            cache.retain(|k, ct| {
                let actual = actual_keys
                    .get(&(Arc::as_ptr(ct) as usize))
                    .copied()
                    .unwrap_or_else(|| key(&ct.label, &ct.configuration));
                let dirty = nodes.contains(k) || nodes.contains(&actual);
                if dirty {
                    dirtied.push((ct.label.to_string(), ct.configuration.checksum()));
                    forgotten_ptrs.insert(Arc::as_ptr(ct) as usize);
                }
                !dirty
            });
        }
        self.prune_parked_outputs();
        self.order.lock().unwrap().retain(|ct| {
            let gone = nodes.contains(
                &actual_keys
                    .get(&(Arc::as_ptr(ct) as usize))
                    .copied()
                    .unwrap_or_else(|| key(&ct.label, &ct.configuration)),
            );
            if gone {
                forgotten_ptrs.insert(Arc::as_ptr(ct) as usize);
            }
            !gone
        });
        self.edges.lock().unwrap().retain(|k, _| !nodes.contains(k));
        self.constraint_edges
            .lock()
            .unwrap()
            .retain(|k, _| !nodes.contains(k));
        self.prerequisite_edges
            .lock()
            .unwrap()
            .retain(|k, _| !nodes.contains(k));
        self.all_deps
            .lock()
            .unwrap()
            .retain(|k, _| !nodes.contains(k));
        self.pkg_sets
            .lock()
            .unwrap()
            .retain(|k, _| !nodes.contains(k));
        self.edge_warnings
            .lock()
            .unwrap()
            .retain(|k, _| !nodes.contains(k));
        // Aspect applications of forgotten targets; those of kept targets are not re-applied on a
        // cache hit, so they must stay.
        self.aspects
            .lock()
            .unwrap()
            .retain(|_, ct| !nodes.contains(&key(&ct.label, &ct.configuration)));
        // Targets, edges and aspects changed: drop the memoized reachable set and graph memos.
        self.bump_reach_epoch();
        // What the per-target memo knows about a target that stays does not change: everything
        // that depends on a changed target was forgotten with it.
        self.ct_memo_forget(&forgotten_ptrs);
        // Toolchain pattern / platform / toolchain-type expansion memos.
        self.config.clear_caches();
        self.package_pieces.lock().unwrap().clear();
        // The scope of a build setting may have changed with its package.
        self.scoped_memo.lock().unwrap().clear();
        self.project_directories
            .lock()
            .unwrap()
            .retain(|l, _| !pkgs.contains(l.package_identifier()));
        self.packages
            .lock()
            .unwrap()
            .retain(|id, _| !pkgs.contains(id));
        Some(PackageInvalidation {
            dirtied_targets: dirtied,
            unchanged_packages: unchanged,
        })
    }
}
