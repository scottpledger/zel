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

//! Reads `PROJECT.scl` files (`Project.getProjectFiles`, `ProjectFunction`) and drives the
//! `--scl_config` flagset resolution in [`crate::project_flags`].

use std::collections::BTreeMap;
use std::sync::Arc;

use zel_cmdline::{Label, PackageIdentifier};
use zel_packages::PackageLoader;
use zel_starlark::Value;

use crate::project_flags::{
    compute_flagset, merge_project_results, BuildableUnit, ConfigExpander, EnforcementPolicy,
    FlagSetRequest, Message, ProjectConfigs,
};
use crate::resolver::ProjectInput;

/// `Project.getProjectFile`: the innermost `PROJECT.scl` at or above `pkg`, skipping directories
/// that are not packages.
pub fn find_project_file(
    loader: &Arc<PackageLoader>,
    pkg: &PackageIdentifier,
) -> Result<Option<Label>, String> {
    let lookup = &loader.config().lookup;
    // A repository that is not materialized yet (it is fetched during loading) has no project
    // file we can read; its targets are not subject to project flags.
    let Some(root) = lookup.resolver.repo_root(pkg.repository()) else {
        return Ok(None);
    };
    let mut dir = Some(pkg.package_fragment().clone());
    while let Some(path) = dir {
        let package_dir = root.get_relative(&path);
        let mut has_build = false;
        for name in ["BUILD.bazel", "BUILD"] {
            // A pattern may name something that is not a directory (`--compile_one_dependency`
            // takes file paths); such a path is simply not a package. Other errors surface.
            match ProjectInput::read(lookup.fs.as_ref(), &package_dir.get_relative_str(name)) {
                Ok(ProjectInput::File(_)) => has_build = true,
                Ok(_) => {}
                Err(e) if e.contains("Not a directory") || e.contains("os error 20") => {}
                Err(e) => return Err(e),
            }
        }
        if has_build {
            let file = package_dir.get_relative_str("PROJECT.scl");
            match ProjectInput::read(lookup.fs.as_ref(), &file)? {
                ProjectInput::File(_) => {
                    let p = PackageIdentifier::create(pkg.repository().clone(), path.clone())
                        .map_err(|e| e.to_string())?;
                    return Ok(Some(
                        Label::create(p, "PROJECT.scl").map_err(|e| e.to_string())?,
                    ));
                }
                ProjectInput::Other => return Err(format!("{file} is not a file")),
                ProjectInput::Missing => {}
            }
        }
        dir = path.parent_directory();
    }
    Ok(None)
}

fn string_list(v: Option<&Value>, what: &str) -> Result<Vec<String>, String> {
    match v {
        None | Some(Value::None) => Ok(Vec::new()),
        Some(Value::List(l)) => l
            .lock()
            .unwrap()
            .elements
            .iter()
            .map(|e| {
                e.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{what} must be a list of strings"))
            })
            .collect(),
        Some(_) => Err(format!("{what} must be a list of strings")),
    }
}

fn parse_enforcement(v: Option<&Value>, file: &str) -> Result<EnforcementPolicy, String> {
    match v {
        None | Some(Value::None) => Ok(EnforcementPolicy::default()),
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| format!("enforcement_policy must be a string in {file}"))?
                .to_lowercase();
            EnforcementPolicy::parse(&s).map_err(|e| format!("{e} in {file}"))
        }
    }
}

