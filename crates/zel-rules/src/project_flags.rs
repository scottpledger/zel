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

//! `--scl_config` / `--enforce_project_configs`: resolving a `PROJECT.scl` buildable unit into
//! the flags it applies (`FlagSetFunction`, `Project.applySclConfig`, `ProjectValue`,
//! `SimpleTargetPatternMatcher`). This module is pure: callers supply the parsed project, the
//! targets, the user's flags and the hooks that need the rest of the server.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use zel_cmdline::Label;

/// `ProjectValue.EnforcementPolicy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnforcementPolicy {
    #[default]
    Warn,
    Compatible,
    Strict,
}

impl EnforcementPolicy {
    /// `EnforcementPolicy.fromString` (the caller lower-cases the input).
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "warn" => Ok(Self::Warn),
            "compatible" => Ok(Self::Compatible),
            "strict" => Ok(Self::Strict),
            _ => Err(format!("invalid enforcement_policy '{value}'")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SinglePattern {
    Exact(Label),
    Negative(Box<SinglePattern>),
    /// Package path segments before `/...`.
    Wildcard(Vec<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MatchResult {
    Include,
    Exclude,
    NotRelevant,
}

impl SinglePattern {
    fn parse(pattern: &str) -> Result<Self, String> {
        if let Some(rest) = pattern.strip_prefix('-') {
            return Ok(Self::Negative(Box::new(Self::parse(rest)?)));
        }
        if pattern.ends_with("/...") {
            let path = pattern
                .strip_prefix("//")
                .unwrap_or(pattern)
                .trim_end_matches("...");
            return Ok(Self::Wildcard(
                path.split('/')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
            ));
        }
        Label::parse_canonical(pattern)
            .map(Self::Exact)
            .map_err(|e| e.to_string())
    }

    fn matches(&self, label: &Label) -> MatchResult {
        match self {
            Self::Exact(l) => {
                if l == label {
                    MatchResult::Include
                } else {
                    MatchResult::NotRelevant
                }
            }
            Self::Negative(inner) => match inner.matches(label) {
                MatchResult::Include => MatchResult::Exclude,
                _ => MatchResult::NotRelevant,
            },
            Self::Wildcard(prefix) => {
                let pkg = label.package_identifier();
                let path = pkg.package_fragment().path_string().to_string();
                let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
                if segs.len() >= prefix.len() && segs.iter().zip(prefix).all(|(a, b)| a == b) {
                    MatchResult::Include
                } else {
                    MatchResult::NotRelevant
                }
            }
        }
    }
}

/// `ProjectValue.BuildableUnit` with its `SimpleTargetPatternMatcher`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildableUnit {
    pub name: String,
    patterns: Vec<SinglePattern>,
    pub description: String,
    pub flags: Vec<String>,
    pub is_default: bool,
}

impl BuildableUnit {
    pub fn create(
        name: &str,
        target_patterns: &[String],
        description: &str,
        flags: Vec<String>,
        is_default: bool,
    ) -> Result<Self, String> {
        Ok(Self {
            name: name.to_string(),
            patterns: target_patterns
                .iter()
                .map(|p| SinglePattern::parse(p))
                .collect::<Result<_, _>>()?,
            description: description.to_string(),
            flags,
            is_default,
        })
    }

    /// `FlagSetFunction.doesBuildableUnitMatchTarget`: no patterns means every target matches;
    /// otherwise patterns apply in order, a later negative pattern overriding an earlier one.
    pub fn matches_target(&self, label: &Label) -> bool {
        if self.patterns.is_empty() {
            return true;
        }
        let mut result = MatchResult::Exclude;
        for p in &self.patterns {
            match p.matches(label) {
                r @ (MatchResult::Include | MatchResult::Exclude) => result = r,
                MatchResult::NotRelevant => {}
            }
        }
        result == MatchResult::Include
    }
}

/// What `FlagSetFunction` needs from a parsed `PROJECT.scl` (`ProjectValue`).
#[derive(Debug, Clone, Default)]
pub struct ProjectConfigs {
    pub enforcement_policy: EnforcementPolicy,
    /// Insertion-ordered (`ImmutableMap`) buildable units; `None`/empty when the project defines
    /// no configs.
    pub buildable_units: Vec<BuildableUnit>,
    pub always_allowed_configs: Vec<String>,
}

/// A message `FlagSetFunction` returns for the caller to emit (`FlagSetValue.persistentMessages`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Info(String),
    Warn(String),
}

/// Everything `FlagSetValue.Key` carries besides the project itself.
pub struct FlagSetRequest<'a> {
    pub targets: &'a [Label],
    /// The project file's label, as printed in messages (`//pkg:PROJECT.scl`).
    pub project_file: &'a str,
    /// The project file's path (`pkg/PROJECT.scl`), printed in the supported-configs footer.
    pub project_file_path: &'a str,
    pub scl_config: &'a str,
    /// Names of the options in `BuildOptions` (no `TestOptions`), plus defined Starlark flags.
    pub build_option_names: &'a BTreeSet<String>,
    /// Every native option the parser recognizes, in `name` form.
    pub all_option_names: &'a BTreeSet<String>,
    /// Options that are boolean (and so accept `--noX`).
    pub boolean_option_names: &'a BTreeSet<String>,
    /// User-set options, canonical form -> the `--config` they were expanded from (or empty).
    pub user_options: &'a BTreeMap<String, String>,
    pub enforce: bool,
}

/// `ConfigFlagDefinitions.get`: expands `--config=<name>` into its flags and the rc sources it
/// depends on.
pub type ConfigExpander<'a> = dyn Fn(&str) -> Result<(Vec<String>, Vec<String>), String> + 'a;

/// `GlobalRcUtils.isGlobalRcFile`: only the client rc and invocation policy count as global.
pub fn is_global_rc_file(path: &str) -> bool {
    ["client", "Invocation policy"]
        .iter()
        .any(|g| path.ends_with(g))
}

/// A Starlark flag setting: its label, its value (`--//a:b` is `true`, `--no//a:b` is `false`)
/// and whether the bare/negated form was used, which only boolean flags allow.
fn starlark_setting(setting: &str) -> Option<(String, String, bool)> {
    if !STARLARK_SKIPPED_PREFIXES
        .iter()
        .any(|p| setting.starts_with(p))
    {
        return None;
    }
    let raw = setting.strip_prefix("--")?;
    let (head, value) = match raw.split_once('=') {
        Some((h, v)) => (h, Some(v)),
        None => (raw, None),
    };
    let (label, negated) = match head.strip_prefix("no") {
        Some(r) if r.starts_with("//") || r.starts_with('@') => (r, true),
        _ => (head, false),
    };
    let bare = value.is_none();
    let value = value
        .map(str::to_string)
        .unwrap_or_else(|| (!negated).to_string());
    Some((label.to_string(), value, bare))
}

/// The value as a boolean, in the spellings Bazel's boolean converter accepts.
fn bool_spelling(v: &str) -> Option<bool> {
    match v.to_lowercase().as_str() {
        "true" | "1" | "yes" | "t" | "y" => Some(true),
        "false" | "0" | "no" | "f" | "n" => Some(false),
        _ => None,
    }
}

/// Whether two settings set the same Starlark flag to the same value. Values are only read as
/// booleans when one side used the bare form (valid for boolean flags alone); two explicit
/// values compare textually, since the flag's type is not known here.
fn same_starlark_setting(a: &str, b: &str) -> bool {
    let (Some((la, va, ba)), Some((lb, vb, bb))) = (starlark_setting(a), starlark_setting(b))
    else {
        return false;
    };
    if la != lb {
        return false;
    }
    if va == vb {
        return true;
    }
    (ba || bb) && bool_spelling(&va).is_some() && bool_spelling(&va) == bool_spelling(&vb)
}

/// The option name a `--flag[=value]` setting refers to, with a boolean `--noflag` folded onto
/// `flag` when only the latter is a defined option.
fn base_option_name(
    setting: &str,
    names: &BTreeSet<String>,
    booleans: &BTreeSet<String>,
) -> String {
    if let Some((label, _, _)) = starlark_setting(setting) {
        return label;
    }
    let raw = setting.strip_prefix("--").unwrap_or(setting);
    let (head, value) = match raw.split_once('=') {
        Some((h, v)) => (h, Some(v)),
        None => (raw, None),
    };
    let name = head.replace('\'', "");
    if names.contains(&name) {
        return name;
    }
    match name.strip_prefix("no") {
        // Only valueless `--noX` negates a boolean option.
        Some(rest) if value.is_none() && booleans.contains(rest) => rest.to_string(),
        _ => name,
    }
}

const STARLARK_SKIPPED_PREFIXES: [&str; 4] = ["--//", "--no//", "--@", "--no@"];

/// `FlagSetFunction.supportedConfigsDesc`.
fn supported_configs_desc(project_file_path: &str, configs: &[BuildableUnit]) -> String {
    let mut ans = String::from("\nThis project supports:\n");
    let longest = configs.iter().map(|c| c.name.len()).max().unwrap_or(0);
    for c in configs {
        let _ = write!(ans, "  --scl_config={:<longest$} -> ", c.name);
        if c.description.is_empty() || c.description == c.name {
            let _ = write!(ans, "[{}]", c.flags.join(" "));
        } else {
            ans += &c.description;
        }
        ans += "\n";
    }
    let _ = write!(ans, "\nThis policy is defined in {project_file_path}.\n");
    ans
}

/// `FlagSetFunction.compute`: the flags to apply for `req.scl_config` (or the default unit),
/// plus the messages to print. `validate_starlark_flags` receives the `//pkg:flag` names set
/// directly by the unit and returns the offenders.
pub fn compute_flagset(
    project: &ProjectConfigs,
    req: &FlagSetRequest<'_>,
    expand_config: &ConfigExpander<'_>,
    validate_starlark_flags: &dyn Fn(&[String]) -> Vec<String>,
) -> Result<(Vec<String>, Vec<Message>), String> {
    if !req.enforce {
        let mut messages = Vec::new();
        if !req.scl_config.is_empty() {
            messages.push(Message::Info(format!(
                "Ignoring --scl_config={} because --enforce_project_configs is not set",
                req.scl_config
            )));
        }
        return Ok((Vec::new(), messages));
    }
    let configs = &project.buildable_units;
    if configs.is_empty() {
        // The project defines no configs, so it must not be used for canonical configs.
        return Ok((Vec::new(), Vec::new()));
    }
    let mut messages = Vec::new();

    let (mut flags, name_for_message) = if req.scl_config.is_empty() {
        // `filterProjects`: at most one default unit may match each target.
        let mut per_target: Vec<&BuildableUnit> = Vec::new();
        for target in req.targets {
            let mut matched: Option<&BuildableUnit> = None;
            for unit in configs {
                if unit.matches_target(target) && unit.is_default {
                    if matched.is_some() {
                        return Err(format!(
                            "Multiple matching default configs found for target {t}. Please check your project file and ensure that for target {t}, there should be only 1 matching default config.",
                            t = target.canonical_form()
                        ));
                    }
                    matched = Some(unit);
                }
            }
            per_target.extend(matched);
        }
        // All targets must resolve to the same flags (first unit per distinct flag list).
        let mut distinct: Vec<&BuildableUnit> = Vec::new();
        for unit in per_target {
            if !distinct.iter().any(|d| d.flags == unit.flags) {
                distinct.push(unit);
            }
        }
        if distinct.len() > 1 {
            return Err(
                "Building target(s) with different configurations are not supported.".into(),
            );
        }
        let Some(unit) = distinct.first() else {
            return Err(format!(
                "This project's builds must set --scl_config because no default config is defined.\n{}",
                supported_configs_desc(req.project_file_path, configs)
            ));
        };
        (unit.flags.clone(), unit.name.clone())
    } else {
        let Some(unit) = configs.iter().find(|c| c.name == req.scl_config) else {
            return Err(format!(
                "--scl_config={} is not a valid configuration for this project.{}",
                req.scl_config,
                supported_configs_desc(req.project_file_path, configs)
            ));
        };
        (unit.flags.clone(), req.scl_config.to_string())
    };

    // Canonicalize `--flag value` to `--flag=value`.
    for flag in &mut flags {
        if flag.starts_with("--") && flag.contains(' ') {
            let space = flag.find(' ').unwrap();
            let eq = flag.find('=');
            // Space-separated flags always have the space before any equals sign.
            if eq.is_none_or(|e| space < e) {
                flag.replace_range(space..=space, "=");
            }
        }
    }

    // Group the unit's own flags by kind.
    let mut unrecognized = Vec::new();
    let mut unsupported = Vec::new();
    let mut starlark = Vec::new();
    for setting in &flags {
        let raw = setting
            .strip_prefix("--")
            .unwrap_or(setting)
            .split('=')
            .next()
            .unwrap_or("")
            .to_string();
        if raw == "config" {
        } else if STARLARK_SKIPPED_PREFIXES
            .iter()
            .any(|p| setting.starts_with(p))
        {
            // Pass the label the flag names, without a negating `no`.
            starlark.push(
                raw.strip_prefix("no")
                    .filter(|r| r.starts_with("//") || r.starts_with('@'))
                    .unwrap_or(&raw)
                    .to_string(),
            );
        } else if base_option_name(setting, req.all_option_names, req.boolean_option_names)
            .is_empty()
            || !req.all_option_names.contains(&base_option_name(
                setting,
                req.all_option_names,
                req.boolean_option_names,
            ))
        {
            unrecognized.push(raw);
        } else if !req.build_option_names.contains(&base_option_name(
            setting,
            req.all_option_names,
            req.boolean_option_names,
        )) {
            unsupported.push(raw);
        }
    }
    let eval_context = format!(
        "Applying config '{name_for_message}' in {}",
        req.project_file
    );
    let list = |v: &[String]| {
        v.iter()
            .map(|f| format!("--{f}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !unrecognized.is_empty() {
        return Err(format!(
            "{eval_context}: unrecognized option{}: {}.",
            if unrecognized.len() == 1 { "" } else { "s" },
            list(&unrecognized)
        ));
    } else if !unsupported.is_empty() {
        return Err(format!(
            "{eval_context}: project flags don't support non-output affecting option{}: {}.",
            if unsupported.len() == 1 { "" } else { "s" },
            list(&unsupported)
        ));
    }
    let bad = validate_starlark_flags(&starlark);
    if !bad.is_empty() {
        return Err(format!(
            "{eval_context}: unrecognized Starlark flag{}: {}. {}",
            if bad.len() == 1 { "" } else { "s" },
            list(&bad),
            if bad.len() == 1 {
                "Check that this is a valid target that can be set as a flag."
            } else {
                "Check that these are valid targets that can be set as flags."
            }
        ));
    }

    // Expand `--config=foo` entries in place.
    let mut seen = BTreeSet::new();
    for flag in &flags {
        if flag.starts_with("--config=") && !seen.insert(flag.clone()) {
            return Err(format!(
                "--scl_config={}: {flag} appears multiple times. Please ensure it appears at most once.",
                req.scl_config
            ));
        }
    }
    let mut expanded = Vec::new();
    for flag in &flags {
        let Some(name) = flag.strip_prefix("--config=") else {
            expanded.push(flag.clone());
            continue;
        };
        let (config_flags, rc_sources) =
            expand_config(name).map_err(|e| format!("--scl_config={}: {e}", req.scl_config))?;
        for src in rc_sources {
            if !is_global_rc_file(&src) {
                return Err(format!(
                    "--scl_config={}: can't set {flag} because its definition depends on {src} which isn't a global rc file.",
                    req.scl_config
                ));
            }
        }
        expanded.extend(config_flags);
    }

    // `filterOptions`: keep only BuildOptions flags (and Starlark flags).
    let mut options_to_apply: Vec<String> = Vec::new();
    for setting in &expanded {
        let name = base_option_name(setting, req.build_option_names, req.boolean_option_names);
        let keep = req.build_option_names.contains(&name)
            || STARLARK_SKIPPED_PREFIXES
                .iter()
                .any(|p| setting.starts_with(p));
        if keep && !options_to_apply.contains(setting) {
            options_to_apply.push(setting.clone());
        }
    }
    if options_to_apply.is_empty() {
        return Ok((Vec::new(), messages));
    }

    validate_no_extra_flags_set(project, req, &options_to_apply, &mut messages)?;
    messages.push(Message::Info(format!(
        "Applying flags from the config '{name_for_message}' defined in {}: [{}] ",
        req.project_file,
        options_to_apply.join(", ")
    )));
    Ok((options_to_apply, messages))
}

/// `FlagSetFunction.validateNoExtraFlagsSet`.
fn validate_no_extra_flags_set(
    project: &ProjectConfigs,
    req: &FlagSetRequest<'_>,
    from_config: &[String],
    messages: &mut Vec<Message>,
) -> Result<(), String> {
    let mut overlap: Vec<String> = Vec::new();
    let mut overlap_names: Vec<(String, String)> = Vec::new();
    for (option, expanded_from) in req.user_options {
        let name = base_option_name(option, req.build_option_names, req.boolean_option_names);
        let starlark = STARLARK_SKIPPED_PREFIXES
            .iter()
            .any(|p| option.starts_with(p));
        if !(starlark || req.build_option_names.contains(&name))
            || option.starts_with("--scl_config")
            || from_config
                .iter()
                .any(|f| f == option || same_starlark_setting(f, option))
            || project.always_allowed_configs.contains(expanded_from)
        {
            continue;
        }
        let shown = if expanded_from.is_empty() {
            format!("'{option}'")
        } else {
            format!("'{expanded_from}'")
        };
        overlap_names.push((shown.clone(), name));
        if !overlap.contains(&shown) {
            overlap.push(shown);
        }
    }
    if overlap.is_empty() {
        return Ok(());
    }
    let listed = format!("[{}]", overlap.join(", "));
    match project.enforcement_policy {
        EnforcementPolicy::Warn => {}
        EnforcementPolicy::Compatible => {
            let names: BTreeSet<String> = from_config
                .iter()
                .map(|f| base_option_name(f, req.build_option_names, req.boolean_option_names))
                .collect();
            let mut conflicting: Vec<&String> = Vec::new();
            for (shown, n) in &overlap_names {
                if names.contains(n) && !conflicting.contains(&shown) {
                    conflicting.push(shown);
                }
            }
            if !conflicting.is_empty() {
                return Err(format!(
                    "This build uses a project file ({}) that does not allow conflicting flags in the command line or user bazelrc. Found [{}]. Please remove these flags or disable project file resolution via --noenforce_project_configs.",
                    req.project_file,
                    conflicting
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        EnforcementPolicy::Strict => {
            return Err(format!(
                "This build uses a project file ({}) that does not allow output-affecting flags in the command line or user bazelrc. Found {listed}. Please remove these flags or disable project file resolution via --noenforce_project_configs.",
                req.project_file
            ));
        }
    }
    messages.push(Message::Warn(format!(
        "This build uses a project file ({}), but also sets output-affecting flags in the command line or user bazelrc: {listed}. Please consider removing these flags.",
        req.project_file
    )));
    Ok(())
}

/// `Project.applySclConfig`'s reduction over the per-project results: all active projects must
/// yield the same flags.
pub fn merge_project_results(
    results: &[Vec<String>],
    scl_config: &str,
    different_projects_details: &str,
    build_type: &str,
) -> Result<Vec<String>, String> {
    let mut unique: Vec<&Vec<String>> = Vec::new();
    for r in results {
        if !unique.contains(&r) {
            unique.push(r);
        }
    }
    if unique.len() > 1 {
        if !scl_config.is_empty() {
            return Err(format!(
                "--scl_config={scl_config} resolves to conflicting flagsets: {different_projects_details}"
            ));
        }
        return Err(format!(
            "Mismatching default configs for a {build_type}. {different_projects_details}"
        ));
    }
    Ok(unique.first().map(|v| (*v).clone()).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(s: &str) -> Label {
        Label::parse_canonical(s).unwrap()
    }

    fn names(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(std::string::ToString::to_string).collect()
    }

    fn unit(name: &str, patterns: &[&str], flags: &[&str], default: bool) -> BuildableUnit {
        BuildableUnit::create(
            name,
            &patterns
                .iter()
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>(),
            "",
            flags.iter().map(std::string::ToString::to_string).collect(),
            default,
        )
        .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        project: &ProjectConfigs,
        targets: &[Label],
        scl_config: &str,
        user: &[(&str, &str)],
    ) -> Result<(Vec<String>, Vec<Message>), String> {
        let build = names(&["compilation_mode", "copt", "stamp", "define"]);
        let all = names(&["compilation_mode", "copt", "stamp", "define", "jobs"]);
        let user: BTreeMap<String, String> = user
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        compute_flagset(
            project,
            &FlagSetRequest {
                targets,
                project_file: "//p:PROJECT.scl",
                project_file_path: "p/PROJECT.scl",
                scl_config,
                build_option_names: &build,
                all_option_names: &all,
                boolean_option_names: &names(&["stamp"]),
                user_options: &user,
                enforce: true,
            },
            &|c| Err(format!("Config value '{c}' is not defined in any .rc file")),
            &|_| Vec::new(),
        )
    }

    fn project(units: Vec<BuildableUnit>, policy: EnforcementPolicy) -> ProjectConfigs {
        ProjectConfigs {
            enforcement_policy: policy,
            buildable_units: units,
            always_allowed_configs: Vec::new(),
        }
    }

    #[test]
    fn target_patterns_are_ordered_with_negatives_overriding() {
        let u = unit(
            "u",
            &[
                "//package/...",
                "-//package/subpackage/...",
                "//package/subpackage/further/...",
            ],
            &[],
            false,
        );
        assert!(u.matches_target(&label("//package:something")));
        assert!(u.matches_target(&label("//package/another:t")));
        assert!(u.matches_target(&label("//package/subpackage/further:anything")));
        assert!(!u.matches_target(&label("//package/subpackage:something")));
        assert!(!u.matches_target(&label("//other:t")));
        assert!(unit("all", &[], &[], false).matches_target(&label("//x:y")));
        assert!(unit("exact", &["//a:b"], &[], false).matches_target(&label("//a:b")));
        assert!(!unit("exact", &["//a:b"], &[], false).matches_target(&label("//a:c")));
    }

    #[test]
    fn named_config_applies_its_flags_and_reports_them() {
        let p = project(
            vec![unit(
                "opt",
                &[],
                &["--compilation_mode=opt", "--copt foo"],
                false,
            )],
            EnforcementPolicy::Warn,
        );
        let (flags, msgs) = run(&p, &[label("//a:a")], "opt", &[]).unwrap();
        assert_eq!(flags, ["--compilation_mode=opt", "--copt=foo"]);
        assert_eq!(
            msgs,
            [Message::Info(
                "Applying flags from the config 'opt' defined in //p:PROJECT.scl: [--compilation_mode=opt, --copt=foo] ".into()
            )]
        );
    }

    #[test]
    fn default_config_is_used_without_scl_config_and_errors_when_missing() {
        let p = project(
            vec![
                unit("dbg", &[], &["--compilation_mode=dbg"], true),
                unit("opt", &[], &["--compilation_mode=opt"], false),
            ],
            EnforcementPolicy::Warn,
        );
        let (flags, _) = run(&p, &[label("//a:a")], "", &[]).unwrap();
        assert_eq!(flags, ["--compilation_mode=dbg"]);

        let none = project(
            vec![unit("opt", &[], &["--compilation_mode=opt"], false)],
            EnforcementPolicy::Warn,
        );
        let err = run(&none, &[label("//a:a")], "", &[]).unwrap_err();
        assert!(err.starts_with(
            "This project's builds must set --scl_config because no default config is defined.\n\nThis project supports:\n  --scl_config=opt -> [--compilation_mode=opt]\n"
        ));
        assert!(err.ends_with("\nThis policy is defined in p/PROJECT.scl.\n"));

        let err = run(&none, &[label("//a:a")], "bogus", &[]).unwrap_err();
        assert!(err.starts_with("--scl_config=bogus is not a valid configuration for this project.\nThis project supports:"));
    }

    #[test]
    fn unrecognized_and_unsupported_flags_are_errors() {
        let p = project(
            vec![unit("u", &[], &["--nosuchflag"], false)],
            EnforcementPolicy::Warn,
        );
        assert_eq!(
            run(&p, &[label("//a:a")], "u", &[]).unwrap_err(),
            "Applying config 'u' in //p:PROJECT.scl: unrecognized option: --nosuchflag."
        );
        let p = project(
            vec![unit("u", &[], &["--jobs=4"], false)],
            EnforcementPolicy::Warn,
        );
        assert_eq!(
            run(&p, &[label("//a:a")], "u", &[]).unwrap_err(),
            "Applying config 'u' in //p:PROJECT.scl: project flags don't support non-output affecting option: --jobs."
        );
    }

    #[test]
    fn enforcement_policies_treat_user_flags_differently() {
        let units = || vec![unit("u", &[], &["--compilation_mode=opt"], false)];
        let user = [("--compilation_mode=dbg", ""), ("--define=a=b", "")];
        let warn = run(
            &project(units(), EnforcementPolicy::Warn),
            &[label("//a:a")],
            "u",
            &user,
        )
        .unwrap();
        assert!(
            matches!(&warn.1[0], Message::Warn(m) if m.contains("'--compilation_mode=dbg', '--define=a=b'"))
        );
        let compat = run(
            &project(units(), EnforcementPolicy::Compatible),
            &[label("//a:a")],
            "u",
            &user,
        )
        .unwrap_err();
        assert!(
            compat.contains("does not allow conflicting flags")
                && compat.contains("'--compilation_mode=dbg'")
        );
        let strict = run(
            &project(units(), EnforcementPolicy::Strict),
            &[label("//a:a")],
            "u",
            &user,
        )
        .unwrap_err();
        assert!(strict.contains("does not allow output-affecting flags"));
        // Compatible only warns when nothing conflicts by name.
        let ok = run(
            &project(units(), EnforcementPolicy::Compatible),
            &[label("//a:a")],
            "u",
            &[("--define=a=b", "")],
        )
        .unwrap();
        assert!(matches!(&ok.1[0], Message::Warn(_)));
    }

    #[test]
    fn negated_and_no_prefixed_flags_are_handled() {
        // `--nostamp` is a negation of a build option; names containing `no` stay intact.
        let p = project(
            vec![unit("u", &[], &["--nostamp", "--define=a=b"], false)],
            EnforcementPolicy::Strict,
        );
        let err = run(&p, &[label("//a:a")], "u", &[("--stamp=false", "")]).unwrap_err();
        assert!(
            err.contains("does not allow output-affecting flags"),
            "{err}"
        );
        let (flags, _) = run(&p, &[label("//a:a")], "u", &[]).unwrap();
        assert_eq!(flags, ["--nostamp", "--define=a=b"]);
    }

    #[test]
    fn user_starlark_flags_are_enforced() {
        let p = project(
            vec![unit("u", &[], &["--compilation_mode=opt"], false)],
            EnforcementPolicy::Strict,
        );
        let err = run(&p, &[label("//a:a")], "u", &[("--//pkg:flag=x", "")]).unwrap_err();
        assert!(err.contains("'--//pkg:flag=x'"), "{err}");
    }

    #[test]
    fn equivalent_starlark_spellings_match() {
        let p = project(
            vec![unit(
                "u",
                &[],
                &["--//pkg:flag=true", "--no//pkg:other"],
                false,
            )],
            EnforcementPolicy::Compatible,
        );
        // Same setting spelled differently is not an extra flag.
        let (_, msgs) = run(
            &p,
            &[label("//a:a")],
            "u",
            &[("--//pkg:flag", ""), ("--//pkg:other=false", "")],
        )
        .unwrap();
        assert!(
            !msgs.iter().any(|m| matches!(m, Message::Warn(_))),
            "{msgs:?}"
        );
        // A conflicting negation is caught by name.
        let err = run(&p, &[label("//a:a")], "u", &[("--no//pkg:flag", "")]).unwrap_err();
        assert!(err.contains("'--no//pkg:flag'"), "{err}");
    }

    #[test]
    fn starlark_values_fold_only_for_boolean_forms() {
        assert!(same_starlark_setting("--//p:f=true", "--//p:f"));
        assert!(same_starlark_setting("--//p:f=t", "--//p:f"));
        assert!(same_starlark_setting("--no//p:f", "--//p:f=0"));
        // Two explicit values may be strings: `no` and `false` differ.
        assert!(!same_starlark_setting("--//p:f=no", "--//p:f=false"));
        assert!(!same_starlark_setting("--//p:f=a", "--//p:g=a"));
    }

    #[test]
    fn no_prefix_only_negates_valueless_booleans() {
        for bad in ["--nocopt", "--nostamp=false"] {
            let p = project(vec![unit("u", &[], &[bad], false)], EnforcementPolicy::Warn);
            let err = run(&p, &[label("//a:a")], "u", &[]).unwrap_err();
            assert!(err.contains("unrecognized option"), "{bad}: {err}");
        }
    }

    #[test]
    fn config_expanded_user_flag_conflicts_by_option_name() {
        let p = project(
            vec![unit("u", &[], &["--compilation_mode=opt"], false)],
            EnforcementPolicy::Compatible,
        );
        let err = run(
            &p,
            &[label("//a:a")],
            "u",
            &[("--compilation_mode=dbg", "--config=debug")],
        )
        .unwrap_err();
        assert!(err.contains("'--config=debug'"), "{err}");
    }

    #[test]
    fn disabled_enforcement_only_notes_the_ignored_config() {
        let p = project(
            vec![unit("u", &[], &["--stamp"], false)],
            EnforcementPolicy::Warn,
        );
        let build = names(&["stamp"]);
        let (flags, msgs) = compute_flagset(
            &p,
            &FlagSetRequest {
                targets: &[],
                project_file: "//p:PROJECT.scl",
                project_file_path: "p/PROJECT.scl",
                scl_config: "u",
                build_option_names: &build,
                all_option_names: &build,
                boolean_option_names: &build,
                user_options: &BTreeMap::new(),
                enforce: false,
            },
            &|_| Ok((vec![], vec![])),
            &|_| vec![],
        )
        .unwrap();
        assert!(flags.is_empty());
        assert_eq!(
            msgs,
            [Message::Info(
                "Ignoring --scl_config=u because --enforce_project_configs is not set".into()
            )]
        );
    }

    #[test]
    fn config_expansion_requires_global_rc_sources() {
        let p = project(
            vec![unit("u", &[], &["--config=foo"], false)],
            EnforcementPolicy::Warn,
        );
        let build = names(&["stamp"]);
        let run_with = |sources: Vec<String>| {
            compute_flagset(
                &p,
                &FlagSetRequest {
                    targets: &[],
                    project_file: "//p:PROJECT.scl",
                    project_file_path: "p/PROJECT.scl",
                    scl_config: "u",
                    build_option_names: &build,
                    all_option_names: &build,
                    boolean_option_names: &build,
                    user_options: &BTreeMap::new(),
                    enforce: true,
                },
                &|_| Ok((vec!["--stamp".to_string()], sources.clone())),
                &|_| vec![],
            )
        };
        assert_eq!(run_with(vec!["client".into()]).unwrap().0, ["--stamp"]);
        assert!(run_with(vec!["/ws/.bazelrc".into()]).unwrap_err().contains(
            "can't set --config=foo because its definition depends on /ws/.bazelrc which isn't a global rc file."
        ));
    }

    #[test]
    fn conflicting_project_results_are_rejected() {
        let a = vec!["--stamp".to_string()];
        let b = vec!["--nostamp".to_string()];
        assert_eq!(
            merge_project_results(&[a.clone(), a.clone()], "", "", "multi-project build").unwrap(),
            a
        );
        assert_eq!(
            merge_project_results(
                &[a.clone(), b.clone()],
                "x",
                "details",
                "multi-project build"
            )
            .unwrap_err(),
            "--scl_config=x resolves to conflicting flagsets: details"
        );
        assert_eq!(
            merge_project_results(&[a, b], "", "details", "multi-project build").unwrap_err(),
            "Mismatching default configs for a multi-project build. details"
        );
    }
}
