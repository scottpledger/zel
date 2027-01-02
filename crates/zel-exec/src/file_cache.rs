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

//! Port of `com.google.devtools.build.lib.exec.SingleBuildFileCache`:
//! caches followed file stats/digests for source artifacts (at the source root) and non-derived
//! inputs (at the exec root). Non-regular files (directories, FIFOs, sockets, devices) are cached
//! as directory/non-file exceptions and never read or hashed.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, RwLock};
use zel_analysis::Artifact;
use zel_vfs::{FileSystem, PathFragment};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedFileMetadata {
    pub digest: Vec<u8>,
    pub size: u64,
    pub mtime_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileCacheError {
    Directory(String),
    IllegalState(String),
    Io(String),
}

impl std::fmt::Display for FileCacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Directory(m) | Self::IllegalState(m) | Self::Io(m) => f.write_str(m),
        }
    }
}

impl From<FileCacheError> for io::Error {
    fn from(e: FileCacheError) -> Self {
        io::Error::other(e.to_string())
    }
}

enum FsRef<'a> {
    Borrowed(&'a dyn FileSystem),
    Owned(Arc<dyn FileSystem>),
}

impl FsRef<'_> {
    fn as_fs(&self) -> &dyn FileSystem {
        match self {
            Self::Borrowed(f) => *f,
            Self::Owned(f) => f.as_ref(),
        }
    }
}

/// Caches metadata per exec path within a single build (`SingleBuildFileCache.java`).
pub struct SingleBuildFileCache<'a> {
    exec_root: PathFragment,
    source_root: Option<PathFragment>,
    relative_output_path: PathFragment,
    fs: FsRef<'a>,
    digest_fn: Option<crate::DigestFunction>,
    computed_digest_cache_limit: usize,
    cache: RwLock<HashMap<PathFragment, Result<CachedFileMetadata, FileCacheError>>>,
}

impl std::fmt::Debug for SingleBuildFileCache<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleBuildFileCache")
            .field("exec_root", &self.exec_root)
            .field("source_root", &self.source_root)
            .field("relative_output_path", &self.relative_output_path)
            .finish()
    }
}

