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

//! `print_action` (`PrintActionCommand`) and `mobile-install` (`MobileInstallCommand`).

use crate::{writeln_bytes, ServerRuntime};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;
use zel_analysis::ActionAnalysisMetadata;
use zel_options::ParsedCommandOptions;
use zel_util::ExitCode;

impl ServerRuntime {
    pub(crate) fn cmd_print_action(
        &self,
        args: &[String],
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
    ) -> ExitCode {
        let parsed = match ParsedCommandOptions::parse_for_command("print_action", args) {
            Ok(p) => p,
            Err(e) => {
                writeln_bytes(stderr, &e.format_bazel_error());
                return ExitCode::COMMAND_LINE_ERROR;
            }
        };
        if parsed.targets.is_empty() {
            writeln_bytes(stderr, "ERROR: no actions to print were found");
            return ExitCode::BUILD_FAILURE;
        }

        let resolver = self.pattern_resolver(&parsed);
        let patterns = match self.command_patterns(&parsed) {
            Ok(p) => p,
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                writeln_bytes(stderr, "ERROR: Build failed when printing actions");
                return ExitCode::BUILD_FAILURE;
            }
        };
        let (resolved_targets, _) = match self.resolve_for_build(
            &resolver,
            &patterns,
            parsed.keep_going,
            false,
            true,
            stderr,
        ) {
            Ok(r) => r,
            Err(code) => {
                writeln_bytes(stderr, "ERROR: Build failed when printing actions");
                return code;
            }
        };
        if resolved_targets.is_empty() {
            writeln_bytes(stderr, "ERROR: no actions to print were found");
            return ExitCode::BUILD_FAILURE;
        }

