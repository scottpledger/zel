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

//! `SkyframeExecutor`: the persistent, server-lifetime owner of the Skyframe graph.
//!
//! One instance lives in the server. At the start of every command [`SkyframeExecutor::sync`]
//! injects the command's loading options, runs file-system diff detection and invalidates the
//! changed `FILE_STATE` / `DIRECTORY_LISTING_STATE` nodes (and, transitively, everything built
//! from them). Package loading goes through `PACKAGE_LOAD` nodes via the
//! [`zel_packages::PackageCache`] hook, so unchanged packages are not re-evaluated across
//! commands.

use crate::diff::{apply_diff, default_awareness, DiffAwareness, ModifiedFileSet};
use crate::engine::{EvaluationOptions, EvaluationResult, InMemoryMemoizingEvaluator};
use crate::recording_fs::RecordingFileSystem;
use crate::{
    DirectoryListingStateFunction, Environment, FileStateFunction, PackageFunction,
    PackageLoadContext, PackageLoadFunction, PackageLoadValue, PackageLookupFunction,
    PackagePieceFunction, PackagePieceValue, ProfilerSlot, SkyFunction, SkyFunctionError,
    SkyFunctionName, SkyKey, SkyValue, StringSkyValue, LOADING_OPTIONS_KEY,
};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use zel_cmdline::PackageIdentifier;
use zel_packages::{Package, PackageCache, PackageLoadError, PackageLoader};
use zel_vfs::{FileSystem, PathFragment, RootedPath};

/// What `sync` did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncReport {
    /// Name of the diff strategy used.
    pub diff: String,
    /// Number of file-system keys reported modified.
    pub modified_keys: usize,
    /// Number of nodes dirtied (modified keys plus transitive reverse dependencies).
    pub dirtied_nodes: usize,
    /// The loading options changed since the previous command.
    pub loading_options_changed: bool,
    /// Why `sync_and_detect_changes` reported a change (diagnostics for #825): the first few
    /// keys whose re-evaluated value actually differed, or a description of the broader cause.
    pub change_causes: Vec<String>,
    /// Every key whose re-evaluated value actually differed, when `sync_and_detect_changes` could
    /// enumerate them all (`changed_keys_complete`); empty otherwise.
    pub changed_keys: Vec<SkyKey>,
    /// `changed_keys` is the exact set of changes: no state reset, no loading-option change, no
    /// "everything modified" and no evaluation failure.
    pub changed_keys_complete: bool,
    /// Every key that transitively depends on one of `changed_keys` (excluding the changed keys
    /// themselves), when `changed_keys_complete`.
    pub changed_dependents: Vec<SkyKey>,
}

pub struct SkyframeExecutor {
    pub evaluator: InMemoryMemoizingEvaluator,
    raw_fs: Arc<dyn FileSystem>,
    /// `DefaultSyscallCache`: per-command cache of source-tree `stat`/`readdir` used by package
    /// loading; cleared at the start of every command.
    syscall_cache: Arc<zel_vfs::syscall_cache::SyscallCachingFileSystem>,
    recording_fs: Arc<dyn FileSystem>,
    pkg_ctx: Arc<PackageLoadContext>,
    deleted_packages: Arc<RwLock<std::collections::BTreeSet<PackageIdentifier>>>,
    diff: Arc<RwLock<Arc<dyn DiffAwareness>>>,
    last_loading_options: Mutex<Option<String>>,
    track_incremental_state: std::sync::atomic::AtomicBool,
    analysis_cache_discarded: std::sync::atomic::AtomicBool,
    package_load_keep_going: std::sync::atomic::AtomicBool,
    package_load_threads: std::sync::atomic::AtomicUsize,
    profiler: ProfilerSlot,
    timestamp_monitor: Arc<crate::timestamp_granularity::TimestampGranularityMonitor>,
}

impl SkyframeExecutor {
    pub fn new(raw_fs: Arc<dyn FileSystem>, workspace_root: PathFragment) -> Arc<Self> {
        Self::with_functions(raw_fs, workspace_root, Vec::new())
    }

    /// Like [`new`](Self::new) plus extra registered functions (e.g. `CONFIGURED_TARGET`).
    pub fn with_functions(
        raw_fs: Arc<dyn FileSystem>,
        workspace_root: PathFragment,
        extra: Vec<(SkyFunctionName, Arc<dyn SkyFunction>)>,
    ) -> Arc<Self> {
        Self::with_functions_and_resolver(raw_fs, workspace_root, extra, Default::default())
    }

