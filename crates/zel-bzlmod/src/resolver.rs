//! `RepoResolver` backed by Bzlmod: external repositories are fetched on demand into
//! `<output_base>/external/<canonical>` and labels are resolved through repo mappings.

use crate::lockfile::LockfileMode;
use crate::model::{AttrVal, ModuleOverride};
use crate::rt::{FileStamp, RevalidateOutcome, Rt};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use zel_cmdline::{RepositoryMapping, RepositoryName};
use zel_packages::lookup::RepoResolver;
use zel_vfs::PathFragment;

pub struct BzlmodRepoResolver {
    rt: Arc<Rt>,
    /// Fetch errors encountered while resolving (reported by the caller).
    pub errors: Mutex<Vec<String>>,
}

impl BzlmodRepoResolver {
    pub fn new(rt: Arc<Rt>) -> Self {
        Self {
            rt,
            errors: Mutex::new(vec![]),
        }
    }
}

impl RepoResolver for BzlmodRepoResolver {
    fn repo_root(&self, repo: &RepositoryName) -> Option<PathFragment> {
        self.resolve_repo_root(repo).ok()
    }

    fn resolve_repo_root(
        &self,
        repo: &RepositoryName,
    ) -> Result<PathFragment, zel_packages::lookup::RepoRootError> {
        if !repo.is_visible() {
            return Err(zel_packages::lookup::RepoRootError::NotFound);
        }
        if repo.is_main() || repo.name() == "_main" {
            return Ok(PathFragment::create(
                &self.rt.opts.workspace_root.display().to_string(),
            ));
        }
        match self.rt.fetch_repo_detailed(repo.name()) {
            Ok(dir) => Ok(PathFragment::create(&dir.display().to_string())),
            Err(crate::fetch::FetchRepoError::NotDefined(_)) => {
                Err(zel_packages::lookup::RepoRootError::NotFound)
            }
            Err(crate::fetch::FetchRepoError::ModuleExtension(e)) => {
                self.errors.lock().unwrap().push(e.clone());
                Err(zel_packages::lookup::RepoRootError::FetchFailed(
                    zel_packages::lookup::RepoFetchError::module_extension(e),
                ))
            }
            Err(crate::fetch::FetchRepoError::RepoRule(e)) => {
                self.errors.lock().unwrap().push(e.clone());
                Err(zel_packages::lookup::RepoRootError::FetchFailed(
                    zel_packages::lookup::RepoFetchError::repo_rule(e),
                ))
            }
        }
    }

    fn prefetch_repo(&self, repo: &RepositoryName) {
        if repo.is_visible() && !repo.is_main() && repo.name() != "_main" {
            let _ = self.rt.fetch_repo_detailed(repo.name());
        }
    }

    fn can_prefetch_concurrently(&self) -> bool {
        !self.rt.current_thread_holds_fetch_claim()
    }

    fn mapping(&self, owner: &RepositoryName) -> RepositoryMapping {
        self.rt.repo_mapping_for_owner(owner)
    }

    fn module_name_and_version(&self, repo: &RepositoryName) -> Option<(String, String)> {
        self.rt.module_name_and_version_of(repo.name())
    }

    fn root_module_repo_name(&self) -> Option<String> {
        self.rt.root_module_repo_name()
    }

    fn autoload_module_repo(&self, module_name: &str, repo_name: &str) -> Option<RepositoryName> {
        autoload_module_repo_for_resolution(self, &self.rt.resolution, module_name, repo_name)
    }
}

enum AutoloadModuleLookup {
    Found(RepositoryName),
    TooOld,
    NotFound,
}

fn autoload_module_repo_for_resolution<R: RepoResolver>(
    resolver: &R,
    res: &crate::resolve::Resolution,
    module_name: &str,
    repo_name: &str,
) -> Option<RepositoryName> {
    match resolve_autoload_module_repo(res, module_name, repo_name) {
        AutoloadModuleLookup::Found(repo) => Some(repo),
        // Module exists in the Bzlmod dep graph but is below the minimum version required for
        // autoloading; do not fall back to the main repo mapping (which would return that same
        // too-old repo and fail autoloading instead of installing missing-module stubs).
        AutoloadModuleLookup::TooOld => None,
        AutoloadModuleLookup::NotFound => {
            let main_map = resolver.mapping(&RepositoryName::main());
            for name in [repo_name, module_name] {
                let r = main_map.get(name);
                if r.is_visible() && resolver.repo_root(&r).is_some() {
                    return Some(r);
                }
            }
            None
        }
    }
}

fn resolve_autoload_module_repo(
    res: &crate::resolve::Resolution,
    module_name: &str,
    repo_name: &str,
) -> AutoloadModuleLookup {
    let best = res
        .canonical_repo_names
        .iter()
        .filter(|(_, mk)| !mk.is_root() && (mk.name == module_name || mk.name == repo_name))
        .max_by(|(_, a), (_, b)| a.version.cmp(&b.version));
    let Some((canon, mk)) = best else {
        return AutoloadModuleLookup::NotFound;
    };
    let min_ver = match module_name {
        "protobuf" => Some("29.0-rc1"),
        "rules_android" => Some("0.6.0-rc1"),
        _ => None,
    };
    if let Some(min_s) = min_ver {
        if let Ok(min_v) = crate::version::Version::parse(min_s) {
            if !mk.version.is_empty() && mk.version <= min_v {
                return AutoloadModuleLookup::TooOld;
            }
        }
    }
    AutoloadModuleLookup::Found(RepositoryName::create_unvalidated(canon.as_str()))
}

