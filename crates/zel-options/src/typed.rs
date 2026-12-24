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

//! Typed per-command option structs (part of #343).
//!
//! Each struct is read from [`ParsedCommandOptions`] exactly once, so the flag-name strings live in
//! this module (and are checked against the flag tables by the tests below) instead of being
//! scattered through command implementations as `get_str("...")` calls. Defaults mirror the
//! `unwrap_or` fallbacks previously applied at each call site.

use crate::parser::ParsedCommandOptions;

/// Options read by the `clean` command (`CleanCommand.CleanOptions` plus remote output service).
#[derive(Debug, Clone, PartialEq)]
pub struct CleanOptions {
    /// `--expunge`.
    pub expunge: bool,
    /// `--async`.
    pub r#async: bool,
    /// `--symlink_prefix`, if given.
    pub symlink_prefix: Option<String>,
    /// `--experimental_remote_output_service`, empty when unset.
    pub remote_output_service: String,
}

impl CleanOptions {
    /// Flag names read by [`CleanOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &[
        "expunge",
        "async",
        "symlink_prefix",
        "experimental_remote_output_service",
    ];

    /// Extracts the typed options; `expunge_async` implies both `expunge` and `async`.
    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        Self {
            expunge: p.expunge || p.expunge_async || p.get_bool("expunge").unwrap_or(false),
            r#async: p.get_bool("async").unwrap_or(false) || p.expunge_async,
            symlink_prefix: p.get_str("symlink_prefix").map(str::to_string),
            remote_output_service: p
                .get_str("experimental_remote_output_service")
                .unwrap_or("")
                .to_string(),
        }
    }
}

/// Options read by the `version` command.
#[derive(Debug, Clone, PartialEq)]
pub struct VersionOptions {
    /// `--gnu_format`.
    pub gnu_format: bool,
}

impl VersionOptions {
    /// Flag names read by [`VersionOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &["gnu_format"];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        Self {
            gnu_format: p.get_bool("gnu_format").unwrap_or(false),
        }
    }
}

/// Options read by the `shutdown` command.
#[derive(Debug, Clone, PartialEq)]
pub struct ShutdownOptions {
    /// `--iff_heap_size_greater_than` in MB; `0` means shut down unconditionally.
    pub iff_heap_size_greater_than: i64,
}

impl ShutdownOptions {
    /// Flag names read by [`ShutdownOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &["iff_heap_size_greater_than"];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        Self {
            iff_heap_size_greater_than: p.get_int("iff_heap_size_greater_than").unwrap_or(0) as i64,
        }
    }
}

/// Options read by the `canonicalize-flags` command.
#[derive(Debug, Clone, PartialEq)]
pub struct CanonicalizeFlagsOptions {
    /// `--for_command`.
    pub for_command: String,
    /// `--invocation_policy`.
    pub invocation_policy: String,
    /// `--canonicalize_policy`.
    pub canonicalize_policy: bool,
    /// `--experimental_include_default_values`.
    pub include_default_values: bool,
}

impl CanonicalizeFlagsOptions {
    /// Flag names read by [`CanonicalizeFlagsOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &[
        "for_command",
        "invocation_policy",
        "canonicalize_policy",
        "experimental_include_default_values",
    ];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        Self {
            for_command: p.get_str("for_command").unwrap_or("build").to_string(),
            invocation_policy: p.get_str("invocation_policy").unwrap_or("").to_string(),
            canonicalize_policy: p.get_bool("canonicalize_policy").unwrap_or(false),
            include_default_values: p
                .get_bool("experimental_include_default_values")
                .unwrap_or(true),
        }
    }
}

/// Options read by the `config` command.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigOptions {
    /// `--output=json` (case-insensitive); otherwise text.
    pub json: bool,
    /// `--dump_all`.
    pub dump_all: bool,
}

impl ConfigOptions {
    /// Flag names read by [`ConfigOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &["output", "dump_all"];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        Self {
            json: p
                .get_str("output")
                .is_some_and(|s| s.eq_ignore_ascii_case("json")),
            dump_all: p.get_bool("dump_all").unwrap_or(false),
        }
    }
}

