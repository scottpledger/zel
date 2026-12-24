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

//! Stat-validated SHA-256 cache for repository recorded inputs.
//!
//! Revalidating `FILE:` and `DIRTREE:` recorded inputs on every command used to read and hash every
//! file. Here a file's digest is reused while its (size, mtime, ctime, inode) are unchanged and the
//! digest was taken long enough after the last modification that a same-mtime rewrite is
//! impossible ("racy" files are always re-hashed, as in `FileStamp` and `diff.rs`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// A file modified closer than this to the moment its digest was taken is never trusted.
const RACY_WINDOW_NS: i128 = 2_000_000_000;
/// Bound on memory; the cache is simply dropped when exceeded.
const MAX_ENTRIES: usize = 500_000;

#[derive(Clone, PartialEq, Eq)]
struct Stat {
    len: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    ino: u64,
}

struct Entry {
    stat: Stat,
    observed_ns: i128,
    digest: String,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Entry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Entry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ns() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

fn stat_of(md: &std::fs::Metadata) -> Stat {
    let mtime_ns = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    #[cfg(unix)]
    let (ctime_ns, ino) = {
        use std::os::unix::fs::MetadataExt;
        (
            i128::from(md.ctime()) * 1_000_000_000 + i128::from(md.ctime_nsec()),
            md.ino(),
        )
    };
    #[cfg(not(unix))]
    let (ctime_ns, ino) = (0, 0);
    Stat {
        len: md.len(),
        mtime_ns,
        ctime_ns,
        ino,
    }
}

/// SHA-256 (hex) of the contents of `path` (symlinks followed), skipping the read when a stat of
/// the file matches a digest taken earlier in this process.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let before = stat_of(&std::fs::metadata(path)?);
    // Without ctime and inode (non-Unix) size and mtime alone cannot rule out a same-size rewrite
    // that preserves mtime, so only Unix trusts the cache.
    let trusted = cfg!(unix) && before.mtime_ns != 0;
    if trusted {
        let guard = cache().lock().unwrap();
        if let Some(e) = guard.get(path) {
            if e.stat == before && e.observed_ns.saturating_sub(before.mtime_ns) >= RACY_WINDOW_NS {
                return Ok(e.digest.clone());
            }
        }
    }
    let observed_ns = now_ns();
    let bytes = std::fs::read(path)?;
    let digest = crate::hash::sha256_hex(&bytes);
    // Only remember the digest if the file did not change while it was being read.
    if trusted
        && std::fs::metadata(path)
            .map(|m| stat_of(&m) == before)
            .unwrap_or(false)
    {
        let mut guard = cache().lock().unwrap();
        if guard.len() >= MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(
            path.to_path_buf(),
            Entry {
                stat: before,
                observed_ns,
                digest: digest.clone(),
            },
        );
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_changes_and_reuses_old_files() {
        let dir = std::env::temp_dir().join(format!("zel-stat-digest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a");
        std::fs::write(&f, "one").unwrap();
        let old = SystemTime::now() - std::time::Duration::from_secs(60);
        let set_old = |f: &Path| {
            std::fs::File::options()
                .write(true)
                .open(f)
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        set_old(&f);
        let d1 = sha256_file(&f).unwrap();
        assert_eq!(d1, crate::hash::sha256_hex(b"one"));
        // Same length, same mtime, different content: the stat matches but ctime moves.
        std::fs::write(&f, "two").unwrap();
        set_old(&f);
        let d2 = sha256_file(&f).unwrap();
        assert_eq!(d2, crate::hash::sha256_hex(b"two"));
        // Unchanged file is served from the cache.
        assert_eq!(sha256_file(&f).unwrap(), d2);
        assert_eq!(cache().lock().unwrap().contains_key(&f), cfg!(unix));
        assert!(sha256_file(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
