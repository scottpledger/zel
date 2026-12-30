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

//! Loading-phase glue for the command handlers: package loader construction, target pattern
//! resolution, `query` evaluation over loaded packages, and Bazel-format loading diagnostics.

use super::*;
use std::collections::BTreeSet;
use zel_cmdline::{RepositoryMapping, RepositoryName};
use zel_packages::{
    lookup::{EventKind, RepoResolver, RepoResolverSlot},
    LoaderConfig, PackageEvent, PackageLoader, PatternResolver, SimpleRepoResolver,
    Target as PkgTarget,
};

/// Delegates external repository lookups through the runtime's live [`RepoResolverSlot`] so a
/// reused [`zel_rules::TargetResolver`] always routes new lookups to the active command's
/// installed Bzlmod resolver.
struct SlotRepoResolver {
    slot: RepoResolverSlot,
    workspace_dir: PathFragment,
}

/// Resolves a `ThreadConverter`-style flag (`--loading_phase_threads`,
/// `--experimental_fsvc_threads`: an integer of at least 1, or `auto`/`HOST_CPUS`/`HOST_RAM`
/// with an optional `[-|*]<float>`) against the host. The options parser already rejected
/// invalid values, so a failure here falls back to `default`.
pub(crate) fn resolve_thread_flag(
    parsed: &ParsedCommandOptions,
    name: &str,
    default: &str,
) -> usize {
    use zel_util::resource_converter::IntegerSpec;
    let spec = IntegerSpec::THREADS_MIN1;
    let raw = crate::exec_phase::opt_last(parsed, name);
    raw.as_deref()
        .and_then(|v| spec.convert_detected(v).ok())
        .or_else(|| spec.convert_detected(default).ok())
        .map_or(1, |n| n.max(1) as usize)
}

impl RepoResolver for SlotRepoResolver {
    fn repo_root(&self, repo: &RepositoryName) -> Option<PathFragment> {
        if let Some(r) = self.slot.get() {
            return r.repo_root(repo);
        }
        if repo.is_main() || repo.name() == "_main" {
            return Some(self.workspace_dir.clone());
        }
        None
    }

    fn resolve_repo_root(
        &self,
        repo: &RepositoryName,
    ) -> Result<PathFragment, zel_packages::lookup::RepoRootError> {
        if let Some(r) = self.slot.get() {
            return r.resolve_repo_root(repo);
        }
        self.repo_root(repo)
            .ok_or(zel_packages::lookup::RepoRootError::NotFound)
    }

    fn prefetch_repo(&self, repo: &RepositoryName) {
        if let Some(r) = self.slot.get() {
            r.prefetch_repo(repo);
        }
    }

    fn can_prefetch_concurrently(&self) -> bool {
        self.slot
            .get()
            .is_none_or(|r| r.can_prefetch_concurrently())
    }

    fn mapping(&self, owner: &RepositoryName) -> RepositoryMapping {
        if let Some(r) = self.slot.get() {
            return r.mapping(owner);
        }
        RepositoryMapping::always_fallback()
    }

    fn module_name_and_version(&self, repo: &RepositoryName) -> Option<(String, String)> {
        self.slot.get()?.module_name_and_version(repo)
    }

    fn root_module_repo_name(&self) -> Option<String> {
        self.slot.get()?.root_module_repo_name()
    }

    fn autoload_module_repo(&self, module_name: &str, repo_name: &str) -> Option<RepositoryName> {
        if let Some(r) = self.slot.get() {
            return r.autoload_module_repo(module_name, repo_name);
        }
        None
    }
}

/// Flattens a (possibly repeated, comma-separated) list option into strings.
/// Stale `.bzl` reloads after which the shared loader caches are dropped.
const MAX_STALE_BZL_RELOADS: u64 = 512;
/// Shared cache sets kept, one per loading signature and resolver key.
const MAX_SHARED_CACHE_SETS: usize = 4;

