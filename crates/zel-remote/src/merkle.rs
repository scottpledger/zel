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

//! Merkle tree construction (`merkletree/MerkleTreeComputer.java`): turns a set of spawn inputs
//! into REAPI `Directory` protos whose children are sorted by name, with the input root digest and
//! the set of positive-size blobs needed in the CAS. Also the inverse (`Tree` flattening) and
//! `UploadManifest`-compatible output directory `Tree` construction.

use crate::digest::DigestFn;
use crate::reapi_client::WorkerBudget;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;
use zel_proto::reapi::*;

#[derive(Debug, Clone)]
pub enum InputKind {
    /// A regular file on the local file system (symlinks already resolved by the caller).
    File {
        local: PathBuf,
        executable: bool,
    },
    /// Inline file contents.
    Bytes {
        data: Vec<u8>,
        executable: bool,
    },
    /// A file known only by digest (a remote output that was never downloaded); the CAS is
    /// assumed to hold it already, so no blob source is recorded.
    Remote {
        digest: Digest,
        executable: bool,
    },
    /// An unresolved symlink artifact.
    Symlink {
        target: String,
    },
    EmptyDirectory,
}

#[derive(Debug, Clone)]
pub struct MerkleInput {
    /// Path relative to the input root, `/`-separated.
    pub path: String,
    pub kind: InputKind,
    /// Optional REAPI node properties (e.g. mtime / unix mode).
    pub node_properties: Option<NodeProperties>,
}

impl MerkleInput {
    pub fn file(path: &str, local: PathBuf, executable: bool) -> Self {
        Self {
            path: path.into(),
            kind: InputKind::File { local, executable },
            node_properties: None,
        }
    }
    pub fn bytes(path: &str, data: Vec<u8>, executable: bool) -> Self {
        Self {
            path: path.into(),
            kind: InputKind::Bytes { data, executable },
            node_properties: None,
        }
    }
    pub fn symlink(path: &str, target: &str) -> Self {
        Self {
            path: path.into(),
            kind: InputKind::Symlink {
                target: target.into(),
            },
            node_properties: None,
        }
    }
    pub fn empty_dir(path: &str) -> Self {
        Self {
            path: path.into(),
            kind: InputKind::EmptyDirectory,
            node_properties: None,
        }
    }
}

/// Where the bytes of a blob come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobSource {
    Bytes(Vec<u8>),
    File(PathBuf),
}

