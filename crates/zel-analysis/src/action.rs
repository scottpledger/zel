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

//! Typed action model produced by analysis (`Action`, `SpawnAction`, `FileWriteAction`,
//! `SymlinkAction`, `TemplateExpansionAction`, `ParameterFileWriteAction`) plus the
//! [`ActionGraph`] that performs action-conflict detection (`ActionConflictException`).
//!
//! The execution phase consumes either this model directly or the legacy flat
//! [`ActionAnalysisMetadata`] through [`Action::lower`].

use crate::{ActionAnalysisMetadata, Artifact};
use std::collections::BTreeMap;
use std::sync::Arc;
use zel_cmdline::Label;
use zel_util::shared_map::{Shared, SharedMap, SharedPool};
use zel_util::Fingerprint;
use zel_vfs::typed_paths::{ExecPath, RootRelativePath};
use zel_vfs::PathFragment;

mod codec;

/// Resource request of a spawn (`resource_set` callback result, `ResourceSet.java`).
#[derive(Debug, Clone, PartialEq)]
pub struct ResourceSet {
    pub memory_mb: f64,
    pub cpu: f64,
    pub local_test_count: i32,
}

// Resource values are finite numbers from Starlark; treat equality as total.
impl Eq for ResourceSet {}

impl Default for ResourceSet {
    /// `ResourceSet.createWithRamCpu(250, 1)` — the Bazel default for spawn actions.
    fn default() -> Self {
        Self {
            memory_mb: 250.0,
            cpu: 1.0,
            local_test_count: 0,
        }
    }
}

/// Parameter-file formats (`ParameterFileType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamFileFormat {
    /// One shell-quoted argument per whitespace-separated token, on one line per arg (`SHELL_QUOTED`).
    Shell,
    /// One raw argument per line (`UNQUOTED`).
    Multiline,
    /// One raw argument per line, flag-style: grouped `--flag=value` args, spilling only `--` args.
    FlagPerLine,
    /// `ParameterFileType.GCC_QUOTED` (`GccParamFileEscaper`).
    GccQuoted,
    /// `ParameterFileType.WINDOWS` (`WindowsParamFileEscaper`).
    Windows,
}

/// `Args.use_param_file` / `set_param_file_format` settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamFileInfo {
    /// Format string for the param-file flag; `%s` is replaced by the param file path
    /// (default `@%s`).
    pub flag_format: String,
    pub format: ParamFileFormat,
    /// Always use a param file even when the command line is short.
    pub use_always: bool,
    /// Number of leading arguments (the executable and fixed flags) left on the command line.
    pub leading_args: usize,
    /// Slice ranges `(start, end)` in `CommandLineArgs.args` recorded by each `Args.add*` call,
    /// used by `ParamFileFormat::FlagPerLine` to join `flag` and `rest` as `flag=rest`.
    pub flag_groups: Vec<(usize, usize)>,
    /// Optional explicit parameter file path (e.g. `<output>.params` for `CppCompileAction`).
    pub explicit_path: Option<String>,
}

impl Default for ParamFileInfo {
    fn default() -> Self {
        Self {
            flag_format: "@%s".to_string(),
            format: ParamFileFormat::Shell,
            use_always: false,
            leading_args: 0,
            flag_groups: Vec::new(),
            explicit_path: None,
        }
    }
}

impl ParamFileInfo {
    /// Applies `flag_per_line` grouping (`first=rest`) to `args[lead..]` using `self.flag_groups`.
    pub fn format_flag_groups(&self, lead: usize, args: &[String]) -> Vec<String> {
        if self.format != ParamFileFormat::FlagPerLine || self.flag_groups.is_empty() {
            return args[lead..].to_vec();
        }
        let mut out = Vec::new();
        let mut cursor = lead;
        for &(start, end) in &self.flag_groups {
            if end <= lead || start >= args.len() {
                continue;
            }
            let s = start.max(lead);
            let e = end.min(args.len());
            while cursor < s {
                out.push(args[cursor].clone());
                cursor += 1;
            }
            if e - s >= 2 && !args[s..e].iter().any(|item| item.contains("\u{1}ZEL_TREE")) {
                if args[s].is_empty() {
                    out.push(args[s + 1..e].join(" "));
                } else {
                    out.push(format!("{}={}", args[s], args[s + 1..e].join(" ")));
                }
            } else {
                out.extend(args[s..e].iter().cloned());
            }
            cursor = e;
        }
        while cursor < args.len() {
            out.push(args[cursor].clone());
            cursor += 1;
        }
        out
    }
}

/// One fully materialised `ctx.actions.args()` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandLineArgs {
    /// Expanded arguments in order (artifacts have been rendered as exec paths).
    pub args: Vec<String>,
    /// Present if `use_param_file()` was called on the Args object. Boxed with `deferred`: most
    /// command-line parts have neither, and an unboxed pair made each part 200 bytes.
    pub param_file: Option<Box<ParamFileInfo>>,
    /// Vector arguments evaluated after the action's inputs become available.
    pub deferred: Option<Box<crate::DeferredArgs>>,
}

/// Arguments and the `(start, end)` ranges of their flag groups.
pub type ExpandedCommandLine = (Vec<String>, Vec<(usize, usize)>);

impl CommandLineArgs {
    /// The arguments with the deferred vectors evaluated, or `None` when there are none or when
    /// evaluating them fails. Tree artifacts are not listed (nothing exists at analysis time), so
    /// they stay as the directory itself, like `aquery` shows them in Bazel.
    pub fn expanded_args(&self, inputs: &[Artifact]) -> Option<ExpandedCommandLine> {
        let deferred = self.deferred.as_ref()?;
        let files: Vec<Artifact> = inputs
            .iter()
            .filter(|i| !i.is_tree_artifact)
            .cloned()
            .collect();
        deferred
            .expand(&files, &|p| {
                Err(format!("no listing of '{p}' at analysis time"))
            })
            .ok()
    }
}

/// Default `--min_param_file_size` (`CoreOptions.minParamFileSize`).
pub const DEFAULT_PARAM_FILE_THRESHOLD: i32 = 32768;

/// Shell-quotes one argument for [`ParamFileFormat::Shell`] (`ShellEscaper.escapeString`).
pub fn shell_escape(s: &str) -> String {
    zel_util::shell_escaper::escape_string(s)
}

/// Quotes one argument for [`ParamFileFormat::GccQuoted`] (`GccParamFileEscaper.escapeString`).
pub fn gcc_escape(s: &str) -> String {
    zel_util::param_escaper::gcc_escape_param(s)
}

/// Quotes one argument for [`ParamFileFormat::Windows`] (`WindowsParamFileEscaper.escapeString`).
pub fn windows_param_escape(s: &str) -> String {
    zel_util::param_escaper::windows_escape_param(s)
}

/// The contents of a `FileWriteAction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileContent {
    /// `ctx.actions.write(output, "text")`
    Literal(String),
    /// Binary payload (e.g. `genquery(compressed_output = True)`).
    Bytes(Vec<u8>),
    /// `ctx.actions.write(output, args)`: arguments rendered into a param file.
    Args {
        args: Vec<String>,
        format: ParamFileFormat,
        flag_groups: Vec<(usize, usize)>,
        deferred: Option<crate::DeferredArgs>,
    },
}

impl FileContent {
    /// Bytes written to disk when no execution-time tree expansion is needed.
    pub fn render(&self) -> Vec<u8> {
        match self {
            FileContent::Literal(s) => s.as_bytes().to_vec(),
            FileContent::Bytes(b) => b.clone(),
            FileContent::Args {
                args,
                format,
                flag_groups,
                ..
            } => {
                let pf = ParamFileInfo {
                    format: *format,
                    flag_groups: flag_groups.clone(),
                    ..Default::default()
                };
                let effective = pf.format_flag_groups(0, args);
                render_param_file(&effective, *format).into_bytes()
            }
        }
    }
}

/// Escapes one argument for [`ParamFileFormat::Windows`] (`WindowsParamFileEscaper.escapeString`).
pub fn windows_escape(s: &str) -> String {
    zel_util::param_escaper::windows_escape_param(s)
}

/// Renders a parameter file body (`ParameterFile.writeContent`).
pub fn render_param_file(args: &[String], format: ParamFileFormat) -> String {
    let mut s = String::new();
    for a in args {
        match format {
            ParamFileFormat::Shell => s.push_str(&shell_escape(a)),
            ParamFileFormat::GccQuoted => s.push_str(&zel_util::param_escaper::gcc_escape_param(a)),
            ParamFileFormat::Windows => {
                s.push_str(&zel_util::param_escaper::windows_escape_param(a))
            }
            ParamFileFormat::Multiline | ParamFileFormat::FlagPerLine => s.push_str(a),
        }
        s.push('\n');
    }
    s
}

/// Kind-specific payload of an [`Action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionKind {
    /// `ctx.actions.run` / `run_shell` (`SpawnAction`).
    Spawn {
        /// Executable (path string; for `run`, the exec path or program name; for `run_shell`,
        /// the shell).
        executable: String,
        /// Arguments following the executable: `ctx.actions.run(arguments=...)` and
        /// `run_shell(command=...)`'s `-c <command>`, in order.
        arguments: Vec<CommandLineArgs>,
        /// `run_shell`'s command string (already part of `arguments`); kept for aquery.
        shell_command: Option<String>,
    },
    /// `ctx.actions.write` (`FileWriteAction` / `ParameterFileWriteAction`).
    FileWrite {
        content: FileContent,
        is_executable: bool,
    },
    /// `ctx.actions.symlink` (`SymlinkAction`): output is a symlink to `target_file` (an
    /// artifact input) or, for `target_path`, an unresolved symlink.
    Symlink {
        target_file: Option<Artifact>,
        target_path: Option<String>,
        is_executable: bool,
    },
    /// `ctx.actions.expand_template` (`TemplateExpansionAction`).
    TemplateExpand {
        template: Artifact,
        /// In dict order (`ImmutableMap` insertion order).
        substitutions: Vec<(String, String)>,
        is_executable: bool,
        /// `computed_substitutions`, applied after plain ones.
        computed_substitutions: Vec<(String, String)>,
    },
    /// `ctx.actions.transform_version_file` / `ctx.actions.transform_info_file`
    /// (`BuildInfoFileWriteAction`).
    BuildInfoTranslate {
        template: Artifact,
        status_file: Artifact,
        is_volatile: bool,
        translator: crate::BuildInfoTranslator,
    },
    /// `ctx.actions.map_directory` (`StarlarkMapActionTemplate`).
    MapDirectory {
        input_directories: Vec<(String, Artifact)>,
        output_directories: Vec<(String, Artifact)>,
        expanded_mnemonic: String,
        expander: crate::MapDirectoryExpanderHandle,
    },
}

/// Target type for `SymlinkAction` (`SymlinkAction.TargetType`) / `UnresolvedSymlinkAction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SymlinkTargetType {
    #[default]
    Unspecified,
    File,
    Directory,
    Executable,
    Fileset,
    Other,
}

/// Opaque per-`Action::new` identity token mirroring Java reference identity
/// (`previousAction == action` in `MapBasedActionGraph.registerAction`) across `Clone` without
/// disturbing structural `PartialEq` on `Action`.
#[derive(Debug, Clone, Copy, Eq)]
struct ActionInstanceId(u64);

