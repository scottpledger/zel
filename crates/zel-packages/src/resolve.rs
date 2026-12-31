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

//! Target pattern resolution (`TargetPatternPhaseFunction`, `TargetPatternFunction`,
//! `RecursivePackageProvider`) and `Package.getTarget` error reporting.

use crate::loader::{PackageLoadError, PackageLoader};
use crate::lookup::{EventKind, PackageEvent, PackageLookup};
use crate::{Package, Target};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use zel_cmdline::{
    Label, PackageIdentifier, PatternSign, RepositoryMapping, RepositoryName, SignedTargetPattern,
    TargetPattern,
};
use zel_vfs::{DirentType, PathFragment};

/// Edit-distance based target-name suggestions (`TargetSuggester`).
fn suggest_targets(input: &str, words: &[String]) -> String {
    let lower = input.to_lowercase();
    let max = std::cmp::min(5, input.chars().count().div_ceil(2));
    if max == 0 {
        return String::new();
    }
    let mut by_dist: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for w in words {
        if let Some(d) = zel_util::spellcheck::edit_distance(&lower, &w.to_lowercase(), max - 1) {
            by_dist.entry(d).or_default().push(w.clone());
        }
    }
    const MAX: usize = 10;
    let picked: Vec<String> = if by_dist.is_empty() {
        Vec::new()
    } else if let Some(z) = by_dist.get(&0) {
        z.iter().take(MAX).cloned().collect()
    } else if let Some(o) = by_dist.get(&1) {
        o.iter().take(MAX).cloned().collect()
    } else {
        let mut out = Vec::new();
        let mut d = 2;
        while d < max && out.len() < MAX {
            if let Some(v) = by_dist.get(&d) {
                out.extend(v.iter().take(MAX - out.len()).cloned());
            }
            d += 1;
        }
        out
    };
    pretty_print_targets(&picked)
}

fn pretty_print_targets(t: &[String]) -> String {
    match t.len() {
        0 => String::new(),
        1 => format!(" (did you mean {}?)", t[0]),
        n => format!(
            " (did you mean {}, or {}?)",
            t[..n - 1].join(", "),
            t[n - 1]
        ),
    }
}

impl Package {
    /// `Package.getTarget`: the target `name`, or Bazel's `no such target` message.
    pub fn get_target(&self, name: &str, fs: &dyn zel_vfs::FileSystem) -> Result<&Target, String> {
        if let Some(t) = self.targets.get(name) {
            return Ok(t);
        }
        let label = Label::create(self.id.clone(), name)
            .map(|l| l.canonical_form())
            .unwrap_or_else(|_| format!("//{}:{name}", self.id.package_fragment()));
        let suggestion = self.alternate_target_suggestion(name, fs);
        Err(format!(
            "no such target '{label}': target '{name}' not declared in package '{}' defined by {}{suggestion}",
            self.id.package_fragment(),
            self.build_file
        ))
    }

    fn repo_relative_build_file(&self) -> String {
        let base = self.build_file.base_name();
        if self.id.package_fragment().is_empty() {
            base.to_string()
        } else {
            format!("{}/{base}", self.id.package_fragment())
        }
    }

    fn alternate_target_suggestion(&self, name: &str, fs: &dyn zel_vfs::FileSystem) -> String {
        let pkg_dir = self
            .build_file
            .parent_directory()
            .unwrap_or_else(PathFragment::empty);
        let normalized = PathFragment::create(name).path_string() == name;
        if !normalized || name == "*" {
            return String::new();
        }
        let path = pkg_dir.get_relative_str(name);
        if let Ok(st) = fs.stat(&path, true) {
            if st.is_directory {
                return format!(
                    "; however, a source directory of this name exists.  (Perhaps add 'exports_files([\"{name}\"])' to {}, or define a filegroup?)",
                    self.repo_relative_build_file()
                );
            }
            return format!(
                "; however, a source file of this name exists.  (Perhaps add 'exports_files([\"{name}\"])' to {}?)",
                self.repo_relative_build_file()
            );
        }
        let mut matching_source_files: Vec<String> = Vec::new();
        for (tn, t) in &self.targets {
            if matches!(t, Target::InputFile { .. }) {
                let base = tn.rsplit('/').next().unwrap_or(tn);
                let stem = base.split('.').next().unwrap_or(base);
                if tn == name || base == name || (name.contains('.') && stem == name) {
                    matching_source_files.push(tn.clone());
                }
            }
        }
        if !matching_source_files.is_empty() {
            let mut consuming: Vec<String> = Vec::new();
            for (rn, t) in &self.targets {
                if let Target::Rule(r) = t {
                    for s in &r.srcs {
                        // `srcs` hold canonical labels (`//pkg:name`) or package-relative names.
                        let own_prefix = format!("//{}:", self.id.package_fragment());
                        let short = s
                            .strip_prefix(&own_prefix)
                            .or_else(|| s.strip_prefix(':'))
                            .unwrap_or(s);
                        if matching_source_files.iter().any(|f| f == short)
                            && !consuming.contains(rn)
                        {
                            consuming.push(rn.clone());
                        }
                    }
                }
            }
            if !consuming.is_empty() {
                consuming.truncate(10);
                return pretty_print_targets(&consuming);
            }
        }
        let mut all: Vec<String> = self
            .targets
            .iter()
            .filter_map(|(k, t)| {
                if matches!(t, Target::InputFile { .. }) {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();
        for (k, t) in &self.targets {
            if !matches!(t, Target::InputFile { .. }) {
                all.push(k.clone());
            }
        }
        suggest_targets(name, &all)
    }
}

/// An error resolving one pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternError {
    pub pattern: String,
    pub message: String,
    /// Set when the pattern failed only because its package loaded with errors (the package may
    /// still be partially usable; Bazel reports `package contains errors: <pkg>: <first error>`).
    pub package_errors: Option<PackageErrors>,
    /// Set when the pattern failed because fetching an external repository or evaluating its
    /// module extension failed; holds the raw diagnostic and classification from the repository
    /// resolver.
    pub repo_fetch_error: Option<crate::lookup::RepoFetchError>,
}

struct ExpandError {
    message: String,
    repo_fetch_error: Option<crate::lookup::RepoFetchError>,
}

impl ExpandError {
    fn msg(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            repo_fetch_error: None,
        }
    }
}

/// A package that loaded with errors (`Package.containsErrors()`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageErrors {
    pub package: PackageIdentifier,
    /// `include_files` of the failing wildcard (`:*` / `:all-targets`), `false` otherwise.
    pub include_files: bool,
    /// Message of the first error event (`Package.getFailureDetail().getMessage()`).
    pub first_error: String,
}