    /// Like [`with_functions`](Self::with_functions); external repositories are resolved through
    /// `repo_resolver` (owned by the caller, one slot per runtime — no process-global state).
    pub fn with_functions_and_resolver(
        raw_fs: Arc<dyn FileSystem>,
        workspace_root: PathFragment,
        extra: Vec<(SkyFunctionName, Arc<dyn SkyFunction>)>,
        repo_resolver: zel_packages::lookup::RepoResolverSlot,
    ) -> Arc<Self> {
        let mut evaluator = InMemoryMemoizingEvaluator::new();
        let timestamp_monitor =
            Arc::new(crate::timestamp_granularity::TimestampGranularityMonitor::default());
        let profiler = Arc::new(RwLock::new(None));
        let pkg_ctx = Arc::new(PackageLoadContext::default());
        let syscall_cache = Arc::new(zel_vfs::syscall_cache::SyscallCachingFileSystem::new(
            Arc::clone(&raw_fs),
            workspace_root.clone(),
        ));
        let cached_fs: Arc<dyn FileSystem> = Arc::clone(&syscall_cache) as Arc<dyn FileSystem>;
        let deleted_packages = Arc::new(RwLock::new(std::collections::BTreeSet::new()));
        let diff = Arc::new(RwLock::new(default_awareness()));
        let watch_hook: crate::WatchHook = {
            let diff_slot = Arc::clone(&diff);
            Arc::new(move |root, path, is_dir| {
                let d = Arc::clone(&diff_slot.read().unwrap());
                d.prepare_watch(root, path, is_dir);
            })
        };
        evaluator
            .register_function(
                SkyFunctionName::FILE_STATE,
                Arc::new(
                    FileStateFunction::with_watch_hook_and_profiler(
                        Arc::clone(&raw_fs),
                        Arc::clone(&watch_hook),
                        Arc::clone(&profiler),
                    )
                    .with_timestamp_monitor(Arc::clone(&timestamp_monitor)),
                ),
            )
            .register_function(SkyFunctionName::FILE, Arc::new(crate::FileFunction))
            .register_function(
                SkyFunctionName::DIRECTORY_LISTING_STATE,
                Arc::new(DirectoryListingStateFunction::with_watch_hook_and_profiler(
                    Arc::clone(&raw_fs),
                    watch_hook,
                    Arc::clone(&profiler),
                )),
            )
            .register_function(
                SkyFunctionName::PACKAGE_LOOKUP,
                Arc::new(PackageLookupFunction {
                    workspace_root,
                    repo_resolver: repo_resolver.clone(),
                    fs: Arc::clone(&cached_fs),
                    deleted_packages: Arc::clone(&deleted_packages),
                }),
            )
            .register_function(
                SkyFunctionName::CONTAINING_PACKAGE_LOOKUP,
                Arc::new(crate::ContainingPackageLookupFunction),
            )
            .register_function(
                SkyFunctionName::PACKAGE,
                Arc::new(PackageFunction::with_resolver(
                    Arc::clone(&cached_fs),
                    repo_resolver,
                )),
            )
            .register_function(
                SkyFunctionName::PACKAGE_ERROR,
                Arc::new(crate::PackageErrorFunction),
            )
            .register_function(
                SkyFunctionName::PACKAGE_ERROR_MESSAGE,
                Arc::new(crate::PackageErrorMessageFunction),
            )
            .register_function(
                SkyFunctionName::PACKAGE_LOAD,
                Arc::new(PackageLoadFunction::new(Arc::clone(&pkg_ctx))),
            )
            .register_function(
                SkyFunctionName::PACKAGE_PIECE,
                Arc::new(PackagePieceFunction::new(Arc::clone(&pkg_ctx))),
            );
        for (name, f) in extra {
            evaluator.register_function(name, f);
        }
        Arc::new(Self {
            evaluator,
            recording_fs: RecordingFileSystem::new(Arc::clone(&cached_fs)),
            raw_fs,
            syscall_cache,
            pkg_ctx,
            deleted_packages,
            diff,
            last_loading_options: Mutex::new(None),
            track_incremental_state: std::sync::atomic::AtomicBool::new(true),
            analysis_cache_discarded: std::sync::atomic::AtomicBool::new(false),
            package_load_keep_going: std::sync::atomic::AtomicBool::new(true),
            package_load_threads: std::sync::atomic::AtomicUsize::new(4),
            profiler,
            timestamp_monitor,
        })
    }