impl PartialEq for ActionInstanceId {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl ActionInstanceId {
    fn next() -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

type EnvMap = SharedMap<String, String>;
type NameSet = Shared<std::collections::BTreeSet<String>>;
type ActionEnv = Shared<zel_util::action_env::ActionEnvironment>;

static ENV_MAPS: std::sync::LazyLock<SharedPool<EnvMap>> =
    std::sync::LazyLock::new(SharedPool::default);
static NAME_SETS: std::sync::LazyLock<SharedPool<NameSet>> =
    std::sync::LazyLock::new(SharedPool::default);
static ACTION_ENVS: std::sync::LazyLock<SharedPool<ActionEnv>> =
    std::sync::LazyLock::new(SharedPool::default);

/// The pooled copy of `map`: every action with an equal environment holds the same allocation.
fn pooled_map(map: EnvMap) -> EnvMap {
    ENV_MAPS.intern(map)
}

fn pooled_set(set: NameSet) -> NameSet {
    NAME_SETS.intern(set)
}

/// Drops the pooled environments no action refers to any more. Call it once the analysis state
/// of a finished command has been released, so the pools do not keep it alive.
pub fn purge_shared_pools() {
    crate::action_inputs::clear_flatten_memo();
    ENV_MAPS.purge_unused();
    NAME_SETS.purge_unused();
    ACTION_ENVS.purge_unused();
}

/// A registered action (`ctx.actions.*`). All the common fields live on the struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    instance_id: ActionInstanceId,
    pub owner: Label,
    /// Rule class of the owner (`ActionOwner.getTargetKind`).
    pub owner_kind: String,
    /// Configuration checksum string of the owner (`ActionOwner.getConfigurationChecksum`).
    pub owner_config: String,
    /// The owner is built in a tool (exec) configuration (`ActionOwner.isBuildConfigurationForTool`).
    pub owner_is_tool: bool,
    pub mnemonic: String,
    /// `progress_message` (already `%{label}`/`%{input}`/`%{output}`-substituted).
    pub progress_message: Option<String>,
    pub env: SharedMap<String, String>,
    pub execution_requirements: SharedMap<String, String>,
    /// All inputs, including tools (ordered, de-duplicated by exec path).
    pub inputs: crate::action_inputs::ActionInputs,
    /// Subset of the inputs that are tools (`tools=`/`executable=` of `run`).
    pub tools: Vec<Artifact>,
    pub outputs: Vec<Artifact>,
    pub resource_set: ResourceSet,
    /// `Action.executeUnconditionally()`: the action always runs (never an action-cache hit).
    pub execute_unconditionally: bool,
    pub use_default_shell_env: bool,
    /// The complete environment of the action (`SpawnAction.createActionEnvironment`) once the
    /// configuration is known (`apply_configuration_env`); `None` means just `env`.
    pub action_env: Option<Shared<zel_util::action_env::ActionEnvironment>>,
    /// `toolchain=` / `exec_group=` selecting the execution platform.
    pub exec_group: Option<String>,
    /// Execution platform label for this action (`ActionOwner.getExecutionPlatform`).
    pub exec_platform: Option<String>,
    /// Execution properties from the execution platform / rule (`ActionOwner.getExecProperties`).
    pub exec_properties: SharedMap<String, String>,
    /// Symlink target type (`SymlinkAction.TargetType` / `UnresolvedSymlinkAction`).
    pub symlink_target_type: SymlinkTargetType,
    /// `use_exec_root_for_source` for `actions.symlink`.
    pub use_exec_root_for_source: bool,
    /// True for `actions.do_nothing` (`PseudoAction`): recorded in analysis, no-op on execution.
    pub is_pseudo: bool,
    /// Python sources and transitive dependency sources exposed to extra actions.
    pub python_extra_action: Option<Box<(Vec<Artifact>, Vec<Artifact>)>>,
    /// Runfiles-tree inputs (`input_manifests`): executable -> runfiles manifest artifact.
    pub input_manifests: Vec<Artifact>,
    /// File written by a Starlark `ctx.actions.run` action listing unused inputs (`StarlarkAction.unusedInputsList`).
    pub unused_inputs_list: Option<Artifact>,
    /// Set for `JavaCompileAction`s that run with a reduced classpath.
    pub java_compile: Option<Box<crate::JavaCompileSpec>>,
    /// Inputs of `Action.computeKey` that are not otherwise part of this model (nested sets).
    pub key_info: Option<std::sync::Arc<ActionKeyInfo>>,
    /// Set for `SourceSymlinkManifest` actions so lowering produces a `SourceSymlinkManifestAction`
    /// that resolves unresolved symlinks at execution time.
    pub source_manifest: Option<Box<crate::SourceSymlinkManifestSpec>>,
    /// Maximum command-line length used to decide whether to spill an Args segment.
    pub min_param_file_size: i32,
    pub kind: ActionKind,
}

/// `Package.Metadata` as `RepoMappingManifestAction` fingerprints it: repository name and the
/// fingerprint of the repository mapping of the package's repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkgMeta {
    pub package: String,
    pub repo: String,
    /// Shared by every package of the repository (the mapping can have hundreds of entries).
    pub mapping: zel_util::shared_map::Shared<Vec<(String, String)>>,
}

// Hash only the identifying fields: the mapping is shared and can have hundreds of entries, and
// equal values always agree on `package` and `repo`.
impl std::hash::Hash for PkgMeta {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.package.hash(state);
        self.repo.hash(state);
    }
}

/// Extra `computeKey` inputs of specific action types.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum ActionKeyInfo {
    RepoMapping {
        packages: crate::nested_set::NSet<PkgMeta>,
        /// `(exec path, owner repository name)` of every runfiles artifact.
        runfiles_owner_repos: crate::nested_set::NSet<(String, String)>,
        has_runfiles_symlinks: bool,
        /// `(path, first path segment)` of every root symlink.
        root_symlink_segments: crate::nested_set::NSet<(String, String)>,
        workspace_name: String,
        compact: bool,
    },
    /// `TestRunnerAction.computeKey` (`getKey` inputs that the synthesized spawn does not carry).
    TestRunner(Box<TestRunnerKey>),
}

/// The inputs of `TestRunnerAction.computeKey`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TestRunnerKey {
    pub args: Vec<String>,
    pub test_filter: String,
    pub fail_fast: bool,
    pub run_under: String,
    pub coverage_env: BTreeMap<String, String>,
    /// `(fixed, inherited)` of the rule's `RunEnvironmentInfo` (extra test environment).
    pub extra_env: (BTreeMap<String, String>, Vec<String>),
    pub action_env: (BTreeMap<String, String>, Vec<String>),
    pub test_env: (BTreeMap<String, String>, Vec<String>),
    pub size: String,
    pub timeout_category: String,
    /// `java.time.Duration.toString()` of the effective timeout.
    pub timeout: String,
    pub tags: Vec<String>,
    pub remotable: bool,
    pub shard_num: i32,
    pub total_shards: i32,
    pub run_number: i32,
    pub total_runs: i32,
    pub coverage: bool,
    pub zip_undeclared: bool,
}

/// Propagates execution-relevant `tags` of `rule` onto `exec_info`
/// (`TargetUtils.getExecutionInfo` when `--incompatible_allow_tags_propagation` is enabled).
pub fn propagate_rule_tags(
    rule: &zel_packages::RuleInstance,
    exec_info: &mut BTreeMap<String, String>,
) {
    let Some(zel_packages::attr::AttrValue::StrList(tags)) = rule.attr_or_default("tags") else {
        return;
    };
    for t in tags {
        if t.starts_with("requires-")
            || t.starts_with("cpu:")
            || t.starts_with("resources:")
            || t.starts_with("gpu:")
            || matches!(
                t.as_str(),
                "no-sandbox"
                    | "no-cache"
                    | "no-remote"
                    | "no-remote-cache"
                    | "no-remote-exec"
                    | "no-remote-imageless-invocation"
                    | "no-local"
                    | "local"
                    | "block-network"
                    | "requires-network"
                    | "supports-workers"
                    | "supports-multiplex-workers"
                    | "supports-worker-cancellation"
                    | "supports-graceful-termination"
                    | "supports-path-mapping"
            )
        {
            exec_info.entry(t).or_default();
        }
    }
}

/// Applies `--modify_execution_info` regex modifiers (`ExecutionRequirementsModifier`) to `reqs`.
pub fn apply_modify_execution_info_to_map(
    cfg: &crate::BuildConfigurationKey,
    mnemonic: &str,
    reqs: &mut BTreeMap<String, String>,
) {
    let bo = cfg.build_options_arc();
    let entries: Vec<String> = match bo.get("modify_execution_info") {
        Some(crate::build_options::ConfigValue::List(vs)) => vs.clone(),
        Some(crate::build_options::ConfigValue::Scalar(s)) if !s.is_empty() => vec![s.clone()],
        _ => cfg
            .options
            .get("modify_execution_info")
            .filter(|s| !s.is_empty())
            .cloned()
            .into_iter()
            .collect(),
    };
    if entries.is_empty() {
        return;
    }
    let additive = cfg.bool_option("incompatible_modify_execution_info_additive", true);
    let active_entries: &[String] = if additive {
        entries.as_slice()
    } else {
        &entries[entries.len() - 1..]
    };
    for entry in active_entries {
        let raw = entry
            .strip_prefix("ExecutionInfoModifier{option=")
            .and_then(|s| s.split_once(", expressions=[").map(|(opt, _)| opt))
            .unwrap_or(entry.as_str());
        let mut current_matches = false;
        for part in raw.split(',').filter(|s| !s.is_empty()) {
            let bytes = part.as_bytes();
            let mut eq_idx: Option<usize> = None;
            for i in (1..bytes.len().saturating_sub(2)).rev() {
                if bytes[i] == b'='
                    && (bytes[i + 1] == b'+' || bytes[i + 1] == b'-')
                    && i + 2 < bytes.len()
                {
                    eq_idx = Some(i);
                    break;
                }
            }
            if let Some(i) = eq_idx {
                let pat = &part[..i];
                let spec_item = &part[i + 1..];
                current_matches =
                    zel_util::java_regex::Regex::new(pat).is_ok_and(|re| re.full_match(mnemonic));
                if current_matches {
                    apply_exec_info_spec_item(spec_item, reqs);
                }
            } else if let Some((pat, spec_item)) = part.split_once('=') {
                current_matches =
                    zel_util::java_regex::Regex::new(pat).is_ok_and(|re| re.full_match(mnemonic));
                if current_matches {
                    apply_exec_info_spec_item(spec_item, reqs);
                }
            } else if current_matches {
                apply_exec_info_spec_item(part, reqs);
            }
        }
    }
}

fn apply_exec_info_spec_item(item: &str, reqs: &mut BTreeMap<String, String>) {
    if let Some(rem) = item.strip_prefix('-') {
        reqs.remove(rem);
    } else {
        let body = item.strip_prefix('+').unwrap_or(item);
        match body.split_once(':') {
            Some((k, v)) => {
                reqs.insert(k.to_string(), v.to_string());
            }
            None => {
                reqs.insert(body.to_string(), String::new());
            }
        }
    }
}

type LoweredParamFile = (usize, String, Vec<u8>, crate::ParamFileWriteSpec);

impl Action {
    /// Starts an action with defaults for everything except `owner`, `mnemonic`, and `kind`.
    pub fn new(owner: Label, mnemonic: &str, kind: ActionKind) -> Self {
        Self {
            instance_id: ActionInstanceId::next(),
            owner,
            owner_kind: String::new(),
            owner_config: String::new(),
            owner_is_tool: false,
            mnemonic: mnemonic.to_string(),
            progress_message: None,
            env: BTreeMap::new().into(),
            execution_requirements: BTreeMap::new().into(),
            inputs: crate::action_inputs::ActionInputs::new(),
            tools: Vec::new(),
            outputs: Vec::new(),
            resource_set: ResourceSet::default(),
            execute_unconditionally: false,
            use_default_shell_env: false,
            action_env: None,
            exec_group: None,
            exec_platform: None,
            exec_properties: BTreeMap::new().into(),
            symlink_target_type: SymlinkTargetType::Unspecified,
            use_exec_root_for_source: false,
            is_pseudo: false,
            python_extra_action: None,
            input_manifests: Vec::new(),
            unused_inputs_list: None,
            java_compile: None,
            key_info: None,
            source_manifest: None,
            min_param_file_size: DEFAULT_PARAM_FILE_THRESHOLD,
            kind,
        }
    }

    /// Applies `--modify_execution_info` regex rules (`ExecutionRequirementsModifier`) to `reqs`.
    pub fn apply_modify_execution_info(&mut self, cfg: &crate::BuildConfigurationKey) {
        apply_modify_execution_info_to_map(cfg, &self.mnemonic, &mut self.execution_requirements);
    }

    /// Computes the action's environment from the configuration of its owner
    /// (`SpawnAction.createActionEnvironment`): with `use_default_shell_env` the configuration's
    /// action environment (`--action_env`, or `--host_action_env` in exec configurations, plus the
    /// strict/default `PATH`) with `env` laid over it, otherwise only `env`.
    pub fn apply_configuration_env(&mut self, cfg: &crate::BuildConfigurationKey) {
        if !matches!(
            self.kind,
            ActionKind::Spawn { .. } | ActionKind::MapDirectory { .. }
        ) {
            return;
        }
        self.min_param_file_size = cfg
            .option_str("min_param_file_size")
            .expect("min_param_file_size has a default")
            .parse()
            .expect("min_param_file_size is a validated integer");
        self.action_env = Some(Shared::new(
            zel_util::action_env::create_spawn_action_environment(
                &cfg.action_environment(),
                self.use_default_shell_env,
                &self.env,
            ),
        ));
        self.apply_modify_execution_info(cfg);
    }

    /// Replaces the environment maps with the pooled copy equal to them, so the thousands of
    /// actions of a build that share one environment hold one allocation between them. Call it
    /// once the action is complete.
    pub fn share_environment(&mut self) {
        self.env = pooled_map(std::mem::take(&mut self.env));
        self.execution_requirements = pooled_map(std::mem::take(&mut self.execution_requirements));
        self.exec_properties = pooled_map(std::mem::take(&mut self.exec_properties));
        if let Some(e) = self.action_env.take() {
            self.action_env = Some(ACTION_ENVS.intern(e));
        }
    }

    pub fn primary_output(&self) -> Option<&Artifact> {
        self.outputs.first()
    }

    pub fn primary_input(&self) -> Option<Artifact> {
        self.inputs.first()
    }

    /// Whether `self` and `other` originate from the same `Action::new` registration
    /// (`previousAction == action` in `MapBasedActionGraph.registerAction`).
    /// Identity of this action instance (equal for clones of one registered action).
    pub fn instance_key(&self) -> u64 {
        self.instance_id.0
    }

    pub fn same_instance(&self, other: &Action) -> bool {
        self.instance_id.0 == other.instance_id.0
    }

    /// Whether this action may be shared (`AbstractAction.isShareable` / `StarlarkAction.EnhancedStarlarkAction.isShareable`).
    pub fn is_shareable(&self) -> bool {
        self.unused_inputs_list.is_none()
    }

    /// Whether two such actions generating the same output may coexist
    /// (`Actions.canBeShared`): same mnemonic, same key, equal inputs/outputs ignoring owner.
    pub fn can_be_shared(&self, other: &Action) -> bool {
        self.is_shareable()
            && other.is_shareable()
            && self.mnemonic == other.mnemonic
            && self.key() == other.key()
            && same_artifacts_without_owner(&self.inputs.to_vec(), &other.inputs.to_vec())
            && same_artifacts_without_owner(&self.outputs, &other.outputs)
    }

    /// `Action.getKey`: fingerprint over everything affecting the action's behaviour.
    pub fn key(&self) -> String {
        self.key_with_deferred(&mut |d| d.fingerprint())
    }