pub(crate) fn opt_list(parsed: &ParsedCommandOptions, name: &str) -> Vec<String> {
    fn collect(v: &zel_options::OptionValue, out: &mut Vec<String>) {
        match v {
            zel_options::OptionValue::List(l) => l.iter().for_each(|x| collect(x, out)),
            zel_options::OptionValue::String(s) | zel_options::OptionValue::Label(s) => out.extend(
                s.split(',')
                    .filter(|p| !p.is_empty())
                    .map(std::string::ToString::to_string),
            ),
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Some(d) = parsed.parsed_options.get(name) {
        collect(&d.value, &mut out);
        if out.is_empty() {
            for rv in &d.raw_values {
                out.extend(
                    rv.split(',')
                        .filter(|p| !p.is_empty())
                        .map(std::string::ToString::to_string),
                );
            }
        }
    }
    out
}

impl ServerRuntime {
    /// The client's working directory relative to the workspace root (from `--client_cwd`).
    pub(crate) fn command_relative_dir(&self, parsed: &ParsedCommandOptions) -> PathFragment {
        match zel_options::typed::client_cwd(parsed) {
            Some(cwd) => {
                let pf = PathFragment::create(cwd);
                if pf.is_absolute() {
                    pf.relative_to(&self.dirs.workspace_dir)
                        .unwrap_or_else(|_| PathFragment::empty())
                } else {
                    pf
                }
            }
            _ => PathFragment::empty(),
        }
    }

    /// The client's working directory as a host path (used to resolve `--target_pattern_file`).
    pub(crate) fn command_cwd(&self, parsed: &ParsedCommandOptions) -> std::path::PathBuf {
        match zel_options::typed::client_cwd(parsed) {
            Some(cwd) => {
                let pf = PathFragment::create(cwd);
                if pf.is_absolute() || !self.in_workspace() {
                    std::path::PathBuf::from(pf.path_string())
                } else {
                    std::path::PathBuf::from(
                        self.dirs.workspace_dir.get_relative(&pf).path_string(),
                    )
                }
            }
            _ => {
                if self.in_workspace() {
                    std::path::PathBuf::from(self.dirs.workspace_dir.path_string())
                } else {
                    std::env::current_dir().unwrap_or_else(|_| {
                        std::path::PathBuf::from(self.dirs.workspace_dir.path_string())
                    })
                }
            }
        }
    }

    /// Builds a [`PackageLoader`] for one command invocation.
    pub(crate) fn make_loader(&self, parsed: &ParsedCommandOptions) -> Arc<PackageLoader> {
        // Bzlmod-aware resolver (installed per command by `CommandResolver::install_for_command`):
        // fetches external repos on demand and applies canonical repo mappings. Delegate through
        // the live slot so a reused `TargetResolver`'s loader always resolves through the active
        // command's Bzlmod resolver, and skip scanning `output_base/external` when Bzlmod is active.
        // Part of the key under which `.bzl` caches are shared: cached modules are bound to the
        // repository mapping they were evaluated under.
        let mut resolver_key = String::from("bzlmod");
        let repo_resolver: Arc<dyn zel_packages::lookup::RepoResolver> =
            if self.repo_resolver.slot().get().is_some() {
                Arc::new(SlotRepoResolver {
                    slot: self.repo_resolver.slot(),
                    workspace_dir: self.dirs.workspace_dir.clone(),
                })
            } else {
                let mut resolver = SimpleRepoResolver::new(self.dirs.workspace_dir.clone());
                // External repositories materialized under `<output_base>/external/<canonical name>`.
                let ext = self.dirs.output_base.get_relative_str("external");
                if let Ok(entries) = self.fs.readdir(&ext) {
                    for e in entries {
                        if e.name.starts_with('@') || e.name.starts_with('.') {
                            continue;
                        }
                        let root = ext.get_relative_str(&e.name);
                        if !self
                            .fs
                            .stat(&root, true)
                            .map(|s| s.is_directory)
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        if let Ok(canonical) = RepositoryName::create(&e.name) {
                            let apparent = e
                                .name
                                .split(['+', '~'])
                                .next()
                                .unwrap_or(&e.name)
                                .to_string();
                            resolver.external.insert(e.name.clone(), root);
                            resolver.apparent.entry(apparent).or_insert(canonical);
                        }
                    }
                }
                // --override_repository=<name>=<path>
                for o in opt_list(parsed, "override_repository") {
                    if let Some((name, path)) = o.split_once('=') {
                        if let Ok(canonical) = RepositoryName::create(name) {
                            let p = PathFragment::create(path);
                            let p = if p.is_absolute() {
                                p
                            } else {
                                self.dirs.workspace_dir.get_relative(&p)
                            };
                            resolver.external.insert(name.to_string(), p);
                            resolver.apparent.insert(name.to_string(), canonical);
                        }
                    }
                }
                let mut ext: Vec<String> = resolver
                    .external
                    .iter()
                    .map(|(k, v)| format!("{k}={}", v.path_string()))
                    .collect();
                ext.sort();
                let mut app: Vec<String> = resolver
                    .apparent
                    .iter()
                    .map(|(k, v)| format!("{k}={}", v.name()))
                    .collect();
                app.sort();
                resolver_key = format!("workspace:{ext:?}:{app:?}");
                Arc::new(resolver)
            };
        // Package loading is memoized in the persistent Skyframe graph: the loader reads through
        // the recording file system (so every observed file/directory becomes a dependency) and
        // `load_package` is served by `PACKAGE_LOAD` nodes across commands.
        let mut cfg = LoaderConfig::new(self.skyframe.recording_fs(), repo_resolver);
        cfg.package_cache = Some(self.skyframe.package_cache());
        let package_path = parsed
            .parsed_options
            .get("package_path")
            .and_then(|d| d.raw_values.last())
            .map(String::as_str);
        cfg.lookup.package_roots = package_path_roots(package_path, &self.dirs.workspace_dir);
        cfg.lookup.execroot = Some(self.dirs.execroot());
        cfg.lazy_macro_expansion_packages =
            opt_list(parsed, "experimental_lazy_macro_expansion_packages");
        let mut deleted = BTreeSet::new();
        for d in opt_list(parsed, "deleted_packages") {
            let d = if d.starts_with('@') || d.starts_with("//") {
                d
            } else {
                format!("//{d}")
            };
            let mapping = cfg.lookup.resolver.mapping(&RepositoryName::main());
            if let Ok(label) =
                zel_cmdline::Label::parse_with_repo_mapping(&format!("{d}:__pkg__"), &mapping)
            {
                let id = label.package_identifier().clone();
                deleted.insert(id);
            }
        }
        self.skyframe.set_deleted_packages(deleted.clone());
        cfg.lookup.deleted_packages = deleted;
        let type_opts = zel_options::typed::StarlarkTypeOptions::from_parsed(parsed);
        cfg.semantics.experimental_starlark_type_syntax = type_opts.type_syntax;
        cfg.semantics.experimental_starlark_type_checking = if type_opts.type_checking {
            "on".to_string()
        } else {
            "off".to_string()
        };
        cfg.semantics.incompatible_no_implicit_file_export = type_opts.no_implicit_file_export;
        let max_steps = parsed
            .parsed_options
            .get("max_computation_steps")
            .and_then(|d| d.value.as_long())
            .unwrap_or(0);
        // Bazel disables the limit for non-positive values.
        cfg.semantics.max_computation_steps = u64::try_from(max_steps).unwrap_or(0);
        cfg.semantics.nested_set_depth_limit =
            parsed.get_int("nested_set_depth_limit").unwrap_or(3500);
        // `BuildLanguageOptions`: `--internal_starlark_flag_test_canary` sets
        // `StarlarkSemantics.PRINT_TEST_MARKER`.
        cfg.semantics.print_test_marker = parsed
            .get_bool("internal_starlark_flag_test_canary")
            .unwrap_or(false);
        cfg.semantics.internal_starlark_utf_8_byte_strings = parsed
            .get_bool("internal_starlark_utf_8_byte_strings")
            .unwrap_or(true);
        let builtins_path = parsed
            .get_str("experimental_builtins_bzl_path")
            .unwrap_or("%bundled%");
        cfg.semantics.experimental_builtins_bzl_path = match builtins_path {
            "" | "%bundled%" => builtins_path.to_string(),
            "%workspace%" => self
                .dirs
                .workspace_dir
                .get_relative_str("src/main/starlark/builtins_bzl")
                .path_string()
                .to_string(),
            path => {
                let path = PathFragment::create(path);
                if path.is_absolute() {
                    path
                } else {
                    self.dirs.workspace_dir.get_relative(&path)
                }
                .path_string()
                .to_string()
            }
        };
        cfg.semantics.experimental_builtins_injection_override =
            opt_list(parsed, "experimental_builtins_injection_override");
        cfg.semantics.incompatible_enforce_starlark_utf8 = parsed
            .get_str("incompatible_enforce_starlark_utf8")
            .and_then(zel_starlark::Utf8EnforcementMode::parse)
            .unwrap_or_default();
        if parsed.get_str("default_visibility") == Some("public") {
            cfg.default_visibility = Some(vec![zel_cmdline::Label::parse_canonical(
                "//visibility:public",
            )
            .unwrap()]);
        }
        cfg.allow_empty_glob = !parsed
            .get_bool("incompatible_disallow_empty_glob")
            .unwrap_or(true);
        cfg.sibling_repository_layout = parsed
            .get_bool("experimental_sibling_repository_layout")
            .unwrap_or(false);
        cfg.incompatible_enable_deprecated_label_apis = parsed
            .get_bool("incompatible_enable_deprecated_label_apis")
            .unwrap_or(true);
        cfg.incompatible_stop_exporting_language_modules = parsed
            .get_bool("incompatible_stop_exporting_language_modules")
            .unwrap_or(false);
        cfg.incompatible_enable_proto_toolchain_resolution = parsed
            .get_bool("incompatible_enable_proto_toolchain_resolution")
            .unwrap_or(true);
        cfg.experimental_rule_extension_api = parsed
            .get_bool("experimental_rule_extension_api")
            .unwrap_or(true);
        cfg.experimental_dormant_deps = parsed
            .get_bool("experimental_dormant_deps")
            .unwrap_or(false);
        cfg.incompatible_no_attr_license = parsed
            .get_bool("incompatible_no_attr_license")
            .unwrap_or(true);
        cfg.incompatible_enforce_config_setting_visibility = parsed
            .get_bool("incompatible_enforce_config_setting_visibility")
            .unwrap_or(true);
        cfg.incompatible_config_setting_private_default_visibility = parsed
            .get_bool("incompatible_config_setting_private_default_visibility")
            .unwrap_or(false);
        cfg.experimental_bzl_visibility = parsed
            .get_bool("experimental_bzl_visibility")
            .unwrap_or(true);
        cfg.check_bzl_visibility = parsed.get_bool("check_bzl_visibility").unwrap_or(true);
        cfg.experimental_enable_scl_dialect = parsed
            .get_bool("experimental_enable_scl_dialect")
            .unwrap_or(true);
        cfg.incompatible_use_cc_configure_from_rules_cc = parsed
            .get_bool("incompatible_use_cc_configure_from_rules_cc")
            .unwrap_or(false);
        cfg.incompatible_disable_transitions_on =
            opt_list(parsed, "incompatible_disable_transitions_on");
        cfg.incompatible_autoload_externally = opt_list(parsed, "incompatible_autoload_externally");
        cfg.incompatible_disable_autoloads_in_main_repo = parsed
            .get_bool("incompatible_disable_autoloads_in_main_repo")
            .unwrap_or(true);
        cfg.repositories_without_autoloads = opt_list(parsed, "repositories_without_autoloads");
        let mut sig_parts: Vec<String> = vec![
            format!(
                "type_syntax={}",
                cfg.semantics.experimental_starlark_type_syntax
            ),
            format!(
                "type_checking={}",
                cfg.semantics.experimental_starlark_type_checking
            ),
            format!(
                "implicit_file_export={}",
                cfg.semantics.incompatible_no_implicit_file_export
            ),
            format!("max_steps={}", cfg.semantics.max_computation_steps),
            format!("depset_depth={}", cfg.semantics.nested_set_depth_limit),
            format!("print_test_marker={}", cfg.semantics.print_test_marker),
            format!(
                "builtins_path={}",
                cfg.semantics.experimental_builtins_bzl_path
            ),
            format!(
                "builtins_override={:?}",
                cfg.semantics.experimental_builtins_injection_override
            ),
            format!(
                "enforce_utf8={:?}",
                cfg.semantics.incompatible_enforce_starlark_utf8
            ),
            format!("default_visibility={:?}", cfg.default_visibility),
            format!("allow_empty_glob={}", cfg.allow_empty_glob),
            format!("sibling_repo={}", cfg.sibling_repository_layout),
            format!(
                "deprecated_label_apis={}",
                cfg.incompatible_enable_deprecated_label_apis
            ),
            format!("dormant_deps={}", cfg.experimental_dormant_deps),
            format!("rule_extension_api={}", cfg.experimental_rule_extension_api),
            format!(
                "stop_exporting_language_modules={}",
                cfg.incompatible_stop_exporting_language_modules
            ),
            format!(
                "proto_toolchain_resolution={}",
                cfg.incompatible_enable_proto_toolchain_resolution
            ),
            format!("no_attr_license={}", cfg.incompatible_no_attr_license),
            format!(
                "config_setting_visibility={}/{}",
                cfg.incompatible_enforce_config_setting_visibility,
                cfg.incompatible_config_setting_private_default_visibility
            ),
            format!(
                "bzl_vis={}/{}",
                cfg.experimental_bzl_visibility, cfg.check_bzl_visibility
            ),
            format!("scl={}", cfg.experimental_enable_scl_dialect),
            format!(
                "cc_conf={}",
                cfg.incompatible_use_cc_configure_from_rules_cc
            ),
            format!(
                "disable_transitions_on={:?}",
                cfg.incompatible_disable_transitions_on
            ),
            format!(
                "autoload_externally={:?}",
                cfg.incompatible_autoload_externally
            ),
            format!(
                "disable_autoloads_in_main_repo={}",
                cfg.incompatible_disable_autoloads_in_main_repo
            ),
            format!(
                "repos_without_autoloads={:?}",
                cfg.repositories_without_autoloads
            ),
            format!("deleted={:?}", cfg.lookup.deleted_packages),
            format!("package_roots={:?}", cfg.lookup.package_roots),
            format!(
                "lazy_macro_expansion_packages={:?}",
                cfg.lazy_macro_expansion_packages
            ),
        ];
        sig_parts.extend(
            opt_list(parsed, "override_repository")
                .into_iter()
                .map(|o| format!("override={o}")),
        );
        self.configure_watchfs(parsed);
        self.skyframe.set_package_load_threads(resolve_thread_flag(
            parsed,
            "loading_phase_threads",
            "auto",
        ));
        self.sync_skyframe(&sig_parts);
        // Bzlmod resolution inputs that are not part of the loading signature.
        use std::fmt::Write as _;
        let mut cache_key = resolver_key;
        for name in [
            "enable_bzlmod",
            "enable_workspace",
            "registry",
            "override_module",
            "inject_repository",
            "check_direct_dependencies",
            "ignore_dev_dependency",
            "lockfile_mode",
            "vendor_dir",
            "incompatible_use_plus_in_repo_names",
            "module_mirrors",
            "allow_yanked_versions",
        ] {
            let _ = write!(cache_key, "|{name}={:?}", opt_list(parsed, name));
        }
        // Builtins read from a custom path and autoloaded symbols are cached without
        // re-validating their source files, so those configurations keep per-loader state.
        let shareable = matches!(
            cfg.semantics.experimental_builtins_bzl_path.as_str(),
            "" | "%bundled%"
        ) && cfg.incompatible_autoload_externally.is_empty();
        let caches = if shareable {
            self.loader_caches_for(&cache_key)
        } else {
            Arc::new(zel_packages::LoaderCaches::default())
        };
        PackageLoader::with_caches(cfg, caches)
    }

    /// The `.bzl` evaluation caches shared by every loader built under the loading signature
    /// last synced into the graph (loading options plus `MODULE.bazel`/lockfile/`WORKSPACE`
    /// contents). They outlive the command, like Bazel's `BzlLoadValue` nodes; a signature
    /// change starts over. Modules are re-validated against their observed file digests when a
    /// new loader first uses them.
    fn loader_caches_for(&self, cache_key: &str) -> Arc<zel_packages::LoaderCaches> {
        let sig = self
            .synced_command
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, sig)| format!("{sig}|{cache_key}"))
            .unwrap_or_default();
        let mut slots = self.loader_caches.lock().unwrap();
        if let Some(i) = slots.iter().position(|(key, _)| *key == sig) {
            // Reloading changed modules leaves their old definitions in the registry; start over
            // once enough have piled up.
            if slots[i].1.stale_reloads() < MAX_STALE_BZL_RELOADS {
                return slots[i].1.clone();
            }
            slots.remove(i);
        }
        let caches = Arc::new(zel_packages::LoaderCaches::default());
        slots.push((sig, caches.clone()));
        // Commands that run without the Bzlmod resolver installed (`info`, `license`) use a
        // different key; keep a few so they do not evict the build caches.
        if slots.len() > MAX_SHARED_CACHE_SETS {
            slots.remove(0);
        }
        caches
    }

    /// Once per command: invalidate whatever changed on disk since the previous command and
    /// inject the loading options into the graph.
    pub(crate) fn sync_skyframe(&self, option_parts: &[String]) {
        let seq = self.command_seq.load(std::sync::atomic::Ordering::SeqCst);
        let sig = {
            let mut memo = self.signature_memo.lock().unwrap();
            match memo.as_ref() {
                Some((s, parts, sig)) if *s == seq && parts.as_slice() == option_parts => {
                    sig.clone()
                }
                _ => {
                    let sig = zel_skyframe::executor::loading_signature(
                        self.fs.as_ref(),
                        &self.dirs.workspace_dir,
                        option_parts,
                    );
                    *memo = Some((seq, option_parts.to_vec(), sig.clone()));
                    sig
                }
            }
        };
        let mut synced = self.synced_command.lock().unwrap();
        if synced.as_ref() == Some(&(seq, sig.clone())) {
            return;
        }
        let (report, any_changed) = self.skyframe.sync_and_detect_changes(&sig);
        if any_changed && !self.try_invalidate_changed_packages(&report) {
            self.invalidate_analysis_cache(format!(
                "changes detected during loading ({} modified keys via {}; {})",
                report.modified_keys,
                report.diff,
                report.change_causes.join(", ")
            ));
        }
        *self.last_sync_option_parts.lock().unwrap() = Some(option_parts.to_vec());
        *synced = Some((seq, sig));
    }

    /// When the only detected changes are edits of main-repository `BUILD` files or directory listings, forgets
    /// just those packages and the configured targets depending on them instead of the whole
    /// previous resolver (#825). Returns whether that was done.
    fn try_invalidate_changed_packages(&self, report: &zel_skyframe::executor::SyncReport) -> bool {
        use std::collections::HashSet;
        if !report.changed_keys_complete || report.changed_keys.is_empty() {
            return false;
        }
        let ws = self
            .dirs
            .workspace_dir
            .path_string()
            .trim_end_matches('/')
            .to_string();
        let mut pkgs: HashSet<zel_cmdline::PackageIdentifier> = HashSet::new();
        let mut bzl_changed = false;
        let mut forced: HashSet<zel_cmdline::PackageIdentifier> = HashSet::new();
        for k in &report.changed_keys {
            match k {
                zel_skyframe::SkyKey::FileState(rp) => {
                    let abs = rp.as_path();
                    let abs = abs.path_string();
                    let Some(rel) = abs.strip_prefix(&ws).and_then(|r| r.strip_prefix('/')) else {
                        return false;
                    };
                    let (dir, base) = rel.rsplit_once('/').unwrap_or(("", rel));
                    if base.ends_with(".bzl") {
                        // Handled through the packages that load it (below).
                        bzl_changed = true;
                        continue;
                    }
                    if base != "BUILD" && base != "BUILD.bazel" {
                        return false;
                    }
                    let Ok(id) = zel_cmdline::PackageIdentifier::create_in_main_repo(dir) else {
                        return false;
                    };
                    pkgs.insert(id);
                }
                // A directory listing changed, e.g. the convenience symlinks a build creates in
                // the workspace root. Only globs of the packages enclosing that directory can
                // observe it.
                zel_skyframe::SkyKey::DirectoryListingState(rp) => {
                    let abs = rp.as_path();
                    let abs = abs.path_string();
                    let rel = if abs == ws {
                        ""
                    } else if let Some(r) = abs.strip_prefix(&ws).and_then(|r| r.strip_prefix('/'))
                    {
                        r
                    } else {
                        return false;
                    };
                    let mut dir = String::new();
                    let comps = std::iter::once("").chain(rel.split('/').filter(|c| !c.is_empty()));
                    for comp in comps {
                        if !comp.is_empty() {
                            if !dir.is_empty() {
                                dir.push('/');
                            }
                            dir.push_str(comp);
                        }
                        let Ok(id) = zel_cmdline::PackageIdentifier::create_in_main_repo(&dir)
                        else {
                            return false;
                        };
                        pkgs.insert(id);
                    }
                }
                _ => return false,
            }
        }
        if bzl_changed {
            // An edited `.bzl` file dirties the packages that loaded it, directly or through other
            // `.bzl` files. Each is forgotten with everything analyzed from it even when it
            // evaluates to the same contents (a function body is not part of them); the rest of the
            // analysis state is kept.
            // Anything else that read the file (a repository rule or module extension, an action
            // input) needs the whole analysis state dropped.
            for d in &report.changed_dependents {
                match d {
                    zel_skyframe::SkyKey::PackageLoad(id)
                    | zel_skyframe::SkyKey::Package(id)
                    | zel_skyframe::SkyKey::PackagePiece(id, _) => {
                        pkgs.insert(id.clone());
                        forced.insert(id.clone());
                    }
                    zel_skyframe::SkyKey::FileState(_)
                    | zel_skyframe::SkyKey::File(_)
                    | zel_skyframe::SkyKey::DirectoryListingState(_)
                    | zel_skyframe::SkyKey::PackageLookup(_)
                    | zel_skyframe::SkyKey::ContainingPackageLookup(_)
                    | zel_skyframe::SkyKey::PackageError(_)
                    | zel_skyframe::SkyKey::PackageErrorMessage(_) => {}
                    other => {
                        self.analysis_invalidation_reasons
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(format!("a changed .bzl file is read by {other:?}"));
                        return false;
                    }
                }
            }
        }
        let Some(resolver) = self.last_resolver.lock().unwrap().clone() else {
            return false;
        };
        let Some(inv) = resolver.invalidate_packages_forced(&pkgs, &forced, bzl_changed) else {
            return false;
        };
        {
            let mut counts = self
                .rule_action_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut aspect_counts = self
                .aspect_action_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (label, checksum) in &inv.dirtied_targets {
                let k = format!("{label}@{checksum}");
                counts.remove(&k);
                aspect_counts.retain(|key, _| !key.starts_with(&k));
            }
        }
        let mut names: Vec<String> = pkgs
            .iter()
            .map(zel_cmdline::PackageIdentifier::canonical_form)
            .collect();
        names.sort();
        self.analysis_partial_invalidations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!(
                "kept the analysis state; of {} candidate package(s) ({}) {} re-evaluated to identical contents, {} configured targets in or depending on the rest are re-analyzed",
                pkgs.len(),
                names.join(", "),
                inv.unchanged_packages,
                inv.dirtied_targets.len(),
            ));
        true
    }

    /// Refreshes the cached `loading_signature` after `CommandResolver::finish()` flushes
    /// `MODULE.bazel.lock` so the next warm command does not misclassify that self-write as an
    /// external lockfile edit.
    pub(crate) fn refresh_loading_signature_after_finish(&self) {
        let Some(parts) = self.last_sync_option_parts.lock().unwrap().clone() else {
            return;
        };
        let sig = zel_skyframe::executor::loading_signature(
            self.fs.as_ref(),
            &self.dirs.workspace_dir,
            &parts,
        );
        *self.signature_memo.lock().unwrap() = None;
        self.skyframe.update_loading_options_silently(&sig);
    }

    pub(crate) fn pattern_resolver(&self, parsed: &ParsedCommandOptions) -> PatternResolver {
        PatternResolver::new(self.make_loader(parsed), self.command_relative_dir(parsed))
    }

    /// Reads target patterns from the residue or `--target_pattern_file`.
    pub(crate) fn command_patterns(
        &self,
        parsed: &ParsedCommandOptions,
    ) -> Result<Vec<String>, String> {
        zel_cmdline::read_target_patterns(
            &parsed.targets,
            parsed.get_str("target_pattern_file").unwrap_or(""),
            &self.command_cwd(parsed),
        )
    }

    /// Prints loading events (errors/warnings/`print()` output) as Bazel does.
    pub(crate) fn report_events(stderr: &mut Vec<u8>, events: &[PackageEvent]) {
        for e in events {
            writeln_bytes(stderr, &Self::render_event(e));
        }
    }

    /// `No repository visible as '@x' from main repository` / `Repository '@@x' is not defined`.
    fn unknown_repo_message(pattern: &str, message: &str) -> Option<String> {
        if !message.starts_with("no such package '@@[unknown repo '") {
            return None;
        }
        let rest = &message["no such package '@@[unknown repo '".len()..];
        let name = rest.split('\'').next()?;
        if pattern.starts_with("@@") {
            Some(format!("Repository '@@{name}' is not defined"))
        } else {
            Some(format!(
                "No repository visible as '@{name}' from main repository"
            ))
        }
    }

    /// Renders a package event; rule-instantiation failures (output conflicts) are Starlark
    /// evaluation errors, which Bazel prints as a `Traceback` of the failing BUILD call.
    fn render_event(e: &PackageEvent) -> String {
        if matches!(e.kind, EventKind::Error)
            && e.message
                .contains("conflicts with existing generated file from rule")
        {
            if let Some(loc) = &e.location {
                let mut it = loc.rsplitn(3, ':');
                let (col, line, file) = (it.next(), it.next(), it.next());
                if let (Some(col), Some(line), Some(file)) = (col, line, file) {
                    if let (Ok(n), Ok(text)) =
                        (line.parse::<usize>(), std::fs::read_to_string(file))
                    {
                        if let Some(src) = text.lines().nth(n.saturating_sub(1)) {
                            let src = src.trim();
                            let func = src.split('(').next().unwrap_or("").trim();
                            return format!(
                                "ERROR: Traceback (most recent call last):\n\tFile \"{file}\", line {line}, column {col}, in <toplevel>\n\t\t{src}\nError in {func}: {}",
                                e.message
                            );
                        }
                    }
                }
            }
        }
        e.render()
    }

    /// Resolves patterns; reports failures like `TargetPatternPhaseFunction`. Returns the resolved
    /// targets, or `Err(exit code)` when the command must stop.
    pub(crate) fn resolve_for_build(
        &self,
        resolver: &PatternResolver,
        patterns: &[String],
        keep_going: bool,
        filter_manual: bool,
        warn_without_keep_going: bool,
        stderr: &mut Vec<u8>,
    ) -> Result<(Vec<PkgTarget>, bool), ExitCode> {
        let mut outcome =
            resolver.resolve_patterns_with_options(patterns, filter_manual, keep_going);
        Self::report_events(stderr, &outcome.events);
        // A package that failed to load: `TargetPatternPhaseFunction` wraps the cause as
        // `Error evaluating '<pattern>': error loading package ...: Package '...' contains errors`.
        for err in &mut outcome.errors {
            if let Some(pe) = &err.package_errors {
                let first_err = resolver
                    .package(&pe.package)
                    .ok()
                    .and_then(|pkg| {
                        pkg.events
                            .iter()
                            .find(|e| e.kind == EventKind::Error)
                            .cloned()
                    })
                    .map(|e| {
                        Self::render_event(&e)
                            .strip_prefix("ERROR: ")
                            .unwrap_or(&pe.first_error)
                            .to_string()
                    })
                    .unwrap_or_else(|| pe.first_error.clone());
                writeln_bytes(
                    stderr,
                    &format!(
                        "ERROR: package contains errors: {}: {}",
                        pe.package.package_fragment(),
                        first_err
                    ),
                );
                if keep_going {
                    if let Ok(pkg) = resolver.package(&pe.package) {
                        for t in pkg.targets.values() {
                            if matches!(t, PkgTarget::Rule(_))
                                && !outcome.targets.iter().any(|x| x.label() == t.label())
                            {
                                outcome.targets.push(t.clone());
                            }
                        }
                    }
                }
            }
            if let Some(rest) = err.message.strip_prefix("error loading package '") {
                if let Some((pkg, tail)) = rest
                    .split_once("': ")
                    .filter(|(_, t)| t.contains("contains errors") || t.contains("ERROR: "))
                {
                    let _ = tail;
                    let pkg = pkg.to_string();
                    err.message = format!(
                        "Error evaluating '{}': error loading package '{pkg}': Package '{pkg}' contains errors",
                        err.pattern
                    );
                }
            }
            if keep_going && matches!(err.pattern.as_str(), "//..." | "...") {
                for (_, pkg) in resolver.loaded_packages() {
                    if pkg.contains_errors {
                        if let Some(first_e) =
                            pkg.events.iter().find(|e| e.kind == EventKind::Error)
                        {
                            let rendered = Self::render_event(first_e);
                            let first_str = if rendered.starts_with("ERROR: Traceback") {
                                rendered
                                    .strip_prefix("ERROR: ")
                                    .unwrap_or(&first_e.message)
                                    .to_string()
                            } else {
                                first_e.message.clone()
                            };
                            writeln_bytes(
                                stderr,
                                &format!(
                                    "ERROR: package contains errors: {}: {first_str}",
                                    pkg.id.package_fragment()
                                ),
                            );
                        }
                    }
                }
                for (_, pkg) in resolver.loaded_packages() {
                    for t in pkg.targets.values() {
                        if matches!(t, PkgTarget::Rule(_))
                            && !t.has_tag("manual")
                            && !outcome.targets.iter().any(|x| x.label() == t.label())
                        {
                            outcome.targets.push(t.clone());
                        }
                    }
                }
            }
        }
        // A single target of a package that contains errors fails its pattern unless
        // `--keep_going` (`TargetPatternPhaseFunction`: `Package '...' contains errors`).
        if !keep_going {
            let mut bad_pkgs: Vec<String> = Vec::new();
            for t in &outcome.targets {
                let id = t.label().package_identifier().clone();
                if let Ok(pkg) = resolver.package(&id) {
                    let frag = id.package_fragment().to_string();
                    if pkg.contains_errors && !bad_pkgs.contains(&frag) {
                        bad_pkgs.push(frag);
                    }
                }
            }
            if !bad_pkgs.is_empty() {
                outcome.errors.clear();
            }
            for frag in bad_pkgs {
                if let Some(pat) = patterns
                    .iter()
                    .find(|p| p.trim_start_matches("//").starts_with(&format!("{frag}:")))
                {
                    if !outcome.errors.iter().any(|e| &e.pattern == pat) {
                        outcome.errors.push(zel_packages::resolve::PatternError {
                            pattern: pat.clone(),
                            message: format!(
                                "Error evaluating '{pat}': error loading package '{frag}': Package '{frag}' contains errors"
                            ),
                            package_errors: None,
                            repo_fetch_error: None,
                        });
                    }
                    outcome.targets.retain(|t| {
                        t.label()
                            .package_identifier()
                            .package_fragment()
                            .to_string()
                            != frag
                    });
                }
            }
        }
        let had_errors = !outcome.errors.is_empty();
        if had_errors && keep_going {
            writeln_bytes(stderr, "WARNING: Target pattern parsing failed.");
            let mut printed_fetch: Vec<String> = Vec::new();
            for err in &outcome.errors {
                if let Some(fetch_err) = &err.repo_fetch_error {
                    let formatted =
                        zel_packages::lookup::format_repo_fetch_error(&fetch_err.message);
                    if !printed_fetch.contains(&formatted) {
                        writeln_bytes(stderr, &formatted);
                        printed_fetch.push(formatted);
                    }
                } else if !matches!(err.pattern.as_str(), "//..." | "...")
                    && err.package_errors.is_none()
                {
                    writeln_bytes(
                        stderr,
                        &format!("ERROR: Skipping '{}': {}", err.pattern, err.message),
                    );
                }
            }
            if !printed_fetch.is_empty() {
                for m in self.repo_resolver.take_messages() {
                    if !printed_fetch.contains(&m) && !m.starts_with("ERROR: ") {
                        writeln_bytes(stderr, &m);
                    }
                }
            }
        } else if had_errors && outcome.errors.iter().any(|e| e.repo_fetch_error.is_some()) {
            // At least one target pattern failed while fetching an external repository or
            // evaluating its module extension. Surface the fetch/extension diagnostics (e.g.
            // Starlark `fail()`, invalid extension return value, `--nofetch`, or
            // `--override_repository` failure) AND any other collected non-fetch pattern errors
            // (missing targets, missing packages, unknown repos) so none are silently dropped.
            let mut formatted_fetch: Vec<String> = Vec::new();
            let mut is_extension_error = false;
            for err in &outcome.errors {
                if let Some(fetch_err) = &err.repo_fetch_error {
                    if fetch_err.is_module_extension() {
                        is_extension_error = true;
                    }
                    let formatted =
                        zel_packages::lookup::format_repo_fetch_error(&fetch_err.message);
                    if !formatted_fetch.contains(&formatted) {
                        formatted_fetch.push(formatted);
                    }
                }
            }
            for m in self.repo_resolver.take_messages() {
                if !formatted_fetch.contains(&m) && !m.starts_with("ERROR: ") {
                    writeln_bytes(stderr, &m);
                }
            }
            let mut printed_fetch: Vec<String> = Vec::new();
            for err in &outcome.errors {
                if let Some(fetch_err) = &err.repo_fetch_error {
                    let formatted =
                        zel_packages::lookup::format_repo_fetch_error(&fetch_err.message);
                    if !printed_fetch.contains(&formatted) {
                        writeln_bytes(stderr, &formatted);
                        printed_fetch.push(formatted);
                    }
                } else if let Some(m) = Self::unknown_repo_message(&err.pattern, &err.message) {
                    writeln_bytes(stderr, &format!("ERROR: {m}"));
                } else {
                    if warn_without_keep_going
                        || (err.message.starts_with("no such target '")
                            && !err.message.contains("(did you mean"))
                    {
                        writeln_bytes(
                            stderr,
                            &format!("ERROR: Skipping '{}': {}", err.pattern, err.message),
                        );
                    }
                    writeln_bytes(stderr, &format!("ERROR: {}", err.message));
                }
            }
            writeln_bytes(
                stderr,
                &format!("INFO: Elapsed time: {:.3}s", crate::command_elapsed_secs()),
            );
            writeln_bytes(stderr, "INFO: 0 processes.");
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return Err(if is_extension_error {
                ExitCode::from_numeric(48)
            } else {
                ExitCode::BUILD_FAILURE
            });
        } else if had_errors
            && outcome
                .errors
                .iter()
                .all(|e| Self::unknown_repo_message(&e.pattern, &e.message).is_some())
        {
            // A pattern naming a repository that does not exist is rejected while parsing it.
            let _ = self.repo_resolver.take_messages();
            for err in &outcome.errors {
                if let Some(m) = Self::unknown_repo_message(&err.pattern, &err.message) {
                    writeln_bytes(stderr, &format!("ERROR: {m}"));
                }
            }
            // The resolver's own note about the repository is superseded by the message above.
            writeln_bytes(
                stderr,
                &format!("INFO: Elapsed time: {:.3}s", crate::command_elapsed_secs()),
            );
            writeln_bytes(stderr, "INFO: 0 processes.");
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return Err(ExitCode::PARSING_FAILURE);
        } else if had_errors {
            // `TargetPatternPhaseFunction` warns only for `--keep_going` loads; `bazel test`
            // observably does not warn without it while build/run do.
            let is_single_no_such_target = outcome.errors.len() == 1
                && ((outcome.errors[0].message.starts_with("no such target '")
                    && outcome.errors[0].pattern.starts_with("//"))
                    || outcome.errors[0]
                        .message
                        .contains("Package is considered deleted due to --deleted_packages")
                    || (outcome.errors[0].message.contains("contains errors")
                        && patterns.len() > 1));
            if warn_without_keep_going && !is_single_no_such_target {
                writeln_bytes(stderr, "WARNING: Target pattern parsing failed.");
            }
            for err in &outcome.errors {
                if warn_without_keep_going
                    || (err.message.starts_with("no such target '")
                        && !err.message.contains("(did you mean"))
                {
                    writeln_bytes(
                        stderr,
                        &format!("ERROR: Skipping '{}': {}", err.pattern, err.message),
                    );
                }
                writeln_bytes(stderr, &format!("ERROR: {}", err.message));
            }
            writeln_bytes(
                stderr,
                &format!("INFO: Elapsed time: {:.3}s", crate::command_elapsed_secs()),
            );
            writeln_bytes(stderr, "INFO: 0 processes.");
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return Err(ExitCode::PARSING_FAILURE);
        }
        Ok((outcome.targets, had_errors))
    }

    /// Loads the closure of dependencies for `roots` and reports unresolved dependencies in
    /// Bazel's format. Returns the rules in dependency order.
    #[allow(dead_code)]
    pub(crate) fn load_build_closure(
        &self,
        resolver: &PatternResolver,
        roots: &[PkgTarget],
        stderr: &mut Vec<u8>,
    ) -> Result<Vec<PkgTarget>, ExitCode> {
        let (order, errors) = resolver.load_transitive_closure(roots);
        let errors: Vec<_> = errors
            .into_iter()
            .filter(|(referrer, dep, msg)| {
                if dep.package_identifier() == referrer.package_identifier()
                    && msg.starts_with("no such target")
                    && dep.name().contains('.')
                {
                    if let Ok(pkg) = resolver.package(dep.package_identifier()) {
                        if !pkg.targets.contains_key(dep.name()) {
                            return false;
                        }
                    }
                }
                true
            })
            .collect();
        Self::report_events(stderr, &resolver.drain_new_events());
        if let Some(first) = errors.first() {
            for (referrer, _dep, msg) in &errors {
                let loc = resolver
                    .get_target(referrer)
                    .ok()
                    .and_then(|t| match t {
                        PkgTarget::Rule(r) => r.extra.location,
                        _ => None,
                    })
                    .map(|l| format!("{l}: "))
                    .unwrap_or_default();
                writeln_bytes(
                    stderr,
                    &format!(
                        "ERROR: {loc}{msg} and referenced by '{}'",
                        referrer.canonical_form()
                    ),
                );
            }
            let top = roots
                .iter()
                .find(|r| r.label() == &first.0)
                .map(|r| r.label().canonical_form())
                .or_else(|| roots.first().map(|r| r.label().canonical_form()))
                .unwrap_or_default();
            writeln_bytes(
                stderr,
                &format!(
                    "ERROR: Analysis of target '{top}' failed; build aborted: Analysis failed"
                ),
            );
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return Err(ExitCode::BUILD_FAILURE);
        }
        // Package-level load errors in transitively loaded packages.
        let _ = EventKind::Error;
        Ok(order)
    }
}