/// Resolver that opens the Bzlmod session lazily, on the first lookup of a non-main repository,
/// so commands that never touch external repos never resolve modules or hit registries.
pub struct LazyBzlmodResolver {
    cfg: crate::session::BzlmodConfig,
    session: Mutex<Option<Result<Arc<crate::session::Session>, String>>>,
    warnings_emitted: AtomicBool,
    errors: Mutex<Vec<String>>,
    fail_code: Mutex<Option<i32>>,
    /// Whether the workspace has a `MODULE.bazel`, looked up once: every repository-mapping query
    /// asks, and a resolver lives for one command.
    has_module_file: std::sync::OnceLock<bool>,
    /// The install base in effect on the thread that built the resolver (the command thread). The
    /// session may open lazily on a Skyframe worker, which does not inherit the thread-scoped
    /// value, so it is re-applied around `Session::open`.
    install_base: Option<std::path::PathBuf>,
}

impl LazyBzlmodResolver {
    fn module_file_exists(&self) -> bool {
        *self
            .has_module_file
            .get_or_init(|| self.cfg.workspace.join("MODULE.bazel").exists())
    }

    pub fn new(cfg: crate::session::BzlmodConfig) -> Self {
        Self {
            cfg,
            session: Mutex::new(None),
            warnings_emitted: AtomicBool::new(false),
            errors: Mutex::new(vec![]),
            fail_code: Mutex::new(None),
            has_module_file: std::sync::OnceLock::new(),
            install_base: crate::session::install_base(),
        }
    }

    pub(crate) fn from_cached(
        cfg: crate::session::BzlmodConfig,
        session: Arc<crate::session::Session>,
    ) -> Self {
        Self {
            cfg,
            session: Mutex::new(Some(Ok(session))),
            warnings_emitted: AtomicBool::new(false),
            errors: Mutex::new(vec![]),
            fail_code: Mutex::new(None),
            has_module_file: std::sync::OnceLock::new(),
            install_base: crate::session::install_base(),
        }
    }

    pub(crate) fn opened_session(&self) -> Option<Arc<crate::session::Session>> {
        self.session
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|r| r.as_ref().ok().cloned())
    }

    /// Eagerly resolves the module graph (Bazel computes the main repository mapping before
    /// loading anything). Returns the failure exit code if resolution failed; without a
    /// `MODULE.bazel` this is a no-op.
    pub fn open_now(&self) -> Result<(), i32> {
        if !self.module_file_exists() {
            return Ok(());
        }
        let _ = self.session();
        match *self.fail_code.lock().unwrap() {
            Some(c) => Err(c),
            None => Ok(()),
        }
    }

    fn session(&self) -> Option<Arc<crate::session::Session>> {
        let mut g = self.session.lock().unwrap();
        if g.is_none() {
            let _ib = self
                .install_base
                .as_deref()
                .map(|p| crate::session::scoped_install_base(Some(p)));
            *g = Some(match crate::session::Session::open(self.cfg.clone()) {
                Ok(s) => Ok(Arc::new(s)),
                Err(e) => {
                    *self.fail_code.lock().unwrap() = Some(e.exit_code);
                    let mut es = self.errors.lock().unwrap();
                    for w in &e.warnings {
                        es.push(if w.starts_with("ERROR:") {
                            w.clone()
                        } else {
                            format!("WARNING: {w}")
                        });
                    }
                    es.push(format!("ERROR: {}", e.message));
                    Err(e.message)
                }
            });
        }
        let session = g.as_ref().and_then(|r| r.as_ref().ok().cloned());
        if let Some(s) = &session {
            if !self.warnings_emitted.swap(true, Ordering::SeqCst) && !s.warnings.is_empty() {
                let mut e = self.errors.lock().unwrap();
                for w in &s.warnings {
                    e.push(format!("WARNING: {w}"));
                }
            }
        }
        session
    }

    /// Messages (warnings, fetch progress, errors) produced so far; drains the buffer.
    pub fn take_messages(&self) -> Vec<String> {
        let mut out: Vec<String> = std::mem::take(&mut *self.errors.lock().unwrap());
        if let Some(Ok(s)) = self.session.lock().unwrap().as_ref() {
            out.extend(s.rt.take_log());
        }
        out
    }

    /// Writes `MODULE.bazel.lock` if a session was opened.
    pub fn finish(&self) {
        if let Some(Ok(s)) = self.session.lock().unwrap().as_ref() {
            if let Err(e) = s.finish() {
                self.errors.lock().unwrap().push(format!("WARNING: {e}"));
            }
        }
    }
}

impl RepoResolver for LazyBzlmodResolver {
    fn repo_root(&self, repo: &RepositoryName) -> Option<PathFragment> {
        self.resolve_repo_root(repo).ok()
    }

    fn resolve_repo_root(
        &self,
        repo: &RepositoryName,
    ) -> Result<PathFragment, zel_packages::lookup::RepoRootError> {
        if !repo.is_visible() {
            return Err(zel_packages::lookup::RepoRootError::NotFound);
        }
        if repo.is_main() || repo.name() == "_main" {
            return Ok(PathFragment::create(
                &self.cfg.workspace.display().to_string(),
            ));
        }
        let Some(s) = self.session() else {
            return Err(zel_packages::lookup::RepoRootError::NotFound);
        };
        match s.rt.fetch_repo_detailed(repo.name()) {
            Ok(dir) => Ok(PathFragment::create(&dir.display().to_string())),
            Err(crate::fetch::FetchRepoError::NotDefined(_)) => {
                Err(zel_packages::lookup::RepoRootError::NotFound)
            }
            Err(crate::fetch::FetchRepoError::ModuleExtension(e)) => {
                self.errors
                    .lock()
                    .unwrap()
                    .push(zel_packages::lookup::format_repo_fetch_error(&e));
                Err(zel_packages::lookup::RepoRootError::FetchFailed(
                    zel_packages::lookup::RepoFetchError::module_extension(e),
                ))
            }
            Err(crate::fetch::FetchRepoError::RepoRule(e)) => {
                self.errors
                    .lock()
                    .unwrap()
                    .push(zel_packages::lookup::format_repo_fetch_error(&e));
                Err(zel_packages::lookup::RepoRootError::FetchFailed(
                    zel_packages::lookup::RepoFetchError::repo_rule(e),
                ))
            }
        }
    }