    /// [`key`](Self::key) with `deferred_fingerprint` standing in for what the deferred
    /// arguments contribute (their content by default).
    pub fn key_with_deferred(
        &self,
        deferred_fingerprint: &mut dyn FnMut(&crate::args::DeferredArgs) -> String,
    ) -> String {
        let mut fp = Fingerprint::new();
        if self.is_pseudo {
            fp.add_str("PseudoAction")
                .add_str(&self.mnemonic)
                .add_str(&format!("empty action {}", self.owner.canonical_form()));
            for inp in &self.inputs {
                fp.add_str(inp.exec_path.path_string());
            }
            return fp.hex_digest_and_reset();
        }
        fp.add_str(&self.mnemonic);
        match &self.kind {
            ActionKind::Spawn {
                executable,
                arguments,
                shell_command,
            } => {
                fp.add_str("Spawn").add_str(executable);
                fp.add_i32(self.min_param_file_size);
                for a in arguments {
                    if let Some(deferred) = &a.deferred {
                        fp.add_str(&deferred_fingerprint(deferred));
                    }
                    match &a.param_file {
                        Some(p) if p.format == ParamFileFormat::FlagPerLine => {
                            let lead = p.leading_args.min(a.args.len());
                            fp.add_strings(a.args[..lead].iter());
                            let grouped = p.format_flag_groups(lead, &a.args);
                            fp.add_strings(grouped.iter());
                        }
                        _ => {
                            fp.add_strings(a.args.iter());
                        }
                    }
                    if let Some(p) = &a.param_file {
                        let fmt_tag = match p.format {
                            ParamFileFormat::Shell => "SHELL_QUOTED",
                            ParamFileFormat::GccQuoted => "GCC_QUOTED",
                            ParamFileFormat::Windows => "WINDOWS",
                            ParamFileFormat::Multiline => "UNQUOTED",
                            ParamFileFormat::FlagPerLine => "FLAG_PER_LINE",
                        };
                        fp.add_str(&p.flag_format)
                            .add_str(fmt_tag)
                            .add_bool(p.use_always);
                        if p.format == ParamFileFormat::FlagPerLine && !p.flag_groups.is_empty() {
                            fp.add_i32(p.flag_groups.len() as i32);
                            for &(s, e) in &p.flag_groups {
                                fp.add_i32(s as i32).add_i32(e as i32);
                            }
                        }
                    }
                }
                fp.add_str(shell_command.as_deref().unwrap_or(""));
                if let Some(ep) = &self.exec_platform {
                    fp.add_str(ep);
                }
                for (k, v) in &self.exec_properties {
                    fp.add_str(k).add_str(v);
                }
                if let Some(u) = &self.unused_inputs_list {
                    fp.add_str("unused_inputs_list")
                        .add_str(u.exec_path.path_string());
                }
            }
            ActionKind::FileWrite {
                content,
                is_executable,
            } => {
                fp.add_str("332877c7-ca9f-4731-b387-54f620408522")
                    .add_bool(*is_executable)
                    .add_bytes(&content.render());
                if let FileContent::Args {
                    format,
                    flag_groups,
                    deferred,
                    ..
                } = content
                {
                    if let Some(deferred) = deferred {
                        fp.add_str(&deferred_fingerprint(deferred));
                    }
                    if *format == ParamFileFormat::FlagPerLine && !flag_groups.is_empty() {
                        fp.add_i32(flag_groups.len() as i32);
                        for &(s, e) in flag_groups {
                            fp.add_i32(s as i32).add_i32(e as i32);
                        }
                    }
                }
            }
            ActionKind::Symlink {
                target_file,
                target_path,
                is_executable,
            } => {
                let tt = match self.symlink_target_type {
                    SymlinkTargetType::Unspecified => "UNSPECIFIED",
                    SymlinkTargetType::File => "FILE",
                    SymlinkTargetType::Directory => "DIRECTORY",
                    SymlinkTargetType::Executable => "EXECUTABLE",
                    SymlinkTargetType::Fileset => "FILESET",
                    SymlinkTargetType::Other => "OTHER",
                };
                fp.add_str("Symlink")
                    .add_str(tt)
                    .add_bool(self.use_exec_root_for_source)
                    .add_str(
                        target_file
                            .as_ref()
                            .map(|a| a.exec_path.path_string())
                            .unwrap_or(""),
                    )
                    .add_str(target_path.as_deref().unwrap_or(""))
                    .add_bool(*is_executable);
            }
            ActionKind::TemplateExpand {
                template,
                substitutions,
                is_executable,
                computed_substitutions,
            } => {
                fp.add_str("TemplateExpand")
                    .add_str(template.exec_path.path_string())
                    .add_bool(*is_executable);
                for (k, v) in substitutions {
                    fp.add_str(k).add_str(v);
                }
                for (k, v) in computed_substitutions {
                    fp.add_str(k).add_str(v);
                }
            }
            ActionKind::BuildInfoTranslate {
                template,
                status_file,
                is_volatile,
                translator,
            } => {
                fp.add_str("TranslateBuildInfo")
                    .add_str(template.exec_path.path_string())
                    .add_str(status_file.exec_path.path_string())
                    .add_bool(*is_volatile)
                    .add_str(&translator.key);
            }
            ActionKind::MapDirectory {
                input_directories,
                output_directories,
                expanded_mnemonic,
                expander,
            } => {
                fp.add_str("StarlarkMapActionTemplate")
                    .add_str(expanded_mnemonic)
                    .add_str(&expander.0.key_fingerprint());
                fp.add_u64(input_directories.len() as u64);
                for (k, a) in input_directories {
                    fp.add_str(k).add_str(a.exec_path.path_string());
                }
                fp.add_u64(output_directories.len() as u64);
                for (k, a) in output_directories {
                    fp.add_str(k).add_str(a.exec_path.path_string());
                }
            }
        }
        for (k, v) in &self.env {
            fp.add_str(k).add_str(v);
        }
        if let Some(e) = &self.action_env {
            // `ActionEnvironment.addTo`: fixed values, inherited names and unset names.
            e.add_to(&mut fp);
        }
        for (k, v) in &self.execution_requirements {
            fp.add_str(k).add_str(v);
        }
        fp.add_bool(self.use_default_shell_env);
        for o in &self.outputs {
            fp.add_str(o.exec_path.path_string());
        }
        if let Some(info) = &self.key_info {
            match info.as_ref() {
                ActionKeyInfo::RepoMapping {
                    packages,
                    runfiles_owner_repos,
                    has_runfiles_symlinks,
                    root_symlink_segments,
                    workspace_name,
                    compact,
                } => {
                    fp.add_str("RepoMapping")
                        .add_str(workspace_name)
                        .add_bool(*has_runfiles_symlinks)
                        .add_bool(*compact);
                    for p in packages.to_vec() {
                        fp.add_str(&p.package).add_str(&p.repo);
                        for (k, v) in p.mapping.iter() {
                            fp.add_str(k).add_str(v);
                        }
                    }
                    for (ep, r) in runfiles_owner_repos.to_vec() {
                        fp.add_str(&ep).add_str(&r);
                    }
                    for (p, seg) in root_symlink_segments.to_vec() {
                        fp.add_str(&p).add_str(&seg);
                    }
                }
                ActionKeyInfo::TestRunner(tr) => {
                    fp.add_str("TestRunner")
                        .add_strings(tr.args.iter())
                        .add_str(&tr.test_filter)
                        .add_bool(tr.fail_fast)
                        .add_str(&tr.run_under)
                        .add_str(&tr.size)
                        .add_str(&tr.timeout_category)
                        .add_str(&tr.timeout)
                        .add_strings(tr.tags.iter())
                        .add_bool(tr.remotable)
                        .add_i32(tr.shard_num)
                        .add_i32(tr.total_shards)
                        .add_i32(tr.run_number)
                        .add_i32(tr.total_runs)
                        .add_bool(tr.coverage)
                        .add_bool(tr.zip_undeclared);
                    for (k, v) in &tr.coverage_env {
                        fp.add_str(k).add_str(v);
                    }
                    for (k, v) in &tr.extra_env.0 {
                        fp.add_str(k).add_str(v);
                    }
                    fp.add_strings(tr.extra_env.1.iter());
                    for (k, v) in &tr.action_env.0 {
                        fp.add_str(k).add_str(v);
                    }
                    fp.add_strings(tr.action_env.1.iter());
                    for (k, v) in &tr.test_env.0 {
                        fp.add_str(k).add_str(v);
                    }
                    fp.add_strings(tr.test_env.1.iter());
                }
            }
        }
        fp.hex_digest_and_reset()
    }

    /// Full command line (`executable` followed by arguments), with param files folded in
    /// according to `ParamFileInfo`; the second element lists `(param file exec path, body)`
    /// pairs that must be written before the spawn runs.
    pub fn command_line(&self) -> (Vec<String>, Vec<(String, Vec<u8>)>) {
        let (argv, params) = self.command_line_with_specs();
        (
            argv,
            params
                .into_iter()
                .map(|(_, path, body, _)| (path, body))
                .collect(),
        )
    }

    /// Resolve deferred argument vectors and tree artifacts after the inputs have been produced.
    pub fn expand_command_line(
        &self,
        list_dir: &dyn Fn(&str) -> Result<Vec<String>, String>,
    ) -> Result<Self, String> {
        let mut action = self.clone();
        if let ActionKind::Spawn { arguments, .. } = &mut action.kind {
            for arg in arguments {
                let (args, groups) = if let Some(deferred) = arg.deferred.take() {
                    deferred.expand(&self.inputs.to_vec(), list_dir)?
                } else if let Some(pf) = &arg.param_file {
                    let mut expanded = Vec::new();
                    let mut groups = Vec::new();
                    let mut cursor = 0;
                    for &(start, end) in &pf.flag_groups {
                        expanded.extend(crate::expand_tree_artifact_args(
                            &arg.args[cursor..start],
                            list_dir,
                        )?);
                        let new_start = expanded.len();
                        expanded.extend(crate::expand_tree_artifact_args(
                            &arg.args[start..end],
                            list_dir,
                        )?);
                        groups.push((new_start, expanded.len()));
                        cursor = end;
                    }
                    expanded.extend(crate::expand_tree_artifact_args(
                        &arg.args[cursor..],
                        list_dir,
                    )?);
                    (expanded, groups)
                } else {
                    (
                        crate::expand_tree_artifact_args(&arg.args, list_dir)?,
                        Vec::new(),
                    )
                };
                arg.args = args;
                if let Some(pf) = &mut arg.param_file {
                    pf.flag_groups = groups;
                }
            }
        }
        Ok(action)
    }

