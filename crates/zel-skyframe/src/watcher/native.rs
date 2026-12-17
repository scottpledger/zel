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

#[cfg(target_os = "macos")]
use super::macos::Backend;
#[cfg(target_os = "windows")]
use super::windows::Backend;
use super::WatchView;
#[cfg(target_os = "macos")]
use crate::diff::is_dirty;
use crate::diff::{DiffAwareness, ModifiedFileSet, StatDiffAwareness};
use crate::engine::InMemoryMemoizingEvaluator;
use crate::{SkyFunctionName, SkyKey};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use zel_vfs::{FileSystem, PathFragment};

fn starts_with(path: &PathFragment, root: &PathFragment) -> bool {
    #[cfg(target_os = "windows")]
    {
        path.starts_with_ignoring_case(root)
    }
    #[cfg(not(target_os = "windows"))]
    {
        path.starts_with(root)
    }
}

fn same_path(left: &PathFragment, right: &PathFragment) -> bool {
    starts_with(left, right) && starts_with(right, left)
}

fn relative_to(path: &PathFragment, root: &PathFragment) -> Option<PathFragment> {
    if let Ok(relative) = path.relative_to(root) {
        return Some(relative);
    }
    if !starts_with(path, root) {
        return None;
    }
    Some(PathFragment::create(
        &path.segments()[root.segments().len()..].join("/"),
    ))
}

struct State {
    backend: Backend,
    roots: Vec<PathFragment>,
    excluded: Vec<PathFragment>,
    ignored: BTreeMap<PathFragment, zel_packages::lookup::IgnoredSubdirectories>,
    watched: BTreeSet<PathFragment>,
    prepared: BTreeSet<(PathFragment, PathFragment)>,
    full: bool,
    reconcile: bool,
}

impl State {
    fn boundary(&self, root: &PathFragment, target: &PathFragment) -> PathFragment {
        self.roots
            .iter()
            .filter(|r| starts_with(target, r))
            .max_by_key(|r| r.path_string().len())
            .cloned()
            .unwrap_or_else(|| {
                if root.path_string().len() > root.drive_str_length() && starts_with(target, root) {
                    root.clone()
                } else {
                    target.clone()
                }
            })
    }

    fn watch(&mut self, root: &PathFragment) -> bool {
        if self.watched.contains(root) {
            return true;
        }
        match self.backend.watch(root) {
            Ok(_) => {
                self.watched.insert(root.clone());
                true
            }
            Err(error) => {
                eprintln!("watchfs: {error}; falling back to a full rescan");
                self.full = true;
                false
            }
        }
    }

    fn prepare(&mut self, root: &PathFragment, target: &PathFragment) {
        if self.prepared.contains(&(root.clone(), target.clone())) {
            return;
        }
        let boundary = self.boundary(root, target);
        if !std::path::Path::new(boundary.path_string()).is_dir() {
            // An absent directory is a normal lookup result. Watch its nearest existing ancestor
            // so creation is reported, and leave the pair unprepared so it is retried later.
            let mut ancestor = boundary.parent_directory();
            while let Some(dir) = ancestor {
                if std::path::Path::new(dir.path_string()).is_dir() {
                    self.watch(&dir);
                    break;
                }
                ancestor = dir.parent_directory();
            }
            return;
        }
        let existing = boundary.clone();
        if !self.watch(&existing) {
            return;
        }
        // Recursive OS watches do not follow directory symlinks. Cover the resolved target too.
        if starts_with(target, &existing) {
            if let (Ok(base), Ok(actual), Some(relative)) = (
                std::fs::canonicalize(existing.path_string()),
                std::fs::canonicalize(target.path_string()),
                relative_to(target, &existing),
            ) {
                if base.join(relative.path_string()) != actual && !self.watch(target) {
                    return;
                }
            }
        }
        self.prepared.insert((root.clone(), target.clone()));
    }