    /// Registers an additional function (e.g. `CONFIGURED_TARGET`, `ACTION_EXECUTION`).
    /// Must be called before the executor is shared.
    pub fn register(self: &mut Arc<Self>, name: SkyFunctionName, f: Arc<dyn SkyFunction>) -> bool {
        match Arc::get_mut(self) {
            Some(me) => {
                me.evaluator.register_function(name, f);
                true
            }
            None => false,
        }
    }

    /// File system for package loaders: it records observed paths so `PACKAGE_LOAD` can turn them
    /// into dependencies.
    pub fn recording_fs(&self) -> Arc<dyn FileSystem> {
        Arc::clone(&self.recording_fs)
    }

    pub fn set_profiler(&self, profiler: Option<Arc<zel_events::profiler::Profiler>>) {
        *self.profiler.write().unwrap() = profiler;
    }

    pub fn set_diff_awareness(&self, d: Arc<dyn DiffAwareness>) {
        d.on_attached(self.evaluator.node_count() > 0);
        *self.diff.write().unwrap() = d;
    }

    pub fn diff_awareness(&self) -> Arc<dyn DiffAwareness> {
        Arc::clone(&self.diff.read().unwrap())
    }

    pub fn diff_awareness_name(&self) -> &'static str {
        self.diff.read().unwrap().name()
    }

    /// `TimestampGranularityMonitor.setCommandStartTime()`: call at the start of every command.
    pub fn set_command_start_time(&self) {
        self.timestamp_monitor.set_command_start_time();
    }

    /// `TimestampGranularityMonitor.waitForTimestampGranularity()`: call at the end of every
    /// command. Blocks until the clock passes the command-start tick when any observed file's
    /// mtime shared it, so a rapid follow-up edit changes the mtime (or is otherwise detected).
    pub fn wait_for_timestamp_granularity(&self, out: &mut dyn std::io::Write) {
        self.timestamp_monitor.wait_for_timestamp_granularity(out);
    }

    pub fn reset_diff_awareness(&self) {
        self.diff.read().unwrap().reset();
    }

    /// `--notrack_incremental_state` (or `--batch && --discard_analysis_cache`): disables
    /// incremental state tracking across invocations. When disabled, `sync()` clears the graph.
    pub fn set_track_incremental_state(&self, track: bool) {
        let prev = self.track_incremental_state.swap(track, Ordering::SeqCst);
        if !track && prev {
            self.evaluator.clear();
            self.reset_diff_awareness();
        }
    }

    pub fn is_tracking_incremental_state(&self) -> bool {
        self.track_incremental_state.load(Ordering::SeqCst)
    }

    /// Configures `keep_going` and thread count for `PackageCache::load`.
    pub fn set_package_load_options(&self, keep_going: bool, threads: usize) {
        self.package_load_keep_going
            .store(keep_going, Ordering::SeqCst);
        self.package_load_threads
            .store(threads.max(1), Ordering::SeqCst);
    }

    /// `--loading_phase_threads`: evaluator threads used for each package load.
    pub fn set_package_load_threads(&self, threads: usize) {
        self.package_load_threads
            .store(threads.max(1), Ordering::SeqCst);
    }

    pub fn package_load_threads(&self) -> usize {
        self.package_load_threads.load(Ordering::SeqCst)
    }

    /// Updates the deleted-package option and invalidates cached package lookups.
    pub fn set_deleted_packages(&self, deleted: std::collections::BTreeSet<PackageIdentifier>) {
        let mut current = self.deleted_packages.write().unwrap();
        if *current != deleted {
            *current = deleted;
            drop(current);
            let keys = self
                .evaluator
                .keys_by_function(&[SkyFunctionName::PACKAGE_LOOKUP]);
            self.evaluator.invalidate(&keys);
        }
    }

    /// Per-command synchronization: injects the loading options and invalidates whatever changed
    /// on disk since the last command.
    pub fn sync(&self, loading_options: &str) -> SyncReport {
        self.sync_inner(loading_options, false).0
    }

    /// Like [`sync`](Self::sync), and also re-evaluates any dirty leaf filesystem nodes
    /// (`FILE_STATE` / `DIRECTORY_LISTING_STATE`) to report whether any observed input or loading
    /// option actually changed value (pruning racy-mtime false positives).
    pub fn sync_and_detect_changes(&self, loading_options: &str) -> (SyncReport, bool) {
        self.sync_inner(loading_options, true)
    }

    /// Updates the cached `loading_options` fingerprint without invalidating existing graph nodes
    /// (called after `CommandResolver::finish()` writes `MODULE.bazel.lock` for the already-loaded
    /// module graph so the next warm command does not misclassify that write as an external change).
    pub fn update_loading_options_silently(&self, loading_options: &str) {
        let mut last = self.last_loading_options.lock().unwrap();
        if last.is_some() {
            *last = Some(loading_options.to_string());
            self.evaluator.update_precomputed_silently(
                SkyKey::Precomputed(LOADING_OPTIONS_KEY.to_string()),
                Arc::new(StringSkyValue(loading_options.to_string())),
            );
        }
    }

    fn sync_inner(&self, loading_options: &str, probe_leaf_changes: bool) -> (SyncReport, bool) {
        // `SyscallCache.clear`: drop the previous command's cached source-tree lookups.
        self.syscall_cache.clear();
        let mut report = SyncReport::default();
        let mut state_reset = false;
        if !self.track_incremental_state.load(Ordering::SeqCst) {
            self.evaluator.clear();
            self.reset_diff_awareness();
            *self.last_loading_options.lock().unwrap() = None;
            state_reset = true;
        } else if self.analysis_cache_discarded.swap(false, Ordering::SeqCst) {
            self.evaluator.delete_functions(&[
                SkyFunctionName::CONFIGURED_TARGET,
                SkyFunctionName::ACTION_EXECUTION,
            ]);
            state_reset = true;
        }
        {
            let mut last = self.last_loading_options.lock().unwrap();
            report.loading_options_changed = last.as_deref() != Some(loading_options);
            *last = Some(loading_options.to_string());
        }
        self.evaluator.inject_precomputed(
            SkyKey::Precomputed(LOADING_OPTIONS_KEY.to_string()),
            Arc::new(StringSkyValue(loading_options.to_string())),
        );
        let diff = Arc::clone(&self.diff.read().unwrap());
        report.diff = diff.name().to_string();
        let modified = diff.get_diff(&self.evaluator, self.raw_fs.as_ref());
        if let ModifiedFileSet::Keys(k) = &modified {
            report.modified_keys = k.len();
        }
        report.dirtied_nodes = apply_diff(&self.evaluator, &modified);
        if !probe_leaf_changes {
            let any_changed = state_reset
                || !matches!(modified, ModifiedFileSet::Nothing)
                || report.loading_options_changed;
            return (report, any_changed);
        }
        if state_reset {
            report
                .change_causes
                .push("incremental state reset".to_string());
        }
        if report.loading_options_changed {
            report
                .change_causes
                .push("loading options (MODULE/WORKSPACE/lockfile/.bazelignore contents or loading flags) changed".to_string());
        }
        let any_changed = if state_reset || report.loading_options_changed {
            true
        } else {
            match &modified {
                ModifiedFileSet::Nothing => false,
                ModifiedFileSet::EverythingModified | ModifiedFileSet::EverythingDeleted => {
                    report.change_causes.push(format!(
                        "diff awareness ({}) reported everything modified",
                        report.diff
                    ));
                    true
                }
                ModifiedFileSet::Keys(keys) if keys.is_empty() => false,
                ModifiedFileSet::Keys(keys) => {
                    let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
                    for k in keys {
                        let name = format!("{k:?}");
                        let kind = name
                            .split(['(', ' ', '{'])
                            .next()
                            .unwrap_or("?")
                            .to_string();
                        *kinds.entry(kind).or_default() += 1;
                    }
                    report.change_causes.push(format!(
                        "modified keys by kind: {}",
                        kinds
                            .iter()
                            .map(|(k, n)| format!("{k}={n}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    ));
                    let res = self.evaluator.evaluate_with(
                        keys,
                        &EvaluationOptions {
                            keep_going: true,
                            threads: 1,
                            ..Default::default()
                        },
                    );
                    if !res.errors.is_empty() || !res.cycles.is_empty() {
                        report
                            .change_causes
                            .push("re-evaluating modified keys failed".to_string());
                        true
                    } else {
                        let pruned: std::collections::HashSet<&SkyKey> =
                            res.stats.pruned.iter().collect();
                        let changed: Vec<&SkyKey> =
                            keys.iter().filter(|k| !pruned.contains(*k)).collect();
                        report
                            .change_causes
                            .extend(changed.iter().take(5).map(|k| format!("{k:?}")));
                        if changed.len() > 5 {
                            report
                                .change_causes
                                .push(format!("... and {} more changed keys", changed.len() - 5));
                        }
                        report.changed_keys = changed.iter().map(|k| (*k).clone()).collect();
                        report.changed_keys_complete = true;
                        // Everything that read a changed key, transitively.
                        let mut seen: std::collections::HashSet<SkyKey> =
                            report.changed_keys.iter().cloned().collect();
                        let mut stack: Vec<SkyKey> = report.changed_keys.clone();
                        while let Some(k) = stack.pop() {
                            for d in self.evaluator.reverse_deps(&k) {
                                if seen.insert(d.clone()) {
                                    report.changed_dependents.push(d.clone());
                                    stack.push(d);
                                }
                            }
                        }
                        !changed.is_empty()
                    }
                }
            }
        };
        (report, any_changed)
    }

    /// Number of times the package loader actually ran.
    pub fn package_loads(&self) -> usize {
        self.pkg_ctx.loads.load(Ordering::SeqCst)
    }

    /// Ids of the packages the loader ran for so far, in order.
    pub fn package_load_log(&self) -> Vec<String> {
        self.pkg_ctx.load_log.lock().unwrap().clone()
    }

    /// Packages loaded successfully since the last call (clears the count), as Bazel's
    /// `PackageManager.getAndClearStatistics().getPackagesLoaded()`.
    pub fn take_successful_package_loads(&self) -> usize {
        self.pkg_ctx.take_successful_loads()
    }

    /// The `PackageCache` hook to install in `LoaderConfig::package_cache`.
    pub fn package_cache(self: &Arc<Self>) -> Arc<dyn PackageCache> {
        Arc::new(SkyframePackageCache {
            prefetched_fetch_failures: Mutex::new(HashMap::new()),
            exec: Arc::clone(self),
        })
    }

    /// `--discard_analysis_cache`: drops analysis and action-execution nodes.
    pub fn discard_analysis_cache(&self) -> usize {
        self.analysis_cache_discarded.store(true, Ordering::SeqCst);
        if !self.track_incremental_state.load(Ordering::SeqCst) {
            let n = self.evaluator.node_count();
            self.evaluator.clear();
            return n;
        }
        self.evaluator.delete_functions(&[
            SkyFunctionName::CONFIGURED_TARGET,
            SkyFunctionName::ACTION_EXECUTION,
        ])
    }

    pub fn evaluate(&self, roots: &[SkyKey], opts: &EvaluationOptions) -> EvaluationResult {
        self.evaluator.evaluate_with(roots, opts)
    }
}

struct SkyframePackageCache {
    exec: Arc<SkyframeExecutor>,
    /// Repository fetch failures seen by `prefetch`, kept for the `load` that needs the package so
    /// it reports that first attempt instead of fetching again. The graph nodes are invalidated
    /// right away (such failures are never memoized across commands), and this cache lives only
    /// as long as one command's loader, so an entry no `load` consumes is simply dropped.
    prefetched_fetch_failures: Mutex<HashMap<PackageIdentifier, PackageLoadError>>,
}

impl SkyframePackageCache {
    /// Fetches the repository of `id` before the package is evaluated. `evaluate_with` runs one
    /// evaluation at a time, so a fetch done inside it (by the lookup of the package's root)
    /// keeps every other package load waiting for the download; here the fetch holds no lock, so
    /// analysis threads that need different repositories download them at the same time, as
    /// Bazel's `RepositoryFetchFunction` does, and the evaluation then finds the repository
    /// fetched. A failed fetch is reported by the evaluation itself.
    fn fetch_repo_before_evaluation(loader: &Arc<PackageLoader>, id: &PackageIdentifier) {
        let resolver = &loader.config().lookup.resolver;
        let repo = id.repository();
        // The repositories the resolver's prefetch skips (the main one, `_main`, invisible ones)
        // need no slot, and the resolver is not asked about them (its session may be lazy).
        if repo.is_visible()
            && !repo.is_main()
            && repo.name() != "_main"
            && resolver.can_prefetch_concurrently()
        {
            let t0 = std::time::Instant::now();
            let _slot = FETCHING.take(repo);
            let waited = t0.elapsed();
            let t1 = std::time::Instant::now();
            resolver.prefetch_repo(repo);
            if std::env::var_os("ZEL_FETCH_TRACE").is_some() {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                if waited.as_millis() > 20 || t1.elapsed().as_millis() > 300 {
                    eprintln!(
                        "FETCHTRACE {now:.3} load {} slot_wait={}ms fetch={}ms",
                        repo.name(),
                        waited.as_millis(),
                        t1.elapsed().as_millis()
                    );
                }
            }
        }
    }
}

/// Repositories being fetched before an evaluation, across all threads: at most as many as the
/// queued prefetch of dependencies' repositories allows. A thread whose repository is already
/// being fetched by another thread takes no slot (it only waits for that fetch), so waiters
/// cannot keep a different repository from starting. Fetches the evaluation itself starts (the
/// holder of a fetch claim loading another repository) are not counted, so a fetch waiting for
/// a slot never holds up the one that would free it.
struct FetchSlots {
    /// The repositories being fetched.
    fetching: std::sync::Mutex<Vec<String>>,
    freed: std::sync::Condvar,
}

/// The fetches of all threads of the process.
static FETCHING: FetchSlots = FetchSlots::new();

struct FetchSlot<'a>(&'a FetchSlots, Option<String>);

impl FetchSlots {
    const MAX: usize = 16;

    const fn new() -> Self {
        Self {
            fetching: std::sync::Mutex::new(Vec::new()),
            freed: std::sync::Condvar::new(),
        }
    }

    fn take(&self, repo: &zel_cmdline::RepositoryName) -> FetchSlot<'_> {
        let mut guard = self.fetching.lock().unwrap();
        loop {
            let fetching = &mut *guard;
            if fetching.iter().any(|r| r == repo.name()) {
                return FetchSlot(self, None);
            }
            if fetching.len() < Self::MAX {
                fetching.push(repo.name().to_string());
                return FetchSlot(self, Some(repo.name().to_string()));
            }
            guard = self.freed.wait(guard).unwrap();
        }
    }
}

impl Drop for FetchSlot<'_> {
    fn drop(&mut self) {
        if let Some(repo) = &self.1 {
            self.0.fetching.lock().unwrap().retain(|r| r != repo);
            self.0.freed.notify_all();
        }
    }
}

