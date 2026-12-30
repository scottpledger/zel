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

//! Bazel Analysis Phase (`BuildConfigurationValue`, `Transition`, `Artifact`,
//! `ActionAnalysisMetadata`, `ConfiguredTarget`, and Core Providers).
//! Mirrors `src/main/java/com/google/devtools/build/lib/analysis` and `actions`.

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;
use zel_cmdline::Label;
use zel_util::Fingerprint;
use zel_vfs::typed_paths::{ExecPath, RootRelativePath};
use zel_vfs::PathFragment;

pub mod action;
pub mod action_inputs;
pub mod action_stats;
pub mod args;
pub mod build_options;
mod build_options_table;
pub mod build_setting_type;
pub mod command_helper;
pub mod conflict_index;
pub mod debug_lines;
pub mod fragments;
pub mod javac_options;
pub mod location;
pub mod nested_set;
pub mod objects;
pub mod repo_mapping;
pub mod runfiles;
pub mod select;
pub mod serialization;
pub mod starlark_rule;
pub mod transition;

pub use action::*;
pub use args::{expand_tree_artifact_args, DeferredArgs, TREE_MARKER};
pub use runfiles::*;

/// Original value, type, and exact list elements of a transitioned Starlark setting, if set.
pub type StarlarkTransitionBaseline = Option<(
    String,
    build_setting_type::BuildSettingType,
    Option<Vec<String>>,
)>;

/// Whether the source configuration of an exec configuration was test-trimmed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceTrimming {
    /// Derive it from the options (trimmed unless `keep_test_exec`).
    Inferred,
    Trimmed,
    Untrimmed,
}

impl From<bool> for SourceTrimming {
    fn from(trimmed: bool) -> Self {
        if trimmed {
            Self::Trimmed
        } else {
            Self::Untrimmed
        }
    }
}

/// Values derived purely from a [`BuildConfigurationKey`], memoized per distinct key.
struct DerivedConfigData {
    checksum: String,
    node_key: Arc<str>,
    /// `node_key` interned once, so building a [`serialization::NodeKey`] needs no hashing of it.
    node_id: serialization::ConfigId,
    /// [`REGISTRY_EPOCH`] this configuration was last recorded in the registry at, so
    /// `short_hash()` takes the registry lock once per configuration, not once per call.
    registered_epoch: std::sync::atomic::AtomicU64,
    /// [`BuildConfigurationKey::build_options`] of this configuration, built on first use.
    options: std::sync::OnceLock<Arc<build_options::BuildOptions>>,
}

/// Hashes a `u64` that is already a hash.
#[derive(Default)]
struct PreHashed(u64);

impl std::hash::Hasher for PreHashed {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(*b);
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

/// A fast, non-cryptographic hasher (the multiply-rotate scheme of `rustc-hash`, with a final
/// mix so the low bits that pick a shard are good). It only buckets a configuration key in
/// memory, where collisions are resolved by comparing keys, so SipHash's resistance to
/// crafted input buys nothing here.
#[derive(Default)]
struct KeyHasher(u64);

impl KeyHasher {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 32;
        h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h ^ (h >> 29)
    }
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            self.add(u64::from_le_bytes(*c));
        }
        if !rest.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(buf) ^ ((rest.len() as u64) << 56));
        }
    }
    fn write_u8(&mut self, n: u8) {
        self.add(u64::from(n));
    }
    fn write_u32(&mut self, n: u32) {
        self.add(u64::from(n));
    }
    fn write_u64(&mut self, n: u64) {
        self.add(n);
    }
    fn write_usize(&mut self, n: usize) {
        self.add(n as u64);
    }
}

type DerivedBucket = Vec<(BuildConfigurationKey, Arc<DerivedConfigData>)>;
type DerivedShard = std::sync::RwLock<
    std::collections::HashMap<u64, DerivedBucket, std::hash::BuildHasherDefault<PreHashed>>,
>;

const DERIVED_SHARDS: usize = 32;
/// Entries per shard before it is cleared (2048 configurations overall, as before).
const DERIVED_SHARD_CAPACITY: usize = 64;

/// Bumped by [`reset_registered_configurations`]; see `DerivedConfigData::registered_epoch`.
static REGISTRY_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Key identifying a `BuildConfigurationValue` in Skyframe.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BuildConfigurationKey {
    pub cpu: String,
    pub compilation_mode: String,
    pub is_exec: bool,
    pub core_only: bool,
    /// Whether platform flags or mappings have been applied at this configuration boundary.
    pub platform_mapping_applied: bool,
    /// The target keeps the test fragment (`TestTrimmingTransitionFactory.create` returned
    /// `NoTransition`: test rules, test_suite, aliases): its options are the untrimmed ones.
    pub keep_test: bool,
    /// The test fragment was removed by an earlier rule transition.
    pub test_options_trimmed: bool,
    /// Exec configuration that keeps the test fragment (the exec transition applied directly to a test
    /// target's attribute, e.g. its coverage tools, before any test trimming).
    pub keep_test_exec: bool,
    /// Options a transition sets *after* the exec transition (`name` without dashes -> value);
    /// they also contribute to the `ST-<hash>` suffix through `transition_changes`.
    pub post_exec: zel_util::shared_map::SharedMap<String, String>,
    /// `--define=k=v` values.
    pub user_defines: zel_util::shared_map::SharedMap<String, String>,
    /// Starlark build-setting values (`--//pkg:flag=v`), keyed by canonical label string.
    pub flag_values: zel_util::shared_map::SharedMap<String, String>,
    /// Exact elements of list-valued Starlark settings in `flag_values`.
    pub flag_list_values: zel_util::shared_map::SharedMap<String, Vec<String>>,
    /// `config.<type>` of each Starlark flag in `flag_values` (label -> `string`/`bool`/`int`/`string_list`/...).
    pub flag_types: zel_util::shared_map::SharedMap<String, build_setting_type::BuildSettingType>,
    /// Resolved scopes for explicitly set Starlark build settings.
    pub flag_scopes: zel_util::shared_map::SharedMap<String, String>,
    /// Original encoded values and types of Starlark settings touched by transitions.
    pub flag_transition_baseline:
        zel_util::shared_map::SharedMap<String, StarlarkTransitionBaseline>,
    /// Other native options by name without dashes (`copt`, `cxxopt`, `platforms`, ...);
    /// comma-separated options are `,`-joined and repeatable unsplit options are `\x1f`-joined.
    pub options: zel_util::shared_map::SharedMap<String, String>,
    /// `--platforms` (target platform labels).
    pub platforms: zel_util::shared_map::Shared<Vec<String>>,
    /// `affected by Starlark transition` (`CoreOptions.affectedByStarlarkTransition`): the sorted
    /// names of options Starlark transitions changed under the `legacy` naming scheme, plus the
    /// exec transition's diff with `--experimental_exec_configuration_distinguisher=diff_to_affected`.
    pub affected_by_starlark_transition:
        zel_util::shared_map::Shared<std::collections::BTreeSet<String>>,
    /// `platform_suffix` the exec transition fixed for `--experimental_exec_configuration_distinguisher=full_hash`
    /// (`exec-<hash of the configuration at exec time>`); later transitions do not change it.
    pub exec_platform_suffix: Option<String>,
    /// The top-level configuration an exec configuration was derived from; the baseline of
    /// `--experimental_output_directory_naming_scheme=diff_against_baseline` (`None` otherwise).
    pub exec_baseline: Option<Box<BuildConfigurationKey>>,
    /// Options whose value differs from the baseline (top-level) configuration, as rendered by
    /// Java's `toString` (`[a, b]` for lists). Drives the `ST-<hash>` suffix of the output
    /// directory name; `cpu`, `compilation_mode` and `platform_suffix` never appear here (they
    /// are explicit in the directory name).
    pub transition_changes: zel_util::shared_map::SharedMap<String, String>,
    /// Baseline rendering (`None` = unset) of every option touched by a transition, so that a
    /// later transition restoring the baseline value removes the change again
    /// (`OptionsDiff` against the baseline options).
    pub transition_baseline: zel_util::shared_map::SharedMap<String, Option<String>>,
    /// Environment-related options (`--action_env`, `--host_action_env`, `--test_env`,
    /// `--incompatible_strict_action_env`, `--enable_runfiles`) in command-line order.
    pub env: zel_util::shared_map::Shared<zel_util::action_env::EnvConfig>,
    /// Every native option set on the command line (post expansion), typed as its Java value
    /// (`build_options::ConfigValue`) together with the raw rendering that was put into
    /// [`options`](Self::options); drives [`build_options`](Self::build_options).
    pub native: zel_util::shared_map::SharedMap<String, NativeSetting>,
}

/// A command-line native option: the raw (comma-joined) string mirrored in
/// `BuildConfigurationKey::options` and the converted Java value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NativeSetting {
    pub raw: String,
    pub value: build_options::ConfigValue,
}

/// `CoreOptions.OutputDirectoryNamingScheme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputDirectoryNamingScheme {
    Legacy,
    DiffAgainstBaseline,
    DiffAgainstDynamicBaseline,
}

/// Options that are explicit in the output directory name and therefore excluded from the
/// `ST-<hash>` (`OutputPathMnemonicComputer`).
pub const EXPLICIT_IN_OUTPUT_PATH: &[&str] = &[
    "//command_line_option:cpu",
    "//command_line_option:compilation_mode",
    "//command_line_option:platform_suffix",
];

/// Starlark semantics flags (`BuildLanguageOptions`) carried in `BuildConfigurationKey::options`
/// with their Bazel 9.3.2 defaults. These are global semantics flags (not `FragmentOptions`), so
/// they do not participate in `BuildOptions::checksum()` and must be preserved across exec and
/// no-config transitions.
pub const STARLARK_SEMANTICS_CONFIG_OPTIONS: &[(&str, &str)] = &[
    ("incompatible_allow_tags_propagation", "true"),
    ("incompatible_stop_exporting_build_file_path", "false"),
    ("incompatible_disallow_ctx_resolve_tools", "true"),
    (
        "incompatible_disable_target_default_provider_fields",
        "false",
    ),
    ("incompatible_locations_prefers_executable", "true"),
    ("experimental_platforms_api", "false"),
    ("experimental_google_legacy_api", "false"),
    ("incompatible_enable_proto_toolchain_resolution", "true"),
];

fn varint_len_prefixed(s: &str, out: &mut Vec<u8>) {
    let mut n = s.len();
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
    out.extend_from_slice(s.as_bytes());
}

/// `OutputPathMnemonicComputer.transitionDirectoryNameFragment`: the first 12 hex digits of the
/// SHA-256 of the length-prefixed (protobuf varint) `key=value` strings.
pub fn transition_directory_name_fragment<'a>(opts: impl IntoIterator<Item = &'a str>) -> String {
    let mut buf = Vec::new();
    for o in opts {
        varint_len_prefixed(o, &mut buf);
    }
    let d = zel_util::sha256::digest(&buf);
    format!("ST-{}", &zel_util::to_hex(&d)[..12])
}

/// Evaluates a custom `--experimental_exec_config=<//pkg:file.bzl%symbol>` Starlark transition
/// (`StarlarkExecTransitionLoader`). Installed by the server, which owns the package loader.
pub trait ExecConfigHook: Send + Sync {
    /// Applies the transition named by `spec` to the exec configuration `exec_cfg`.
    fn apply(
        &self,
        spec: &str,
        exec_cfg: &BuildConfigurationKey,
    ) -> Result<BuildConfigurationKey, String>;
}

static EXEC_CONFIG_HOOK: std::sync::RwLock<Option<std::sync::Arc<dyn ExecConfigHook>>> =
    std::sync::RwLock::new(None);

/// Installs (or clears) the custom exec transition evaluator.
pub fn set_exec_config_hook(hook: Option<std::sync::Arc<dyn ExecConfigHook>>) {
    *EXEC_CONFIG_HOOK.write().unwrap() = hook;
}

/// `--experimental_propagate_custom_flag` entries (`CustomFlagConverter`): an entry starting with
/// `//` or `@` is a Starlark flag label (a `/...` suffix makes it a package-prefix pattern),
/// anything else is a `--define` key. Returns (define keys, flag labels, label prefixes) with the
/// leading `@`s of labels dropped so spellings compare equal.
fn propagated_custom_flags(raw: &[String]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut defines = Vec::new();
    let mut labels = Vec::new();
    let mut prefixes = Vec::new();
    for entry in raw {
        if entry.starts_with("//") || entry.starts_with('@') {
            let e = entry.trim_start_matches('@');
            match e.strip_suffix("/...") {
                Some(prefix) => prefixes.push(prefix.to_string()),
                None => labels.push(e.to_string()),
            }
        } else if !entry.is_empty() {
            defines.push(entry.clone());
        }
    }
    (defines, labels, prefixes)
}

impl Default for BuildConfigurationKey {
    fn default() -> Self {
        Self::target("k8", "fastbuild")
    }
}

impl BuildConfigurationKey {
    fn platform_in_output_dir(&self) -> bool {
        self.option_str("experimental_platform_in_output_dir")
            .map(|setting| !matches!(setting.to_ascii_uppercase().as_str(), "NO" | "FALSE" | "0"))
            .unwrap_or(true)
    }

