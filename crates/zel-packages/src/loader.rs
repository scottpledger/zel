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

//! The package loader: evaluates `BUILD` files (and the `.bzl` files they `load()`) into
//! [`Package`]s, mirroring `PackageFunction`, `PackageFactory`, `BzlLoadFunction`,
//! `StarlarkNativeModule`, `RuleFactory` and `TargetRecorder`.

use crate::allowlist::function_transition_checkers;
use crate::attr::{
    convert_label, convert_plain, convert_value, convert_value_opt, infer_attribute, AttrType,
    AttrValue, Attribute, ConvertCtx, SelectPart,
};
use crate::glob::{self, GlobContext, GlobOp};
use crate::lookup::{
    EventKind, PackageEvent, PackageLookup, PackageLookupConfig, RepoFile, RepoResolver,
};
use crate::pkg_spec::PackageSpec;
use crate::rule_class::{native_rule_classes, starlark_rule_class, RuleClass};
use crate::{Package, PackageArgs, RuleExtra, RuleInstance, Target};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use zel_cmdline::{Label, PackageIdentifier, RepositoryMapping, RepositoryName};
use zel_starlark::{
    BigInt, EvalContext, Location, StarlarkDict, StarlarkError, StarlarkList, StructValue, Value,
};
use zel_vfs::{FileSystem, PathFragment};

/// Loader configuration (the relevant subset of Bazel's loading options).
pub struct LoaderConfig {
    pub lookup: PackageLookupConfig,
    pub semantics: zel_starlark::StarlarkSemantics,
    pub default_visibility: Option<Vec<Label>>,
    /// Optional memoizing front for [`PackageLoader::load_package`] (Skyframe-backed in the
    /// server): consulted instead of loading from disk on every call.
    pub package_cache: Option<Arc<dyn PackageCache>>,
    /// Package paths selected by `--experimental_lazy_macro_expansion_packages`.
    pub lazy_macro_expansion_packages: Vec<String>,
    /// Default of `glob(allow_empty = ...)` (`!--incompatible_disallow_empty_glob`).
    pub allow_empty_glob: bool,
    /// Whether `--incompatible_use_cc_configure_from_rules_cc` is enabled.
    pub incompatible_use_cc_configure_from_rules_cc: bool,
    /// Whether `--experimental_dormant_deps` is enabled.
    pub experimental_dormant_deps: bool,
    /// Whether `--experimental_rule_extension_api` is enabled (the default).
    pub experimental_rule_extension_api: bool,
    /// Whether `--incompatible_no_attr_license` is enabled (default true).
    pub incompatible_no_attr_license: bool,
    /// Config-setting visibility compatibility flags.
    pub incompatible_enforce_config_setting_visibility: bool,
    pub incompatible_config_setting_private_default_visibility: bool,
    /// `--experimental_bzl_visibility` (default `true`): enables `visibility()` in `.bzl` files.
    pub experimental_bzl_visibility: bool,
    /// `--check_bzl_visibility` (default `true`): when `false`, demotes `.bzl` load visibility
    /// violations to warnings.
    pub check_bzl_visibility: bool,
    /// Options listed in `--incompatible_disable_transitions_on`.
    pub incompatible_disable_transitions_on: Vec<String>,
    /// `--incompatible_autoload_externally` entries (default empty in Bazel 9.3.2).
    pub incompatible_autoload_externally: Vec<String>,
    /// `--incompatible_disable_autoloads_in_main_repo` (default `true` in Bazel 9.3.2).
    pub incompatible_disable_autoloads_in_main_repo: bool,
    /// `--repositories_without_autoloads` entries (default empty).
    pub repositories_without_autoloads: Vec<String>,
    /// Whether to apply `//tools/build_rules:prelude_bazel` (main repo only).
    pub use_prelude: bool,
    /// `--experimental_sibling_repository_layout`: when `false`, `//...` skips top-level `external/`.
    pub sibling_repository_layout: bool,
    /// Whether deprecated Label APIs are available.
    pub incompatible_enable_deprecated_label_apis: bool,
    /// `--incompatible_stop_exporting_language_modules`: `android_common` is then only
    /// available to `.bzl` files in `@rules_android`.
    pub incompatible_stop_exporting_language_modules: bool,
    /// `--incompatible_enable_proto_toolchain_resolution` (default `true` in Bazel 9), exposed to
    /// builtins as `proto_common_do_not_use.incompatible_enable_proto_toolchain_resolution()`.
    pub incompatible_enable_proto_toolchain_resolution: bool,
    /// `--experimental_enable_scl_dialect` (default `true` in Bazel 9).
    pub experimental_enable_scl_dialect: bool,
    /// Value exposed as `native.bazel_version` in `.bzl` files.
    pub bazel_version: String,
    /// Handler for host calls that belong to an embedding runtime (Bzlmod repository rules and
    /// `repository_ctx`/`module_ctx` methods called from helper `.bzl` files evaluated here).
    /// Consulted first for names accepted by [`is_external_host_call`].
    pub external_host: Option<zel_starlark::HostFn>,
    /// Lets an embedding runtime evaluate selected `.bzl` files itself (files defining repository
    /// rules / module extensions): returns `None` to let the loader evaluate the file.
    pub bzl_override: Option<BzlOverride>,
}

/// See [`LoaderConfig::bzl_override`].
pub type BzlOverride =
    Arc<dyn Fn(&Label) -> Option<Result<BTreeMap<String, Value>, String>> + Send + Sync>;

/// Whether a host call name (`call:repository_rule`, `method:module_ctx.file`, ...) is routed to
/// [`LoaderConfig::external_host`].
pub fn is_external_host_call(name: &str) -> bool {
    name.starts_with("method:")
        || name.starts_with("attr:")
        || name.starts_with("native_fn:")
        || matches!(
            name,
            "call:repository_rule"
                | "call:native_repo_rule"
                | "call:module_extension"
                | "repository_rule"
                | "module_extension"
                | "tag_class"
                | "extension_metadata"
        )
}

impl LoaderConfig {
    pub fn new(fs: Arc<dyn FileSystem>, resolver: Arc<dyn RepoResolver>) -> Self {
        let semantics = zel_starlark::StarlarkSemantics {
            incompatible_no_implicit_file_export: false,
            ..Default::default()
        };
        Self {
            lookup: PackageLookupConfig {
                fs,
                resolver,
                deleted_packages: BTreeSet::new(),
                package_roots: Vec::new(),
                execroot: None,
                subpackage_memo: Default::default(),
            },
            package_cache: None,
            semantics,
            default_visibility: None,
            lazy_macro_expansion_packages: Vec::new(),
            allow_empty_glob: true,
            incompatible_use_cc_configure_from_rules_cc: false,
            experimental_dormant_deps: false,
            experimental_rule_extension_api: true,
            incompatible_no_attr_license: true,
            incompatible_enforce_config_setting_visibility: true,
            incompatible_config_setting_private_default_visibility: false,
            experimental_bzl_visibility: true,
            check_bzl_visibility: true,
            incompatible_disable_transitions_on: Vec::new(),
            incompatible_autoload_externally: Vec::new(),
            incompatible_disable_autoloads_in_main_repo: true,
            repositories_without_autoloads: Vec::new(),
            use_prelude: true,
            sibling_repository_layout: false,
            incompatible_enable_deprecated_label_apis: true,
            incompatible_stop_exporting_language_modules: false,
            incompatible_enable_proto_toolchain_resolution: true,
            experimental_enable_scl_dialect: true,
            bazel_version: zel_util::default_bazel_version(),
            external_host: None,
            bzl_override: None,
        }
    }
}

/// A memoizing cache of loaded packages. Implementations call
/// [`PackageLoader::load_package_uncached`] on a miss.
pub trait PackageCache: Send + Sync {
    fn load(
        &self,
        loader: &Arc<PackageLoader>,
        id: &PackageIdentifier,
    ) -> Result<Package, PackageLoadError>;

    fn load_piece(
        &self,
        loader: &Arc<PackageLoader>,
        id: &PackageIdentifier,
        target_name: &str,
    ) -> Result<Package, PackageLoadError> {
        loader.load_package_piece_uncached(id, target_name)
    }

    /// Evaluates every package in `ids` in one batch so independent loads can run in parallel
    /// (`SkyframeExecutor` evaluates all keys in a single `ParallelEvaluator` run). Results stay
    /// in the cache for later [`PackageCache::load`] calls; errors are not reported here. The
    /// default does nothing, since without a graph there is nowhere to keep the results.
    fn prefetch(&self, _loader: &Arc<PackageLoader>, _ids: &[PackageIdentifier]) {}
}

/// A package that could not be loaded at all (as opposed to one containing errors).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageLoadError {
    /// Bazel's message, e.g. `no such package 'x': BUILD file not found ...`.
    pub message: String,
    pub events: Vec<PackageEvent>,
    /// Set when loading failed because fetching an external repository or evaluating its module
    /// extension failed; holds the raw diagnostic and classification from the repository resolver.
    pub repo_fetch_error: Option<crate::lookup::RepoFetchError>,
}

impl std::fmt::Display for PackageLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Load visibility recorded by `visibility(...)` in a `.bzl` or `.scl` module (`BzlVisibility`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BzlVisibility {
    Public,
    Restricted(Vec<PackageSpec>),
}

impl BzlVisibility {
    pub(crate) fn allows(
        &self,
        defining_pkg: &PackageIdentifier,
        demanding_pkg: &PackageIdentifier,
    ) -> bool {
        if defining_pkg == demanding_pkg
            || demanding_pkg.repository().name() == crate::builtins::BUILTINS_REPO
        {
            return true;
        }
        match self {
            Self::Public => true,
            Self::Restricted(specs) => specs.iter().any(|s| s.matches_positive(demanding_pkg)),
        }
    }
}

/// Active `.bzl` initialization state passed to `visibility(...)` during top-level `.bzl` eval.
pub(crate) struct BzlInitSlot {
    pub(crate) initializing: bool,
    pub(crate) visibility: Option<BzlVisibility>,
}

/// `StarlarkBuiltinsValue.transitiveDigest` of Bazel 9.3.2: the transitive digest of its bundled
/// `@_builtins//:exports.bzl`. A bundled file's own digest is the SHA-256 of its virtual path
/// (`/virtual_builtins_bzl/<path>`, `ConfiguredRuleClassProvider.BundledFileSystem`), and a file's
/// transitive digest is SHA-256 over its digest followed by the transitive digests of its loads in
/// load order (`BzlLoadFunction`).
const BAZEL_BUILTINS_TRANSITIVE_DIGEST: [u8; 32] = [
    0xb1, 0x8c, 0x6d, 0x6c, 0x28, 0x5e, 0x24, 0x8c, 0x23, 0x0b, 0xf7, 0x2d, 0xeb, 0x29, 0xc3, 0x40,
    0x96, 0x85, 0x2a, 0xbf, 0x56, 0x32, 0x74, 0x79, 0xef, 0x42, 0x2b, 0xf2, 0x61, 0xc6, 0x47, 0x17,
];

/// An evaluated `.bzl` module.
struct BzlModule {
    exports: BTreeMap<String, Value>,
    visibility: BzlVisibility,
    /// `BzlLoadValue.getTransitiveDigest()` stand-in: SHA-256 over the file's digest and the
    /// transitive digests of its direct loads (the real one also covers the `@_builtins` digest of
    /// the Bazel binary, which has no counterpart here).
    digest: [u8; 32],
    observed_files: Vec<(PathFragment, [u8; 32])>,
    /// Warning events of this module and its transitive loads (e.g. invalid UTF-8), replayed to
    /// every importer, also when the module is served from the cache.
    warnings: Vec<PackageEvent>,
    /// `print()` output of this module and its transitive loads. Bazel evaluates a `.bzl` file
    /// once, so the output is reported by the first importer only (it then lives on in that
    /// package's own events).
    debug_events: Vec<PackageEvent>,
    debug_emitted: std::sync::atomic::AtomicBool,
    /// Canonical labels of every module this module loads, directly or transitively.
    transitive_loads: Arc<std::collections::BTreeSet<String>>,
    /// Keeps the module's environment (globals, private functions such as an aspect's
    /// implementation) alive for as long as its exports can be used. The exports can hold host
    /// ids (`aspect()`, `provider()`, ...) whose tables reference functions of this module that
    /// are not exported themselves; without this the module collector could reclaim them under a
    /// live loader.
    _module_env: Option<Arc<zel_starlark::syntax::ast::ModuleEnv>>,
}

/// Failure to load a `.bzl` file.
#[derive(Clone)]
struct BzlError {
    events: Vec<PackageEvent>,
    message: String,
    observed_files: Vec<(PathFragment, Option<[u8; 32]>)>,
}

type BzlResult = Result<Arc<BzlModule>, BzlError>;

#[derive(Clone)]
struct RuleDef {
    name: Option<String>,
    explicit_name: Option<String>,
    attrs: Vec<Attribute>,
    executable: bool,
    test: bool,
    outputs: Vec<(String, String)>,
    outputs_fn: Option<Value>,
    build_setting: bool,
    build_setting_flag: bool,
    extendable: bool,
    initializers: Vec<Value>,
    /// Registry index of the rule that declared each entry of `initializers` (inherited ones
    /// point at the parent), for the private-attribute allowlist check.
    initializer_owners: Vec<usize>,
    class: Option<Arc<RuleClass>>,
    implementation: Value,
    /// Implementations of the `parent` chain, nearest parent first (`ctx.super()`).
    parent_implementations: Vec<Value>,
    kwargs: BTreeMap<String, Value>,
    definition_stack: Vec<(String, String)>,
    /// The rule (or its parent chain) uses a Starlark-defined transition
    /// (`hasStarlarkDefinedTransition`).
    has_starlark_transition: bool,
}

#[derive(Clone)]
struct MacroDef {
    name: Option<String>,
    attrs: Vec<Attribute>,
    implementation: Value,
    finalizer: bool,
    bzl_label: Option<Label>,
    /// Package of the `.bzl` file that defined the macro.
    def_pkg: PackageIdentifier,
    /// `file:line:col` of the statement that defined the macro (`macro(...)` call).
    def_location: String,
}

/// A memoized file digest plus the stat identity it was computed under.
#[derive(Clone, Copy)]
struct ObservedDigest {
    size: u64,
    mtime_ms: u64,
    ctime_ms: u64,
    node_id: u64,
    digest: [u8; 32],
}

/// A file modified within this window of being hashed could still change without altering its
/// stat identity (coarse timestamps), so its digest is never memoized.
const OBSERVED_DIGEST_RACY_WINDOW_MS: u64 = 2_000;

#[derive(Clone)]
struct CachedBuiltins {
    toplevels: BTreeMap<String, Value>,
    bzl_cache: HashMap<String, BzlResult>,
    rules: Vec<RuleDef>,
    macros: Vec<MacroDef>,
}

#[derive(Default)]
struct Registry {
    rules: Vec<RuleDef>,
    macros: Vec<MacroDef>,
}

/// A queued symbolic macro invocation (`MacroInstance`).
struct MacroCall {
    macro_id: usize,
    name: String,
    /// Converted attribute values incl. defaults (`name` excluded).
    values: BTreeMap<String, AttrValue>,
    parent: Option<String>,
    visibility_chain: Vec<crate::MacroVisibilityContext>,
    location: String,
}

/// The package loader.
pub struct PackageLoader {
    cfg: LoaderConfig,
    rule_classes: BTreeMap<String, Arc<RuleClass>>,
    /// Evaluation caches. Shared across loaders (see [`LoaderCaches`]) so `.bzl` work survives
    /// between commands.
    caches: Arc<LoaderCaches>,
    /// Why the bundled `@_builtins` tree could not be unpacked, if it could not.
    builtins_materialize_error: Option<String>,
    /// Parsed `--incompatible_autoload_externally` configuration (or validation error).
    autoload_symbols: Result<crate::autoload::AutoloadSymbols, crate::autoload::AutoloadError>,
}

impl LoaderCaches {
    /// How many cached `.bzl` modules were found stale and re-evaluated. Each leaves its old
    /// rule/macro definitions in the registry, so holders may drop the caches past a threshold.
    pub fn stale_reloads(&self) -> u64 {
        self.stale_reloads
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// `(epoch, valid, one label per distinct location to re-check)`.
type ClosureMemo = (u64, bool, Vec<Label>);

/// The loader state that is valid across loaders built from the same configuration: the rule /
/// macro registry that exported host ids index into, evaluated `.bzl` modules, memoized file
/// digests, and the builtins / autoload toplevels. Bazel keeps the equivalent `BzlLoadValue`s in
/// the Skyframe graph between commands. A holder must only share one instance between loaders
/// whose [`LoaderConfig`] (semantics, options, repository layout) is equivalent.
/// Cached modules are re-validated against their observed file digests on first use in each new
/// validation epoch (every loader built over shared caches starts one).
#[derive(Default)]
pub struct LoaderCaches {
    /// Per epoch memo of [`PackageLoader::bzl_locations_valid`]: whether a module's package and
    /// those of its transitive loads are valid, and one label per distinct location to re-check.
    closure_memo: Mutex<HashMap<String, ClosureMemo>>,
    /// Number of cached modules that turned out stale and were evaluated again.
    stale_reloads: std::sync::atomic::AtomicU64,
    registry: Mutex<Registry>,
    bzl_cache: Mutex<HashMap<String, BzlResult>>,
    /// SHA-256 of files already hashed by `bzl_entry_fresh`, keyed by path and validated by stat.
    observed_digest_memo: Mutex<HashMap<PathFragment, ObservedDigest>>,
    /// Current validation epoch and the epoch in which each `bzl_cache` entry was last validated.
    /// Like Bazel's Skyframe, a loaded module is trusted for the rest of an epoch (one command);
    /// see [`PackageLoader::begin_validation_epoch`].
    bzl_epoch: std::sync::atomic::AtomicU64,
    bzl_validated: Mutex<HashMap<String, u64>>,
    /// What touching a validated module's observed files recorded, per epoch, so later loads in
    /// the epoch replay it instead of stat-ing every file again.
    /// Bumped whenever a `bzl_cache` entry is replaced or dropped, so a capture that raced with
    /// that is not stored against the new entry.
    bzl_generation: std::sync::atomic::AtomicU64,
    bzl_observations: Mutex<HashMap<String, (u64, Arc<zel_vfs::Observations>)>>,
    /// `exported_toplevels` of `@_builtins//:exports.bzl` (computed on first use).
    builtin_toplevels: Mutex<BuiltinToplevels>,
    /// Wakes threads waiting for another thread's `builtin_toplevels` evaluation.
    builtin_toplevels_cv: std::sync::Condvar,
    /// Lazily loaded autoloaded symbol values from external ruleset repositories.
    autoload_values: Mutex<AutoloadValues>,
    /// Notifies concurrent threads waiting on an in-flight `autoload_values` load.
    /// Modules being evaluated right now and the threads waiting for them (single-flight).
    bzl_flights: Mutex<BzlFlights>,
    bzl_flights_cv: std::sync::Condvar,
    /// Number of `.bzl` modules evaluated (cache misses that were not single-flighted away).
    bzl_evaluations: std::sync::atomic::AtomicU64,
    autoload_values_cv: std::sync::Condvar,
    /// Canonical labels of the autoloaded modules and their transitive loads (counted in
    /// `PackageLoadMetrics.num_transitive_loads` for packages that use autoloads).
    autoload_modules: Mutex<std::collections::BTreeSet<String>>,
}

/// Which thread evaluates each in-flight module and which module each blocked thread waits for.
#[derive(Default)]
struct BzlFlights {
    owners: HashMap<String, std::thread::ThreadId>,
    waiting: HashMap<std::thread::ThreadId, String>,
}

/// Ends a module's flight when the evaluation finishes (or unwinds) and wakes its waiters.
struct BzlFlightGuard<'a> {
    caches: &'a LoaderCaches,
    key: Option<String>,
}

impl Drop for BzlFlightGuard<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.caches
                .bzl_flights
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .owners
                .remove(&key);
            self.caches.bzl_flights_cv.notify_all();
        }
    }
}

/// Keys under which the thread initializing the builtins / the autoload values is registered in
/// [`BzlFlights::owners`], so threads waiting for them take part in the wait-cycle check like
/// `.bzl` waits.
const BUILTINS_FLIGHT_KEY: &str = "\0builtins";
const AUTOLOAD_FLIGHT_KEY: &str = "\0autoload";