    fn command_line_with_specs(&self) -> (Vec<String>, Vec<LoweredParamFile>) {
        let mut argv = Vec::new();
        let mut params = Vec::new();
        let ActionKind::Spawn {
            executable,
            arguments,
            shell_command,
        } = &self.kind
        else {
            return (argv, params);
        };
        argv.push(executable.clone());
        let primary = self
            .outputs
            .first()
            .map(|o| o.exec_path.path_string().to_string())
            .unwrap_or_default();
        let mut spilled_idx = 0usize;
        // `CommandLines.expand` reserves 512 characters for each command-line part.
        let parts = arguments.len() + usize::from(shell_command.is_none());
        let conservative_limit = i64::from(self.min_param_file_size) - parts as i64 * 512;
        for (i, a) in arguments.iter().enumerate() {
            match &a.param_file {
                Some(pf) => {
                    let lead = pf.leading_args.min(a.args.len());
                    let grouped = pf.format_flag_groups(lead, &a.args);
                    let total: usize = argv
                        .iter()
                        .chain(a.args[..lead].iter())
                        .chain(grouped.iter())
                        .map(|s| s.encode_utf16().count() + 1)
                        .sum();
                    if pf.use_always || total as i64 > conservative_limit {
                        argv.extend(a.args[..lead].iter().cloned());
                        let path = match &pf.explicit_path {
                            Some(ep) => ep.clone(),
                            None => {
                                let p = format!("{primary}-{spilled_idx}.params");
                                spilled_idx += 1;
                                p
                            }
                        };
                        let formatted = crate::args::format_arg(&pf.flag_format, &path)
                            .unwrap_or_else(|_| pf.flag_format.replace("%s", &path));
                        argv.push(formatted);
                        if pf.format == ParamFileFormat::FlagPerLine {
                            // `CommandLines.expand` + `ParameterFile.{flagsOnly,nonFlags}`:
                            // `--`-prefixed lines go to the param file and non-`--` lines stay on
                            // `argv` in order. Slices containing deferred tree-artifact markers are
                            // routed to both `ParamFileWriteSpec` (`flags_only: true`) and a
                            // complementary `nonFlags` wrapper on `argv` so post-expansion strings
                            // are partitioned 1-for-1 at execution time without dropping values.
                            if !pf.flag_groups.is_empty() {
                                let mut raw_flag_args: Vec<String> = Vec::new();
                                let mut spec_groups: Vec<(usize, usize)> = Vec::new();
                                let mut static_flags: Vec<String> = Vec::new();
                                let mut cursor = lead;
                                let mut push_slice = |s: usize, e: usize| {
                                    let slice = &a.args[s..e];
                                    if slice.is_empty() {
                                        return;
                                    }
                                    if slice.iter().any(|x| x.contains("\u{1}ZEL_TREE")) {
                                        let ns = raw_flag_args.len();
                                        raw_flag_args.extend_from_slice(slice);
                                        spec_groups.push((ns, raw_flag_args.len()));
                                        argv.push(crate::args::TREE_NONFLAGS_GROUP_START.into());
                                        argv.extend_from_slice(slice);
                                        argv.push(crate::args::TREE_NONFLAGS_END.into());
                                    } else {
                                        let mut collapsed = Vec::with_capacity(1);
                                        crate::args::collapse_flag_per_line_group(
                                            slice.to_vec(),
                                            &mut collapsed,
                                        );
                                        for line in collapsed {
                                            if line.starts_with("--") {
                                                let ns = raw_flag_args.len();
                                                raw_flag_args.push(line.clone());
                                                spec_groups.push((ns, ns + 1));
                                                static_flags.push(line);
                                            } else {
                                                argv.push(line);
                                            }
                                        }
                                    }
                                };
                                for &(start, end) in &pf.flag_groups {
                                    if end <= lead || start >= a.args.len() {
                                        continue;
                                    }
                                    let s = start.max(lead);
                                    let e = end.min(a.args.len());
                                    while cursor < s {
                                        push_slice(cursor, cursor + 1);
                                        cursor += 1;
                                    }
                                    push_slice(s, e);
                                    cursor = e;
                                }
                                while cursor < a.args.len() {
                                    push_slice(cursor, cursor + 1);
                                    cursor += 1;
                                }
                                let body = render_param_file(&static_flags, pf.format).into_bytes();
                                params.push((
                                    i,
                                    path,
                                    body,
                                    crate::ParamFileWriteSpec {
                                        args: raw_flag_args,
                                        format: pf.format,
                                        flag_groups: spec_groups,
                                        flags_only: true,
                                        deferred: None,
                                    },
                                ));
                            } else {
                                let tail = &a.args[lead..];
                                let mut raw_flag_args = Vec::new();
                                let mut static_flags = Vec::new();
                                let mut idx = 0usize;
                                while idx < tail.len() {
                                    let item = &tail[idx];
                                    if item.starts_with(crate::args::TREE_HEAD_MARKER)
                                        || item.starts_with(crate::TREE_MARKER)
                                    {
                                        let seq_start = idx;
                                        if item.starts_with(crate::args::TREE_HEAD_MARKER) {
                                            idx += 1;
                                        }
                                        while idx < tail.len()
                                            && tail[idx].starts_with(crate::TREE_MARKER)
                                        {
                                            idx += 1;
                                        }
                                        if idx < tail.len()
                                            && tail[idx].starts_with(crate::args::TREE_TAIL_MARKER)
                                        {
                                            idx += 1;
                                        }
                                        let seq = &tail[seq_start..idx];
                                        raw_flag_args.extend_from_slice(seq);
                                        argv.push(crate::args::TREE_NONFLAGS_START.into());
                                        argv.extend_from_slice(seq);
                                        argv.push(crate::args::TREE_NONFLAGS_END.into());
                                    } else if let Some(rest) =
                                        item.strip_prefix(crate::args::TREE_TAIL_MARKER)
                                    {
                                        if rest.starts_with("--") {
                                            raw_flag_args.push(rest.to_string());
                                            static_flags.push(rest.to_string());
                                        } else {
                                            argv.push(rest.to_string());
                                        }
                                        idx += 1;
                                    } else {
                                        if item.starts_with("--") {
                                            raw_flag_args.push(item.clone());
                                            static_flags.push(item.clone());
                                        } else {
                                            argv.push(item.clone());
                                        }
                                        idx += 1;
                                    }
                                }
                                let body = render_param_file(&static_flags, pf.format).into_bytes();
                                params.push((
                                    i,
                                    path,
                                    body,
                                    crate::ParamFileWriteSpec {
                                        args: raw_flag_args,
                                        format: pf.format,
                                        flag_groups: Vec::new(),
                                        flags_only: true,
                                        deferred: None,
                                    },
                                ));
                            }
                        } else {
                            let raw_spilled = a.args[lead..].to_vec();
                            let body = render_param_file(&grouped, pf.format).into_bytes();
                            params.push((
                                i,
                                path,
                                body,
                                crate::ParamFileWriteSpec {
                                    args: raw_spilled,
                                    format: pf.format,
                                    flag_groups: Vec::new(),
                                    flags_only: false,
                                    deferred: None,
                                },
                            ));
                        }
                    } else {
                        argv.extend(a.args.iter().cloned());
                    }
                }
                None => argv.extend(a.args.iter().cloned()),
            }
        }
        (argv, params)
    }

    /// `CommandLines.allArguments`: the executable and every argument, *including* the ones that
    /// go into param files (what `aquery` reports as the command line).
    pub fn all_arguments(&self) -> Vec<String> {
        let ActionKind::Spawn {
            executable,
            arguments,
            ..
        } = &self.kind
        else {
            return Vec::new();
        };
        let mut argv = vec![executable.clone()];
        for a in arguments {
            argv.extend(a.args.iter().cloned());
        }
        argv
    }

    /// `all_arguments` as `aquery` reports it: the vector arguments whose `map_each`/`format`
    /// evaluation is deferred to execution are expanded too. An argument that needs the contents
    /// that cannot be evaluated keeps its unexpanded form.
    pub fn all_arguments_expanded(&self) -> Vec<String> {
        let ActionKind::Spawn {
            executable,
            arguments,
            ..
        } = &self.kind
        else {
            return Vec::new();
        };
        let mut argv = vec![executable.clone()];
        for a in arguments {
            match a.expanded_args(&self.inputs.to_vec()) {
                Some((args, _)) => argv.extend(args),
                None => argv.extend(a.args.iter().cloned()),
            }
        }
        argv
    }

    /// Lowers to the flat model consumed by the existing executor. Param files become extra
    /// `FileWriteAction`s listed *before* the action that uses them (and as its inputs).
    pub fn lower(&self) -> Vec<ActionAnalysisMetadata> {
        let mut out = Vec::new();
        if self.is_pseudo {
            return out;
        }
        match &self.kind {
            ActionKind::Spawn { .. } => {
                let deferred = match &self.kind {
                    ActionKind::Spawn { arguments, .. } => arguments.iter().any(|a| {
                        a.deferred.is_some() || a.args.iter().any(|s| s.contains("\u{1}ZEL_TREE"))
                    }),
                    _ => false,
                };
                let (argv, params) = if deferred {
                    (self.all_arguments(), Vec::new())
                } else {
                    self.command_line_with_specs()
                };
                let mut inputs = self.inputs.clone();
                // Flattening the inputs is only worth it when a param file lists tree artifacts.
                let mut tree_inputs: Option<Vec<Artifact>> = None;
                let mut java_compile = self.java_compile.clone();
                for (arg_idx, path, body, spec) in params {
                    // The classpath param file of a reduced-classpath Java compile is written by
                    // the executor (its content depends on `.jdeps` files read at execution time).
                    if let Some(jc) = java_compile.as_mut() {
                        if arg_idx == jc.classpath_arg_index {
                            jc.classpath_params_path = path;
                            continue;
                        }
                    }
                    let art = Artifact::from(crate::ArtifactData {
                        is_source: false,
                        is_tree_artifact: false,
                        root: crate::ArtifactRoot::Bin,
                        is_unresolved_symlink: false,
                        is_constant_metadata: false,
                        exec_path: ExecPath::from_fragment(PathFragment::create(&path)),
                        root_relative_path: RootRelativePath::from_fragment(PathFragment::create(
                            path.strip_prefix(&format!(
                                "{}/",
                                self.outputs
                                    .first()
                                    .map(super::Artifact::root_path)
                                    .unwrap_or_default()
                            ))
                            .unwrap_or(&path),
                        )),
                        owner_label: self.owner.clone(),
                    });
                    let param_inputs = if spec.has_tree_artifacts() {
                        tree_inputs
                            .get_or_insert_with(|| {
                                self.inputs.iter().filter(|a| a.is_tree_artifact).collect()
                            })
                            .clone()
                    } else {
                        Vec::new()
                    };
                    out.push(ActionAnalysisMetadata::FileWriteAction {
                        owner: self.owner.clone(),
                        output: art.clone(),
                        content: body,
                        is_executable: false,
                        inputs: param_inputs,
                        param_file_spec: Some(spec),
                    });
                    inputs.push(art);
                }
                let execution_info = if self.exec_properties.is_empty() {
                    // The common case: nothing to merge, so the pooled map is shared as is.
                    self.execution_requirements.clone()
                } else {
                    let mut merged = (*self.execution_requirements).clone();
                    for (k, v) in &self.exec_properties {
                        merged
                            .entry(format!("exec-property:{k}"))
                            .or_insert_with(|| v.clone());
                    }
                    pooled_map(merged.into())
                };
                out.push(ActionAnalysisMetadata::SpawnAction {
                    execution_platform: self.exec_platform.clone(),
                    owner: self.owner.clone(),
                    mnemonic: self.mnemonic.clone(),
                    progress_message: self.progress_message.clone().unwrap_or_else(|| {
                        if self.mnemonic == "Genrule" {
                            format!("Executing genrule {}", self.owner)
                        } else {
                            // `SpawnAction.getProgressMessage` default: `<mnemonic> <primary output>`.
                            match self.outputs.first() {
                                Some(o) => format!("{} {}", self.mnemonic, o.exec_path),
                                None => format!("{} {}", self.mnemonic, self.owner),
                            }
                        }
                    }),
                    argv,
                    env: match &self.action_env {
                        Some(e) => pooled_map(e.fixed_env().clone().into()),
                        None => self.env.clone(),
                    },
                    inherited_env: pooled_set(
                        self.action_env
                            .as_ref()
                            .map(|e| e.inherited_env().clone())
                            .unwrap_or_default()
                            .into(),
                    ),
                    unset_env: pooled_set(
                        self.action_env
                            .as_ref()
                            .map(|e| e.unset_env().clone())
                            .unwrap_or_default()
                            .into(),
                    ),
                    inputs,
                    outputs: self.outputs.clone(),
                    execution_info,
                    tools: self.tools.clone(),
                    unused_inputs_list: self.unused_inputs_list.clone(),
                    java_compile,
                    deferred_command_line: deferred.then(|| Box::new(self.clone())),
                    resource_set: self.resource_set.clone(),
                    execute_unconditionally: self.execute_unconditionally,
                    owner_is_tool: self.owner_is_tool,
                });
            }
            ActionKind::FileWrite {
                content,
                is_executable,
            } => {
                if let Some(output) = self.outputs.first() {
                    if let Some(spec) = &self.source_manifest {
                        out.push(ActionAnalysisMetadata::SourceSymlinkManifestAction {
                            owner: self.owner.clone(),
                            output: output.clone(),
                            spec: (**spec).clone(),
                            inputs: self.inputs.to_vec(),
                        });
                    } else {
                        let param_file_spec = match content {
                            FileContent::Args {
                                args,
                                format,
                                flag_groups,
                                deferred,
                            } => Some(crate::ParamFileWriteSpec {
                                args: args.clone(),
                                format: *format,
                                flag_groups: flag_groups.clone(),
                                flags_only: false,
                                deferred: deferred.clone(),
                            }),
                            FileContent::Literal(_) | FileContent::Bytes(_) => None,
                        };
                        out.push(ActionAnalysisMetadata::FileWriteAction {
                            owner: self.owner.clone(),
                            output: output.clone(),
                            content: content.render(),
                            is_executable: *is_executable,
                            inputs: self.inputs.to_vec(),
                            param_file_spec,
                        });
                    }
                }
            }
            ActionKind::Symlink {
                target_file,
                target_path,
                is_executable,
            } => {
                if let Some(output) = self.outputs.first() {
                    let input_path = match (target_file, target_path) {
                        (Some(f), _) => f.exec_path.clone().into_fragment(),
                        (None, Some(p)) => PathFragment::create(p),
                        (None, None) => PathFragment::empty(),
                    };
                    out.push(ActionAnalysisMetadata::SymlinkAction {
                        owner: self.owner.clone(),
                        input_path,
                        output: output.clone(),
                        is_executable: *is_executable,
                        progress_message: self.progress_message.clone(),
                        target_type: self.symlink_target_type,
                    });
                }
            }
            ActionKind::TemplateExpand {
                template,
                substitutions,
                is_executable,
                computed_substitutions,
            } => {
                if let Some(output) = self.outputs.first() {
                    let mut subs: Vec<(String, String)> = substitutions.clone();
                    subs.extend(computed_substitutions.iter().cloned());
                    out.push(ActionAnalysisMetadata::TemplateExpansionAction {
                        owner: self.owner.clone(),
                        template: template.clone(),
                        output: output.clone(),
                        substitutions: subs,
                        is_executable: *is_executable,
                    });
                }
            }
            ActionKind::BuildInfoTranslate {
                template,
                status_file,
                is_volatile,
                translator,
            } => {
                if let Some(output) = self.outputs.first() {
                    out.push(ActionAnalysisMetadata::BuildInfoTranslateAction {
                        owner: self.owner.clone(),
                        template: template.clone(),
                        status_file: status_file.clone(),
                        output: output.clone(),
                        is_volatile: *is_volatile,
                        translator: translator.clone(),
                    });
                }
            }
            ActionKind::MapDirectory {
                input_directories,
                output_directories,
                expanded_mnemonic,
                expander,
            } => {
                out.push(ActionAnalysisMetadata::MapDirectoryAction(Box::new(
                    crate::MapDirectorySpec {
                        owner: self.owner.clone(),
                        input_directories: input_directories.clone(),
                        output_directories: output_directories.clone(),
                        inputs: self.inputs.to_vec(),
                        outputs: self.outputs.clone(),
                        tools: self.tools.clone(),
                        env: self
                            .action_env
                            .as_ref()
                            .map(|e| e.fixed_env().clone())
                            .unwrap_or_else(|| (*self.env).clone()),
                        inherited_env: self
                            .action_env
                            .as_ref()
                            .map(|e| e.inherited_env().clone())
                            .unwrap_or_default(),
                        unset_env: self
                            .action_env
                            .as_ref()
                            .map(|e| e.unset_env().clone())
                            .unwrap_or_default(),
                        execution_info: (*self.execution_requirements).clone(),
                        expanded_mnemonic: expanded_mnemonic.clone(),
                        expander: expander.0.clone(),
                    },
                )));
            }
        }
        out
    }
}