    fn prepare_node(&mut self, root: &PathFragment, path: &PathFragment, is_dir: bool) {
        let target = if is_dir {
            path.clone()
        } else {
            path.parent_directory().unwrap_or_else(|| path.clone())
        };
        let boundary = self.boundary(root, &target);
        let ignore_root = if root.path_string().len() > root.drive_str_length()
            && starts_with(path, root)
            && !self.excluded(root)
        {
            root.clone()
        } else {
            boundary.clone()
        };
        if self.excluded(&ignore_root) || self.excluded(path) {
            return;
        }
        // Keep policy changes observable even when the first graph node is ignored.
        self.prepare(&ignore_root, &ignore_root);
        for policy in [
            ignore_root.clone(),
            ignore_root.get_relative_str(".bazelignore"),
            ignore_root.get_relative_str("REPO.bazel"),
        ] {
            if let Err(error) = self.backend.watch_node(&policy) {
                eprintln!("watchfs: {error}; falling back to a full rescan");
                self.full = true;
            }
        }
        if !self.ignored.contains_key(&ignore_root) {
            self.refresh_ignored(&ignore_root);
        }
        if self.ignored(path) {
            return;
        }
        self.prepare(root, &target);
        let mut current = Some(path.clone());
        while let Some(path) = current {
            if let Err(error) = self.backend.watch_node(&path) {
                eprintln!("watchfs: {error}; falling back to a full rescan");
                self.full = true;
                break;
            }
            if path == boundary || !starts_with(&path, &boundary) {
                break;
            }
            current = path.parent_directory();
        }
    }

    fn refresh_ignored(&mut self, root: &PathFragment) {
        let ignore_file = root.get_relative_str(".bazelignore");
        let prefixes = match std::fs::read_to_string(ignore_file.path_string()) {
            Ok(contents) => zel_packages::lookup::parse_bazelignore(&contents),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(format!("read {ignore_file}: {error}")),
        };
        let repo = zel_packages::loader::parse_repo_file_checked(
            &zel_vfs::LocalFileSystem::default(),
            root,
        );
        match (prefixes, repo) {
            (Ok(prefixes), Ok(repo)) => {
                let rules = zel_packages::lookup::IgnoredSubdirectories {
                    prefixes,
                    patterns: repo.map(|r| r.ignored_directories).unwrap_or_default(),
                };
                #[cfg(target_os = "windows")]
                let rules = {
                    let mut rules = rules;
                    for prefix in &mut rules.prefixes {
                        *prefix = PathFragment::create(&prefix.path_string().to_lowercase());
                    }
                    for pattern in &mut rules.patterns {
                        *pattern = pattern.to_lowercase();
                    }
                    rules
                };
                if self.ignored.get(root).is_some_and(|old| old != &rules) {
                    self.full = true;
                }
                self.ignored.insert(root.clone(), rules);
            }
            (prefixes, repo) => {
                let error = prefixes.err().or_else(|| repo.err()).unwrap();
                eprintln!("watchfs: cannot load ignore rules for {root}: {error}; falling back to a full rescan");
                self.ignored.remove(root);
                self.full = true;
            }
        }
    }

    fn excluded(&self, path: &PathFragment) -> bool {
        if path
            .path_string()
            .split('/')
            .any(|part| part.eq_ignore_ascii_case(".git"))
        {
            return true;
        }
        self.excluded.iter().any(|excluded| {
            starts_with(path, excluded)
                && !self
                    .roots
                    .iter()
                    .any(|root| starts_with(root, excluded) && starts_with(path, root))
        })
    }

    fn ignored(&self, path: &PathFragment) -> bool {
        if self.excluded(path) {
            return true;
        }
        self.ignored
            .iter()
            .filter(|(root, _)| starts_with(path, root))
            .max_by_key(|(root, _)| root.path_string().len())
            .and_then(|(root, rules)| {
                relative_to(path, root).map(|rel| {
                    #[cfg(target_os = "windows")]
                    let rel = PathFragment::create(&rel.path_string().to_lowercase());
                    rules.is_ignored(&rel)
                })
            })
            .unwrap_or(false)
    }