/// Result of resolving a list of (signed) target patterns.
#[derive(Debug, Default)]
#[must_use]
pub struct ResolveOutcome {
    /// Resolved targets in first-seen order, duplicates removed, negative patterns subtracted.
    pub targets: Vec<Target>,
    /// Targets excluded by `FilteringPolicy` (`ResolvedTargets.getFilteredTargets()`).
    pub filtered_targets: Vec<Target>,
    /// Patterns that failed (all of them are reported even without `--keep_going`; the caller
    /// decides whether to stop).
    pub errors: Vec<PatternError>,
    /// Events (errors/warnings/prints) of every package that was loaded.
    pub events: Vec<PackageEvent>,
}

/// Filtering policy matching `com.google.devtools.build.lib.pkgcache.FilteringPolicy` /
/// `FilteringPolicies`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilteringPolicy {
    NoFilter,
    FilterManual,
    FilterTests,
    RulesOnly,
    RuleTypeExplicit(String),
    And(Box<FilteringPolicy>, Box<FilteringPolicy>),
}

impl FilteringPolicy {
    pub fn should_retain(&self, target: &Target, explicit: bool, pkg: &Package) -> bool {
        match self {
            Self::NoFilter => true,
            Self::FilterManual => explicit || !target.has_tag("manual"),
            Self::FilterTests => {
                let is_test = matches!(target, Target::Rule(r) if r.is_test_rule());
                is_test && (explicit || !target.has_tag("manual"))
            }
            Self::RulesOnly => matches!(target, Target::Rule(_)),
            Self::RuleTypeExplicit(rule_name) => {
                if explicit {
                    return true;
                }
                match target {
                    Target::Rule(r) => r.rule_class == *rule_name,
                    Target::OutputFile {
                        generating_rule, ..
                    } => match pkg.targets.get(generating_rule.name()) {
                        Some(Target::Rule(r)) => r.rule_class == *rule_name,
                        _ => false,
                    },
                    _ => false,
                }
            }
            Self::And(a, b) => {
                a.should_retain(target, explicit, pkg) && b.should_retain(target, explicit, pkg)
            }
        }
    }
}

/// `TargetPatternResolverUtil.getParsingErrorMessage`.
pub fn parsing_error_message(message: &str, original_pattern: Option<&str>) -> String {
    match original_pattern {
        None => message.to_string(),
        Some(p) => format!("while parsing '{p}': {message}"),
    }
}

/// Why a target pattern's directory prefix is rejected (`TargetPatternResolverUtil.getPathFragment`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathPrefixError {
    #[error("up-level references are not permitted: '{0}'")]
    UpLevelReference(String),
    #[error("'{0}' is not a valid package name")]
    InvalidPackageName(String),
}

impl From<PathPrefixError> for String {
    fn from(e: PathPrefixError) -> String {
        e.to_string()
    }
}

/// `TargetPatternResolverUtil.getPathFragment`.
pub fn path_fragment(path_prefix: &str) -> Result<PathFragment, PathPrefixError> {
    let directory = PathFragment::create(path_prefix);
    if directory.contains_uplevel_references() {
        return Err(PathPrefixError::UpLevelReference(
            directory.path_string().to_string(),
        ));
    }
    if !path_prefix.is_empty()
        && zel_cmdline::validator::validate_package_name(path_prefix).is_err()
    {
        return Err(PathPrefixError::InvalidPackageName(path_prefix.to_string()));
    }
    Ok(directory)
}

/// `TargetPatternResolverUtil.resolvePackageTargets`.
pub fn resolve_package_targets(pkg: &Package, policy: &FilteringPolicy) -> Vec<Target> {
    if matches!(policy, FilteringPolicy::NoFilter) {
        return pkg.targets.values().cloned().collect();
    }
    pkg.targets
        .values()
        .filter(|t| policy.should_retain(t, false, pkg))
        .cloned()
        .collect()
}

type PackagePieceKey = (PackageIdentifier, String);
type PackagePieceResult = Result<Arc<Package>, PackageLoadError>;
type PackagePieceCache = HashMap<PackagePieceKey, PackagePieceResult>;

/// Resolves target patterns against a [`PackageLoader`], caching loaded packages for the lifetime
/// of the resolver (one command invocation).
pub struct PatternResolver {
    loader: Arc<PackageLoader>,
    cache: Mutex<HashMap<PackageIdentifier, Result<Arc<Package>, PackageLoadError>>>,
    pieces: Mutex<PackagePieceCache>,
    reported: Mutex<HashSet<PackageIdentifier>>,
    /// Packages added to `cache` since the last `drain_new_events`, so that draining does not
    /// have to sort and scan the whole cache on every call (which is quadratic over a `//...`
    /// pattern).
    unreported: Mutex<BTreeSet<PackageIdentifier>>,
    reported_pieces: Mutex<HashSet<PackagePieceKey>>,
    reported_load_errors: Mutex<Vec<PackageEvent>>,
    /// Client working directory relative to the workspace root.
    pub relative_dir: PathFragment,
    pub main_mapping: RepositoryMapping,
}

impl PatternResolver {
    pub fn new(loader: Arc<PackageLoader>, relative_dir: PathFragment) -> Self {
        let main_mapping = loader
            .config()
            .lookup
            .resolver
            .mapping(&RepositoryName::main());
        Self {
            loader,
            cache: Mutex::new(HashMap::new()),
            pieces: Mutex::new(HashMap::new()),
            reported: Mutex::new(HashSet::new()),
            unreported: Mutex::new(BTreeSet::new()),
            reported_pieces: Mutex::new(HashSet::new()),
            reported_load_errors: Mutex::new(Vec::new()),
            relative_dir,
            main_mapping,
        }
    }

    pub fn loader(&self) -> &Arc<PackageLoader> {
        &self.loader
    }

    /// Loads (once) the package `id`.
    pub fn package(&self, id: &PackageIdentifier) -> Result<Arc<Package>, PackageLoadError> {
        if let Some(r) = self.cache.lock().unwrap().get(id) {
            return r.clone();
        }
        let r = self.loader.load_package(id).map(Arc::new);
        self.cache.lock().unwrap().insert(id.clone(), r.clone());
        self.unreported.lock().unwrap().insert(id.clone());
        r
    }