/// `ProjectFunction`: parses the `project` value into [`ProjectConfigs`], following `actual`
/// aliases. Returns the label of the file that holds the definition.
pub fn load_project_configs(
    loader: &Arc<PackageLoader>,
    start: &Label,
) -> Result<(Label, ProjectConfigs), String> {
    let mut label = start.clone();
    let mut seen = std::collections::BTreeSet::new();
    loop {
        if !seen.insert(label.clone()) {
            return Err(format!(
                "PROJECT.scl alias cycle at {}",
                label.canonical_form()
            ));
        }
        let file = label.canonical_form();
        let project = loader.load_bzl_export(&label, "project")?;
        match &project {
            Value::Dict(d) => {
                let items = d.lock().unwrap().items();
                let get = |k: &str| {
                    items
                        .iter()
                        .find(|(key, _)| key.as_str() == Some(k))
                        .map(|(_, v)| v)
                };
                if let Some(actual) = get("actual") {
                    let raw = actual
                        .as_str()
                        .ok_or_else(|| format!("{file}: project actual must be a string"))?;
                    let mapping = loader.config().lookup.resolver.mapping(label.repository());
                    label = Label::parse_with_package_context(
                        raw,
                        label.package_identifier(),
                        &mapping,
                    )
                    .map_err(|e| e.to_string())?;
                    continue;
                }
                let mut units = Vec::new();
                let default_config = match get("default_config") {
                    None | Some(Value::None) => None,
                    Some(v) => Some(v.as_str().map(str::to_string).ok_or(
                        "default_config must be a string matching a configs variable definition",
                    )?),
                };
                let mut found_default = default_config.is_none();
                if !matches!(
                    get("configs"),
                    None | Some(Value::None) | Some(Value::Dict(_))
                ) {
                    return Err(format!("{file}: configs must be a dictionary"));
                }
                if let Some(Value::Dict(configs)) = get("configs") {
                    for (name, flags) in configs.lock().unwrap().items() {
                        let name = name
                            .as_str()
                            .ok_or_else(|| format!("{file}: configs keys must be strings"))?
                            .to_string();
                        let is_default = default_config.as_deref() == Some(name.as_str());
                        found_default |= is_default;
                        units.push(
                            BuildableUnit::create(
                                &name,
                                &[],
                                &name,
                                string_list(Some(&flags), "configs values")?,
                                is_default,
                            )
                            .map_err(|e| format!("{file}: {e}"))?,
                        );
                    }
                }
                if !found_default {
                    return Err(
                        "default_config must be a string matching a configs variable definition"
                            .into(),
                    );
                }
                return Ok((
                    label.clone(),
                    ProjectConfigs {
                        enforcement_policy: parse_enforcement(get("enforcement_policy"), &file)?,
                        buildable_units: units,
                        always_allowed_configs: string_list(
                            get("always_allowed_configs"),
                            "always_allowed_configs",
                        )?,
                    },
                ));
            }
            Value::Struct(s) => {
                let mut units = Vec::new();
                let mut names = std::collections::BTreeSet::new();
                if !matches!(
                    s.fields.get("buildable_units"),
                    None | Some(Value::None) | Some(Value::List(_))
                ) {
                    return Err(format!("{file}: buildable_units must be a list"));
                }
                if let Some(Value::List(l)) = s.fields.get("buildable_units") {
                    for u in &l.lock().unwrap().elements {
                        let Value::Struct(u) = u else {
                            return Err(format!(
                                "{file}: buildable_units entries must be structured objects"
                            ));
                        };
                        let name = u
                            .fields
                            .get("name")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| format!("{file}: buildable_unit names must be strings"))?
                            .to_string();
                        if !names.insert(name.clone()) {
                            return Err(format!(
                                "buildable_unit name='{name}' is repeated. Buildable units must have unique names."
                            ));
                        }
                        let description = match u.fields.get("description") {
                            Some(v) if !matches!(v, Value::None) => {
                                v.as_str().map(str::to_string).ok_or_else(|| {
                                    format!("{file}: invalid buildable_unit metadata")
                                })?
                            }
                            _ => name.clone(),
                        };
                        let is_default = match u.fields.get("is_default") {
                            Some(Value::Bool(b)) => *b,
                            None | Some(Value::None) => false,
                            Some(_) => {
                                return Err(format!("{file}: invalid buildable_unit metadata"))
                            }
                        };
                        units.push(
                            BuildableUnit::create(
                                &name,
                                &string_list(u.fields.get("target_patterns"), "target_patterns")?,
                                &description,
                                string_list(u.fields.get("flags"), "flags")?,
                                is_default,
                            )
                            .map_err(|e| format!("{file}: {e}"))?,
                        );
                    }
                }
                return Ok((
                    label.clone(),
                    ProjectConfigs {
                        enforcement_policy: parse_enforcement(
                            s.fields.get("enforcement_policy"),
                            &file,
                        )?,
                        buildable_units: units,
                        always_allowed_configs: string_list(
                            s.fields.get("always_allowed_configs"),
                            "always_allowed_configs",
                        )?,
                    },
                ));
            }
            _ => {
                return Err(format!(
                    "{file}: project must be a dictionary or structured object"
                ))
            }
        }
    }
}

