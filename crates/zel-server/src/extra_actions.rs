// Copyright 2026 The Bazel Authors. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.

use std::collections::BTreeSet;
use zel_analysis::{
    Action, ActionKind, Artifact, ArtifactRoot, CommandLineArgs, ConfiguredTarget, ExtraActionSpec,
    FileContent,
};
use zel_proto::wire;
use zel_vfs::PathFragment;

fn action_info(action: &Action, aspect: Option<&str>) -> Vec<u8> {
    let mut info = Vec::new();
    wire::encode_string(1, &action.owner.to_string(), &mut info);
    wire::encode_string(2, &action.key(), &mut info);
    wire::encode_string(5, &action.mnemonic, &mut info);
    if let Some(aspect) = aspect {
        wire::encode_string(6, aspect, &mut info);
        let mut descriptor = Vec::new();
        wire::encode_string(1, aspect, &mut descriptor);
        wire::encode_bytes_always(8, &descriptor, &mut info);
    }
    if let Some((sources, deps)) = action.python_extra_action.as_deref() {
        let mut python = Vec::new();
        for source in sources {
            wire::encode_string(1, source.exec_path.path_string(), &mut python);
        }
        for dep in deps {
            wire::encode_string(2, dep.exec_path.path_string(), &mut python);
        }
        wire::encode_bytes_always(1005, &python, &mut info);
    } else if !action.is_pseudo && matches!(action.kind, ActionKind::Spawn { .. }) {
        let mut spawn = Vec::new();
        for arg in action.command_line().0 {
            wire::encode_bytes_always(1, arg.as_bytes(), &mut spawn);
        }
        let env = action
            .action_env
            .as_deref()
            .map(zel_util::action_env::ActionEnvironment::fixed_env)
            .unwrap_or(&action.env);
        for (name, value) in env {
            let mut variable = Vec::new();
            wire::encode_string(1, name, &mut variable);
            wire::encode_bytes_always(2, value.as_bytes(), &mut variable);
            wire::encode_bytes_always(2, &variable, &mut spawn);
        }
        for input in &action.inputs {
            wire::encode_string(4, input.exec_path.path_string(), &mut spawn);
        }
        for output in &action.outputs {
            wire::encode_string(5, output.exec_path.path_string(), &mut spawn);
        }
        wire::encode_bytes_always(1003, &spawn, &mut info);
    }
    info
}