/// Parses `--package_path` into its roots (the loading phase and `--attempt_to_print_relative_paths`
/// share this): entries are split on the platform path-list separator (`:`, or `;` on Windows so
/// that drive letters survive), `%workspace%` expands to the workspace and relative entries
/// (`../packages`) are resolved against it. Unset or empty means `%workspace%`.
pub(crate) fn package_path_roots(
    package_path: Option<&str>,
    workspace_dir: &PathFragment,
) -> Vec<PathFragment> {
    package_path
        .filter(|s| !s.is_empty())
        .unwrap_or("%workspace%")
        .split(if cfg!(windows) { ';' } else { ':' })
        .filter(|root| !root.is_empty())
        .map(|root| {
            if let Some(suffix) = root.strip_prefix("%workspace%") {
                workspace_dir.get_relative_str(suffix.trim_start_matches('/'))
            } else {
                let path = PathFragment::create(root);
                if path.is_absolute() {
                    path
                } else {
                    workspace_dir.get_relative(&path)
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zel_vfs::InMemoryFileSystem;

    fn runtime(files: &[(&str, &str)]) -> ServerRuntime {
        let fs = Arc::new(InMemoryFileSystem::default());
        let ws = PathFragment::create("/workspace");
        // A private output base per runtime: tests run in parallel (and other cargo runs share /tmp).
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let uniq = format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        let ob = PathFragment::create(&format!("/tmp/ob-loading-{uniq}"));
        fs.create_directory_and_parents(&ws).unwrap();
        fs.create_directory_and_parents(&ob).unwrap();
        for (p, c) in files {
            let path = ws.get_relative_str(p);
            fs.create_directory_and_parents(&path.parent_directory().unwrap())
                .unwrap();
            fs.write_file(&path, c.as_bytes()).unwrap();
        }
        let dirs = ServerDirectories {
            workspace_dir: ws,
            output_base: ob,
            install_base: PathFragment::create(&format!("/tmp/ib-loading-{uniq}")),
            output_user_root: PathFragment::create(&format!("/tmp/ur-loading-{uniq}")),
        };
        ServerRuntime::new(dirs, fs as Arc<dyn FileSystem>, 1)
    }

    struct Out {
        code: i32,
        stdout: String,
        stderr: String,
    }

    fn run(rt: &ServerRuntime, args: &[&str]) -> Out {
        let req = zel_proto::command_server::RunRequest {
            cookie: "c".into(),
            arg: args.iter().map(|a| a.as_bytes().to_vec()).collect(),
            client_description: "test".into(),
            ..Default::default()
        };
        let r = rt.dispatch_command(&req, "r");
        Out {
            code: r.exit_code,
            stdout: String::from_utf8_lossy(&r.standard_output).to_string(),
            stderr: String::from_utf8_lossy(&r.standard_error).to_string(),
        }
    }

    #[test]
    fn parallelism_flags_set_effective_thread_counts() {
        let rt = tree();
        let host =
            zel_util::resource_converter::HostResources::detect_cached().host_cpus() as usize;
        // Bazel's default (`--loading_phase_threads=auto`) is the host CPU count, not Zel's old 4.
        let o = run(&rt, &["build", "--nobuild", "//lib:l"]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        assert_eq!(rt.skyframe.package_load_threads(), host.max(1));
        let o = run(
            &rt,
            &["build", "--nobuild", "--loading_phase_threads=3", "//lib:l"],
        );
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        assert_eq!(rt.skyframe.package_load_threads(), 3);
        let o = run(
            &rt,
            &[
                "build",
                "--nobuild",
                "--loading_phase_threads=HOST_CPUS*.5",
                "//lib:l",
            ],
        );
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        // `IntegerSpec` rounds like Java's `Math.round`, so odd CPU counts round the half up.
        let half = (host as f64 * 0.5).round() as usize;
        assert_eq!(rt.skyframe.package_load_threads(), half.max(1));
    }

    #[test]
    fn resolve_thread_flag_uses_default_and_explicit_values() {
        let host =
            zel_util::resource_converter::HostResources::detect_cached().host_cpus() as usize;
        let parse = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
            ParsedCommandOptions::parse_for_command("build", &args).unwrap()
        };
        let p = parse(&[]);
        assert_eq!(
            resolve_thread_flag(&p, "loading_phase_threads", "auto"),
            host.max(1)
        );
        assert_eq!(
            resolve_thread_flag(&p, "experimental_fsvc_threads", "200"),
            200
        );
        let p = parse(&["--experimental_fsvc_threads=7", "--loading_phase_threads=2"]);
        assert_eq!(
            resolve_thread_flag(&p, "experimental_fsvc_threads", "200"),
            7
        );
        assert_eq!(resolve_thread_flag(&p, "loading_phase_threads", "auto"), 2);
    }

    fn tree() -> ServerRuntime {
        runtime(&[
            (
                "BUILD",
                "print('root loaded')\ngenrule(name = 'root', outs = ['root.out'], cmd = 'echo r > $@')",
            ),
            ("lib/BUILD", "genrule(name = 'l', outs = ['l.out'], cmd = 'echo l > $@', visibility = ['//visibility:public'])"),
            (
                "app/BUILD",
                "genrule(name = 'app', srcs = ['//lib:l'], outs = ['app.out'], cmd = 'cat $(SRCS) > $@')\ngenrule(name = 'other', outs = ['o.out'], cmd = 'echo o > $@')",
            ),
            ("ignored/BUILD", "genrule(name = 'bad', outs = ['b'], cmd = '')"),
            (".bazelignore", "ignored\n"),
        ])
    }

    #[test]
    fn build_nonexistent_target_fails_like_bazel() {
        let rt = tree();
        let o = run(&rt, &["build", "--nobuild", "//:nonexistent"]);
        assert_eq!(o.code, 1, "{}", o.stderr);
        let want = "no such target '//:nonexistent': target 'nonexistent' not declared in package '' defined by /workspace/BUILD";
        assert!(
            o.stderr
                .contains(&format!("ERROR: Skipping '//:nonexistent': {want}")),
            "{}",
            o.stderr
        );
        assert!(
            o.stderr.contains(&format!("\nERROR: {want}\n")),
            "{}",
            o.stderr
        );
        assert!(
            o.stderr
                .contains("ERROR: Build did NOT complete successfully"),
            "{}",
            o.stderr
        );
        assert!(!o.stderr.contains("Build completed successfully"));
    }

    #[test]
    fn build_print_output_appears_exactly_once() {
        let rt = tree();
        let o = run(&rt, &["build", "--nobuild", "//:root"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert_eq!(
            o.stderr
                .matches("DEBUG: /workspace/BUILD:1:6: root loaded")
                .count(),
            1,
            "{}",
            o.stderr
        );
    }

    #[test]
    fn missing_package_and_ignored_package() {
        let rt = tree();
        let o = run(&rt, &["build", "--nobuild", "//nope:x"]);
        assert_eq!(o.code, 1);
        assert!(o.stderr.contains("no such package 'nope': BUILD file not found in any of the following directories. Add a BUILD file to a directory to mark it as a package.\n - nope"), "{}", o.stderr);
        let o = run(&rt, &["build", "--nobuild", "//ignored:bad"]);
        assert_eq!(o.code, 1);
        assert!(
            o.stderr
                .contains("Package is considered deleted due to .bazelignore"),
            "{}",
            o.stderr
        );
    }

    #[test]
    fn recursive_and_negative_patterns() {
        let rt = tree();
        let o = run(&rt, &["build", "--nobuild", "//..."]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(o.stderr.contains("Analyzed 4 targets ("), "{}", o.stderr);
        let o = run(&rt, &["build", "--nobuild", "--", "//...", "-//app/..."]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(o.stderr.contains("Analyzed 2 targets ("), "{}", o.stderr);
        // Ordered subtraction: re-adding after the negative pattern.
        let o = run(
            &rt,
            &[
                "build",
                "--nobuild",
                "--",
                "//...",
                "-//app/...",
                "//app:app",
            ],
        );
        assert!(o.stderr.contains("Analyzed 3 targets ("), "{}", o.stderr);
    }

    #[test]
    fn relative_patterns_resolve_against_client_cwd() {
        let rt = tree();
        let o = run(
            &rt,
            &["build", "--nobuild", "--client_cwd=/workspace/app", ":app"],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(o.stderr.contains("Analyzed target "), "{}", o.stderr);
        let o = run(
            &rt,
            &["build", "--nobuild", "--client_cwd=/workspace/app", "..."],
        );
        assert!(o.stderr.contains("Analyzed 2 targets ("), "{}", o.stderr);
        let o = run(&rt, &["query", "--client_cwd=/workspace/app", ":all"]);
        assert_eq!(
            o.stdout.lines().collect::<Vec<_>>(),
            vec!["//app:app", "//app:other"]
        );
        let o = run(&rt, &["query", "--client_cwd=/workspace/app", "..."]);
        assert_eq!(
            o.stdout.lines().collect::<Vec<_>>(),
            vec!["//app:app", "//app:other"]
        );
        let o = run(
            &rt,
            &[
                "query",
                "--noimplicit_deps",
                "--client_cwd=/workspace/app",
                "deps(:app)",
            ],
        );
        assert_eq!(
            o.stdout.lines().collect::<Vec<_>>(),
            vec!["//app:app", "//lib:l"]
        );
        // `//...` from a subdirectory is still absolute.
        let o = run(&rt, &["query", "--client_cwd=/workspace/app", "//lib:all"]);
        assert_eq!(o.stdout.lines().collect::<Vec<_>>(), vec!["//lib:l"]);
    }

    #[test]
    fn keep_going_continues_past_bad_patterns() {
        let rt = tree();
        let o = run(
            &rt,
            &["build", "--nobuild", "--keep_going", "//:root", "//:nope"],
        );
        assert_eq!(o.code, 1);
        assert!(
            o.stderr.contains("ERROR: Skipping '//:nope':"),
            "{}",
            o.stderr
        );
        assert!(
            o.stderr.contains("WARNING: Target pattern parsing failed."),
            "{}",
            o.stderr
        );
        assert!(o.stderr.contains("Analyzed target "), "{}", o.stderr);
        assert!(
            o.stderr
                .contains("ERROR: Build did NOT complete successfully"),
            "{}",
            o.stderr
        );
    }

    #[test]
    fn starlark_errors_surface_without_scraper_fallback() {
        let rt = runtime(&[("BUILD", "undefined_rule(name = 'x')\nfilegroup(name = 'y')")]);
        let o = run(&rt, &["build", "--nobuild", "//:y"]);
        assert_eq!(o.code, 1, "{}", o.stderr);
        assert!(
            o.stderr
                .contains("ERROR: /workspace/BUILD:1:1: name 'undefined_rule' is not defined"),
            "{}",
            o.stderr
        );
        // Real bazel 9.3.2: the target defined after the failing statement does not exist.
        assert!(o.stderr.contains("ERROR: no such target '//:y': target 'y' not declared in package '' defined by /workspace/BUILD"), "{}", o.stderr);
        // The scraper used to recover `y` from the raw text; it must not any more.
        assert!(!o.stderr.contains("Build completed successfully"));
    }

    #[test]
    fn referenced_source_label_is_an_assumed_input_file() {
        let rt = runtime(&[("BUILD", "filegroup(name = 'a', srcs = [':missing'])")]);
        let o = run(&rt, &["build", "--nobuild", "//:a"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(
            !o.stderr.contains("no such target '//:missing'"),
            "{}",
            o.stderr
        );
    }

    #[test]
    fn target_pattern_file_handling() {
        let dir = std::env::temp_dir().join(format!("zel-srv-tpf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("p.txt"), "//:root # comment\n\n//lib:l\n").unwrap();
        let rt = tree();
        let arg = format!("--target_pattern_file={}", dir.join("p.txt").display());
        let o = run(&rt, &["build", "--nobuild", &arg]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(o.stderr.contains("Analyzed 2 targets ("), "{}", o.stderr);
        let o = run(&rt, &["build", "--nobuild", &arg, "//:root"]);
        assert_eq!(o.code, 2);
        assert!(
            o.stderr.contains(
                "Command-line target pattern and --target_pattern_file cannot both be specified"
            ),
            "{}",
            o.stderr
        );
        let o = run(
            &rt,
            &[
                "build",
                "--nobuild",
                "--target_pattern_file=/definitely/missing.txt",
            ],
        );
        assert_eq!(o.code, 2);
        assert!(o.stderr.contains("I/O error reading from /definitely/missing.txt: [unix_jni.cc:382] /definitely/missing.txt (No such file or directory)"), "{}", o.stderr);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deleted_packages_flag() {
        let rt = tree();
        let o = run(
            &rt,
            &["build", "--nobuild", "--deleted_packages=lib", "//lib:l"],
        );
        assert_eq!(o.code, 1);
        assert!(
            o.stderr
                .contains("Package is considered deleted due to --deleted_packages"),
            "{}",
            o.stderr
        );
        let o = run(
            &rt,
            &["build", "--nobuild", "--deleted_packages=lib", "//..."],
        );
        assert!(
            o.stderr.contains("referenced by '//app:app'"),
            "{}",
            o.stderr
        );
    }

    #[test]
    fn issue_85_deleted_packages_preserve_external_repositories() {
        let rt = runtime(&[("ext/pkg/BUILD", "filegroup(name = 'x')")]);
        for spelling in ["@ext//pkg", "@@ext//pkg"] {
            let args = [
                "--override_repository=ext=/workspace/ext".to_string(),
                format!("--deleted_packages={spelling}"),
            ];
            let opts = ParsedCommandOptions::parse(&args).unwrap();
            let loader = rt.make_loader(&opts);
            let pkg = zel_cmdline::PackageIdentifier::create(
                RepositoryName::create("ext").unwrap(),
                PathFragment::create("pkg"),
            )
            .unwrap();
            assert!(matches!(
                loader.config().lookup.lookup(&pkg),
                zel_packages::lookup::PackageLookup::Deleted(_)
            ));
        }
    }

    #[test]
    fn issue_85_package_path_resolves_packages_and_bzl_files_in_order() {
        let rt = runtime(&[
            ("one/shared/BUILD", "filegroup(name = 'first')"),
            ("two/shared/BUILD", "filegroup(name = 'second')"),
            (
                "two/other/BUILD",
                "load(':defs.bzl', 'name')\nfilegroup(name = name)",
            ),
            ("two/other/defs.bzl", "name = 'target'"),
        ]);
        let separator = if cfg!(windows) { ';' } else { ':' };
        let flag = format!("--package_path=%workspace%/one{separator}%workspace%/two");
        let o = run(
            &rt,
            &[
                "build",
                "--nobuild",
                &flag,
                "//shared:first",
                "//other:target",
            ],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);
        let o = run(&rt, &["build", "--nobuild", &flag, "//shared:second"]);
        assert_ne!(o.code, 0, "{}", o.stderr);
        let o = run(&rt, &["query", &flag, "//..."]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(o.stdout.contains("//shared:first"), "{}", o.stdout);
        assert!(o.stdout.contains("//other:target"), "{}", o.stdout);
        assert!(!o.stdout.contains("//shared:second"), "{}", o.stdout);
    }

    #[test]
    fn issue_85_starlark_loading_flags_take_effect_across_commands() {
        let rt = runtime(&[
            ("BUILD", "load(':defs.bzl', 'f')\nfilegroup(name = f('ok'))"),
            ("defs.bzl", "def f(x: str) -> str:\n    return x\n"),
        ]);
        let o = run(&rt, &["build", "--nobuild", "//:ok"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        let o = run(
            &rt,
            &[
                "build",
                "--nobuild",
                "--noexperimental_starlark_type_syntax",
                "//:ok",
            ],
        );
        assert_ne!(o.code, 0, "{}", o.stderr);
        let o = run(&rt, &["build", "--nobuild", "//:ok"]);
        assert_eq!(o.code, 0, "{}", o.stderr);

        let rt = runtime(&[("BUILD", "x = 1\ny = 2\nfilegroup(name = 'ok')")]);
        let o = run(
            &rt,
            &["build", "--nobuild", "--max_computation_steps=1", "//:ok"],
        );
        assert_ne!(o.code, 0, "{}", o.stderr);
        assert!(o.stderr.contains("too many steps"), "{}", o.stderr);
        let o = run(
            &rt,
            &["build", "--nobuild", "--max_computation_steps=0", "//:ok"],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);

        let rt = runtime(&[(
            "BUILD",
            "a = depset([1])\nb = depset([2], transitive = [a])\nfilegroup(name = 'ok')",
        )]);
        let o = run(
            &rt,
            &["build", "--nobuild", "--nested_set_depth_limit=1", "//:ok"],
        );
        assert_ne!(o.code, 0, "{}", o.stderr);
        assert!(o.stderr.contains("depset depth"), "{}", o.stderr);
        let o = run(
            &rt,
            &["build", "--nobuild", "--nested_set_depth_limit=2", "//:ok"],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);

        let rt = runtime(&[("BUILD", "flat = depset([1, 2, 3])\nfilegroup(name = 'ok')")]);
        let o = run(
            &rt,
            &["build", "--nobuild", "--nested_set_depth_limit=1", "//:ok"],
        );
        assert_ne!(o.code, 0, "{}", o.stderr);
        assert!(
            o.stderr.contains("depset depth 2 exceeds limit (1)"),
            "{}",
            o.stderr
        );
        let o = run(
            &rt,
            &["build", "--nobuild", "--nested_set_depth_limit=2", "//:ok"],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);

        let rt = runtime(&[
            ("BUILD", "load(':rule.bzl', 'my_rule')\nmy_rule(name = 'ok')"),
            ("rule.bzl", "def _impl(ctx):\n    a = depset([1])\n    b = depset([2], transitive = [a])\n    return []\nmy_rule = rule(implementation = _impl)\n"),
        ]);
        let o = run(
            &rt,
            &["build", "--nobuild", "--nested_set_depth_limit=1", "//:ok"],
        );
        assert_ne!(o.code, 0, "{}", o.stderr);
        assert!(o.stderr.contains("depset depth"), "{}", o.stderr);
    }

    #[test]
    fn issue_85_visibility_flags_apply_to_implicit_files() {
        let rt = runtime(&[
            ("a/BUILD", "filegroup(name = 'a', srcs = ['file.txt'])"),
            ("a/file.txt", ""),
            ("b/BUILD", "filegroup(name = 'b', srcs = ['//a:file.txt'])"),
        ]);
        let o = run(
            &rt,
            &["build", "--nobuild", "--default_visibility=public", "//b:b"],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);
        let o = run(
            &rt,
            &[
                "build",
                "--nobuild",
                "--default_visibility=public",
                "--incompatible_no_implicit_file_export",
                "//b:b",
            ],
        );
        assert_ne!(o.code, 0, "{}", o.stderr);
        let o = run(
            &rt,
            &[
                "build",
                "--nobuild",
                "--default_visibility=private",
                "//b:b",
            ],
        );
        assert_ne!(o.code, 0, "{}", o.stderr);
    }

    #[test]
    fn issue_85_builtins_path_and_injection_overrides() {
        let rt = runtime(&[
            ("BUILD", "load(':defs.bzl', 'name')\nfilegroup(name = name)"),
            ("defs.bzl", "name = marker\n"),
            ("custom/BUILD", ""),
            (
                "custom/exports.bzl",
                "exported_toplevels = {'-marker': 'ok'}\nexported_rules = {}\n",
            ),
        ]);
        let args = [
            "build",
            "--nobuild",
            "--experimental_builtins_bzl_path=custom",
            "//:ok",
        ];
        assert_ne!(run(&rt, &args).code, 0);
        let args = [
            "build",
            "--nobuild",
            "--experimental_builtins_bzl_path=custom",
            "--experimental_builtins_injection_override=+marker",
            "//:ok",
        ];
        let o = run(&rt, &args);
        assert_eq!(o.code, 0, "{}", o.stderr);
        let args = [
            "build",
            "--nobuild",
            "--experimental_builtins_bzl_path=custom",
            "--experimental_builtins_injection_override=+marker,-marker",
            "//:ok",
        ];
        assert_ne!(run(&rt, &args).code, 0);
        let o = run(
            &rt,
            &[
                "build",
                "--nobuild",
                "--experimental_builtins_bzl_path=missing",
                "//:ok",
            ],
        );
        assert_ne!(o.code, 0, "{}", o.stderr);
    }

    #[test]
    fn package_loading_is_incremental_across_commands() {
        let rt = tree();
        let ws = PathFragment::create("/workspace");
        let o = run(&rt, &["build", "--nobuild", "//lib:l", "//app:other"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        let loads_after_first = rt.skyframe.package_loads();
        assert!(loads_after_first >= 2, "lib and app packages were loaded");

        // Nothing changed: the second command is served entirely from the persistent graph.
        let o = run(&rt, &["build", "--nobuild", "//lib:l", "//app:other"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert_eq!(
            rt.skyframe.package_loads(),
            loads_after_first,
            "no package was re-evaluated"
        );

        // Edit one BUILD file: only that package is re-evaluated, and the new content is seen.
        rt.fs
            .write_file(
                &ws.get_relative_str("lib/BUILD"),
                b"genrule(name = 'l', outs = ['l.out'], cmd = 'echo l > $@')\ngenrule(name = 'l2', outs = ['l2.out'], cmd = 'echo 2 > $@')",
            )
            .unwrap();
        let o = run(&rt, &["build", "--nobuild", "//lib:l2", "//app:other"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert_eq!(
            rt.skyframe.package_loads(),
            loads_after_first + 1,
            "only //lib was reloaded"
        );

        // `clean` drops the graph entirely.
        let o = run(&rt, &["clean"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        let o = run(&rt, &["build", "--nobuild", "//lib:l2", "//app:other"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(rt.skyframe.package_loads() >= loads_after_first + 3);
    }

    #[test]
    fn changed_loading_flags_do_not_serve_stale_packages() {
        let rt = tree();
        let o = run(&rt, &["build", "--nobuild", "//app:other"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        // --deleted_packages must take effect even though //app is already in the graph.
        let o = run(
            &rt,
            &[
                "build",
                "--nobuild",
                "--deleted_packages=app",
                "//app:other",
            ],
        );
        assert_eq!(o.code, 1, "{}", o.stderr);
        assert!(o.stderr.contains("no such package 'app'"), "{}", o.stderr);
        let o = run(&rt, &["build", "--nobuild", "//app:other"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
    }

    const ANALYSIS_DEFS: &str = "def _bad(ctx):\n    fail('boom')\nbad_rule = rule(implementation = _bad)\ndef _ok(ctx):\n    out = ctx.actions.declare_file(ctx.label.name + '.txt')\n    ctx.actions.write(out, 'x')\n    return [DefaultInfo(files = depset([out]))]\nok_rule = rule(implementation = _ok)\ndef _top(ctx):\n    return [DefaultInfo(files = depset(ctx.files.deps))]\ntop_rule = rule(implementation = _top, attrs = {'deps': attr.label_list()})\n";

    fn analysis_tree() -> ServerRuntime {
        runtime(&[
            ("defs.bzl", ANALYSIS_DEFS),
            (
                "BUILD",
                "load(':defs.bzl', 'bad_rule', 'ok_rule', 'top_rule')\nbad_rule(name = 'bad')\nok_rule(name = 'good')\ntop_rule(name = 'top', deps = [':bad'])\ntop_rule(name = 'top_ok', deps = [':good'])\n",
            ),
        ])
    }

    #[test]
    fn analysis_errors_are_reported_in_bazel_format_and_abort() {
        let rt = analysis_tree();
        let o = run(&rt, &["build", "--nobuild", "//:top"]);
        assert_eq!(o.code, 1, "{}", o.stderr);
        // The failing dependency's rule error (with its location and Starlark traceback) ...
        // (real Bazel 9.3.2: the traceback starts on the line after `in <kind> rule <label>: `)
        assert!(o.stderr.contains("ERROR: /workspace/BUILD:2:9: in bad_rule rule //:bad: \nTraceback (most recent call last):"), "{}", o.stderr);
        assert!(
            o.stderr
                .contains("ERROR: /workspace/BUILD:2:9: Analysis of target '//:bad' (config: "),
            "{}",
            o.stderr
        );
        assert!(o.stderr.contains("Error in fail: boom"), "{}", o.stderr);
        // ... then the top-level abort.
        assert!(
            o.stderr.contains(
                "ERROR: Analysis of target '//:top' failed; build aborted: Analysis failed"
            ),
            "{}",
            o.stderr
        );
        assert!(
            o.stderr
                .contains("ERROR: Build did NOT complete successfully"),
            "{}",
            o.stderr
        );
        assert!(!o.stderr.contains("Analyzed"), "{}", o.stderr);
    }

    #[test]
    fn keep_going_skips_failed_analysis_but_analyzes_the_rest() {
        let rt = analysis_tree();
        let o = run(
            &rt,
            &["build", "--nobuild", "--keep_going", "//:top", "//:top_ok"],
        );
        assert_eq!(o.code, 1, "{}", o.stderr);
        assert!(o.stderr.contains("WARNING: errors encountered while analyzing target '//:top', it will not be built."), "{}", o.stderr);
        // Real bazel 9.3.2: the loading-phase label count includes the failed root.
        assert!(
            o.stderr.contains("INFO: Analyzed 2 targets "),
            "{}",
            o.stderr
        );
        assert!(
            o.stderr
                .contains("ERROR: Build did NOT complete successfully"),
            "{}",
            o.stderr
        );
        assert!(
            !o.stderr
                .contains("Analysis of target '//:top' failed; build aborted"),
            "{}",
            o.stderr
        );
    }

    #[test]
    fn dependencies_are_analyzed_and_provide_files_to_dependents() {
        let rt = analysis_tree();
        let o = run(&rt, &["build", "--nobuild", "//:top_ok"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(o.stderr.contains("INFO: Analyzed target "), "{}", o.stderr);
        let o = run(&rt, &["aquery", "//:good"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(o.stdout.contains("Target: //:good"), "{}", o.stdout);
        assert!(o.stdout.contains("Mnemonic: FileWrite"), "{}", o.stdout);
        let o = run(&rt, &["cquery", "//:bad"]);
        assert_ne!(o.code, 0, "{}", o.stderr);
        assert!(o.stderr.contains("Error in fail: boom"), "{}", o.stderr);
    }

    #[test]
    fn flags_populate_the_analysis_configuration() {
        let rt = runtime(&[
            (
                "defs.bzl",
                "def _i(ctx):\n    out = ctx.actions.declare_file('o')\n    ctx.actions.write(out, ctx.var.get('FOO', '-') + ctx.var['COMPILATION_MODE'] + ctx.var['TARGET_CPU'])\n    return [DefaultInfo(files = depset([out]))]\nshow = rule(implementation = _i)\n",
            ),
            (
                "BUILD",
                "load(':defs.bzl', 'show')\nshow(name = 's')\nconfig_setting(name = 'foo', define_values = {'FOO': 'bar'})\n",
            ),
        ]);
        let o = run(
            &rt,
            &[
                "aquery",
                "--define=FOO=bar",
                "-c",
                "opt",
                "--cpu=k8",
                "//:s",
            ],
        );
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        assert!(o.stdout.contains("bazel-out/k8-opt/bin/o"), "{}", o.stdout);
        assert!(o.stdout.contains("Configuration: k8-opt"), "{}", o.stdout);
    }

    #[test]
    fn watchfs_flag_tracks_edits_and_switches_safely_with_nowatchfs() {
        let base = std::env::temp_dir().join(format!("zel-server-watchfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws_dir = base.join("ws");
        let ob_dir = base.join("ob");
        std::fs::create_dir_all(ws_dir.join("a")).unwrap();
        std::fs::create_dir_all(ws_dir.join("b")).unwrap();
        std::fs::create_dir_all(&ob_dir).unwrap();
        std::fs::write(
            ws_dir.join("MODULE.bazel"),
            "module(name = 'watchfs_test')\n",
        )
        .unwrap();
        std::fs::write(
            ws_dir.join("a").join("BUILD"),
            "filegroup(name = 'a1', srcs = [])\n",
        )
        .unwrap();
        std::fs::write(
            ws_dir.join("b").join("BUILD"),
            "filegroup(name = 'b1', srcs = glob(['*.txt']))\n",
        )
        .unwrap();
        std::fs::write(ws_dir.join("b").join("one.txt"), "1").unwrap();

        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for p in [
            ws_dir.join("MODULE.bazel"),
            ws_dir.join("a").join("BUILD"),
            ws_dir.join("b").join("BUILD"),
            ws_dir.join("b").join("one.txt"),
        ] {
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }

        // Edits get their own old modification time: a file modified within the racy window of
        // being observed is always reported as changed (see `RACY_WINDOW_MS`), which would make
        // the exact package-load counts below depend on how fast the builds run.
        let edit = |path: std::path::PathBuf, text: &str, age_secs: u64| {
            std::fs::write(&path, text).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs),
                )
                .unwrap();
        };

        let fs: Arc<dyn FileSystem> = Arc::new(zel_vfs::LocalFileSystem::default());
        let dirs = ServerDirectories {
            workspace_dir: PathFragment::create(ws_dir.to_str().unwrap()),
            output_base: PathFragment::create(ob_dir.to_str().unwrap()),
            install_base: PathFragment::create(base.join("ib").to_str().unwrap()),
            output_user_root: PathFragment::create(base.join("ur").to_str().unwrap()),
        };
        let rt = ServerRuntime::new(dirs, fs, 1);
        assert_eq!(rt.skyframe.diff_awareness_name(), "stat");

        // 1. Cold build with --watchfs activates WatchFsDiffAwareness.
        let o = run(
            &rt,
            &[
                "build",
                "--noenable_bzlmod",
                "--watchfs",
                "--nobuild",
                "//a:a1",
                "//b:b1",
            ],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert_eq!(rt.skyframe.diff_awareness_name(), "watchfs");
        let loads_1 = rt.skyframe.package_loads();
        assert!(loads_1 >= 2);

        // The cold build materializes repositories (e.g. the host platform) under the output
        // base. Those files have fresh modification times, and a file modified within the racy
        // window (`RACY_WINDOW_MS`) of being observed is always reported as changed, which would
        // make the exact "no edits -> no reloads" count below depend on how fast the builds run.
        // Age them like the workspace files above.
        fn age_tree(dir: &std::path::Path, old: std::time::SystemTime) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for e in entries.flatten() {
                let p = e.path();
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_dir() {
                    age_tree(&p, old);
                } else if ft.is_file() {
                    if let Ok(f) = std::fs::File::options().write(true).open(&p) {
                        let _ = f.set_modified(old);
                    }
                }
            }
        }
        age_tree(&ob_dir.join("external"), old);

        // 2. Warm build with --watchfs and no edits -> zero package reloads.
        let o = run(
            &rt,
            &[
                "build",
                "--noenable_bzlmod",
                "--watchfs",
                "--nobuild",
                "//a:a1",
                "//b:b1",
            ],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert_eq!(
            rt.skyframe.package_loads(),
            loads_1,
            "load log: {:#?}",
            rt.skyframe.package_load_log()
        );

        // 3. Edit a/BUILD while --watchfs is active -> only //a reloads.
        edit(
            ws_dir.join("a").join("BUILD"),
            "filegroup(name = 'a1', srcs = [])\nfilegroup(name = 'a2', srcs = [])\n",
            3500,
        );
        let o = run(
            &rt,
            &[
                "build",
                "--noenable_bzlmod",
                "--watchfs",
                "--nobuild",
                "//a:a2",
                "//b:b1",
            ],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert_eq!(rt.skyframe.package_loads(), loads_1 + 1);

        // 4. Switch from --watchfs to --nowatchfs after editing b/BUILD -> must not miss edit.
        edit(
            ws_dir.join("b").join("BUILD"),
            "filegroup(name = 'b1', srcs = glob(['*.txt']))\nfilegroup(name = 'b2', srcs = [])\n",
            3400,
        );
        let o = run(
            &rt,
            &[
                "build",
                "--noenable_bzlmod",
                "--nowatchfs",
                "--nobuild",
                "//a:a2",
                "//b:b2",
            ],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert_eq!(rt.skyframe.diff_awareness_name(), "stat");
        assert_eq!(rt.skyframe.package_loads(), loads_1 + 2);

        // 5. Edit a/BUILD while --nowatchfs is active, then switch back to --watchfs ->
        //    must still detect the edit made while watching was off!
        edit(ws_dir.join("a").join("BUILD"), "filegroup(name = 'a1', srcs = [])\nfilegroup(name = 'a2', srcs = [])\nfilegroup(name = 'a3', srcs = [])\n", 3300);
        let o = run(
            &rt,
            &[
                "build",
                "--noenable_bzlmod",
                "--watchfs",
                "--nobuild",
                "//a:a3",
                "//b:b2",
            ],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert_eq!(rt.skyframe.diff_awareness_name(), "watchfs");
        assert_eq!(rt.skyframe.package_loads(), loads_1 + 3);

        // 6. Another edit while --watchfs is active again -> detected cleanly.
        edit(ws_dir.join("b").join("BUILD"), "filegroup(name = 'b1', srcs = glob(['*.txt']))\nfilegroup(name = 'b2', srcs = [])\nfilegroup(name = 'b3', srcs = [])\n", 3200);
        let o = run(
            &rt,
            &[
                "build",
                "--noenable_bzlmod",
                "--watchfs",
                "--nobuild",
                "//a:a3",
                "//b:b3",
            ],
        );
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert_eq!(rt.skyframe.package_loads(), loads_1 + 4);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn clean_expunge_resets_watchfs_before_removing_external_sources() {
        use std::sync::atomic::AtomicBool;
        use zel_skyframe::diff::{DiffAwareness, ModifiedFileSet};
        use zel_skyframe::{InMemoryMemoizingEvaluator, WatchFsDiffAwareness};

        struct ResetProbe {
            watcher: WatchFsDiffAwareness,
            marker: std::path::PathBuf,
            reset_before_removal: AtomicBool,
        }

        impl DiffAwareness for ResetProbe {
            fn name(&self) -> &'static str {
                "watchfs"
            }

            fn get_diff(
                &self,
                evaluator: &InMemoryMemoizingEvaluator,
                fs: &dyn FileSystem,
            ) -> ModifiedFileSet {
                self.watcher.get_diff(evaluator, fs)
            }

            fn reset(&self) {
                let active = self.watcher.is_native_active();
                let marker_exists = self.marker.exists();
                self.watcher.reset();
                self.reset_before_removal.store(
                    active && marker_exists && !self.watcher.is_native_active(),
                    Ordering::SeqCst,
                );
            }
        }

        let base = std::env::temp_dir().join(format!("zel-clean-watchfs-{}", std::process::id()));
        let workspace = base.join("workspace");
        let output = base.join("output");
        let external = output.join("external");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&external).unwrap();
        let marker = external.join("marker");
        std::fs::write(&marker, "source").unwrap();
        let fragment = |path: &std::path::Path| PathFragment::create(path.to_str().unwrap());
        let dirs = ServerDirectories {
            workspace_dir: fragment(&workspace),
            output_base: fragment(&output),
            install_base: fragment(&base.join("install")),
            output_user_root: fragment(&base.join("user")),
        };
        let rt = ServerRuntime::new(dirs, Arc::new(zel_vfs::LocalFileSystem::default()), 1);
        let probe = Arc::new(ResetProbe {
            watcher: WatchFsDiffAwareness::new(),
            marker: marker.clone(),
            reset_before_removal: AtomicBool::new(false),
        });
        assert!(probe.watcher.watch_directory(&fragment(&external)));
        rt.watchfs_enabled.store(true, Ordering::SeqCst);
        rt.skyframe.set_diff_awareness(probe.clone());

        let result = run(&rt, &["clean", "--watchfs", "--expunge"]);
        assert_eq!(result.code, 0, "{}", result.stderr);
        assert!(probe.reset_before_removal.load(Ordering::SeqCst));
        assert!(!marker.exists());
        drop(rt);
        drop(probe);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn package_path_roots_handles_workspace_relative_and_absolute_roots() {
        let ws = PathFragment::create("/ws/main");
        let roots = |p: Option<&str>| -> Vec<String> {
            package_path_roots(p, &ws)
                .iter()
                .map(|r| r.path_string().to_string())
                .collect()
        };
        assert_eq!(roots(None), ["/ws/main"]);
        assert_eq!(roots(Some("")), ["/ws/main"]);
        if cfg!(windows) {
            assert_eq!(
                roots(Some("C:/x/y;../packages;%workspace%/sub")),
                ["C:/x/y", "/ws/packages", "/ws/main/sub"]
            );
        } else {
            assert_eq!(
                roots(Some("/x/y:../packages:%workspace%/sub")),
                ["/x/y", "/ws/packages", "/ws/main/sub"]
            );
        }
    }
}
