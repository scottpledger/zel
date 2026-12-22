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

//! `--scl_config` / `--enforce_project_configs`: applies the flags a `PROJECT.scl` buildable
//! unit selects to a build-like command (`Project.applySclConfig`).

use std::collections::{BTreeMap, BTreeSet};

use zel_cmdline::Label;
use zel_options::parser::ParsedCommandOptions;
use zel_rules::project_flags::Message;
use zel_rules::project_loader::{compute_project_flags, ProjectFlagsInput};

use crate::{exec_phase, ServerRuntime};

/// Targets the patterns name, as far as they can be told without loading packages: an exact
/// `//pkg:name` is itself; `//pkg`, `//pkg:all` and `//pkg/...` stand for the package.
fn pattern_targets(
    patterns: &[String],
    cwd_rel: &str,
    parse: &dyn Fn(&str) -> Option<Label>,
) -> Vec<Label> {
    let mut out = Vec::new();
    for p in patterns {
        if p.starts_with('-') {
            continue;
        }
        let full = if p.starts_with("//") || p.starts_with('@') {
            p.clone()
        } else if cwd_rel.is_empty() {
            format!("//{p}")
        } else {
            format!("//{cwd_rel}/{p}")
        };
        let (pkg, name) = match full.split_once(':') {
            Some((a, b)) if !a.starts_with('@') || a.contains("//") => (a.to_string(), Some(b)),
            _ => (full.clone(), None),
        };
        let mut pkg = if pkg == "//..." {
            "//".to_string()
        } else {
            pkg.trim_end_matches("/...").to_string()
        };
        while pkg.ends_with('/') && !pkg.ends_with("//") {
            pkg.pop();
        }
        let name = match name {
            Some(n) if n != "all" && n != "*" && n != "all-targets" && !n.ends_with("...") => {
                n.to_string()
            }
            _ => "all".to_string(),
        };
        if let Some(l) = parse(&format!("{pkg}:{name}")) {
            out.push(l);
        }
    }
    out
}

impl ServerRuntime {
    /// The flags (and messages) a project file applies to this command, if any.
    pub(crate) fn resolve_project_flags(
        &self,
        command: &str,
        parsed: &ParsedCommandOptions,
    ) -> Result<(Vec<String>, Vec<Message>), String> {
        let patterns = self.command_patterns(parsed).unwrap_or_default();
        let rel = self.command_relative_dir(parsed).to_string();
        let loader = self.make_loader(parsed);
        // Patterns use the main repository's apparent repo names.
        let mapping = loader
            .config()
            .lookup
            .resolver
            .mapping(&zel_cmdline::RepositoryName::main());
        let main_pkg =
            zel_cmdline::PackageIdentifier::create_in_main_repo("").map_err(|e| e.to_string())?;
        let targets = pattern_targets(&patterns, &rel, &|s| {
            Label::parse_with_package_context(s, &main_pkg, &mapping).ok()
        });
        if targets.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let mut build_names = BTreeSet::new();
        let mut booleans = BTreeSet::new();
        for (cls, opts) in zel_analysis::build_options::CONFIG_OPTION_CLASSES {
            if cls.ends_with("TestConfiguration$TestOptions") {
                continue;
            }
            for o in *opts {
                build_names.insert(o.name.to_string());
                if o.java_type == "boolean" {
                    booleans.insert(o.name.to_string());
                }
            }
        }
        let all: BTreeSet<String> = zel_options::flag_tables::get_command_options_map()
            .into_iter()
            .filter(|(_, d)| zel_options::flag_tables::is_command_allowed(command, d))
            .map(|(n, _)| n.to_string())
            .collect();
        let mut user_options = BTreeMap::new();
        for occ in &parsed.parsed_occurrences {
            let name = occ.definition.name;
            if !occ.explicit || name == "scl_config" || !build_names.contains(name) {
                continue;
            }
            let flag = match (occ.bool_value, &occ.value) {
                (Some(true), _) => format!("--{name}"),
                (Some(false), _) => format!("--no{name}"),
                (None, Some(v)) => format!("--{name}={v}"),
                _ => format!("--{name}"),
            };
            user_options.insert(flag, String::new());
        }
        for occ in &parsed.raw_starlark_args {
            user_options.insert(occ.raw_arg.clone(), String::new());
        }
        let scl_config = exec_phase::opt_last(parsed, "scl_config").unwrap_or_default();
        compute_project_flags(
            &loader,
            &ProjectFlagsInput {
                targets: &targets,
                scl_config: &scl_config,
                enforce: exec_phase::opt_bool(parsed, "enforce_project_configs", true),
                build_option_names: &build_names,
                all_option_names: &all,
                boolean_option_names: &booleans,
                user_options: &user_options,
                build_type: "build",
                // Only global rc files may define configs usable from a project file, and
                // Zel keeps no such definitions.
                expand_config: &|c| {
                    Err(format!("Config value '{c}' is not defined in any .rc file"))
                },
                // Starlark flags are validated when the command re-parses with the flags.
                validate_starlark_flags: &|_| Vec::new(),
            },
        )
    }
}

/// Inserts `flags` before a `--` residue separator, or at the end.
pub(crate) fn splice_flags(args: &[String], flags: &[String]) -> Vec<String> {
    let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut out = args[..at].to_vec();
    out.extend(flags.iter().cloned());
    out.extend(args[at..].iter().cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_map_to_package_level_labels() {
        let l = |s: &str| Label::parse_canonical(s).unwrap();
        let t = pattern_targets(
            &[
                "//a:b".into(),
                "//c/...".into(),
                "-//d:e".into(),
                "//f".into(),
                "//g:all".into(),
                "//:t".into(),
                "//...".into(),
            ],
            "",
            &|s| Label::parse_canonical(s).ok(),
        );
        assert_eq!(
            t,
            [
                l("//a:b"),
                l("//c:all"),
                l("//f:all"),
                l("//g:all"),
                l("//:t"),
                l("//:all")
            ]
        );
        assert_eq!(
            pattern_targets(&["x:y".into()], "sub", &|s| Label::parse_canonical(s).ok()),
            [l("//sub/x:y")]
        );
    }

    #[test]
    fn flags_go_before_the_residue_separator() {
        let a = |v: &[&str]| {
            v.iter()
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            splice_flags(&a(&["-c", "opt", "--", "//x"]), &a(&["--stamp"])),
            a(&["-c", "opt", "--stamp", "--", "//x"])
        );
        assert_eq!(
            splice_flags(&a(&["//x"]), &a(&["--stamp"])),
            a(&["//x", "--stamp"])
        );
    }
}