    fn view(&mut self) -> WatchView {
        let mut view = match self.backend.drain() {
            Ok(view) => view,
            Err(error) => {
                eprintln!("watchfs: {error}; falling back to a full rescan");
                self.backend = Backend::default();
                self.watched.clear();
                self.prepared.clear();
                self.ignored.clear();
                self.full = true;
                self.reconcile = true;
                WatchView::default()
            }
        };
        let reload: Vec<_> = self
            .ignored
            .keys()
            .filter(|root| {
                [".bazelignore", "REPO.bazel"].iter().any(|name| {
                    let path = root.get_relative_str(name);
                    view.modified_paths
                        .iter()
                        .chain(&view.reconcile_paths)
                        .any(|p| same_path(p, &path))
                        || view
                            .reconcile_subtrees
                            .iter()
                            .chain(&view.dirty_subtrees)
                            .any(|dir| starts_with(&path, dir))
                })
            })
            .cloned()
            .collect();
        for root in reload {
            self.refresh_ignored(&root);
            for name in [".bazelignore", "REPO.bazel"] {
                if let Err(error) = self.backend.watch_node(&root.get_relative_str(name)) {
                    eprintln!("watchfs: {error}; falling back to a full rescan");
                    self.full = true;
                }
            }
        }
        view.modified_paths.retain(|p| !self.ignored(p));
        view.dirty_directories.retain(|p| !self.ignored(p));
        view.dirty_subtrees.retain(|p| !self.ignored(p));
        view.reconcile_subtrees.retain(|p| !self.ignored(p));
        view.reconcile_paths.retain(|p| !self.ignored(p));
        self.prepared.retain(|(_, target)| {
            !view
                .dirty_subtrees
                .iter()
                .any(|path| starts_with(target, path))
        });
        view.requires_full_fallback |= std::mem::take(&mut self.full);
        view
    }
}

pub struct WatchFsDiffAwareness {
    state: Mutex<State>,
    fallback: StatDiffAwareness,
    fallback_count: AtomicU64,
    incremental_diffs: AtomicU64,
}

impl Default for WatchFsDiffAwareness {
    fn default() -> Self {
        Self::new()
    }
}

impl WatchFsDiffAwareness {
    pub fn new() -> Self {
        Self::with_fallback(StatDiffAwareness::default())
    }

    pub fn with_fallback(fallback: StatDiffAwareness) -> Self {
        Self {
            state: Mutex::new(State {
                backend: Backend::default(),
                roots: Vec::new(),
                excluded: Vec::new(),
                ignored: BTreeMap::new(),
                watched: BTreeSet::new(),
                prepared: BTreeSet::new(),
                full: false,
                reconcile: false,
            }),
            fallback,
            fallback_count: AtomicU64::new(0),
            incremental_diffs: AtomicU64::new(0),
        }
    }

    pub fn with_root_boundaries(roots: &[PathFragment]) -> Self {
        Self::with_root_boundaries_and_exclusions(roots, &[])
    }

    pub fn with_root_boundaries_and_exclusions(
        roots: &[PathFragment],
        excluded: &[PathFragment],
    ) -> Self {
        let result = Self::new();
        {
            let mut state = result.state.lock().unwrap();
            state.roots = roots.to_vec();
            state.excluded = excluded.to_vec();
        }
        result
    }

    pub fn with_roots(roots: &[PathFragment]) -> Self {
        let result = Self::with_root_boundaries(roots);
        for root in roots {
            result.watch_tree(root);
        }
        result
    }

    pub fn is_directory_watched(&self, dir: &PathFragment) -> bool {
        self.state
            .lock()
            .unwrap()
            .watched
            .iter()
            .any(|r| starts_with(dir, r))
    }