    /// The platform part of the output directory name
    /// (`OutputPathMnemonicComputer.handlePlatformCpuDescriptor` / `computePlatformName`):
    /// a literal `multi-platform` when `--platforms` has more than one value, otherwise the
    /// `--experimental_override_platform_cpu_name` name, then (with
    /// `--experimental_use_platforms_in_output_dir_legacy_heuristic`, the default) the platform
    /// label's name (the CPU for the default platforms), and otherwise
    /// `platform-<hex of Java's String.hashCode of the unambiguous label>`.
    fn platform_output_dir_segment(&self, override_name: Option<String>) -> String {
        if self.platforms.len() > 1 {
            return "multi-platform".to_string();
        }
        if let Some(o) = override_name {
            return o;
        }
        let platform = self.target_platform_label();
        let legacy = self
            .option_str("experimental_use_platforms_in_output_dir_legacy_heuristic")
            .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "false" | "no" | "0"))
            .unwrap_or(true);
        if legacy {
            // `Label.getName()`: the target name after `:` (or the last path segment of `//a/b`).
            let name = match platform.rsplit_once(':') {
                Some((_, n)) => n,
                None => platform.rsplit('/').next().unwrap_or(platform.as_str()),
            };
            // `PlatformOptions.platformIsDefault`.
            if matches!(
                name,
                "host" | "host_platform" | "target_platform" | "default_host" | "default_target"
            ) {
                self.cpu.clone()
            } else {
                name.to_string()
            }
        } else {
            let unambiguous = if platform.starts_with("@@") {
                platform
            } else if platform.starts_with('@') {
                format!("@{platform}")
            } else {
                format!("@@{platform}")
            };
            let mut h: i32 = 0;
            for u in unambiguous.encode_utf16() {
                h = h.wrapping_mul(31).wrapping_add(u as i32);
            }
            format!("platform-{:X}", h as u32)
        }
    }

    /// `PlatformOptions.computeTargetPlatform`: the first `--platforms` entry, else `--host_platform`.
    fn target_platform_label(&self) -> String {
        self.platforms
            .first()
            .cloned()
            .or_else(|| self.option_str("host_platform").filter(|p| !p.is_empty()))
            .unwrap_or_else(|| "@bazel_tools//tools:host_platform".to_string())
    }

    /// `CoreOptions.usePlatformInOutputDir` for a target (non-exec) configuration with
    /// `--experimental_platform_in_output_dir=yes`: honors
    /// `--incompatible_limit_platforms_in_output_dir_to`.
    fn platform_allowed_in_output_dir(&self, platform: &str) -> bool {
        let name = "incompatible_limit_platforms_in_output_dir_to";
        let limit: Vec<String> = match self.native.get(name).map(|n| &n.value) {
            Some(build_options::ConfigValue::List(l)) => l.clone(),
            _ => self
                .options
                .get(name)
                .map(|s| {
                    s.split([build_options::MULTI_OPT_SEP, ','])
                        .filter(|e| !e.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        };
        let norm = |l: &str| l.trim_start_matches('@').to_string();
        limit.is_empty() || limit.iter().any(|l| norm(l) == norm(platform))
    }

    pub fn target(cpu: impl Into<String>, compilation_mode: impl Into<String>) -> Self {
        Self {
            cpu: cpu.into(),
            compilation_mode: compilation_mode.into(),
            is_exec: false,
            core_only: false,
            platform_mapping_applied: false,
            keep_test: false,
            test_options_trimmed: false,
            keep_test_exec: false,
            post_exec: Default::default(),
            user_defines: Default::default(),
            flag_values: Default::default(),
            flag_list_values: Default::default(),
            flag_types: Default::default(),
            flag_scopes: Default::default(),
            flag_transition_baseline: Default::default(),
            options: Default::default(),
            platforms: Default::default(),
            exec_platform_suffix: None,
            affected_by_starlark_transition: Default::default(),
            exec_baseline: None,
            transition_changes: Default::default(),
            transition_baseline: Default::default(),
            env: Default::default(),
            native: Default::default(),
        }
    }

    /// Returns true when `self.options[name]` was populated or mutated independently of
    /// `self.native[name]` (e.g. by a configuration transition, platform flags, or direct
    /// insertion into `options`).
    pub fn has_options_override(&self, name: &str) -> bool {
        let Some(raw) = self.options.get(name) else {
            return false;
        };
        let Some(n) = self.native.get(name) else {
            return true;
        };
        if n.raw != *raw {
            let clo = format!("//command_line_option:{name}");
            if n.raw.contains(build_options::MULTI_OPT_SEP)
                && !self.transition_changes.contains_key(&clo)
                && !self.post_exec.contains_key(name)
                && n.raw.replace(build_options::MULTI_OPT_SEP, ",") == *raw
            {
                return false;
            }
            return true;
        }
        raw.is_empty()
            && match &n.value {
                build_options::ConfigValue::List(vs) => !vs.is_empty(),
                build_options::ConfigValue::Scalar(s) => !s.is_empty(),
                build_options::ConfigValue::Null => false,
            }
    }

    /// Returns the string rendering of option `name` from `options`, `native`, or the default in
    /// `build_options_table`.
    pub fn option_str(&self, name: &str) -> Option<String> {
        let null_default = build_options::find_option(name)
            .map(|(_, o)| o.default == "null")
            .unwrap_or(false);
        if let Some(v) = self.options.get(name) {
            if null_default && (v == "null" || v == NULL_VALUE) {
                return None;
            }
            return Some(v.clone());
        }
        let native_name = if self.is_exec && name == "java_launcher" {
            "host_java_launcher"
        } else {
            name
        };
        if let Some(n) = self.native.get(native_name) {
            return match &n.value {
                build_options::ConfigValue::Null => None,
                other => Some(other.display()),
            };
        }
        build_options::find_option(name)
            .map(|(_, o)| o.default)
            .filter(|d| *d != "null")
            .or_else(|| {
                STARLARK_SEMANTICS_CONFIG_OPTIONS
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, d)| *d)
            })
            .map(str::to_string)
    }

    /// Cache key suffix for non-default Starlark semantics flags carried in `self.options`.
    /// Empty when all tracked semantics flags match their Bazel 9.3.2 defaults.
    pub fn semantics_cache_key(&self) -> String {
        let mut out = String::new();
        for &(name, default) in STARLARK_SEMANTICS_CONFIG_OPTIONS {
            let default_bool = default == "true";
            let effective = self.bool_option(name, default_bool);
            if effective != default_bool {
                out.push(';');
                out.push_str(name);
                out.push('=');
                out.push_str(if effective { "true" } else { "false" });
            }
        }
        // Not a StarlarkSemantics flag, but it changes analysis results (the
        // `TransitiveVisibilityProvider`) without altering the configuration checksum.
        if self.bool_option("experimental_enforce_transitive_visibility", false) {
            out.push_str(";experimental_enforce_transitive_visibility=true");
        }
        // `--evaluating_for_analysis_test` makes an `analysis_test` rule fail analysis, so a
        // result cached for the plain configuration must not be reused for it.
        if self.bool_option("evaluating_for_analysis_test", false) {
            out.push_str(";evaluating_for_analysis_test=true");
        }
        out
    }

    /// Resolves a `--flag_alias=<alias>=<label>` target label in this configuration, if any.
    pub fn flag_alias_target(&self, alias: &str) -> Option<String> {
        let mut found: Option<String> = None;
        if let Some(n) = self.native.get("flag_alias") {
            if let build_options::ConfigValue::List(entries) = &n.value {
                for entry in entries {
                    if let Some((k, v)) = entry.split_once('=') {
                        if k == alias && !v.is_empty() {
                            found = Some(v.to_string());
                        }
                    }
                }
            }
        }
        if let Some(raw) = self.options.get("flag_alias") {
            for entry in raw.split(',').filter(|s| !s.is_empty()) {
                if let Some((k, v)) = entry.split_once('=') {
                    if k == alias && !v.is_empty() {
                        found = Some(v.to_string());
                    }
                }
            }
        }
        found
    }

    /// Reads a boolean option (`options` / `native` / default).
    pub fn bool_option(&self, name: &str, default: bool) -> bool {
        let val = self.option_str(name);
        match val.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("true" | "1" | "yes" | "t" | "y") => true,
            Some("false" | "0" | "no" | "f" | "n") => false,
            _ => default,
        }
    }

    pub fn has_separate_genfiles_directory(&self) -> bool {
        !self.bool_option("incompatible_merge_genfiles_directory", true)
    }

    pub fn genfiles_root(&self) -> ArtifactRoot {
        if self.has_separate_genfiles_directory() {
            ArtifactRoot::SeparateGenfiles
        } else {
            ArtifactRoot::Genfiles
        }
    }

    /// The last registered short name for the target platform, if any.
    pub fn platform_cpu_name_override(&self, platform: &Label) -> Option<String> {
        let name = "experimental_override_platform_cpu_name";
        let entries: Vec<String> = if self.has_options_override(name) {
            self.options
                .get(name)
                .map(|s| {
                    s.split(build_options::MULTI_OPT_SEP)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            match self.native.get(name).map(|n| &n.value) {
                Some(build_options::ConfigValue::List(entries)) => entries.clone(),
                _ => Vec::new(),
            }
        };
        entries
            .iter()
            .rev()
            .filter_map(|entry| entry.split_once('='))
            .find_map(|(key, value)| {
                Label::parse_canonical(key)
                    .ok()
                    .filter(|label| label == platform)
                    .map(|_| value.to_string())
            })
    }

    /// The configuration's action environment (`BuildConfigurationValue.getActionEnvironment`):
    /// `--host_action_env` replaces `--action_env` in exec configurations.
    pub fn action_environment(&self) -> zel_util::action_env::ActionEnvironment {
        self.env.action_environment(self.is_exec)
    }

    /// `BuildConfigurationValue.getTestActionEnvironment` (`--test_env`): empty when test
    /// options have been trimmed (`!keep_test && !keep_test_exec` or `core_only`).
    pub fn test_action_environment(&self) -> zel_util::action_env::ActionEnvironment {
        let trimmed = self.core_only
            || (!self.keep_test
                && !self.keep_test_exec
                && self.bool_option("trim_test_configuration", true));
        if trimmed {
            zel_util::action_env::ActionEnvironment::EMPTY
        } else {
            self.env.test_environment()
        }
    }

    /// The exec configuration for the default execution platform (`@platforms//host:host`).
    pub fn to_exec(&self) -> Self {
        self.to_exec_for("@@platforms//host:host")
    }

    /// The exec configuration of the tools a target needs when no toolchain resolution picked a platform:
    /// the execution platform is `--host_platform` (default `@platforms//host:host`).
    pub fn to_exec_on_host_platform(&self) -> Self {
        let host = self
            .native
            .get("host_platform")
            .map(|s| s.value.display())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "@@platforms//host:host".to_string());
        self.to_exec_for(&host)
    }

    /// The extra exec configurations `--collect_code_coverage` creates for the coverage tools of a test
    /// target (`coverage_support`, `lcov_merger`, ...): the exec transition of the *untrimmed* test
    /// configuration, and the tools' Java launcher variant with its own transition suffix. The Java
    /// runtime version is what the 9.3.2 coverage tools request (observed with the real binary:
    /// `...-opt-exec-ST-9b53c6127b00`).
    pub fn coverage_tool_configs(&self) -> Vec<Self> {
        let base = self.to_exec_on_host_platform();
        let mut untrimmed = base.clone();
        untrimmed.keep_test_exec = true;
        // The untrimmed variant's exec transition ran on an untrimmed source (full_hash covers it).
        untrimmed.refreeze_exec_suffix(false);
        let mut java = base;
        java.options.insert(
            "java_runtime_version".to_string(),
            "remotejdk_25".to_string(),
        );
        java.post_exec.insert(
            "java_runtime_version".to_string(),
            "remotejdk_25".to_string(),
        );
        java.transition_changes.insert(
            "//command_line_option:java_runtime_version".to_string(),
            "remotejdk_25".to_string(),
        );
        vec![untrimmed, java]
    }

    pub fn to_core_only(&self) -> Self {
        let mut out = Self::target(build_options::auto_host_cpu(), "fastbuild");
        out.core_only = true;
        for &(name, _) in STARLARK_SEMANTICS_CONFIG_OPTIONS {
            if let Some(val) = self.options.get(name) {
                out.options.insert(name.to_string(), val.clone());
            }
        }
        // Keep transitive visibility enforcement for noconfig targets (platforms, constraints).
        if let Some(val) = self
            .options
            .get("experimental_enforce_transitive_visibility")
        {
            out.options.insert(
                "experimental_enforce_transitive_visibility".to_string(),
                val.clone(),
            );
        }
        out
    }

    /// `ExecutionTransitionFactory`: the target configuration with `--platforms` set to the
    /// execution platform, `--compilation_mode` to `--host_compilation_mode` (`opt`) and the
    /// platform suffix `exec`. The baseline for the `ST-<hash>` diff stays the original
    /// top-level configuration.
    /// `--host_compilation_mode` (default `opt`): the `--compilation_mode` every exec transition
    /// sets, also on a configuration that is already an exec one but whose Starlark transitions
    /// changed the compilation mode (the `fastbuild-exec` family).
    fn host_compilation_mode(&self) -> String {
        self.native
            .get("host_compilation_mode")
            .map(|s| s.value.display())
            .or_else(|| self.options.get("host_compilation_mode").cloned())
            .unwrap_or_else(|| "opt".to_string())
    }

    pub fn to_exec_for(&self, exec_platform: &str) -> Self {
        self.try_to_exec_for(exec_platform)
            .unwrap_or_else(|_| self.to_exec_for_builtin(exec_platform).finish_exec(self))
    }

    /// Like [`to_exec_for`](Self::to_exec_for) but reports a custom
    /// `--experimental_exec_config` transition that fails to load or run.
    pub fn try_to_exec_for(&self, exec_platform: &str) -> Result<Self, String> {
        if self.is_exec
            && self.platforms.len() == 1
            && self.platforms[0] == exec_platform
            && self.post_exec.is_empty()
            && self.compilation_mode == self.host_compilation_mode()
        {
            // Already an exec configuration for this platform (the custom transition, if any,
            // has been applied).
            return Ok(self.clone());
        }
        let exec = self.to_exec_for_builtin(exec_platform);
        self.apply_custom_exec_config(exec)
            .map(|e| e.finish_exec(self))
    }

    /// `--experimental_exec_configuration_distinguisher=diff_to_affected` (legacy naming only):
    /// the exec transition adds every option that differs from the source configuration to
    /// `affected by Starlark transition` (`FunctionTransitionUtil.getAffectedByStarlarkTransitionViaDiff`).
    fn record_affected_via_diff(&mut self, source: &Self) {
        let is = |k: &BuildConfigurationKey, name: &str, want: &str| {
            k.option_str(name)
                .is_some_and(|v| v.eq_ignore_ascii_case(want))
        };
        if !is(
            self,
            "experimental_exec_configuration_distinguisher",
            "diff_to_affected",
        ) {
            return;
        }
        let to = self.untrimmed_build_options();
        let mut base = source.untrimmed_build_options();
        if !to.fragments.contains_key(build_options::TEST_OPTIONS) {
            base = base.trim_test_configuration();
        }
        let (native, starlark) = to.diff_against(&base);
        for name in native {
            self.affected_by_starlark_transition
                .insert(format!("//command_line_option:{name}"));
        }
        self.affected_by_starlark_transition.extend(starlark);
    }

    /// Fixes `platform_suffix` for `--experimental_exec_configuration_distinguisher=full_hash`
    /// once the whole exec transition (built-in rewrite plus any custom transition) has run.
    fn finish_exec(mut self, source: &Self) -> Self {
        self.record_affected_via_diff(source);
        self.refreeze_exec_suffix(source.trims_tests());
        self
    }

    /// Whether this configuration's options are test-trimmed (`TestTrimmingTransition`), as
    /// [`build_options`](Self::build_options) decides.
    fn trims_tests(&self) -> bool {
        if self.core_only {
            return false;
        }
        let trim = self
            .untrimmed_build_options()
            .get("trim_test_configuration")
            .map(build_options::ConfigValue::display)
            != Some("false".to_string());
        trim && !((self.keep_test && !self.is_exec) || self.keep_test_exec)
    }

    /// Recomputes the frozen `full_hash` suffix for a source configuration that was (not)
    /// test-trimmed.
    fn refreeze_exec_suffix(&mut self, source_trimmed: bool) {
        self.exec_platform_suffix = None;
        if self
            .option_str("experimental_exec_configuration_distinguisher")
            .is_some_and(|d| d.eq_ignore_ascii_case("full_hash"))
        {
            self.exec_platform_suffix = self
                .untrimmed_options_for(SourceTrimming::from(source_trimmed))
                .get("platform_suffix")
                .map(build_options::ConfigValue::display);
        }
    }

    fn to_exec_for_builtin(&self, exec_platform: &str) -> Self {
        // The exec transition is idempotent once in a plain exec configuration for the same
        // execution platform (`post_exec` is empty); if a post-exec transition mutated options
        // (such as `coverage_tool_configs` setting `java_runtime_version`), re-running the exec
        // transition resets non-propagated / host-overwritten options just like
        // `ExecutionTransitionFactory` + `FunctionTransitionUtil.maybeGetExecDefaults`.
        if self.is_exec
            && self.platforms.len() == 1
            && self.platforms[0] == exec_platform
            && self.post_exec.is_empty()
            && self.compilation_mode == self.host_compilation_mode()
        {
            return self.clone();
        }
        let mut out = self.clone();
        let exclude_defines =
            self.bool_option("experimental_exclude_defines_from_exec_config", false);
        let exclude_starlark_flags = self.bool_option(
            "incompatible_exclude_starlark_flags_from_exec_config",
            false,
        );
        let keep_test_opts = !self.bool_option("trim_test_configuration", true);
        // `--experimental_propagate_custom_flag`: custom flags kept even when defines / Starlark
        // flags are otherwise excluded from the exec configuration.
        let (propagated_defines, propagated_labels, propagated_prefixes) =
            propagated_custom_flags(&match self
                .native
                .get("experimental_propagate_custom_flag")
                .map(|n| &n.value)
            {
                Some(build_options::ConfigValue::List(l)) => l.clone(),
                _ => Vec::new(),
            });
        let is_preserved_native = |name: &str| -> bool {
            // `builtin_exec_platforms.bzl` `_java_options` overwrites both from `tool_java_*`
            // even though `JavaOptions` lists them in `propagate`.
            if matches!(name, "java_language_version" | "java_runtime_version") {
                return false;
            }
            if name == "define" {
                return !exclude_defines || !propagated_defines.is_empty();
            }
            if matches!(
                name,
                "flag_alias"
                    | "modify_execution_info"
                    | "experimental_override_platform_cpu_name"
                    | "incompatible_disable_select_on"
                    | "incompatible_target_cpu_from_platform"
            ) || STARLARK_SEMANTICS_CONFIG_OPTIONS
                .iter()
                .any(|(k, _)| *k == name)
            {
                return true;
            }
            if keep_test_opts
                && build_options::find_option(name)
                    .is_some_and(|(cls, _)| cls == build_options::TEST_OPTIONS)
            {
                return true;
            }
            build_options::EXEC_PROPAGATED.contains(&name)
        };
        out.post_exec.clear();
        if exclude_defines {
            out.user_defines
                .retain(|k, _| propagated_defines.contains(k));
            let keeps = |entry: &str| {
                let key = entry.split_once('=').map_or(entry, |(k, _)| k);
                propagated_defines.iter().any(|d| d == key)
            };
            let sep = build_options::MULTI_OPT_SEP.to_string();
            if let Some(raw) = out.options.get("define").cloned() {
                let kept: Vec<&str> = raw
                    .split(build_options::MULTI_OPT_SEP)
                    .filter(|e| keeps(e))
                    .collect();
                if kept.is_empty() {
                    out.options.remove("define");
                } else {
                    out.options.insert("define".into(), kept.join(&sep));
                }
            }
            if let Some(n) = out.native.get_mut("define") {
                if let build_options::ConfigValue::List(l) = &mut n.value {
                    l.retain(|e| keeps(e));
                    n.raw = l.join(&sep);
                }
            }
            if out.native.get("define").is_some_and(|n| n.raw.is_empty()) {
                out.native.remove("define");
            }
        }
        let norm = |n: &str| n.trim_start_matches('@').to_string();
        let keep_starlark = |name: &str| match self.flag_scopes.get(name).map(String::as_str) {
            Some("PROJECT" | "UNIVERSAL") => true,
            Some("TARGET") => false,
            _ => {
                !exclude_starlark_flags || {
                    let n = norm(name);
                    propagated_labels.contains(&n)
                        || propagated_prefixes
                            .iter()
                            .any(|p| n.starts_with(p.as_str()))
                }
            }
        };
        out.flag_values.retain(|name, _| keep_starlark(name));
        out.flag_list_values.retain(|name, _| keep_starlark(name));
        out.flag_types.retain(|name, _| keep_starlark(name));
        out.flag_scopes.retain(|name, _| keep_starlark(name));
        out.flag_transition_baseline
            .retain(|name, _| keep_starlark(name));
        let overridden_non_preserved: Vec<String> = out
            .options
            .keys()
            .filter(|name| self.has_options_override(name) && !is_preserved_native(name))
            .cloned()
            .collect();
        for name in overridden_non_preserved {
            if let Some(nat) = self.native.get(&name) {
                out.options.insert(name, nat.raw.clone());
            } else {
                out.options.remove(&name);
            }
        }
        if exclude_defines {
            // Defines dropped from the exec configuration must not keep influencing its
            // `ST-<hash>` through their recorded transition change.
            let key = "//command_line_option:define";
            // The recorded value is Java list rendering (`[k=v, k2=v2]`).
            let filter = |v: &str| -> String {
                let v = v.trim();
                let inner = v.strip_prefix('[').unwrap_or(v);
                let inner = inner.strip_suffix(']').unwrap_or(inner);
                let kept: Vec<String> = inner
                    .split(", ")
                    .filter(|e| {
                        let key = e.split('=').next().unwrap_or(e);
                        propagated_defines.iter().any(|d| d == key)
                    })
                    .map(str::to_string)
                    .collect();
                if kept.is_empty() {
                    String::new()
                } else {
                    render_list(&kept)
                }
            };
            if let Some(v) = out.transition_changes.get(key).cloned() {
                let kept = filter(&v);
                if kept.is_empty() {
                    out.transition_changes.remove(key);
                } else {
                    out.transition_changes.insert(key.to_string(), kept);
                }
            }
            if let Some(Some(v)) = out.transition_baseline.get(key).cloned() {
                let kept = filter(&v);
                if kept.is_empty() {
                    out.transition_baseline.remove(key);
                } else {
                    out.transition_baseline.insert(key.to_string(), Some(kept));
                }
            }
        }
        if exclude_defines {
            let key = "//command_line_option:define";
            if out.transition_changes.get(key).map(String::as_str)
                == out.transition_baseline.get(key).and_then(|b| b.as_deref())
            {
                out.transition_changes.remove(key);
            }
        }
        let keep_change = |k: &str| match k.strip_prefix("//command_line_option:") {
            Some("platforms") => true,
            // Options explicit in the directory name stay recorded for the legacy naming scheme
            // (`affected by Starlark transition` is copied to the exec configuration).
            Some("cpu" | "compilation_mode" | "platform_suffix") => true,
            Some(name) => is_preserved_native(name),
            None => keep_starlark(k),
        };
        out.transition_changes.retain(|k, _| keep_change(k));
        out.transition_baseline.retain(|k, _| keep_change(k));
        // The exec transition derives `conlyopt`, `cxxopt`, `copt` and `linkopt` from their
        // `host_*` counterparts (`-g0` is appended to the two compiler lists). Bazel hashes the
        // difference of those derived options against the baseline exec configuration, so a
        // transition that changed `host_cxxopt` before the exec transition also changes `cxxopt`.
        let g0 = !cfg!(windows);
        for (derived, host, adds_g0) in [
            ("conlyopt", "host_conlyopt", false),
            ("cxxopt", "host_cxxopt", g0),
            ("copt", "host_copt", g0),
            ("linkopt", "host_linkopt", false),
        ] {
            let host_key = format!("//command_line_option:{host}");
            let derived_key = format!("//command_line_option:{derived}");
            let Some(host_change) = out.transition_changes.get(&host_key).cloned() else {
                continue;
            };
            if host_change == NULL_VALUE {
                continue;
            }
            let derive = |rendered: &str| -> String {
                let inner = rendered
                    .strip_prefix('[')
                    .and_then(|r| r.strip_suffix(']'))
                    .unwrap_or("");
                let mut items: Vec<String> = if inner.is_empty() {
                    vec![]
                } else {
                    inner.split(", ").map(str::to_string).collect()
                };
                if adds_g0 {
                    items.push("-g0".to_string());
                }
                render_list(&items)
            };
            let new = derive(&host_change);
            let base = match out.transition_baseline.get(&host_key) {
                Some(Some(b)) => derive(b),
                _ => derive("[]"),
            };
            out.transition_baseline
                .insert(derived_key.clone(), Some(base.clone()));
            if new == base {
                out.transition_changes.remove(&derived_key);
            } else {
                out.transition_changes.insert(derived_key, new);
            }
        }
        let native = |n: &str| self.native.get(n).map(|s| s.value.display());
        out.compilation_mode = self.host_compilation_mode();
        out.is_exec = true;
        out.platform_mapping_applied = false;
        out.keep_test = false;
        out.keep_test_exec = false;
        out.env.action_env = out.env.host_action_env.clone();
        // `_core_options`: `cpu` becomes `--host_cpu` in the exec configuration.
        out.cpu = native("host_cpu")
            .or_else(|| self.options.get("host_cpu").cloned())
            .unwrap_or_else(|| build_options::auto_host_cpu().to_string());
        // JavaOptions.getExec: --plugin is not propagated to the exec configuration (avoids cycles),
        // `java_launcher` comes from `host_java_launcher`, and
        // `--tool_java_{language,runtime}_version` become `--java_{language,runtime}_version`.
        out.options.remove("plugin");
        out.native.remove("plugin");
        out.options.remove("per_file_ltobackendopt");
        out.native.remove("per_file_ltobackendopt");
        if self.has_options_override("host_per_file_copt") {
            if let Some(hpfc) = self.options.get("host_per_file_copt").cloned() {
                out.options.insert("per_file_copt".to_string(), hpfc);
            }
            if let Some(hpfc_nat) = self.native.get("host_per_file_copt").cloned() {
                out.native.insert("per_file_copt".to_string(), hpfc_nat);
            } else {
                out.native.remove("per_file_copt");
            }
        } else {
            out.options.remove("per_file_copt");
            out.native.remove("per_file_copt");
        }
        let host_launcher = self
            .options
            .get("host_java_launcher")
            .cloned()
            .or_else(|| native("host_java_launcher"))
            .filter(|s| !s.is_empty() && s != "null" && s != NULL_VALUE);
        if let Some(hl) = host_launcher {
            out.options.insert("java_launcher".to_string(), hl.clone());
            out.native.insert(
                "java_launcher".to_string(),
                NativeSetting {
                    raw: hl.clone(),
                    value: build_options::ConfigValue::Scalar(hl),
                },
            );
        } else {
            out.options.remove("java_launcher");
            out.native.remove("java_launcher");
        }
        for (tool_k, target_k) in [
            ("tool_java_language_version", "java_language_version"),
            ("tool_java_runtime_version", "java_runtime_version"),
        ] {
            let v = self
                .options
                .get(tool_k)
                .cloned()
                .or_else(|| native(tool_k))
                .filter(|s| !s.is_empty());
            if let Some(val) = v {
                out.options.insert(target_k.to_string(), val.clone());
                out.native.insert(
                    target_k.to_string(),
                    NativeSetting {
                        raw: val.clone(),
                        value: build_options::ConfigValue::Scalar(val),
                    },
                );
            } else {
                out.options.remove(target_k);
                out.native.remove(target_k);
            }
        }
        const KEY: &str = "//command_line_option:platforms";
        // `SkyframeExecutor.setBaselineConfiguration`: BASELINE_EXEC_CONFIGURATION is the exec
        // transition applied to the top-level options with the *host platform* as exec platform,
        // so only a different exec platform (or later transitions) contributes an `ST-<hash>`.
        let host_platform = native("host_platform")
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "@@platforms//host:host".to_string());
        out.transition_baseline.insert(
            KEY.to_string(),
            Some(render_list(std::slice::from_ref(&host_platform))),
        );
        out.platforms = vec![exec_platform.to_string()].into();
        let new = render_list(&out.platforms);
        if out.transition_baseline[KEY].as_deref() == Some(new.as_str()) {
            out.transition_changes.remove(KEY);
        } else {
            out.transition_changes.insert(KEY.to_string(), new);
        }
        out.exec_baseline =
            if self.naming_scheme() == OutputDirectoryNamingScheme::DiffAgainstBaseline {
                match &self.exec_baseline {
                    Some(b) if self.is_exec => Some(b.clone()),
                    _ => Some(Box::new(self.top_level_baseline())),
                }
            } else {
                None
            };
        out
    }

    /// Applies a custom `--experimental_exec_config=<//pkg:file.bzl%symbol>` Starlark transition on
    /// top of the exec configuration. The default (`@_builtins//...%bazel_exec_transition`) is the
    /// built-in rewrite. The transition's outputs are part of the exec transition itself, so they
    /// are not recorded as post-exec changes.
    fn apply_custom_exec_config(&self, exec: Self) -> Result<Self, String> {
        let Some(spec) = self
            .option_str("experimental_exec_config")
            .filter(|s| !s.is_empty() && !s.starts_with("@_builtins"))
        else {
            return Ok(exec);
        };
        let Some(hook) = EXEC_CONFIG_HOOK.read().unwrap().clone() else {
            return Ok(exec);
        };
        let mut custom = hook.apply(&spec, &exec)?;
        custom.is_exec = true;
        custom.post_exec = exec.post_exec;
        Ok(custom)
    }

    fn with_st_hash(base: String, entries: &[String]) -> String {
        if entries.is_empty() {
            base
        } else {
            format!(
                "{base}-{}",
                transition_directory_name_fragment(entries.iter().map(String::as_str))
            )
        }
    }

    /// `--experimental_output_directory_naming_scheme`.
    fn naming_scheme(&self) -> OutputDirectoryNamingScheme {
        match self
            .option_str("experimental_output_directory_naming_scheme")
            .map(|v| v.to_ascii_lowercase())
            .as_deref()
        {
            Some("legacy") => OutputDirectoryNamingScheme::Legacy,
            Some("diff_against_baseline") => OutputDirectoryNamingScheme::DiffAgainstBaseline,
            _ => OutputDirectoryNamingScheme::DiffAgainstDynamicBaseline,
        }
    }

    /// The configuration the command line alone describes (`BaselineOptionsValue` without the
    /// exec transition): this configuration with every transition effect reverted.
    fn top_level_baseline(&self) -> BuildConfigurationKey {
        let mut b = self.clone();
        b.is_exec = false;
        b.exec_baseline = None;
        b.affected_by_starlark_transition.clear();
        b.transition_changes.clear();
        b.transition_baseline.clear();
        b.post_exec.clear();
        b.keep_test_exec = false;
        b.core_only = false;
        b.test_options_trimmed = false;
        b.platform_mapping_applied = false;
        b.flag_scopes.retain(|k, _| b.flag_values.contains_key(k));
        let overridden: Vec<String> = self
            .options
            .keys()
            .filter(|n| self.has_options_override(n))
            .cloned()
            .collect();
        for n in overridden {
            b.options.remove(&n);
        }
        for (label, base) in &self.flag_transition_baseline {
            match base {
                None => {
                    b.flag_values.remove(label);
                    b.flag_list_values.remove(label);
                    b.flag_types.remove(label);
                    b.flag_scopes.remove(label);
                }
                Some((value, ty, items)) => {
                    b.flag_values.insert(label.clone(), value.clone());
                    b.flag_types.insert(label.clone(), *ty);
                    match items {
                        Some(i) => b.flag_list_values.insert(label.clone(), i.clone()),
                        None => b.flag_list_values.remove(label),
                    };
                }
            }
        }
        b.flag_transition_baseline.clear();
        b.platforms = match self.native.get("platforms").map(|n| &n.value) {
            Some(build_options::ConfigValue::List(l)) => l.clone().into(),
            _ => Default::default(),
        };
        if let Some(n) = self.native.get("compilation_mode") {
            b.compilation_mode = n.value.display();
        }
        if let Some(n) = self.native.get("cpu") {
            b.cpu = n.value.display();
        }
        b
    }

    /// The `ST-<hash>` entries (`OutputPathMnemonicComputer.hashChosenOptions`) under the
    /// non-default `--experimental_output_directory_naming_scheme` values. `None` keeps the
    /// default (`diff_against_dynamic_baseline`) behavior driven by `transition_changes`.
    fn scheme_st_entries(&self) -> Option<Vec<String>> {
        let scheme = self.naming_scheme();
        if scheme == OutputDirectoryNamingScheme::DiffAgainstDynamicBaseline
            || (scheme == OutputDirectoryNamingScheme::DiffAgainstBaseline && !self.is_exec)
        {
            return None;
        }
        let to = self.build_options_uncached();
        let mut chosen_native: Vec<String> = Vec::new();
        let mut chosen_starlark: Vec<String> = Vec::new();
        if scheme == OutputDirectoryNamingScheme::Legacy {
            // `affected by Starlark transition`: every option a Starlark transition ever touched,
            // hashed with its current value (no explicit-in-output-path exclusions).
            for k in self.affected_by_starlark_transition.iter() {
                match k.strip_prefix("//command_line_option:") {
                    Some(name) => chosen_native.push(name.to_string()),
                    None => chosen_starlark.push(k.clone()),
                }
            }
        } else {
            // `diff_against_baseline` in an exec configuration: diff against the top-level
            // configuration (a test-trimmed one when this configuration is trimmed).
            let baseline_key = match &self.exec_baseline {
                Some(b) => (**b).clone(),
                None => self.top_level_baseline(),
            };
            let mut base = baseline_key.untrimmed_build_options();
            if !to.fragments.contains_key(build_options::TEST_OPTIONS) {
                base = base.trim_test_configuration();
            }
            let (native, starlark) = to.diff_against(&base);
            let mut explicit: Vec<&str> = vec!["compilation_mode", "platform_suffix"];
            // `handlePlatformCpuDescriptor` / `Fragment.processForOutputPathMnemonic`.
            if self.platforms.len() > 1 {
                // multi-platform: nothing explicit, so the platforms feed the hash.
            } else if self.platform_in_output_dir() {
                explicit.push("platforms");
            } else {
                explicit.push("cpu");
            }
            explicit.extend([
                "cc_output_directory_tag",
                "Android configuration distinguisher",
            ]);
            chosen_native = native
                .into_iter()
                .filter(|n| !explicit.contains(&n.as_str()))
                .collect();
            chosen_starlark = starlark;
        }
        let mut to_hash: BTreeMap<String, Option<String>> = BTreeMap::new();
        for name in chosen_native {
            // Options absent from a trimmed configuration are skipped.
            let Some((cls, _)) = build_options::find_option(&name) else {
                continue;
            };
            if !to.fragments.contains_key(cls) {
                continue;
            }
            let value = match to.get(&name) {
                None | Some(build_options::ConfigValue::Null) => None,
                Some(v) => Some(v.display()),
            };
            to_hash.insert(format!("//command_line_option:{name}"), value);
        }
        for label in chosen_starlark {
            let value = to.starlark.get(&label).cloned();
            to_hash.insert(label, value);
        }
        Some(
            to_hash
                .into_iter()
                .map(|(k, v)| match v {
                    Some(v) => format!("{k}={v}"),
                    None => format!("{k}@null"),
                })
                .collect(),
        )
    }

    /// Output directory name: `<cpu>-<compilation_mode>[-<platform_suffix>][-ST-<hash>]`, e.g.
    /// `darwin_arm64-fastbuild`, `darwin_arm64-opt-exec`.
    pub fn mnemonic(&self) -> String {
        if self.core_only {
            return "fastbuild-noconfig".to_string();
        }
        let base = self.base_mnemonic();
        if let Some(entries) = self.scheme_st_entries() {
            return Self::with_st_hash(base, &entries);
        }
        if self.transition_changes.is_empty() {
            return base;
        }
        let entries: Vec<String> = self
            .transition_changes
            .iter()
            .map(|(k, v)| {
                if v == NULL_VALUE {
                    format!("{k}@null")
                } else {
                    format!("{k}={v}")
                }
            })
            .collect();
        format!(
            "{base}-{}",
            transition_directory_name_fragment(entries.iter().map(String::as_str))
        )
    }

    /// The mnemonic `bazel config` lists: the base mnemonic plus `ST-<hash>` of the transition changes,
    /// except that an exec platform change is already visible in the base mnemonic (`p-opt-exec`) and
    /// so does not contribute to the hash (verified against the 9.3.2 binary).
    pub fn config_display_mnemonic(&self) -> String {
        if self.core_only {
            return "fastbuild-noconfig".to_string();
        }
        if let Some(entries) = self.scheme_st_entries() {
            return Self::with_st_hash(self.base_mnemonic(), &entries);
        }
        let platform_in_output_dir = self.platform_in_output_dir();
        let entries: Vec<String> = self
            .transition_changes
            .iter()
            .filter(|(k, _)| {
                !(platform_in_output_dir
                    && self.is_exec
                    && k.as_str() == "//command_line_option:platforms")
            })
            .map(|(k, v)| {
                if v == NULL_VALUE {
                    format!("{k}@null")
                } else {
                    format!("{k}={v}")
                }
            })
            .collect();
        if entries.is_empty() {
            return self.base_mnemonic();
        }
        format!(
            "{}-{}",
            self.base_mnemonic(),
            transition_directory_name_fragment(entries.iter().map(String::as_str))
        )
    }

    /// `BuildConfigurationValue.getPlatformName` (BEP / proto `platform_name`): the CPU, or with
    /// `--incompatible_bep_cpu_from_platform` the platform's short name (honoring
    /// `--experimental_override_platform_cpu_name`).
    pub fn platform_name(&self) -> String {
        let from_platform = self
            .option_str("incompatible_bep_cpu_from_platform")
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "1"));
        if from_platform && !self.core_only {
            if let Some(p) = self.platforms.first() {
                let label = Label::parse_canonical(p).ok();
                if let Some(o) = label.and_then(|l| self.platform_cpu_name_override(&l)) {
                    return o;
                }
                return p.rsplit([':', '/']).next().unwrap_or(p).to_string();
            }
        }
        self.cpu.clone()
    }

    /// `BuildConfigurationValue.getMnemonic()` without the `ST-<hash>` suffix: what `config`
    /// lists (`<cpu>-<compilation_mode>[-exec|-<platform_suffix>]`).
    pub fn base_mnemonic(&self) -> String {
        if self.core_only {
            return "fastbuild-noconfig".to_string();
        }
        let mode_setting = self
            .option_str("experimental_platform_in_output_dir")
            .map(|value| value.to_ascii_uppercase())
            .unwrap_or_else(|| "AUTO".to_string());
        // The exec configuration of a non-default execution platform is named after that platform
        // when `--experimental_platform_in_output_dir` is `auto` or `yes`.
        // When `yes`, target configurations also use the platform short name when `--platforms` is set.
        let override_name = self
            .platforms
            .first()
            .cloned()
            .or_else(|| self.option_str("host_platform"))
            .and_then(|p| Label::parse_canonical(&p).ok())
            .and_then(|p| self.platform_cpu_name_override(&p));
        let use_platform = if self.is_exec {
            self.platform_in_output_dir()
        } else {
            matches!(mode_setting.as_str(), "YES" | "TRUE" | "1")
                && (self.platforms.len() > 1
                    || self.platform_allowed_in_output_dir(&self.target_platform_label()))
        };
        let cpu_part = if use_platform {
            self.platform_output_dir_segment(override_name)
        } else {
            self.cpu.clone()
        };
        let mut base = format!("{}-{}", cpu_part, self.compilation_mode);
        if self.is_exec {
            base.push_str("-exec");
            let distinguisher = self
                .option_str("experimental_exec_configuration_distinguisher")
                .map(|d| d.to_ascii_uppercase());
            if distinguisher.as_deref() == Some("LEGACY") {
                let plat = self
                    .platforms
                    .first()
                    .map(String::as_str)
                    .unwrap_or("@@platforms//host:host");
                let _ = write!(base, "-{:X}", build_options::java_string_hash(plat) as u32);
            } else if distinguisher.as_deref() == Some("FULL_HASH") {
                // `ExecutionTransitionFactory`: `platform_suffix = exec-<hash of the whole
                // configuration>`; the suffix is already `exec-...` so drop the `-exec` pushed above.
                let suffix = self
                    .exec_platform_suffix
                    .clone()
                    .or_else(|| {
                        self.untrimmed_build_options()
                            .get("platform_suffix")
                            .map(build_options::ConfigValue::display)
                    })
                    .unwrap_or_default();
                if let Some(hash) = suffix.strip_prefix("exec-") {
                    base.push('-');
                    base.push_str(hash);
                }
            } else if !self.platform_in_output_dir() {
                base.push_str("-ST-d57f47055a04");
            }
        } else {
            // Bazel's `OutputPathMnemonicComputer`: `platform_suffix`, then each fragment's
            // `processForOutputPathMnemonic` in fragment-class order (android, apple, cpp).
            if let Some(sfx) = self
                .options
                .get("platform_suffix")
                .filter(|s| !s.is_empty())
            {
                base.push('-');
                base.push_str(sfx);
            }
            let native_str = |k: &str| {
                self.native
                    .get(k)
                    .map(|n| n.value.display())
                    .or_else(|| self.options.get(k).cloned())
                    .filter(|s| !s.is_empty() && s != "null")
            };
            if native_str("Android configuration distinguisher")
                .is_some_and(|d| d.eq_ignore_ascii_case("android"))
                && !native_str("incompatible_remove_ctx_android_fragment")
                    .is_some_and(|d| d.eq_ignore_ascii_case("true"))
            {
                base.push_str("-android");
            }
            // `AppleConfiguration.processForOutputPathMnemonic`.
            let mut apple: Vec<String> = Vec::new();
            if let Some(split) = native_str("apple_split_cpu") {
                let ptype = native_str("apple_platform_type")
                    .map(|p| p.to_ascii_lowercase())
                    .unwrap_or_else(|| {
                        ["ios", "visionos", "watchos", "tvos", "catalyst"]
                            .into_iter()
                            .find(|p| self.cpu.starts_with(&format!("{p}_")))
                            .unwrap_or("macos")
                            .to_string()
                    });
                apple.push(ptype);
                apple.push(split);
                if let Some(min) = native_str("minimum_os_version") {
                    apple.push(format!("min{min}"));
                }
            }
            if let Some(d) = native_str("apple configuration distinguisher")
                .map(|d| d.to_ascii_lowercase())
                .filter(|d| d != "unknown")
            {
                apple.push(d);
            }
            if !apple.is_empty() {
                base.push('-');
                base.push_str(&apple.join("-"));
            }
            if let Some(tag) = native_str("cc_output_directory_tag") {
                base.push('-');
                base.push_str(&tag);
            }
        }
        base
    }

    /// The full typed option state of this configuration as `BuildOptions` would hold it for a
    /// test-capable target configuration (all fragments incl. `TestOptions`); for exec
    /// configurations the result of the exec transition (already test-trimmed).
    pub fn untrimmed_build_options(&self) -> build_options::BuildOptions {
        self.untrimmed_options_for(SourceTrimming::Inferred)
    }

    /// [`untrimmed_build_options`](Self::untrimmed_build_options); `source_trimmed` overrides whether
    /// an exec configuration's source was test-trimmed (default: it was unless `keep_test_exec`).
    fn untrimmed_options_for(&self, source_trimmed: SourceTrimming) -> build_options::BuildOptions {
        use build_options::{find_option, BuildOptions, ConfigValue};
        let host_cpu = build_options::auto_host_cpu();
        let mut o = BuildOptions::defaults(host_cpu);
        for (name, n) in &self.native {
            o.set(name, n.value.clone());
        }
        // `PlatformOptions.platforms` defaults to `--host_platform` when it is not set explicitly.
        if !self.native.contains_key("platforms") {
            if let Some(h) = self
                .native
                .get("host_platform")
                .map(|n| n.value.display())
                .filter(|h| !h.is_empty())
            {
                o.set("platforms", ConfigValue::List(vec![h]));
            }
        }
        o.set("cpu", ConfigValue::Scalar(self.cpu.clone()));
        o.set(
            "compilation_mode",
            ConfigValue::Scalar(self.compilation_mode.clone()),
        );
        // `--define`: command-line order with later values replacing earlier ones in place
        // (`FragmentOptions.normalizeEntries`), or the transition-written map.
        let from_native: Option<Vec<String>> =
            self.native.get("define").and_then(|n| match &n.value {
                ConfigValue::List(l) => Some(l.clone()),
                _ => None,
            });
        let defines: Vec<String> = match from_native {
            Some(l) => {
                let mut m: Vec<(String, String)> = Vec::new();
                for e in &l {
                    let (k, v) = e.split_once('=').unwrap_or((e, ""));
                    match m.iter_mut().find(|(mk, _)| mk == k) {
                        Some(slot) => slot.1 = v.to_string(),
                        None => m.push((k.to_string(), v.to_string())),
                    }
                }
                let as_map: BTreeMap<String, String> = m.iter().cloned().collect();
                if as_map == *self.user_defines {
                    m.into_iter().map(|(k, v)| format!("{k}={v}")).collect()
                } else {
                    self.user_defines
                        .iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect()
                }
            }
            None => self
                .user_defines
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect(),
        };
        o.set("define", ConfigValue::List(defines));
        if !self.platforms.is_empty() {
            o.set("platforms", ConfigValue::List((*self.platforms).clone()));
        }
        // Options written by transitions or direct map insertions differ from what the command line set.
        for (name, raw) in &self.options {
            if !self.has_options_override(name) {
                continue;
            }
            if let Some((_, opt)) = find_option(name) {
                let is_list = build_options::is_list_option(opt);
                if opt.default == "null" && (raw == "null" || raw == NULL_VALUE) {
                    o.set(
                        name,
                        if is_list {
                            ConfigValue::List(vec![])
                        } else {
                            ConfigValue::Null
                        },
                    );
                    continue;
                }
                let raws: Vec<String> = if is_list {
                    if build_options::splits_commas_in_options_map(name, opt) {
                        raw.split(',')
                            .filter(|p| !p.is_empty())
                            .map(str::to_string)
                            .collect()
                    } else {
                        build_options::decode_unsplit_list(raw)
                    }
                } else {
                    vec![raw.clone()]
                };
                if let Ok(v) = build_options::convert_raws(
                    opt,
                    &raws,
                    &build_options::canonical_label_default,
                    host_cpu,
                ) {
                    o.set(name, v);
                }
            }
        }
        for (k, v) in &self.transition_changes {
            let Some(name) = k.strip_prefix("//command_line_option:") else {
                continue;
            };
            if v != NULL_VALUE && self.has_options_override(name) {
                continue;
            }
            if let Some((_, opt)) = find_option(name) {
                if v == NULL_VALUE {
                    let is_list = build_options::is_list_option(opt);
                    o.set(
                        name,
                        if is_list {
                            ConfigValue::List(vec![])
                        } else {
                            ConfigValue::Null
                        },
                    );
                } else if let Some(inner) = v.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
                    // Java `List.toString` rendering.
                    let items: Vec<String> = if inner.is_empty() {
                        vec![]
                    } else {
                        inner.split(", ").map(str::to_string).collect()
                    };
                    o.set(name, ConfigValue::List(items));
                } else {
                    o.set(name, ConfigValue::Scalar(v.clone()));
                }
            }
        }
        for (k, v) in &self.flag_values {
            // `Label.toString()`: the main repository prints as `//pkg:name`.
            let label = k
                .strip_prefix("@@")
                .filter(|r| r.starts_with("//"))
                .unwrap_or(k);
            let rendered = if let Some(items) = self.flag_list_values.get(k) {
                o.starlark_lists.insert(label.to_string(), items.clone());
                format!("[{}]", items.join(", "))
            } else {
                match self.flag_types.get(k) {
                    Some(ty) => starlark_rule::render_flag_value(*ty, v),
                    None => v.clone(),
                }
            };
            o.starlark.insert(label.to_string(), rendered);
            if let Some(scope) = self.flag_scopes.get(k) {
                o.scopes.insert(label.to_string(), scope.clone());
            }
        }
        if !self.is_exec && !self.affected_by_starlark_transition.is_empty() {
            o.set(
                "affected by starlark transition",
                ConfigValue::List(
                    self.affected_by_starlark_transition
                        .iter()
                        .cloned()
                        .collect(),
                ),
            );
        }
        o.normalize();
        if self.is_exec {
            let platform = self
                .platforms
                .first()
                .cloned()
                .unwrap_or_else(|| "@@platforms//host:host".to_string());
            // The source configuration is test-trimmed unless the exec transition applies directly
            // to a test target's attribute (`TestTrimmingTransition` runs after the exec transition
            // on the exec result, so `full_hash` covers the source's trimming state).
            let source_trimmed = match source_trimmed {
                SourceTrimming::Trimmed => true,
                SourceTrimming::Untrimmed => false,
                SourceTrimming::Inferred => {
                    !self.keep_test_exec
                        && o.get("trim_test_configuration")
                            .map(build_options::ConfigValue::display)
                            != Some("false".into())
                }
            };
            let mut e = o.exec_trimmed(&platform, source_trimmed);
            for (name, raw) in &self.post_exec {
                if let Some((_, opt)) = find_option(name) {
                    let is_list = build_options::is_list_option(opt);
                    if opt.default == "null" && (raw == "null" || raw == NULL_VALUE) {
                        e.set(
                            name,
                            if is_list {
                                ConfigValue::List(vec![])
                            } else {
                                ConfigValue::Null
                            },
                        );
                        continue;
                    }
                    let raws: Vec<String> = if is_list {
                        if build_options::splits_commas_in_options_map(name, opt) {
                            raw.split(',')
                                .filter(|p| !p.is_empty())
                                .map(str::to_string)
                                .collect()
                        } else {
                            build_options::decode_unsplit_list(raw)
                        }
                    } else {
                        vec![raw.clone()]
                    };
                    if let Ok(v) = build_options::convert_raws(
                        opt,
                        &raws,
                        &build_options::canonical_label_default,
                        host_cpu,
                    ) {
                        e.set(name, v);
                    } else {
                        e.set(name, ConfigValue::Scalar(raw.clone()));
                    }
                } else {
                    e.set(name, ConfigValue::Scalar(raw.clone()));
                }
            }
            if let Some(sfx) = &self.exec_platform_suffix {
                e.set("platform_suffix", ConfigValue::Scalar(sfx.clone()));
            }
            if !self.affected_by_starlark_transition.is_empty() {
                e.set(
                    "affected by starlark transition",
                    ConfigValue::List(
                        self.affected_by_starlark_transition
                            .iter()
                            .cloned()
                            .collect(),
                    ),
                );
            }
            e.normalize();
            return e;
        }
        o
    }

    /// The options of the configuration non-test targets are analysed in (`TestTrimmingLogic.trim`).
    /// An owned copy; prefer [`build_options_arc`](Self::build_options_arc) to only read them.
    pub fn build_options(&self) -> build_options::BuildOptions {
        (*self.build_options_arc()).clone()
    }

    /// [`build_options`](Self::build_options), built once per distinct configuration and shared.
    pub fn build_options_arc(&self) -> Arc<build_options::BuildOptions> {
        self.derived()
            .options
            .get_or_init(|| Arc::new(self.build_options_uncached()))
            .clone()
    }

    fn build_options_uncached(&self) -> build_options::BuildOptions {
        if self.core_only {
            return self.untrimmed_build_options().core_only();
        }
        let o = self.untrimmed_build_options();
        // `TestTrimmingTransition` is a no-op with `--notrim_test_configuration`.
        let trim = o
            .get("trim_test_configuration")
            .map(build_options::ConfigValue::display)
            != Some("false".to_string());
        if !trim || (self.keep_test && !self.is_exec) || self.keep_test_exec {
            o
        } else {
            o.trim_test_configuration()
        }
    }

    /// `BuildOptions.checksum()` of the (test-trimmed) configuration non-test targets use.
    pub fn checksum(&self) -> String {
        self.derived().checksum.clone()
    }

    /// The configuration part of [`analysis_node_key`](crate::serialization::analysis_node_key):
    /// mnemonic, checksum, semantics and transition baselines. Memoized with the checksum so a
    /// lookup does not re-render it (cf. Bazel's interned, hash-carrying `BuildConfigurationKey`).
    pub fn node_cache_key(&self) -> Arc<str> {
        self.derived().node_key.clone()
    }

    /// The interned [`node_cache_key`](Self::node_cache_key): a `Copy` id that compares and
    /// hashes as an integer.
    pub fn node_config_id(&self) -> serialization::ConfigId {
        self.derived().node_id
    }

    /// Memoized checksum and node key. The key is hashed once; that hash picks one of
    /// [`DERIVED_SHARDS`] independent locks, so concurrent analysis threads rarely contend, and
    /// nothing is computed while a lock is held.
    fn derived(&self) -> Arc<DerivedConfigData> {
        use std::hash::{Hash, Hasher};
        static SHARDS: std::sync::OnceLock<Vec<DerivedShard>> = std::sync::OnceLock::new();
        let shards =
            SHARDS.get_or_init(|| (0..DERIVED_SHARDS).map(|_| Default::default()).collect());
        let mut hasher = KeyHasher::default();
        self.hash(&mut hasher);
        let h = hasher.finish();
        let shard = &shards[(h as usize) % DERIVED_SHARDS];
        let find = |bucket: Option<&DerivedBucket>| {
            bucket.and_then(|b| b.iter().find(|(k, _)| k == self).map(|(_, d)| d.clone()))
        };
        if let Some(hit) = find(shard.read().unwrap().get(&h)) {
            return hit;
        }
        let options = Arc::new(self.build_options_uncached());
        let checksum = options.checksum();
        // A baseline entry of `None` for a setting that is unset here reverts nothing in
        // `top_level_baseline`, so two configurations that differ only in such entries (a
        // transition that touched a setting without leaving a value behind) are the same node.
        let baseline: std::collections::BTreeMap<_, _> = self
            .flag_transition_baseline
            .iter()
            .filter(|(label, base)| {
                base.is_some()
                    || self.flag_values.contains_key(*label)
                    || self.flag_list_values.contains_key(*label)
                    || self.flag_types.contains_key(*label)
                    || self.flag_scopes.contains_key(*label)
            })
            .collect();
        let node_key: Arc<str> = format!(
            "{}#{}{}#{:?}",
            self.mnemonic(),
            checksum,
            self.semantics_cache_key(),
            baseline
        )
        .into();
        let data = Arc::new(DerivedConfigData {
            checksum,
            node_id: serialization::ConfigId::intern(&node_key),
            node_key,
            registered_epoch: std::sync::atomic::AtomicU64::new(0),
            options: std::sync::OnceLock::from(options),
        });
        let mut guard = shard.write().unwrap();
        if let Some(raced) = find(guard.get(&h)) {
            return raced;
        }
        if guard.values().map(Vec::len).sum::<usize>() >= DERIVED_SHARD_CAPACITY {
            guard.clear();
        }
        guard
            .entry(h)
            .or_default()
            .push((self.clone(), data.clone()));
        data
    }

    pub fn short_hash(&self) -> String {
        let data = self.derived();
        let full = &data.checksum;
        let hash = full[..7].to_string();
        let epoch = REGISTRY_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        if data
            .registered_epoch
            .swap(epoch, std::sync::atomic::Ordering::AcqRel)
            != epoch
        {
            record_configuration(&hash, self);
            record_configuration(full, self);
        }
        hash
    }

    /// Global `--features` (or `--host_features` in an exec configuration).
    pub fn global_features(&self) -> Vec<String> {
        let bo = self.build_options_arc();
        if let Some(build_options::ConfigValue::List(l)) = bo.get("features") {
            if !l.is_empty() {
                return l.clone();
            }
        }
        let key = if self.is_exec {
            "host_features"
        } else {
            "features"
        };
        self.options
            .get(key)
            .or_else(|| self.options.get("features"))
            .map(|s| {
                s.split(',')
                    .filter(|x| !x.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

static CONFIGURATION_REGISTRY: std::sync::Mutex<BTreeMap<String, BuildConfigurationKey>> =
    std::sync::Mutex::new(BTreeMap::new());

fn record_configuration(hash: &str, key: &BuildConfigurationKey) {
    let mut reg = CONFIGURATION_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !reg.contains_key(hash) {
        reg.insert(hash.to_string(), key.clone());
    }
}

/// Every configuration whose hash was computed in this process, by `short_hash()` (what
/// `bazel config` lists, restricted by the caller to those still present in Skyframe).
pub fn registered_configurations() -> BTreeMap<String, BuildConfigurationKey> {
    CONFIGURATION_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Forgets every recorded configuration. Called when the analysis cache is discarded (the options affecting
/// analysis changed between two invocations): Skyframe then drops the `BuildConfigurationValue` nodes that
/// `bazel config` lists, so only the configurations of the most recent analysis remain.
pub fn reset_registered_configurations() {
    CONFIGURATION_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|h, c| (c.is_exec && h == "04bf134") || c.core_only);
    // After the retain, so a configuration recorded concurrently is never marked as registered
    // and then dropped: `short_hash()` records it again under the new epoch.
    REGISTRY_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

pub fn clear_exec_configurations() {
    CONFIGURATION_REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|_, c| c.core_only);
}

/// Marker stored in `transition_changes` for an option a transition reset to "unset".
pub const NULL_VALUE: &str = "\u{0}null";

/// Java `List.toString` rendering: `[a, b]`.
pub fn render_list(items: &[String]) -> String {
    format!("[{}]", items.join(", "))
}

/// Configuration transition kinds (`NoTransition`, `ExecTransition`, `TargetTransition`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigurationTransition {
    None,
    Exec,
    Target,
}

impl ConfigurationTransition {
    pub fn apply(&self, current: &BuildConfigurationKey) -> BuildConfigurationKey {
        match self {
            Self::None | Self::Target => current.clone(),
            Self::Exec => current.to_exec(),
        }
    }
}

/// Represents a source or generated file in the action graph, matching `Artifact.java`.
///
/// Artifacts are cloned constantly (every action carries its full flattened input list, and
/// runfiles and depsets hold more), so the data sits behind an `Arc`: cloning is a refcount bump
/// instead of copying three heap strings per artifact. Reads go through `Deref`; mutation is
/// copy-on-write through `DerefMut`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Artifact(std::sync::Arc<ArtifactData>);

impl std::fmt::Debug for Artifact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&*self.0, f)
    }
}

impl std::ops::Deref for Artifact {
    type Target = ArtifactData;
    fn deref(&self) -> &ArtifactData {
        &self.0
    }
}

impl std::ops::DerefMut for Artifact {
    fn deref_mut(&mut self) -> &mut ArtifactData {
        std::sync::Arc::make_mut(&mut self.0)
    }
}

impl From<ArtifactData> for Artifact {
    fn from(d: ArtifactData) -> Self {
        Self(std::sync::Arc::new(d))
    }
}

/// The fields of an [`Artifact`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtifactData {
    pub is_source: bool,
    pub is_tree_artifact: bool,
    /// Which output root the artifact lives under (`Source` for source files).
    pub root: ArtifactRoot,
    /// `declare_symlink()` artifact: an unresolved (possibly dangling) symlink.
    pub is_unresolved_symlink: bool,
    /// `ConstantMetadataArtifact` (`volatile-status.txt` and outputs of `transform_version_file`):
    /// action cache digesting tracks existence rather than content so volatile updates do not
    /// invalidate downstream actions.
    pub is_constant_metadata: bool,
    /// Path relative to `$EXECROOT/_main` (e.g. `src/main.rs` or `bazel-out/darwin_arm64-fastbuild/bin/src/app`).
    pub exec_path: ExecPath,
    /// Path relative to the owning root (`src/main.rs` or `src/app`).
    pub root_relative_path: RootRelativePath,
    pub owner_label: Label,
}

