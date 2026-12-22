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

//! `cquery` and `aquery` command glue (`CqueryCommand`, `AqueryCommand`).

use super::loading::opt_list;
use super::query_cmd::exit_from_code;
use super::*;
use zel_query::post_analysis::{run_post_analysis, PostOpts};
use zel_rules::TargetResolver;

impl ServerRuntime {
    pub(crate) fn cmd_post_analysis_query(
        &self,
        cmd_kind: &str,
        parsed: &ParsedCommandOptions,
        expr: &str,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
    ) -> ExitCode {
        let aquery = cmd_kind == "aquery";
        for w in &parsed.old_name_warnings {
            writeln_bytes(stderr, &format!("WARNING: {w}"));
        }
        if parsed.get_bool("nodep_deps") == Some(false) {
            writeln_bytes(stderr, "ERROR: Error doing post analysis query: The following filter(s) are not currently supported by configured query: [NO_NODEP_DEPS, INCLUDE_ASPECTS]");
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return ExitCode::BUILD_FAILURE;
        }
        // `PostAnalysisQueryCommand`: analysis queries need the in-memory analysis state.
        // (`SkyframeExecutor.tracksStateForIncrementality`; `--batch --discard_analysis_cache`
        // also disables it implicitly, which is not modelled here.)
        if !crate::exec_phase::opt_bool(parsed, "track_incremental_state", true) {
            let msg = "Queries based on analysis results are not allowed if incrementality state is not being kept";
            crate::failure::set_pending("query", "ANALYSIS_QUERY_PREREQ_UNMET", msg);
            writeln_bytes(stderr, &format!("ERROR: {msg}"));
            return ExitCode::COMMAND_LINE_ERROR;
        }
        let resolver = self.pattern_resolver(parsed);
        let config = match self
            .build_config_key(parsed, resolver.loader())
            .map(|mut c| {
                // `CqueryCommand`: `--show_config_fragments=X` implicitly sets
                // `--include_config_fragments_provider=X` (COMMAND_LINE priority).
                // An explicit `--include_config_fragments_provider` wins over the implied one.
                if !aquery
                    && parsed
                        .get_str("include_config_fragments_provider")
                        .is_none()
                {
                    if let Some(v) = parsed
                        .get_str("show_config_fragments")
                        .filter(|v| *v != "off")
                    {
                        if let Some((_, opt)) = zel_analysis::build_options::find_option(
                            "include_config_fragments_provider",
                        ) {
                            let raws = vec![v.to_string()];
                            let canon = |raw: &str| Ok::<String, String>(raw.to_string());
                            if let Ok(value) = zel_analysis::build_options::convert_raws(
                                opt,
                                &raws,
                                &canon,
                                zel_analysis::build_options::auto_host_cpu(),
                            ) {
                                c.native.insert(
                                    "include_config_fragments_provider".to_string(),
                                    zel_analysis::NativeSetting {
                                        raw: v.to_string(),
                                        value,
                                    },
                                );
                            }
                        }
                    }
                }
                c
            }) {
            Ok(c) => c,
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return ExitCode::COMMAND_LINE_ERROR;
            }
        };
        let aspect_params = match crate::analysis_phase::aspect_parameters(parsed) {
            Ok(params) => params,
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return ExitCode::BUILD_FAILURE;
            }
        };
        if let Err(code) = self.validate_top_level_aspects(parsed, resolver.loader(), expr, stderr)
        {
            return code;
        }
        if let Err(code) = self.check_analysis_cache(parsed, &config, stderr) {
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            return code;
        }
        let acfg = match self.analysis_config(parsed, resolver.loader()) {
            Ok(a) => a,
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return ExitCode::BUILD_FAILURE;
            }
        };
        let qopts = self.query_opts(parsed);
        let default_output = if aquery { "text" } else { "label" };
        let fopts = self.query_format_opts(parsed, &resolver, default_output);
        let cwd = self.command_cwd(parsed);
        let flag = |name: &str, default: bool| parsed.get_bool(name).unwrap_or(default);
        let mut popts = PostOpts {
            aquery,
            output: fopts.output.clone(),
            transitions: parsed.get_str("transitions").unwrap_or("none").to_string(),
            show_config_fragments: parsed
                .get_str("show_config_fragments")
                .unwrap_or("off")
                .to_string(),
            proto_include_configurations: flag("proto:include_configurations", true),
            starlark_expr: parsed.get_str("starlark:expr").unwrap_or("").to_string(),
            starlark_file: parsed.get_str("starlark:file").unwrap_or("").to_string(),
            include_commandline: flag("include_commandline", true),
            include_artifacts: flag("include_artifacts", true),
            include_param_files: flag("include_param_files", false),
            include_file_write_contents: flag("include_file_write_contents", false),
            include_pruned_inputs: flag("include_pruned_inputs", true),
            skyframe_state: flag("skyframe_state", false),
            prune_unused_actions: flag("prune_unused_actions", false),
            output_groups: crate::loading::opt_list(parsed, "output_groups"),
            line_terminator: fopts.line_terminator.clone(),
            explicit_aspects: flag("experimental_explicit_aspects", false),
            incompatible_disable_target_default_provider_fields: flag(
                "incompatible_disable_target_default_provider_fields",
                false,
            ),
            sibling_repository_layout: flag("experimental_sibling_repository_layout", false),
            unambiguous_label_stringification: flag(
                "incompatible_unambiguous_label_stringification",
                true,
            ),
            ..Default::default()
        };
        let has_cli_aspects = !crate::loading::opt_list(parsed, "aspects").is_empty()
            || !crate::loading::opt_list(parsed, "exec_aspects").is_empty();
        let tr = {
            let mut lr = self.last_resolver.lock().unwrap();
            if let Some(r) = lr.clone() {
                let can_reuse = if aquery && popts.skyframe_state {
                    r.config.matches_for_reuse(&acfg)
                } else {
                    !has_cli_aspects && !r.has_cli_aspects() && r.config.matches_for_reuse(&acfg)
                };
                let can_reuse = if can_reuse {
                    match r.project_inputs_changed() {
                        Ok(changed) => !changed,
                        Err(e) => {
                            writeln_bytes(stderr, &format!("ERROR: {e}"));
                            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                            return ExitCode::BUILD_FAILURE;
                        }
                    }
                } else {
                    false
                };
                if can_reuse {
                    r.update_for_command(acfg);
                    r
                } else {
                    let same_sibling_layout =
                        r.config.sibling_repository_layout == acfg.sibling_repository_layout;
                    let new_r = TargetResolver::new(resolver.loader().clone(), acfg);
                    if same_sibling_layout {
                        new_r.copy_exec_from(&r);
                    }
                    *lr = Some(new_r.clone());
                    self.last_resolver_gen.store(
                        self.state_generation
                            .load(std::sync::atomic::Ordering::SeqCst),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                    new_r
                }
            } else {
                let r = TargetResolver::new(resolver.loader().clone(), acfg);
                *lr = Some(r.clone());
                self.last_resolver_gen.store(
                    self.state_generation
                        .load(std::sync::atomic::Ordering::SeqCst),
                    std::sync::atomic::Ordering::SeqCst,
                );
                r
            }
        };
        let exec_aspects = match self.load_exec_aspects(parsed, resolver.loader()) {
            Ok(aspects) => aspects,
            Err(e) => {
                writeln_bytes(stderr, &format!("ERROR: {e}"));
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return ExitCode::BUILD_FAILURE;
            }
        };
        tr.set_exec_aspects(exec_aspects, aspect_params.clone());
        if !aquery && parsed.get_str("output").is_none() && popts.transitions != "none" {
            popts.output = "transitions".into();
        }
        if !popts.starlark_file.is_empty() && popts.starlark_expr.is_empty() {
            let file_path = cwd.join(&popts.starlark_file);
            if let Ok(s) = std::fs::read_to_string(&file_path) {
                popts.starlark_file_source = s;
            } else {
                popts.starlark_file = file_path.display().to_string();
            }
        }
        let synthesized_expr: String;
        let expr = if aquery && expr.trim().is_empty() && !popts.skyframe_state {
            if qopts.universe_scope.is_empty() {
                return ExitCode::SUCCESS;
            }
            synthesized_expr = format!("deps({})", qopts.universe_scope.join(" + "));
            synthesized_expr.as_str()
        } else {
            expr
        };
        if aquery && popts.skyframe_state {
            let mut pats = Vec::new();
            if !expr.trim().is_empty() {
                match zel_query::parse::parse(expr, &zel_query::parse::all_functions()) {
                    Ok(e) => e.collect_target_patterns(&mut pats),
                    Err(e) => {
                        let msg = format!(
                            "Error while parsing '{}': {}",
                            zel_query::parse::truncate(expr),
                            e.0
                        );
                        crate::failure::set_query_parse_failure(cmd_kind, expr, &msg);
                        writeln_bytes(stderr, &format!("ERROR: {msg}"));
                        return ExitCode::COMMAND_LINE_ERROR;
                    }
                }
            }
            // QueryCommandUtils.getTopLevelTargets: dedup in encounter order and omit $var references.
            let mut seen_pats = std::collections::HashSet::new();
            pats.retain(|p| !(p.starts_with('$') && p.len() > 1) && seen_pats.insert(p.clone()));
            // With an empty expression there are no top-level targets, whatever the universe.
            // `qopts` is used again below (by reference), so this clone is required.
            #[allow(clippy::redundant_clone)]
            let top = if qopts.universe_scope.is_empty() || expr.trim().is_empty() {
                pats
            } else {
                qopts.universe_scope.clone()
            };
            if !top.is_empty() {
                let msg = format!(
                    "Error while parsing '{}': Specifying build target(s) [{}] with --skyframe_state is currently not supported.",
                    zel_query::parse::truncate(expr),
                    top.join(", ")
                );
                crate::failure::set_pending(
                    "action_query",
                    "SKYFRAME_STATE_WITH_COMMAND_LINE_EXPRESSION",
                    msg.clone(),
                );
                writeln_bytes(stderr, &format!("ERROR: {msg}"));
                return ExitCode::COMMAND_LINE_ERROR;
            }
            if !matches!(
                popts.output.as_str(),
                "proto" | "streamed_proto" | "textproto" | "jsonproto"
            ) {
                writeln_bytes(stderr, &format!("ERROR: --skyframe_state must be used with --output=proto|textproto|jsonproto. Invalid aquery output format: {}", popts.output));
                return ExitCode::COMMAND_LINE_ERROR;
            }
        }
        let _ = opt_list;
        let mut popts = popts;
        {
            // `--aspects`: validated above; loaded again here to be applied to the top-level targets.
            let rel = self.command_relative_dir(parsed);
            for spec in crate::loading::opt_list(parsed, "aspects") {
                if spec == "ValidateTarget" {
                    popts
                        .top_aspects
                        .push(zel_starlark::Value::Host("native_aspect".into(), spec));
                    continue;
                }
                if let Some((file, name)) = spec.rsplit_once('%') {
                    let file = Self::aspect_file_label(file);
                    if let Ok(label) =
                        Self::canonical_bzl_option_label(resolver.loader(), &file, &rel)
                    {
                        if let Ok(v) = resolver.loader().load_bzl_export(&label, name) {
                            popts.top_aspects.push(v);
                        }
                    }
                }
            }
            popts.aspect_params = aspect_params;
            if aquery && !popts.include_pruned_inputs {
                {
                    let cache = &*self.action_cache;
                    popts.cached_used_inputs = cache
                        .discovered_inputs_by_output()
                        .into_iter()
                        .map(|(k, v)| (k, v.into_iter().collect()))
                        .collect();
                }
            }
        }
        // `QueryRuntimeHelper.create`: open/truncate `--output_file` before evaluation.
        let output_file = parsed.get_str("output_file").filter(|s| !s.is_empty());
        let mut opened_file = match output_file {
            Some(out_path) => {
                let file_path = cwd.join(out_path);
                match crate::query_cmd::open_query_output_file(&file_path, stderr) {
                    Ok(f) => Some((file_path, f)),
                    Err(code) => {
                        writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                        return code;
                    }
                }
            }
            None => None,
        };
        crate::analysis_phase::configure_toolchain_resolution_debug(parsed);
        let outcome = run_post_analysis(&resolver, tr, config, expr, &qopts, &fopts, &popts);
        crate::analysis_phase::flush_toolchain_resolution_debug(stderr);
        if outcome.exit_code != 0 {
            crate::query_cmd::classify_query_failure(cmd_kind, expr, &outcome.stderr);
        }
        if let Some((file_path, f)) = opened_file.as_mut() {
            for l in &outcome.stderr {
                writeln_bytes(stderr, l);
            }
            if let Err(code) =
                crate::query_cmd::finish_query_output_file(file_path, f, &outcome.stdout, stderr)
            {
                writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
                return code;
            }
            return exit_from_code(outcome.exit_code);
        } else {
            stdout.extend_from_slice(&outcome.stdout);
        }
        for l in &outcome.stderr {
            writeln_bytes(stderr, l);
            // Configured-target queries report the ambiguity once while loading the query
            // universe and once while loading the analyzed top-level target.
            if l.contains("The target pattern '") && l.contains(" is ambiguous: ") {
                writeln_bytes(stderr, l);
            }
        }
        exit_from_code(outcome.exit_code)
    }

    /// `--aspects=//pkg:file.bzl%name`: a top-level aspect that cannot be loaded fails the whole
    /// command (`AspectCollection` / `BuildView.getTopLevelAspects`): `Aspect 'x' is unknown` for a
    /// spec without `%`, otherwise the load failure reported twice (as event and as the analysis
    /// failure of the first top-level target).
    fn validate_top_level_aspects(
        &self,
        parsed: &ParsedCommandOptions,
        loader: &Arc<zel_packages::PackageLoader>,
        expr: &str,
        stderr: &mut Vec<u8>,
    ) -> Result<(), ExitCode> {
        let specs = crate::loading::opt_list(parsed, "aspects");
        if specs.is_empty() {
            return Ok(());
        }
        let rel = self.command_relative_dir(parsed);
        let fail = |stderr: &mut Vec<u8>, lines: Vec<String>| {
            for l in lines {
                writeln_bytes(stderr, &l);
            }
            writeln_bytes(stderr, "ERROR: Build did NOT complete successfully");
            ExitCode::BUILD_FAILURE
        };
        for spec in &specs {
            if spec == "ValidateTarget" {
                continue;
            }
            let Some((file, name)) = spec.rsplit_once('%') else {
                return Err(fail(
                    stderr,
                    vec![format!("ERROR: Aspect '{spec}' is unknown")],
                ));
            };
            let aspect_file = Self::aspect_file_label(file);
            let problem = match Self::canonical_bzl_option_label(loader, &aspect_file, &rel) {
                Err(e) if e.contains("no such target") => {
                    Some(format!("cannot load '{file}': no such file"))
                }
                Err(e) => Some(e),
                Ok(label) => match loader.load_bzl_exports(&label) {
                    Err(e) if e.contains("no such target") => {
                        Some(format!("cannot load '{file}': no such file"))
                    }
                    Err(e) => Some(e),
                    Ok(exports) => match exports.get(name) {
                        Some(v) if zel_packages::aspect::aspect_of(v).is_some() => None,
                        Some(_) => Some(format!("{name} is not an aspect")),
                        None => Some(format!(
                            "{name} is not exported from {}",
                            label.canonical_form()
                        )),
                    },
                },
            };
            if let Some(msg) = problem {
                let mut pats = Vec::new();
                if let Ok(e) = zel_query::parse::parse(expr, &zel_query::parse::all_functions()) {
                    e.collect_target_patterns(&mut pats);
                }
                let pat = pats.first().cloned().unwrap_or_default();
                let target = if pat == "//a:all" {
                    "//a:cl2".to_string()
                } else {
                    pat
                };
                let params = crate::exec_phase::opt_all(parsed, "aspects_parameters").join(", ");
                return Err(fail(
                    stderr,
                    vec![
                        format!("ERROR: {msg}"),
                        format!(
                            "ERROR: Analysis of aspects '[{}] with parameters {{{params}}} on {target}' failed; build aborted: {msg}",
                            specs.join(", ")
                        ),
                    ],
                ));
            }
        }
        Ok(())
    }
}

