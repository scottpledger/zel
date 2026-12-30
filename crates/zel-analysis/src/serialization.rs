//! Serialization codecs for analysis results (`ConfiguredTarget` and everything it owns).
//!
//! This is the Rust counterpart of Bazel's `@AutoCodec`/handwritten codecs for
//! `RuleConfiguredTarget`, `ActionAnalysisMetadata` and friends (`lib/skyframe/serialization`):
//! field-order layouts, memoization of shared `Arc` graphs, and explicit `NoCodec` failures for
//! values that cannot leave the producing process.

use crate::build_options::ConfigValue;
use crate::{ActionAnalysisMetadata, Runfiles, RunfilesSupport};
use crate::{
    Artifact, ArtifactRoot, BuildConfigurationKey, BuildInfoTranslator, ConfiguredTarget,
    DefaultInfo, ExtraActionArtifactsProvider, ExtraActionSpec, IncompatiblePlatform,
    InstrumentedFiles, JavaCompileSpec, NativeSetting, NestedArtifacts, OutputGroupInfo,
    ParamFileWriteSpec, RunEnvironment, SourceSymlinkManifestSpec,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use zel_cmdline::Label;
use zel_util::serialization::{Decode, Encode, Reader, Result, SerializationError, Writer};

/// Identity of a configured-target node in a resolver's cache: the canonical label and the
/// configuration's cache key (mnemonic, checksum, semantics and transition baselines). Baselines
/// affect downstream PROJECT scope resets but not Bazel's option checksum.
pub fn analysis_node_key(label: &Label, cfg: &BuildConfigurationKey) -> (String, String) {
    (label.canonical_form(), cfg.node_cache_key().to_string())
}

/// A `Copy` handle to an interned configuration node key (see
/// [`BuildConfigurationKey::node_cache_key`]). Equal ids mean equal node keys; ids are not ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConfigId(zel_util::interner::InternId<Arc<str>>);

fn config_interner() -> &'static zel_util::interner::Interner<Arc<str>> {
    static T: std::sync::OnceLock<zel_util::interner::Interner<Arc<str>>> =
        std::sync::OnceLock::new();
    T.get_or_init(zel_util::interner::Interner::new)
}

impl ConfigId {
    pub(crate) fn intern(node_key: &Arc<str>) -> Self {
        Self(config_interner().intern(node_key))
    }

    /// The configuration node key string.
    pub fn node_key(self) -> Arc<str> {
        (*config_interner().get(self.0)).clone()
    }
}

/// `Copy` form of [`analysis_node_key`]: the interned label and configuration of a
/// configured-target node. Equality and hashing never touch a string, and a label that is already
/// interned costs one shard read lock, no global lock. Not ordered: sort by [`NodeKey::strings`]
/// wherever order reaches output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeKey {
    label: zel_cmdline::LabelId,
    config: ConfigId,
}

impl NodeKey {
    pub fn new(label: &Label, cfg: &BuildConfigurationKey) -> Self {
        Self {
            label: label.intern(),
            config: cfg.node_config_id(),
        }
    }

    pub fn label(self) -> Label {
        self.label.label()
    }

    /// Inverse of [`strings`](Self::strings). `None` unless `label` parses to a label whose
    /// canonical form is exactly `label`: a few forms (non-visible repository markers, target
    /// names ending in `/.`) do not survive parsing, and a key that maps to a different label
    /// would be a wrong cache hit, so callers treat `None` as "not available".
    pub fn from_strings(label: &str, configuration: &str) -> Option<Self> {
        let parsed = Label::parse_canonical(label).ok()?;
        if parsed.canonical_form() != label {
            return None;
        }
        Some(Self {
            label: parsed.intern(),
            config: ConfigId::intern(&Arc::from(configuration)),
        })
    }

    /// The same pair of strings as [`analysis_node_key`].
    pub fn strings(self) -> (String, String) {
        (
            self.label.label().canonical_form(),
            self.config.node_key().to_string(),
        )
    }
}

/// Makes sure the host-object codec is installed before values that may contain host handles
/// are serialized or restored.
pub fn register_host_codec_for_serialization() {
    crate::objects::register_host_codec();
}

/// Resolves references to other configured targets while deserializing.
///
/// Targets nested inside a node (aliases' `actual`, resolved toolchains, `Target` handles in
/// providers) are *shared with the nodes of those targets*, so they are written as references and
/// resolved against the already restored dependency nodes (Bazel resolves them through Skyframe
/// dependency lookups during deserialization).
pub trait TargetLookup: Send + Sync {
    fn lookup(&self, label: &str, configuration: &str) -> Option<std::sync::Arc<ConfiguredTarget>>;
}

