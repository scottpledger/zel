//! File dependency tracking for serialized analysis nodes (`FileDependencySerializer` /
//! `VersionedChangesValidator` territory).
//!
//! Each stored node records the file states (and directory listings) its analysis read, relocated
//! against the workspace and external-repository roots so entries remain meaningful on other
//! checkouts and output bases. A node can be restored only if every recorded state still
//! matches.

use crate::engine::GraphSnapshotEntry;
use crate::{
    DirectoryListingStateFunction, DirectoryListingStateValue, EntryKind, FileStateFunction,
    FileStateValue, SkyKey,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use zel_cmdline::PackageIdentifier;
use zel_util::serialization::{Decode, Encode, Reader, Result, SerializationError, Writer};
use zel_vfs::{FileSystem, PathFragment, RootedPath};

/// Root a dependency path is relative to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DependencyRoot {
    /// The main repository's workspace directory.
    Workspace,
    /// `<output_base>/external`.
    External,
    /// An absolute path outside both; only matches on the same machine layout.
    Absolute,
}

/// Maps absolute paths to relocatable `(root, relative)` pairs and back.
#[derive(Debug, Clone)]
pub struct PathRelocator {
    pub workspace_root: PathFragment,
    pub external_root: Option<PathFragment>,
}

impl PathRelocator {
    pub fn relocate(&self, absolute: &PathFragment) -> (DependencyRoot, String) {
        // The external root is the more specific one when the output base lives in the workspace.
        if let Some(external) = &self.external_root {
            if let Ok(rel) = absolute.relative_to(external) {
                return (DependencyRoot::External, rel.path_string().to_string());
            }
        }
        if let Ok(rel) = absolute.relative_to(&self.workspace_root) {
            return (DependencyRoot::Workspace, rel.path_string().to_string());
        }
        (DependencyRoot::Absolute, absolute.path_string().to_string())
    }

    pub fn resolve(&self, root: DependencyRoot, relative: &str) -> Option<PathFragment> {
        match root {
            DependencyRoot::Workspace => Some(self.workspace_root.get_relative_str(relative)),
            DependencyRoot::External => self
                .external_root
                .as_ref()
                .map(|external| external.get_relative_str(relative)),
            DependencyRoot::Absolute => Some(PathFragment::create(relative)),
        }
    }
}

/// What kind of observation a [`FileDependency`] records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DependencyKind {
    FileState,
    DirectoryListing,
    /// Content of a file read through symlinks (`PROJECT.scl` scoping inputs).
    FileContent,
}

/// One file or directory-listing observation made while analyzing a node.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileDependency {
    pub root: DependencyRoot,
    pub relative: String,
    pub kind: DependencyKind,
    pub fingerprint: Vec<u8>,
}

impl Encode for FileDependency {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u8(match self.root {
            DependencyRoot::Workspace => 0,
            DependencyRoot::External => 1,
            DependencyRoot::Absolute => 2,
        });
        w.write_str(&self.relative);
        w.write_u8(match self.kind {
            DependencyKind::FileState => 0,
            DependencyKind::DirectoryListing => 1,
            DependencyKind::FileContent => 2,
        });
        w.write_bytes(&self.fingerprint);
        Ok(())
    }
}

impl Decode for FileDependency {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let root = match r.read_u8()? {
            0 => DependencyRoot::Workspace,
            1 => DependencyRoot::External,
            2 => DependencyRoot::Absolute,
            other => {
                return Err(SerializationError::malformed(format!(
                    "dependency root tag {other}"
                )))
            }
        };
        let relative = r.read_string()?;
        let kind = match r.read_u8()? {
            0 => DependencyKind::FileState,
            1 => DependencyKind::DirectoryListing,
            2 => DependencyKind::FileContent,
            other => {
                return Err(SerializationError::malformed(format!(
                    "dependency kind tag {other}"
                )))
            }
        };
        Ok(Self {
            root,
            relative,
            kind,
            fingerprint: r.read_bytes()?,
        })
    }
}

/// Fingerprint of a directory listing (names and kinds, order-independent).
pub fn directory_listing_fingerprint(value: &DirectoryListingStateValue) -> Vec<u8> {
    let mut entries: Vec<(&str, u8)> = value
        .entries
        .iter()
        .map(|(name, kind)| {
            (
                name.as_str(),
                match kind {
                    EntryKind::File => 0,
                    EntryKind::Directory => 1,
                    EntryKind::Symlink => 2,
                    EntryKind::Unknown => 3,
                },
            )
        })
        .collect();
    entries.sort_unstable();
    let mut fp = zel_util::Fingerprint::new();
    fp.add_bool(value.exists);
    for (name, kind) in entries {
        fp.add_str(name).add_u64(u64::from(kind));
    }
    fp.digest_and_reset().to_vec()
}