    /// Loads the packages of `ids` that this resolver has not loaded yet as one batch, so that
    /// independent loads run in parallel. Errors surface from the later [`Self::package`] call.
    pub fn prefetch(&self, ids: &[PackageIdentifier]) {
        let todo: Vec<PackageIdentifier> = {
            let cache = self.cache.lock().unwrap();
            let mut seen = HashSet::new();
            ids.iter()
                .filter(|id| !cache.contains_key(*id) && seen.insert((*id).clone()))
                .cloned()
                .collect()
        };
        self.loader.prefetch_packages(&todo);
    }

    fn package_for_target(
        &self,
        id: &PackageIdentifier,
        target_name: &str,
    ) -> (Result<Arc<Package>, PackageLoadError>, bool) {
        if let Some(result) = self.cache.lock().unwrap().get(id) {
            return (result.clone(), false);
        }
        if !self.loader.lazy_macro_expansion_enabled(id) {
            return (self.package(id), false);
        }
        let key = (id.clone(), target_name.to_string());
        if let Some(result) = self.pieces.lock().unwrap().get(&key) {
            return (result.clone(), true);
        }
        let result = self
            .loader
            .load_package_for_target(id, target_name)
            .map(Arc::new);
        self.pieces.lock().unwrap().insert(key, result.clone());
        (result, true)
    }

    /// Takes the not-yet-reported events of `pkg` (each package's events are reported once).
    fn take_events(&self, pkg: &Package, out: &mut Vec<PackageEvent>) {
        if self.reported.lock().unwrap().insert(pkg.id.clone()) {
            out.extend(pkg.events.iter().cloned());
        }
    }

    fn take_piece_events(&self, pkg: &Package, target_name: &str, out: &mut Vec<PackageEvent>) {
        if self
            .reported_pieces
            .lock()
            .unwrap()
            .insert((pkg.id.clone(), target_name.to_string()))
        {
            out.extend(pkg.events.iter().cloned());
        }
    }

    /// Takes the not-yet-reported events of a failed package load (each package's events are
    /// reported once, and identical leaf error events shared across multiple failing packages —
    /// such as a broken `.bzl` module loaded by several BUILD files — are emitted only once).
    fn take_error_events(
        &self,
        id: &PackageIdentifier,
        err: &PackageLoadError,
        out: &mut Vec<PackageEvent>,
    ) {
        if self.reported.lock().unwrap().insert(id.clone()) {
            let mut seen = self.reported_load_errors.lock().unwrap();
            for ev in &err.events {
                if ev.kind == EventKind::Error {
                    if !seen.contains(ev) {
                        seen.push(ev.clone());
                        out.push(ev.clone());
                    }
                } else {
                    out.push(ev.clone());
                }
            }
        }
    }

    fn take_piece_error_events(
        &self,
        id: &PackageIdentifier,
        target_name: &str,
        err: &PackageLoadError,
        out: &mut Vec<PackageEvent>,
    ) {
        if self
            .reported_pieces
            .lock()
            .unwrap()
            .insert((id.clone(), target_name.to_string()))
        {
            let mut seen = self.reported_load_errors.lock().unwrap();
            for event in &err.events {
                if event.kind == EventKind::Error {
                    if !seen.contains(event) {
                        seen.push(event.clone());
                        out.push(event.clone());
                    }
                } else {
                    out.push(event.clone());
                }
            }
        }
    }

