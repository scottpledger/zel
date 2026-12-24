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

//! Per-build store of generated-artifact digests, modeled on Bazel's
//! `ActionOutputMetadataStore` / `ActionExecutionFunction` artifact values: once an output has
//! been digested in a build (file contents, or the sorted listing digest of a tree artifact), every
//! later consumer in the same build reuses that value instead of re-statting, re-walking and
//! re-digesting it. An entry is dropped whenever the producing action runs (or may have run), so a
//! consumer never sees a value older than its producer's execution.
//!
//! The store is created fresh for each build, so changes made between builds are always observed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// (generation, digests by path, tree listings by directory)
type StoreState = (
    u64,
    HashMap<String, String>,
    HashMap<String, Arc<Vec<String>>>,
);

/// Memoized digests of generated artifacts keyed by exec-root-relative path.
#[derive(Debug, Default)]
pub struct ArtifactMetadataStore {
    /// `(generation, digests)`; the generation advances on every `invalidate_all`.
    digests: Mutex<StoreState>,
    hits: AtomicU64,
    computes: AtomicU64,
}

impl ArtifactMetadataStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the memoized digest of `rel`, or computes and records it. A `None` result (missing
    /// artifact) is never recorded, nor is a value computed while an invalidation happened.
    pub fn get_or_compute(
        &self,
        rel: &str,
        compute: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        let generation = match self.digests.lock() {
            Ok(m) => {
                if let Some(d) = m.1.get(rel) {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Some(d.clone());
                }
                m.0
            }
            Err(_) => return compute(),
        };
        self.computes.fetch_add(1, Ordering::Relaxed);
        let d = compute()?;
        if let Ok(mut m) = self.digests.lock() {
            if m.0 == generation {
                m.1.insert(rel.to_string(), d.clone());
            }
        }
        Some(d)
    }

    /// Forgets every recorded digest. Called when an action ran (or failed): its outputs may
    /// alias or nest inside other memoized paths (symlinks, tree children, runfiles), so exact-path
    /// invalidation would be unsound. A digest computed concurrently is discarded.
    pub fn invalidate_all(&self) {
        if let Ok(mut m) = self.digests.lock() {
            m.0 += 1;
            m.1.clear();
            m.2.clear();
        }
    }

    /// Memoized sorted listing of a tree artifact's files (`expand_tree_dir_via_fs`), for the same
    /// lifetime as the digests. Only successful listings are recorded.
    pub fn get_or_compute_listing(
        &self,
        dir: &str,
        compute: impl FnOnce() -> Result<Vec<String>, String>,
    ) -> Result<Arc<Vec<String>>, String> {
        let generation = match self.digests.lock() {
            Ok(m) => {
                if let Some(l) = m.2.get(dir) {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(l.clone());
                }
                m.0
            }
            Err(_) => return compute().map(Arc::new),
        };
        self.computes.fetch_add(1, Ordering::Relaxed);
        let l = Arc::new(compute()?);
        if let Ok(mut m) = self.digests.lock() {
            if m.0 == generation {
                m.2.insert(dir.to_string(), l.clone());
            }
        }
        Ok(l)
    }

    /// Number of lookups answered from the store.
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// Number of lookups that had to stat/digest the artifact.
    pub fn computes(&self) -> u64 {
        self.computes.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_once_until_invalidated() {
        let s = ArtifactMetadataStore::new();
        let mut n = 0;
        for _ in 0..3 {
            let d = s.get_or_compute("bazel-out/a", || {
                n += 1;
                Some("d1".into())
            });
            assert_eq!(d.as_deref(), Some("d1"));
        }
        assert_eq!((n, s.hits(), s.computes()), (1, 2, 1));
        s.invalidate_all();
        let d = s.get_or_compute("bazel-out/a", || Some("d2".into()));
        assert_eq!(d.as_deref(), Some("d2"));
    }

    #[test]
    fn in_flight_value_is_dropped_after_invalidation() {
        let s = ArtifactMetadataStore::new();
        let d = s.get_or_compute("a", || {
            s.invalidate_all();
            Some("old".into())
        });
        assert_eq!(d.as_deref(), Some("old"));
        assert_eq!(
            s.get_or_compute("a", || Some("new".into())).as_deref(),
            Some("new")
        );
    }

    #[test]
    fn listings_are_memoized_until_invalidated() {
        let s = ArtifactMetadataStore::new();
        let mut n = 0;
        for _ in 0..3 {
            let l = s
                .get_or_compute_listing("t", || {
                    n += 1;
                    Ok(vec!["a".into()])
                })
                .unwrap();
            assert_eq!(*l, vec!["a".to_string()]);
        }
        assert_eq!(n, 1);
        s.invalidate_all();
        assert!(s
            .get_or_compute_listing("t", || Err("gone".into()))
            .is_err());
        let l = s
            .get_or_compute_listing("t", || Ok(vec!["b".into()]))
            .unwrap();
        assert_eq!(*l, vec!["b".to_string()]);
    }

    #[test]
    fn missing_is_not_recorded() {
        let s = ArtifactMetadataStore::new();
        assert!(s.get_or_compute("x", || None).is_none());
        assert_eq!(
            s.get_or_compute("x", || Some("d".into())).as_deref(),
            Some("d")
        );
    }
}
