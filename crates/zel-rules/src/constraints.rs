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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use zel_analysis::ConfiguredTarget;
use zel_cmdline::{Label, PackageIdentifier};
use zel_packages::{AttrValue, PackageLoader, RuleInstance, Target};
use zel_starlark::Value;

type EnvironmentMap = BTreeMap<Label, BTreeSet<Label>>;

struct EnvironmentGroup {
    label: Label,
    environments: Vec<Label>,
    defaults: Vec<Label>,
}

fn load_package(
    loader: &Arc<PackageLoader>,
    package: &PackageIdentifier,
) -> Result<zel_packages::Package, String> {
    loader
        .load_package(package)
        .map_err(|error| error.to_string())
}

fn group_for_environment(
    environment: &Label,
    loader: &Arc<PackageLoader>,
) -> Result<Option<EnvironmentGroup>, String> {
    let package = load_package(loader, environment.package_identifier())?;
    for (name, (environments, defaults)) in package.environment_groups {
        if environments.contains(environment) {
            let label = Label::create(package.id, &name).map_err(|error| error.to_string())?;
            return Ok(Some(EnvironmentGroup {
                label,
                environments,
                defaults,
            }));
        }
    }
    Ok(None)
}

fn group_by_label(
    group: &Label,
    loader: &Arc<PackageLoader>,
) -> Result<Option<EnvironmentGroup>, String> {
    let package = load_package(loader, group.package_identifier())?;
    Ok(package
        .environment_groups
        .get(group.name())
        .map(|(environments, defaults)| EnvironmentGroup {
            label: group.clone(),
            environments: environments.clone(),
            defaults: defaults.clone(),
        }))
}

fn fulfills(
    environment: &Label,
    group: &EnvironmentGroup,
    loader: &Arc<PackageLoader>,
    visited: &mut BTreeSet<Label>,
) -> Result<(), String> {
    if !visited.insert(environment.clone()) {
        return Ok(());
    }
    if !group.environments.contains(environment) {
        return Err(format!(
            "{} is not a member of environment group {}",
            environment.canonical_form(),
            group.label.canonical_form()
        ));
    }
    let package = load_package(loader, environment.package_identifier())?;
    let Some(Target::Rule(rule)) = package.targets.get(environment.name()) else {
        return Err(format!(
            "{} is not an environment rule",
            environment.canonical_form()
        ));
    };
    if rule.rule_class != "environment" {
        return Err(format!(
            "{} is not an environment rule",
            environment.canonical_form()
        ));
    }
    if let Some(AttrValue::LabelList(labels)) = rule.extra.attr_values.get("fulfills") {
        for label in labels {
            fulfills(label, group, loader, visited)?;
        }
    }
    Ok(())
}

fn direct_environments(
    labels: &[Label],
    group: &EnvironmentGroup,
    loader: &Arc<PackageLoader>,
) -> Result<BTreeSet<Label>, String> {
    let mut result = BTreeSet::new();
    for label in labels {
        let mut visited = BTreeSet::new();
        fulfills(label, group, loader, &mut visited)?;
        result.insert(label.clone());
    }
    Ok(result)
}

fn fulfillers(
    environment: &Label,
    group: &EnvironmentGroup,
    loader: &Arc<PackageLoader>,
) -> Result<BTreeSet<Label>, String> {
    let mut result = BTreeSet::new();
    for candidate in &group.environments {
        let mut fulfilled = BTreeSet::new();
        fulfills(candidate, group, loader, &mut fulfilled)?;
        if fulfilled.contains(environment) {
            result.insert(candidate.clone());
        }
    }
    Ok(result)
}

fn attr_labels(rule: &RuleInstance, name: &str) -> Vec<Label> {
    match rule.attr_or_default(name) {
        Some(AttrValue::LabelList(labels)) => labels,
        _ => Vec::new(),
    }
}