/// `--help_verbosity` of the `help` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpVerbosity {
    Short,
    Medium,
    Long,
}

impl HelpVerbosity {
    /// Flag names read by [`HelpVerbosity::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &["help_verbosity"];

    /// Unset or unrecognized values give [`HelpVerbosity::Medium`].
    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        match p.get_str("help_verbosity") {
            Some(v) if v.eq_ignore_ascii_case("long") => Self::Long,
            Some(v) if v.eq_ignore_ascii_case("short") => Self::Short,
            _ => Self::Medium,
        }
    }
}

/// Options read by the `info` command.
#[derive(Debug, Clone, PartialEq)]
pub struct InfoOptions {
    /// `--cpu`, if non-empty.
    pub cpu: Option<String>,
    /// `--client_cwd`, if non-empty.
    pub client_cwd: Option<String>,
    /// `--info_output_type=response_proto` (case-insensitive).
    pub response_proto: bool,
}

impl InfoOptions {
    /// Flag names read by [`InfoOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &["cpu", "client_cwd", "info_output_type"];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        let non_empty = |name: &str| {
            p.get_str(name)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Self {
            cpu: non_empty("cpu"),
            client_cwd: non_empty("client_cwd"),
            response_proto: p
                .get_str("info_output_type")
                .is_some_and(|s| s.eq_ignore_ascii_case("response_proto")),
        }
    }
}

/// Build-invocation flags read from several places in the server (`build`, `run`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BuildInvocationOptions {
    /// `--experimental_ui_debug_all_events`.
    pub ui_debug_all_events: bool,
    /// `--experimental_sibling_repository_layout`.
    pub sibling_repository_layout: bool,
    /// `--experimental_run_bep_event_include_residue`.
    pub run_bep_event_include_residue: bool,
}

impl BuildInvocationOptions {
    /// Flag names read by [`BuildInvocationOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &[
        "experimental_ui_debug_all_events",
        "experimental_sibling_repository_layout",
        "experimental_run_bep_event_include_residue",
    ];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        let flag = |name: &str| p.get_bool(name).unwrap_or(false);
        Self {
            ui_debug_all_events: flag("experimental_ui_debug_all_events"),
            sibling_repository_layout: flag("experimental_sibling_repository_layout"),
            run_bep_event_include_residue: flag("experimental_run_bep_event_include_residue"),
        }
    }
}

/// Starlark debugger flags (`--experimental_skylark_debug*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StarlarkDebugOptions {
    /// `--experimental_skylark_debug`.
    pub enabled: bool,
    /// `--experimental_skylark_debug_server_port` (default 7300); validated by the caller.
    pub server_port: i32,
    /// `--experimental_skylark_debug_verbose_logging`.
    pub verbose_logging: bool,
    /// `--experimental_skylark_debug_reset_analysis`.
    pub reset_analysis: bool,
}

impl StarlarkDebugOptions {
    /// Flag names read by [`StarlarkDebugOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &[
        "experimental_skylark_debug",
        "experimental_skylark_debug_server_port",
        "experimental_skylark_debug_verbose_logging",
        "experimental_skylark_debug_reset_analysis",
    ];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        let flag = |name: &str| p.get_bool(name).unwrap_or(false);
        Self {
            enabled: flag("experimental_skylark_debug"),
            server_port: p
                .get_int("experimental_skylark_debug_server_port")
                .unwrap_or(7300),
            verbose_logging: flag("experimental_skylark_debug_verbose_logging"),
            reset_analysis: flag("experimental_skylark_debug_reset_analysis"),
        }
    }
}

/// Starlark semantics flags applied while loading (`--experimental_starlark_type_*` etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StarlarkTypeOptions {
    /// `--experimental_starlark_type_syntax` (default `true`).
    pub type_syntax: bool,
    /// `--experimental_starlark_type_checking`.
    pub type_checking: bool,
    /// `--incompatible_no_implicit_file_export`.
    pub no_implicit_file_export: bool,
}