    fn prefetch_repo(&self, repo: &RepositoryName) {
        if repo.is_visible() && !repo.is_main() && repo.name() != "_main" {
            if let Some(s) = self.session() {
                let _ = s.rt.fetch_repo_detailed(repo.name());
            }
        }
    }

    fn can_prefetch_concurrently(&self) -> bool {
        self.session()
            .is_none_or(|s| !s.rt.current_thread_holds_fetch_claim())
    }

    fn mapping(&self, owner: &RepositoryName) -> RepositoryMapping {
        // Only consult Bzlmod when a MODULE.bazel exists, to keep plain workspaces untouched.
        if !self.module_file_exists() {
            return RepositoryMapping::always_fallback();
        }
        let Some(s) = self.session() else {
            return RepositoryMapping::always_fallback();
        };
        s.rt.repo_mapping_for_owner(owner)
    }

    fn module_name_and_version(&self, repo: &RepositoryName) -> Option<(String, String)> {
        if !self.module_file_exists() {
            return None;
        }
        self.session()?.rt.module_name_and_version_of(repo.name())
    }

    fn root_module_repo_name(&self) -> Option<String> {
        if !self.module_file_exists() {
            return None;
        }
        self.session()?.rt.root_module_repo_name()
    }

    fn autoload_module_repo(&self, module_name: &str, repo_name: &str) -> Option<RepositoryName> {
        if !self.module_file_exists() {
            return None;
        }
        let s = self.session()?;
        autoload_module_repo_for_resolution(self, &s.rt.resolution, module_name, repo_name)
    }
}

struct CachedBzlmodSession {
    session: Arc<crate::session::Session>,
    watched_files: Vec<(PathBuf, FileStamp)>,
}

/// The files whose change ends the cached session, stamped. A file that still has the size and
/// (old enough) modification time of its stamp in `previous` keeps that stamp instead of being read
/// and hashed again, which matters for a large lockfile on every command.
fn collect_watched_files(
    cfg: &crate::session::BzlmodConfig,
    resolution: &crate::resolve::Resolution,
    previous: &[(PathBuf, FileStamp)],
) -> Vec<(PathBuf, FileStamp)> {
    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
    for name in ["MODULE.bazel", "REPO.bazel", "WORKSPACE", "WORKSPACE.bazel"] {
        paths.insert(cfg.workspace.join(name));
    }
    for p in &resolution.root_module_file_paths {
        paths.insert(p.clone());
    }
    if cfg.lockfile_mode != LockfileMode::Off {
        paths.insert(cfg.workspace.join("MODULE.bazel.lock"));
        paths.insert(cfg.output_base.join("MODULE.bazel.lock"));
    }
    let watch_override_dir = |paths: &mut BTreeSet<PathBuf>, dir: &Path| {
        let abs = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            cfg.workspace.join(dir)
        };
        for name in ["MODULE.bazel", "REPO.bazel", "WORKSPACE", "WORKSPACE.bazel"] {
            paths.insert(abs.join(name));
        }
    };
    for ov in resolution.overrides.values() {
        if let ModuleOverride::NonRegistry(spec) = ov {
            if spec.rule_name == "local_repository" {
                if let Some((_, AttrVal::Str(p))) = spec.attrs.iter().find(|(k, _)| k == "path") {
                    watch_override_dir(&mut paths, Path::new(p));
                }
            }
        }
    }
    for (_, p) in &cfg.override_modules {
        watch_override_dir(&mut paths, Path::new(p));
    }
    for (_, p) in &cfg.inject_modules {
        watch_override_dir(&mut paths, Path::new(p));
    }
    for (_, p) in &cfg.inject_repositories {
        watch_override_dir(&mut paths, Path::new(p));
    }
    for p in cfg.override_repository.values() {
        watch_override_dir(&mut paths, p);
    }
    if let Some(v) = &cfg.vendor_dir {
        paths.insert(v.join("VENDOR.bazel"));
    }
    let previous: std::collections::HashMap<&Path, &FileStamp> =
        previous.iter().map(|(p, s)| (p.as_path(), s)).collect();
    paths
        .into_iter()
        .map(|p| {
            let stamp = match previous.get(p.as_path()) {
                Some(prev) => FileStamp::capture_reusing(&p, prev),
                None => FileStamp::capture(&p),
            };
            (p, stamp)
        })
        .collect()
}

/// Per-runtime owner of the external repository resolver of the running command: the slot read
/// by package loading plus the concrete [`LazyBzlmodResolver`] (for registrations / lockfile).
#[derive(Clone, Default)]
pub struct CommandResolver {
    slot: zel_packages::lookup::RepoResolverSlot,
    installed: Arc<Mutex<Option<Arc<LazyBzlmodResolver>>>>,
    cached: Arc<Mutex<Option<CachedBzlmodSession>>>,
    /// Last config observed in a workspace without `MODULE.bazel`, so warm commands in plain
    /// workspaces know Bzlmod state did not change.
    last_no_module_cfg: Arc<Mutex<Option<crate::session::BzlmodConfig>>>,
    invalidated_this_command: Arc<AtomicBool>,
    /// Why the last [`install_for_command`](Self::install_for_command) could not reuse the
    /// cached Bzlmod session (empty when it did).
    invalidation_reason: Arc<Mutex<String>>,
}