fn same_artifacts_without_owner(a: &[Artifact], b: &[Artifact]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.equals_without_owner(y))
}

/// `Actions.escapedPath`: escapes `_`, `/`, `\`, `:`, `@` for use as a filename.
pub fn escaped_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '_' => out.push_str("_U"),
            '/' => out.push_str("_S"),
            '\\' => out.push_str("_B"),
            ':' => out.push_str("_C"),
            '@' => out.push_str("_A"),
            _ => out.push(c),
        }
    }
    out
}

/// `Actions.isRunfilesArtifactPair`: exempts a `.runfiles` tree paired with `<tree>/MANIFEST`.
pub fn is_runfiles_artifact_pair(outer: &Artifact, inner: &Artifact) -> bool {
    outer.is_runfiles_tree()
        && inner.exec_path.path_string() == format!("{}/MANIFEST", outer.exec_path.path_string())
}

/// Error from [`ActionGraph::register`] (`ActionConflictException`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionConflict {
    pub artifact: String,
    pub is_prefix_conflict: bool,
    pub message: String,
}

impl std::fmt::Display for ActionConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ActionConflict {}

/// A conflict and the actions whose configured targets must not be executed.
#[derive(Debug)]
pub struct ConflictingActions {
    pub conflict: ActionConflict,
    pub actions: Vec<Action>,
}

/// Finds all conflicts, including those involving actions rejected by an earlier conflict.
pub fn collect_action_conflicts<'a>(
    actions: impl IntoIterator<Item = &'a Action>,
) -> Vec<ConflictingActions> {
    let mut outputs: BTreeMap<String, Vec<(&Action, &Artifact)>> = BTreeMap::new();
    let mut conflicts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut seen_actions = std::collections::HashSet::new();
    for action in actions {
        if !seen_actions.insert(action.instance_id.0) {
            continue;
        }
        for out in &action.outputs {
            let path = out.exec_path.path_string();
            if out.is_source {
                let message = format!("Source in outputs: {}", out.exec_path);
                if seen.insert(message.clone()) {
                    conflicts.push(ConflictingActions {
                        conflict: ActionConflict {
                            artifact: path.to_string(),
                            is_prefix_conflict: false,
                            message,
                        },
                        actions: vec![action.clone()],
                    });
                }
                continue;
            }
            let descendants = format!("{path}/");
            let ancestors = path.match_indices('/').map(|(i, _)| &path[..i]);
            let candidates = ancestors
                .filter_map(|p| outputs.get(p))
                .chain(outputs.get(path))
                .chain(
                    outputs
                        .range(descendants.clone()..)
                        .take_while(|(p, _)| p.starts_with(&descendants))
                        .map(|(_, v)| v),
                );
            for entries in candidates {
                for (prev, prev_out) in entries {
                    let other = prev_out.exec_path.path_string();
                    let (message, is_prefix_conflict) = if path == other {
                        if prev.same_instance(action) || prev.can_be_shared(action) {
                            continue;
                        }
                        (
                            format!(
                                "file '{}' is generated by these conflicting actions:\n{}",
                                path,
                                debug_suffix(prev, action)
                            ),
                            false,
                        )
                    } else {
                        let (short, long, short_action, long_action, short_art, long_art) =
                            if path.len() < other.len() {
                                (path, other, action, *prev, out, *prev_out)
                            } else {
                                (other, path, *prev, action, *prev_out, out)
                            };
                        if is_runfiles_artifact_pair(short_art, long_art) {
                            continue;
                        }
                        (
                            format!(
                                "One of the output paths '{}' (belonging to {}) and '{}' (belonging to {}) is a prefix of the other. These actions cannot be simultaneously present; please rename one of the output files or build just one of them",
                                short, short_action.owner, long, long_action.owner
                            ),
                            true,
                        )
                    };
                    // Same-output registration rejects the later action; prefix conflicts
                    // invalidate both actions.
                    let affected: Vec<&Action> = if is_prefix_conflict {
                        vec![*prev, action]
                    } else {
                        vec![action]
                    };
                    if seen.insert(message.clone()) {
                        conflicts.push(ConflictingActions {
                            conflict: ActionConflict {
                                artifact: path.to_string(),
                                is_prefix_conflict,
                                message,
                            },
                            actions: affected.iter().map(|a| (*a).clone()).collect(),
                        });
                    } else if let Some(existing) =
                        conflicts.iter_mut().find(|c| c.conflict.message == message)
                    {
                        for a in affected {
                            if !existing.actions.iter().any(|old| old.same_instance(a)) {
                                existing.actions.push(a.clone());
                            }
                        }
                    }
                }
            }
            let entries = outputs.entry(path.to_string()).or_default();
            if !entries.iter().any(|(a, _)| a.same_instance(action)) {
                entries.push((action, out));
            }
        }
    }
    conflicts
}

/// Map of output exec path → generating action; detects conflicting and shadowed actions.
#[derive(Debug, Default)]
pub struct ActionGraph {
    generating: BTreeMap<String, Arc<Action>>,
    artifacts: BTreeMap<String, Artifact>,
}

impl ActionGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn size(&self) -> usize {
        self.generating.len()
    }

    pub fn actions(&self) -> impl Iterator<Item = &Action> {
        self.generating.values().map(|a| &**a)
    }

    pub fn generating_action(&self, exec_path: &str) -> Option<&Action> {
        self.generating.get(exec_path).map(|a| &**a)
    }

    /// `ActionGraph.getGeneratingAction(Artifact)`: returns `None` for source artifacts.
    pub fn generating_action_by_artifact(&self, artifact: &Artifact) -> Option<&Action> {
        if artifact.is_source {
            return None;
        }
        self.generating
            .get(artifact.exec_path.path_string())
            .map(|a| &**a)
    }

    /// Registers `action`, mirroring `MapBasedActionGraph.registerAction` plus the
    /// `ArtifactPrefixConflict` check and `Actions.canBeShared` sharing rule.
    pub fn register(&mut self, action: &Action) -> Result<(), ActionConflict> {
        for (idx, out) in action.outputs.iter().enumerate() {
            if out.is_source {
                return Err(ActionConflict {
                    artifact: out.exec_path.path_string().to_string(),
                    is_prefix_conflict: false,
                    message: format!("Source in outputs: {}", out.exec_path),
                });
            }
            let p = out.exec_path.path_string().to_string();
            if let Some(prev) = self.generating.get(&p) {
                if prev.same_instance(action) || prev.can_be_shared(action) {
                    continue;
                }
                return Err(ActionConflict {
                    artifact: p.clone(),
                    is_prefix_conflict: false,
                    message: format!(
                        "file '{}' is generated by these conflicting actions:\n{}",
                        p,
                        debug_suffix(prev, action)
                    ),
                });
            }
            // Check intra-action prefix conflicts among this action's own outputs.
            for other_out in action.outputs.iter().skip(idx + 1) {
                let q = other_out.exec_path.path_string().to_string();
                let (short, long, short_a, long_a) = if p.len() < q.len() {
                    (&p, &q, out, other_out)
                } else {
                    (&q, &p, other_out, out)
                };
                if long.len() > short.len()
                    && long.starts_with(short.as_str())
                    && long.as_bytes()[short.len()] == b'/'
                    && !is_runfiles_artifact_pair(short_a, long_a)
                {
                    return Err(ActionConflict {
                        artifact: short.clone(),
                        is_prefix_conflict: true,
                        message: format!(
                            "One of the output paths '{}' (belonging to {}) and '{}' (belonging to {}) is a prefix of the other. These actions cannot be simultaneously present; please rename one of the output files or build just one of them",
                            short, action.owner, long, action.owner
                        ),
                    });
                }
            }
            // Prefix conflict against outputs already in the graph (exempting runfiles-manifest).
            // Only registered outputs that are a proper ancestor of `p` or live below `p/` can
            // conflict, so look those up in the sorted map instead of scanning every output
            // (which made registering all actions quadratic). Candidates are visited in key
            // order, as a full scan would: ancestors (shortest first), then descendants.
            let ancestors = p
                .match_indices('/')
                .filter(|(i, _)| *i > 0)
                .map(|(i, _)| &p[..i])
                .filter_map(|anc| self.generating.get_key_value(anc));
            let below = format!("{p}/");
            let descendants = self
                .generating
                .range::<str, _>((
                    std::ops::Bound::Included(below.as_str()),
                    std::ops::Bound::Unbounded,
                ))
                .take_while(|(k, _)| k.starts_with(below.as_str()));
            for (other, prev) in ancestors.chain(descendants) {
                let prev: &Action = prev;
                let (short, long, first_a, second_a, short_art, long_art) = if p.len() < other.len()
                {
                    (
                        &p,
                        other,
                        action,
                        prev,
                        Some(out),
                        self.artifacts.get(other),
                    )
                } else {
                    (
                        other,
                        &p,
                        prev,
                        action,
                        self.artifacts.get(other),
                        Some(out),
                    )
                };
                if long.len() > short.len()
                    && long.starts_with(short.as_str())
                    && long.as_bytes()[short.len()] == b'/'
                {
                    if let (Some(sa), Some(la)) = (short_art, long_art) {
                        if is_runfiles_artifact_pair(sa, la) {
                            continue;
                        }
                    }
                    return Err(ActionConflict {
                        artifact: p.clone(),
                        is_prefix_conflict: true,
                        message: format!(
                            "One of the output paths '{}' (belonging to {}) and '{}' (belonging to {}) is a prefix of the other. These actions cannot be simultaneously present; please rename one of the output files or build just one of them",
                            short, first_a.owner, long, second_a.owner
                        ),
                    });
                }
            }
        }
        // One copy of the action shared by all of its outputs, made only if one of them is new.
        let mut shared: Option<Arc<Action>> = None;
        for out in &action.outputs {
            let path = out.exec_path.path_string();
            if !self.generating.contains_key(path) {
                let a = shared
                    .get_or_insert_with(|| Arc::new(action.clone()))
                    .clone();
                self.generating.insert(path.to_string(), a);
            }
            if !self.artifacts.contains_key(path) {
                self.artifacts.insert(path.to_string(), out.clone());
            }
        }
        Ok(())
    }

    /// `Actions.findArtifactPrefixConflicts`: sorts all registered outputs using
    /// `PathFragment::hierarchical_cmp`, reports outer strict-prefix pairs (skipping inner
    /// pairs when `x << y << z`), and exempts `<tree>.runfiles` + `<tree>.runfiles/MANIFEST`.
    pub fn find_artifact_prefix_conflicts(&self) -> Vec<ActionConflict> {
        let mut arts: Vec<&Artifact> = self.artifacts.values().collect();
        arts.sort_by(|a, b| a.exec_path.hierarchical_cmp(&b.exec_path));
        let mut conflicts = Vec::new();
        let mut idx = 0usize;
        while idx + 1 < arts.len() {
            let art_i = arts[idx];
            let mut j = idx + 1;
            let mut advanced = false;
            while j < arts.len() {
                let art_j = arts[j];
                if art_j.exec_path.path_string().len() > art_i.exec_path.path_string().len()
                    && art_j.exec_path.starts_with(&art_i.exec_path)
                {
                    if !is_runfiles_artifact_pair(art_i, art_j) {
                        let a_i = &self.generating[art_i.exec_path.path_string()];
                        let a_j = &self.generating[art_j.exec_path.path_string()];
                        conflicts.push(ActionConflict {
                            artifact: art_i.exec_path.path_string().to_string(),
                            is_prefix_conflict: true,
                            message: format!(
                                "One of the output paths '{}' (belonging to {}) and '{}' (belonging to {}) is a prefix of the other. These actions cannot be simultaneously present; please rename one of the output files or build just one of them",
                                art_i.exec_path, a_i.owner, art_j.exec_path, a_j.owner
                            ),
                        });
                    }
                    j += 1;
                    advanced = true;
                } else {
                    break;
                }
            }
            idx = if advanced { j } else { idx + 1 };
        }
        conflicts
    }
}

fn detail(sb: &mut String, key: &str, a: &str, b: &str) {
    sb.push_str(key);
    sb.push_str(": ");
    sb.push_str(a);
    if a != b {
        sb.push_str(", ");
        sb.push_str(b);
    }
    sb.push('\n');
}

fn non_empty_or_null(s: &str) -> &str {
    if s.is_empty() {
        "(null)"
    } else {
        s
    }
}

fn diff_artifact_lists(sb: &mut String, label: &str, a: &[Artifact], b: &[Artifact]) {
    let mut diffs = Vec::new();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let left = a.get(i);
        let right = b.get(i);
        let equal = match (left, right) {
            (Some(l), Some(r)) => l.equals_without_owner(r),
            _ => false,
        };
        if !equal {
            diffs.push(format!(
                "  {}: {} vs {}",
                i,
                left.map(|x| x.exec_path.path_string())
                    .unwrap_or("(absent)"),
                right
                    .map(|x| x.exec_path.path_string())
                    .unwrap_or("(absent)"),
            ));
            if diffs.len() >= 5 {
                break;
            }
        }
    }
    if !diffs.is_empty() {
        sb.push_str(label);
        sb.push_str(" differ:\n");
        for d in diffs {
            sb.push_str(&d);
            sb.push('\n');
        }
    }
}