fn rule_supported_environments(
    rule: &RuleInstance,
    loader: &Arc<PackageLoader>,
) -> Result<EnvironmentMap, String> {
    if rule.rule_class == "environment" {
        let Some(group) = group_for_environment(&rule.label, loader)? else {
            return Ok(EnvironmentMap::new());
        };
        let environments = direct_environments(std::slice::from_ref(&rule.label), &group, loader)?;
        return Ok(BTreeMap::from([(group.label, environments)]));
    }

    let restricted = attr_labels(rule, "restricted_to");
    let compatible = attr_labels(rule, "compatible_with");
    if rule
        .extra
        .attr_values
        .get("restricted_to")
        .is_some_and(|value| value.labels().is_empty())
        && !rule
            .extra
            .pkg_default_attrs
            .iter()
            .any(|name| name == "restricted_to")
    {
        return Err(format!(
            "in restricted_to attribute of {} rule {}: attribute cannot be empty",
            rule.rule_class,
            rule.label.canonical_form()
        ));
    }

    let mut restricted_by_group = BTreeMap::<Label, Vec<Label>>::new();
    for environment in restricted {
        let group = group_for_environment(&environment, loader)?.ok_or_else(|| {
            format!(
                "{} is not in an environment group",
                environment.canonical_form()
            )
        })?;
        restricted_by_group
            .entry(group.label)
            .or_default()
            .push(environment);
    }
    let mut compatible_by_group = BTreeMap::<Label, Vec<Label>>::new();
    for environment in compatible {
        let group = group_for_environment(&environment, loader)?.ok_or_else(|| {
            format!(
                "{} is not in an environment group",
                environment.canonical_form()
            )
        })?;
        compatible_by_group
            .entry(group.label)
            .or_default()
            .push(environment);
    }

    for (group, restricted) in &restricted_by_group {
        if let Some(compatible) = compatible_by_group.get(group) {
            let restriction = &restricted[0];
            let compatibility = &compatible[0];
            let message = if restriction == compatibility {
                format!("{compatibility} cannot appear both here and in restricted_to")
            } else {
                format!(
                    "{compatibility} and {restriction} belong to the same environment group. They should be declared together either here or in restricted_to"
                )
            };
            return Err(format!(
                "in compatible_with attribute of {} rule {}: {message}",
                rule.rule_class,
                rule.label.canonical_form()
            ));
        }
    }

    let mut result = EnvironmentMap::new();
    for (group_label, labels) in restricted_by_group {
        let group = group_by_label(&group_label, loader)?
            .ok_or_else(|| format!("unknown environment group {}", group_label))?;
        result.insert(group_label, direct_environments(&labels, &group, loader)?);
    }
    for (group_label, labels) in compatible_by_group {
        let group = group_by_label(&group_label, loader)?
            .ok_or_else(|| format!("unknown environment group {}", group_label))?;
        let mut supported = direct_environments(&group.defaults, &group, loader)?;
        supported.extend(direct_environments(&labels, &group, loader)?);
        result.insert(group_label, supported);
    }
    Ok(result)
}

fn provider_value(
    static_environments: &EnvironmentMap,
    refined_environments: &EnvironmentMap,
) -> Value {
    // Nearly every target declares no environments: they share one provider instead of each
    // allocating its own empty dicts.
    if static_environments.is_empty() && refined_environments.is_empty() {
        static EMPTY: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
            let none = || zel_analysis::starlark_rule::mk_dict(Vec::new());
            zel_analysis::starlark_rule::provider_instance(
                "SupportedEnvironmentsProvider",
                vec![
                    ("static_environments", none()),
                    ("refined_environments", none()),
                ],
            )
        });
        return EMPTY.clone();
    }
    let to_value = |environments: &EnvironmentMap| {
        let map = environments
            .iter()
            .map(|(group, labels)| {
                (
                    Value::Label(group.clone()),
                    zel_analysis::starlark_rule::mk_list(
                        labels.iter().cloned().map(Value::Label).collect(),
                    ),
                )
            })
            .collect();
        zel_analysis::starlark_rule::mk_dict(map)
    };
    zel_analysis::starlark_rule::provider_instance(
        "SupportedEnvironmentsProvider",
        vec![
            ("static_environments", to_value(static_environments)),
            ("refined_environments", to_value(refined_environments)),
        ],
    )
}