impl PackageCache for SkyframePackageCache {
    fn load(
        &self,
        loader: &Arc<PackageLoader>,
        id: &PackageIdentifier,
    ) -> Result<Package, PackageLoadError> {
        if let Some(e) = self.prefetched_fetch_failures.lock().unwrap().remove(id) {
            return Err(e);
        }
        let key = SkyKey::PackageLoad(id.clone());
        // A package that is already loaded needs no evaluation. `evaluate_with` runs one
        // evaluation at a time, so waiting for it would hold this thread behind another
        // thread's repository fetch.
        let clean = self.exec.evaluator.peek(&key);
        if let Some(v) = clean
            .as_ref()
            .and_then(|v| v.downcast_ref::<PackageLoadValue>())
        {
            if v.0.is_ok() {
                return v.0.clone();
            }
        }
        // A clean node (a cached failure too) is answered without evaluating, so its repository
        // must not be fetched, or revalidated, for it.
        if clean.is_none() {
            Self::fetch_repo_before_evaluation(loader, id);
        }
        *self.exec.pkg_ctx.loader.lock().unwrap() = Some(Arc::downgrade(loader));
        self.exec.pkg_ctx.note_requester([id]);
        let opts = EvaluationOptions {
            keep_going: self.exec.package_load_keep_going.load(Ordering::SeqCst),
            threads: self.exec.package_load_threads.load(Ordering::SeqCst),
            cancel: None,
        };
        let res = self
            .exec
            .evaluator
            .evaluate_with(std::slice::from_ref(&key), &opts);
        match res.get::<PackageLoadValue>(&key) {
            Some(v) => {
                if matches!(&v.0, Err(e) if e.repo_fetch_error.is_some()) {
                    // Repository fetch failures depend on external/Bzlmod state outside the
                    // recording FS, so do not memoize them across commands.
                    self.exec.evaluator.invalidate(std::slice::from_ref(&key));
                }
                v.0.clone()
            }
            None => {
                let msg = res
                    .errors
                    .get(&key)
                    .map(|e| e.message.clone())
                    .unwrap_or_else(|| "package loading did not complete".to_string());
                Err(PackageLoadError {
                    message: msg,
                    events: Vec::new(),
                    repo_fetch_error: None,
                })
            }
        }
    }