/// `ActionConflictException.debugSuffix` (matching Bazel's conflict diagnostics).
pub(crate) fn debug_suffix(a: &Action, b: &Action) -> String {
    let mut sb = String::new();
    detail(
        &mut sb,
        "Label",
        &a.owner.canonical_form(),
        &b.owner.canonical_form(),
    );
    detail(
        &mut sb,
        "RuleClass",
        non_empty_or_null(&a.owner_kind),
        non_empty_or_null(&b.owner_kind),
    );
    detail(
        &mut sb,
        "Configuration",
        non_empty_or_null(&a.owner_config),
        non_empty_or_null(&b.owner_config),
    );
    detail(&mut sb, "Mnemonic", &a.mnemonic, &b.mnemonic);
    detail(&mut sb, "Action key", &a.key(), &b.key());
    detail(
        &mut sb,
        "Progress message",
        a.progress_message.as_deref().unwrap_or("(null)"),
        b.progress_message.as_deref().unwrap_or("(null)"),
    );
    let pi = |x: &Action| {
        x.primary_input()
            .map(|a| a.to_string())
            .unwrap_or("(null)".into())
    };
    let pi_a = pi(a);
    let pi_b = pi(b);
    detail(&mut sb, "PrimaryInput", &pi_a, &pi_b);
    let po = |x: &Action| {
        x.primary_output()
            .map(std::string::ToString::to_string)
            .unwrap_or("(null)".into())
    };
    detail(&mut sb, "PrimaryOutput", &po(a), &po(b));
    if pi_a == pi_b {
        diff_artifact_lists(
            &mut sb,
            "MandatoryInputs",
            &a.inputs.to_vec(),
            &b.inputs.to_vec(),
        );
        diff_artifact_lists(&mut sb, "Outputs", &a.outputs, &b.outputs);
    }
    sb
}

#[cfg(test)]
mod tests {
    use super::*;

    fn art(p: &str) -> Artifact {
        Artifact::derived(
            "k8-fastbuild",
            PathFragment::create(p),
            Label::parse_canonical("//a:b").unwrap(),
        )
    }

    fn write(owner: &str, out: &str, text: &str) -> Action {
        let mut a = Action::new(
            Label::parse_canonical(owner).unwrap(),
            "FileWrite",
            ActionKind::FileWrite {
                content: FileContent::Literal(text.into()),
                is_executable: false,
            },
        );
        a.outputs.push(art(out));
        a
    }

    #[test]
    fn identical_actions_are_shared_different_conflict() {
        let mut g = ActionGraph::new();
        g.register(&write("//a:b", "a/x", "1")).unwrap();
        g.register(&write("//a:c", "a/x", "1")).unwrap();
        let e = g.register(&write("//a:c", "a/x", "2")).unwrap_err();
        assert!(e.message.starts_with(
            "file 'bazel-out/k8-fastbuild/bin/a/x' is generated by these conflicting actions:\nLabel: //a:b, //a:c\n"
        ), "{}", e.message);
        assert!(e.message.contains("Mnemonic: FileWrite\n"));
        assert!(!e.is_prefix_conflict);
    }

    #[test]
    fn action_keys_include_param_format_exec_props_and_symlink_type() {
        let mut s1 = Action::new(
            Label::parse_canonical("//a:s").unwrap(),
            "Tool",
            ActionKind::Spawn {
                executable: "/bin/true".into(),
                arguments: vec![CommandLineArgs {
                    deferred: None,
                    args: vec!["--flag".into()],
                    param_file: Some(Box::new(ParamFileInfo {
                        flag_format: "100%%-%s".into(),
                        format: ParamFileFormat::Shell,
                        use_always: true,
                        leading_args: 0,
                        flag_groups: Vec::new(),
                        explicit_path: None,
                    })),
                }],
                shell_command: None,
            },
        );
        s1.outputs.push(art("a/out"));
        let mut s2 = s1.clone();
        if let ActionKind::Spawn { arguments, .. } = &mut s2.kind {
            arguments[0].param_file.as_mut().unwrap().format = ParamFileFormat::Multiline;
        }
        assert_ne!(s1.key(), s2.key());
        let (argv, _) = s1.command_line();
        assert_eq!(argv[1], "100%-bazel-out/k8-fastbuild/bin/a/out-0.params");

        let mut sym1 = Action::new(
            Label::parse_canonical("//a:l").unwrap(),
            "Symlink",
            ActionKind::Symlink {
                target_file: Some(art("a/in")),
                target_path: None,
                is_executable: false,
            },
        );
        sym1.symlink_target_type = SymlinkTargetType::File;
        let mut sym2 = sym1.clone();
        sym2.use_exec_root_for_source = true;
        assert_ne!(sym1.key(), sym2.key());

        let mut pseudo = Action::new(
            Label::parse_canonical("//a:p").unwrap(),
            "Nothing",
            ActionKind::Spawn {
                executable: String::new(),
                arguments: vec![],
                shell_command: None,
            },
        );
        pseudo.is_pseudo = true;
        assert!(pseudo.lower().is_empty());
    }

