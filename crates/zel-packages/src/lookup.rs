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

//! Package lookup: which directories are packages (`PackageLookupFunction`), `.bazelignore`,
//! `REPO.bazel`, `--deleted_packages`.

use crate::glob;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;
use zel_cmdline::{Label, PackageIdentifier, RepositoryMapping, RepositoryName};
use zel_vfs::{FileSystem, PathFragment};

/// Classification of a repository fetch or module extension evaluation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoFetchErrorKind {
    /// Fetching or evaluating a repository rule (or `--nofetch`, `--override_repository`, etc.)
    /// failed; Bazel reports this with exit code 1 (`BUILD_FAILURE`).
    RepoRule,
    /// Evaluating a Bzlmod module extension (including `.bzl` loading, missing extension export,
    /// invalid return value, `fail()`, or `use_repo`/`override_repo`/`inject_repo` validation)
    /// failed; Bazel reports this with exit code 48.
    ModuleExtension,
}

/// A repository fetch or module extension evaluation error with its structured classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoFetchError {
    pub message: String,
    pub kind: RepoFetchErrorKind,
}

impl RepoFetchError {
    pub fn new(message: impl Into<String>, kind: RepoFetchErrorKind) -> Self {
        Self {
            message: message.into(),
            kind,
        }
    }

    pub fn repo_rule(message: impl Into<String>) -> Self {
        Self::new(message, RepoFetchErrorKind::RepoRule)
    }

    pub fn module_extension(message: impl Into<String>) -> Self {
        Self::new(message, RepoFetchErrorKind::ModuleExtension)
    }

    pub fn is_module_extension(&self) -> bool {
        self.kind == RepoFetchErrorKind::ModuleExtension
    }
}

/// Failure reason returned by [`RepoResolver::resolve_repo_root`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoRootError {
    /// The repository is not visible from the requesting repo or is not defined.
    NotFound,
    /// The repository exists (or its owning module extension exists), but fetching or evaluating
    /// it failed with the given diagnostic and classification.
    FetchFailed(RepoFetchError),
}

/// Extracts the trailing concise cause from a multi-line repository/extension fetch diagnostic
/// (the text after the last `\nERROR: `), or strips a leading `ERROR: ` if single-part.
pub fn short_repo_fetch_error(raw: &str) -> &str {
    if let Some((_, tail)) = raw.rsplit_once("\nERROR: ") {
        tail
    } else {
        raw.strip_prefix("ERROR: ").unwrap_or(raw)
    }
}

/// Returns the preamble lines (INFO/traceback) before the trailing `\nERROR: <short>` line,
/// if any.
pub fn repo_fetch_error_preamble(raw: &str) -> Option<&str> {
    raw.rsplit_once("\nERROR: ").map(|(head, _)| head)
}

/// Formats a raw repository/extension fetch diagnostic for console output, ensuring a leading
/// `ERROR: ` unless it already starts with `INFO: `, `WARNING: `, or `ERROR: `.
pub fn format_repo_fetch_error(raw: &str) -> String {
    if raw.starts_with("INFO: ") || raw.starts_with("ERROR: ") || raw.starts_with("WARNING: ") {
        raw.to_string()
    } else {
        format!("ERROR: {raw}")
    }
}

/// Maps repositories to their source roots and apparent names to canonical names.
pub trait RepoResolver: Send + Sync {
    /// Root directory of `repo`, or `None` if the repository is not defined or failed to fetch.
    fn repo_root(&self, repo: &RepositoryName) -> Option<PathFragment>;
    /// Like [`repo_root`](Self::repo_root), distinguishing a missing/invisible repository from
    /// a repository whose fetch or module extension evaluation failed.
    fn resolve_repo_root(&self, repo: &RepositoryName) -> Result<PathFragment, RepoRootError> {
        self.repo_root(repo).ok_or(RepoRootError::NotFound)
    }
    /// Fetches `repo` now, ignoring the outcome. Called without holding any evaluator lock so
    /// that a slow download does not stop unrelated package loads; the later
    /// [`resolve_repo_root`](Self::resolve_repo_root) then finds it fetched (or reports the
    /// failure itself). Resolvers that fetch nothing keep the default.
    fn prefetch_repo(&self, _repo: &RepositoryName) {}
    /// Whether the calling thread may fetch repositories on other threads and wait for them. A
    /// thread that is itself in the middle of a fetch (or a module extension evaluation) must not:
    /// a worker waiting on what that thread holds would deadlock instead of reporting the cycle.
    fn can_prefetch_concurrently(&self) -> bool {
        true
    }
    /// Repository mapping used when parsing labels that appear in files of `owner`.
    fn mapping(&self, owner: &RepositoryName) -> RepositoryMapping;
    /// Optional `(module_name, module_version)` associated with `repo` (`module_name()` /
    /// `module_version()`).
    fn module_name_and_version(&self, _repo: &RepositoryName) -> Option<(String, String)> {
        None
    }
    /// The root module's `repo_name` (its `module(repo_name = ...)`, defaulting to its name), the
    /// only apparent name of the main repository that `BuiltinRestriction` allowlist entries
    /// match (`moduleRepoName`). `None` without Bzlmod.
    fn root_module_repo_name(&self) -> Option<String> {
        None
    }
    /// Resolves a Bzlmod module (by `module_name` and legacy `repo_name`, e.g. `"protobuf"` /
    /// `"com_google_protobuf"`, `"rules_cc"` / `"rules_cc"`) to its canonical repository name
    /// across the resolved dependency graph (`AutoloadSymbols.getLoadKeys`).
    fn autoload_module_repo(&self, module_name: &str, repo_name: &str) -> Option<RepositoryName> {
        let main_map = self.mapping(&RepositoryName::main());
        for name in [repo_name, module_name] {
            let r = main_map.get(name);
            if r.is_visible() && self.repo_root(&r).is_some() {
                return Some(r);
            }
        }
        // Fallback: check direct canonical repo name (e.g. `SimpleRepoResolver` with only `external`
        // populated, or `RepositoryMapping::always_fallback()`).
        for name in [repo_name, module_name] {
            let candidate = RepositoryName::create_unvalidated(name);
            if self.repo_root(&candidate).is_some() {
                return Some(candidate);
            }
        }
        None
    }
}