    /// All packages loaded so far.
    pub fn loaded_packages(&self) -> BTreeMap<PackageIdentifier, Arc<Package>> {
        self.cache
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(k, v)| v.as_ref().ok().map(|p| (k.clone(), Arc::clone(p))))
            .collect()
    }

    /// Resolves a label to its target (`Package.getTarget`), loading its package.
    pub fn get_target(&self, label: &Label) -> Result<Target, String> {
        let pkg = self
            .package(label.package_identifier())
            .map_err(|e| e.message)?;
        pkg.get_target(label.name(), self.loader.config().lookup.fs.as_ref())
            .cloned()
    }

    pub fn rules_or_all(pkg: &Package, include_files: bool) -> Vec<Target> {
        Self::rules_or_all_iter(pkg, include_files)
            .cloned()
            .collect()
    }

    /// [`rules_or_all`](Self::rules_or_all) without copying the targets, for callers that only
    /// read them (e.g. `//dir/...` in query only needs their labels).
    pub fn rules_or_all_iter(pkg: &Package, include_files: bool) -> impl Iterator<Item = &Target> {
        pkg.targets
            .values()
            .filter(move |t| include_files || matches!(t, Target::Rule(_)))
    }

    /// Expands one parsed pattern to targets.
    pub fn expand(
        &self,
        pattern: &TargetPattern,
        events: &mut Vec<PackageEvent>,
    ) -> Result<Vec<Target>, String> {
        self.expand_detailed(pattern, events).map_err(|e| e.message)
    }

    fn expand_detailed(
        &self,
        pattern: &TargetPattern,
        events: &mut Vec<PackageEvent>,
    ) -> Result<Vec<Target>, ExpandError> {
        match pattern {
            TargetPattern::SingleTarget(label) => {
                let (package, is_piece) =
                    self.package_for_target(label.package_identifier(), label.name());
                let pkg = package.map_err(|error| {
                    if is_piece {
                        self.take_piece_error_events(
                            label.package_identifier(),
                            label.name(),
                            &error,
                            events,
                        );
                    } else {
                        self.take_error_events(label.package_identifier(), &error, events);
                    }
                    ExpandError {
                        message: error.message,
                        repo_fetch_error: error.repo_fetch_error,
                    }
                })?;
                if is_piece {
                    self.take_piece_events(&pkg, label.name(), events);
                } else {
                    self.take_events(&pkg, events);
                }
                // A target missing from a package that contains errors is a plain
                // `NoSuchTargetException` (`no such target ...: not declared in package ...`).
                let t = pkg
                    .get_target(label.name(), self.loader.config().lookup.fs.as_ref())
                    .map_err(ExpandError::msg)?
                    .clone();
                Ok(vec![t])
            }
            TargetPattern::PathAsTarget { original, path } => {
                let label = self
                    .interpret_path_as_target(original, path)
                    .map_err(ExpandError::msg)?;
                self.expand_detailed(&TargetPattern::SingleTarget(label), events)
            }
            TargetPattern::TargetsInPackage {
                package,
                include_files,
            } => {
                let pkg = self.package(package).map_err(|e| {
                    self.take_error_events(package, &e, events);
                    ExpandError {
                        message: e.message,
                        repo_fetch_error: e.repo_fetch_error,
                    }
                })?;
                self.take_events(&pkg, events);
                if pkg.contains_errors {
                    return Err(ExpandError::msg(format!(
                        "error loading package '{}': Package '{}' contains errors",
                        package.package_fragment(),
                        package.package_fragment()
                    )));
                }
                Ok(Self::rules_or_all(&pkg, *include_files))
            }
            TargetPattern::TargetsBelowDirectory {
                directory,
                include_files,
            } => self
                .expand_below_directory(directory, *include_files, &[], None, false, events)
                .map(|(ts, _)| ts),
        }
    }

    fn expand_below_directory(
        &self,
        directory: &PackageIdentifier,
        include_files: bool,
        excluded_subdirs: &[PathFragment],
        raw_positive_pattern: Option<&str>,
        keep_going: bool,
        events: &mut Vec<PackageEvent>,
    ) -> Result<(Vec<Target>, Vec<ExpandError>), ExpandError> {
        let mut out = Vec::new();
        let mut pkgs = Vec::new();
        self.find_packages_below_excluding_with_pattern(
            directory,
            excluded_subdirs,
            raw_positive_pattern,
            &mut pkgs,
            events,
        )?;
        // Load the packages in parallel (as `PrepareDepsOfTargetsUnderDirectory` does); the loop
        // below consumes them in order, so results and events are reported as before.
        self.prefetch(&pkgs);
        let mut pkg_failures: Vec<ExpandError> = Vec::new();
        let mut pkg_err_events = Vec::new();
        for id in pkgs {
            match self.package(&id) {
                Ok(pkg) => {
                    self.take_events(&pkg, events);
                    if pkg.contains_errors {
                        pkg_err_events.push(PackageEvent::error(
                            None,
                            format!("package contains errors: {}", id.package_fragment()),
                        ));
                        pkg_failures.push(ExpandError::msg(format!(
                            "error loading package '{}': Package '{}' contains errors",
                            id.package_fragment(),
                            id.package_fragment()
                        )));
                        continue;
                    }
                    out.extend(Self::rules_or_all(&pkg, include_files));
                }
                Err(e) => {
                    self.take_error_events(&id, &e, events);
                    pkg_failures.push(ExpandError {
                        message: e.message,
                        repo_fetch_error: e.repo_fetch_error,
                    });
                }
            }
        }
        pkg_err_events.reverse();
        events.extend(pkg_err_events);
        if !keep_going {
            if let Some(first) = pkg_failures.into_iter().next() {
                return Err(first);
            }
            return Ok((out, Vec::new()));
        }
        Ok((out, pkg_failures))
    }

    /// `InterpretPathAsTarget`: finds the package containing `path` and builds the label.
    fn interpret_path_as_target(&self, original: &str, path: &str) -> Result<Label, String> {
        let segs: Vec<String> = if cfg!(windows) {
            let frag = PathFragment::create(path);
            frag.segments()
                .iter()
                .map(std::string::ToString::to_string)
                .collect()
        } else {
            path.split('/')
                .filter(|s| !s.is_empty() && *s != ".")
                .map(std::string::ToString::to_string)
                .collect()
        };
        let lookup = &self.loader.config().lookup;
        let repo = RepositoryName::main();
        for i in (0..=segs.len()).rev() {
            let pkg_frag = PathFragment::create(&segs[..i].join("/"));
            let Ok(id) = PackageIdentifier::create(repo.clone(), pkg_frag) else {
                continue;
            };
            if let PackageLookup::Found { .. } = lookup.lookup(&id) {
                let name = if i == segs.len() {
                    segs.last().cloned().unwrap_or_default()
                } else {
                    segs[i..].join("/")
                };
                if name.is_empty() {
                    break;
                }
                return Label::create(id, &name).map_err(|e| e.to_string());
            }
        }
        Err(format!(
            "couldn't determine target from filename '{original}'"
        ))
    }

    /// Lists packages (directories with BUILD files) at or below `dir`, honoring `.bazelignore`,
    /// `REPO.bazel` ignores and `--deleted_packages`.
    pub fn find_packages_below(
        &self,
        dir: &PackageIdentifier,
        out: &mut Vec<PackageIdentifier>,
    ) -> Result<(), String> {
        let mut ignored_events = Vec::new();
        self.find_packages_below_excluding(dir, &[], out, &mut ignored_events)
    }

    /// Like [`find_packages_below`](Self::find_packages_below), also returning any raw external
    /// repository fetch / module extension diagnostic if the repository lookup failed to fetch.
    pub fn find_packages_below_detailed(
        &self,
        dir: &PackageIdentifier,
        out: &mut Vec<PackageIdentifier>,
    ) -> Result<(), (String, Option<crate::lookup::RepoFetchError>)> {
        let mut ignored_events = Vec::new();
        self.find_packages_below_excluding_with_pattern(dir, &[], None, out, &mut ignored_events)
            .map_err(|e| (e.message, e.repo_fetch_error))
    }

    pub fn find_packages_below_excluding(
        &self,
        dir: &PackageIdentifier,
        excluded_subdirs: &[PathFragment],
        out: &mut Vec<PackageIdentifier>,
        events: &mut Vec<PackageEvent>,
    ) -> Result<(), String> {
        self.find_packages_below_excluding_with_pattern(dir, excluded_subdirs, None, out, events)
            .map_err(|e| e.message)
    }

    fn find_packages_below_excluding_with_pattern(
        &self,
        dir: &PackageIdentifier,
        excluded_subdirs: &[PathFragment],
        raw_positive_pattern: Option<&str>,
        out: &mut Vec<PackageIdentifier>,
        events: &mut Vec<PackageEvent>,
    ) -> Result<(), ExpandError> {
        if excluded_subdirs
            .iter()
            .any(|ex| dir.package_fragment().starts_with(ex))
        {
            return Ok(());
        }
        let lookup = &self.loader.config().lookup;
        let root = match lookup.resolver.resolve_repo_root(dir.repository()) {
            Ok(root) => root,
            Err(crate::lookup::RepoRootError::FetchFailed(err)) => {
                let short = crate::lookup::short_repo_fetch_error(&err.message).to_string();
                return Err(ExpandError {
                    message: short,
                    repo_fetch_error: Some(err),
                });
            }
            Err(crate::lookup::RepoRootError::NotFound) => {
                let repo = dir.repository();
                let main_map = lookup.resolver.mapping(&RepositoryName::main());
                let dym = main_map.did_you_mean(repo.name());
                let repo_display = if repo.is_main() || !repo.is_visible() {
                    repo.canonical_form()
                } else {
                    format!("@@[unknown repo '{}' requested from @@{dym}]", repo.name())
                };
                let not_vis = repo.not_visible_error_message().unwrap_or_else(|| {
                    format!(
                        "No repository visible as '@{}' from main repository{dym}",
                        repo.name()
                    )
                });
                return Err(ExpandError::msg(format!(
                    "no such package '{repo_display}//{}': The repository '{repo_display}' could not be resolved: {not_vis}",
                    dir.package_fragment()
                )));
            }
        };
        if let Err(e) = lookup.check_bazelignore(&root) {
            return Err(ExpandError::msg(format!("Error reading .bazelignore: {e}")));
        }
        if let Some(entry) = lookup
            .ignored_subdirectories(&root)
            .matching_entry(dir.package_fragment())
        {
            if let Some(pat) = raw_positive_pattern {
                events.push(PackageEvent {
                    kind: EventKind::Warning,
                    location: None,
                    message: format!(
                        "Pattern '{pat}' was filtered out by ignored directory '{entry}'"
                    ),
                });
            }
            return Ok(());
        }
        let roots: &[PathFragment] =
            if dir.repository().is_main() && !lookup.package_roots.is_empty() {
                &lookup.package_roots
            } else {
                std::slice::from_ref(&root)
            };
        let mut found = Vec::new();
        for root in roots {
            let start = root.get_relative(dir.package_fragment());
            if lookup
                .fs
                .stat(&start, true)
                .map(|s| s.is_directory)
                .unwrap_or(false)
            {
                self.walk_dirs(
                    dir,
                    root,
                    excluded_subdirs,
                    &mut Vec::new(),
                    &mut found,
                    events,
                );
            }
        }
        found.sort();
        found.dedup();
        if found.is_empty() {
            if !excluded_subdirs.is_empty() {
                let mut unexcluded = Vec::new();
                let mut dummy_events = Vec::new();
                for root in roots {
                    self.walk_dirs(
                        dir,
                        root,
                        &[],
                        &mut Vec::new(),
                        &mut unexcluded,
                        &mut dummy_events,
                    );
                }
                if !unexcluded.is_empty() {
                    return Ok(());
                }
            }
            return Err(ExpandError::msg(format!(
                "no targets found beneath '{}'",
                dir.package_fragment()
            )));
        }
        out.extend(found);
        Ok(())
    }

    fn resolve_real_dir(
        fs: &dyn zel_vfs::FileSystem,
        start: &PathFragment,
    ) -> Option<PathFragment> {
        let mut cur = start.clone();
        for _ in 0..32 {
            let st = fs.stat(&cur, false).ok()?;
            if !st.is_symlink {
                return Some(cur);
            }
            let target = fs.read_symbolic_link(&cur).ok()?;
            cur = if target.is_absolute() {
                target
            } else if let Some(parent) = cur.parent_directory() {
                parent.get_relative(&target)
            } else {
                target
            };
        }
        None
    }

    /// `ProcessPackageDirectory.isConvenienceSymlink`: a symlink whose target is inside the
    /// execroot, or whose name has a convenience suffix (`-bin`, `-genfiles`, `-out`,
    /// `-testlogs`, `-<execroot dir name>`) and whose target is the matching directory below a
    /// `.../execroot` containing `DO_NOT_BUILD_HERE`. Recognized from the symlink itself (not
    /// its name prefix), so `--symlink_prefix` changes and user-made symlinks behave like Bazel.
    fn is_convenience_symlink(
        lookup: &crate::lookup::PackageLookupConfig,
        abs: &PathFragment,
    ) -> bool {
        let Some(execroot) = lookup.execroot.as_ref() else {
            return false;
        };
        if !lookup.fs.stat(abs, false).is_ok_and(|s| s.is_symlink) {
            return false;
        }
        let Ok(target) = lookup.fs.read_symbolic_link(abs) else {
            return false;
        };
        let target_str = target.path_string();
        let Some(execroot_base) = execroot.parent_directory() else {
            return false;
        };
        if starts_with_dir(target_str, execroot_base.path_string()) {
            return true;
        }
        let name = abs.base_name();
        let in_execroot = |depth: usize| -> bool {
            // Drop the last `depth` segments textually so any root prefix (`/`, `//server/`,
            // `C:/`) is kept as written.
            let mut cand = target_str.trim_end_matches('/');
            for _ in 0..depth {
                match cand.rfind('/') {
                    Some(i) => cand = &cand[..i],
                    None => return false,
                }
            }
            if cand.rsplit('/').next() != Some("execroot") {
                return false;
            }
            let marker = format!("{cand}/DO_NOT_BUILD_HERE");
            lookup.fs.stat(&PathFragment::create(&marker), true).is_ok()
        };
        let work = execroot.base_name();
        (name.ends_with("-bin") && in_execroot(4))
            || (name.ends_with("-genfiles") && in_execroot(4))
            || (name.ends_with("-out") && in_execroot(2))
            || (name.ends_with("-testlogs") && in_execroot(4))
            || (name.ends_with(&format!("-{work}")) && in_execroot(1))
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_dirs(
        &self,
        id: &PackageIdentifier,
        root: &PathFragment,
        excluded_subdirs: &[PathFragment],
        ancestors: &mut Vec<PathFragment>,
        out: &mut Vec<PackageIdentifier>,
        events: &mut Vec<PackageEvent>,
    ) {
        if excluded_subdirs
            .iter()
            .any(|ex| id.package_fragment().starts_with(ex))
        {
            return;
        }
        let lookup = &self.loader.config().lookup;
        let abs = root.get_relative(id.package_fragment());
        if id.repository().is_main()
            && !id.package_fragment().is_empty()
            && Self::is_convenience_symlink(lookup, &abs)
        {
            return;
        }
        let Some(real_dir) = Self::resolve_real_dir(lookup.fs.as_ref(), &abs) else {
            return;
        };
        match lookup.lookup(id) {
            PackageLookup::Found { .. } => out.push(id.clone()),
            PackageLookup::Deleted(reason)
                if reason.contains(".bazelignore") || reason.contains("REPO.bazel") =>
            {
                // Ignored directories are not traversed at all.
                return;
            }
            _ => {}
        }
        let Ok(entries) = lookup.fs.readdir(&abs) else {
            return;
        };
        ancestors.push(real_dir);
        let mut names: Vec<_> = entries.into_iter().collect();
        names.sort_by(|a, b| a.name.cmp(&b.name));
        let dont_follow_symlinks = names.iter().any(|e| {
            e.name
                == "DONT_FOLLOW_SYMLINKS_WHEN_TRAVERSING_THIS_DIRECTORY_VIA_A_RECURSIVE_TARGET_PATTERN"
        });
        for e in names {
            // `ProcessPackageDirectory.getSubdirDeps`: `//external` never hosts subpackages.
            if id.package_fragment().is_empty() && id.repository().is_main() && e.name == "external"
            {
                continue;
            }
            if dont_follow_symlinks && e.dirent_type == DirentType::Symlink {
                continue;
            }
            let child_abs = abs.get_relative_str(&e.name);
            let child_rel = id.package_fragment().get_relative_str(&e.name);
            let Ok(cst) = lookup.fs.stat(&child_abs, true) else {
                if e.dirent_type == DirentType::Symlink
                    && Self::resolve_real_dir(lookup.fs.as_ref(), &child_abs).is_none()
                    && lookup.fs.read_symbolic_link(&child_abs).is_ok()
                {
                    events.push(PackageEvent::error(
                        None,
                        format!(
                            "Failed to get information about path, for {}, skipping: Symlink cycle",
                            child_rel.path_string()
                        ),
                    ));
                }
                continue;
            };
            if !cst.is_directory {
                continue;
            }
            if e.dirent_type == DirentType::Symlink {
                match Self::resolve_real_dir(lookup.fs.as_ref(), &child_abs) {
                    Some(real_child) if ancestors.contains(&real_child) => {
                        events.push(PackageEvent::error(
                            None,
                            format!(
                                "Failed to get information about path, for {}, skipping: Symlink cycle",
                                child_rel.path_string()
                            ),
                        ));
                        continue;
                    }
                    None => {
                        events.push(PackageEvent::error(
                            None,
                            format!(
                                "Failed to get information about path, for {}, skipping: Symlink cycle",
                                child_rel.path_string()
                            ),
                        ));
                        continue;
                    }
                    _ => {}
                }
            }
            let Ok(child) = PackageIdentifier::create(id.repository().clone(), child_rel) else {
                continue; // directory name is not a valid package component
            };
            self.walk_dirs(&child, root, excluded_subdirs, ancestors, out, events);
        }
        ancestors.pop();
    }

    /// Resolves patterns in order: positives add, negatives subtract from what was accumulated so
    /// far (`TargetPatternPhaseFunction`).
    pub fn resolve_patterns(&self, patterns: &[String]) -> ResolveOutcome {
        self.resolve_patterns_with_policy(patterns, &FilteringPolicy::NoFilter)
    }

    /// Resolves patterns in order, optionally filtering out targets tagged `manual` from wildcard expansions
    /// (`TargetPattern::TargetsInPackage` and `TargetPattern::TargetsBelowDirectory`).
    pub fn resolve_patterns_filtered(
        &self,
        patterns: &[String],
        filter_manual: bool,
    ) -> ResolveOutcome {
        self.resolve_patterns_with_options(patterns, filter_manual, false)
    }

    pub fn resolve_patterns_with_options(
        &self,
        patterns: &[String],
        filter_manual: bool,
        keep_going: bool,
    ) -> ResolveOutcome {
        let policy = if filter_manual {
            FilteringPolicy::FilterManual
        } else {
            FilteringPolicy::NoFilter
        };
        self.resolve_patterns_with_policy_and_options(patterns, &policy, keep_going)
    }

    /// Resolves patterns in order with an explicit [`FilteringPolicy`]. Negative patterns always
    /// use `FilteringPolicy::NoFilter`, matching `TargetPatternPhaseFunction`.
    pub fn resolve_patterns_with_policy(
        &self,
        patterns: &[String],
        policy: &FilteringPolicy,
    ) -> ResolveOutcome {
        self.resolve_patterns_with_policy_and_options(patterns, policy, false)
    }

    pub fn resolve_patterns_with_policy_and_options(
        &self,
        patterns: &[String],
        policy: &FilteringPolicy,
        keep_going: bool,
    ) -> ResolveOutcome {
        let mut outcome = ResolveOutcome::default();
        let mut parsed_list: Vec<Option<(String, SignedTargetPattern)>> =
            Vec::with_capacity(patterns.len());
        for raw in patterns {
            match SignedTargetPattern::parse_with(
                raw,
                &self.relative_dir,
                &RepositoryName::main(),
                &self.main_mapping,
            ) {
                Ok(s) => parsed_list.push(Some((raw.clone(), s))),
                Err(e) => {
                    outcome.errors.push(PatternError {
                        pattern: raw.clone(),
                        message: e.0,
                        package_errors: None,
                        repo_fetch_error: None,
                    });
                    parsed_list.push(None);
                }
            }
        }
        // Smart negation: fold negative `TargetsBelowDirectory` patterns into preceding positive
        // `TargetsBelowDirectory` patterns unless a later positive pattern overlaps them.
        let mut excluded_for: Vec<Vec<PathFragment>> = vec![Vec::new(); parsed_list.len()];
        let mut folded_negative: Vec<bool> = vec![false; parsed_list.len()];
        for k in 0..parsed_list.len() {
            let Some((
                _,
                SignedTargetPattern {
                    sign: PatternSign::Negative,
                    pattern:
                        TargetPattern::TargetsBelowDirectory {
                            directory: neg_dir, ..
                        },
                },
            )) = &parsed_list[k]
            else {
                continue;
            };
            let has_later_positive = (k + 1..parsed_list.len()).any(|m| {
                matches!(
                    &parsed_list[m],
                    Some((
                        _,
                        SignedTargetPattern {
                            sign: PatternSign::Positive,
                            ..
                        }
                    ))
                )
            });
            if has_later_positive {
                continue;
            }
            let mut covered_earlier = false;
            for j in 0..k {
                if let Some((
                    _,
                    SignedTargetPattern {
                        sign: PatternSign::Positive,
                        pattern:
                            TargetPattern::TargetsBelowDirectory {
                                directory: pos_dir, ..
                            },
                    },
                )) = &parsed_list[j]
                {
                    if pos_dir.repository() == neg_dir.repository() {
                        if neg_dir
                            .package_fragment()
                            .starts_with(pos_dir.package_fragment())
                        {
                            excluded_for[j].push(neg_dir.package_fragment().clone());
                            covered_earlier = true;
                        } else if pos_dir
                            .package_fragment()
                            .starts_with(neg_dir.package_fragment())
                        {
                            excluded_for[j].push(pos_dir.package_fragment().clone());
                            covered_earlier = true;
                        }
                    }
                }
            }
            if covered_earlier {
                folded_negative[k] = true;
            }
        }

        let mut acc: Vec<Target> = Vec::new();
        let mut filtered: Vec<Target> = Vec::new();
        // The labels in `acc` and `filtered`, so that a pattern naming thousands of targets does
        // not compare every new target with every earlier one.
        let mut acc_labels: HashSet<Label> = HashSet::new();
        let mut filtered_labels: HashSet<Label> = HashSet::new();
        for (idx, item) in parsed_list.into_iter().enumerate() {
            let Some((raw, mut signed)) = item else {
                continue;
            };
            if folded_negative[idx] {
                continue;
            }
            let mut ambiguity_warnings = Vec::new();
            let mut replacement: Option<Label> = None;
            // `TargetsInPackage.getWildcardConflict`: `//pkg:all` naming an existing target uses that target.
            if let TargetPattern::TargetsInPackage { package, .. } = &signed.pattern {
                let unsigned = raw.strip_prefix('-').unwrap_or(&raw);
                if unsigned.starts_with("//") || unsigned.starts_with('@') {
                    if let Some((_, suffix)) = unsigned.rsplit_once(':') {
                        if let Ok(pkg) = self.package(package) {
                            if let Some(t) = pkg.targets.get(suffix) {
                                ambiguity_warnings.push(PackageEvent {
                                    kind: EventKind::Warning,
                                    location: None,
                                    message: format!(
                                        "The target pattern '{unsigned}' is ambiguous: ':{suffix}' is both a wildcard, and the name of an existing {}; using the latter interpretation",
                                        t.target_kind()
                                    ),
                                });
                                replacement = Label::create(package.clone(), suffix).ok();
                            }
                        }
                    }
                }
            }
            if let Some(l) = replacement {
                signed.pattern = TargetPattern::SingleTarget(l);
            }
            outcome.events.extend(ambiguity_warnings);
            let explicit = !matches!(
                signed.pattern,
                TargetPattern::TargetsInPackage { .. }
                    | TargetPattern::TargetsBelowDirectory { .. }
            );
            let mut events = Vec::new();
            let res = match &signed.pattern {
                TargetPattern::TargetsBelowDirectory {
                    directory,
                    include_files,
                } => {
                    let raw_pos = (signed.sign == PatternSign::Positive).then_some(raw.as_str());
                    match self.expand_below_directory(
                        directory,
                        *include_files,
                        &excluded_for[idx],
                        raw_pos,
                        keep_going,
                        &mut events,
                    ) {
                        Ok((ts, pkg_errs)) => {
                            for err in pkg_errs {
                                outcome.errors.push(PatternError {
                                    pattern: raw.clone(),
                                    message: err.message,
                                    package_errors: None,
                                    repo_fetch_error: err.repo_fetch_error,
                                });
                            }
                            Ok(ts)
                        }
                        Err(e) => Err(e),
                    }
                }
                _ => self.expand_detailed(&signed.pattern, &mut events),
            };
            outcome.events.extend(events);
            match (signed.sign, res) {
                (_, Err(err)) => {
                    let package_errors = self.package_errors_for(&signed.pattern, &err.message);
                    outcome.errors.push(PatternError {
                        pattern: raw,
                        message: err.message,
                        package_errors,
                        repo_fetch_error: err.repo_fetch_error,
                    })
                }
                (PatternSign::Positive, Ok(ts)) => {
                    for t in ts {
                        if !explicit && !matches!(policy, FilteringPolicy::NoFilter) {
                            if let Ok(pkg) = self.package(t.label().package_identifier()) {
                                if !policy.should_retain(&t, explicit, &pkg) {
                                    if !acc_labels.contains(t.label())
                                        && filtered_labels.insert(t.label().clone())
                                    {
                                        filtered.push(t);
                                    }
                                    continue;
                                }
                            }
                        }
                        if filtered_labels.remove(t.label()) {
                            filtered.retain(|x| x.label() != t.label());
                        }
                        if acc_labels.insert(t.label().clone()) {
                            acc.push(t);
                        }
                    }
                }
                (PatternSign::Negative, Ok(ts)) => {
                    let remove: HashSet<Label> = ts.iter().map(|t| t.label().clone()).collect();
                    acc.retain(|t| !remove.contains(t.label()));
                    filtered.retain(|t| !remove.contains(t.label()));
                    acc_labels.retain(|l| !remove.contains(l));
                    filtered_labels.retain(|l| !remove.contains(l));
                }
            }
        }
        outcome.targets = acc;
        outcome.filtered_targets = filtered;
        outcome
    }

    /// If `message` is the "package contains errors" failure of a pattern naming one package,
    /// returns the details Bazel's `package contains errors: ...` event needs.
    fn package_errors_for(&self, pattern: &TargetPattern, message: &str) -> Option<PackageErrors> {
        let (id, include_files) = match pattern {
            TargetPattern::TargetsInPackage {
                package,
                include_files,
            } => ((*package).clone(), *include_files),
            _ => return None,
        };
        let frag = id.package_fragment();
        if message != format!("error loading package '{frag}': Package '{frag}' contains errors") {
            return None;
        }
        let pkg = self.package(&id).ok()?;
        let first_error = pkg
            .events
            .iter()
            .find(|e| e.kind == EventKind::Error)
            .map(|e| e.message.clone())
            .unwrap_or_default();
        Some(PackageErrors {
            package: id,
            include_files,
            first_error,
        })
    }

    /// Renders error events (`ERROR: ...` lines) for display.
    pub fn render_error_events(events: &[PackageEvent]) -> Vec<String> {
        events
            .iter()
            .filter(|e| e.kind == EventKind::Error)
            .map(super::lookup::PackageEvent::render)
            .collect()
    }
}