    pub fn is_native_active(&self) -> bool {
        self.state.lock().unwrap().backend.count() > 0
    }

    pub fn watch_directory(&self, dir: &PathFragment) -> bool {
        self.state.lock().unwrap().watch(dir)
    }

    pub fn watch_tree(&self, root: &PathFragment) {
        self.watch_directory(root);
    }

    pub fn watched_directory_count(&self) -> usize {
        self.state.lock().unwrap().backend.count()
    }

    pub fn fallback_count(&self) -> u64 {
        self.fallback_count.load(Ordering::Relaxed)
    }

    pub fn incremental_diff_count(&self) -> u64 {
        self.incremental_diffs.load(Ordering::Relaxed)
    }

    pub fn mark_needs_full_fallback(&self) {
        self.state.lock().unwrap().full = true;
    }

    pub fn get_current_view(&self) -> WatchView {
        self.state.lock().unwrap().view()
    }

    pub fn sync_watches(&self, evaluator: &InMemoryMemoizingEvaluator) -> bool {
        let nodes = evaluator.snapshot_values(&[
            SkyFunctionName::FILE_STATE,
            SkyFunctionName::DIRECTORY_LISTING_STATE,
        ]);
        let mut state = self.state.lock().unwrap();
        let old = state.watched.len();
        for (key, _) in nodes {
            if let Some((root, path, is_dir)) = target_for_key(&key) {
                state.prepare_node(&root, &path, is_dir);
            }
        }
        old == state.watched.len() && !state.full
    }
}

fn target_for_key(key: &SkyKey) -> Option<(PathFragment, PathFragment, bool)> {
    match key {
        SkyKey::FileState(path) => Some((path.root().clone(), path.as_path(), false)),
        SkyKey::DirectoryListingState(path) => Some((path.root().clone(), path.as_path(), true)),
        _ => None,
    }
}