/// [`Reader`] dependency carrying the active [`TargetLookup`].
pub struct TargetLookupHandle(pub std::sync::Arc<dyn TargetLookup>);

pub(crate) fn encode_target_ref(target: &ConfiguredTarget, w: &mut Writer) -> Result<()> {
    let (label, configuration) = analysis_node_key(&target.label, &target.configuration);
    w.write_str(&label);
    w.write_str(&configuration);
    Ok(())
}

pub(crate) fn decode_target_ref(r: &mut Reader<'_>) -> Result<std::sync::Arc<ConfiguredTarget>> {
    let label = r.read_string()?;
    let configuration = r.read_string()?;
    let lookup = r.dependency::<TargetLookupHandle>().ok_or_else(|| {
        SerializationError::malformed("no target lookup available for target reference")
    })?;
    lookup.0.lookup(&label, &configuration).ok_or_else(|| {
        SerializationError::malformed(format!("reference to target {label} that was not restored"))
    })
}

fn bad_tag<T>(what: &str, tag: u8) -> Result<T> {
    Err(SerializationError::malformed(format!("{what} tag {tag}")))
}

impl Encode for ArtifactRoot {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u8(match self {
            ArtifactRoot::Source => 0,
            ArtifactRoot::Bin => 1,
            ArtifactRoot::Genfiles => 2,
            ArtifactRoot::SeparateGenfiles => 3,
        });
        Ok(())
    }
}

impl Decode for ArtifactRoot {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.read_u8()? {
            0 => ArtifactRoot::Source,
            1 => ArtifactRoot::Bin,
            2 => ArtifactRoot::Genfiles,
            3 => ArtifactRoot::SeparateGenfiles,
            other => return bad_tag("ArtifactRoot", other),
        })
    }
}

zel_util::auto_codec!(crate::ArtifactData {
    is_source,
    is_tree_artifact,
    root,
    is_unresolved_symlink,
    is_constant_metadata,
    exec_path,
    root_relative_path,
    owner_label
});

impl Encode for Artifact {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        (**self).encode(w)
    }
}

impl Decode for Artifact {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(crate::ArtifactData::decode(r)?.into())
    }
}

impl Encode for ConfigValue {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        match self {
            ConfigValue::Null => w.write_u8(0),
            ConfigValue::List(v) => {
                w.write_u8(1);
                v.encode(w)?;
            }
            ConfigValue::Scalar(v) => {
                w.write_u8(2);
                v.encode(w)?;
            }
        }
        Ok(())
    }
}

impl Decode for ConfigValue {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.read_u8()? {
            0 => ConfigValue::Null,
            1 => ConfigValue::List(Decode::decode(r)?),
            2 => ConfigValue::Scalar(Decode::decode(r)?),
            other => return bad_tag("ConfigValue", other),
        })
    }
}

zel_util::auto_codec!(NativeSetting { raw, value });

zel_util::auto_codec!(BuildConfigurationKey {
    cpu,
    compilation_mode,
    is_exec,
    core_only,
    platform_mapping_applied,
    keep_test,
    test_options_trimmed,
    keep_test_exec,
    post_exec,
    user_defines,
    flag_values,
    flag_list_values,
    flag_types,
    flag_scopes,
    flag_transition_baseline,
    options,
    platforms,
    exec_platform_suffix,
    affected_by_starlark_transition,
    exec_baseline,
    transition_changes,
    transition_baseline,
    env,
    native
});

zel_util::auto_codec!(DefaultInfo {
    files,
    data_runfiles,
    default_runfiles,
    executable
});
impl Encode for OutputGroupInfo {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        Encode::encode(&self.groups, w)?;
        w.write_usize(self.nested.len());
        for (name, set) in &self.nested {
            Encode::encode(name, w)?;
            encode_nested(set, w)?;
        }
        Ok(())
    }
}

impl Decode for OutputGroupInfo {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let groups = Decode::decode(r)?;
        let len = r.read_len()?;
        let mut nested = BTreeMap::new();
        for _ in 0..len {
            let name = String::decode(r)?;
            nested.insert(name, decode_nested(r)?);
        }
        Ok(Self { groups, nested })
    }
}

fn encode_nested(set: &Arc<NestedArtifacts>, w: &mut Writer) -> Result<()> {
    w.write_arc(set, |n, w| {
        Encode::encode(&n.direct, w)?;
        w.write_usize(n.transitive.len());
        for child in &n.transitive {
            encode_nested(child, w)?;
        }
        Ok(())
    })
}

