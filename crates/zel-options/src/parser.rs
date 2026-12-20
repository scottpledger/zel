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

//! Schema-driven options parser matching Bazel's `OptionsParserImpl.java`.

use crate::converters::{
    convert_flag_alias, convert_option_with_home, expand_tilde_path_with_home, resolve_user_home,
};
use crate::definition::{OptionDefinition, OptionValueDescription};
use crate::error::OptionsParsingError;
use crate::flag_tables::{
    get_command_abbrev_map, get_command_allowed_classes, get_command_options_map,
    is_command_allowed, ALL_COMMAND_OPTIONS,
};
use crate::invocation_policy::{
    flag_policy_text, FlagPolicy, InvocationPolicy, PolicyOperation, ReplacementValue, SetValue,
    SetValueBehavior, UseDefault,
};
use crate::priority::{OptionPriority, PriorityCategory};
use crate::spellcheck::did_you_mean;
use crate::types::{OptionType, OptionValue};
use std::collections::{BTreeMap, HashSet};
use zel_vfs::PathFragment;

/// A skipped option token (e.g. Starlark flag `--//...` or `--@...`) recorded with priority
/// and explicitness metadata (`OptionsParserImpl.skippedOptions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedArg {
    pub raw_arg: String,
    pub priority: OptionPriority,
    pub is_explicit: bool,
    pub expanded_from: Option<&'static str>,
}

/// A syntactically recognized Starlark build-setting occurrence on the command line / rc file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarlarkOccurrence {
    /// Original argument token (e.g. `--//pkg:flag`, `--no//pkg:flag`, `--//pkg:flag=val`, or `--alias`).
    pub raw_arg: String,
    /// Target name after `--` (or `--no` when no `=`): e.g. `//pkg:flag` or `no//pkg:flag`.
    pub flag_name: String,
    /// Inline value when `=` was present (`None` for bare `--//pkg:flag` / `--no//pkg:flag`).
    pub value: Option<String>,
    /// True when `=` was absent and `--no` prefix was used.
    pub negated: bool,
    /// Next token if it does not start with `-` (used for `Did you mean <flag>=<val>?`).
    pub next_non_flag_token: Option<String>,
}

/// Returns true iff `arg` starts with one of Bazel's `OptionsParser.STARLARK_SKIPPED_PREFIXES`
/// (`--//`, `--@`, `--no//`, `--no@`), which also matches canonical repo prefixes (`--@@`, `--no@@`).
/// A flag policy after command filtering and expansion (`FlagPolicyWithContext`).
#[derive(Clone)]
struct EffectivePolicy {
    /// The name as written in the policy (the child's own name for expanded policies).
    flag_name: String,
    def: &'static OptionDefinition,
    operation: Option<PolicyOperation>,
    custom_error_message: Option<String>,
    /// The original policy, for error messages.
    raw: FlagPolicy,
}

fn undefined_behavior(p: &EffectivePolicy) -> OptionsParsingError {
    OptionsParsingError::new(format!(
        "SetValue operation from invocation policy for has an undefined behavior: {}",
        flag_policy_text(&p.raw).trim_end()
    ))
}

pub(crate) fn is_starlark_skipped_prefix(arg: &str) -> bool {
    arg.starts_with("--//")
        || arg.starts_with("--@")
        || arg.starts_with("--no//")
        || arg.starts_with("--no@")
}

/// Returns true iff `command` runs analysis (`Command.BuildPhase.analyzes()`).
pub fn command_analyzes(command: &str) -> bool {
    matches!(
        command,
        "build"
            | "test"
            | "coverage"
            | "run"
            | "cquery"
            | "aquery"
            | "fetch"
            | "vendor"
            | "print_action"
            | "mobile-install"
    )
}

/// Parsed command options matching Bazel's command option models.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedCommandOptions {
    /// `RunRequest.invocation_policy` handed over by the server (see
    /// [`SERVER_INVOCATION_POLICY_ARG`]); applied after parsing.
    pub server_invocation_policy: Option<String>,
    // Legacy fields for backward compatibility with zel-server
    pub compilation_mode: String,
    pub jobs: usize,
    pub keep_going: bool,
    pub subcommands: bool,
    pub verbose_failures: bool,
    pub expunge: bool,
    pub expunge_async: bool,
    pub query_output_format: String,
    pub show_make_env: bool,
    pub disk_cache: Option<PathFragment>,
    pub profile: Option<PathFragment>,
    pub build_event_json_file: Option<PathFragment>,
    pub test_output: String,
    pub test_filter: Option<String>,
    pub spawn_strategy: String,
    pub user_defines: BTreeMap<String, String>,
    pub canonical_flags: Vec<String>,
    pub targets: Vec<String>,
    pub passthrough_args: Vec<String>,

    // Starlark and schema-driven enhancements
    pub starlark_options: BTreeMap<String, String>,
    /// Every `--//pkg:flag=value` occurrence in command-line order (list-typed flags accumulate them).
    pub starlark_occurrences: Vec<(String, String)>,
    /// Raw Starlark flag occurrences with exact `value: Option<String>` and `negated` preserved for `StarlarkOptionsParser`.
    pub raw_starlark_args: Vec<StarlarkOccurrence>,
    pub flag_aliases: BTreeMap<String, String>,
    pub parsed_options: BTreeMap<String, OptionValueDescription>,
    /// Every parsed option occurrence in encounter order, including overridden ones, implicit
    /// requirements and expansion options themselves (`OptionsParserImpl.parsedOptions`).
    pub parsed_occurrences: Vec<ParsedOccurrence>,
    /// `Option '<old>' is deprecated: Use --<name> instead` for options given by their `oldName`.
    pub old_name_warnings: Vec<String>,
    /// Parser warnings (expansion value ignored, expansion override, implicit-default, etc.).
    pub warnings: Vec<String>,
    /// Pre-`--` residue tokens in encounter order (`OptionsParserImplResult.preDoubleDashResidue`).
    pub pre_double_dash_residue: Vec<String>,
    /// Post-`--` residue tokens in encounter order (`OptionsParserImplResult.postDoubleDashResidue`).
    pub post_double_dash_residue: Vec<String>,
    /// Skipped Starlark option tokens in priority order (`OptionsParserImpl.skippedOptions`).
    pub skipped_args: Vec<SkippedArg>,
    /// All `--flag_alias=name=target` mappings (including native flag targets) for shorthand swap.
    command_line_aliases: BTreeMap<String, String>,
    /// Effective home directory for `~` expansion in `PathFragment`-based converters (`--client_env`
    /// `HOME` / `USERPROFILE` overriding process `HOME` / `USERPROFILE`).
    user_home: Option<String>,
}

/// One parsed option occurrence (`ParsedOptionDescription`).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedOccurrence {
    pub definition: &'static OptionDefinition,
    pub priority: OptionPriority,
    /// Unconverted value; `None` for booleans, void options and expansion options.
    pub value: Option<String>,
    /// The value of a plain boolean option.
    pub bool_value: Option<bool>,
    /// Written by the user: neither an expansion child nor an implicit requirement.
    pub explicit: bool,
}

/// `--jobs` default (`auto` = `HOST_CPUS`, capped at `MAX_JOBS`); kept as a plain number for the
/// legacy `jobs` field. The authoritative evaluation of the raw flag string is `zel-exec`'s.
fn default_jobs() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    cpus.clamp(1, zel_util::resource_converter::MAX_JOBS as usize)
}

impl Default for ParsedCommandOptions {
    fn default() -> Self {
        Self {
            server_invocation_policy: None,
            compilation_mode: "fastbuild".to_string(),
            jobs: default_jobs(),
            keep_going: false,
            subcommands: false,
            verbose_failures: false,
            expunge: false,
            expunge_async: false,
            query_output_format: "label".to_string(),
            show_make_env: false,
            disk_cache: None,
            profile: None,
            build_event_json_file: None,
            test_output: "summary".to_string(),
            test_filter: None,
            spawn_strategy: "local".to_string(),
            user_defines: BTreeMap::new(),
            canonical_flags: Vec::new(),
            targets: Vec::new(),
            passthrough_args: Vec::new(),
            starlark_options: BTreeMap::new(),
            starlark_occurrences: Vec::new(),
            raw_starlark_args: Vec::new(),
            flag_aliases: BTreeMap::new(),
            parsed_options: BTreeMap::new(),
            parsed_occurrences: Vec::new(),
            old_name_warnings: Vec::new(),
            warnings: Vec::new(),
            pre_double_dash_residue: Vec::new(),
            post_double_dash_residue: Vec::new(),
            skipped_args: Vec::new(),
            command_line_aliases: BTreeMap::new(),
            user_home: resolve_user_home(None),
        }
    }
}

/// The argument the server uses to hand `RunRequest.invocation_policy` to the option parser. It
/// is not a user-visible flag (Bazel's `--invocation_policy` is a startup option): the parser
/// removes it before any option is looked up.
pub const SERVER_INVOCATION_POLICY_ARG: &str = "--zel_server_invocation_policy=";

/// Splits the server's invocation policy argument off `args`.
fn split_server_invocation_policy(args: &[String]) -> (Option<Vec<String>>, Option<String>) {
    let Some(i) = args
        .iter()
        .take_while(|a| a.as_str() != "--")
        .position(|a| a.starts_with(SERVER_INVOCATION_POLICY_ARG))
    else {
        return (None, None);
    };
    let policy = args[i][SERVER_INVOCATION_POLICY_ARG.len()..].to_string();
    let rest = args
        .iter()
        .enumerate()
        .filter(|(j, _)| *j != i)
        .map(|(_, a)| a.clone())
        .collect();
    (Some(rest), Some(policy))
}

