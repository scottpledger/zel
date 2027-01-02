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
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::ThreadId;

/// (generation, digests by path, tree listings by directory, index of their dependencies)
type StoreState = (
    u64,
    HashMap<String, Entry<String>>,
    HashMap<String, Entry<Arc<Vec<String>>>>,
    DepIndex,
);

/// A memoized value and the absolute paths whose contents it was derived from (the artifact, each
/// symlink target resolved on the way, ...). `None` means "unknown": dropped by any invalidation.
#[derive(Debug, Clone)]
struct Entry<T> {
    value: T,
    deps: Option<Vec<String>>,
}

/// Whether `a` and `b` are the same path or one contains the other (component-wise).
fn paths_related(a: &str, b: &str) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    long == short
        || (long.starts_with(short)
            && (short.ends_with('/') || long.as_bytes().get(short.len()) == Some(&b'/')))
}

/// The candidates for paths related to `o` that are shorter than or equal to it: its prefixes
/// ending at a component boundary (an exact lookup of each in a sorted set finds them).
fn ancestor_candidates(o: &str) -> impl Iterator<Item = &str> {
    let b = o.as_bytes();
    (0..=o.len())
        .filter(move |&i| i == 0 || i == b.len() || b[i] == b'/' || b[i - 1] == b'/')
        .map(move |i| &o[..i])
}

/// Every longer path related to `o` starts with this.
fn descendant_prefix(o: &str) -> String {
    if o.ends_with('/') {
        o.to_string()
    } else {
        format!("{o}/")
    }
}

/// The entries of the store by dependency path, so that the ones related to a rewritten path are
/// found without looking at every entry. Entries are `(is_listing, key)`.
#[derive(Debug, Default)]
struct DepIndex {
    by_dep: std::collections::BTreeSet<(String, bool, String)>,
    /// Entries with unknown dependencies, dropped by any invalidation.
    unknown: std::collections::BTreeSet<(bool, String)>,
}

impl DepIndex {
    fn add(&mut self, listing: bool, key: &str, deps: Option<&Vec<String>>) {
        match deps {
            None => {
                self.unknown.insert((listing, key.to_string()));
            }
            Some(deps) => self
                .by_dep
                .extend(deps.iter().map(|d| (d.clone(), listing, key.to_string()))),
        }
    }

    fn remove(&mut self, listing: bool, key: &str, deps: Option<&Vec<String>>) {
        match deps {
            None => {
                self.unknown.remove(&(listing, key.to_string()));
            }
            Some(deps) => {
                for d in deps {
                    self.by_dep.remove(&(d.clone(), listing, key.to_string()));
                }
            }
        }
    }

    /// The entries with unknown dependencies or one related to any of `outputs`.
    fn affected(&self, outputs: &[String]) -> std::collections::BTreeSet<(bool, String)> {
        let mut out = self.unknown.clone();
        let mut take = |start: &str, exact: bool, o: &str| {
            let from = (start.to_string(), false, String::new());
            for (d, l, k) in self.by_dep.range(from..) {
                if if exact {
                    d != start
                } else {
                    !d.starts_with(start)
                } {
                    break;
                }
                if paths_related(d, o) {
                    out.insert((*l, k.clone()));
                }
            }
        };
        for o in outputs {
            for a in ancestor_candidates(o) {
                take(a, true, o);
            }
            take(&descendant_prefix(o), false, o);
        }
        out
    }
}

/// A computation of one store key in progress. Other threads that need the same key wait for it
/// instead of repeating the work (an action's inputs are shared by hundreds of concurrent actions,
/// and walking one large tree artifact takes seconds).
#[derive(Debug)]
struct Flight {
    owner: ThreadId,
    done: Mutex<bool>,
    finished: Condvar,
    /// A digest the owner computed but chose not to record (it involves remote metadata), with
    /// the store generation it was computed in. Threads that were already waiting for this
    /// flight may use it instead of each walking the same tree again, one after the other.
    shared: Mutex<Option<(u64, u8, String)>>,
}

