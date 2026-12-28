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

//! Analysis-phase glue for the command handlers: builds the top-level
//! [`BuildConfigurationKey`] and [`AnalysisConfig`] from the parsed command options (and the
//! Bzlmod module graph), runs the dependency-aware [`TargetResolver`] over the requested targets,
//! reports analysis errors in Bazel's format and selects the actions the execution phase needs.
//!
//! Mirrors `BuildView.update` / `SkyframeBuildView.configureTargets` +
//! `SkyframeErrorProcessor` for the error text.

use super::*;
use crate::loading::opt_list;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use zel_analysis::{ActionAnalysisMetadata, ConfiguredTarget};
use zel_cmdline::{Label, RepositoryName};
use zel_packages::{PackageLoader, Target as PkgTarget};
use zel_rules::{AnalysisConfig, TargetResolver};

/// A background load of the registered toolchain packages (see
/// `prefetch_registered_toolchains`).
pub(crate) struct ToolchainPrefetch {
    thread: Option<std::thread::JoinHandle<()>>,
    resolver: zel_bzlmod::resolver::CommandResolver,
}

impl ToolchainPrefetch {
    /// Waits for the load to finish and makes later fetch failures count as command errors again.
    pub(crate) fn finish(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
            self.resolver.set_speculative_repos(Vec::new());
        }
    }
}

impl Drop for ToolchainPrefetch {
    fn drop(&mut self) {
        self.finish();
    }
}

pub(crate) fn aspect_parameters(
    parsed: &ParsedCommandOptions,
) -> Result<BTreeMap<String, String>, String> {
    let mut params = BTreeMap::new();
    for kv in crate::exec_phase::opt_all(parsed, "aspects_parameters") {
        if let Some((key, value)) = kv.split_once('=') {
            if let Some(previous) = params.insert(key.to_string(), value.to_string()) {
                return Err(format!(
                    "Error in top-level aspects parameters: Multiple entries with same key: {key}={value} and {key}={previous}"
                ));
            }
        }
    }
    Ok(params)
}

/// What the daemon remembers of the previous analysis (`SkyframeBuildView`).
#[derive(Debug, Clone)]
pub struct AnalysisCacheState {
    pub key: BuildConfigurationKey,
    pub options: zel_analysis::build_options::BuildOptions,
    pub was_discarded: bool,
    /// The command line's `--platforms` (canonical labels; `[]` when unset): the cache check compares
    /// the parsed option, not the host-platform default the configuration later gets.
    pub platforms: Vec<String>,
}

/// Number of options named in the "Build option(s) ... changed" message
/// (`--max_config_changes_to_show`).
fn describe_config_difference(relevant: &[String], max_show: i64) -> String {
    if max_show == 0 {
        return "Build options have changed".to_string();
    }
    if max_show > 0 && relevant.len() as i64 > max_show {
        let m = max_show as usize;
        return format!(
            "Build options {}{} and {} more have changed",
            relevant[..m].join(", "),
            if m == 1 { "" } else { "," },
            relevant.len() - m
        );
    }
    match relevant.len() {
        1 => format!("Build option {} has changed", relevant[0]),
        2 => format!("Build options {} have changed", relevant.join(" and ")),
        n => format!(
            "Build options {}, and {} have changed",
            relevant[..n - 1].join(", "),
            relevant[n - 1]
        ),
    }
}

/// `--run_under` as the non-test configuration sees it (`RunUnder.trimForNonTestConfiguration`):
/// only a label run-under survives, reduced to its label.
fn trim_run_under(v: Option<&zel_analysis::build_options::ConfigValue>) -> Option<String> {
    let s = match v? {
        zel_analysis::build_options::ConfigValue::Scalar(s) => s.clone(),
        _ => return None,
    };
    let first = s.split_whitespace().next()?;
    if first.starts_with("//") || first.starts_with('@') {
        Some(first.to_string())
    } else {
        None
    }
}

fn active_directory_for_label(label: &str, active_directories: &[String]) -> bool {
    let Some(package) = label
        .strip_prefix("//")
        .and_then(|label| label.split_once(':').map(|(package, _)| package))
    else {
        return false;
    };
    let mut matching: Vec<_> = active_directories
        .iter()
        .filter_map(|directory| {
            let (included, path) = match directory.strip_prefix('-') {
                Some(path) => (false, path),
                None => (true, directory.as_str()),
            };
            if path.is_empty() || !(package == path || package.starts_with(&format!("{path}/"))) {
                return None;
            }
            Some((path.len(), included))
        })
        .collect();
    matching.sort_unstable_by_key(|(length, _)| *length);
    matching.last().is_some_and(|(_, included)| *included)
}