pub(crate) fn attach_supported_environments(
    rule: &RuleInstance,
    target: &mut ConfiguredTarget,
    loader: &Arc<PackageLoader>,
    dependencies: &[(String, Arc<ConfiguredTarget>)],
) -> Result<(), String> {
    if rule.rule_class == "alias"
        && target
            .providers
            .contains_key("SupportedEnvironmentsProvider")
    {
        return Ok(());
    }
    let static_environments = rule_supported_environments(rule, loader)?;
    let refined_environments = if target
        .configuration
        .bool_option("enforce_constraints", true)
    {
        refine_environments(rule, &static_environments, dependencies, loader)?
    } else {
        static_environments.clone()
    };
    target.providers.insert(
        "SupportedEnvironmentsProvider".into(),
        provider_value(&static_environments, &refined_environments),
    );
    Ok(())
}

fn provider_environments(target: &ConfiguredTarget, field_name: &str) -> EnvironmentMap {
    let Some(Value::ProviderInstance { fields, .. }) =
        target.providers.get("SupportedEnvironmentsProvider")
    else {
        return EnvironmentMap::new();
    };
    let Some(Value::Dict(map)) = fields.get(field_name) else {
        return EnvironmentMap::new();
    };
    let mut result = EnvironmentMap::new();
    for (group, environments) in map.lock().unwrap().items() {
        let Value::Label(group) = group else {
            continue;
        };
        let values =
            zel_starlark::eval::builtins::value_to_sequence(&environments).unwrap_or_default();
        let labels = values
            .into_iter()
            .filter_map(|value| match value {
                Value::Label(label) => Some(label),
                _ => None,
            })
            .collect();
        result.insert(group, labels);
    }
    result
}

fn refine_environments(
    rule: &RuleInstance,
    static_environments: &EnvironmentMap,
    dependencies: &[(String, Arc<ConfiguredTarget>)],
    loader: &Arc<PackageLoader>,
) -> Result<EnvironmentMap, String> {
    let mut refined = static_environments.clone();
    let mut removed_groups = BTreeSet::new();
    for (attr_name, dependency) in dependencies {
        if !is_constraint_refinement_attribute(rule, attr_name) {
            continue;
        }
        if matches!(
            dependency.rule_class.as_str(),
            "config_setting"
                | "config_setting_group"
                | "constraint_setting"
                | "constraint_value"
                | "environment"
                | "package_group"
                | "platform"
                | "toolchain"
                | "toolchain_type"
        ) {
            continue;
        }
        let mut dependency_environments = provider_environments(dependency, "refined_environments");
        if dependency_environments.is_empty() {
            dependency_environments = provider_environments(dependency, "static_environments");
        }
        let groups: BTreeSet<Label> = refined
            .keys()
            .chain(dependency_environments.keys())
            .cloned()
            .collect();
        for group_label in groups {
            let group = group_by_label(&group_label, loader)?
                .ok_or_else(|| format!("unknown environment group {}", group_label))?;
            let defaults = direct_environments(&group.defaults, &group, loader)?;
            let current = refined
                .get(&group_label)
                .cloned()
                .unwrap_or_else(|| defaults.clone());
            let dependency_supported = dependency_environments
                .get(&group_label)
                .cloned()
                .unwrap_or(defaults);
            let mut remaining = BTreeSet::new();
            for environment in &current {
                let accepted = dependency_supported.contains(environment)
                    || !dependency_supported.is_disjoint(&fulfillers(environment, &group, loader)?);
                if accepted {
                    remaining.insert(environment.clone());
                } else {
                    removed_groups.insert(group_label.clone());
                }
            }
            refined.insert(group_label, remaining);
        }
    }

    for group_label in removed_groups {
        if refined.get(&group_label).is_some_and(BTreeSet::is_empty) {
            return Err(format!(
                "the current command line flags disqualify all supported environments because of incompatible select() paths in {} rule {} for environment group {}",
                rule.rule_class,
                rule.label.canonical_form(),
                group_label.canonical_form()
            ));
        }
    }
    Ok(refined)
}