/// Removes the flight and wakes its waiters when the computation ends, also when it panics.
struct FlightGuard<'a> {
    store: &'a ArtifactMetadataStore,
    key: (bool, String),
    flight: Arc<Flight>,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut f) = self.store.flights.lock() {
            f.remove(&self.key);
        }
        let mut done = self
            .flight
            .done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *done = true;
        self.flight.finished.notify_all();
    }
}

/// What a lookup found: the value, or the right to compute it.
enum Claim<'a, T> {
    Hit(T),
    Compute {
        generation: u64,
        /// `None` when this thread is already computing the key (a nested lookup).
        _guard: Option<FlightGuard<'a>>,
    },
}

/// `ZEL_WALK_DIAG=1`: log directory walks and the invalidations that drop recorded digests, to
/// find out why a tree is walked more than once in a build.
pub fn walk_diag() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("ZEL_WALK_DIAG").is_some_and(|v| v != "0" && !v.is_empty())
    });
    *ON
}

/// The most recent `invalidate_outputs` calls, newest last, by the generation each produced.
#[derive(Debug, Default)]
struct InvalidationLog {
    /// A computation that started in a generation below this one cannot be checked (everything
    /// was dropped, or the log no longer reaches back that far) and is discarded.
    floor: u64,
    entries: std::collections::VecDeque<(u64, Vec<String>)>,
}

/// How many invalidations are remembered; a computation that began before the oldest of them is
/// discarded as if everything had changed.
const INVALIDATION_LOG_CAP: usize = 4096;

/// What a digest computation produced (see [`ArtifactMetadataStore::get_or_compute_outcome`]).
pub enum DigestOutcome {
    /// A digest to record, with the paths it depends on.
    Recorded(String, Option<Vec<String>>),
    /// A digest that is returned (and shared with threads already waiting for it) but not
    /// recorded.
    Shared(String),
    /// Nothing: the artifact does not exist.
    Missing,
}

/// Memoized digests of generated artifacts keyed by exec-root-relative path.
#[derive(Debug)]
pub struct ArtifactMetadataStore {
    /// `(generation, digests)`; the generation advances on every `invalidate_all`.
    digests: RwLock<StoreState>,
    /// Keys being computed right now, `(is_listing, key)`. Always taken before `digests`.
    flights: Mutex<HashMap<(bool, String), Arc<Flight>>>,
    /// Absolute paths known to be directories that are not symlinks (shared by all lookups of a
    /// build, so resolving the thousands of inputs below one directory stats it once).
    plain_dirs: std::sync::RwLock<std::collections::BTreeSet<String>>,
    /// The paths of recent `invalidate_outputs` calls, so that a computation that finished after
    /// some of them can tell whether any touched what it read. Taken after `digests`.
    log: Mutex<InvalidationLog>,
    hits: AtomicU64,
    computes: AtomicU64,
}

impl Default for ArtifactMetadataStore {
    /// A new store starts a new view of the file system: plain directories that threads
    /// remembered for an earlier store are forgotten.
    fn default() -> Self {
        crate::PLAIN_DIRS_EPOCH.fetch_add(1, Ordering::AcqRel);
        Self {
            digests: RwLock::default(),
            flights: Mutex::default(),
            plain_dirs: std::sync::RwLock::default(),
            log: Mutex::default(),
            hits: AtomicU64::new(0),
            computes: AtomicU64::new(0),
        }
    }
}

impl ArtifactMetadataStore {
    /// Whether `path` was seen to be a plain directory since the last invalidation touching it.
    pub fn is_plain_dir(&self, path: &str) -> bool {
        self.plain_dirs.read().is_ok_and(|d| d.contains(path))
    }

    /// The current invalidation generation (see [`note_plain_dirs`](Self::note_plain_dirs)).
    pub fn generation(&self) -> u64 {
        self.digests.read().map_or(0, |m| m.0)
    }