impl Artifact {
    pub fn source(root_relative_path: PathFragment, owner_label: Label) -> Self {
        Self::source_with_layout(root_relative_path, owner_label, false)
    }

    /// Source artifact respecting `--experimental_sibling_repository_layout`
    /// (`../<repo>/...` when true, `external/<repo>/...` when false).
    pub fn source_with_layout(
        root_relative_path: PathFragment,
        owner_label: Label,
        sibling_repository_layout: bool,
    ) -> Self {
        let (root_relative_path, exec_path) = if owner_label.repository().is_main() {
            (root_relative_path.clone(), root_relative_path)
        } else {
            let repo_name = owner_label.repository().name();
            let raw = root_relative_path.path_string();
            let legacy_exact = format!("external/{repo_name}");
            let legacy_prefix = format!("{legacy_exact}/");
            let sib_exact = format!("../{repo_name}");
            let sib_prefix = format!("{sib_exact}/");
            let repo_rel = if raw == legacy_exact || raw == sib_exact {
                ""
            } else if let Some(s) = raw.strip_prefix(legacy_prefix.as_str()) {
                s
            } else if let Some(s) = raw.strip_prefix(sib_prefix.as_str()) {
                s
            } else {
                raw
            };
            let prefix = if sibling_repository_layout {
                sib_exact
            } else {
                legacy_exact
            };
            let exec = if repo_rel.is_empty() {
                PathFragment::create(&prefix)
            } else {
                PathFragment::create(&format!("{prefix}/{repo_rel}"))
            };
            (PathFragment::create(repo_rel), exec)
        };
        Self::from(ArtifactData {
            is_source: true,
            is_tree_artifact: false,
            root: ArtifactRoot::Source,
            is_unresolved_symlink: false,
            is_constant_metadata: false,
            exec_path: ExecPath::from_fragment(exec_path),
            root_relative_path: RootRelativePath::from_fragment(root_relative_path),
            owner_label,
        })
    }