    #[test]
    fn lowering_preserves_symlink_metadata_and_default_spawn_progress() {
        let mut sym = Action::new(
            Label::parse_canonical("//a:l").unwrap(),
            "UnresolvedSymlink",
            ActionKind::Symlink {
                target_file: None,
                target_path: Some("../x".into()),
                is_executable: false,
            },
        );
        sym.outputs.push(art("a/link"));
        sym.symlink_target_type = SymlinkTargetType::Directory;
        sym.progress_message = Some("Linking it".into());
        match &sym.lower()[0] {
            ActionAnalysisMetadata::SymlinkAction {
                progress_message,
                target_type,
                ..
            } => {
                assert_eq!(progress_message.as_deref(), Some("Linking it"));
                assert_eq!(*target_type, SymlinkTargetType::Directory);
            }
            other => panic!("unexpected {other:?}"),
        }

        let mut spawn = Action::new(
            Label::parse_canonical("//a:s").unwrap(),
            "Foo",
            ActionKind::Spawn {
                executable: "/bin/true".into(),
                arguments: vec![],
                shell_command: None,
            },
        );
        spawn.outputs.push(art("a/out"));
        match spawn.lower().last().unwrap() {
            ActionAnalysisMetadata::SpawnAction {
                progress_message, ..
            } => {
                assert_eq!(progress_message, "Foo bazel-out/k8-fastbuild/bin/a/out");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    fn target_with(label: &str, actions: Vec<Action>) -> std::sync::Arc<crate::ConfiguredTarget> {
        let mut ct = crate::ConfiguredTarget::new(
            Label::parse_canonical(label).unwrap(),
            crate::BuildConfigurationKey::default(),
            "genrule".into(),
        );
        ct.typed_actions = actions.into();
        std::sync::Arc::new(ct)
    }

    #[test]
    fn conflict_index_matches_batch_detection_across_targets() {
        let a = write("//a:b", "a/x", "1");
        let same = write("//a:c", "a/x", "1");
        let differing = write("//a:d", "a/x", "2");
        let prefix = write("//a:e", "a/x/y", "1");
        let fine = write("//a:f", "a/z", "1");
        let targets = [
            target_with("//a:b", vec![a.clone()]),
            target_with("//a:c", vec![same.clone()]),
            target_with("//a:d", vec![differing.clone()]),
            target_with("//a:e", vec![prefix.clone()]),
            target_with("//a:f", vec![fine.clone()]),
        ];
        let mut index = crate::conflict_index::ConflictIndex::new();
        let mut incremental = Vec::new();
        for t in &targets {
            incremental.extend(index.add_target(t.clone()));
        }
        let batch = collect_action_conflicts([&a, &same, &differing, &prefix, &fine]);
        let mut inc_msgs: Vec<_> = incremental
            .iter()
            .map(|c| c.conflict.message.clone())
            .collect();
        let mut batch_msgs: Vec<_> = batch.iter().map(|c| c.conflict.message.clone()).collect();
        inc_msgs.sort();
        batch_msgs.sort();
        assert_eq!(inc_msgs, batch_msgs);
        assert_eq!(inc_msgs.len(), 5, "{inc_msgs:?}");
        // Entries repeating a message are merged; the affected actions then equal the batch's.
        let affected = |cs: &[ConflictingActions]| {
            let mut m = std::collections::BTreeMap::<String, usize>::new();
            for c in cs {
                *m.entry(c.conflict.message.clone()).or_default() += c.actions.len();
            }
            m
        };
        assert_eq!(affected(&incremental), affected(&batch));
    }

    #[test]
    fn conflict_index_reports_conflicts_only_for_the_target_that_introduces_them() {
        let mut index = crate::conflict_index::ConflictIndex::new();
        assert!(index
            .add_target(target_with("//a:b", vec![write("//a:b", "a/x", "1")]))
            .is_empty());
        // The same action instance reached through another target is not a conflict.
        let shared = write("//a:s", "a/shared", "1");
        assert!(index
            .add_target(target_with("//a:s", vec![shared.clone()]))
            .is_empty());
        assert!(index
            .add_target(target_with("//a:t", vec![shared]))
            .is_empty());
        let c = index.add_target(target_with("//a:c", vec![write("//a:c", "a/x", "2")]));
        assert_eq!(c.len(), 1);
        assert!(!c[0].conflict.is_prefix_conflict);
    }

    #[test]
    #[ignore]
    fn bench_register_multi_output_actions() {
        let mut actions = Vec::new();
        for i in 0..2000 {
            let mut a = write("//a:b", &format!("a/m{i}/o0"), "1");
            for j in 1..50 {
                a.outputs.push(art(&format!("a/m{i}/o{j}")));
            }
            actions.push(a);
        }
        let t = std::time::Instant::now();
        let mut g = ActionGraph::new();
        for a in &actions {
            g.register(a).unwrap();
        }
        assert_eq!(g.size(), 100_000);
        eprintln!("register 2000 actions x 50 outputs: {:?}", t.elapsed());
    }

    #[test]
    fn prefix_conflict() {
        let mut g = ActionGraph::new();
        g.register(&write("//a:b", "a/x", "1")).unwrap();
        let e = g.register(&write("//a:c", "a/x/y", "1")).unwrap_err();
        assert!(e.is_prefix_conflict);
        assert!(e.message.contains("is a prefix of the other"));
    }

    #[test]
    fn prefix_conflict_is_found_against_ancestors_and_descendants_only() {
        // An output below an existing output, an output above existing outputs, and unrelated
        // siblings that merely share a string prefix (`a/xy`, `a/x.o`) must be classified the
        // same as a scan over every registered output would.
        let mut g = ActionGraph::new();
        g.register(&write("//a:b", "a/x/y/z", "1")).unwrap();
        g.register(&write("//a:b", "a/xy", "1")).unwrap();
        g.register(&write("//a:b", "a/x.o", "1")).unwrap();
        let below = g.register(&write("//a:c", "a/x/y/z/w", "1")).unwrap_err();
        assert!(below.is_prefix_conflict, "{}", below.message);
        let above = g.register(&write("//a:d", "a/x/y", "1")).unwrap_err();
        assert!(above.is_prefix_conflict, "{}", above.message);
        let top = g.register(&write("//a:e", "a/x", "1")).unwrap_err();
        assert!(top.is_prefix_conflict, "{}", top.message);
        g.register(&write("//a:f", "a/xz", "1")).unwrap();
        assert_eq!(g.size(), 4);
    }

    #[test]
    fn param_file_used_when_always() {
        let mut a = Action::new(
            Label::parse_canonical("//a:b").unwrap(),
            "Compile",
            ActionKind::Spawn {
                executable: "/bin/tool".into(),
                arguments: vec![CommandLineArgs {
                    deferred: None,
                    args: vec!["--x".into(), "a b".into()],
                    param_file: Some(Box::new(ParamFileInfo {
                        use_always: true,
                        leading_args: 0,
                        ..Default::default()
                    })),
                }],
                shell_command: None,
            },
        );
        a.outputs.push(art("a/out"));
        let (argv, params) = a.command_line();
        assert_eq!(argv[0], "/bin/tool");
        assert_eq!(argv[1], "@bazel-out/k8-fastbuild/bin/a/out-0.params");
        assert_eq!(
            String::from_utf8(params[0].1.clone()).unwrap(),
            "--x\n'a b'\n"
        );
        let lowered = a.lower();
        assert_eq!(lowered.len(), 2);
    }

    #[test]
    fn param_file_limit_counts_previous_segments_and_executable() {
        let mut action = Action::new(
            Label::parse_canonical("//a:b").unwrap(),
            "Compile",
            ActionKind::Spawn {
                executable: "/tool".into(),
                arguments: vec![
                    CommandLineArgs {
                        deferred: None,
                        args: vec!["abc".into()],
                        param_file: None,
                    },
                    CommandLineArgs {
                        deferred: None,
                        args: vec!["de".into()],
                        param_file: Some(Box::new(ParamFileInfo::default())),
                    },
                ],
                shell_command: None,
            },
        );
        action.outputs.push(art("a/out"));
        // Three command-line parts reserve 1536 characters; actual argv uses 13.
        let mut cfg = crate::BuildConfigurationKey::target("k8", "fastbuild");
        cfg.options
            .insert("min_param_file_size".into(), "1549".into());
        action.apply_configuration_env(&cfg);
        let (argv, params) = action.command_line();
        assert_eq!(argv, ["/tool", "abc", "de"]);
        assert!(params.is_empty());
        let unspilled_key = action.key();
        cfg.options
            .insert("min_param_file_size".into(), "1548".into());
        action.apply_configuration_env(&cfg);
        assert_ne!(unspilled_key, action.key());
        let (argv, params) = action.command_line();
        assert_eq!(argv[0..2], ["/tool", "abc"]);
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].1, b"de\n");

        if let ActionKind::Spawn {
            arguments,
            shell_command,
            ..
        } = &mut action.kind
        {
            arguments.insert(
                0,
                CommandLineArgs {
                    deferred: None,
                    args: vec!["-c".into(), "x".into()],
                    param_file: None,
                },
            );
            *shell_command = Some("x".into());
        }
        action.min_param_file_size = 1554;
        assert!(action.command_line().1.is_empty());
        action.min_param_file_size = 1553;
        assert_eq!(action.command_line().1.len(), 1);
    }

    #[test]
    fn param_file_limit_uses_expanded_tree_length() {
        let mut action = Action::new(
            Label::parse_canonical("//a:b").unwrap(),
            "Compile",
            ActionKind::Spawn {
                executable: "/tool".into(),
                arguments: vec![
                    CommandLineArgs {
                        args: vec!["prefix".into()],
                        param_file: None,
                        deferred: None,
                    },
                    CommandLineArgs {
                        args: vec![format!("{}\u{1}\u{1}tree", crate::TREE_MARKER)],
                        param_file: Some(Box::new(ParamFileInfo::default())),
                        deferred: None,
                    },
                ],
                shell_command: None,
            },
        );
        action.outputs.push(art("a/out"));
        let list = |_: &str| Ok(vec!["tree/abcdefgh".to_string(), "tree/ij".to_string()]);
        // Three parts reserve 1536; expanded argv uses 6 + 7 + 14 + 8 = 35.
        action.min_param_file_size = 1571;
        assert!(action
            .expand_command_line(&list)
            .unwrap()
            .command_line()
            .1
            .is_empty());
        action.min_param_file_size = 1570;
        assert_eq!(
            action
                .expand_command_line(&list)
                .unwrap()
                .command_line()
                .1
                .len(),
            1
        );
    }

    #[test]
    fn escaped_path_matches_bazel_actions() {
        assert_eq!(escaped_path("a/b_c:d\\e@f"), "a_Sb_Uc_Cd_Be_Af");
    }

    #[test]
    fn sharing_checks_artifact_root_and_key_info() {
        let a1 = write("//a:b", "a/x", "1");
        let mut a2 = Action::new(
            Label::parse_canonical("//a:c").unwrap(),
            "FileWrite",
            ActionKind::FileWrite {
                content: FileContent::Literal("1".into()),
                is_executable: false,
            },
        );
        a2.outputs.push(Artifact::derived_in_root(
            "k8-fastbuild",
            crate::ArtifactRoot::Genfiles,
            PathFragment::create("a/x"),
            Label::parse_canonical("//a:c").unwrap(),
        ));
        assert!(
            !a1.can_be_shared(&a2),
            "different ArtifactRoot must not share"
        );

        let mut t1 = write("//a:b", "a/y", "1");
        let mut t2 = write("//a:c", "a/y", "1");
        t1.key_info = Some(std::sync::Arc::new(ActionKeyInfo::TestRunner(Box::new(
            TestRunnerKey {
                test_filter: "A".into(),
                ..Default::default()
            },
        ))));
        t2.key_info = Some(std::sync::Arc::new(ActionKeyInfo::TestRunner(Box::new(
            TestRunnerKey {
                test_filter: "B".into(),
                ..Default::default()
            },
        ))));
        assert_ne!(t1.key(), t2.key());
        assert!(!t1.can_be_shared(&t2));
    }

    #[test]
    fn runfiles_manifest_exempted_from_prefix_conflict_and_intra_action_prefix_caught() {
        let mut g = ActionGraph::new();
        let mut tree_act = Action::new(
            Label::parse_canonical("//a:b").unwrap(),
            "RunfilesTree",
            ActionKind::FileWrite {
                content: FileContent::Literal(String::new()),
                is_executable: false,
            },
        );
        let mut tree_art = art("a/bin.runfiles");
        tree_art.is_tree_artifact = true;
        tree_act.outputs.push(tree_art);
        g.register(&tree_act).unwrap();

        let manifest_act = write("//a:b", "a/bin.runfiles/MANIFEST", "m");
        g.register(&manifest_act).unwrap();
        assert!(g.find_artifact_prefix_conflicts().is_empty());

        // Intra-action prefix conflict
        let mut bad = write("//a:bad", "a/dir", "1");
        bad.outputs.push(art("a/dir/file"));
        let err = g.register(&bad).unwrap_err();
        assert!(err.is_prefix_conflict);
    }

    #[test]
    fn source_output_rejected_and_null_owner_fields_formatted() {
        let mut g = ActionGraph::new();
        let mut src_out = Action::new(
            Label::parse_canonical("//a:b").unwrap(),
            "FileWrite",
            ActionKind::FileWrite {
                content: FileContent::Literal("x".into()),
                is_executable: false,
            },
        );
        src_out.outputs.push(Artifact::source(
            PathFragment::create("a/src.txt"),
            Label::parse_canonical("//a:b").unwrap(),
        ));
        assert!(g.register(&src_out).is_err());

        g.register(&write("//a:b", "a/z", "1")).unwrap();
        let err = g.register(&write("//a:c", "a/z", "2")).unwrap_err();
        assert!(
            err.message.contains("RuleClass: (null)\n"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("Configuration: (null)\n"),
            "{}",
            err.message
        );
    }

    #[test]
    fn gcc_quoted_windows_flag_per_line_and_spilled_index_numbering() {
        let gcc = render_param_file(&[String::new(), "a b'c".into()], ParamFileFormat::GccQuoted);
        assert_eq!(gcc, "''\na\\ b\\'c\n");
        let win = render_param_file(
            &["plain".into(), "a \"b\"\\".into()],
            ParamFileFormat::Windows,
        );
        assert_eq!(win, "plain\n\"a \\\"b\\\"\\\\\"\n");

        let mut act = Action::new(
            Label::parse_canonical("//a:b").unwrap(),
            "PackageTar",
            ActionKind::Spawn {
                executable: "/bin/tar_tool".into(),
                arguments: vec![
                    CommandLineArgs {
                        deferred: None,
                        args: vec!["--inline-first".into()],
                        param_file: None,
                    },
                    CommandLineArgs {
                        deferred: None,
                        args: vec![
                            "--output".into(),
                            "out.tar".into(),
                            "pos_input".into(),
                            "--mode".into(),
                            "0644".into(),
                        ],
                        param_file: Some(Box::new(ParamFileInfo {
                            flag_format: "@%s".into(),
                            format: ParamFileFormat::FlagPerLine,
                            use_always: true,
                            leading_args: 0,
                            flag_groups: vec![(0, 2), (2, 3), (3, 5)],
                            explicit_path: None,
                        })),
                    },
                ],
                shell_command: None,
            },
        );
        act.outputs.push(art("a/out.tar"));
        let (argv, params) = act.command_line();
        assert_eq!(
            argv,
            vec![
                "/bin/tar_tool",
                "--inline-first",
                "@bazel-out/k8-fastbuild/bin/a/out.tar-0.params",
                "pos_input",
            ]
        );
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].0, "bazel-out/k8-fastbuild/bin/a/out.tar-0.params");
        assert_eq!(
            String::from_utf8(params[0].1.clone()).unwrap(),
            "--output=out.tar\n--mode=0644\n"
        );

        let mut tmpl = Action::new(
            Label::parse_canonical("//a:t").unwrap(),
            "TemplateExpand",
            ActionKind::TemplateExpand {
                template: art("a/in.tpl"),
                substitutions: vec![("{Z}".into(), "{A}".into()), ("{A}".into(), "done".into())],
                is_executable: false,
                computed_substitutions: vec![("{C}".into(), "last".into())],
            },
        );
        tmpl.outputs.push(art("a/out.txt"));
        let lowered = tmpl.lower();
        match &lowered[0] {
            ActionAnalysisMetadata::TemplateExpansionAction { substitutions, .. } => {
                assert_eq!(
                    substitutions,
                    &vec![
                        ("{Z}".into(), "{A}".into()),
                        ("{A}".into(), "done".into()),
                        ("{C}".into(), "last".into()),
                    ]
                );
            }
            other => panic!("unexpected lowered action: {other:?}"),
        }
    }

    #[test]
    fn flag_per_line_vs_multiline_changes_action_key_and_prevents_false_sharing() {
        let mk_spawn = |owner: &str, format: ParamFileFormat, groups: Vec<(usize, usize)>| {
            let mut act = Action::new(
                Label::parse_canonical(owner).unwrap(),
                "PackageTar",
                ActionKind::Spawn {
                    executable: "/bin/tar_tool".into(),
                    arguments: vec![CommandLineArgs {
                        deferred: None,
                        args: vec!["--output".into(), "out.tar".into(), "pos_input".into()],
                        param_file: Some(Box::new(ParamFileInfo {
                            flag_format: "@%s".into(),
                            format,
                            use_always: true,
                            leading_args: 0,
                            flag_groups: groups,
                            explicit_path: None,
                        })),
                    }],
                    shell_command: None,
                },
            );
            act.outputs.push(art("a/shared.tar"));
            act
        };

        let multi = mk_spawn("//a:m", ParamFileFormat::Multiline, vec![(0, 2), (2, 3)]);
        let flag_grouped = mk_spawn("//a:f", ParamFileFormat::FlagPerLine, vec![(0, 2), (2, 3)]);
        let flag_ungrouped = mk_spawn(
            "//a:u",
            ParamFileFormat::FlagPerLine,
            vec![(0, 1), (1, 2), (2, 3)],
        );

        assert_ne!(multi.key(), flag_grouped.key());
        assert_ne!(multi.key(), flag_ungrouped.key());
        assert_ne!(flag_grouped.key(), flag_ungrouped.key());
        assert!(!multi.can_be_shared(&flag_grouped));
        assert!(!multi.can_be_shared(&flag_ungrouped));

        let mut g = ActionGraph::new();
        g.register(&multi).unwrap();
        assert!(g.register(&flag_grouped).is_err());
    }

    #[test]
    fn spawn_action_lowering_propagates_exec_properties() {
        let mut act = Action::new(
            Label::parse_canonical("//a:b").unwrap(),
            "Spawn",
            ActionKind::Spawn {
                executable: "tool".to_string(),
                arguments: Vec::new(),
                shell_command: None,
            },
        );
        act.outputs.push(art("a/out"));
        act.exec_properties
            .insert("OSFamily".to_string(), "linux".to_string());
        act.execution_requirements
            .insert("no-sandbox".to_string(), String::new());
        let lowered = act.lower();
        let Some(ActionAnalysisMetadata::SpawnAction { execution_info, .. }) = lowered.first()
        else {
            panic!("expected SpawnAction");
        };
        assert_eq!(
            execution_info
                .get("exec-property:OSFamily")
                .map(String::as_str),
            Some("linux")
        );
        assert!(execution_info.contains_key("no-sandbox"));
    }

    #[test]
    fn spawn_action_lowering_preserves_resource_set() {
        let mut act = Action::new(
            Label::parse_canonical("//a:b").unwrap(),
            "Spawn",
            ActionKind::Spawn {
                executable: "tool".to_string(),
                arguments: Vec::new(),
                shell_command: None,
            },
        );
        act.outputs.push(art("a/out"));
        act.resource_set = ResourceSet {
            memory_mb: 1234.0,
            cpu: 3.0,
            local_test_count: 0,
        };
        let lowered = act.lower();
        let Some(ActionAnalysisMetadata::SpawnAction { resource_set, .. }) = lowered.first() else {
            panic!("expected SpawnAction");
        };
        assert_eq!(resource_set, &act.resource_set);
    }

    #[test]
    fn param_file_flag_per_line_groups_distinguish_action_keys_and_prevent_sharing() {
        let make_spawn = |groups: Vec<(usize, usize)>| {
            let mut a = Action::new(
                Label::parse_canonical("//a:b").unwrap(),
                "Compile",
                ActionKind::Spawn {
                    executable: "/bin/tool".into(),
                    arguments: vec![CommandLineArgs {
                        deferred: None,
                        args: vec!["--flag".into(), "v".into()],
                        param_file: Some(Box::new(ParamFileInfo {
                            flag_format: "@%s".into(),
                            use_always: true,
                            format: ParamFileFormat::FlagPerLine,
                            leading_args: 0,
                            flag_groups: groups,
                            explicit_path: None,
                        })),
                    }],
                    shell_command: None,
                },
            );
            a.outputs.push(art("a/out"));
            a
        };

        // `args.add("--flag", "v")` -> `--flag=v` in param file.
        let paired = make_spawn(vec![(0, 2)]);
        // `args.add("--flag"); args.add("v")` -> `--flag` in param file, `v` on argv.
        let split = make_spawn(vec![(0, 1), (1, 2)]);

        let (argv_paired, params_paired) = paired.command_line();
        let (argv_split, params_split) = split.command_line();
        assert_eq!(params_paired[0].1, b"--flag=v\n");
        assert_eq!(params_split[0].1, b"--flag\n");
        assert_ne!(argv_paired, argv_split);

        assert_ne!(paired.key(), split.key());
        assert!(!paired.can_be_shared(&split));

        let lowered_paired = paired.lower();
        let lowered_split = split.lower();
        assert_ne!(
            lowered_paired[0].action_key(),
            lowered_split[0].action_key()
        );
    }