impl CommandResolver {
    pub fn new() -> Self {
        Self::default()
    }

    /// The slot to hand to the Skyframe executor.
    pub fn slot(&self) -> zel_packages::lookup::RepoResolverSlot {
        self.slot.clone()
    }

    /// Discards any cached Bzlmod session (e.g. on `clean`, `mod`/`fetch`/`vendor`, or
    /// `--nokeep_state_after_build`).
    pub fn invalidate_cache(&self) {
        *self.cached.lock().unwrap() = None;
        *self.last_no_module_cfg.lock().unwrap() = None;
        self.invalidated_this_command.store(true, Ordering::SeqCst);
        self.set_reason("cached Bzlmod session was discarded explicitly (clean/mod/fetch/vendor or --nokeep_state_after_build)");
    }

    /// Whether the current command reopened the Bzlmod session or evicted any cached
    /// repository / module extension result.
    pub fn was_invalidated_this_command(&self) -> bool {
        self.invalidated_this_command.load(Ordering::SeqCst)
    }

    /// The condition that made the current command drop the cached Bzlmod session or evict
    /// cached repositories (empty if nothing was invalidated).
    pub fn invalidation_reason(&self) -> String {
        self.invalidation_reason.lock().unwrap().clone()
    }

    fn set_reason(&self, why: impl Into<String>) {
        *self.invalidation_reason.lock().unwrap() = why.into();
    }

    /// Installs a [`LazyBzlmodResolver`] as the external repository resolver for `command`
    /// (parsing the command's options for registries, overrides, lockfile mode, ...).
    /// Parse failures leave the resolver uninstalled (the command reports its own option errors).
    pub fn install_for_command(
        &self,
        command: &str,
        args: &[String],
        workspace: &std::path::Path,
        output_base: &std::path::Path,
    ) {
        self.install_for_command_with_env(
            command,
            args,
            workspace,
            output_base,
            std::env::vars().collect(),
        )
    }

    /// Like [`install_for_command`](Self::install_for_command) with the command's client
    /// environment (`--client_env`), from which the repository environment is derived.
    pub fn install_for_command_with_env(
        &self,
        command: &str,
        args: &[String],
        workspace: &std::path::Path,
        output_base: &std::path::Path,
        client_env: std::collections::BTreeMap<String, String>,
    ) {
        let parsed_cfg = (|| {
            let parsed =
                zel_options::ParsedCommandOptions::parse_for_command(command, args).ok()?;
            let mut cfg = crate::session::BzlmodConfig::from_parsed(
                &parsed,
                workspace,
                output_base,
                client_env,
            )
            .ok()?;
            // Build/query/... compute the main repository mapping first: registry I/O failures
            // there are EXTERNAL_DEPS errors (32), not the internal error `mod` reports.
            cfg.main_mapping_errors = true;
            Some(cfg)
        })();
        self.invalidated_this_command.store(false, Ordering::SeqCst);
        // Idle repo contents cache GC follows the options of the latest command, whether or not
        // it opens a module session.
        crate::repo_contents_cache::register_idle_gc(
            output_base,
            parsed_cfg
                .as_ref()
                .and_then(crate::session::BzlmodConfig::idle_gc_config),
        );
        self.set_reason("");
        let installed = parsed_cfg.map(|cfg| {
            let has_module_file = cfg.workspace.join("MODULE.bazel").exists();
            let cacheable = !cfg.force && cfg.lockfile_mode != LockfileMode::Refresh;
            let mut cached_guard = self.cached.lock().unwrap();
            let why: String;
            if !cacheable {
                why =
                    "--force or --lockfile_mode=refresh disables reusing the Bzlmod session".into();
            } else if let Some(entry) = cached_guard.as_ref() {
                if let Some(diff) = entry.session.cfg.reuse_mismatch(&cfg) {
                    why = format!("Bzlmod options changed since the previous command: {diff}");
                } else if let Some((p, _)) = entry.watched_files.iter().find(|(p, s)| !s.matches(p))
                {
                    why = format!("watched file changed: {}", p.display());
                } else {
                    // The command's environment replaces the session's: only the variables that
                    // repository rules / extensions recorded as inputs can make them stale.
                    entry.session.rt.set_client_env(cfg.client_env.clone());
                    match entry.session.rt.revalidate_for_command() {
                        RevalidateOutcome::Unchanged => {
                            *self.last_no_module_cfg.lock().unwrap() =
                                (!has_module_file).then(|| cfg.clone());
                            self.invalidated_this_command.store(false, Ordering::SeqCst);
                            return Arc::new(LazyBzlmodResolver::from_cached(
                                cfg,
                                Arc::clone(&entry.session),
                            ));
                        }
                        RevalidateOutcome::PartialInvalidation(r) => {
                            *self.last_no_module_cfg.lock().unwrap() =
                                (!has_module_file).then(|| cfg.clone());
                            self.invalidated_this_command.store(true, Ordering::SeqCst);
                            self.set_reason(r);
                            return Arc::new(LazyBzlmodResolver::from_cached(
                                cfg,
                                Arc::clone(&entry.session),
                            ));
                        }
                        RevalidateOutcome::MustReopen(r) => why = r,
                    }
                }
            } else {
                why = "no cached Bzlmod session (first command of this server or it was discarded)"
                    .into();
            }
            let had_cached = cached_guard.take().is_some();
            if !has_module_file {
                let mut prev = self.last_no_module_cfg.lock().unwrap();
                let unchanged = !had_cached
                    && prev
                        .as_ref()
                        .is_some_and(|prev_cfg| prev_cfg.matches_for_reuse(&cfg));
                let plain_reason = if unchanged {
                    String::new()
                } else if had_cached {
                    "a Bzlmod session was cached for this workspace before MODULE.bazel disappeared"
                        .to_string()
                } else {
                    match prev.as_ref() {
                        None => "first command in a workspace without MODULE.bazel".to_string(),
                        Some(prev_cfg) => format!(
                            "Bzlmod options changed since the previous command: {}",
                            prev_cfg.reuse_mismatch(&cfg).unwrap_or_default()
                        ),
                    }
                };
                *prev = Some(cfg.clone());
                self.invalidated_this_command
                    .store(!unchanged, Ordering::SeqCst);
                if !unchanged {
                    self.set_reason(format!("workspace without MODULE.bazel: {plain_reason}"));
                }
                return Arc::new(LazyBzlmodResolver::new(cfg));
            }
            *self.last_no_module_cfg.lock().unwrap() = None;
            self.invalidated_this_command.store(true, Ordering::SeqCst);
            self.set_reason(why);
            Arc::new(LazyBzlmodResolver::new(cfg))
        });
        match installed {
            Some(r) => {
                self.slot.set(Some(r.clone()));
                *self.installed.lock().unwrap() = Some(r);
            }
            None => {
                self.slot.set(None);
                *self.installed.lock().unwrap() = None;
            }
        }
    }