impl BlobSource {
    pub fn read(&self) -> io::Result<Vec<u8>> {
        match self {
            Self::Bytes(b) => Ok(b.clone()),
            Self::File(p) => std::fs::read(p),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MerkleTree {
    pub root_digest: Digest,
    pub root: Directory,
    /// All non-empty blobs (directories + files with `size_bytes > 0`) needed in the CAS.
    pub blobs: BTreeMap<Digest, BlobSource>,
    pub input_files: usize,
    pub input_bytes: i64,
    /// Directory inputs grafted in whole ([`MerkleTreeComputer::build_with_grafts`]): their
    /// blobs are held once for every tree that contains them, and read with [`Self::all_blobs`].
    pub shared: Vec<std::sync::Arc<BuiltSubtree>>,
}

/// The finished Merkle subtree of a directory input: built once, then grafted into every tree
/// that has the directory as an input (Bazel caches the tree of a `NestedSet` the same way).
#[derive(Debug)]
pub struct BuiltSubtree {
    digest: Digest,
    blobs: BTreeMap<Digest, BlobSource>,
    input_files: usize,
    /// File sizes plus the serialized size of every `Directory` of the subtree.
    input_bytes: i64,
    /// For a [`FileChunk`]: the files of its directory, sorted by name, and their total size.
    files: Vec<FileNode>,
    file_bytes: i64,
}

/// The files that spawns have directly in one directory, built into a subtree once and reused
/// by every spawn that lists exactly those files there (a toolchain's `include/` directory is an
/// input of every compile). Like a remembered walk it is forgotten when something is written at
/// or below the directory.
struct FileChunk {
    /// The directory, as the inputs spell it.
    rel: String,
    /// Its files by name, with whether each is executable.
    names: Vec<(String, bool)>,
    /// The subtree, or `None` when these files are better not reused (symlinks among them).
    built: Option<std::sync::Arc<BuiltSubtree>>,
}

/// Directories with fewer listed files are not worth remembering.
const MIN_CHUNK_FILES: usize = 16;

/// The files of one walk of a directory input, with the subtree built from them once asked for.
#[derive(Debug)]
pub struct WalkFiles {
    pub files: Vec<MerkleInput>,
    built: std::sync::OnceLock<Option<std::sync::Arc<BuiltSubtree>>>,
}

impl WalkFiles {
    pub fn new(files: Vec<MerkleInput>) -> Self {
        Self {
            files,
            built: std::sync::OnceLock::new(),
        }
    }
}

/// A directory input whose files are not listed among the plain inputs of a build.
pub struct Graft {
    /// Where the directory is, relative to the input root.
    pub rel: String,
    pub walk: std::sync::Arc<WalkFiles>,
}

impl MerkleTree {
    /// Every blob the tree needs: its own and those of the subtrees grafted into it.
    pub fn all_blobs(&self) -> BTreeMap<Digest, BlobSource> {
        let mut all = self.blobs.clone();
        for sub in &self.shared {
            all.extend(sub.blobs.iter().map(|(d, b)| (d.clone(), b.clone())));
        }
        all
    }

    /// A flat, sorted text listing of the input tree for debugging action keys
    /// (`F <path> <size> <hash> <x|->`, `S <path> -> <target>`, `D <path>`): the directory
    /// blobs of `self.blobs` are walked from the root. Directories whose blob is not held
    /// (an empty one) list no children.
    pub fn describe(&self) -> String {
        let mut by_hash: HashMap<&str, Directory> = HashMap::new();
        let all = self.all_blobs();
        for (d, src) in &all {
            if let BlobSource::Bytes(b) = src {
                if let Ok(dir) = <Directory as zel_proto::reapi::Message>::decode(b.as_slice()) {
                    by_hash.insert(d.hash.as_str(), dir);
                }
            }
        }
        // Node properties (e.g. `bazel_tool_input` from `--experimental_remote_mark_tool_inputs`)
        // are part of the input root digest, so they are listed after the node.
        fn props(p: &Option<NodeProperties>) -> String {
            let Some(p) = p else {
                return String::new();
            };
            use std::fmt::Write as _;
            let mut text = String::new();
            for prop in &p.properties {
                let _ = write!(text, " {}={}", prop.name, prop.value);
            }
            if let Some(m) = &p.mtime {
                let _ = write!(text, " mtime={m:?}");
            }
            if let Some(m) = &p.unix_mode {
                let _ = write!(text, " unix_mode={m:?}");
            }
            if text.is_empty() {
                text
            } else {
                format!(" |{text}")
            }
        }
        fn walk(
            dir: &Directory,
            prefix: &str,
            by: &HashMap<&str, Directory>,
            out: &mut Vec<String>,
        ) {
            let join = |n: &str| {
                if prefix.is_empty() {
                    n.to_string()
                } else {
                    format!("{prefix}/{n}")
                }
            };
            for f in &dir.files {
                let (hash, size) = f
                    .digest
                    .as_ref()
                    .map(|d| (d.hash.as_str(), d.size_bytes))
                    .unwrap_or(("-", 0));
                out.push(format!(
                    "F {} {} {} {}{}",
                    join(&f.name),
                    size,
                    hash,
                    if f.is_executable { "x" } else { "-" },
                    props(&f.node_properties)
                ));
            }
            for l in &dir.symlinks {
                out.push(format!(
                    "S {} -> {}{}",
                    join(&l.name),
                    l.target,
                    props(&l.node_properties)
                ));
            }
            for d in &dir.directories {
                let p = join(&d.name);
                out.push(format!("D {p}"));
                if let Some(child) = d.digest.as_ref().and_then(|dd| by.get(dd.hash.as_str())) {
                    walk(child, &p, by, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root, "", &by_hash, &mut out);
        out.sort();
        let mut text = out.join("\n");
        text.push('\n');
        text
    }
}

#[derive(Default)]
struct DirBuilder {
    dirs: BTreeMap<String, DirBuilder>,
    files: BTreeMap<String, FileNode>,
    symlinks: BTreeMap<String, SymlinkNode>,
    grafts: BTreeMap<String, std::sync::Arc<BuiltSubtree>>,
    /// The directory's file inputs, built before ([`FileChunk`]).
    chunk: Option<std::sync::Arc<BuiltSubtree>>,
}

impl DirBuilder {
    /// Whether `name` is taken here by something that is not a directory.
    fn has_non_dir(&self, name: &str) -> bool {
        self.files.contains_key(name)
            || self.symlinks.contains_key(name)
            || self.grafts.contains_key(name)
            || self.chunk_has(name)
    }

    /// Whether `name` is taken here by anything.
    fn has_name(&self, name: &str) -> bool {
        self.has_non_dir(name) || self.dirs.contains_key(name)
    }

    fn chunk_has(&self, name: &str) -> bool {
        self.chunk.as_ref().is_some_and(|c| {
            c.files
                .binary_search_by(|f| f.name.as_str().cmp(name))
                .is_ok()
        })
    }
}

/// Computes Merkle trees, caching file digests by `(path, size, mtime)`.
pub struct MerkleTreeComputer {
    pub digest_fn: DigestFn,
    cache: ShardedMutexMap<FileKey, Digest>,
    /// Files being hashed right now: concurrent requests for one file wait for the first.
    in_flight: ShardedMutexMap<FileKey, std::sync::Arc<Mutex<()>>>,
    /// Digests of files already read by this computer, trusted without looking at the file again
    /// (Bazel stats an input once per build, `SingleBuildFileCache`). One computer serves one
    /// command; the files a spawn writes are forgotten when it ends ([`Self::forget_under`]).
    trusted: ShardedTrusted,
    /// Expansions of directory inputs (their files, with the executable bit), by directory.
    dir_inputs: std::sync::RwLock<std::collections::BTreeMap<String, DirWalk>>,
    /// Built file lists of directories, by real directory.
    file_chunks: std::sync::RwLock<std::collections::BTreeMap<String, Vec<FileChunk>>>,
    /// Where a path really is (see [`Self::real_key`]).
    real_paths: ShardedPaths,
}

/// A fast hasher for the path-keyed maps looked up once per input of every spawn (the standard
/// one is built to resist attackers, which these keys are not).
#[derive(Default, Clone, Copy)]
struct FxHasher(u64);

impl FxHasher {
    fn add(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl std::hash::Hasher for FxHasher {
    fn write(&mut self, mut bytes: &[u8]) {
        while let Some((head, rest)) = bytes.split_first_chunk::<8>() {
            self.add(u64::from_le_bytes(*head));
            bytes = rest;
        }
        if !bytes.is_empty() {
            let mut buf = [0u8; 8];
            buf[..bytes.len()].copy_from_slice(bytes);
            self.add(u64::from_le_bytes(buf) ^ ((bytes.len() as u64) << 56));
        }
    }

    fn write_u8(&mut self, b: u8) {
        self.add(u64::from(b));
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

type FxMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<FxHasher>>;

/// Digests of the files read so far, by real path. Looked up by hash; the sorted index serves
/// the removal of everything below a path a spawn wrote.
#[derive(Default)]
struct Trusted {
    /// The digest, and whether the file was a regular file (not a link) when it was read.
    by_key: FxMap<String, (Digest, bool)>,
    index: std::collections::BTreeSet<String>,
}

impl Trusted {
    /// Whether `key` was read as a regular file, not through a link.
    fn is_plain(&self, key: &str) -> bool {
        self.by_key.get(key).is_some_and(|(_, plain)| *plain)
    }

    fn insert(&mut self, key: String, digest: Digest, plain: bool) {
        if self.by_key.insert(key.clone(), (digest, plain)).is_none() {
            self.index.insert(key);
        }
    }

    /// Whether `path` or anything below it is remembered.
    fn has_under(&self, path: &str) -> bool {
        self.index
            .range::<str, _>((std::ops::Bound::Included(path), std::ops::Bound::Unbounded))
            .next()
            .is_some_and(|k| k.starts_with(path))
    }

    /// Forgets `path` and everything below it.
    fn purge(&mut self, path: &str) {
        let doomed: Vec<String> = self
            .index
            .range::<str, _>((std::ops::Bound::Included(path), std::ops::Bound::Unbounded))
            .take_while(|k| k.starts_with(path))
            .cloned()
            .collect();
        for k in doomed {
            self.index.remove(&k);
            self.by_key.remove(&k);
        }
    }
}

/// How many independent locks a map read by every spawn is split over: inputs are looked up by
/// many threads at once and new ones written as they are met, so a single lock makes them queue.
const SHARDS: usize = 64;

fn shard_of(key: &str) -> usize {
    use std::hash::BuildHasher;
    // Bits the maps use neither for the bucket (the low ones) nor for the control byte (the top
    // seven), so that the keys of one shard still spread over all of its buckets.
    ((std::hash::BuildHasherDefault::<FxHasher>::default().hash_one(key) >> 51) as usize) % SHARDS
}

/// A map behind several locks, by the hash of the key.
struct ShardedMutexMap<K, V> {
    shards: Box<[Mutex<HashMap<K, V>>]>,
}

impl<K, V> Default for ShardedMutexMap<K, V> {
    fn default() -> Self {
        Self {
            shards: (0..SHARDS).map(|_| Mutex::default()).collect(),
        }
    }
}

impl<K: std::hash::Hash + Eq, V> ShardedMutexMap<K, V> {
    /// The locked shard that holds `key`.
    fn lock(&self, key: &K) -> std::sync::MutexGuard<'_, HashMap<K, V>> {
        use std::hash::BuildHasher;
        let h = std::hash::BuildHasherDefault::<FxHasher>::default().hash_one(key);
        self.shards[((h >> 51) as usize) % SHARDS].lock().unwrap()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.shards.iter().all(|s| s.lock().unwrap().is_empty())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.shards.iter().map(|s| s.lock().unwrap().len()).sum()
    }
}

/// The real-path memo, split over several locks by spelling.
struct ShardedPaths {
    shards: Box<[std::sync::RwLock<FxMap<String, String>>]>,
}

impl Default for ShardedPaths {
    fn default() -> Self {
        Self {
            shards: (0..SHARDS).map(|_| Default::default()).collect(),
        }
    }
}

impl ShardedPaths {
    fn get(&self, spelled: &str) -> Option<String> {
        self.shards[shard_of(spelled)]
            .read()
            .unwrap()
            .get(spelled)
            .cloned()
    }

    fn insert(&self, spelled: String, real: String) {
        self.shards[shard_of(&spelled)]
            .write()
            .unwrap()
            .insert(spelled, real);
    }

    fn remove(&self, spelled: &str) {
        let shard = &self.shards[shard_of(spelled)];
        if shard.read().unwrap().contains_key(spelled) {
            shard.write().unwrap().remove(spelled);
        }
    }
}

/// The digests of the files read, split over several locks by real path.
struct ShardedTrusted {
    shards: Box<[std::sync::RwLock<Trusted>]>,
}

impl Default for ShardedTrusted {
    fn default() -> Self {
        Self {
            shards: (0..SHARDS).map(|_| Default::default()).collect(),
        }
    }
}

impl ShardedTrusted {
    fn get(&self, key: &str) -> Option<(Digest, bool)> {
        self.shards[shard_of(key)]
            .read()
            .unwrap()
            .by_key
            .get(key)
            .cloned()
    }

    fn contains(&self, key: &str) -> bool {
        self.shards[shard_of(key)]
            .read()
            .unwrap()
            .by_key
            .contains_key(key)
    }

    fn is_plain(&self, key: &str) -> bool {
        self.shards[shard_of(key)].read().unwrap().is_plain(key)
    }

    fn set_plain(&self, key: &str) {
        if let Some(e) = self.shards[shard_of(key)]
            .write()
            .unwrap()
            .by_key
            .get_mut(key)
        {
            e.1 = true;
        }
    }

    fn insert(&self, key: String, digest: Digest, plain: bool) {
        self.shards[shard_of(&key)]
            .write()
            .unwrap()
            .insert(key, digest, plain);
    }

    /// Forgets `path` and everything below it (which is spread over every shard).
    fn purge(&self, path: &str) {
        for s in &self.shards {
            // Most writes are of files never read as inputs: look under the read lock first.
            if s.read().unwrap().has_under(path) {
                s.write().unwrap().purge(path);
            }
        }
    }
}

type FileKey = (PathBuf, u64, u128);

/// What a walk of a directory found, the path (relative to the exec root) it was found under, and
/// where the links it met lead (a spawn writing there changes what the walk would find).
type DirWalk = (String, std::sync::Arc<WalkFiles>, Vec<String>);

/// The spelling under which a path is remembered: `/` separators on every platform, so what a
/// spawn wrote (joined with `/`) matches the paths found by walking a directory.
fn memo_key(path: &Path) -> Option<String> {
    let p = path.to_str()?;
    Some(if cfg!(windows) {
        p.replace('\\', "/")
    } else {
        p.to_string()
    })
}

/// Whether the file or directory with this (not followed) `meta` is no link; on Windows a
/// junction is one too, which the metadata alone does not always say.
fn is_not_a_link(meta: &std::fs::Metadata, path: &Path) -> bool {
    !meta.file_type().is_symlink() && (cfg!(not(windows)) || !zel_vfs::is_junction_or_symlink(path))
}

/// `dir` and a name below it, with one separator (a root already ends in one).
fn join_key(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

impl MerkleTreeComputer {
    pub fn new(digest_fn: DigestFn) -> Self {
        Self {
            digest_fn,
            cache: ShardedMutexMap::default(),
            in_flight: ShardedMutexMap::default(),
            trusted: Default::default(),
            dir_inputs: Default::default(),
            file_chunks: Default::default(),
            real_paths: Default::default(),
        }
    }

    /// The spelling under which `path` is remembered: where it really is, so that every way of
    /// reaching a file (through links, `..`, or another input directory) is one entry and what a
    /// spawn wrote is forgotten however it is reached. Looked up once per path per command.
    fn real_key(&self, path: &Path) -> Option<String> {
        // Without a path conversion to make, the spelling is looked up as it is.
        if !cfg!(windows) {
            if let Some(k) = self.real_paths.get(path.to_str()?) {
                return Some(k);
            }
        }
        let spelled = memo_key(path)?;
        if let Some(k) = self.real_paths.get(&spelled) {
            return Some(k);
        }
        // A name inside a directory whose real place is known is at that place plus the name,
        // unless it is itself a link: one `lstat` instead of resolving every component.
        let from_parent = path
            .parent()
            .zip(path.file_name().and_then(|n| n.to_str()))
            .filter(|(_, name)| !matches!(*name, "." | ".."))
            .and_then(|(parent, name)| {
                let dir = self.real_key(parent)?;
                let meta = std::fs::symlink_metadata(path).ok()?;
                is_not_a_link(&meta, path).then(|| join_key(&dir, name))
            });
        let real = match from_parent {
            Some(k) => k,
            None => memo_key(&std::fs::canonicalize(path).ok()?)?,
        };
        self.real_paths.insert(spelled, real.clone());
        Some(real)
    }

    /// Whether this computer already read `path` as a regular file.
    pub fn is_trusted_file(&self, path: &Path) -> bool {
        self.real_key(path)
            .is_some_and(|k| self.trusted.contains(&k))
    }

    /// The files found under directory `dir` the last time it was walked, if it was and nothing
    /// that could change them has run since.
    pub fn cached_dir_files(&self, dir: &Path, rel: &str) -> Option<std::sync::Arc<WalkFiles>> {
        let k = self.real_key(dir)?;
        let map = self.dir_inputs.read().unwrap();
        // The inputs carry the path they were found under; another spelling of the same
        // directory is walked again.
        map.get(&k)
            .filter(|(r, _, _)| r == rel)
            .map(|(_, files, _)| files.clone())
    }

    /// Remembers the walk of `dir`; `link_targets` are the real paths its links lead to (what a
    /// link leads to can change without the directory changing, so a write there forgets it).
    pub fn remember_dir_files(
        &self,
        dir: &Path,
        rel: &str,
        files: Vec<MerkleInput>,
        link_targets: Vec<String>,
    ) {
        if let Some(k) = self.real_key(dir) {
            self.dir_inputs.write().unwrap().insert(
                k,
                (
                    rel.to_string(),
                    std::sync::Arc::new(WalkFiles::new(files)),
                    link_targets,
                ),
            );
        }
    }

    /// Forgets what is known about `path` (a file or directory a spawn wrote) and everything
    /// below it, and about the directories that contain it.
    pub fn forget_under(&self, path: &Path) {
        // Keys are paths with `/` separators, so a prefix of the string covers everything below
        // (and, harmlessly, siblings that share the spelling).
        // Whether `purge` would remove anything: looked at under the read lock, so that the
        // many spawns writing files nobody read as inputs never block the readers.
        fn affects<V>(
            map: &std::collections::BTreeMap<String, V>,
            path: &str,
            ancestors: bool,
        ) -> bool {
            map.range::<str, _>((std::ops::Bound::Included(path), std::ops::Bound::Unbounded))
                .next()
                .is_some_and(|(k, _)| k.starts_with(path))
                || (ancestors
                    && path
                        .match_indices('/')
                        .any(|(i, _)| map.contains_key(&path[..i])))
        }
        fn purge<V>(map: &mut std::collections::BTreeMap<String, V>, path: &str, ancestors: bool) {
            let doomed: Vec<String> = map
                .range::<String, _>(path.to_string()..)
                .take_while(|(k, _)| k.starts_with(path))
                .map(|(k, _)| k.clone())
                .collect();
            for k in doomed {
                map.remove(&k);
            }
            if ancestors {
                for (i, _) in path.match_indices('/') {
                    map.remove(&path[..i]);
                }
            }
        }
        // What was remembered about where the written path is may no longer hold (a file
        // replaced by a link).
        if let Some(spelled) = memo_key(path) {
            self.real_paths.remove(&spelled);
        }
        // The written path itself may be a link (an output symlink), so only its directory is
        // resolved.
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return;
        };
        let (Some(dir), Some(name)) = (self.real_key(parent), name.to_str()) else {
            return;
        };
        let mut spellings = vec![join_key(&dir, name)];
        // Keys built from a parent can keep the spelling a path was declared with (case, short
        // names), while links are recorded fully resolved: forget that spelling too.
        if let Some(full) = std::fs::canonicalize(parent)
            .ok()
            .and_then(|c| memo_key(&c))
            .map(|c| join_key(&c, name))
        {
            if !spellings.contains(&full) {
                spellings.push(full);
            }
        }
        // On a case-insensitive filesystem the name as declared can differ from the one found on
        // disk (and used in the keys): a file that exists and is not a link has a resolved
        // spelling of its own.
        if std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink()) {
            if let Some(real) = std::fs::canonicalize(path).ok().and_then(|c| memo_key(&c)) {
                if !spellings.contains(&real) {
                    spellings.push(real);
                }
            }
        }
        for p in spellings {
            self.trusted.purge(&p);
            if affects(&self.file_chunks.read().unwrap(), &p, true) {
                purge(&mut self.file_chunks.write().unwrap(), &p, true);
            }
            // Walks whose links lead to, into, or around what was written.
            let through_link = |targets: &Vec<String>| {
                targets
                    .iter()
                    .any(|t| t.starts_with(p.as_str()) || p.starts_with(t.as_str()))
            };
            let touched = {
                let walks = self.dir_inputs.read().unwrap();
                affects(&walks, &p, true) || walks.values().any(|(_, _, t)| through_link(t))
            };
            if touched {
                let mut walks = self.dir_inputs.write().unwrap();
                purge(&mut walks, &p, true);
                walks.retain(|_, (_, _, targets)| !through_link(targets));
            }
        }
    }

    fn file_digest(&self, path: &PathBuf) -> io::Result<Digest> {
        let key = self.real_key(path);
        if let Some((k, (d, plain))) = key
            .as_ref()
            .and_then(|k| self.trusted.get(k).map(|e| (k, e)))
        {
            // The entry may have been made by reading a link that leads here: this path itself
            // can be the plain file.
            if !plain
                && std::fs::symlink_metadata(path)
                    .is_ok_and(|m| m.is_file() && is_not_a_link(&m, path))
            {
                self.trusted.set_plain(k);
            }
            return Ok(d);
        }
        let d = self.file_digest_checked(path)?;
        if let Some(k) = key {
            // Looked at once per file read, so that building a chunk need not look again.
            let plain = std::fs::symlink_metadata(path)
                .is_ok_and(|m| m.is_file() && is_not_a_link(&m, path));
            self.trusted.insert(k, d.clone(), plain);
        }
        Ok(d)
    }

    fn file_digest_checked(&self, path: &PathBuf) -> io::Result<Digest> {
        let md = std::fs::metadata(path)?;
        let mtime = md
            .modified()
            .ok()
            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let key = (path.clone(), md.len(), mtime);
        if let Some(d) = self.cache.lock(&key).get(&key) {
            return Ok(d.clone());
        }
        // Actions that share an input (a tool binary, say) are built on many threads at once;
        // without this each of them hashed the same 150 MB file (38 times in one OpenROAD build,
        // 16 at a time).
        let gate = std::sync::Arc::clone(self.in_flight.lock(&key).entry(key.clone()).or_default());
        let held = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cached = self.cache.lock(&key).get(&key).cloned();
        let result = match cached {
            Some(d) => Ok(d),
            None => self.digest_fn.digest_file(path).inspect(|d| {
                self.cache.lock(&key).insert(key.clone(), d.clone());
            }),
        };
        // Releasing our reference under the map's lock makes "nobody else has the gate" exact:
        // whoever drops last finds only the map's reference and removes the entry.
        let mut flights = self.in_flight.lock(&key);
        drop(held);
        drop(gate);
        if flights
            .get(&key)
            .is_some_and(|g| std::sync::Arc::strong_count(g) == 1)
        {
            flights.remove(&key);
        }
        drop(flights);
        result
    }

    /// Digests local file inputs on a CPU-sized pool so the (sequential) tree assembly only hits
    /// the digest cache; Bazel's `MerkleTreeComputer` hashes subtrees on a pool of
    /// `availableProcessors()` threads. Errors are left for the sequential pass to report.
    fn prime_file_digests(&self, inputs: &[&MerkleInput]) {
        const MIN_PARALLEL_FILES: usize = 8;
        let files: Vec<&PathBuf> = inputs
            .iter()
            .filter_map(|i| match &i.kind {
                InputKind::File { local, .. } if !self.is_trusted_file(local) => Some(local),
                _ => None,
            })
            .collect();
        if files.len() < MIN_PARALLEL_FILES {
            return;
        }
        // Helper threads come from a process-wide, CPU-sized budget so that concurrent builds
        // do not oversubscribe the machine; the calling thread always participates.
        static BUDGET: std::sync::OnceLock<WorkerBudget> = std::sync::OnceLock::new();
        let budget = BUDGET.get_or_init(|| {
            WorkerBudget::new(
                std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
            )
        });
        let grant = budget.grant_up_to(files.len() - 1);
        let helpers = grant.helpers;
        if helpers == 0 {
            return;
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let work = || loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(path) = files.get(i) else { break };
            let _ = self.file_digest(path);
        };
        std::thread::scope(|s| {
            for _ in 0..helpers {
                let _ = std::thread::Builder::new().spawn_scoped(s, work);
            }
            work();
        });
    }

    pub fn build(&self, inputs: &[MerkleInput]) -> io::Result<MerkleTree> {
        self.build_with_grafts(inputs, &[])
    }

    /// Like [`Self::build`], with directory inputs given as grafts: each is built into a subtree
    /// once (while the walk it came from is remembered) and added to every tree by its digest,
    /// instead of its files being inserted one by one again. A graft that meets another input
    /// is expanded into plain inputs. Files listed in numbers under one directory are likewise
    /// reused as a built chunk.
    pub fn build_with_grafts(
        &self,
        inputs: &[MerkleInput],
        grafts: &[Graft],
    ) -> io::Result<MerkleTree> {
        let subtrees: Vec<Option<std::sync::Arc<BuiltSubtree>>> =
            grafts.iter().map(|g| self.built_subtree(g)).collect();
        let usable: Vec<(&Graft, std::sync::Arc<BuiltSubtree>)> = grafts
            .iter()
            .zip(&subtrees)
            .filter_map(|(g, s)| s.clone().map(|s| (g, s)))
            .collect();
        let leftover: Vec<&MerkleInput> = grafts
            .iter()
            .zip(&subtrees)
            .filter(|(_, s)| s.is_none())
            .flat_map(|(g, _)| g.walk.files.iter())
            .collect();
        let mut plain: Vec<&MerkleInput> = inputs.iter().collect();
        plain.extend(leftover);
        let (rest, chunks) = self.split_into_chunks(&plain);
        match self.build_inner(&rest, &chunks, &usable) {
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                // A graft or chunk met another input: build everything from the files.
                let mut all: Vec<&MerkleInput> = inputs.iter().collect();
                for g in grafts {
                    all.extend(g.walk.files.iter());
                }
                self.build_inner(&all, &[], &[])
            }
            other => other,
        }
    }

    /// Sets apart the file inputs that sit in directories with many of them, as the built chunk
    /// of each such directory (made now if there is none), and returns the other inputs.
    fn split_into_chunks<'a>(
        &self,
        inputs: &[&'a MerkleInput],
    ) -> (
        Vec<&'a MerkleInput>,
        Vec<(String, std::sync::Arc<BuiltSubtree>)>,
    ) {
        if inputs.len() < MIN_CHUNK_FILES {
            return (inputs.to_vec(), Vec::new());
        }
        // The file inputs by directory (the path as spelled, up to its last `/`).
        let mut by_dir: FxMap<&str, Vec<usize>> = FxMap::default();
        for (i, inp) in inputs.iter().enumerate() {
            if matches!(inp.kind, InputKind::File { .. }) && inp.node_properties.is_none() {
                if let Some((dir, name)) = inp.path.rsplit_once('/') {
                    if !name.is_empty() && name != "." && name != ".." {
                        by_dir.entry(dir).or_default().push(i);
                    }
                }
            }
        }
        let mut taken = vec![false; inputs.len()];
        let mut chunks = Vec::new();
        for (dir, idx) in by_dir {
            let clean = !dir.is_empty()
                && dir
                    .split('/')
                    .all(|c| !c.is_empty() && c != "." && c != "..");
            if idx.len() < MIN_CHUNK_FILES || !clean {
                continue;
            }
            let mut names: Vec<(&str, bool, usize)> = idx
                .iter()
                .map(|&i| {
                    let inp = inputs[i];
                    let exec = matches!(
                        inp.kind,
                        InputKind::File {
                            executable: true,
                            ..
                        }
                    );
                    (inp.path.rsplit_once('/').map_or("", |(_, n)| n), exec, i)
                })
                .collect();
            names.sort_unstable_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(&b.1)));
            let InputKind::File { local, .. } = &inputs[names[0].2].kind else {
                continue;
            };
            // The files must all be in one real directory (inputs can be renamed on the way
            // in), which is what a write is matched against.
            let parent = local.parent();
            if names.iter().any(|n| {
                !matches!(&inputs[n.2].kind, InputKind::File { local: l, .. } if l.parent() == parent)
            }) {
                continue;
            }
            let Some(key) = parent.and_then(|d| self.real_key(d)) else {
                continue;
            };
            let cached = self.file_chunks.read().unwrap().get(&key).and_then(|v| {
                v.iter()
                    .find(|c| {
                        c.rel == dir
                            && c.names.len() == names.len()
                            && c.names
                                .iter()
                                .zip(&names)
                                .all(|(a, b)| a.0 == b.0 && a.1 == b.1)
                    })
                    .map(|c| c.built.clone())
            });
            let built = match cached {
                Some(b) => b,
                None => {
                    let group: Vec<&MerkleInput> = names.iter().map(|n| inputs[n.2]).collect();
                    let skip = dir.split('/').count();
                    let b = self.build_chunk(&group, skip, &key);
                    // Spawns list different subsets of a directory's files: a few are kept.
                    const CHUNKS_PER_DIRECTORY: usize = 8;
                    let mut map = self.file_chunks.write().unwrap();
                    let list = map.entry(key).or_default();
                    if list.len() >= CHUNKS_PER_DIRECTORY {
                        list.remove(0);
                    }
                    list.push(FileChunk {
                        rel: dir.to_string(),
                        names: names.iter().map(|n| (n.0.to_string(), n.1)).collect(),
                        built: b.clone(),
                    });
                    b
                }
            };
            let Some(built) = built else { continue };
            for n in &names {
                taken[n.2] = true;
            }
            chunks.push((dir.to_string(), built));
        }
        if chunks.is_empty() {
            return (inputs.to_vec(), chunks);
        }
        let rest = inputs
            .iter()
            .zip(&taken)
            .filter(|(_, t)| !**t)
            .map(|(i, _)| *i)
            .collect();
        (rest, chunks)
    }

    /// The subtree of the files `group` has directly in a directory whose path has `skip`
    /// components.
    fn build_chunk(
        &self,
        group: &[&MerkleInput],
        skip: usize,
        dir_key: &str,
    ) -> Option<std::sync::Arc<BuiltSubtree>> {
        self.prime_file_digests(group);
        // A file that is a link has a digest that depends on where it leads, which a write
        // under this directory does not say: such files are not reused. Each was looked at
        // when it was read (and is read again after a write to it).
        for inp in group {
            let InputKind::File { local, .. } = &inp.kind else {
                return None;
            };
            let name = inp.path.rsplit_once('/').map_or("", |(_, n)| n);
            if self.file_digest(local).is_err() {
                return None;
            }
            let key = self.real_key(local)?;
            if key != join_key(dir_key, name) || !self.trusted.is_plain(&key) {
                return None;
            }
        }
        let mut root = DirBuilder::default();
        let mut blobs = BTreeMap::new();
        let (mut input_files, mut input_bytes) = (0usize, 0i64);
        self.add_inputs(
            &mut root,
            &mut blobs,
            &mut input_files,
            &mut input_bytes,
            group,
            skip,
        )
        .ok()?;
        if !root.dirs.is_empty() || !root.symlinks.is_empty() || root.files.is_empty() {
            return None;
        }
        let file_bytes = input_bytes;
        let (dir, digest) = self.finish(&root, &mut blobs, &mut input_bytes);
        Some(std::sync::Arc::new(BuiltSubtree {
            digest,
            blobs,
            input_files,
            input_bytes,
            files: dir.files,
            file_bytes,
        }))
    }

    /// The subtree of a directory input, built on first use.
    fn built_subtree(&self, g: &Graft) -> Option<std::sync::Arc<BuiltSubtree>> {
        g.walk
            .built
            .get_or_init(|| {
                let skip = g
                    .rel
                    .split('/')
                    .filter(|s| !s.is_empty() && *s != ".")
                    .count();
                let prefix = format!("{}/", g.rel);
                if skip == 0
                    || g.walk.files.is_empty()
                    || g.walk.files.iter().any(|f| !f.path.starts_with(&prefix))
                {
                    return None;
                }
                let files: Vec<&MerkleInput> = g.walk.files.iter().collect();
                self.prime_file_digests(&files);
                let mut root = DirBuilder::default();
                let mut blobs = BTreeMap::new();
                let (mut input_files, mut input_bytes) = (0usize, 0i64);
                self.add_inputs(
                    &mut root,
                    &mut blobs,
                    &mut input_files,
                    &mut input_bytes,
                    &files,
                    skip,
                )
                .ok()?;
                let (_, digest) = self.finish(&root, &mut blobs, &mut input_bytes);
                Some(std::sync::Arc::new(BuiltSubtree {
                    digest,
                    blobs,
                    input_files,
                    input_bytes,
                    files: Vec::new(),
                    file_bytes: 0,
                }))
            })
            .clone()
    }

    fn build_inner(
        &self,
        inputs: &[&MerkleInput],
        chunks: &[(String, std::sync::Arc<BuiltSubtree>)],
        grafts: &[(&Graft, std::sync::Arc<BuiltSubtree>)],
    ) -> io::Result<MerkleTree> {
        if inputs.is_empty() && grafts.is_empty() && chunks.is_empty() {
            return Ok(MerkleTree {
                root_digest: self.digest_fn.digest(b""),
                root: Directory::default(),
                blobs: BTreeMap::new(),
                input_files: 0,
                input_bytes: 0,
                shared: Vec::new(),
            });
        }
        self.prime_file_digests(inputs);
        let mut root = DirBuilder::default();
        let mut blobs: BTreeMap<Digest, BlobSource> = BTreeMap::new();
        let mut input_files = 0usize;
        let mut input_bytes = 0i64;
        self.add_inputs(
            &mut root,
            &mut blobs,
            &mut input_files,
            &mut input_bytes,
            inputs,
            0,
        )?;
        fn conflict() -> io::Error {
            io::Error::new(io::ErrorKind::Unsupported, "graft meets another input")
        }
        // Walks to the directory holding `rel` (made if need be) and names the last component.
        fn dir_at<'r>(
            root: &'r mut DirBuilder,
            rel: &str,
        ) -> io::Result<(&'r mut DirBuilder, String)> {
            let segs: Vec<&str> = rel
                .split('/')
                .filter(|s| !s.is_empty() && *s != ".")
                .collect();
            let Some((name, parents)) = segs.split_last() else {
                return Err(conflict());
            };
            let mut cur = root;
            for p in parents {
                if cur.has_non_dir(p) {
                    return Err(conflict());
                }
                cur = cur.dirs.entry((*p).to_string()).or_default();
            }
            Ok((cur, (*name).to_string()))
        }
        let mut shared = Vec::with_capacity(grafts.len() + chunks.len());
        for (rel, sub) in chunks {
            let (parent, name) = dir_at(&mut root, rel)?;
            if parent.has_non_dir(&name) {
                return Err(conflict());
            }
            let dir = parent.dirs.entry(name).or_default();
            if dir.chunk.is_some() {
                return Err(conflict());
            }
            // Nothing already in the directory may share a name with the chunk's files.
            if sub.files.iter().any(|f| dir.has_name(&f.name)) {
                return Err(conflict());
            }
            dir.chunk = Some(sub.clone());
            input_files += sub.input_files;
            input_bytes += sub.file_bytes;
            shared.push(sub.clone());
        }
        for (g, sub) in grafts {
            let (cur, name) = dir_at(&mut root, &g.rel)?;
            if cur.has_name(&name) {
                return Err(conflict());
            }
            cur.grafts.insert(name, sub.clone());
            input_files += sub.input_files;
            input_bytes += sub.input_bytes;
            shared.push(sub.clone());
        }
        // `inputBytes` also covers the serialized size of every `Directory` proto.
        let (root_dir, root_digest) = self.finish(&root, &mut blobs, &mut input_bytes);
        Ok(MerkleTree {
            root_digest,
            root: root_dir,
            blobs,
            input_files,
            input_bytes,
            shared,
        })
    }

    /// Adds `inputs` to `root`, ignoring the first `skip` components of each path.
    fn add_inputs(
        &self,
        root: &mut DirBuilder,
        blobs: &mut BTreeMap<Digest, BlobSource>,
        input_files: &mut usize,
        input_bytes: &mut i64,
        inputs: &[&MerkleInput],
        skip: usize,
    ) -> io::Result<()> {
        let bad = |m: String| io::Error::new(io::ErrorKind::InvalidInput, m);

        let mut segs: Vec<&str> = Vec::new();
        for inp in inputs.iter().copied() {
            segs.clear();
            segs.extend(inp.path.split('/').filter(|s| !s.is_empty() && *s != "."));
            if skip > 0 {
                segs.drain(..skip.min(segs.len()));
            }
            if segs.is_empty() {
                if matches!(inp.kind, InputKind::EmptyDirectory) {
                    continue;
                }
                return Err(bad(format!("empty input path for {:?}", inp.kind)));
            }
            if segs.contains(&"..") {
                return Err(bad(format!(
                    "input path escapes the input root: {}",
                    inp.path
                )));
            }
            let (name, parents) = segs.split_last().unwrap();
            let mut cur = &mut *root;
            for p in parents {
                // A name that is a directory here is neither a file nor a graft.
                if !cur.dirs.contains_key(*p) {
                    if cur.files.contains_key(*p)
                        || cur.symlinks.contains_key(*p)
                        || cur.grafts.contains_key(*p)
                    {
                        return Err(bad(format!("{} is both a file and a directory", inp.path)));
                    }
                    cur.dirs.insert((*p).to_string(), DirBuilder::default());
                }
                cur = cur.dirs.get_mut(*p).expect("just checked");
            }
            let name = name.to_string();
            match &inp.kind {
                InputKind::EmptyDirectory => {
                    if cur.files.contains_key(&name) || cur.symlinks.contains_key(&name) {
                        return Err(bad(format!("{} is both a file and a directory", inp.path)));
                    }
                    cur.dirs.entry(name).or_default();
                }
                InputKind::Symlink { target } => {
                    let node = SymlinkNode {
                        name: name.clone(),
                        target: target.clone(),
                        node_properties: inp.node_properties.clone(),
                    };
                    if let Some(old) = cur.symlinks.get(&name) {
                        if *old != node {
                            return Err(bad(format!("conflicting symlink inputs at {}", inp.path)));
                        }
                    } else {
                        // `MerkleTreeComputer`: symlinks count as input files (no bytes).
                        *input_files += 1;
                    }
                    if cur.dirs.contains_key(&name) || cur.files.contains_key(&name) {
                        return Err(bad(format!("conflicting inputs at {}", inp.path)));
                    }
                    cur.symlinks.insert(name, node);
                }
                InputKind::File { .. } | InputKind::Bytes { .. } | InputKind::Remote { .. } => {
                    let (digest, exec, src) = match &inp.kind {
                        InputKind::Remote { digest, executable } => {
                            (digest.clone(), *executable, None)
                        }
                        InputKind::File { local, executable } => {
                            let d = self.file_digest(local).map_err(|e| {
                                io::Error::new(e.kind(), format!("{}: {e}", local.display()))
                            })?;
                            (d, *executable, Some(BlobSource::File(local.clone())))
                        }
                        InputKind::Bytes { data, executable } => (
                            self.digest_fn.digest(data),
                            *executable,
                            Some(BlobSource::Bytes(data.clone())),
                        ),
                        _ => unreachable!(),
                    };
                    let node = FileNode {
                        name: name.clone(),
                        digest: Some(digest.clone()),
                        is_executable: exec,
                        node_properties: inp.node_properties.clone(),
                    };
                    if let Some(old) = cur.files.get(&name) {
                        if *old != node {
                            return Err(bad(format!("conflicting file inputs at {}", inp.path)));
                        }
                    } else {
                        *input_files += 1;
                        *input_bytes += digest.size_bytes;
                    }
                    if cur.dirs.contains_key(&name) || cur.symlinks.contains_key(&name) {
                        return Err(bad(format!("conflicting inputs at {}", inp.path)));
                    }
                    // Empty blobs (size 0) are implicitly present in every REAPI CAS and are
                    // omitted from `MerkleTree.blobs` (matching Bazel's MerkleTreeComputer).
                    if digest.size_bytes > 0 {
                        if let Some(src) = src {
                            blobs.entry(digest).or_insert(src);
                        }
                    }
                    cur.files.insert(name, node);
                }
            }
        }
        Ok(())
    }

    fn finish(
        &self,
        b: &DirBuilder,
        blobs: &mut BTreeMap<Digest, BlobSource>,
        dir_bytes: &mut i64,
    ) -> (Directory, Digest) {
        // A directory that is only a chunk is the chunk's directory, already digested.
        if let Some(chunk) = &b.chunk {
            if b.dirs.is_empty()
                && b.files.is_empty()
                && b.symlinks.is_empty()
                && b.grafts.is_empty()
            {
                *dir_bytes += chunk.digest.size_bytes;
                return (Directory::default(), chunk.digest.clone());
            }
        }
        let mut dir = Directory::default();
        for (name, sub) in &b.dirs {
            let (_, d) = self.finish(sub, blobs, dir_bytes);
            dir.directories.push(DirectoryNode {
                name: name.clone(),
                digest: Some(d),
            });
        }
        if !b.grafts.is_empty() {
            for (name, sub) in &b.grafts {
                dir.directories.push(DirectoryNode {
                    name: name.clone(),
                    digest: Some(sub.digest.clone()),
                });
            }
            dir.directories.sort_by(|a, b| a.name.cmp(&b.name));
        }
        dir.files = b.files.values().cloned().collect();
        if let Some(chunk) = &b.chunk {
            dir.files.extend(chunk.files.iter().cloned());
            dir.files.sort_by(|a, b| a.name.cmp(&b.name));
        }
        dir.symlinks = b.symlinks.values().cloned().collect();
        let bytes = dir.encode_to_vec();
        let digest = self.digest_fn.digest(&bytes);
        *dir_bytes += digest.size_bytes;
        if digest.size_bytes > 0 {
            blobs.insert(digest.clone(), BlobSource::Bytes(bytes));
        }
        (dir, digest)
    }
}

/// A flattened output directory entry.
#[derive(Debug, Clone, PartialEq)]
pub enum TreeEntry {
    File {
        path: String,
        digest: Digest,
        executable: bool,
    },
    Symlink {
        path: String,
        target: String,
    },
    Directory {
        path: String,
    },
}

/// Flattens a REAPI `Tree` (root + children) into entries with paths relative to the tree root.
/// Emits all `Directory` and `File` entries before `Symlink` entries so callers materializing
/// entries in order always have intra-tree symlink targets on disk before planting symlinks.
/// Errors on missing children or cycles/over-deep recursion.
pub fn flatten_tree(tree: &Tree, digest_fn: DigestFn) -> Result<Vec<TreeEntry>, String> {
    let mut by_digest: HashMap<String, &Directory> = HashMap::new();
    let empty_dir = Directory::default();
    by_digest.insert(digest_fn.hash(b""), &empty_dir);
    for c in &tree.children {
        by_digest.insert(digest_fn.hash(&c.encode_to_vec()), c);
    }
    let root = tree.root.as_ref().ok_or("tree has no root")?;
    let mut out = Vec::new();
    let mut symlinks = Vec::new();
    fn walk(
        dir: &Directory,
        prefix: &str,
        by: &HashMap<String, &Directory>,
        out: &mut Vec<TreeEntry>,
        symlinks: &mut Vec<TreeEntry>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > 256 {
            return Err("tree too deep".into());
        }
        let join = |n: &str| {
            if prefix.is_empty() {
                n.to_string()
            } else {
                format!("{prefix}/{n}")
            }
        };
        for f in &dir.files {
            out.push(TreeEntry::File {
                path: join(&f.name),
                digest: f.digest.clone().ok_or("file node without digest")?,
                executable: f.is_executable,
            });
        }
        for s in &dir.symlinks {
            symlinks.push(TreeEntry::Symlink {
                path: join(&s.name),
                target: s.target.clone(),
            });
        }
        for d in &dir.directories {
            let dd = d.digest.clone().ok_or("directory node without digest")?;
            let p = join(&d.name);
            out.push(TreeEntry::Directory { path: p.clone() });
            let child = by
                .get(&dd.hash)
                .ok_or_else(|| format!("missing child directory {} in tree", dd.hash))?;
            walk(child, &p, by, out, symlinks, depth + 1)?;
        }
        Ok(())
    }
    walk(root, "", &by_digest, &mut out, &mut symlinks, 0)?;
    out.extend(symlinks);
    Ok(out)
}

/// Materializes a REAPI `Tree` into `dest` in two passes (matching Bazel's
/// `RemoteExecutionService.downloadOutputs`): subdirectories and regular files
/// across the whole tree are written first, and all `SymlinkNode`s are planted
/// second so cross-subtree directory targets exist when Windows `plant_symlink`
/// classifies directory vs file symlinks.
pub fn flatten_to_local_dir(
    tree: &Tree,
    digest_fn: DigestFn,
    dest: &Path,
    mut fetch_blob: impl FnMut(&Digest) -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    let entries =
        flatten_tree(tree, digest_fn).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let _ = std::fs::remove_dir_all(dest);
    std::fs::create_dir_all(dest)?;

    let mut known_dirs: HashSet<String> = HashSet::new();
    known_dirs.insert(String::new());
    let mut known_files: HashSet<String> = HashSet::new();
    let mut symlinks: Vec<(String, String)> = Vec::new();

    for entry in entries {
        match entry {
            TreeEntry::Directory { path } => {
                record_ancestors_as_dirs(&path, &mut known_dirs);
                known_dirs.insert(path.clone());
                std::fs::create_dir_all(dest.join(&path))?;
            }
            TreeEntry::File {
                path,
                digest,
                executable,
            } => {
                record_ancestors_as_dirs(&path, &mut known_dirs);
                known_files.insert(path.clone());
                let data = if digest.size_bytes == 0 {
                    Vec::new()
                } else {
                    fetch_blob(&digest)?
                };
                crate::disk_cache::write_atomic_output(&dest.join(&path), &data, executable)?;
            }
            TreeEntry::Symlink { path, target } => {
                record_ancestors_as_dirs(&path, &mut known_dirs);
                symlinks.push((path, target));
            }
        }
    }

    propagate_symlink_kinds(&symlinks, dest, &mut known_dirs, &mut known_files);
    for (path, target) in &symlinks {
        let hint = infer_root_relative_symlink_hint(path, target, dest, &known_dirs, &known_files);
        plant_symlink(&dest.join(path), target, hint)?;
    }
    Ok(())
}

/// Builds a REAPI `Tree` from a local directory (`UploadManifest` rules: `is_executable = true`
/// on every regular file, non-dangling absolute symlinks followed, dangling absolute symlinks
/// rejected unless `allow_absolute_symlinks`, special files rejected as `InvalidData`).
pub fn tree_from_local_dir(
    dir: &Path,
    digest_fn: DigestFn,
    blobs: &mut BTreeMap<Digest, BlobSource>,
) -> io::Result<Tree> {
    tree_from_local_dir_ext(dir, digest_fn, false, blobs)
}

/// Target type hint when planting a symbolic link on platforms (Windows) where
/// directory and file symlinks use distinct reparse point flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymlinkKindHint {
    Auto,
    File,
    Dir,
}

pub(crate) fn record_ancestors_as_dirs(rel_path: &str, known_dirs: &mut HashSet<String>) {
    let mut cur = rel_path;
    while let Some((parent, _)) = cur.rsplit_once('/') {
        if !parent.is_empty() {
            known_dirs.insert(parent.to_string());
        }
        cur = parent;
    }
}

/// Resolves `target` from a symlink at `link_rel` inside `root`, returning
/// `Some("")` when it resolves to `root` itself or `Some("a/b")` inside `root`,
/// and `None` when it escapes `root` or points outside `root`.
pub(crate) fn resolve_root_or_rel_symlink(
    link_rel: &str,
    target: &str,
    root: &Path,
) -> Option<String> {
    #[cfg(windows)]
    {
        let clean_target = strip_windows_device_prefix(target);
        if is_windows_path_str_absolute(&clean_target) {
            let clean_root = strip_windows_device_prefix(&root.to_string_lossy());
            let rel = strip_windows_prefix_case_insensitive(&clean_target, &clean_root)?;
            return normalize_rel_allowing_empty(&rel);
        }
        let parent = link_rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let joined = if parent.is_empty() {
            clean_target.replace('\\', "/")
        } else {
            format!("{parent}/{}", clean_target.replace('\\', "/"))
        };
        normalize_rel_allowing_empty(&joined)
    }
    #[cfg(not(windows))]
    {
        let tp = Path::new(target);
        if tp.is_absolute() {
            let rel = tp.strip_prefix(root).ok()?;
            return normalize_rel_allowing_empty(&rel.to_string_lossy());
        }
        let parent = link_rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let joined = if parent.is_empty() {
            target.to_string()
        } else {
            format!("{parent}/{target}")
        };
        normalize_rel_allowing_empty(&joined)
    }
}

fn normalize_rel_allowing_empty(raw: &str) -> Option<String> {
    let mut stack: Vec<&str> = Vec::new();
    for seg in raw.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            other => stack.push(other),
        }
    }
    Some(stack.join("/"))
}

#[cfg(any(windows, test))]
pub(crate) fn strip_windows_prefix_case_insensitive(path: &str, root: &str) -> Option<String> {
    let p_norm = path.replace('/', r"\");
    let mut r_norm = root.replace('/', r"\");
    while r_norm.len() > 3 && r_norm.ends_with('\\') && !r_norm.ends_with(r":\") {
        r_norm.pop();
    }
    let rest = strip_prefix_ignore_ascii_case(&p_norm, &r_norm)?;
    if rest.is_empty() {
        Some(String::new())
    } else if r_norm.ends_with('\\') {
        Some(rest.to_string())
    } else {
        rest.strip_prefix('\\')
            .map(std::string::ToString::to_string)
    }
}

pub(crate) fn propagate_symlink_kinds(
    symlinks: &[(String, String)],
    root: &Path,
    known_dirs: &mut HashSet<String>,
    known_files: &mut HashSet<String>,
) {
    for _ in 0..32 {
        let mut changed = false;
        for (link_rel, target) in symlinks {
            if known_dirs.contains(link_rel) || known_files.contains(link_rel) {
                continue;
            }
            if target.ends_with('/') || target.ends_with('\\') {
                known_dirs.insert(link_rel.clone());
                changed = true;
                continue;
            }
            if let Some(resolved_rel) = resolve_root_or_rel_symlink(link_rel, target, root) {
                if known_dirs.contains(&resolved_rel) {
                    known_dirs.insert(link_rel.clone());
                    changed = true;
                } else if known_files.contains(&resolved_rel) {
                    known_files.insert(link_rel.clone());
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
}

pub(crate) fn infer_root_relative_symlink_hint(
    link_rel: &str,
    target: &str,
    root: &Path,
    known_dirs: &HashSet<String>,
    known_files: &HashSet<String>,
) -> SymlinkKindHint {
    if known_dirs.contains(link_rel) || target.ends_with('/') || target.ends_with('\\') {
        return SymlinkKindHint::Dir;
    }
    if known_files.contains(link_rel) {
        return SymlinkKindHint::File;
    }
    if let Some(resolved_rel) = resolve_root_or_rel_symlink(link_rel, target, root) {
        if known_dirs.contains(&resolved_rel) {
            return SymlinkKindHint::Dir;
        }
        if known_files.contains(&resolved_rel) {
            return SymlinkKindHint::File;
        }
    }
    SymlinkKindHint::Auto
}

/// Removes an existing file, file symlink, directory symlink/junction, or empty
/// directory at `p` without recursing into non-empty directories. On Windows,
/// directory symlinks and NTFS junctions require `remove_dir` rather than `remove_file`.
pub(crate) fn remove_existing_entry(p: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        if let Ok(md) = std::fs::symlink_metadata(p) {
            use std::os::windows::fs::MetadataExt;
            let mut perms = md.permissions();
            if perms.readonly()
                && !zel_vfs::is_windows_reparse_or_symlink(
                    md.file_attributes(),
                    md.file_type().is_symlink(),
                )
            {
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(p, perms);
            }
        }
        std::fs::remove_dir(p).or_else(|_| std::fs::remove_file(p))
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_file(p).or_else(|_| std::fs::remove_dir(p))
    }
}

#[cfg(any(not(unix), test))]
fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix.as_bytes()))
        .then(|| &s[prefix.len()..])
}

/// Strips Windows verbatim (`\\?\`, `\\?\UNC\`) and NT object (`\??\`, `\??\UNC\`)
/// prefixes into standard Win32 drive or UNC paths while preserving original casing.
#[cfg(any(not(unix), test))]
pub(crate) fn strip_windows_device_prefix(raw: &str) -> String {
    let norm_sep = raw.replace('/', r"\");
    if let Some(unc) = strip_prefix_ignore_ascii_case(&norm_sep, r"\\?\UNC\")
        .or_else(|| strip_prefix_ignore_ascii_case(&norm_sep, r"\??\UNC\"))
    {
        let start = raw.len() - unc.len();
        return format!(r"\\{}", &raw[start..]);
    }
    if let Some(rest) = norm_sep
        .strip_prefix(r"\\?\")
        .or_else(|| norm_sep.strip_prefix(r"\??\"))
    {
        let start = raw.len() - rest.len();
        return raw[start..].to_string();
    }
    raw.to_string()
}

#[cfg(any(not(unix), test))]
pub(crate) fn is_windows_path_str_absolute(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || s.starts_with(r"\\")
        || s.starts_with("//")
}

pub(crate) fn is_absolute_symlink_target(target: &Path) -> bool {
    #[cfg(windows)]
    {
        let stripped = strip_windows_device_prefix(&target.to_string_lossy());
        Path::new(&stripped).is_absolute() || is_windows_path_str_absolute(&stripped)
    }
    #[cfg(not(windows))]
    {
        target.is_absolute()
    }
}

#[cfg(any(windows, test))]
pub(crate) fn format_windows_symlink_target(raw: &str) -> String {
    let stripped = strip_windows_device_prefix(raw);
    let replaced = stripped.replace('/', r"\");
    let is_unc = replaced.starts_with(r"\\");
    let body = if is_unc {
        &replaced[2..]
    } else {
        &replaced[..]
    };
    let mut collapsed = String::with_capacity(replaced.len());
    if is_unc {
        collapsed.push_str(r"\\");
    }
    let mut prev_backslash = false;
    for ch in body.chars() {
        if ch == '\\' {
            if !prev_backslash {
                collapsed.push('\\');
            }
            prev_backslash = true;
        } else {
            collapsed.push(ch);
            prev_backslash = false;
        }
    }
    while collapsed.ends_with('\\') {
        let b = collapsed.as_bytes();
        let is_drive_root =
            b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
        if collapsed == r"\" || collapsed == r"\\" || is_drive_root {
            break;
        }
        collapsed.pop();
    }
    collapsed
}

#[cfg(any(windows, test))]
pub(crate) fn normalize_windows_junction_path(raw: &str) -> String {
    let s = format_windows_symlink_target(raw);
    if let Some(after_unc) = s.strip_prefix(r"\\") {
        let mut parts = after_unc.split('\\').filter(|p| !p.is_empty());
        let Some(server) = parts.next() else {
            return s;
        };
        let Some(share) = parts.next() else {
            return format!(r"\\{server}");
        };
        let mut stack: Vec<&str> = Vec::new();
        for seg in parts {
            match seg {
                "." => {}
                ".." => {
                    stack.pop();
                }
                other => stack.push(other),
            }
        }
        if stack.is_empty() {
            return format!(r"\\{server}\{share}");
        }
        return format!(r"\\{server}\{share}\{}", stack.join(r"\"));
    }
    let b = s.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let drive = b[0] as char;
        let mut stack: Vec<&str> = Vec::new();
        for seg in s[2..].split('\\') {
            match seg {
                "" | "." => {}
                ".." => {
                    stack.pop();
                }
                other => stack.push(other),
            }
        }
        if stack.is_empty() {
            return format!(r"{drive}:\");
        }
        return format!(r"{drive}:\{}", stack.join(r"\"));
    }
    s
}

#[cfg(any(windows, test))]
pub(crate) fn normalize_windows_read_link_target(raw: &str) -> String {
    strip_windows_device_prefix(raw).replace('\\', "/")
}

pub(crate) fn normalize_read_link_target(target: &Path) -> String {
    #[cfg(windows)]
    {
        normalize_windows_read_link_target(&target.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        target.to_string_lossy().into_owned()
    }
}

#[cfg(any(windows, test))]
pub(crate) fn classify_windows_symlink(
    link: &Path,
    target: &str,
    hint: SymlinkKindHint,
    existing_dir: bool,
    existing_file: bool,
) -> (String, PathBuf, bool) {
    let trailing_sep = target.ends_with('/') || target.ends_with('\\');
    let win_target = format_windows_symlink_target(target);
    let win_link = PathBuf::from(link.to_string_lossy().replace('/', r"\"));
    let resolved = if is_windows_path_str_absolute(&win_target) {
        PathBuf::from(&win_target)
    } else {
        win_link
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(&win_target)
    };
    let is_dir_link = match hint {
        SymlinkKindHint::Dir => true,
        SymlinkKindHint::File => false,
        SymlinkKindHint::Auto => {
            if existing_dir {
                true
            } else if existing_file {
                false
            } else {
                trailing_sep
            }
        }
    };
    (win_target, resolved, is_dir_link)
}

/// Plants a symbolic link at `link -> target`, honoring `hint` and Bazel
/// `WindowsFileSystem.createSymbolicLink` fallback rules on Windows (normalizing
/// NT `\??\` prefixes and `/` -> `\` separators so NTFS reparse targets never
/// fail traversal with `ERROR_INVALID_NAME`, using `symlink_dir` / native Win32
/// NTFS directory junctions via `zel_vfs` for directories, and `symlink_file` /
/// copy fallback for files).
pub fn plant_symlink(link: &Path, target: &str, hint: SymlinkKindHint) -> io::Result<()> {
    #[cfg(windows)]
    let win_link = PathBuf::from(link.to_string_lossy().replace('/', r"\"));
    #[cfg(windows)]
    let link: &Path = &win_link;
    if let Some(p) = link.parent() {
        std::fs::create_dir_all(p)?;
    }
    let _ = remove_existing_entry(link);
    #[cfg(unix)]
    {
        let _ = hint;
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        let probe_target = format_windows_symlink_target(target);
        let probe_resolved = if is_windows_path_str_absolute(&probe_target) {
            PathBuf::from(&probe_target)
        } else {
            link.parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&probe_target)
        };
        let stat_follow = std::fs::metadata(&probe_resolved).ok();
        let existing_dir = stat_follow.as_ref().is_some_and(|m| m.is_dir());
        let existing_file = stat_follow.as_ref().is_some_and(|m| m.is_file());
        let (win_target, resolved, is_dir_link) =
            classify_windows_symlink(link, target, hint, existing_dir, existing_file);
        if is_dir_link {
            match std::os::windows::fs::symlink_dir(&win_target, link) {
                Ok(()) => Ok(()),
                Err(sym_err) => {
                    let cwd = std::env::current_dir().ok();
                    let abs_link = if link.is_absolute() {
                        link.to_path_buf()
                    } else if let Some(c) = &cwd {
                        c.join(link)
                    } else {
                        link.to_path_buf()
                    };
                    let abs_target =
                        if resolved.is_absolute() || is_windows_path_str_absolute(&win_target) {
                            resolved
                        } else if let Some(c) = &cwd {
                            c.join(&resolved)
                        } else {
                            resolved
                        };
                    let junc_link = normalize_windows_junction_path(&abs_link.to_string_lossy());
                    let junc_target =
                        normalize_windows_junction_path(&abs_target.to_string_lossy());
                    if zel_vfs::create_directory_junction_or_symlink(
                        Path::new(&junc_target),
                        Path::new(&junc_link),
                    )
                    .is_ok()
                    {
                        Ok(())
                    } else {
                        Err(sym_err)
                    }
                }
            }
        } else {
            match std::os::windows::fs::symlink_file(&win_target, link) {
                Ok(()) => Ok(()),
                Err(sym_err) if sym_err.raw_os_error() == Some(1314) && existing_file => {
                    std::fs::copy(&resolved, link).map(|_| ())
                }
                Err(sym_err) => Err(sym_err),
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, hint);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symlinks unsupported",
        ))
    }
}

#[cfg(any(not(unix), test))]
fn normalize_windows_canonical_path(raw: &str) -> String {
    let replaced = raw.replace('/', r"\");
    let mut s = strip_windows_device_prefix(&replaced);
    while s.len() > 3 && s.ends_with('\\') && !s.ends_with(r":\") {
        s.pop();
    }
    s.to_lowercase()
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DirIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(not(unix))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DirIdentity(String);

pub(crate) fn dir_identity(path: &Path) -> io::Result<DirIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let md = std::fs::metadata(path)?;
        Ok(DirIdentity {
            dev: md.dev(),
            ino: md.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let canon = std::fs::canonicalize(path)?;
        Ok(DirIdentity(normalize_windows_canonical_path(
            &canon.to_string_lossy(),
        )))
    }
}

/// Tracks the active directory recursion stack so symlink cycles to `root` or
/// any ancestor directory fail immediately with `InvalidData`, while DAG
/// diamonds (sibling symlinks pointing to the same non-ancestor directory)
/// succeed cleanly.
/// Every place a link at `path` passes through on its way to what it finally leads to (the link
/// itself, each link it points at, and the end), as remembered keys; `None` when it can't be
/// followed.
pub(crate) fn link_chain_keys(path: &Path) -> Option<Vec<String>> {
    let mut keys = Vec::new();
    let mut cur = path.to_path_buf();
    for _ in 0..40 {
        let parent = cur.parent()?;
        let name = cur.file_name()?;
        let at = std::fs::canonicalize(parent).ok()?.join(name);
        keys.push(memo_key(&at)?);
        if !std::fs::symlink_metadata(&at)
            .ok()?
            .file_type()
            .is_symlink()
        {
            keys.push(memo_key(&std::fs::canonicalize(&at).ok()?)?);
            return Some(keys);
        }
        let t = std::fs::read_link(&at).ok()?;
        cur = if t.is_absolute() {
            t
        } else {
            at.parent()?.join(t)
        };
    }
    None
}

pub(crate) struct AncestorDirs {
    active: HashSet<DirIdentity>,
    /// A walk met a symbolic link (what it lists can change without the directory changing).
    pub(crate) saw_link: bool,
    /// Real paths the links met so far lead to.
    pub(crate) link_targets: Vec<String>,
}

impl AncestorDirs {
    pub(crate) fn for_root(root: &Path) -> io::Result<Self> {
        let mut active = HashSet::new();
        active.insert(dir_identity(root)?);
        if let Ok(canon) = std::fs::canonicalize(root) {
            for anc in canon.ancestors() {
                if let Ok(id) = dir_identity(anc) {
                    active.insert(id);
                }
            }
        }
        Ok(Self {
            active,
            saw_link: false,
            link_targets: Vec::new(),
        })
    }

    pub(crate) fn enter(&mut self, dir: &Path) -> io::Result<DirIdentity> {
        let id = dir_identity(dir)?;
        if !self.active.insert(id.clone()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Symlink cycle detected while traversing directory {}",
                    dir.display()
                ),
            ));
        }
        Ok(id)
    }

    pub(crate) fn leave(&mut self, id: &DirIdentity) {
        self.active.remove(id);
    }
}

pub fn tree_from_local_dir_ext(
    dir: &Path,
    digest_fn: DigestFn,
    allow_absolute_symlinks: bool,
    blobs: &mut BTreeMap<Digest, BlobSource>,
) -> io::Result<Tree> {
    fn rec(
        dir: &Path,
        f: DigestFn,
        allow_abs: bool,
        blobs: &mut BTreeMap<Digest, BlobSource>,
        children: &mut Vec<Directory>,
        ancestors: &mut AncestorDirs,
    ) -> io::Result<Directory> {
        let mut d = Directory::default();
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
        // Sort by UTF-16 code units of entry name (matching Java String.compareTo).
        entries.sort_by(|a, b| {
            let na = a.file_name().to_string_lossy().into_owned();
            let nb = b.file_name().to_string_lossy().into_owned();
            na.encode_utf16().cmp(nb.encode_utf16())
        });
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            let ft = e.file_type()?;
            if ft.is_symlink() || zel_vfs::is_junction_or_symlink(&path) {
                let target_pb = std::fs::read_link(&path)?;
                let target_str = normalize_read_link_target(&target_pb);
                if is_absolute_symlink_target(&target_pb) {
                    match std::fs::metadata(&path) {
                        Ok(target_md) if target_md.is_dir() => {
                            let guard_id = ancestors.enter(&path)?;
                            let res = rec(&path, f, allow_abs, blobs, children, ancestors);
                            ancestors.leave(&guard_id);
                            let sub = res?;
                            let bytes = sub.encode_to_vec();
                            let dg = f.digest(&bytes);
                            if dg.size_bytes > 0 {
                                blobs.insert(dg.clone(), BlobSource::Bytes(bytes));
                            }
                            children.push(sub);
                            d.directories.push(DirectoryNode {
                                name,
                                digest: Some(dg),
                            });
                            continue;
                        }
                        Ok(target_md) if target_md.is_file() => {
                            let dg = f.digest_file(&path)?;
                            if dg.size_bytes > 0 {
                                blobs
                                    .entry(dg.clone())
                                    .or_insert(BlobSource::File(path.clone()));
                            }
                            d.files.push(FileNode {
                                name,
                                digest: Some(dg),
                                is_executable: true,
                                node_properties: None,
                            });
                            continue;
                        }
                        Ok(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("Illegal special output file {}", path.display()),
                            ));
                        }
                        Err(_) if !allow_abs => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "{} is a dangling absolute symbolic link (-> {}), disallowed by remote cache",
                                    path.display(),
                                    target_str
                                ),
                            ));
                        }
                        Err(_) => {}
                    }
                }
                d.symlinks.push(SymlinkNode {
                    name,
                    target: target_str,
                    node_properties: None,
                });
            } else if ft.is_dir() {
                let guard_id = ancestors.enter(&path)?;
                let res = rec(&path, f, allow_abs, blobs, children, ancestors);
                ancestors.leave(&guard_id);
                let sub = res?;
                let bytes = sub.encode_to_vec();
                let dg = f.digest(&bytes);
                if dg.size_bytes > 0 {
                    blobs.insert(dg.clone(), BlobSource::Bytes(bytes));
                }
                children.push(sub);
                d.directories.push(DirectoryNode {
                    name,
                    digest: Some(dg),
                });
            } else if ft.is_file() {
                let dg = f.digest_file(&path)?;
                if dg.size_bytes > 0 {
                    blobs
                        .entry(dg.clone())
                        .or_insert(BlobSource::File(path.clone()));
                }
                // UploadManifest sets `is_executable = true` on all uploaded regular files.
                d.files.push(FileNode {
                    name,
                    digest: Some(dg),
                    is_executable: true,
                    node_properties: None,
                });
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Illegal special output file {}", path.display()),
                ));
            }
        }
        Ok(d)
    }
    let mut ancestors = AncestorDirs::for_root(dir)?;
    let mut children = Vec::new();
    let root = rec(
        dir,
        digest_fn,
        allow_absolute_symlinks,
        blobs,
        &mut children,
        &mut ancestors,
    )?;
    let mut seen = HashSet::new();
    children.retain(|c| seen.insert(digest_fn.hash(&c.encode_to_vec())));
    // `rec` collects children bottom-up (children before parents); `UploadManifest` emits the
    // records topologically sorted (parents before children), so reverse them.
    children.reverse();
    Ok(Tree {
        root: Some(root),
        children,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_link_chain_names_every_link_it_passes_through() {
        let root = std::env::temp_dir().join(format!("zel-merkle-chain-{}", std::process::id()));
        std::fs::create_dir_all(root.join("end")).unwrap();
        std::os::unix::fs::symlink("end", root.join("mid")).unwrap();
        std::os::unix::fs::symlink("mid", root.join("first")).unwrap();
        let keys = link_chain_keys(&root.join("first")).unwrap();
        let real = std::fs::canonicalize(&root).unwrap();
        for name in ["first", "mid", "end"] {
            assert!(
                keys.contains(&memo_key(&real.join(name)).unwrap()),
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_walk_that_met_links_is_forgotten_when_their_target_is_written() {
        let root = std::env::temp_dir().join(format!("zel-merkle-links-{}", std::process::id()));
        let (dir, other, third) = (root.join("dir"), root.join("target"), root.join("third"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(&third).unwrap();
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let target = memo_key(&std::fs::canonicalize(&other).unwrap()).unwrap();
        c.remember_dir_files(&dir, "dir", Vec::new(), vec![target]);
        assert!(c.cached_dir_files(&dir, "dir").is_some());
        c.forget_under(&third.join("x"));
        assert!(c.cached_dir_files(&dir, "dir").is_some());
        c.forget_under(&other.join("out.txt"));
        assert!(c.cached_dir_files(&dir, "dir").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn walk_of(rel: &str, names: &[&str]) -> std::sync::Arc<WalkFiles> {
        std::sync::Arc::new(WalkFiles::new(
            names
                .iter()
                .map(|n| MerkleInput::bytes(&format!("{rel}/{n}"), n.as_bytes().to_vec(), true))
                .chain([MerkleInput::symlink(&format!("{rel}/lnk"), "a/x")])
                .chain([MerkleInput::empty_dir(&format!("{rel}/empty/dir"))])
                .collect(),
        ))
    }

    #[test]
    fn a_grafted_directory_builds_the_tree_of_its_files() {
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let walk = walk_of("ext/tool", &["a/x", "a/y", "b", "bin/c/d"]);
        let other = vec![
            MerkleInput::bytes("ext/other", b"o".to_vec(), false),
            MerkleInput::bytes("ext/tool2/z", b"z".to_vec(), false),
        ];
        let flat: Vec<MerkleInput> = other.iter().cloned().chain(walk.files.clone()).collect();
        let expected = c.build(&flat).unwrap();
        let grafted = c
            .build_with_grafts(
                &other,
                &[Graft {
                    rel: "ext/tool".into(),
                    walk: walk.clone(),
                }],
            )
            .unwrap();
        assert_eq!(grafted.root_digest, expected.root_digest);
        assert_eq!(grafted.input_files, expected.input_files);
        assert_eq!(grafted.input_bytes, expected.input_bytes);
        assert_eq!(grafted.all_blobs(), expected.all_blobs());
        assert_eq!(grafted.describe(), expected.describe());
        assert!(grafted.blobs.len() < expected.blobs.len());
        // A second tree reuses the subtree built for the first.
        let again = c
            .build_with_grafts(
                &[],
                &[Graft {
                    rel: "ext/tool".into(),
                    walk,
                }],
            )
            .unwrap();
        assert_eq!(again.shared.len(), 1);
        assert!(std::sync::Arc::ptr_eq(&again.shared[0], &grafted.shared[0]));
    }

    #[test]
    fn a_graft_that_meets_another_input_is_built_from_the_files() {
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let walk = walk_of("ext/tool", &["a", "b"]);
        // Another input inside the grafted directory, a second graft inside the first, and
        // an input of the same name as the directory.
        let cases: Vec<(Vec<MerkleInput>, Vec<Graft>)> = vec![
            (
                vec![MerkleInput::bytes("ext/tool/more", b"m".to_vec(), true)],
                vec![Graft {
                    rel: "ext/tool".into(),
                    walk: walk.clone(),
                }],
            ),
            (
                vec![],
                vec![
                    Graft {
                        rel: "ext/tool".into(),
                        walk: walk.clone(),
                    },
                    Graft {
                        rel: "ext".into(),
                        walk: walk_of("ext", &["q"]),
                    },
                ],
            ),
            (
                vec![MerkleInput::bytes("ext/tool", b"f".to_vec(), true)],
                vec![Graft {
                    rel: "ext/tool".into(),
                    walk,
                }],
            ),
        ];
        for (inputs, grafts) in cases {
            let flat: Vec<MerkleInput> = inputs
                .iter()
                .cloned()
                .chain(grafts.iter().flat_map(|g| g.walk.files.clone()))
                .collect();
            let want = c.build(&flat);
            let got = c.build_with_grafts(&inputs, &grafts);
            match (want, got) {
                (Ok(w), Ok(g)) => assert_eq!(g.root_digest, w.root_digest),
                (Err(_), Err(_)) => {}
                (w, g) => panic!(
                    "{:?} vs {:?}",
                    w.map(|t| t.root_digest),
                    g.map(|t| t.root_digest)
                ),
            }
        }
    }

    /// Files `a/0..n` (and `b/0..m`, `b/sub/0..3`) on disk below a new directory.
    fn chunk_fixture(tag: &str) -> (PathBuf, Vec<MerkleInput>) {
        let dir = std::env::temp_dir().join(format!("zel-chunks-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut inputs = Vec::new();
        for (d, n) in [("a", 40usize), ("b", 20), ("b/sub", 3)] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            for i in 0..n {
                let f = dir.join(d).join(format!("f{i:02}"));
                std::fs::write(&f, format!("{d}{i}")).unwrap();
                inputs.push(MerkleInput::file(
                    &format!("ext/{d}/f{i:02}"),
                    f,
                    i % 3 == 0,
                ));
            }
        }
        (dir, inputs)
    }

    fn flat_build(c: &MerkleTreeComputer, inputs: &[MerkleInput]) -> io::Result<MerkleTree> {
        let all: Vec<&MerkleInput> = inputs.iter().collect();
        c.build_inner(&all, &[], &[])
    }

    #[test]
    fn file_chunks_build_the_same_tree_as_the_files_one_by_one() {
        let (dir, mut inputs) = chunk_fixture("same");
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        // An input of the directory that is not part of its chunk (it has node properties) and
        // one that is a symlink.
        let mut tool = MerkleInput::bytes("ext/b/tool", b"t".to_vec(), true);
        tool.node_properties = Some(NodeProperties::default());
        inputs.push(tool);
        inputs.push(MerkleInput::symlink("ext/a/link", "f00"));
        inputs.push(MerkleInput::bytes("ext/other/x", b"x".to_vec(), false));
        let want = flat_build(&c, &inputs).unwrap();
        let got = c.build(&inputs).unwrap();
        assert_eq!(got.root_digest, want.root_digest);
        assert_eq!(got.input_files, want.input_files);
        assert_eq!(got.input_bytes, want.input_bytes);
        assert_eq!(got.describe(), want.describe());
        for (d, src) in &want.all_blobs() {
            assert!(got.all_blobs().contains_key(d), "{d:?} {src:?}");
        }
        assert_eq!(got.shared.len(), 2, "directories a and b are chunks");
        // Another spawn listing the same files, in another order, reuses the chunks.
        inputs.reverse();
        let again = c.build(&inputs).unwrap();
        assert_eq!(again.root_digest, want.root_digest);
        assert!(
            std::sync::Arc::ptr_eq(&again.shared[0], &got.shared[0])
                || std::sync::Arc::ptr_eq(&again.shared[0], &got.shared[1])
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_chunk_is_forgotten_when_a_file_in_its_directory_is_written() {
        let (dir, inputs) = chunk_fixture("forget");
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let before = c.build(&inputs).unwrap();
        std::fs::write(dir.join("a/f05"), "changed").unwrap();
        c.forget_under(&dir.join("a/f05"));
        let after = c.build(&inputs).unwrap();
        assert_ne!(after.root_digest, before.root_digest);
        let fresh = MerkleTreeComputer::new(DigestFn::Sha256);
        assert_eq!(
            after.root_digest,
            flat_build(&fresh, &inputs).unwrap().root_digest
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_chunk_that_meets_another_input_gives_what_the_files_give() {
        let (dir, inputs) = chunk_fixture("meets");
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        c.build(&inputs).unwrap();
        let extras: Vec<MerkleInput> = vec![
            // Same name as a file of the chunk, other content.
            MerkleInput::bytes("ext/a/f03", b"other".to_vec(), true),
            // A directory input with the name of a chunk file.
            MerkleInput::bytes("ext/a/f04/inner", b"i".to_vec(), true),
            // A file where a chunk directory is.
            MerkleInput::bytes("ext/b", b"file".to_vec(), true),
        ];
        for extra in extras {
            let mut all = inputs.clone();
            all.push(extra);
            let fresh = MerkleTreeComputer::new(DigestFn::Sha256);
            match (flat_build(&fresh, &all), c.build(&all)) {
                (Ok(w), Ok(g)) => assert_eq!(g.root_digest, w.root_digest),
                (Err(_), Err(_)) => {}
                (w, g) => panic!(
                    "{:?} vs {:?}",
                    w.map(|t| t.root_digest),
                    g.map(|t| t.root_digest)
                ),
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn grafts_and_chunks_that_meet_a_chunks_files_give_what_the_files_give() {
        let (dir, inputs) = chunk_fixture("meets-chunk");
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        // A directory input named like a file of the chunk of `ext/a`.
        let walk = walk_of("ext/a/f03", &["x", "y"]);
        // And a second chunk in a directory named like one of its files.
        let mut nested = inputs.clone();
        for i in 0..20 {
            let f = dir.join("a").join(format!("n{i:02}"));
            std::fs::write(&f, "n").unwrap();
            nested.push(MerkleInput::file(&format!("ext/a/f04/n{i:02}"), f, false));
        }
        let cases: Vec<(Vec<MerkleInput>, Vec<Graft>)> = vec![
            (
                inputs.clone(),
                vec![Graft {
                    rel: "ext/a/f03".into(),
                    walk,
                }],
            ),
            (
                inputs,
                vec![Graft {
                    rel: "ext/a/f03/inner".into(),
                    walk: walk_of("ext/a/f03/inner", &["x"]),
                }],
            ),
            (nested, vec![]),
        ];
        for (ins, grafts) in cases {
            let flat: Vec<MerkleInput> = ins
                .iter()
                .cloned()
                .chain(grafts.iter().flat_map(|g| g.walk.files.clone()))
                .collect();
            let fresh = MerkleTreeComputer::new(DigestFn::Sha256);
            match (
                flat_build(&fresh, &flat),
                c.build_with_grafts(&ins, &grafts),
            ) {
                (Ok(w), Ok(g)) => assert_eq!(g.root_digest, w.root_digest),
                (Err(_), Err(_)) => {}
                (w, g) => panic!(
                    "{:?} vs {:?}",
                    w.map(|t| t.root_digest),
                    g.map(|t| t.root_digest)
                ),
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn files_that_are_links_are_not_reused_as_a_chunk() {
        let (dir, inputs) = chunk_fixture("links");
        // `a/f05` leads to a file of `b`, whose writes do not name `a`.
        std::fs::remove_file(dir.join("a/f05")).unwrap();
        std::os::unix::fs::symlink("../b/f01", dir.join("a/f05")).unwrap();
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let first = c.build(&inputs).unwrap();
        assert_eq!(
            first.shared.len(),
            1,
            "only the directory without links is a chunk"
        );
        std::fs::write(dir.join("b/f01"), "new content").unwrap();
        c.forget_under(&dir.join("b/f01"));
        let second = c.build(&inputs).unwrap();
        let fresh = MerkleTreeComputer::new(DigestFn::Sha256);
        assert_eq!(
            second.root_digest,
            flat_build(&fresh, &inputs).unwrap().root_digest
        );
        assert_ne!(second.root_digest, first.root_digest);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_replaced_by_a_link_leaves_its_directorys_chunk() {
        let (dir, inputs) = chunk_fixture("replaced");
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let first = c.build(&inputs).unwrap();
        assert_eq!(first.shared.len(), 2);
        std::fs::remove_file(dir.join("a/f05")).unwrap();
        std::os::unix::fs::symlink("../b/f01", dir.join("a/f05")).unwrap();
        c.forget_under(&dir.join("a/f05"));
        let second = c.build(&inputs).unwrap();
        assert_eq!(
            second.shared.len(),
            1,
            "the directory with a link is no chunk"
        );
        std::fs::write(dir.join("b/f01"), "other").unwrap();
        c.forget_under(&dir.join("b/f01"));
        let third = c.build(&inputs).unwrap();
        let fresh = MerkleTreeComputer::new(DigestFn::Sha256);
        assert_eq!(
            third.root_digest,
            flat_build(&fresh, &inputs).unwrap().root_digest
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn files_of_one_input_directory_from_different_places_are_not_reused_as_a_chunk() {
        let (dir, _) = chunk_fixture("mixed");
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let inputs: Vec<MerkleInput> = (0..40)
            .map(|i| {
                let from = if i % 2 == 0 { "a" } else { "b" };
                MerkleInput::file(
                    &format!("ext/m/f{i:02}"),
                    dir.join(from).join(format!("f{:02}", i / 2)),
                    false,
                )
            })
            .collect();
        let got = c.build(&inputs).unwrap();
        assert!(got.shared.is_empty());
        let fresh = MerkleTreeComputer::new(DigestFn::Sha256);
        assert_eq!(
            got.root_digest,
            flat_build(&fresh, &inputs).unwrap().root_digest
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn spawns_listing_different_subsets_of_a_directory_each_keep_their_chunk() {
        let (dir, inputs) = chunk_fixture("subsets");
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        // Directory `a` with all 40 files, or with the first 30 (and no other directory).
        let all_a: Vec<MerkleInput> = inputs
            .iter()
            .filter(|i| i.path.starts_with("ext/a/"))
            .cloned()
            .collect();
        let some_a: Vec<MerkleInput> = all_a.iter().take(30).cloned().collect();
        let first = c.build(&all_a).unwrap();
        let second = c.build(&some_a).unwrap();
        assert_ne!(first.root_digest, second.root_digest);
        let again = c.build(&all_a).unwrap();
        assert!(std::sync::Arc::ptr_eq(&again.shared[0], &first.shared[0]));
        let again = c.build(&some_a).unwrap();
        assert!(std::sync::Arc::ptr_eq(&again.shared[0], &second.shared[0]));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn purging_a_path_forgets_what_is_below_it_in_every_shard() {
        let t = ShardedTrusted::default();
        let d = Digest::default();
        for i in 0..500 {
            t.insert(format!("/w/a/f{i}"), d.clone(), true);
            t.insert(format!("/w/b/f{i}"), d.clone(), true);
        }
        t.purge("/w/a");
        assert!((0..500).all(|i| !t.contains(&format!("/w/a/f{i}"))));
        assert!((0..500).all(|i| t.contains(&format!("/w/b/f{i}"))));
    }

    /// What a spawn wrote forgets the walks of the directories above it and below it, and keeps
    /// those of unrelated ones (the gate that skips the write lock must not miss either).
    #[test]
    fn forgetting_a_written_path_drops_the_walks_of_its_ancestors_and_descendants_only() {
        let root = std::env::temp_dir().join(format!("zel-forget-walks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["dir/sub", "other", "elsewhere"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("dir/sub/f"), "x").unwrap();
        let walks = |c: &MerkleTreeComputer| {
            ["dir", "dir/sub", "other"].map(|d| c.cached_dir_files(&root.join(d), d).is_some())
        };
        let remember = |c: &MerkleTreeComputer| {
            for d in ["dir", "dir/sub", "other"] {
                c.remember_dir_files(&root.join(d), d, Vec::new(), Vec::new());
            }
        };
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        remember(&c);
        assert_eq!(walks(&c), [true, true, true]);
        // A file below both: the walks above it go, the unrelated one stays.
        c.forget_under(&root.join("dir/sub/f"));
        assert_eq!(walks(&c), [false, false, true]);
        // A directory: itself and what is below it go.
        remember(&c);
        c.forget_under(&root.join("dir"));
        assert_eq!(walks(&c), [false, false, true]);
        // Something unrelated to every walk leaves them all.
        remember(&c);
        c.forget_under(&root.join("elsewhere/out"));
        assert_eq!(walks(&c), [true, true, true]);
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_read_through_a_link_is_still_a_chunk_candidate_when_read_itself() {
        let (dir, inputs) = chunk_fixture("through-link");
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        // A link in another directory to a file of `a`, read first.
        std::fs::create_dir_all(dir.join("l")).unwrap();
        std::os::unix::fs::symlink("../a/f05", dir.join("l/to_f05")).unwrap();
        c.file_digest(&dir.join("l/to_f05")).unwrap();
        let built = c.build(&inputs).unwrap();
        assert_eq!(built.shared.len(), 2, "both directories are chunks");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn concurrent_requests_for_one_file_share_one_digest() {
        let dir = std::env::temp_dir().join(format!("zel-merkle-flight-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big");
        let data = vec![7u8; 3 * 1024 * 1024];
        std::fs::write(&path, &data).unwrap();
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let want = DigestFn::Sha256.digest(&data);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| assert_eq!(c.file_digest(&path).unwrap(), want));
            }
        });
        assert!(c.in_flight.is_empty());
        assert_eq!(c.cache.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nested_tree_has_sorted_children_omits_empty_blobs_and_has_stable_digest() {
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        assert!(c.build(&[]).unwrap().blobs.is_empty());

        let inputs = vec![
            MerkleInput::bytes("b/z.txt", b"zz".to_vec(), false),
            MerkleInput::bytes("a.txt", b"a".to_vec(), true),
            MerkleInput::bytes("empty_file.txt", Vec::new(), false),
            MerkleInput::bytes("b/c/d.txt", b"d".to_vec(), false),
            MerkleInput::symlink("lnk", "a.txt"),
            MerkleInput::empty_dir("empty"),
        ];
        let t = c.build(&inputs).unwrap();
        assert_eq!(t.root.files.len(), 2);
        assert!(t.root.files[0].is_executable);
        let names: Vec<_> = t.root.directories.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["b", "empty"]);
        assert_eq!(t.root.symlinks[0].target, "a.txt");
        // Four files and a symlink: symlinks count as input files.
        assert_eq!(t.input_files, 5);
        // Order of inputs must not change the digest.
        let mut rev = inputs;
        rev.reverse();
        assert_eq!(c.build(&rev).unwrap().root_digest, t.root_digest);
        assert_eq!(
            t.root_digest,
            DigestFn::Sha256.digest(&t.root.encode_to_vec())
        );
        assert!(t.blobs.contains_key(&t.root_digest));
        // Empty blob (size 0) is omitted from MerkleTree.blobs!
        assert!(!t.blobs.contains_key(&DigestFn::Sha256.digest(b"")));
    }

    #[test]
    fn describe_lists_files_symlinks_dirs_and_node_properties() {
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let mut tool = MerkleInput::bytes("bin/tool", b"t".to_vec(), true);
        tool.node_properties = Some(NodeProperties {
            properties: vec![NodeProperty {
                name: "bazel_tool_input".into(),
                value: String::new(),
            }],
            ..Default::default()
        });
        let t = c
            .build(&[
                tool,
                MerkleInput::bytes("a.txt", b"a".to_vec(), false),
                MerkleInput::symlink("lnk", "a.txt"),
            ])
            .unwrap();
        let text = t.describe();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(lines.contains(&"D bin"), "{text}");
        assert!(lines.contains(&"S lnk -> a.txt"), "{text}");
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("F a.txt 1 ") && l.ends_with(" -")),
            "{text}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("F bin/tool 1 ") && l.ends_with(" x | bazel_tool_input=")),
            "{text}"
        );
    }

    #[test]
    fn conflicts_are_errors_and_duplicates_dedupe() {
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let same = vec![
            MerkleInput::bytes("x", b"1".to_vec(), false),
            MerkleInput::bytes("x", b"1".to_vec(), false),
        ];
        assert_eq!(c.build(&same).unwrap().input_files, 1);
        let diff = vec![
            MerkleInput::bytes("x", b"1".to_vec(), false),
            MerkleInput::bytes("x", b"2".to_vec(), false),
        ];
        assert!(c.build(&diff).is_err());
        let fd = vec![
            MerkleInput::bytes("x", b"1".to_vec(), false),
            MerkleInput::bytes("x/y", b"2".to_vec(), false),
        ];
        assert!(c.build(&fd).is_err());
        assert!(c
            .build(&[MerkleInput::bytes("../x", vec![], false)])
            .is_err());
    }

    #[test]
    fn flatten_roundtrip_through_local_dir() {
        let tmp = std::env::temp_dir().join(format!("zel-merkle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("sub/deep")).unwrap();
        std::fs::write(tmp.join("a"), b"A").unwrap();
        std::fs::write(tmp.join("sub/deep/b"), b"B").unwrap();
        std::fs::write(tmp.join("sub/b2"), b"B").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a", tmp.join("link")).unwrap();
        let mut blobs = BTreeMap::new();
        let tree = tree_from_local_dir(&tmp, DigestFn::Sha256, &mut blobs).unwrap();
        let entries = flatten_tree(&tree, DigestFn::Sha256).unwrap();
        assert!(entries.iter().any(
            |e| matches!(e, TreeEntry::File { path, executable: true, .. } if path == "sub/deep/b")
        ));
        assert!(entries
            .iter()
            .any(|e| matches!(e, TreeEntry::Directory { path } if path == "sub/deep")));
        #[cfg(unix)]
        assert!(entries.iter().any(
            |e| matches!(e, TreeEntry::Symlink { path, target } if path == "link" && target == "a")
        ));
        let mut bad = tree;
        bad.children.clear();
        assert!(flatten_tree(&bad, DigestFn::Sha256).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn local_file_inputs_use_file_blob_source() {
        let tmp = std::env::temp_dir().join(format!("zel-merkle-f-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let p = tmp.join("f.txt");
        std::fs::write(&p, b"hello").unwrap();
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let t = c
            .build(&[MerkleInput::file("src/f.txt", p.clone(), false)])
            .unwrap();
        let d = DigestFn::Sha256.digest(b"hello");
        assert_eq!(t.blobs.get(&d), Some(&BlobSource::File(p)));
        // File bytes plus the serialized size of every `Directory` proto (root and `src`).
        let dir_bytes: i64 = t
            .blobs
            .keys()
            .filter(|k| **k != d)
            .map(|k| k.size_bytes)
            .sum();
        assert_eq!(t.blobs.len(), 3);
        assert_eq!(t.input_bytes, 5 + dir_bytes);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn make_dir_symlink(target: &Path, link: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(target, link)
        }
    }

    #[test]
    fn tree_from_local_dir_ext_rejects_absolute_symlink_cycles_to_root_or_ancestor() {
        let base = std::env::temp_dir().join(format!("zel-merkle-cycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ancestor = base.join("ws");
        let out_root = ancestor.join("sub").join("out");
        std::fs::create_dir_all(out_root.join("nested")).unwrap();
        std::fs::write(out_root.join("file.txt"), b"ok").unwrap();

        let abs_out_root = std::fs::canonicalize(&out_root).unwrap();
        let abs_ancestor = std::fs::canonicalize(&ancestor).unwrap();

        // 1. Absolute symlink pointing directly back to the output tree root.
        let self_link = out_root.join("nested").join("self_loop");
        make_dir_symlink(&abs_out_root, &self_link).unwrap();
        let mut blobs = BTreeMap::new();
        let err = tree_from_local_dir_ext(&out_root, DigestFn::Sha256, true, &mut blobs)
            .expect_err("symlink pointing to tree root must fail without stack overflow");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        remove_existing_entry(&self_link).unwrap();

        // 2. Absolute symlink pointing to an ancestor above the output tree root.
        let anc_link = out_root.join("nested").join("ancestor_loop");
        make_dir_symlink(&abs_ancestor, &anc_link).unwrap();
        let mut blobs = BTreeMap::new();
        let err = tree_from_local_dir_ext(&out_root, DigestFn::Sha256, true, &mut blobs)
            .expect_err("symlink pointing to ancestor directory must fail without stack overflow");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        remove_existing_entry(&anc_link).unwrap();

        // 3. Mutual cycle between two external directories (`ext_a -> ext_b -> ext_a`).
        let ext_a = base.join("ext_a");
        let ext_b = base.join("ext_b");
        std::fs::create_dir_all(&ext_a).unwrap();
        std::fs::create_dir_all(&ext_b).unwrap();
        let abs_ext_a = std::fs::canonicalize(&ext_a).unwrap();
        let abs_ext_b = std::fs::canonicalize(&ext_b).unwrap();
        let ext_a_to_b = ext_a.join("to_b");
        let ext_b_to_a = ext_b.join("to_a");
        let ext_entry = out_root.join("ext_entry");
        make_dir_symlink(&abs_ext_b, &ext_a_to_b).unwrap();
        make_dir_symlink(&abs_ext_a, &ext_b_to_a).unwrap();
        make_dir_symlink(&abs_ext_a, &ext_entry).unwrap();
        let mut blobs = BTreeMap::new();
        let err = tree_from_local_dir_ext(&out_root, DigestFn::Sha256, true, &mut blobs)
            .expect_err("mutual external directory symlink cycle must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Unlink cyclic directory symlinks explicitly before recursive temp cleanup.
        remove_existing_entry(&ext_entry).unwrap();
        remove_existing_entry(&ext_a_to_b).unwrap();
        remove_existing_entry(&ext_b_to_a).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tree_children_are_topologically_sorted_parents_before_children() {
        let base = std::env::temp_dir().join(format!("zel-merkle-topo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a/b/c")).unwrap();
        std::fs::write(base.join("a/b/c/f"), b"x").unwrap();
        let mut blobs = BTreeMap::new();
        let tree = tree_from_local_dir_ext(&base, DigestFn::Sha256, false, &mut blobs).unwrap();
        let f = DigestFn::Sha256;
        let index = |d: &Directory| {
            let h = f.digest(&d.encode_to_vec());
            tree.children
                .iter()
                .position(|c| f.digest(&c.encode_to_vec()) == h)
                .unwrap()
        };
        let root = tree.root.as_ref().unwrap();
        let mut prev = None;
        let mut cur = root;
        // Walk root -> a -> b -> c; each child must appear after its parent.
        for _ in 0..3 {
            let dn = &cur.directories[0];
            let child = tree
                .children
                .iter()
                .find(|c| f.digest(&c.encode_to_vec()) == *dn.digest.as_ref().unwrap())
                .unwrap();
            let i = index(child);
            if let Some(p) = prev {
                assert!(i > p, "child must follow parent");
            }
            prev = Some(i);
            cur = child;
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tree_from_local_dir_ext_preserves_sibling_dag_diamond_symlinks() {
        let base = std::env::temp_dir().join(format!("zel-merkle-diamond-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let shared = base.join("shared_external");
        let out_root = base.join("out");
        std::fs::create_dir_all(shared.join("inner")).unwrap();
        std::fs::write(shared.join("hello.txt"), b"shared-payload").unwrap();
        std::fs::write(shared.join("inner/deep.txt"), b"deep-payload").unwrap();
        std::fs::create_dir_all(&out_root).unwrap();

        let abs_shared = std::fs::canonicalize(&shared).unwrap();
        let first_link = out_root.join("first");
        let second_link = out_root.join("second");
        make_dir_symlink(&abs_shared, &first_link).unwrap();
        make_dir_symlink(&abs_shared, &second_link).unwrap();

        let mut blobs = BTreeMap::new();
        let tree = tree_from_local_dir_ext(&out_root, DigestFn::Sha256, false, &mut blobs)
            .expect("sibling symlinks to the same non-ancestor directory form a DAG diamond");

        let root = tree.root.as_ref().unwrap();
        let dir_names: Vec<_> = root.directories.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(dir_names, ["first", "second"]);
        assert_eq!(root.directories[0].digest, root.directories[1].digest);
        // Shared child Directory protos are deduplicated in `Tree.children`.
        assert_eq!(tree.children.len(), 2);

        let entries = flatten_tree(&tree, DigestFn::Sha256).unwrap();
        assert!(entries
            .iter()
            .any(|e| matches!(e, TreeEntry::File { path, .. } if path == "first/inner/deep.txt")));
        assert!(entries
            .iter()
            .any(|e| matches!(e, TreeEntry::File { path, .. } if path == "second/inner/deep.txt")));

        remove_existing_entry(&first_link).unwrap();
        remove_existing_entry(&second_link).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn windows_canonical_path_normalization_unifies_verbatim_nt_and_casing() {
        assert_eq!(
            normalize_windows_canonical_path(r"\\?\C:\Users\Runner\Out\"),
            normalize_windows_canonical_path(r"c:/users/runner/out")
        );
        assert_eq!(
            normalize_windows_canonical_path(r"\??\C:\Users\Runner\Out"),
            r"c:\users\runner\out"
        );
        assert_eq!(normalize_windows_canonical_path(r"\\?\C:\"), r"c:\");
        // Verbatim UNC (`\\?\UNC\...`), NT UNC (`\??\UNC\...`), and plain UNC (`\\...`)
        // must all normalize to the identical `\\server\share\dir` identity.
        let unc_verbatim = normalize_windows_canonical_path(r"\\?\UNC\Server\Share\Dir\");
        let unc_nt = normalize_windows_canonical_path(r"\??\UNC\server\share\dir");
        let unc_nt_mixed = normalize_windows_canonical_path(r"\??\Unc\Server\Share\Dir\");
        let unc_plain = normalize_windows_canonical_path(r"\\server\share\dir");
        assert_eq!(unc_verbatim, r"\\server\share\dir");
        assert_eq!(unc_nt, unc_verbatim);
        assert_eq!(unc_nt_mixed, unc_verbatim);
        assert_eq!(unc_plain, unc_verbatim);
        assert_eq!(
            strip_windows_prefix_case_insensitive(r"C:\Ws\ExecRoot\out\a", r"c:/ws/execroot/"),
            Some(r"out\a".to_string())
        );
    }

    #[test]
    fn windows_symlink_classification_handles_nt_prefixes_hints_and_dangling_targets() {
        let link = Path::new(r"C:\ws\execroot\out\link_node");

        // NT `\??\C:\...` junction target is stripped to `C:\...` and treated as absolute
        // (never joined onto `link.parent()`), classifying as a directory symlink when target exists.
        let (win_t, resolved, is_dir) = classify_windows_symlink(
            link,
            r"\??\C:\ext\shared_dir",
            SymlinkKindHint::Auto,
            true,
            false,
        );
        assert_eq!(win_t, r"C:\ext\shared_dir");
        assert_eq!(resolved, PathBuf::from(r"C:\ext\shared_dir"));
        assert!(is_dir);

        // NT `\??\UNC\...` target rewrites to `\\server\share\...` and is treated as absolute.
        let (win_unc, resolved_unc, is_dir_unc) = classify_windows_symlink(
            link,
            r"\??\UNC\Server\Share\dir",
            SymlinkKindHint::Auto,
            true,
            false,
        );
        assert_eq!(win_unc, r"\\Server\Share\dir");
        assert_eq!(resolved_unc, PathBuf::from(r"\\Server\Share\dir"));
        assert!(is_dir_unc);

        // Explicit `SymlinkKindHint::Dir` (`output_directory_symlinks` or declared tree output)
        // classifies even a dangling relative target as a directory symlink and rewrites `/` -> `\`.
        let (win_dangling_dir, _, is_dangling_dir) = classify_windows_symlink(
            link,
            "../dangling_future_dir",
            SymlinkKindHint::Dir,
            false,
            false,
        );
        assert_eq!(win_dangling_dir, r"..\dangling_future_dir");
        assert!(is_dangling_dir);

        // Explicit `SymlinkKindHint::File` (`output_file_symlinks`) classifies as file symlink
        // and rewrites `/` -> `\`.
        let (win_dangling_file, _, is_dangling_file) = classify_windows_symlink(
            link,
            "../dangling_file",
            SymlinkKindHint::File,
            false,
            false,
        );
        assert_eq!(win_dangling_file, r"..\dangling_file");
        assert!(!is_dangling_file);

        // `Auto` with trailing `/` or `\` on a dangling target classifies as a directory symlink
        // while stripping the trailing separator before Win32 `CreateSymbolicLinkW`.
        let (win_trailing, _, is_trailing_slash_dir) = classify_windows_symlink(
            link,
            "../dangling_dir/",
            SymlinkKindHint::Auto,
            false,
            false,
        );
        assert_eq!(win_trailing, r"..\dangling_dir");
        assert!(is_trailing_slash_dir);
    }

    #[test]
    fn windows_symlink_target_and_read_link_helpers_roundtrip_posix_and_win32_forms() {
        // POSIX relative targets must contain zero `/` forward slashes or trailing `\` when
        // passed to Win32 `CreateSymbolicLinkW` (preventing NTFS `ERROR_INVALID_NAME` / os error 123).
        assert_eq!(
            format_windows_symlink_target("../z_late/nested"),
            r"..\z_late\nested"
        );
        assert_eq!(
            format_windows_symlink_target("../dangling_dir/"),
            r"..\dangling_dir"
        );
        assert_eq!(format_windows_symlink_target("./sub//leaf/"), r".\sub\leaf");
        assert_eq!(format_windows_symlink_target("./"), ".");
        assert_eq!(format_windows_symlink_target("/"), r"\");
        assert_eq!(
            format_windows_symlink_target(r"\??\C:\Users\runner\dir/"),
            r"C:\Users\runner\dir"
        );
        assert_eq!(format_windows_symlink_target(r"\??\C:/"), r"C:\");
        assert_eq!(
            format_windows_symlink_target(r"\??\UNC\Server\Share\dir//sub/"),
            r"\\Server\Share\dir\sub"
        );

        // Junction path helper resolves `.` and `..` lexically into clean Win32 absolute paths.
        assert_eq!(
            normalize_windows_junction_path(r"C:\ws\execroot\out_a\..\out_b\sub\"),
            r"C:\ws\execroot\out_b\sub"
        );
        assert_eq!(
            normalize_windows_junction_path(r"\\Server\Share\ws\a\.\..\b/"),
            r"\\Server\Share\ws\b"
        );
        assert_eq!(normalize_windows_junction_path(r"C:\ws\.."), r"C:\");

        // Reading back a Windows symlink normalizes `\` -> `/` and strips NT `\??\` prefixes
        // for REAPI `SymlinkNode.target` / `OutputSymlink.target` upload parity.
        assert_eq!(
            normalize_windows_read_link_target(r"..\out_b\sub"),
            "../out_b/sub"
        );
        assert_eq!(
            normalize_windows_read_link_target(r"\??\C:\ws\out_b\sub"),
            "C:/ws/out_b/sub"
        );
        assert_eq!(
            normalize_windows_read_link_target(r"\??\UNC\Server\Share\dir"),
            "//Server/Share/dir"
        );
    }

    #[test]
    fn flatten_to_local_dir_plants_cross_subtree_directory_symlinks_traversably() {
        // `a_early/link_to_z -> ../z_late/nested` appears alphabetically BEFORE `z_late/nested`
        // in the `Tree`; two-pass materialization ensures `z_late/nested` already exists on disk
        // when `a_early/link_to_z` is planted, so Windows creates a directory symlink (`symlink_dir`)
        // that can be traversed both by `std::fs::read_dir` and `tree_from_local_dir`.
        let base = std::env::temp_dir().join(format!("zel-merkle-xtree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let c = MerkleTreeComputer::new(DigestFn::Sha256);
        let built = c
            .build(&[
                MerkleInput::symlink("a_early/link_to_z", "../z_late/nested"),
                MerkleInput::symlink("a_early/chain_to_z", "link_to_z"),
                MerkleInput::bytes(
                    "z_late/nested/payload.txt",
                    b"cross-tree-ok".to_vec(),
                    false,
                ),
            ])
            .unwrap();
        let mut children = Vec::new();
        for (dg, src) in &built.blobs {
            if *dg != built.root_digest {
                if let BlobSource::Bytes(b) = src {
                    if let Ok(dir_proto) = Directory::decode(b) {
                        if !dir_proto.files.is_empty()
                            || !dir_proto.directories.is_empty()
                            || !dir_proto.symlinks.is_empty()
                        {
                            children.push(dir_proto);
                        }
                    }
                }
            }
        }
        let tree = Tree {
            root: Some(built.root.clone()),
            children,
        };

        let dest = base.join("materialized");
        flatten_to_local_dir(&tree, DigestFn::Sha256, &dest, |dg| {
            match built.blobs.get(dg) {
                Some(BlobSource::Bytes(b)) => Ok(b.clone()),
                _ => Err(io::Error::new(io::ErrorKind::NotFound, "missing test blob")),
            }
        })
        .unwrap();

        assert_eq!(
            std::fs::read(dest.join("a_early/link_to_z/payload.txt")).unwrap(),
            b"cross-tree-ok"
        );
        assert_eq!(
            std::fs::read(dest.join("a_early/chain_to_z/payload.txt")).unwrap(),
            b"cross-tree-ok"
        );

        let mut reupload_blobs = BTreeMap::new();
        let reuploaded_early =
            tree_from_local_dir(&dest.join("a_early"), DigestFn::Sha256, &mut reupload_blobs)
                .unwrap();
        let early_root = reuploaded_early.root.unwrap();
        if !early_root.symlinks.is_empty() {
            let link_node = early_root
                .symlinks
                .iter()
                .find(|s| s.name == "link_to_z")
                .unwrap();
            assert_eq!(link_node.target, "../z_late/nested");
        } else {
            assert_eq!(early_root.directories.len(), 2);
        }

        let _ = remove_existing_entry(&dest.join("a_early/chain_to_z"));
        let _ = remove_existing_entry(&dest.join("a_early/link_to_z"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