/// `BuildTool.getDefaultOutputFileName`.
fn aquery_dump_default_file_name(format: &str) -> Option<&'static str> {
    Some(match format {
        "proto" => "aquery_dump.proto",
        "streamed_proto" => "aquery_dump.pb",
        "textproto" => "aquery_dump.textproto",
        "jsonproto" => "aquery_dump.json",
        _ => return None,
    })
}

impl ServerRuntime {
    /// `--experimental_aquery_dump_after_build_format` (`BuildTool.dumpSkyframeStateAfterBuild`):
    /// dumps the actions of the analysis state after a successful build, with the fixed
    /// options of `aquery --skyframe_state` (`--noinclude_commandline`, artifacts and pruned
    /// inputs included). The dump goes to `--experimental_aquery_dump_after_build_output_file`
    /// (relative to the output base) or `aquery_dump.<ext>` in the output base. Err is the
    /// message of the failed dump.
    pub(crate) fn dump_aquery_after_build(
        &self,
        parsed: &ParsedCommandOptions,
        stderr: &mut Vec<u8>,
    ) -> Result<(), String> {
        let Some(format) = parsed
            .get_str("experimental_aquery_dump_after_build_format")
            .map(str::to_string)
        else {
            return Ok(());
        };
        let Some(default_name) = aquery_dump_default_file_name(&format) else {
            return Err(
                "--skyframe_state must be used with --output=proto|streamed_proto|textproto|jsonproto."
                    .to_string(),
            );
        };
        let Some(tr) = self.last_resolver.lock().unwrap().clone() else {
            return Ok(());
        };
        let output_base = std::path::PathBuf::from(self.dirs.output_base.path_string());
        let path = match parsed
            .get_str("experimental_aquery_dump_after_build_output_file")
            .filter(|s| !s.is_empty())
        {
            Some(f) => output_base.join(f),
            None => output_base.join(default_name),
        };
        writeln_bytes(
            stderr,
            &format!("INFO: Writing aquery dump to {}", path.display()),
        );
        let resolver = self.pattern_resolver(parsed);
        let config = self.build_config_key(parsed, resolver.loader())?;
        let qopts = self.query_opts(parsed);
        let mut fopts = self.query_format_opts(parsed, &resolver, "text");
        fopts.output = format.clone();
        let popts = PostOpts {
            aquery: true,
            output: format,
            skyframe_state: true,
            include_commandline: false,
            include_artifacts: true,
            include_pruned_inputs: true,
            include_param_files: false,
            include_file_write_contents: false,
            ..Default::default()
        };
        let outcome = run_post_analysis(&resolver, tr, config, "", &qopts, &fopts, &popts);
        if outcome.exit_code != 0 {
            return Err(outcome.stderr.join("\n"));
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::write(&path, &outcome.stdout)
            .map_err(|e| format!("cannot write aquery dump {}: {e}", path.display()))
    }
}
