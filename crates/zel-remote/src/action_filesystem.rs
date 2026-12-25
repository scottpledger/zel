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

//! Union of the local execroot and remote output metadata, with lazy subtree reads.

use crate::spawn_runner::MaterializeError;
use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path};
use std::sync::{Arc, RwLock};
use std::time::Instant;
use zel_proto::reapi::Digest;
use zel_vfs::{DigestHashFunction, Dirent, DirentType, FileStatus, FileSystem, PathFragment};

#[derive(Debug, Clone)]
pub(crate) struct RemoteOutput {
    pub digest: Digest,
    pub executable: bool,
    pub expires_at: Instant,
}

pub(crate) type RemoteOutputs = Arc<RwLock<BTreeMap<String, RemoteOutput>>>;

/// The entries of `map` whose key starts with `prefix`, found by a range scan so the cost depends
/// on the number of matches, not on the size of the map (it holds every unmaterialized output of
/// a build, and every input of every action asks about its descendants).
pub(crate) fn entries_under<'a, V>(
    map: &'a BTreeMap<String, V>,
    prefix: &'a str,
) -> impl Iterator<Item = (&'a String, &'a V)> + 'a {
    map.range::<str, _>((
        std::ops::Bound::Included(prefix),
        std::ops::Bound::Unbounded,
    ))
    .take_while(move |(k, _)| k.starts_with(prefix))
}

/// Removes `path` and everything under `path/` from `map`.
pub(crate) fn remove_tree<V>(map: &mut BTreeMap<String, V>, path: &str) {
    map.remove(path);
    let prefix = format!("{path}/");
    let keys: Vec<String> = entries_under(map, &prefix)
        .map(|(k, _)| k.clone())
        .collect();
    for k in keys {
        map.remove(&k);
    }
}
type Fetch<'a> = dyn Fn(&Digest) -> io::Result<Vec<u8>> + Send + Sync + 'a;

pub struct SubtreeMaterializer<'a> {
    root: PathFragment,
    outputs: RemoteOutputs,
    fetch: &'a Fetch<'a>,
    /// `--remote_download_symlink_template`: link instead of downloading when non-empty.
    symlink_template: String,
}

impl<'a> SubtreeMaterializer<'a> {
    pub(crate) fn new(root: PathFragment, outputs: RemoteOutputs, fetch: &'a Fetch<'a>) -> Self {
        Self {
            root,
            outputs,
            fetch,
            symlink_template: String::new(),
        }
    }

    pub(crate) fn with_symlink_template(mut self, template: String) -> Self {
        self.symlink_template = template;
        self
    }

    pub fn materialize(&self, paths: &[String]) -> Result<usize, MaterializeError> {
        let mut count = 0;
        for path in paths {
            count += self.materialize_one(path, 0)?;
        }
        Ok(count)
    }

    fn materialize_one(&self, path: &str, hops: usize) -> Result<usize, MaterializeError> {
        let fail = |message| MaterializeError {
            message,
            lost_path: None,
        };
        if hops > 32 {
            return Err(fail(format!(
                "Too many levels of symbolic links while materializing {path}"
            )));
        }
        if Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err(fail(format!("Invalid execroot-relative path: {path}")));
        }
        let normalized = PathFragment::create(path);
        let path = normalized.path_string();
        let root = Path::new(self.root.path_string());
        // Resolve ancestor links too: tree artifacts may be reached through directory aliases.
        let components: Vec<_> = Path::new(path).components().collect();
        let mut prefix = std::path::PathBuf::new();
        for (i, component) in components.iter().enumerate() {
            prefix.push(component.as_os_str());
            let full = root.join(&prefix);
            if zel_vfs::is_junction_or_symlink(&full) {
                let target = std::fs::read_link(&full).map_err(|e| fail(e.to_string()))?;
                if let Some(relative) = crate::spawn_runner::resolve_execroot_symlink(
                    &prefix.to_string_lossy(),
                    &target,
                    root,
                ) {
                    let mut resolved = std::path::PathBuf::from(relative);
                    for suffix in &components[i + 1..] {
                        resolved.push(suffix.as_os_str());
                    }
                    return self.materialize_one(&resolved.to_string_lossy(), hops + 1);
                }
                return Ok(0);
            }
        }
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        // Hold the metadata lock through commit so a newer remote result cannot be
        // removed or overwritten by an older in-flight materialization.
        let mut outputs = self.outputs.write().unwrap();
        let items: Vec<_> = outputs
            .get_key_value(path)
            .into_iter()
            .chain(entries_under(&outputs, &prefix))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let mut count = 0;
        for (key, value) in items {
            let mut ancestor = root.to_path_buf();
            for component in Path::new(&key).components() {
                if !matches!(component, Component::Normal(_)) {
                    return Err(fail(format!("Invalid remote output path: {key}")));
                }
                ancestor.push(component.as_os_str());
                if zel_vfs::is_junction_or_symlink(&ancestor) {
                    let resolved =
                        std::fs::canonicalize(&ancestor).map_err(|e| fail(e.to_string()))?;
                    let canonical_root =
                        std::fs::canonicalize(root).map_err(|e| fail(e.to_string()))?;
                    if !resolved.starts_with(canonical_root) {
                        return Err(fail(format!(
                            "Remote output escapes execroot through symlink: {key}"
                        )));
                    }
                }
            }
            if !self.symlink_template.is_empty() && value.digest.size_bytes > 0 {
                let dest = root.join(&key);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| fail(format!("Failed to write {key}: {e}")))?;
                }
                let target = crate::spawn_runner::expand_symlink_template(
                    &self.symlink_template,
                    &value.digest,
                );
                let _ = crate::merkle::remove_existing_entry(&dest);
                crate::merkle::plant_symlink(&dest, &target, crate::merkle::SymlinkKindHint::File)
                    .map_err(|e| fail(format!("Failed to write {key}: {e}")))?;
                outputs.remove(&key);
                count += 1;
                continue;
            }
            let bytes = (self.fetch)(&value.digest).map_err(|e| MaterializeError {
                lost_path: (e.kind() == io::ErrorKind::NotFound).then(|| key.clone()),
                message: format!("Failed to download {key}: {e}"),
            })?;
            crate::spawn_runner::write_atomic_output(&root.join(&key), &bytes, value.executable)
                .map_err(|e| fail(format!("Failed to write {key}: {e}")))?;
            outputs.remove(&key);
            count += 1;
        }
        Ok(count)
    }
}