/// Registers shadow actions separately from the cached configured target.
pub(crate) fn create(
    owner: &ConfiguredTarget,
    specs: &std::collections::BTreeMap<String, Vec<ExtraActionSpec>>,
    sibling_layout: bool,
    shell: &str,
    seen_actions: &mut BTreeSet<(String, String, String, String)>,
) -> Result<(ConfiguredTarget, Vec<Artifact>), String> {
    let mut result = ConfiguredTarget::new(
        owner.label.clone(),
        owner.configuration.clone(),
        owner.rule_class.clone(),
    );
    let mut outputs = Vec::new();
    for action in &owner.typed_actions {
        let Some(listeners) = specs.get(&action.mnemonic) else {
            continue;
        };
        let output = action
            .primary_output()
            .map(|a| a.exec_path.path_string())
            .unwrap_or("");
        if !seen_actions.insert((
            owner.label.canonical_form(),
            owner.configuration.mnemonic(),
            action.key(),
            output.to_string(),
        )) {
            continue;
        }
        for spec in listeners {
            let mut fingerprint = zel_util::Fingerprint::new();
            fingerprint
                .add_str(&owner.label.to_string())
                .add_i32(0)
                .add_str(&action.key())
                .add_str(output);
            if let Some(aspect) = &owner.aspect_name {
                fingerprint.add_str(aspect);
            }
            let id = fingerprint.hex_digest_and_reset();
            let mut owner_fingerprint = zel_util::Fingerprint::new();
            owner_fingerprint.add_str(&owner.label.to_string());
            let owner_digest = owner_fingerprint.hex_digest_and_reset();
            let artifact = |template: &str| -> Result<Artifact, String> {
                let name = template
                    .replace("$(ACTION_ID)", &id)
                    .replace("$(OWNER_LABEL_DIGEST)", &owner_digest);
                if name.is_empty() || name.starts_with('/') || name.split('/').any(|p| p == "..") {
                    return Err(format!("invalid extra_action output template '{template}'"));
                }
                let repo_prefix = if spec.label.repository().is_main() {
                    String::new()
                } else {
                    format!("external/{}/", spec.label.repository().name())
                };
                let path = format!(
                    "extra_actions/{}{}/{}/{}/{}",
                    repo_prefix,
                    spec.label.package_name(),
                    spec.label.name(),
                    owner.label.package_name(),
                    name
                );
                Ok(Artifact::derived_in_root_with_layout(
                    &owner.configuration.mnemonic(),
                    ArtifactRoot::Bin,
                    PathFragment::create(&path),
                    owner.label.clone(),
                    sibling_layout,
                ))
            };
            let xa = artifact("$(ACTION_ID).xa")?;
            let mut proto = Action::new(
                owner.label.clone(),
                "ExtraActionInfo",
                ActionKind::FileWrite {
                    content: FileContent::Bytes(action_info(action, owner.aspect_name.as_deref())),
                    is_executable: false,
                },
            );
            proto.outputs.push(xa.clone());
            let dummy = spec.output_templates.is_empty();
            let mut generated = Vec::new();
            let mut command = spec
                .command
                .replace("$(EXTRA_ACTION_FILE)", xa.exec_path.path_string());
            for template in &spec.output_templates {
                let out = artifact(template)?;
                command = command.replace(
                    &format!("$(output {template})"),
                    out.exec_path.path_string(),
                );
                generated.push(out);
            }
            if dummy {
                let out = artifact("$(ACTION_ID).dummy")?;
                command = format!(
                    "({command}) && touch {}",
                    zel_analysis::action::shell_escape(out.exec_path.path_string())
                );
                generated.push(out);
            }
            command = command
                .replace("$(ACTION_ID)", &id)
                .replace("$(OWNER_LABEL_DIGEST)", &owner_digest);
            let mut shadow = Action::new(
                owner.label.clone(),
                spec.label.name(),
                ActionKind::Spawn {
                    executable: shell.to_string(),
                    arguments: vec![CommandLineArgs {
                        args: vec!["-c".into(), command.clone()],
                        param_file: None,
                        deferred: None,
                    }],
                    shell_command: Some(command),
                },
            );
            shadow.inputs.extend(action.inputs.iter());
            shadow.inputs.extend(spec.inputs.iter().cloned());
            shadow.inputs.push(xa.clone());
            if spec.requires_action_output {
                shadow.inputs.extend(action.outputs.iter().cloned());
            }
            let mut seen = BTreeSet::new();
            shadow
                .inputs
                .make_flat()
                .retain(|a| seen.insert(a.exec_path.clone()));
            shadow.outputs = generated.clone();
            shadow.execution_requirements = spec.execution_requirements.clone().into();
            shadow.use_default_shell_env = true;
            shadow.progress_message = Some(format!(
                "Executing extra_action {} on {}",
                spec.label, owner.label
            ));
            shadow.apply_configuration_env(&owner.configuration);
            outputs.push(xa);
            outputs.extend(generated);
            result.actions.extend(proto.lower());
            result.actions.extend(shadow.lower());
            result.typed_actions.push(proto);
            result.typed_actions.push(shadow);
        }
    }
    Ok((result, outputs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use zel_analysis::BuildConfigurationKey;
    use zel_cmdline::Label;

    #[test]
    fn shadow_actions_have_distinct_outputs_and_preserve_required_inputs() {
        let label = Label::parse_canonical("//pkg:owner").unwrap();
        let cfg = BuildConfigurationKey::target("k8", "fastbuild");
        let mut target = ConfiguredTarget::new(label.clone(), cfg.clone(), "rule".into());
        let input = Artifact::source(PathFragment::create("pkg/in"), label.clone());
        for name in ["one", "two"] {
            let mut action = Action::new(
                label.clone(),
                "FileWrite",
                ActionKind::FileWrite {
                    content: FileContent::Literal("same".into()),
                    is_executable: false,
                },
            );
            action.inputs.push(input.clone());
            action.outputs.push(Artifact::derived_in_root(
                &cfg.mnemonic(),
                ArtifactRoot::Bin,
                PathFragment::create(&format!("pkg/{name}")),
                label.clone(),
            ));
            target.typed_actions.push(action);
        }
        let spec = ExtraActionSpec {
            label: Label::parse_canonical("//tools:extra").unwrap(),
            command: "true".into(),
            output_templates: vec![],
            inputs: vec![],
            requires_action_output: true,
            execution_requirements: BTreeMap::new(),
        };
        let specs = BTreeMap::from([("FileWrite".into(), vec![spec])]);
        let (shadow, outputs) =
            create(&target, &specs, false, "/bin/bash", &mut BTreeSet::new()).unwrap();
        assert_eq!(outputs.len(), 4);
        assert_ne!(outputs[0].exec_path, outputs[2].exec_path);
        for (i, action) in shadow
            .typed_actions
            .iter()
            .filter(|a| a.mnemonic == "extra")
            .enumerate()
        {
            assert!(action.inputs.contains(&input));
            assert!(action.inputs.contains(&target.typed_actions[i].outputs[0]));
            assert!(
                matches!(&action.kind, ActionKind::Spawn { shell_command: Some(cmd), .. } if cmd.contains("&& touch"))
            );
        }

        let local = specs["FileWrite"][0].clone();
        let mut external = local.clone();
        external.label = Label::parse_canonical("@other//tools:extra").unwrap();
        let (_, outputs) = create(
            &target,
            &BTreeMap::from([("FileWrite".into(), vec![local, external])]),
            false,
            "/bin/bash",
            &mut BTreeSet::new(),
        )
        .unwrap();
        assert_ne!(outputs[0].exec_path, outputs[2].exec_path);
    }

    #[test]
    fn rejects_output_template_escaping_output_tree() {
        let label = Label::parse_canonical("//:owner").unwrap();
        let cfg = BuildConfigurationKey::target("k8", "fastbuild");
        let mut target = ConfiguredTarget::new(label.clone(), cfg.clone(), "rule".into());
        let mut action = Action::new(
            label.clone(),
            "FileWrite",
            ActionKind::FileWrite {
                content: FileContent::Literal("x".into()),
                is_executable: false,
            },
        );
        action.outputs.push(Artifact::derived_in_root(
            &cfg.mnemonic(),
            ArtifactRoot::Bin,
            PathFragment::create("out"),
            label,
        ));
        target.typed_actions.push(action);
        let spec = ExtraActionSpec {
            label: Label::parse_canonical("//:extra").unwrap(),
            command: "true".into(),
            output_templates: vec!["../bad".into()],
            inputs: vec![],
            requires_action_output: false,
            execution_requirements: BTreeMap::new(),
        };
        assert!(create(
            &target,
            &BTreeMap::from([("FileWrite".into(), vec![spec])]),
            false,
            "/bin/bash",
            &mut BTreeSet::new()
        )
        .is_err());
    }

    #[test]
    fn python_pseudo_action_emits_python_info() {
        let label = Label::parse_canonical("//pkg:owner").unwrap();
        let source = Artifact::source(PathFragment::create("pkg/source.py"), label.clone());
        let dep = Artifact::source(PathFragment::create("pkg/dep.py"), label.clone());
        let mut action = Action::new(
            label,
            "Python",
            ActionKind::Spawn {
                executable: String::new(),
                arguments: vec![],
                shell_command: None,
            },
        );
        action.is_pseudo = true;
        action.python_extra_action = Some(Box::new((vec![source], vec![dep])));
        let bytes = action_info(&action, None);
        let mut pos = 0;
        let mut python = None;
        while pos < bytes.len() {
            let (field, _) = wire::decode_tag(&bytes, &mut pos).unwrap();
            let value = wire::decode_bytes(&bytes, &mut pos).unwrap();
            if field == 1005 {
                python = Some(value);
            }
        }
        let python = python.expect("PythonInfo extension");
        let mut pos = 0;
        for (field, path) in [(1, "pkg/source.py"), (2, "pkg/dep.py")] {
            assert_eq!(wire::decode_tag(python, &mut pos).unwrap().0, field);
            assert_eq!(
                wire::decode_bytes(python, &mut pos).unwrap(),
                path.as_bytes()
            );
        }
        assert_eq!(pos, python.len());
    }
}
