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

use super::*;
use crate::digest::DigestFn;
use std::sync::atomic::{AtomicUsize, Ordering};
use zel_vfs::LocalFileSystem;

fn fixture() -> (RemoteActionFileSystem, std::path::PathBuf, Arc<AtomicUsize>) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "zel-union-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(root.join("tree")).unwrap();
    std::fs::write(root.join("tree/local"), b"local").unwrap();
    let outputs = Arc::new(RwLock::new(BTreeMap::from([
        (
            "tree/remote".into(),
            RemoteOutput {
                digest: DigestFn::Sha256.digest(b"remote"),
                executable: true,
                expires_at: Instant::now() + std::time::Duration::from_secs(60),
            },
        ),
        (
            "virtual/child".into(),
            RemoteOutput {
                digest: DigestFn::Sha256.digest(b"remote"),
                executable: false,
                expires_at: Instant::now() + std::time::Duration::from_secs(60),
            },
        ),
    ])));
    let reads = Arc::new(AtomicUsize::new(0));
    let reads_clone = reads.clone();
    let fs = RemoteActionFileSystem::new(
        Arc::new(LocalFileSystem::default()),
        PathFragment::create(&root.to_string_lossy()),
        outputs,
        Arc::new(move |_| {
            reads_clone.fetch_add(1, Ordering::Relaxed);
            Ok(b"remote".to_vec())
        }),
    );
    (fs, root, reads)
}

#[test]
fn metadata_and_directory_union_do_not_fetch_bytes() {
    let (fs, root, reads) = fixture();
    let tree = PathFragment::create(&root.join("tree").to_string_lossy());
    let remote = tree.get_relative_str("remote");
    assert_eq!(fs.stat(&remote, true).unwrap().size, 6);
    assert_eq!(
        fs.get_digest(&remote).unwrap(),
        zel_util::from_hex(&DigestFn::Sha256.hash(b"remote")).unwrap()
    );
    assert_eq!(
        fs.readdir(&tree)
            .unwrap()
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        ["local", "remote"]
    );
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    assert_eq!(fs.read_file(&remote).unwrap(), b"remote");
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    assert_eq!(fs.read_file(&remote).unwrap(), b"remote");
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn local_mutations_supersede_remote_metadata() {
    let (fs, root, reads) = fixture();
    let remote = PathFragment::create(&root.join("tree/remote").to_string_lossy());
    fs.write_file(&remote, b"replacement").unwrap();
    assert_eq!(fs.read_file(&remote).unwrap(), b"replacement");
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    let child = PathFragment::create(&root.join("virtual/child").to_string_lossy());
    assert!(fs.delete(&child).unwrap());
    assert!(!fs.exists(&child, true));
    assert!(fs
        .readdir(&PathFragment::create(
            &root.join("absent").to_string_lossy()
        ))
        .is_err());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn expired_metadata_requires_fetch_and_lost_blobs_keep_metadata() {
    let (fs, root, reads) = fixture();
    let path = PathFragment::create(&root.join("tree/remote").to_string_lossy());
    fs.outputs
        .write()
        .unwrap()
        .get_mut("tree/remote")
        .unwrap()
        .expires_at = Instant::now();
    assert!(fs.get_fast_digest(&path).unwrap().is_none());
    assert_eq!(
        fs.get_digest(&path).unwrap(),
        zel_util::from_hex(&DigestFn::Sha256.hash(b"remote")).unwrap()
    );
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    let missing = |_digest: &Digest| Err(io::Error::new(io::ErrorKind::NotFound, "evicted"));
    let materializer = SubtreeMaterializer::new(fs.root.clone(), fs.outputs.clone(), &missing);
    assert_eq!(
        materializer
            .materialize(&["virtual".into()])
            .unwrap_err()
            .lost_path,
        Some("virtual/child".into())
    );
    assert!(fs.outputs.read().unwrap().contains_key("virtual/child"));
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn directory_symlinks_materialize_subtrees_and_escaping_paths_fail() {
    let (fs, root, _) = fixture();
    std::os::unix::fs::symlink("tree", root.join("alias")).unwrap();
    let alias = PathFragment::create(&root.join("alias/remote").to_string_lossy());
    assert!(fs.stat(&alias, true).unwrap().is_file);
    assert!(
        fs.stat(
            &PathFragment::create(&root.join("alias").to_string_lossy()),
            false
        )
        .unwrap()
        .is_symlink
    );
    assert_eq!(fs.read_file(&alias).unwrap(), b"remote");
    let materializer =
        SubtreeMaterializer::new(fs.root.clone(), fs.outputs.clone(), fs.fetch.as_ref());
    assert!(materializer.materialize(&["../outside".into()]).is_err());
    assert!(materializer.materialize(&["/outside".into()]).is_err());
    assert_eq!(materializer.materialize(&["virtual".into()]).unwrap(), 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn writing_through_directory_alias_supersedes_remote_target() {
    let (fs, root, reads) = fixture();
    std::os::unix::fs::symlink("tree", root.join("alias")).unwrap();
    let path = PathFragment::create(&root.join("alias/remote").to_string_lossy());
    fs.write_file(&path, b"local").unwrap();
    assert_eq!(fs.read_file(&path).unwrap(), b"local");
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    assert!(!fs.outputs.read().unwrap().contains_key("tree/remote"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn entries_under_and_remove_tree_only_touch_the_directory() {
    let mut m: BTreeMap<String, u32> = BTreeMap::new();
    for (i, k) in ["a", "a-b", "a.b", "a/b", "a/b/c", "a/c", "a0", "b/a"]
        .iter()
        .enumerate()
    {
        m.insert((*k).to_string(), i as u32);
    }
    let under: Vec<&str> = entries_under(&m, "a/").map(|(k, _)| k.as_str()).collect();
    assert_eq!(under, ["a/b", "a/b/c", "a/c"]);
    assert_eq!(entries_under(&m, "zz/").count(), 0);
    remove_tree(&mut m, "a");
    let left: Vec<&str> = m.keys().map(String::as_str).collect();
    assert_eq!(left, ["a-b", "a.b", "a0", "b/a"]);
}
