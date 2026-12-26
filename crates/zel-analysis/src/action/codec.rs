//! Serialization codecs for typed actions (`Action`, `ActionKind`, command lines).
//!
//! Actions embedding execution-time closures (`transform_version_file` translators, `map_directory`
//! expanders, deferred `Args` evaluation) have no codec: encoding them fails with
//! `SerializationError::NoCodec` so the owning configured target is skipped by upload.

use super::*;
use zel_util::serialization::{Decode, Encode, Reader, Result, SerializationError, Writer};

fn bad_tag<T>(what: &str, tag: u8) -> Result<T> {
    Err(SerializationError::malformed(format!("{what} tag {tag}")))
}

impl Encode for ParamFileFormat {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u8(match self {
            ParamFileFormat::Shell => 0,
            ParamFileFormat::Multiline => 1,
            ParamFileFormat::FlagPerLine => 2,
            ParamFileFormat::GccQuoted => 3,
            ParamFileFormat::Windows => 4,
        });
        Ok(())
    }
}

impl Decode for ParamFileFormat {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.read_u8()? {
            0 => ParamFileFormat::Shell,
            1 => ParamFileFormat::Multiline,
            2 => ParamFileFormat::FlagPerLine,
            3 => ParamFileFormat::GccQuoted,
            4 => ParamFileFormat::Windows,
            other => return bad_tag("ParamFileFormat", other),
        })
    }
}

impl Encode for SymlinkTargetType {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u8(match self {
            SymlinkTargetType::Unspecified => 0,
            SymlinkTargetType::File => 1,
            SymlinkTargetType::Directory => 2,
            SymlinkTargetType::Executable => 3,
            SymlinkTargetType::Fileset => 4,
            SymlinkTargetType::Other => 5,
        });
        Ok(())
    }
}

impl Decode for SymlinkTargetType {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.read_u8()? {
            0 => SymlinkTargetType::Unspecified,
            1 => SymlinkTargetType::File,
            2 => SymlinkTargetType::Directory,
            3 => SymlinkTargetType::Executable,
            4 => SymlinkTargetType::Fileset,
            5 => SymlinkTargetType::Other,
            other => return bad_tag("SymlinkTargetType", other),
        })
    }
}

zel_util::auto_codec!(ResourceSet {
    memory_mb,
    cpu,
    local_test_count
});

zel_util::auto_codec!(ParamFileInfo {
    flag_format,
    format,
    use_always,
    leading_args,
    flag_groups,
    explicit_path
});

zel_util::auto_codec!(CommandLineArgs {
    args,
    param_file,
    deferred
});

zel_util::auto_codec!(PkgMeta {
    package,
    repo,
    mapping
});

zel_util::auto_codec!(TestRunnerKey {
    args,
    test_filter,
    fail_fast,
    run_under,
    coverage_env,
    extra_env,
    action_env,
    test_env,
    size,
    timeout_category,
    timeout,
    tags,
    remotable,
    shard_num,
    total_shards,
    run_number,
    total_runs,
    coverage,
    zip_undeclared
});

impl Encode for FileContent {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        match self {
            FileContent::Literal(s) => {
                w.write_u8(0);
                w.write_str(s);
            }
            FileContent::Bytes(b) => {
                w.write_u8(1);
                w.write_bytes(b);
            }
            FileContent::Args {
                args,
                format,
                flag_groups,
                deferred,
            } => {
                w.write_u8(2);
                args.encode(w)?;
                format.encode(w)?;
                flag_groups.encode(w)?;
                deferred.encode(w)?;
            }
        }
        Ok(())
    }
}

impl Decode for FileContent {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.read_u8()? {
            0 => FileContent::Literal(r.read_string()?),
            1 => FileContent::Bytes(r.read_bytes()?),
            2 => FileContent::Args {
                args: Decode::decode(r)?,
                format: Decode::decode(r)?,
                flag_groups: Decode::decode(r)?,
                deferred: Decode::decode(r)?,
            },
            other => return bad_tag("FileContent", other),
        })
    }
}

impl Encode for ActionKind {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        match self {
            ActionKind::Spawn {
                executable,
                arguments,
                shell_command,
            } => {
                w.write_u8(0);
                executable.encode(w)?;
                arguments.encode(w)?;
                shell_command.encode(w)
            }
            ActionKind::FileWrite {
                content,
                is_executable,
            } => {
                w.write_u8(1);
                content.encode(w)?;
                is_executable.encode(w)
            }
            ActionKind::Symlink {
                target_file,
                target_path,
                is_executable,
            } => {
                w.write_u8(2);
                target_file.encode(w)?;
                target_path.encode(w)?;
                is_executable.encode(w)
            }
            ActionKind::TemplateExpand {
                template,
                substitutions,
                is_executable,
                computed_substitutions,
            } => {
                w.write_u8(3);
                template.encode(w)?;
                substitutions.encode(w)?;
                is_executable.encode(w)?;
                computed_substitutions.encode(w)
            }
            ActionKind::BuildInfoTranslate { translator, .. } => {
                Err(SerializationError::no_codec(format!(
                    "BuildInfoTranslate action '{}' (Starlark translator closure)",
                    translator.key
                )))
            }
            ActionKind::MapDirectory {
                expanded_mnemonic, ..
            } => Err(SerializationError::no_codec(format!(
                "map_directory action '{expanded_mnemonic}' (Starlark expander closure)"
            ))),
        }
    }
}