    fn prefetch(&self, loader: &Arc<PackageLoader>, ids: &[PackageIdentifier]) {
        *self.exec.pkg_ctx.loader.lock().unwrap() = Some(Arc::downgrade(loader));
        self.exec.pkg_ctx.note_requester(ids);
        let keys: Vec<SkyKey> = ids.iter().cloned().map(SkyKey::PackageLoad).collect();
        let opts = EvaluationOptions {
            // Errors surface later, from the `load` of the package that is actually needed.
            keep_going: true,
            threads: self.exec.package_load_threads.load(Ordering::SeqCst),
            cancel: None,
        };
        {
            // A fresh evaluation supersedes any failure remembered from an earlier prefetch.
            let mut kept = self.prefetched_fetch_failures.lock().unwrap();
            for id in ids {
                kept.remove(id);
            }
        }
        let res = self.exec.evaluator.evaluate_with(&keys, &opts);
        for (id, key) in ids.iter().zip(&keys) {
            // Same rule as `load`: fetch failures depend on state outside the recording FS.
            if let Some(Err(e)) = res.get::<PackageLoadValue>(key).map(|v| &v.0) {
                if e.repo_fetch_error.is_some() {
                    self.prefetched_fetch_failures
                        .lock()
                        .unwrap()
                        .insert(id.clone(), e.clone());
                    self.exec.evaluator.invalidate(std::slice::from_ref(key));
                }
            }
        }
    }