    /// `OutputDirectories.getBinDirectory(repository)`: `bazel-out/<repo>/<mnemonic>/bin`
    /// for external repositories under `--experimental_sibling_repository_layout`, and
    /// `bazel-out/<mnemonic>/bin` otherwise.
    pub fn bin_dir_for_repo(
        config_mnemonic: &str,
        repo: &zel_cmdline::RepositoryName,
        sibling_repository_layout: bool,
    ) -> String {
        if sibling_repository_layout && !repo.is_main() {
            format!("bazel-out/{}/{config_mnemonic}/bin", repo.name())
        } else {
            format!("bazel-out/{config_mnemonic}/bin")
        }
    }

    pub fn output_dir_for_repo(
        config_mnemonic: &str,
        repo: &zel_cmdline::RepositoryName,
        sibling_repository_layout: bool,
        root: ArtifactRoot,
    ) -> String {
        let mut dir = Self::bin_dir_for_repo(config_mnemonic, repo, sibling_repository_layout);
        if root == ArtifactRoot::SeparateGenfiles {
            dir.truncate(dir.len() - "bin".len());
            dir.push_str("genfiles");
        }
        dir
    }

    /// Derived files of targets in external repositories live below `external/<repo>/` (their
    /// root-relative path carries the prefix; `short_path` strips it again) unless
    /// `--experimental_sibling_repository_layout` is enabled.
    fn external_prefixed(owner: &Label, rel: PathFragment) -> PathFragment {
        let repo = owner.package_identifier().repository();
        if repo.is_main() {
            return rel;
        }
        let prefix = format!("external/{}/", repo.name());
        if rel.path_string().starts_with(prefix.as_str()) {
            rel
        } else {
            PathFragment::create(&format!("{prefix}{}", rel.path_string()))
        }
    }

    /// Like [`Artifact::derived_in_root_with_layout`], but `root_relative_path` is taken as is: no
    /// `external/<repo>/` prefix is added for an external owner. This is
    /// `ActionConstructionContext.getShareableArtifact(rootRelativePath, root)`, whose callers
    /// (virtual includes, solib symlinks, ...) pass a path that is already root-relative.
    pub fn derived_in_root_unprefixed(
        config_mnemonic: &str,
        root: ArtifactRoot,
        root_relative_path: PathFragment,
        owner_label: Label,
        sibling_repository_layout: bool,
    ) -> Self {
        let repo = owner_label.package_identifier().repository();
        let bin_dir =
            Self::output_dir_for_repo(config_mnemonic, repo, sibling_repository_layout, root);
        let exec_path = if root_relative_path.is_empty() {
            PathFragment::create(&bin_dir)
        } else {
            PathFragment::create(&format!("{bin_dir}/{root_relative_path}"))
        };
        Self::from(ArtifactData {
            is_source: false,
            is_tree_artifact: false,
            root,
            is_unresolved_symlink: false,
            is_constant_metadata: false,
            exec_path: ExecPath::from_fragment(exec_path),
            root_relative_path: RootRelativePath::from_fragment(root_relative_path),
            owner_label,
        })
    }

    pub fn derived(
        config_mnemonic: &str,
        root_relative_path: PathFragment,
        owner_label: Label,
    ) -> Self {
        Self::derived_in_root_with_layout(
            config_mnemonic,
            ArtifactRoot::Bin,
            root_relative_path,
            owner_label,
            false,
        )
    }

    pub fn derived_with_layout(
        config_mnemonic: &str,
        root_relative_path: PathFragment,
        owner_label: Label,
        sibling_repository_layout: bool,
    ) -> Self {
        Self::derived_in_root_with_layout(
            config_mnemonic,
            ArtifactRoot::Bin,
            root_relative_path,
            owner_label,
            sibling_repository_layout,
        )
    }
}

impl Artifact {
    /// Derived artifact under an explicit root (`bin` or `genfiles`) for a configuration
    /// output-directory name such as `darwin_arm64-fastbuild`. Artifacts owned by a label in
    /// an external repository live under `external/<repo>/` below the root, like Bazel.
    pub fn derived_in_root(
        config_mnemonic: &str,
        root: ArtifactRoot,
        root_relative_path: PathFragment,
        owner_label: Label,
    ) -> Self {
        Self::derived_in_root_with_layout(
            config_mnemonic,
            root,
            root_relative_path,
            owner_label,
            false,
        )
    }

    /// Like [`Artifact::derived_in_root`], respecting `--experimental_sibling_repository_layout`
    /// (`bazel-out/<repo>/<mnemonic>/bin/<pkg>/...` for external repositories when enabled).
    pub fn derived_in_root_with_layout(
        config_mnemonic: &str,
        root: ArtifactRoot,
        root_relative_path: PathFragment,
        owner_label: Label,
        sibling_repository_layout: bool,
    ) -> Self {
        let repo = owner_label.package_identifier().repository();
        let root_relative_path = if sibling_repository_layout {
            root_relative_path
        } else {
            Self::external_prefixed(&owner_label, root_relative_path)
        };
        let bin_dir =
            Self::output_dir_for_repo(config_mnemonic, repo, sibling_repository_layout, root);
        let exec_path = if root_relative_path.is_empty() {
            PathFragment::create(&bin_dir)
        } else {
            PathFragment::create(&format!("{bin_dir}/{root_relative_path}"))
        };
        Self::from(ArtifactData {
            is_source: false,
            is_tree_artifact: false,
            root,
            is_unresolved_symlink: false,
            is_constant_metadata: false,
            exec_path: ExecPath::from_fragment(exec_path),
            root_relative_path: RootRelativePath::from_fragment(root_relative_path),
            owner_label,
        })
    }

    /// Base name (`foo.txt` of `a/b/foo.txt`).
    pub fn basename(&self) -> &str {
        self.exec_path.base_name()
    }

    /// File extension without the dot, or `""` (`File.extension`).
    pub fn extension(&self) -> &str {
        let path = self.exec_path.path_string();
        match path.rfind('.') {
            Some(i) if i > 0 && !path[i + 1..].contains('/') => &path[i + 1..],
            _ => "",
        }
    }

    /// `File.dirname`: the directory of the exec path (always relative to the execution root).
    pub fn dirname(&self) -> String {
        let sp = self.exec_path.path_string().to_string();
        match sp.rfind('/') {
            Some(0) => "/".to_string(),
            Some(i) => sp[..i].to_string(),
            None => ".".to_string(),
        }
    }

    /// `Artifact.getRepositoryRelativePath`: path relative to the artifact's repository root.
    pub fn repository_relative_path(&self) -> PathFragment {
        let repo = self.owner_label.repository();
        if repo.is_main() {
            return self.root_relative_path.clone().into_fragment();
        }
        let rel = self.root_relative_path.path_string();
        let legacy_exact = format!("external/{}", repo.name());
        let legacy_prefix = format!("{legacy_exact}/");
        let sib_exact = format!("../{}", repo.name());
        let sib_prefix = format!("{sib_exact}/");
        if rel == legacy_exact || rel == sib_exact {
            PathFragment::empty()
        } else if let Some(s) = rel.strip_prefix(legacy_prefix.as_str()) {
            PathFragment::create(s)
        } else if let Some(s) = rel.strip_prefix(sib_prefix.as_str()) {
            PathFragment::create(s)
        } else {
            self.root_relative_path.clone().into_fragment()
        }
    }

    /// `Artifact.getOutputDirRelativePath(siblingRepositoryLayout)`: used by
    /// `ctx.actions.declare_file(..., sibling = ...)` and `declare_directory` / `declare_symlink`.
    pub fn output_dir_relative_path(&self, sibling_repository_layout: bool) -> PathFragment {
        if self.is_source {
            if sibling_repository_layout {
                self.repository_relative_path()
            } else {
                self.exec_path.clone().into_fragment()
            }
        } else {
            self.root_relative_path.clone().into_fragment()
        }
    }

    /// `File.short_path`: path relative to the runfiles root (`../repo/x` for external repos).
    pub fn short_path(&self) -> String {
        let repo = self.owner_label.repository();
        if repo.is_main() {
            self.root_relative_path.path_string().to_string()
        } else {
            let rel_frag = self.repository_relative_path();
            let rel = rel_frag.path_string();
            if rel.is_empty() {
                format!("../{}", repo.name())
            } else {
                format!("../{}/{}", repo.name(), rel)
            }
        }
    }

    /// `File.root.path`: exec path of the root directory (`""` for source files).
    pub fn root_path(&self) -> String {
        let ep = self.exec_path.path_string();
        let rel = self.root_relative_path.path_string();
        if self.is_source {
            String::new()
        } else {
            ep.strip_suffix(rel)
                .unwrap_or(ep)
                .trim_end_matches('/')
                .to_string()
        }
    }

    /// `Artifact.equalsWithoutOwner`: compares exec path, root, and special-artifact flags,
    /// ignoring `owner_label`.
    pub fn equals_without_owner(&self, other: &Self) -> bool {
        self.is_source == other.is_source
            && self.is_tree_artifact == other.is_tree_artifact
            && self.is_unresolved_symlink == other.is_unresolved_symlink
            && self.is_constant_metadata == other.is_constant_metadata
            && self.root == other.root
            && self.exec_path == other.exec_path
    }

    /// `Artifact.isDirectory`: true for tree artifacts.
    pub fn is_directory(&self) -> bool {
        self.is_tree_artifact
    }

    /// `Artifact.isRunfilesTree`: true when this artifact represents a `.runfiles` tree directory.
    pub fn is_runfiles_tree(&self) -> bool {
        self.is_tree_artifact && self.exec_path.base_name().ends_with(".runfiles")
    }

    /// `Artifact.valueIsShareable`: true for standard artifacts.
    pub fn value_is_shareable(&self) -> bool {
        true
    }
}

/// Ownerless wrapper around [`Artifact`] (`Actions.OwnerlessArtifactWrapper` /
/// `MapBasedActionGraph` key): equality and ordering ignore `owner_label`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OwnerlessArtifactWrapper {
    pub is_source: bool,
    pub is_tree_artifact: bool,
    pub is_unresolved_symlink: bool,
    pub root: ArtifactRoot,
    pub exec_path: PathFragment,
}

impl From<&Artifact> for OwnerlessArtifactWrapper {
    fn from(a: &Artifact) -> Self {
        Self {
            is_source: a.is_source,
            is_tree_artifact: a.is_tree_artifact,
            is_unresolved_symlink: a.is_unresolved_symlink,
            root: a.root,
            exec_path: a.exec_path.clone().into_fragment(),
        }
    }
}

/// Output root of an [`Artifact`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArtifactRoot {
    /// Workspace/external-repo source tree.
    Source,
    /// `bazel-out/<cfg>/bin`
    Bin,
    /// Rules with `output_to_genfiles = True` (same directory as `Bin`, genfiles merged).
    Genfiles,
    /// Genfiles root when `--noincompatible_merge_genfiles_directory` is enabled.
    SeparateGenfiles,
}

impl fmt::Display for Artifact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.exec_path)
    }
}

/// What the executor needs to run a `JavaCompileAction` with a reduced classpath
/// (`JavaCompileAction.java`): the first attempt passes only the direct jars plus the jars named in
/// the `.jdeps` of the direct dependencies; if JavaBuilder reports
/// `requires_reduced_classpath_fallback` the action is re-run with the full classpath.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JavaCompileSpec {
    /// `JavaClasspathMode` name: `BAZEL` or `BAZEL_NO_FALLBACK`.
    pub classpath_mode: String,
    /// Index of the classpath command line among the action's arguments (its param file is
    /// written by the executor for every attempt).
    pub classpath_arg_index: usize,
    /// Exec path of that param file (set when the action is lowered).
    pub classpath_params_path: String,
    /// The full classpath (`transitiveInputs`), in order.
    pub transitive_inputs: Vec<String>,
    pub direct_jars: Vec<String>,
    /// `.jdeps` files of the direct dependencies (`dependencyArtifacts`).
    pub dependency_artifacts: Vec<String>,
    /// Inputs that are needed even when the classpath is reduced (`mandatoryInputs`).
    pub mandatory_inputs: Vec<String>,
    /// The action's `.jdeps` output.
    pub deps_proto: String,
}

/// Execution-time Starlark translator callback for `actions.transform_version_file` and
/// `actions.transform_info_file` (`BuildInfoFileWriteAction`).
pub type BuildInfoTranslateFn = std::sync::Arc<
    dyn Fn(&BTreeMap<String, String>) -> Result<Vec<(String, String)>, String> + Send + Sync,
>;

#[derive(Clone)]
pub struct BuildInfoTranslator {
    pub key: String,
    func: BuildInfoTranslateFn,
}