/// A per-runtime holder for the external repository resolver of the command currently running.
///
/// Cloning shares the slot. The server owns one slot per `ServerRuntime` and installs the
/// command's resolver (Bzlmod: fetch-on-demand into `<output_base>/external`) before the command
/// runs; Skyframe functions registered for that runtime read it, so independent runtimes in one
/// process never observe each other's resolver.
#[derive(Clone, Default)]
pub struct RepoResolverSlot(Arc<std::sync::RwLock<Option<Arc<dyn RepoResolver>>>>);

impl RepoResolverSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs (or clears) the resolver.
    pub fn set(&self, resolver: Option<Arc<dyn RepoResolver>>) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = resolver;
    }

    /// The installed resolver, if any.
    pub fn get(&self) -> Option<Arc<dyn RepoResolver>> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// A resolver backed by explicit tables (used by the server and tests).
#[derive(Debug, Clone)]
pub struct SimpleRepoResolver {
    pub main_root: PathFragment,
    /// Canonical repository name → root directory.
    pub external: std::collections::HashMap<String, PathFragment>,
    /// Apparent name → canonical repository (shared by all owners).
    pub apparent: std::collections::HashMap<String, RepositoryName>,
}

impl SimpleRepoResolver {
    pub fn new(main_root: PathFragment) -> Self {
        Self {
            main_root,
            external: Default::default(),
            apparent: Default::default(),
        }
    }
}

impl RepoResolver for SimpleRepoResolver {
    fn repo_root(&self, repo: &RepositoryName) -> Option<PathFragment> {
        if !repo.is_visible() {
            return None;
        }
        if repo.is_main() {
            Some(self.main_root.clone())
        } else {
            self.external.get(repo.name()).cloned()
        }
    }

    fn mapping(&self, owner: &RepositoryName) -> RepositoryMapping {
        RepositoryMapping::new(self.apparent.clone(), owner.clone())
    }
}

/// Severity of a [`PackageEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Error,
    Warning,
    Info,
    Debug,
}

/// A message produced while loading a package (`Event` in Bazel).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageEvent {
    pub kind: EventKind,
    /// `file:line:col` when known.
    pub location: Option<String>,
    pub message: String,
}

impl PackageEvent {
    pub fn error(location: Option<String>, message: impl Into<String>) -> Self {
        Self {
            kind: EventKind::Error,
            location,
            message: message.into(),
        }
    }

    /// Renders as Bazel prints it on the console (`ERROR: loc: message`).
    pub fn render(&self) -> String {
        let prefix = match self.kind {
            EventKind::Error => "ERROR",
            EventKind::Warning => "WARNING",
            EventKind::Info => "INFO",
            EventKind::Debug => "DEBUG",
        };
        match &self.location {
            Some(l) => format!("{prefix}: {l}: {}", self.message),
            None => format!("{prefix}: {}", self.message),
        }
    }
}

/// Outcome of looking up a package (`PackageLookupValue`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageLookup {
    Found { build_file: PathFragment },
    NoBuildFile,
    Deleted(String),
    InvalidName(String),
    RepoNotFound(String),
    RepoFetchError(RepoFetchError),
    IoError(String),
}

/// Looks up `BUILD.bazel` then `BUILD` in `pkg_dir`; both must be files (regular or special, not
/// a directory). Symlink cycles and non-NotFound I/O errors are returned as `Err`.
pub fn find_build_file_checked(
    fs: &dyn FileSystem,
    pkg_dir: &PathFragment,
) -> Result<Option<PathFragment>, String> {
    for name in ["BUILD.bazel", "BUILD"] {
        let p = pkg_dir.get_relative_str(name);
        match zel_vfs::resolve_symlink_chain(fs, &p) {
            Ok(res) => {
                if let Some(st) = res.status {
                    if st.is_file || st.is_special_file {
                        return Ok(Some(p));
                    }
                }
            }
            Err(zel_vfs::SymlinkError::Cycle { chain, .. }) => {
                let s: Vec<&str> = chain
                    .iter()
                    .map(zel_vfs::PathFragment::path_string)
                    .collect();
                return Err(format!("Symlink cycle: {}", s.join("- > ")));
            }
            Err(zel_vfs::SymlinkError::InfiniteExpansion { chain, .. }) => {
                let s: Vec<&str> = chain
                    .iter()
                    .map(zel_vfs::PathFragment::path_string)
                    .collect();
                return Err(format!("Infinite symlink expansion: {}", s.join("- > ")));
            }
            Err(zel_vfs::SymlinkError::Io(e)) => {
                return Err(format!(
                    "Encountered error while looking up BUILD file '{p}': {e}"
                ));
            }
        }
    }
    Ok(None)
}