impl StarlarkTypeOptions {
    /// Flag names read by [`StarlarkTypeOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &[
        "experimental_starlark_type_syntax",
        "experimental_starlark_type_checking",
        "incompatible_no_implicit_file_export",
    ];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        Self {
            type_syntax: p
                .get_bool("experimental_starlark_type_syntax")
                .unwrap_or(true),
            type_checking: p
                .get_bool("experimental_starlark_type_checking")
                .unwrap_or(false),
            no_implicit_file_export: p
                .get_bool("incompatible_no_implicit_file_export")
                .unwrap_or(false),
        }
    }
}

/// `--client_cwd`, if set and non-empty.
pub fn client_cwd(p: &ParsedCommandOptions) -> Option<&str> {
    p.get_str("client_cwd").filter(|s| !s.is_empty())
}

/// Build event file flags (`--build_event_{text,binary,json}_file`); empty values read as unset.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildEventFileOptions {
    /// `--build_event_text_file`.
    pub text_file: Option<String>,
    /// `--build_event_binary_file`.
    pub binary_file: Option<String>,
    /// `--build_event_json_file`.
    pub json_file: Option<String>,
}

impl BuildEventFileOptions {
    /// Flag names read by [`BuildEventFileOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &[
        "build_event_text_file",
        "build_event_binary_file",
        "build_event_json_file",
    ];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        let non_empty = |name: &str| {
            p.get_str(name)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Self {
            text_file: non_empty("build_event_text_file"),
            binary_file: non_empty("build_event_binary_file"),
            json_file: non_empty("build_event_json_file"),
        }
    }

    /// The configured files paired with their flag names, in Bazel's reporting order.
    pub fn named_files(&self) -> [(&'static str, Option<&str>); 3] {
        [
            ("build_event_text_file", self.text_file.as_deref()),
            ("build_event_binary_file", self.binary_file.as_deref()),
            ("build_event_json_file", self.json_file.as_deref()),
        ]
    }
}

/// Cache and executor flags that decide whether the invocation id is announced.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CacheOptions {
    /// `--remote_cache` is non-empty.
    pub has_remote_cache: bool,
    /// `--remote_executor` is non-empty.
    pub has_remote_executor: bool,
    /// `--disk_cache`, if non-empty.
    pub disk_cache: Option<String>,
}

impl CacheOptions {
    /// Flag names read by [`CacheOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &["remote_cache", "remote_executor", "disk_cache"];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        let non_empty = |name: &str| p.get_str(name).is_some_and(|v| !v.is_empty());
        Self {
            has_remote_cache: non_empty("remote_cache"),
            has_remote_executor: non_empty("remote_executor"),
            disk_cache: p
                .get_str("disk_cache")
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        }
    }

    /// Whether any cache or executor is configured (`RemoteModule.beforeCommand`).
    pub fn any_configured(&self) -> bool {
        self.has_remote_cache || self.has_remote_executor || self.disk_cache.is_some()
    }
}

/// Workspace status flags.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkspaceStatusOptions {
    /// `--embed_label`, empty when unset.
    pub embed_label: String,
    /// `--workspace_status_command`, empty when unset.
    pub status_command: String,
}

impl WorkspaceStatusOptions {
    /// Flag names read by [`WorkspaceStatusOptions::from_parsed`], for schema checks.
    pub const FLAGS: &'static [&'static str] = &["embed_label", "workspace_status_command"];

    pub fn from_parsed(p: &ParsedCommandOptions) -> Self {
        Self {
            embed_label: p.get_str("embed_label").unwrap_or("").to_string(),
            status_command: p
                .get_str("workspace_status_command")
                .unwrap_or("")
                .to_string(),
        }
    }
}

/// Whether `--explain` was given (any value, including empty).
pub fn explain_requested(p: &ParsedCommandOptions) -> bool {
    p.get_str("explain").is_some()
}