impl PatternResolver {
    /// Events of loaded packages (including failed package loads) that have not been reported
    /// yet (each package once, ordered by package identifier).
    pub fn drain_new_events(&self) -> Vec<PackageEvent> {
        let ids = std::mem::take(&mut *self.unreported.lock().unwrap());
        let cache = self.cache.lock().unwrap();
        let mut out = Vec::new();
        for id in &ids {
            match cache.get(id) {
                Some(Ok(p)) => {
                    if self.reported.lock().unwrap().insert(id.clone()) {
                        out.extend(p.events.iter().cloned());
                    }
                }
                Some(Err(e)) => {
                    self.take_error_events(id, e, &mut out);
                }
                None => {}
            }
        }
        out
    }

    /// Loads the transitive closure of packages referenced by the dependency labels of the rules
    /// in `roots`. Returns `(referencing rule label, error message)` for every dependency that
    /// cannot be resolved (missing package or target).
    pub fn load_transitive_closure(
        &self,
        roots: &[Target],
    ) -> (Vec<Target>, Vec<(Label, Label, String)>) {
        self.load_closure(roots, true)
    }

    /// [`Self::load_transitive_closure`] without the dependencies that only a `select()` branch
    /// names: a build analyzes (and so loads, and fetches the repositories of) only the branch
    /// its configuration picks, as Bazel does, instead of every platform's.
    pub fn load_closure_outside_select_branches(
        &self,
        roots: &[Target],
    ) -> (Vec<Target>, Vec<(Label, Label, String)>) {
        self.load_closure(roots, false)
    }