impl BuildInfoTranslator {
    pub fn new(key: impl Into<String>, func: BuildInfoTranslateFn) -> Self {
        Self {
            key: key.into(),
            func,
        }
    }

    pub fn translate(
        &self,
        status_map: &BTreeMap<String, String>,
    ) -> Result<Vec<(String, String)>, String> {
        (self.func)(status_map)
    }
}

impl fmt::Debug for BuildInfoTranslator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuildInfoTranslator")
            .field("key", &self.key)
            .finish()
    }
}

impl PartialEq for BuildInfoTranslator {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for BuildInfoTranslator {}

/// Parses workspace status file bytes (`stable-status.txt` / `volatile-status.txt`) into `out`,
/// matching `BuildInfoTranslationHelper::ParseFile`: splits each `' '`-bearing line on the first
/// `' '` without trimming values and fails with `<key> is duplicated in the file.` if `key` is
/// already present, while lines without `' '` insert `(line, "")` only if absent (ignoring later
/// spaceless repeats without overwriting existing values).
pub fn parse_workspace_status_file(
    bytes: &[u8],
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let text = String::from_utf8_lossy(bytes);
    let body = text.strip_suffix('\n').unwrap_or(&text);
    if body.is_empty() {
        return Ok(());
    }
    for raw_line in body.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        if let Some((key, val)) = line.split_once(' ') {
            if out.contains_key(key) {
                return Err(format!("{key} is duplicated in the file."));
            }
            out.insert(key.to_string(), val.to_string());
        } else {
            out.entry(line.to_string()).or_default();
        }
    }
    Ok(())
}

/// Reads and parses a workspace status file from `fs`, returning `Could not open file: <path>`
/// without modifying `out` when `path` cannot be opened.
pub fn read_workspace_status_file(
    fs: &dyn zel_vfs::FileSystem,
    path: &PathFragment,
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let bytes = fs
        .read_file(path)
        .map_err(|_| format!("Could not open file: {path}"))?;
    parse_workspace_status_file(&bytes, out)
}

/// Formats a UTC Unix epoch timestamp in Bazel's `FORMATTED_DATE` layout (`yyyy MMM dd HH mm ss EEE`,
/// e.g. `1970 Jan 01 00 00 00 Thu`).
pub fn format_utc_build_date(epoch_secs: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let days = epoch_secs.div_euclid(86_400);
    let sod = epoch_secs.rem_euclid(86_400);
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    let second = sod % 60;
    let wday = (days + 4).rem_euclid(7) as usize;
    // Howard Hinnant's civil_from_days (UTC proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!(
        "{y:04} {} {d:02} {hour:02} {minute:02} {second:02} {}",
        MONTHS[(m - 1) as usize],
        WEEKDAYS[wday],
    )
}

/// Deferred parameter-file formatting specification for [`ActionAnalysisMetadata::FileWriteAction`],
/// allowing tree-artifact placeholders (`Args.add_all`) to expand at execution time before
/// parameter-file quoting/escaping (`ParameterFileWriteAction` / `ParameterFile.writeParameterFile`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamFileWriteSpec {
    pub args: Vec<String>,
    pub format: ParamFileFormat,
    pub flag_groups: Vec<(usize, usize)>,
    pub flags_only: bool,
    pub deferred: Option<DeferredArgs>,
}

impl ParamFileWriteSpec {
    /// Returns true if any argument contains a deferred tree-artifact placeholder.
    pub fn has_tree_artifacts(&self) -> bool {
        self.deferred.is_some() || self.args.iter().any(|s| s.contains("\u{1}ZEL_TREE"))
    }

    /// Expands tree-artifact placeholders via `list_dir` and renders the parameter file bytes.
    pub fn render_expanded(
        &self,
        inputs: &[Artifact],
        list_dir: &dyn Fn(&str) -> Result<Vec<String>, String>,
    ) -> Result<Vec<u8>, String> {
        let expanded;
        let (args, groups) = if let Some(deferred) = &self.deferred {
            expanded = deferred.expand(inputs, list_dir)?;
            (&expanded.0, &expanded.1)
        } else {
            (&self.args, &self.flag_groups)
        };
        let mut lines = if self.format == ParamFileFormat::FlagPerLine && !groups.is_empty() {
            let mut collapsed = Vec::with_capacity(groups.len());
            let mut cursor = 0usize;
            for &(start, end) in groups {
                if end == 0 || start >= args.len() || start >= end {
                    continue;
                }
                let s = start;
                let e = end.min(args.len());
                while cursor < s {
                    let expanded =
                        crate::expand_tree_artifact_args(&args[cursor..cursor + 1], list_dir)?;
                    collapsed.extend(expanded);
                    cursor += 1;
                }
                let expanded = crate::expand_tree_artifact_args(&args[s..e], list_dir)?;
                crate::args::collapse_flag_per_line_group(expanded, &mut collapsed);
                cursor = e;
            }
            while cursor < args.len() {
                let expanded =
                    crate::expand_tree_artifact_args(&args[cursor..cursor + 1], list_dir)?;
                collapsed.extend(expanded);
                cursor += 1;
            }
            collapsed
        } else {
            crate::expand_tree_artifact_args(args, list_dir)?
        };
        if self.flags_only {
            lines.retain(|s| s.starts_with("--"));
        }
        Ok(crate::action::render_param_file(&lines, self.format).into_bytes())
    }
}

/// Execution-time callback for `ctx.actions.map_directory()` (`StarlarkMapActionTemplate`).
pub trait MapDirectoryExpander: Send + Sync + std::fmt::Debug {
    /// Expands `discovered_children` (keyed by input directory dict key, each item `(tree_rel_path,
    /// child_artifact)`) into lowered sub-actions producing files under `output_directories`.
    fn expand(
        &self,
        discovered_children: &BTreeMap<String, Vec<(String, Artifact)>>,
    ) -> Result<Vec<ActionAnalysisMetadata>, String>;

    /// Deterministic fingerprint of the Starlark implementation & parameters for action caching.
    fn key_fingerprint(&self) -> String;
}

/// Specification of a `StarlarkMapActionTemplate` action (`ctx.actions.map_directory()`).
#[derive(Debug, Clone)]
pub struct MapDirectorySpec {
    pub owner: Label,
    pub input_directories: Vec<(String, Artifact)>,
    pub output_directories: Vec<(String, Artifact)>,
    pub inputs: Vec<Artifact>,
    pub outputs: Vec<Artifact>,
    pub tools: Vec<Artifact>,
    pub env: BTreeMap<String, String>,
    pub inherited_env: std::collections::BTreeSet<String>,
    pub unset_env: std::collections::BTreeSet<String>,
    pub execution_info: BTreeMap<String, String>,
    pub expanded_mnemonic: String,
    pub expander: std::sync::Arc<dyn MapDirectoryExpander>,
}

impl PartialEq for MapDirectorySpec {
    fn eq(&self, other: &Self) -> bool {
        self.owner == other.owner
            && self.input_directories == other.input_directories
            && self.output_directories == other.output_directories
            && self.inputs == other.inputs
            && self.outputs == other.outputs
            && self.tools == other.tools
            && self.env == other.env
            && self.inherited_env == other.inherited_env
            && self.unset_env == other.unset_env
            && self.execution_info == other.execution_info
            && self.expanded_mnemonic == other.expanded_mnemonic
            && self.expander.key_fingerprint() == other.expander.key_fingerprint()
    }
}

impl Eq for MapDirectorySpec {}

/// `PartialEq`/`Eq`-implementing wrapper around [`MapDirectoryExpander`].
#[derive(Debug, Clone)]
pub struct MapDirectoryExpanderHandle(pub std::sync::Arc<dyn MapDirectoryExpander>);

impl PartialEq for MapDirectoryExpanderHandle {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
            || self.0.key_fingerprint() == other.0.key_fingerprint()
    }
}

impl Eq for MapDirectoryExpanderHandle {}
/// Specification for a `SourceSymlinkManifest` action (`<executable>.runfiles_manifest`),
/// resolved at execution time so unresolved symlink artifacts (`is_unresolved_symlink == true`)
/// record their raw `read_link` targets while regular entries are absolutized against `execroot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSymlinkManifestSpec {
    pub entries: BTreeMap<String, String>,
    pub workspace_name: String,
    pub legacy_external_runfiles: bool,
}

/// Action specification generated during the Analysis phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionAnalysisMetadata {
    SpawnAction {
        owner: Label,
        mnemonic: String,
        progress_message: String,
        argv: Vec<String>,
        /// The fixed part of the action's environment (`ActionEnvironment.getFixedEnv`).
        env: zel_util::shared_map::SharedMap<String, String>,
        /// Variables taken from the client environment when the action executes
        /// (`ActionEnvironment.getInheritedEnv`, `Action.getClientEnvironmentVariables`).
        inherited_env: zel_util::shared_map::Shared<std::collections::BTreeSet<String>>,
        /// Variables removed from the resolved environment (`ActionEnvironment.getUnsetEnv`).
        unset_env: zel_util::shared_map::Shared<std::collections::BTreeSet<String>>,
        inputs: crate::action_inputs::ActionInputs,
        outputs: Vec<Artifact>,
        execution_info: zel_util::shared_map::SharedMap<String, String>,
        /// Tool inputs of the spawn (`Action.getTools` / `Spawn.getToolFiles`).
        tools: Vec<Artifact>,
        /// Optional output file listing unused input exec paths (`StarlarkAction.unusedInputsList`).
        unused_inputs_list: Option<Artifact>,
        /// Reduced-classpath data of a `JavaCompileAction` (`--experimental_java_classpath=bazel`).
        java_compile: Option<Box<JavaCompileSpec>>,
        /// Original spawn when its command line must be evaluated after input discovery.
        deferred_command_line: Option<Box<Action>>,
        /// Resources the spawn asks for (`Spawn.getLocalResources` / `ctx.actions.run(resource_set=)`).
        resource_set: crate::action::ResourceSet,
        /// `Action.executeUnconditionally` (`CopyWithoutCachingAction`): never an action-cache hit.
        execute_unconditionally: bool,
        /// Execution platform label of the action (`ActionOwner.getExecutionPlatform`); `None`
        /// means the host platform.
        execution_platform: Option<String>,
        /// The owner is built in a tool (exec) configuration (`ActionOwner.isBuildConfigurationForTool`).
        owner_is_tool: bool,
    },
    FileWriteAction {
        owner: Label,
        output: Artifact,
        content: Vec<u8>,
        is_executable: bool,
        inputs: Vec<Artifact>,
        param_file_spec: Option<ParamFileWriteSpec>,
    },
    SourceSymlinkManifestAction {
        owner: Label,
        output: Artifact,
        spec: SourceSymlinkManifestSpec,
        inputs: Vec<Artifact>,
    },
    SymlinkAction {
        owner: Label,
        input_path: PathFragment,
        output: Artifact,
        is_executable: bool,
        /// Custom `progress_message` (`SymlinkAction`/`UnresolvedSymlinkAction`), if any.
        progress_message: Option<String>,
        /// `SymlinkAction.TargetType` / `UnresolvedSymlinkAction` target type.
        target_type: SymlinkTargetType,
    },
    TemplateExpansionAction {
        owner: Label,
        template: Artifact,
        output: Artifact,
        substitutions: Vec<(String, String)>,
        is_executable: bool,
    },
    BuildInfoTranslateAction {
        owner: Label,
        template: Artifact,
        status_file: Artifact,
        output: Artifact,
        is_volatile: bool,
        translator: BuildInfoTranslator,
    },
    MapDirectoryAction(Box<MapDirectorySpec>),
}

impl ActionAnalysisMetadata {
    pub fn mnemonic(&self) -> &str {
        match self {
            Self::SpawnAction { mnemonic, .. } => mnemonic.as_str(),
            Self::FileWriteAction { .. } => "FileWrite",
            Self::SourceSymlinkManifestAction { .. } => "SourceSymlinkManifest",
            // `SymlinkAction.getMnemonic`.
            Self::SymlinkAction {
                target_type: SymlinkTargetType::Executable,
                ..
            } => "ExecutableSymlink",
            Self::SymlinkAction { .. } => "Symlink",
            Self::TemplateExpansionAction { .. } => "TemplateExpand",
            Self::BuildInfoTranslateAction { .. } => "TranslateBuildInfo",
            Self::MapDirectoryAction(_) => "StarlarkMapActionTemplate",
        }
    }

    /// `ActionOwner.isBuildConfigurationForTool` (only spawn actions carry it).
    pub fn owner_is_tool(&self) -> bool {
        matches!(
            self,
            Self::SpawnAction {
                owner_is_tool: true,
                ..
            }
        )
    }

    pub fn owner(&self) -> &Label {
        match self {
            Self::SpawnAction { owner, .. }
            | Self::FileWriteAction { owner, .. }
            | Self::SourceSymlinkManifestAction { owner, .. }
            | Self::SymlinkAction { owner, .. }
            | Self::TemplateExpansionAction { owner, .. }
            | Self::BuildInfoTranslateAction { owner, .. } => owner,
            Self::MapDirectoryAction(spec) => &spec.owner,
        }
    }

    /// Like [`Self::inputs`] for consumers that collect a set over many actions: shared input
    /// segments seen before (tracked in `seen`) are not read again, and duplicates are not removed.
    pub fn visit_inputs_shared(
        &self,
        seen: &mut std::collections::HashSet<(usize, u8)>,
        mut f: impl FnMut(Artifact),
    ) {
        match self {
            Self::SpawnAction { inputs, .. } => inputs.visit_shared(seen, f),
            other => other.inputs().into_iter().for_each(&mut f),
        }
    }

    pub fn inputs(&self) -> Vec<Artifact> {
        match self {
            Self::SpawnAction { inputs, .. } => inputs.to_vec(),
            Self::FileWriteAction { inputs, .. }
            | Self::SourceSymlinkManifestAction { inputs, .. } => inputs.clone(),
            Self::TemplateExpansionAction { template, .. } => vec![template.clone()],
            Self::BuildInfoTranslateAction {
                status_file,
                template,
                ..
            } => vec![status_file.clone(), template.clone()],
            Self::MapDirectoryAction(spec) => spec.inputs.clone(),
            Self::SymlinkAction { .. } => Vec::new(),
        }
    }

    pub fn tools(&self) -> &[Artifact] {
        match self {
            Self::SpawnAction { tools, .. } => tools.as_slice(),
            Self::MapDirectoryAction(spec) => spec.tools.as_slice(),
            _ => &[],
        }
    }

    pub fn outputs(&self) -> Vec<Artifact> {
        match self {
            Self::SpawnAction { outputs, .. } => outputs.clone(),
            Self::FileWriteAction { output, .. }
            | Self::SourceSymlinkManifestAction { output, .. }
            | Self::SymlinkAction { output, .. }
            | Self::TemplateExpansionAction { output, .. }
            | Self::BuildInfoTranslateAction { output, .. } => vec![output.clone()],
            Self::MapDirectoryAction(spec) => spec.outputs.clone(),
        }
    }

    /// Computes a deterministic SHA-256 action key over the action's mnemonic, command line,
    /// environment, and output paths.
    pub fn action_key(&self) -> String {
        let mut fp = Fingerprint::new();
        fp.add_str(self.mnemonic());
        match self {
            Self::SpawnAction {
                argv,
                env,
                inherited_env,
                unset_env,
                inputs,
                outputs,
                unused_inputs_list,
                deferred_command_line,
                ..
            } => {
                fp.add_strings(argv);
                if let Some(action) = deferred_command_line {
                    fp.add_str(&action.key());
                }
                for (k, v) in env {
                    fp.add_str(k).add_str(v);
                }
                if !inherited_env.is_empty() || !unset_env.is_empty() {
                    fp.add_str("inherited").add_strings(inherited_env.iter());
                    fp.add_str("unset").add_strings(unset_env.iter());
                }
                for inp in inputs {
                    fp.add_str(inp.exec_path.path_string());
                }
                for out in outputs {
                    fp.add_str(out.exec_path.path_string());
                }
                if let Some(u) = unused_inputs_list {
                    fp.add_str("unused_inputs_list")
                        .add_str(u.exec_path.path_string());
                }
            }
            Self::FileWriteAction {
                output,
                content,
                is_executable,
                inputs,
                param_file_spec,
                ..
            } => {
                fp.add_str(output.exec_path.path_string())
                    .add_bytes(content)
                    .add_bool(*is_executable);
                for inp in inputs {
                    fp.add_str(inp.exec_path.path_string());
                }
                if let Some(spec) = param_file_spec {
                    fp.add_i32(spec.format as i32)
                        .add_bool(spec.flags_only)
                        .add_strings(spec.args.iter())
                        .add_i32(spec.flag_groups.len() as i32);
                    for &(s, e) in &spec.flag_groups {
                        fp.add_i32(s as i32).add_i32(e as i32);
                    }
                    if let Some(deferred) = &spec.deferred {
                        fp.add_str(&deferred.fingerprint());
                    }
                }
            }
            Self::SourceSymlinkManifestAction {
                output,
                spec,
                inputs,
                ..
            } => {
                fp.add_str(output.exec_path.path_string())
                    .add_str(&spec.workspace_name)
                    .add_bool(spec.legacy_external_runfiles);
                for (k, v) in &spec.entries {
                    fp.add_str(k).add_str(v);
                }
                for inp in inputs {
                    fp.add_str(inp.exec_path.path_string())
                        .add_bool(inp.is_unresolved_symlink);
                }
            }
            Self::SymlinkAction {
                input_path,
                output,
                is_executable,
                target_type,
                ..
            } => {
                fp.add_str(input_path.path_string())
                    .add_str(output.exec_path.path_string())
                    .add_bool(*is_executable)
                    .add_i32(*target_type as i32);
            }
            Self::TemplateExpansionAction {
                template,
                output,
                substitutions,
                is_executable,
                ..
            } => {
                fp.add_str(template.exec_path.path_string())
                    .add_str(output.exec_path.path_string())
                    .add_bool(*is_executable);
                for (k, v) in substitutions {
                    fp.add_str(k).add_str(v);
                }
            }
            Self::BuildInfoTranslateAction {
                template,
                status_file,
                output,
                is_volatile,
                translator,
                ..
            } => {
                fp.add_str(template.exec_path.path_string())
                    .add_str(status_file.exec_path.path_string())
                    .add_str(output.exec_path.path_string())
                    .add_bool(*is_volatile)
                    .add_str(&translator.key);
            }
            Self::MapDirectoryAction(spec) => {
                fp.add_str(&spec.expanded_mnemonic)
                    .add_str(&spec.expander.key_fingerprint());
                fp.add_u64(spec.input_directories.len() as u64);
                for (k, dir) in &spec.input_directories {
                    fp.add_str(k).add_str(dir.exec_path.path_string());
                }
                fp.add_u64(spec.output_directories.len() as u64);
                for (k, dir) in &spec.output_directories {
                    fp.add_str(k).add_str(dir.exec_path.path_string());
                }
                fp.add_u64(spec.execution_info.len() as u64);
                for (k, v) in &spec.execution_info {
                    fp.add_str(k).add_str(v);
                }
                for (k, v) in &spec.env {
                    fp.add_str(k).add_str(v);
                }
                if !spec.inherited_env.is_empty() || !spec.unset_env.is_empty() {
                    fp.add_str("inherited")
                        .add_strings(spec.inherited_env.iter());
                    fp.add_str("unset").add_strings(spec.unset_env.iter());
                }
                fp.add_u64(spec.inputs.len() as u64);
                for inp in &spec.inputs {
                    fp.add_str(inp.exec_path.path_string());
                }
                fp.add_u64(spec.tools.len() as u64);
                for tool in &spec.tools {
                    fp.add_str(tool.exec_path.path_string());
                }
                fp.add_u64(spec.outputs.len() as u64);
                for out in &spec.outputs {
                    fp.add_str(out.exec_path.path_string());
                }
            }
        }
        if let Self::SpawnAction {
            java_compile: Some(jc),
            ..
        } = self
        {
            // `JavaCompileAction.computeKey`: the classpath mode and the (ordered) full classpath.
            fp.add_str(&jc.classpath_mode)
                .add_strings(jc.transitive_inputs.iter());
        }
        fp.hex_digest_and_reset()
    }

    pub fn argv(&self) -> Vec<String> {
        match self {
            Self::SpawnAction { argv, .. } => argv.clone(),
            _ => Vec::new(),
        }
    }

    pub fn pretty_print(&self) -> String {
        match self {
            Self::SpawnAction {
                progress_message, ..
            } => progress_message.clone(),
            Self::FileWriteAction {
                output,
                is_executable,
                ..
            } => {
                // `AbstractFileWriteAction.getProgressMessage`
                format!(
                    "{} {}",
                    if *is_executable {
                        "Writing script"
                    } else {
                        "Writing file"
                    },
                    output.exec_path
                )
            }
            Self::SourceSymlinkManifestAction { owner, .. } => {
                format!("Creating source manifest for {}", owner.canonical_form())
            }
            Self::SymlinkAction {
                progress_message: Some(m),
                ..
            } => m.clone(),
            Self::SymlinkAction { output, .. } => {
                format!("Symlinking {}", output.exec_path)
            }
            Self::TemplateExpansionAction { output, .. } => {
                format!("Expanding template {}", output.exec_path)
            }
            Self::BuildInfoTranslateAction { is_volatile, .. } => {
                if *is_volatile {
                    "Translating volatile BuildInfo file".to_string()
                } else {
                    "Translating stable BuildInfo file".to_string()
                }
            }
            Self::MapDirectoryAction(spec) => {
                let dirs: Vec<String> = spec
                    .input_directories
                    .iter()
                    .map(|(_, a)| a.exec_path.path_string().to_string())
                    .collect();
                format!("Expanding [{}] into actions.", dirs.join(", "))
            }
        }
    }