/// `--symlink_prefix`, if set.
pub fn symlink_prefix(p: &ParsedCommandOptions) -> Option<&str> {
    p.get_str("symlink_prefix")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flag_tables::{is_command_allowed, ALL_COMMAND_OPTIONS};

    fn assert_flags_exist(command: &str, flags: &[&str]) {
        for flag in flags {
            let def = ALL_COMMAND_OPTIONS
                .iter()
                .find(|d| d.name == *flag && is_command_allowed(command, d))
                .unwrap_or_else(|| panic!("`{command}` has no flag --{flag}"));
            assert_eq!(def.name, *flag);
        }
    }

    #[test]
    fn typed_option_flags_exist_in_flag_tables() {
        assert_flags_exist("clean", CleanOptions::FLAGS);
        assert_flags_exist("version", VersionOptions::FLAGS);
        assert_flags_exist("shutdown", ShutdownOptions::FLAGS);
        assert_flags_exist("canonicalize-flags", CanonicalizeFlagsOptions::FLAGS);
        assert_flags_exist("config", ConfigOptions::FLAGS);
        assert_flags_exist("help", HelpVerbosity::FLAGS);
        assert_flags_exist("info", InfoOptions::FLAGS);
        assert_flags_exist("build", BuildInvocationOptions::FLAGS);
        assert_flags_exist("build", StarlarkDebugOptions::FLAGS);
        assert_flags_exist("build", StarlarkTypeOptions::FLAGS);
        assert_flags_exist("info", &["client_cwd"]);
        assert_flags_exist("build", &["explain", "symlink_prefix"]);
        assert_flags_exist("build", BuildEventFileOptions::FLAGS);
        assert_flags_exist("build", CacheOptions::FLAGS);
        assert_flags_exist("build", WorkspaceStatusOptions::FLAGS);
    }

    #[test]
    fn clean_options_follow_expunge_async() {
        let p = ParsedCommandOptions::parse_for_command("clean", &["--expunge_async".to_string()])
            .unwrap();
        let o = CleanOptions::from_parsed(&p);
        assert!(o.expunge && o.r#async);
        let p = ParsedCommandOptions::parse_for_command("clean", &[]).unwrap();
        let o = CleanOptions::from_parsed(&p);
        assert!(!o.expunge && !o.r#async);
        assert_eq!(o.symlink_prefix, None);
    }

    #[test]
    fn starlark_debug_defaults() {
        let p = ParsedCommandOptions::parse_for_command("build", &[]).unwrap();
        let o = StarlarkDebugOptions::from_parsed(&p);
        assert!(!o.enabled && !o.verbose_logging && !o.reset_analysis);
        assert_eq!(o.server_port, 7300);
    }

    #[test]
    fn starlark_type_defaults() {
        let p = ParsedCommandOptions::parse_for_command("build", &[]).unwrap();
        let o = StarlarkTypeOptions::from_parsed(&p);
        assert!(o.type_syntax && !o.type_checking && !o.no_implicit_file_export);
        assert_eq!(client_cwd(&p), None);
    }

    #[test]
    fn build_options_default_to_unset() {
        let p = ParsedCommandOptions::parse_for_command("build", &[]).unwrap();
        assert_eq!(BuildEventFileOptions::from_parsed(&p), Default::default());
        assert!(!CacheOptions::from_parsed(&p).any_configured());
        assert_eq!(WorkspaceStatusOptions::from_parsed(&p), Default::default());
        let p =
            ParsedCommandOptions::parse_for_command("build", &["--disk_cache=/tmp/dc".to_string()])
                .unwrap();
        let c = CacheOptions::from_parsed(&p);
        assert!(c.any_configured());
        assert_eq!(c.disk_cache.as_deref(), Some("/tmp/dc"));
    }

    #[test]
    fn explain_and_symlink_prefix_accessors() {
        let p = ParsedCommandOptions::parse_for_command("build", &[]).unwrap();
        assert!(!explain_requested(&p));
        assert_eq!(symlink_prefix(&p), None);
        let p = ParsedCommandOptions::parse_for_command(
            "build",
            &[
                "--explain=/tmp/e.txt".to_string(),
                "--symlink_prefix=x-".to_string(),
            ],
        )
        .unwrap();
        assert!(explain_requested(&p));
        assert_eq!(symlink_prefix(&p), Some("x-"));
    }

    #[test]
    fn canonicalize_defaults() {
        let p = ParsedCommandOptions::parse_for_command("canonicalize-flags", &[]).unwrap();
        let o = CanonicalizeFlagsOptions::from_parsed(&p);
        assert_eq!(o.for_command, "build");
        assert!(o.include_default_values && !o.canonicalize_policy);
    }
}