    #[test]
    fn flag_only_param_files_partition_tree_artifacts_without_dropping_values() {
        let mut tree_before = art("a/tree_before");
        tree_before.is_tree_artifact = true;
        let mut tree_fmt = art("a/tree_fmt");
        tree_fmt.is_tree_artifact = true;
        let mut tree_pos = art("a/tree_pos");
        tree_pos.is_tree_artifact = true;
        let mut tree_short = art("a/tree_short");
        tree_short.is_tree_artifact = true;

        let list_dir = |dir: &str| -> Result<Vec<String>, String> {
            match dir {
                "bazel-out/k8-fastbuild/bin/a/tree_before" => Ok(vec![
                    "bazel-out/k8-fastbuild/bin/a/tree_before/one.txt".into(),
                    "bazel-out/k8-fastbuild/bin/a/tree_before/two.txt".into(),
                ]),
                "bazel-out/k8-fastbuild/bin/a/tree_fmt" => Ok(vec![
                    "bazel-out/k8-fastbuild/bin/a/tree_fmt/alpha.txt".into(),
                    "bazel-out/k8-fastbuild/bin/a/tree_fmt/beta.txt".into(),
                ]),
                "bazel-out/k8-fastbuild/bin/a/tree_pos" => Ok(vec![
                    "bazel-out/k8-fastbuild/bin/a/tree_pos/first.txt".into(),
                    "bazel-out/k8-fastbuild/bin/a/tree_pos/second.txt".into(),
                ]),
                "bazel-out/k8-fastbuild/bin/a/tree_short" => {
                    Ok(vec!["bazel-out/k8-fastbuild/bin/a/tree_short/inc.h".into()])
                }
                other => Err(format!("unexpected tree dir: {other}")),
            }
        };

        // 1. Ungrouped `flagsOnly` (`CommandLines.java:130-141` + `ParameterFile.java:103-124`):
        //    `--` tokens go to the param file and non-`--` tokens stay on `argv` in order.
        let ungrouped_args = vec![
            "--static=ok".to_string(),
            "leading_pos".to_string(),
            format!(
                "{}\u{1}--input\u{1}{}",
                crate::TREE_MARKER,
                tree_before.exec_path.path_string()
            ),
            format!(
                "{}--input=%s\u{1}\u{1}{}",
                crate::TREE_MARKER,
                tree_fmt.exec_path.path_string()
            ),
            format!(
                "{}\u{1}\u{1}{}",
                crate::TREE_MARKER,
                tree_pos.exec_path.path_string()
            ),
            format!(
                "{}\u{1}-I\u{1}{}",
                crate::TREE_MARKER,
                tree_short.exec_path.path_string()
            ),
            "-single".to_string(),
        ];
        let mut ungrouped = Action::new(
            Label::parse_canonical("//a:ungrouped").unwrap(),
            "RunTool",
            ActionKind::Spawn {
                executable: "/bin/tool".into(),
                arguments: vec![CommandLineArgs {
                    deferred: None,
                    args: ungrouped_args,
                    param_file: Some(Box::new(ParamFileInfo {
                        flag_format: "@%s".into(),
                        use_always: true,
                        format: ParamFileFormat::FlagPerLine,
                        leading_args: 0,
                        flag_groups: Vec::new(),
                        explicit_path: None,
                    })),
                }],
                shell_command: None,
            },
        );
        ungrouped.inputs = vec![
            tree_before.clone(),
            tree_fmt.clone(),
            tree_pos.clone(),
            tree_short,
        ]
        .into();
        ungrouped.outputs.push(art("a/ungrouped.out"));
        let lowered_ungrouped = ungrouped.expand_command_line(&list_dir).unwrap().lower();
        let crate::ActionAnalysisMetadata::FileWriteAction {
            param_file_spec: Some(ref ungrouped_spec),
            ..
        } = lowered_ungrouped[0]
        else {
            panic!("expected FileWriteAction with param_file_spec");
        };
        let crate::ActionAnalysisMetadata::SpawnAction {
            argv: ref ungrouped_argv,
            ..
        } = lowered_ungrouped[1]
        else {
            panic!("expected SpawnAction");
        };
        let ungrouped_params =
            String::from_utf8(ungrouped_spec.render_expanded(&[], &list_dir).unwrap()).unwrap();
        let ungrouped_expanded_argv =
            crate::expand_tree_artifact_args(ungrouped_argv, &list_dir).unwrap();
        assert_eq!(
            ungrouped_params,
            concat!(
                "--static=ok\n",
                "--input\n",
                "--input\n",
                "--input=bazel-out/k8-fastbuild/bin/a/tree_fmt/alpha.txt\n",
                "--input=bazel-out/k8-fastbuild/bin/a/tree_fmt/beta.txt\n",
            )
        );
        assert_eq!(
            ungrouped_expanded_argv,
            vec![
                "/bin/tool",
                "@bazel-out/k8-fastbuild/bin/a/ungrouped.out-0.params",
                "leading_pos",
                "bazel-out/k8-fastbuild/bin/a/tree_before/one.txt",
                "bazel-out/k8-fastbuild/bin/a/tree_before/two.txt",
                "bazel-out/k8-fastbuild/bin/a/tree_pos/first.txt",
                "bazel-out/k8-fastbuild/bin/a/tree_pos/second.txt",
                "-I",
                "bazel-out/k8-fastbuild/bin/a/tree_short/inc.h",
                "-single",
            ]
        );

        // 2. Grouped `StarlarkCustomCommandLineWithIndexes` (`flag_groups` per `Args.add*` call):
        //    each `add_all` collapses via `GroupedPreprocessedArgs`, then partitions on `--`.
        let grouped_args = vec![
            format!(
                "{}\u{1}--input\u{1}{}",
                crate::TREE_MARKER,
                tree_before.exec_path.path_string()
            ),
            format!(
                "{}--input=%s\u{1}\u{1}{}",
                crate::TREE_MARKER,
                tree_fmt.exec_path.path_string()
            ),
            format!(
                "{}\u{1}\u{1}{}",
                crate::TREE_MARKER,
                tree_pos.exec_path.path_string()
            ),
            crate::args::TREE_HEAD_MARKER.to_string(),
            format!(
                "{}--input=%s\u{1}\u{1}{}",
                crate::TREE_MARKER,
                tree_fmt.exec_path.path_string()
            ),
        ];
        let mut grouped = Action::new(
            Label::parse_canonical("//a:grouped").unwrap(),
            "RunTool",
            ActionKind::Spawn {
                executable: "/bin/tool".into(),
                arguments: vec![CommandLineArgs {
                    deferred: None,
                    args: grouped_args,
                    param_file: Some(Box::new(ParamFileInfo {
                        flag_format: "@%s".into(),
                        use_always: true,
                        format: ParamFileFormat::FlagPerLine,
                        leading_args: 0,
                        flag_groups: vec![(0, 1), (1, 2), (2, 3), (3, 5)],
                        explicit_path: None,
                    })),
                }],
                shell_command: None,
            },
        );
        grouped.inputs = vec![tree_before, tree_fmt, tree_pos].into();
        grouped.outputs.push(art("a/grouped.out"));
        let lowered_grouped = grouped.expand_command_line(&list_dir).unwrap().lower();
        let crate::ActionAnalysisMetadata::FileWriteAction {
            param_file_spec: Some(ref grouped_spec),
            ..
        } = lowered_grouped[0]
        else {
            panic!("expected FileWriteAction with param_file_spec");
        };
        let crate::ActionAnalysisMetadata::SpawnAction {
            argv: ref grouped_argv,
            ..
        } = lowered_grouped[1]
        else {
            panic!("expected SpawnAction");
        };
        let grouped_params =
            String::from_utf8(grouped_spec.render_expanded(&[], &list_dir).unwrap()).unwrap();
        let grouped_expanded_argv =
            crate::expand_tree_artifact_args(grouped_argv, &list_dir).unwrap();
        assert_eq!(
            grouped_params,
            concat!(
                "--input=bazel-out/k8-fastbuild/bin/a/tree_before/one.txt --input bazel-out/k8-fastbuild/bin/a/tree_before/two.txt\n",
                "--input=bazel-out/k8-fastbuild/bin/a/tree_fmt/alpha.txt=--input=bazel-out/k8-fastbuild/bin/a/tree_fmt/beta.txt\n",
                "--input=bazel-out/k8-fastbuild/bin/a/tree_fmt/alpha.txt --input=bazel-out/k8-fastbuild/bin/a/tree_fmt/beta.txt\n",
            )
        );
        assert_eq!(
            grouped_expanded_argv,
            vec![
                "/bin/tool",
                "@bazel-out/k8-fastbuild/bin/a/grouped.out-0.params",
                "bazel-out/k8-fastbuild/bin/a/tree_pos/first.txt=bazel-out/k8-fastbuild/bin/a/tree_pos/second.txt",
            ]
        );
    }

    #[test]
    fn unused_inputs_list_marks_action_unshareable_and_affects_keys() {
        let make = |unused: Option<Artifact>| {
            let mut act = Action::new(
                Label::parse_canonical("//a:b").unwrap(),
                "Spawn",
                ActionKind::Spawn {
                    executable: "tool".to_string(),
                    arguments: Vec::new(),
                    shell_command: None,
                },
            );
            act.outputs.push(art("a/out"));
            act.outputs.push(art("a/out.unused"));
            act.unused_inputs_list = unused;
            act
        };
        let plain = make(None);
        let with_unused_a = make(Some(art("a/out.unused")));
        let mut with_unused_b = make(Some(art("a/out.unused")));
        with_unused_b.owner = Label::parse_canonical("//a:c").unwrap();

        assert!(plain.is_shareable());
        assert!(!with_unused_a.is_shareable());
        assert!(!with_unused_a.can_be_shared(&with_unused_b));
        assert_ne!(plain.key(), with_unused_a.key());
        assert_ne!(
            plain.lower()[0].action_key(),
            with_unused_a.lower()[0].action_key()
        );

        // Re-registering a clone of the same unshareable action is idempotent
        // (`MapBasedActionGraph.registerAction`: `previousAction == action`), while registering a
        // distinct unshareable action for the same output conflicts (`!Actions.canBeShared`).
        let mut g = ActionGraph::new();
        g.register(&with_unused_a).unwrap();
        g.register(&with_unused_a.clone()).unwrap();
        assert!(g.register(&with_unused_b).is_err());
        let with_unused_same_owner = make(Some(art("a/out.unused")));
        assert!(g.register(&with_unused_same_owner).is_err());
    }

    #[test]
    fn map_directory_action_key_includes_input_and_output_dict_keys() {
        use crate::{MapDirectoryExpander, MapDirectorySpec};
        use std::sync::Arc;

        #[derive(Debug)]
        struct FixedExpander;
        impl MapDirectoryExpander for FixedExpander {
            fn key_fingerprint(&self) -> String {
                "fixed-fp".to_string()
            }
            fn expand(
                &self,
                _discovered_children: &BTreeMap<String, Vec<(String, Artifact)>>,
            ) -> Result<Vec<ActionAnalysisMetadata>, String> {
                Ok(Vec::new())
            }
        }

        let dir_a = art("pkg/in_a");
        let dir_b = art("pkg/in_b");
        let out_a = art("pkg/out_a");
        let out_b = art("pkg/out_b");

        let make_md = |in_dirs: Vec<(String, Artifact)>, out_dirs: Vec<(String, Artifact)>| {
            ActionAnalysisMetadata::MapDirectoryAction(Box::new(MapDirectorySpec {
                owner: Label::parse_canonical("//pkg:t").unwrap(),
                input_directories: in_dirs,
                output_directories: out_dirs,
                inputs: vec![dir_a.clone(), dir_b.clone()],
                outputs: vec![out_a.clone(), out_b.clone()],
                tools: Vec::new(),
                env: BTreeMap::new(),
                inherited_env: std::collections::BTreeSet::new(),
                unset_env: std::collections::BTreeSet::new(),
                execution_info: BTreeMap::new(),
                expanded_mnemonic: "Mapped".to_string(),
                expander: Arc::new(FixedExpander),
            }))
        };

        let base = make_md(
            vec![
                ("left".into(), dir_a.clone()),
                ("right".into(), dir_b.clone()),
            ],
            vec![
                ("primary".into(), out_a.clone()),
                ("secondary".into(), out_b.clone()),
            ],
        );
        let swapped_inputs = make_md(
            vec![
                ("left".into(), dir_b.clone()),
                ("right".into(), dir_a.clone()),
            ],
            vec![
                ("primary".into(), out_a.clone()),
                ("secondary".into(), out_b.clone()),
            ],
        );
        let renamed_input_key = make_md(
            vec![
                ("lhs".into(), dir_a.clone()),
                ("right".into(), dir_b.clone()),
            ],
            vec![
                ("primary".into(), out_a.clone()),
                ("secondary".into(), out_b.clone()),
            ],
        );
        let swapped_outputs = make_md(
            vec![
                ("left".into(), dir_a.clone()),
                ("right".into(), dir_b.clone()),
            ],
            vec![
                ("primary".into(), out_b.clone()),
                ("secondary".into(), out_a.clone()),
            ],
        );

        assert_ne!(base.action_key(), swapped_inputs.action_key());
        assert_ne!(base.action_key(), renamed_input_key.action_key());
        assert_ne!(base.action_key(), swapped_outputs.action_key());
    }
}