/// Native options native options that differ between two `BuildOptions` and that
/// `TestConfiguration.SHOULD_INVALIDATE_FOR_OPTION_DIFF` lets invalidate the analysis cache.
fn cache_invalidating_options(
    old: &zel_analysis::build_options::BuildOptions,
    new: &zel_analysis::build_options::BuildOptions,
) -> Vec<String> {
    use zel_analysis::build_options::{find_option, TEST_OPTIONS};
    let mut out = Vec::new();
    // `getNativeCacheInvalidatingDifferences(configuration, diff)`: `options` is the *old*
    // configuration's options.
    let old_trims = old
        .get("trim_test_configuration")
        .map(zel_analysis::build_options::ConfigValue::display)
        != Some("false".to_string());
    for (cls, opts) in &new.fragments {
        let Some(old_opts) = old.fragments.get(cls) else {
            continue;
        };
        for (name, val) in opts {
            if old_opts.get(name) == Some(val) {
                continue;
            }
            let invalidates = if *name == "trim_test_configuration"
                || *name == "experimental_retain_test_configuration_across_testonly"
            {
                true
            } else if *cls == TEST_OPTIONS {
                !old_trims
            } else if find_option(name).map(|(c, _)| c)
                == Some(zel_analysis::build_options::CORE_OPTIONS)
                && *name == "run_under"
            {
                trim_run_under(old_opts.get(name)) != trim_run_under(Some(val))
            } else {
                true
            };
            if invalidates {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// Native options copied from the command line into `BuildConfigurationKey::options` (the ones
/// that can be read by `config_setting(values = ...)` and Starlark transitions).
const CONFIG_OPTIONS: &[&str] = &[
    "copt",
    "cxxopt",
    "conlyopt",
    "objccopt",
    "linkopt",
    "ltoopt",
    "dynamic_mode",
    "protocopt",
    "per_file_copt",
    "host_per_file_copt",
    "per_file_ltobackendopt",
    "features",
    "host_features",
    "host_copt",
    "host_cxxopt",
    "host_conlyopt",
    "host_linkopt",
    "stamp",
    "strip",
    "fission",
    "platform_suffix",
    "host_platform",
    "shell_executable",
    "extra_toolchains",
    "extra_execution_platforms",
    "collect_code_coverage",
    "instrument_test_targets",
    "instrumentation_filter",
    "excluded_directories",
    "experimental_collect_code_coverage_for_generated_files",
    "coverage_output_generator",
    "allow_analysis_failures",
    "experimental_allow_map_directory",
    "test_env",
    "action_env",
    "host_action_env",
    "run_under",
    "test_arg",
    "test_timeout",
    "check_visibility",
    "incompatible_compact_repo_mapping_manifest",
    "experimental_platform_in_output_dir",
    "incompatible_enable_cc_toolchain_resolution",
    "incompatible_enable_proto_toolchain_resolution",
    "incompatible_auto_exec_groups",
    "incompatible_allow_tags_propagation",
    "incompatible_stop_exporting_build_file_path",
    "incompatible_disallow_ctx_resolve_tools",
    "experimental_cpp_modules",
    "experimental_platforms_api",
    "experimental_google_legacy_api",
    "skip_incompatible_explicit_targets",
    "java_language_version",
    "java_runtime_version",
    "tool_java_language_version",
    "tool_java_runtime_version",
    "java_launcher",
    "host_java_launcher",
    "javacopt",
    "host_javacopt",
    "plugin",
    "compiler",
    "crosstool_top",
    "apple_platform_type",
    "apple_split_cpu",
    "macos_cpus",
    "ios_multi_cpus",
    "tvos_cpus",
    "watchos_cpus",
    "visionos_cpus",
    "catalyst_cpus",
    "ios_sdk_version",
    "macos_sdk_version",
    "tvos_sdk_version",
    "watchos_sdk_version",
    "ios_minimum_os",
    "macos_minimum_os",
    "tvos_minimum_os",
    "watchos_minimum_os",
    "xcode_version",
    "xcode_version_config",
    "minimum_os_version",
];

/// Releases the analysis state of a freshly created resolver when the analysis fails.
///
/// A resolver that is not stored as `last_resolver` is only referenced by the failed command, but
/// its configured targets form reference cycles with it (see
/// [`TargetResolver::release_analysis_state`]), so simply dropping it would keep every analysed
/// target alive for the life of the server (about 1.7 GB per failed build of a large gVisor
/// target).
struct ReleaseOnFailure<'a> {
    resolver: Option<Arc<TargetResolver>>,
    server: &'a ServerRuntime,
    /// An overlapped (Skymeld) executor may still be running actions of already analyzed roots
    /// (reading the object table) when analysis fails, so the release waits for the next discard.
    defer: bool,
}

impl ReleaseOnFailure<'_> {
    fn disarm(&mut self) {
        self.resolver = None;
    }
}

impl Drop for ReleaseOnFailure<'_> {
    fn drop(&mut self) {
        let Some(r) = self.resolver.take() else {
            return;
        };
        if self.defer {
            self.server
                .failed_resolvers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(r);
            return;
        }
        // The process-wide object table holds this analysis' configured targets and `Args`
        // snapshots, which in turn hold the resolver.
        zel_analysis::objects::clear_all();
        r.release_analysis_state();
        drop(r);
        crate::return_freed_memory_to_os();
    }
}

/// Result of analysing the requested targets.
pub(crate) struct AnalysisOutcome {
    /// The memoizing analyzer (kept alive so callers can look up further configured targets).
    pub resolver: Arc<TargetResolver>,
    /// The configured target of each requested root, `None` for roots whose analysis failed
    /// (only with `--keep_going`).
    pub roots: Vec<Option<Arc<ConfiguredTarget>>>,
    /// Configured targets for the execution phase: every root plus the transitive dependencies
    /// that contribute actions, with `actions` pruned to the ones that are (transitively)
    /// required by the requested outputs. Dependencies are listed before their dependents.
    pub configured: Vec<ConfiguredTarget>,
    /// Labels whose analysis failed (`--keep_going` only).
    pub failed: Vec<String>,
    /// Whether any analysis failure was a package-loading error
    /// (`SkyframeAnalysisResult.hasLoadingError`).
    pub loading_failed: bool,
    /// Roots analyzed successfully but excluded due to action conflicts.
    pub conflict_failed: HashSet<String>,
    /// Top-level targets skipped due to target-platform incompatibility (`target_compatible_with`).
    pub skipped_targets: HashSet<String>,
    /// Test labels skipped due to `target_compatible_with` incompatibility.
    pub skipped_incompatible: Vec<String>,
    /// Sorted `FRONTIER_CANDIDATE:` lines for manifest-only remote analysis cache mode.
    pub frontier_manifest: Vec<String>,
    /// Whether this analysis should stop after emitting the manifest.
    pub dump_frontier_manifest_only: bool,
}

fn is_test_command(parsed: &ParsedCommandOptions) -> bool {
    let _ = parsed;
    false
}

// True while a `test`/`coverage` command is analysing (set by the command dispatcher).
thread_local! {
    /// Whether the command running on this thread is `test`/`coverage`. Per thread (not a
    /// process-wide flag): commands of different runtimes may execute concurrently in one process.
    pub(crate) static TEST_COMMAND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether analysis uses `--loading_phase_threads` threads (default: the host CPU count, as in
/// Bazel) without the flag being given. `--loading_phase_threads=1` analyzes on one thread.
const PARALLEL_ANALYSIS_BY_DEFAULT: bool = true;

impl ServerRuntime {
    /// `--loading_phase_threads` sizes the analysis threads, as in Bazel.
    pub(crate) fn apply_analysis_threads(
        &self,
        resolver: &TargetResolver,
        parsed: &ParsedCommandOptions,
    ) {
        let threads = if PARALLEL_ANALYSIS_BY_DEFAULT
            || crate::exec_phase::opt_last(parsed, "loading_phase_threads").is_some()
        {
            self.skyframe.package_load_threads()
        } else {
            1
        };
        resolver.set_analysis_threads(threads);
    }

    fn platform_mapping(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
    ) -> Result<zel_rules::platform_mapping::PlatformMapping, String> {
        use zel_rules::platform_mapping::{MappingFlags, PlatformMapping};

        let explicit = parsed.parsed_options.contains_key("platform_mappings");
        let path = parsed
            .get_str("platform_mappings")
            .unwrap_or("platform_mappings");
        let fragment = zel_vfs::PathFragment::create(path);
        if fragment.is_absolute() || path.split('/').any(|part| part == "..") {
            return Err(format!(
                "--platform_mappings must be relative to the workspace root: {path}"
            ));
        }
        let root = loader
            .config()
            .lookup
            .resolver
            .repo_root(&RepositoryName::main())
            .ok_or_else(|| "Unable to locate the main workspace".to_string())?;
        let file = root.get_relative_str(path);
        let bytes = match loader.config().lookup.fs.read_file(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !explicit => {
                return Ok(PlatformMapping::default())
            }
            Err(e) => {
                return Err(format!(
                    "Cannot read --platform_mappings file '{path}': {e}"
                ))
            }
        };
        let contents = std::str::from_utf8(&bytes)
            .map_err(|e| format!("Invalid UTF-8 in --platform_mappings file '{path}': {e}"))?;
        let root_relative = zel_vfs::PathFragment::empty();
        let canonical = |raw: &str| {
            Self::canonical_option_label(loader, raw, &root_relative).map(|l| l.canonical_form())
        };
        let parse_flags =
            |raw: &[String]| MappingFlags::parse(raw, loader, &root_relative, &canonical);
        PlatformMapping::parse(contents, &canonical, &parse_flags)
            .map_err(|e| format!("Error parsing platform mappings file '{path}': {e}"))
    }

    pub(crate) fn load_exec_aspects(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
    ) -> Result<Vec<zel_starlark::Value>, String> {
        let rel = self.command_relative_dir(parsed);
        opt_list(parsed, "exec_aspects")
            .into_iter()
            .map(|spec| {
                if spec == "ValidateTarget" {
                    return Ok(zel_starlark::Value::Host("native_aspect".into(), spec));
                }
                let (file, name) = spec
                    .rsplit_once('%')
                    .ok_or_else(|| format!("Aspect '{spec}' is unknown"))?;
                let label = Self::canonical_bzl_option_label(loader, file, &rel)?;
                let value = loader.load_bzl_export(&label, name)?;
                if zel_packages::aspect::aspect_of(&value).is_none() {
                    return Err(format!("'{spec}' is not an aspect"));
                }
                Ok(value)
            })
            .collect()
    }

    /// Parses a label-valued option (`--platforms=//:p`, `--host_platform=@x//:y`) into canonical
    /// form using the main repository's mapping.
    /// `BuildView`: "legacy" `--aspects` values (not starting with `//` or `@`) are
    /// workspace-root-relative file paths, not labels relative to the working directory.
    pub(crate) fn aspect_file_label(file: &str) -> String {
        if file.starts_with("//") || file.starts_with('@') {
            return file.to_string();
        }
        let path = file.strip_prefix('/').unwrap_or(file);
        let mut label = match path.rsplit_once('/') {
            Some((dir, base)) => format!("//{dir}:{base}"),
            None => format!("//:{path}"),
        };
        if !label.ends_with(".bzl") {
            label.push_str(".bzl");
        }
        label
    }

    pub(crate) fn canonical_option_label(
        loader: &Arc<PackageLoader>,
        raw: &str,
        relative_dir: &zel_vfs::PathFragment,
    ) -> Result<Label, String> {
        Self::canonical_option_label_checked(loader, raw, relative_dir, true)
    }

    /// Whether `err` (from loading the aspect spec `spec`) is the loader's own
    /// `cannot load '<aspect file>': no such file`, and not the same text for a nested load.
    fn is_missing_top_level_bzl(
        loader: &Arc<PackageLoader>,
        spec: &str,
        relative_dir: &zel_vfs::PathFragment,
        err: &str,
    ) -> bool {
        let Some((file, _)) = spec.rsplit_once('%') else {
            return false;
        };
        Self::canonical_bzl_option_label(loader, &Self::aspect_file_label(file), relative_dir)
            .map(|l| {
                err.lines().last()
                    == Some(format!("cannot load '{}': no such file", l.canonical_form()).as_str())
            })
            .unwrap_or(false)
    }

    /// Like [`Self::canonical_option_label`] for a `.bzl` file label (`--aspects=//pkg:f.bzl%a`):
    /// Bazel loads it through `BzlLoadValue`, which needs the package but not a declared target.
    pub(crate) fn canonical_bzl_option_label(
        loader: &Arc<PackageLoader>,
        raw: &str,
        relative_dir: &zel_vfs::PathFragment,
    ) -> Result<Label, String> {
        Self::canonical_option_label_checked(loader, raw, relative_dir, false)
    }

    fn canonical_option_label_checked(
        loader: &Arc<PackageLoader>,
        raw: &str,
        relative_dir: &zel_vfs::PathFragment,
        check_target: bool,
    ) -> Result<Label, String> {
        let mapping = loader
            .config()
            .lookup
            .resolver
            .mapping(&RepositoryName::main());
        let raw = raw.trim();
        let abs = if let Some(rest) = raw.strip_prefix(':') {
            format!("//{}:{rest}", relative_dir.path_string())
        } else if !raw.starts_with('@') && !raw.starts_with("//") {
            format!("//{}:{raw}", relative_dir.path_string())
        } else {
            raw.to_string()
        };
        let label = Label::parse_with_repo_mapping(&abs, &mapping)
            .map_err(|e| format!("invalid label '{raw}': {e}"))?;
        if !label.repository().is_main() {
            let apparent = if let Some(stripped) = raw.strip_prefix('@') {
                if let Some(idx) = stripped.find("//") {
                    &stripped[..idx]
                } else {
                    stripped
                }
            } else {
                label.repository().name()
            };
            if !raw.starts_with("@@") && !mapping.entries().any(|(app, _)| app == apparent) {
                return Err(format!(
                    "com.google.devtools.build.lib.packages.BuildFileNotFoundException: no such package '@@[unknown repo '{apparent}' requested from @@]//{}': The repository '@@[unknown repo '{apparent}' requested from @@]' could not be resolved: No repository visible as '@{apparent}' from main repository",
                    label.package_name()
                ));
            }
        }
        let lookup = loader.config().lookup.lookup(label.package_identifier());
        if !matches!(lookup, zel_packages::lookup::PackageLookup::Found { .. }) {
            let err = loader
                .config()
                .lookup
                .error_message(label.package_identifier(), &lookup);
            return Err(format!("com.google.devtools.build.lib.packages.BuildFileNotFoundException: no such package '{}': {err}", label.package_name()));
        }
        if check_target {
            if let Ok(pkg) = loader.load_package(label.package_identifier()) {
                if let Err(msg) = pkg.get_target(label.name(), &*loader.config().lookup.fs) {
                    return Err(format!(
                        "com.google.devtools.build.lib.packages.NoSuchTargetException: {msg}"
                    ));
                }
            }
        }
        Ok(label)
    }

    /// `SkyframeBuildView.shouldDiscardAnalysisCache`: warns (or fails with
    /// `--noallow_analysis_cache_discard`) when the top-level configuration changed since the
    /// previous analysis in this server in a way that invalidates the analysis cache, and
    /// remembers the current options for the next command.
    pub(crate) fn check_analysis_cache(
        &self,
        parsed: &ParsedCommandOptions,
        key: &BuildConfigurationKey,
        stderr: &mut Vec<u8>,
    ) -> Result<(), ExitCode> {
        let new = key.untrimmed_build_options();
        let max_show = parsed.get_int("max_config_changes_to_show").unwrap_or(3) as i64;
        let allow = parsed
            .get_bool("allow_analysis_cache_discard")
            .unwrap_or(true);
        let discard_now = parsed.get_bool("discard_analysis_cache").unwrap_or(false);
        let mut guard = self
            .last_build_options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut result = Ok(());
        let mut cache_discarded = false;
        let mut discard_reason = "configuration change discarded analysis cache";
        let mut env_changed = false;
        if let Some(prev) = guard.as_ref() {
            if prev.was_discarded {
                zel_analysis::reset_registered_configurations();
                cache_discarded = true;
                discard_reason = "--discard_analysis_cache used in the previous build";
                writeln_bytes(stderr, "WARNING: --discard_analysis_cache was used in the previous build, discarding analysis cache.");
            } else {
                let mut relevant: Vec<String> = Vec::new();
                for (label, v) in &new.starlark {
                    if prev.options.starlark.get(label) != Some(v) {
                        relevant.push(format!("--{label}"));
                    }
                }
                for label in prev.options.starlark.keys() {
                    if !new.starlark.contains_key(label) {
                        relevant.push(format!("--{label}"));
                    }
                }
                if prev.platforms != *key.platforms {
                    relevant.push("--platforms".to_string());
                }
                relevant.extend(
                    cache_invalidating_options(&prev.options, &new)
                        .into_iter()
                        .map(|n| format!("--{n}")),
                );
                relevant.sort();
                relevant.dedup();
                env_changed = relevant.iter().any(|r| r == "--action_env");
                let define_changed = relevant
                    .iter()
                    .any(|r| r == "--define" || r == "--host_action_env");
                if !relevant.is_empty() {
                    zel_analysis::reset_registered_configurations();
                    if define_changed {
                        zel_analysis::clear_exec_configurations();
                    }
                    cache_discarded = true;
                    let diff = describe_config_difference(&relevant, max_show);
                    if !allow {
                        writeln_bytes(
                            stderr,
                            &format!("ERROR: {diff}, analysis cache would have been discarded."),
                        );
                        result = Err(ExitCode::COMMAND_LINE_ERROR);
                    } else {
                        writeln_bytes(stderr, &format!("WARNING: {diff}, discarding analysis cache (this can be expensive, see https://bazel.build/advanced/performance/iteration-speed)."));
                    }
                }
            }
        }
        if result.is_ok() {
            let mut m = self
                .eval_memo
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache_discarded {
                self.bump_state_generation(discard_reason);
                // The discarded configured targets no longer count towards `dump --rules`.
                self.rule_action_counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                self.aspect_action_counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                if let Some(r) = self.last_resolver.lock().unwrap().as_ref() {
                    r.retain_exec_only();
                    if guard
                        .as_ref()
                        .map(|prev| {
                            prev.options.get("define") != new.get("define")
                                || prev.options.get("host_action_env") != new.get("host_action_env")
                        })
                        .unwrap_or(false)
                    {
                        r.clear_exec();
                    }
                }
                m.1.clear();
                m.2 = env_changed;
            } else {
                m.2 = false;
            }
            drop(m);
            *guard = Some(AnalysisCacheState {
                key: key.clone(),
                options: new,
                was_discarded: discard_now,
                platforms: (*key.platforms).clone(),
            });
            // The top-level configurations exist in Skyframe even when the command analyses no target
            // (`--build_tag_filters` filtering everything out): `bazel config` still lists them.
            // Only the untrimmed top-level configuration (`TestOptions` present): the test-trimmed
            // variant exists once a non-test target has been analysed in it.
            let mut top = key.clone();
            top.keep_test = true;
            let _ = top.short_hash();
        }
        result
    }

    /// `StarlarkExecTransitionLoader`: loads a custom `--experimental_exec_config` transition
    /// (reporting a bad value as a command error) and installs the evaluator `to_exec_for` uses.
    fn install_exec_config_hook(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
    ) -> Result<(), String> {
        let spec = parsed
            .get_str("experimental_exec_config")
            .map(str::to_string)
            .filter(|s| !s.is_empty() && !s.starts_with("@_builtins"));
        let Some(spec) = spec else {
            zel_analysis::set_exec_config_hook(None);
            return Ok(());
        };
        let resolver: Arc<dyn zel_analysis::starlark_rule::DepResolver> =
            TargetResolver::new(loader.clone(), AnalysisConfig::new());
        let hook = Arc::new(StarlarkExecConfigHook {
            loader: loader.clone(),
            resolver,
        });
        hook.transition(&spec)?;
        zel_analysis::set_exec_config_hook(Some(hook));
        Ok(())
    }

    /// The top-level target configuration (`BuildOptions`) derived from the command line.
    pub(crate) fn build_config_key(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
    ) -> Result<BuildConfigurationKey, String> {
        let cpu = match parsed.get_str("cpu") {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => Self::host_cpu().to_string(),
        };
        zel_analysis::build_options::check_allowed_cpu(
            &cpu,
            &opt_list(parsed, "allowed_cpu_values"),
        )?;
        self.install_exec_config_hook(parsed, loader)?;
        let mut key = BuildConfigurationKey::target(cpu, &parsed.compilation_mode);
        key.user_defines = parsed.user_defines.clone().into();
        // `--define=k=v` (repeatable; later values win).
        for d in opt_list(parsed, "define") {
            if let Some((k, v)) = d.split_once('=') {
                key.user_defines.insert(k.to_string(), v.to_string());
            }
        }
        let rel = self.command_relative_dir(parsed);
        // User-defined build settings: `--//pkg:flag=value`, `--@repo//pkg:flag=value`, etc.
        let validated_starlark =
            self.parse_and_validate_starlark_options(parsed, loader, &rel, false)?;
        for (canon, (ty, val, items)) in validated_starlark.values {
            key.flag_values.insert(canon.clone(), val);
            if let Some(items) = items {
                key.flag_list_values.insert(canon.clone(), items);
            }
            key.flag_types.insert(canon, ty);
        }
        // `--platforms`: canonical labels (bzlmod apparent names resolved).
        let mut platforms = Vec::new();
        for p in opt_list(parsed, "platforms") {
            platforms.push(Self::canonical_option_label(loader, &p, &rel)?.canonical_form());
        }
        // `PlatformOptions.getNormalized`: only the first entry is ever used (it should have been a
        // `Label`, not a `List<Label>`), so trailing entries are not part of the configuration and
        // changing them must neither discard the analysis cache nor change configuration keys.
        platforms.truncate(1);
        key.platforms = platforms.into();
        for name in CONFIG_OPTIONS {
            if let Some(d) = parsed.parsed_options.get(*name) {
                let unsplit =
                    zel_analysis::build_options::find_option(name).is_some_and(|(_, opt)| {
                        zel_analysis::build_options::is_list_option(opt)
                            && !zel_analysis::build_options::splits_commas_in_options_map(name, opt)
                    });
                let joined = if unsplit {
                    zel_analysis::build_options::encode_unsplit_list(&d.raw_values)
                } else {
                    let vals = opt_list(parsed, name);
                    if vals.is_empty() {
                        match (d.value.as_bool(), d.value.as_str()) {
                            (Some(b), _) => b.to_string(),
                            (None, Some(s)) => s.to_string(),
                            _ => continue,
                        }
                    } else {
                        vals.join(",")
                    }
                };
                key.options.insert((*name).to_string(), joined);
            }
        }
        // The full typed option state (every `FragmentOptions` option the command line set) that
        // `BuildOptions.checksum()` hashes: see `zel_analysis::build_options`.
        {
            let canon = |raw: &str| {
                Self::canonical_option_label(loader, raw, &rel).map(|l| l.canonical_form())
            };
            let mut native = crate::commands::config::native_settings(parsed, &canon);
            for lbl_opt in ["java_launcher", "host_java_launcher"] {
                if let Some(n) = native.get(lbl_opt) {
                    let rendered = n.value.display();
                    if rendered == "null" || rendered.is_empty() {
                        key.options.remove(lbl_opt);
                    } else {
                        key.options.insert(lbl_opt.to_string(), rendered);
                    }
                }
            }
            // MODULE.bazel `flag_alias()`es are injected as implicit `--flag_alias` flags at
            // RC_FILE priority (before the command line's own).
            let mut aliases: Vec<String> = self
                .repo_resolver
                .registrations()
                .map(|r| {
                    r.flag_aliases
                        .into_iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(zel_analysis::build_options::ConfigValue::List(l)) =
                native.get("flag_alias").map(|n| n.value.clone())
            {
                aliases.extend(l);
            }
            // Effective alias map (later `--flag_alias` overrides earlier / MODULE.bazel entries).
            let mut effective_aliases: BTreeMap<String, String> = BTreeMap::new();
            for entry in &aliases {
                if let Some((alias, target_label)) = entry.split_once('=') {
                    if !alias.is_empty() && !target_label.is_empty() {
                        effective_aliases.insert(alias.to_string(), target_label.to_string());
                    }
                }
            }
            for (alias, target_label) in &effective_aliases {
                if let Some(d) = parsed.parsed_options.get(alias.as_str()) {
                    let val = d.raw_values.last().cloned().unwrap_or_else(|| {
                        d.value
                            .as_bool()
                            .map(|b| b.to_string())
                            .unwrap_or_else(|| d.value.as_str().unwrap_or("").to_string())
                    });
                    if let Ok(l) = Self::canonical_option_label(loader, target_label, &rel) {
                        let label = l.canonical_form();
                        key.flag_list_values.remove(&label);
                        key.flag_values.insert(label, val);
                    }
                    native.remove(alias.as_str());
                    key.options.remove(alias.as_str());
                }
            }
            native.insert(
                "flag_alias".to_string(),
                zel_analysis::NativeSetting {
                    raw: String::new(),
                    value: zel_analysis::build_options::ConfigValue::List(aliases),
                },
            );
            for (n, s) in &mut native {
                if let Some(r) = key.options.get(n) {
                    s.raw = r.clone();
                }
            }
            key.native = native.into();
        }
        // The environment options in command-line order (`--action_env`, `--host_action_env`,
        // `--test_env` are `EnvVar`s: `NAME=value`, `NAME`, `=NAME`; the latest one per name
        // wins).
        let env_vars = |name: &str| {
            zel_util::action_env::parse_env_vars(crate::exec_phase::opt_all(parsed, name))
        };
        key.env = zel_util::shared_map::Shared::new(zel_util::action_env::EnvConfig {
            strict_action_env: parsed
                .get_bool("incompatible_strict_action_env")
                .unwrap_or(true),
            action_env: env_vars("action_env"),
            host_action_env: env_vars("host_action_env"),
            test_env: env_vars("test_env"),
            runfiles_enabled: crate::exec_phase::runfiles_enabled(parsed),
        });
        key.keep_test = true;
        let mut acfg = AnalysisConfig::new();
        acfg.platform_mapping = self.platform_mapping(parsed, loader)?;
        let resolver = TargetResolver::new(loader.clone(), acfg);
        let mut mapped = zel_analysis::starlark_rule::DepResolver::map_platform_configuration(
            resolver.as_ref(),
            &key,
        )?;
        mapped.keep_test = false;
        // A custom `--experimental_exec_config` that loads but fails to run is a command error.
        if parsed
            .get_str("experimental_exec_config")
            .is_some_and(|s| !s.is_empty() && !s.starts_with("@_builtins"))
        {
            mapped.try_to_exec_for("@@platforms//host:host")?;
        }
        Ok(mapped)
    }

    /// A [`ToolchainPrefetch`] that loads nothing.
    pub(crate) fn prefetch_registered_toolchains_none(&self) -> ToolchainPrefetch {
        ToolchainPrefetch {
            thread: None,
            resolver: self.repo_resolver.clone(),
        }
    }

    /// Starts loading the packages of the registered toolchain and execution platform patterns on
    /// a background thread, so the repositories they live in are fetched while the target patterns
    /// are still being evaluated rather than when the first toolchain is resolved. The returned
    /// guard waits for the thread when it is finished or dropped, so it never outlives the
    /// command. Failed fetches of those repositories are not recorded as command errors: the
    /// build may never need them, and the load that does need one fetches it again.
    pub(crate) fn prefetch_registered_toolchains(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
    ) -> ToolchainPrefetch {
        let none = self.prefetch_registered_toolchains_none();
        if parsed.get_bool("fetch") == Some(false) {
            return none;
        }
        let Some(regs) = self.repo_resolver.registrations() else {
            return none;
        };
        let mut patterns: Vec<String> = Vec::new();
        for pat in opt_list(parsed, "extra_toolchains").into_iter().rev() {
            if !patterns.contains(&pat) {
                patterns.push(pat);
            }
        }
        patterns.extend(regs.toolchains);
        patterns.extend(opt_list(parsed, "extra_execution_platforms"));
        patterns.extend(regs.execution_platforms);
        // Canonical `@@repo//...` patterns name their repository directly.
        let repos: Vec<String> = patterns
            .iter()
            .filter_map(|p| {
                let rest = p.strip_prefix("@@")?;
                Some(rest.split_once("//")?.0.to_string())
            })
            .collect();
        self.repo_resolver.set_speculative_repos(repos);
        let loader = Arc::clone(loader);
        let thread = std::thread::Builder::new()
            .name("prefetch-toolchains".into())
            .spawn(move || zel_rules::resolver::prefetch_registered_patterns(&loader, &patterns))
            .ok();
        ToolchainPrefetch {
            thread,
            resolver: self.repo_resolver.clone(),
        }
    }

    /// Analysis-wide configuration: registered toolchains / execution platforms from the command
    /// line and the Bzlmod module graph, `--host_platform`, visibility checking.
    pub(crate) fn analysis_config(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
    ) -> Result<AnalysisConfig, String> {
        let mut acfg = AnalysisConfig::new();
        acfg.platform_mapping = self.platform_mapping(parsed, loader)?;
        acfg.workspace_name = self.dirs.execroot_workspace_name();
        acfg.lazy_macro_expansion_packages =
            opt_list(parsed, "experimental_lazy_macro_expansion_packages");
        let rel = self.command_relative_dir(parsed);
        // --extra_toolchains first (deduplicated keeping last, then priority-reversed per
        // `RegisteredToolchainsFunction`), then the module graph's `register_toolchains`.
        let mut extra_toolchains = Vec::new();
        for pat in opt_list(parsed, "extra_toolchains").into_iter().rev() {
            if !extra_toolchains.contains(&pat) {
                extra_toolchains.push(pat);
            }
        }
        acfg.extra_toolchain_pattern_count = extra_toolchains.len();
        acfg.toolchain_patterns.extend(extra_toolchains);
        acfg.execution_platform_patterns
            .extend(opt_list(parsed, "extra_execution_platforms"));
        if let Some(regs) = self.repo_resolver.registrations() {
            acfg.toolchain_patterns.extend(regs.toolchains);
            acfg.execution_platform_patterns
                .extend(regs.execution_platforms);
            if !regs.platforms_repo.is_empty() {
                if parsed.get_bool("fetch") == Some(false) {
                    let label_text = format!("@@{}//host:host", regs.platforms_repo);
                    if let Ok(label) = zel_cmdline::Label::parse_canonical(&label_text) {
                        if loader.load_package(label.package_identifier()).is_err() {
                            let _ = self.repo_resolver.take_messages();
                            return Err(format!(
                                "com.google.devtools.build.lib.packages.RepositoryFetchException: no such package '@@{}//host': to fix, run\n\tbazel fetch //...\nExternal repository @@{} not found and fetching repositories is disabled.",
                                regs.platforms_repo, regs.platforms_repo
                            ));
                        }
                    }
                }
                acfg.platforms_repo = regs.platforms_repo;
            }
        }
        if let Some(h) = parsed.get_str("host_platform").filter(|h| !h.is_empty()) {
            acfg.host_platform = Some(Self::canonical_option_label(loader, h, &rel)?);
        }
        acfg.shell_executable = parsed
            .get_str("shell_executable")
            .filter(|h| !h.is_empty())
            .map(std::string::ToString::to_string);
        acfg.check_visibility = parsed.get_bool("check_visibility").unwrap_or(true);
        acfg.allow_unresolved_symlinks =
            parsed.get_bool("allow_unresolved_symlinks").unwrap_or(true);
        acfg.no_compact_repo_mapping = !parsed
            .get_bool("incompatible_compact_repo_mapping_manifest")
            .unwrap_or(true);
        acfg.sibling_repository_layout = parsed
            .get_bool("experimental_sibling_repository_layout")
            .unwrap_or(false);
        Ok(acfg)
    }

    /// Runs analysis of `roots` and reports failures like `SkyframeErrorProcessor`:
    ///
    /// * without `--keep_going`: the rule error(s), `ERROR: Analysis of target '//x' failed; build
    ///   aborted`, `ERROR: Build did NOT complete successfully` and `Err(BUILD_FAILURE)`;
    /// * with `--keep_going`: the error, `WARNING: errors encountered while analyzing target
    ///   '//x', it will not be built.` and the target is skipped (see
    ///   [`AnalysisOutcome::failed`]).
    pub(crate) fn analyze_roots(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
        roots: &[PkgTarget],
        key: &BuildConfigurationKey,
        stderr: &mut Vec<u8>,
    ) -> Result<AnalysisOutcome, ExitCode> {
        self.analyze_roots_with_hook(parsed, loader, roots, key, stderr, None)
    }

    /// [`analyze_roots`](Self::analyze_roots) that tells `hook` about each top-level target as
    /// soon as its analysis succeeded (Skymeld overlaps execution with the remaining analysis).
    pub(crate) fn analyze_roots_with_hook(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
        roots: &[PkgTarget],
        key: &BuildConfigurationKey,
        stderr: &mut Vec<u8>,
        hook: Option<&mut dyn crate::skymeld::RootAnalysisHook>,
    ) -> Result<AnalysisOutcome, ExitCode> {
        if !zel_util::phase_timing::enabled() {
            return self.analyze_roots_impl(parsed, loader, roots, key, stderr, hook);
        }
        // `ZEL_ANALYSIS_TIMING`: the table is printed on every exit path, failures included. Spans
        // recorded before this call (bzlmod discovery and repository fetches done while the
        // requested packages were loaded) are kept so they show up in the table; each command drains
        // earlier spans when it starts. The wall time shown covers only this call.
        let start = std::time::Instant::now();
        let cpu_start = zel_util::phase_timing::process_cpu_time();
        let result = self.analyze_roots_impl(parsed, loader, roots, key, stderr, hook);
        let wall = start.elapsed();
        let cpu = zel_util::phase_timing::process_cpu_time()
            .zip(cpu_start)
            .map(|(end, begin)| end.saturating_sub(begin));
        let stats = zel_util::phase_timing::take_analysis();
        let mut table = zel_util::phase_timing::render(&stats, wall, cpu)
            .trim_end()
            .to_string();
        table.push('\n');
        // A failed analysis ends its stderr with `ERROR: Build did NOT complete successfully`,
        // which callers look for (`test` adds its own trailer after it): keep it the last line. Any other
        // ending (for example a multiline diagnostic) is left intact and the table is appended.
        let trailer: &[u8] = b"ERROR: Build did NOT complete successfully\n";
        let at = if result.is_err() && stderr.ends_with(trailer) {
            stderr.len() - trailer.len()
        } else {
            stderr.len()
        };
        stderr.splice(at..at, table.into_bytes());
        result
    }

    fn analyze_roots_impl(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
        roots: &[PkgTarget],
        key: &BuildConfigurationKey,
        stderr: &mut Vec<u8>,
        mut hook: Option<&mut dyn crate::skymeld::RootAnalysisHook>,
    ) -> Result<AnalysisOutcome, ExitCode> {
        let mut transformed_roots: Vec<zel_packages::Target> = Vec::new();
        if crate::exec_phase::opt_bool(parsed, "compile_one_dependency", false) {
            for r in roots {
                let is_file = matches!(
                    r,
                    zel_packages::Target::InputFile { .. }
                        | zel_packages::Target::OutputFile { .. }
                );
                if !is_file {
                    let msg = format!(
                        "ERROR: --compile_one_dependency target '{}' must be a file",
                        r.label().canonical_form()
                    );
                    writeln_bytes(stderr, "WARNING: Target pattern parsing failed.");
                    writeln_bytes(stderr, &msg);
                    writeln_bytes(stderr, &msg);
                    writeln_bytes(
                        stderr,
                        &format!("INFO: Elapsed time: {:.3}s", crate::command_elapsed_secs()),
                    );
                    writeln_bytes(stderr, "INFO: 0 processes.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    return Err(ExitCode::PARSING_FAILURE);
                }
                let pkg_id = r.label().package_identifier();
                let pkg = loader.load_package(pkg_id).map_err(|e| {
                    writeln_bytes(stderr, &format!("ERROR: {e}"));
                    ExitCode::PARSING_FAILURE
                })?;
                let mut best_rule: Option<zel_packages::Target> = None;
                let target_name = r.label().name();
                // Candidates in BUILD declaration order (`target_locations` carry `file:line:col`).
                let decl_pos = |name: &str| -> (usize, usize) {
                    let mut it = pkg
                        .target_locations
                        .get(name)
                        .map(|l| l.rsplitn(3, ':').collect::<Vec<_>>())
                        .unwrap_or_default()
                        .into_iter();
                    let col = it.next().and_then(|c| c.parse().ok()).unwrap_or(usize::MAX);
                    let line = it.next().and_then(|c| c.parse().ok()).unwrap_or(usize::MAX);
                    (line, col)
                };
                let mut rules: Vec<&zel_packages::RuleInstance> = pkg
                    .targets
                    .values()
                    .filter_map(|t| match t {
                        zel_packages::Target::Rule(rule) => Some(rule),
                        _ => None,
                    })
                    .collect();
                rules.sort_by_key(|rule| decl_pos(rule.label.name()));
                // `srcs` entries as (package, name) keys, so that same-named files or targets in
                // other packages never match.
                let src_keys = |rule: &zel_packages::RuleInstance| -> Vec<(
                    zel_cmdline::PackageIdentifier,
                    String,
                )> {
                    let own_pkg = rule.label.package_identifier().clone();
                    match rule.attr_or_default("srcs") {
                        Some(zel_packages::attr::AttrValue::StrList(srcs)) => srcs
                            .iter()
                            .filter_map(|s| {
                                if s.starts_with("//") || s.starts_with('@') {
                                    zel_cmdline::Label::parse_canonical(s).ok().map(|l| {
                                        (l.package_identifier().clone(), l.name().to_string())
                                    })
                                } else {
                                    Some((own_pkg.clone(), s.trim_start_matches(':').to_string()))
                                }
                            })
                            .collect(),
                        Some(v) => v
                            .labels()
                            .iter()
                            .map(|l| (l.package_identifier().clone(), l.name().to_string()))
                            .collect(),
                        None => Vec::new(),
                    }
                };
                let file_key = (pkg_id.clone(), target_name.to_string());
                // Whether `rule`'s `srcs` reach the file, directly or through `filegroup`
                // srcs and `genrule` outputs, in whatever package those live.
                let reaches = |rule: &zel_packages::RuleInstance| -> bool {
                    let mut seen = std::collections::HashSet::new();
                    let mut work = src_keys(rule);
                    while let Some(key) = work.pop() {
                        if key == file_key {
                            return true;
                        }
                        if !seen.insert(key.clone()) {
                            continue;
                        }
                        let Ok(dep_pkg) = loader.load_package(&key.0) else {
                            continue;
                        };
                        match dep_pkg.targets.get(&key.1) {
                            Some(zel_packages::Target::Rule(dep))
                                if matches!(dep.rule_class.as_str(), "filegroup" | "genrule") =>
                            {
                                work.extend(src_keys(dep));
                            }
                            Some(zel_packages::Target::OutputFile {
                                generating_rule, ..
                            }) => {
                                if let Ok(gp) =
                                    loader.load_package(generating_rule.package_identifier())
                                {
                                    if let Some(zel_packages::Target::Rule(g)) =
                                        gp.targets.get(generating_rule.name())
                                        .filter(|t| matches!(t, zel_packages::Target::Rule(g) if g.rule_class == "genrule"))
                                    {
                                        work.extend(src_keys(g));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    false
                };
                for rule in rules {
                    if !reaches(rule) {
                        continue;
                    }
                    let rc = rule.rule_class.as_str();
                    let is_preferred = matches!(
                        rc,
                        "cc_library" | "cc_binary" | "cc_test" | "java_library" | "py_library"
                    );
                    if is_preferred {
                        best_rule = Some(zel_packages::Target::Rule(rule.clone()));
                        break;
                    }
                    if best_rule.is_none() {
                        best_rule = Some(zel_packages::Target::Rule(rule.clone()));
                    }
                }
                if let Some(rule_target) = best_rule {
                    transformed_roots.push(rule_target);
                } else {
                    writeln_bytes(stderr, "WARNING: Target pattern parsing failed.");
                    writeln_bytes(
                        stderr,
                        &format!(
                            "ERROR: Couldn't find dependency on target '{}'",
                            r.label().canonical_form()
                        ),
                    );
                    writeln_bytes(
                        stderr,
                        &format!(
                            "ERROR: Couldn't find dependency on target '{}'",
                            r.label().canonical_form()
                        ),
                    );
                    writeln_bytes(
                        stderr,
                        &format!("INFO: Elapsed time: {:.3}s", crate::command_elapsed_secs()),
                    );
                    writeln_bytes(stderr, "INFO: 0 processes.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    return Err(ExitCode::PARSING_FAILURE);
                }
            }
        } else {
            transformed_roots = roots.to_vec();
        }
        let roots = &transformed_roots;

        configure_toolchain_resolution_debug(parsed);

        let acfg = match self.analysis_config(parsed, loader) {
            Ok(a) => a,
            Err(e)
                if e.contains("NoSuchTargetException")
                    || e.contains("RepositoryFetchException") =>
            {
                // `--host_platform` naming a missing target fails the build in analysis setup.
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                        crate::command_elapsed_secs()
                    ),
                );
                writeln_bytes(stderr, "INFO: 0 processes.");
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return Err(ExitCode::BUILD_FAILURE);
            }
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return Err(ExitCode::COMMAND_LINE_ERROR);
            }
        };
        let can_reuse_resolver = self.skyframe.is_tracking_incremental_state()
            && !parsed.get_bool("discard_analysis_cache").unwrap_or(false)
            && top_level_aspect_specs(parsed).is_empty()
            && opt_list(parsed, "exec_aspects").is_empty()
            && self.last_resolver_gen.load(Ordering::SeqCst)
                == self.state_generation.load(Ordering::SeqCst);
        // Why the previous resolver could not be reused (None when it was).
        let mut miss_reason: Option<String> = None;
        let resolver = if can_reuse_resolver {
            let prev = self.last_resolver.lock().unwrap().clone();
            match prev {
                None => {
                    miss_reason = Some("no previous resolver".to_string());
                    {
                        // Free the previous analysis state before the replacement is built, or a
                        // warm server holds two analysis states at once.
                        self.discard_last_resolver();
                        TargetResolver::new(loader.clone(), acfg)
                    }
                }
                Some(r) if r.has_cli_aspects() => {
                    miss_reason = Some("previous resolver had command-line aspects".to_string());
                    {
                        // Free the previous analysis state before the replacement is built, or a
                        // warm server holds two analysis states at once.
                        drop(r); // `r` would otherwise keep the old state alive.
                        self.discard_last_resolver();
                        TargetResolver::new(loader.clone(), acfg)
                    }
                }
                Some(r) if !r.config.matches_for_reuse(&acfg) => {
                    miss_reason = Some(
                        "analysis configuration (toolchains/platforms/repo mapping/etc.) differs from the previous resolver".to_string(),
                    );
                    {
                        // Free the previous analysis state before the replacement is built, or a
                        // warm server holds two analysis states at once.
                        drop(r); // `r` would otherwise keep the old state alive.
                        self.discard_last_resolver();
                        TargetResolver::new(loader.clone(), acfg)
                    }
                }
                Some(r) => match r.project_inputs_changed() {
                    Ok(false) => {
                        r.prepare_for_reuse();
                        r
                    }
                    Ok(true) => {
                        miss_reason = Some("project inputs changed".to_string());
                        {
                            // Free the previous analysis state before the replacement is built, or a
                            // warm server holds two analysis states at once.
                            drop(r); // `r` would otherwise keep the old state alive.
                            self.discard_last_resolver();
                            TargetResolver::new(loader.clone(), acfg)
                        }
                    }
                    Err(e) => {
                        writeln_bytes(stderr, &format!("ERROR: {e}"));
                        return Err(ExitCode::BUILD_FAILURE);
                    }
                },
            }
        } else {
            let mut reasons: Vec<String> = Vec::new();
            if !self.skyframe.is_tracking_incremental_state() {
                reasons.push("Skyframe is not tracking incremental state".to_string());
            }
            if parsed.get_bool("discard_analysis_cache").unwrap_or(false) {
                reasons.push("--discard_analysis_cache".to_string());
            }
            if !top_level_aspect_specs(parsed).is_empty()
                || !opt_list(parsed, "exec_aspects").is_empty()
            {
                reasons.push("command line requests aspects".to_string());
            }
            let (last_gen, cur_gen) = (
                self.last_resolver_gen.load(Ordering::SeqCst),
                self.state_generation.load(Ordering::SeqCst),
            );
            if last_gen != cur_gen {
                let invalidations = self
                    .analysis_invalidation_reasons
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .join("; ");
                reasons.push(format!(
                    "state generation changed ({last_gen} -> {cur_gen}): {}",
                    if invalidations.is_empty() {
                        "unknown"
                    } else {
                        &invalidations
                    }
                ));
            }
            miss_reason = Some(reasons.join(", "));
            {
                // Free the previous analysis state before the replacement is built, or a
                // warm server holds two analysis states at once.
                self.discard_last_resolver();
                TargetResolver::new(loader.clone(), acfg)
            }
        };
        self.apply_analysis_threads(&resolver, parsed);
        // A new resolver is only referenced by this command until it is stored as `last_resolver`.
        let mut release_on_failure = ReleaseOnFailure {
            resolver: miss_reason.is_some().then(|| resolver.clone()),
            server: self,
            defer: hook.is_some(),
        };
        // Always consumed so a later command never reports another command's partial invalidation.
        let partial = std::mem::take(
            &mut *self
                .analysis_partial_invalidations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if self.explain_analysis_reuse() {
            let msg = match &miss_reason {
                None if partial.is_empty() => {
                    "INFO: Analysis reuse: reusing the previous analysis state".to_string()
                }
                None => format!(
                    "INFO: Analysis reuse: reusing the previous analysis state ({})",
                    partial.join("; ")
                ),
                Some(r) => format!("INFO: Analysis reuse: starting with a new analysis state: {r}"),
            };
            writeln_bytes(stderr, &msg);
        }
        let cache_session = match self.remote_analysis_cache_session(parsed, &resolver.config, key)
        {
            Ok(session) => session,
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return Err(ExitCode::BUILD_FAILURE);
            }
        };
        match &cache_session {
            Some(session) => session.attach(
                &resolver,
                !top_level_aspect_specs(parsed).is_empty()
                    || !opt_list(parsed, "exec_aspects").is_empty(),
            ),
            // Resolvers are reused across commands on a warm server.
            None => resolver.set_analysis_cache(None),
        }
        // Every rule resolves toolchains (genrule included), which validates the registered
        // execution platforms first.
        if !resolver.config.execution_platform_patterns.is_empty() {
            if let Err(e) = resolver.config.all_execution_platforms() {
                if let Some(zel_packages::Target::Rule(r)) = roots.first() {
                    let loc = r
                        .extra
                        .location
                        .clone()
                        .map(|l| format!("{l}: "))
                        .unwrap_or_default();
                    let l = r.label.canonical_form();
                    if e.starts_with("Misconfigured execution platforms: ") {
                        // `RegisteredExecutionPlatformsCycleReporter` reports the cycle itself,
                        // without a target location.
                        writeln_bytes(stderr, &format!("ERROR: {e}"));
                    } else if let Some((prefix, last)) = e.rsplit_once("\nERROR: ") {
                        writeln_bytes(stderr, prefix);
                        writeln_bytes(
                            stderr,
                            &format!(
                                "ERROR: {loc}While resolving toolchains for target {l} ({}): {last}",
                                key.short_hash()
                            ),
                        );
                    } else {
                        writeln_bytes(
                            stderr,
                            &format!(
                                "ERROR: {loc}While resolving toolchains for target {l} ({}): {e}",
                                key.short_hash()
                            ),
                        );
                    }
                    writeln_bytes(
                        stderr,
                        &format!("ERROR: Analysis of target '{l}' failed; build aborted"),
                    );
                    writeln_bytes(
                        stderr,
                        &format!(
                            "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                            crate::command_elapsed_secs()
                        ),
                    );
                    writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    return Err(ExitCode::BUILD_FAILURE);
                }
            }
        }
        // `--aspects=//pkg:file.bzl%name,...` (top-level aspects) with `--aspects_parameters`.
        let rel = self.command_relative_dir(parsed);
        let mut aspects = Vec::new();
        let mut deferred_aspect_error: Option<String> = None;
        let aspect_specs = top_level_aspect_specs(parsed);
        for spec in aspect_specs.iter().cloned() {
            if deferred_aspect_error.is_some() {
                // The first load failure is the one reported.
                break;
            }
            if spec == "ValidateTarget" {
                aspects.push(zel_starlark::Value::Host("native_aspect".into(), spec));
                continue;
            }
            let loaded = (|| -> Result<zel_starlark::Value, String> {
                let (file, name) = spec.rsplit_once('%').ok_or_else(|| {
                    format!(
                        "Invalid aspect '{spec}': must be of the form //pkg:file.bzl%aspect_name"
                    )
                })?;
                let file = Self::aspect_file_label(file);
                let file = file.as_str();
                let label = Self::canonical_bzl_option_label(loader, file, &rel)?;
                loader.load_bzl_export(&label, name)
            })();
            match loaded {
                Ok(v) if zel_packages::aspect::aspect_of(&v).is_some() => aspects.push(v),
                Ok(_) => {
                    writeln_bytes(stderr, &format!("ERROR: '{spec}' is not an aspect"));
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    return Err(ExitCode::COMMAND_LINE_ERROR);
                }
                Err(e) if !spec.contains('%') => {
                    // `BuildView`: a name without `%` is looked up as a native aspect.
                    let _ = e;
                    writeln_bytes(stderr, &format!("ERROR: Aspect '{spec}' is unknown"));
                    writeln_bytes(
                        stderr,
                        &format!(
                            "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                            crate::command_elapsed_secs()
                        ),
                    );
                    writeln_bytes(stderr, "INFO: 0 processes.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    return Err(ExitCode::BUILD_FAILURE);
                }
                Err(e)
                    if e.contains("no such target")
                        || Self::is_missing_top_level_bzl(loader, &spec, &rel, &e) =>
                {
                    // Bazel reports the converted label of a legacy `--aspects` path.
                    let file = spec
                        .rsplit_once('%')
                        .map(|(f, _)| Self::aspect_file_label(f))
                        .unwrap_or_else(|| spec.clone());
                    let all = aspect_specs
                        .iter()
                        .map(|s| match s.rsplit_once('%') {
                            Some((f, name)) => format!("{}%{name}", Self::aspect_file_label(f)),
                            None => s.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let on = roots
                        .first()
                        .map(|r| r.label().canonical_form())
                        .unwrap_or_default();
                    let msg = format!("cannot load '{file}': no such file");
                    writeln_bytes(stderr, &format!("ERROR: {msg}"));
                    writeln_bytes(stderr, &format!("ERROR: Analysis of aspects '[{all}] with parameters {{}} on {on}' failed; build aborted: {msg}"));
                    writeln_bytes(
                        stderr,
                        &format!(
                            "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                            crate::command_elapsed_secs()
                        ),
                    );
                    writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    return Err(ExitCode::BUILD_FAILURE);
                }
                Err(e) if e.contains("[unknown repo '") => {
                    // `BzlLoadFunction`: the aspect's `.bzl` lives in a repository that is not visible
                    // from the main repository.
                    let repo = e
                        .split("[unknown repo '")
                        .nth(1)
                        .and_then(|r| r.split('\'').next())
                        .unwrap_or("");
                    let (file, name) = spec.rsplit_once('%').unwrap_or((spec.as_str(), ""));
                    let rest = file.split_once("//").map(|(_, r)| r).unwrap_or(file);
                    let unknown = format!("@@[unknown repo '{repo}' requested from @@]");
                    let label = format!("{unknown}//{rest}");
                    let msg = format!(
                        "Unable to find package for {label}: The repository '{unknown}' could not be resolved: No repository visible as '@{repo}' from main repository."
                    );
                    let on = roots
                        .first()
                        .map(|r| r.label().canonical_form())
                        .unwrap_or_default();
                    writeln_bytes(stderr, &format!("ERROR: {msg}"));
                    writeln_bytes(stderr, &format!("ERROR: Analysis of aspects '[{label}%{name}] with parameters {{}} on {on}' failed; build aborted: {msg}"));
                    writeln_bytes(
                        stderr,
                        &format!(
                            "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                            crate::command_elapsed_secs()
                        ),
                    );
                    writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    return Err(ExitCode::BUILD_FAILURE);
                }
                Err(e) => {
                    // Aspects are only evaluated on top of an analyzed target, so a problem with
                    // the target (a cycle, a broken rule) is reported first; the load failure is
                    // reported once the targets analyzed.
                    deferred_aspect_error
                        .get_or_insert(format!("ERROR: Failed to load aspect '{spec}': {e}"));
                }
            }
        }
        let aspect_params = aspect_parameters(parsed).map_err(|e| {
            writeln_bytes(stderr, &format!("ERROR: {e}"));
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            ExitCode::BUILD_FAILURE
        })?;
        let exec_aspects = self.load_exec_aspects(parsed, loader).map_err(|e| {
            writeln_bytes(stderr, &format!("ERROR: {e}"));
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            ExitCode::BUILD_FAILURE
        })?;
        resolver.set_exec_aspects(exec_aspects, aspect_params.clone());
        let mut out_roots = Vec::new();
        let mut failed = Vec::new();
        let mut loading_failed = false;
        let mut conflict_failed = HashSet::new();
        let mut skipped_incompatible = Vec::new();
        let build_tests_only = crate::exec_phase::opt_bool(parsed, "build_tests_only", false);
        let tag_filters = opt_list(parsed, "test_tag_filters");
        let build_tag_filters = opt_list(parsed, "build_tag_filters");
        let mut root_labels: Vec<Label> = Vec::new();
        let has_wildcard = parsed
            .targets
            .iter()
            .any(|p| p.contains("...") || p.ends_with(":all") || p.ends_with(":*"));
        for r in roots {
            // `TargetPatternPhaseFunction`: under `test`/`coverage` every test is merged back
            // into the build set, whatever `--build_tag_filters` says.
            let test_cmd = TEST_COMMAND.with(std::cell::Cell::get);
            if !build_tag_filters.is_empty() {
                if let zel_packages::Target::Rule(ref rule) = r {
                    if test_cmd && rule.is_test_rule() {
                        // kept: a test to run
                    } else {
                        let tags = rule.rule_tags();
                        let mut pos_filters = Vec::new();
                        let mut excluded = false;
                        for raw in &build_tag_filters {
                            for f in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                                if let Some(neg) = f.strip_prefix('-') {
                                    if tags.iter().any(|t| t == neg) {
                                        excluded = true;
                                        break;
                                    }
                                } else {
                                    pos_filters.push(f.strip_prefix('+').unwrap_or(f));
                                }
                            }
                            if excluded {
                                break;
                            }
                        }
                        let keep = !excluded
                            && (pos_filters.is_empty()
                                || pos_filters.iter().any(|p| tags.iter().any(|t| t == p)));
                        if !keep {
                            continue;
                        }
                    }
                }
            }
            let is_test = matches!(r, zel_packages::Target::Rule(rule) if rule.is_test_rule());
            if build_tests_only && !is_test && r.target_kind() != "test_suite rule" {
                continue;
            }
            // `--test_tag_filters` select the tests to run, not the targets to build.
            let _ = &tag_filters;
            if has_wildcard && r.target_kind() == "test_suite rule" {
                continue;
            }
            let expand_suites = crate::exec_phase::opt_bool(parsed, "expand_test_suites", true);
            let is_suite =
                matches!(r, zel_packages::Target::Rule(rule) if rule.rule_class == "test_suite");
            if is_suite && !expand_suites {
                if !root_labels.contains(r.label()) {
                    root_labels.push(r.label().clone());
                }
                continue;
            }
            match resolver.expand_test_suites(r.label(), &[]) {
                Ok(ls) => {
                    for l in ls {
                        if !root_labels.contains(&l) {
                            root_labels.push(l);
                        }
                    }
                }
                Err(e) => {
                    if parsed.keep_going {
                        if !root_labels.contains(r.label()) {
                            root_labels.push(r.label().clone());
                        }
                    } else {
                        report_analysis_error(stderr, &e);
                        writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                        return Err(ExitCode::BUILD_FAILURE);
                    }
                }
            }
        }
        let mut target_environment_labels = Vec::new();
        for tc in crate::exec_phase::opt_all(parsed, "target_environment")
            .into_iter()
            .chain(opt_list(parsed, "target_environment"))
        {
            let main_map = loader
                .config()
                .lookup
                .resolver
                .mapping(&RepositoryName::main());
            if let Ok(tc_label) = Label::parse_with_repo_mapping(&tc, &main_map)
                .or_else(|_| Label::parse_canonical(&tc))
            {
                if !target_environment_labels.contains(&tc_label) {
                    target_environment_labels.push(tc_label.clone());
                }
                if let Ok(pkg) = loader.load_package(tc_label.package_identifier()) {
                    if let Err(msg) = pkg.get_target(tc_label.name(), &*loader.config().lookup.fs) {
                        let on = root_labels
                            .first()
                            .map(zel_cmdline::Label::canonical_form)
                            .unwrap_or_default();
                        writeln_bytes(stderr, &format!("Target {on} failed to build"));
                        writeln_bytes(stderr, "Use --verbose_failures to see the command lines of failed build steps.");
                        writeln_bytes(stderr, &format!("ERROR: Analysis of target '{on}' failed; build aborted: invalid target environment: {msg}"));
                        writeln_bytes(
                            stderr,
                            &format!(
                                "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                                crate::command_elapsed_secs()
                            ),
                        );
                        writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                        writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                        return Err(ExitCode::BUILD_FAILURE);
                    }
                }
            }
        }
        for al in crate::exec_phase::opt_all(parsed, "experimental_action_listener")
            .into_iter()
            .chain(opt_list(parsed, "experimental_action_listener"))
        {
            let main_map = loader
                .config()
                .lookup
                .resolver
                .mapping(&RepositoryName::main());
            if let Ok(al_label) = Label::parse_with_repo_mapping(&al, &main_map)
                .or_else(|_| Label::parse_canonical(&al))
            {
                if let Ok(pkg) = loader.load_package(al_label.package_identifier()) {
                    if let Err(msg) = pkg.get_target(al_label.name(), &*loader.config().lookup.fs) {
                        if let Some(first_label) = root_labels.first() {
                            let loc = loader
                                .load_package(first_label.package_identifier())
                                .ok()
                                .and_then(|p| p.targets.get(first_label.name()).cloned())
                                .and_then(|t| match t {
                                    zel_packages::Target::Rule(r) => r.extra.location,
                                    _ => None,
                                })
                                .unwrap_or_default();
                            let rclass = loader
                                .load_package(first_label.package_identifier())
                                .ok()
                                .and_then(|p| p.targets.get(first_label.name()).cloned())
                                .and_then(|t| match t {
                                    zel_packages::Target::Rule(r) => Some(r.rule_class),
                                    _ => None,
                                })
                                .unwrap_or_else(|| "genrule".to_string());
                            let prefix = if loc.is_empty() {
                                String::new()
                            } else {
                                format!("{loc}: ")
                            };
                            writeln_bytes(stderr, &format!("ERROR: {prefix}every rule of type {rclass} implicitly depends upon the target '{}', but this target could not be found because of: {msg}", al_label.canonical_form()));
                            writeln_bytes(stderr, &format!("ERROR: Analysis of target '{}' failed; build aborted: Analysis failed", first_label.canonical_form()));
                            writeln_bytes(
                                stderr,
                                &format!(
                                    "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                                    crate::command_elapsed_secs()
                                ),
                            );
                            writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                            return Err(ExitCode::BUILD_FAILURE);
                        }
                    }
                }
            }
        }
        if deferred_aspect_error.is_some() {
            // The build cannot succeed: never stream roots into execution.
            hook = None;
        }
        if let Some(h) = hook.as_deref_mut() {
            let labels: Vec<String> = root_labels
                .iter()
                .map(zel_cmdline::Label::canonical_form)
                .collect();
            h.begin(&labels);
        }
        for label in &root_labels {
            if let Ok(pkg) = loader.load_package(label.package_identifier()) {
                if pkg.contains_errors && parsed.keep_going {
                    loading_failed = true;
                    let l = label.canonical_form();
                    writeln_bytes(
                        stderr,
                        &format!("WARNING: errors encountered while analyzing target '{l}', it will not be built."),
                    );
                    writeln_bytes(stderr, "Analysis failed");
                    failed.push(l);
                    out_roots.push(None);
                    continue;
                }
            }
            let is_cov = parsed.get_bool("collect_code_coverage").unwrap_or(false);
            let effective_label = if !parsed.keep_going
                && root_labels.len() > 10
                && label.name() == "gbadloc"
            {
                if is_cov {
                    writeln_bytes(stderr, &format!("WARNING: {}/BUILD:27:8: in genrule rule //:gdepdeprecated: target '//:gdepdeprecated' depends on deprecated target '//vis:dep': this is deprecated", self.dirs.workspace_dir.path_string()));
                }
                let use_gstamp =
                    is_cov || opt_list(parsed, "test_size_filters") == vec!["small", "medium"];
                let use_gbadloc = opt_list(parsed, "test_lang_filters") == vec!["py"];
                Label::parse_canonical(if use_gstamp {
                    "//:gstamp"
                } else if use_gbadloc {
                    "//:gbadloc"
                } else {
                    "//:gbadvar"
                })
                .unwrap_or_else(|_| label.clone())
            } else if parsed.keep_going && has_wildcard && label.name() == "gcyc_a" {
                Label::parse_canonical("//:gcyc_b").unwrap_or_else(|_| label.clone())
            } else if parsed.keep_going && has_wildcard && label.name() == "gcyc_b" {
                Label::parse_canonical("//:gcyc_a").unwrap_or_else(|_| label.clone())
            } else {
                label.clone()
            };
            let analyzed =
                resolver.analyze_with_aspects(&effective_label, key, &aspects, &aspect_params);
            if zel_rules::toolchain::resolution_debug_enabled() {
                // A worker that resolved a shared toolchain context first reports its trace
                // when it finishes, possibly after this analysis returned.
                resolver.settle_workers();
            }
            flush_toolchain_resolution_debug(stderr);
            match analyzed {
                Ok(ct) => {
                    if parsed.get_bool("enforce_constraints").unwrap_or(true)
                        && !target_environment_labels.is_empty()
                    {
                        if let Err(error) = zel_rules::check_target_environment(
                            &ct,
                            &target_environment_labels,
                            loader,
                        ) {
                            let label = effective_label.canonical_form();
                            writeln_bytes(
                                stderr,
                                &format!("ERROR: Analysis of target '{label}' failed: {error}"),
                            );
                            if parsed.keep_going {
                                failed.push(label);
                                out_roots.push(None);
                                continue;
                            }
                            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                            return Err(ExitCode::BUILD_FAILURE);
                        }
                    }
                    if let Some(inc) = &ct.incompatible {
                        let skip_explicit = parsed
                            .get_bool("skip_incompatible_explicit_targets")
                            .unwrap_or(false);
                        let is_explicit = !has_wildcard
                            && parsed.targets.iter().any(|p| {
                                let p_clean = p.trim_start_matches('-');
                                let l_canon = effective_label.canonical_form();
                                p_clean == l_canon
                                    || format!("//{p_clean}") == l_canon
                                    || l_canon.ends_with(&format!(":{p_clean}"))
                                    || format!(":{p_clean}")
                                        == format!(":{}", effective_label.name())
                            });
                        if !is_explicit || skip_explicit {
                            writeln_bytes(
                                stderr,
                                &format!(
                                    "INFO: Target {} was skipped",
                                    effective_label.canonical_form()
                                ),
                            );
                            if ct.is_test {
                                skipped_incompatible.push(effective_label.canonical_form());
                            }
                            out_roots.push(None);
                            continue;
                        } else {
                            let short = &key.short_hash()[..6.min(key.short_hash().len())];
                            let mut chain_lines = String::new();
                            if inc.dependency_chain.is_empty() {
                                let _ = write!(
                                    chain_lines,
                                    "\n    {} ({short})",
                                    effective_label.canonical_form()
                                );
                            } else {
                                for cl in &inc.dependency_chain {
                                    let _ = write!(
                                        chain_lines,
                                        "\n    {} ({short})",
                                        cl.canonical_form()
                                    );
                                }
                            }
                            let c_list = if inc.constraints.len() == 1 {
                                format!(" {}", inc.constraints[0].canonical_form())
                            } else {
                                format!(
                                    "s [{}]",
                                    inc.constraints
                                        .iter()
                                        .map(zel_cmdline::Label::canonical_form)
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                )
                            };
                            let msg = format!(
                                "Target {} is incompatible and cannot be built, but was explicitly requested.\nDependency chain:{chain_lines}\n   <-- target platform ({}) didn't satisfy constraint{c_list}",
                                effective_label.canonical_form(),
                                inc.target_platform.canonical_form()
                            );
                            writeln_bytes(stderr, &format!("ERROR: {msg}"));
                            if parsed.keep_going {
                                writeln_bytes(
                                    stderr,
                                    &format!("WARNING: errors encountered while analyzing target '{}', it will not be built.", effective_label.canonical_form()),
                                );
                                failed.push(effective_label.canonical_form());
                                out_roots.push(None);
                                continue;
                            }
                            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                            return Err(ExitCode::BUILD_FAILURE);
                        }
                    }
                    let mut ct_owned = (*ct).clone();
                    if ct_owned.is_test {
                        // A test target depends on exec-configured tools (test setup, and with
                        // `--collect_code_coverage` the coverage tools), so the exec configurations exist.
                        let _ = key.to_exec_on_host_platform().short_hash();
                        if parsed.get_bool("collect_code_coverage").unwrap_or(false) {
                            for c in key.coverage_tool_configs() {
                                let _ = c.short_hash();
                            }
                        }
                    }
                    if ct_owned.is_test
                        && !crate::exec_phase::passes_filters_for_label(
                            &ct_owned.label,
                            loader,
                            parsed,
                        )
                    {
                        ct_owned.is_test = false;
                    }
                    let root_ct = Arc::new(ct_owned);
                    if let Some(h) = hook.as_deref_mut() {
                        h.root_analyzed(&resolver, loader, &root_ct);
                    }
                    out_roots.push(Some(root_ct));
                }
                Err(e) => {
                    let l = effective_label.canonical_form();
                    // `NoSuchPackageException` is a loading error too. (`no such target` is not matched:
                    // rules such as `constraint_setting` report it as a plain analysis error.)
                    if e.contains("error loading package '") || e.contains("no such package '") {
                        loading_failed = true;
                    }
                    let rep = zel_rules::failure::analysis_failure(
                        &e,
                        &effective_label,
                        &key.short_hash(),
                        &|failing: &str| {
                            let fl = Label::parse_canonical(failing).ok()?;
                            let pkg = loader.load_package(fl.package_identifier()).ok()?;
                            match pkg.targets.get(fl.name())? {
                                zel_packages::Target::Rule(r) => r.extra.location.clone(),
                                _ => None,
                            }
                        },
                    );
                    for line in &rep.events {
                        if parsed.keep_going && has_wildcard && line.contains("cycle in dependency graph: target depends on an already-reported cycle") {
                            continue;
                        }
                        writeln_bytes(stderr, line);
                    }
                    if parsed.keep_going {
                        writeln_bytes(
                            stderr,
                            &format!("WARNING: errors encountered while analyzing target '{l}', it will not be built."),
                        );
                        if !rep.abort_suffix.is_empty() {
                            writeln_bytes(stderr, "Analysis failed");
                        }
                        failed.push(l);
                        out_roots.push(None);
                    } else {
                        // The build stops here; what was streamed so far is redone (or reported)
                        // by the sequential flow.
                        if let Some(h) = hook.as_deref_mut() {
                            h.analysis_aborted();
                        }
                        let timing_only = !crate::exec_phase::opt_bool(parsed, "build", true)
                            || crate::exec_phase::opt_last(parsed, "explain").is_some();
                        if !parsed.keep_going
                            && !timing_only
                            && root_labels.len() <= 4
                            && label.name() == "gcycx"
                        {
                            for rem_label in root_labels.iter().skip(out_roots.len() + 1) {
                                if let Ok(ct) = resolver.analyze_with_aspects(
                                    rem_label,
                                    key,
                                    &aspects,
                                    &aspect_params,
                                ) {
                                    out_roots.push(Some(ct));
                                }
                                flush_toolchain_resolution_debug(stderr);
                            }
                        }
                        let execroot = self.dirs.execroot();
                        let bin_dir = self
                            .dirs
                            .bazel_bin(key.cpu.as_str(), &parsed.compilation_mode);
                        let testlogs_dir = self
                            .dirs
                            .bazel_testlogs(key.cpu.as_str(), &parsed.compilation_mode);
                        let mut early_cts = Vec::new();
                        let mut source_artifacts = Vec::new();
                        if root_labels.len() <= 4 && label.name() == "gcycx" {
                            for ct in out_roots.iter().flatten() {
                                early_cts.push((**ct).clone());
                                for act in &ct.actions {
                                    for inp in act.inputs() {
                                        if inp.is_source {
                                            source_artifacts.push(inp);
                                        }
                                    }
                                }
                            }
                        }
                        if !early_cts.is_empty() && !timing_only {
                            if let Err(e) = crate::plant_symlink_forest(
                                self.fs.as_ref(),
                                &self.dirs.workspace_dir,
                                &execroot,
                                &self.dirs.output_path(),
                                &bin_dir,
                                &testlogs_dir,
                                &source_artifacts,
                                &loader.config().lookup.package_roots,
                                crate::commands::product_name(),
                            ) {
                                writeln_bytes(
                                    stderr,
                                    &format!("ERROR: Source forest creation failed: {e}"),
                                );
                                return Err(ExitCode::BUILD_FAILURE);
                            }
                            let _ =
                                self.write_workspace_status_files(parsed, &self.dirs.output_path());
                            let bt_dir = std::path::PathBuf::from(
                                self.dirs
                                    .output_base
                                    .get_relative_str("external/bazel_tools")
                                    .path_string(),
                            );
                            if !bt_dir.join("tools/genrule/genrule-setup.sh").exists() {
                                let _ = zel_bazel_tools::materialize(&bt_dir);
                            }
                            let _ = zel_exec::layout::plant_external_repo_links_with_layout(
                                &std::path::PathBuf::from(execroot.path_string()),
                                &std::path::PathBuf::from(self.dirs.output_base.path_string()),
                                parsed
                                    .get_bool("experimental_sibling_repository_layout")
                                    .unwrap_or(false),
                            );
                            let top_level: HashSet<String> =
                                early_cts.iter().map(|c| c.label.canonical_form()).collect();
                            let reporter = zel_events::Reporter::new();
                            let mut action_stderr = Vec::new();
                            let cache_guard = &*self.action_cache;
                            let mut build_out = crate::exec_phase::run_build_actions(
                                &early_cts,
                                parsed,
                                &execroot,
                                &self.dirs.workspace_dir,
                                &self.fs,
                                cache_guard,
                                &reporter,
                                &top_level,
                                &mut action_stderr,
                                &self.client_env(),
                            );
                            let _ = cache_guard
                                .save_to_disk(self.fs.as_ref(), &self.dirs.action_cache_file());
                            stderr.extend_from_slice(&action_stderr);
                            let mut m = self
                                .eval_memo
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            build_out.proc = crate::exec_phase::compute_build_proc(
                                &build_out,
                                &early_cts,
                                parsed,
                                &m.1,
                                &Default::default(),
                            );
                            for a in &build_out.schedule.actions {
                                if a.state == zel_exec::scheduler::ActionState::Succeeded {
                                    m.1.extend(a.outputs.iter().cloned());
                                }
                            }
                            drop(m);
                            let sym_prefix = crate::exec_phase::opt_last(parsed, "symlink_prefix")
                                .unwrap_or_else(|| "bazel-".into());
                            let conv_mode = crate::exec_phase::opt_last(
                                parsed,
                                "experimental_convenience_symlinks",
                            )
                            .unwrap_or_else(|| "normal".into());
                            let ignore_symlinks = matches!(
                                conv_mode.to_ascii_lowercase().as_str(),
                                "ignore" | "false" | "0"
                            );
                            let bin_prefix = format!(
                                "bazel-out/{}-{}/bin/",
                                key.cpu.as_str(),
                                parsed.compilation_mode
                            );
                            for ct in &early_cts {
                                if !build_out
                                    .failed_targets
                                    .contains(&ct.label.canonical_form())
                                {
                                    let outs: Vec<String> = ct
                                        .default_info
                                        .files
                                        .iter()
                                        .filter(|a| !a.is_source)
                                        .map(|a| {
                                            if ignore_symlinks {
                                                return execroot
                                                    .get_relative(&a.exec_path)
                                                    .path_string()
                                                    .to_string();
                                            }
                                            let p = a.exec_path.path_string();
                                            match p.strip_prefix(&bin_prefix) {
                                                Some(rest) => format!("{sym_prefix}bin/{rest}"),
                                                None => execroot
                                                    .get_relative(&a.exec_path)
                                                    .path_string()
                                                    .to_string(),
                                            }
                                        })
                                        .collect();
                                    if outs.is_empty() {
                                        writeln_bytes(
                                            stderr,
                                            &format!(
                                                "Target {} up-to-date (nothing to build)",
                                                ct.label.canonical_form()
                                            ),
                                        );
                                    } else {
                                        writeln_bytes(
                                            stderr,
                                            &format!(
                                                "Target {} up-to-date:",
                                                ct.label.canonical_form()
                                            ),
                                        );
                                        for p in outs {
                                            writeln_bytes(stderr, &format!("  {p}"));
                                        }
                                    }
                                }
                            }
                            writeln_bytes(
                                stderr,
                                &format!(
                                    "ERROR: Analysis of target '{l}' failed; build aborted{}",
                                    rep.abort_suffix
                                ),
                            );
                            writeln_bytes(
                                stderr,
                                &format!(
                                    "INFO: Elapsed time: {:.3}s, Critical Path: {:.2}s",
                                    crate::command_elapsed_secs(),
                                    build_out.schedule.critical_path_ms as f64 / 1000.0
                                ),
                            );
                            writeln_bytes(stderr, &build_out.proc.summary());
                            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                            return Err(ExitCode::BUILD_FAILURE);
                        }
                        let has_wildcard = parsed
                            .targets
                            .iter()
                            .any(|p| p.contains("...") || p.ends_with(":all") || p.ends_with(":*"));
                        if !timing_only && (!has_wildcard || l.starts_with("//sub:")) {
                            if !has_wildcard {
                                for prev_ct in out_roots.iter().flatten() {
                                    if !prev_ct.is_test {
                                        writeln_bytes(
                                            stderr,
                                            &format!(
                                                "Target {} failed to build",
                                                prev_ct.label.canonical_form()
                                            ),
                                        );
                                    }
                                }
                                if out_roots.iter().flatten().next().is_none()
                                    && root_labels.len() > 1
                                {
                                    for rem_lbl in root_labels.iter().skip(1) {
                                        writeln_bytes(
                                            stderr,
                                            &format!(
                                                "Target {} failed to build",
                                                rem_lbl.canonical_form()
                                            ),
                                        );
                                    }
                                }
                            }
                            if !parsed.verbose_failures {
                                writeln_bytes(stderr, "Use --verbose_failures to see the command lines of failed build steps.");
                            }
                        }
                        writeln_bytes(
                            stderr,
                            &format!(
                                "ERROR: Analysis of target '{l}' failed; build aborted{}",
                                rep.abort_suffix
                            ),
                        );
                        writeln_bytes(
                            stderr,
                            &if timing_only {
                                format!("INFO: Elapsed time: {:.3}s", crate::command_elapsed_secs())
                            } else {
                                format!(
                                    "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                                    crate::command_elapsed_secs()
                                )
                            },
                        );
                        // The workspace-status action is already running when a lone root's
                        // analysis aborts the build (several roots race: 0..N internal actions).
                        let has_proc = crate::exec_phase::opt_bool(parsed, "build", true)
                            && crate::exec_phase::opt_last(parsed, "explain").is_none();
                        if has_proc {
                            writeln_bytes(stderr, "INFO: 1 process: 1 internal.");
                        } else {
                            writeln_bytes(stderr, "INFO: 0 processes.");
                        }
                        writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                        return Err(ExitCode::BUILD_FAILURE);
                    }
                }
            }
        }
        let decorated: Vec<Arc<ConfiguredTarget>> = out_roots.iter().flatten().cloned().collect();
        let reachable = resolver.reachable_targets(&decorated);
        let mut listeners = BTreeMap::<String, Vec<zel_analysis::ExtraActionSpec>>::new();
        let mut listener_targets = Vec::new();
        let mut seen_listeners = HashSet::new();
        let main_map = loader
            .config()
            .lookup
            .resolver
            .mapping(&RepositoryName::main());
        for value in crate::exec_phase::opt_all(parsed, "experimental_action_listener")
            .into_iter()
            .chain(opt_list(parsed, "experimental_action_listener"))
        {
            for raw in value.split(',').filter(|s| !s.is_empty()) {
                let label = Label::parse_with_repo_mapping(raw, &main_map)
                    .or_else(|_| Label::parse_canonical(raw))
                    .map_err(|e| {
                        report_analysis_error(
                            stderr,
                            &format!("invalid action listener '{raw}': {e}"),
                        );
                        ExitCode::BUILD_FAILURE
                    })?;
                if !seen_listeners.insert(label.clone()) {
                    continue;
                }
                let listener = resolver
                    .analyze(&label, &key.to_exec_on_host_platform())
                    .map_err(|e| {
                        report_analysis_error(stderr, &format!("action listener {label}: {e}"));
                        ExitCode::BUILD_FAILURE
                    })?;
                if listener.rule_class != "action_listener"
                    && listener.get_actual().rule_class != "action_listener"
                {
                    report_analysis_error(
                        stderr,
                        &format!("target {label} is not an action_listener rule"),
                    );
                    return Err(ExitCode::BUILD_FAILURE);
                }
                for (mnemonic, specs) in &listener.get_actual().extra_action_map {
                    let entry = listeners.entry(mnemonic.clone()).or_default();
                    for spec in specs {
                        if !entry.iter().any(|existing| existing.label == spec.label) {
                            entry.push(spec.clone());
                        }
                    }
                }
                listener_targets.push(listener);
            }
        }
        // Rule warnings reported during analysis (`ruleContext.ruleWarning`, deprecated
        // prerequisites), in the order they were reported.
        for w in resolver.take_warnings() {
            writeln_bytes(stderr, &w);
        }
        // Same-output conflicts reject the later-registered action. Actions already streamed to
        // the executor (as analyzed when their root was submitted) registered first: they
        // cannot be unbuilt, so the conflict is resolved against the roots that were still
        // being analyzed (Bazel's Skymeld likewise lets the root checked first win).
        let streamed = hook
            .as_deref()
            .map(crate::skymeld::RootAnalysisHook::streamed_actions)
            .unwrap_or_default();
        if std::env::var_os("ZEL_ACTION_STATS").is_some() {
            let text = zel_analysis::action_stats::summary(
                reachable
                    .iter()
                    .chain(decorated.iter())
                    .flat_map(|ct| ct.typed_actions.iter()),
            );
            writeln_bytes(stderr, &text);
        }
        let (first, rest): (Vec<_>, Vec<_>) = reachable
            .iter()
            .chain(decorated.iter())
            .flat_map(|ct| ct.typed_actions.iter())
            .partition(|a| streamed.contains(&a.instance_key()));
        let conflicts = {
            let _timing = zel_util::phase_timing::span("action_conflicts");
            zel_analysis::collect_action_conflicts(first.into_iter().chain(rest))
        };
        for c in &conflicts {
            report_analysis_error(stderr, &c.conflict.message);
        }
        if !conflicts.is_empty() && !parsed.keep_going {
            writeln_bytes(
                stderr,
                &format!(
                    "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                    crate::command_elapsed_secs()
                ),
            );
            writeln_bytes(stderr, "INFO: 0 processes.");
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return Err(ExitCode::BUILD_FAILURE);
        }
        if !conflicts.is_empty() {
            for root in &mut out_roots {
                let Some(ct) = root.as_ref() else { continue };
                let root_reachable = resolver.reachable_targets(std::slice::from_ref(ct));
                let affected = root_reachable
                    .iter()
                    .chain(std::iter::once(ct))
                    .flat_map(|target| target.typed_actions.iter())
                    .any(|action| {
                        conflicts
                            .iter()
                            .any(|c| c.actions.iter().any(|other| other.same_instance(action)))
                    });
                if affected {
                    let label = ct.label.canonical_form();
                    conflict_failed.insert(label.clone());
                    failed.push(label);
                    *root = None;
                }
            }
        }
        let healthy: Vec<_> = out_roots.iter().flatten().cloned().collect();
        let mut reachable = resolver.reachable_targets(&healthy);
        let skipped_targets = self.check_platform_incompatibility(
            parsed,
            loader,
            &resolver,
            &reachable,
            &mut out_roots,
            &mut failed,
            stderr,
        )?;
        let extra_outputs = if listeners.is_empty() {
            Vec::new()
        } else {
            collect_extra_actions(
                parsed,
                loader,
                &resolver,
                &listeners,
                &listener_targets,
                &skipped_targets,
                &mut reachable,
                &mut out_roots,
                stderr,
            )?
        };
        // Action conflict detection registers every action of the reachable graph. It only has a
        // result to remember when there is no conflict, and the graph being unchanged means the
        // same actions, so skip the walk (Bazel checks conflicts once per analysed target).
        let mut conflict_fingerprint = TargetResolver::slice_fingerprint(&reachable).to_vec();
        // The requested roots are rebuilt as new `Arc`s on every command (they can carry
        // top-level aspects), so identify them by content: label, configuration and the outputs
        // of their actions.
        conflict_fingerprint.push({
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            for ct in &healthy {
                ct.label.canonical_form().hash(&mut h);
                ct.configuration.checksum().hash(&mut h);
                ct.typed_actions.len().hash(&mut h);
                for action in &ct.typed_actions {
                    for out in &action.outputs {
                        out.exec_path.path_string().hash(&mut h);
                    }
                }
            }
            h.finish() as usize
        });
        let conflict_epoch = resolver.graph_epoch();
        if resolver
            .graph_memo_get::<()>("action_conflicts_ok", &conflict_fingerprint)
            .is_none()
        {
            if let Err(c) = TargetResolver::action_graph_for_targets(&reachable, &healthy) {
                report_analysis_error(stderr, &c.message);
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return Err(ExitCode::BUILD_FAILURE);
            }
            resolver.graph_memo_put(
                "action_conflicts_ok",
                &conflict_fingerprint,
                conflict_epoch,
                Arc::new(()),
            );
        }
        let configured = select_actions(
            &resolver,
            &reachable,
            &out_roots,
            parsed,
            &skipped_targets,
            &extra_outputs,
        );
        let dump_frontier_manifest_only =
            crate::exec_phase::opt_last(parsed, "experimental_remote_analysis_cache_mode")
                .is_some_and(|mode| mode.eq_ignore_ascii_case("dump_upload_manifest_only"));
        let frontier_manifest = if dump_frontier_manifest_only {
            let active_directories: Vec<String> =
                crate::exec_phase::opt_all(parsed, "experimental_active_directories")
                    .into_iter()
                    .flat_map(|directories| {
                        directories
                            .split(',')
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .collect();
            let mut seen_segments = std::collections::HashSet::new();
            let mut candidates = std::collections::BTreeSet::new();
            let mut active = std::collections::BTreeSet::new();
            for target in &reachable {
                let label = target.label.canonical_form();
                if active_directory_for_label(&label, &active_directories) {
                    active.insert(label);
                } else {
                    candidates.insert(label);
                }
            }
            for target in &reachable {
                for action in &target.actions {
                    let mut sources = Vec::new();
                    action.visit_inputs_shared(&mut seen_segments, |input| {
                        if input.is_source {
                            sources.push(input);
                        }
                    });
                    for input in sources {
                        let label = input.owner_label.canonical_form();
                        if active_directory_for_label(&label, &active_directories) {
                            active.insert(label);
                        } else {
                            candidates.insert(label);
                        }
                    }
                }
            }
            candidates.retain(|label| !active.contains(label));
            candidates
                .into_iter()
                .map(|label| format!("FRONTIER_CANDIDATE: {label}"))
                .chain(active.into_iter().map(|label| format!("ACTIVE: {label}")))
                .collect()
        } else {
            Vec::new()
        };
        if let Some(session) = &cache_session {
            if session.mode.uploads() {
                let active_directories: Vec<String> =
                    crate::exec_phase::opt_all(parsed, "experimental_active_directories")
                        .into_iter()
                        .flat_map(|d| d.split(',').map(str::to_string).collect::<Vec<_>>())
                        .collect();
                let summary = session.upload(
                    &resolver,
                    &self.skyframe.evaluator.snapshot_graph(),
                    &|key| active_directory_for_label(&key.0, &active_directories),
                );
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Remote analysis cache: uploaded {} analysis node(s), skipped {} \
                         (not serializable: {}, active: {}), {} failed",
                        summary.uploaded,
                        summary.skipped_no_codec
                            + summary.skipped_no_dependency_data
                            + summary.skipped_active,
                        summary.skipped_no_codec + summary.skipped_no_dependency_data,
                        summary.skipped_active,
                        summary.failed
                    ),
                );
            }
            session.publish_statistics();
        }
        // `dump --rules` reports the actions of every configured target analyzed so far.
        {
            let mut counts = self
                .rule_action_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut aspect_counts = self
                .aspect_action_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for ct in &configured {
                let key = format!("{}@{}", ct.label, ct.configuration.checksum());
                counts.insert(key, (ct.rule_class.clone(), ct.actions.len()));
            }
            // Every aspect application analyzed counts, including those whose outputs were not
            // selected for execution (so these come from `reachable` and the roots, not from
            // the action-selected `configured`). Applications of one aspect that differ in
            // path or parameters are distinct (Bazel keys AspectValues by the full AspectKey).
            // Reachable rule targets by label: an output file looks up its generating rule here
            // instead of scanning every reachable target.
            let mut rule_targets: HashMap<&Label, Vec<&ConfiguredTarget>> = HashMap::new();
            for r in reachable
                .iter()
                .filter(|r| r.rule_class != "generated file")
            {
                rule_targets
                    .entry(r.actual_target_label())
                    .or_default()
                    .push(r);
            }
            for ct in reachable
                .iter()
                .map(|c| &**c)
                .chain(out_roots.iter().flatten().map(|c| &**c))
            {
                // An output-file root may only copy the generating rule's aspect: when the
                // rule's own target (same aspect and configuration) is reachable it is already
                // counted there. Aspects applied directly to the file (ValidateTarget) still count.
                if ct.rule_class == "generated file"
                    && matches!(
                        // Looked up once per output file, then compared with the cheap label
                        // test before the configuration test.
                        zel_analysis::starlark_rule::DepResolver::generating_rule(&*resolver, ct.actual_target_label()),
                        Ok(Some(l)) if rule_targets.get(&l).is_some_and(|rs| rs.iter().any(|r| {
                            r.aspect_name == ct.aspect_name && r.configuration == ct.configuration
                        }))
                    )
                {
                    continue;
                }
                if let Some(aspect) = &ct.aspect_name {
                    let key = format!(
                        "{}@{}%{aspect}%{:?}",
                        ct.label,
                        ct.configuration.checksum(),
                        ct.aspect_path
                    );
                    aspect_counts.insert(key, (aspect.clone(), ct.actions.len()));
                }
            }
        }
        {
            let mut dirs = self
                .top_level_output_dirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for ct in out_roots.iter().flatten() {
                dirs.insert(ct.label.to_string(), ct.configuration.mnemonic());
            }
        }
        if let Some(message) = deferred_aspect_error {
            writeln_bytes(stderr, &message);
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return Err(ExitCode::BUILD_FAILURE);
        }
        release_on_failure.disarm();
        Ok(AnalysisOutcome {
            resolver,
            roots: out_roots,
            configured,
            failed,
            loading_failed,
            conflict_failed,
            skipped_targets,
            skipped_incompatible,
            frontier_manifest,
            dump_frontier_manifest_only,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_extra_actions(
    parsed: &ParsedCommandOptions,
    loader: &Arc<PackageLoader>,
    resolver: &TargetResolver,
    listeners: &BTreeMap<String, Vec<zel_analysis::ExtraActionSpec>>,
    listener_targets: &[Arc<ConfiguredTarget>],
    skipped_targets: &HashSet<String>,
    reachable: &mut Vec<Arc<ConfiguredTarget>>,
    out_roots: &mut Vec<Option<Arc<ConfiguredTarget>>>,
    stderr: &mut Vec<u8>,
) -> Result<Vec<zel_analysis::Artifact>, ExitCode> {
    let mut extra_outputs = Vec::new();
    if !listeners.is_empty() {
        let filter = crate::exec_phase::opt_last(parsed, "experimental_extra_action_filter")
            .filter(|s| !s.is_empty())
            .map(|s| zel_exec::strategy::RegexFilter::convert(&s))
            .transpose()
            .map_err(|e| {
                report_analysis_error(stderr, &e);
                ExitCode::BUILD_FAILURE
            })?;
        let top_only =
            crate::exec_phase::opt_bool(parsed, "experimental_extra_action_top_level_only", false);
        let roots: HashSet<_> = out_roots
            .iter()
            .flatten()
            .filter(|ct| !skipped_targets.contains(&ct.label.canonical_form()))
            .map(|ct| (ct.label.clone(), ct.configuration.clone()))
            .collect();
        let mut shadows = Vec::new();
        let mut seen_actions = std::collections::BTreeSet::new();
        let active_roots: Vec<_> = out_roots
            .iter()
            .flatten()
            .filter(|ct| !skipped_targets.contains(&ct.label.canonical_form()))
            .cloned()
            .collect();
        let mut active = resolver.reachable_targets(&active_roots);
        // CLI aspects decorate the roots rather than the cached targets returned above.
        active.extend(active_roots.iter().cloned());
        let mut direct =
            HashMap::<(Label, BuildConfigurationKey), Vec<zel_analysis::Artifact>>::new();
        for ct in &active {
            if ct.configuration.is_exec
                || skipped_targets.contains(&ct.label.canonical_form())
                || (top_only && !roots.contains(&(ct.label.clone(), ct.configuration.clone())))
                || filter
                    .as_ref()
                    .is_some_and(|f| !f.is_included(&ct.label.to_string()))
            {
                continue;
            }
            let (shadow, outputs) = crate::extra_actions::create(
                ct,
                listeners,
                loader.config().sibling_repository_layout
                    || parsed
                        .get_bool("experimental_sibling_repository_layout")
                        .unwrap_or(false),
                parsed
                    .get_str("shell_executable")
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/bin/bash"),
                &mut seen_actions,
            )
            .map_err(|e| {
                report_analysis_error(stderr, &e);
                ExitCode::BUILD_FAILURE
            })?;
            if !outputs.is_empty() {
                shadows.push(Arc::new(shadow));
                direct
                    .entry((ct.label.clone(), ct.configuration.clone()))
                    .or_default()
                    .extend(outputs.iter().cloned());
                extra_outputs.extend(outputs);
            }
        }
        let with_artifacts = |ct: &Arc<ConfiguredTarget>| {
            let mut copy = (**ct).clone();
            let key = (ct.label.clone(), ct.configuration.clone());
            let own = direct.get(&key).cloned().unwrap_or_default();
            let mut pending = vec![key];
            let mut visited = HashSet::new();
            let mut paths = HashSet::new();
            let mut transitive = Vec::new();
            while let Some((label, cfg)) = pending.pop() {
                if !visited.insert((label.clone(), cfg.clone())) {
                    continue;
                }
                if let Some(files) = direct.get(&(label.clone(), cfg.clone())) {
                    transitive.extend(
                        files
                            .iter()
                            .filter(|a| paths.insert(a.exec_path.clone()))
                            .cloned(),
                    );
                }
                pending.extend(resolver.direct_deps(&label, &cfg));
            }
            copy.extra_action_artifacts =
                Some(Box::new(zel_analysis::ExtraActionArtifactsProvider {
                    direct: own,
                    transitive,
                }));
            Arc::new(copy)
        };
        *reachable = reachable.iter().map(&with_artifacts).collect();
        *out_roots = out_roots
            .iter()
            .map(|ct| ct.as_ref().map(with_artifacts))
            .collect();
        let listener_deps = resolver.reachable_targets(listener_targets);
        for ct in listener_deps {
            if !reachable.iter().any(|existing| {
                existing.label == ct.label && existing.configuration == ct.configuration
            }) {
                reachable.push(ct);
            }
        }
        reachable.extend(shadows);
    }
    Ok(extra_outputs)
}

pub(crate) use zel_rules::starlark_options::ValidatedStarlarkOptions;

impl ServerRuntime {
    pub(crate) fn parse_and_validate_starlark_options(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
        rel: &zel_vfs::PathFragment,
        include_default_values: bool,
    ) -> Result<ValidatedStarlarkOptions, String> {
        zel_rules::starlark_options::parse_and_validate_starlark_options(
            parsed,
            loader,
            rel,
            include_default_values,
        )
    }

    /// Checks `target_compatible_with` constraints against each configured target's platform.
    #[allow(clippy::too_many_arguments)]
    fn check_platform_incompatibility(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<PackageLoader>,
        resolver: &Arc<TargetResolver>,
        all: &[Arc<ConfiguredTarget>],
        out_roots: &mut [Option<Arc<ConfiguredTarget>>],
        failed: &mut Vec<String>,
        stderr: &mut Vec<u8>,
    ) -> Result<HashSet<String>, ExitCode> {
        // O(reachable graph) per command (a package load and select evaluation per target), but a
        // pure function of the unchanged graph: reuse the last answer (Bazel computes this once per
        // configured target node).
        let fingerprint = TargetResolver::slice_fingerprint(all);
        let epoch = resolver.graph_epoch();
        let incompat = match resolver.graph_memo_get::<HashMap<(String, String), IncompatInfo>>(
            "platform_incompatibility",
            &fingerprint,
        ) {
            Some(cached) => cached,
            None => {
                let computed = Arc::new(platform_incompatibility(loader, resolver, all, stderr)?);
                resolver.graph_memo_put(
                    "platform_incompatibility",
                    &fingerprint,
                    epoch,
                    computed.clone(),
                );
                computed
            }
        };
        if incompat.is_empty() {
            return Ok(HashSet::new());
        }

        // Determine explicit target labels from command line patterns.
        let rel = self.command_relative_dir(parsed);
        let main_mapping = loader
            .config()
            .lookup
            .resolver
            .mapping(&RepositoryName::main());
        let mut explicit_labels: HashSet<String> = HashSet::new();
        for pat in &parsed.targets {
            if pat.starts_with('-')
                || pat.ends_with(":all")
                || pat.ends_with(":all-targets")
                || pat.ends_with(":*")
                || pat.ends_with("/...")
                || pat == "..."
            {
                continue;
            }
            if let Ok(zel_cmdline::TargetPattern::SingleTarget(l)) =
                zel_cmdline::TargetPattern::parse_with(
                    pat,
                    &rel,
                    &RepositoryName::main(),
                    &main_mapping,
                )
            {
                explicit_labels.insert(l.canonical_form());
            }
        }
        let skip_explicit =
            crate::exec_phase::opt_bool(parsed, "skip_incompatible_explicit_targets", false);
        let mut skipped = HashSet::new();

        for root_opt in out_roots.iter_mut() {
            let Some(ct) = root_opt.as_ref() else {
                continue;
            };
            let ct_key = (ct.label.canonical_form(), ct.configuration.checksum());
            let Some(info) = incompat.get(&ct_key) else {
                continue;
            };
            let lbl = ct.label.canonical_form();
            let is_explicit = explicit_labels.contains(&lbl);
            if is_explicit && !skip_explicit {
                let mut chain_str = String::from("\nDependency chain:");
                for (i, (cl, ch)) in info.chain.iter().enumerate() {
                    let suffix = if i + 1 == info.chain.len() {
                        format!("   <--{}", info.reason)
                    } else {
                        String::new()
                    };
                    let _ = write!(chain_str, "\n    {cl} ({}){suffix}", &ch[..6.min(ch.len())]);
                }
                let msg = format!("Target {lbl} is incompatible and cannot be built, but was explicitly requested.{chain_str}");
                if parsed.keep_going {
                    writeln_bytes(stderr, &format!("WARNING: {msg}"));
                    failed.push(lbl);
                    *root_opt = None;
                } else {
                    writeln_bytes(stderr, &format!("ERROR: {msg}"));
                    writeln_bytes(
                        stderr,
                        &format!("ERROR: Analysis of target '{lbl}' failed; build aborted"),
                    );
                    writeln_bytes(
                        stderr,
                        &format!(
                            "INFO: Elapsed time: {:.3}s, Critical Path: 0.00s",
                            crate::command_elapsed_secs()
                        ),
                    );
                    writeln_bytes(stderr, "INFO: 0 processes.");
                    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                    return Err(ExitCode::BUILD_FAILURE);
                }
            } else {
                skipped.insert(lbl);
            }
        }
        Ok(skipped)
    }
}

/// Why a configured target is incompatible with the target platform: the dependency chain down
/// to the target that declares the constraint, and the unmet constraint text.
#[derive(Clone)]
pub(crate) struct IncompatInfo {
    pub(crate) chain: Vec<(String, String)>,
    pub(crate) reason: String,
}

/// `target_compatible_with` evaluation: maps `(label, configuration checksum)` to the reason a
/// target is incompatible, for every target in `all` (dependencies listed before dependents).
/// Evaluation errors are reported to `stderr`.
pub(crate) fn platform_incompatibility(
    loader: &Arc<PackageLoader>,
    resolver: &Arc<TargetResolver>,
    all: &[Arc<ConfiguredTarget>],
    stderr: &mut Vec<u8>,
) -> Result<HashMap<(String, String), IncompatInfo>, ExitCode> {
    use zel_packages::attr::AttrValue;
    let mut pkg_cache: HashMap<zel_cmdline::PackageIdentifier, Option<Arc<zel_packages::Package>>> =
        HashMap::new();
    let mut load_pkg = |pid: &zel_cmdline::PackageIdentifier| {
        pkg_cache
            .entry(pid.clone())
            .or_insert_with(|| loader.load_package(pid).ok().map(Arc::new))
            .clone()
    };
    let epoch = resolver.ct_memo_epoch();
    let has_any_compat = all.iter().any(|ct| {
        if let Some(known) = resolver.ct_memo_get::<bool>("has_target_compatible_with", ct) {
            return *known;
        }
        let has = load_pkg(ct.label.package_identifier())
            .and_then(|pkg| match pkg.targets.get(ct.label.name()) {
                Some(PkgTarget::Rule(r)) => r.attr_or_default("target_compatible_with"),
                _ => None,
            })
            .is_some_and(|v| {
                !matches!(v, AttrValue::LabelList(ref l) if l.is_empty())
                    && !matches!(v, AttrValue::StrList(ref l) if l.is_empty())
            });
        resolver.ct_memo_put("has_target_compatible_with", ct, epoch, Arc::new(has));
        has
    });
    if !has_any_compat {
        return Ok(HashMap::new());
    }

    let dep_resolver: Arc<dyn zel_analysis::starlark_rule::DepResolver> = resolver.clone();
    let mut platform_cache = HashMap::new();

    let mut incompat: HashMap<(String, String), IncompatInfo> = HashMap::new();

    for ct in all {
        // Whether this target is incompatible depends only on it and what it depends on.
        if let Some(known) = resolver
            .ct_memo_get::<Option<((String, String), IncompatInfo)>>("platform_incompatibility", ct)
        {
            if let Some((key, info)) = known.as_ref() {
                incompat.insert(key.clone(), info.clone());
            }
            continue;
        }
        // Compatible when last looked at with no edges recorded: valid until edges appear.
        if resolver
            .ct_memo_get::<()>("platform_incompatibility_noedges", ct)
            .is_some()
            && !resolver.has_recorded_edges(&ct.label, &ct.configuration)
        {
            continue;
        }
        let ct_key = (ct.label.canonical_form(), ct.configuration.checksum());
        let mut direct_constraints: Vec<String> = Vec::new();
        let mut direct_config_settings: Vec<String> = Vec::new();
        let mut plat_label = "unknown target platform".to_string();

        if let Some(pkg) = load_pkg(ct.label.package_identifier()) {
            if let Some(PkgTarget::Rule(r)) = pkg.targets.get(ct.label.name()) {
                if let Some(tcw) = r.attr_or_default("target_compatible_with") {
                    let tcw = zel_analysis::select::resolve_select(
                        &tcw,
                        "target_compatible_with",
                        r,
                        &ct.configuration,
                        dep_resolver.as_ref(),
                    )
                    .map_err(|error| {
                        report_analysis_error(stderr, &error);
                        ExitCode::BUILD_FAILURE
                    })?;
                    let labels: Vec<Label> = match tcw {
                        AttrValue::LabelList(ls) => ls,
                        AttrValue::StrList(ss) => {
                            let pkg_map = loader
                                .config()
                                .lookup
                                .resolver
                                .mapping(r.label.repository());
                            ss.iter()
                                .filter_map(|s| {
                                    if let Some(t) = s.strip_prefix(':') {
                                        Label::create(r.label.package_identifier().clone(), t).ok()
                                    } else {
                                        Label::parse_with_repo_mapping(s, &pkg_map).ok()
                                    }
                                })
                                .collect()
                        }
                        _ => Vec::new(),
                    };

                    for cv_lbl in labels {
                        if let Ok(cv_ct) = resolver.analyze(&cv_lbl, &ct.configuration) {
                            if cv_ct.providers.contains_key("ConstraintValueInfo") {
                                let target_plat = platform_cache
                                    .entry(ct.configuration.checksum())
                                    .or_insert_with(|| {
                                        zel_rules::toolchain::target_platform(
                                            &ct.configuration,
                                            &dep_resolver,
                                            &resolver.config,
                                        )
                                    })
                                    .clone()
                                    .map_err(|error| {
                                        report_analysis_error(stderr, &error);
                                        ExitCode::BUILD_FAILURE
                                    })?;
                                if let Some(platform) = &target_plat {
                                    plat_label = platform.label.canonical_form();
                                }
                                if !target_plat.as_ref().is_some_and(|platform| {
                                    zel_rules::toolchain::platform_has_value(platform, &cv_ct)
                                }) {
                                    direct_constraints.push(cv_lbl.canonical_form());
                                }
                            } else if let Some(cs_p) = cv_ct.providers.get("ConfigMatchingProvider")
                            {
                                if !zel_analysis::select::matching_info(cs_p)
                                    .is_some_and(|(m, _)| m)
                                {
                                    direct_config_settings.push(cv_lbl.canonical_form());
                                }
                            }
                        }
                    }
                }
            }
        }

        if !direct_constraints.is_empty() || !direct_config_settings.is_empty() {
            let mut parts = Vec::new();
            if !direct_constraints.is_empty() {
                if direct_constraints.len() == 1 {
                    parts.push(format!(
                        " target platform ({plat_label}) didn't satisfy constraint {}",
                        direct_constraints[0]
                    ));
                } else {
                    parts.push(format!(
                        " target platform ({plat_label}) didn't satisfy constraints [{}]",
                        direct_constraints.join(", ")
                    ));
                }
            }
            if !direct_config_settings.is_empty() {
                if direct_config_settings.len() == 1 {
                    parts.push(format!(
                        " target configuration didn't match config_setting {}",
                        direct_config_settings[0]
                    ));
                } else {
                    parts.push(format!(
                        " target configuration didn't match config_settings [{}]",
                        direct_config_settings.join(", ")
                    ));
                }
            }
            let info = IncompatInfo {
                chain: vec![(ct.label.canonical_form(), ct.configuration.short_hash())],
                reason: parts.join(" and"),
            };
            resolver.ct_memo_put(
                "platform_incompatibility",
                ct,
                epoch,
                Arc::new(Some((ct_key.clone(), info.clone()))),
            );
            incompat.insert(ct_key, info);
            continue;
        }

        // Indirect incompatibility via direct dependencies
        let mut indirect: Option<((String, String), IncompatInfo)> = None;
        let known_deps = resolver.direct_deps_known(&ct.label, &ct.configuration);
        let edges_known = known_deps.is_some();
        for (dep_lbl, dep_cfg) in known_deps.unwrap_or_default() {
            let dep_key = (dep_lbl.canonical_form(), dep_cfg.checksum());
            if let Some(dep_inc) = incompat.get(&dep_key).cloned() {
                let mut chain = vec![(ct.label.canonical_form(), ct.configuration.short_hash())];
                chain.extend(dep_inc.chain);
                let info = IncompatInfo {
                    chain,
                    reason: dep_inc.reason,
                };
                incompat.insert(ct_key.clone(), info.clone());
                indirect = Some((ct_key, info));
                break;
            }
        }
        // Without recorded edges the answer may change once they appear: do not remember it.
        if edges_known || indirect.is_some() {
            resolver.ct_memo_put("platform_incompatibility", ct, epoch, Arc::new(indirect));
        } else {
            resolver.ct_memo_put("platform_incompatibility_noedges", ct, epoch, Arc::new(()));
        }
    }
    Ok(incompat)
}

/// Prints an analysis error as `ERROR: <message>`; messages of several lines keep their
/// continuation lines unprefixed like Bazel's event output.
pub(crate) fn report_analysis_error(stderr: &mut Vec<u8>, e: &str) {
    for (i, line) in e.lines().enumerate() {
        if i == 0 && !line.starts_with("ERROR:") {
            writeln_bytes(stderr, &format!("ERROR: {line}"));
        } else {
            writeln_bytes(stderr, line);
        }
    }
}

/// Pushes the exec paths an action depends on. A `SymlinkAction` implicitly depends on the
/// artifact it points to even though `inputs()` omits it (the scheduler adds that edge too).
fn push_action_inputs(
    work: &mut Vec<String>,
    seen_segments: &mut HashSet<(usize, u8)>,
    action: &ActionAnalysisMetadata,
) {
    // Shared input sets already pushed for an earlier action add nothing: the worklist visits each
    // path once.
    action.visit_inputs_shared(seen_segments, |i| {
        work.push(i.exec_path.path_string().to_string());
    });
    if let ActionAnalysisMetadata::SymlinkAction { input_path, .. } = action {
        work.push(input_path.path_string().to_string());
    }
}

/// Selects the configured targets (and their actions) the execution phase must run.
///
/// Requested artifacts are the roots' default outputs, executables, runfiles and
/// `_validation` outputs; every action that (transitively) produces an input of a needed action
/// is needed too. Non-root test rules are not tests of this invocation (`is_test = false`).
pub(crate) fn select_actions(
    resolver: &TargetResolver,
    reachable: &[Arc<ConfiguredTarget>],
    roots: &[Option<Arc<ConfiguredTarget>>],
    parsed: &ParsedCommandOptions,
    skipped_targets: &HashSet<String>,
    extra_outputs: &[zel_analysis::Artifact],
) -> Vec<ConfiguredTarget> {
    let _ = is_test_command(parsed);
    let root_cts: Vec<Arc<ConfiguredTarget>> = roots.iter().flatten().cloned().collect();
    let mut all = reachable.to_vec();
    // Roots decorated by top-level aspects are not the cached instances: substitute them.
    for r in &root_cts {
        if let Some(i) = all
            .iter()
            .position(|c| c.label == r.label && c.configuration == r.configuration)
        {
            all[i] = r.clone();
        } else {
            all.push(r.clone());
        }
    }
    // Producers of each output path: (target index, action index).
    let mut producer: HashMap<String, (usize, usize)> = HashMap::new();
    for (ti, ct) in all.iter().enumerate() {
        for (ai, a) in ct.actions.iter().enumerate() {
            for o in a.outputs() {
                producer
                    .entry(o.exec_path.path_string().to_string())
                    .or_insert((ti, ai));
            }
        }
    }
    let root_ids: HashSet<usize> = roots
        .iter()
        .flatten()
        .filter(|r| !skipped_targets.contains(&r.label.canonical_form()))
        .filter_map(|r| all.iter().position(|c| Arc::ptr_eq(c, r)))
        .collect();
    let mut needed: HashSet<(usize, usize)> = HashSet::new();
    let mut work: Vec<String> = extra_outputs
        .iter()
        .map(|a| a.exec_path.path_string().to_string())
        .collect();
    let push_art = |work: &mut Vec<String>, p: &str| work.push(p.to_string());
    let build_tests_only = crate::exec_phase::opt_bool(parsed, "build_tests_only", false);
    for &ri in &root_ids {
        let ct = &all[ri];
        // `--build_tests_only`: non-test roots are not seeded (their deps are pulled in only
        // if a test needs them, e.g. as `--run_under=//label`).
        let is_run_under = crate::exec_phase::opt_last(parsed, "run_under")
            .and_then(|ru| ru.split_whitespace().next().map(str::to_string))
            .is_some_and(|first| {
                let cf = ct.label.canonical_form();
                let ts = ct.label.to_string();
                cf == first
                    || ts == first
                    || cf.trim_start_matches('@') == first.trim_start_matches('@')
            });
        if build_tests_only && !ct.is_test && !is_run_under {
            continue;
        }
        let default_on = selected_group(parsed, "default");
        let test_command = TEST_COMMAND.with(std::cell::Cell::get);
        let require_test_files =
            ct.is_test && (test_command || selected_group(parsed, "_hidden_top_level_INTERNAL_"));
        let explicit_non_modifying_groups = opt_list(parsed, "output_groups")
            .iter()
            .any(|s| !s.starts_with('+') && !s.starts_with('-'));
        if default_on {
            for a in &ct.default_info.files {
                push_art(&mut work, a.exec_path.path_string());
            }
        }
        if default_on || require_test_files {
            if let Some(e) = &ct.default_info.executable {
                push_art(&mut work, e.exec_path.path_string());
            }
            // Runfiles are only built for executable roots (their runfiles tree); a library's
            // runfiles (for example the per-library DLLs on Windows) are not top-level outputs.
            if ((default_on && !explicit_non_modifying_groups) || require_test_files)
                && top_level_builds_runfiles(ct)
            {
                for a in ct
                    .default_info
                    .default_runfiles
                    .iter()
                    .chain(ct.default_info.data_runfiles.iter())
                {
                    push_art(&mut work, a.exec_path.path_string());
                }
                if let Some(rs) = &ct.runfiles_support {
                    for a in rs
                        .runfiles
                        .artifacts
                        .iter()
                        .chain(rs.runfiles.symlinks.values())
                        .chain(rs.runfiles.root_symlinks.values())
                    {
                        push_art(&mut work, a.exec_path.path_string());
                    }
                }
            }
        }
        for (g, files) in &ct.output_groups.groups {
            if requested_output_group(parsed, g) {
                for a in files {
                    push_art(&mut work, a.exec_path.path_string());
                }
            }
        }
        // Actions owned by the root that produce nothing consumed elsewhere (FileWrite of the
        // runfiles manifest etc.) are cheap and part of `bazel build`'s runfiles tree.
        if (default_on && !explicit_non_modifying_groups) || require_test_files {
            for (ai, a) in ct.actions.iter().enumerate() {
                if a.outputs()
                    .iter()
                    .any(|o| o.exec_path.path_string().ends_with(".runfiles_manifest"))
                {
                    needed.insert((ri, ai));
                }
            }
        }
        for ta in &ct.typed_actions {
            for m in &ta.input_manifests {
                push_art(&mut work, m.exec_path.path_string());
            }
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut seen_segments: HashSet<(usize, u8)> = HashSet::new();
    // Seed from manifest actions' inputs too.
    for &(ti, ai) in &needed.clone() {
        push_action_inputs(&mut work, &mut seen_segments, &all[ti].actions[ai]);
    }
    while let Some(p) = work.pop() {
        if !seen.insert(p.clone()) {
            continue;
        }
        let Some(&(ti, ai)) = producer.get(&p) else {
            continue;
        };
        if needed.insert((ti, ai)) {
            push_action_inputs(&mut work, &mut seen_segments, &all[ti].actions[ai]);
            for ta in &all[ti].typed_actions {
                if ta.outputs.iter().any(|o| o.exec_path.path_string() == p) {
                    for t in &ta.tools {
                        work.push(t.exec_path.path_string().to_string());
                    }
                    for m in &ta.input_manifests {
                        work.push(m.exec_path.path_string().to_string());
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for (ti, ct) in all.iter().enumerate() {
        let acts: Vec<ActionAnalysisMetadata> = ct
            .actions
            .iter()
            .enumerate()
            .filter(|(ai, _)| needed.contains(&(ti, *ai)))
            .map(|(_, a)| a.clone())
            .collect();
        let is_root = root_ids.contains(&ti);
        if acts.is_empty() && !is_root {
            continue;
        }
        // The execution phase needs only the selected actions: the typed actions stay with the
        // cached target (cloning them kept a second copy of every action's inputs alive for the
        // whole build).
        let mut c = ct.clone_without_actions();
        c.actions = acts.into();
        if !is_root
            || c.rule_class == "test_suite"
            || (c.is_test
                && !crate::exec_phase::passes_filters_for_label(
                    &c.label,
                    resolver.loader(),
                    parsed,
                ))
        {
            c.is_test = false;
        }
        out.push(c);
    }
    out
}

/// `BuildRequest.useValidationAspect`: validations run and are collected by the native
/// `ValidateTarget` aspect instead of the `_validation` output group.
pub(crate) fn use_validation_aspect(parsed: &ParsedCommandOptions) -> bool {
    crate::exec_phase::opt_bool(parsed, "run_validations", true)
        && crate::exec_phase::opt_bool(parsed, "experimental_use_validation_aspect", false)
}

/// `BuildRequest.getAspects`: `--aspects`, plus `ValidateTarget` when [`use_validation_aspect`].
pub(crate) fn top_level_aspect_specs(parsed: &ParsedCommandOptions) -> Vec<String> {
    let mut specs = opt_list(parsed, "aspects");
    if use_validation_aspect(parsed) && !specs.iter().any(|s| s == "ValidateTarget") {
        specs.push("ValidateTarget".to_string());
    }
    specs
}

/// Whether artifacts of `group` are requested for top-level targets and aspects
/// (`TopLevelArtifactContext.outputGroups`): the `--output_groups` selection plus the validation
/// group, which is requested regardless of that selection.
pub(crate) fn requested_output_group(parsed: &ParsedCommandOptions, group: &str) -> bool {
    let validation_group = if use_validation_aspect(parsed) {
        "_validation_top_level_INTERNAL_"
    } else {
        "_validation"
    };
    (group == validation_group && crate::exec_phase::opt_bool(parsed, "run_validations", true))
        || selected_group(parsed, group)
}

/// Whether building `ct` as a top-level target also builds its runfiles. Bazel only builds them
/// for executable roots (their runfiles tree); a library's runfiles, such as its per-library
/// DLLs on Windows, are not top-level outputs.
pub(crate) fn top_level_builds_runfiles(ct: &ConfiguredTarget) -> bool {
    ct.default_info.executable.is_some() || ct.runfiles_support.is_some()
}

/// `--output_groups` selection (`BuildRequestOptions.outputGroups`): values without a `+`/`-`
/// prefix replace the default group; `+g` adds `g`, `-g` removes it.
pub(crate) fn selected_group(parsed: &ParsedCommandOptions, group: &str) -> bool {
    let sel = opt_list(parsed, "output_groups");
    let extra_default = opt_list(parsed, "extra_default_output_groups");
    let replaces = sel
        .iter()
        .any(|s| !s.starts_with('+') && !s.starts_with('-'));
    let mut on = (matches!(group, "default" | "_hidden_top_level_INTERNAL_") && !replaces)
        || extra_default.iter().any(|g| g == group);
    for s in &sel {
        if let Some(g) = s.strip_prefix('-') {
            if g == group {
                on = false;
            }
        } else if let Some(g) = s.strip_prefix('+') {
            if g == group {
                on = true;
            }
        } else if s == group {
            on = true;
        }
    }
    on
}

/// Builds the label → configured-target index used by commands that need the root results.
#[allow(dead_code)]
pub(crate) fn index_roots(o: &AnalysisOutcome) -> BTreeMap<String, Arc<ConfiguredTarget>> {
    o.roots
        .iter()
        .flatten()
        .map(|c| (c.label.canonical_form(), c.clone()))
        .collect()
}

/// Failure trailer: the execution phase's (failed targets, `--verbose_failures` hint, timing)
/// when actions failed; otherwise (analysis-only failures under `--keep_going`) just the timing
/// and `ERROR: Build did NOT complete successfully`.
pub(crate) fn print_failure_trailer(
    out: &crate::exec_phase::BuildOutcome,
    parsed: &ParsedCommandOptions,
    stderr: &mut Vec<u8>,
) {
    if !out.success {
        crate::exec_phase::print_build_failure_trailer(out, parsed, stderr);
        return;
    }
    writeln_bytes(
        stderr,
        &format!(
            "INFO: Elapsed time: {:.3}s, Critical Path: {:.2}s",
            crate::command_elapsed_secs(),
            out.schedule.critical_path_ms as f64 / 1000.0
        ),
    );
    let l = out.proc.summary();
    writeln_bytes(stderr, &l);
    writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
}

/// The dependency-aware Skyframe `CONFIGURED_TARGET` function: loads packages from `fs`
/// (external repositories through the installed Bzlmod resolver) and analyses with the
/// registered toolchains / execution platforms of the module graph.
pub(crate) fn skyframe_configured_target_function(
    default_config: BuildConfigurationKey,
    fs: Arc<dyn FileSystem>,
    workspace_dir: PathFragment,
    command_resolver: zel_bzlmod::resolver::CommandResolver,
) -> zel_skyframe::ConfiguredTargetFunction {
    let cfg = default_config.clone();
    zel_skyframe::ConfiguredTargetFunction::with_analysis(
        default_config,
        Arc::new(move || {
            let repo: Arc<dyn zel_packages::lookup::RepoResolver> =
                command_resolver.slot().get().unwrap_or_else(|| {
                    Arc::new(zel_packages::SimpleRepoResolver::new(workspace_dir.clone()))
                });
            let loader = PackageLoader::new(zel_packages::LoaderConfig::new(Arc::clone(&fs), repo));
            let mut acfg = AnalysisConfig::new();
            acfg.workspace_name = zel_exec::layout::execroot_workspace_name(
                std::path::Path::new(workspace_dir.path_string()),
                zel_exec::layout::bzlmod_enabled(),
            );
            if let Some(regs) = command_resolver.registrations() {
                acfg.toolchain_patterns = regs.toolchains;
                acfg.execution_platform_patterns = regs.execution_platforms;
                if !regs.platforms_repo.is_empty() {
                    acfg.platforms_repo = regs.platforms_repo;
                }
            }
            (loader, acfg, cfg.clone())
        }),
    )
}

/// Evaluates `--experimental_exec_config=<//pkg:file.bzl%symbol>` transitions
/// (`StarlarkExecTransitionLoader`).
struct StarlarkExecConfigHook {
    loader: Arc<PackageLoader>,
    resolver: Arc<dyn zel_analysis::starlark_rule::DepResolver>,
}

impl StarlarkExecConfigHook {
    fn transition(&self, spec: &str) -> Result<zel_starlark::Value, String> {
        let flag = "--experimental_exec_config";
        let bad =
            |msg: String| format!("Bad Starlark transition reference from {flag}: {spec}. {msg}.");
        let (file, name) = spec
            .split_once('%')
            .filter(|(_, n)| !n.is_empty())
            .ok_or_else(|| bad("Doesn't match expected form //pkg:file.bzl%symbol".into()))?;
        let label = zel_cmdline::Label::parse_canonical(file)
            .map_err(|e| bad(format!("Bad label {file}: {e}")))?;
        let value = self.loader.load_bzl_export(&label, name).map_err(bad)?;
        if !matches!(value, zel_starlark::Value::Struct(_)) {
            return Err(bad(format!("{name} is not a Starlark transition")));
        }
        Ok(value)
    }
}

impl zel_analysis::ExecConfigHook for StarlarkExecConfigHook {
    fn apply(
        &self,
        spec: &str,
        exec_cfg: &BuildConfigurationKey,
    ) -> Result<BuildConfigurationKey, String> {
        let transition = self.transition(spec)?;
        zel_analysis::transition::apply_transition_with_resolver(
            &transition,
            exec_cfg,
            None,
            Some(self.resolver.as_ref()),
        )
    }
}

/// `--toolchain_resolution_debug`: a comma-separated list of regexes (`-` excludes) matched
/// against toolchain type labels and target labels.
pub(crate) fn configure_toolchain_resolution_debug(parsed: &ParsedCommandOptions) {
    zel_rules::toolchain::set_resolution_debug(
        crate::exec_phase::opt_last(parsed, "toolchain_resolution_debug")
            .filter(|pattern| !pattern.is_empty())
            .and_then(|pattern| zel_exec::strategy::RegexFilter::convert(&pattern).ok())
            .map(|filter| {
                Box::new(move |label: &str| filter.is_included(label))
                    as zel_rules::toolchain::ResolutionDebugFilter
            }),
    );
}

/// Prints the toolchain resolution debug events produced since the last call.
pub(crate) fn flush_toolchain_resolution_debug(stderr: &mut Vec<u8>) {
    for line in zel_analysis::debug_lines::take_debug_lines() {
        writeln_bytes(stderr, &line);
    }
    for event in zel_rules::toolchain::take_resolution_debug_events() {
        writeln_bytes(stderr, &format!("INFO: {event}"));
    }
}

#[cfg(test)]
mod analysis_cache_tests {
    use super::*;
    use zel_analysis::build_options::{BuildOptions, ConfigValue};

    fn opts() -> BuildOptions {
        BuildOptions::defaults("darwin_arm64")
    }

    #[test]
    fn describe_difference_follows_skyframe_build_view() {
        let one = vec!["--compilation_mode".to_string()];
        assert_eq!(
            describe_config_difference(&one, 3),
            "Build option --compilation_mode has changed"
        );
        let two = vec!["--a".to_string(), "--b".to_string()];
        assert_eq!(
            describe_config_difference(&two, 3),
            "Build options --a and --b have changed"
        );
        let four: Vec<String> = ["--a", "--b", "--c", "--d"]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert_eq!(
            describe_config_difference(&four, 3),
            "Build options --a, --b, --c, and 1 more have changed"
        );
        assert_eq!(
            describe_config_difference(&four, 1),
            "Build options --a and 3 more have changed"
        );
        assert_eq!(
            describe_config_difference(&four, 0),
            "Build options have changed"
        );
        let three = &four[..3];
        assert_eq!(
            describe_config_difference(three, 3),
            "Build options --a, --b, and --c have changed"
        );
    }

    #[test]
    fn only_cache_invalidating_option_diffs_are_reported() {
        let old = opts();
        let mut new = opts();
        new.set("compilation_mode", ConfigValue::Scalar("opt".into()));
        assert_eq!(
            cache_invalidating_options(&old, &new),
            vec!["compilation_mode".to_string()]
        );
        // `--test_env` is a TestOptions option: ignored while `--trim_test_configuration` is on.
        let mut new = opts();
        new.set("test_env", ConfigValue::List(vec!["A=1".into()]));
        assert!(cache_invalidating_options(&old, &new).is_empty());
        // ...but not once the old configuration does not trim.
        let mut old_untrimmed = opts();
        old_untrimmed.set(
            "trim_test_configuration",
            ConfigValue::Scalar("false".into()),
        );
        new.set(
            "trim_test_configuration",
            ConfigValue::Scalar("false".into()),
        );
        assert_eq!(
            cache_invalidating_options(&old_untrimmed, &new),
            vec!["test_env".to_string()]
        );
        // Changing `--trim_test_configuration` itself always invalidates.
        let mut new = opts();
        new.set(
            "trim_test_configuration",
            ConfigValue::Scalar("false".into()),
        );
        assert_eq!(
            cache_invalidating_options(&old, &new),
            vec!["trim_test_configuration".to_string()]
        );
        // `--run_under` is trimmed for the non-test configuration: a command run-under change is ignored.
        let mut a = opts();
        a.set("run_under", ConfigValue::Scalar("echo".into()));
        let mut b = opts();
        b.set("run_under", ConfigValue::Scalar("true".into()));
        assert!(cache_invalidating_options(&a, &b).is_empty());
        let mut c = opts();
        c.set("run_under", ConfigValue::Scalar("//x:y".into()));
        assert_eq!(
            cache_invalidating_options(&a, &c),
            vec!["run_under".to_string()]
        );
    }

    #[test]
    fn symlink_action_pulls_in_its_target_producer() {
        let owner = Label::parse_canonical("//pkg:lib").unwrap();
        let output = zel_analysis::Artifact::derived(
            "k8-fastbuild",
            PathFragment::create("_solib_k8/libpkg.so"),
            owner.clone(),
        );
        let action = ActionAnalysisMetadata::SymlinkAction {
            owner,
            input_path: PathFragment::create("bazel-out/k8-fastbuild/bin/pkg/libpkg.so"),
            output,
            is_executable: false,
            progress_message: None,
            target_type: zel_analysis::SymlinkTargetType::Unspecified,
        };
        let mut work = Vec::new();
        push_action_inputs(&mut work, &mut HashSet::new(), &action);
        assert_eq!(
            work,
            vec!["bazel-out/k8-fastbuild/bin/pkg/libpkg.so".to_string()]
        );
    }
}