        let build_loader = Arc::clone(resolver.loader());
        let config = match self.build_config_key(&parsed, &build_loader) {
            Ok(c) => c,
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                writeln_bytes(stderr, "ERROR: Build failed when printing actions");
                return ExitCode::BUILD_FAILURE;
            }
        };
        let analysis =
            match self.analyze_roots(&parsed, &build_loader, &resolved_targets, &config, stderr) {
                Ok(a) => a,
                Err(code) => {
                    writeln_bytes(stderr, "ERROR: Build failed when printing actions");
                    return code;
                }
            };
        // With `--keep_going` the actions of the targets that did analyze are still printed and the
        // command then fails; without it the first analysis failure ends the command.
        let analysis_failed = !analysis.failed.is_empty();
        if analysis_failed && !parsed.keep_going {
            writeln_bytes(stderr, "ERROR: Build failed when printing actions");
            return ExitCode::BUILD_FAILURE;
        }
        if analysis.dump_frontier_manifest_only {
            for line in &analysis.frontier_manifest {
                writeln_bytes(stdout, line);
            }
            if analysis_failed {
                writeln_bytes(stderr, "ERROR: Build failed when printing actions");
                return ExitCode::BUILD_FAILURE;
            }
            return ExitCode::SUCCESS;
        }

        let mut is_genrule = false;
        for ct in &analysis.configured {
            let rc = &ct.rule_class;
            if rc == "genrule" || ct.actions.is_empty() {
                is_genrule = true;
                // Packages of every configured target (roots and their dependencies).
                let packages: HashSet<String> = analysis
                    .configured
                    .iter()
                    .map(|c| c.label.package_name().to_string())
                    .collect();
                writeln_bytes(
                    stderr,
                    &format!(
                        "INFO: Analyzed target {} ({} packages loaded, {} {} configured).",
                        ct.label,
                        packages.len(),
                        analysis.configured.len(),
                        if analysis.configured.len() == 1 {
                            "target"
                        } else {
                            "targets"
                        }
                    ),
                );
                writeln_bytes(stderr, "INFO: Found 1 target...");
                writeln_bytes(stderr, &format!("Target {} up-to-date:", ct.label));
                for out in &ct.default_info.files {
                    writeln_bytes(stderr, &format!("  {}", out.exec_path.path_string()));
                }
                writeln_bytes(stderr, "INFO: Build completed successfully, 1 total action");
                let cfg_hash = ct.configuration.checksum();
                writeln_bytes(
                    stderr,
                    &format!(
                        "ERROR: ConfiguredTarget({}, {}) is not a supported target kind",
                        ct.label, cfg_hash
                    ),
                );
            }
        }
        if is_genrule {
            return ExitCode::BUILD_FAILURE;
        }

        let mnemonics: HashSet<String> =
            crate::loading::opt_list(&parsed, "print_action_mnemonics")
                .into_iter()
                .collect();
        let mut printed_actions = 0;
        let mut action_id = 0;
        for ct in &analysis.configured {
            // `PrintActionVisitor`: the actions that generate the target's files-to-build and are
            // owned by this configured target (its own label and configuration), each once.
            let mut seen: HashSet<usize> = HashSet::new();
            for file in &ct.default_info.files {
                let Some((idx, act)) = ct
                    .actions
                    .iter()
                    .enumerate()
                    .find(|(_, a)| a.outputs().iter().any(|o| o.exec_path == file.exec_path))
                else {
                    continue;
                };
                if !seen.insert(idx) {
                    continue;
                }
                let mnemonic = act.mnemonic();
                if !mnemonics.is_empty() && !mnemonics.contains(mnemonic) {
                    continue;
                }
                printed_actions += 1;
                writeln_bytes(stdout, "action {");
                writeln_bytes(stdout, "  action {");
                writeln_bytes(stdout, &format!("    owner: \"{}\"", ct.label));
                writeln_bytes(stdout, &format!("    mnemonic: \"{mnemonic}\""));
                writeln_bytes(stdout, &format!("    id: \"{action_id}\""));
                action_id += 1;
                // `SpawnInfo` extension only for spawn actions.
                if let ActionAnalysisMetadata::SpawnAction { argv, env, .. } = act {
                    writeln_bytes(stdout, "    [blaze.SpawnInfo.spawn_info] {");
                    for arg in argv {
                        let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
                        writeln_bytes(stdout, &format!("      argument: \"{escaped}\""));
                    }
                    for (k, v) in env {
                        let ek = k.replace('\\', "\\\\").replace('"', "\\\"");
                        let ev = v.replace('\\', "\\\\").replace('"', "\\\"");
                        writeln_bytes(stdout, "      variable {");
                        writeln_bytes(stdout, &format!("        name: \"{ek}\""));
                        writeln_bytes(stdout, &format!("        value: \"{ev}\""));
                        writeln_bytes(stdout, "      }");
                    }
                    for inp in act.inputs() {
                        let p = inp
                            .exec_path
                            .path_string()
                            .replace('\\', "\\\\")
                            .replace('"', "\\\"");
                        writeln_bytes(stdout, &format!("      input_file: \"{p}\""));
                    }
                    for outp in act.outputs() {
                        let p = outp
                            .exec_path
                            .path_string()
                            .replace('\\', "\\\\")
                            .replace('"', "\\\"");
                        writeln_bytes(stdout, &format!("      output_file: \"{p}\""));
                    }
                    writeln_bytes(stdout, "    }");
                }
                writeln_bytes(stdout, "  }");
                writeln_bytes(stdout, "}");
            }
        }
        if analysis_failed {
            writeln_bytes(stderr, "ERROR: Build failed when printing actions");
            return ExitCode::BUILD_FAILURE;
        }
        if printed_actions == 0 {
            writeln_bytes(stderr, "ERROR: no actions to print were found");
            return ExitCode::BUILD_FAILURE;
        }
        ExitCode::SUCCESS
    }

    /// `MobileInstallCommand`: a build of the first target with the options
    /// `editOptions` adds (`--aspects=<mobile_install_aspect>%MIASPECT` and the internal output
    /// groups); the other residue are arguments of the deployer, which is then launched as
    /// `<bin>/<label>_mi/launcher` (or returned as an exec request under `--run_in_client`).
    pub(crate) fn cmd_mobile_install(
        &self,
        args: &[String],
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
        exec_request: &mut Option<zel_proto::command_server::ExecRequest>,
    ) -> ExitCode {
        let parsed = match ParsedCommandOptions::parse_for_command("mobile-install", args) {
            Ok(p) => p,
            Err(e) => {
                writeln_bytes(stderr, &e.format_bazel_error());
                return ExitCode::COMMAND_LINE_ERROR;
            }
        };
        if parsed.targets.is_empty() {
            writeln_bytes(stderr, "ERROR: Must specify a target to run");
            return ExitCode::from_numeric(2);
        }
        // Residue after the first target are deployer arguments, not build targets.
        let mut build_args: Vec<String> = args.to_vec();
        for extra in parsed.targets.iter().skip(1).rev() {
            if let Some(pos) = build_args.iter().rposition(|a| a == extra) {
                build_args.remove(pos);
            }
        }
        let aspect = parsed
            .parsed_options
            .get("mobile_install_aspect")
            .and_then(|d| d.raw_values.last().cloned())
            .unwrap_or_else(|| "@rules_android//mobile_install:mi.bzl".to_string());
        let edit = [
            format!("--aspects={aspect}%MIASPECT"),
            "--output_groups=mobile_install_INTERNAL_".to_string(),
            "--output_groups=mobile_install_launcher_INTERNAL_".to_string(),
        ];
        let at = build_args
            .iter()
            .position(|a| a == "--")
            .unwrap_or(build_args.len());
        for (i, e) in edit.into_iter().enumerate() {
            build_args.insert(at + i, e);
        }
        let (code, build_id) =
            self.cmd_build_or_test_with_id("mobile-install", &build_args, None, stdout, stderr);
        if code != ExitCode::SUCCESS {
            writeln_bytes(
                stderr,
                "ERROR: Build failed. Not running mobile-install on target.",
            );
            return code;
        }
        let patterns = self.command_patterns(&parsed).unwrap_or_default();
        let resolver = self.pattern_resolver(&parsed);
        let targets = match self.resolve_for_build(
            &resolver,
            &patterns[..patterns.len().min(1)],
            parsed.keep_going,
            false,
            true,
            &mut Vec::new(),
        ) {
            Ok((t, _)) => t,
            Err(c) => return c,
        };
        if targets.is_empty() {
            writeln_bytes(stderr, "WARNING: No targets found to run");
            return ExitCode::SUCCESS;
        }
        if targets.len() != 1 {
            writeln_bytes(
                stderr,
                "ERROR: Can only run a single target. Do not use wildcards that match more than one target",
            );
            // `MobileInstall.Code.MULTIPLE_TARGETS_SPECIFIED`.
            return ExitCode::COMMAND_LINE_ERROR;
        }
        // `getActual()`: unwrap alias targets to the configured target they point at.
        let loader = Arc::clone(resolver.loader());
        // The label analyzed as the top-level target (before alias unwrapping).
        let requested_label = targets[0].label().to_string();
        let mut target = targets[0].clone();
        for _ in 0..100 {
            let actual = match &target {
                zel_packages::Target::Rule(r) if r.rule_class == "alias" => {
                    match r.attr_or_default("actual") {
                        Some(zel_packages::AttrValue::Label(Some(l))) => l,
                        _ => break,
                    }
                }
                _ => break,
            };
            match loader
                .load_package(actual.package_identifier())
                .ok()
                .and_then(|pkg| pkg.get_target(actual.name(), &*self.fs).ok().cloned())
            {
                Some(t) => target = t,
                None => break,
            }
        }
        let supported = parsed
            .parsed_options
            .get("mobile_install_supported_rules")
            .and_then(|d| d.raw_values.last().cloned())
            .unwrap_or_else(|| "android_binary".to_string());
        // Empty comma-separated segments are kept, as with Guava's `Splitter.on(',')`.
        let list: Vec<&str> = supported.split(',').collect();
        let class = match &target {
            zel_packages::Target::Rule(r) => r.rule_class.as_str(),
            _ => "",
        };
        if !list.contains(&class) {
            writeln_bytes(
                stderr,
                &format!(
                    "ERROR: mobile-install can only be run on [{}] targets. Got: {class}",
                    list.join(", ")
                ),
            );
            // `MobileInstall.Code.TARGET_TYPE_INVALID`.
            return ExitCode::from_numeric(6);
        }

        // The deployer: `<bin>/<package>/<name>_mi/launcher` plus its arguments.
        let loader_for_cfg = Arc::clone(resolver.loader());
        let config = match self.build_config_key(&parsed, &loader_for_cfg) {
            Ok(c) => c,
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                return ExitCode::COMMAND_LINE_ERROR;
            }
        };
        let label = target.label().clone();
        // Targets of other repositories live under `<bin>/external/<repo>/`, or under
        // `bazel-out/<repo>/<mnemonic>/bin/` with `--experimental_sibling_repository_layout`.
        let repo = label.package_identifier().repository();
        let sibling = !repo.is_main()
            && crate::exec_phase::opt_bool(
                &parsed,
                "experimental_sibling_repository_layout",
                false,
            );
        let mut rel = String::new();
        if !repo.is_main() && !sibling {
            let _ = write!(rel, "external/{}/", repo.name());
        }
        rel.push_str(
            label
                .package_identifier()
                .package_fragment()
                .get_relative_str(label.name())
                .path_string(),
        );
        // The configuration's full output directory name (`<cpu>-<mode>[-<suffix>][-ST-<hash>]`),
        // as in `BuildConfigurationValue.getOutputDirectoryName`.
        // Prefer the directory of the analyzed top-level target, which already reflects
        // platform mappings and transitions; fall back to the command-line configuration.
        let mnemonic = {
            let dirs = self
                .top_level_output_dirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            dirs.get(&requested_label)
                .cloned()
                .unwrap_or_else(|| config.mnemonic())
        };
        let config_dir = self.dirs.output_path().get_relative_str(&mnemonic);
        let bin = if sibling {
            self.dirs
                .output_path()
                .get_relative_str(repo.name())
                .get_relative_str(&mnemonic)
                .get_relative_str("bin")
        } else {
            config_dir.get_relative_str("bin")
        };
        let launcher = bin.get_relative_str(&format!("{rel}_mi/launcher"));
        let mut argv: Vec<String> = vec![launcher.path_string().to_string()];
        argv.extend(parsed.targets.iter().skip(1).cloned());
        argv.push(format!("--build_id={build_id}"));
        let opt = |n: &str| crate::exec_phase::opt_last(&parsed, n).unwrap_or_default();
        let tool_tag = opt("tool_tag");
        if !tool_tag.is_empty() {
            argv.push(format!("--tool_tag={tool_tag}"));
        }
        argv.push(format!("--start={}", opt("start")));
        for (flag, name) in [("--adb", "adb"), ("--device", "device")] {
            let v = opt(name);
            if !v.is_empty() {
                argv.push(format!("{flag}={v}"));
            }
        }
        for a in crate::exec_phase::opt_all(&parsed, "adb_arg") {
            argv.push(format!("--adb_arg={a}"));
        }
        let test_filter = opt("test_filter");
        if !test_filter.is_empty() {
            argv.push(format!("--test_filter={test_filter}"));
        }
        for a in crate::exec_phase::opt_all(&parsed, "test_arg") {
            if !a.is_empty() {
                argv.push(format!("--test_arg={a}"));
            }
        }
        let execroot = self.dirs.execroot();
        let cwd = execroot.parent_directory().unwrap_or(execroot);
        let cwd = cwd.path_string().to_string();
        let env = self.client_env();
        if crate::exec_phase::opt_bool(&parsed, "run_in_client", false) {
            *exec_request = Some(zel_proto::command_server::ExecRequest {
                working_directory: cwd.clone().into_bytes(),
                argv: argv.iter().map(|a| a.as_bytes().to_vec()).collect(),
                environment_variable: env
                    .iter()
                    .map(|(k, v)| zel_proto::command_server::EnvironmentVariable {
                        name: k.as_bytes().to_vec(),
                        value: v.as_bytes().to_vec(),
                    })
                    .collect(),
                environment_variable_to_clear: Vec::new(),
                should_exec: true,
                script_path: None,
                path_to_replace: vec![
                    zel_proto::command_server::PathToReplace {
                        r#type: zel_proto::command_server::PathToReplaceType::BuildWorkingDirectory,
                        value: cwd.into_bytes(),
                    },
                    zel_proto::command_server::PathToReplace {
                        r#type:
                            zel_proto::command_server::PathToReplaceType::BuildWorkspaceDirectory,
                        value: self.dirs.workspace_dir.path_string().as_bytes().to_vec(),
                    },
                ],
            });
            return ExitCode::SUCCESS;
        }
        let mut cmd = std::process::Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(&cwd)
            .env_clear()
            .envs(env.iter());
        match cmd.output() {
            Ok(out) => {
                stdout.extend_from_slice(&out.stdout);
                stderr.extend_from_slice(&out.stderr);
                if out.status.success() {
                    ExitCode::SUCCESS
                } else {
                    let status = out
                        .status
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "-1".to_string());
                    writeln_bytes(
                        stderr,
                        &format!(
                            "ERROR: Non-zero return code '{status}' from command: {}",
                            argv.join(" ")
                        ),
                    );
                    // `MobileInstall.Code.NON_ZERO_EXIT`.
                    ExitCode::from_numeric(6)
                }
            }
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: Error running program: {e}"));
                // `MobileInstall.Code.ERROR_RUNNING_PROGRAM`.
                ExitCode::from_numeric(6)
            }
        }
    }
}