/// Looks up `BUILD.bazel` then `BUILD` in `pkg_dir`; both must be files (a *directory* named
/// `BUILD` does not make a package).
pub fn find_build_file(fs: &dyn FileSystem, pkg_dir: &PathFragment) -> Option<PathFragment> {
    find_build_file_checked(fs, pkg_dir).ok().flatten()
}

/// Parsed `REPO.bazel`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoFile {
    /// Glob patterns from `ignore_directories()`.
    pub ignored_directories: Vec<String>,
}

/// Parses `.bazelignore` contents like `PathFragmentLineProcessor` + `getIgnoredPrefixes`.
///
/// Lines are *not* trimmed: only empty lines and lines whose first character is `#` are skipped.
/// Entries are normalized with host path semantics; an entry that normalizes to the empty path
/// (`.`, `foo/..`) is kept and ignores the whole repository.
pub fn parse_bazelignore(contents: &str) -> Result<Vec<PathFragment>, String> {
    let mut out = Vec::new();
    for line in contents.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let frag = PathFragment::create_for_os(line, zel_vfs::OsPathPolicy::host());
        if frag.is_absolute() {
            return Err(format!("'{frag}': cannot be an absolute path"));
        }
        if frag.contains_uplevel_references() {
            return Err(format!("'{frag}': cannot contain '..' path segments"));
        }
        out.push(frag);
    }
    Ok(out)
}

/// Like [`parse_bazelignore`] but decodes strictly as UTF-8, reporting invalid input instead of
/// replacing it.
pub fn parse_bazelignore_bytes(bytes: &[u8]) -> Result<Vec<PathFragment>, String> {
    let text =
        std::str::from_utf8(bytes).map_err(|e| format!(".bazelignore is not valid UTF-8: {e}"))?;
    parse_bazelignore(text)
}

/// Pre-parsed `.bazelignore` prefixes and `REPO.bazel` `ignore_directories()` patterns
/// (`IgnoredSubdirectories.java`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IgnoredSubdirectories {
    pub prefixes: Vec<PathFragment>,
    pub patterns: Vec<String>,
}

impl IgnoredSubdirectories {
    pub fn ignored_reason(&self, frag: &PathFragment) -> Option<String> {
        for e in &self.prefixes {
            if frag.starts_with(e) {
                return Some("Package is considered deleted due to .bazelignore".to_string());
            }
        }
        if !self.patterns.is_empty() {
            let segs: Vec<&str> = frag.segments();
            for p in &self.patterns {
                let psegs: Vec<&str> = p.split('/').collect();
                // A directory is ignored if the pattern matches it or any of its ancestors.
                for k in 0..=segs.len() {
                    if glob::path_matches(&psegs, &segs[..k]) {
                        return Some(
                            "Package is considered deleted due to ignore_directories() in REPO.bazel"
                                .to_string(),
                        );
                    }
                }
            }
        }
        None
    }

    pub fn is_ignored(&self, frag: &PathFragment) -> bool {
        self.ignored_reason(frag).is_some()
    }

    /// Returns the matching `.bazelignore` prefix or `REPO.bazel` `ignore_directories()` entry
    /// covering `frag`, if any (`IgnoredSubdirectories.matchingEntry`).
    pub fn matching_entry(&self, frag: &PathFragment) -> Option<String> {
        for e in &self.prefixes {
            if frag.starts_with(e) {
                return Some(e.path_string().to_string());
            }
        }
        if !self.patterns.is_empty() {
            let segs: Vec<&str> = frag.segments();
            for p in &self.patterns {
                let psegs: Vec<&str> = p.split('/').collect();
                for k in 0..=segs.len() {
                    if glob::path_matches(&psegs, &segs[..k]) {
                        return Some(p.clone());
                    }
                }
            }
        }
        None
    }
}

/// A repository's root and ignore files, read once for repeated
/// [`PackageLookupConfig::lookup_in_root`] calls.
pub struct PreparedLookup {
    pub root: PathFragment,
    pub bazelignore: Result<(), String>,
    pub ignored: IgnoredSubdirectories,
}