/// Everything about the command that flag resolution needs.
pub struct ProjectFlagsInput<'a> {
    pub targets: &'a [Label],
    pub scl_config: &'a str,
    pub enforce: bool,
    pub build_option_names: &'a std::collections::BTreeSet<String>,
    pub all_option_names: &'a std::collections::BTreeSet<String>,
    pub boolean_option_names: &'a std::collections::BTreeSet<String>,
    pub user_options: &'a BTreeMap<String, String>,
    pub build_type: &'a str,
    pub expand_config: &'a ConfigExpander<'a>,
    pub validate_starlark_flags: &'a dyn Fn(&[String]) -> Vec<String>,
}

/// `Project.applySclConfig`: the flags every project that the targets belong to agrees on.
pub fn compute_project_flags(
    loader: &Arc<PackageLoader>,
    input: &ProjectFlagsInput<'_>,
) -> Result<(Vec<String>, Vec<Message>), String> {
    // Targets without a project file contribute nothing; the others are grouped by the file
    // that defines their configs, after `actual` aliases are followed.
    let mut by_project: BTreeMap<Label, (Label, ProjectConfigs, Vec<&Label>)> = BTreeMap::new();
    let mut loaded: BTreeMap<Label, (Label, ProjectConfigs)> = BTreeMap::new();
    for t in input.targets {
        let Some(found) = find_project_file(loader, t.package_identifier())? else {
            continue;
        };
        if !loaded.contains_key(&found) {
            let r = load_project_configs(loader, &found)
                .map_err(|e| format!("Cannot parse options: {e}"))?;
            loaded.insert(found.clone(), r);
        }
        let (actual, configs) = loaded[&found].clone();
        by_project
            .entry(actual.clone())
            .or_insert_with(|| (found.clone(), configs, Vec::new()))
            .2
            .push(t);
    }
    if by_project.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    if by_project.len() > 1 {
        let mut msg = String::from("Targets have different project settings:");
        let mut lines = by_project
            .iter()
            .flat_map(|(p, (_, _, ts))| {
                ts.iter()
                    .map(move |t| format!("\n  - {} -> {}", t.canonical_form(), p.canonical_form()))
            })
            .collect::<Vec<_>>();
        let extra = lines.len().saturating_sub(5);
        lines.truncate(5);
        msg += &lines.concat();
        if extra > 0 {
            msg += &format!("\n  (...and {extra} more)");
        }
        return Err(format!("Cannot parse options: {msg}"));
    }
    let (actual, (project, configs, targets)) = by_project.into_iter().next().unwrap();
    let mut messages = vec![Message::Info(format!(
        "Reading project settings from {}.",
        project.canonical_form()
    ))];
    let targets: Vec<Label> = targets.into_iter().cloned().collect();
    let root = loader
        .config()
        .lookup
        .resolver
        .repo_root(actual.repository())
        .map(|r| {
            r.get_relative(actual.package_identifier().package_fragment())
                .get_relative_str(actual.name())
                .to_string()
        })
        .unwrap_or_default();
    let (flags, more) = compute_flagset(
        &configs,
        &FlagSetRequest {
            targets: &targets,
            project_file: &actual.canonical_form(),
            project_file_path: &root,
            scl_config: input.scl_config,
            build_option_names: input.build_option_names,
            all_option_names: input.all_option_names,
            boolean_option_names: input.boolean_option_names,
            user_options: input.user_options,
            enforce: input.enforce,
        },
        input.expand_config,
        input.validate_starlark_flags,
    )
    .map_err(|e| format!("Cannot parse options: {e}"))?;
    messages.extend(more);
    // A single project yields a single flagset; the reduction guards future multi-project use.
    let flags = merge_project_results(&[flags], input.scl_config, "", input.build_type)?;
    Ok((flags, messages))
}