impl DiffAwareness for WatchFsDiffAwareness {
    fn name(&self) -> &'static str {
        "watchfs"
    }

    fn prepare_watch(&self, root: &PathFragment, path: &PathFragment, is_dir: bool) {
        self.state.lock().unwrap().prepare_node(root, path, is_dir);
    }

    fn on_attached(&self, has_existing_nodes: bool) {
        if has_existing_nodes {
            self.state.lock().unwrap().reconcile = true;
        }
    }

    fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        state.backend = Backend::default();
        state.watched.clear();
        state.prepared.clear();
        state.ignored.clear();
        state.full = false;
        state.reconcile = false;
    }

    fn get_diff(
        &self,
        evaluator: &InMemoryMemoizingEvaluator,
        fs: &dyn FileSystem,
    ) -> ModifiedFileSet {
        if !fs.is_os_filesystem() {
            self.fallback_count.fetch_add(1, Ordering::Relaxed);
            return self.fallback.get_diff(evaluator, fs);
        }
        let nodes = evaluator.snapshot_values(&[
            SkyFunctionName::FILE_STATE,
            SkyFunctionName::DIRECTORY_LISTING_STATE,
        ]);
        let mut state = self.state.lock().unwrap();
        if state.reconcile {
            for (key, _) in &nodes {
                if let Some((root, path, is_dir)) = target_for_key(key) {
                    state.prepare_node(&root, &path, is_dir);
                }
            }
        }
        let reconcile = std::mem::take(&mut state.reconcile);
        let view = state.view();
        if view.requires_full_fallback {
            self.fallback_count.fetch_add(1, Ordering::Relaxed);
            return ModifiedFileSet::EverythingModified;
        }
        if reconcile {
            self.fallback_count.fetch_add(1, Ordering::Relaxed);
            return self.fallback.get_diff(evaluator, fs);
        }
        self.incremental_diffs.fetch_add(1, Ordering::Relaxed);
        ModifiedFileSet::from_keys(nodes.iter().filter_map(|(key, value)| {
            let affected = match key {
                SkyKey::FileState(path) if !state.ignored(&path.as_path()) => {
                    view.affects_path(&path.as_path(), false)
                }
                SkyKey::DirectoryListingState(path) if !state.ignored(&path.as_path()) => {
                    view.affects_path(&path.as_path(), true)
                }
                _ => false,
            };
            #[cfg(target_os = "macos")]
            let affected = affected
                || match key {
                    SkyKey::FileState(path) | SkyKey::DirectoryListingState(path) => {
                        !state.ignored(&path.as_path())
                            && (view.reconcile_paths.contains(&path.as_path())
                                || view
                                    .reconcile_subtrees
                                    .iter()
                                    .any(|root| path.as_path().starts_with(root)))
                            && is_dirty(key, value.as_ref(), fs)
                    }
                    _ => false,
                };
            #[cfg(target_os = "windows")]
            let _ = value;
            affected.then(|| key.clone())
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_filters_every_node_before_registering_target_watches() {
        let dir =
            std::env::temp_dir().join(format!("zel-watch-native-filter-{}", std::process::id()));
        for name in ["out/external/repo", ".git", "ignored", "generated/nested"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        std::fs::write(dir.join(".bazelignore"), "ignored\n").unwrap();
        std::fs::write(
            dir.join("REPO.bazel"),
            "ignore_directories(['generated/**'])\n",
        )
        .unwrap();
        let ws = PathFragment::create(dir.to_str().unwrap());
        let output = ws.get_relative_str("out");
        let external = output.get_relative_str("external");
        let watcher = WatchFsDiffAwareness::with_root_boundaries_and_exclusions(
            &[ws.clone(), external.clone()],
            std::slice::from_ref(&output),
        );
        {
            let mut state = watcher.state.lock().unwrap();
            for _ in 0..2 {
                state.prepare_node(&output, &output, true);
                state.prepare_node(&ws, &output.get_relative_str("cache"), false);
                state.prepare_node(&ws, &ws.get_relative_str(".git/config"), false);
            }
            assert!(
                state.ignored.is_empty(),
                "excluded nodes must not load policy"
            );
            assert!(state.prepared.is_empty());
            assert!(state.watched.is_empty());
            assert_eq!(state.backend.count(), 0);
            assert!(!state.full);

            for _ in 0..2 {
                for name in ["ignored", "generated/nested"] {
                    state.prepare_node(&ws, &ws.get_relative_str(name), true);
                    assert!(!state
                        .prepared
                        .contains(&(ws.clone(), ws.get_relative_str(name))));
                }
            }
            assert_eq!(state.watched, BTreeSet::from([ws.clone()]));
            let source = external.get_relative_str("repo");
            state.prepare_node(&external, &source, true);
            assert!(state.watched.contains(&external));
            assert!(state.prepared.contains(&(external.clone(), source.clone())));
            state.prepare_node(&output, &source, true);
            assert!(state.prepared.contains(&(output.clone(), source)));
            assert!(!state.ignored.contains_key(&output));
            assert!(!state.watched.contains(&output));
        }
        drop(watcher);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ignored_first_node_keeps_policy_watches_and_can_be_unignored() {
        let dir =
            std::env::temp_dir().join(format!("zel-watch-native-unignore-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ignored")).unwrap();
        std::fs::create_dir_all(dir.join("generated/nested")).unwrap();
        std::fs::write(dir.join(".bazelignore"), "ignored\n").unwrap();
        std::fs::write(
            dir.join("REPO.bazel"),
            "ignore_directories(['generated/**', '.bazelignore', 'REPO.bazel'])\n",
        )
        .unwrap();
        let ws = PathFragment::create(dir.to_str().unwrap());
        let watcher = WatchFsDiffAwareness::with_root_boundaries(std::slice::from_ref(&ws));
        for name in ["ignored", "generated/nested"] {
            watcher.prepare_watch(&ws, &ws.get_relative_str(name), true);
        }
        watcher.get_current_view();
        for (policy, name) in [
            (".bazelignore", "ignored"),
            ("REPO.bazel", "generated/nested"),
        ] {
            std::fs::write(dir.join(policy), "").unwrap();
            assert!(watcher.get_current_view().requires_full_fallback);
            let path = ws.get_relative_str(name);
            watcher.prepare_watch(&ws, &path, true);
            let state = watcher.state.lock().unwrap();
            assert!(!state.ignored(&path));
            assert!(state.prepared.contains(&(ws.clone(), path)));
        }
        drop(watcher);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn creation_of_absent_policy_files_reloads_ignore_rules() {
        for (present, contents, absent, new_contents) in [
            (
                "REPO.bazel",
                "ignore_directories(['ignored/**'])\n",
                ".bazelignore",
                "newly_ignored\n",
            ),
            (
                ".bazelignore",
                "ignored\n",
                "REPO.bazel",
                "ignore_directories(['newly_ignored/**'])\n",
            ),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "zel-watch-native-policy-create-{present}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(dir.join("ignored/nested")).unwrap();
            std::fs::write(dir.join(present), contents).unwrap();
            let ws = PathFragment::create(dir.to_str().unwrap());
            let watcher = WatchFsDiffAwareness::with_root_boundaries(std::slice::from_ref(&ws));
            watcher.prepare_watch(&ws, &ws.get_relative_str("ignored/nested"), true);
            watcher.get_current_view();
            let newly_ignored = ws.get_relative_str("newly_ignored/nested");
            assert!(!watcher.state.lock().unwrap().ignored(&newly_ignored));
            std::fs::write(dir.join(absent), new_contents).unwrap();
            assert!(watcher.get_current_view().requires_full_fallback);
            assert!(watcher.state.lock().unwrap().ignored(&newly_ignored));
            std::fs::remove_file(dir.join(absent)).unwrap();
            assert!(watcher.get_current_view().requires_full_fallback);
            assert!(!watcher.state.lock().unwrap().ignored(&newly_ignored));
            drop(watcher);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn excludes_outputs_and_ignored_directories_but_keeps_external_sources() {
        let root = std::env::temp_dir().join(format!("zel-watch-filter-{}", std::process::id()));
        std::fs::create_dir_all(root.join("out/external")).unwrap();
        std::fs::write(root.join(".bazelignore"), "ignored\n").unwrap();
        std::fs::write(
            root.join("REPO.bazel"),
            "ignore_directories(['generated/**'])\n",
        )
        .unwrap();
        let ws = PathFragment::create(root.to_str().unwrap());
        let output = ws.get_relative_str("out");
        let external = output.get_relative_str("external");
        let watcher = WatchFsDiffAwareness::with_root_boundaries_and_exclusions(
            &[ws.clone(), external.clone()],
            std::slice::from_ref(&output),
        );
        let mut state = watcher.state.lock().unwrap();
        state.refresh_ignored(&ws);
        assert!(state.ignored(&ws.get_relative_str(".git/config")));
        assert!(state.ignored(&ws.get_relative_str("ignored/file")));
        assert!(state.ignored(&ws.get_relative_str("generated/file")));
        assert!(state.ignored(&output.get_relative_str("cache/file")));
        assert!(!state.ignored(&external.get_relative_str("repo/file")));
        assert!(!state.ignored(&ws.get_relative_str("source/file")));
        std::fs::write(root.join(".bazelignore"), "").unwrap();
        state.refresh_ignored(&ws);
        assert!(state.full);
        assert!(!state.ignored(&ws.get_relative_str("ignored/file")));
        drop(state);
        drop(watcher);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_event_paths_match_case_insensitively() {
        let mut view = WatchView::default();
        view.modified_paths
            .insert(PathFragment::create("C:/Workspace/File.txt"));
        assert!(view.affects_path(&PathFragment::create("c:/workspace/file.TXT"), false));
    }
}