pub struct RemoteActionFileSystem {
    local: Arc<dyn FileSystem>,
    root: PathFragment,
    outputs: RemoteOutputs,
    fetch: Arc<Fetch<'static>>,
    symlink_template: String,
}

impl RemoteActionFileSystem {
    pub(crate) fn with_symlink_template(mut self, template: String) -> Self {
        self.symlink_template = template;
        self
    }

    pub(crate) fn new(
        local: Arc<dyn FileSystem>,
        root: PathFragment,
        outputs: RemoteOutputs,
        fetch: Arc<Fetch<'static>>,
    ) -> Self {
        Self {
            local,
            root,
            outputs,
            fetch,
            symlink_template: String::new(),
        }
    }

    fn relative(&self, path: &PathFragment) -> Option<String> {
        path.relative_to(&self.root)
            .ok()
            .map(|p| p.path_string().to_string())
    }

    fn remote_relative(&self, path: &PathFragment, follow: bool) -> io::Result<Option<String>> {
        let Some(mut relative) = self.relative(path) else {
            return Ok(None);
        };
        for _ in 0..=32 {
            let parts: Vec<_> = relative.split('/').collect();
            let mut prefix = std::path::PathBuf::new();
            let mut next = None;
            for (i, part) in parts.iter().enumerate() {
                prefix.push(part);
                if i + 1 == parts.len() && !follow {
                    break;
                }
                let full = Path::new(self.root.path_string()).join(&prefix);
                if zel_vfs::is_junction_or_symlink(&full) {
                    let target = std::fs::read_link(full)?;
                    let Some(resolved) = crate::spawn_runner::resolve_execroot_symlink(
                        &prefix.to_string_lossy(),
                        &target,
                        Path::new(self.root.path_string()),
                    ) else {
                        return Ok(None);
                    };
                    next = Some(if i + 1 < parts.len() {
                        format!("{resolved}/{}", parts[i + 1..].join("/"))
                    } else {
                        resolved
                    });
                    break;
                }
            }
            match next {
                Some(value) => relative = value,
                None => return Ok(Some(relative)),
            }
        }
        Err(io::Error::other("Too many levels of symbolic links"))
    }

    fn invalidate(&self, path: &PathFragment) {
        self.invalidate_relative(self.relative(path));
    }

    fn invalidate_relative(&self, relative: Option<String>) {
        if let Some(relative) = relative {
            let prefix = format!("{relative}/");
            self.outputs
                .write()
                .unwrap()
                .retain(|key, _| *key != relative && !key.starts_with(&prefix));
        }
    }

    fn materialize(&self, path: &PathFragment) -> io::Result<()> {
        if let Some(relative) = self.remote_relative(path, true)? {
            SubtreeMaterializer::new(self.root.clone(), self.outputs.clone(), self.fetch.as_ref())
                .with_symlink_template(self.symlink_template.clone())
                .materialize(&[relative])
                .map_err(|e| {
                    io::Error::new(
                        if e.lost_path.is_some() {
                            io::ErrorKind::NotFound
                        } else {
                            io::ErrorKind::Other
                        },
                        e.message,
                    )
                })?;
        }
        Ok(())
    }
}

impl FileSystem for RemoteActionFileSystem {
    fn digest_hash_function(&self) -> DigestHashFunction {
        self.local.digest_hash_function()
    }