/// How often a package load that skipped a prerequisite is repeated (5 ms apart) before its
/// result is accepted (tests simulate a cycle that never ends).
const MAX_SKIP_RETRIES: u32 = if cfg!(test) { 3 } else { 2000 };

thread_local! {
    /// Number of times this thread went on without builtins/autoloads another thread was
    /// initializing, to avoid a wait cycle. Results computed across such a skip are not cached.
    static SKIPPED_PREREQS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn skipped_prereqs() -> u64 {
    SKIPPED_PREREQS.with(std::cell::Cell::get)
}

impl LoaderCaches {
    /// Whether `me` waiting for `owner` would close a cycle of waiting threads.
    fn wait_would_cycle(
        st: &BzlFlights,
        me: std::thread::ThreadId,
        owner: std::thread::ThreadId,
    ) -> bool {
        let mut t = owner;
        loop {
            if t == me {
                return true;
            }
            match st.waiting.get(&t).and_then(|k| st.owners.get(k)) {
                Some(&next) => t = next,
                None => return false,
            }
        }
    }

    /// Registers the calling thread as the one initializing `key`'s prerequisite.
    fn named_flight_begin(&self, key: &str) {
        self.bzl_flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owners
            .insert(key.to_string(), std::thread::current().id());
    }

    fn named_flight_end(&self, key: &str) {
        self.bzl_flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .owners
            .remove(key);
    }

    /// Notes that the calling thread is about to wait for `key`, initialized by `owner`.
    /// `false` when that wait would close a cycle (the owner waits, directly or not, for this
    /// thread): the caller must not wait, and the skip is recorded.
    fn named_wait_begin(&self, key: &str, owner: std::thread::ThreadId) -> bool {
        let me = std::thread::current().id();
        let mut st = self
            .bzl_flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if Self::wait_would_cycle(&st, me, owner) {
            SKIPPED_PREREQS.with(|c| c.set(c.get() + 1));
            return false;
        }
        st.waiting.insert(me, key.to_string());
        true
    }

    fn named_wait_end(&self) {
        self.bzl_flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .waiting
            .remove(&std::thread::current().id());
    }

    /// Single-flight for `.bzl` evaluation: `Ok(guard)` means the caller evaluates the module;
    /// `Err(())` means another thread evaluated it meanwhile and the caller should look at the
    /// cache again. A thread never waits if that would close a wait cycle (two threads loading
    /// modules that load each other's); it then evaluates the module itself, as before.
    fn begin_bzl_flight(&self, key: &str) -> Result<BzlFlightGuard<'_>, ()> {
        let me = std::thread::current().id();
        let mut st = self
            .bzl_flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(&owner) = st.owners.get(key) else {
            st.owners.insert(key.to_string(), me);
            return Ok(BzlFlightGuard {
                caches: self,
                key: Some(key.to_string()),
            });
        };
        let cycle = Self::wait_would_cycle(&st, me, owner);
        if cycle {
            return Ok(BzlFlightGuard {
                caches: self,
                key: None,
            });
        }
        st.waiting.insert(me, key.to_string());
        // The wait graph knows about module and builtins/autoload waits but not repository
        // fetches, so a last-resort bound keeps an unmodelled wait from hanging the command. The
        // fallback evaluates without a claim and the copy that finishes first is the one kept.
        let deadline = std::time::Instant::now() + BZL_FLIGHT_WAIT_LIMIT;
        while st.owners.contains_key(key) {
            let now = std::time::Instant::now();
            if now >= deadline {
                st.waiting.remove(&me);
                return Ok(BzlFlightGuard {
                    caches: self,
                    key: None,
                });
            }
            st = self
                .bzl_flights_cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        st.waiting.remove(&me);
        Err(())
    }
}

/// Longest a thread waits for another thread's evaluation of one module before evaluating it
/// itself (see `begin_bzl_flight`).
const BZL_FLIGHT_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Key under which `exported_rules` are stored in the builtins map (not a valid identifier).
const EXPORTED_RULES_KEY: &str = "<exported_rules>";

/// Resets `Loading` to `Unloaded` and wakes waiters if the thread that set it unwinds.
struct BuiltinsLoadGuard<'a> {
    caches: &'a LoaderCaches,
    armed: bool,
}

impl Drop for BuiltinsLoadGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut st = self
            .caches
            .builtin_toplevels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(&*st, BuiltinToplevels::Loading(Some(_))) {
            *st = BuiltinToplevels::Unloaded;
        }
        drop(st);
        self.caches.named_flight_end(BUILTINS_FLIGHT_KEY);
        self.caches.builtin_toplevels_cv.notify_all();
    }
}

#[derive(Default)]
enum BuiltinToplevels {
    #[default]
    Unloaded,
    /// Being evaluated by that thread (`None`: never waited for, see `cached_embedded_builtins`).
    Loading(Option<std::thread::ThreadId>),
    Ready(Arc<BTreeMap<String, Value>>),
    Failed(String),
}

/// What a thread entering `inject_builtin_toplevels` must do.
enum BuiltinsClaim {
    /// The builtins are ready: copy them into the context.
    Ready(Arc<BTreeMap<String, Value>>),
    /// Run without them (they failed, or this very thread is evaluating them).
    Skip,
    /// This thread claimed the evaluation (the state is now `Loading(Some(this thread))`).
    Load,
}

/// Claims the builtins evaluation, or waits for the thread that holds it. A thread that returned
/// early while another was still evaluating would build its package with the placeholder
/// `java_common`/`cc_common` structs and fail with "has no method 'internal_DO_NOT_USE'".
fn claim_builtins_load(caches: &LoaderCaches) -> BuiltinsClaim {
    let me = std::thread::current().id();
    let mut st = caches
        .builtin_toplevels
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        match &*st {
            BuiltinToplevels::Ready(m) => return BuiltinsClaim::Ready(Arc::clone(m)),
            BuiltinToplevels::Failed(_) => return BuiltinsClaim::Skip,
            // The evaluating thread itself (the builtins' own `.bzl` files) runs without
            // builtins; any other thread waits for them, since a package evaluated before they are
            // ready would be missing them.
            BuiltinToplevels::Loading(None) => return BuiltinsClaim::Skip,
            BuiltinToplevels::Loading(Some(owner)) if *owner == me => return BuiltinsClaim::Skip,
            BuiltinToplevels::Loading(Some(owner)) => {
                // Waiting must not close a cycle with `.bzl` waits (the loading thread may be
                // blocked on a module this thread is evaluating); then this thread goes on
                // without builtins, as it did before they were awaited.
                if !caches.named_wait_begin(BUILTINS_FLIGHT_KEY, *owner) {
                    return BuiltinsClaim::Skip;
                }
                st = caches
                    .builtin_toplevels_cv
                    .wait(st)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                caches.named_wait_end();
            }
            BuiltinToplevels::Unloaded => {
                *st = BuiltinToplevels::Loading(Some(me));
                caches.named_flight_begin(BUILTINS_FLIGHT_KEY);
                return BuiltinsClaim::Load;
            }
        }
    }
}

#[derive(Default)]
enum AutoloadValues {
    #[default]
    Unloaded,
    Loading(std::thread::ThreadId),
    Ready(BTreeMap<String, Value>),
    Failed(String),
}

/// Mutable state while a `BUILD` file is being evaluated (`Package.Builder`).
struct PackageState {
    id: PackageIdentifier,
    #[allow(dead_code)]
    build_file: PathFragment,
    pkg_dir: PathFragment,
    mapping: RepositoryMapping,
    targets: BTreeMap<String, Target>,
    /// Rule names in instantiation order (for `existing_rules()`).
    rule_order: Vec<String>,
    /// Location (`path:line:col`) at which each target was declared.
    target_locations: BTreeMap<String, String>,
    /// Name → location for symbolic macro instances.
    macro_names: BTreeMap<String, String>,
    output_prefixes: BTreeMap<String, String>,
    args: PackageArgs,
    package_called: bool,
    any_target_declared: bool,
    exported_files: BTreeMap<String, Vec<Label>>,
    exported_licenses: BTreeMap<String, Vec<String>>,
    group_includes: BTreeMap<String, Vec<Label>>,
    environment_groups: BTreeMap<String, (Vec<Label>, Vec<Label>)>,
    events: Vec<PackageEvent>,
    contains_errors: bool,
    lazy_target: Option<String>,
    /// Set when a target-scoped load dropped macro calls it did not need (a partial package).
    lazy_skipped_macros: bool,
    glob_io_error: Option<String>,
    /// Filesystem-operation cost of every `glob()` of this package (`GlobCache`).
    glob_cost: Arc<crate::glob::GlobCost>,
    pub(crate) glob_cache: Arc<crate::glob::GlobCache>,
    macro_queue: std::collections::VecDeque<MacroCall>,
    finalizer_queue: std::collections::VecDeque<MacroCall>,
    in_finalizer_phase: bool,
    finalizer_rule_snapshot: Option<Vec<(String, Value)>>,
    /// Active `(macro_id, instance_name, call_pkg, macro_type_display)` frames for recursion checks.
    active_macro_ids: Vec<(usize, String, PackageIdentifier, String)>,
    /// Stack of `(macro instance name, defining package, is_finalizer)` for the macro being expanded.
    macro_stack: Vec<(String, PackageIdentifier, bool)>,
    macro_visibility_chain: Vec<crate::MacroVisibilityContext>,
    /// Parallel to `macro_stack`: (BUILD/caller call site, macro symbol name, macro definition location, main_submacro_defined).
    macro_frames: Vec<(String, String, String, bool)>,
    /// Explicit label values passed to top-level symbolic macro instances (for assumed input files).
    top_level_macro_labels: Vec<(Label, String)>,
    macro_violations: BTreeMap<String, String>,
    macro_created_sources: std::collections::BTreeSet<String>,
    loads: Vec<zel_starlark::LoadStatement>,
}

impl PackageState {
    fn error(&mut self, loc: Option<String>, msg: impl Into<String>) {
        self.contains_errors = true;
        self.events.push(PackageEvent::error(loc, msg));
    }
}

fn fmt_loc(l: &Location) -> String {
    format!("{}:{}:{}", l.file, l.line, l.column)
}

/// Guard message for `android_common` under `--incompatible_stop_exporting_language_modules`
/// (`ContextAndFlagGuardedValue.onlyInAllowedReposOrWhenIncompatibleFlagIsFalse`).
pub const ANDROID_COMMON_GUARD_ERROR: &str = "android_common may only be used from one of the following repositories or prefixes: @@rules_android//. It may be temporarily re-enabled for general use by setting --incompatible_stop_exporting_language_modules=false";

/// `ContextGuardedValue.onlyInAllowedRepos` for the `rules_android` entry: Java
/// `repo.matches(".*\\brules_android\\b.*")` with an empty package prefix.
pub fn is_rules_android_repo(repo: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    repo.match_indices("rules_android").any(|(i, m)| {
        !repo[..i].chars().next_back().is_some_and(word)
            && !repo[i + m.len()..].chars().next().is_some_and(word)
    })
}

/// Analysis-time API names that exist as predeclared symbols in `.bzl` files. They are bound to
/// inert values so that `.bzl` files defining rule implementations resolve; they are not
/// functional at load time.
const ANALYSIS_ONLY_GLOBALS: &[&str] = &[
    "DefaultInfo",
    "OutputGroupInfo",
    "RunEnvironmentInfo",
    "InstrumentedFilesInfo",
    "CcToolchainConfigInfo",
    "IncompatiblePlatformProvider",
    "FilesToRunProvider",
    "analysis_test_transition",
    "cc_common",
    "java_common",
    "android_common",
    "platform_common",
    "config_common",
    "apple_common",
    "testing",
    "coverage_common",
    "config",
    "transition",
    "exec_group",
    "subrule",
    "aspect",
    "module_extension",
    "repository_rule",
    "tag_class",
    "visibility",
    "Actions",
    "native_common",
    "AnalysisTestResultInfo",
    "AnalysisFailureInfo",
    "configuration_field",
    "PackageSpecificationInfo",
];

fn provider(name: &str) -> Value {
    Value::Provider {
        name: name.to_string(),
    }
}

fn mk_builtin(type_name: &str, fields: Vec<(&str, Value)>) -> Value {
    Value::Struct(Arc::new(StructValue::new_builtin(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        type_name,
    )))
}

fn mk_struct(fields: Vec<(&str, Value)>) -> Value {
    Value::Struct(Arc::new(StructValue::new(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )))
}

/// Starlark API modules that are plain data in this implementation: `platform_common`,
/// `config_common`, `testing`, `config`, `transition`, `exec_group` (overriding the empty
/// placeholders from `ANALYSIS_ONLY_GLOBALS`).
/// `platform_common` (pure provider constructors). Also available to `.bzl` files loaded for module
/// extensions and repository rules (e.g. `attr.label(providers = [platform_common.ToolchainInfo])`).
pub fn install_platform_common(ctx: &mut EvalContext) {
    ctx.globals.insert(
        "platform_common".into(),
        mk_builtin(
            "platform_common",
            vec![
                ("ToolchainInfo", provider("ToolchainInfo")),
                ("PlatformInfo", provider("PlatformInfo")),
                ("ConstraintValueInfo", provider("ConstraintValueInfo")),
                ("ConstraintSettingInfo", provider("ConstraintSettingInfo")),
                ("TemplateVariableInfo", provider("TemplateVariableInfo")),
            ],
        ),
    );
}

/// `config_common` (`ConfigStarlarkCommon`). Also available to `.bzl` files evaluated for module
/// extensions and repository rules, e.g. rules_rust's `crates_vendor.bzl` calls
/// `config_common.toolchain_type(...)` while declaring a rule.
pub fn install_config_common(ctx: &mut EvalContext) {
    let host = |n: &str| Value::BuiltinFunction(format!("host:{n}"));
    ctx.globals.insert(
        "config_common".into(),
        mk_struct(vec![
            ("FeatureFlagInfo", provider("FeatureFlagInfo")),
            ("toolchain_type", host("config_common.toolchain_type")),
            (
                "config_feature_flag_transition",
                host("config_common.config_feature_flag_transition"),
            ),
        ]),
    );
}

fn install_analysis_modules(ctx: &mut EvalContext) {
    let host = |n: &str| Value::BuiltinFunction(format!("host:{n}"));
    install_platform_common(ctx);
    // `apple_common.apple_toolchain()` is called while loading rules_cc (`objc_common.bzl`).
    ctx.globals.entry("apple_common".into()).and_modify(|v| {
        if let Value::Struct(st) = v {
            if st.fields.is_empty() {
                *v = mk_struct(vec![
                    ("apple_toolchain", host("apple_common.apple_toolchain")),
                    ("platform", crate::builtins::apple_platform_enum()),
                ]);
            }
        }
    });
    install_config_common(ctx);
    ctx.globals.insert(
        "testing".into(),
        mk_struct(vec![
            ("ExecutionInfo", provider("ExecutionInfo")),
            ("TestEnvironment", provider("TestEnvironment")),
            ("analysis_test", host("testing.analysis_test")),
        ]),
    );
    ctx.globals.insert(
        "config".into(),
        mk_struct(vec![
            ("int", host("config.int")),
            ("bool", host("config.bool")),
            ("string", host("config.string")),
            ("string_list", host("config.string_list")),
            ("string_set", host("config.string_set")),
            ("exec", host("config.exec")),
            ("target", host("config.target")),
            ("none", host("config.none")),
        ]),
    );
    ctx.globals.insert("aspect".into(), host("aspect"));
    ctx.globals.insert("subrule".into(), host("subrule"));
    ctx.globals.insert(
        "analysis_test_transition".into(),
        host("analysis_test_transition"),
    );
    ctx.globals
        .insert("configuration_field".into(), host("configuration_field"));
    ctx.globals.insert(
        "coverage_common".into(),
        mk_struct(vec![(
            "instrumented_files_info",
            host("coverage_common.instrumented_files_info"),
        )]),
    );
    ctx.globals.insert("transition".into(), host("transition"));
    ctx.globals.insert("exec_group".into(), host("exec_group"));
    ctx.globals
        .insert("repository_rule".into(), host("repository_rule"));
    ctx.globals
        .insert("module_extension".into(), host("module_extension"));
    ctx.globals.insert("tag_class".into(), host("tag_class"));
}

fn mk_list(v: Vec<Value>) -> Value {
    let val = Value::List(Arc::new(Mutex::new(StarlarkList::new(v))));
    val.freeze();
    val
}

/// A list owned by the evaluating thread's mutability, so it stays mutable during that
/// evaluation and is frozen with it (`StarlarkList.copyOf(thread.mutability(), ..)`).
fn mk_mutable_list(v: Vec<Value>, mutability: &Arc<zel_starlark::Mutability>) -> Value {
    Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
        v,
        Arc::clone(mutability),
    ))))
}

fn mk_dict(items: Vec<(Value, Value)>) -> Value {
    let val = Value::Dict(Arc::new(Mutex::new(
        StarlarkDict::from_entries(items).unwrap_or_default(),
    )));
    val.freeze();
    val
}

fn int(n: i64) -> Value {
    Value::Int(BigInt::from_i64(n))
}

fn sl_values(v: &Value) -> Result<Vec<String>, String> {
    match v {
        Value::List(l) => l
            .lock()
            .unwrap()
            .elements
            .iter()
            .map(|e| match e {
                Value::String(s) => Ok(s.clone()),
                other => Err(format!(
                    "expected value of type 'string' but got {} ({})",
                    other.repr(),
                    other.type_name()
                )),
            })
            .collect(),
        Value::Tuple(t) => t
            .iter()
            .map(|e| match e {
                Value::String(s) => Ok(s.clone()),
                other => Err(format!(
                    "expected value of type 'string' but got {} ({})",
                    other.repr(),
                    other.type_name()
                )),
            })
            .collect(),
        other => Err(format!(
            "expected value of type 'sequence' but got {} ({})",
            other.repr(),
            other.type_name()
        )),
    }
}

fn arg<'a>(
    pos: &'a [Value],
    kw: &'a BTreeMap<String, Value>,
    idx: usize,
    name: &str,
) -> Option<&'a Value> {
    kw.get(name).or_else(|| pos.get(idx))
}

/// A call to a BUILD/`.bzl` host function with the wrong arguments; `Display` matches Bazel.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ArgsError {
    #[error("{func}() got unexpected keyword argument '{keyword}'")]
    UnexpectedKeyword { func: String, keyword: String },
    #[error("{func}() accepts no more than {max} positional arguments but got {got}")]
    TooManyPositional {
        func: String,
        max: usize,
        got: usize,
    },
    #[error("{func}() got multiple values for parameter '{param}'")]
    MultipleValues { func: String, param: String },
}

fn check_kwargs(
    func: &str,
    kw: &BTreeMap<String, Value>,
    allowed: &[&str],
) -> Result<(), ArgsError> {
    for k in kw.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(ArgsError::UnexpectedKeyword {
                func: func.to_string(),
                keyword: k.clone(),
            });
        }
    }
    Ok(())
}

fn check_positional_args(
    func: &str,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
    names: &[&str],
) -> Result<(), ArgsError> {
    if pos.len() > names.len() {
        return Err(ArgsError::TooManyPositional {
            func: func.to_string(),
            max: names.len(),
            got: pos.len(),
        });
    }
    for name in names.iter().take(pos.len()) {
        if kw.contains_key(*name) {
            return Err(ArgsError::MultipleValues {
                func: func.to_string(),
                param: (*name).to_string(),
            });
        }
    }
    Ok(())
}

impl PackageLoader {
    pub fn new(cfg: LoaderConfig) -> Arc<Self> {
        Self::with_caches(cfg, Arc::new(LoaderCaches::default()))
    }

