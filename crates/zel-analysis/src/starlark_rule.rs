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

//! Execution of Starlark rule implementations (`StarlarkRuleConfiguredTargetUtil`,
//! `StarlarkRuleContext`, `StarlarkActionFactory`).
//!
//! [`analyze_starlark_rule`] builds a real `ctx` (a host object whose attributes and methods
//! are served by this module), invokes the `implementation` function with it, and turns the
//! returned providers plus the registered actions into a [`ConfiguredTarget`].
//!
//! Layout (textually included): `starlark_rule_host.rs` (attribute access / indexing),
//! `starlark_rule_actions.rs` (ctx/actions/runfiles/template_dict methods),
//! `starlark_rule_driver.rs` (attribute conversion, implementation call, provider handling).

use crate::args::{args_host_method, args_method, ArgsBuilder};
use crate::build_setting_type::BuildSettingType;
use crate::location::{
    expand_locations_with_mapping, expand_make_variables, expand_with_locations, shell_tokenize,
    LocationMode,
};
use crate::objects::*;
use crate::{
    Action, ActionConflict, ActionGraph, ActionKind, Artifact, ArtifactRoot, BuildConfigurationKey,
    CommandLineArgs, ConfiguredTarget, DefaultInfo, FileContent, NestedArtifacts, OutputGroupInfo,
    ParamFileFormat, ResourceSet, Runfiles,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use zel_cmdline::Label;
use zel_packages::attr::{AttrType, AttrValue, Attribute};
use zel_packages::rule_class::StarlarkRuleSpec;
use zel_packages::RuleInstance;
use zel_starlark::{
    BigInt, Depset, DepsetOrder, EvalContext, StarlarkDict, StarlarkError, StarlarkList,
    StructValue, Value,
};
use zel_vfs::PathFragment;

/// Resolves dependencies (and `config_setting`s) to analysed configured targets.
pub trait DepResolver: Send + Sync {
    /// Announces that `labels` are about to be looked up in `cfg`, one after the other, so a
    /// resolver may analyze them concurrently first. Only a hint: the lookups follow in order
    /// and produce the results and errors.
    fn prefetch_configured_targets(&self, _labels: &[Label], _cfg: &BuildConfigurationKey) {}

    /// Whether `prefetch_configured_targets` does anything; when it does not, the work of finding
    /// what to prefetch is skipped.
    fn prefetches_dependencies(&self) -> bool {
        true
    }

    /// Runs `f`, a lookup whose result is only used to decide what to prefetch: a cycle it finds
    /// is not marked as reported, so the lookup that follows reports it in full.
    fn speculatively(&self, f: &mut dyn FnMut()) {
        f();
    }

    /// Applies platform mappings to a newly created configuration.
    fn map_platform_configuration(
        &self,
        cfg: &BuildConfigurationKey,
    ) -> Result<BuildConfigurationKey, String> {
        Ok(cfg.clone())
    }

    fn scope_configuration(
        &self,
        _label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Result<BuildConfigurationKey, String> {
        Ok(cfg.clone())
    }

    /// Resolves execution-platform and target properties for an action's execution group.
    fn execution_properties(
        &self,
        _rule: &RuleInstance,
        _cfg: &BuildConfigurationKey,
        _platform: Option<&str>,
        _group: Option<&str>,
    ) -> Result<BTreeMap<String, String>, String> {
        Ok(BTreeMap::new())
    }

    /// `RuleConfiguredTargetBuilder`'s `AllowlistChecker`s for a Starlark rule target: `Err` is a
    /// rule error (reported like any other analysis failure of the rule).
    fn check_rule_allowlists(&self, _rule: &RuleInstance) -> Result<(), String> {
        Ok(())
    }

    /// Memo of Starlark transition results (`StarlarkTransitionCache`), if the resolver keeps one.
    fn transition_cache(&self) -> Option<&crate::transition::TransitionCache> {
        None
    }

    /// The package loader behind this resolver (`genquery` evaluates its query against it).
    fn package_loader(&self) -> Option<Arc<zel_packages::PackageLoader>> {
        None
    }

    /// Returns configured direct dependencies already analyzed for `label` in `cfg`.
    fn constraint_dependency_targets(
        &self,
        _label: &Label,
        _cfg: &BuildConfigurationKey,
    ) -> Vec<(String, Arc<ConfiguredTarget>)> {
        Vec::new()
    }

    /// The number of distinct labels reachable from `label` through attribute dependencies that
    /// were analyzed with `--evaluating_for_analysis_test` (Bazel's `TransitiveLabelsInfo`),
    /// including `label` itself. `None` when the resolver does not record dependency edges.
    fn transitive_analysis_test_label_count(
        &self,
        _label: &Label,
        _cfg: &BuildConfigurationKey,
    ) -> Option<usize> {
        None
    }

    /// Returns the configured target for `label` analysed in `cfg`.
    fn configured_target(
        &self,
        label: &Label,
        cfg: &BuildConfigurationKey,
    ) -> Result<Arc<ConfiguredTarget>, String>;

    /// Validates a direct dependency edge (visibility, `testonly`); the default accepts all.
    fn check_dependency(
        &self,
        _consumer: &RuleInstance,
        _attr: &str,
        _dep: &ConfiguredTarget,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Validates a rule attribute dependency with an optional `.bzl` origin for private aspect
    /// attributes. Other dependency checks keep using the rule's own definition.
    fn check_dependency_with_private_attr_origin(
        &self,
        consumer: &RuleInstance,
        attr: &str,
        dep: &ConfiguredTarget,
        _origin: Option<&Label>,
    ) -> Result<(), String> {
        self.check_dependency(consumer, attr, dep)
    }

    /// `(apparent name, canonical name)` entries of the repository mapping of the repository
    /// with canonical name `repo` (empty string = main repository). Used for the runfiles
    /// `_repo_mapping` manifest (`RepoMappingManifestAction`).
    fn repo_mapping_entries(&self, _repo: &str) -> Vec<(String, String)> {
        Vec::new()
    }

    /// The root module's `repo_name` (`BuiltinRestriction`'s `moduleRepoName`); `None` without
    /// Bzlmod.
    fn root_module_repo_name(&self) -> Option<String> {
        None
    }

    /// Canonical repository names of the packages transitively loaded by the configured target
    /// `label` in `cfg` (deterministic per target, independent of what else was loaded so far).
    fn loaded_package_repos(&self, _label: &Label, _cfg: &BuildConfigurationKey) -> Vec<String> {
        Vec::new()
    }

    /// The loaded rule instance behind `label` (`None` for files, package groups, ...).
    /// Needed to apply aspects (`ctx.rule`).
    fn rule_instance(&self, _label: &Label) -> Result<Option<RuleInstance>, String> {
        Ok(None)
    }

    /// The generating rule of an output file, if `label` names one.
    fn generating_rule(&self, _label: &Label) -> Result<Option<Label>, String> {
        Ok(None)
    }

    /// `ctx.target_platform_has_constraint(constraint_value)`: whether the target platform of
    /// `cfg` has the constraint value `value`.
    fn target_platform_has_constraint(
        &self,
        _cfg: &BuildConfigurationKey,
        _value: &Label,
    ) -> Result<bool, String> {
        Err("platform queries are not available".to_string())
    }

    /// Memoization of aspect applications, keyed by an opaque string.
    fn aspect_cache_get(&self, _key: &str) -> Option<Arc<ConfiguredTarget>> {
        None
    }

    fn aspect_cache_put(&self, _key: String, _value: Arc<ConfiguredTarget>) {}

    /// Scopes dependency recording to `(label, cfg)` while evaluating an aspect on that target
    /// so aspect-added dependencies (e.g., private `_tool` / label attributes and aspect
    /// toolchains) are recorded for reachability without modifying rule-analysis cycle stacks or
    /// `direct_deps`.
    fn push_aspect_owner(&self, _label: &Label, _cfg: &BuildConfigurationKey) {}

    fn pop_aspect_owner(&self) {}

    /// Resolves the toolchains `toolchains` (raw `aspect(toolchains = ...)` values) for an aspect
    /// applied to `owner` in `cfg`: toolchain type → `ToolchainInfo` plus extra Make variables.
    #[allow(clippy::type_complexity)]
    fn aspect_toolchains(
        &self,
        _owner: &Label,
        _toolchains: &[Value],
        _exec_compatible_with: &[String],
        _cfg: &BuildConfigurationKey,
    ) -> Result<(BTreeMap<String, Value>, BTreeMap<String, String>), String> {
        Err("toolchain resolution is not available for aspects".to_string())
    }

    /// Resolves the execution platform, default toolchains, Make variables, and `exec_groups` for
    /// `def` applied to `owner` in `cfg` (`AspectFunction.getUnloadedToolchainContextsInputs`).
    fn resolve_aspect_exec_context(
        &self,
        owner: &Label,
        def: &zel_packages::aspect::AspectDef,
        cfg: &BuildConfigurationKey,
    ) -> Result<Option<AspectExecResolution>, String> {
        if !def.toolchains.is_empty() {
            let (toolchains, extra_make_variables) =
                self.aspect_toolchains(owner, &def.toolchains, &def.exec_compatible_with, cfg)?;
            return Ok(Some(AspectExecResolution {
                toolchains,
                extra_make_variables,
                ..Default::default()
            }));
        }
        Ok(None)
    }
}

/// Resolved toolchain and `exec_group` context for an aspect instance.
#[derive(Clone, Default)]
pub struct AspectExecResolution {
    pub exec_platform: Option<String>,
    pub toolchains: BTreeMap<String, Value>,
    pub toolchain_targets: BTreeMap<String, Arc<ConfiguredTarget>>,
    pub extra_make_variables: BTreeMap<String, String>,
    pub exec_group_platforms: BTreeMap<String, String>,
    pub exec_group_toolchains: BTreeMap<String, BTreeMap<String, Value>>,
    pub exec_group_toolchain_targets: BTreeMap<String, BTreeMap<String, Arc<ConfiguredTarget>>>,
}

/// Inputs of rule analysis beyond the rule itself.
#[derive(Clone)]
pub struct AnalysisInputs {
    pub resolver: Arc<dyn DepResolver>,
    /// Defining `.bzl` file used for visibility checks on private aspect attributes.
    pub private_attr_visibility_origin: Option<Label>,
    /// Resolved toolchains: toolchain-type label → `ToolchainInfo` instance (or `None` for
    /// optional toolchains that did not resolve). Keyed by canonical label string.
    pub toolchains: BTreeMap<String, Value>,
    pub toolchain_targets: BTreeMap<String, Arc<ConfiguredTarget>>,
    /// Extra Make variables (from toolchains' `TemplateVariableInfo`).
    pub extra_make_variables: BTreeMap<String, String>,
    pub workspace_name: String,
    /// TARGET_CPU computed from the target platform.
    pub target_cpu: Option<String>,
    /// `--allow_unresolved_symlinks`.
    pub allow_unresolved_symlinks: bool,
    /// `--incompatible_compact_repo_mapping_manifest` (default true).
    pub compact_repo_mapping: bool,
    /// The execution platform label (canonical) used for `cfg = "exec"` dependencies
    /// (`ExecutionTransitionFactory`); defaults to the host platform.
    pub exec_platform: Option<String>,
    /// Exec group name → (toolchain type → `ToolchainInfo`).
    pub exec_group_toolchains: BTreeMap<String, BTreeMap<String, Value>>,
    pub exec_group_toolchain_targets: BTreeMap<String, BTreeMap<String, Arc<ConfiguredTarget>>>,
    /// Exec group name → execution platform label.
    pub exec_group_platforms: BTreeMap<String, String>,
    /// Whether `exec_group_platforms` represents the authoritative set of exec groups declared on
    /// the target being analyzed (enables non-existent `exec_group` diagnostics).
    pub has_exec_groups_context: bool,
    /// `--incompatible_allow_tags_propagation` (default true).
    pub allow_tags_propagation: bool,
    /// `--experimental_sibling_repository_layout` (default false).
    pub sibling_repository_layout: bool,
    pub nested_set_depth_limit: i32,
    /// Collects what each aspect step contributed (`base target label`, contribution) while
    /// aspects are applied, so the caller can attach the top-level ones to the root target.
    pub aspect_steps: Arc<Mutex<Vec<(Label, crate::TopLevelAspect)>>>,
}

impl AnalysisInputs {
    pub fn new(resolver: Arc<dyn DepResolver>) -> Self {
        Self {
            resolver,
            private_attr_visibility_origin: None,
            toolchains: BTreeMap::new(),
            toolchain_targets: BTreeMap::new(),
            extra_make_variables: BTreeMap::new(),
            workspace_name: "_main".to_string(),
            target_cpu: None,
            allow_unresolved_symlinks: true,
            compact_repo_mapping: true,
            exec_platform: None,
            exec_group_toolchains: BTreeMap::new(),
            exec_group_toolchain_targets: BTreeMap::new(),
            exec_group_platforms: BTreeMap::new(),
            has_exec_groups_context: false,
            allow_tags_propagation: true,
            sibling_repository_layout: false,
            nested_set_depth_limit: 3500,
            aspect_steps: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

// ------------------------------------------------------------------------------------------
// Value helpers

pub fn mk_list(v: Vec<Value>) -> Value {
    let val = Value::List(Arc::new(Mutex::new(StarlarkList::new(v))));
    val.freeze();
    val
}

pub fn mk_dict(items: Vec<(Value, Value)>) -> Value {
    let val = Value::Dict(Arc::new(Mutex::new(
        StarlarkDict::from_entries(items).unwrap_or_default(),
    )));
    val.freeze();
    val
}

/// A builtin object of its own Starlark type (see `StructValue::new_builtin`).
pub fn mk_builtin(type_name: &str, fields: Vec<(&str, Value)>) -> Value {
    Value::Struct(Arc::new(StructValue::new_builtin(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        type_name,
    )))
}

pub fn mk_struct(fields: Vec<(&str, Value)>) -> Value {
    Value::Struct(Arc::new(StructValue::new(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )))
}

pub fn mk_depset(
    order: DepsetOrder,
    direct: Vec<Value>,
    transitive: Vec<Arc<Depset>>,
) -> Result<Value, StarlarkError> {
    Ok(Value::Depset(Arc::new(Depset::new(
        order, direct, transitive,
    )?)))
}

/// Depset of files.
pub fn files_depset(files: &[Artifact]) -> Value {
    Value::Depset(Arc::new(
        Depset::new(
            DepsetOrder::Default,
            files.iter().map(file_value).collect(),
            Vec::new(),
        )
        .expect("files are hashable"),
    ))
}

pub fn provider_instance(name: &str, fields: Vec<(&str, Value)>) -> Value {
    Value::ProviderInstance {
        provider_name: name.to_string(),
        fields: fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    }
}

fn err<T>(m: impl Into<String>) -> Result<T, StarlarkError> {
    Err(StarlarkError(m.into()))
}

fn sequence(v: &Value) -> Option<Vec<Value>> {
    match v {
        Value::List(_) | Value::Tuple(_) => zel_starlark::eval::builtins::value_to_sequence(v).ok(),
        Value::Depset(d) => Some(d.to_list()),
        _ => None,
    }
}

fn type_name(v: &Value) -> &'static str {
    v.type_name()
}

fn files_in(v: &Value, what: &str) -> Result<Vec<Artifact>, StarlarkError> {
    let Some(items) = sequence(v) else {
        return err(format!(
            "expected value of type 'sequence or depset' for {what} but got {} instead",
            type_name(v)
        ));
    };
    items
        .iter()
        .map(|i| {
            artifact_of(i).ok_or_else(|| {
                StarlarkError(format!(
                    "expected value of type 'File' for a member of parameter '{what}' but got {} instead",
                    type_name(i)
                ))
            })
        })
        .collect()
}

/// Like [`files_in`], keeping a depset as the shared set it is instead of flattening it into every
/// action that uses it.
fn files_in_set(
    v: &Value,
    what: &str,
) -> Result<crate::action_inputs::ActionInputs, StarlarkError> {
    let flat = files_in(v, what)?;
    let mut out = crate::action_inputs::ActionInputs::new();
    match v {
        Value::Depset(d) => out.extend_set(d.clone()),
        _ => out.extend(flat),
    }
    Ok(out)
}

/// The node graph of a depset of files, as Bazel's `NestedSet` exposes it: direct files (singleton
/// children are hoisted into them) and the other non-empty children, each identified by the
/// depset's id. `None` if some member is not a file.
pub fn nested_artifacts(v: &Value) -> Option<Arc<NestedArtifacts>> {
    fn node(
        d: &zel_starlark::types::depset::Depset,
        memo: &mut std::collections::HashMap<u64, Option<Arc<NestedArtifacts>>>,
    ) -> Option<Arc<NestedArtifacts>> {
        if let Some(done) = memo.get(&d.id) {
            return done.clone();
        }
        let mut direct = Vec::new();
        for v in &d.direct {
            direct.push(artifact_of(v)?);
        }
        let mut transitive = Vec::new();
        for t in &d.transitive {
            match t.depth() {
                0 => {}
                1 => {
                    // One leaf per file, as `NestedSetBuilder` keeps.
                    let a = artifact_of(t.singleton()?)?;
                    if !direct.contains(&a) {
                        direct.push(a);
                    }
                }
                _ => transitive.push(node(t, memo)?),
            }
        }
        let n = Some(Arc::new(NestedArtifacts {
            id: d.id,
            direct,
            transitive,
        }));
        memo.insert(d.id, n.clone());
        n
    }
    match v {
        Value::Depset(d) if d.depth() >= 2 => node(d, &mut Default::default()),
        _ => None,
    }
}

fn dedup(files: Vec<Artifact>) -> Vec<Artifact> {
    let mut seen = BTreeSet::new();
    files
        .into_iter()
        .filter(|a| seen.insert(a.exec_path.path_string().to_string()))
        .collect()
}

/// Legacy-model files of a configured target (`FileProvider.getFilesToBuild`).
pub fn target_files(ct: &ConfiguredTarget) -> Vec<Artifact> {
    ct.default_info.files.clone()
}

// ------------------------------------------------------------------------------------------
// Context state

struct CtxState {
    rule: RuleInstance,
    label: Label,
    cfg: BuildConfigurationKey,
    inputs: AnalysisInputs,
    pkg_dir: PathFragment,
    output_to_genfiles: bool,
    exec_groups: BTreeSet<String>,
    /// attribute name → resolved dependency targets.
    deps: BTreeMap<String, Vec<Arc<ConfiguredTarget>>>,
    attr_struct: Value,
    file_struct: Value,
    files_struct: Value,
    executable_struct: Value,
    outputs_struct: Value,
    /// Artifacts predeclared by the rule class (`outputs`, `attr.output`).
    predeclared: Vec<Artifact>,
    /// Names of the rule's `attr.label_list` attributes (`ctx.expand_location` only mixes in
    /// `srcs`/`deps`/`implementation_deps`/`tools` when they are label lists).
    label_list_attrs: BTreeSet<String>,
    default_executable: Option<Artifact>,
    default_executable_accessed: Mutex<bool>,
    actions: Mutex<Vec<Action>>,
    graph: Mutex<ActionGraph>,
    declared_trees: Mutex<BTreeSet<String>>,
    declared_files: Mutex<BTreeSet<String>>,
    declared_artifacts: Mutex<Vec<Artifact>>,
    artifact_origins: Mutex<BTreeMap<String, String>>,
    rule_errors: Mutex<Vec<String>>,
    /// `RuleContext.getRequiredConfigFragments`: user-defined Make variables looked up so far.
    required_defines: Arc<Mutex<Vec<String>>>,
    make_vars: BTreeMap<String, String>,
    frozen: Mutex<bool>,
    /// Unique identity of this context, carried by `Host("ctx", id)` values so a context
    /// returned from another rule is not resolved against the current rule's state.
    ctx_id: String,
    /// `ctx.rule` for aspects (`attr`, `file`, `files`, `executable`, `kind`).
    rule_struct: Option<Value>,
    /// `ctx.aspect_ids` for aspects.
    aspect_ids: Vec<String>,
    /// Fragments declared by the running aspect (`aspect(fragments = [...])`); empty for rules.
    aspect_fragments: Vec<String>,
    /// Toolchains declared by the running aspect (`aspect(toolchains = [...])`); empty for rules.
    aspect_toolchains_declared: Vec<Value>,
    /// Base target's toolchains / exec groups exposed on `ctx.rule.toolchains` / `ctx.rule.exec_groups`.
    base_toolchains: BTreeMap<String, Value>,
    base_exec_groups: BTreeSet<String>,
    base_exec_group_toolchains: BTreeMap<String, BTreeMap<String, Value>>,
    base_exec_group_platforms: BTreeMap<String, String>,
    /// `ctx.split_attr` (rules only; `None` in aspects).
    split_attr: Value,
    /// True while executing a `subrule(...)` implementation (`SubruleContext`: always `ArtifactRoot::Bin`).
    in_subrule: std::sync::atomic::AtomicBool,
    /// Configurations other than the rule's own that Starlark holds `configuration` values for
    /// (`Host("configuration", "<n>")` is `configurations[n - 1]`; `"0"` is `cfg`).
    configurations: Mutex<Vec<BuildConfigurationKey>>,
    /// Active `subrule_ctx` scopes (innermost last): `(ctx id, subrule definition)`. A
    /// `subrule_ctx` is locked (inaccessible) once its subrule returns and is popped.
    subrule_scopes: Mutex<Vec<(u64, Arc<zel_packages::aspect::SubruleDef>)>>,
    /// Subrules declared by the running aspect (`aspect(subrules = [...])`); empty for rules.
    aspect_subrules: Vec<Value>,
    /// `ctx.super()` bookkeeping (`StarlarkRuleContext.ruleClassUnderEvaluation` / `superCalled`).
    super_state: Mutex<SuperState>,
}

/// Position in a rule's `parent` chain while its implementation functions run.
#[derive(Default)]
struct SuperState {
    /// Number of `ctx.super()` calls currently on the stack: 0 while the rule's own
    /// implementation runs, `n` while the `n`-th ancestor's implementation runs.
    depth: usize,
    /// Whether the implementation running at `depth` has called `ctx.super()`.
    called: bool,
}

impl CtxState {
    /// `RuleContext.getRequiredConfigFragments`: a looked-up Make variable that `--define` sets is
    /// a required define (built-in variables such as `COMPILATION_MODE` are not).
    fn note_make_variable(&self, name: &str) {
        if self.cfg.user_defines.contains_key(name) {
            let mut defines = self.required_defines.lock().unwrap();
            if !defines.iter().any(|d| d == name) {
                defines.push(name.to_string());
            }
        }
    }

    /// `RepositoryMapping` for the package of this target (used for label parsing in
    /// `expand_location`, `package_relative_label`, `toolchains[...]`, etc.).
    pub fn repo_mapping(&self) -> zel_cmdline::RepositoryMapping {
        let owner = self.label.package_identifier().repository();
        let entries = self.inputs.resolver.repo_mapping_entries(owner.name());
        let ordered: Vec<(String, zel_cmdline::RepositoryName)> = entries
            .into_iter()
            .map(|(a, c)| {
                let r = if c.is_empty() {
                    zel_cmdline::RepositoryName::main()
                } else {
                    zel_cmdline::RepositoryName::create_unvalidated(&c)
                };
                (a, r)
            })
            .collect();
        zel_cmdline::RepositoryMapping::new_ordered(ordered, owner.clone())
    }

    /// Repo-mapping manifest entries for `runfiles` of this target (`RepoMappingManifestAction`).
    pub fn repo_mapping_for(&self, rf: &Runfiles) -> Vec<(String, String, String)> {
        let resolver = self.inputs.resolver.clone();
        let extra_sources = self
            .inputs
            .resolver
            .loaded_package_repos(&self.label, &self.cfg);
        crate::repo_mapping::repo_mapping_entries_with_sources(
            &move |r: &str| resolver.repo_mapping_entries(r),
            &self.inputs.workspace_name,
            rf,
            self.label.package_identifier().repository().name(),
            &extra_sources,
            self.inputs.compact_repo_mapping,
        )
    }

    /// A `BuildConfigurationValue` as seen by Starlark. A configuration with the rule's own
    /// output directory is the rule's `ctx.configuration`.
    fn configuration_value(&self, cfg: &BuildConfigurationKey) -> Value {
        if *cfg == self.cfg {
            return Value::Host("configuration".into(), "0".into());
        }
        let mut others = self.configurations.lock().unwrap();
        let idx = match others.iter().position(|c| c == cfg) {
            Some(i) => i,
            None => {
                others.push(cfg.clone());
                others.len() - 1
            }
        };
        Value::Host("configuration".into(), (idx + 1).to_string())
    }
    /// The configuration a `configuration` value stands for.
    fn configuration_of(&self, v: &Value) -> Option<BuildConfigurationKey> {
        match v {
            Value::Host(k, id) if k == "configuration" => match id.parse::<usize>().ok()? {
                0 => Some(self.cfg.clone()),
                n => self.configurations.lock().unwrap().get(n - 1).cloned(),
            },
            _ => None,
        }
    }
    fn bin_dir_in(&self, cfg: &BuildConfigurationKey) -> String {
        Artifact::bin_dir_for_repo(
            &cfg.mnemonic(),
            self.label.package_identifier().repository(),
            self.inputs.sibling_repository_layout,
        )
    }
    fn genfiles_dir_in(&self, cfg: &BuildConfigurationKey) -> String {
        Artifact::output_dir_for_repo(
            &cfg.mnemonic(),
            self.label.package_identifier().repository(),
            self.inputs.sibling_repository_layout,
            cfg.genfiles_root(),
        )
    }
    /// Declares an artifact under `cfg`'s output directory (`RuleContext.getDerivedArtifact`
    /// with that configuration's root).
    fn derived_in(&self, cfg: &BuildConfigurationKey, rel: PathFragment) -> Artifact {
        Artifact::derived_in_root_with_layout(
            &cfg.mnemonic(),
            ArtifactRoot::Bin,
            rel,
            self.label.clone(),
            self.inputs.sibling_repository_layout,
        )
    }
    /// An artifact at an exact root-relative path (`getShareableArtifact`): no `external/<repo>/`
    /// prefix is added, so the caller's path is what appears below the bin directory.
    fn shareable(&self, cfg: Option<&BuildConfigurationKey>, rel: PathFragment) -> Artifact {
        Artifact::derived_in_root_unprefixed(
            &cfg.unwrap_or(&self.cfg).mnemonic(),
            if cfg.is_some() {
                ArtifactRoot::Bin
            } else {
                self.root()
            },
            rel,
            self.label.clone(),
            self.inputs.sibling_repository_layout,
        )
    }
    fn bin_dir(&self) -> String {
        Artifact::bin_dir_for_repo(
            &self.cfg.mnemonic(),
            self.label.package_identifier().repository(),
            self.inputs.sibling_repository_layout,
        )
    }
    fn genfiles_dir(&self) -> String {
        Artifact::output_dir_for_repo(
            &self.cfg.mnemonic(),
            self.label.package_identifier().repository(),
            self.inputs.sibling_repository_layout,
            self.cfg.genfiles_root(),
        )
    }
    fn root(&self) -> ArtifactRoot {
        if self.output_to_genfiles && !self.in_subrule.load(std::sync::atomic::Ordering::Relaxed) {
            self.cfg.genfiles_root()
        } else {
            ArtifactRoot::Bin
        }
    }
    fn package_directory(&self) -> PathFragment {
        let repo = self.label.package_identifier().repository();
        if repo.is_main() || self.inputs.sibling_repository_layout {
            self.pkg_dir.clone()
        } else {
            let pkg = self.pkg_dir.path_string();
            if pkg.is_empty() {
                PathFragment::create(&format!("external/{}", repo.name()))
            } else {
                PathFragment::create(&format!("external/{}/{pkg}", repo.name()))
            }
        }
    }
    fn derived(&self, rel: PathFragment) -> Artifact {
        Artifact::derived_in_root_with_layout(
            &self.cfg.mnemonic(),
            self.root(),
            rel,
            self.label.clone(),
            self.inputs.sibling_repository_layout,
        )
    }
    fn check_mutable(&self, what: &str) -> Result<(), StarlarkError> {
        if *self.frozen.lock().unwrap() {
            return err(format!(
                "cannot call {what}() after the rule implementation function has returned (the context is frozen)"
            ));
        }
        Ok(())
    }
    fn register(&self, mut a: Action) -> Result<(), StarlarkError> {
        a.owner_kind = self.rule.rule_class.clone();
        a.owner_config = self.cfg.short_hash();
        a.owner_is_tool = self.cfg.is_exec;
        if a.exec_platform.is_none() {
            a.exec_platform = a
                .exec_group
                .as_deref()
                .and_then(|g| self.inputs.exec_group_platforms.get(g))
                .or(self.inputs.exec_platform.as_ref())
                .cloned();
        }
        a.exec_properties = self
            .inputs
            .resolver
            .execution_properties(
                &self.rule,
                &self.cfg,
                a.exec_platform.as_deref(),
                a.exec_group.as_deref(),
            )
            .map_err(StarlarkError)?
            .into();
        if self.inputs.allow_tags_propagation && matches!(a.kind, ActionKind::Spawn { .. }) {
            crate::action::propagate_rule_tags(&self.rule, &mut a.execution_requirements);
        }
        a.apply_modify_execution_info(&self.cfg);
        a.apply_configuration_env(&self.cfg);
        a.inputs.dedup();
        self.graph
            .lock()
            .unwrap()
            .register(&a)
            .map_err(|ActionConflict { message, .. }| StarlarkError(message))?;
        self.actions.lock().unwrap().push(a);
        Ok(())
    }

    fn record_declared_artifact(&self, artifact: Artifact) {
        let exec_path = artifact.exec_path.path_string().to_string();
        self.declared_artifacts.lock().unwrap().push(artifact);
        if self
            .cfg
            .bool_option("experimental_extended_sanity_checks", false)
        {
            self.artifact_origins
                .lock()
                .unwrap()
                .entry(exec_path)
                .or_insert_with(|| std::backtrace::Backtrace::force_capture().to_string());
        }
    }

    /// `StarlarkProviderValidationUtil.validateArtifacts`: checks for tree/file conflicts and
    /// declared non-source artifacts with no generating action.
    fn validate_artifacts(&self) -> Result<(), String> {
        let trees = self.declared_trees.lock().unwrap();
        let files = self.declared_files.lock().unwrap();
        let conflicts: Vec<String> = self
            .declared_artifacts
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.is_tree_artifact && files.contains(a.exec_path.path_string()))
            .map(|a| a.root_relative_path.path_string().to_string())
            .collect();
        if !conflicts.is_empty() {
            return Err(format!(
                "The following directories were also declared as files:\n{}",
                conflicts.join("\n")
            ));
        }
        drop(trees);
        drop(files);

        let graph = self.graph.lock().unwrap();
        let extended_sanity_checks = self
            .cfg
            .bool_option("experimental_extended_sanity_checks", false);
        let artifact_origins = self.artifact_origins.lock().unwrap().clone();
        let mut orphans: Vec<String> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut check_art = |a: &Artifact| {
            let ep = a.exec_path.path_string();
            if !a.is_source && seen.insert(ep.to_string()) && graph.generating_action(ep).is_none()
            {
                let mut orphan = a.root_relative_path.path_string().to_string();
                if extended_sanity_checks {
                    let origin = artifact_origins.get(ep).cloned().unwrap_or_else(|| {
                        self.rule
                            .extra
                            .location
                            .as_ref()
                            .map(|location| format!("Declared while analyzing {location}"))
                            .unwrap_or_else(|| "Origin stack unavailable".to_string())
                    });
                    orphan.push_str("\nOrigin stack:\n");
                    orphan.push_str(&origin);
                }
                orphans.push(orphan);
            }
        };
        for a in self.declared_artifacts.lock().unwrap().iter() {
            check_art(a);
        }
        for a in &self.predeclared {
            check_art(a);
        }
        if *self.default_executable_accessed.lock().unwrap() {
            if let Some(exe) = &self.default_executable {
                check_art(exe);
            }
        }
        if !orphans.is_empty() {
            return Err(format!(
                "The following files have no generating action:\n{}",
                orphans.join("\n")
            ));
        }
        Ok(())
    }
}

fn arg<'a>(
    pos: &'a [Value],
    kw: &'a BTreeMap<String, Value>,
    i: usize,
    name: &str,
) -> Option<&'a Value> {
    kw.get(name).or_else(|| pos.get(i))
}

fn check_kwargs(
    func: &str,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
    names: &[&str],
) -> Result<(), StarlarkError> {
    for k in kw.keys() {
        if !names.contains(&k.as_str()) {
            return err(format!("{func}() got unexpected keyword argument '{k}'"));
        }
    }
    if pos.len() > names.len() {
        return err(format!(
            "{func}() accepts no more than {} positional argument{} but got {}",
            names.len(),
            if names.len() == 1 { "" } else { "s" },
            pos.len()
        ));
    }
    for (i, _) in pos.iter().enumerate() {
        if kw.contains_key(names[i]) {
            return err(format!(
                "{func}() got multiple values for parameter '{}'",
                names[i]
            ));
        }
    }
    Ok(())
}

fn none_or(v: Option<&Value>) -> Option<&Value> {
    match v {
        Some(Value::None) | None => None,
        Some(x) => Some(x),
    }
}

fn want_str(v: &Value, func: &str, param: &str) -> Result<String, StarlarkError> {
    match v {
        Value::String(s) => Ok(s.clone()),
        o => err(format!(
            "in call to {func}(), parameter '{param}' got value of type '{}', want 'string'",
            type_name(o)
        )),
    }
}

fn want_file(v: &Value, func: &str, param: &str) -> Result<Artifact, StarlarkError> {
    artifact_of(v).ok_or_else(|| {
        StarlarkError(format!(
            "in call to {func}(), parameter '{param}' got value of type '{}', want 'File'",
            type_name(v)
        ))
    })
}

fn str_dict(v: &Value, what: &str) -> Result<BTreeMap<String, String>, StarlarkError> {
    let Value::Dict(d) = v else {
        return err(format!(
            "expected value of type 'dict' for {what} but got {}",
            type_name(v)
        ));
    };
    let mut m = BTreeMap::new();
    for (k, v) in d.lock().unwrap().items() {
        match (k, v) {
            (Value::String(k), Value::String(v)) => {
                m.insert(k, v);
            }
            _ => return err(format!("expected dict of strings for {what}")),
        }
    }
    Ok(m)
}

/// Like [`str_dict`] but keeps the dict's insertion order.
fn str_dict_ordered(v: &Value, what: &str) -> Result<Vec<(String, String)>, StarlarkError> {
    let Value::Dict(d) = v else {
        return err(format!(
            "expected value of type 'dict' for {what} but got {}",
            type_name(v)
        ));
    };
    let mut m: Vec<(String, String)> = Vec::new();
    for (k, v) in d.lock().unwrap().items() {
        match (k, v) {
            (Value::String(k), Value::String(v)) => m.push((k, v)),
            _ => return err(format!("expected dict of strings for {what}")),
        }
    }
    Ok(m)
}

include!("starlark_rule_host.rs");
include!("cc_native.rs");
include!("java_native.rs");
include!("py_native.rs");
include!("starlark_rule_actions.rs");
include!("starlark_rule_driver.rs");
include!("starlark_rule_aspect.rs");

#[cfg(test)]
mod java_native_tests {
    use super::*;

    struct MapPlatformResolver {
        platforms: BTreeMap<String, Arc<ConfiguredTarget>>,
    }

    impl DepResolver for MapPlatformResolver {
        fn configured_target(
            &self,
            label: &Label,
            _cfg: &BuildConfigurationKey,
        ) -> Result<Arc<ConfiguredTarget>, String> {
            self.platforms
                .get(&label.canonical_form())
                .cloned()
                .ok_or_else(|| format!("missing platform {}", label.canonical_form()))
        }
    }

    fn make_platform_ct(
        label_str: &str,
        os_constraint: Option<(&str, &str)>,
    ) -> Arc<ConfiguredTarget> {
        let label = Label::parse_canonical(label_str).unwrap();
        let mut ct = ConfiguredTarget::new(
            label.clone(),
            BuildConfigurationKey::target("k8", "fastbuild").to_core_only(),
            "platform".into(),
        );
        let mut constraints = Vec::new();
        if let Some((setting, value)) = os_constraint {
            constraints.push((
                Value::Label(Label::parse_canonical(setting).unwrap()),
                Value::Label(Label::parse_canonical(value).unwrap()),
            ));
        }
        ct.providers.insert(
            "PlatformInfo".into(),
            provider_instance(
                "PlatformInfo",
                vec![
                    ("label", Value::Label(label)),
                    ("constraints", mk_dict(constraints)),
                ],
            ),
        );
        Arc::new(ct)
    }

    #[test]
    fn strict_deps_mode_normalizes_default_and_strict_and_rejects_unknown() {
        assert_eq!(normalize_strict_deps_mode(None).unwrap(), "ERROR");
        assert_eq!(
            normalize_strict_deps_mode(Some(&Value::String("default".into()))).unwrap(),
            "ERROR"
        );
        assert_eq!(
            normalize_strict_deps_mode(Some(&Value::String("strict".into()))).unwrap(),
            "ERROR"
        );
        assert_eq!(
            normalize_strict_deps_mode(Some(&Value::String("warn".into()))).unwrap(),
            "WARN"
        );
        assert_eq!(
            normalize_strict_deps_mode(Some(&Value::String("off".into()))).unwrap(),
            "OFF"
        );
        assert!(normalize_strict_deps_mode(Some(&Value::String("bogus".into()))).is_err());
    }

    #[test]
    fn utf8_env_follows_execution_or_host_os_not_target_platforms() {
        let mac_exec = make_platform_ct(
            "//pkg:macos_exec",
            Some(("@@platforms+//os:os", "@@platforms+//os:macos")),
        );
        let osx_exec = make_platform_ct(
            "//pkg:osx_exec",
            Some(("@@platforms//os:os", "@@platforms//os:osx")),
        );
        let linux_exec = make_platform_ct(
            "//pkg:linux_exec",
            Some(("@@platforms//os:os", "@@platforms//os:linux")),
        );
        let bare_exec = make_platform_ct("//pkg:bare_exec", None);

        let resolver: Arc<dyn DepResolver> = Arc::new(MapPlatformResolver {
            platforms: BTreeMap::from([
                (mac_exec.label.canonical_form(), mac_exec.clone()),
                (osx_exec.label.canonical_form(), osx_exec.clone()),
                (linux_exec.label.canonical_form(), linux_exec.clone()),
                (bare_exec.label.canonical_form(), bare_exec.clone()),
            ]),
        });

        // Cross-compiling to a Linux target platform on a macOS host (default/unresolved host exec
        // platform) must emit `en_US.UTF-8`, never `C.UTF-8`.
        let mut cfg_linux_target = BuildConfigurationKey::target("k8", "fastbuild");
        cfg_linux_target.platforms = vec!["@@_main//pkg:linux_target".into()].into();
        let mut inputs_default = AnalysisInputs::new(resolver.clone());
        inputs_default.exec_platform = Some("@@platforms//host:host".into());
        assert_eq!(
            utf8_env_for_inputs(&cfg_linux_target, &inputs_default, true)["LC_CTYPE"],
            "en_US.UTF-8"
        );
        assert_eq!(
            utf8_env_for_inputs(&cfg_linux_target, &inputs_default, false)["LC_CTYPE"],
            "C.UTF-8"
        );

        // Cross-compiling to a macOS target platform on a Linux host must emit `C.UTF-8`.
        let mut cfg_macos_target = BuildConfigurationKey::target("darwin_arm64", "fastbuild");
        cfg_macos_target.platforms = vec!["@@_main//pkg:macos_target".into()].into();
        assert_eq!(
            utf8_env_for_inputs(&cfg_macos_target, &inputs_default, false)["LC_CTYPE"],
            "C.UTF-8"
        );

        // Explicit execution platform OS constraints override host OS regardless of target platform.
        let mut inputs_mac_exec = AnalysisInputs::new(resolver.clone());
        inputs_mac_exec.exec_platform = Some(mac_exec.label.canonical_form());
        assert_eq!(
            utf8_env_for_inputs(&cfg_linux_target, &inputs_mac_exec, false)["LC_CTYPE"],
            "en_US.UTF-8"
        );
        let mut inputs_osx_exec = AnalysisInputs::new(resolver.clone());
        inputs_osx_exec.exec_platform = Some(osx_exec.label.canonical_form());
        assert_eq!(
            utf8_env_for_inputs(&cfg_linux_target, &inputs_osx_exec, false)["LC_CTYPE"],
            "en_US.UTF-8"
        );

        let mut inputs_linux_exec = AnalysisInputs::new(resolver.clone());
        inputs_linux_exec.exec_platform = Some(linux_exec.label.canonical_form());
        assert_eq!(
            utf8_env_for_inputs(&cfg_macos_target, &inputs_linux_exec, true)["LC_CTYPE"],
            "C.UTF-8"
        );

        // Execution platform with no `@platforms//os:os` constraint falls back to host OS
        // (`ConstraintConstants.getOsFromConstraintsOrHost`).
        let mut inputs_bare_exec = AnalysisInputs::new(resolver.clone());
        inputs_bare_exec.exec_platform = Some(bare_exec.label.canonical_form());
        assert_eq!(
            utf8_env_for_inputs(&cfg_linux_target, &inputs_bare_exec, true)["LC_CTYPE"],
            "en_US.UTF-8"
        );
        assert_eq!(
            utf8_env_for_inputs(&cfg_macos_target, &inputs_bare_exec, false)["LC_CTYPE"],
            "C.UTF-8"
        );

        // With `--incompatible_auto_exec_groups=true`, the Java toolchain exec group platform wins.
        let mut cfg_auto_eg = cfg_linux_target.clone();
        cfg_auto_eg
            .options
            .insert("incompatible_auto_exec_groups".into(), "true".into());
        let mut inputs_auto_eg = AnalysisInputs::new(resolver);
        inputs_auto_eg.exec_platform = Some(linux_exec.label.canonical_form());
        inputs_auto_eg.exec_group_platforms.insert(
            "@@bazel_tools//tools/jdk:toolchain_type".into(),
            mac_exec.label.canonical_form(),
        );
        assert_eq!(
            utf8_env_for_inputs(&cfg_auto_eg, &inputs_auto_eg, false)["LC_CTYPE"],
            "en_US.UTF-8"
        );

        // Real `ConstraintCollection` (as produced by native `platform(...)` with `parents = [...]`).
        let os_setting = provider_instance(
            "ConstraintSettingInfo",
            vec![(
                "label",
                Value::Label(Label::parse_canonical("@@platforms+//os:os").unwrap()),
            )],
        );
        let osx_val = provider_instance(
            "ConstraintValueInfo",
            vec![
                ("constraint", os_setting.clone()),
                (
                    "label",
                    Value::Label(Label::parse_canonical("@@platforms+//os:osx").unwrap()),
                ),
            ],
        );
        let parent_cc = crate::register_constraint_collection(vec![(os_setting, osx_val)], None);
        let child_cc = crate::register_constraint_collection(vec![], Some(&parent_cc));
        let child_lbl = Label::parse_canonical("//pkg:inherited_apple_box").unwrap();
        let mut child_ct = ConfiguredTarget::new(
            child_lbl.clone(),
            BuildConfigurationKey::target("k8", "fastbuild").to_core_only(),
            "platform".into(),
        );
        child_ct.providers.insert(
            "PlatformInfo".into(),
            provider_instance(
                "PlatformInfo",
                vec![
                    ("label", Value::Label(child_lbl.clone())),
                    ("constraints", child_cc),
                ],
            ),
        );
        let cc_resolver: Arc<dyn DepResolver> = Arc::new(MapPlatformResolver {
            platforms: BTreeMap::from([(child_lbl.canonical_form(), Arc::new(child_ct))]),
        });
        let mut inputs_inherited = AnalysisInputs::new(cc_resolver);
        inputs_inherited.exec_platform = Some(child_lbl.canonical_form());
        assert_eq!(
            utf8_env_for_inputs(&cfg_linux_target, &inputs_inherited, false)["LC_CTYPE"],
            "en_US.UTF-8"
        );
    }

    #[test]
    fn configuration_is_sibling_repository_layout_and_output_roots_track_flag() {
        use zel_packages::rule_class::{RuleClass, StarlarkRuleSpec};
        use zel_packages::RuleExtra;
        use zel_starlark::EvalContext;

        let mut ectx = EvalContext::new(PathFragment::empty(), None);
        *ectx.module_env.label_ctx.lock().unwrap() = Some((
            zel_cmdline::PackageIdentifier::create_in_main_repo("").unwrap(),
            zel_cmdline::RepositoryMapping::new_ordered(
                vec![],
                zel_cmdline::RepositoryName::main(),
            ),
        ));
        ectx.globals
            .insert("Label".into(), Value::BuiltinFunction("host:Label".into()));
        ectx.eval_str(
            r#"
def _impl(ctx):
    out = ctx.actions.declare_file("out.txt")
    ext_lbl = Label("@@ext//pkg:hdr.h")
    ctx.actions.write(
        output = out,
        content = "|".join([
            str(ctx.configuration.is_sibling_repository_layout()),
            ext_lbl.workspace_root,
            ctx.label.workspace_root,
            ctx.bin_dir.path,
            ctx.genfiles_dir.path,
            out.path,
            out.root.path,
            out.short_path,
        ]),
    )
    return []

def _bad_kwargs_impl(ctx):
    ctx.configuration.is_sibling_repository_layout(True)
    return []
"#,
        )
        .unwrap();
        let impl_fn = ectx.globals.get("_impl").cloned().unwrap();
        let bad_fn = ectx.globals.get("_bad_kwargs_impl").cloned().unwrap();

        let make_rule = |label_str: &str, func: Value| -> RuleInstance {
            let rc = Arc::new(RuleClass {
                name: "probe".into(),
                attrs: Default::default(),
                attr_order: vec!["name".into()],
                implicit: BTreeMap::new(),
                is_test: false,
                is_executable: false,
                open: false,
                implicit_outputs: Vec::new(),
                outputs_fn: None,
                is_starlark: true,
                build_setting: false,
                build_setting_is_flag: false,
                starlark: Some(Arc::new(StarlarkRuleSpec {
                    implementation: func,
                    parent_implementations: Vec::new(),
                    kwargs: BTreeMap::new(),
                    defined_in: "//:defs.bzl".into(),
                    definition_digest: String::new(),
                    definition_stack: Vec::new(),
                    initializers: Vec::new(),
                    build_setting_flag: false,
                    allowlist_checkers: Vec::new(),
                })),
            });
            RuleInstance {
                label: Label::parse_canonical(label_str).unwrap(),
                rule_class: "probe".into(),
                attrs: Default::default(),
                srcs: Vec::new(),
                deps: Vec::new(),
                outs: Vec::new(),
                tools: Vec::new(),
                data: Vec::new(),
                visibility: Vec::new(),
                cmd: None,
                executable: false,
                testonly: false,
                extra: RuleExtra {
                    rule_class: Some(rc),
                    ..Default::default()
                },
            }
        };

        let resolver: Arc<dyn DepResolver> = Arc::new(MapPlatformResolver {
            platforms: BTreeMap::new(),
        });
        let cfg = BuildConfigurationKey::target("k8", "fastbuild");

        let run_case = |label_str: &str, sibling: bool| -> String {
            let rule = make_rule(label_str, impl_fn.clone());
            let mut inputs = AnalysisInputs::new(resolver.clone());
            inputs.sibling_repository_layout = sibling;
            let ct = analyze_starlark_rule(&rule, &cfg, inputs).unwrap();
            let crate::ActionKind::FileWrite {
                content: crate::FileContent::Literal(body),
                ..
            } = &ct.typed_actions[0].kind
            else {
                panic!("expected literal FileWrite action");
            };
            body.clone()
        };

        assert_eq!(
            run_case("//pkg:main_t", false),
            "False|external/ext||bazel-out/k8-fastbuild/bin|bazel-out/k8-fastbuild/bin|bazel-out/k8-fastbuild/bin/pkg/out.txt|bazel-out/k8-fastbuild/bin|pkg/out.txt"
        );
        assert_eq!(
            run_case("//pkg:main_t", true),
            "True|../ext||bazel-out/k8-fastbuild/bin|bazel-out/k8-fastbuild/bin|bazel-out/k8-fastbuild/bin/pkg/out.txt|bazel-out/k8-fastbuild/bin|pkg/out.txt"
        );
        assert_eq!(
            run_case("@@ext//pkg:ext_t", false),
            "False|external/ext|external/ext|bazel-out/k8-fastbuild/bin|bazel-out/k8-fastbuild/bin|bazel-out/k8-fastbuild/bin/external/ext/pkg/out.txt|bazel-out/k8-fastbuild/bin|../ext/pkg/out.txt"
        );
        assert_eq!(
            run_case("@@ext//pkg:ext_t", true),
            "True|../ext|../ext|bazel-out/ext/k8-fastbuild/bin|bazel-out/ext/k8-fastbuild/bin|bazel-out/ext/k8-fastbuild/bin/pkg/out.txt|bazel-out/ext/k8-fastbuild/bin|../ext/pkg/out.txt"
        );

        let ext_src_default = Artifact::source_with_layout(
            PathFragment::create("pkg/hdr.h"),
            Label::parse_canonical("@@ext//pkg:hdr.h").unwrap(),
            false,
        );
        assert_eq!(
            ext_src_default.exec_path.path_string(),
            "external/ext/pkg/hdr.h"
        );
        assert_eq!(ext_src_default.short_path(), "../ext/pkg/hdr.h");

        let ext_src_sibling = Artifact::source_with_layout(
            PathFragment::create("pkg/hdr.h"),
            Label::parse_canonical("@@ext//pkg:hdr.h").unwrap(),
            true,
        );
        assert_eq!(ext_src_sibling.exec_path.path_string(), "../ext/pkg/hdr.h");
        assert_eq!(ext_src_sibling.short_path(), "../ext/pkg/hdr.h");

        let bad_rule = make_rule("//pkg:bad", bad_fn);
        let err =
            analyze_starlark_rule(&bad_rule, &cfg, AnalysisInputs::new(resolver)).unwrap_err();
        assert!(
            err.contains("is_sibling_repository_layout"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn declare_file_directory_symlink_and_short_path_in_external_repos() {
        use zel_packages::attr::{AttrType, AttrValue, Attribute};
        use zel_packages::rule_class::{RuleClass, StarlarkRuleSpec};
        use zel_packages::RuleExtra;
        use zel_starlark::EvalContext;

        struct SourceResolver {
            sibling: bool,
        }
        impl DepResolver for SourceResolver {
            fn configured_target(
                &self,
                label: &Label,
                cfg: &BuildConfigurationKey,
            ) -> Result<Arc<ConfiguredTarget>, String> {
                let rel = label
                    .package_identifier()
                    .package_fragment()
                    .get_relative_str(label.name());
                let art = Artifact::source_with_layout(rel, label.clone(), self.sibling);
                let mut ct =
                    ConfiguredTarget::new(label.clone(), cfg.clone(), "source file".to_string());
                ct.default_info.files = vec![art];
                Ok(Arc::new(ct))
            }
        }

        let mut ectx = EvalContext::new(PathFragment::empty(), None);
        ectx.eval_str(
            r#"
def _impl(ctx):
    f = ctx.actions.declare_file("sub/a.txt")
    sib_src = ctx.actions.declare_file("b.txt", sibling = ctx.file.src)
    sib_der = ctx.actions.declare_file("c.txt", sibling = f)
    d = ctx.actions.declare_directory("sub_dir")
    sym = ctx.actions.declare_symlink("sub_sym")
    ctx.actions.write(f, "a")
    ctx.actions.write(sib_src, "b")
    ctx.actions.write(sib_der, "c")
    ctx.actions.run_shell(outputs = [d], command = "mkdir -p \"$1\"", arguments = [d.path])
    ctx.actions.symlink(output = sym, target_path = "target/path")
    summary = ctx.actions.declare_file("summary.txt")
    ctx.actions.write(
        summary,
        "\n".join([
            ctx.file.src.path + "|" + ctx.file.src.short_path,
            f.path + "|" + f.short_path,
            sib_src.path + "|" + sib_src.short_path,
            sib_der.path + "|" + sib_der.short_path,
            d.path + "|" + d.short_path,
            sym.path + "|" + sym.short_path,
        ]),
    )
    return []

def _cross_sib(ctx):
    out = ctx.actions.declare_file("escape.txt", sibling = ctx.file.other_src)
    ctx.actions.write(out, "x")
    return []
"#,
        )
        .unwrap();
        let impl_fn = ectx.globals.get("_impl").cloned().unwrap();
        let cross_fn = ectx.globals.get("_cross_sib").cloned().unwrap();
        let cfg = BuildConfigurationKey::target("k8", "fastbuild");

        let make_single_file_rule =
            |canon_label: &str, attr_name: &str, src_label: &str, func: Value| -> RuleInstance {
                let mut src_attr = Attribute::new(attr_name, AttrType::Label);
                src_attr.allow_single_file = true;
                let mut attrs_def = BTreeMap::new();
                attrs_def.insert(attr_name.to_string(), src_attr);
                let rc = Arc::new(RuleClass {
                    name: "ext_decl".into(),
                    attrs: attrs_def,
                    attr_order: vec!["name".into(), attr_name.into()],
                    implicit: BTreeMap::new(),
                    is_test: false,
                    is_executable: false,
                    open: false,
                    implicit_outputs: Vec::new(),
                    outputs_fn: None,
                    is_starlark: true,
                    build_setting: false,
                    build_setting_is_flag: false,
                    starlark: Some(Arc::new(StarlarkRuleSpec {
                        implementation: func,
                        parent_implementations: Vec::new(),
                        kwargs: BTreeMap::new(),
                        defined_in: "@@ext//:defs.bzl".into(),
                        definition_digest: String::new(),
                        definition_stack: Vec::new(),
                        initializers: Vec::new(),
                        build_setting_flag: false,
                        allowlist_checkers: Vec::new(),
                    })),
                });
                let mut attr_vals = BTreeMap::new();
                attr_vals.insert(
                    attr_name.to_string(),
                    AttrValue::Label(Some(Label::parse_canonical(src_label).unwrap())),
                );
                RuleInstance {
                    label: Label::parse_canonical(canon_label).unwrap(),
                    rule_class: "ext_decl".into(),
                    attrs: Default::default(),
                    srcs: Vec::new(),
                    deps: Vec::new(),
                    outs: Vec::new(),
                    tools: Vec::new(),
                    data: Vec::new(),
                    visibility: Vec::new(),
                    cmd: None,
                    executable: false,
                    testonly: false,
                    extra: RuleExtra {
                        rule_class: Some(rc),
                        attr_values: attr_vals,
                        ..Default::default()
                    },
                }
            };

        let run_ext = |canon_label: &str, src_label: &str, sibling: bool| -> String {
            let rule = make_single_file_rule(canon_label, "src", src_label, impl_fn.clone());
            let resolver: Arc<dyn DepResolver> = Arc::new(SourceResolver { sibling });
            let mut inputs = AnalysisInputs::new(resolver);
            inputs.sibling_repository_layout = sibling;
            inputs.allow_unresolved_symlinks = true;
            let ct = analyze_starlark_rule(&rule, &cfg, inputs).unwrap();
            let crate::ActionKind::FileWrite {
                content: crate::FileContent::Literal(body),
                ..
            } = &ct
                .typed_actions
                .iter()
                .find(|a| a.outputs[0].basename() == "summary.txt")
                .unwrap()
                .kind
            else {
                panic!("expected summary FileWrite");
            };
            body.clone()
        };

        // External subpackage `@@ext//pkg:t`: `short_path` stays `../ext/pkg/...` under both layouts.
        assert_eq!(
            run_ext("@@ext//pkg:t", "@@ext//pkg:nested/in.txt", false),
            [
                "external/ext/pkg/nested/in.txt|../ext/pkg/nested/in.txt",
                "bazel-out/k8-fastbuild/bin/external/ext/pkg/sub/a.txt|../ext/pkg/sub/a.txt",
                "bazel-out/k8-fastbuild/bin/external/ext/pkg/nested/b.txt|../ext/pkg/nested/b.txt",
                "bazel-out/k8-fastbuild/bin/external/ext/pkg/sub/c.txt|../ext/pkg/sub/c.txt",
                "bazel-out/k8-fastbuild/bin/external/ext/pkg/sub_dir|../ext/pkg/sub_dir",
                "bazel-out/k8-fastbuild/bin/external/ext/pkg/sub_sym|../ext/pkg/sub_sym",
            ]
            .join("\n")
        );
        assert_eq!(
            run_ext("@@ext//pkg:t", "@@ext//pkg:nested/in.txt", true),
            [
                "../ext/pkg/nested/in.txt|../ext/pkg/nested/in.txt",
                "bazel-out/ext/k8-fastbuild/bin/pkg/sub/a.txt|../ext/pkg/sub/a.txt",
                "bazel-out/ext/k8-fastbuild/bin/pkg/nested/b.txt|../ext/pkg/nested/b.txt",
                "bazel-out/ext/k8-fastbuild/bin/pkg/sub/c.txt|../ext/pkg/sub/c.txt",
                "bazel-out/ext/k8-fastbuild/bin/pkg/sub_dir|../ext/pkg/sub_dir",
                "bazel-out/ext/k8-fastbuild/bin/pkg/sub_sym|../ext/pkg/sub_sym",
            ]
            .join("\n")
        );

        // External root package `@@ext//:t`: `short_path` is `../ext/...` under both layouts.
        assert_eq!(
            run_ext("@@ext//:t", "@@ext//:in.txt", false),
            [
                "external/ext/in.txt|../ext/in.txt",
                "bazel-out/k8-fastbuild/bin/external/ext/sub/a.txt|../ext/sub/a.txt",
                "bazel-out/k8-fastbuild/bin/external/ext/b.txt|../ext/b.txt",
                "bazel-out/k8-fastbuild/bin/external/ext/sub/c.txt|../ext/sub/c.txt",
                "bazel-out/k8-fastbuild/bin/external/ext/sub_dir|../ext/sub_dir",
                "bazel-out/k8-fastbuild/bin/external/ext/sub_sym|../ext/sub_sym",
            ]
            .join("\n")
        );
        assert_eq!(
            run_ext("@@ext//:t", "@@ext//:in.txt", true),
            [
                "../ext/in.txt|../ext/in.txt",
                "bazel-out/ext/k8-fastbuild/bin/sub/a.txt|../ext/sub/a.txt",
                "bazel-out/ext/k8-fastbuild/bin/b.txt|../ext/b.txt",
                "bazel-out/ext/k8-fastbuild/bin/sub/c.txt|../ext/sub/c.txt",
                "bazel-out/ext/k8-fastbuild/bin/sub_dir|../ext/sub_dir",
                "bazel-out/ext/k8-fastbuild/bin/sub_sym|../ext/sub_sym",
            ]
            .join("\n")
        );

        // Legacy layout: `@@ext//:t` declaring a sibling next to a main-repo file must fail
        // because `sub/escape.txt` is not under `external/ext`.
        let cross_rule =
            make_single_file_rule("@@ext//:bad", "other_src", "//sub:in.txt", cross_fn);
        let cross_resolver: Arc<dyn DepResolver> = Arc::new(SourceResolver { sibling: false });
        let cross_err =
            analyze_starlark_rule(&cross_rule, &cfg, AnalysisInputs::new(cross_resolver))
                .unwrap_err();
        assert!(
            cross_err.contains("is not under package directory 'external/ext'"),
            "unexpected error: {cross_err}"
        );
    }

    #[test]
    fn map_directory_expansion_preserves_sibling_repository_layout_semantics() {
        use zel_packages::rule_class::{RuleClass, StarlarkRuleSpec};
        use zel_packages::RuleExtra;
        use zel_starlark::EvalContext;

        let mut ectx = EvalContext::new(PathFragment::empty(), None);
        *ectx.module_env.label_ctx.lock().unwrap() = Some((
            zel_cmdline::PackageIdentifier::create_in_main_repo("").unwrap(),
            zel_cmdline::RepositoryMapping::new_ordered(
                vec![],
                zel_cmdline::RepositoryName::main(),
            ),
        ));
        ectx.globals
            .insert("Label".into(), Value::BuiltinFunction("host:Label".into()));
        ectx.eval_str(
            r##"
def _map_impl(template_ctx, input_directories, output_directories, additional_inputs, tools, additional_params):
    in_dir = input_directories["src"]
    out_dir = output_directories["dst"]
    ext_lbl = Label("@@ext//pkg:hdr.h")
    for child in in_dir.children:
        out = template_ctx.declare_file("mapped/" + child.tree_relative_path, directory = out_dir)
        args = template_ctx.args()
        args.add(ext_lbl.workspace_root)
        args.add(getattr(ext_lbl, "workspace_root"))
        args.add(child.owner.workspace_root)
        args.add(child.path)
        args.add(child.short_path)
        args.add(out.path)
        args.add(out.root.path)
        args.add(out.short_path)
        args.add(out.owner.workspace_root)
        template_ctx.run(
            outputs = [out],
            inputs = [child],
            executable = tools["tool"],
            arguments = [args],
        )

def _rule_impl(ctx):
    in_dir = ctx.actions.declare_directory("in_dir")
    tool = ctx.actions.declare_file("tool.sh")
    ctx.actions.write(output = in_dir, content = "")
    ctx.actions.write(output = tool, content = "#!/bin/sh\n", is_executable = True)
    out_dir = ctx.actions.declare_directory("out_dir")
    ctx.actions.map_directory(
        input_directories = {"src": in_dir},
        output_directories = {"dst": out_dir},
        tools = {"tool": tool},
        implementation = _map_impl,
    )
    return []
"##,
        )
        .unwrap();
        let rule_impl = ectx.globals.get("_rule_impl").cloned().unwrap();

        let make_rule = |label_str: &str| -> RuleInstance {
            let rc = Arc::new(RuleClass {
                name: "mapper".into(),
                attrs: Default::default(),
                attr_order: vec!["name".into()],
                implicit: BTreeMap::new(),
                is_test: false,
                is_executable: false,
                open: false,
                implicit_outputs: Vec::new(),
                outputs_fn: None,
                is_starlark: true,
                build_setting: false,
                build_setting_is_flag: false,
                starlark: Some(Arc::new(StarlarkRuleSpec {
                    implementation: rule_impl.clone(),
                    parent_implementations: Vec::new(),
                    kwargs: BTreeMap::new(),
                    defined_in: "//:defs.bzl".into(),
                    definition_digest: String::new(),
                    definition_stack: Vec::new(),
                    initializers: Vec::new(),
                    build_setting_flag: false,
                    allowlist_checkers: Vec::new(),
                })),
            });
            RuleInstance {
                label: Label::parse_canonical(label_str).unwrap(),
                rule_class: "mapper".into(),
                attrs: Default::default(),
                srcs: Vec::new(),
                deps: Vec::new(),
                outs: Vec::new(),
                tools: Vec::new(),
                data: Vec::new(),
                visibility: Vec::new(),
                cmd: None,
                executable: false,
                testonly: false,
                extra: RuleExtra {
                    rule_class: Some(rc),
                    ..Default::default()
                },
            }
        };

        let resolver: Arc<dyn DepResolver> = Arc::new(MapPlatformResolver {
            platforms: BTreeMap::new(),
        });
        let cfg = BuildConfigurationKey::target("k8", "fastbuild");

        let expand_case = |label_str: &str, sibling: bool| -> (String, Vec<String>) {
            let rule = make_rule(label_str);
            let mut inputs = AnalysisInputs::new(resolver.clone());
            inputs.sibling_repository_layout = sibling;
            let ct = analyze_starlark_rule(&rule, &cfg, inputs).unwrap();
            let map_act = ct
                .typed_actions
                .iter()
                .find(|a| matches!(a.kind, crate::ActionKind::MapDirectory { .. }))
                .expect("MapDirectory action registered");
            let crate::ActionKind::MapDirectory {
                input_directories,
                expander,
                ..
            } = &map_act.kind
            else {
                unreachable!()
            };
            let (_, in_dir) = &input_directories[0];
            let child = Artifact::from(crate::ArtifactData {
                is_source: false,
                is_tree_artifact: false,
                root: in_dir.root,
                is_unresolved_symlink: false,
                is_constant_metadata: false,
                exec_path: zel_vfs::typed_paths::ExecPath::from_fragment(
                    in_dir.exec_path.get_relative_str("sub/item.txt"),
                ),
                root_relative_path: zel_vfs::typed_paths::RootRelativePath::from_fragment(
                    in_dir.root_relative_path.get_relative_str("sub/item.txt"),
                ),
                owner_label: in_dir.owner_label.clone(),
            });
            let mut discovered = BTreeMap::new();
            discovered.insert("src".to_string(), vec![("sub/item.txt".to_string(), child)]);
            let sub_actions = expander.0.expand(&discovered).unwrap();
            assert_eq!(sub_actions.len(), 1);
            let crate::ActionAnalysisMetadata::SpawnAction { argv, .. } = &sub_actions[0] else {
                panic!("expected expanded SpawnAction");
            };
            (expander.0.key_fingerprint(), argv[1..].to_vec())
        };

        let (fp_main_default, args_main_default) = expand_case("//pkg:main_t", false);
        assert_eq!(
            args_main_default,
            vec![
                "external/ext",
                "external/ext",
                "",
                "bazel-out/k8-fastbuild/bin/pkg/in_dir/sub/item.txt",
                "pkg/in_dir/sub/item.txt",
                "bazel-out/k8-fastbuild/bin/pkg/out_dir/mapped/sub/item.txt",
                "bazel-out/k8-fastbuild/bin",
                "pkg/out_dir/mapped/sub/item.txt",
                "",
            ]
        );

        let (fp_main_sibling, args_main_sibling) = expand_case("//pkg:main_t", true);
        assert_eq!(
            args_main_sibling,
            vec![
                "../ext",
                "../ext",
                "",
                "bazel-out/k8-fastbuild/bin/pkg/in_dir/sub/item.txt",
                "pkg/in_dir/sub/item.txt",
                "bazel-out/k8-fastbuild/bin/pkg/out_dir/mapped/sub/item.txt",
                "bazel-out/k8-fastbuild/bin",
                "pkg/out_dir/mapped/sub/item.txt",
                "",
            ]
        );
        assert_ne!(
            fp_main_default, fp_main_sibling,
            "toggling sibling_repository_layout must change map_directory key_fingerprint"
        );

        let (_, args_ext_default) = expand_case("@@ext//pkg:ext_t", false);
        assert_eq!(
            args_ext_default,
            vec![
                "external/ext",
                "external/ext",
                "external/ext",
                "bazel-out/k8-fastbuild/bin/external/ext/pkg/in_dir/sub/item.txt",
                "../ext/pkg/in_dir/sub/item.txt",
                "bazel-out/k8-fastbuild/bin/external/ext/pkg/out_dir/mapped/sub/item.txt",
                "bazel-out/k8-fastbuild/bin",
                "../ext/pkg/out_dir/mapped/sub/item.txt",
                "external/ext",
            ]
        );

        let (_, args_ext_sibling) = expand_case("@@ext//pkg:ext_t", true);
        assert_eq!(
            args_ext_sibling,
            vec![
                "../ext",
                "../ext",
                "../ext",
                "bazel-out/ext/k8-fastbuild/bin/pkg/in_dir/sub/item.txt",
                "../ext/pkg/in_dir/sub/item.txt",
                "bazel-out/ext/k8-fastbuild/bin/pkg/out_dir/mapped/sub/item.txt",
                "bazel-out/ext/k8-fastbuild/bin",
                "../ext/pkg/out_dir/mapped/sub/item.txt",
                "../ext",
            ]
        );
    }
}

#[cfg(test)]
mod transition_attr_wrapping_tests {
    use super::*;

    struct ConfigRecordingResolver;

    impl DepResolver for ConfigRecordingResolver {
        fn configured_target(
            &self,
            label: &Label,
            cfg: &BuildConfigurationKey,
        ) -> Result<Arc<ConfiguredTarget>, String> {
            let mut ct = ConfiguredTarget::new(label.clone(), cfg.clone(), "leaf".into());
            let art = Artifact::derived_in_root(
                &cfg.mnemonic(),
                ArtifactRoot::Bin,
                PathFragment::create(&format!("{}.sh", label.name())),
                label.clone(),
            );
            ct.default_info.files.push(art.clone());
            ct.default_info.executable = Some(art);
            Ok(Arc::new(ct))
        }
    }

    fn make_starlark_transition(imp_src: &str, outputs: &[&str]) -> Value {
        let mut ctx = EvalContext::default();
        ctx.eval_str(imp_src).unwrap();
        let imp = ctx.globals.get("_impl").unwrap().clone();
        let mut f = BTreeMap::new();
        f.insert("_transition".into(), Value::Bool(true));
        f.insert("implementation".into(), imp);
        f.insert("inputs".into(), mk_list(Vec::new()));
        f.insert(
            "outputs".into(),
            mk_list(outputs.iter().map(|s| Value::String((*s).into())).collect()),
        );
        Value::Struct(Arc::new(StructValue::new(f)))
    }

    fn make_attr(name: &str, ty: AttrType) -> Attribute {
        Attribute::new(name, ty)
    }

    #[test]
    fn convert_rule_attrs_wraps_1to1_starlark_label_and_preserves_builtin_and_label_list() {
        let t_1to1 = make_starlark_transition(
            "def _impl(s, a):\n  return {'//command_line_option:compilation_mode': 'opt'}\n",
            &["//command_line_option:compilation_mode"],
        );
        let t_split = make_starlark_transition(
            "def _impl(s, a):\n  return {'k_opt': {'//command_line_option:compilation_mode': 'opt'}, 'k_dbg': {'//command_line_option:compilation_mode': 'dbg'}}\n",
            &["//command_line_option:compilation_mode"],
        );

        let l1 = Label::parse_canonical("//:l1").unwrap();
        let l2 = Label::parse_canonical("//:l2").unwrap();

        let mut attrs = BTreeMap::new();
        let mut a = make_attr("t1_set", AttrType::Label);
        a.cfg_transition = Some(t_1to1.clone());
        a.allow_single_file = true;
        a.executable = true;
        attrs.insert(a.name.clone(), a);

        let mut a = make_attr("t1_unset", AttrType::Label);
        a.cfg_transition = Some(t_1to1.clone());
        a.allow_single_file = true;
        a.executable = true;
        attrs.insert(a.name.clone(), a);

        let mut a = make_attr("t2_set", AttrType::Label);
        a.cfg_transition = Some(t_split.clone());
        attrs.insert(a.name.clone(), a);

        let mut a = make_attr("t1_ll", AttrType::LabelList);
        a.cfg_transition = Some(t_1to1);
        attrs.insert(a.name.clone(), a);

        let mut a = make_attr("t2_ll", AttrType::LabelList);
        a.cfg_transition = Some(t_split);
        attrs.insert(a.name.clone(), a);

        let mut a = make_attr("exec_set", AttrType::Label);
        a.cfg_exec = true;
        a.allow_single_file = true;
        a.executable = true;
        attrs.insert(a.name.clone(), a);

        let mut a = make_attr("exec_unset", AttrType::Label);
        a.cfg_exec = true;
        attrs.insert(a.name.clone(), a);

        let a = make_attr("target_set", AttrType::Label);
        attrs.insert(a.name.clone(), a);

        let a = make_attr("target_unset", AttrType::Label);
        attrs.insert(a.name.clone(), a);

        let mut rule = RuleInstance {
            label: Label::parse_canonical("//:probe").unwrap(),
            rule_class: "probe".into(),
            attrs: Default::default(),
            srcs: Vec::new(),
            deps: Vec::new(),
            outs: Vec::new(),
            tools: Vec::new(),
            data: Vec::new(),
            visibility: Vec::new(),
            cmd: None,
            executable: false,
            testonly: false,
            extra: zel_packages::RuleExtra::default(),
        };
        rule.extra
            .attr_values
            .insert("t1_set".into(), AttrValue::Label(Some(l1.clone())));
        rule.extra
            .attr_values
            .insert("t2_set".into(), AttrValue::Label(Some(l1.clone())));
        rule.extra.attr_values.insert(
            "t1_ll".into(),
            AttrValue::LabelList(vec![l1.clone(), l2.clone()]),
        );
        rule.extra
            .attr_values
            .insert("t2_ll".into(), AttrValue::LabelList(vec![l1.clone(), l2]));
        rule.extra
            .attr_values
            .insert("exec_set".into(), AttrValue::Label(Some(l1.clone())));
        rule.extra
            .attr_values
            .insert("target_set".into(), AttrValue::Label(Some(l1)));

        let cfg = BuildConfigurationKey::target("k8", "fastbuild");
        let inputs = AnalysisInputs::new(Arc::new(ConfigRecordingResolver));
        let bundle = convert_rule_attrs(
            &rule,
            &attrs,
            &cfg,
            &inputs,
            &PathFragment::empty(),
            ArtifactRoot::Bin,
            &|e| e,
            None,
        )
        .unwrap();
        assert!(bundle.attr_errors.is_empty(), "{:?}", bundle.attr_errors);

        // 1:1 Starlark transition set: ctx.attr is [Target], ctx.split_attr is {None: Target},
        // ctx.files is [File], ctx.file and ctx.executable are single File.
        let t1_list = sequence(&bundle.attr_fields["t1_set"]).expect("t1_set must be a list");
        assert_eq!(t1_list.len(), 1);
        assert_eq!(
            target_of(&t1_list[0])
                .unwrap()
                .configuration
                .compilation_mode,
            "opt"
        );
        let Value::Dict(t1_split) = &bundle.split_fields["t1_set"] else {
            panic!("expected split_attr dict for t1_set");
        };
        let t1_split_items = t1_split.lock().unwrap().items();
        assert_eq!(t1_split_items.len(), 1);
        assert!(matches!(t1_split_items[0].0, Value::None));
        assert!(target_of(&t1_split_items[0].1).is_some());
        assert_eq!(sequence(&bundle.files_fields["t1_set"]).unwrap().len(), 1);
        assert_eq!(
            artifact_of(&bundle.file_fields["t1_set"])
                .unwrap()
                .exec_path
                .path_string(),
            "bazel-out/k8-opt/bin/l1.sh"
        );
        assert_eq!(
            artifact_of(&bundle.exe_fields["t1_set"])
                .unwrap()
                .exec_path
                .path_string(),
            "bazel-out/k8-opt/bin/l1.sh"
        );

        // 1:1 Starlark transition unset: ctx.attr is [], ctx.split_attr is {},
        // ctx.file and ctx.executable are None.
        let t1_unset_list =
            sequence(&bundle.attr_fields["t1_unset"]).expect("t1_unset must be a list");
        assert!(t1_unset_list.is_empty());
        let Value::Dict(t1_unset_split) = &bundle.split_fields["t1_unset"] else {
            panic!("expected split_attr dict for t1_unset");
        };
        assert!(t1_unset_split.lock().unwrap().items().is_empty());
        assert!(matches!(bundle.file_fields["t1_unset"], Value::None));
        assert!(matches!(bundle.exe_fields["t1_unset"], Value::None));

        // 1:2 split transition: 2-element flat list and 2 keyed split entries.
        let t2_list = sequence(&bundle.attr_fields["t2_set"]).expect("t2_set must be a list");
        assert_eq!(t2_list.len(), 2);
        let Value::Dict(t2_split) = &bundle.split_fields["t2_set"] else {
            panic!("expected split_attr dict for t2_set");
        };
        assert_eq!(t2_split.lock().unwrap().items().len(), 2);

        // label_list with 1:1 transition: flat [Target, Target], NOT double-wrapped!
        let t1_ll = sequence(&bundle.attr_fields["t1_ll"]).expect("t1_ll must be a list");
        assert_eq!(t1_ll.len(), 2);
        assert!(target_of(&t1_ll[0]).is_some());
        assert!(target_of(&t1_ll[1]).is_some());

        // label_list with 1:2 split: flat 4 targets, split_attr maps each key to a 2-element list.
        let t2_ll = sequence(&bundle.attr_fields["t2_ll"]).expect("t2_ll must be a list");
        assert_eq!(t2_ll.len(), 4);
        assert!(t2_ll.iter().all(|v| target_of(v).is_some()));

        // Builtin exec & target transitions: bare Target / None, absent from split_attr.
        assert!(target_of(&bundle.attr_fields["exec_set"]).is_some());
        assert!(
            target_of(&bundle.attr_fields["exec_set"])
                .unwrap()
                .configuration
                .is_exec
        );
        assert!(!bundle.split_fields.contains_key("exec_set"));
        assert!(matches!(bundle.attr_fields["exec_unset"], Value::None));
        assert!(!bundle.split_fields.contains_key("exec_unset"));

        assert!(target_of(&bundle.attr_fields["target_set"]).is_some());
        assert!(!bundle.split_fields.contains_key("target_set"));
        assert!(matches!(bundle.attr_fields["target_unset"], Value::None));
        assert!(!bundle.split_fields.contains_key("target_unset"));
    }
}

/// Next unique `ctx` identity (never `"0"`, which marks an identity-less legacy context).
pub(crate) fn next_ctx_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .to_string()
}
