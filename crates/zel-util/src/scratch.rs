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

//! RAII guards for scratch files and directories.
//!
//! Java code cleans up with `try/finally`; in Rust the equivalent is a guard whose `Drop` runs on
//! every exit path (early `return`, `?`, panic). Cleanup is best effort, as in `finally`: a
//! failure to delete a scratch path cannot be reported from `drop` and must not mask the real
//! outcome. Code where a deletion failure matters should call `fs::remove_*` and handle the error
//! instead of using a guard.

use std::path::{Path, PathBuf};

/// Removes a scratch file or directory tree when dropped, unless [`ScratchPath::persist`] was
/// called. The path does not need to exist when the guard is dropped.
#[derive(Debug)]
pub struct ScratchPath {
    path: Option<PathBuf>,
}

impl ScratchPath {
    /// Guards `path`: it is removed (file, symlink or directory tree) on drop.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        // Normalize away trailing separators: `link/` resolves through a directory symlink, so
        // classifying it would delete the link's target tree instead of the link.
        let path: PathBuf = path.into().components().collect();
        Self { path: Some(path) }
    }

    pub fn path(&self) -> &Path {
        self.path.as_deref().expect("path is present until persist")
    }

    /// Disarms the guard (the scratch path was renamed into place or is meant to be kept) and
    /// returns the path.
    pub fn persist(mut self) -> PathBuf {
        self.path.take().expect("path is present until persist")
    }
}

impl Drop for ScratchPath {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => {
                let _ = std::fs::remove_dir_all(&path);
            }
            Ok(_) => {
                let _ = std::fs::remove_file(&path);
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zel-scratch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn removes_directory_tree_on_drop() {
        let d = dir("tree");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("a/b/f"), "x").unwrap();
        drop(ScratchPath::new(&d));
        assert!(!d.exists());
    }

    #[test]
    fn removes_file_on_drop_and_tolerates_missing_path() {
        let d = dir("file");
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("f");
        std::fs::write(&f, "x").unwrap();
        drop(ScratchPath::new(&f));
        assert!(!f.exists());
        drop(ScratchPath::new(d.join("never-created")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn removes_on_early_return() {
        fn work(p: &Path) -> Result<(), String> {
            let _g = ScratchPath::new(p);
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
            Err("boom".into())
        }
        let d = dir("early");
        assert!(work(&d).is_err());
        assert!(!d.exists());
    }

    #[test]
    fn persist_keeps_the_path() {
        let d = dir("persist");
        std::fs::create_dir_all(&d).unwrap();
        let kept = ScratchPath::new(&d).persist();
        assert_eq!(kept, d);
        assert!(d.exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlink_is_removed_without_following_it() {
        let d = dir("link");
        let target = d.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = d.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        drop(ScratchPath::new(&link));
        assert!(!link.exists() && target.is_dir());
        // A trailing separator must not make the guard follow the link.
        std::os::unix::fs::symlink(&target, &link).unwrap();
        std::fs::write(target.join("keep"), "x").unwrap();
        drop(ScratchPath::new(format!("{}/", link.display())));
        assert!(!link.exists() && target.join("keep").is_file());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