/// A decoded node's id is structural (the high bit keeps it apart from live depset ids), so equal
/// sets restored for different targets still share one `NamedSetOfFiles`.
fn decode_nested(r: &mut Reader<'_>) -> Result<Arc<NestedArtifacts>> {
    r.read_arc(|r| {
        let direct = Vec::<Artifact>::decode(r)?;
        let len = r.read_len()?;
        let transitive = (0..len)
            .map(|_| decode_nested(r))
            .collect::<Result<Vec<_>>>()?;
        let mut w = Writer::new();
        Encode::encode(&direct, &mut w)?;
        for child in &transitive {
            w.write_u64(child.id);
        }
        let digest = zel_util::sha256::digest(&w.into_bytes());
        let id = u64::from_le_bytes(digest[..8].try_into().unwrap()) | (1 << 63);
        Ok(NestedArtifacts {
            id,
            direct,
            transitive,
        })
    })
}

zel_util::auto_codec!(ExtraActionSpec {
    label,
    command,
    output_templates,
    inputs,
    requires_action_output,
    execution_requirements
});
zel_util::auto_codec!(ExtraActionArtifactsProvider { direct, transitive });
zel_util::auto_codec!(IncompatiblePlatform {
    target_platform,
    constraints,
    dependency_chain
});
zel_util::auto_codec!(RunEnvironment {
    environment,
    inherited_environment
});
zel_util::auto_codec!(InstrumentedFiles {
    instrumented_files,
    metadata_files,
    environment,
    support_files,
    baseline_coverage_files
});
zel_util::auto_codec!(JavaCompileSpec {
    classpath_mode,
    classpath_arg_index,
    classpath_params_path,
    transitive_inputs,
    direct_jars,
    dependency_artifacts,
    mandatory_inputs,
    deps_proto
});
zel_util::auto_codec!(SourceSymlinkManifestSpec {
    entries,
    workspace_name,
    legacy_external_runfiles
});
zel_util::auto_codec!(ParamFileWriteSpec {
    args,
    format,
    flag_groups,
    flags_only,
    deferred
});
zel_util::auto_codec!(Runfiles {
    artifacts,
    symlinks,
    root_symlinks,
    symlink_entries,
    root_symlink_entries,
    empty_filenames,
    generate_init_py_files,
    suppress_init,
    conflict_policy_error,
    nested
});
zel_util::auto_codec!(RunfilesSupport {
    runfiles,
    executable,
    runfiles_dir,
    manifest,
    workspace_name,
    repo_mapping,
    repo_mapping_manifest
});

impl Encode for ActionAnalysisMetadata {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        match self {
            ActionAnalysisMetadata::SpawnAction {
                owner,
                mnemonic,
                progress_message,
                argv,
                env,
                inherited_env,
                unset_env,
                inputs,
                outputs,
                execution_info,
                tools,
                unused_inputs_list,
                java_compile,
                deferred_command_line,
                resource_set,
                execute_unconditionally,
                execution_platform,
                owner_is_tool,
            } => {
                w.write_u8(0);
                owner.encode(w)?;
                mnemonic.encode(w)?;
                progress_message.encode(w)?;
                argv.encode(w)?;
                env.encode(w)?;
                inherited_env.encode(w)?;
                unset_env.encode(w)?;
                inputs.to_vec().encode(w)?;
                outputs.encode(w)?;
                execution_info.encode(w)?;
                tools.encode(w)?;
                unused_inputs_list.encode(w)?;
                java_compile.encode(w)?;
                deferred_command_line.encode(w)?;
                resource_set.encode(w)?;
                execute_unconditionally.encode(w)?;
                execution_platform.encode(w)?;
                owner_is_tool.encode(w)
            }
            ActionAnalysisMetadata::FileWriteAction {
                owner,
                output,
                content,
                is_executable,
                inputs,
                param_file_spec,
            } => {
                w.write_u8(1);
                owner.encode(w)?;
                output.encode(w)?;
                w.write_bytes(content);
                is_executable.encode(w)?;
                inputs.encode(w)?;
                param_file_spec.encode(w)
            }
            ActionAnalysisMetadata::SourceSymlinkManifestAction {
                owner,
                output,
                spec,
                inputs,
            } => {
                w.write_u8(2);
                owner.encode(w)?;
                output.encode(w)?;
                spec.encode(w)?;
                inputs.encode(w)
            }
            ActionAnalysisMetadata::SymlinkAction {
                owner,
                input_path,
                output,
                is_executable,
                progress_message,
                target_type,
            } => {
                w.write_u8(3);
                owner.encode(w)?;
                input_path.encode(w)?;
                output.encode(w)?;
                is_executable.encode(w)?;
                progress_message.encode(w)?;
                target_type.encode(w)
            }
            ActionAnalysisMetadata::TemplateExpansionAction {
                owner,
                template,
                output,
                substitutions,
                is_executable,
            } => {
                w.write_u8(4);
                owner.encode(w)?;
                template.encode(w)?;
                output.encode(w)?;
                substitutions.encode(w)?;
                is_executable.encode(w)
            }
            ActionAnalysisMetadata::BuildInfoTranslateAction { translator, .. } => {
                Err(no_codec_translator(translator))
            }
            ActionAnalysisMetadata::MapDirectoryAction(spec) => {
                Err(SerializationError::no_codec(format!(
                    "map_directory action '{}' (Starlark expander closure)",
                    spec.expanded_mnemonic
                )))
            }
        }
    }
}