    fn load_piece(
        &self,
        loader: &Arc<PackageLoader>,
        id: &PackageIdentifier,
        target_name: &str,
    ) -> Result<Package, PackageLoadError> {
        let key = SkyKey::PackagePiece(id.clone(), target_name.to_string());
        // Before the loader is installed: the fetch can block while another caller installs its
        // own, and the evaluation must run with this caller's.
        if self.exec.evaluator.peek(&key).is_none() {
            Self::fetch_repo_before_evaluation(loader, id);
        }
        *self.exec.pkg_ctx.loader.lock().unwrap() = Some(Arc::downgrade(loader));
        self.exec.pkg_ctx.note_requester([id]);
        let opts = EvaluationOptions {
            keep_going: self.exec.package_load_keep_going.load(Ordering::SeqCst),
            threads: self.exec.package_load_threads.load(Ordering::SeqCst),
            cancel: None,
        };
        let res = self
            .exec
            .evaluator
            .evaluate_with(std::slice::from_ref(&key), &opts);
        match res.get::<PackagePieceValue>(&key) {
            Some(value) => {
                if matches!(&value.0, Err(error) if error.repo_fetch_error.is_some()) {
                    self.exec.evaluator.invalidate(std::slice::from_ref(&key));
                }
                value.0.clone()
            }
            None => {
                let message = res
                    .errors
                    .get(&key)
                    .map(|error| error.message.clone())
                    .unwrap_or_else(|| "package piece loading did not complete".to_string());
                Err(PackageLoadError {
                    message,
                    events: Vec::new(),
                    repo_fetch_error: None,
                })
            }
        }
    }
}