impl ParsedCommandOptions {
    /// Extracts `--client_env=NAME=VALUE` and `--client_env NAME=VALUE` (before `--`) into a map
    /// where later occurrences overwrite earlier ones (`ClientOptions.clientEnv` + `CommandEnvironment`).
    pub fn extract_client_env(args: &[String]) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if a == "--" {
                break;
            }
            if let Some(rest) = a.strip_prefix("--client_env=") {
                if let Ok((k, v)) = crate::converters::convert_assignment(rest) {
                    map.insert(k, v);
                }
                i += 1;
            } else if a == "--client_env" && i + 1 < args.len() {
                if let Ok((k, v)) = crate::converters::convert_assignment(&args[i + 1]) {
                    map.insert(k, v);
                }
                i += 2;
            } else {
                i += 1;
            }
        }
        map
    }

    /// Returns the `--client_env` map recorded in `parsed_options`, last assignment winning.
    pub fn client_env_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        if let Some(desc) = self.parsed_options.get("client_env") {
            if let OptionValue::List(items) = &desc.value {
                for item in items {
                    if let OptionValue::Entry(k, v) = item {
                        if let Some(val) = v.as_str() {
                            map.insert(k.clone(), val.to_string());
                        }
                    }
                }
            }
        }
        map
    }

    /// Default parse without command context (defaults to "build").
    pub fn parse(args: &[String]) -> Result<Self, OptionsParsingError> {
        Self::parse_for_command("build", args)
    }

    /// Parses command-line arguments for a specific command (e.g. "build", "test", "run", "query").
    pub fn parse_for_command(command: &str, args: &[String]) -> Result<Self, OptionsParsingError> {
        Self::parse_internal(
            command,
            args,
            PriorityCategory::CommandLine,
            true,
            true,
            None,
        )
    }

    /// Best-effort variant of [`Self::parse_for_command`]: runs normal parsing first, and if any
    /// option or config fails to parse, re-parses leniently skipping invalid tokens so valid
    /// observability/BES/TLS/auth/metadata options are still extracted.
    pub fn parse_for_command_best_effort(command: &str, args: &[String]) -> Self {
        if let Ok(parsed) = Self::parse_for_command(command, args) {
            return parsed;
        }
        let (stripped, server_policy) = split_server_invocation_policy(args);
        let args = stripped.as_deref().unwrap_or(args);
        let mut opts = Self {
            server_invocation_policy: server_policy,
            ..Self::default()
        };
        let mut initial_client_env = Self::extract_client_env(args);
        opts.user_home = resolve_user_home(Some(&initial_client_env));

        let has_rc_partition = args.iter().any(|a| {
            a == "--rc_source"
                || a == "--default_override"
                || a.starts_with("--rc_source=")
                || a.starts_with("--default_override=")
        });

        let effective_args_owned;
        let effective_args: &[String] = if has_rc_partition {
            let mut override_rc = crate::rc::BazelrcConfig::default();
            match crate::rc::partition_rc_sources_and_apply(&mut override_rc, args) {
                Ok(remaining) => {
                    if !override_rc.sections.is_empty() {
                        let rc_expanded = crate::config_expander::expand_command_args_best_effort(
                            &override_rc,
                            command,
                            &[],
                        );
                        if !rc_expanded.is_empty() {
                            let mut rc_env = Self::extract_client_env(&rc_expanded);
                            rc_env.extend(initial_client_env.clone());
                            initial_client_env = rc_env;
                            opts.user_home = resolve_user_home(Some(&initial_client_env));
                            let rc_prio =
                                OptionPriority::lowest_at_category(PriorityCategory::RcFile);
                            let _ = opts.parse_into_mode(
                                command,
                                &rc_expanded,
                                rc_prio,
                                "rc_override",
                                None,
                                None,
                                true,
                            );
                        }
                        let has_cli_config = remaining
                            .iter()
                            .take_while(|a| a.as_str() != "--")
                            .any(|a| a == "--config" || a.starts_with("--config="));
                        if has_cli_config {
                            effective_args_owned =
                                crate::config_expander::expand_cli_configs_only_best_effort(
                                    &override_rc,
                                    command,
                                    &remaining,
                                );
                            initial_client_env
                                .extend(Self::extract_client_env(&effective_args_owned));
                            opts.user_home = resolve_user_home(Some(&initial_client_env));
                        } else {
                            effective_args_owned = remaining;
                        }
                    } else {
                        effective_args_owned = remaining;
                    }
                    &effective_args_owned
                }
                Err(_) => args,
            }
        } else {
            args
        };

        let priority = OptionPriority::lowest_at_category(PriorityCategory::CommandLine);
        if let Ok((pre, post)) = opts.parse_into_mode(
            command,
            effective_args,
            priority,
            "command line",
            None,
            None,
            true,
        ) {
            opts.pre_double_dash_residue = pre;
            opts.post_double_dash_residue = post;
        }
        let _ = opts.apply_edit_options(command);
        opts
    }

    /// Parses command-line arguments without `editOptions` or invocation policy (for `canonicalize-flags`).
    pub fn parse_for_command_no_edit(
        command: &str,
        args: &[String],
    ) -> Result<Self, OptionsParsingError> {
        Self::parse_internal(
            command,
            args,
            PriorityCategory::CommandLine,
            false,
            false,
            None,
        )
    }

    /// Like [`Self::parse_for_command_no_edit`], seeded with `--flag_alias` mappings parsed before `--`.
    pub fn parse_for_command_no_edit_with_aliases(
        command: &str,
        args: &[String],
        initial_aliases: &BTreeMap<String, String>,
    ) -> Result<Self, OptionsParsingError> {
        Self::parse_internal(
            command,
            args,
            PriorityCategory::CommandLine,
            false,
            false,
            Some(initial_aliases),
        )
    }

    /// Parses options with a specific initial priority category.
    pub fn parse_with_priority(
        command: &str,
        args: &[String],
        priority: PriorityCategory,
    ) -> Result<Self, OptionsParsingError> {
        Self::parse_internal(command, args, priority, true, true, None)
    }

    /// `OptionsParser.getResidue`: pre-`--` followed by post-`--` residue.
    pub fn get_residue(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(
            self.pre_double_dash_residue.len() + self.post_double_dash_residue.len(),
        );
        out.extend(self.pre_double_dash_residue.iter().cloned());
        out.extend(self.post_double_dash_residue.iter().cloned());
        out
    }

    /// `OptionsParser.getPreDoubleDashResidue`: returns full residue when post-`--` is empty,
    /// otherwise filters out elements contained in `post_double_dash_residue`.
    pub fn get_pre_double_dash_residue(&self) -> Vec<String> {
        if self.post_double_dash_residue.is_empty() {
            return self.get_residue();
        }
        self.get_residue()
            .into_iter()
            .filter(|item| !self.post_double_dash_residue.contains(item))
            .collect()
    }

    pub fn get_post_double_dash_residue(&self) -> &[String] {
        &self.post_double_dash_residue
    }

    /// `OptionsParser.getExplicitStarlarkOptions`: intersects explicit skipped option keys
    /// (`raw_arg[2..]` split on `=`) with parsed `starlark_options`.
    pub fn get_explicit_starlark_options(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for skipped in &self.skipped_args {
            if !skipped.is_explicit {
                continue;
            }
            if let Some(rest) = skipped.raw_arg.strip_prefix("--") {
                let key = rest.split('=').next().unwrap_or("");
                if let Some(val) = self.starlark_options.get(key) {
                    out.insert(key.to_string(), val.clone());
                }
            }
        }
        out
    }

    pub fn get_warnings(&self) -> &[String] {
        &self.warnings
    }

    fn parse_internal(
        command: &str,
        args: &[String],
        initial_priority: PriorityCategory,
        run_edit_options: bool,
        run_invocation_policy: bool,
        initial_aliases: Option<&BTreeMap<String, String>>,
    ) -> Result<Self, OptionsParsingError> {
        let (stripped, server_policy) = split_server_invocation_policy(args);
        let args = stripped.as_deref().unwrap_or(args);
        let mut opts = Self {
            server_invocation_policy: server_policy,
            ..Self::default()
        };
        let mut initial_client_env = Self::extract_client_env(args);
        opts.user_home = resolve_user_home(Some(&initial_client_env));
        if let Some(aliases) = initial_aliases {
            for (k, v) in aliases {
                opts.command_line_aliases.insert(k.clone(), v.clone());
                opts.flag_aliases.insert(k.clone(), v.clone());
            }
        }

        let has_rc_partition = args.iter().any(|a| {
            a == "--rc_source"
                || a == "--default_override"
                || a.starts_with("--rc_source=")
                || a.starts_with("--default_override=")
        });

        let effective_args_owned;
        let effective_args: &[String] = if has_rc_partition {
            let mut override_rc = crate::rc::BazelrcConfig::default();
            let remaining = crate::rc::partition_rc_sources_and_apply(&mut override_rc, args)?;
            if !override_rc.sections.is_empty() {
                let (rc_expanded, _) =
                    crate::config_expander::expand_command_args(&override_rc, command, &[])?;
                if !rc_expanded.is_empty() {
                    let mut rc_env = Self::extract_client_env(&rc_expanded);
                    rc_env.extend(initial_client_env.clone());
                    initial_client_env = rc_env;
                    opts.user_home = resolve_user_home(Some(&initial_client_env));
                    let rc_prio = OptionPriority::lowest_at_category(PriorityCategory::RcFile);
                    let _ =
                        opts.parse_into(command, &rc_expanded, rc_prio, "rc_override", None, None)?;
                }
                let has_cli_config = remaining
                    .iter()
                    .take_while(|a| a.as_str() != "--")
                    .any(|a| a == "--config" || a.starts_with("--config="));
                if has_cli_config {
                    effective_args_owned = crate::config_expander::expand_cli_configs_only(
                        &override_rc,
                        command,
                        &remaining,
                    )?;
                    initial_client_env.extend(Self::extract_client_env(&effective_args_owned));
                    opts.user_home = resolve_user_home(Some(&initial_client_env));
                } else {
                    effective_args_owned = remaining;
                }
            } else {
                effective_args_owned = remaining;
            }
            &effective_args_owned
        } else {
            args
        };

        let priority = OptionPriority::lowest_at_category(initial_priority);
        let (pre, post) = opts.parse_into(
            command,
            effective_args,
            priority,
            "command line",
            None,
            None,
        )?;
        opts.pre_double_dash_residue = pre;
        opts.post_double_dash_residue = post;

        // Populate legacy `targets` and `passthrough_args` for server compatibility.
        opts.targets
            .extend(opts.pre_double_dash_residue.iter().cloned());
        if !opts.post_double_dash_residue.is_empty() {
            if command == "run" {
                if opts.targets.is_empty() {
                    opts.targets.push(opts.post_double_dash_residue[0].clone());
                    opts.passthrough_args
                        .extend_from_slice(&opts.post_double_dash_residue[1..]);
                } else {
                    opts.passthrough_args
                        .extend_from_slice(&opts.post_double_dash_residue);
                }
            } else {
                opts.targets
                    .extend_from_slice(&opts.post_double_dash_residue);
            }
        }

        if run_edit_options {
            opts.apply_edit_options(command)?;
        }

        // Apply invocation policy if --invocation_policy was set. `canonicalize-flags` declares
        // `--invocation_policy` as its own option (`CanonicalizeCommand.Options`) and only applies it to
        // the flags it canonicalizes, never to its own options.
        if run_invocation_policy {
            if let Some(policy_val) = opts
                .server_invocation_policy
                .clone()
                .or_else(|| opts.get_str("invocation_policy").map(str::to_string))
                .filter(|_| command != "canonicalize-flags")
            {
                if !policy_val.is_empty() {
                    let policy = InvocationPolicy::parse(&policy_val).map_err(|_| {
                        OptionsParsingError::new(format!(
                            "Malformed value of --invocation_policy: {policy_val}"
                        ))
                    })?;
                    opts.apply_invocation_policy(&policy, command)?;
                }
            }
        }

        Ok(opts)
    }

    fn parse_edit_args(
        &mut self,
        command: &str,
        args: &[String],
        category: PriorityCategory,
    ) -> Result<(), OptionsParsingError> {
        let _ = self.parse_into(
            command,
            args,
            OptionPriority::lowest_at_category(category),
            "command line",
            None,
            None,
        )?;
        Ok(())
    }

    fn apply_edit_options(&mut self, command: &str) -> Result<(), OptionsParsingError> {
        // TestCommand.editOptions (inherited by test, coverage, cquery)
        if matches!(command, "test" | "coverage" | "cquery")
            && self.test_output.eq_ignore_ascii_case("streamed")
        {
            self.parse_edit_args(
                command,
                &[
                    "--test_sharding_strategy=disabled".to_string(),
                    "--test_strategy=exclusive".to_string(),
                ],
                PriorityCategory::SoftwareRequirement,
            )?;
        }
        if command == "coverage" {
            self.parse_edit_args(
                command,
                &["--collect_code_coverage".to_string()],
                PriorityCategory::SoftwareRequirement,
            )?;
            self.parse_edit_args(
                command,
                &["--test_timeout=300,600,1200,3600".to_string()],
                PriorityCategory::ComputedDefault,
            )?;
        } else if command == "cquery" {
            if self.get_str("transitions").is_some_and(|t| t != "none") {
                self.parse_edit_args(
                    command,
                    &["--output=transitions".to_string()],
                    PriorityCategory::ComputedDefault,
                )?;
            }
            self.parse_edit_args(
                command,
                &["--nobuild".to_string(), "--build_manual_tests".to_string()],
                PriorityCategory::ComputedDefault,
            )?;
            self.parse_edit_args(
                command,
                &[
                    "--noexpand_test_suites".to_string(),
                    "--nobuild_tests_only".to_string(),
                ],
                PriorityCategory::SoftwareRequirement,
            )?;
            if let Some(scf) = self
                .get_str("show_config_fragments")
                .filter(|v| *v != "off")
                .map(str::to_string)
            {
                self.parse_edit_args(
                    command,
                    &[format!("--include_config_fragments_provider={scf}")],
                    PriorityCategory::ComputedDefault,
                )?;
            }
        } else if matches!(command, "aquery" | "fetch" | "vendor") {
            self.parse_edit_args(
                command,
                &["--nobuild".to_string()],
                PriorityCategory::ComputedDefault,
            )?;
        } else if command == "mobile-install" {
            let aspect = self
                .get_str("mobile_install_aspect")
                .unwrap_or("@rules_android//mobile_install:mi.bzl")
                .to_string();
            self.parse_edit_args(
                command,
                &[
                    format!("--aspects={aspect}%MIASPECT"),
                    "--output_groups=mobile_install_INTERNAL_".to_string(),
                    "--output_groups=mobile_install_launcher_INTERNAL_".to_string(),
                ],
                PriorityCategory::CommandLine,
            )?;
        }
        Ok(())
    }

    /// `OptionsParserImpl.swapShorthandAlias`
    fn swap_shorthand_alias(
        &mut self,
        arg: &str,
        cmd_map: &std::collections::HashMap<&'static str, &'static OptionDefinition>,
    ) -> String {
        if !arg.starts_with("--") {
            return arg.to_string();
        }
        let body = &arg[2..];
        let eq = body.find('=');
        let actual_arg = match eq {
            Some(pos) => &body[..pos],
            None => body,
        };
        if let Some(target) = self.command_line_aliases.get(actual_arg) {
            return match eq {
                Some(pos) => format!("--{target}{}", &body[pos..]),
                None => format!("--{target}"),
            };
        }
        if let Some(name_without_no) = actual_arg.strip_prefix("no") {
            if self.command_line_aliases.contains_key(name_without_no) {
                if let Some(def) = cmd_map.get(name_without_no) {
                    if let Some(dw) = def.deprecation_warning {
                        self.warnings
                            .push(format!("Option '{}' is deprecated: {}", def.name, dw));
                    } else {
                        self.warnings.push(format!(
                            "Flag --no{} is deprecated. Use --{}=false instead.",
                            name_without_no, name_without_no
                        ));
                    }
                }
            }
        }
        arg.to_string()
    }

    fn parse_into(
        &mut self,
        command: &str,
        args: &[String],
        priority: OptionPriority,
        source: &str,
        implicit_dependent: Option<&'static str>,
        expanded_from: Option<&'static str>,
    ) -> Result<(Vec<String>, Vec<String>), OptionsParsingError> {
        self.parse_into_mode(
            command,
            args,
            priority,
            source,
            implicit_dependent,
            expanded_from,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_into_mode(
        &mut self,
        command: &str,
        args: &[String],
        mut priority: OptionPriority,
        source: &str,
        implicit_dependent: Option<&'static str>,
        expanded_from: Option<&'static str>,
        lenient: bool,
    ) -> Result<(Vec<String>, Vec<String>), OptionsParsingError> {
        let cmd_map = get_command_options_map();
        let abbrev_map = get_command_abbrev_map();
        let allowed_classes = get_command_allowed_classes(command);
        let mut pre_residue = Vec::new();
        let mut post_residue = Vec::new();
        let analyzes = command_analyzes(command);
        let mut i = 0;

        while i < args.len() {
            let raw_arg = &args[i];

            // 1. Non-flag argument is a residue / target / query argument
            if !raw_arg.starts_with('-') {
                pre_residue.push(raw_arg.clone());
                i += 1;
                continue;
            }

            if (raw_arg.starts_with("-//") || raw_arg.starts_with("-@"))
                && !raw_arg.starts_with("--")
            {
                if lenient {
                    i += 1;
                    continue;
                }
                return Err(OptionsParsingError::new(format!(
                    "Invalid options syntax: {raw_arg}\nNote: Negative target patterns can only appear after the end of options marker ('--'). Flags corresponding to Starlark-defined build settings always start with '--', not '-'."
                )));
            }

            // Shorthand alias swap (`OptionsParserImpl.swapShorthandAlias`)
            let swapped = self.swap_shorthand_alias(raw_arg, &cmd_map);
            let arg = swapped.as_str();

            // 2. Double dash `--` ends options parsing
            if arg == "--" {
                post_residue.extend_from_slice(&args[i + 1..]);
                break;
            }

            // Rewrite `--[no][@|@@]//command_line_option[:name][=val]` (and aliases to it) to the
            // underlying native option (`LabelConstants.COMMAND_LINE_OPTION_PACKAGE_IDENTIFIER`).
            let rewritten_native;
            let mut from_command_line_option_label = false;
            let arg = if analyzes {
                let candidate = if !is_starlark_skipped_prefix(arg)
                    && arg.starts_with("--no")
                    && !arg.contains('=')
                {
                    let rest = &arg[4..];
                    self.flag_aliases
                        .get(rest)
                        .map(|t| format!("--no{t}"))
                        .unwrap_or_else(|| arg.to_string())
                } else {
                    arg.to_string()
                };
                match try_rewrite_command_line_option(&candidate) {
                    Ok(Some(rewritten)) => {
                        rewritten_native = rewritten;
                        from_command_line_option_label = true;
                        rewritten_native.as_str()
                    }
                    Ok(None) => arg,
                    Err(_) if lenient => arg,
                    Err(e) => return Err(e),
                }
            } else {
                arg
            };

            // 3. Starlark flags (`STARLARK_SKIPPED_PREFIXES`: `--//`, `--@`, `--no//`, `--no@`,
            // which also covers canonical `--@@` and `--no@@` labels).
            // `OptionsParserImpl` skips these prefixes on all commands (including non-analysis
            // commands such as `query`, `version`, `info`, `shutdown`, `clean`, and `mod`);
            // `StarlarkOptionsParser` loading/validation only runs on analyzing commands (plus
            // `canonicalize-flags`).
            if is_starlark_skipped_prefix(arg) {
                self.skipped_args.push(SkippedArg {
                    raw_arg: arg.to_string(),
                    priority: priority.clone(),
                    is_explicit: implicit_dependent.is_none() && expanded_from.is_none(),
                    expanded_from,
                });
                let next_non_flag = args.get(i + 1).filter(|s| !s.starts_with('-')).cloned();
                if let Some((k, v)) = arg[2..].split_once('=') {
                    // Bazel StarlarkOptionsParser only strips `no` when there is NO `=`.
                    self.starlark_options.insert(k.to_string(), v.to_string());
                    self.starlark_occurrences
                        .push((k.to_string(), v.to_string()));
                    self.canonical_flags.push(format!("--{k}={v}"));
                    self.raw_starlark_args.push(StarlarkOccurrence {
                        raw_arg: raw_arg.clone(),
                        flag_name: k.to_string(),
                        value: Some(v.to_string()),
                        negated: false,
                        next_non_flag_token: next_non_flag,
                    });
                } else if arg.starts_with("--no//") || arg.starts_with("--no@") {
                    let stripped = &arg[4..];
                    self.starlark_options
                        .insert(stripped.to_string(), "false".to_string());
                    self.starlark_occurrences
                        .push((stripped.to_string(), "false".to_string()));
                    self.canonical_flags.push(format!("--{stripped}=false"));
                    self.raw_starlark_args.push(StarlarkOccurrence {
                        raw_arg: raw_arg.clone(),
                        flag_name: stripped.to_string(),
                        value: None,
                        negated: true,
                        next_non_flag_token: next_non_flag,
                    });
                } else {
                    let stripped = &arg[2..];
                    self.starlark_options
                        .insert(stripped.to_string(), "true".to_string());
                    self.starlark_occurrences
                        .push((stripped.to_string(), "true".to_string()));
                    self.canonical_flags.push(format!("--{stripped}=true"));
                    self.raw_starlark_args.push(StarlarkOccurrence {
                        raw_arg: raw_arg.clone(),
                        flag_name: stripped.to_string(),
                        value: None,
                        negated: false,
                        next_non_flag_token: next_non_flag,
                    });
                }
                priority = priority.next();
                i += 1;
                continue;
            }

            // `OptionsParserImpl.identifyOptionAndPossibleArgument`: only `-x`, `-x-` and
            // `--long[=value]` are valid shapes.
            if let Err(e) = check_arg_syntax(arg) {
                if lenient {
                    i += 1;
                    continue;
                }
                return Err(e);
            }

            // 4. Identify OptionDefinition (long flag, boolean `no` prefix, or abbrev)
            let (lookup_name, inline_value, is_negated_bool, _is_abbrev) =
                resolve_arg_shape(arg, &cmd_map, &abbrev_map, &self.flag_aliases);

            // 5. Check if it's a flag alias (e.g. `--myalias=val`, `--myalias`, or `--nomyalias`)
            if analyzes {
                if let Some(target_label) = self.flag_aliases.get(&lookup_name).cloned() {
                    let next_non_flag = args.get(i + 1).filter(|s| !s.starts_with('-')).cloned();
                    let val_str = if is_negated_bool {
                        "false"
                    } else if let Some(ref v) = inline_value {
                        v.as_str()
                    } else {
                        "true"
                    };
                    self.skipped_args.push(SkippedArg {
                        raw_arg: format!("--{target_label}={val_str}"),
                        priority: priority.clone(),
                        is_explicit: implicit_dependent.is_none() && expanded_from.is_none(),
                        expanded_from,
                    });
                    self.starlark_options
                        .insert(target_label.clone(), val_str.to_string());
                    self.starlark_occurrences
                        .push((target_label.clone(), val_str.to_string()));
                    self.canonical_flags
                        .push(format!("--{target_label}={val_str}"));
                    self.raw_starlark_args.push(StarlarkOccurrence {
                        raw_arg: raw_arg.clone(),
                        flag_name: target_label,
                        value: if is_negated_bool {
                            None
                        } else {
                            inline_value.clone()
                        },
                        negated: is_negated_bool,
                        next_non_flag_token: next_non_flag,
                    });
                    priority = priority.next();
                    i += 1;
                    continue;
                }
            }

            // `--no<name>` on a known non-boolean option, or `--no<name>=value`.
            if !cmd_map.contains_key(lookup_name.as_str()) && arg.starts_with("--") {
                let name_end = arg.find('=').unwrap_or(arg.len());
                if let Some(rest) = arg[2..name_end].strip_prefix("no") {
                    if let Some(d) = cmd_map.get(rest) {
                        if !d.uses_boolean_syntax() {
                            if lenient {
                                i += 1;
                                continue;
                            }
                            return Err(OptionsParsingError::with_arg(
                                format!("Illegal use of 'no' prefix on non-boolean option: {arg}"),
                                arg,
                            ));
                        }
                        if name_end != arg.len() {
                            if lenient {
                                i += 1;
                                continue;
                            }
                            return Err(OptionsParsingError::with_arg(
                                format!("Unexpected value after boolean option: {arg}"),
                                arg,
                            ));
                        }
                    }
                }
            }

            let Some(def) = cmd_map.get(lookup_name.as_str()) else {
                if lenient {
                    i += 1;
                    continue;
                }
                let mut storage = Vec::new();
                let valid_names =
                    get_valid_option_names(command, allowed_classes.as_ref(), &mut storage);
                let suggestion = if arg.starts_with("--") {
                    did_you_mean(arg, valid_names)
                } else {
                    String::new()
                };
                return Err(OptionsParsingError::unrecognized_option(arg, &suggestion));
            };

            let mut def = *def;
            if !def.commands.is_empty() && !is_command_allowed(command, def) {
                if let Some(matching) = ALL_COMMAND_OPTIONS
                    .iter()
                    .find(|d| d.name == lookup_name && is_command_allowed(command, d))
                {
                    def = matching;
                }
            }

            // `oldNameWarning = false` suppresses the warning; each distinct warning is reported once.
            if def.old_name == Some(lookup_name.as_str())
                && def.name != lookup_name.as_str()
                && def.old_name_warning
            {
                let warning = format!(
                    "Option '{}' is deprecated: Use --{} instead",
                    lookup_name, def.name
                );
                if !self.old_name_warnings.contains(&warning) {
                    self.old_name_warnings.push(warning);
                }
            }

            // Check if option is allowed on the current command
            if !def.commands.is_empty() && !is_command_allowed(command, def) {
                if lenient {
                    i += 1;
                    continue;
                }
                let mut storage = Vec::new();
                let valid_names =
                    get_valid_option_names(command, allowed_classes.as_ref(), &mut storage);
                let suggestion = if arg.starts_with("--") {
                    did_you_mean(arg, valid_names)
                } else {
                    String::new()
                };
                return Err(OptionsParsingError::unrecognized_option(arg, &suggestion));
            }

            // 5. Handle flag value extraction
            let (raw_value, consumed) = if is_negated_bool {
                ("false".to_string(), 1)
            } else if let Some(ref v) = inline_value {
                (v.clone(), 1)
            } else if def.uses_boolean_syntax() {
                ("true".to_string(), 1)
            } else if def.option_type == OptionType::Void {
                ("".to_string(), 1)
            } else if from_command_line_option_label {
                if lenient {
                    i += 1;
                    continue;
                }
                let mut msg = format!("Expected value after {raw_arg}");
                if let Some(nxt) = args.get(i + 1).filter(|s| !s.starts_with('-')) {
                    msg.push_str(&format!(". Did you mean {raw_arg}={nxt}?"));
                }
                return Err(OptionsParsingError::new(msg));
            } else {
                if i + 1 >= args.len() {
                    if lenient {
                        i += 1;
                        continue;
                    }
                    return Err(OptionsParsingError::new(format!(
                        "Expected value after {arg}"
                    )));
                }
                if lenient && def.name == "config" && args[i + 1].starts_with('-') {
                    i += 1;
                    continue;
                }
                (args[i + 1].clone(), 2)
            };
            let command_line_form = if consumed == 2 {
                format!("{arg} {raw_value}")
            } else {
                arg.to_string()
            };

            // 6. Expansion options: no value/source/canonical form of their own; expand at child priority.
            if let Some(expansion_args) = def.expansion {
                if !expansion_args.is_empty() {
                    if let Some(ref v) = inline_value {
                        if !is_negated_bool && !v.is_empty() {
                            self.warnings.push(format!(
                                "option '--{}' is an expansion option. It does not accept values, and does not change its expansion based on the value provided. Value '{}' will be ignored.",
                                def.name, v
                            ));
                        }
                    }
                    let child_p = match priority.get_child_priority() {
                        Ok(p) => p,
                        Err(_) if lenient => {
                            priority = priority.next();
                            i += consumed;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    self.parsed_occurrences.push(ParsedOccurrence {
                        definition: def,
                        priority: priority.clone(),
                        value: None,
                        bool_value: None,
                        explicit: implicit_dependent.is_none() && expanded_from.is_none(),
                    });
                    let exp_source = if source.is_empty() {
                        format!("expanded from option '--{}'", def.name)
                    } else {
                        format!("expanded from option '--{}' (source {source})", def.name)
                    };
                    let exp_vec: Vec<String> =
                        expansion_args.iter().map(|s| (*s).to_string()).collect();
                    let sub_res = self.parse_into_mode(
                        command,
                        &exp_vec,
                        child_p,
                        &exp_source,
                        None,
                        Some(def.name),
                        lenient,
                    );
                    if !lenient {
                        let (sub_pre, sub_post) = sub_res?;
                        if !sub_pre.is_empty() || !sub_post.is_empty() {
                            let mut rem = sub_pre;
                            rem.extend(sub_post);
                            return Err(OptionsParsingError::new(format!(
                                "Unparsed options remain after processing {raw_value}: {}",
                                rem.join(" ")
                            )));
                        }
                    }
                    priority = priority.next();
                    i += consumed;
                    continue;
                }
            }

            // 7. Convert and apply value
            // `VoidConverter`: `--flag=value` is rejected unless the value is "null". Expansion flags never
            // invoke their converter (`Converters.VoidConverter` javadoc), so any `=value` is accepted there.
            if def.option_type == OptionType::Void && !def.is_expansion() {
                if let Some(ref v) = inline_value {
                    if !is_negated_bool && v != "null" {
                        if lenient {
                            i += consumed;
                            continue;
                        }
                        return Err(OptionsParsingError::new(format!(
                            "While parsing option {command_line_form}: '{v}' unexpected"
                        )));
                    }
                }
            }
            let converted =
                match convert_option_with_home(&raw_value, def, self.user_home.as_deref()) {
                    Ok(v) => v,
                    Err(_) if lenient => {
                        if consumed == 2
                            && args.get(i + 1).is_some_and(|next| next.starts_with('-'))
                        {
                            i += 1;
                        } else {
                            i += consumed;
                        }
                        continue;
                    }
                    Err(e) => {
                        return Err(OptionsParsingError::new(format!(
                            "While parsing option {command_line_form}: {}",
                            e.message
                        )));
                    }
                };

            // Register flag alias mappings (used by `swap_shorthand_alias`).
            if def.name == "flag_alias" && implicit_dependent.is_none() {
                if let Some((alias, target)) = raw_value.split_once('=') {
                    self.command_line_aliases
                        .insert(alias.to_string(), target.to_string());
                }
                if let Ok((alias, label)) = convert_flag_alias(&raw_value) {
                    self.flag_aliases.insert(alias, label);
                }
            }

            if def.name == "define" {
                match converted {
                    OptionValue::Entry(ref k, ref v) => {
                        if let Some(v) = v.as_str() {
                            self.user_defines.insert(k.clone(), v.to_string());
                        }
                    }
                    OptionValue::Map(ref m) => {
                        for (k, v) in m {
                            self.user_defines.insert(k.clone(), v.clone());
                        }
                    }
                    _ => {}
                }
            }

            // `ParsedOptionDescription.getCanonicalForm`: booleans as `--[no]flag`, other values
            // unconverted (`1` / `0` for the bare and negated forms of boolean-syntax options).
            self.parsed_occurrences.push(ParsedOccurrence {
                definition: def,
                priority: priority.clone(),
                value: (def.option_type != OptionType::Boolean
                    && def.option_type != OptionType::Void)
                    .then(|| {
                        if is_negated_bool {
                            "0".to_string()
                        } else if inline_value.is_none() && def.uses_boolean_syntax() {
                            "1".to_string()
                        } else {
                            raw_value.clone()
                        }
                    }),
                bool_value: (def.option_type == OptionType::Boolean)
                    .then(|| !is_negated_bool && converted.as_bool().unwrap_or(true)),
                explicit: implicit_dependent.is_none() && expanded_from.is_none(),
            });

            // Record into canonical flags unless this instance is an implicit requirement.
            if implicit_dependent.is_none() {
                if def.option_type == OptionType::Boolean {
                    let b_val = if is_negated_bool {
                        false
                    } else {
                        converted.as_bool().unwrap_or(true)
                    };
                    self.canonical_flags.push(format!(
                        "--{}={}",
                        def.name,
                        if b_val { "1" } else { "0" }
                    ));
                } else if def.option_type != OptionType::Void {
                    let canonical_value = if is_negated_bool {
                        "0".to_string()
                    } else if inline_value.is_none() && def.uses_boolean_syntax() {
                        "1".to_string()
                    } else {
                        raw_value.clone()
                    };
                    self.canonical_flags
                        .push(format!("--{}={canonical_value}", def.name));
                }
            }

            // Store into parsed_options respecting OptionPriority!
            let mut should_update_legacy = false;
            if let Some(existing) = self.parsed_options.get_mut(def.name) {
                if def.allow_multiple {
                    existing.raw_values.push(raw_value.clone());
                    existing.value_priorities.push(priority.clone());
                    append_instance(&mut existing.value, converted.clone());
                    should_update_legacy = true;
                } else if priority >= existing.priority {
                    if existing.value != converted {
                        let same_cat = priority.category == existing.priority.category;
                        if let (Some(imp), Some(prev_imp)) =
                            (implicit_dependent, existing.implicit_dependent)
                        {
                            if imp != prev_imp {
                                self.warnings.push(format!(
                                    "option '--{}' is implicitly defined by both option '--{prev_imp}' and option '--{imp}'",
                                    def.name
                                ));
                            }
                        } else if let Some(imp) = implicit_dependent {
                            if same_cat {
                                self.warnings.push(format!(
                                    "option '--{}' is implicitly defined by option '--{imp}'; the implicitly set value overrides the previous one",
                                    def.name
                                ));
                            }
                        } else if let Some(prev_imp) = existing.implicit_dependent {
                            self.warnings.push(format!(
                                "A new value for option '--{}' overrides a previous implicit setting of that option by option '--{prev_imp}'",
                                def.name
                            ));
                        } else if same_cat
                            && priority.category == PriorityCategory::CommandLine
                            && existing.expanded_from.is_none()
                            && expanded_from.is_some()
                        {
                            if let Some(ef) = expanded_from {
                                let prev_clf = existing.command_line_form.as_deref().unwrap_or("");
                                self.warnings.push(format!(
                                    "option '--{ef}' was expanded and now overrides the explicit option {prev_clf} with {command_line_form}"
                                ));
                            }
                        }
                    }
                    existing.raw_values = vec![raw_value.clone()];
                    existing.value_priorities = vec![priority.clone()];
                    existing.value = converted.clone();
                    existing.priority = priority.clone();
                    existing.source = source.to_string();
                    existing.expanded_from = expanded_from;
                    existing.implicit_dependent = implicit_dependent;
                    existing.command_line_form = Some(command_line_form.clone());
                    should_update_legacy = true;
                }
            } else {
                let stored = if def.allow_multiple {
                    let mut list = OptionValue::List(Vec::new());
                    append_instance(&mut list, converted.clone());
                    list
                } else {
                    converted.clone()
                };
                self.parsed_options.insert(
                    def.name.to_string(),
                    OptionValueDescription::new(
                        def,
                        vec![raw_value.clone()],
                        stored,
                        priority.clone(),
                        source.to_string(),
                    )
                    .with_provenance(
                        expanded_from,
                        implicit_dependent,
                        Some(command_line_form.clone()),
                    ),
                );
                should_update_legacy = true;
            }

            if should_update_legacy {
                self.update_legacy_field(def.name, &converted, &raw_value);
            }

            // 8. Implicit requirements run AFTER the parent is stored, at child priority.
            if def.has_implicit_requirements() {
                if let Some(default_raw) = def.default_value {
                    if let Ok(default_val) =
                        convert_option_with_home(default_raw, def, self.user_home.as_deref())
                    {
                        if converted == default_val {
                            self.warnings.push(format!(
                                "{command_line_form} sets option '--{}' to its default value. Since this option has implicit requirements that are ignored when it is set to its default value, this has no effect. Specifically, this options expands to {{{}}}.",
                                def.name,
                                def.implicit_requirements.join(" ")
                            ));
                        }
                    }
                }
                let child_p = match priority.get_child_priority() {
                    Ok(p) => Some(p),
                    Err(_) if lenient => None,
                    Err(e) => return Err(e),
                };
                if let Some(child_p) = child_p {
                    let req_source = if source.is_empty() {
                        format!("implicit requirement of option '--{}'", def.name)
                    } else {
                        format!(
                            "implicit requirement of option '--{}' (source {source})",
                            def.name
                        )
                    };
                    let req_vec: Vec<String> = def
                        .implicit_requirements
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect();
                    let sub_res = self.parse_into_mode(
                        command,
                        &req_vec,
                        child_p,
                        &req_source,
                        Some(def.name),
                        None,
                        lenient,
                    );
                    if !lenient {
                        let (sub_pre, sub_post) = sub_res?;
                        if !sub_pre.is_empty() || !sub_post.is_empty() {
                            let mut rem = sub_pre;
                            rem.extend(sub_post);
                            return Err(OptionsParsingError::new(format!(
                                "Unparsed options remain after processing {raw_value}: {}",
                                rem.join(" ")
                            )));
                        }
                    }
                }
            }

            priority = priority.next();
            i += consumed;
        }

        Ok((pre_residue, post_residue))
    }

    /// The `OptionDefinition` a policy's `flag_name` (or an expansion's child flag) resolves to for
    /// `command`: matched by name or old name and required to be valid for the command.
    fn policy_flag_definition(name: &str, command: &str) -> Option<&'static OptionDefinition> {
        ALL_COMMAND_OPTIONS.iter().find(|d| {
            (d.name == name || d.old_name == Some(name)) && is_command_allowed(command, d)
        })
    }

    /// Parses one expansion / implicit-requirement argument (`--name`, `--name=value`, `--noname`)
    /// into the child definition and its unconverted value.
    fn policy_child_flag(
        arg: &str,
        command: &str,
    ) -> Option<(&'static OptionDefinition, Option<String>)> {
        let body = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
        let (name, value) = match body.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (body, None),
        };
        if let Some(def) = Self::policy_flag_definition(name, command) {
            let value = match value {
                None if def.uses_boolean_syntax() => Some("1".to_string()),
                v => v,
            };
            return Some((def, value));
        }
        let stripped = name.strip_prefix("no")?;
        let def = Self::policy_flag_definition(stripped, command)?;
        def.uses_boolean_syntax()
            .then(|| (def, Some("0".to_string())))
    }

    /// `InvocationPolicyEnforcer.expandPolicy`: transfers a policy on an expansion flag (or a flag
    /// with implicit requirements) onto its children.
    fn expand_policy(
        policy: &EffectivePolicy,
        command: &str,
        out: &mut Vec<EffectivePolicy>,
    ) -> Result<(), OptionsParsingError> {
        let def = policy.def;
        let is_expansion = def.is_expansion();
        let children: Vec<&str> = def
            .expansion
            .unwrap_or(&[])
            .iter()
            .chain(def.implicit_requirements.iter())
            .copied()
            .collect();
        if children.is_empty() {
            out.push(policy.clone());
            return Ok(());
        }
        let mut repeatable: Vec<(&'static OptionDefinition, Vec<String>)> = Vec::new();
        for arg in children {
            let Some((child, value)) = Self::policy_child_flag(arg, command) else {
                continue;
            };
            match &policy.operation {
                Some(PolicyOperation::SetValue(sv)) => {
                    if child.allow_multiple {
                        let v = value.unwrap_or_default();
                        match repeatable.iter_mut().find(|(d, _)| d.name == child.name) {
                            Some((_, vals)) => vals.push(v),
                            None => repeatable.push((child, vec![v])),
                        }
                    } else {
                        let sub = Self::set_value_subpolicy(
                            child,
                            value.into_iter().collect(),
                            policy,
                            sv,
                        )?;
                        Self::expand_policy(&sub, command, out)?;
                    }
                }
                Some(PolicyOperation::UseDefault(_)) => {
                    let sub = EffectivePolicy {
                        flag_name: child.name.to_string(),
                        def: child,
                        operation: Some(PolicyOperation::UseDefault(UseDefault)),
                        custom_error_message: None,
                        raw: policy.raw.clone(),
                    };
                    Self::expand_policy(&sub, command, out)?;
                }
                Some(PolicyOperation::AllowValues(_)) if is_expansion => {
                    return Err(OptionsParsingError::new(format!(
                        "Allow_Values on expansion flags like {} is not allowed.",
                        policy.flag_name
                    )));
                }
                Some(PolicyOperation::DisallowValues(_)) if is_expansion => {
                    return Err(OptionsParsingError::new(format!(
                        "Disallow_Values on expansion flags like {} is not allowed.",
                        policy.flag_name
                    )));
                }
                // Implicit requirements are set for every value of the parent: nothing to do.
                Some(PolicyOperation::AllowValues(_) | PolicyOperation::DisallowValues(_)) => {}
                None => {
                    return Err(OptionsParsingError::new(format!(
                        "Flag policy for flag '{}' does not have an operation",
                        policy.flag_name
                    )));
                }
            }
        }
        if let Some(PolicyOperation::SetValue(sv)) = &policy.operation {
            for (child, values) in repeatable {
                let sub = Self::set_value_subpolicy(child, values, policy, sv)?;
                out.push(sub);
            }
        }
        if !is_expansion {
            out.push(policy.clone());
        }
        Ok(())
    }

    /// `InvocationPolicyEnforcer.getSetValueSubflagAsPolicy`.
    fn set_value_subpolicy(
        child: &'static OptionDefinition,
        mut values: Vec<String>,
        original: &EffectivePolicy,
        sv: &SetValue,
    ) -> Result<EffectivePolicy, OptionsParsingError> {
        if values.is_empty() && child.option_type == OptionType::Void && !child.is_expansion() {
            // A void flag carries no value; give it an empty one so the policy is applicable.
            values.push(String::new());
        }
        let behavior = match sv.behavior {
            SetValueBehavior::Undefined => return Err(undefined_behavior(original)),
            SetValueBehavior::FinalValueIgnoreOverrides | SetValueBehavior::Append => {
                SetValueBehavior::FinalValueIgnoreOverrides
            }
            SetValueBehavior::AllowOverrides => {
                if child.allow_multiple {
                    SetValueBehavior::Append
                } else {
                    SetValueBehavior::AllowOverrides
                }
            }
            SetValueBehavior::FinalValueThrowOnOverride => {
                SetValueBehavior::FinalValueThrowOnOverride
            }
        };
        Ok(EffectivePolicy {
            flag_name: child.name.to_string(),
            def: child,
            operation: Some(PolicyOperation::SetValue(SetValue {
                flag_values: values,
                behavior,
                behavior_set: true,
            })),
            custom_error_message: None,
            raw: original.raw.clone(),
        })
    }

    /// `InvocationPolicyEnforcer.getEffectivePolicies`: policies applicable to `command`, expanded
    /// onto expansion flags' children, with only the last policy kept for each flag.
    fn effective_policies(
        policy: &InvocationPolicy,
        command: &str,
    ) -> Result<Vec<EffectivePolicy>, OptionsParsingError> {
        let mut expanded: Vec<EffectivePolicy> = Vec::new();
        for fp in &policy.flag_policies {
            if fp.flag_name == "config" {
                return Err(OptionsParsingError::new(format!(
                    "Invocation policy is applied after --config expansion, changing config values now would have no effect and is disallowed to prevent confusion. Please remove the following policy : {}",
                    flag_policy_text(fp).trim_end()
                )));
            }
            if !InvocationPolicy::applies_to_command(&fp.commands, command) {
                continue;
            }
            // Policies on flags the command does not know are ignored (version compatibility).
            let Some(def) = Self::policy_flag_definition(&fp.flag_name, command) else {
                continue;
            };
            let eff = EffectivePolicy {
                flag_name: fp.flag_name.clone(),
                def,
                operation: fp.operation.clone(),
                custom_error_message: fp.custom_error_message.clone(),
                raw: fp.clone(),
            };
            Self::expand_policy(&eff, command, &mut expanded)?;
        }
        // `buildKeepingLast`: the last value wins, at the position of the key's first occurrence.
        let mut effective: Vec<EffectivePolicy> = Vec::new();
        for p in expanded {
            match effective.iter_mut().find(|e| e.flag_name == p.flag_name) {
                Some(e) => *e = p,
                None => effective.push(p),
            }
        }
        Ok(effective)
    }

    /// Enforces an invocation policy onto these parsed options
    /// (`InvocationPolicyEnforcer.enforce`).
    pub fn apply_invocation_policy(
        &mut self,
        policy: &InvocationPolicy,
        command: &str,
    ) -> Result<(), OptionsParsingError> {
        if policy.flag_policies.is_empty() {
            return Ok(());
        }
        let cmd_map = get_command_options_map();
        for ep in Self::effective_policies(policy, command)? {
            let def = ep.def;
            let Some(ref op) = ep.operation else {
                return Err(OptionsParsingError::new(format!(
                    "Flag policy for flag '{}' does not have an operation",
                    ep.flag_name
                )));
            };

            match op {
                PolicyOperation::SetValue(ref sv) => {
                    if sv.flag_values.is_empty() {
                        return Err(OptionsParsingError::new(format!(
                            "SetValue operation from invocation policy for option '--{}' does not have a value",
                            def.name
                        )));
                    }
                    if sv.flag_values.len() > 1 && !def.allow_multiple {
                        return Err(OptionsParsingError::new(format!(
                            "SetValue operation from invocation policy sets multiple values for option '--{}' which does not allow multiple values",
                            def.name
                        )));
                    }
                    let user_set = self.parsed_options.contains_key(def.name);
                    match sv.behavior {
                        SetValueBehavior::Undefined => return Err(undefined_behavior(&ep)),
                        // The user's value is kept.
                        SetValueBehavior::AllowOverrides if user_set => continue,
                        SetValueBehavior::AllowOverrides | SetValueBehavior::Append => {}
                        SetValueBehavior::FinalValueIgnoreOverrides => {
                            self.reset_policy_value_to_default(def, &cmd_map);
                        }
                        SetValueBehavior::FinalValueThrowOnOverride => {
                            if user_set {
                                return Err(OptionsParsingError::new(format!(
                                    "User set a value for option '--{}' which is not permitted by the invocation policy. This flag value will always be overridden to [{}]. {}",
                                    def.name,
                                    sv.flag_values.join(", "),
                                    ep.custom_error_message.clone().unwrap_or_default()
                                )));
                            }
                        }
                    }
                    {
                        let priority =
                            OptionPriority::lowest_at_category(PriorityCategory::InvocationPolicy);
                        for val_str in &sv.flag_values {
                            let converted =
                                convert_option_with_home(val_str, def, self.user_home.as_deref())?;
                            self.update_legacy_field(def.name, &converted, val_str);
                            let canonical = if def.option_type == OptionType::Boolean {
                                if converted.as_bool().unwrap_or(true) {
                                    "1".to_string()
                                } else {
                                    "0".to_string()
                                }
                            } else {
                                val_str.clone()
                            };
                            if def.option_type != OptionType::Void {
                                self.canonical_flags
                                    .push(format!("--{}={canonical}", def.name));
                            }
                            if let Some(existing) = self.parsed_options.get_mut(def.name) {
                                if def.allow_multiple {
                                    existing.raw_values.push(val_str.clone());
                                    existing.value_priorities.push(priority.clone());
                                    append_instance(&mut existing.value, converted);
                                } else {
                                    existing.raw_values = vec![val_str.clone()];
                                    existing.value_priorities = vec![priority.clone()];
                                    existing.value = converted;
                                    existing.priority = priority.clone();
                                    existing.source = "invocation policy".to_string();
                                }
                            } else {
                                let stored = if def.allow_multiple {
                                    let mut list = OptionValue::List(Vec::new());
                                    append_instance(&mut list, converted);
                                    list
                                } else {
                                    converted
                                };
                                self.parsed_options.insert(
                                    def.name.to_string(),
                                    OptionValueDescription::new(
                                        def,
                                        vec![val_str.clone()],
                                        stored,
                                        priority.clone(),
                                        "invocation policy".to_string(),
                                    ),
                                );
                            }
                        }
                    }
                }
                PolicyOperation::UseDefault(_) => {
                    self.reset_policy_value_to_default(def, &cmd_map);
                }
                PolicyOperation::DisallowValues(ref dv) => {
                    self.apply_filter_policy(
                        def,
                        false,
                        &dv.disallowed_values,
                        dv.replacement.as_ref(),
                    )?;
                }
                PolicyOperation::AllowValues(ref av) => {
                    self.apply_filter_policy(
                        def,
                        true,
                        &av.allowed_values,
                        av.replacement.as_ref(),
                    )?;
                }
            }
        }

        Ok(())
    }

    /// `InvocationPolicyEnforcer.FilterValueOperation.apply` (allow_values / disallow_values).
    fn apply_filter_policy(
        &mut self,
        def: &'static OptionDefinition,
        is_allow: bool,
        policy_values: &[String],
        replacement: Option<&ReplacementValue>,
    ) -> Result<(), OptionsParsingError> {
        let policy_type = if is_allow { "Allow" } else { "Disallow" };
        let display_flag = format!("option '--{}'", def.name);
        let shown_policy_values = format!("[{}]", policy_values.join(", "));
        let mut converted_policy: Vec<String> = Vec::new();
        for v in policy_values {
            match convert_option_with_home(v, def, self.user_home.as_deref())? {
                OptionValue::List(items) if def.allow_multiple => {
                    converted_policy.extend(items.iter().map(|i| i.to_string_repr()))
                }
                other => converted_policy.push(other.to_string_repr()),
            }
        }
        let allowed = |value: &str| converted_policy.iter().any(|c| c == value) == is_allow;
        let use_default = matches!(replacement, Some(ReplacementValue::UseDefault));
        let new_value = match replacement {
            Some(ReplacementValue::NewValue(v)) => Some(v.as_str()),
            _ => None,
        };
        let default_repr = def
            .default_value
            .and_then(|d| convert_option_with_home(d, def, self.user_home.as_deref()).ok())
            .map(|v| v.to_string_repr());
        if !def.allow_multiple {
            if let Some(d) = &default_repr {
                if !allowed(d) && use_default {
                    return Err(OptionsParsingError::new(format!(
                        "{policy_type}Values policy disallows the default value '{d}' for {display_flag} but also specifies to use the default value"
                    )));
                }
            }
        }
        let user_value = self.parsed_options.get(def.name).map(|d| d.value.clone());
        match user_value {
            None => {
                let Some(d) = default_repr else { return Ok(()) };
                if def.allow_multiple || allowed(&d) {
                    return Ok(());
                }
                match new_value {
                    Some(nv) => self.set_policy_value(def, nv)?,
                    None => {
                        return Err(OptionsParsingError::new(format!(
                            "Default flag value '{d}' for {display_flag} is not allowed by invocation policy, but the policy does not provide a new value. {policy_type}ed values are: {shown_policy_values}"
                        )))
                    }
                }
            }
            Some(OptionValue::List(items)) if def.allow_multiple => {
                for item in &items {
                    let repr = item.to_string_repr();
                    if !allowed(&repr) {
                        if use_default {
                            self.clear_policy_value(def);
                        } else {
                            return Err(OptionsParsingError::new(format!(
                                "Flag value '{repr}' for {display_flag} is not allowed by invocation policy. {policy_type}ed values are: {shown_policy_values}"
                            )));
                        }
                    }
                }
            }
            Some(value) => {
                let repr = value.to_string_repr();
                if !allowed(&repr) {
                    if let Some(nv) = new_value {
                        self.set_policy_value(def, nv)?;
                    } else if use_default {
                        self.clear_policy_value(def);
                    } else {
                        return Err(OptionsParsingError::new(format!(
                            "Flag value '{repr}' for {display_flag} is not allowed by invocation policy and the policy does not specify a new value. {policy_type}ed values are: {shown_policy_values}"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn clear_policy_value(&mut self, def: &OptionDefinition) {
        self.parsed_options.remove(def.name);
        let prefix = format!("--{}=", def.name);
        self.canonical_flags.retain(|f| !f.starts_with(&prefix));
        if let Some(default_raw) = def.default_value {
            if default_raw == "null" {
                self.clear_legacy_field(def.name);
            } else if let Ok(default_val) =
                convert_option_with_home(default_raw, def, self.user_home.as_deref())
            {
                self.update_legacy_field(def.name, &default_val, default_raw);
            }
        } else {
            self.clear_legacy_field(def.name);
        }
        if def.name == "define" {
            self.user_defines.clear();
        }
    }

    fn reset_policy_value_to_default(
        &mut self,
        def: &'static OptionDefinition,
        cmd_map: &std::collections::HashMap<&'static str, &'static OptionDefinition>,
    ) {
        let implied_children: Vec<&'static str> = self
            .parsed_options
            .values()
            .filter(|desc| desc.implicit_dependent == Some(def.name))
            .map(|desc| desc.definition.name)
            .collect();
        self.clear_policy_value(def);
        for child_name in implied_children {
            if let Some(&child_def) = cmd_map.get(child_name) {
                self.reset_policy_value_to_default(child_def, cmd_map);
            }
        }
    }

    fn clear_legacy_field(&mut self, name: &str) {
        let defaults = Self::default();
        match name {
            "compilation_mode" => self.compilation_mode = defaults.compilation_mode,
            "jobs" => self.jobs = defaults.jobs,
            "keep_going" => self.keep_going = defaults.keep_going,
            "subcommands" => self.subcommands = defaults.subcommands,
            "verbose_failures" => self.verbose_failures = defaults.verbose_failures,
            "expunge" => self.expunge = defaults.expunge,
            "expunge_async" => self.expunge_async = defaults.expunge_async,
            "output" => self.query_output_format = defaults.query_output_format,
            "show_make_env" => self.show_make_env = defaults.show_make_env,
            "disk_cache" => self.disk_cache = None,
            "profile" => self.profile = None,
            "build_event_json_file" => self.build_event_json_file = None,
            "test_output" => self.test_output = defaults.test_output,
            "test_filter" => self.test_filter = None,
            "spawn_strategy" => self.spawn_strategy = defaults.spawn_strategy,
            _ => {}
        }
    }

    /// `parser.clearValue` + `setOptionValueAtSpecificPriorityWithoutExpansion` for an invocation policy.
    fn set_policy_value(
        &mut self,
        def: &'static OptionDefinition,
        raw: &str,
    ) -> Result<(), OptionsParsingError> {
        let converted = convert_option_with_home(raw, def, self.user_home.as_deref())?;
        self.clear_policy_value(def);
        self.update_legacy_field(def.name, &converted, raw);
        let canonical = if def.option_type == OptionType::Boolean {
            if converted.as_bool().unwrap_or(true) {
                "1".to_string()
            } else {
                "0".to_string()
            }
        } else {
            raw.to_string()
        };
        self.canonical_flags
            .push(format!("--{}={canonical}", def.name));
        let stored = if def.allow_multiple {
            OptionValue::List(vec![converted])
        } else {
            converted
        };
        self.parsed_options.insert(
            def.name.to_string(),
            OptionValueDescription::new(
                def,
                vec![raw.to_string()],
                stored,
                OptionPriority::lowest_at_category(PriorityCategory::InvocationPolicy),
                "invocation policy".to_string(),
            ),
        );
        Ok(())
    }

    fn update_legacy_field(&mut self, name: &str, val: &OptionValue, raw_val: &str) {
        match name {
            "compilation_mode" => {
                if let Some(s) = val.as_str() {
                    self.compilation_mode = s.to_string();
                }
            }
            "jobs" => {
                if let Some(i) = val.as_int() {
                    self.jobs = i.max(1) as usize;
                }
            }
            "keep_going" => {
                if let Some(b) = val.as_bool() {
                    self.keep_going = b;
                }
            }
            "subcommands" => {
                // `ShowSubcommands`: `true` and `pretty_print` both announce subcommands.
                if let Some(b) = val.as_bool() {
                    self.subcommands = b;
                } else if let Some(s) = val.as_str() {
                    self.subcommands = s != "false";
                }
            }
            "verbose_failures" => {
                if let Some(b) = val.as_bool() {
                    self.verbose_failures = b;
                }
            }
            "expunge" => {
                if let Some(b) = val.as_bool() {
                    self.expunge = b;
                }
            }
            "expunge_async" => {
                if let Some(b) = val.as_bool() {
                    self.expunge_async = b;
                }
            }
            "output" => {
                if let Some(s) = val.as_str() {
                    self.query_output_format = s.to_string();
                }
            }
            "show_make_env" => {
                if let Some(b) = val.as_bool() {
                    self.show_make_env = b;
                }
            }
            "disk_cache" => {
                let s = val.as_str().unwrap_or(raw_val);
                self.disk_cache = if s.is_empty() {
                    None
                } else {
                    Some(PathFragment::create(s))
                };
            }
            "profile" => {
                let s = val.as_str().unwrap_or(raw_val);
                self.profile = if s.is_empty() {
                    None
                } else {
                    Some(PathFragment::create(s))
                };
            }
            "build_event_json_file" => {
                self.build_event_json_file = if raw_val.is_empty() {
                    None
                } else {
                    Some(PathFragment::create(&expand_tilde_path_with_home(
                        raw_val,
                        self.user_home.as_deref(),
                    )))
                };
            }
            "test_output" => {
                if let Some(s) = val.as_str() {
                    self.test_output = s.to_string();
                }
            }
            "test_filter" => {
                self.test_filter = Some(raw_val.to_string());
            }
            "spawn_strategy" => {
                if let Some(s) = val.as_str() {
                    self.spawn_strategy = s.to_string();
                }
            }
            _ => {}
        }
    }

    pub fn get_bool(&self, name: &str) -> Option<bool> {
        self.parsed_options
            .get(name)
            .and_then(|desc| desc.value.as_bool())
    }

    pub fn get_str(&self, name: &str) -> Option<&str> {
        self.parsed_options
            .get(name)
            .and_then(|desc| desc.value.as_str())
    }

    pub fn get_int(&self, name: &str) -> Option<i32> {
        self.parsed_options
            .get(name)
            .and_then(|desc| desc.value.as_int())
    }
}

/// Rewrites `--[no][@|@@]//command_line_option[:<target>][=<val>]` to the native `--<target>[=<val>]`
/// or `--no<target>` form, failing if the `//command_line_option` label is syntactically invalid
/// (for instance `--//command_line_option:=val`).
fn try_rewrite_command_line_option(arg: &str) -> Result<Option<String>, OptionsParsingError> {
    fn strip_main_clo_pkg(s: &str) -> Option<&str> {
        for prefix in [
            "//command_line_option",
            "@//command_line_option",
            "@@//command_line_option",
        ] {
            if let Some(rest) = s.strip_prefix(prefix) {
                if rest.is_empty() || rest.starts_with(':') {
                    return Some(rest);
                }
            }
        }
        None
    }

    if let Some((lhs, val)) = arg.strip_prefix("--").and_then(|s| s.split_once('=')) {
        if let Some(rest) = strip_main_clo_pkg(lhs) {
            let canonical_check = format!("//command_line_option{rest}");
            let lbl = zel_cmdline::Label::parse_canonical(&canonical_check).map_err(|e| {
                OptionsParsingError::new(format!("Error loading option {lhs}: {e}"))
            })?;
            return Ok(Some(format!("--{}={val}", lbl.name())));
        }
        return Ok(None);
    }

    let (negated, lhs) = if arg.starts_with("--no//") || arg.starts_with("--no@") {
        (true, &arg[4..])
    } else if let Some(s) = arg.strip_prefix("--") {
        (false, s)
    } else {
        return Ok(None);
    };

    if let Some(rest) = strip_main_clo_pkg(lhs) {
        let canonical_check = format!("//command_line_option{rest}");
        let lbl = zel_cmdline::Label::parse_canonical(&canonical_check)
            .map_err(|e| OptionsParsingError::new(format!("Error loading option {lhs}: {e}")))?;
        return Ok(Some(if negated {
            format!("--no{}", lbl.name())
        } else {
            format!("--{}", lbl.name())
        }));
    }

    Ok(None)
}

/// Appends one occurrence of an `allowMultiple` option to its accumulated value. List-valued
/// converters (`--features=a,b`) contribute their elements, others contribute one element.
fn append_instance(acc: &mut OptionValue, instance: OptionValue) {
    if let OptionValue::List(list) = acc {
        match instance {
            OptionValue::List(items) => list.extend(items),
            other => list.push(other),
        }
    }
}

/// `OptionsParserImpl.identifyOptionAndPossibleArgument` syntax checks that precede the lookup.
fn check_arg_syntax(arg: &str) -> Result<(), OptionsParsingError> {
    let len = arg.chars().count();
    let ok = if (len == 2 && arg.starts_with('-'))
        || (len == 3 && arg.starts_with('-') && arg.ends_with('-'))
    {
        true
    } else if let Some(body) = arg.strip_prefix("--") {
        let name = body.split('=').next().unwrap_or("");
        !name.trim().is_empty()
    } else {
        false
    };
    // `OptionsParserImpl`: an invalid option that looks like an absolute negative target pattern or
    // a mistyped Starlark flag gets a hint (checked before the generic syntax error).
    if (arg.starts_with("-//") || arg.starts_with("-@")) && !arg.starts_with("--") {
        // Thrown without an option argument (`new OptionsParsingException(message)`): no `<arg> :: ` prefix.
        return Err(OptionsParsingError::new(format!(
            "Invalid options syntax: {arg}\nNote: Negative target patterns can only appear after the end of options marker ('--'). Flags corresponding to Starlark-defined build settings always start with '--', not '-'."
        )));
    }
    if ok || !arg.starts_with('-') {
        Ok(())
    } else {
        Err(OptionsParsingError::with_failed_arg(
            arg,
            format!("Invalid options syntax: {arg}"),
        ))
    }
}

/// Resolves an argument token into `(lookup_name, inline_val, is_negated_bool, is_abbrev)`.
fn resolve_arg_shape(
    arg: &str,
    cmd_map: &std::collections::HashMap<&'static str, &'static OptionDefinition>,
    abbrev_map: &std::collections::HashMap<char, &'static OptionDefinition>,
    aliases: &BTreeMap<String, String>,
) -> (String, Option<String>, bool, bool) {
    if let Some((k, v)) = arg.strip_prefix("--").and_then(|s| s.split_once('=')) {
        return (k.to_string(), Some(v.to_string()), false, false);
    }

    if let Some(naked) = arg.strip_prefix("--") {
        if cmd_map.contains_key(naked) || aliases.contains_key(naked) {
            return (naked.to_string(), None, false, false);
        }
        if let Some(no_naked) = naked.strip_prefix("no") {
            if let Some(def) = cmd_map.get(no_naked) {
                if def.uses_boolean_syntax() {
                    return (no_naked.to_string(), Some("false".to_string()), true, false);
                }
            }
            if aliases.contains_key(no_naked) {
                return (no_naked.to_string(), Some("false".to_string()), true, false);
            }
        }
        return (naked.to_string(), None, false, false);
    }

    // Single dash abbreviation: e.g. `-c`, `-k`, `-k-`
    if let Some(rest) = arg.strip_prefix('-') {
        if rest.len() == 1 {
            let ch = rest.chars().next().unwrap();
            if let Some(def) = abbrev_map.get(&ch) {
                return (def.name.to_string(), None, false, true);
            }
        } else if rest.len() == 2 && rest.ends_with('-') {
            let ch = rest.chars().next().unwrap();
            if let Some(def) = abbrev_map.get(&ch) {
                if def.uses_boolean_syntax() {
                    return (def.name.to_string(), Some("false".to_string()), true, true);
                }
            }
        }
    }

    (arg.to_string(), None, false, false)
}

/// `OptionsParser.parseWithSourceFunction(..., fallbackData)` for the `common` rc pseudo-command: options that
/// exist for *some* command but are not part of `command`'s option set are skipped instead of being an error
/// (together with the separate value token of value-taking options). Everything else — including options no
/// command knows about — is kept so that it is diagnosed by the regular parse. Returns `(kept, ignored)`.
pub fn split_unsupported_common_args(command: &str, args: &[String]) -> (Vec<String>, Vec<String>) {
    let all = get_command_options_map();
    let abbrevs = get_command_abbrev_map();
    let no_aliases = BTreeMap::new();
    let mut kept = Vec::new();
    let mut ignored = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            kept.extend_from_slice(&args[i..]);
            break;
        }
        if !arg.starts_with('-') || is_starlark_skipped_prefix(arg) {
            kept.push(arg.clone());
            i += 1;
            continue;
        }
        let (name, inline, _negated, _abbrev) = resolve_arg_shape(arg, &all, &abbrevs, &no_aliases);
        let cmd_def = ALL_COMMAND_OPTIONS.iter().find(|d| {
            (d.name == name || d.old_name == Some(name.as_str())) && is_command_allowed(command, d)
        });
        match (cmd_def, all.get(name.as_str())) {
            (Some(def), _) => {
                kept.push(arg.clone());
                i += 1;
                if inline.is_none() && def.requires_value() {
                    if let Some(v) = args.get(i) {
                        kept.push(v.clone());
                        i += 1;
                    }
                }
            }
            (None, Some(fallback_def)) => {
                ignored.push(arg.clone());
                i += 1;
                if inline.is_none() && fallback_def.requires_value() {
                    if let Some(v) = args.get(i) {
                        ignored.push(v.clone());
                        i += 1;
                    }
                }
            }
            (None, None) => {
                kept.push(arg.clone());
                i += 1;
            }
        }
    }
    (kept, ignored)
}

fn get_valid_option_names<'a>(
    command: &str,
    _allowed_classes: Option<&HashSet<&'static str>>,
    storage: &'a mut Vec<String>,
) -> Vec<&'a str> {
    for def in ALL_COMMAND_OPTIONS {
        if !def.commands.is_empty() && !is_command_allowed(command, def) {
            continue;
        }
        storage.push(format!("--{}", def.name));
        if def.uses_boolean_syntax() {
            storage.push(format!("--no{}", def.name));
        }
    }
    storage.iter().map(|s| s.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unknown_flag_fails() {
        let args = vec!["--this_flag_does_not_exist_at_all".to_string()];
        let err = ParsedCommandOptions::parse_for_command("build", &args).unwrap_err();
        assert!(err
            .message
            .contains("Unrecognized option: --this_flag_does_not_exist_at_all"));
        assert_eq!(
            err.format_bazel_error(),
            "ERROR: --this_flag_does_not_exist_at_all :: Unrecognized option: --this_flag_does_not_exist_at_all"
        );
    }

    #[test]
    fn test_unknown_flag_suggestion_matches_bazel() {
        // Bazel: SpellChecker.didYouMean(arg, ...) with the full argument.
        let args = vec!["--keep_goin".to_string()];
        let err = ParsedCommandOptions::parse_for_command("build", &args).unwrap_err();
        assert_eq!(
            err.format_bazel_error(),
            "ERROR: --keep_goin :: Unrecognized option: --keep_goin (did you mean '--keep_going'?)"
        );
        // With `=value` appended the edit distance exceeds the cutoff, so Bazel gives no hint.
        let args = vec!["--keep_goin=true".to_string()];
        let err = ParsedCommandOptions::parse_for_command("build", &args).unwrap_err();
        assert_eq!(
            err.format_bazel_error(),
            "ERROR: --keep_goin=true :: Unrecognized option: --keep_goin=true"
        );
    }

    #[test]
    fn test_residue_and_target_loss_fix() {
        let args = vec!["--".to_string(), "//foo:bar".to_string()];
        let parsed = ParsedCommandOptions::parse_for_command("build", &args).unwrap();
        assert_eq!(parsed.targets, vec!["//foo:bar"]);
    }

    #[test]
    fn test_boolean_flag_variants() {
        let args = vec!["--keep_going=1".to_string()];
        let parsed = ParsedCommandOptions::parse_for_command("build", &args).unwrap();
        assert!(parsed.keep_going);

        let args2 = vec!["--keep_going=false".to_string()];
        let parsed2 = ParsedCommandOptions::parse_for_command("build", &args2).unwrap();
        assert!(!parsed2.keep_going);

        let args3 = vec!["-k".to_string()];
        let parsed3 = ParsedCommandOptions::parse_for_command("build", &args3).unwrap();
        assert!(parsed3.keep_going);

        let args4 = vec!["-k-".to_string()];
        let parsed4 = ParsedCommandOptions::parse_for_command("build", &args4).unwrap();
        assert!(!parsed4.keep_going);
    }

    #[test]
    fn rewind_limit_flag_accepts_nonnegative_values() {
        let parsed = ParsedCommandOptions::parse_for_command(
            "build",
            &["--experimental_max_repeated_lost_inputs=0".to_string()],
        )
        .unwrap();
        assert!(parsed
            .parsed_options
            .contains_key("experimental_max_repeated_lost_inputs"));
        assert!(ParsedCommandOptions::parse_for_command(
            "build",
            &["--experimental_max_repeated_lost_inputs=-1".to_string()],
        )
        .is_err());
    }

    #[test]
    fn test_starlark_flag_parsing() {
        let args = vec![
            "--//tools:flag=custom".to_string(),
            "--@myrepo//cc:opt".to_string(),
        ];
        let parsed = ParsedCommandOptions::parse_for_command("build", &args).unwrap();
        assert_eq!(
            parsed.starlark_options.get("//tools:flag").unwrap(),
            "custom"
        );
        assert_eq!(
            parsed.starlark_options.get("@myrepo//cc:opt").unwrap(),
            "true"
        );
    }

    #[test]
    fn old_name_warning_is_reported_once_and_can_be_suppressed() {
        let args = vec![
            "--experimental_repository_cache=/a".to_string(),
            "--experimental_repository_cache=/b".to_string(),
        ];
        let parsed = ParsedCommandOptions::parse_for_command("build", &args).unwrap();
        assert_eq!(
            parsed.old_name_warnings,
            vec!["Option 'experimental_repository_cache' is deprecated: Use --repository_cache instead".to_string()]
        );
        let def = get_command_options_map()["repository_cache"];
        assert!(def.old_name_warning);
        assert!(!def.clone().with_old_name_warning(false).old_name_warning);
    }

    #[test]
    fn test_flag_alias() {
        let args = vec![
            "--flag_alias=myflag=//pkg:target".to_string(),
            "--myflag=hello".to_string(),
        ];
        let parsed = ParsedCommandOptions::parse_for_command("build", &args).unwrap();
        assert_eq!(
            parsed.starlark_options.get("//pkg:target").unwrap(),
            "hello"
        );
    }

    #[test]
    fn test_expansion_priority_and_no_self_value() {
        // `--remote_download_minimal` expands to `--remote_download_outputs=minimal`.
        // Explicit `--remote_download_outputs=all` AFTER it wins; BEFORE it is overridden with a warning.
        let p1 = ParsedCommandOptions::parse_for_command(
            "build",
            &[
                "--remote_download_outputs=all".to_string(),
                "--remote_download_minimal".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(p1.get_str("remote_download_outputs"), Some("minimal"));
        assert!(!p1.parsed_options.contains_key("remote_download_minimal"));
        assert!(!p1
            .canonical_flags
            .iter()
            .any(|f| f.contains("remote_download_minimal")));
        assert!(p1
            .warnings
            .iter()
            .any(|w| w.contains("was expanded and now overrides")));

        let p2 = ParsedCommandOptions::parse_for_command(
            "build",
            &[
                "--remote_download_minimal".to_string(),
                "--remote_download_outputs=all".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(p2.get_str("remote_download_outputs"), Some("all"));
    }

    #[test]
    fn test_expansion_with_value_warns_and_ignores() {
        let p = ParsedCommandOptions::parse_for_command(
            "build",
            &["--remote_download_minimal=ignored_val".to_string()],
        )
        .unwrap();
        assert_eq!(p.get_str("remote_download_outputs"), Some("minimal"));
        assert!(
            p.warnings
                .iter()
                .any(|w| w.contains("is an expansion option") && w.contains("ignored_val")),
            "{:?}",
            p.warnings
        );
    }

    #[test]
    fn test_explicit_starlark_options_and_residue() {
        let p = ParsedCommandOptions::parse_for_command(
            "build",
            &[
                "--//a:x=1".to_string(),
                "--no//a:y".to_string(),
                "a".to_string(),
                "b".to_string(),
                "--".to_string(),
                "b".to_string(),
                "c".to_string(),
            ],
        )
        .unwrap();
        let exp = p.get_explicit_starlark_options();
        assert_eq!(exp.get("//a:x").map(String::as_str), Some("1"));
        assert!(!exp.contains_key("//a:y"));
        assert_eq!(p.get_pre_double_dash_residue(), vec!["a"]);
        assert_eq!(p.get_post_double_dash_residue(), &["b", "c"]);
    }

    #[test]
    fn test_empty_test_filter_clears_earlier_filter_to_empty_some() {
        let p = ParsedCommandOptions::parse_for_command(
            "test",
            &[
                "--test_filter=Foo".to_string(),
                "--test_filter=".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(p.test_filter.as_deref(), Some(""));
    }

    #[test]
    fn test_best_effort_extracts_bes_options_despite_parse_errors() {
        let args: Vec<String> = vec![
            "--totally_unknown_flag",
            "--jobs=not_a_number",
            "--jobs",
            "--bes_backend=grpc://127.0.0.1:1985",
            "--bes_header=x-buildbuddy-api-key=secret",
            "--build_metadata=REPO_URL=https://example.com/repo",
            "--invocation_id=11111111-2222-4333-8444-555555555555",
            "--tls_certificate=/tmp/ca.pem",
            "--nojobs",
            "--",
            "--bes_backend=grpc://ignored-after-double-dash:9999",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(ParsedCommandOptions::parse_for_command("build", &args).is_err());
        let p = ParsedCommandOptions::parse_for_command_best_effort("build", &args);
        assert_eq!(p.get_str("bes_backend"), Some("grpc://127.0.0.1:1985"));
        assert_eq!(
            p.get_str("invocation_id"),
            Some("11111111-2222-4333-8444-555555555555")
        );
        assert_eq!(p.get_str("tls_certificate"), Some("/tmp/ca.pem"));
        assert_eq!(
            p.parsed_options
                .get("bes_header")
                .map(|d| d.raw_values.clone()),
            Some(vec!["x-buildbuddy-api-key=secret".to_string()])
        );
        assert_eq!(
            p.parsed_options
                .get("build_metadata")
                .map(|d| d.raw_values.clone()),
            Some(vec!["REPO_URL=https://example.com/repo".to_string()])
        );
    }

    #[test]
    fn test_best_effort_expands_valid_rc_config_alongside_invalid_config_and_flag() {
        let args: Vec<String> = vec![
            "--rc_source=/ws/.bazelrc",
            "--default_override=0:build:bb=--bes_backend=grpc://127.0.0.1:2025",
            "--default_override=0:build:bb=--bes_results_url=https://app.buildbuddy.io/invocation/",
            "--default_override=0:build=--bogus_rc_flag",
            "--config=bb",
            "--config=nonexistent_cfg",
            "--another_bad_cli_flag",
            "//...",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(ParsedCommandOptions::parse_for_command("build", &args).is_err());
        let p = ParsedCommandOptions::parse_for_command_best_effort("build", &args);
        assert_eq!(p.get_str("bes_backend"), Some("grpc://127.0.0.1:2025"));
        assert_eq!(
            p.get_str("bes_results_url"),
            Some("https://app.buildbuddy.io/invocation/")
        );
    }

    #[test]
    fn test_best_effort_bare_config_preserves_following_flag() {
        let with_rc: Vec<String> = vec![
            "--rc_source=/ws/.bazelrc",
            "--default_override=0:build:ci=--jobs=4",
            "--config",
            "--bes_backend=grpc://127.0.0.1:1985",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(ParsedCommandOptions::parse_for_command("build", &with_rc).is_err());
        let p = ParsedCommandOptions::parse_for_command_best_effort("build", &with_rc);
        assert_eq!(p.get_str("bes_backend"), Some("grpc://127.0.0.1:1985"));

        let without_rc: Vec<String> = vec![
            "--config",
            "--bes_backend=grpc://127.0.0.1:1985",
            "--totally_unknown_flag",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(ParsedCommandOptions::parse_for_command("build", &without_rc).is_err());
        let p = ParsedCommandOptions::parse_for_command_best_effort("build", &without_rc);
        assert_eq!(p.get_str("bes_backend"), Some("grpc://127.0.0.1:1985"));
    }
}