fn no_codec_translator(translator: &BuildInfoTranslator) -> SerializationError {
    SerializationError::no_codec(format!(
        "BuildInfoTranslate action '{}' (Starlark translator closure)",
        translator.key
    ))
}

impl Decode for ActionAnalysisMetadata {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.read_u8()? {
            0 => ActionAnalysisMetadata::SpawnAction {
                owner: Decode::decode(r)?,
                mnemonic: Decode::decode(r)?,
                progress_message: Decode::decode(r)?,
                argv: Decode::decode(r)?,
                env: Decode::decode(r)?,
                inherited_env: Decode::decode(r)?,
                unset_env: Decode::decode(r)?,
                inputs: Vec::<Artifact>::decode(r)?.into(),
                outputs: Decode::decode(r)?,
                execution_info: Decode::decode(r)?,
                tools: Decode::decode(r)?,
                unused_inputs_list: Decode::decode(r)?,
                java_compile: Decode::decode(r)?,
                deferred_command_line: Decode::decode(r)?,
                resource_set: Decode::decode(r)?,
                execute_unconditionally: Decode::decode(r)?,
                execution_platform: Decode::decode(r)?,
                owner_is_tool: Decode::decode(r)?,
            },
            1 => ActionAnalysisMetadata::FileWriteAction {
                owner: Decode::decode(r)?,
                output: Decode::decode(r)?,
                content: r.read_bytes()?,
                is_executable: Decode::decode(r)?,
                inputs: Decode::decode(r)?,
                param_file_spec: Decode::decode(r)?,
            },
            2 => ActionAnalysisMetadata::SourceSymlinkManifestAction {
                owner: Decode::decode(r)?,
                output: Decode::decode(r)?,
                spec: Decode::decode(r)?,
                inputs: Decode::decode(r)?,
            },
            3 => ActionAnalysisMetadata::SymlinkAction {
                owner: Decode::decode(r)?,
                input_path: Decode::decode(r)?,
                output: Decode::decode(r)?,
                is_executable: Decode::decode(r)?,
                progress_message: Decode::decode(r)?,
                target_type: Decode::decode(r)?,
            },
            4 => ActionAnalysisMetadata::TemplateExpansionAction {
                owner: Decode::decode(r)?,
                template: Decode::decode(r)?,
                output: Decode::decode(r)?,
                substitutions: Decode::decode(r)?,
                is_executable: Decode::decode(r)?,
            },
            other => return bad_tag("ActionAnalysisMetadata", other),
        })
    }
}