/// Hash of the inputs that influence package loading but are not file reads of the loader
/// itself: the caller's option strings plus the content of the workspace/module root files.
pub fn loading_signature(
    fs: &dyn FileSystem,
    workspace_root: &PathFragment,
    extra: &[String],
) -> String {
    let mut h = zel_util::Fingerprint::new();
    for e in extra {
        h.add_str(e);
    }
    for f in [
        "MODULE.bazel",
        "MODULE.bazel.lock",
        "WORKSPACE",
        "WORKSPACE.bazel",
        "WORKSPACE.bzlmod",
        "REPO.bazel",
        ".bazelignore",
    ] {
        let p = workspace_root.get_relative_str(f);
        match fs.read_file(&p) {
            Ok(b) => {
                h.add_str(f);
                h.add_bytes(&b);
            }
            Err(_) => {
                h.add_str(f);
                h.add_str("<absent>");
            }
        }
    }
    h.hex_digest_and_reset()
}

// ---------------------------------------------------------------------------------------
// ACTION_EXECUTION

/// Execution backend for `ACTION_EXECUTION` nodes (`ActionExecutionFunction`).
pub trait ActionRunner: Send + Sync {
    /// Inputs of the action: source files and the ids of actions generating other inputs.
    fn inputs(&self, action_id: &str) -> Option<ActionInputs>;
    /// Runs the action; returns a digest identifying its outputs.
    fn run(&self, action_id: &str) -> Result<String, String>;
}