impl Decode for ActionKind {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.read_u8()? {
            0 => ActionKind::Spawn {
                executable: Decode::decode(r)?,
                arguments: Decode::decode(r)?,
                shell_command: Decode::decode(r)?,
            },
            1 => ActionKind::FileWrite {
                content: Decode::decode(r)?,
                is_executable: Decode::decode(r)?,
            },
            2 => ActionKind::Symlink {
                target_file: Decode::decode(r)?,
                target_path: Decode::decode(r)?,
                is_executable: Decode::decode(r)?,
            },
            3 => ActionKind::TemplateExpand {
                template: Decode::decode(r)?,
                substitutions: Decode::decode(r)?,
                is_executable: Decode::decode(r)?,
                computed_substitutions: Decode::decode(r)?,
            },
            other => return bad_tag("ActionKind", other),
        })
    }
}

impl Encode for ActionKeyInfo {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        match self {
            ActionKeyInfo::RepoMapping {
                packages,
                runfiles_owner_repos,
                has_runfiles_symlinks,
                root_symlink_segments,
                workspace_name,
                compact,
            } => {
                w.write_u8(0);
                packages.encode(w)?;
                runfiles_owner_repos.encode(w)?;
                has_runfiles_symlinks.encode(w)?;
                root_symlink_segments.encode(w)?;
                workspace_name.encode(w)?;
                compact.encode(w)
            }
            ActionKeyInfo::TestRunner(key) => {
                w.write_u8(1);
                key.encode(w)
            }
        }
    }
}

impl Decode for ActionKeyInfo {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.read_u8()? {
            0 => ActionKeyInfo::RepoMapping {
                packages: Decode::decode(r)?,
                runfiles_owner_repos: Decode::decode(r)?,
                has_runfiles_symlinks: Decode::decode(r)?,
                root_symlink_segments: Decode::decode(r)?,
                workspace_name: Decode::decode(r)?,
                compact: Decode::decode(r)?,
            },
            1 => ActionKeyInfo::TestRunner(Decode::decode(r)?),
            other => return bad_tag("ActionKeyInfo", other),
        })
    }
}

impl Encode for ActionKeyInfoArc<'_> {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_arc(self.0, zel_util::serialization::Encode::encode)
    }
}

/// Memoizing wrapper: `key_info` is shared between actions of one target.
struct ActionKeyInfoArc<'a>(&'a std::sync::Arc<ActionKeyInfo>);

impl Encode for Action {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        self.owner.encode(w)?;
        self.owner_kind.encode(w)?;
        self.owner_config.encode(w)?;
        self.owner_is_tool.encode(w)?;
        self.mnemonic.encode(w)?;
        self.progress_message.encode(w)?;
        self.env.encode(w)?;
        self.execution_requirements.encode(w)?;
        self.inputs.to_vec().encode(w)?;
        self.tools.encode(w)?;
        self.outputs.encode(w)?;
        self.resource_set.encode(w)?;
        self.execute_unconditionally.encode(w)?;
        self.use_default_shell_env.encode(w)?;
        self.action_env.encode(w)?;
        self.exec_group.encode(w)?;
        self.exec_platform.encode(w)?;
        self.exec_properties.encode(w)?;
        self.symlink_target_type.encode(w)?;
        self.use_exec_root_for_source.encode(w)?;
        self.is_pseudo.encode(w)?;
        self.python_extra_action.encode(w)?;
        self.input_manifests.encode(w)?;
        self.unused_inputs_list.encode(w)?;
        self.java_compile.encode(w)?;
        match &self.key_info {
            None => w.write_u8(0),
            Some(info) => {
                w.write_u8(1);
                ActionKeyInfoArc(info).encode(w)?;
            }
        }
        self.source_manifest.encode(w)?;
        self.min_param_file_size.encode(w)?;
        self.kind.encode(w)
    }
}

impl Decode for Action {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Action {
            instance_id: ActionInstanceId::next(),
            owner: Decode::decode(r)?,
            owner_kind: Decode::decode(r)?,
            owner_config: Decode::decode(r)?,
            owner_is_tool: Decode::decode(r)?,
            mnemonic: Decode::decode(r)?,
            progress_message: Decode::decode(r)?,
            env: Decode::decode(r)?,
            execution_requirements: Decode::decode(r)?,
            inputs: Vec::<Artifact>::decode(r)?.into(),
            tools: Decode::decode(r)?,
            outputs: Decode::decode(r)?,
            resource_set: Decode::decode(r)?,
            execute_unconditionally: Decode::decode(r)?,
            use_default_shell_env: Decode::decode(r)?,
            action_env: Decode::decode(r)?,
            exec_group: Decode::decode(r)?,
            exec_platform: Decode::decode(r)?,
            exec_properties: Decode::decode(r)?,
            symlink_target_type: Decode::decode(r)?,
            use_exec_root_for_source: Decode::decode(r)?,
            is_pseudo: Decode::decode(r)?,
            python_extra_action: Decode::decode(r)?,
            input_manifests: Decode::decode(r)?,
            unused_inputs_list: Decode::decode(r)?,
            java_compile: Decode::decode(r)?,
            key_info: match r.read_u8()? {
                0 => None,
                1 => Some(r.read_arc(ActionKeyInfo::decode)?),
                other => return bad_tag("key_info", other),
            },
            source_manifest: Decode::decode(r)?,
            min_param_file_size: Decode::decode(r)?,
            kind: Decode::decode(r)?,
        })
    }
}

impl Encode for crate::DeferredArgs {
    fn encode(&self, _w: &mut Writer) -> Result<()> {
        Err(SerializationError::no_codec(
            "deferred Args (execution-time Starlark evaluation)",
        ))
    }
}

impl Decode for crate::DeferredArgs {
    fn decode(_r: &mut Reader<'_>) -> Result<Self> {
        Err(SerializationError::malformed(
            "deferred Args cannot be restored",
        ))
    }
}