fn is_constraint_refinement_attribute(rule: &RuleInstance, name: &str) -> bool {
    if matches!(
        name,
        "compatible_with"
            | "restricted_to"
            | "constraint_values"
            | "constraint_setting"
            | "refines_constraint_value"
            | "parents"
            | "target_settings"
            | "exec_compatible_with"
            | "exec_group_compatible_with"
    ) {
        return false;
    }
    let Some(attribute) = rule
        .extra
        .rule_class
        .as_ref()
        .and_then(|rule_class| rule_class.attr(name))
    else {
        return false;
    };
    if attribute.nodep || attribute.cfg_exec || attribute.cfg_exec_group.is_some() {
        return false;
    }
    if attribute.tool_dep.unwrap_or(false) {
        return false;
    }
    matches!(
        attribute.ty,
        zel_packages::attr::AttrType::Label
            | zel_packages::attr::AttrType::LabelList
            | zel_packages::attr::AttrType::LabelListDict
            | zel_packages::attr::AttrType::LabelKeyedStringDict
            | zel_packages::attr::AttrType::StringKeyedLabelDict
    )
}

fn is_select_only_dependency(rule: &RuleInstance, attr: &str, dependency: &Label) -> bool {
    fn collect(value: &AttrValue, plain: &mut BTreeSet<Label>, selected: &mut BTreeSet<Label>) {
        match value {
            AttrValue::Select(parts) => {
                for part in parts {
                    match part {
                        zel_packages::attr::SelectPart::Plain(value) => {
                            collect(value, plain, selected)
                        }
                        zel_packages::attr::SelectPart::Select { entries, .. } => {
                            for (_, value) in entries {
                                selected.extend(value.labels());
                            }
                        }
                    }
                }
            }
            value => plain.extend(value.labels()),
        }
    }
    let Some(value) = rule.extra.attr_values.get(attr) else {
        return false;
    };
    let mut plain = BTreeSet::new();
    let mut selected = BTreeSet::new();
    collect(value, &mut plain, &mut selected);
    selected.contains(dependency) && !plain.contains(dependency)
}

pub(crate) fn check_dependency(
    consumer: &RuleInstance,
    attr: &str,
    dependency: &ConfiguredTarget,
    loader: &Arc<PackageLoader>,
) -> Result<(), String> {
    if consumer.rule_class == "alias" || dependency.rule_class == "source file" {
        return Ok(());
    }
    let consumer_environments = rule_supported_environments(consumer, loader)?;
    let dependency_environments = provider_environments(dependency, "static_environments");
    let groups: BTreeSet<Label> = consumer_environments
        .keys()
        .chain(dependency_environments.keys())
        .cloned()
        .collect();
    for group_label in groups {
        let group = group_by_label(&group_label, loader)?
            .ok_or_else(|| format!("unknown environment group {}", group_label))?;
        let defaults = direct_environments(&group.defaults, &group, loader)?;
        let supported_by_consumer = consumer_environments.get(&group_label).unwrap_or(&defaults);
        let supported_by_dependency = dependency_environments
            .get(&group_label)
            .unwrap_or(&defaults);
        let mut incompatible = Vec::new();
        for expected in supported_by_consumer {
            if supported_by_dependency.is_disjoint(&fulfillers(expected, &group, loader)?) {
                incompatible.push(expected.clone());
            }
        }
        if !is_select_only_dependency(consumer, attr, &dependency.label) {
            if let Some(environment) = incompatible.first() {
                return Err(format!(
                    "in {attr} attribute of {} rule {}: dependency {} does not support environment {}",
                    consumer.rule_class,
                    consumer.label.canonical_form(),
                    dependency.label.canonical_form(),
                    environment.canonical_form()
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn check_target_environment(
    target: &ConfiguredTarget,
    environments: &[Label],
    loader: &Arc<PackageLoader>,
) -> Result<(), String> {
    if matches!(target.rule_class.as_str(), "source file" | "generated file") {
        return Ok(());
    }
    let mut supported = provider_environments(target, "refined_environments");
    if supported.is_empty() {
        supported = provider_environments(target, "static_environments");
    }
    for environment in environments {
        let group = group_for_environment(environment, loader)?.ok_or_else(|| {
            format!(
                "{} is not in an environment group",
                environment.canonical_form()
            )
        })?;
        let defaults = direct_environments(&group.defaults, &group, loader)?;
        let supported_by_target = supported.get(&group.label).unwrap_or(&defaults);
        if supported_by_target.is_disjoint(&fulfillers(environment, &group, loader)?) {
            return Err(format!(
                "target {} does not support target environment {}",
                target.label.canonical_form(),
                environment.canonical_form()
            ));
        }
    }
    Ok(())
}