    /// Registrations of the module graph of the installed resolver (`None` without MODULE.bazel).
    pub fn registrations(&self) -> Option<Registrations> {
        let r = self.installed.lock().unwrap().clone()?;
        r.registrations()
    }

    /// Eagerly opens the module graph of the installed resolver; `Err(exit_code)` on failure
    /// (messages are then available through [`take_messages`](Self::take_messages)).
    pub fn open_now(&self) -> Result<(), i32> {
        let r = self.installed.lock().unwrap().clone();
        match r {
            Some(r) => r.open_now(),
            None => Ok(()),
        }
    }

    /// Whether the installed resolver has encountered any errors so far.
    pub fn has_errors(&self) -> bool {
        let g = self.installed.lock().unwrap();
        if let Some(r) = g.as_ref() {
            !r.errors.lock().unwrap().is_empty()
        } else {
            false
        }
    }

    /// Returns and drains pending messages from the installed resolver.
    pub fn take_messages(&self) -> Vec<String> {
        let g = self.installed.lock().unwrap();
        if let Some(r) = g.as_ref() {
            r.take_messages()
        } else {
            vec![]
        }
    }

    /// Finishes the installed resolver (writes the lockfile) and returns pending messages for stderr.
    pub fn finish(&self) -> Vec<String> {
        let r = self.installed.lock().unwrap().take();
        self.slot.set(None);
        match r {
            Some(r) => {
                r.finish();
                let msgs = r.take_messages();
                let cacheable = !r.cfg.force && r.cfg.lockfile_mode != LockfileMode::Refresh;
                if cacheable {
                    if let Some(session) = r.opened_session() {
                        let previous = self
                            .cached
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|c| c.watched_files.clone())
                            .unwrap_or_default();
                        let watched_files =
                            collect_watched_files(&r.cfg, &session.resolution, &previous);
                        *self.cached.lock().unwrap() = Some(CachedBzlmodSession {
                            session,
                            watched_files,
                        });
                    }
                }
                msgs
            }
            None => vec![],
        }
    }
}

/// Toolchain / execution-platform registrations of the module graph (canonical target patterns
/// in dependency-graph order, root module first) plus the canonical name of `@platforms`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registrations {
    pub toolchains: Vec<String>,
    pub execution_platforms: Vec<String>,
    pub platforms_repo: String,
    /// `MODULE.bazel` `flag_alias()` entries as `(alias, canonical label)` (`getFlagAliases`).
    pub flag_aliases: Vec<(String, String)>,
}