/// Everything needed to decide whether a directory is a package.
pub struct PackageLookupConfig {
    pub fs: Arc<dyn FileSystem>,
    pub resolver: Arc<dyn RepoResolver>,
    pub deleted_packages: BTreeSet<PackageIdentifier>,
    /// Ordered roots of main-repository packages; empty uses the repository root.
    pub package_roots: Vec<PathFragment>,
    /// The main repository's execroot (`<output_base>/execroot/<workspace>`), used to recognize
    /// convenience symlinks (`ProcessPackageDirectory.isConvenienceSymlink`). `None` disables
    /// the recognition.
    pub execroot: Option<PathFragment>,
    /// Memo of "is this directory a package" for the subpackage-crossing check, which probes the
    /// same ancestor directories for every label under them. Bazel answers these from
    /// Skyframe's per-build `PackageLookupValue` cache; this config lives for one command's
    /// loader, so BUILD files created mid-command are not noticed, matching that behavior.
    pub subpackage_memo: std::sync::Mutex<SubpackageMemo>,
}

/// Per-directory results of [`PackageLookupConfig::label_crossing_subpackage_error`]'s probes,
/// valid for one `package_roots` / `deleted_packages` setting. Each entry keeps the reads the
/// real lookup made so a hit can replay them into a dependency-recording file system: the
/// package being loaded must still depend on those `BUILD` files.
#[derive(Default)]
pub struct SubpackageMemo {
    roots: Vec<PathFragment>,
    deleted: BTreeSet<PackageIdentifier>,
    entries: std::collections::HashMap<
        PackageIdentifier,
        (PackageLookup, Option<zel_vfs::Observations>),
    >,
}