    /// Like [`Self::new`], reusing the evaluation caches of an earlier loader with an equivalent
    /// configuration (see [`LoaderCaches`]).
    pub fn with_caches(mut cfg: LoaderConfig, caches: Arc<LoaderCaches>) -> Arc<Self> {
        let autoload_symbols = crate::autoload::AutoloadSymbols::parse(
            &cfg.incompatible_autoload_externally,
            &cfg.repositories_without_autoloads,
            cfg.incompatible_disable_autoloads_in_main_repo,
        );
        // Serve `@_builtins` (Bazel's embedded Starlark builtins) next to the configured repos.
        let mut builtins_materialize_error = None;
        let builtins_root = match cfg.semantics.experimental_builtins_bzl_path.as_str() {
            "" => None,
            "%bundled%" => match crate::builtins::materialize() {
                Ok(root) => Some(root),
                Err(e) => {
                    builtins_materialize_error = Some(e);
                    None
                }
            },
            path => Some(PathFragment::create(path)),
        };
        if let Some(root) = builtins_root {
            cfg.lookup.resolver = Arc::new(crate::builtins::BuiltinsResolver {
                inner: cfg.lookup.resolver.clone(),
                root,
            });
        }
        // An embedding runtime's override and a builtins failure are state of this loader alone;
        // neither is validated against the files, so such loaders do not share evaluation caches.
        let caches = if cfg.bzl_override.is_some() || builtins_materialize_error.is_some() {
            Arc::new(LoaderCaches::default())
        } else {
            caches
        };
        // Modules cached by an earlier loader are re-checked against their observed files on first
        // use in this loader's epoch.
        caches
            .bzl_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // A builtins failure of an earlier loader is retried by this one.
        if builtins_materialize_error.is_none() {
            let mut st = caches.builtin_toplevels.lock().unwrap();
            if matches!(&*st, BuiltinToplevels::Failed(_)) {
                *st = BuiltinToplevels::Unloaded;
            }
        }
        // `print()` output is reported by the first importer within a loader, as a fresh loader
        // would do for a module it evaluates itself.
        for module in caches.bzl_cache.lock().unwrap().values().flatten() {
            module
                .debug_emitted
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        Arc::new(Self {
            builtins_materialize_error,
            autoload_symbols,
            cfg,
            rule_classes: native_rule_classes(),
            caches,
        })
    }

    /// Validation error from `--incompatible_autoload_externally`, if any.
    pub fn autoload_error(&self) -> Option<&crate::autoload::AutoloadError> {
        self.autoload_symbols.as_ref().err()
    }

    pub fn config(&self) -> &LoaderConfig {
        &self.cfg
    }

    /// Drops cached `.bzl` modules (call when files changed).
    /// Loads the `.bzl` file `label` and returns its public global `name` (e.g. the aspect
    /// behind `--aspects=//pkg:defs.bzl%my_aspect`).
    pub fn load_bzl_export(self: &Arc<Self>, label: &Label, name: &str) -> Result<Value, String> {
        let m = self.load_bzl_with_prereqs(label).map_err(|e| {
            let mut lines: Vec<String> = e
                .events
                .iter()
                .map(super::lookup::PackageEvent::render)
                .collect();
            lines.push(e.message);
            lines.join("\n")
        })?;
        m.exports.get(name).cloned().ok_or_else(|| {
            format!(
                "file '{}' does not contain a symbol '{name}'",
                label.canonical_form()
            )
        })
    }

    /// Loads the `.bzl` file `label` and returns all its public globals (what `load()` sees).
    /// Errors carry the rendered events of the failing module followed by Bazel's message.
    pub fn load_bzl_exports(
        self: &Arc<Self>,
        label: &Label,
    ) -> Result<BTreeMap<String, Value>, String> {
        self.load_bzl_exports_and_modules(label)
            .map(|(exports, _)| exports)
    }

    /// Like [`Self::load_bzl_exports`], also returning the module itself and its transitive
    /// loads (canonical labels).
    fn load_bzl_exports_and_modules(
        self: &Arc<Self>,
        label: &Label,
    ) -> Result<(BTreeMap<String, Value>, Vec<String>), String> {
        let m = self.load_bzl_with_prereqs(label).map_err(|e| {
            let mut lines: Vec<String> = e
                .events
                .iter()
                .map(super::lookup::PackageEvent::render)
                .collect();
            lines.push(e.message);
            lines.join("\n")
        })?;
        let mut modules = vec![label.canonical_form()];
        modules.extend(m.transitive_loads.iter().cloned());
        Ok((m.exports.clone(), modules))
    }

    /// `load_bzl` from outside a package load: an evaluation that had to skip builtins/autoloads
    /// (to avoid a wait cycle) is not cached, so it is repeated until it has them.
    fn load_bzl_with_prereqs(self: &Arc<Self>, label: &Label) -> BzlResult {
        let mut attempts = 0;
        loop {
            let before = skipped_prereqs();
            let result = self.load_bzl(label, &[]);
            attempts += 1;
            if skipped_prereqs() == before
                || zel_util::cancel::global_cancel_requested()
                || attempts >= MAX_SKIP_RETRIES
            {
                return result;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    pub fn invalidate_bzl_cache(&self) {
        self.caches.bzl_cache.lock().unwrap().clear();
        self.caches.bzl_validated.lock().unwrap().clear();
        self.caches
            .bzl_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.caches.bzl_observations.lock().unwrap().clear();
        self.caches.closure_memo.lock().unwrap().clear();
        self.cfg.lookup.clear_lookup_memo();
    }

    /// Starts a new validation epoch: cached `.bzl` modules are re-checked against the file
    /// system on their next `load()`. Within an epoch a module is validated at most once
    /// (Bazel assumes files do not change during a command). Call between commands, or after
    /// mutating files under a long-lived loader.
    pub fn begin_validation_epoch(&self) {
        self.caches
            .bzl_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.cfg.lookup.clear_lookup_memo();
    }

    /// Files observed while loading a cached Starlark module and its transitive loads.
    pub fn bzl_observed_files(&self, label: &Label) -> Result<Vec<PathFragment>, String> {
        let cache = self.caches.bzl_cache.lock().unwrap();
        let module = cache
            .get(&label.canonical_form())
            .and_then(|result| result.as_ref().ok())
            .ok_or_else(|| format!("module {} is not loaded", label.canonical_form()))?;
        Ok(module
            .observed_files
            .iter()
            .map(|(path, _)| path.clone())
            .collect())
    }

    /// Canonical repository names of all `.bzl` modules loaded so far (excluding `@_builtins`).
    pub fn loaded_bzl_repos(&self) -> Vec<String> {
        let mut repos = std::collections::BTreeSet::new();
        for k in self.caches.bzl_cache.lock().unwrap().keys() {
            if let Ok(lbl) = Label::parse_canonical(k) {
                let r = lbl.package_identifier().repository().name().to_string();
                if r != "_builtins" {
                    repos.insert(r);
                }
            }
        }
        repos.into_iter().collect()
    }

    fn fs(&self) -> &dyn FileSystem {
        self.cfg.lookup.fs.as_ref()
    }

    // ------------------------------------------------------------------ package loading

    /// Looks up and evaluates the package `id` (through `LoaderConfig::package_cache` if set).
    pub fn load_package(
        self: &Arc<Self>,
        id: &PackageIdentifier,
    ) -> Result<Package, PackageLoadError> {
        // Checked outside the cache so an interruption is never cached as the package's result.
        if zel_util::cancel::global_cancel_requested() {
            return Err(PackageLoadError {
                message: zel_util::cancel::INTERRUPTED_MESSAGE.to_string(),
                events: Vec::new(),
                repo_fetch_error: None,
            });
        }
        if let Some(cache) = &self.cfg.package_cache {
            return cache.load(self, id);
        }
        self.load_package_uncached(id)
    }

    /// Loads `ids` as one batch through the package cache, so independent packages are evaluated
    /// in parallel (Bazel evaluates package keys in batches, `SkyframeExecutor.targetPatternPhase`
    /// and `PrepareDepsOfTargetsUnderDirectory`). Packages that use lazy macro expansion are
    /// skipped because they are loaded piecewise. Errors are left for the later `load_package`.
    pub fn prefetch_packages(self: &Arc<Self>, ids: &[PackageIdentifier]) {
        let Some(cache) = &self.cfg.package_cache else {
            return;
        };
        if ids.len() < 2 || zel_util::cancel::global_cancel_requested() {
            return;
        }
        let ids: Vec<PackageIdentifier> = ids
            .iter()
            .filter(|id| !self.lazy_macro_expansion_enabled(id))
            .cloned()
            .collect();
        if ids.len() >= 2 {
            cache.prefetch(self, &ids);
        }
    }

    /// Number of `.bzl` module evaluations so far (a module several threads ask for at once is
    /// evaluated once).
    pub fn bzl_evaluations(&self) -> u64 {
        self.caches
            .bzl_evaluations
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Test hook: makes the builtins look as if `owner` is initializing them while `owner` itself
    /// waits for a module this thread is evaluating, so waiting for them would close a cycle.
    #[cfg(test)]
    pub(crate) fn simulate_builtins_wait_cycle(&self, owner: std::thread::ThreadId) {
        let me = std::thread::current().id();
        *self.caches.builtin_toplevels.lock().unwrap() = BuiltinToplevels::Loading(Some(owner));
        let mut st = self.caches.bzl_flights.lock().unwrap();
        st.owners.insert(BUILTINS_FLIGHT_KEY.to_string(), owner);
        st.owners.insert("\0simulated".to_string(), me);
        st.waiting.insert(owner, "\0simulated".to_string());
    }

    /// Looks up and evaluates the package `id`, bypassing the package cache.
    pub fn load_package_uncached(
        self: &Arc<Self>,
        id: &PackageIdentifier,
    ) -> Result<Package, PackageLoadError> {
        self.load_package_uncached_for_target(id, None)
    }

    /// Loads the requested target and only the symbolic-macro pieces needed by its local
    /// dependency closure when its package is selected for lazy macro expansion.
    pub fn load_package_for_target(
        self: &Arc<Self>,
        id: &PackageIdentifier,
        target_name: &str,
    ) -> Result<Package, PackageLoadError> {
        if zel_util::cancel::global_cancel_requested() {
            return Err(PackageLoadError {
                message: zel_util::cancel::INTERRUPTED_MESSAGE.to_string(),
                events: Vec::new(),
                repo_fetch_error: None,
            });
        }
        if !self.lazy_macro_expansion_enabled(id) {
            return self.load_package(id);
        }
        if let Some(cache) = &self.cfg.package_cache {
            return cache.load_piece(self, id, target_name);
        }
        self.load_package_piece_uncached(id, target_name)
    }

    pub fn load_package_piece_uncached(
        self: &Arc<Self>,
        id: &PackageIdentifier,
        target_name: &str,
    ) -> Result<Package, PackageLoadError> {
        self.load_package_uncached_for_target(id, Some(target_name))
    }

    pub fn lazy_macro_expansion_enabled(&self, id: &PackageIdentifier) -> bool {
        let package_path = id.package_fragment().path_string();
        self.cfg
            .lazy_macro_expansion_packages
            .iter()
            .any(|package| package == "*" || package == package_path)
    }

    fn load_package_uncached_for_target(
        self: &Arc<Self>,
        id: &PackageIdentifier,
        target_name: Option<&str>,
    ) -> Result<Package, PackageLoadError> {
        // A load that had to go on without builtins/autoloads (to avoid a wait cycle with another
        // thread) is evaluated again, so the package that gets cached has them.
        let mut attempts = 0;
        loop {
            let before = skipped_prereqs();
            let result = self.load_package_uncached_once(id, target_name);
            attempts += 1;
            if skipped_prereqs() == before {
                return result;
            }
            // A package evaluated without builtins/autoloads must not be returned (and cached) as
            // the package's result: report the interruption, or the failure to get them, instead.
            if zel_util::cancel::global_cancel_requested() {
                return Err(PackageLoadError {
                    message: zel_util::cancel::INTERRUPTED_MESSAGE.to_string(),
                    events: Vec::new(),
                    repo_fetch_error: None,
                });
            }
            if attempts >= MAX_SKIP_RETRIES {
                return result;
            }
            // The skip was to avoid a wait cycle with another thread's initialization of the
            // builtins/autoloads; nothing of ours is in flight now, so that finishes shortly.
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn load_package_uncached_once(
        self: &Arc<Self>,
        id: &PackageIdentifier,
        target_name: Option<&str>,
    ) -> Result<Package, PackageLoadError> {
        let _ctx = zel_util::phase_timing::context(|| format!("pkg {id}"));
        let lookup = self.cfg.lookup.lookup(id);
        match lookup {
            PackageLookup::Found { build_file } => {
                let pkg_display = if id.repository().is_main() {
                    id.package_fragment().to_string()
                } else {
                    format!(
                        "{}//{}",
                        id.repository().canonical_form(),
                        id.package_fragment()
                    )
                };
                let bytes = match self.fs().read_file(&build_file) {
                    Ok(b) => b,
                    Err(e) => {
                        return Err(PackageLoadError {
                            message: format!(
                                "error loading package '{pkg_display}': Encountered error while reading BUILD file '{}': {e}",
                                build_file
                            ),
                            events: Vec::new(),
                            repo_fetch_error: None,
                        })
                    }
                };
                let utf8_warning = match check_starlark_utf8(
                    self.cfg.semantics.incompatible_enforce_starlark_utf8,
                    &build_file,
                    &bytes,
                ) {
                    Utf8Check::Ok => None,
                    Utf8Check::Warning(ev) => Some(ev),
                    Utf8Check::Error(ev, message) => {
                        return Err(PackageLoadError {
                            message: format!("error loading package '{pkg_display}': {message}"),
                            events: vec![ev],
                            repo_fetch_error: None,
                        })
                    }
                };
                let source = zel_starlark::source_from_bytes(&bytes);
                let (mut pkg, fatal) =
                    self.evaluate_source_impl(id, &build_file, &source, Some(&bytes), target_name);
                if let Some(ev) = utf8_warning {
                    pkg.events.insert(0, ev);
                }
                match fatal {
                    None => Ok(pkg),
                    Some(msg) => Err(PackageLoadError {
                        message: format!("error loading package '{pkg_display}': {msg}"),
                        events: pkg.events,
                        repo_fetch_error: None,
                    }),
                }
            }
            PackageLookup::RepoFetchError(err) => {
                let pkg_display = format!(
                    "{}//{}",
                    id.repository().canonical_form(),
                    id.package_fragment()
                );
                let short = crate::lookup::short_repo_fetch_error(&err.message);
                Err(PackageLoadError {
                    message: format!("no such package '{pkg_display}': {short}"),
                    events: Vec::new(),
                    repo_fetch_error: Some(err),
                })
            }
            other => {
                let pkg_display = if id.repository().is_main() {
                    id.package_fragment().to_string()
                } else if matches!(other, crate::lookup::PackageLookup::RepoNotFound(_))
                    && id.repository().is_visible()
                {
                    let dym = self
                        .cfg
                        .lookup
                        .resolver
                        .mapping(&RepositoryName::main())
                        .did_you_mean(id.repository().name());
                    format!(
                        "@@[unknown repo '{}' requested from @@{dym}]//{}",
                        id.repository().name(),
                        id.package_fragment()
                    )
                } else {
                    // The repository exists or already carries non-visible owner context.
                    format!(
                        "{}//{}",
                        id.repository().canonical_form(),
                        id.package_fragment()
                    )
                };
                Err(PackageLoadError {
                    message: format!(
                        "no such package '{pkg_display}': {}",
                        self.cfg.lookup.error_message(id, &other)
                    ),
                    events: Vec::new(),
                    repo_fetch_error: None,
                })
            }
        }
    }

    /// Evaluates `source` as the BUILD file of `id`.
    pub fn evaluate_source(
        self: &Arc<Self>,
        id: &PackageIdentifier,
        build_file: &PathFragment,
        source: &str,
    ) -> Package {
        let (mut pkg, fatal) = self.evaluate_source_impl(id, build_file, source, None, None);
        if let Some(msg) = fatal {
            pkg.contains_errors = true;
            pkg.events.push(PackageEvent::error(
                None,
                format!("error loading package '{}': {msg}", id.package_fragment()),
            ));
        }
        pkg
    }

    /// Evaluates the BUILD file; the second result is the message of a *fatal* load failure
    /// (a `.bzl` dependency that cannot be loaded, malformed `load()` labels): Bazel throws
    /// `error loading package '<pkg>': <message>` instead of reporting a package with errors.
    fn evaluate_source_impl(
        self: &Arc<Self>,
        id: &PackageIdentifier,
        build_file: &PathFragment,
        source: &str,
        raw_bytes: Option<&[u8]>,
        lazy_target: Option<&str>,
    ) -> (Package, Option<String>) {
        let load_started = std::time::Instant::now();
        let repo_root = self
            .cfg
            .lookup
            .resolver
            .repo_root(id.repository())
            .unwrap_or_else(PathFragment::empty);
        let pkg_dir = build_file
            .parent_directory()
            .unwrap_or_else(PathFragment::empty);
        let mapping = self.cfg.lookup.resolver.mapping(id.repository());
        let mut st = PackageState {
            id: id.clone(),
            build_file: build_file.clone(),
            pkg_dir: pkg_dir.clone(),
            mapping,
            targets: BTreeMap::new(),
            rule_order: Vec::new(),
            target_locations: Default::default(),
            macro_names: BTreeMap::new(),
            output_prefixes: BTreeMap::new(),
            args: PackageArgs::default(),
            package_called: false,
            any_target_declared: false,
            exported_files: Default::default(),
            exported_licenses: BTreeMap::new(),
            group_includes: Default::default(),
            environment_groups: Default::default(),
            events: Vec::new(),
            contains_errors: false,
            lazy_target: lazy_target.map(str::to_string),
            lazy_skipped_macros: false,
            glob_io_error: None,
            glob_cost: Default::default(),
            glob_cache: Default::default(),
            macro_queue: Default::default(),
            finalizer_queue: Default::default(),
            in_finalizer_phase: false,
            finalizer_rule_snapshot: None,
            active_macro_ids: Vec::new(),
            macro_stack: Vec::new(),
            macro_visibility_chain: Vec::new(),
            macro_frames: Vec::new(),
            top_level_macro_labels: Vec::new(),
            macro_violations: BTreeMap::new(),
            macro_created_sources: Default::default(),
            loads: Vec::new(),
        };
        // Pre-insert the BUILD file InputFile target before evaluation so a later target of the
        // same name conflicts (`Package.java`, `InputFile.java`).
        let bf_name = build_file.base_name();
        match Label::create(id.clone(), bf_name) {
            Ok(label) => {
                st.targets
                    .insert(bf_name.to_string(), Target::InputFile { label });
            }
            Err(e) => {
                let pkg = Package {
                    id: id.clone(),
                    build_file: build_file.clone(),
                    targets: Default::default(),
                    loads: Vec::new(),
                    default_visibility: Vec::new(),
                    args: st.args,
                    exported_files: Default::default(),
                    group_includes: Default::default(),
                    target_locations: Default::default(),
                    environment_groups: Default::default(),
                    macro_namespace_violating_targets: Default::default(),
                    macro_created_sources: Default::default(),
                    events: Vec::new(),
                    contains_errors: true,
                };
                return (pkg, Some(format!("illegal BUILD file name: {e}")));
            }
        }
        // `javatests/` packages default to `default_testonly = True` (`Package.java`).
        if id
            .package_fragment()
            .path_string()
            .starts_with("javatests/")
        {
            st.args.default_testonly = Some(true);
        }
        // repo() defaults from REPO.bazel apply to every package of the repository.
        let mut repo_file_warnings: Vec<PackageEvent> = Vec::new();
        match eval_repo_file_checked(
            self.fs(),
            &repo_root,
            id.repository(),
            &st.mapping,
            self.cfg.semantics.incompatible_enforce_starlark_utf8,
            &mut repo_file_warnings,
        ) {
            Ok(Some((_, repo_args))) => {
                st.args.merge_from(&repo_args);
            }
            Ok(None) => {}
            Err(msg) => {
                let pkg = Package {
                    id: id.clone(),
                    build_file: build_file.clone(),
                    targets: st.targets.into(),
                    loads: Vec::new(),
                    default_visibility: Vec::new(),
                    args: st.args,
                    exported_files: Default::default(),
                    group_includes: Default::default(),
                    target_locations: Default::default(),
                    environment_groups: Default::default(),
                    macro_namespace_violating_targets: Default::default(),
                    macro_created_sources: Default::default(),
                    events: vec![PackageEvent::error(None, msg.clone())],
                    contains_errors: true,
                };
                return (pkg, Some(msg));
            }
        }
        if st.args.default_visibility.is_none() {
            st.args.default_visibility = self.cfg.default_visibility.clone();
        }
        st.events.extend(repo_file_warnings);
        let state = Arc::new(Mutex::new(st));

        let mut ctx = EvalContext::new(pkg_dir, Some(Arc::clone(&self.cfg.lookup.fs)));
        ctx.semantics = self.cfg.semantics.clone();
        ctx.thread.semantics = ctx.semantics.clone();
        ctx.semantics.experimental_sibling_repository_layout = self.cfg.sibling_repository_layout;
        ctx.thread.semantics.experimental_sibling_repository_layout =
            self.cfg.sibling_repository_layout;
        ctx.semantics.incompatible_enable_deprecated_label_apis =
            self.cfg.incompatible_enable_deprecated_label_apis;
        ctx.thread
            .semantics
            .incompatible_enable_deprecated_label_apis =
            self.cfg.incompatible_enable_deprecated_label_apis;
        *ctx.module_env.label_ctx.lock().unwrap() = Some((
            id.clone(),
            self.cfg.lookup.resolver.mapping(id.repository()),
        ));
        ctx.file_name = build_file.path_string().to_string();
        ctx.strict_names = true;
        ctx.captured_prints = Some(Vec::new());
        self.install_build_globals(&mut ctx);
        self.inject_builtin_toplevels(&mut ctx, true);
        let injection = if self.cfg.semantics.experimental_builtins_bzl_path != "%bundled%"
            || self.builtins_materialize_error.is_some()
        {
            self.builtins_error().map_or(Ok(()), Err)
        } else {
            Ok(())
        };
        if let Err(msg) =
            injection.and_then(|()| self.apply_autoloads(&mut ctx, id.repository(), true))
        {
            let mut s = state.lock().unwrap();
            s.error(None, msg.clone());
            let pkg = Package {
                id: id.clone(),
                build_file: build_file.clone(),
                targets: std::mem::take(&mut s.targets).into(),
                loads: Vec::new(),
                default_visibility: Vec::new(),
                args: s.args.clone(),
                exported_files: Default::default(),
                group_includes: Default::default(),
                target_locations: Default::default(),
                environment_groups: Default::default(),
                macro_namespace_violating_targets: Default::default(),
                macro_created_sources: Default::default(),
                events: std::mem::take(&mut s.events),
                contains_errors: true,
            };
            return (pkg, Some(msg));
        }
        self.install_host(&mut ctx, Some(Arc::clone(&state)), None, id.clone());
        let sink: Arc<Mutex<Vec<PackageEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let load_fatal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let loaded_modules: Arc<Mutex<std::collections::BTreeSet<String>>> = Default::default();
        self.install_load_hook(
            &mut ctx,
            id.repository().clone(),
            id.clone(),
            None,
            Arc::clone(&sink),
            Arc::clone(&load_fatal),
            // The BUILD file heads the load stack so a `.bzl` cycle reports the file that led
            // into it (`BzlLoadCycleReporter`).
            vec![build_file_chain_entry(id)],
            Arc::new(Mutex::new(Vec::new())),
            None,
            Arc::clone(&loaded_modules),
        );
        // Autoloaded modules are transitive loads of every package that uses them
        // (`AutoloadSymbols.getLoadKeys` are loaded alongside the BUILD file's own `load()`s).
        if self
            .autoload_symbols
            .as_ref()
            .is_ok_and(|a| a.is_enabled() && !a.disabled_in_build_for_repo(id.repository()))
        {
            loaded_modules.lock().unwrap().extend(
                self.caches
                    .autoload_modules
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .cloned(),
            );
        }
        let build_label_display = Label::create(id.clone(), bf_name)
            .map(|l| l.canonical_form())
            .unwrap_or_else(|_| format!("{}:{bf_name}", id.canonical_form()));
        self.install_preload_hook(
            &mut ctx,
            id.repository().clone(),
            id.clone(),
            build_label_display,
            Arc::clone(&sink),
        );

        // Prelude (`//tools/build_rules:prelude_bazel` in the package's own repository).
        let mut prelude_errors: Vec<PackageEvent> = Vec::new();
        if self.cfg.use_prelude {
            let prelude = repo_root.get_relative_str("tools/build_rules/prelude_bazel");
            if self
                .fs()
                .stat(&prelude, true)
                .map(|s| s.is_file)
                .unwrap_or(false)
            {
                match self.load_prelude(id, &prelude) {
                    Ok((exports, loaded)) => {
                        loaded_modules.lock().unwrap().extend(loaded);
                        for (k, v) in exports {
                            ctx.globals.insert(k, v);
                        }
                    }
                    Err(e) => {
                        prelude_errors.extend(e.events);
                        prelude_errors.push(PackageEvent::error(None, e.message));
                    }
                }
            }
        }

        let result = if prelude_errors.is_empty() {
            Some(match raw_bytes {
                Some(b) => ctx.eval_bytes_checked(b, Some(("BUILD files", true))),
                None => ctx.eval_file_checked(source, Some(("BUILD files", true))),
            })
        } else {
            None
        };
        let fatal = ctx.fatal_error.take();

        // Drain captured prints and flush into events (in order of occurrence).
        let mut early_events: Vec<PackageEvent> = Vec::new();
        early_events.extend(prelude_errors);
        let nested: Vec<PackageEvent> = std::mem::take(&mut *sink.lock().unwrap());
        {
            let mut s = state.lock().unwrap();
            if nested.iter().any(|e| e.kind == EventKind::Error) {
                s.contains_errors = true;
            }
            s.events.extend(nested);
        }

        let mut run_macros = true;
        match result {
            Some(Ok(())) => {}
            Some(Err(errs)) => {
                run_macros = false;
                let mut s = state.lock().unwrap();
                for line in errs {
                    let (loc, msg) = split_location(&dedup_location(&line));
                    // Bazel reports Starlark evaluation failures (they carry their own
                    // traceback) without a location prefix.
                    let loc = if msg.starts_with("Traceback (most recent call last):") {
                        None
                    } else {
                        loc
                    };
                    s.error(loc, msg);
                }
            }
            None => {
                run_macros = false;
                state.lock().unwrap().contains_errors = true;
            }
        }
        // Prints emitted during evaluation.
        {
            let mut s = state.lock().unwrap();
            for e in early_events {
                s.contains_errors = true;
                s.events.push(e);
            }
            if let Some(prints) = ctx.captured_prints.take() {
                for (loc, msg) in prints {
                    s.events.push(PackageEvent {
                        kind: EventKind::Debug,
                        location: Some(fmt_loc(&loc)),
                        message: msg,
                    });
                }
            }
        }
        let run_finalizers = run_macros && !state.lock().unwrap().contains_errors;
        let macro_ok = if run_finalizers {
            ctx.captured_prints = Some(Vec::new());
            let lazy_target = lazy_target.filter(|_| {
                let state = state.lock().unwrap();
                state.finalizer_queue.is_empty()
                    && state.environment_groups.is_empty()
                    && !state.targets.values().any(
                        |target| matches!(target, Target::Rule(rule) if rule.rule_class == "test_suite"),
                    )
            });
            let mut ok = if let Some(target_name) = lazy_target {
                self.run_macro_queue_for_target(&mut ctx, &state, target_name)
            } else {
                self.run_macro_queue(&mut ctx, &state)
            };
            if ok {
                let has_finalizers = !state.lock().unwrap().finalizer_queue.is_empty();
                if has_finalizers {
                    self.prepare_finalizer_phase(&state);
                    ok = self.run_macro_queue(&mut ctx, &state);
                }
            }
            if let Some(prints) = ctx.captured_prints.take() {
                let mut s = state.lock().unwrap();
                for (loc, msg) in prints {
                    s.events.push(PackageEvent {
                        kind: EventKind::Debug,
                        location: Some(fmt_loc(&loc)),
                        message: msg,
                    });
                }
            }
            ok
        } else {
            run_macros && !state.lock().unwrap().contains_errors
        };
        // Materialize assumed input files even on partial packages (`Package.java`).
        self.finish_package(&state, run_macros && macro_ok);

        let mut s = state.lock().unwrap();
        let fatal = fatal.or_else(|| s.glob_io_error.take());
        let targets = std::mem::take(&mut s.targets);
        let default_vis = s
            .args
            .default_visibility
            .as_ref()
            .map(|v| v.iter().map(zel_cmdline::Label::canonical_form).collect())
            .unwrap_or_default();
        let package = Package {
            id: id.clone(),
            build_file: build_file.clone(),
            targets: targets.into(),
            loads: std::mem::take(&mut s.loads)
                .into_iter()
                .chain(ctx.loads.clone())
                .collect(),
            default_visibility: default_vis,
            args: s.args.clone(),
            exported_files: std::mem::take(&mut s.exported_files).into(),
            group_includes: std::mem::take(&mut s.group_includes).into(),
            target_locations: std::mem::take(&mut s.target_locations).into(),
            environment_groups: std::mem::take(&mut s.environment_groups).into(),
            macro_namespace_violating_targets: std::mem::take(&mut s.macro_violations).into(),
            macro_created_sources: std::mem::take(&mut s.macro_created_sources),
            events: std::mem::take(&mut s.events),
            contains_errors: s.contains_errors,
        };
        // A target-scoped load that left macro calls unexpanded is only part of the package.
        let partial_piece =
            lazy_target.is_some() && (s.lazy_skipped_macros || !s.macro_queue.is_empty());
        if fatal.is_none() && !partial_piece && crate::metrics::has_listener() {
            crate::metrics::notify(&crate::metrics::PackageLoadMetrics {
                name: if id.repository().is_main() {
                    format!("//{}", id.package_fragment())
                } else {
                    format!(
                        "{}//{}",
                        id.repository().canonical_form(),
                        id.package_fragment()
                    )
                },
                load_duration: load_started.elapsed(),
                num_targets: package.targets.len() as u64,
                computation_steps: ctx.thread.steps,
                num_transitive_loads: loaded_modules.lock().unwrap().len() as u64,
                // Open-source Bazel uses `PackageOverheadEstimator.NOOP_ESTIMATOR`.
                package_overhead: None,
                glob_filesystem_operation_cost: s.glob_cost.total(),
            });
        }
        (package, fatal)
    }

    // ------------------------------------------------------------------ globals & host

    /// Predeclared symbols of `BUILD` files: native rules, `glob`, `package`, `select`,
    /// `depset` (no `native`, `struct`, `Label`, `provider`, or `rule_placeholder`).
    fn install_build_globals(&self, ctx: &mut EvalContext) {
        for name in self.rule_classes.keys() {
            ctx.globals.insert(
                name.clone(),
                Value::BuiltinFunction(format!("host:rule.{name}")),
            );
        }
        for f in BUILD_FUNCTIONS {
            ctx.globals.insert(
                (*f).to_string(),
                Value::BuiltinFunction(format!("host:{f}")),
            );
        }
        for n in ["select", "depset"] {
            ctx.globals
                .entry(n.to_string())
                .or_insert_with(|| Value::BuiltinFunction(n.to_string()));
        }
        let host = |n: &str| Value::BuiltinFunction(format!("host:{n}"));
        ctx.globals.entry("testing".into()).or_insert_with(|| {
            mk_struct(vec![
                ("ExecutionInfo", provider("ExecutionInfo")),
                ("TestEnvironment", provider("TestEnvironment")),
                ("analysis_test", host("testing.analysis_test")),
            ])
        });
        ctx.globals
            .entry("coverage_common".into())
            .or_insert_with(|| {
                mk_struct(vec![(
                    "instrumented_files_info",
                    host("coverage_common.instrumented_files_info"),
                )])
            });
        for p in [
            "InstrumentedFilesInfo",
            "AnalysisFailureInfo",
            "AnalysisTestResultInfo",
        ] {
            ctx.globals
                .entry(p.to_string())
                .or_insert_with(|| provider(p));
        }
    }

    /// Symbols shared by `.bzl` files.
    fn install_common_globals(&self, ctx: &mut EvalContext) {
        for n in [
            "select",
            "depset",
            "struct",
            "Label",
            "provider",
            "rule_placeholder",
        ] {
            ctx.globals
                .entry(n.to_string())
                .or_insert_with(|| Value::BuiltinFunction(n.to_string()));
        }
        let mut native = BTreeMap::new();
        for name in self.rule_classes.keys() {
            native.insert(
                name.clone(),
                Value::BuiltinFunction(format!("host:rule.{name}")),
            );
        }
        for f in BUILD_FUNCTIONS {
            native.insert(
                (*f).to_string(),
                Value::BuiltinFunction(format!("host:{f}")),
            );
        }
        native.insert(
            "bazel_version".to_string(),
            Value::String(self.cfg.bazel_version.clone()),
        );
        ctx.globals.insert(
            "native".to_string(),
            Value::Struct(Arc::new(StructValue::new(native))),
        );
    }

    fn install_bzl_globals(&self, ctx: &mut EvalContext) {
        self.install_common_globals(ctx);
        for (n, h) in [
            ("rule", "host:rule"),
            ("macro", "host:macro"),
            ("provider", "host:provider"),
            // `Label()` in a .bzl resolves relative to the file's own repository.
            ("Label", "host:Label"),
        ] {
            ctx.globals
                .insert(n.to_string(), Value::BuiltinFunction(h.to_string()));
        }
        let mut attr = BTreeMap::new();
        for t in ATTR_FUNCTIONS {
            if *t == "license" && self.cfg.incompatible_no_attr_license {
                continue;
            }
            attr.insert(
                (*t).to_string(),
                Value::BuiltinFunction(format!("host:attr.{t}")),
            );
        }
        ctx.globals.insert(
            "attr".to_string(),
            Value::Struct(Arc::new(StructValue::new(attr))),
        );
        for n in ANALYSIS_ONLY_GLOBALS {
            ctx.globals.entry((*n).to_string()).or_insert_with(|| {
                if n.chars().next().map(char::is_uppercase).unwrap_or(false) {
                    Value::Provider {
                        name: (*n).to_string(),
                    }
                } else {
                    Value::Struct(Arc::new(StructValue::default()))
                }
            });
        }
        install_analysis_modules(ctx);
        if self.cfg.experimental_dormant_deps {
            ctx.globals.insert(
                "materializer_rule".into(),
                Value::BuiltinFunction("host:materializer_rule".into()),
            );
            ctx.globals.insert(
                "MaterializedDepsInfo".into(),
                provider("MaterializedDepsInfo"),
            );
        }
        // Natives that Bazel's builtins reference through `_builtins.toplevel`.
        let mut pcdnu = BTreeMap::new();
        pcdnu.insert(
            "incompatible_enable_proto_toolchain_resolution".to_string(),
            Value::BuiltinFunction(
                "host:proto_common_do_not_use.incompatible_enable_proto_toolchain_resolution"
                    .into(),
            ),
        );
        pcdnu.insert(
            "INCOMPATIBLE_ENABLE_PROTO_TOOLCHAIN_RESOLUTION".to_string(),
            Value::Bool(self.cfg.incompatible_enable_proto_toolchain_resolution),
        );
        pcdnu.insert(
            "external_proto_infos".to_string(),
            Value::BuiltinFunction("host:proto_common_do_not_use.external_proto_infos".into()),
        );
        pcdnu.insert(
            "ProtoLangToolchainInfo".to_string(),
            crate::provider::proto_lang_toolchain_info_provider(),
        );
        pcdnu.insert(
            "direct_dependencies_violation_msg".to_string(),
            Value::BuiltinFunction(
                "host:proto_common_do_not_use.direct_dependencies_violation_msg".into(),
            ),
        );
        ctx.globals.insert(
            "proto_common_do_not_use".to_string(),
            Value::Struct(Arc::new(StructValue::new(pcdnu))),
        );
        ctx.globals
            .entry("exec_transition".to_string())
            .or_insert_with(|| Value::BuiltinFunction("host:exec_transition".to_string()));
        ctx.globals.insert(
            "visibility".to_string(),
            Value::BuiltinFunction("host:visibility".to_string()),
        );
        ctx.globals.insert(
            "__do_not_use_fail_with_incompatible_use_cc_configure_from_rules_cc".to_string(),
            Value::BuiltinFunction(
                "host:__do_not_use_fail_with_incompatible_use_cc_configure_from_rules_cc"
                    .to_string(),
            ),
        );
        // Native `cc_common`: rules_cc's Starlark is layered on `cc_common.internal_DO_NOT_USE()`
        // and `_builtins.internal.cc_common.*` (overridden by `@_builtins` when mounted).
        let mut cc_common = BTreeMap::new();
        cc_common.insert(
            "internal_DO_NOT_USE".to_string(),
            Value::BuiltinFunction("host:cc_common.internal_DO_NOT_USE".to_string()),
        );
        for n in crate::builtins::CC_COMMON_NATIVES {
            cc_common.insert(
                (*n).to_string(),
                Value::BuiltinFunction(format!("host:builtins.cc_common.{n}")),
            );
        }
        cc_common.insert(
            "do_not_use_tools_cpp_compiler_present".to_string(),
            Value::None,
        );
        ctx.globals.insert(
            "cc_common".to_string(),
            Value::Struct(Arc::new(StructValue::new(cc_common))),
        );
        // `rule`, `aspect`, etc. are handled by name for bzlmod; ours override via host.
        ctx.globals.remove("rule_placeholder");
    }

    fn install_host(
        self: &Arc<Self>,
        ctx: &mut EvalContext,
        state: Option<Arc<Mutex<PackageState>>>,
        bzl_init: Option<Arc<Mutex<BzlInitSlot>>>,
        owner: PackageIdentifier,
    ) {
        let this = Arc::clone(self);
        ctx.host = Some(Arc::new(move |ctx, name, pos, kw| {
            this.dispatch_host(
                ctx,
                state.as_ref(),
                bzl_init.as_ref(),
                &owner,
                name,
                pos,
                kw,
            )
        }));
    }

    fn fmt_bzl_label(label: &Label) -> String {
        if label.repository().is_main() {
            format!("//{}:{}", label.package_name(), label.name())
        } else {
            label.canonical_form()
        }
    }

    fn fmt_pkg_display(pkg: &PackageIdentifier) -> String {
        if pkg.repository().is_main() {
            format!("//{}", pkg.package_fragment())
        } else {
            pkg.canonical_form()
        }
    }

    fn check_bzl_extension(&self, label: &Label) -> Result<(), String> {
        let ok = if self.cfg.experimental_enable_scl_dialect {
            label.name().ends_with(".bzl") || label.name().ends_with(".scl")
        } else {
            label.name().ends_with(".bzl")
        };
        if ok {
            Ok(())
        } else if self.cfg.experimental_enable_scl_dialect {
            Err("The label must reference a file with extension \".bzl\" or \".scl\"".to_string())
        } else {
            Err("The label must reference a file with extension \".bzl\"".to_string())
        }
    }

    fn check_bzl_load_visibility(
        &self,
        loaded_label: &Label,
        module: &BzlModule,
        loader_pkg: &PackageIdentifier,
        caller_bzl: Option<&Label>,
        loc: Option<String>,
        sink: &Arc<Mutex<Vec<PackageEvent>>>,
    ) -> Result<(), String> {
        if loaded_label.package_identifier() == loader_pkg
            || loader_pkg.repository().name() == crate::builtins::BUILTINS_REPO
            || loaded_label.package_identifier().repository().name()
                == crate::builtins::BUILTINS_REPO
        {
            return Ok(());
        }
        if module
            .visibility
            .allows(loaded_label.package_identifier(), loader_pkg)
        {
            return Ok(());
        }
        let violation = format!(
            "Starlark file {} is not visible for loading from package {}.",
            Self::fmt_bzl_label(loaded_label),
            Self::fmt_pkg_display(loader_pkg)
        );
        if self.cfg.check_bzl_visibility {
            sink.lock()
                .unwrap()
                .push(PackageEvent::error(loc, violation.clone()));
            if let Some(caller) = caller_bzl {
                Err(format!(
                    "module {} contains .bzl load visibility violations",
                    Self::fmt_bzl_label(caller)
                ))
            } else {
                Err(violation)
            }
        } else {
            sink.lock().unwrap().push(PackageEvent {
                kind: EventKind::Warning,
                location: loc,
                message: format!(
                    "{violation} Continuing because --nocheck_bzl_visibility is active"
                ),
            });
            Ok(())
        }
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn install_load_hook(
        self: &Arc<Self>,
        ctx: &mut EvalContext,
        repo: RepositoryName,
        owner_pkg: PackageIdentifier,
        caller_bzl: Option<(Label, String, Arc<Mutex<BTreeMap<String, (usize, usize)>>>)>,
        sink: Arc<Mutex<Vec<PackageEvent>>>,
        fatal_override: Arc<Mutex<Option<String>>>,
        chain: Vec<String>,
        child_digests: Arc<Mutex<Vec<([u8; 32], Vec<(PathFragment, [u8; 32])>)>>>,
        bzl_vis_failed: Option<Arc<Mutex<bool>>>,
        loaded_modules: Arc<Mutex<std::collections::BTreeSet<String>>>,
    ) {
        let this = Arc::clone(self);
        ctx.load_hook = Some(Arc::new(move |module_label: &str| {
            let mapping = this.cfg.lookup.resolver.mapping(&repo);
            let label = parse_load_label(module_label, &owner_pkg, &mapping)?;
            let call_loc = caller_bzl.as_ref().and_then(|(_, file, locs)| {
                locs.lock()
                    .unwrap()
                    .get(module_label)
                    .map(|(line, col)| format!("{file}:{line}:{col}"))
            });
            match this.load_bzl(&label, &chain) {
                Ok(m) => {
                    if bzl_vis_failed.is_some() {
                        if let Err(vis_err) = this.check_bzl_load_visibility(
                            &label,
                            &m,
                            &owner_pkg,
                            caller_bzl.as_ref().map(|(l, _, _)| l),
                            call_loc,
                            &sink,
                        ) {
                            *fatal_override.lock().unwrap() = Some(vis_err.clone());
                            return Err(vis_err);
                        }
                    }
                    sink.lock().unwrap().extend(m.warnings.iter().cloned());
                    if !m
                        .debug_emitted
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        sink.lock().unwrap().extend(m.debug_events.iter().cloned());
                    }
                    {
                        let mut loaded = loaded_modules.lock().unwrap();
                        loaded.insert(label.canonical_form());
                        loaded.extend(m.transitive_loads.iter().cloned());
                    }
                    child_digests
                        .lock()
                        .unwrap()
                        .push((m.digest, m.observed_files.clone()));
                    Ok(m.exports.clone())
                }
                Err(e) => {
                    // Events of the failed module are reported before the importer's own error.
                    sink.lock().unwrap().extend(e.events.clone());
                    let msg = match &call_loc {
                        Some(loc) => format!("at {loc}: {}", e.message),
                        None => e.message,
                    };
                    *fatal_override.lock().unwrap() = Some(msg.clone());
                    Err(msg)
                }
            }
        }));
    }

    /// Fetches the distinct external repositories of `labels` concurrently. Bazel requests every
    /// `load()` of a file in one batch (`BzlLoadFunction`), so independent repositories download
    /// and extract at the same time; here the loads are evaluated in order afterwards, which
    /// would otherwise fetch one repository at a time. Failures are left to the load itself.
    fn prefetch_load_repos(&self, labels: &[Label]) {
        let resolver = &self.cfg.lookup.resolver;
        let context = zel_util::phase_timing::context_snapshot();
        let mut repos: Vec<&RepositoryName> = Vec::new();
        for l in labels {
            let r = l.package_identifier().repository();
            if !r.is_main() && !repos.contains(&r) {
                repos.push(r);
            }
        }
        match repos.as_slice() {
            [] => {}
            [one] => resolver.prefetch_repo(one),
            // The loads fetch these one at a time instead, which reports a cycle rather than
            // hanging on a worker that waits for this thread's own fetch.
            _ if !resolver.can_prefetch_concurrently() => {}
            many => {
                const MAX_CONCURRENT_FETCHES: usize = 16;
                let next = std::sync::atomic::AtomicUsize::new(0);
                std::thread::scope(|scope| {
                    for _ in 0..many.len().min(MAX_CONCURRENT_FETCHES) {
                        scope.spawn(|| {
                            let _ctx = zel_util::phase_timing::adopt_context(&context);
                            loop {
                                let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                let Some(repo) = many.get(i) else { break };
                                resolver.prefetch_repo(repo);
                            }
                        });
                    }
                });
            }
        }
    }

    /// Validates `.bzl` / `.scl` `load()` statement labels and file extensions before execution.
    fn install_bzl_preload_hook(
        self: &Arc<Self>,
        ctx: &mut EvalContext,
        bzl_label: Label,
        repo: RepositoryName,
        owner_pkg: PackageIdentifier,
        load_locs: Arc<Mutex<BTreeMap<String, (usize, usize)>>>,
    ) {
        let this = Arc::clone(self);
        let file = ctx.file_name.clone();
        ctx.preload_hook = Some(Arc::new(move |loads: &[zel_starlark::PreloadItem]| {
            {
                let mut locs = load_locs.lock().unwrap();
                for (raw, (line, col)) in loads {
                    locs.entry(raw.clone()).or_insert((*line, *col));
                }
            }
            let mapping = this.cfg.lookup.resolver.mapping(&repo);
            let mut events = Vec::new();
            let mut canonical = Vec::new();
            let mut parsed_labels: Vec<Label> = Vec::new();
            for (raw, (line, col)) in loads {
                let parsed = parse_load_label(raw, &owner_pkg, &mapping)
                    .and_then(|l| this.check_bzl_extension(&l).map(|()| l));
                match parsed {
                    Ok(l) => {
                        canonical.push(l.canonical_form());
                        parsed_labels.push(l);
                    }
                    Err(e) => {
                        let e = e.strip_prefix("in load statement: ").unwrap_or(&e);
                        events.push(format!("{file}:{line}:{col}: in load statement: {e}"));
                    }
                }
            }
            if !events.is_empty() {
                return Err(zel_starlark::PreloadFailure {
                    events,
                    fatal: format!(
                        "module {} has invalid load statements",
                        Self::fmt_bzl_label(&bzl_label)
                    ),
                });
            }
            this.prefetch_load_repos(&parsed_labels);
            Ok(canonical)
        }));
    }

    /// Resolves all top-level loads of a BUILD file up front, like Bazel: malformed labels are
    /// reported at their location (`malformed load statements`), then each `.bzl` dependency is
    /// loaded in order and the first failure aborts loading the package.
    fn install_preload_hook(
        self: &Arc<Self>,
        ctx: &mut EvalContext,
        repo: RepositoryName,
        owner_pkg: PackageIdentifier,
        build_label_display: String,
        sink: Arc<Mutex<Vec<PackageEvent>>>,
    ) {
        let this = Arc::clone(self);
        let file = ctx.file_name.clone();
        ctx.preload_hook = Some(Arc::new(move |loads: &[zel_starlark::PreloadItem]| {
            let mapping = this.cfg.lookup.resolver.mapping(&repo);
            let mut events = Vec::new();
            let mut labels = Vec::new();
            for (raw, (line, col)) in loads {
                let parsed = parse_load_label(raw, &owner_pkg, &mapping)
                    .and_then(|l| this.check_bzl_extension(&l).map(|()| l));
                match parsed {
                    Ok(l) => labels.push((l, *line, *col)),
                    Err(e) => {
                        let e = e.strip_prefix("in load statement: ").unwrap_or(&e);
                        events.push(format!("{file}:{line}:{col}: in load statement: {e}"));
                    }
                }
            }
            if !events.is_empty() {
                return Err(zel_starlark::PreloadFailure {
                    events,
                    fatal: "malformed load statements".to_string(),
                });
            }
            this.prefetch_load_repos(&labels.iter().map(|(l, _, _)| l.clone()).collect::<Vec<_>>());
            let build_chain = [build_file_chain_entry(&owner_pkg)];
            let mut canonical = Vec::new();
            let mut has_visibility_violation = false;
            for (label, line, col) in labels {
                match this.load_bzl(&label, &build_chain) {
                    Ok(m) => {
                        if this
                            .check_bzl_load_visibility(
                                &label,
                                &m,
                                &owner_pkg,
                                None,
                                Some(format!("{file}:{line}:{col}")),
                                &sink,
                            )
                            .is_err()
                        {
                            has_visibility_violation = true;
                        }
                    }
                    Err(e) => {
                        sink.lock().unwrap().extend(e.events.clone());
                        let fatal = if e.message.contains(".bzl load visibility violations") {
                            format!("at {file}:{line}:{col}: {}", e.message)
                        } else {
                            e.message
                        };
                        return Err(zel_starlark::PreloadFailure {
                            events: Vec::new(),
                            fatal,
                        });
                    }
                }
                canonical.push(label.canonical_form());
            }
            if has_visibility_violation {
                return Err(zel_starlark::PreloadFailure {
                    events: Vec::new(),
                    fatal: format!(
                        "file {build_label_display} contains .bzl load visibility violations"
                    ),
                });
            }
            Ok(canonical)
        }));
    }

    // ------------------------------------------------------------------ .bzl loading

    fn load_prelude(
        self: &Arc<Self>,
        owner: &PackageIdentifier,
        path: &PathFragment,
    ) -> Result<(BTreeMap<String, Value>, Vec<String>), BzlError> {
        let pkg = PackageIdentifier::create(
            owner.repository().clone(),
            PathFragment::create("tools/build_rules"),
        )
        .map_err(|e| BzlError {
            events: Vec::new(),
            message: e.to_string(),
            observed_files: Vec::new(),
        })?;
        let label = Label::create(pkg, "prelude_bazel").map_err(|e| BzlError {
            events: Vec::new(),
            message: e.to_string(),
            observed_files: Vec::new(),
        })?;
        // The prelude is requested by the package's own `PackageFunction`, so a load cycle
        // through it starts at that package's BUILD file (`BzlLoadCycleReporter`).
        let build_chain = [build_file_chain_entry(owner)];
        self.eval_bzl_module(&label, path, &build_chain, true)
            .map(|(m, all_globals)| {
                // The prelude and everything it loads count as loaded by the package.
                let mut loaded = vec![label.canonical_form()];
                loaded.extend(m.transitive_loads.iter().cloned());
                (all_globals, loaded)
            })
    }

    /// SHA-256 of `p`'s current contents, or `None` if unreadable. Re-hashing every transitive
    /// `.bzl` file on each `load()` cache hit dominated CPU, so digests are memoized while the
    /// file's stat identity is unchanged (and it is not too recently modified to trust).
    fn observed_file_digest(&self, p: &PathFragment) -> Option<[u8; 32]> {
        let st = self.fs().stat(p, true).ok().filter(|st| st.is_file);
        if let Some(st) = &st {
            if let Some(m) = self.caches.observed_digest_memo.lock().unwrap().get(p) {
                if m.size == st.size
                    && m.mtime_ms == st.last_modified_time_ms
                    && m.ctime_ms == st.last_change_time_ms
                    && m.node_id == st.node_id
                {
                    return Some(m.digest);
                }
            }
        }
        let digest = zel_util::sha256::digest(&self.fs().read_file(p).ok()?);
        if let Some(st) = st {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            let newest = st.last_modified_time_ms.max(st.last_change_time_ms);
            let mut memo = self.caches.observed_digest_memo.lock().unwrap();
            // A zero timestamp means the filesystem keeps no real times (e.g. in-memory).
            if st.last_modified_time_ms > 0
                && newest.saturating_add(OBSERVED_DIGEST_RACY_WINDOW_MS) <= now_ms
            {
                memo.insert(
                    p.clone(),
                    ObservedDigest {
                        size: st.size,
                        mtime_ms: st.last_modified_time_ms,
                        ctime_ms: st.last_change_time_ms,
                        node_id: st.node_id,
                        digest,
                    },
                );
            } else {
                memo.remove(p);
            }
        }
        Some(digest)
    }

    fn bzl_entry_fresh(&self, entry: &BzlResult) -> bool {
        match entry {
            Ok(m) => m
                .observed_files
                .iter()
                .all(|(p, h)| self.observed_file_digest(p).is_some_and(|d| d == *h)),
            Err(e) => {
                !e.observed_files.is_empty()
                    && e.observed_files
                        .iter()
                        .all(|(p, h)| self.observed_file_digest(p) == *h)
            }
        }
    }

    fn load_bzl(self: &Arc<Self>, label: &Label, chain: &[String]) -> BzlResult {
        let key = label.canonical_form();
        if let Some(start) = chain.iter().position(|k| *k == key) {
            return Err(BzlError {
                events: Vec::new(),
                message: format_bzl_load_cycle(&chain[..start], &chain[start..]),
                observed_files: Vec::new(),
            });
        }
        let epoch = self
            .caches
            .bzl_epoch
            .load(std::sync::atomic::Ordering::SeqCst);
        let cached = self.caches.bzl_cache.lock().unwrap().get(&key).cloned();
        let had_cached_entry = cached.is_some();
        // The finished copy this load found unusable, if any: the only one it may replace.
        let seen_module: Option<Arc<BzlModule>> =
            cached.as_ref().and_then(|r| r.as_ref().ok().cloned());
        if let Some(r) = cached {
            let validated = self.caches.bzl_validated.lock().unwrap().get(&key) == Some(&epoch);
            if validated {
                // Skip the content check but still record each observed file as a dependency of
                // whatever is being loaded now. Without a recording file system the stats would
                // be discarded; with one, the first touch in an epoch captures what it recorded
                // (symlink chains included) and later loads replay that.
                if self.fs().records_dependencies() {
                    let memo = self
                        .caches
                        .bzl_observations
                        .lock()
                        .unwrap()
                        .get(&key)
                        .filter(|(e, _)| *e == epoch)
                        .map(|(_, o)| Arc::clone(o));
                    if let Some(obs) = memo {
                        self.fs().replay_observations(&obs);
                    } else {
                        let paths: Vec<&PathFragment> = match &r {
                            Ok(m) => m.observed_files.iter().map(|(p, _)| p).collect(),
                            Err(e) => e.observed_files.iter().map(|(p, _)| p).collect(),
                        };
                        let generation = self
                            .caches
                            .bzl_generation
                            .load(std::sync::atomic::Ordering::SeqCst);
                        self.fs().begin_observation_capture();
                        for p in paths {
                            let _ = self.fs().stat(p, true);
                        }
                        if let Some(obs) = self.fs().end_observation_capture() {
                            let mut memo = self.caches.bzl_observations.lock().unwrap();
                            // Checked under the lock the invalidators take after bumping.
                            if self
                                .caches
                                .bzl_generation
                                .load(std::sync::atomic::Ordering::SeqCst)
                                == generation
                            {
                                memo.insert(key.clone(), (epoch, Arc::new(obs)));
                            }
                        }
                    }
                }
                // Likewise touch the `BUILD` files that locate the module's package, so every
                // package that loads it depends on them.
                if self.bzl_locations_valid(label, &r) {
                    return r;
                }
            }
            // Cached errors do not record the loads they got to, so they are only trusted within
            // the epoch that produced them.
            if r.is_ok() && self.bzl_entry_fresh(&r) && self.bzl_locations_valid(label, &r) {
                self.caches.bzl_validated.lock().unwrap().insert(key, epoch);
                return r;
            }
            // Cached errors without observed files are re-evaluated every time; they are not
            // evidence of changed sources.
            if r.is_ok() {
                self.caches
                    .stale_reloads
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        // Only one thread evaluates a module at a time; the others wait and then find it cached.
        let Ok(flight) = self.caches.begin_bzl_flight(&key) else {
            return self.load_bzl(label, chain);
        };
        // Another thread may have finished this module between our cache check and becoming the
        // evaluator: look again before evaluating.
        if !had_cached_entry
            && self.caches.bzl_validated.lock().unwrap().get(&key) == Some(&epoch)
            && self.caches.bzl_cache.lock().unwrap().contains_key(&key)
        {
            drop(flight);
            return self.load_bzl(label, chain);
        }
        let skipped_before = skipped_prereqs();
        self.caches
            .bzl_evaluations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let result = self.load_bzl_uncached(label, chain);
        // An evaluation that went on without builtins/autoloads to avoid a wait cycle is not
        // stored: it may differ from one made with them.
        if skipped_prereqs() != skipped_before {
            // Drop an older entry only if it is not one another thread has completed this epoch;
            // the check and the removal happen under the same locks.
            let mut validated = self.caches.bzl_validated.lock().unwrap();
            if validated.get(&key) != Some(&epoch) {
                self.caches.bzl_cache.lock().unwrap().remove(&key);
                validated.remove(&key);
                self.caches
                    .bzl_generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            drop(validated);
            return result;
        }
        // A load-cycle report names the BUILD file and the load path that led into the cycle, so
        // it is specific to this request and must not be replayed for another package.
        if result
            .as_ref()
            .err()
            .is_some_and(|e| e.message.contains(BZL_LOAD_CYCLE_HEADER))
        {
            // Drop any earlier entry so a stale success is not left cached after a failed reload.
            self.caches.bzl_cache.lock().unwrap().remove(&key);
            self.caches.bzl_validated.lock().unwrap().remove(&key);
            self.caches
                .bzl_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.caches.bzl_observations.lock().unwrap().remove(&key);
            return result;
        }
        // The copy of a module that finishes first is the one every thread sees: if another
        // evaluation (a fallback that ran without a flight, or the owner it raced) already stored
        // a finished copy this epoch, this one is dropped. Check and store happen under the same
        // locks (validated, then cache).
        {
            let mut validated = self.caches.bzl_validated.lock().unwrap();
            let mut cache = self.caches.bzl_cache.lock().unwrap();
            // A finished copy stored this epoch wins unless it is the very one this load found
            // unusable (identity, not epoch: a replacement made by another thread must be kept).
            if validated.get(&key) == Some(&epoch) {
                if let Some(first) = cache
                    .get(&key)
                    .filter(|r| match (r, &seen_module) {
                        (Ok(a), Some(b)) => !Arc::ptr_eq(a, b),
                        (Ok(_), None) => true,
                        _ => false,
                    })
                    .cloned()
                {
                    return first;
                }
            }
            cache.insert(key.clone(), result.clone());
            validated.insert(key.clone(), epoch);
        }
        self.caches
            .bzl_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.caches.bzl_observations.lock().unwrap().remove(&key);
        // Closure results of other modules may name the module that was just replaced.
        self.caches.closure_memo.lock().unwrap().clear();
        result
    }

    /// A cached module is only reusable while its package (and those of its transitive loads)
    /// still exist and no `BUILD` file now splits the `.bzl` file off into a subpackage; the
    /// module's own file digests do not cover that.
    fn bzl_locations_valid(&self, label: &Label, entry: &BzlResult) -> bool {
        let Ok(m) = entry else {
            // A cached error stands or falls with the location of its own file.
            return self.check_bzl_location(label);
        };
        let epoch = self
            .caches
            .bzl_epoch
            .load(std::sync::atomic::Ordering::SeqCst);
        let closure_key = label.canonical_form();
        let memo = self
            .caches
            .closure_memo
            .lock()
            .unwrap()
            .get(&closure_key)
            .cloned();
        if let Some((e, ok, labels)) = memo {
            if e == epoch {
                // Replay the lookups so a recording file system turns the `BUILD` files (and
                // absent ones) that locate the module's package into dependencies of whatever is
                // being loaded now.
                if self.fs().records_dependencies() {
                    for l in &labels {
                        self.check_bzl_location(l);
                    }
                }
                return ok;
            }
        }
        let mut ok = true;
        // One representative label per distinct package that needs a boundary check; labels in
        // the same package and directory resolve identically.
        let mut seen = std::collections::HashSet::new();
        let mut labels: Vec<Label> = Vec::new();
        let all = std::iter::once(label.clone()).chain(
            m.transitive_loads
                .iter()
                .filter_map(|k| Label::parse_canonical(k).ok()),
        );
        for l in all {
            let dir = l.name().rsplit_once('/').map(|(d, _)| d.to_string());
            let key = (l.package_identifier().clone(), dir);
            if !seen.insert(key) {
                continue;
            }
            ok &= self.check_bzl_location(&l);
            labels.push(l);
        }
        self.caches
            .closure_memo
            .lock()
            .unwrap()
            .insert(closure_key, (epoch, ok, labels));
        ok
    }

    /// Whether the package of `.bzl` label `l` exists and no subpackage splits the file off.
    fn check_bzl_location(&self, l: &Label) -> bool {
        // (Loaders with an override never share caches, see `with_caches`.)
        if self.cfg.bzl_override.is_some()
            || l.package_identifier().repository().name() == "_builtins"
        {
            return true;
        }
        matches!(
            self.cfg.lookup.lookup_memoized(l.package_identifier()),
            PackageLookup::Found { .. }
        ) && self.cfg.lookup.label_crossing_subpackage_error(l).is_none()
    }

    fn load_bzl_uncached(self: &Arc<Self>, label: &Label, chain: &[String]) -> BzlResult {
        let _ctx = zel_util::phase_timing::context(|| format!("bzl {}", label.canonical_form()));
        if let Some(h) = &self.cfg.bzl_override {
            if let Some(r) = h(label) {
                return r
                    .map(|exports| {
                        Arc::new(BzlModule {
                            exports,
                            visibility: BzlVisibility::Public,
                            digest: [0u8; 32],
                            observed_files: Vec::new(),
                            warnings: Vec::new(),
                            debug_events: Vec::new(),
                            debug_emitted: Default::default(),
                            transitive_loads: Default::default(),
                            _module_env: None,
                        })
                    })
                    .map_err(|message| BzlError {
                        events: Vec::new(),
                        message,
                        observed_files: Vec::new(),
                    });
            }
        }
        let pkg = label.package_identifier();
        let fail = |message: String| BzlError {
            events: Vec::new(),
            message,
            observed_files: Vec::new(),
        };
        let lookup = self.cfg.lookup.lookup_memoized(pkg);
        let root = match &lookup {
            PackageLookup::Found { build_file } => build_file
                .parent_directory()
                .unwrap_or_else(PathFragment::empty),
            PackageLookup::NoBuildFile => {
                // `BzlLoadFunction.labelCrossesPackageBoundary`: an enclosing package exists.
                if let Some(msg) = self.cfg.lookup.label_in_nonexistent_package_error(label) {
                    return Err(fail(msg));
                }
                // `BzlLoadFunction.noBuildFile` without a reason.
                return Err(fail(format!(
                    "Every .bzl file must have a corresponding package, but '{}' does not have one. Please create a BUILD file in the same or any parent directory. Note that this BUILD file does not need to do anything except exist.",
                    label.canonical_form()
                )));
            }
            other => {
                return Err(fail(format!(
                    "Unable to find package for {}: {}.",
                    label.canonical_form(),
                    self.cfg.lookup.error_message(pkg, other)
                )))
            }
        };
        if let Some(msg) = self.cfg.lookup.label_crossing_subpackage_error(label) {
            return Err(fail(msg));
        }
        let path = root.get_relative_str(label.name());
        match self.fs().stat(&path, true) {
            Ok(st) if st.is_file => {}
            _ => {
                return Err(fail(format!(
                    "cannot load '{}': no such file",
                    label.canonical_form()
                )))
            }
        }
        self.eval_bzl_file(label, &path, chain)
    }

    fn eval_builtin_toplevels_uncached(
        self: &Arc<Self>,
    ) -> Result<BTreeMap<String, Value>, String> {
        let label =
            Label::parse_canonical("@@_builtins//:exports.bzl").map_err(|e| e.to_string())?;
        let exports = self.load_bzl_exports(&label)?;
        let Some(Value::Dict(d)) = exports.get("exported_toplevels") else {
            return Err("exports.bzl does not define exported_toplevels".into());
        };
        let mut out = BTreeMap::new();
        for (k, v) in &d.lock().unwrap().entries {
            if let Value::String(name) = k {
                out.insert(name.clone(), v.clone());
            }
        }
        // Version skew (see scripts/version_skew_allowlist.txt, `builtins_cc_common`): rules_apple 3.x,
        // part of the module graph of every Bazel 9.3.x workspace, reads `cc_common.CcToolchainInfo`,
        // which the 9.3.2 binary still has and HEAD's builtins `cc_common` no longer defines.
        if let Some(Value::Struct(cc)) = out.get("cc_common").cloned() {
            if !cc.fields.contains_key("CcToolchainInfo") {
                let mut fields = cc.fields.clone();
                fields.insert(
                    "CcToolchainInfo".to_string(),
                    Value::Provider {
                        name: "CcToolchainInfo".into(),
                    },
                );
                out.insert(
                    "cc_common".to_string(),
                    Value::Struct(Arc::new(StructValue::from_compact(fields))),
                );
            }
        }
        // `exported_rules` become members of `native` (and BUILD-file symbols).
        if let Some(r @ Value::Dict(_)) = exports.get("exported_rules") {
            out.insert(EXPORTED_RULES_KEY.to_string(), r.clone());
        }
        Ok(out)
    }

    fn cached_embedded_builtins() -> &'static Result<CachedBuiltins, String> {
        static CACHE: std::sync::OnceLock<Result<CachedBuiltins, String>> =
            std::sync::OnceLock::new();
        CACHE.get_or_init(|| {
            let root = crate::builtins::materialize()?;
            let mut cfg = LoaderConfig::new(
                Arc::new(zel_vfs::LocalFileSystem::default()),
                Arc::new(crate::lookup::SimpleRepoResolver::new(root.clone())),
            );
            cfg.lookup.resolver = Arc::new(crate::builtins::BuiltinsResolver {
                inner: cfg.lookup.resolver.clone(),
                root,
            });
            let caches = Arc::new(LoaderCaches::default());
            *caches.builtin_toplevels.lock().unwrap() = BuiltinToplevels::Loading(None);
            let template = Arc::new(Self {
                builtins_materialize_error: None,
                autoload_symbols: Ok(crate::autoload::AutoloadSymbols::empty()),
                cfg,
                rule_classes: native_rule_classes(),
                caches,
            });
            let toplevels = template.eval_builtin_toplevels_uncached()?;
            let reg = template.caches.registry.lock().unwrap();
            let bzl_cache = template.caches.bzl_cache.lock().unwrap().clone();
            Ok(CachedBuiltins {
                toplevels,
                bzl_cache,
                rules: reg.rules.clone(),
                macros: reg.macros.clone(),
            })
        })
    }

    /// Overrides predeclared symbols with `exported_toplevels` of Bazel's builtins (`cc_common`,
    /// `java_common`, `apple_common`, ...). If the builtins fail to initialise the placeholders
    /// stay in place; the error is available from [`PackageLoader::builtins_error`].
    fn inject_builtin_toplevels(self: &Arc<Self>, ctx: &mut EvalContext, is_build: bool) {
        if self.cfg.semantics.experimental_builtins_bzl_path.is_empty() {
            return;
        }
        if let Some(e) = &self.builtins_materialize_error {
            *self.caches.builtin_toplevels.lock().unwrap() = BuiltinToplevels::Failed(e.clone());
            return;
        }
        let ready = match claim_builtins_load(&self.caches) {
            BuiltinsClaim::Skip => return,
            BuiltinsClaim::Ready(m) => Some(m),
            BuiltinsClaim::Load => None,
        };
        // Copying the builtins into the context needs no lock, so parallel loads do not queue on it.
        if let Some(m) = ready {
            self.apply_builtin_map(ctx, &m, is_build);
            return;
        }
        // If evaluating the builtins unwinds, put the state back so waiting threads (and later
        // loads) are woken and can try again instead of blocking on `Loading` forever.
        let mut load_guard = BuiltinsLoadGuard {
            caches: &self.caches,
            armed: true,
        };
        let can_use_cached = self.cfg.semantics.experimental_builtins_bzl_path == "%bundled%"
            && self.cfg.incompatible_enable_deprecated_label_apis
            && self.cfg.bzl_override.is_none()
            && self
                .cfg
                .lookup
                .resolver
                .repo_root(&RepositoryName::create_unvalidated(
                    crate::builtins::BUILTINS_REPO,
                ))
                .is_some_and(|root| {
                    self.fs()
                        .stat(&root.get_relative_str("exports.bzl"), true)
                        .map(|s| s.is_file)
                        .unwrap_or(false)
                });
        let result = if can_use_cached {
            let reg_empty = {
                let reg = self.caches.registry.lock().unwrap();
                reg.rules.is_empty() && reg.macros.is_empty()
            };
            if reg_empty {
                match Self::cached_embedded_builtins() {
                    Ok(cached) => {
                        {
                            let mut reg = self.caches.registry.lock().unwrap();
                            if reg.rules.is_empty() && reg.macros.is_empty() {
                                reg.rules = cached.rules.clone();
                                reg.macros = cached.macros.clone();
                            }
                        }
                        {
                            let mut bc = self.caches.bzl_cache.lock().unwrap();
                            for (k, v) in &cached.bzl_cache {
                                bc.entry(k.clone()).or_insert_with(|| v.clone());
                            }
                        }
                        Ok(cached.toplevels.clone())
                    }
                    Err(e) => Err(e.clone()),
                }
            } else {
                self.eval_builtin_toplevels_uncached()
            }
        } else {
            self.eval_builtin_toplevels_uncached()
        };
        load_guard.armed = false;
        let mut st = self.caches.builtin_toplevels.lock().unwrap();
        match result {
            Ok(m) => {
                self.apply_builtin_map(ctx, &m, is_build);
                *st = BuiltinToplevels::Ready(Arc::new(m));
            }
            Err(e) => *st = BuiltinToplevels::Failed(e),
        }
        drop(st);
        self.caches.named_flight_end(BUILTINS_FLIGHT_KEY);
        self.caches.builtin_toplevels_cv.notify_all();
    }

    fn builtin_symbol<'a>(&self, name: &'a str) -> Option<&'a str> {
        let (default, symbol) = match name.as_bytes().first() {
            Some(b'+') => (true, &name[1..]),
            Some(b'-') => (false, &name[1..]),
            _ => return Some(name),
        };
        let enabled = self
            .cfg
            .semantics
            .experimental_builtins_injection_override
            .iter()
            .rev()
            .find_map(|value| {
                if value.strip_prefix('+') == Some(symbol) {
                    Some(true)
                } else if value.strip_prefix('-') == Some(symbol) {
                    Some(false)
                } else {
                    None
                }
            })
            .unwrap_or(default);
        enabled.then_some(symbol)
    }

    fn apply_builtin_map(
        &self,
        ctx: &mut EvalContext,
        m: &BTreeMap<String, Value>,
        is_build: bool,
    ) {
        for (k, v) in m {
            if k == EXPORTED_RULES_KEY {
                self.apply_exported_rules(ctx, v, is_build);
            } else if !is_build {
                let Some(name) = self.builtin_symbol(k) else {
                    continue;
                };
                ctx.globals.insert(name.to_string(), v.clone());
            }
        }
    }

    /// Adds Starlarkified native rules (`exported_rules`: `cc_toolchain_suite`, the "removed rule"
    /// failure stubs, ...) to `native` (in `.bzl`) and as predeclared symbols (in `BUILD`).
    fn apply_exported_rules(&self, ctx: &mut EvalContext, rules: &Value, is_build: bool) {
        let Value::Dict(d) = rules else { return };
        let mut fields = if is_build {
            BTreeMap::new()
        } else {
            match ctx.globals.get("native") {
                Some(Value::Struct(s)) => s
                    .fields
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
                _ => BTreeMap::new(),
            }
        };
        for (k, v) in &d.lock().unwrap().entries {
            if let Value::String(name) = k {
                let Some(n) = self.builtin_symbol(name) else {
                    continue;
                };
                if is_build {
                    if matches!(v, Value::None) {
                        ctx.globals.remove(n);
                    } else {
                        ctx.globals.insert(n.to_string(), v.clone());
                    }
                } else if matches!(v, Value::None) {
                    fields.remove(n);
                } else {
                    fields.insert(n.to_string(), v.clone());
                }
            }
        }
        if !is_build {
            ctx.globals.insert(
                "native".to_string(),
                Value::Struct(Arc::new(StructValue::new(fields))),
            );
        }
    }

    /// Why Bazel's Starlark builtins could not be initialised, if they could not.
    pub fn builtins_error(self: &Arc<Self>) -> Option<String> {
        let mut c = EvalContext::default();
        self.inject_builtin_toplevels(&mut c, false);
        match &*self.caches.builtin_toplevels.lock().unwrap() {
            BuiltinToplevels::Failed(e) => Some(e.clone()),
            _ => None,
        }
    }

    /// Names present in the uninjected `.bzl` environment (globals + `native` attributes) after
    /// removing `partially_removed_symbols`, used to enforce `AutoloadSymbols` rdeps checks.
    fn uninjected_bzl_names_without_autoloads(
        &self,
        autoloads: &crate::autoload::AutoloadSymbols,
    ) -> BTreeSet<String> {
        let mut names: BTreeSet<String> = ANALYSIS_ONLY_GLOBALS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        for &(sym, _) in crate::autoload::REMOVED_BZL_SYMBOLS {
            names.insert(sym.to_string());
        }
        names.insert("proto_common_do_not_use".to_string());
        for rc in self.rule_classes.keys() {
            names.insert(rc.clone());
        }
        if let BuiltinToplevels::Ready(m) = &*self.caches.builtin_toplevels.lock().unwrap() {
            for (k, v) in m.iter() {
                if k == EXPORTED_RULES_KEY {
                    if let Value::Dict(d) = v {
                        for (rk, rv) in &d.lock().unwrap().entries {
                            if let Value::String(rn) = rk {
                                let clean = if let Some(rest) = rn.strip_prefix('+') {
                                    rest
                                } else if rn.starts_with('-') {
                                    continue;
                                } else {
                                    rn.as_str()
                                };
                                if matches!(rv, Value::None) {
                                    names.remove(clean);
                                } else {
                                    names.insert(clean.to_string());
                                }
                            }
                        }
                    }
                } else {
                    names.insert(k.clone());
                }
            }
        }
        for sym in autoloads.partially_removed_symbols() {
            names.remove(sym);
        }
        names
    }

    /// Resolves and caches the exported Starlark values for all symbols listed in
    /// `autoloads.autoloaded_symbols()` (`AutoloadSymbols.getLoadKeys` + `processLoads`).
    fn resolve_autoload_values(
        self: &Arc<Self>,
        autoloads: &crate::autoload::AutoloadSymbols,
    ) -> Result<BTreeMap<String, Value>, String> {
        let me = std::thread::current().id();
        {
            let mut st = self
                .caches
                .autoload_values
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                match &*st {
                    AutoloadValues::Ready(m) => return Ok(m.clone()),
                    AutoloadValues::Failed(e) => return Err(e.clone()),
                    AutoloadValues::Loading(owner) if *owner == me => return Ok(BTreeMap::new()),
                    AutoloadValues::Loading(owner) => {
                        // Not if the owner is (transitively) waiting for this thread; it then
                        // goes on without autoloads, as the owner's own evaluation does.
                        if !self.caches.named_wait_begin(AUTOLOAD_FLIGHT_KEY, *owner) {
                            return Ok(BTreeMap::new());
                        }
                        st = self
                            .caches
                            .autoload_values_cv
                            .wait(st)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        self.caches.named_wait_end();
                    }
                    AutoloadValues::Unloaded => {
                        *st = AutoloadValues::Loading(me);
                        self.caches.named_flight_begin(AUTOLOAD_FLIGHT_KEY);
                        break;
                    }
                }
            }
        }
        struct LoadingGuard<'a> {
            caches: &'a LoaderCaches,
            state: &'a Mutex<AutoloadValues>,
            cv: &'a std::sync::Condvar,
            armed: bool,
        }
        impl Drop for LoadingGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let mut st = self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if matches!(&*st, AutoloadValues::Loading(_)) {
                        *st = AutoloadValues::Unloaded;
                    }
                    drop(st);
                    self.caches.named_flight_end(AUTOLOAD_FLIGHT_KEY);
                    self.cv.notify_all();
                }
            }
        }
        let mut guard = LoadingGuard {
            caches: &self.caches,
            state: &self.caches.autoload_values,
            cv: &self.caches.autoload_values_cv,
            armed: true,
        };
        let skipped_before = skipped_prereqs();
        let mut loaded: BTreeMap<String, Value> = BTreeMap::new();
        let mut autoload_modules = std::collections::BTreeSet::new();
        let mut err: Option<String> = None;
        for sym in autoloads.autoloaded_symbols() {
            let Some(redirect) = crate::autoload::lookup(sym) else {
                continue;
            };
            let repo = self
                .cfg
                .lookup
                .resolver
                .autoload_module_repo(redirect.module_name(), redirect.repo_name());
            match repo {
                Some(canon_repo) => {
                    let (pkg, file) = redirect.package_and_file();
                    let label_res =
                        PackageIdentifier::create(canon_repo, PathFragment::create(pkg))
                            .and_then(|pkg_id| Label::create(pkg_id, file))
                            .map_err(|e| e.to_string());
                    let label = match label_res {
                        Ok(l) => l,
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    };
                    match self.load_bzl_exports_and_modules(&label) {
                        Ok((exports, modules)) => {
                            autoload_modules.extend(modules);
                            let export_name = redirect.exported_name();
                            if let Some(val) = exports.get(export_name) {
                                loaded.insert(sym.clone(), val.clone());
                            } else {
                                err = Some(format!(
                                    "The toplevel symbol '{sym}' set by --incompatible_load_symbols_externally couldn't be loaded. '{export_name}' not found in auto loaded '{}'.",
                                    redirect.load_label
                                ));
                                break;
                            }
                        }
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                None => {
                    loaded.insert(
                        sym.clone(),
                        Value::BuiltinFunction(format!("host:autoload_missing.{sym}")),
                    );
                }
            }
        }
        let mut st = self
            .caches
            .autoload_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let res = match err {
            // Evaluated while skipping a prerequisite to avoid a wait cycle: the values may be
            // wrong, so hand them back to this caller but remember nothing.
            Some(e) if skipped_prereqs() != skipped_before => {
                *st = AutoloadValues::Unloaded;
                Err(e)
            }
            None if skipped_prereqs() != skipped_before => {
                *st = AutoloadValues::Unloaded;
                Ok(loaded)
            }
            Some(e) => {
                *st = AutoloadValues::Failed(e.clone());
                Err(e)
            }
            None => {
                *self
                    .caches
                    .autoload_modules
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = autoload_modules;
                *st = AutoloadValues::Ready(loaded.clone());
                Ok(loaded)
            }
        };
        guard.armed = false;
        drop(st);
        self.caches.named_flight_end(AUTOLOAD_FLIGHT_KEY);
        self.caches.autoload_values_cv.notify_all();
        res
    }

    /// Applies `--incompatible_autoload_externally` (and `--repositories_without_autoloads` /
    /// `--incompatible_disable_autoloads_in_main_repo`) to a `BUILD` or `.bzl` evaluation
    /// context (`AutoloadSymbols.modifyBuildEnv` / `modifyBuildBzlEnv`).
    fn apply_autoloads(
        self: &Arc<Self>,
        ctx: &mut EvalContext,
        repo: &RepositoryName,
        is_build: bool,
    ) -> Result<(), String> {
        let autoloads = match &self.autoload_symbols {
            Ok(a) => a,
            Err(e) => return Err(e.to_string()),
        };
        if !autoloads.is_enabled() {
            return Ok(());
        }
        if !autoloads.partially_removed_symbols().is_empty() {
            let remaining = self.uninjected_bzl_names_without_autoloads(autoloads);
            autoloads.validate_rdeps(&remaining)?;
        }
        let use_autoloads = if is_build {
            !autoloads.disabled_in_build_for_repo(repo)
        } else {
            !autoloads.disabled_in_bzl_for_repo(repo)
        };
        let loaded = if use_autoloads {
            self.resolve_autoload_values(autoloads)?
        } else {
            BTreeMap::new()
        };
        let to_remove = if use_autoloads {
            autoloads.removed_symbols()
        } else {
            autoloads.partially_removed_symbols()
        };

        if is_build {
            for (sym, val) in loaded {
                if crate::autoload::lookup(&sym).is_some_and(|r| r.is_rule) {
                    ctx.globals.insert(sym, val);
                }
            }
            for sym in to_remove {
                if crate::autoload::lookup(sym).is_some_and(|r| r.is_rule) {
                    ctx.globals.remove(sym);
                }
            }
            return Ok(());
        }

        let mut native_fields = match ctx.globals.get("native") {
            Some(Value::Struct(s)) => s
                .fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            _ => BTreeMap::new(),
        };
        for (sym, val) in loaded {
            if let Some(redirect) = crate::autoload::lookup(&sym) {
                if redirect.is_rule {
                    native_fields.insert(sym, val);
                } else {
                    ctx.guarded_globals.remove(&sym);
                    ctx.globals.insert(sym, val);
                }
            }
        }
        for sym in to_remove {
            if let Some(redirect) = crate::autoload::lookup(sym) {
                if redirect.is_rule {
                    native_fields.remove(sym);
                } else if sym == "proto_common_do_not_use" {
                    if let Some(Value::Struct(s)) =
                        ctx.globals.get("proto_common_do_not_use").cloned()
                    {
                        let mut kept = BTreeMap::new();
                        if let Some(v) = s
                            .fields
                            .get("INCOMPATIBLE_ENABLE_PROTO_TOOLCHAIN_RESOLUTION")
                        {
                            kept.insert(
                                "INCOMPATIBLE_ENABLE_PROTO_TOOLCHAIN_RESOLUTION".to_string(),
                                v.clone(),
                            );
                        }
                        ctx.globals.insert(
                            "proto_common_do_not_use".to_string(),
                            Value::Struct(Arc::new(StructValue::new(kept))),
                        );
                    }
                } else {
                    ctx.globals.remove(sym);
                    ctx.guarded_globals.remove(sym);
                }
            }
        }
        if !use_autoloads {
            let mut legacy = BTreeMap::new();
            for (k, v) in &ctx.globals {
                if crate::autoload::lookup(k).is_some() {
                    legacy.insert(k.clone(), v.clone());
                }
            }
            for k in ctx.guarded_globals.keys() {
                if crate::autoload::lookup(k).is_some() {
                    legacy.entry(k.clone()).or_insert(Value::None);
                }
            }
            native_fields.insert(
                "legacy_globals".to_string(),
                Value::Struct(Arc::new(StructValue::new(legacy))),
            );
        }
        ctx.globals.insert(
            "native".to_string(),
            Value::Struct(Arc::new(StructValue::new(native_fields))),
        );
        Ok(())
    }

    fn eval_bzl_file(
        self: &Arc<Self>,
        label: &Label,
        path: &PathFragment,
        chain: &[String],
    ) -> BzlResult {
        self.eval_bzl_module(label, path, chain, false)
            .map(|(m, _)| m)
    }

    fn eval_bzl_module(
        self: &Arc<Self>,
        label: &Label,
        path: &PathFragment,
        chain: &[String],
        is_prelude: bool,
    ) -> Result<(Arc<BzlModule>, BTreeMap<String, Value>), BzlError> {
        let is_builtins =
            label.package_identifier().repository().name() == crate::builtins::BUILTINS_REPO;
        let bytes = self.fs().read_file(path).map_err(|e| BzlError {
            events: Vec::new(),
            message: format!(
                "Encountered error while reading extension file '{}': {e}",
                label
                    .package_identifier()
                    .package_fragment()
                    .get_relative_str(label.name())
            ),
            observed_files: if is_builtins {
                Vec::new()
            } else {
                vec![(path.clone(), None)]
            },
        })?;
        let own_hash = zel_util::sha256::digest(&bytes);
        let mut utf8_warning = None;
        if !is_builtins {
            match check_starlark_utf8(
                self.cfg.semantics.incompatible_enforce_starlark_utf8,
                path,
                &bytes,
            ) {
                Utf8Check::Ok => {}
                Utf8Check::Warning(ev) => utf8_warning = Some(ev),
                Utf8Check::Error(ev, message) => {
                    return Err(BzlError {
                        events: vec![ev],
                        message,
                        observed_files: vec![(path.clone(), Some(own_hash))],
                    })
                }
            }
        }
        let mut ctx = EvalContext::new(
            path.parent_directory().unwrap_or_else(PathFragment::empty),
            Some(Arc::clone(&self.cfg.lookup.fs)),
        );
        ctx.semantics = self.cfg.semantics.clone();
        ctx.semantics.max_computation_steps = 0;
        ctx.thread.semantics = ctx.semantics.clone();
        ctx.semantics.experimental_sibling_repository_layout = self.cfg.sibling_repository_layout;
        ctx.thread.semantics.experimental_sibling_repository_layout =
            self.cfg.sibling_repository_layout;
        ctx.semantics.incompatible_enable_deprecated_label_apis =
            self.cfg.incompatible_enable_deprecated_label_apis;
        ctx.thread
            .semantics
            .incompatible_enable_deprecated_label_apis =
            self.cfg.incompatible_enable_deprecated_label_apis;
        ctx.file_name = path.path_string().to_string();
        ctx.strict_names = true;
        let is_scl = !is_prelude && label.name().ends_with(".scl");
        ctx.allow_type_syntax =
            !is_scl && (is_builtins || ctx.semantics.experimental_starlark_type_syntax);
        ctx.skip_bazel_parser = is_builtins && !is_scl;
        ctx.captured_prints = Some(Vec::new());
        *ctx.module_env.label_ctx.lock().unwrap() = Some((
            label.package_identifier().clone(),
            self.cfg
                .lookup
                .resolver
                .mapping(label.package_identifier().repository()),
        ));
        *ctx.module_env.bzl_label.lock().unwrap() = Some(label.canonical_form());
        if is_scl {
            // `.scl` files predeclare only `visibility` and `struct` + Starlark universe.
            ctx.globals.remove("json");
            ctx.globals.remove("proto");
            ctx.globals.insert(
                "struct".to_string(),
                Value::BuiltinFunction("struct".to_string()),
            );
            ctx.globals.insert(
                "visibility".to_string(),
                Value::BuiltinFunction("host:visibility".to_string()),
            );
        } else {
            self.install_bzl_globals(&mut ctx);
            if is_builtins {
                let m = crate::builtins::builtins_module(&ctx.globals);
                ctx.globals.insert("_builtins".to_string(), m);
            } else {
                // `ContextAndFlagGuardedValue.onlyInAllowedReposOrWhenIncompatibleFlagIsFalse`.
                let repo = label.package_identifier().repository().name().to_string();
                let in_rules_android = is_rules_android_repo(&repo);
                if self.cfg.incompatible_stop_exporting_language_modules && !in_rules_android {
                    ctx.globals.remove("android_common");
                    ctx.guarded_globals.insert(
                        "android_common".to_string(),
                        ANDROID_COMMON_GUARD_ERROR.to_string(),
                    );
                }
                for &(sym, bzl_label) in crate::autoload::REMOVED_BZL_SYMBOLS {
                    ctx.guarded_globals.insert(
                        sym.to_string(),
                        crate::autoload::removed_symbol_error(sym, bzl_label),
                    );
                }
                self.inject_builtin_toplevels(&mut ctx, false);
                if self.cfg.semantics.experimental_builtins_bzl_path != "%bundled%"
                    || self.builtins_materialize_error.is_some()
                {
                    if let Some(msg) = self.builtins_error() {
                        return Err(BzlError {
                            events: vec![PackageEvent::error(None, msg.clone())],
                            message: msg,
                            observed_files: Vec::new(),
                        });
                    }
                }
                if let Err(msg) =
                    self.apply_autoloads(&mut ctx, label.package_identifier().repository(), false)
                {
                    return Err(BzlError {
                        events: vec![PackageEvent::error(None, msg.clone())],
                        message: msg,
                        observed_files: Vec::new(),
                    });
                }
            }
        }
        let mut chain2 = chain.to_vec();
        chain2.push(label.canonical_form());
        let bzl_init = Arc::new(Mutex::new(BzlInitSlot {
            initializing: !is_prelude,
            visibility: None,
        }));
        self.install_host(
            &mut ctx,
            None,
            Some(Arc::clone(&bzl_init)),
            label.package_identifier().clone(),
        );
        let post_assign_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        if !is_scl {
            let this_export = Arc::clone(self);
            let export_label = label.clone();
            let err_slot = Arc::clone(&post_assign_err);
            ctx.post_assign_hook = Some(Arc::new(move |hook_ctx, k, v| {
                match this_export.export_bzl_symbol(k, v, &export_label, None) {
                    Ok(Some(shared)) => {
                        hook_ctx.globals.insert(k.to_string(), shared);
                    }
                    Ok(None) => {}
                    Err(msg) => {
                        let mut slot = err_slot.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(msg);
                        }
                    }
                }
                Ok(())
            }));
        }
        let sink: Arc<Mutex<Vec<PackageEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let fatal_override: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        #[allow(clippy::type_complexity)]
        let child_digests: Arc<Mutex<Vec<([u8; 32], Vec<(PathFragment, [u8; 32])>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let loaded_modules: Arc<Mutex<std::collections::BTreeSet<String>>> = Default::default();
        let bzl_vis_failed = (!is_builtins && !is_prelude).then(|| Arc::new(Mutex::new(false)));
        let load_locs: Arc<Mutex<BTreeMap<String, (usize, usize)>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        if !is_builtins && !is_prelude {
            self.install_bzl_preload_hook(
                &mut ctx,
                label.clone(),
                label.package_identifier().repository().clone(),
                label.package_identifier().clone(),
                Arc::clone(&load_locs),
            );
        }
        let bzl_file_name = ctx.file_name.clone();
        self.install_load_hook(
            &mut ctx,
            label.package_identifier().repository().clone(),
            label.package_identifier().clone(),
            (!is_builtins && !is_prelude)
                .then(|| (label.clone(), bzl_file_name, Arc::clone(&load_locs))),
            Arc::clone(&sink),
            Arc::clone(&fatal_override),
            chain2,
            Arc::clone(&child_digests),
            bzl_vis_failed,
            Arc::clone(&loaded_modules),
        );
        let res = ctx.eval_bytes_checked(&bytes, None);
        bzl_init.lock().unwrap().initializing = false;
        let recorded_visibility = bzl_init
            .lock()
            .unwrap()
            .visibility
            .take()
            .unwrap_or(BzlVisibility::Public);
        let mut events: Vec<PackageEvent> = std::mem::take(&mut *sink.lock().unwrap());
        if let Some(ev) = utf8_warning {
            events.insert(0, ev);
        }
        if let Some(prints) = ctx.captured_prints.take() {
            for (loc, msg) in prints {
                events.push(PackageEvent {
                    kind: EventKind::Debug,
                    location: Some(fmt_loc(&loc)),
                    message: msg,
                });
            }
        }
        let mut observed_files: Vec<(PathFragment, [u8; 32])> = Vec::new();
        if !is_builtins {
            observed_files.push((path.clone(), own_hash));
            for (_, child_obs) in child_digests.lock().unwrap().iter() {
                for (p, h) in child_obs {
                    if !observed_files.iter().any(|(ep, _)| ep == p) {
                        observed_files.push((p.clone(), *h));
                    }
                }
            }
        }
        if let Err(errs) = res {
            let fo = fatal_override.lock().unwrap().take();
            for line in errs {
                if fo.is_some() {
                    continue;
                }
                let (loc, msg) = split_location(&dedup_location(&line));
                let loc = if msg.starts_with("Traceback (most recent call last):") {
                    None
                } else {
                    loc
                };
                events.push(PackageEvent::error(loc, msg));
            }
            let fatal_msg = fo.or_else(|| ctx.fatal_error.take()).unwrap_or_else(|| {
                format!(
                    "{} of module '{}' failed",
                    if ctx.static_failure {
                        "compilation"
                    } else {
                        "initialization"
                    },
                    label
                        .package_identifier()
                        .package_fragment()
                        .get_relative_str(label.name())
                )
            });
            return Err(BzlError {
                events,
                message: fatal_msg,
                observed_files: observed_files
                    .into_iter()
                    .map(|(p, h)| (p, Some(h)))
                    .collect(),
            });
        }
        if let Some(message) = post_assign_err.lock().unwrap().take() {
            events.push(PackageEvent::error(None, message.clone()));
            return Err(BzlError {
                events,
                message,
                observed_files: observed_files
                    .into_iter()
                    .map(|(p, h)| (p, Some(h)))
                    .collect(),
            });
        }
        let module_digest = {
            // `ConfiguredRuleClassProvider.BundledFileSystem`: the digest of a bundled builtins file is
            // the hash of its full virtual path, not of its contents.
            let mut fp = if is_builtins {
                let vpath = label
                    .package_identifier()
                    .package_fragment()
                    .get_relative_str(label.name());
                zel_util::sha256::digest(format!("/virtual_builtins_bzl/{vpath}").as_bytes())
                    .to_vec()
            } else {
                own_hash.to_vec()
            };
            for (d, _) in child_digests.lock().unwrap().iter() {
                fp.extend_from_slice(d);
            }
            // `BzlLoadFunction.getAndDigestPredeclaredEnvironment`: `.bzl` files loaded for BUILD
            // files also fold in `StarlarkBuiltinsValue.transitiveDigest` (no autoloads). Zel's
            // bundled `@_builtins` tree follows Bazel HEAD, so its own digest cannot equal the one
            // of the Bazel release zel emulates; for the bundled tree use that release's value, which keeps
            // `$rule_implementation_hash` of `query --output=proto` identical to it.
            if !is_scl
                && label.package_identifier().repository().name() != crate::builtins::BUILTINS_REPO
            {
                if self.cfg.semantics.experimental_builtins_bzl_path == "%bundled%" {
                    fp.extend_from_slice(&BAZEL_BUILTINS_TRANSITIVE_DIGEST);
                } else if let Ok(exports_label) =
                    Label::parse_canonical("@@_builtins//:exports.bzl")
                {
                    // A configured `--experimental_builtins_bzl_path` tree has its own digest.
                    if let Ok(m) = self.load_bzl(&exports_label, &[]) {
                        fp.extend_from_slice(&m.digest);
                    }
                }
            }
            zel_util::sha256::digest(&fp)
        };
        // Export any remaining rules/macros and finalize rule definition digests.
        let mut provider_replacements: Vec<(String, Value)> = Vec::new();
        for (k, v) in &ctx.globals {
            match self.export_bzl_symbol(k, v, label, Some(&module_digest)) {
                Ok(Some(shared)) => provider_replacements.push((k.clone(), shared)),
                Ok(None) => {}
                Err(message) => {
                    return Err(BzlError {
                        events,
                        message,
                        observed_files: observed_files
                            .into_iter()
                            .map(|(p, h)| (p, Some(h)))
                            .collect(),
                    });
                }
            }
        }
        for (k, shared) in provider_replacements {
            ctx.globals.insert(k, shared);
        }
        let mut exports = BTreeMap::new();
        for (k, v) in &ctx.globals {
            if !k.starts_with('_') {
                exports.insert(k.clone(), v.clone());
            }
        }
        let transitive_loads = Arc::new(loaded_modules.lock().unwrap().clone());
        let module_env = Arc::clone(&ctx.module_env);
        Ok((
            Arc::new(BzlModule {
                exports,
                visibility: recorded_visibility,
                digest: module_digest,
                observed_files,
                warnings: events
                    .iter()
                    .filter(|e| e.kind == EventKind::Warning)
                    .cloned()
                    .collect(),
                debug_events: events
                    .iter()
                    .filter(|e| e.kind == EventKind::Debug)
                    .cloned()
                    .collect(),
                debug_emitted: Default::default(),
                transitive_loads,
                _module_env: Some(module_env),
            }),
            ctx.globals,
        ))
    }

    fn export_bzl_symbol(
        &self,
        k: &str,
        v: &Value,
        label: &Label,
        final_digest: Option<&[u8; 32]>,
    ) -> Result<Option<Value>, String> {
        let Value::Host(kind, id) = v else {
            return Ok(None);
        };
        let idx: usize = id.parse().unwrap_or(usize::MAX);
        match kind.as_str() {
            "rule" => {
                let mut reg = self.caches.registry.lock().unwrap();
                if let Some(r) = reg.rules.get_mut(idx) {
                    if r.name.is_none() {
                        let eff_name = r.explicit_name.clone().unwrap_or_else(|| k.to_string());
                        if eff_name.encode_utf16().count() > 128 {
                            return Err(format!(
                                "Invalid rule class name '{eff_name}': names may not exceed 128 UTF-16 code units"
                            ));
                        }
                        if !crate::rule_class::is_valid_rule_class_name(&eff_name)
                            || (!r.test && eff_name.ends_with("_test"))
                            || (r.test && !eff_name.ends_with("_test"))
                        {
                            return Err(format!(
                                "Invalid rule class name '{eff_name}'{}",
                                if !r.test && eff_name.ends_with("_test") {
                                    ", non-test rule class names must not end with '_test'"
                                } else if r.test && !eff_name.ends_with("_test") {
                                    ", test rule class names must end with '_test'"
                                } else {
                                    ""
                                }
                            ));
                        }
                        r.name = Some(eff_name.clone());
                        let mut rc = starlark_rule_class(
                            &eff_name,
                            r.attrs.clone(),
                            r.executable,
                            r.test,
                            r.outputs.clone(),
                            r.build_setting,
                        );
                        rc.outputs_fn = r.outputs_fn.clone();
                        let mut kwargs = r.kwargs.clone();
                        {
                            let mapping = self
                                .cfg
                                .lookup
                                .resolver
                                .mapping(label.package_identifier().repository());
                            let cctx = crate::attr::ConvertCtx {
                                pkg: label.package_identifier(),
                                mapping: &mapping,
                                rule_class: "rule",
                            };
                            let conv = |v: &Value| -> Value {
                                match v {
                                    Value::String(s) => crate::attr::convert_label(s, &cctx)
                                        .map(Value::Label)
                                        .unwrap_or_else(|_| v.clone()),
                                    Value::Struct(st)
                                        if st.fields.contains_key("toolchain_type")
                                            || st.fields.contains_key("_toolchain_type") =>
                                    {
                                        let mut f = st.fields.clone();
                                        for fnm in ["toolchain_type", "name"] {
                                            if let Some(Value::String(n)) = f.get(fnm).cloned() {
                                                if let Ok(l) = crate::attr::convert_label(&n, &cctx)
                                                {
                                                    f.insert(fnm, Value::Label(l));
                                                }
                                            }
                                        }
                                        Value::Struct(Arc::new(
                                            zel_starlark::StructValue::from_compact(f),
                                        ))
                                    }
                                    o => o.clone(),
                                }
                            };
                            for key in ["toolchains", "exec_compatible_with"] {
                                if let Some(v) = kwargs.get(key).cloned() {
                                    if let Ok(items) =
                                        zel_starlark::eval::builtins::value_to_sequence(&v)
                                    {
                                        let out: Vec<Value> = items.iter().map(&conv).collect();
                                        kwargs.insert(
                                            key.to_string(),
                                            Value::List(Arc::new(Mutex::new(
                                                zel_starlark::StarlarkList::new(out),
                                            ))),
                                        );
                                    }
                                }
                            }
                            if let Some(Value::Dict(d)) = kwargs.get("exec_groups").cloned() {
                                let mut next_eg = zel_starlark::StarlarkDict::new();
                                for (gk, gv) in d.lock().unwrap().items() {
                                    let next_gv = if let Value::Struct(gs) = gv {
                                        let mut gf = gs.fields.clone();
                                        for key in ["toolchains", "exec_compatible_with"] {
                                            if let Some(v) = gf.get(key).cloned() {
                                                if let Ok(items) =
                                                    zel_starlark::eval::builtins::value_to_sequence(
                                                        &v,
                                                    )
                                                {
                                                    let out: Vec<Value> =
                                                        items.iter().map(&conv).collect();
                                                    gf.insert(
                                                        key.to_string(),
                                                        Value::List(Arc::new(Mutex::new(
                                                            zel_starlark::StarlarkList::new(out),
                                                        ))),
                                                    );
                                                }
                                            }
                                        }
                                        Value::Struct(Arc::new(
                                            zel_starlark::StructValue::from_compact(gf),
                                        ))
                                    } else {
                                        gv
                                    };
                                    let _ = next_eg.insert(gk, next_gv);
                                }
                                kwargs.insert(
                                    "exec_groups".to_string(),
                                    Value::Dict(Arc::new(Mutex::new(next_eg))),
                                );
                            }
                        }
                        let digest_hex = match final_digest {
                            Some(md) => {
                                use std::fmt::Write as _;
                                let mut hex = String::with_capacity(md.len() * 2);
                                for b in md {
                                    let _ = write!(hex, "{b:02x}");
                                }
                                hex
                            }
                            None => String::new(),
                        };
                        rc.starlark = Some(Arc::new(crate::rule_class::StarlarkRuleSpec {
                            implementation: r.implementation.clone(),
                            parent_implementations: r.parent_implementations.clone(),
                            kwargs,
                            defined_in: label.canonical_form(),
                            definition_digest: digest_hex,
                            definition_stack: r.definition_stack.clone(),
                            initializers: r.initializers.clone(),
                            build_setting_flag: r.build_setting_flag,
                            allowlist_checkers: {
                                let in_builtins = label.repository().name() == "_builtins";
                                let mut c = function_transition_checkers(
                                    r.has_starlark_transition,
                                    in_builtins,
                                );
                                c.extend(crate::allowlist::rule_extension_checkers(
                                    self.cfg.experimental_rule_extension_api,
                                    in_builtins,
                                    !r.initializers.is_empty(),
                                    r.kwargs.get("subrules").is_some_and(|v| {
                                        zel_starlark::eval::builtins::value_to_sequence(v)
                                            .is_ok_and(|s| !s.is_empty())
                                    }),
                                    !r.parent_implementations.is_empty(),
                                ));
                                c
                            },
                        }));
                        r.class = Some(Arc::new(rc));
                    }
                    if let (Some(md), Some(existing_rc)) = (final_digest, r.class.as_ref()) {
                        if let Some(st) = &existing_rc.starlark {
                            if st.definition_digest.is_empty()
                                && st.defined_in == label.canonical_form()
                            {
                                use std::fmt::Write as _;
                                let mut hex = String::with_capacity(md.len() * 2);
                                for b in md {
                                    let _ = write!(hex, "{b:02x}");
                                }
                                let mut updated_rc = (**existing_rc).clone();
                                let mut updated_st = (**st).clone();
                                updated_st.definition_digest = hex;
                                updated_rc.starlark = Some(Arc::new(updated_st));
                                r.class = Some(Arc::new(updated_rc));
                            }
                        }
                    }
                }
            }
            "macro" => {
                let mut reg = self.caches.registry.lock().unwrap();
                if let Some(m) = reg.macros.get_mut(idx) {
                    if m.name.is_none() {
                        m.name = Some(k.to_string());
                        m.bzl_label = Some(label.clone());
                    }
                }
            }
            "provider" => {
                return Ok(crate::provider::export_provider(
                    idx,
                    k,
                    &label.canonical_form(),
                ));
            }
            "aspect" => {
                crate::aspect::export_aspect(idx, k, &label.canonical_form());
            }
            _ => {}
        }
        Ok(None)
    }
}

/// Names of functions available (as globals in BUILD files, and under `native.`).
const BUILD_FUNCTIONS: &[&str] = &[
    "glob",
    "subpackages",
    "package",
    "exports_files",
    "package_group",
    "licenses",
    "existing_rule",
    "existing_rules",
    "package_name",
    "repository_name",
    "repo_name",
    "package_relative_label",
    "environment_group",
    "module_name",
    "module_version",
    "package_default_visibility",
];

const ATTR_FUNCTIONS: &[&str] = &[
    "int",
    "string",
    "bool",
    "string_list",
    "string_dict",
    "string_list_dict",
    "label_list_dict",
    "label",
    "label_list",
    "label_keyed_string_dict",
    "string_keyed_label_dict",
    "int_list",
    "output",
    "output_list",
    "dormant_label",
    "dormant_label_list",
    "license",
];

fn split_location(line: &str) -> (Option<String>, String) {
    // `path:line:col: message` where path may itself contain colons only on Windows; split on the
    // third colon from a `path:digits:digits: ` prefix.
    let bytes = line.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b':' && bytes[i + 1].is_ascii_digit() {
            // parse digits ':' digits ':' ' '
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                let mut k = j + 1;
                let start2 = k;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                if k > start2 && k + 1 < bytes.len() && bytes[k] == b':' && bytes[k + 1] == b' ' {
                    return (Some(line[..k].to_string()), line[k + 2..].to_string());
                }
            }
        }
        i += 1;
    }
    (None, line.to_string())
}

fn parse_load_label(
    raw: &str,
    owner_pkg: &PackageIdentifier,
    mapping: &RepositoryMapping,
) -> Result<Label, String> {
    if raw == "@" {
        // Bazel parses a bare `@` as an empty repository with an empty target name.
        return Err("invalid target name '': empty target name".to_string());
    }
    if raw.starts_with("//") || raw.starts_with('@') {
        Label::parse_with_repo_mapping(raw, mapping).map_err(|e| e.to_string())?;
        // Relative to the owner's repository for `//pkg:file`.
        if raw.starts_with("//") {
            let parsed = Label::parse_with_repo_mapping(raw, mapping).map_err(|e| e.to_string())?;
            let id = PackageIdentifier::create(
                owner_pkg.repository().clone(),
                parsed.package_identifier().package_fragment().clone(),
            )
            .map_err(|e| e.to_string())?;
            return Label::create(id, parsed.name()).map_err(|e| e.to_string());
        }
        return Label::parse_with_repo_mapping(raw, mapping).map_err(|e| e.to_string());
    }
    if let Some(name) = raw.strip_prefix(':') {
        return Label::create(owner_pkg.clone(), name).map_err(|e| e.to_string());
    }
    // `load("foo.bzl", ...)`: a label relative to the loading file's package (accepted by Bazel,
    // e.g. protobuf's BUILD files).
    if !raw.is_empty() && !raw.contains(':') {
        return Label::create(owner_pkg.clone(), raw).map_err(|e| e.to_string());
    }
    Err(format!(
        "in load statement: '{raw}' is not a valid label; it must start with '//', '@' or ':'"
    ))
}

/// Parses `REPO.bazel` for `ignore_directories()`.
pub fn parse_repo_file(fs: &dyn FileSystem, repo_root: &PathFragment) -> Option<RepoFile> {
    parse_repo_file_checked(fs, repo_root).ok().flatten()
}

/// Parses `REPO.bazel`, reporting read and evaluation errors.
pub fn parse_repo_file_checked(
    fs: &dyn FileSystem,
    repo_root: &PathFragment,
) -> Result<Option<RepoFile>, String> {
    eval_repo_file_checked(
        fs,
        repo_root,
        &RepositoryName::main(),
        &RepositoryMapping::always_fallback(),
        // No semantics are available to this entry point (it only needs `ignore_directories`).
        zel_starlark::Utf8EnforcementMode::Off,
        &mut Vec::new(),
    )
    .map(|result| result.map(|(file, _)| file))
}

/// Message of Bazel's `StarlarkUtil.UTF8_WARNING`-style event for a file that is not valid UTF-8.
const INVALID_UTF8_MESSAGE: &str = "not a valid UTF-8 encoded file; this can lead to inconsistent behavior and will be disallowed in a future version of Bazel";

/// Outcome of the `--incompatible_enforce_starlark_utf8` check (`StarlarkUtil.checkUtf8`).
enum Utf8Check {
    Ok,
    /// `WARNING`: the file is still loaded; the event is reported against it.
    Warning(PackageEvent),
    /// `ERROR`: the file is not loaded. Carries the error event and the exception message.
    Error(PackageEvent, String),
}

fn check_starlark_utf8(
    mode: zel_starlark::Utf8EnforcementMode,
    path: &PathFragment,
    bytes: &[u8],
) -> Utf8Check {
    use zel_starlark::Utf8EnforcementMode as M;
    if mode == M::Off || std::str::from_utf8(bytes).is_ok() {
        return Utf8Check::Ok;
    }
    let location = Some(path.path_string().to_string());
    if mode == M::Warning {
        return Utf8Check::Warning(PackageEvent {
            kind: EventKind::Warning,
            location,
            message: INVALID_UTF8_MESSAGE.to_string(),
        });
    }
    let detail = format!(
        "{INVALID_UTF8_MESSAGE}. For a temporary workaround, see the --incompatible_enforce_starlark_utf8 flag."
    );
    Utf8Check::Error(
        PackageEvent::error(location, detail),
        format!("{}: {INVALID_UTF8_MESSAGE}", path.path_string()),
    )
}

fn eval_repo_file_checked(
    fs: &dyn FileSystem,
    repo_root: &PathFragment,
    repo: &RepositoryName,
    repo_mapping: &RepositoryMapping,
    utf8: zel_starlark::Utf8EnforcementMode,
    warnings: &mut Vec<PackageEvent>,
) -> Result<Option<(RepoFile, PackageArgs)>, String> {
    let path = repo_root.get_relative_str("REPO.bazel");
    let bytes = match fs.read_file(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("error reading REPO.bazel file at {path}: {e}")),
    };
    match check_starlark_utf8(utf8, &path, &bytes) {
        Utf8Check::Ok => {}
        Utf8Check::Warning(ev) => warnings.push(ev),
        Utf8Check::Error(_, _) => return Err(format!("error reading REPO.bazel file at {path}")),
    }
    #[derive(Default, Clone)]
    struct RepoEvalState {
        file: RepoFile,
        args: PackageArgs,
        repo_called: bool,
        ignore_called: bool,
    }
    let out = Arc::new(Mutex::new(RepoEvalState::default()));
    let mut ctx = EvalContext::new(repo_root.clone(), None);
    ctx.file_name = path.path_string().to_string();
    ctx.strict_names = true;
    // `REPO.bazel` contains only `repo` and `ignore_directories` + the Starlark universe (no `json`/`proto`).
    ctx.globals.remove("json");
    ctx.globals.remove("proto");
    ctx.globals
        .insert("repo".into(), Value::BuiltinFunction("host:repo".into()));
    ctx.globals.insert(
        "ignore_directories".into(),
        Value::BuiltinFunction("host:ignore_directories".into()),
    );
    let o2 = Arc::clone(&out);
    let root_pkg = PackageIdentifier::create(repo.clone(), PathFragment::empty())
        .map_err(|e| e.to_string())?;
    let mapping = repo_mapping.clone();
    ctx.host = Some(Arc::new(move |_ctx, name, pos, kw| match name {
        "ignore_directories" => {
            let mut g = o2.lock().unwrap();
            if g.ignore_called {
                return Err(StarlarkError(
                    "'ignored_directories()' can only be called once".into(),
                ));
            }
            check_kwargs("ignore_directories", &kw, &["dirs"])
                .map_err(|e| StarlarkError(e.to_string()))?;
            if pos.len() > 1 {
                return Err(StarlarkError(format!(
                    "ignore_directories() accepts no more than 1 positional argument but got {}",
                    pos.len()
                )));
            }
            if !pos.is_empty() && kw.contains_key("dirs") {
                return Err(StarlarkError(
                    "ignore_directories() got multiple values for argument 'dirs'".into(),
                ));
            }
            let dirs = pos.first().or_else(|| kw.get("dirs")).ok_or_else(|| {
                StarlarkError(
                    "ignore_directories() missing 1 required positional argument: dirs".into(),
                )
            })?;
            let items = zel_starlark::eval::builtins::value_to_sequence(dirs).map_err(|_| {
                StarlarkError(format!(
                    "in call to ignore_directories(), parameter 'dirs' got value of type '{}', want 'sequence'",
                    dirs.type_name()
                ))
            })?;
            let mut list = Vec::with_capacity(items.len());
            for (idx, item) in items.into_iter().enumerate() {
                match item {
                    Value::String(s) => list.push(s),
                    other => {
                        return Err(StarlarkError(format!(
                            "at index {idx} of dirs, got element of type {}, want string",
                            other.type_name()
                        )))
                    }
                }
            }
            g.file.ignored_directories = list;
            g.ignore_called = true;
            Ok(Value::None)
        }
        "repo" => {
            let mut g = o2.lock().unwrap();
            if g.repo_called {
                return Err(StarlarkError(
                    "'repo' can only be called once in the REPO.bazel file".into(),
                ));
            }
            if g.ignore_called {
                return Err(StarlarkError(
                    "if repo() is called, it must be called before any other functions".into(),
                ));
            }
            if !pos.is_empty() {
                return Err(StarlarkError(
                    "repo() accepts no positional arguments".into(),
                ));
            }
            if kw.is_empty() {
                return Err(StarlarkError(
                    "at least one argument must be given to the 'repo' function".into(),
                ));
            }
            let cctx = ConvertCtx {
                pkg: &root_pkg,
                mapping: &mapping,
                rule_class: "repo",
            };
            let mut parsed = PackageArgs::default();
            apply_package_args(&mut parsed, &kw, &cctx).map_err(StarlarkError)?;
            g.args.merge_from(&parsed);
            g.repo_called = true;
            Ok(Value::None)
        }
        other => Err(StarlarkError(format!(
            "unknown REPO.bazel function {other}"
        ))),
    }));
    if let Err(errs) = ctx.eval_bytes_checked(&bytes, Some(("REPO.bazel files", false))) {
        return Err(errs.join("\n"));
    }
    let g = out.lock().unwrap().clone();
    Ok(Some((g.file, g.args)))
}

fn apply_package_args(
    args: &mut PackageArgs,
    kw: &BTreeMap<String, Value>,
    cctx: &ConvertCtx<'_>,
) -> Result<(), String> {
    let label_list = |name: &str, v: &Value| -> Result<Vec<Label>, String> {
        let a = Attribute::new(name, AttrType::LabelList);
        match convert_value(v, &a, cctx)? {
            AttrValue::LabelList(l) => {
                let mut seen: BTreeSet<Label> = BTreeSet::new();
                let mut dupes: Vec<Label> = Vec::new();
                for x in &l {
                    if !seen.insert(x.clone()) && !dupes.contains(x) {
                        dupes.push(x.clone());
                    }
                }
                if !dupes.is_empty() {
                    dupes.sort_by(java_label_cmp);
                    return Err(format!(
                        "duplicate label(s) in {name}: {}",
                        dupes
                            .into_iter()
                            .map(|d| d.canonical_form())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                Ok(l)
            }
            _ => Err(format!("attribute '{name}' cannot be configurable")),
        }
    };
    for (k, v) in kw {
        match k.as_str() {
            "default_visibility" => {
                let a = Attribute::new(k, AttrType::LabelList);
                let AttrValue::LabelList(labels) = convert_plain(v, a.ty, k, cctx)? else {
                    unreachable!()
                };
                let simplified = crate::pkg_spec::validate_and_simplify_visibility(&labels)?;
                args.default_visibility = Some(simplified);
            }
            "default_testonly" => match convert_plain(v, AttrType::Bool, k, cctx)? {
                AttrValue::Bool(b) => args.default_testonly = Some(b),
                _ => unreachable!(),
            },
            "default_deprecation" => match convert_plain(v, AttrType::String, k, cctx)? {
                AttrValue::Str(s) => args.default_deprecation = Some(s),
                _ => unreachable!(),
            },
            "features" => match convert_plain(v, AttrType::StringList, k, cctx)? {
                AttrValue::StrList(l) => {
                    args.features = PackageArgs::merge_feature_lists(&args.features, &l);
                }
                _ => unreachable!(),
            },
            "licenses" => match convert_plain(v, AttrType::StringList, k, cctx)? {
                AttrValue::StrList(l) => {
                    args.licenses = parse_license_strings(&l, cctx)?;
                    args.licenses_set = true;
                }
                _ => unreachable!(),
            },
            "default_compatible_with" => {
                args.default_compatible_with = label_list(k, v)?;
                args.default_compatible_with_set = true;
            }
            "default_restricted_to" => {
                args.default_restricted_to = label_list(k, v)?;
                args.default_restricted_to_set = true;
            }
            "default_applicable_licenses" | "default_package_metadata" => {
                if args.default_package_metadata_set {
                    return Err("Can not set both default_package_metadata and default_applicable_licenses. Move all declarations to default_package_metadata.".to_string());
                }
                args.default_package_metadata = label_list(k, v)?;
                args.default_package_metadata_set = true;
            }
            "default_hdrs_check" => match convert_plain(v, AttrType::String, k, cctx)? {
                AttrValue::Str(s) => args.default_hdrs_check = Some(s),
                _ => unreachable!(),
            },
            "transitive_visibility" => {
                if matches!(v, Value::None) {
                    return Err(format!(
                        "expected value of type 'string' for attribute '{k}' in '{}' rule, but got None (NoneType)",
                        cctx.rule_class
                    ));
                }
                match convert_plain(v, AttrType::Label, k, cctx)? {
                    AttrValue::Label(l) => args.transitive_visibility = l,
                    _ => unreachable!(),
                }
            }
            other => return Err(format!("unexpected keyword argument: {other}")),
        }
    }
    Ok(())
}

include!("loader_host.rs");

/// `PackageIdentifier.toString() + "/BUILD"`: the load-stack entry for a BUILD file.
fn build_file_chain_entry(id: &PackageIdentifier) -> String {
    if id.repository().is_main() {
        format!("{}/BUILD", id.package_fragment())
    } else {
        format!(
            "{}//{}/BUILD",
            id.repository().canonical_form(),
            id.package_fragment()
        )
    }
}

const BZL_LOAD_CYCLE_HEADER: &str = "cycle detected in extension files: ";

/// `BzlLoadCycleReporter`: the "cycle detected in extension files" message, listing the load
/// path that led into the cycle followed by `AbstractLabelCycleReporter.printCycle`.
fn format_bzl_load_cycle(path_to_cycle: &[String], cycle: &[String]) -> String {
    let mut msg = String::from(BZL_LOAD_CYCLE_HEADER);
    for k in path_to_cycle {
        msg.push_str("\n    ");
        msg.push_str(k);
    }
    let first = &cycle[0];
    if cycle.len() == 1 {
        let _ = write!(msg, "\n.-> {first} [self-edge]\n`--");
        return msg;
    }
    let _ = write!(msg, "\n.-> {first}");
    for k in &cycle[1..] {
        let _ = write!(msg, "\n|   {k}");
    }
    let _ = write!(msg, "\n`-- {first}");
    msg
}

#[cfg(test)]
mod args_error_tests {
    use super::*;

    #[test]
    fn args_error_messages_are_unchanged() {
        let mut kw = BTreeMap::new();
        kw.insert("bogus".to_string(), Value::Bool(true));
        assert_eq!(
            check_kwargs("glob", &kw, &["include"])
                .unwrap_err()
                .to_string(),
            "glob() got unexpected keyword argument 'bogus'"
        );
        assert!(check_kwargs("glob", &kw, &["bogus"]).is_ok());
        let pos = vec![Value::Bool(true), Value::Bool(false)];
        let empty = BTreeMap::new();
        assert_eq!(
            check_positional_args("glob", &pos, &empty, &["include"])
                .unwrap_err()
                .to_string(),
            "glob() accepts no more than 1 positional arguments but got 2"
        );
        let mut dup = BTreeMap::new();
        dup.insert("include".to_string(), Value::Bool(true));
        assert_eq!(
            check_positional_args("glob", &pos[..1], &dup, &["include"])
                .unwrap_err()
                .to_string(),
            "glob() got multiple values for parameter 'include'"
        );
    }
}

#[cfg(test)]
mod builtins_claim_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn other_thread_id() -> std::thread::ThreadId {
        std::thread::spawn(|| std::thread::current().id())
            .join()
            .unwrap()
    }

    #[test]
    fn a_second_load_waits_for_the_builtins_instead_of_running_without_them() {
        let caches = Arc::new(LoaderCaches::default());
        *caches.builtin_toplevels.lock().unwrap() =
            BuiltinToplevels::Loading(Some(other_thread_id()));
        let done = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (caches, done) = (Arc::clone(&caches), Arc::clone(&done));
            std::thread::spawn(move || {
                let claim = claim_builtins_load(&caches);
                done.store(true, Ordering::SeqCst);
                matches!(claim, BuiltinsClaim::Ready(_))
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !done.load(Ordering::SeqCst),
            "a load that starts while the builtins are being evaluated must wait for them"
        );
        *caches.builtin_toplevels.lock().unwrap() =
            BuiltinToplevels::Ready(Arc::new(BTreeMap::new()));
        caches.builtin_toplevels_cv.notify_all();
        assert!(
            waiter.join().unwrap(),
            "the waiter must see the finished builtins"
        );
    }

    #[test]
    fn the_evaluating_thread_does_not_wait_for_itself() {
        let caches = LoaderCaches::default();
        assert!(matches!(claim_builtins_load(&caches), BuiltinsClaim::Load));
        // Re-entered from the builtins' own `.bzl` files on the same thread: must not deadlock.
        assert!(matches!(claim_builtins_load(&caches), BuiltinsClaim::Skip));
    }

    #[test]
    fn a_waiter_retries_when_the_evaluating_thread_gives_up() {
        let caches = Arc::new(LoaderCaches::default());
        *caches.builtin_toplevels.lock().unwrap() =
            BuiltinToplevels::Loading(Some(other_thread_id()));
        let waiter = {
            let caches = Arc::clone(&caches);
            std::thread::spawn(move || matches!(claim_builtins_load(&caches), BuiltinsClaim::Load))
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        *caches.builtin_toplevels.lock().unwrap() = BuiltinToplevels::Unloaded;
        caches.builtin_toplevels_cv.notify_all();
        assert!(waiter.join().unwrap());
    }
}