    /// Records plain directories seen at `generation`; dropped if an invalidation happened since.
    pub fn note_plain_dirs(&self, generation: u64, dirs: Vec<String>) {
        if dirs.is_empty() {
            return;
        }
        // Lock order: `digests` before `plain_dirs`, as in the invalidations.
        let Ok(m) = self.digests.read() else { return };
        if m.0 != generation {
            return;
        }
        if let Ok(mut d) = self.plain_dirs.write() {
            d.extend(dirs);
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// The digest recorded for `rel` in this build, if any (counted as a hit). Never waits for a
    /// computation in progress and never computes.
    pub fn recorded(&self, rel: &str) -> Option<String> {
        let m = self.digests.read().ok()?;
        let d = m.1.get(rel)?.value.clone();
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(d)
    }

    /// Whether a value computed from `deps` since generation `started` is still good in the
    /// current generation `now`: nothing was invalidated, or every invalidation since lay
    /// elsewhere than what the computation read. Unknown dependencies never survive one.
    /// The caller holds the `digests` lock.
    fn computed_value_is_current(
        &self,
        started: u64,
        now: u64,
        deps: Option<&Vec<String>>,
    ) -> bool {
        if started == now {
            return true;
        }
        let Some(deps) = deps else { return false };
        let Ok(log) = self.log.lock() else {
            return false;
        };
        if started < log.floor {
            return false;
        }
        !log.entries
            .iter()
            .filter(|(g, _)| *g > started)
            .any(|(_, outs)| {
                outs.iter()
                    .any(|o| deps.iter().any(|d| paths_related(d, o)))
            })
    }

    /// Returns the memoized digest of `rel`, or computes and records it. A `None` result (missing
    /// artifact) is never recorded, nor is a value computed while an invalidation happened.
    pub fn get_or_compute(
        &self,
        rel: &str,
        compute: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        self.get_or_compute_with_deps(rel, || compute().map(|d| (d, None)))
    }

    /// Like [`get_or_compute`](Self::get_or_compute), but the computation also reports the absolute
    /// paths its result depends on, so [`invalidate_outputs`](Self::invalidate_outputs) can keep the
    /// entry when an action writes elsewhere.
    pub fn get_or_compute_with_deps(
        &self,
        rel: &str,
        compute: impl FnOnce() -> Option<(String, Option<Vec<String>>)>,
    ) -> Option<String> {
        self.get_or_compute_outcome(rel, 0, || match compute() {
            Some((d, deps)) => DigestOutcome::Recorded(d, deps),
            None => DigestOutcome::Missing,
        })
    }

    /// Like [`get_or_compute_with_deps`](Self::get_or_compute_with_deps), but the computation may
    /// also return a digest that must not be recorded for later lookups (it involves remote
    /// metadata that can expire) yet can be handed to the threads that were already waiting for
    /// it, so that they do not compute it again one after another.
    pub fn get_or_compute_outcome(
        &self,
        rel: &str,
        share_scope: u8,
        compute: impl FnOnce() -> DigestOutcome,
    ) -> Option<String> {
        let _guard;
        let generation = match self.claim(
            false,
            rel,
            |m| m.1.get(rel).map(|e| e.value.clone()),
            |f, g| {
                let s = f.shared.lock().ok()?;
                s.as_ref()
                    .filter(|(sg, sc, _)| *sg == g && *sc == share_scope)
                    .map(|(_, _, v)| v.clone())
            },
        ) {
            Some(Claim::Hit(d)) => return Some(d),
            Some(Claim::Compute {
                generation,
                _guard: g,
            }) => {
                _guard = g;
                generation
            }
            None => {
                return match compute() {
                    DigestOutcome::Recorded(d, _) | DigestOutcome::Shared(d) => Some(d),
                    DigestOutcome::Missing => None,
                }
            }
        };
        self.computes.fetch_add(1, Ordering::Relaxed);
        let (d, deps) = match compute() {
            DigestOutcome::Missing => return None,
            DigestOutcome::Shared(d) => {
                if let Some(g) = _guard.as_ref() {
                    if let Ok(mut shared) = g.flight.shared.lock() {
                        *shared = Some((generation, share_scope, d.clone()));
                    }
                }
                return Some(d);
            }
            DigestOutcome::Recorded(d, deps) => (d, deps),
        };
        if let Ok(mut m) = self.digests.write() {
            let current = self.computed_value_is_current(generation, m.0, deps.as_ref());
            if !current && walk_diag() {
                eprintln!(
                    "[zel-walk] discarded {}: invalidated while it was computed",
                    rel.trim_start_matches("\0hybrid-tree\0")
                );
            }
            if current {
                if let Some(old) = m.1.remove(rel) {
                    m.3.remove(false, rel, old.deps.as_ref());
                }
                m.3.add(false, rel, deps.as_ref());
                m.1.insert(
                    rel.to_string(),
                    Entry {
                        value: d.clone(),
                        deps,
                    },
                );
            }
        }
        Some(d)
    }

    /// Looks `key` up with `lookup`; on a miss either claims the computation or, when another
    /// thread is already computing it, waits for that thread and looks again (the result may have
    /// been discarded by an invalidation, in which case the waiter computes it itself).
    /// `None` means the store is unusable (poisoned) and the caller should just compute.
    fn claim<T>(
        &self,
        is_listing: bool,
        key: &str,
        lookup: impl Fn(&StoreState) -> Option<T>,
        adopt: impl Fn(&Flight, u64) -> Option<T>,
    ) -> Option<Claim<'_, T>> {
        {
            let m = self.digests.read().ok()?;
            if let Some(v) = lookup(&m) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(Claim::Hit(v));
            }
        }
        let me = std::thread::current().id();
        loop {
            let mut flights = self.flights.lock().ok()?;
            let generation = {
                let m = self.digests.read().ok()?;
                if let Some(v) = lookup(&m) {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Some(Claim::Hit(v));
                }
                m.0
            };
            match flights.get(&(is_listing, key.to_string())) {
                Some(f) if f.owner == me => {
                    return Some(Claim::Compute {
                        generation,
                        _guard: None,
                    });
                }
                Some(f) => {
                    let f = f.clone();
                    drop(flights);
                    let mut done = f
                        .done
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    while !*done {
                        done = f
                            .finished
                            .wait(done)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    drop(done);
                    // Nothing was recorded, but the owner may have shared what it computed; it
                    // is only good if no invalidation happened since.
                    let generation = self.digests.read().ok()?.0;
                    if let Some(v) = adopt(&f, generation) {
                        self.hits.fetch_add(1, Ordering::Relaxed);
                        return Some(Claim::Hit(v));
                    }
                }
                None => {
                    let flight = Arc::new(Flight {
                        owner: me,
                        done: Mutex::new(false),
                        finished: Condvar::new(),
                        shared: Mutex::new(None),
                    });
                    let key = (is_listing, key.to_string());
                    flights.insert(key.clone(), flight.clone());
                    return Some(Claim::Compute {
                        generation,
                        _guard: Some(FlightGuard {
                            store: self,
                            key,
                            flight,
                        }),
                    });
                }
            }
        }
    }

    /// Forgets every recorded digest. Called when an action ran (or failed): its outputs may
    /// alias or nest inside other memoized paths (symlinks, tree children, runfiles), so exact-path
    /// invalidation would be unsound. A digest computed concurrently is discarded.
    pub fn invalidate_all(&self) {
        if let Ok(mut m) = self.digests.write() {
            if walk_diag() {
                let trees =
                    m.1.keys()
                        .filter(|k| k.starts_with("\0hybrid-tree"))
                        .count();
                eprintln!(
                    "[zel-walk] invalidate_all dropped {} entries ({trees} hybrid trees)",
                    m.1.len()
                );
            }
            m.0 += 1;
            crate::PLAIN_DIRS_EPOCH.fetch_add(1, Ordering::AcqRel);
            if let Ok(mut log) = self.log.lock() {
                log.floor = m.0;
                log.entries.clear();
            }
            m.1.clear();
            m.2.clear();
            m.3 = DepIndex::default();
            if let Ok(mut d) = self.plain_dirs.write() {
                d.clear();
            }
        }
    }

    /// Forgets the entries that may be affected by an action rewriting `outputs` (absolute paths):
    /// those with unknown dependencies and those depending on a path that contains, or lies inside,
    /// one of the outputs. Like Bazel, which only records new metadata for an action's declared
    /// outputs, other paths are assumed unchanged. A value being computed concurrently is discarded
    /// (the generation advances).
    pub fn invalidate_outputs(&self, outputs: &[String]) {
        if let Ok(mut m) = self.digests.write() {
            m.0 += 1;
            crate::PLAIN_DIRS_EPOCH.fetch_add(1, Ordering::AcqRel);
            if let Ok(mut log) = self.log.lock() {
                log.entries.push_back((m.0, outputs.to_vec()));
                if log.entries.len() > INVALIDATION_LOG_CAP {
                    if let Some((g, _)) = log.entries.pop_front() {
                        log.floor = g;
                    }
                }
            }
            let m = &mut *m;
            let victims = m.3.affected(outputs);
            if walk_diag() {
                let (mut trees, mut trees_unknown) = (0, 0);
                for (_, k) in victims.iter().filter(|(l, _)| !l) {
                    if k.starts_with("\0hybrid-tree") {
                        trees += 1;
                        trees_unknown += usize::from(m.1.get(k).is_some_and(|e| e.deps.is_none()));
                    }
                }
                if trees > 0 {
                    eprintln!(
                        "[zel-walk] invalidate_outputs {:?} (+{} more) dropped {} entries, {trees} hybrid trees ({trees_unknown} with unknown deps)",
                        outputs.first(),
                        outputs.len().saturating_sub(1),
                        victims.len()
                    );
                }
            }
            for (listing, key) in &victims {
                let deps = if *listing {
                    m.2.remove(key).map(|e| e.deps)
                } else {
                    m.1.remove(key).map(|e| e.deps)
                };
                m.3.remove(*listing, key, deps.flatten().as_ref());
            }
            // A directory at, above or below a rewritten path may now be something else.
            if let Ok(mut d) = self.plain_dirs.write() {
                for o in outputs {
                    for a in ancestor_candidates(o).filter(|a| paths_related(a, o)) {
                        d.remove(a);
                    }
                    let prefix = descendant_prefix(o);
                    let below: Vec<String> = d
                        .range::<str, _>((
                            std::ops::Bound::Included(prefix.as_str()),
                            std::ops::Bound::Unbounded,
                        ))
                        .take_while(|p| p.starts_with(&prefix))
                        .cloned()
                        .collect();
                    for p in below {
                        d.remove(&p);
                    }
                }
            }
        }
    }

    /// Memoized sorted listing of a tree artifact's files (`expand_tree_dir_via_fs`), for the same
    /// lifetime as the digests. Only successful listings are recorded.
    pub fn get_or_compute_listing(
        &self,
        dir: &str,
        compute: impl FnOnce() -> Result<Vec<String>, String>,
    ) -> Result<Arc<Vec<String>>, String> {
        self.get_or_compute_listing_with_deps(dir, || compute().map(|l| (l, None)))
    }

    /// [`get_or_compute_listing`](Self::get_or_compute_listing) with dependency paths (see
    /// [`get_or_compute_with_deps`](Self::get_or_compute_with_deps)).
    pub fn get_or_compute_listing_with_deps(
        &self,
        dir: &str,
        compute: impl FnOnce() -> Result<(Vec<String>, Option<Vec<String>>), String>,
    ) -> Result<Arc<Vec<String>>, String> {
        let _guard;
        let generation = match self.claim(
            true,
            dir,
            |m| m.2.get(dir).map(|e| e.value.clone()),
            |_, _| None,
        ) {
            Some(Claim::Hit(l)) => return Ok(l),
            Some(Claim::Compute {
                generation,
                _guard: g,
            }) => {
                _guard = g;
                generation
            }
            None => return compute().map(|(l, _)| Arc::new(l)),
        };
        self.computes.fetch_add(1, Ordering::Relaxed);
        let (l, deps) = compute()?;
        let l = Arc::new(l);
        if let Ok(mut m) = self.digests.write() {
            if self.computed_value_is_current(generation, m.0, deps.as_ref()) {
                if let Some(old) = m.2.remove(dir) {
                    m.3.remove(true, dir, old.deps.as_ref());
                }
                m.3.add(true, dir, deps.as_ref());
                m.2.insert(
                    dir.to_string(),
                    Entry {
                        value: l.clone(),
                        deps,
                    },
                );
            }
        }
        Ok(l)
    }

    /// Whether a digest is recorded for `rel`, i.e. the artifact was digested (so it existed) in
    /// this build and nothing that could have removed or replaced it has run since.
    pub fn contains(&self, rel: &str) -> bool {
        self.digests.read().is_ok_and(|m| m.1.contains_key(rel))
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
    fn invalidate_outputs_drops_only_overlapping_dependencies() {
        let s = ArtifactMetadataStore::new();
        let put = |rel: &str, deps: Option<Vec<&str>>| {
            s.get_or_compute_with_deps(rel, || {
                Some((
                    "d".to_string(),
                    deps.map(|d| d.into_iter().map(str::to_string).collect()),
                ))
            });
        };
        put("tree", Some(vec!["/er/out/tree", "/er/out/real"]));
        put("far", Some(vec!["/er/out/far"]));
        put("unknown", None);
        put("sibling", Some(vec!["/er/out/tree2"]));
        s.invalidate_outputs(&["/er/out/real/child".to_string()]);
        let computed = |rel: &str| {
            let mut ran = false;
            s.get_or_compute_with_deps(rel, || {
                ran = true;
                Some(("d".into(), Some(vec![])))
            });
            ran
        };
        assert!(computed("tree"), "an output inside a dependency");
        assert!(
            computed("unknown"),
            "unknown dependencies are always dropped"
        );
        assert!(!computed("far"));
        assert!(!computed("sibling"), "`tree2` is not inside `tree`");
        // An output containing a dependency also invalidates it.
        s.invalidate_outputs(&["/er/out".to_string()]);
        assert!(computed("far"));
    }

    /// The linear scan `invalidate_outputs` replaced, as the reference for the index.
    #[test]
    fn invalidate_outputs_matches_linear_semantics_on_random_data() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let parts = ["a", "b", "ab", "c", ""];
        let path = |n: &mut dyn FnMut(usize) -> usize| {
            let depth = n(4);
            let mut p = String::new();
            if n(8) != 0 {
                p.push('/');
            }
            for i in 0..depth {
                if i > 0 || p.is_empty() {
                    p.push('/');
                }
                p.push_str(parts[n(parts.len())]);
            }
            if n(6) == 0 {
                p.push('/');
            }
            p
        };
        for _round in 0..200 {
            let s = ArtifactMetadataStore::new();
            let mut model: Vec<(bool, String, Option<Vec<String>>)> = Vec::new();
            let mut dirs = Vec::new();
            for i in 0..40 {
                let deps = match next(5) {
                    0 => None,
                    k => Some((0..k - 1).map(|_| path(&mut next)).collect::<Vec<_>>()),
                };
                let key = format!("k{i}");
                if next(2) == 0 {
                    s.get_or_compute_with_deps(&key, || Some(("d".into(), deps.clone())));
                    model.push((false, key, deps));
                } else {
                    let _ = s.get_or_compute_listing_with_deps(&key, || Ok((vec![], deps.clone())));
                    model.push((true, key, deps));
                }
                dirs.push(path(&mut next));
            }
            let g = s.generation();
            s.note_plain_dirs(g, dirs.clone());
            for _ in 0..3 {
                let outs: Vec<String> = (0..next(3)).map(|_| path(&mut next)).collect();
                s.invalidate_outputs(&outs);
                model.retain(|(_, _, d)| match d {
                    None => false,
                    Some(d) => !d.iter().any(|p| outs.iter().any(|o| paths_related(p, o))),
                });
                dirs.retain(|p| !outs.iter().any(|o| paths_related(p, o)));
                for (listing, key, _) in &model {
                    let present = if *listing {
                        s.digests.read().unwrap().2.contains_key(key)
                    } else {
                        s.contains(key)
                    };
                    assert!(present, "{key} must survive {outs:?}");
                }
                let m = s.digests.read().unwrap();
                assert_eq!(m.1.len() + m.2.len(), model.len(), "after {outs:?}");
                drop(m);
                let d = s.plain_dirs.read().unwrap();
                let want: std::collections::BTreeSet<_> = dirs.iter().cloned().collect();
                assert_eq!(*d, want, "plain dirs after {outs:?}");
            }
        }
    }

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
    fn in_flight_value_survives_writes_elsewhere_only() {
        let s = ArtifactMetadataStore::new();
        let record = |rel: &str, written: &str, deps: Option<Vec<String>>| {
            s.get_or_compute_with_deps(rel, || {
                s.invalidate_outputs(&[written.to_string()]);
                Some(("d".into(), deps))
            });
            let mut ran = false;
            s.get_or_compute_with_deps(rel, || {
                ran = true;
                Some(("d".into(), Some(vec![])))
            });
            !ran
        };
        let deps = || Some(vec!["/er/tree".to_string()]);
        assert!(
            record("elsewhere", "/er/out/x.o", deps()),
            "an unrelated write does not discard what was computed"
        );
        assert!(
            !record("inside", "/er/tree/x.o", deps()),
            "a write inside what it read does"
        );
        assert!(
            !record("unknown", "/er/out/x.o", None),
            "unknown dependencies cannot be checked"
        );
        // Invalidating everything while it ran always discards.
        s.get_or_compute_with_deps("all", || {
            s.invalidate_all();
            Some(("d".into(), deps()))
        });
        assert!(!s.contains("all"));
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

    #[test]
    fn concurrent_lookups_of_one_key_compute_it_once() {
        let s = Arc::new(ArtifactMetadataStore::new());
        let runs = Arc::new(AtomicU64::new(0));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let (s, runs) = (s.clone(), runs.clone());
                std::thread::spawn(move || {
                    s.get_or_compute("bazel-out/tree", || {
                        runs.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        Some("d".into())
                    })
                })
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap().as_deref(), Some("d"));
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(s.computes(), 1);
    }

    #[test]
    fn plain_directories_are_remembered_until_something_below_or_above_is_rewritten() {
        let s = ArtifactMetadataStore::new();
        let g = s.generation();
        s.note_plain_dirs(g, vec!["/er/a".into(), "/er/a/b".into(), "/er/c".into()]);
        assert!(s.is_plain_dir("/er/a/b") && s.is_plain_dir("/er/c"));
        s.invalidate_outputs(&["/er/a/b/out.o".to_string()]);
        assert!(!s.is_plain_dir("/er/a") && !s.is_plain_dir("/er/a/b"));
        assert!(s.is_plain_dir("/er/c"), "unrelated directories are kept");
        // Directories seen before an invalidation are not recorded after it.
        s.note_plain_dirs(g, vec!["/er/d".into()]);
        assert!(!s.is_plain_dir("/er/d"));
        s.note_plain_dirs(s.generation(), vec!["/er/d".into()]);
        s.invalidate_all();
        assert!(!s.is_plain_dir("/er/d") && !s.is_plain_dir("/er/c"));
    }

    #[test]
    fn unrecorded_digests_are_shared_with_threads_already_waiting() {
        let s = Arc::new(ArtifactMetadataStore::new());
        let runs = Arc::new(AtomicU64::new(0));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let (s, runs) = (s.clone(), runs.clone());
                std::thread::spawn(move || {
                    s.get_or_compute_outcome("tree", 0, || {
                        runs.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        DigestOutcome::Shared("d".into())
                    })
                })
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap().as_deref(), Some("d"));
        }
        // The threads that arrived while it was computed did not compute it again, and nothing
        // was recorded for later lookups.
        assert!(runs.load(Ordering::SeqCst) < 16);
        let again = s.get_or_compute_outcome("tree", 0, || DigestOutcome::Shared("e".into()));
        assert_eq!(again.as_deref(), Some("e"), "a later lookup computes again");
    }

    #[test]
    fn unrecorded_digests_are_not_shared_across_scopes() {
        let s = Arc::new(ArtifactMetadataStore::new());
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let owner = {
            let s = s.clone();
            std::thread::spawn(move || {
                s.get_or_compute_outcome("tree", 0, || {
                    started_tx.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    DigestOutcome::Shared("lenient".into())
                })
            })
        };
        started_rx.recv().unwrap();
        let waiter = std::thread::spawn(move || {
            s.get_or_compute_outcome("tree", 1, || DigestOutcome::Shared("strict".into()))
        });
        assert_eq!(owner.join().unwrap().as_deref(), Some("lenient"));
        assert_eq!(waiter.join().unwrap().as_deref(), Some("strict"));
    }

    #[test]
    fn an_invalidation_during_the_computation_stops_waiters_from_using_its_result() {
        let s = Arc::new(ArtifactMetadataStore::new());
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let owner = {
            let s = s.clone();
            std::thread::spawn(move || {
                s.get_or_compute_outcome("tree", 0, || {
                    started_tx.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    DigestOutcome::Shared("old".into())
                })
            })
        };
        started_rx.recv().unwrap();
        let waiter = {
            let s = s.clone();
            std::thread::spawn(move || {
                s.get_or_compute_outcome("tree", 0, || DigestOutcome::Shared("new".into()))
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        s.invalidate_all();
        assert_eq!(owner.join().unwrap().as_deref(), Some("old"));
        assert_eq!(waiter.join().unwrap().as_deref(), Some("new"));
    }

    #[test]
    fn waiters_compute_themselves_when_the_value_was_discarded_or_missing() {
        let s = Arc::new(ArtifactMetadataStore::new());
        let runs = Arc::new(AtomicU64::new(0));
        // A missing artifact is never recorded: every waiter looks for itself afterwards.
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let (s, runs) = (s.clone(), runs.clone());
                std::thread::spawn(move || {
                    s.get_or_compute("gone", || {
                        runs.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        None
                    })
                })
            })
            .collect();
        for h in handles {
            assert!(h.join().unwrap().is_none());
        }
        assert_eq!(runs.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn a_panicking_computation_releases_its_waiters() {
        let s = Arc::new(ArtifactMetadataStore::new());
        let s2 = s.clone();
        let started = Arc::new(std::sync::Barrier::new(2));
        let b2 = started.clone();
        let t = std::thread::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                s2.get_or_compute("k", || {
                    b2.wait();
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    panic!("boom");
                })
            }));
        });
        started.wait();
        assert_eq!(
            s.get_or_compute("k", || Some("ok".into())).as_deref(),
            Some("ok")
        );
        t.join().unwrap();
    }

    #[test]
    fn nested_lookup_of_the_key_being_computed_does_not_deadlock() {
        let s = ArtifactMetadataStore::new();
        let d = s.get_or_compute("k", || s.get_or_compute("k", || Some("inner".into())));
        assert_eq!(d.as_deref(), Some("inner"));
    }
    /// Readers that noted directories at the old generation while an invalidation ran: none of
    /// the affected directories may be left (noted before it, they were dropped by it; noted
    /// after it, the generation no longer matched).
    #[test]
    fn plain_dirs_noted_concurrently_with_an_invalidation_leave_no_affected_directory() {
        for _ in 0..50 {
            let s = Arc::new(ArtifactMetadataStore::new());
            let old = s.generation();
            let barrier = Arc::new(std::sync::Barrier::new(5));
            let readers: Vec<_> = (0..4)
                .map(|t| {
                    let (s, barrier) = (s.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        for i in 0..50 {
                            s.note_plain_dirs(old, vec![format!("/out/pkg{t}/d{i}")]);
                        }
                    })
                })
                .collect();
            barrier.wait();
            s.invalidate_outputs(&["/out".to_string()]);
            for r in readers {
                r.join().unwrap();
            }
            for t in 0..4 {
                for i in 0..50 {
                    assert!(!s.is_plain_dir(&format!("/out/pkg{t}/d{i}")));
                }
            }
        }
    }
}