    fn stat(&self, path: &PathFragment, follow: bool) -> io::Result<FileStatus> {
        if let Some(relative) = self.remote_relative(path, follow)? {
            let outputs = self.outputs.read().unwrap();
            let remote = outputs.get(&relative);
            let directory = remote.is_none()
                && entries_under(&outputs, &format!("{relative}/"))
                    .next()
                    .is_some();
            if remote.is_some() || directory {
                return Ok(FileStatus {
                    is_file: remote.is_some(),
                    is_directory: directory,
                    is_symlink: false,
                    is_special_file: false,
                    size: remote.map_or(0, |o| o.digest.size_bytes.max(0) as u64),
                    last_modified_time_ms: 0,
                    last_change_time_ms: 0,
                    permissions: if remote.is_some_and(|o| !o.executable) {
                        0o644
                    } else {
                        0o755
                    },
                    node_id: 0,
                });
            }
        }
        self.local.stat(path, follow)
    }

    fn read_file(&self, path: &PathFragment) -> io::Result<Vec<u8>> {
        self.materialize(path)?;
        self.local.read_file(path)
    }

    fn write_file(&self, path: &PathFragment, content: &[u8]) -> io::Result<()> {
        let relative = self.remote_relative(path, true)?;
        self.local.write_file(path, content)?;
        self.invalidate_relative(relative);
        Ok(())
    }

    fn create_directory(&self, path: &PathFragment) -> io::Result<bool> {
        self.local.create_directory(path)
    }
    fn create_directory_and_parents(&self, path: &PathFragment) -> io::Result<()> {
        self.local.create_directory_and_parents(path)
    }

    fn readdir(&self, path: &PathFragment) -> io::Result<Vec<Dirent>> {
        let mut entries: BTreeMap<String, DirentType> = match self.local.readdir(path) {
            Ok(entries) => entries
                .into_iter()
                .map(|e| (e.name, e.dirent_type))
                .collect(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e),
        };
        if let Some(relative) = self.remote_relative(path, true)? {
            let prefix = if relative.is_empty() {
                String::new()
            } else {
                format!("{relative}/")
            };
            for key in self.outputs.read().unwrap().keys() {
                if let Some(rest) = key.strip_prefix(&prefix) {
                    if let Some((name, _)) = rest.split_once('/') {
                        entries.insert(name.into(), DirentType::Directory);
                    } else {
                        entries.insert(rest.into(), DirentType::File);
                    }
                }
            }
        }
        if entries.is_empty() && !self.stat(path, true)?.is_directory {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "not a directory",
            ));
        }
        Ok(entries
            .into_iter()
            .map(|(name, dirent_type)| Dirent { name, dirent_type })
            .collect())
    }

    fn delete(&self, path: &PathFragment) -> io::Result<bool> {
        let remote = self.stat(path, false).is_ok();
        let local = self.local.delete(path)?;
        self.invalidate(path);
        Ok(local || remote)
    }

    fn rename(&self, source: &PathFragment, target: &PathFragment) -> io::Result<()> {
        self.materialize(source)?;
        self.local.rename(source, target)?;
        self.invalidate(source);
        self.invalidate(target);
        Ok(())
    }

    fn create_symbolic_link(&self, path: &PathFragment, target: &PathFragment) -> io::Result<()> {
        self.local.create_symbolic_link(path, target)?;
        self.invalidate(path);
        Ok(())
    }
    fn create_symbolic_link_raw(&self, path: &PathFragment, target: &str) -> io::Result<()> {
        self.local.create_symbolic_link_raw(path, target)?;
        self.invalidate(path);
        Ok(())
    }
    fn read_symbolic_link(&self, path: &PathFragment) -> io::Result<PathFragment> {
        self.local.read_symbolic_link(path)
    }
    fn read_symbolic_link_raw(&self, path: &PathFragment) -> io::Result<String> {
        self.local.read_symbolic_link_raw(path)
    }
    fn chmod(&self, path: &PathFragment, mode: u32) -> io::Result<()> {
        self.materialize(path)?;
        self.local.chmod(path, mode)
    }
    fn set_last_modified_time(&self, path: &PathFragment, time: i64) -> io::Result<()> {
        self.materialize(path)?;
        self.local.set_last_modified_time(path, time)
    }
    fn get_fast_digest(&self, path: &PathFragment) -> io::Result<Option<Vec<u8>>> {
        if let Some(relative) = self.remote_relative(path, true)? {
            if let Some(output) = self.outputs.read().unwrap().get(&relative) {
                if Instant::now() < output.expires_at {
                    return Ok(zel_util::from_hex(&output.digest.hash));
                }
                return Ok(None);
            }
        }
        self.local.get_fast_digest(path)
    }
    fn get_digest(&self, path: &PathFragment) -> io::Result<Vec<u8>> {
        if let Some(digest) = self.get_fast_digest(path)? {
            return Ok(digest);
        }
        let bytes = self.read_file(path)?;
        Ok(self.digest_hash_function().hash_bytes(&bytes))
    }
}

#[cfg(test)]
#[path = "action_filesystem_tests.rs"]
mod tests;
