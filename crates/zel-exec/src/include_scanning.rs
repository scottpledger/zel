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

//! Building blocks for include scanning.

use std::collections::HashMap;
use std::io;
use std::sync::Mutex;
use zel_vfs::{FileSystem, PathFragment};

/// Caches followed path-existence checks within a filesystem snapshot.
///
/// Callers must invalidate entries when paths may have changed, or create a new
/// cache for the next build. Errors other than a missing path are not cached.
pub struct PathExistenceCache<'a> {
    fs: &'a dyn FileSystem,
    entries: Mutex<HashMap<PathFragment, bool>>,
}

impl<'a> PathExistenceCache<'a> {
    pub fn new(fs: &'a dyn FileSystem) -> Self {
        Self {
            fs,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn exists(&self, path: &PathFragment) -> io::Result<bool> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(exists) = entries.get(path) {
            return Ok(*exists);
        }
        let exists = match self.fs.stat(path, true) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        entries.insert(path.clone(), exists);
        Ok(exists)
    }

    pub fn invalidate(&self, path: &PathFragment) {
        self.entries.lock().unwrap().remove(path);
    }

    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_vfs::InMemoryFileSystem;

    #[test]
    fn caches_hits_and_misses_until_invalidated() {
        let fs = InMemoryFileSystem::default();
        let path = PathFragment::create("/header.h");
        let cache = PathExistenceCache::new(&fs);

        assert!(!cache.exists(&path).unwrap());
        fs.write_file(&path, b"header").unwrap();
        assert!(!cache.exists(&path).unwrap());
        cache.invalidate(&path);
        assert!(cache.exists(&path).unwrap());
        fs.delete(&path).unwrap();
        assert!(cache.exists(&path).unwrap());
        cache.clear();
        assert!(!cache.exists(&path).unwrap());
    }

    #[test]
    fn follows_symlinks() {
        let fs = InMemoryFileSystem::default();
        let target = PathFragment::create("/target.h");
        let link = PathFragment::create("/link.h");
        fs.create_symbolic_link(&link, &target).unwrap();
        let cache = PathExistenceCache::new(&fs);
        assert!(!cache.exists(&link).unwrap());
        fs.write_file(&target, b"header").unwrap();
        cache.invalidate(&link);
        assert!(cache.exists(&link).unwrap());
    }

    #[test]
    fn errors_are_not_cached_as_missing_paths() {
        let fs = InMemoryFileSystem::default();
        let path = PathFragment::create("/loop.h");
        fs.create_symbolic_link(&path, &path).unwrap();
        let cache = PathExistenceCache::new(&fs);

        assert_eq!(
            cache.exists(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs.delete(&path).unwrap();
        fs.write_file(&path, b"header").unwrap();
        assert!(cache.exists(&path).unwrap());
    }
}