/// Computes the current fingerprint of a recorded dependency (restore-time validation).
pub trait FileStateProvider: Send + Sync {
    /// `None` if the state cannot be determined, which invalidates the dependent node.
    fn current_fingerprint(&self, dependency: &FileDependency) -> Option<Vec<u8>>;
}

/// [`FileStateProvider`] reading the real file system through the same functions Skyframe uses.
pub struct FileSystemStateProvider {
    relocator: PathRelocator,
    fs: Arc<dyn FileSystem>,
    file_state: FileStateFunction,
}

impl FileSystemStateProvider {
    pub fn new(fs: Arc<dyn FileSystem>, relocator: PathRelocator) -> Self {
        Self {
            relocator,
            file_state: FileStateFunction::new(Arc::clone(&fs)),
            fs,
        }
    }
}

impl FileStateProvider for FileSystemStateProvider {
    fn current_fingerprint(&self, dependency: &FileDependency) -> Option<Vec<u8>> {
        let path = self
            .relocator
            .resolve(dependency.root, &dependency.relative)?;
        match dependency.kind {
            DependencyKind::FileState => self
                .file_state
                .compute_state(&path)
                .ok()
                .map(|state| state.value_fingerprint()),
            DependencyKind::FileContent => {
                zel_rules::resolver::ProjectInput::read(self.fs.as_ref(), &path)
                    .ok()
                    .map(|input| input.fingerprint())
            }
            DependencyKind::DirectoryListing => {
                DirectoryListingStateFunction::compute_state(self.fs.as_ref(), &path)
                    .ok()
                    .map(|state| directory_listing_fingerprint(&state))
            }
        }
    }
}

/// Collects the file and directory observations reachable from the `PACKAGE_LOAD` nodes of
/// `packages` in a graph snapshot. Returns `None` when a package has no clean load node (the
/// analysis then depends on files this snapshot cannot vouch for, so the node must not be
/// uploaded).
pub fn collect_package_dependencies(
    graph: &HashMap<SkyKey, GraphSnapshotEntry>,
    packages: &[PackageIdentifier],
    relocator: &PathRelocator,
) -> Option<Vec<FileDependency>> {
    collect_package_dependencies_diagnosed(graph, packages, packages, relocator).ok()
}

/// Like [`collect_package_dependencies`], naming what is missing from `graph` on failure.
///
/// `required` packages must have a load node (they are what the analysis read); other `packages`
/// are the resolution environment and are validated only when they were actually loaded.
pub fn collect_package_dependencies_diagnosed(
    graph: &HashMap<SkyKey, GraphSnapshotEntry>,
    packages: &[PackageIdentifier],
    required: &[PackageIdentifier],
    relocator: &PathRelocator,
) -> std::result::Result<Vec<FileDependency>, String> {
    let mut pending: Vec<SkyKey> = Vec::new();
    for package in required {
        if !graph.contains_key(&SkyKey::PackageLoad(package.clone())) {
            return Err(format!(
                "package {} has no clean PackageLoad node (restored from the cache or failed)",
                package.package_fragment()
            ));
        }
    }
    for package in packages {
        let key = SkyKey::PackageLoad(package.clone());
        // A registered toolchain or platform package that was never loaded did not take part in
        // producing the result (resolution stops at the first match), so it needs no validation.
        // The caller checks the packages that must have been loaded.
        if graph.contains_key(&key) {
            pending.push(key);
        }
    }
    let mut visited: HashSet<SkyKey> = HashSet::new();
    let mut out = std::collections::BTreeSet::new();
    while let Some(key) = pending.pop() {
        if !visited.insert(key.clone()) {
            continue;
        }
        let entry = graph
            .get(&key)
            .ok_or_else(|| format!("{key:?} missing from the graph snapshot"))?;
        match &key {
            SkyKey::FileState(path) => {
                let state = entry
                    .value
                    .as_any()
                    .downcast_ref::<FileStateValue>()
                    .ok_or("FileState value has an unexpected type")?;
                out.insert(dependency(
                    relocator,
                    path,
                    DependencyKind::FileState,
                    state.value_fingerprint(),
                ));
            }
            SkyKey::DirectoryListingState(path) => {
                let state = entry
                    .value
                    .as_any()
                    .downcast_ref::<DirectoryListingStateValue>()
                    .ok_or("DirectoryListing value has an unexpected type")?;
                out.insert(dependency(
                    relocator,
                    path,
                    DependencyKind::DirectoryListing,
                    directory_listing_fingerprint(state),
                ));
            }
            _ => pending.extend(entry.direct_deps.iter().cloned()),
        }
    }
    std::result::Result::Ok(out.into_iter().collect())
}

fn dependency(
    relocator: &PathRelocator,
    path: &RootedPath,
    kind: DependencyKind,
    fingerprint: Vec<u8>,
) -> FileDependency {
    let (root, relative) = relocator.relocate(&path.as_path());
    FileDependency {
        root,
        relative,
        kind,
        fingerprint,
    }
}