    fn load_closure(
        &self,
        roots: &[Target],
        select_branches: bool,
    ) -> (Vec<Target>, Vec<(Label, Label, String)>) {
        self.prefetch_closure(roots, select_branches);
        let mut order: Vec<Target> = Vec::new();
        let mut visited: HashSet<Label> = HashSet::new();
        let mut errors: Vec<(Label, Label, String)> = Vec::new();
        for r in roots {
            self.visit(r, select_branches, &mut visited, &mut order, &mut errors);
        }
        (order, errors)
    }

    /// Loads the packages of the closure of `roots` one dependency level at a time, each level as
    /// one batch, so that independent package loads (and the repository fetches they trigger) run
    /// in parallel. The depth-first walk in [`Self::visit`] then finds every package cached, so
    /// its order, errors and events are unchanged. Only packages the walk would load anyway are
    /// requested: the levels follow the same dependency edges, never whole packages.
    fn prefetch_closure(&self, roots: &[Target], select_branches: bool) {
        let mut seen: HashSet<Label> = roots.iter().map(|r| r.label().clone()).collect();
        let mut frontier: Vec<Label> = Vec::new();
        for r in roots {
            Self::closure_edges(r, select_branches, &mut seen, &mut frontier);
        }
        while !frontier.is_empty() {
            // After an interruption nothing more is loaded here, so no interrupted load is
            // remembered for a package that the walk would have loaded normally.
            if zel_util::cancel::global_cancel_requested() {
                return;
            }
            let ids: Vec<PackageIdentifier> = frontier
                .iter()
                .map(|l| l.package_identifier().clone())
                .collect();
            self.prefetch(&ids);
            if zel_util::cancel::global_cancel_requested() {
                return;
            }
            let mut next: Vec<Label> = Vec::new();
            for label in &frontier {
                // Errors are reported by the walk that follows, in its order.
                if let Ok(t) = self.get_target(label) {
                    Self::closure_edges(&t, select_branches, &mut seen, &mut next);
                }
            }
            frontier = next;
        }
    }