impl LazyBzlmodResolver {
    /// Opens the session (if needed) and returns the module graph's registrations.
    pub fn registrations(&self) -> Option<Registrations> {
        if !self.module_file_exists() {
            return None;
        }
        let s = self.session()?;
        let platforms_repo =
            s.rt.repo_mapping_of("bazel_tools")
                .get("platforms")
                .cloned()
                .or_else(|| s.rt.repo_mapping_of("").get("platforms").cloned())
                .unwrap_or_else(|| "platforms".to_string());
        Some(Registrations {
            toolchains: s.resolution.registered_toolchains(),
            execution_platforms: s.resolution.registered_execution_platforms(),
            platforms_repo,
            flag_aliases: s.resolution.flag_aliases(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::{base64_encode, sha256};
    use crate::registry::testutil::*;
    use crate::session::{BzlmodConfig, Session};
    use zel_cmdline::PackageIdentifier;
    use zel_packages::loader::{LoaderConfig, PackageLoader};
    use zel_vfs::{DigestHashFunction, LocalFileSystem};

    #[test]
    fn loads_external_package_through_bzlmod() {
        let base = tmpdir("resolver1");
        let src = base.join("a-src");
        write(
            &src,
            "a-1.0/MODULE.bazel",
            "module(name='a', version='1.0')\n",
        );
        write(
            &src,
            "a-1.0/BUILD.bazel",
            "filegroup(name = 'lib', srcs = ['x.txt'], visibility = ['//visibility:public'])\n",
        );
        write(&src, "a-1.0/x.txt", "x");
        write(
            &src,
            "a-1.0/defs.bzl",
            "def mk(name):\n    native.filegroup(name = name, srcs = [])\n",
        );
        let tgz = base.join("a.tar.gz");
        assert!(std::process::Command::new("tar")
            .args([
                "czf",
                tgz.to_str().unwrap(),
                "-C",
                src.to_str().unwrap(),
                "a-1.0"
            ])
            .status()
            .unwrap()
            .success());
        let integrity = format!(
            "sha256-{}",
            base64_encode(&sha256(&std::fs::read(&tgz).unwrap()))
        );
        let reg = base.join("registry");
        add_module(
            &reg,
            "a",
            "1.0",
            "module(name='a', version='1.0')\n",
            &format!(
                r#"{{"url":"{}","integrity":"{integrity}","strip_prefix":"a-1.0"}}"#,
                crate::file_url_for_path(&tgz)
            ),
        );
        let ws = base.join("ws");
        write(
            &ws,
            "MODULE.bazel",
            "module(name='root')\nbazel_dep(name='a', version='1.0', repo_name='my_a')\n",
        );
        write(&ws, "BUILD.bazel", "load('@my_a//:defs.bzl', 'mk')\nmk(name = 'made')\nfilegroup(name = 'g', srcs = ['@my_a//:lib'])\n");
        let parsed = zel_options::ParsedCommandOptions::parse_for_command(
            "build",
            &[format!("--registry={}", crate::file_url_for_path(&reg))],
        )
        .unwrap();
        let cfg =
            BzlmodConfig::from_parsed(&parsed, &ws, &base.join("ob"), std::env::vars().collect())
                .unwrap();
        let session = Session::open(cfg).unwrap_or_else(|e| panic!("{}", e.message));
        let resolver = Arc::new(BzlmodRepoResolver::new(session.rt));
        let fs = Arc::new(LocalFileSystem::new(DigestHashFunction::Sha256));
        let loader = PackageLoader::new(LoaderConfig::new(fs, resolver.clone()));
        let pkg = loader
            .load_package(&PackageIdentifier::create_in_main_repo("").unwrap())
            .unwrap_or_else(|e| {
                panic!(
                    "{e:?}; resolver errors: {:?}",
                    resolver.errors.lock().unwrap()
                )
            });
        assert!(!pkg.contains_errors, "{:?}", pkg.events);
        assert!(pkg.targets.contains_key("made"));
        let g = pkg.rules().find(|r| r.label.name() == "g").unwrap();
        assert!(format!("{:?}", g.srcs).contains("a+"), "{:?}", g.srcs);
        // Loading a package that lives in the external repo itself.
        let ext_pkg = loader
            .load_package(
                &PackageIdentifier::create(
                    RepositoryName::create_unvalidated("a+"),
                    PathFragment::empty(),
                )
                .unwrap(),
            )
            .unwrap_or_else(|e| {
                panic!(
                    "{e:?}; resolver errors: {:?}",
                    resolver.errors.lock().unwrap()
                )
            });
        assert!(ext_pkg.targets.contains_key("lib"));
        assert!(resolver.errors.lock().unwrap().is_empty());
    }

    #[test]
    fn concurrent_scoped_output_user_root_does_not_leak_into_external_package_load() {
        let base = tmpdir("resolver_isolated_user_root");
        let src = base.join("a-src");
        write(
            &src,
            "a-1.0/MODULE.bazel",
            "module(name='a', version='1.0')\n",
        );
        write(
            &src,
            "a-1.0/BUILD.bazel",
            "filegroup(name = 'lib', srcs = ['x.txt'], visibility = ['//visibility:public'])\n",
        );
        write(&src, "a-1.0/x.txt", "x");
        write(
            &src,
            "a-1.0/defs.bzl",
            "def mk(name):\n    native.filegroup(name = name, srcs = [])\n",
        );
        let tgz = base.join("a.tar.gz");
        assert!(std::process::Command::new("tar")
            .args([
                "czf",
                tgz.to_str().unwrap(),
                "-C",
                src.to_str().unwrap(),
                "a-1.0"
            ])
            .status()
            .unwrap()
            .success());
        let integrity = format!(
            "sha256-{}",
            base64_encode(&sha256(&std::fs::read(&tgz).unwrap()))
        );
        let reg = base.join("registry");
        add_module(
            &reg,
            "a",
            "1.0",
            "module(name='a', version='1.0')\n",
            &format!(
                r#"{{"url":"{}","integrity":"{integrity}","strip_prefix":"a-1.0"}}"#,
                crate::file_url_for_path(&tgz)
            ),
        );

        let barrier = Arc::new(std::sync::Barrier::new(5));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = Vec::new();

        for _ in 0..4 {
            let barrier = Arc::clone(&barrier);
            let done = Arc::clone(&done);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                while !done.load(std::sync::atomic::Ordering::Acquire) {
                    let _guard = crate::session::scoped_output_user_root(Some(
                        std::path::Path::new("/the/user/root"),
                    ));
                    assert_eq!(
                        crate::session::default_repository_cache(std::path::Path::new(
                            "/x/ob/hash"
                        )),
                        std::path::PathBuf::from("/the/user/root/cache/repos/v1")
                    );
                    std::thread::yield_now();
                }
            }));
        }

        barrier.wait();
        for iter in 0..4 {
            let ws = base.join(format!("ws-{iter}"));
            let ob = base.join(format!("ob-{iter}"));
            write(
                &ws,
                "MODULE.bazel",
                "module(name='root')\nbazel_dep(name='a', version='1.0', repo_name='my_a')\n",
            );
            write(
                &ws,
                "BUILD.bazel",
                "load('@my_a//:defs.bzl', 'mk')\nmk(name = 'made')\nfilegroup(name = 'g', srcs = ['@my_a//:lib'])\n",
            );
            let parsed = zel_options::ParsedCommandOptions::parse_for_command(
                "build",
                &[format!("--registry={}", crate::file_url_for_path(&reg))],
            )
            .unwrap();
            let cfg =
                BzlmodConfig::from_parsed(&parsed, &ws, &ob, std::env::vars().collect()).unwrap();
            assert_eq!(
                cfg.repository_cache.as_deref(),
                Some(base.join("cache/repos/v1").as_path())
            );
            assert_eq!(
                cfg.repo_contents_cache.as_deref(),
                Some(base.join("cache/repos/v1/contents").as_path())
            );
            let session = Session::open(cfg).unwrap_or_else(|e| panic!("{}", e.message));
            let resolver = Arc::new(BzlmodRepoResolver::new(session.rt));
            let fs = Arc::new(LocalFileSystem::new(DigestHashFunction::Sha256));
            let loader = PackageLoader::new(LoaderConfig::new(fs, resolver.clone()));
            let pkg = loader
                .load_package(&PackageIdentifier::create_in_main_repo("").unwrap())
                .unwrap_or_else(|e| {
                    panic!(
                        "{e:?}; resolver errors: {:?}",
                        resolver.errors.lock().unwrap()
                    )
                });
            assert!(!pkg.contains_errors, "{:?}", pkg.events);
            assert!(pkg.targets.contains_key("made"));
            assert!(resolver.errors.lock().unwrap().is_empty());
        }
        done.store(true, std::sync::atomic::Ordering::Release);
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn registrations_expose_module_toolchains_and_platforms_repo() {
        let base = tmpdir("regs1");
        let reg = base.join("registry");
        let ws = base.join("ws");
        write(
            &ws,
            "MODULE.bazel",
            "module(name='root')\nregister_toolchains('//tc:all', '//other:t')\nregister_execution_platforms('//plat:p')\n",
        );
        let parsed = zel_options::ParsedCommandOptions::parse_for_command(
            "build",
            &[format!("--registry={}", crate::file_url_for_path(&reg))],
        )
        .unwrap();
        let cfg =
            BzlmodConfig::from_parsed(&parsed, &ws, &base.join("ob"), std::env::vars().collect())
                .unwrap();
        let r = LazyBzlmodResolver::new(cfg);
        let regs = r.registrations().expect("registrations");
        // The root module's registrations come first; bazel_tools registers its own after them.
        assert_eq!(
            &regs.toolchains[..2],
            ["@@//tc:all".to_string(), "@@//other:t".to_string()]
        );
        assert_eq!(regs.execution_platforms, vec!["@@//plat:p".to_string()]);
        assert_eq!(regs.platforms_repo, "platforms");
    }

    #[test]
    fn autoload_module_repo_rejects_too_old_version_without_mapping_fallback() {
        let base = tmpdir("autoload-minver");
        let reg = base.join("registry");
        let old_pb_src = base.join("old_pb_src");
        let new_pb_src = base.join("new_pb_src");
        let old_android_src = base.join("old_android_src");
        let new_android_src = base.join("new_android_src");

        for (src, mod_name, ver) in [
            (&old_pb_src, "protobuf", "28.0"),
            (&new_pb_src, "protobuf", "29.0"),
            (&old_android_src, "rules_android", "0.6.0-rc1"),
            (&new_android_src, "rules_android", "0.6.0"),
        ] {
            write(
                src,
                "MODULE.bazel",
                &format!("module(name = '{mod_name}', version = '{ver}')\n"),
            );
            write(src, "BUILD.bazel", "");
        }

        let reg_add = |name: &str, versions: &[(&str, &std::path::Path)]| {
            let v_json: Vec<String> = versions.iter().map(|(v, _)| format!("\"{v}\"")).collect();
            write(
                &reg,
                &format!("modules/{name}/metadata.json"),
                &format!(
                    "{{\"versions\": [{}], \"yanked_versions\": {{}}}}",
                    v_json.join(", ")
                ),
            );
            for (v, src) in versions {
                write(
                    &reg,
                    &format!("modules/{name}/{v}/MODULE.bazel"),
                    &format!("module(name = '{name}', version = '{v}')\n"),
                );
                let source_json = crate::json::Json::Obj(vec![
                    ("type".to_string(), crate::json::Json::str("local_path")),
                    (
                        "path".to_string(),
                        crate::json::Json::str(zel_vfs::path_encoding::slash_separated(src)),
                    ),
                ])
                .to_compact();
                write(
                    &reg,
                    &format!("modules/{name}/{v}/source.json"),
                    &source_json,
                );
            }
        };
        write(&reg, "bazel_registry.json", "{}");
        reg_add("protobuf", &[("28.0", &old_pb_src), ("29.0", &new_pb_src)]);
        reg_add(
            "rules_android",
            &[("0.6.0-rc1", &old_android_src), ("0.6.0", &new_android_src)],
        );

        let open_resolvers = |label: &str, module_bazel: &str| {
            let ws = base.join(format!("ws_{label}"));
            let ob = base.join(format!("ob_{label}"));
            write(&ws, "MODULE.bazel", module_bazel);
            write(&ws, "BUILD.bazel", "");
            let parsed = zel_options::ParsedCommandOptions::parse_for_command(
                "build",
                &[format!("--registry={}", crate::file_url_for_path(&reg))],
            )
            .unwrap();
            let cfg =
                BzlmodConfig::from_parsed(&parsed, &ws, &ob, std::env::vars().collect()).unwrap();
            let session = Session::open(cfg.clone()).unwrap_or_else(|e| panic!("{}", e.message));
            let eager = BzlmodRepoResolver::new(session.rt);
            let lazy = LazyBzlmodResolver::new(cfg);
            (eager, lazy)
        };

        // Case 1: protobuf@28.0 (<= 29.0-rc1) and rules_android@0.6.0-rc1 (<= 0.6.0-rc1) are both
        // present in the Bzlmod graph AND visible in the main repo mapping; both resolvers must
        // return None (never falling back to main repo mapping).
        let (eager_old, lazy_old) = open_resolvers(
            "old",
            "module(name = 'root')\nbazel_dep(name = 'protobuf', version = '28.0', repo_name = 'com_google_protobuf')\nbazel_dep(name = 'rules_android', version = '0.6.0-rc1')\n",
        );
        // Sanity check: the main repo mapping DOES see com_google_protobuf and its root exists.
        let mapped_pb = eager_old
            .mapping(&RepositoryName::main())
            .get("com_google_protobuf");
        assert!(mapped_pb.is_visible());
        assert!(eager_old.repo_root(&mapped_pb).is_some());

        assert_eq!(
            eager_old.autoload_module_repo("protobuf", "com_google_protobuf"),
            None
        );
        assert_eq!(
            lazy_old.autoload_module_repo("protobuf", "com_google_protobuf"),
            None
        );
        assert_eq!(
            eager_old.autoload_module_repo("rules_android", "rules_android"),
            None
        );
        assert_eq!(
            lazy_old.autoload_module_repo("rules_android", "rules_android"),
            None
        );

        // Case 2: protobuf@29.0 (> 29.0-rc1) and rules_android@0.6.0 (> 0.6.0-rc1) resolve cleanly.
        let (eager_new, lazy_new) = open_resolvers(
            "new",
            "module(name = 'root')\nbazel_dep(name = 'protobuf', version = '29.0', repo_name = 'com_google_protobuf')\nbazel_dep(name = 'rules_android', version = '0.6.0')\n",
        );
        assert!(eager_new
            .autoload_module_repo("protobuf", "com_google_protobuf")
            .is_some());
        assert!(lazy_new
            .autoload_module_repo("protobuf", "com_google_protobuf")
            .is_some());
        assert!(eager_new
            .autoload_module_repo("rules_android", "rules_android")
            .is_some());
        assert!(lazy_new
            .autoload_module_repo("rules_android", "rules_android")
            .is_some());
    }
    #[test]
    fn module_name_and_version_report_the_module_of_a_repo() {
        let base = tmpdir("module-name-version");
        let reg = base.join("registry");
        let src = base.join("fmt_src");
        write(
            &src,
            "MODULE.bazel",
            "module(name = 'fmt', version = '12.2.1')\n",
        );
        write(&src, "BUILD.bazel", "");
        write(&reg, "bazel_registry.json", "{}");
        write(
            &reg,
            "modules/fmt/metadata.json",
            "{\"versions\": [\"12.2.1\"], \"yanked_versions\": {}}",
        );
        write(
            &reg,
            "modules/fmt/12.2.1/MODULE.bazel",
            "module(name = 'fmt', version = '12.2.1')\n",
        );
        let source_json = crate::json::Json::Obj(vec![
            ("type".to_string(), crate::json::Json::str("local_path")),
            (
                "path".to_string(),
                crate::json::Json::str(src.to_string_lossy().replace('\\', "/")),
            ),
        ])
        .to_compact();
        write(&reg, "modules/fmt/12.2.1/source.json", &source_json);
        let ws = base.join("ws");
        write(
            &ws,
            "MODULE.bazel",
            "module(name = 'root', version = '1.0')\nbazel_dep(name = 'fmt', version = '12.2.1')\n",
        );
        write(&ws, "BUILD.bazel", "");
        let parsed = zel_options::ParsedCommandOptions::parse_for_command(
            "build",
            &[format!("--registry={}", crate::file_url_for_path(&reg))],
        )
        .unwrap();
        let cfg =
            BzlmodConfig::from_parsed(&parsed, &ws, &base.join("ob"), std::env::vars().collect())
                .unwrap();
        let session = Session::open(cfg.clone()).unwrap_or_else(|e| panic!("{}", e.message));
        let fmt_repo = session
            .rt
            .resolution
            .canonical_repo_names
            .iter()
            .find(|(_, k)| k.name == "fmt")
            .map(|(c, _)| RepositoryName::create_unvalidated(c.clone()))
            .expect("fmt repo");
        let eager = BzlmodRepoResolver::new(session.rt);
        let lazy = LazyBzlmodResolver::new(cfg);
        for r in [&eager as &dyn RepoResolver, &lazy as &dyn RepoResolver] {
            // A module repo reports its own module; the main repo stands for the root module and
            // reports the version declared by its `module()` call.
            assert_eq!(
                r.module_name_and_version(&fmt_repo),
                Some(("fmt".to_string(), "12.2.1".to_string()))
            );
            assert_eq!(
                r.module_name_and_version(&RepositoryName::main()),
                Some(("root".to_string(), "1.0".to_string()))
            );
            // The root module's `repo_name` defaults to its name.
            assert_eq!(r.root_module_repo_name(), Some("root".to_string()));
        }
    }
}