impl PackageLookupConfig {
    /// Validates `.bazelignore` in `repo_root`, returning an error when it contains an invalid
    /// (e.g. absolute) path entry (`IgnoredSubdirectoriesFunction`).
    pub fn check_bazelignore(&self, repo_root: &PathFragment) -> Result<Vec<PathFragment>, String> {
        match self
            .fs
            .read_file(&repo_root.get_relative_str(".bazelignore"))
        {
            Ok(bytes) => parse_bazelignore_bytes(&bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(format!("error reading .bazelignore: {e}")),
        }
    }

    /// Entries of `.bazelignore` in `repo_root` (main repository only in Bazel; applied to every
    /// repo here since external repos may also ship one).
    pub fn bazelignore(&self, repo_root: &PathFragment) -> Vec<PathFragment> {
        self.check_bazelignore(repo_root).unwrap_or_default()
    }

    /// `ignore_directories()` patterns from `REPO.bazel`, if any.
    pub fn repo_ignored_dirs(&self, repo_root: &PathFragment) -> Vec<String> {
        crate::loader::parse_repo_file(self.fs.as_ref(), repo_root)
            .map(|r| r.ignored_directories)
            .unwrap_or_default()
    }

    /// Pre-parsed ignore rules for one repository (`IgnoredSubdirectories`).
    pub fn ignored_subdirectories(&self, repo_root: &PathFragment) -> IgnoredSubdirectories {
        IgnoredSubdirectories {
            prefixes: self.bazelignore(repo_root),
            patterns: self.repo_ignored_dirs(repo_root),
        }
    }

    /// Is `pkg` ignored by `.bazelignore` or `REPO.bazel`, returning the reason message.
    pub fn ignored_reason(
        &self,
        pkg: &PackageIdentifier,
        repo_root: &PathFragment,
    ) -> Option<String> {
        self.ignored_subdirectories(repo_root)
            .ignored_reason(pkg.package_fragment())
    }

    pub fn lookup(&self, pkg: &PackageIdentifier) -> PackageLookup {
        let root = match self.resolver.resolve_repo_root(pkg.repository()) {
            Ok(root) => root,
            Err(RepoRootError::FetchFailed(err)) => {
                return PackageLookup::RepoFetchError(err);
            }
            Err(RepoRootError::NotFound) => {
                let repo = pkg.repository();
                let main_map = self.resolver.mapping(&RepositoryName::main());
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
                return PackageLookup::RepoNotFound(format!(
                    "The repository '{repo_display}' could not be resolved: {not_vis}"
                ));
            }
        };
        let bazelignore = self.check_bazelignore(&root);
        let ignored = IgnoredSubdirectories {
            prefixes: bazelignore.clone().unwrap_or_default(),
            patterns: self.repo_ignored_dirs(&root),
        };
        self.lookup_in_root(pkg, &root, &bazelignore.map(|_| ()), &ignored)
    }

    /// The part of [`lookup`](Self::lookup) after the repository root and its ignore files are
    /// known. Callers that look up many packages of one repository (glob's subpackage checks)
    /// read the ignore files once and pass them in: `bazelignore` is the outcome of
    /// [`check_bazelignore`](Self::check_bazelignore) and `ignored` the matching
    /// [`IgnoredSubdirectories`].
    pub fn lookup_in_root(
        &self,
        pkg: &PackageIdentifier,
        root: &PathFragment,
        bazelignore: &Result<(), String>,
        ignored: &IgnoredSubdirectories,
    ) -> PackageLookup {
        if let Err(e) = bazelignore {
            return PackageLookup::IoError(format!("Error reading .bazelignore: {e}"));
        }
        if self.deleted_packages.contains(pkg) {
            return PackageLookup::Deleted(
                "Package is considered deleted due to --deleted_packages".to_string(),
            );
        }
        if let Some(reason) = ignored.ignored_reason(pkg.package_fragment()) {
            return PackageLookup::Deleted(reason);
        }
        let roots: &[PathFragment] = if pkg.repository().is_main() && !self.package_roots.is_empty()
        {
            &self.package_roots
        } else {
            std::slice::from_ref(root)
        };
        for root in roots {
            let dir = root.get_relative(pkg.package_fragment());
            match find_build_file_checked(self.fs.as_ref(), &dir) {
                Ok(Some(build_file)) => return PackageLookup::Found { build_file },
                Ok(None) => {}
                Err(e) => return PackageLookup::IoError(e),
            }
        }
        PackageLookup::NoBuildFile
    }

    /// Resolves `repo`'s root and reads its ignore files once, for [`lookup_in_root`](Self::lookup_in_root).
    /// `None` when the repository cannot be resolved (every lookup would then fail).
    pub fn prepare_lookup(&self, repo: &RepositoryName) -> Option<PreparedLookup> {
        let root = self.resolver.resolve_repo_root(repo).ok()?;
        let bazelignore = self.check_bazelignore(&root);
        let ignored = IgnoredSubdirectories {
            prefixes: bazelignore.clone().unwrap_or_default(),
            patterns: self.repo_ignored_dirs(&root),
        };
        Some(PreparedLookup {
            root,
            bazelignore: bazelignore.map(|_| ()),
            ignored,
        })
    }

    /// `PackageLookupFunction.explainNoBuildFileValue`.
    pub fn explain_no_build_file(&self, pkg: &PackageIdentifier) -> String {
        let educational = "Add a BUILD file to a directory to mark it as a package.";
        if pkg.repository().is_main() {
            format!(
                "BUILD file not found in any of the following directories. {educational}\n - {}",
                pkg.package_fragment()
            )
        } else {
            format!(
                "BUILD file not found in directory '{}' of external repository {}. {educational}",
                pkg.package_fragment(),
                pkg.repository().canonical_form()
            )
        }
    }

    /// The text after `no such package '<pkg>': ` for an unsuccessful lookup.
    pub fn error_message(&self, pkg: &PackageIdentifier, lookup: &PackageLookup) -> String {
        match lookup {
            PackageLookup::NoBuildFile => self.explain_no_build_file(pkg),
            PackageLookup::Deleted(r)
            | PackageLookup::InvalidName(r)
            | PackageLookup::RepoNotFound(r)
            | PackageLookup::IoError(r) => r.clone(),
            PackageLookup::RepoFetchError(e) => e.message.clone(),
            PackageLookup::Found { .. } => String::new(),
        }
    }

    /// The package path root `pkg`'s BUILD file is found under: the first root, in lookup order,
    /// that actually contains a BUILD file for the package.
    fn package_root_of(&self, pkg: &PackageIdentifier) -> Option<PathFragment> {
        let roots: Vec<PathFragment> =
            if pkg.repository().is_main() && !self.package_roots.is_empty() {
                self.package_roots.clone()
            } else {
                vec![self.resolver.repo_root(pkg.repository())?]
            };
        roots.into_iter().find(|root| {
            let dir = root.get_relative(pkg.package_fragment());
            matches!(find_build_file_checked(self.fs.as_ref(), &dir), Ok(Some(_)))
        })
    }

    /// `ContainingPackageLookupValue.getErrorMessageForLabelCrossingPackageBoundary` for a label
    /// whose own package does not exist (no BUILD file): the closest enclosing package of the
    /// label's directory is either an ancestor ("... is not a package") or, when the file lives in
    /// a package below, a subpackage. Used by `.bzl` loading (`BzlLoadFunction.labelCrossesPackageBoundary`),
    /// which passes the containing package's own root, so the colon hint is always given.
    /// Returns `None` when no package contains the label's directory.
    pub fn label_in_nonexistent_package_error(&self, label: &Label) -> Option<String> {
        let repo = label.package_identifier().repository();
        let label_pkg = label.package_identifier().package_fragment().clone();
        let name_segs: Vec<String> = PathFragment::create(label.name())
            .segments()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        // `Label.getContainingDirectory`: the directory of the file named by the label.
        let mut dir = label_pkg.clone();
        for seg in &name_segs[..name_segs.len().saturating_sub(1)] {
            dir = dir.get_relative_str(seg);
        }
        let containing = loop {
            let id = PackageIdentifier::create(repo.clone(), dir.clone()).ok()?;
            if let PackageLookup::Found { .. } = self.lookup(&id) {
                break dir;
            }
            dir = dir.parent_directory()?;
        };
        let display = |frag: &PathFragment| {
            if repo.is_main() {
                frag.path_string().to_string()
            } else {
                format!("{}//{}", repo.canonical_form(), frag.path_string())
            }
        };
        let label_str = label.canonical_form();
        let containing_segs = containing.segments().len();
        let label_pkg_segs = label_pkg.segments().len();
        let below = containing_segs >= label_pkg_segs
            && containing.segments()[..label_pkg_segs] == label_pkg.segments()[..];
        let mut message = if below {
            format!(
                "Label '{label_str}' is invalid because '{}' is a subpackage",
                display(&containing)
            )
        } else {
            format!(
                "Label '{label_str}' is invalid because '{}' is not a package",
                label_pkg.path_string()
            )
        };
        let in_containing = if below {
            name_segs[containing_segs - label_pkg_segs..].join("/")
        } else {
            let full: Vec<String> = label_pkg
                .segments()
                .iter()
                .map(std::string::ToString::to_string)
                .chain(name_segs.iter().cloned())
                .collect();
            full[containing_segs..].join("/")
        };
        let colon_prefix = if repo.is_main() { "//" } else { "" };
        let _ = write!(
            message,
            "; perhaps you meant to put the colon here: '{colon_prefix}{}:{in_containing}'?",
            display(&containing)
        );
        Some(message)
    }

    /// [`lookup`](Self::lookup) memoized per loader config, for callers that look the same package
    /// up many times (every `.bzl` load checks its package, subpackage probes, ...). Only stable
    /// answers (`Found`, `NoBuildFile`) are remembered, never errors. A hit replays the reads the
    /// real lookup made into a dependency-recording file system, so the package being loaded still
    /// depends on those `BUILD` files.
    pub fn lookup_memoized(&self, id: &PackageIdentifier) -> PackageLookup {
        {
            let mut memo = self.subpackage_memo.lock().unwrap();
            if memo.roots != self.package_roots || memo.deleted != self.deleted_packages {
                memo.roots = self.package_roots.clone();
                memo.deleted = self.deleted_packages.clone();
                memo.entries.clear();
            }
            if let Some((result, observed)) = memo.entries.get(id) {
                if let Some(observed) = observed {
                    self.fs.replay_observations(observed);
                }
                return result.clone();
            }
        }
        // Computed outside the lock: lookup does file system work.
        self.fs.begin_observation_capture();
        let result = self.lookup(id);
        let observed = self.fs.end_observation_capture();
        let stable = matches!(
            result,
            PackageLookup::Found { .. } | PackageLookup::NoBuildFile
        );
        // A file system that does not record leaves nothing to replay; a recording one must
        // have given us its observations or the entry could not stand in for the reads.
        if stable && (observed.is_some() || !self.fs.records_dependencies()) {
            let mut memo = self.subpackage_memo.lock().unwrap();
            if memo.roots == self.package_roots && memo.deleted == self.deleted_packages {
                memo.entries.insert(id.clone(), (result.clone(), observed));
            }
        }
        result
    }

    /// Forgets every memoized lookup. Called when a long-lived loader starts a new validation
    /// epoch or drops its `.bzl` caches, since `BUILD` files may have changed in between.
    pub fn clear_lookup_memo(&self) {
        self.subpackage_memo.lock().unwrap().entries.clear();
    }

    /// Whether `id` is a package, for the subpackage-crossing check.
    fn probe_directory_is_package(&self, id: &PackageIdentifier) -> bool {
        matches!(self.lookup_memoized(id), PackageLookup::Found { .. })
    }

    /// For a label `l`, finds the deepest enclosing sub-package that makes the label cross a
    /// package boundary, and renders Bazel's error (`ContainingPackageLookupValue`). Returns `None`
    /// if the label's package is the closest containing package of the label's path.
    pub fn label_crossing_subpackage_error(&self, label: &Label) -> Option<String> {
        let name_path = PathFragment::create(label.name());
        let segs: Vec<String> = name_path
            .segments()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        if segs.len() < 2 {
            return None;
        }
        let _ = self
            .resolver
            .repo_root(label.package_identifier().repository())?;
        let pkg_frag = label.package_identifier().package_fragment().clone();
        // Examine directories pkg/seg0, pkg/seg0/seg1, ... (all but the file itself); the deepest
        // existing sub-package wins.
        let mut found: Option<(usize, PathFragment)> = None;
        let mut cur = pkg_frag;
        for (i, seg) in segs[..segs.len() - 1].iter().enumerate() {
            cur = cur.get_relative_str(seg);
            let Ok(id) = PackageIdentifier::create(
                label.package_identifier().repository().clone(),
                cur.clone(),
            ) else {
                continue;
            };
            let is_package = self.probe_directory_is_package(&id);
            if is_package {
                found = Some((i + 1, cur.clone()));
            }
        }
        let (depth, sub) = found?;
        let rest = segs[depth..].join("/");
        let label_str = label.canonical_form();
        let repo = label.package_identifier().repository();
        // `PackageIdentifier.toString`: bare package path in the main repository,
        // `@@repo//path` elsewhere.
        let sub_display = if repo.is_main() {
            sub.path_string().to_string()
        } else {
            format!("{}//{}", repo.canonical_form(), sub.path_string())
        };
        let mut message =
            format!("Label '{label_str}' is invalid because '{sub_display}' is a subpackage");
        // `ContainingPackageLookupValue.getErrorMessageForLabelCrossingPackageBoundary`: when the
        // enclosing package lives under a different package path root than the label's package,
        // suggest `--deleted_packages` instead of moving the colon.
        let pkg_root = self.package_root_of(label.package_identifier());
        let sub_root = self.package_root_of(&PackageIdentifier::create(repo.clone(), sub).ok()?);
        if pkg_root == sub_root {
            let colon_prefix = if repo.is_main() { "//" } else { "" };
            let _ =
                write!(message,
                "; perhaps you meant to put the colon here: '{colon_prefix}{sub_display}:{rest}'?"
            );
        } else {
            let _ = write!(message,
                "; have you deleted {sub_display}/BUILD? If so, use the --deleted_packages={sub_display} option"
            );
        }
        Some(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_vfs::InMemoryFileSystem;

    struct FailingFetchResolver {
        main_root: PathFragment,
        err: RepoFetchError,
    }

    impl RepoResolver for FailingFetchResolver {
        fn repo_root(&self, repo: &RepositoryName) -> Option<PathFragment> {
            self.resolve_repo_root(repo).ok()
        }

        fn resolve_repo_root(&self, repo: &RepositoryName) -> Result<PathFragment, RepoRootError> {
            if repo.is_main() {
                return Ok(self.main_root.clone());
            }
            if repo.is_visible() && repo.name() == "mod++ext+bad" {
                return Err(RepoRootError::FetchFailed(self.err.clone()));
            }
            Err(RepoRootError::NotFound)
        }

        fn mapping(&self, owner: &RepositoryName) -> RepositoryMapping {
            let mut m = std::collections::HashMap::new();
            m.insert(
                "bad".to_string(),
                RepositoryName::create_unvalidated("mod++ext+bad"),
            );
            RepositoryMapping::new(m, owner.clone())
        }
    }

    #[test]
    fn lookup_distinguishes_fetch_error_from_unknown_repo() {
        let fs = Arc::new(InMemoryFileSystem::default());
        let raw = "INFO: Repo mod++ext+bad defined by rule r in @@mod+//:ext.bzl\nERROR: /x/ext.bzl:2:5: An error occurred during the fetch of repository 'mod++ext+bad':\nError in fail: boom\nERROR: boom".to_string();
        let fetch_err = RepoFetchError::repo_rule(raw.clone());
        let cfg = PackageLookupConfig {
            fs,
            resolver: Arc::new(FailingFetchResolver {
                main_root: PathFragment::create("/ws"),
                err: fetch_err.clone(),
            }),
            deleted_packages: BTreeSet::new(),
            package_roots: Vec::new(),
            execroot: None,
            subpackage_memo: Default::default(),
        };

        let bad_pkg = PackageIdentifier::create(
            RepositoryName::create_unvalidated("mod++ext+bad"),
            PathFragment::empty(),
        )
        .unwrap();
        assert_eq!(
            cfg.lookup(&bad_pkg),
            PackageLookup::RepoFetchError(fetch_err.clone())
        );
        assert_eq!(short_repo_fetch_error(&raw), "boom");
        assert!(repo_fetch_error_preamble(&raw)
            .unwrap()
            .contains("An error occurred during the fetch of repository 'mod++ext+bad'"));
        assert_eq!(format_repo_fetch_error(&raw), raw);
        assert!(!fetch_err.is_module_extension());

        let missing_pkg = PackageIdentifier::create(
            RepositoryName::create_unvalidated("no_such_repo"),
            PathFragment::empty(),
        )
        .unwrap();
        assert!(matches!(
            cfg.lookup(&missing_pkg),
            PackageLookup::RepoNotFound(_)
        ));
    }

    #[test]
    fn repo_fetch_error_helpers_handle_module_extension_and_single_line() {
        let ext_err = "/x/ext.bzl:2:5: Traceback (most recent call last):\nError in fail: ext boom\nERROR: error evaluating module extension @@mod+//:ext.bzl%ext";
        assert_eq!(
            short_repo_fetch_error(ext_err),
            "error evaluating module extension @@mod+//:ext.bzl%ext"
        );
        assert!(RepoFetchError::module_extension(ext_err).is_module_extension());
        assert!(RepoFetchError::module_extension(
            "expected module extension @@mod+//:ext.bzl%ext to return None or extension_metadata, got int"
        )
        .is_module_extension());
        assert!(format_repo_fetch_error(ext_err).starts_with("ERROR: /x/ext.bzl:2:5:"));

        let nofetch = "to fix, run\n\tbazel fetch //...\nExternal repository @@foo+ not found and fetching repositories is disabled.";
        assert_eq!(short_repo_fetch_error(nofetch), nofetch);
        assert_eq!(repo_fetch_error_preamble(nofetch), None);
        assert!(format_repo_fetch_error(nofetch).starts_with("ERROR: to fix, run"));
    }

    struct TwoRepoResolver;

    impl RepoResolver for TwoRepoResolver {
        fn repo_root(&self, repo: &RepositoryName) -> Option<PathFragment> {
            Some(PathFragment::create(if repo.is_main() {
                "/ws"
            } else {
                "/ext"
            }))
        }

        fn resolve_repo_root(&self, repo: &RepositoryName) -> Result<PathFragment, RepoRootError> {
            Ok(self.repo_root(repo).unwrap())
        }

        fn mapping(&self, owner: &RepositoryName) -> RepositoryMapping {
            RepositoryMapping::new(std::collections::HashMap::new(), owner.clone())
        }
    }

    fn touch(fs: &InMemoryFileSystem, path: &str) {
        let p = PathFragment::create(path);
        fs.create_directory_and_parents(&p.parent_directory().unwrap())
            .unwrap();
        fs.write_file(&p, b"").unwrap();
    }

    #[test]
    fn subpackage_memo_follows_deleted_packages_changes() {
        let fs = Arc::new(InMemoryFileSystem::default());
        touch(&fs, "/ws/a/BUILD");
        touch(&fs, "/ws/a/sub/BUILD");
        let mut cfg = PackageLookupConfig {
            fs,
            resolver: Arc::new(TwoRepoResolver),
            deleted_packages: BTreeSet::new(),
            package_roots: Vec::new(),
            execroot: None,
            subpackage_memo: Default::default(),
        };
        let label = Label::parse_canonical("@@//a:sub/f.txt").unwrap();
        // Asked twice so the second answer comes from the memo.
        assert!(cfg.label_crossing_subpackage_error(&label).is_some());
        assert!(cfg.label_crossing_subpackage_error(&label).is_some());
        let sub = PackageIdentifier::create(RepositoryName::main(), PathFragment::create("a/sub"))
            .unwrap();
        cfg.deleted_packages.insert(sub.clone());
        assert!(cfg.label_crossing_subpackage_error(&label).is_none());
        cfg.deleted_packages.remove(&sub);
        assert!(cfg.label_crossing_subpackage_error(&label).is_some());
    }

    #[test]
    fn memoized_lookup_matches_lookup_and_follows_deleted_packages() {
        let fs = Arc::new(InMemoryFileSystem::default());
        touch(&fs, "/ws/a/BUILD");
        let mut cfg = PackageLookupConfig {
            fs,
            resolver: Arc::new(TwoRepoResolver),
            deleted_packages: BTreeSet::new(),
            package_roots: Vec::new(),
            execroot: None,
            subpackage_memo: Default::default(),
        };
        let a =
            PackageIdentifier::create(RepositoryName::main(), PathFragment::create("a")).unwrap();
        let b =
            PackageIdentifier::create(RepositoryName::main(), PathFragment::create("b")).unwrap();
        for id in [&a, &b] {
            // Twice: the second answer comes from the memo.
            assert_eq!(cfg.lookup_memoized(id), cfg.lookup(id));
            assert_eq!(cfg.lookup_memoized(id), cfg.lookup(id));
        }
        assert!(matches!(
            cfg.lookup_memoized(&a),
            PackageLookup::Found { .. }
        ));
        assert_eq!(cfg.lookup_memoized(&b), PackageLookup::NoBuildFile);
        cfg.deleted_packages.insert(a.clone());
        assert!(matches!(cfg.lookup_memoized(&a), PackageLookup::Deleted(_)));
    }

    #[test]
    fn cleared_lookup_memo_sees_new_build_files() {
        let fs = Arc::new(InMemoryFileSystem::default());
        let cfg = PackageLookupConfig {
            fs: fs.clone(),
            resolver: Arc::new(TwoRepoResolver),
            deleted_packages: BTreeSet::new(),
            package_roots: Vec::new(),
            execroot: None,
            subpackage_memo: Default::default(),
        };
        let b =
            PackageIdentifier::create(RepositoryName::main(), PathFragment::create("b")).unwrap();
        assert_eq!(cfg.lookup_memoized(&b), PackageLookup::NoBuildFile);
        touch(&fs, "/ws/b/BUILD");
        assert_eq!(cfg.lookup_memoized(&b), PackageLookup::NoBuildFile);
        cfg.clear_lookup_memo();
        assert!(matches!(
            cfg.lookup_memoized(&b),
            PackageLookup::Found { .. }
        ));
    }

    #[test]
    fn subpackage_error_keeps_repo_prefix_and_deleted_packages_hint() {
        let fs = Arc::new(InMemoryFileSystem::default());
        touch(&fs, "/ext/a/BUILD");
        touch(&fs, "/ext/a/sub/BUILD");
        touch(&fs, "/ws/a/BUILD");
        touch(&fs, "/other/a/sub/BUILD");
        let mut cfg = PackageLookupConfig {
            fs,
            resolver: Arc::new(TwoRepoResolver),
            deleted_packages: BTreeSet::new(),
            package_roots: Vec::new(),
            execroot: None,
            subpackage_memo: Default::default(),
        };
        let repo = RepositoryName::create_unvalidated("ext+");
        let label = Label::parse_canonical("@@ext+//a:sub/f.txt").unwrap();
        assert_eq!(repo.canonical_form(), "@@ext+");
        assert_eq!(
            cfg.label_crossing_subpackage_error(&label).unwrap(),
            "Label '@@ext+//a:sub/f.txt' is invalid because '@@ext+//a/sub' is a subpackage; perhaps you meant to put the colon here: '@@ext+//a/sub:f.txt'?"
        );

        cfg.package_roots = vec![PathFragment::create("/ws"), PathFragment::create("/other")];
        let label = Label::parse_canonical("//a:sub/f.txt").unwrap();
        assert_eq!(
            cfg.label_crossing_subpackage_error(&label).unwrap(),
            "Label '//a:sub/f.txt' is invalid because 'a/sub' is a subpackage; have you deleted a/sub/BUILD? If so, use the --deleted_packages=a/sub option"
        );
    }
}