    pub fn format_aquery_text(&self, config: &BuildConfigurationKey) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "action '{}'", self.pretty_print());
        let _ = writeln!(out, "  Mnemonic: {}", self.mnemonic());
        let _ = writeln!(out, "  Target: {}", self.owner().canonical_form());
        let _ = writeln!(
            out,
            "  Configuration: {} ({})",
            config.mnemonic(),
            config.short_hash()
        );
        let _ = writeln!(out, "  ActionKey: {}", self.action_key());
        let inputs = self.inputs();
        if !inputs.is_empty() {
            let list: Vec<String> = inputs.iter().map(|a| a.exec_path.to_string()).collect();
            let _ = writeln!(out, "  Inputs: [{}]", list.join(", "));
        }
        let outputs = self.outputs();
        if !outputs.is_empty() {
            let list: Vec<String> = outputs.iter().map(|a| a.exec_path.to_string()).collect();
            let _ = writeln!(out, "  Outputs: [{}]", list.join(", "));
        }
        let argv = self.argv();
        if !argv.is_empty() {
            let _ = writeln!(out, "  Command Line: ({})", argv.join(" \\\n    "));
        }
        out.push('\n');
        out
    }
}

/// Built-in `DefaultInfo` provider matching `DefaultInfo.java`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultInfo {
    pub files: Vec<Artifact>,
    pub data_runfiles: Vec<Artifact>,
    pub default_runfiles: Vec<Artifact>,
    pub executable: Option<Artifact>,
}

/// Built-in `OutputGroupInfo` provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutputGroupInfo {
    pub groups: BTreeMap<String, Vec<Artifact>>,
    /// The depset a group was declared with, by group name (`NestedSet` identity for the BEP's
    /// `NamedSetOfFiles` graph). Only groups whose files are exactly one depset have an entry;
    /// persisted with the target (ids of restored nodes are structural).
    pub nested: BTreeMap<String, Arc<NestedArtifacts>>,
}

/// One node of a depset of files: its direct files and its non-singleton transitive children.
/// `id` is the depset's identity, shared by every use of the same depset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedArtifacts {
    pub id: u64,
    pub direct: Vec<Artifact>,
    pub transitive: Vec<Arc<NestedArtifacts>>,
}

/// An extra action rule, resolved in the configuration of its listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraActionSpec {
    pub label: Label,
    pub command: String,
    pub output_templates: Vec<String>,
    pub inputs: Vec<Artifact>,
    pub requires_action_output: bool,
    pub execution_requirements: BTreeMap<String, String>,
}

/// Direct and transitive artifacts generated by configured extra actions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExtraActionArtifactsProvider {
    pub direct: Vec<Artifact>,
    pub transitive: Vec<Artifact>,
}

/// A configured target produced by evaluating a `Target` under a `BuildConfigurationKey`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredTarget {
    pub label: Label,
    pub configuration: BuildConfigurationKey,
    pub rule_class: String,
    pub default_info: DefaultInfo,
    pub output_groups: OutputGroupInfo,
    pub extra_action_spec: Option<Box<ExtraActionSpec>>,
    pub extra_action_map: BTreeMap<String, Vec<ExtraActionSpec>>,
    pub extra_action_artifacts: Option<Box<ExtraActionArtifactsProvider>>,
    /// Flat actions for the current executor (see [`Action::lower`]).
    pub actions: zel_util::shared_vec::SharedVec<ActionAnalysisMetadata>,
    pub is_test: bool,
    /// Typed actions (richer than `actions`; lowered into it).
    pub typed_actions: zel_util::shared_vec::SharedVec<Action>,
    /// All providers by key: bare name for built-ins (`DefaultInfo`), `<bzl label>%<Name>`
    /// for Starlark providers. Values are `Value::ProviderInstance`.
    pub providers: BTreeMap<String, zel_starlark::Value>,
    pub runfiles_support: Option<RunfilesSupport>,
    /// `$collect_cc_coverage` (`_collect_cc_coverage`) executable of a test rule: becomes
    /// `CC_CODE_COVERAGE_SCRIPT` and a test input under coverage (`TestActionBuilder`).
    pub collect_cc_coverage: Option<Artifact>,
    /// `RunfilesSupport.getArgs()`: the `args` attribute of an executable or test rule after
    /// `$(location)`/Make-variable expansion and shell tokenization; `None` when the rule has no
    /// `args` attribute (or is not analyzed by the Starlark rule driver).
    pub rule_args: Option<Vec<String>>,
    pub testonly: bool,
    /// Effective visibility labels (package_group / `//pkg:__pkg__` style specs).
    pub visibility: Vec<Label>,
    /// `RunEnvironmentInfo` of an executable/test rule (environment of `bazel run` and of the
    /// test action).
    pub run_environment: Option<RunEnvironment>,
    /// `InstrumentedFilesInfo` (when the rule returned one): files to instrument and coverage
    /// metadata files.
    pub instrumented_files: Option<InstrumentedFiles>,
    /// Name of the aspect that decorated this configured target (e.g. `//pkg:defs.bzl%asp`).
    pub aspect_name: Option<String>,
    /// Ordered aspect descriptors already encountered on this dependency edge.
    pub aspect_path: Vec<(usize, BTreeMap<String, zel_packages::AttrValue>)>,
    /// `AliasProvider`: chain of alias labels from head (outermost alias) to tail (alias
    /// pointing to the real non-alias target). Empty for non-alias targets.
    pub alias_chain: Vec<Label>,
    /// Real target's label at the end of an alias chain (`None` for non-alias targets).
    pub actual_label: Option<Label>,
    /// Real target's rule class at the end of an alias chain (`None` for non-alias targets).
    pub actual_rule_class: Option<String>,
    /// Real target's `testonly` flag when reached through an alias.
    pub actual_testonly: Option<bool>,
    /// `LateBoundAliasProvider`: true for late-bound alias rules (`label_flag`, `label_setting`,
    /// `cc_libc_top_alias`, etc.), even when they resolve to empty.
    pub is_late_bound_alias: bool,
    /// `VisibilityProvider.isCreatedInSymbolicMacro`: whether this target was created inside a
    /// symbolic macro.
    pub created_in_symbolic_macro: bool,
    /// `ConfiguredTargetAndData.isForDependencyResolution`: the target is an instance of a
    /// `rule(dependency_resolution_rule = True)` rule.
    pub for_dependency_resolution: bool,
    /// Analysis-time rule warnings emitted while configuring this target.
    pub warnings: Vec<String>,
    /// `RequiredConfigFragmentsProvider.defines()`: user-defined Make variables (`--define`) this
    /// target's analysis looked up, in lookup order.
    pub required_defines: Vec<String>,
    /// For `alias` targets: the chain of aliased target labels ending at the final non-alias target.
    pub alias_targets: Vec<Label>,
    /// Direct aliased `ConfiguredTarget` (`AliasConfiguredTarget.getActualNoFollow`).
    pub actual: Option<std::sync::Arc<ConfiguredTarget>>,
    /// Non-`None` when this target is incompatible with the target platform (`target_compatible_with`).
    pub incompatible: Option<IncompatiblePlatform>,
    /// Execution group selected for the `TestRunner` action of a test target (`ExecutionInfo.exec_group`).
    pub test_exec_group: Option<String>,
    /// Execution platform resolved for `test_exec_group` on a test target.
    pub test_execution_platform: Option<String>,
    /// The target's and execution platform's `exec_properties` for the test exec group
    /// (`TestTargetProperties.getExecProperties`), applied to the test spawn.
    pub test_exec_properties: BTreeMap<String, String>,
    /// Resolved default execution platform label of this target (`ToolchainContext.executionPlatform`).
    pub exec_platform: Option<String>,
    /// Resolved named `exec_group` execution platform labels of this target.
    pub exec_group_platforms: BTreeMap<String, String>,
    /// Resolved default toolchains of this target (`ToolchainContext`), exposed via `ctx.rule.toolchains`.
    pub toolchains: BTreeMap<String, zel_starlark::Value>,
    /// Resolved implementation targets keyed by toolchain type, for aspect propagation.
    pub toolchain_targets: BTreeMap<String, std::sync::Arc<ConfiguredTarget>>,
    /// Resolved named `exec_group` toolchains of this target, exposed via `ctx.rule.exec_groups`.
    pub exec_group_toolchains: BTreeMap<String, BTreeMap<String, zel_starlark::Value>>,
    pub exec_group_toolchain_targets:
        BTreeMap<String, BTreeMap<String, std::sync::Arc<ConfiguredTarget>>>,
    /// Toolchain Make variables (`TemplateVariableInfo`) of this target, exposed via `ctx.rule.var`.
    pub extra_make_variables: BTreeMap<String, String>,
    /// Top-level aspects (`--aspects`) applied to this root target, in application order. Their
    /// providers and actions are merged into this target; this records what each one contributed
    /// so `BuildResultPrinter` can report `Aspect <name> of <label> ...` lines separately.
    pub top_level_aspects: Vec<TopLevelAspect>,
}

/// What one top-level aspect (`AspectKey`) contributed to a root target: its `AspectClass` name
/// (`//pkg:file.bzl%name`, or `ValidateTarget` for the native validation aspect), the outputs of
/// the actions it registered, and the artifacts it added to each output group.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TopLevelAspect {
    pub name: String,
    pub action_outputs: Vec<String>,
    pub output_groups: Vec<(String, Vec<Artifact>)>,
}

/// Reason a configured target is incompatible with its target platform (`IncompatiblePlatformProvider`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncompatiblePlatform {
    pub target_platform: Label,
    pub constraints: Vec<Label>,
    /// Dependency chain from this target down to the first incompatible target (empty if directly incompatible).
    pub dependency_chain: Vec<Label>,
}

/// `RunEnvironmentInfo`: fixed variables plus names inherited from the client environment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunEnvironment {
    pub environment: BTreeMap<String, String>,
    pub inherited_environment: Vec<String>,
}

/// `InstrumentedFilesInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InstrumentedFiles {
    pub instrumented_files: Vec<Artifact>,
    pub metadata_files: Vec<Artifact>,
    /// `coverage_environment` of the rule and its dependencies (added to the test environment).
    pub environment: std::collections::BTreeMap<String, String>,
    /// `coverage_support_files` of the rule and its dependencies (extra test inputs).
    pub support_files: Vec<Artifact>,
    /// `baseline_coverage_files` of the rule and its dependencies.
    pub baseline_coverage_files: Vec<Artifact>,
}

impl ConfiguredTarget {
    /// A copy of this target without its `actions` and `typed_actions` (left empty). Used where
    /// the caller supplies a subset of the actions itself, so the full lists are not cloned (and
    /// dropped) first. The exhaustive destructuring fails to compile when a field is added.
    pub fn clone_without_actions(&self) -> Self {
        let Self {
            label,
            configuration,
            rule_class,
            default_info,
            output_groups,
            extra_action_spec,
            extra_action_map,
            extra_action_artifacts,
            is_test,
            providers,
            runfiles_support,
            collect_cc_coverage,
            rule_args,
            testonly,
            visibility,
            run_environment,
            instrumented_files,
            aspect_name,
            aspect_path,
            alias_chain,
            actual_label,
            actual_rule_class,
            actual_testonly,
            is_late_bound_alias,
            created_in_symbolic_macro,
            for_dependency_resolution,
            warnings,
            required_defines,
            alias_targets,
            actual,
            incompatible,
            test_exec_group,
            test_execution_platform,
            test_exec_properties,
            exec_platform,
            exec_group_platforms,
            toolchains,
            toolchain_targets,
            exec_group_toolchains,
            exec_group_toolchain_targets,
            extra_make_variables,
            top_level_aspects,
            actions: _,
            typed_actions: _,
        } = self;
        Self {
            label: label.clone(),
            configuration: configuration.clone(),
            rule_class: rule_class.clone(),
            default_info: default_info.clone(),
            output_groups: output_groups.clone(),
            extra_action_spec: extra_action_spec.clone(),
            extra_action_map: extra_action_map.clone(),
            extra_action_artifacts: extra_action_artifacts.clone(),
            is_test: *is_test,
            providers: providers.clone(),
            runfiles_support: runfiles_support.clone(),
            collect_cc_coverage: collect_cc_coverage.clone(),
            rule_args: rule_args.clone(),
            testonly: *testonly,
            visibility: visibility.clone(),
            run_environment: run_environment.clone(),
            instrumented_files: instrumented_files.clone(),
            aspect_name: aspect_name.clone(),
            aspect_path: aspect_path.clone(),
            alias_chain: alias_chain.clone(),
            actual_label: actual_label.clone(),
            actual_rule_class: actual_rule_class.clone(),
            actual_testonly: *actual_testonly,
            is_late_bound_alias: *is_late_bound_alias,
            created_in_symbolic_macro: *created_in_symbolic_macro,
            for_dependency_resolution: *for_dependency_resolution,
            warnings: warnings.clone(),
            required_defines: required_defines.clone(),
            alias_targets: alias_targets.clone(),
            actual: actual.clone(),
            incompatible: incompatible.clone(),
            test_exec_group: test_exec_group.clone(),
            test_execution_platform: test_execution_platform.clone(),
            test_exec_properties: test_exec_properties.clone(),
            exec_platform: exec_platform.clone(),
            exec_group_platforms: exec_group_platforms.clone(),
            toolchains: toolchains.clone(),
            toolchain_targets: toolchain_targets.clone(),
            exec_group_toolchains: exec_group_toolchains.clone(),
            exec_group_toolchain_targets: exec_group_toolchain_targets.clone(),
            extra_make_variables: extra_make_variables.clone(),
            top_level_aspects: top_level_aspects.clone(),
            actions: Default::default(),
            typed_actions: Default::default(),
        }
    }

    /// A configured target with empty providers/actions.
    pub fn new(label: Label, configuration: BuildConfigurationKey, rule_class: String) -> Self {
        Self {
            label,
            configuration,
            rule_class,
            default_info: DefaultInfo::default(),
            output_groups: OutputGroupInfo::default(),
            extra_action_spec: None,
            extra_action_map: BTreeMap::new(),
            extra_action_artifacts: None,
            actions: Default::default(),
            is_test: false,
            typed_actions: Default::default(),
            providers: BTreeMap::new(),
            runfiles_support: None,
            collect_cc_coverage: None,
            rule_args: None,
            testonly: false,
            visibility: Vec::new(),
            run_environment: None,
            instrumented_files: None,
            aspect_name: None,
            aspect_path: Vec::new(),
            alias_chain: Vec::new(),
            actual_label: None,
            actual_rule_class: None,
            actual_testonly: None,
            is_late_bound_alias: false,
            created_in_symbolic_macro: false,
            for_dependency_resolution: false,
            warnings: Vec::new(),
            required_defines: Vec::new(),
            alias_targets: Vec::new(),
            actual: None,
            incompatible: None,
            test_exec_group: None,
            test_execution_platform: None,
            test_exec_properties: BTreeMap::new(),
            exec_platform: None,
            exec_group_platforms: BTreeMap::new(),
            toolchains: BTreeMap::new(),
            toolchain_targets: BTreeMap::new(),
            exec_group_toolchains: BTreeMap::new(),
            exec_group_toolchain_targets: BTreeMap::new(),
            extra_make_variables: BTreeMap::new(),
            top_level_aspects: Vec::new(),
        }
    }

    /// `AliasConfiguredTarget.getOriginalLabel`: the lookup-key label of this configured target.
    pub fn original_label(&self) -> &Label {
        &self.label
    }

    /// `AliasConfiguredTarget.getActualNoFollow`: the direct aliased target, if this is an alias.
    pub fn get_actual_no_follow(&self) -> Option<&std::sync::Arc<ConfiguredTarget>> {
        self.actual.as_ref()
    }

    /// `AliasConfiguredTarget.getActual`: walks the alias chain to the underlying real target.
    pub fn get_actual(&self) -> &ConfiguredTarget {
        let mut cur = self;
        while let Some(next) = cur.actual.as_deref() {
            cur = next;
        }
        cur
    }

    /// `AliasProvider.getDependencyLabel`: head of the alias chain, or `self.label`.
    pub fn dependency_label(&self) -> &Label {
        self.alias_chain.first().unwrap_or(&self.label)
    }

    /// The underlying non-alias target's label (or `self.label` if not an alias).
    pub fn actual_target_label(&self) -> &Label {
        self.actual_label.as_ref().unwrap_or(&self.label)
    }

    /// The underlying non-alias target's rule class (or `self.rule_class` if not an alias).
    pub fn actual_rule_class_name(&self) -> &str {
        self.actual_rule_class
            .as_deref()
            .unwrap_or(&self.rule_class)
    }

    /// `AliasProvider.getDependencyLabels`: at most `[chain_head, actual_label]`.
    pub fn dependency_labels(&self) -> Vec<Label> {
        if let Some(head) = self.alias_chain.first() {
            vec![head.clone(), self.actual_target_label().clone()]
        } else {
            vec![self.label.clone()]
        }
    }

    /// `AliasProvider.isAlias`.
    pub fn is_alias(&self) -> bool {
        !self.alias_chain.is_empty()
    }

    /// `AliasProvider.describeTargetWithAliases`.
    pub fn describe_with_aliases(&self, with_kind: bool) -> String {
        let kind = if with_kind {
            format!("{} rule", self.actual_rule_class_name())
        } else {
            "target".to_string()
        };
        if self.alias_chain.is_empty() {
            return format!("{kind} '{}'", self.label.canonical_form());
        }
        let mut s = format!(
            "alias '{}' referring to {kind} '{}'",
            self.alias_chain[0].canonical_form(),
            self.actual_target_label().canonical_form()
        );
        if self.alias_chain.len() > 1 {
            let mid: Vec<String> = self.alias_chain[1..]
                .iter()
                .map(zel_cmdline::Label::canonical_form)
                .collect();
            let _ = write!(s, " through '{}'", mid.join("' -> '"));
        }
        s
    }
}

/// Backing representation of `PlatformInfo.constraints` (`ConstraintCollection.java`),
/// preserving the parent chain and falling back to `ConstraintSettingInfo.default_constraint_value`.
#[derive(Debug, Clone)]
pub struct ConstraintCollectionData {
    /// `(ConstraintSettingInfo, ConstraintValueInfo)` entries explicitly declared on this platform.
    pub entries: Vec<(zel_starlark::Value, zel_starlark::Value)>,
    pub parent: Option<std::sync::Arc<ConstraintCollectionData>>,
}

static CONSTRAINT_COLLECTIONS: std::sync::Mutex<Vec<std::sync::Arc<ConstraintCollectionData>>> =
    std::sync::Mutex::new(Vec::new());

pub fn register_constraint_collection(
    entries: Vec<(zel_starlark::Value, zel_starlark::Value)>,
    parent_constraints: Option<&zel_starlark::Value>,
) -> zel_starlark::Value {
    let parent = parent_constraints.and_then(constraint_collection_of);
    let data = std::sync::Arc::new(ConstraintCollectionData { entries, parent });
    let mut reg = CONSTRAINT_COLLECTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let id = reg.len();
    reg.push(data);
    zel_starlark::Value::Host("constraint_collection".to_string(), id.to_string())
}

pub fn constraint_collection_of(
    v: &zel_starlark::Value,
) -> Option<std::sync::Arc<ConstraintCollectionData>> {
    let zel_starlark::Value::Host(k, id) = v else {
        return None;
    };
    if k != "constraint_collection" {
        return None;
    }
    let idx: usize = id.parse().ok()?;
    CONSTRAINT_COLLECTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(idx)
        .cloned()
}

fn constraint_setting_label(v: &zel_starlark::Value) -> Option<Label> {
    match v {
        zel_starlark::Value::ProviderInstance {
            provider_name,
            fields,
        } if provider_name == "ConstraintSettingInfo"
            || provider_name.ends_with("%ConstraintSettingInfo") =>
        {
            match fields.get("label") {
                Some(zel_starlark::Value::Label(l)) => Some(l.clone()),
                _ => None,
            }
        }
        _ => None,
    }
}

fn constraint_value_label(v: &zel_starlark::Value) -> Option<Label> {
    match v {
        zel_starlark::Value::ProviderInstance {
            provider_name,
            fields,
        } if provider_name == "ConstraintValueInfo"
            || provider_name.ends_with("%ConstraintValueInfo") =>
        {
            match fields.get("label") {
                Some(zel_starlark::Value::Label(l)) => Some(l.clone()),
                _ => None,
            }
        }
        _ => None,
    }
}

fn collect_cc_map(
    cc: &ConstraintCollectionData,
    out: &mut BTreeMap<String, (Label, Label)>,
    order: &mut Vec<String>,
) {
    if let Some(p) = &cc.parent {
        collect_cc_map(p, out, order);
    }
    for (s, v) in &cc.entries {
        if let (Some(sl), Some(vl)) = (constraint_setting_label(s), constraint_value_label(v)) {
            let key = sl.canonical_form();
            if !out.contains_key(&key) {
                order.push(key.clone());
            }
            out.insert(key, (sl, vl));
        }
    }
}

/// Flattens a `ConstraintCollection` (or legacy `(Label -> Label)` dict) into `(setting, value)` labels.
pub fn platform_constraint_map(
    constraints_val: &zel_starlark::Value,
) -> BTreeMap<String, (Label, Label)> {
    let mut out = BTreeMap::new();
    if let Some(cc) = constraint_collection_of(constraints_val) {
        let mut order = Vec::new();
        collect_cc_map(&cc, &mut out, &mut order);
        return out;
    }
    if let zel_starlark::Value::Dict(d) = constraints_val {
        for (k, v) in d.lock().unwrap().items() {
            if let (zel_starlark::Value::Label(sl), zel_starlark::Value::Label(vl)) = (k, v) {
                out.insert(sl.canonical_form(), (sl, vl));
            }
        }
    }
    out
}

/// Ordered constraint value labels of a platform's `constraints` (parent-then-own, child wins).
pub fn platform_constraint_value_labels(constraints_val: &zel_starlark::Value) -> Vec<Label> {
    if let Some(cc) = constraint_collection_of(constraints_val) {
        let mut map = BTreeMap::new();
        let mut order = Vec::new();
        collect_cc_map(&cc, &mut map, &mut order);
        return order
            .into_iter()
            .filter_map(|k| map.remove(&k).map(|(_, v)| v))
            .collect();
    }
    platform_constraint_map(constraints_val)
        .into_values()
        .map(|(_, v)| v)
        .collect()
}