impl SingleBuildFileCache<'static> {
    pub fn new_owned(
        exec_root: PathFragment,
        source_root: Option<PathFragment>,
        relative_output_path: PathFragment,
        fs: Arc<dyn FileSystem>,
        digest_fn: crate::DigestFunction,
    ) -> Self {
        Self {
            exec_root,
            source_root,
            relative_output_path,
            fs: FsRef::Owned(fs),
            digest_fn: Some(digest_fn),
            computed_digest_cache_limit: 0,
            cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn with_computed_digest_cache(mut self, max_entries: usize) -> Self {
        self.computed_digest_cache_limit = max_entries;
        self
    }
}

impl<'a> SingleBuildFileCache<'a> {
    pub fn new(
        exec_root: PathFragment,
        source_root: Option<PathFragment>,
        relative_output_path: PathFragment,
        fs: &'a dyn FileSystem,
    ) -> Self {
        Self {
            exec_root,
            source_root,
            relative_output_path,
            fs: FsRef::Borrowed(fs),
            digest_fn: None,
            computed_digest_cache_limit: 0,
            cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn get_artifact_metadata(
        &self,
        artifact: &Artifact,
    ) -> Result<CachedFileMetadata, FileCacheError> {
        if !artifact.is_source {
            return Err(FileCacheError::IllegalState(format!(
                "SingleBuildFileCache does not support derived artifact '{}'",
                artifact.exec_path
            )));
        }
        let disk_path = match &self.source_root {
            Some(sr) if artifact.owner_label.repository().is_main() => {
                sr.get_relative(&artifact.root_relative_path)
            }
            _ => self.exec_root.get_relative(&artifact.exec_path),
        };
        self.lookup_or_stat(&artifact.exec_path, &disk_path)
    }

    pub fn get_input_metadata(
        &self,
        exec_path: &PathFragment,
    ) -> Result<CachedFileMetadata, FileCacheError> {
        if !self.relative_output_path.is_empty()
            && exec_path.starts_with(&self.relative_output_path)
        {
            return Err(FileCacheError::IllegalState(format!(
                "SingleBuildFileCache does not support action input '{}' in the output tree",
                exec_path
            )));
        }
        let disk_path = self.exec_root.get_relative(exec_path);
        self.lookup_or_stat(exec_path, &disk_path)
    }

    fn lookup_or_stat(
        &self,
        exec_path: &PathFragment,
        disk_path: &PathFragment,
    ) -> Result<CachedFileMetadata, FileCacheError> {
        {
            let guard = self.cache.read().unwrap();
            if let Some(cached) = guard.get(exec_path) {
                return cached.clone();
            }
        }
        let fs = self.fs.as_fs();
        let computed = match fs.stat(disk_path, true) {
            Ok(st) => {
                if !st.is_file {
                    Err(FileCacheError::Directory(format!(
                        "Input is a directory: {}",
                        exec_path
                    )))
                } else {
                    let digest_res = match self.digest_fn {
                        Some(df) => crate::cached_file_digest_bytes(
                            df,
                            fs,
                            disk_path,
                            &st,
                            self.computed_digest_cache_limit,
                        ),
                        None => fs.get_digest(disk_path),
                    };
                    match digest_res {
                        Ok(digest) => Ok(CachedFileMetadata {
                            digest,
                            size: st.size,
                            mtime_ms: st.last_modified_time_ms,
                        }),
                        Err(e) => Err(FileCacheError::Io(e.to_string())),
                    }
                }
            }
            Err(e) => Err(FileCacheError::Io(e.to_string())),
        };
        let mut guard = self.cache.write().unwrap();
        guard
            .entry(exec_path.clone())
            .or_insert_with(|| computed.clone());
        computed
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;
    use zel_cmdline::Label;
    use zel_vfs::LocalFileSystem;

    #[test]
    fn caches_regular_files_at_source_root_and_rejects_directories_and_special_files() {
        let d = std::env::temp_dir().join(format!("zel-sbfc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let ws = d.join("ws");
        let er = d.join("ob/execroot/_main");
        std::fs::create_dir_all(ws.join("pkg/dir")).unwrap();
        std::fs::create_dir_all(&er).unwrap();
        // Source file exists in ws, NOT linked into execroot.
        std::fs::write(ws.join("pkg/src.txt"), b"hello").unwrap();
        std::fs::write(ws.join("pkg/dir/inner.txt"), b"inner").unwrap();

        let fs = LocalFileSystem::default();
        let cache = SingleBuildFileCache::new(
            PathFragment::create(&er.to_string_lossy()),
            Some(PathFragment::create(&ws.to_string_lossy())),
            PathFragment::create("bazel-out"),
            &fs,
        );

        let src_art = Artifact::source(
            PathFragment::create("pkg/src.txt"),
            Label::parse_canonical("//pkg:t").unwrap(),
        );
        let meta = cache.get_artifact_metadata(&src_art).unwrap();
        assert_eq!(meta.size, 5);

        let dir_art = Artifact::source(
            PathFragment::create("pkg/dir"),
            Label::parse_canonical("//pkg:t").unwrap(),
        );
        let err = cache.get_artifact_metadata(&dir_art).unwrap_err();
        assert!(matches!(err, FileCacheError::Directory(_)), "{err:?}");

        // Special file (FIFO) must not block or read bytes.
        #[cfg(unix)]
        {
            let fifo = er.join("my.fifo");
            let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            extern "C" {
                fn mkfifo(pathname: *const std::ffi::c_char, mode: u32) -> i32;
            }
            assert_eq!(unsafe { mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            let err = cache
                .get_input_metadata(&PathFragment::create("my.fifo"))
                .unwrap_err();
            assert!(matches!(err, FileCacheError::Directory(_)), "{err:?}");
        }

        // Derived artifact throws IllegalState.
        let derived = Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("pkg/out"),
            Label::parse_canonical("//pkg:t").unwrap(),
        );
        assert!(matches!(
            cache.get_artifact_metadata(&derived),
            Err(FileCacheError::IllegalState(_))
        ));
    }

    /// Many readers hit a primed entry at once, and a miss inserted meanwhile is visible to all
    /// of them afterwards (and is stat'ed once).
    #[test]
    fn concurrent_hits_and_a_concurrent_miss_all_see_consistent_metadata() {
        let d = std::env::temp_dir().join(format!("zel-sbfc-conc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("hot"), b"hot").unwrap();
        std::fs::write(d.join("cold"), b"colder").unwrap();
        let fs = LocalFileSystem::default();
        let cache = SingleBuildFileCache::new(
            PathFragment::create(&d.to_string_lossy()),
            None,
            PathFragment::create("bazel-out"),
            &fs,
        );
        let hot = PathFragment::create("hot");
        let cold = PathFragment::create("cold");
        let first = cache.get_input_metadata(&hot).unwrap();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..1000 {
                        assert_eq!(cache.get_input_metadata(&hot).unwrap().size, first.size);
                    }
                });
            }
            s.spawn(|| assert_eq!(cache.get_input_metadata(&cold).unwrap().size, 6));
        });
        assert_eq!(cache.get_input_metadata(&cold).unwrap().size, 6);
        let _ = std::fs::remove_dir_all(&d);
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(crate) struct CountingFs {
        pub(crate) inner: LocalFileSystem,
        pub(crate) reads: Arc<AtomicUsize>,
        /// Number of `stat` calls.
        pub(crate) stats: AtomicUsize,
    }
    impl FileSystem for CountingFs {
        fn stat(&self, path: &PathFragment, follow: bool) -> io::Result<zel_vfs::FileStatus> {
            self.stats.fetch_add(1, Ordering::SeqCst);
            self.inner.stat(path, follow)
        }
        fn read_file(&self, path: &PathFragment) -> io::Result<Vec<u8>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read_file(path)
        }
        fn write_file(&self, path: &PathFragment, content: &[u8]) -> io::Result<()> {
            self.inner.write_file(path, content)
        }
        fn create_directory(&self, path: &PathFragment) -> io::Result<bool> {
            self.inner.create_directory(path)
        }
        fn delete(&self, path: &PathFragment) -> io::Result<bool> {
            self.inner.delete(path)
        }
        fn readdir(&self, path: &PathFragment) -> io::Result<Vec<zel_vfs::Dirent>> {
            self.inner.readdir(path)
        }
        fn read_symbolic_link(&self, path: &PathFragment) -> io::Result<PathFragment> {
            self.inner.read_symbolic_link(path)
        }
        fn create_symbolic_link(
            &self,
            link: &PathFragment,
            target: &PathFragment,
        ) -> io::Result<()> {
            self.inner.create_symbolic_link(link, target)
        }
        fn rename(&self, src: &PathFragment, dst: &PathFragment) -> io::Result<()> {
            self.inner.rename(src, dst)
        }
        fn digest_hash_function(&self) -> zel_vfs::DigestHashFunction {
            self.inner.digest_hash_function()
        }
        fn create_directory_and_parents(&self, path: &PathFragment) -> io::Result<()> {
            self.inner.create_directory_and_parents(path)
        }
        fn set_last_modified_time(&self, path: &PathFragment, mtime_ms: i64) -> io::Result<()> {
            self.inner.set_last_modified_time(path, mtime_ms)
        }
    }

    #[test]
    fn computed_digest_cache_reuses_unchanged_files_and_invalidates_on_edit() {
        let d = std::env::temp_dir().join(format!("zel-sbfc-digest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let ws = d.join("ws");
        let er = d.join("ob/execroot/_main");
        std::fs::create_dir_all(ws.join("pkg")).unwrap();
        std::fs::create_dir_all(&er).unwrap();
        let file = ws.join("pkg/stable.txt");
        std::fs::write(&file, b"version-one").unwrap();

        // Set mtime > 2s in the past so the file is outside the racy-mtime window.
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(past)
            .unwrap();

        let reads = Arc::new(AtomicUsize::new(0));
        let fs: Arc<dyn FileSystem> = Arc::new(CountingFs {
            inner: LocalFileSystem::default(),
            reads: Arc::clone(&reads),
            stats: AtomicUsize::new(0),
        });
        let art = Artifact::source(
            PathFragment::create("pkg/stable.txt"),
            Label::parse_canonical("//pkg:t").unwrap(),
        );

        let mk_cache = || {
            SingleBuildFileCache::new_owned(
                PathFragment::create(&er.to_string_lossy()),
                Some(PathFragment::create(&ws.to_string_lossy())),
                PathFragment::create("bazel-out"),
                Arc::clone(&fs),
                crate::DigestFunction::Sha256,
            )
            .with_computed_digest_cache(50_000)
        };

        let m1 = mk_cache().get_artifact_metadata(&art).unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        // Fresh SingleBuildFileCache for the next build must reuse the cached digest without reading.
        let m2 = mk_cache().get_artifact_metadata(&art).unwrap();
        assert_eq!(m2.digest, m1.digest);
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        // Editing the file (even within the racy window) must bypass/invalidate the cached digest.
        std::fs::write(&file, b"version-two-edited").unwrap();
        let m3 = mk_cache().get_artifact_metadata(&art).unwrap();
        assert_ne!(m3.digest, m1.digest);
        assert_eq!(reads.load(Ordering::SeqCst), 2);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn computed_digests_of_a_working_set_larger_than_the_capacity_are_kept() {
        let d = std::env::temp_dir().join(format!("zel-sbfc-working-set-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let ws = d.join("ws");
        let er = d.join("ob/execroot/_main");
        std::fs::create_dir_all(ws.join("pkg")).unwrap();
        std::fs::create_dir_all(&er).unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        let mut arts = Vec::new();
        for i in 0..40 {
            let f = ws.join(format!("pkg/f{i}.txt"));
            std::fs::write(&f, format!("content {i}")).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&f)
                .unwrap()
                .set_modified(past)
                .unwrap();
            arts.push(Artifact::source(
                PathFragment::create(&format!("pkg/f{i}.txt")),
                Label::parse_canonical("//pkg:t").unwrap(),
            ));
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let fs: Arc<dyn FileSystem> = Arc::new(CountingFs {
            inner: LocalFileSystem::default(),
            reads: Arc::clone(&reads),
            stats: AtomicUsize::new(0),
        });
        // A capacity of 8 is far below the 40 files each build uses: every build still finds
        // the digests of the previous one instead of evicting them in a cycle.
        let build = || {
            let c = SingleBuildFileCache::new_owned(
                PathFragment::create(&er.to_string_lossy()),
                Some(PathFragment::create(&ws.to_string_lossy())),
                PathFragment::create("bazel-out"),
                Arc::clone(&fs),
                crate::DigestFunction::Sha256,
            )
            .with_computed_digest_cache(8);
            for a in &arts {
                c.get_artifact_metadata(a).unwrap();
            }
        };
        build();
        assert_eq!(reads.load(Ordering::SeqCst), 40);
        build();
        build();
        assert_eq!(reads.load(Ordering::SeqCst), 40);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn computed_digest_cache_never_serves_stale_digest_for_zero_node_id_or_switched_target() {
        use std::sync::atomic::{AtomicU64, Ordering};

        struct StubFs {
            node_id: Arc<AtomicU64>,
            content: Arc<Mutex<Vec<u8>>>,
            mtime_ms: u64,
        }
        impl FileSystem for StubFs {
            fn stat(&self, _path: &PathFragment, _follow: bool) -> io::Result<zel_vfs::FileStatus> {
                let len = self.content.lock().unwrap().len() as u64;
                Ok(zel_vfs::FileStatus {
                    is_file: true,
                    is_directory: false,
                    is_symlink: false,
                    is_special_file: false,
                    size: len,
                    last_modified_time_ms: self.mtime_ms,
                    last_change_time_ms: self.mtime_ms,
                    permissions: 0o644,
                    node_id: self.node_id.load(Ordering::SeqCst),
                })
            }
            fn read_file(&self, _path: &PathFragment) -> io::Result<Vec<u8>> {
                Ok(self.content.lock().unwrap().clone())
            }
            fn write_file(&self, _path: &PathFragment, _content: &[u8]) -> io::Result<()> {
                unimplemented!()
            }
            fn create_directory(&self, _path: &PathFragment) -> io::Result<bool> {
                unimplemented!()
            }
            fn delete(&self, _path: &PathFragment) -> io::Result<bool> {
                unimplemented!()
            }
            fn readdir(&self, _path: &PathFragment) -> io::Result<Vec<zel_vfs::Dirent>> {
                unimplemented!()
            }
            fn read_symbolic_link(&self, _path: &PathFragment) -> io::Result<PathFragment> {
                unimplemented!()
            }
            fn create_symbolic_link(
                &self,
                _link: &PathFragment,
                _target: &PathFragment,
            ) -> io::Result<()> {
                unimplemented!()
            }
            fn rename(&self, _src: &PathFragment, _dst: &PathFragment) -> io::Result<()> {
                unimplemented!()
            }
            fn digest_hash_function(&self) -> zel_vfs::DigestHashFunction {
                zel_vfs::DigestHashFunction::Sha256
            }
            fn create_directory_and_parents(&self, _path: &PathFragment) -> io::Result<()> {
                unimplemented!()
            }
            fn set_last_modified_time(
                &self,
                _path: &PathFragment,
                _mtime_ms: i64,
            ) -> io::Result<()> {
                unimplemented!()
            }
        }

        // Fixed mtime well outside the 2-second racy window.
        let old_mtime_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            - 60_000;
        let node_id = Arc::new(AtomicU64::new(0));
        let content = Arc::new(Mutex::new(b"from_v1\n".to_vec()));
        let fs: Arc<dyn FileSystem> = Arc::new(StubFs {
            node_id: Arc::clone(&node_id),
            content: Arc::clone(&content),
            mtime_ms: old_mtime_ms,
        });
        let exec_root = PathFragment::create(&format!("/zel-sbfc-zero-nid-{}", std::process::id()));
        let ext_path = PathFragment::create("external/dep_mod+/val.txt");

        let mk_cache = || {
            SingleBuildFileCache::new_owned(
                exec_root.clone(),
                None,
                PathFragment::create("bazel-out"),
                Arc::clone(&fs),
                crate::DigestFunction::Sha256,
            )
            .with_computed_digest_cache(50_000)
        };

        // 1. With node_id == 0, identical size (8 bytes) and identical old mtime MUST NOT serve
        //    a stale cached digest when content changes from "from_v1\n" to "from_v2\n".
        let d1 = mk_cache().get_input_metadata(&ext_path).unwrap().digest;
        *content.lock().unwrap() = b"from_v2\n".to_vec();
        let d2 = mk_cache().get_input_metadata(&ext_path).unwrap().digest;
        assert_ne!(
            d1, d2,
            "node_id == 0 must never return a stale cached digest"
        );

        // 2. With non-zero node_ids, switching to a distinct file (different node_id, same size
        //    and same old mtime) immediately yields the new digest.
        node_id.store(1001, Ordering::SeqCst);
        *content.lock().unwrap() = b"from_v1\n".to_vec();
        let dn1 = mk_cache().get_input_metadata(&ext_path).unwrap().digest;
        node_id.store(1002, Ordering::SeqCst);
        *content.lock().unwrap() = b"from_v2\n".to_vec();
        let dn2 = mk_cache().get_input_metadata(&ext_path).unwrap().digest;
        assert_ne!(dn1, dn2, "distinct node_id must invalidate cached digest");

        // 3. Prefix invalidation clears cached entries under exec_root even if node_id stays fixed.
        *content.lock().unwrap() = b"from_v3\n".to_vec();
        crate::invalidate_computed_digests_under_prefix(exec_root.path_string());
        let dn3 = mk_cache().get_input_metadata(&ext_path).unwrap().digest;
        assert_ne!(
            dn2, dn3,
            "prefix invalidation must evict cached digest entries"
        );
    }
}