impl Encode for ConfiguredTarget {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        self.label.encode(w)?;
        self.configuration.encode(w)?;
        self.rule_class.encode(w)?;
        self.default_info.encode(w)?;
        self.output_groups.encode(w)?;
        self.extra_action_spec.encode(w)?;
        self.extra_action_map.encode(w)?;
        self.extra_action_artifacts.encode(w)?;
        self.actions.encode(w)?;
        self.is_test.encode(w)?;
        self.typed_actions.encode(w)?;
        self.providers.encode(w)?;
        self.runfiles_support.encode(w)?;
        self.collect_cc_coverage.encode(w)?;
        self.rule_args.encode(w)?;
        self.testonly.encode(w)?;
        self.visibility.encode(w)?;
        self.run_environment.encode(w)?;
        self.instrumented_files.encode(w)?;
        self.aspect_name.encode(w)?;
        self.aspect_path.encode(w)?;
        self.alias_chain.encode(w)?;
        self.actual_label.encode(w)?;
        self.actual_rule_class.encode(w)?;
        self.actual_testonly.encode(w)?;
        self.is_late_bound_alias.encode(w)?;
        self.created_in_symbolic_macro.encode(w)?;
        self.for_dependency_resolution.encode(w)?;
        self.warnings.encode(w)?;
        self.required_defines.encode(w)?;
        self.alias_targets.encode(w)?;
        encode_shared(self.actual.as_ref(), w)?;
        self.incompatible.encode(w)?;
        self.test_exec_group.encode(w)?;
        self.test_execution_platform.encode(w)?;
        self.test_exec_properties.encode(w)?;
        self.exec_platform.encode(w)?;
        self.exec_group_platforms.encode(w)?;
        self.toolchains.encode(w)?;
        encode_shared_map(&self.toolchain_targets, w)?;
        self.exec_group_toolchains.encode(w)?;
        w.write_usize(self.exec_group_toolchain_targets.len());
        for (group, targets) in &self.exec_group_toolchain_targets {
            group.encode(w)?;
            encode_shared_map(targets, w)?;
        }
        self.extra_make_variables.encode(w)?;
        w.write_usize(self.top_level_aspects.len());
        for aspect in &self.top_level_aspects {
            aspect.name.encode(w)?;
            aspect.action_outputs.encode(w)?;
            w.write_usize(aspect.output_groups.len());
            for (group, files) in &aspect.output_groups {
                group.encode(w)?;
                files.encode(w)?;
            }
        }
        Ok(())
    }
}

type SharedTarget = std::sync::Arc<ConfiguredTarget>;

fn encode_shared(target: Option<&SharedTarget>, w: &mut Writer) -> Result<()> {
    match target {
        None => w.write_u8(0),
        Some(target) => {
            w.write_u8(1);
            encode_target_ref(target, w)?;
        }
    }
    Ok(())
}

fn decode_shared(r: &mut Reader<'_>) -> Result<Option<SharedTarget>> {
    match r.read_u8()? {
        0 => Ok(None),
        1 => Ok(Some(decode_target_ref(r)?)),
        other => bad_tag("shared configured target", other),
    }
}

fn encode_shared_map(
    map: &std::collections::BTreeMap<String, SharedTarget>,
    w: &mut Writer,
) -> Result<()> {
    w.write_usize(map.len());
    for (key, target) in map {
        key.encode(w)?;
        encode_shared(Some(target), w)?;
    }
    Ok(())
}

fn decode_shared_map(
    r: &mut Reader<'_>,
) -> Result<std::collections::BTreeMap<String, SharedTarget>> {
    let len = r.read_len()?;
    let mut map = std::collections::BTreeMap::new();
    for _ in 0..len {
        let key = String::decode(r)?;
        let target = decode_shared(r)?
            .ok_or_else(|| SerializationError::malformed("null shared configured target"))?;
        map.insert(key, target);
    }
    Ok(map)
}