fn is_platforms_repo_name(repo: &str) -> bool {
    repo == "platforms" || repo.starts_with("platforms+") || repo.starts_with("platforms~")
}

fn is_platforms_os_setting_label(label: &Label) -> bool {
    let repo = label.package_identifier().repository().name();
    let pkg = label.package_identifier().package_fragment().path_string();
    pkg == "os" && label.name() == "os" && is_platforms_repo_name(repo)
}

fn platform_info_value(ct: &ConfiguredTarget) -> Option<&zel_starlark::Value> {
    for target in [ct.get_actual(), ct] {
        if let Some(v) = target.providers.get("PlatformInfo") {
            return Some(v);
        }
        if let Some((_, v)) = target
            .providers
            .iter()
            .find(|(k, _)| k.ends_with(":PlatformInfo") || k.ends_with("%PlatformInfo"))
        {
            return Some(v);
        }
    }
    None
}

/// Resolves a platform target under its canonical core-only configuration (falling back to
/// `cfg.to_core_only()` and `cfg` for custom `DepResolver` implementations).
pub fn lookup_platform_target(
    resolver: &dyn starlark_rule::DepResolver,
    cfg: &BuildConfigurationKey,
    label: &Label,
) -> Option<std::sync::Arc<ConfiguredTarget>> {
    let host_core = BuildConfigurationKey::target(&cfg.cpu, "fastbuild").to_core_only();
    resolver
        .configured_target(label, &host_core)
        .or_else(|_| {
            let cfg_core = cfg.to_core_only();
            if cfg_core == host_core {
                Err(String::new())
            } else {
                resolver.configured_target(label, &cfg_core)
            }
        })
        .or_else(|_| resolver.configured_target(label, cfg))
        .ok()
}

/// `ConstraintConstants.getOsFromConstraintsOrHost` (`ConstraintConstants.java:38-96`):
/// returns `Some(OS.name())` (`"LINUX"`, `"DARWIN"`, `"WINDOWS"`, `"FREEBSD"`, `"OPENBSD"`, or
/// `"UNKNOWN"`) when the platform (or an ancestor `parent` platform) sets `@platforms//os:os`,
/// or `None` when no `@platforms//os:os` constraint is present so callers fall back to `OS.getCurrent()`.
pub fn platform_os_from_target(ct: &ConfiguredTarget) -> Option<&'static str> {
    let zel_starlark::Value::ProviderInstance { fields, .. } = platform_info_value(ct)? else {
        return None;
    };
    let constraints_val = fields.get("constraints")?;
    for (setting, value) in platform_constraint_map(constraints_val).into_values() {
        if is_platforms_os_setting_label(&setting) {
            let repo = value.package_identifier().repository().name();
            let pkg = value.package_identifier().package_fragment().path_string();
            if pkg == "os" && is_platforms_repo_name(repo) {
                return Some(match value.name() {
                    "linux" => "LINUX",
                    "osx" | "macos" => "DARWIN",
                    "windows" => "WINDOWS",
                    "freebsd" => "FREEBSD",
                    "openbsd" => "OPENBSD",
                    _ => "UNKNOWN",
                });
            }
            return Some("UNKNOWN");
        }
    }
    None
}

fn cc_lookup_explicit(
    cc: &ConstraintCollectionData,
    setting_canon: &str,
) -> Option<zel_starlark::Value> {
    for (s, v) in &cc.entries {
        if constraint_setting_label(s)
            .as_ref()
            .map(Label::canonical_form)
            .as_deref()
            == Some(setting_canon)
        {
            return Some(v.clone());
        }
    }
    cc.parent
        .as_ref()
        .and_then(|p| cc_lookup_explicit(p, setting_canon))
}

/// `ConstraintCollection.get(constraint)`: returns explicit `ConstraintValueInfo`, parent's value,
/// synthesized default `ConstraintValueInfo`, or `None`.
pub fn constraint_collection_get(
    cc: &ConstraintCollectionData,
    setting_info: &zel_starlark::Value,
) -> Result<zel_starlark::Value, String> {
    let Some(sl) = constraint_setting_label(setting_info) else {
        return Err(format!(
            "got value of type '{}', want 'ConstraintSettingInfo'",
            setting_info.type_name()
        ));
    };
    if let Some(found) = cc_lookup_explicit(cc, &sl.canonical_form()) {
        return Ok(found);
    }
    if let zel_starlark::Value::ProviderInstance { fields, .. } = setting_info {
        match fields.get("default_constraint_value") {
            Some(v @ zel_starlark::Value::ProviderInstance { .. }) => return Ok(v.clone()),
            Some(zel_starlark::Value::Label(def_lbl)) => {
                let refines = fields
                    .get("refines_constraint_values")
                    .cloned()
                    .unwrap_or_else(|| crate::starlark_rule::mk_list(vec![]));
                return Ok(crate::starlark_rule::provider_instance(
                    "ConstraintValueInfo",
                    vec![
                        ("constraint", setting_info.clone()),
                        ("label", zel_starlark::Value::Label(def_lbl.clone())),
                        ("refines", refines),
                    ],
                ));
            }
            _ => {}
        }
    }
    Ok(zel_starlark::Value::None)
}

pub fn constraint_collection_has(
    cc: &ConstraintCollectionData,
    setting_info: &zel_starlark::Value,
) -> Result<bool, String> {
    Ok(!matches!(
        constraint_collection_get(cc, setting_info)?,
        zel_starlark::Value::None
    ))
}

pub fn constraint_collection_has_value(
    cc: &ConstraintCollectionData,
    cv_info: &zel_starlark::Value,
) -> Result<bool, String> {
    let Some(cv_lbl) = constraint_value_label(cv_info) else {
        return Err(format!(
            "got value of type '{}', want 'ConstraintValueInfo'",
            cv_info.type_name()
        ));
    };
    let setting = match cv_info {
        zel_starlark::Value::ProviderInstance { fields, .. } => fields
            .get("constraint")
            .ok_or_else(|| "ConstraintValueInfo missing constraint".to_string())?,
        _ => return Ok(false),
    };
    let cur = constraint_collection_get(cc, setting)?;
    Ok(constraint_value_label(&cur).as_ref() == Some(&cv_lbl))
}