#[derive(Debug, Clone, Default)]
pub struct ActionInputs {
    pub sources: Vec<RootedPath>,
    pub generated: Vec<String>,
}

/// Value of an executed action: digest of its outputs (the output metadata in Bazel).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionExecutionValue {
    pub output_digest: String,
}

impl SkyValue for ActionExecutionValue {
    fn eq_value(&self, other: &dyn SkyValue) -> bool {
        crate::sky_eq(self, other)
    }
}

/// An action only re-runs when one of its inputs actually changed; if re-running yields
/// identical outputs, dependents are not re-run (change pruning).
pub struct ActionExecutionFunction {
    pub runner: Arc<dyn ActionRunner>,
}

impl SkyFunction for ActionExecutionFunction {
    fn compute(
        &self,
        key: &SkyKey,
        env: &mut Environment<'_>,
    ) -> Result<Option<Arc<dyn SkyValue>>, SkyFunctionError> {
        let SkyKey::ActionExecution(id) = key else {
            return Err(SkyFunctionError::persistent(
                "Expected ActionExecution SkyKey",
            ));
        };
        let inputs = self
            .runner
            .inputs(id)
            .ok_or_else(|| SkyFunctionError::persistent(format!("unknown action {id}")))?;
        let mut keys: Vec<SkyKey> = inputs
            .sources
            .iter()
            .cloned()
            .map(SkyKey::FileState)
            .collect();
        keys.extend(
            inputs
                .generated
                .iter()
                .cloned()
                .map(SkyKey::ActionExecution),
        );
        env.get_values(&keys);
        if env.values_missing() {
            return Ok(None);
        }
        let digest = self.runner.run(id).map_err(SkyFunctionError::persistent)?;
        Ok(Some(Arc::new(ActionExecutionValue {
            output_digest: digest,
        })))
    }
}

#[cfg(test)]
mod fetch_slot_tests {
    use super::{FetchSlot, FetchSlots};
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use zel_cmdline::RepositoryName;

    fn repo(name: &str) -> RepositoryName {
        RepositoryName::create(name).unwrap()
    }

    #[test]
    fn waiters_for_a_repository_in_flight_take_no_slot() {
        // Sixteen distinct repositories fill the slots; threads waiting for those same
        // repositories do not count, and a seventeenth repository waits for a free slot.
        // Its own slots: the process-wide ones are used by the other tests' fetches.
        let slots: &'static FetchSlots = Box::leak(Box::new(FetchSlots::new()));
        let held: Vec<FetchSlot> = (0..FetchSlots::MAX)
            .map(|i| slots.take(&repo(&format!("slot-test-{i}"))))
            .collect();
        assert!(held.iter().all(|s| s.1.is_some()));
        let same = slots.take(&repo("slot-test-3"));
        assert!(
            same.1.is_none(),
            "a waiter for a repository in flight takes no slot"
        );
        let got = Arc::new(AtomicBool::new(false));
        let waiter = {
            let got = got.clone();
            std::thread::spawn(move || {
                let _slot = slots.take(&repo("slot-test-extra"));
                got.store(true, SeqCst);
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(!got.load(SeqCst), "no slot is free for another repository");
        drop(held);
        let started = Instant::now();
        while !got.load(SeqCst) && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(got.load(SeqCst), "a freed slot lets it start");
        waiter.join().unwrap();
    }
}
