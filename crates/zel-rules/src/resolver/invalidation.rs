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

use std::collections::{HashMap, HashSet};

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
];

/// What [`TargetResolver::invalidate_packages`] forgot.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PackageInvalidation {
    /// `(label, configuration checksum)`, the `dump --rules` key parts, of every forgotten configured target.
    pub dirtied_targets: Vec<(String, String)>,
}

impl TargetResolver {
    /// Forgets `pkgs` and every configured target depending on one of their targets. Returns
    /// `None` (leaving the resolver untouched) when that cannot be done soundly, in which case
    /// the caller must drop the whole resolver.
    pub fn invalidate_packages(
        &self,
        pkgs: &HashSet<PackageIdentifier>,
    ) -> Option<PackageInvalidation> {
        if self.has_cli_aspects() {
            return None;
        }
        // 1. Refuse when a changed package defines something consumed without an edge.
        {
            let packages = self.packages.lock().unwrap();
            for id in pkgs {
                if let Some(pkg) = packages.get(id) {
                    let implicit = pkg.targets.values().any(|t| {
                        matches!(t, Target::Rule(r)
                            if IMPLICIT_CONSUMED_RULE_CLASSES.contains(&r.rule_class.as_str()))
                    });
                    if implicit {
                        return None;
                    }
                }
            }
        }
        // 2. Seeds: every recorded node in a changed package.
        let prefixes: Vec<String> = pkgs
            .iter()
            .flat_map(|id| {
                let c = id.canonical_form();
                [format!("{c}:"), format!("@@{c}:")]
            })
            .collect();
        let in_changed_package = |label: &str| prefixes.iter().any(|p| label.starts_with(p));
        let mut nodes: HashSet<(String, String)> = HashSet::new();
        let mut seeds: Vec<(String, String)> = Vec::new();
        {
            let cache = self.cache.lock().unwrap();
            for (k, ct) in cache.iter() {
                let actual = key(&ct.label, &ct.configuration);
                for n in [k, &actual] {
                    if (pkgs.contains(ct.label.package_identifier()) || in_changed_package(&n.0))
                        && nodes.insert(n.clone())
                    {
                        seeds.push(n.clone());
                    }
                }
            }
        }
        // 3. Reverse closure over the recorded dependency edges.
        let mut reverse: HashMap<(String, String), Vec<(String, String)>> = HashMap::new();
        {
            let deps = self.all_deps.lock().unwrap();
            for (consumer, children) in deps.iter() {
                if in_changed_package(&consumer.0) && nodes.insert(consumer.clone()) {
                    seeds.push(consumer.clone());
                }
                for c in children {
                    if in_changed_package(&c.0) && nodes.insert(c.clone()) {
                        seeds.push(c.clone());
                    }
                    reverse.entry(c.clone()).or_default().push(consumer.clone());
                }
            }
        }
        while let Some(n) = seeds.pop() {
            if let Some(consumers) = reverse.get(&n) {
                for c in consumers {
                    if nodes.insert(c.clone()) {
                        seeds.push(c.clone());
                    }
                }
            }
        }
        // 4. Forget them everywhere, one lock at a time.
        let mut dirtied: Vec<(String, String)> = Vec::new();
        {
            let mut cache = self.cache.lock().unwrap();
            cache.retain(|k, ct| {
                let actual = key(&ct.label, &ct.configuration);
                let dirty = nodes.contains(k) || nodes.contains(&actual);
                if dirty {
                    dirtied.push((ct.label.to_string(), ct.configuration.checksum()));
                }
                !dirty
            });
        }
        self.order
            .lock()
            .unwrap()
            .retain(|ct| !nodes.contains(&key(&ct.label, &ct.configuration)));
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
        // Aspect applications and per-package memos are cheap to recompute.
        self.aspects.lock().unwrap().clear();
        self.package_pieces.lock().unwrap().clear();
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
        })
    }
}