pub fn constraint_collection_settings(cc: &ConstraintCollectionData) -> Vec<zel_starlark::Value> {
    fn walk(
        cc: &ConstraintCollectionData,
        seen: &mut BTreeMap<String, usize>,
        out: &mut Vec<zel_starlark::Value>,
    ) {
        if let Some(p) = &cc.parent {
            walk(p, seen, out);
        }
        for (s, _) in &cc.entries {
            if let Some(sl) = constraint_setting_label(s) {
                let key = sl.canonical_form();
                if let Some(&idx) = seen.get(&key) {
                    out[idx] = s.clone();
                } else {
                    seen.insert(key, out.len());
                    out.push(s.clone());
                }
            }
        }
    }
    let mut seen = BTreeMap::new();
    let mut out = Vec::new();
    walk(cc, &mut seen, &mut out);
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn node_key_ignores_baseline_entries_for_unset_settings() {
        let plain = BuildConfigurationKey::target("k8", "fastbuild");
        let mut touched = plain.clone();
        touched
            .flag_transition_baseline
            .insert("//:unset".into(), None);
        assert_eq!(plain.checksum(), touched.checksum());
        assert_eq!(plain.node_cache_key(), touched.node_cache_key());
        // An entry that restores a value, or one for a setting that is still set, stays.
        let mut restoring = plain.clone();
        restoring.flag_transition_baseline.insert(
            "//:set".into(),
            Some((
                "a".into(),
                build_setting_type::BuildSettingType::default(),
                None,
            )),
        );
        assert_ne!(plain.node_cache_key(), restoring.node_cache_key());
        // Once the setting is set, the entry matters and stays in the key.
        let mut still_set = touched.clone();
        still_set.flag_values.insert("//:unset".into(), "x".into());
        let mut without_entry = plain;
        without_entry
            .flag_values
            .insert("//:unset".into(), "x".into());
        assert_ne!(still_set.node_cache_key(), without_entry.node_cache_key());
    }

    #[test]
    fn mnemonic_includes_fragment_output_path_components() {
        let mut cfg = BuildConfigurationKey::target("ios_arm64", "fastbuild");
        assert_eq!(cfg.base_mnemonic(), "ios_arm64-fastbuild");
        cfg.options.insert("platform_suffix".into(), "sfx".into());
        cfg.options.insert("apple_split_cpu".into(), "arm64".into());
        cfg.options
            .insert("apple_platform_type".into(), "IOS".into());
        cfg.options.insert(
            "apple configuration distinguisher".into(),
            "applebin_ios".into(),
        );
        cfg.options
            .insert("cc_output_directory_tag".into(), "tag".into());
        assert_eq!(
            cfg.base_mnemonic(),
            "ios_arm64-fastbuild-sfx-ios-arm64-applebin_ios-tag"
        );
    }

    #[test]
    fn platform_name_follows_bep_cpu_from_platform() {
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        assert_eq!(cfg.platform_name(), "k8");
        cfg.platforms = vec!["//plat:linux_arm".to_string()].into();
        assert_eq!(cfg.platform_name(), "k8");
        cfg.options
            .insert("incompatible_bep_cpu_from_platform".into(), "true".into());
        assert_eq!(cfg.platform_name(), "linux_arm");
    }

    #[test]
    fn artifact_exec_path_accessors() {
        use super::*;
        let label = Label::parse_canonical("//:owner").unwrap();
        let mut a = Artifact::source(PathFragment::create(".bashrc"), label);
        assert_eq!(
            (a.basename(), a.dirname(), a.extension()),
            (".bashrc", ".".to_string(), "")
        );
        // Bazel's extension search considers the full exec path, not just its basename.
        a.exec_path = ExecPath::from_fragment(PathFragment::create("dir/.bashrc"));
        assert_eq!(
            (a.basename(), a.dirname(), a.extension()),
            (".bashrc", "dir".to_string(), "bashrc")
        );
        a.exec_path = ExecPath::from_fragment(PathFragment::create("/file.txt"));
        assert_eq!(
            (a.basename(), a.dirname(), a.extension()),
            ("file.txt", "/".to_string(), "txt")
        );
    }

    #[test]
    fn separate_genfiles_roots_respect_repository_layout() {
        let label = Label::parse_canonical("@@ext//p:owner").unwrap();
        let rel = PathFragment::create("p/out");
        let legacy = Artifact::derived_in_root_with_layout(
            "k8-fastbuild",
            ArtifactRoot::SeparateGenfiles,
            rel.clone(),
            label.clone(),
            false,
        );
        let sibling = Artifact::derived_in_root_with_layout(
            "k8-fastbuild",
            ArtifactRoot::SeparateGenfiles,
            rel,
            label,
            true,
        );
        assert_eq!(
            legacy.exec_path.path_string(),
            "bazel-out/k8-fastbuild/genfiles/external/ext/p/out"
        );
        assert_eq!(
            sibling.exec_path.path_string(),
            "bazel-out/ext/k8-fastbuild/genfiles/p/out"
        );
    }
    use super::*;

    static HOOK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn propagate_custom_flag_keeps_listed_defines_in_exec() {
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        for (k, v) in [("keep", "1"), ("drop", "2")] {
            cfg.user_defines.insert(k.into(), v.into());
        }
        let set = |cfg: &mut BuildConfigurationKey, name: &str, v: build_options::ConfigValue| {
            cfg.native.insert(
                name.into(),
                NativeSetting {
                    raw: String::new(),
                    value: v,
                },
            );
        };
        set(
            &mut cfg,
            "experimental_exclude_defines_from_exec_config",
            build_options::ConfigValue::Scalar("true".into()),
        );
        assert!(cfg.to_exec().user_defines.is_empty());
        set(
            &mut cfg,
            "experimental_propagate_custom_flag",
            build_options::ConfigValue::List(vec!["keep".into()]),
        );
        let exec = cfg.to_exec();
        assert_eq!(exec.user_defines.len(), 1);
        assert!(exec.user_defines.contains_key("keep"));
    }

    #[test]
    fn custom_exec_config_hook_is_applied() {
        let _guard = HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct H;
        impl ExecConfigHook for H {
            fn apply(
                &self,
                spec: &str,
                exec: &BuildConfigurationKey,
            ) -> Result<BuildConfigurationKey, String> {
                let mut c = exec.clone();
                c.compilation_mode = spec.to_string();
                Ok(c)
            }
        }
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        cfg.options
            .insert("experimental_exec_config".into(), "//x:t.bzl%custom".into());
        set_exec_config_hook(Some(std::sync::Arc::new(H)));
        let exec = cfg.to_exec();
        set_exec_config_hook(None);
        assert_eq!(exec.compilation_mode, "//x:t.bzl%custom");
        assert!(exec.is_exec);
    }

    #[test]
    fn exec_derives_compiler_option_changes_from_host_option_changes() {
        // A transition that resets `host_conlyopt` / `host_cxxopt` also changes the derived
        // `conlyopt` / `cxxopt` of the exec configuration, which Bazel hashes into `-ST-`.
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        for (k, base, new) in [
            ("host_conlyopt", "[-std=gnu17]", "[]"),
            ("host_cxxopt", "[-std=c++17]", "[]"),
        ] {
            let key = format!("//command_line_option:{k}");
            cfg.transition_baseline
                .insert(key.clone(), Some(base.to_string()));
            cfg.transition_changes.insert(key, new.to_string());
        }
        let exec = cfg.to_exec();
        let change = |k: &str| {
            exec.transition_changes
                .get(&format!("//command_line_option:{k}"))
                .cloned()
        };
        assert_eq!(change("host_conlyopt").as_deref(), Some("[]"));
        assert_eq!(change("conlyopt").as_deref(), Some("[]"));
        if cfg!(windows) {
            assert_eq!(change("cxxopt").as_deref(), Some("[]"));
        } else {
            assert_eq!(change("cxxopt").as_deref(), Some("[-g0]"));
        }
    }

    #[test]
    fn exec_define_transition_change_is_filtered_from_java_list_rendering() {
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        cfg.transition_changes.insert(
            "//command_line_option:define".into(),
            "[keep=1, drop=2]".into(),
        );
        let set = |cfg: &mut BuildConfigurationKey, name: &str, v: build_options::ConfigValue| {
            cfg.native.insert(
                name.into(),
                NativeSetting {
                    raw: String::new(),
                    value: v,
                },
            );
        };
        set(
            &mut cfg,
            "experimental_exclude_defines_from_exec_config",
            build_options::ConfigValue::Scalar("true".into()),
        );
        set(
            &mut cfg,
            "experimental_propagate_custom_flag",
            build_options::ConfigValue::List(vec!["keep".into()]),
        );
        let exec = cfg.to_exec();
        assert_eq!(
            exec.transition_changes
                .get("//command_line_option:define")
                .map(String::as_str),
            Some("[keep=1]")
        );
    }

    #[test]
    fn propagate_custom_flag_labels_and_prefix_patterns() {
        let (d, l, p) =
            propagated_custom_flags(&["a".into(), "@@//pkg:flag".into(), "//other/...".into()]);
        assert_eq!(d, vec!["a"]);
        assert_eq!(l, vec!["//pkg:flag"]);
        assert_eq!(p, vec!["//other"]);
    }

    #[test]
    fn failing_custom_exec_config_is_reported_and_outputs_are_not_post_exec() {
        let _guard = HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct H(bool);
        impl ExecConfigHook for H {
            fn apply(
                &self,
                _spec: &str,
                exec: &BuildConfigurationKey,
            ) -> Result<BuildConfigurationKey, String> {
                if self.0 {
                    return Err("boom".into());
                }
                let mut c = exec.clone();
                c.post_exec.insert("x".into(), "y".into());
                Ok(c)
            }
        }
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        cfg.options
            .insert("experimental_exec_config".into(), "//x:t.bzl%t".into());
        set_exec_config_hook(Some(std::sync::Arc::new(H(true))));
        let err = cfg.try_to_exec_for("@@platforms//host:host");
        set_exec_config_hook(Some(std::sync::Arc::new(H(false))));
        let ok = cfg.try_to_exec_for("@@platforms//host:host");
        set_exec_config_hook(None);
        assert_eq!(err.unwrap_err(), "boom");
        assert!(ok.unwrap().post_exec.is_empty());
    }

    #[test]
    fn platform_output_dir_segment_naming() {
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        cfg.native.insert(
            "experimental_platform_in_output_dir".into(),
            NativeSetting {
                raw: "yes".into(),
                value: build_options::ConfigValue::Scalar("YES".into()),
            },
        );
        cfg.platforms = vec!["//p:linux_x86".into()].into();
        assert_eq!(cfg.base_mnemonic(), "linux_x86-fastbuild");
        cfg.options.insert(
            "experimental_use_platforms_in_output_dir_legacy_heuristic".into(),
            "false".into(),
        );
        let hashed = cfg.base_mnemonic();
        // Java: "@@//p:linux_x86".hashCode() formatted with %X.
        let mut h: i32 = 0;
        for u in "@@//p:linux_x86".encode_utf16() {
            h = h.wrapping_mul(31).wrapping_add(u as i32);
        }
        assert_eq!(hashed, format!("platform-{:X}-fastbuild", h as u32));
        cfg.platforms = vec!["//p:a".into(), "//p:b".into()].into();
        assert_eq!(cfg.base_mnemonic(), "multi-platform-fastbuild");
    }

    fn with_naming_scheme(cfg: &mut BuildConfigurationKey, scheme: &str) {
        cfg.native.insert(
            "experimental_output_directory_naming_scheme".into(),
            NativeSetting {
                raw: scheme.into(),
                value: build_options::ConfigValue::Scalar(scheme.to_ascii_uppercase()),
            },
        );
    }

    #[test]
    fn legacy_naming_scheme_hashes_affected_options_with_current_values() {
        let host_cpu = build_options::auto_host_cpu();
        let mut cfg = BuildConfigurationKey::target(host_cpu, "fastbuild");
        with_naming_scheme(&mut cfg, "legacy");
        // No transition, no hash.
        assert_eq!(cfg.mnemonic(), format!("{host_cpu}-fastbuild"));
        // A touched option is hashed with its current value, even when it went back to the
        // baseline (`affected by Starlark transition` never shrinks).
        cfg.native.insert(
            "copt".into(),
            NativeSetting {
                raw: "-O2".into(),
                value: build_options::ConfigValue::List(vec!["-O2".into()]),
            },
        );
        cfg.affected_by_starlark_transition
            .insert("//command_line_option:copt".into());
        assert_eq!(
            cfg.mnemonic(),
            format!(
                "{host_cpu}-fastbuild-{}",
                transition_directory_name_fragment(["//command_line_option:copt=[-O2]"])
            )
        );
        // The option itself is part of the configuration (and its checksum).
        let opts = cfg.build_options();
        assert_eq!(
            opts.get("affected by starlark transition")
                .map(super::build_options::ConfigValue::display),
            Some("[//command_line_option:copt]".to_string())
        );
    }

    #[test]
    fn exec_distinguisher_diff_to_affected_records_exec_diff_and_option() {
        let host_cpu = build_options::auto_host_cpu();
        let mut cfg = BuildConfigurationKey::target(host_cpu, "fastbuild");
        cfg.native.insert(
            "experimental_exec_configuration_distinguisher".into(),
            NativeSetting {
                raw: "diff_to_affected".into(),
                value: build_options::ConfigValue::Scalar("DIFF_TO_AFFECTED".into()),
            },
        );
        // Without the exec transition nothing is affected.
        assert!(cfg.affected_by_starlark_transition.is_empty());
        let exec = cfg.to_exec();
        assert!(exec
            .affected_by_starlark_transition
            .contains("//command_line_option:is exec configuration"));
        let opts = exec.untrimmed_build_options();
        let listed = opts
            .get("affected by starlark transition")
            .unwrap()
            .display();
        assert!(
            listed.contains("//command_line_option:is exec configuration"),
            "{listed}"
        );
        // Legacy naming hashes the affected options (current values) into the exec directory.
        with_naming_scheme(&mut cfg, "legacy");
        assert!(cfg.to_exec().mnemonic().contains("-exec-ST-"));
        // The default distinguisher leaves `affected by Starlark transition` alone.
        let plain = BuildConfigurationKey::target(host_cpu, "fastbuild").to_exec();
        assert!(plain.affected_by_starlark_transition.is_empty());
    }

    #[test]
    fn diff_against_baseline_scheme_hashes_exec_diff_against_top_level() {
        let host_cpu = build_options::auto_host_cpu();
        let mut cfg = BuildConfigurationKey::target(host_cpu, "fastbuild");
        with_naming_scheme(&mut cfg, "diff_against_baseline");
        // Non-exec configurations without transitions are the baseline.
        assert_eq!(cfg.mnemonic(), format!("{host_cpu}-fastbuild"));
        let exec = cfg.to_exec();
        let entries = exec.scheme_st_entries().expect("exec uses the scheme");
        assert!(entries.contains(&"//command_line_option:is exec configuration=true".to_string()));
        for explicit in ["compilation_mode", "platform_suffix", "platforms", "cpu"] {
            assert!(
                !entries
                    .iter()
                    .any(|e| e.starts_with(&format!("//command_line_option:{explicit}="))),
                "{explicit} is explicit in the directory name: {entries:?}"
            );
        }
        let name = exec.mnemonic();
        assert!(
            name.starts_with(&format!("{host_cpu}-opt-exec-ST-")),
            "{name}"
        );
        // The default scheme diffs against the post-exec baseline: no hash for the bare exec config.
        let mut dynamic = cfg.clone();
        with_naming_scheme(&mut dynamic, "diff_against_dynamic_baseline");
        assert_eq!(dynamic.to_exec().mnemonic(), format!("{host_cpu}-opt-exec"));
    }

    #[test]
    fn full_hash_covers_test_options_only_for_untrimmed_sources() {
        let host_cpu = build_options::auto_host_cpu();
        let mut cfg = BuildConfigurationKey::target(host_cpu, "fastbuild");
        cfg.native.insert(
            "experimental_exec_configuration_distinguisher".into(),
            NativeSetting {
                raw: "full_hash".into(),
                value: build_options::ConfigValue::Scalar("FULL_HASH".into()),
            },
        );
        let trimmed = cfg.to_exec().base_mnemonic();
        // A test rule keeps `TestOptions`: its exec transition hashes the untrimmed options.
        let mut test_cfg = cfg.clone();
        test_cfg.keep_test = true;
        let untrimmed = test_cfg.to_exec().base_mnemonic();
        assert_ne!(trimmed, untrimmed);
        // The coverage tools' untrimmed exec variant follows the same rule.
        let tools = cfg.coverage_tool_configs();
        assert_eq!(tools[0].base_mnemonic(), untrimmed);
        assert_eq!(tools[1].base_mnemonic(), trimmed);
    }

    #[test]
    fn full_hash_suffix_matches_bazel_9_3_2() {
        // Observed with Bazel 9.3.2 (`bazel build --copt=-DX
        // --experimental_exec_configuration_distinguisher=full_hash` of an exec-attribute rule on
        // linux x86_64): the exec directory is `k8-opt-exec-D7482F64`, hashed over the test-trimmed
        // exec options with `platform_suffix = ""`.
        let host_cpu = build_options::auto_host_cpu();
        if host_cpu != "k8" {
            return;
        }
        let mut cfg = BuildConfigurationKey::target(host_cpu, "fastbuild");
        let native = |cfg: &mut BuildConfigurationKey, n: &str, raw: &str, v| {
            cfg.native.insert(
                n.into(),
                NativeSetting {
                    raw: raw.into(),
                    value: v,
                },
            );
        };
        native(
            &mut cfg,
            "experimental_exec_configuration_distinguisher",
            "full_hash",
            build_options::ConfigValue::Scalar("FULL_HASH".into()),
        );
        native(
            &mut cfg,
            "copt",
            "-DX",
            build_options::ConfigValue::List(vec!["-DX".into()]),
        );
        native(
            &mut cfg,
            "flag_alias",
            "aliases",
            build_options::ConfigValue::List(vec![
                "build_python_zip=@@rules_python+//python/config_settings:build_python_zip".into(),
                "experimental_python_import_all_repositories=@@rules_python+//python/config_settings:experimental_python_import_all_repositories".into(),
                "incompatible_default_to_explicit_init_py=@@rules_python+//python/config_settings:incompatible_default_to_explicit_init_py".into(),
                "python_path=@@rules_python+//python/config_settings:python_path".into()
            ]),
        );
        assert_eq!(cfg.to_exec().base_mnemonic(), "k8-opt-exec-D7482F64");
    }

    #[test]
    fn exec_configuration_distinguisher_full_hash_names_exec_dir_after_options_hash() {
        let host_cpu = build_options::auto_host_cpu();
        let mut cfg = BuildConfigurationKey::target(host_cpu, "opt");
        let set = |cfg: &mut BuildConfigurationKey, v: &str| {
            cfg.native.insert(
                "experimental_exec_configuration_distinguisher".into(),
                NativeSetting {
                    raw: v.into(),
                    value: build_options::ConfigValue::Scalar(v.to_ascii_uppercase()),
                },
            );
        };
        set(&mut cfg, "full_hash");
        let exec = cfg.to_exec();
        let opts = exec.untrimmed_build_options();
        let suffix = opts.get("platform_suffix").unwrap().display();
        let hash = suffix.strip_prefix("exec-").expect("exec-<hash> suffix");
        // `exec-%X` of `BuildOptions.hashCode()` taken with `platform_suffix = ""`.
        let mut hashed = opts.trim_test_configuration();
        hashed.set(
            "platform_suffix",
            build_options::ConfigValue::Scalar(String::new()),
        );
        assert_eq!(
            hash,
            format!("{:X}", build_options::options_hash_code(&hashed) as u32)
        );
        assert_eq!(exec.base_mnemonic(), format!("{host_cpu}-opt-exec-{hash}"));
        // A later transition does not re-hash the exec directory.
        let mut later = exec.clone();
        later
            .transition_changes
            .insert("//command_line_option:host_copt".into(), "[-DLATER]".into());
        later.options.insert("host_copt".into(), "-DLATER".into());
        assert_eq!(later.base_mnemonic(), exec.base_mnemonic());
        // A different option yields a different exec directory.
        let mut other = cfg.clone();
        other.native.insert(
            "host_copt".into(),
            NativeSetting {
                raw: "-DX".into(),
                value: build_options::ConfigValue::List(vec!["-DX".into()]),
            },
        );
        assert_ne!(other.to_exec().base_mnemonic(), exec.base_mnemonic());
        // `legacy` hashes the execution platform instead; `off` keeps a plain `exec`.
        set(&mut cfg, "legacy");
        let h = build_options::java_string_hash("@@platforms//host:host") as u32;
        assert_eq!(
            cfg.to_exec().base_mnemonic(),
            format!("{host_cpu}-opt-exec-{h:X}")
        );
        set(&mut cfg, "off");
        assert_eq!(
            cfg.to_exec().base_mnemonic(),
            format!("{host_cpu}-opt-exec")
        );
    }

    #[test]
    fn test_config_and_action_key_stability() {
        let host_cpu = build_options::auto_host_cpu();
        let cfg = BuildConfigurationKey::target(host_cpu, "opt");
        assert_eq!(cfg.mnemonic(), format!("{host_cpu}-opt"));
        let exec_cfg = cfg.to_exec();
        assert_eq!(exec_cfg.mnemonic(), format!("{host_cpu}-opt-exec"));

        let mut no_platform_dir = cfg.clone();
        no_platform_dir.native.insert(
            "experimental_platform_in_output_dir".into(),
            NativeSetting {
                raw: "false".into(),
                value: build_options::ConfigValue::Scalar("NO".into()),
            },
        );
        assert_eq!(
            no_platform_dir.to_exec().config_display_mnemonic(),
            format!("{host_cpu}-opt-exec-ST-d57f47055a04")
        );

        let lbl = Label::parse_canonical("//src:app").unwrap();
        let out_art = Artifact::derived(
            &cfg.mnemonic(),
            PathFragment::create("src/app"),
            lbl.clone(),
        );
        let act1 = ActionAnalysisMetadata::FileWriteAction {
            owner: lbl,
            output: out_art,
            content: b"#!/bin/sh\necho hi\n".to_vec(),
            is_executable: true,
            inputs: Vec::new(),
            param_file_spec: None,
        };
        let act2 = act1.clone();
        assert_eq!(act1.action_key(), act2.action_key());
    }

    #[test]
    fn workspace_status_parser_and_utc_date_formatting_match_bazel() {
        assert_eq!(format_utc_build_date(0), "1970 Jan 01 00 00 00 Thu");
        assert_eq!(
            format_utc_build_date(1_700_000_000),
            "2023 Nov 14 22 13 20 Tue"
        );
        let mut map = BTreeMap::new();
        parse_workspace_status_file(
            b"BUILD_EMBED_LABEL rel 1.2.3\nEMPTY_KEY\n\nSTABLE_SPACE  leading_and_inner spaces \r\n",
            &mut map,
        )
        .unwrap();
        assert_eq!(map.get("BUILD_EMBED_LABEL").unwrap(), "rel 1.2.3");
        assert_eq!(map.get("EMPTY_KEY").unwrap(), "");
        assert_eq!(
            map.get("STABLE_SPACE").unwrap(),
            " leading_and_inner spaces "
        );
        let mut spaceless_repeat = BTreeMap::new();
        parse_workspace_status_file(b"FOO\nFOO\n", &mut spaceless_repeat).unwrap();
        assert_eq!(spaceless_repeat.get("FOO").map(String::as_str), Some(""));

        let mut val_then_spaceless = BTreeMap::new();
        parse_workspace_status_file(b"FOO val\nFOO\n", &mut val_then_spaceless).unwrap();
        assert_eq!(
            val_then_spaceless.get("FOO").map(String::as_str),
            Some("val")
        );

        let mut spaceless_then_val = BTreeMap::new();
        assert_eq!(
            parse_workspace_status_file(b"FOO\nFOO val\n", &mut spaceless_then_val),
            Err("FOO is duplicated in the file.".to_string())
        );

        let mut bad = BTreeMap::new();
        assert_eq!(
            parse_workspace_status_file(b"DUP_KEY a\nDUP_KEY b\n", &mut bad),
            Err("DUP_KEY is duplicated in the file.".to_string())
        );
    }

    #[test]
    fn exec_transition_resets_the_compilation_mode_of_an_exec_configuration() {
        // A Starlark transition inside an exec configuration can set `--compilation_mode`
        // (`fastbuild-exec`); the exec transition of a dependency goes back to
        // `--host_compilation_mode` like `ExecutionTransitionFactory` does.
        let mut fastbuild_exec = BuildConfigurationKey::target("k8", "fastbuild").to_exec();
        assert_eq!(fastbuild_exec.compilation_mode, "opt");
        fastbuild_exec.compilation_mode = "fastbuild".to_string();
        assert!(fastbuild_exec.base_mnemonic().contains("fastbuild-exec"));
        let again = fastbuild_exec.to_exec();
        assert_eq!(again.compilation_mode, "opt");
        assert!(
            again.base_mnemonic().contains("opt-exec"),
            "{}",
            again.base_mnemonic()
        );
    }

    #[test]
    fn exec_transition_treats_null_host_java_launcher_as_unset() {
        let host_cpu = build_options::auto_host_cpu();
        let baseline_exec = BuildConfigurationKey::target(host_cpu, "fastbuild").to_exec();

        let mut cfg = BuildConfigurationKey::target(host_cpu, "fastbuild");
        cfg.options
            .insert("java_launcher".into(), "@@//pkg:target_launcher".into());
        cfg.native.insert(
            "java_launcher".into(),
            NativeSetting {
                raw: "//pkg:target_launcher".into(),
                value: build_options::ConfigValue::Scalar("@@//pkg:target_launcher".into()),
            },
        );
        cfg.options
            .insert("host_java_launcher".into(), "null".into());
        cfg.native.insert(
            "host_java_launcher".into(),
            NativeSetting {
                raw: String::new(),
                value: build_options::ConfigValue::Null,
            },
        );

        let exec_cfg = cfg.to_exec();
        assert!(
            !exec_cfg.options.contains_key("java_launcher"),
            "exec options should omit unset java_launcher: {:?}",
            exec_cfg.options
        );
        assert_eq!(exec_cfg.option_str("java_launcher"), None);
        assert_eq!(
            fragments::late_bound_label("java", "launcher", &exec_cfg),
            None
        );
        assert_eq!(
            exec_cfg.build_options().get("java_launcher"),
            Some(&build_options::ConfigValue::Null)
        );
        assert_eq!(exec_cfg.checksum(), baseline_exec.checksum());

        cfg.options
            .insert("host_java_launcher".into(), "@@//pkg:host_launcher".into());
        let exec_with_host = cfg.to_exec();
        assert_eq!(
            exec_with_host.option_str("java_launcher").as_deref(),
            Some("@@//pkg:host_launcher")
        );
        assert_eq!(
            fragments::late_bound_label("java", "launcher", &exec_with_host),
            Some(Label::parse_canonical("@@//pkg:host_launcher").unwrap())
        );
    }

    #[test]
    fn exec_transition_resets_post_exec_and_non_propagated_transition_changes() {
        let host_cpu = build_options::auto_host_cpu();
        let target = BuildConfigurationKey::target(host_cpu, "fastbuild");
        let [_untrimmed_cov, java_cov] = target
            .coverage_tool_configs()
            .try_into()
            .expect("two coverage tool configs");
        assert_eq!(
            java_cov.mnemonic(),
            format!("{host_cpu}-opt-exec-ST-9b53c6127b00")
        );
        assert_eq!(
            java_cov.option_str("java_runtime_version").as_deref(),
            Some("remotejdk_25")
        );
        assert_eq!(
            java_cov.build_options().get("java_runtime_version"),
            Some(&build_options::ConfigValue::Scalar("remotejdk_25".into()))
        );

        // Re-applying the exec transition to a different execution platform drops the post-exec
        // `java_runtime_version` override from `post_exec`, `options`, `build_options()`, AND
        // `transition_changes` (ST-hash), matching `target.to_exec_for(...)`.
        let expected_other = target.to_exec_for("@@//p:other_exec");
        let re_exec_other = java_cov.to_exec_for("@@//p:other_exec");
        assert!(re_exec_other.post_exec.is_empty());
        assert!(
            !re_exec_other
                .transition_changes
                .contains_key("//command_line_option:java_runtime_version"),
            "unexpected stale transition_changes: {:?}",
            re_exec_other.transition_changes
        );
        assert_eq!(
            re_exec_other.option_str("java_runtime_version").as_deref(),
            Some("local_jdk")
        );
        assert_eq!(
            re_exec_other.build_options(),
            expected_other.build_options()
        );
        assert_eq!(
            re_exec_other.untrimmed_build_options(),
            expected_other.untrimmed_build_options()
        );
        assert_eq!(re_exec_other.mnemonic(), expected_other.mnemonic());
        assert_eq!(
            re_exec_other.config_display_mnemonic(),
            expected_other.config_display_mnemonic()
        );
        assert_eq!(re_exec_other.checksum(), expected_other.checksum());

        // Re-applying the exec transition onto the same host platform also resets post-exec
        // `java_runtime_version` back to the baseline exec configuration.
        let re_exec_same = java_cov.to_exec();
        let expected_same = target.to_exec();
        assert_eq!(re_exec_same.mnemonic(), expected_same.mnemonic());
        assert_eq!(re_exec_same.build_options(), expected_same.build_options());
        assert_eq!(re_exec_same.checksum(), expected_same.checksum());

        // When `--tool_java_runtime_version` was set on the command line, `coverage_tool_configs`
        // overrides `java_runtime_version` to `remotejdk_25`, and a subsequent exec transition
        // restores `java_runtime_version` back to `tool_java_runtime_version`.
        let mut cli_tool_jdk = target.clone();
        cli_tool_jdk
            .options
            .insert("tool_java_runtime_version".into(), "17".into());
        cli_tool_jdk.native.insert(
            "tool_java_runtime_version".into(),
            NativeSetting {
                raw: "17".into(),
                value: build_options::ConfigValue::Scalar("17".into()),
            },
        );
        let [_, java_cov_17] = cli_tool_jdk
            .coverage_tool_configs()
            .try_into()
            .expect("two coverage tool configs");
        assert_eq!(
            java_cov_17.option_str("java_runtime_version").as_deref(),
            Some("remotejdk_25")
        );
        let re_exec_17 = java_cov_17.to_exec_for("@@//p:other_exec");
        let expected_17 = cli_tool_jdk.to_exec_for("@@//p:other_exec");
        assert_eq!(
            re_exec_17.option_str("java_runtime_version").as_deref(),
            Some("17")
        );
        assert_eq!(re_exec_17.mnemonic(), expected_17.mnemonic());
        assert_eq!(re_exec_17.build_options(), expected_17.build_options());

        // Post-exec Starlark transition: non-propagated options (`copt`) are cleared on a
        // subsequent exec transition, whereas propagated options (`protocopt`,
        // `tool_java_runtime_version`) remain in both `build_options()` and `ST-<hash>`.
        let mk_str_list = |s: &str| {
            zel_starlark::Value::List(std::sync::Arc::new(std::sync::Mutex::new(
                zel_starlark::StarlarkList::new(vec![zel_starlark::Value::String(s.to_string())]),
            )))
        };
        let mut post_exec_copt = target.to_exec();
        transition::set_setting(
            &mut post_exec_copt,
            "//command_line_option:copt",
            &mk_str_list("-DPOST_EXEC"),
        )
        .unwrap();
        let after_copt_re_exec = post_exec_copt.to_exec_for("@@//p:other_exec");
        assert_eq!(after_copt_re_exec.mnemonic(), expected_other.mnemonic());
        assert_eq!(
            after_copt_re_exec.build_options(),
            expected_other.build_options()
        );

        let mut post_exec_prop = target.to_exec();
        transition::set_setting(
            &mut post_exec_prop,
            "//command_line_option:protocopt",
            &mk_str_list("--post-proto"),
        )
        .unwrap();
        transition::set_setting(
            &mut post_exec_prop,
            "//command_line_option:tool_java_runtime_version",
            &zel_starlark::Value::String("remotejdk_25".into()),
        )
        .unwrap();
        let mut pre_exec_prop = target;
        transition::set_setting(
            &mut pre_exec_prop,
            "//command_line_option:protocopt",
            &mk_str_list("--post-proto"),
        )
        .unwrap();
        transition::set_setting(
            &mut pre_exec_prop,
            "//command_line_option:tool_java_runtime_version",
            &zel_starlark::Value::String("remotejdk_25".into()),
        )
        .unwrap();
        let from_post_prop = post_exec_prop.to_exec_for("@@//p:other_exec");
        let from_pre_prop = pre_exec_prop.to_exec_for("@@//p:other_exec");
        assert_eq!(from_post_prop.mnemonic(), from_pre_prop.mnemonic());
        assert_eq!(
            from_post_prop.build_options(),
            from_pre_prop.build_options()
        );
    }

    #[test]
    fn incompatible_stop_exporting_build_file_path_defaults_false_and_propagates() {
        let host_cpu = build_options::auto_host_cpu();
        let default_cfg = BuildConfigurationKey::target(host_cpu, "fastbuild");
        assert_eq!(
            default_cfg
                .option_str("incompatible_stop_exporting_build_file_path")
                .as_deref(),
            Some("false")
        );
        assert!(!default_cfg.bool_option("incompatible_stop_exporting_build_file_path", false));
        assert!(!default_cfg.bool_option("incompatible_stop_exporting_build_file_path", true));
        assert_eq!(default_cfg.semantics_cache_key(), "");

        let mut enabled_cfg = default_cfg.clone();
        enabled_cfg.options.insert(
            "incompatible_stop_exporting_build_file_path".to_string(),
            "true".to_string(),
        );
        assert!(enabled_cfg.bool_option("incompatible_stop_exporting_build_file_path", false));
        assert_eq!(
            enabled_cfg.semantics_cache_key(),
            ";incompatible_stop_exporting_build_file_path=true"
        );
        // Global Starlark semantics flags do not alter FragmentOptions checksum or mnemonic.
        assert_eq!(enabled_cfg.checksum(), default_cfg.checksum());
        assert_eq!(enabled_cfg.mnemonic(), default_cfg.mnemonic());

        // Preserved across exec and core-only (cfg = config.none()) transitions.
        let exec_cfg = enabled_cfg.to_exec();
        assert!(exec_cfg.bool_option("incompatible_stop_exporting_build_file_path", false));
        assert_eq!(exec_cfg.checksum(), default_cfg.to_exec().checksum());
        assert_eq!(exec_cfg.mnemonic(), default_cfg.to_exec().mnemonic());

        let core_cfg = enabled_cfg.to_core_only();
        assert!(core_cfg.bool_option("incompatible_stop_exporting_build_file_path", false));
        assert_eq!(core_cfg.checksum(), default_cfg.to_core_only().checksum());

        let mut disabled_cfg = default_cfg;
        disabled_cfg.options.insert(
            "incompatible_stop_exporting_build_file_path".to_string(),
            "false".to_string(),
        );
        assert!(!disabled_cfg.bool_option("incompatible_stop_exporting_build_file_path", false));
        assert_eq!(disabled_cfg.semantics_cache_key(), "");
        assert!(!disabled_cfg
            .to_exec()
            .bool_option("incompatible_stop_exporting_build_file_path", false));
    }

    #[test]
    fn derived_cache_is_sound_across_threads_and_registry_reset() {
        let cfgs: Vec<BuildConfigurationKey> = (0..40)
            .map(|i| {
                let mut c = BuildConfigurationKey::target("k8", "fastbuild");
                c.user_defines.insert("N".to_string(), i.to_string());
                c
            })
            .collect();
        let expected: Vec<String> = cfgs.iter().map(|c| c.build_options().checksum()).collect();
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for (c, e) in cfgs.iter().zip(&expected) {
                        assert_eq!(&c.checksum(), e);
                        assert_eq!(c.short_hash(), e[..7]);
                    }
                });
            }
        });
        let c = &cfgs[0];
        let hash = c.short_hash();
        reset_registered_configurations();
        assert!(!registered_configurations().contains_key(&hash));
        // Recorded again although its memo entry survived the reset.
        assert_eq!(c.short_hash(), hash);
        assert!(registered_configurations().contains_key(&hash));
    }

    #[test]
    fn shared_build_options_match_a_fresh_build_and_follow_the_key() {
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        assert_eq!(*cfg.build_options_arc(), cfg.build_options());
        assert_eq!(cfg.build_options().checksum(), cfg.checksum());
        // The same content shares one result; a changed key gets its own.
        let same = cfg.clone();
        assert!(Arc::ptr_eq(
            &cfg.build_options_arc(),
            &same.build_options_arc()
        ));
        cfg.compilation_mode = "opt".to_string();
        assert_eq!(
            cfg.build_options_arc()
                .get("compilation_mode")
                .map(super::build_options::ConfigValue::display),
            Some("opt".into())
        );
        assert_ne!(cfg.checksum(), same.checksum());
    }

    #[test]
    fn checksum_cache_is_sound_across_mutations() {
        let mut cfg = BuildConfigurationKey::target("k8", "fastbuild");
        let h1 = cfg.checksum();
        assert_eq!(h1, cfg.build_options().checksum());
        assert_eq!(h1, cfg.checksum());

        cfg.user_defines.insert("FOO".to_string(), "1".to_string());
        let h2 = cfg.checksum();
        assert_eq!(h2, cfg.build_options().checksum());
        assert_ne!(h1, h2);

        cfg.user_defines.insert("FOO".to_string(), "2".to_string());
        let h3 = cfg.checksum();
        assert_eq!(h3, cfg.build_options().checksum());
        assert_ne!(h2, h3);

        cfg.is_exec = true;
        let h4 = cfg.checksum();
        assert_eq!(h4, cfg.build_options().checksum());
        assert_ne!(h3, h4);
    }
}