    /// Appends the labels `t` leads the walk to that have not been seen yet.
    fn closure_edges(
        t: &Target,
        select_branches: bool,
        seen: &mut HashSet<Label>,
        out: &mut Vec<Label>,
    ) {
        match t {
            Target::Rule(r) => {
                for dep in Self::closure_labels(r, select_branches) {
                    if seen.insert(dep.clone()) {
                        out.push(dep);
                    }
                }
            }
            Target::OutputFile {
                generating_rule, ..
            } if seen.insert(generating_rule.clone()) => out.push(generating_rule.clone()),
            _ => {}
        }
    }

    fn closure_labels(r: &crate::RuleInstance, select_branches: bool) -> Vec<Label> {
        if select_branches {
            r.dependency_labels()
        } else {
            r.unconditional_dependency_labels()
        }
    }

    fn visit(
        &self,
        t: &Target,
        select_branches: bool,
        visited: &mut HashSet<Label>,
        order: &mut Vec<Target>,
        errors: &mut Vec<(Label, Label, String)>,
    ) {
        if !visited.insert(t.label().clone()) {
            return;
        }
        match t {
            Target::Rule(r) => {
                for dep in Self::closure_labels(r, select_branches) {
                    match self.get_target(&dep) {
                        Ok(dt) => self.visit(&dt, select_branches, visited, order, errors),
                        Err(msg) => {
                            errors.push((r.label.clone(), dep, msg));
                        }
                    }
                }
                order.push(t.clone());
            }
            Target::OutputFile {
                generating_rule, ..
            } => {
                if let Ok(rt) = self.get_target(generating_rule) {
                    self.visit(&rt, select_branches, visited, order, errors);
                }
            }
            _ => {}
        }
    }
}

/// Whether `path` is `dir` or below it, on whole path segments.
fn starts_with_dir(path: &str, dir: &str) -> bool {
    let dir = dir.trim_end_matches('/');
    path == dir || path.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

#[cfg(test)]
mod path_prefix_error_tests {
    use super::*;

    #[test]
    fn path_prefix_error_messages_are_unchanged() {
        assert_eq!(
            path_fragment("a/../..").unwrap_err().to_string(),
            "up-level references are not permitted: '..'"
        );
        assert_eq!(
            path_fragment("a b:c").unwrap_err().to_string(),
            "'a b:c' is not a valid package name"
        );
        assert_eq!(path_fragment("").unwrap().path_string(), "");
    }
}