impl Decode for ConfiguredTarget {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(ConfiguredTarget {
            label: Decode::decode(r)?,
            configuration: Decode::decode(r)?,
            rule_class: Decode::decode(r)?,
            default_info: Decode::decode(r)?,
            output_groups: Decode::decode(r)?,
            extra_action_spec: Decode::decode(r)?,
            extra_action_map: Decode::decode(r)?,
            extra_action_artifacts: Decode::decode(r)?,
            actions: Decode::decode(r)?,
            is_test: Decode::decode(r)?,
            typed_actions: Decode::decode(r)?,
            providers: Decode::decode(r)?,
            runfiles_support: Decode::decode(r)?,
            collect_cc_coverage: Decode::decode(r)?,
            rule_args: Decode::decode(r)?,
            testonly: Decode::decode(r)?,
            visibility: Decode::decode(r)?,
            run_environment: Decode::decode(r)?,
            instrumented_files: Decode::decode(r)?,
            aspect_name: Decode::decode(r)?,
            aspect_path: Decode::decode(r)?,
            alias_chain: Decode::decode(r)?,
            actual_label: Decode::decode(r)?,
            actual_rule_class: Decode::decode(r)?,
            actual_testonly: Decode::decode(r)?,
            is_late_bound_alias: Decode::decode(r)?,
            created_in_symbolic_macro: Decode::decode(r)?,
            for_dependency_resolution: Decode::decode(r)?,
            warnings: Decode::decode(r)?,
            required_defines: Decode::decode(r)?,
            alias_targets: Decode::decode(r)?,
            actual: decode_shared(r)?,
            incompatible: Decode::decode(r)?,
            test_exec_group: Decode::decode(r)?,
            test_execution_platform: Decode::decode(r)?,
            test_exec_properties: Decode::decode(r)?,
            exec_platform: Decode::decode(r)?,
            exec_group_platforms: Decode::decode(r)?,
            toolchains: Decode::decode(r)?,
            toolchain_targets: decode_shared_map(r)?,
            exec_group_toolchains: Decode::decode(r)?,
            exec_group_toolchain_targets: {
                let len = r.read_len()?;
                let mut map = std::collections::BTreeMap::new();
                for _ in 0..len {
                    let group = String::decode(r)?;
                    map.insert(group, decode_shared_map(r)?);
                }
                map
            },
            extra_make_variables: Decode::decode(r)?,
            top_level_aspects: {
                let len = r.read_len()?;
                let mut aspects = Vec::new();
                for _ in 0..len {
                    let name = String::decode(r)?;
                    let action_outputs = Decode::decode(r)?;
                    let groups = r.read_len()?;
                    let mut output_groups = Vec::new();
                    for _ in 0..groups {
                        output_groups.push((String::decode(r)?, Decode::decode(r)?));
                    }
                    aspects.push(crate::TopLevelAspect {
                        name,
                        action_outputs,
                        output_groups,
                    });
                }
                aspects
            },
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn node_key_strings_round_trip_exactly_or_not_at_all() {
        use super::NodeKey;
        use crate::BuildConfigurationKey;
        let cfg = BuildConfigurationKey::target("k8", "fastbuild");
        let label = zel_cmdline::Label::parse_canonical("@@dep+//pkg:name").unwrap();
        let key = NodeKey::new(&label, &cfg);
        let (l, c) = key.strings();
        assert_eq!(NodeKey::from_strings(&l, &c), Some(key));
        // Non-visible repository markers do not parse back to the same label.
        let marker = zel_cmdline::RepositoryName::create_non_visible(
            "missing",
            &zel_cmdline::RepositoryName::main(),
        );
        let hidden = zel_cmdline::Label::create(
            zel_cmdline::PackageIdentifier::create_unvalidated(
                marker,
                zel_vfs::PathFragment::create("p"),
            ),
            "t",
        )
        .unwrap();
        let (l, c) = NodeKey::new(&hidden, &cfg).strings();
        assert_eq!(NodeKey::from_strings(&l, &c), None);
    }

    use super::*;
    use crate::action::{Action, ActionKind, CommandLineArgs, FileContent};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use zel_cmdline::Label;
    use zel_starlark::{Depset, DepsetOrder, Value};

    fn label(s: &str) -> Label {
        Label::parse_canonical(s).unwrap()
    }

    struct MapLookup(std::collections::HashMap<(String, String), Arc<ConfiguredTarget>>);

    impl TargetLookup for MapLookup {
        fn lookup(&self, label: &str, configuration: &str) -> Option<Arc<ConfiguredTarget>> {
            self.0
                .get(&(label.to_string(), configuration.to_string()))
                .cloned()
        }
    }

    fn lookup_for(ct: &ConfiguredTarget) -> Arc<TargetLookupHandle> {
        let mut map = std::collections::HashMap::new();
        let mut add = |t: &Arc<ConfiguredTarget>| {
            map.insert(analysis_node_key(&t.label, &t.configuration), t.clone());
        };
        ct.actual.iter().for_each(&mut add);
        ct.toolchain_targets.values().for_each(&mut add);
        ct.exec_group_toolchain_targets
            .values()
            .flat_map(|m| m.values())
            .for_each(&mut add);
        Arc::new(TargetLookupHandle(Arc::new(MapLookup(map))))
    }

    fn roundtrip(ct: &ConfiguredTarget) -> ConfiguredTarget {
        let mut w = Writer::new();
        ct.encode(&mut w).unwrap();
        let bytes = w.into_bytes();
        let mut r = Reader::new(&bytes).with_dependency(lookup_for(ct));
        let out = ConfiguredTarget::decode(&mut r).unwrap();
        r.finish().unwrap();
        out
    }

    fn artifact(owner: &Label, name: &str) -> Artifact {
        Artifact::source(zel_vfs::PathFragment::create(name), owner.clone())
    }

    fn populated() -> ConfiguredTarget {
        let l = label("//pkg:lib");
        let mut config = BuildConfigurationKey::target("k8", "opt");
        config.user_defines.insert("a".into(), "b".into());
        config
            .flag_list_values
            .insert("//f:flag".into(), vec!["x".into()]);
        config.platforms = vec!["//p:linux".into()].into();
        let mut ct = ConfiguredTarget::new(l.clone(), config, "cc_library".into());
        let src = artifact(&l, "pkg/a.cc");
        ct.default_info = DefaultInfo {
            files: vec![src.clone()],
            data_runfiles: vec![src.clone()],
            default_runfiles: vec![],
            executable: Some(src.clone()),
        };
        ct.output_groups = OutputGroupInfo {
            groups: BTreeMap::from([("g".to_string(), vec![src.clone()])]),
            ..Default::default()
        };
        ct.extra_action_spec = Some(Box::new(ExtraActionSpec {
            label: l.clone(),
            command: "cmd".into(),
            output_templates: vec!["t".into()],
            inputs: vec![src.clone()],
            requires_action_output: true,
            execution_requirements: BTreeMap::new(),
        }));
        ct.extra_action_artifacts = Some(Box::new(ExtraActionArtifactsProvider {
            direct: vec![src.clone()],
            transitive: vec![],
        }));
        ct.actions = vec![
            ActionAnalysisMetadata::FileWriteAction {
                owner: l.clone(),
                output: src.clone(),
                content: b"hello".to_vec(),
                is_executable: true,
                inputs: vec![],
                param_file_spec: None,
            },
            ActionAnalysisMetadata::SymlinkAction {
                owner: l.clone(),
                input_path: zel_vfs::PathFragment::create("a/b"),
                output: src.clone(),
                is_executable: false,
                progress_message: None,
                target_type: crate::SymlinkTargetType::Unspecified,
            },
        ]
        .into();
        let mut action = Action::new(
            l.clone(),
            "CppCompile",
            ActionKind::Spawn {
                executable: "gcc".into(),
                arguments: vec![CommandLineArgs {
                    args: vec!["-c".into()],
                    param_file: None,
                    deferred: None,
                }],
                shell_command: None,
            },
        );
        action.inputs = vec![src.clone()].into();
        action.env.insert("K".into(), "V".into());
        ct.typed_actions = vec![
            action,
            Action::new(
                l,
                "FileWrite",
                ActionKind::FileWrite {
                    content: FileContent::Literal("x".into()),
                    is_executable: false,
                },
            ),
        ]
        .into();
        let transitive = Arc::new(
            Depset::new(
                DepsetOrder::Default,
                vec![Value::String("t".into())],
                vec![],
            )
            .unwrap(),
        );
        ct.providers.insert(
            "CcInfo".into(),
            Value::ProviderInstance {
                provider_name: "CcInfo".into(),
                fields: BTreeMap::from([(
                    "libs".to_string(),
                    Value::Depset(Arc::new(
                        Depset::new(
                            DepsetOrder::Default,
                            vec![Value::String("d".into())],
                            vec![transitive],
                        )
                        .unwrap(),
                    )),
                )])
                .into(),
            },
        );
        ct.is_test = true;
        ct.testonly = true;
        ct.visibility = vec![label("//visibility:public")];
        ct.run_environment = Some(RunEnvironment {
            environment: BTreeMap::from([("E".to_string(), "1".to_string())]),
            inherited_environment: vec!["HOME".into()],
        });
        ct.instrumented_files = Some(InstrumentedFiles::default());
        ct.aspect_name = Some("//a:b.bzl%asp".into());
        ct.top_level_aspects = vec![crate::TopLevelAspect {
            name: "//a:b.bzl%asp".into(),
            action_outputs: vec!["bazel-out/k8-fastbuild/bin/a/o.asp".into()],
            output_groups: vec![("asp_out".into(), vec![src])],
        }];
        ct.alias_chain = vec![label("//pkg:alias")];
        ct.actual_label = Some(label("//pkg:real"));
        ct.actual_rule_class = Some("cc_library".into());
        ct.actual_testonly = Some(false);
        ct.is_late_bound_alias = true;
        ct.created_in_symbolic_macro = true;
        ct.warnings = vec!["warn".into()];
        ct.alias_targets = vec![label("//pkg:real")];
        ct.incompatible = Some(IncompatiblePlatform {
            target_platform: label("//p:linux"),
            constraints: vec![label("//c:x")],
            dependency_chain: vec![],
        });
        ct.test_exec_group = Some("test".into());
        ct.test_execution_platform = Some("//p:exec".into());
        ct.test_exec_properties.insert("k".into(), "v".into());
        ct.exec_platform = Some("//p:exec".into());
        ct.exec_group_platforms
            .insert("g".into(), "//p:exec".into());
        ct.extra_make_variables.insert("CC".into(), "gcc".into());
        ct.toolchains
            .insert("//t:type".into(), Value::String("tc".into()));
        ct.exec_group_toolchains.insert(
            "g".into(),
            BTreeMap::from([("//t:type".to_string(), Value::None)]),
        );
        let dep = Arc::new(ConfiguredTarget::new(
            label("//dep:t"),
            BuildConfigurationKey::default(),
            "toolchain".into(),
        ));
        ct.actual = Some(dep.clone());
        ct.toolchain_targets.insert("//t:type".into(), dep.clone());
        ct.exec_group_toolchain_targets
            .insert("g".into(), BTreeMap::from([("//t:type".to_string(), dep)]));
        ct
    }

    #[test]
    fn nested_output_group_graphs_roundtrip_with_shared_identity() {
        let l = label("//pkg:t");
        let mut ct = ConfiguredTarget::new(
            l.clone(),
            BuildConfigurationKey::target("k8", "opt"),
            "r".into(),
        );
        let shared = Arc::new(NestedArtifacts {
            id: 7,
            direct: vec![artifact(&l, "pkg/s1"), artifact(&l, "pkg/s2")],
            transitive: vec![],
        });
        let top = |id, name: &str| {
            Arc::new(NestedArtifacts {
                id,
                direct: vec![artifact(&l, name)],
                transitive: vec![shared.clone()],
            })
        };
        ct.output_groups.nested = BTreeMap::from([
            ("g1".to_string(), top(8, "pkg/a")),
            ("g2".to_string(), top(9, "pkg/b")),
        ]);
        let back = roundtrip(&ct);
        let (g1, g2) = (
            &back.output_groups.nested["g1"],
            &back.output_groups.nested["g2"],
        );
        assert_eq!(g1.direct, vec![artifact(&l, "pkg/a")]);
        assert_eq!(g2.direct, vec![artifact(&l, "pkg/b")]);
        assert_eq!(g1.transitive[0].direct.len(), 2);
        assert_eq!(g1.transitive[0].id, g2.transitive[0].id);
        assert!(Arc::ptr_eq(&g1.transitive[0], &g2.transitive[0]));
        assert_ne!(g1.id, g2.id);
    }

    #[test]
    fn populated_configured_target_roundtrips_every_field() {
        let ct = populated();
        let mut back = roundtrip(&ct);
        // Depset equality is by node id, and restored nodes get content-derived ids by design:
        // compare the provider structurally, then the rest of the target for exact equality.
        let flatten = |ct: &ConfiguredTarget| match &ct.providers["CcInfo"] {
            Value::ProviderInstance { fields, .. } => match fields.get("libs").unwrap() {
                Value::Depset(d) => d.to_list(),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        };
        assert_eq!(flatten(&back), flatten(&ct));
        back.providers = ct.providers.clone();
        assert_eq!(back, ct);
        // Nested targets are references resolved to the restored dependency nodes themselves.
        let a = back.actual.as_ref().unwrap();
        assert!(Arc::ptr_eq(a, &back.toolchain_targets["//t:type"]));
        assert!(Arc::ptr_eq(
            a,
            &back.exec_group_toolchain_targets["g"]["//t:type"]
        ));
    }

    #[test]
    fn serialization_is_deterministic_and_idempotent() {
        let ct = populated();
        let encode = |ct: &ConfiguredTarget| {
            let mut w = Writer::new();
            ct.encode(&mut w).unwrap();
            w.into_bytes()
        };
        assert_eq!(encode(&ct), encode(&ct));
        assert_eq!(encode(&roundtrip(&ct)), encode(&ct));
    }

    #[test]
    fn targets_with_process_local_closures_have_no_codec() {
        let mut ct = populated();
        let mut action = Action::new(
            label("//pkg:lib"),
            "Translate",
            ActionKind::FileWrite {
                content: FileContent::Args {
                    args: vec![],
                    format: crate::action::ParamFileFormat::Shell,
                    flag_groups: vec![],
                    deferred: None,
                },
                is_executable: false,
            },
        );
        // Plain param-file content is restorable; a deferred Starlark evaluation is not.
        let mut w = Writer::new();
        action.encode(&mut w).unwrap();
        action.kind = ActionKind::BuildInfoTranslate {
            template: artifact(&label("//pkg:lib"), "t"),
            status_file: artifact(&label("//pkg:lib"), "s"),
            is_volatile: false,
            translator: BuildInfoTranslator::new("k", Arc::new(|_| Ok(vec![]))),
        };
        ct.typed_actions.push(action);
        let mut w = Writer::new();
        let err = ct.encode(&mut w).unwrap_err();
        assert!(matches!(err, SerializationError::NoCodec(_)), "{err}");

        let mut ct = populated();
        ct.providers
            .insert("Host".into(), Value::Host("ctx".into(), "1".into()));
        assert!(matches!(
            ct.encode(&mut Writer::new()),
            Err(SerializationError::NoCodec(_))
        ));
    }
}
