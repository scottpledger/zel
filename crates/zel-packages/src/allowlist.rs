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

//! Port of `AllowlistChecker.java` (rule-class level description of an allowlist check) and the
//! pure lookup/membership parts of `Allowlist.java`.

use crate::pkg_spec::PackageGroupContents;
use zel_cmdline::Label;

/// `AllowlistChecker.LocationCheck`: which rule location is checked against the allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationCheck {
    /// Pass if the rule instance is in the allowlist.
    Instance,
    /// Pass if the rule definition is in the allowlist.
    Definition,
    /// Pass if either the instance or the definition is in the allowlist.
    InstanceOrDefinition,
}

/// `AllowlistChecker`: tracks how an allowlist must be checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowlistChecker {
    /// Allowlist name (the suffix of the `$allowlist_<name>` / `$whitelist_<name>` attribute).
    pub allowlist_attr: String,
    /// Error message to print if the allowlist check fails.
    pub error_message: String,
    pub location_check: LocationCheck,
    /// If set, the allowlist is only checked when this attribute is explicitly set.
    pub attribute_set_trigger: Option<String>,
}

impl AllowlistChecker {
    pub fn new(
        allowlist_attr: impl Into<String>,
        error_message: impl Into<String>,
        location_check: LocationCheck,
    ) -> Self {
        Self {
            allowlist_attr: allowlist_attr.into(),
            error_message: error_message.into(),
            location_check,
            attribute_set_trigger: None,
        }
    }

    pub fn with_attribute_set_trigger(mut self, attr: impl Into<String>) -> Self {
        self.attribute_set_trigger = Some(attr.into());
        self
    }

    /// The check performed by `RuleConfiguredTargetBuilder` for one checker: `Ok(())` when the
    /// trigger attribute is unset or the relevant location is in the allowlist, otherwise
    /// `Err(error_message)`.
    ///
    /// `attr_is_set(name)` tells whether an attribute was explicitly set on the rule instance;
    /// `groups` is the allowlist's package specifications; `instance` is the rule's label and
    /// `definition` the label of the `.bzl` file defining the rule class.
    pub fn check(
        &self,
        attr_is_set: &dyn Fn(&str) -> bool,
        groups: &[PackageGroupContents],
        instance: &Label,
        definition: &Label,
    ) -> Result<(), String> {
        if let Some(trigger) = &self.attribute_set_trigger {
            if !attr_is_set(trigger) {
                return Ok(());
            }
        }
        let ok = match self.location_check {
            LocationCheck::Instance => is_available_for(groups, instance),
            LocationCheck::Definition => is_available_for(groups, definition),
            LocationCheck::InstanceOrDefinition => {
                is_available_for(groups, instance) || is_available_for(groups, definition)
            }
        };
        if ok {
            Ok(())
        } else {
            Err(self.error_message.clone())
        }
    }
}

/// `FunctionSplitTransitionAllowlist.NAME` and the error message of its checker.
pub const FUNCTION_TRANSITION_ALLOWLIST_NAME: &str = "function_transition";
pub const FUNCTION_TRANSITION_ERROR: &str = "Non-allowlisted use of Starlark transition";
/// `FunctionSplitTransitionAllowlist.LABEL_STR`.
pub const FUNCTION_TRANSITION_ALLOWLIST_LABEL: &str =
    "//tools/allowlists/function_transition_allowlist";

/// `FUNCTION_TRANSITION_ALLOWLIST_CHECKER`, added to a rule class that uses a Starlark-defined
/// transition unless it is defined in `@_builtins`.
pub fn function_transition_checkers(
    uses_starlark_transition: bool,
    defined_in_builtins: bool,
) -> Vec<AllowlistChecker> {
    if uses_starlark_transition && !defined_in_builtins {
        vec![AllowlistChecker::new(
            FUNCTION_TRANSITION_ALLOWLIST_NAME,
            FUNCTION_TRANSITION_ERROR,
            LocationCheck::InstanceOrDefinition,
        )]
    } else {
        Vec::new()
    }
}

/// Checkers of `StarlarkRuleClassFunctions.createRule` for the rule extension API
/// (`initializer`, `subrules` and `parent`), added only without
/// `--experimental_rule_extension_api` and outside the `@_builtins` repository.
pub fn rule_extension_checkers(
    rule_extension_api: bool,
    defined_in_builtins: bool,
    has_initializer: bool,
    has_subrules: bool,
    has_parent: bool,
) -> Vec<AllowlistChecker> {
    let mut out = Vec::new();
    if rule_extension_api || defined_in_builtins {
        return out;
    }
    let mut add = |name: &str, msg: &str| {
        out.push(AllowlistChecker::new(name, msg, LocationCheck::Definition));
    };
    if has_parent {
        add(
            "extend_rule_api",
            "Non-allowlisted attempt to use extend rule APIs.",
        );
    }
    if has_initializer {
        add("initializer", "Non-allowlisted attempt to use initializer.");
    }
    if has_subrules {
        add("subrules", "Non-allowlisted attempt to use subrules.");
    }
    out
}

/// The default `$allowlist_<name>` label (relative to `@bazel_tools`) of the rule extension
/// checkers, as set up in `createRule`.
pub fn rule_extension_allowlist_label(name: &str) -> Option<&'static str> {
    match name {
        "extend_rule_api" => {
            Some("//tools/allowlists/extend_rule_allowlist:extend_rule_api_allowlist")
        }
        "initializer" => Some("//tools/allowlists/initializer_allowlist"),
        "subrules" => Some("//tools/allowlists/subrules_allowlist"),
        _ => None,
    }
}

/// `Allowlist.getAttributeNameFromAllowlistName`: the attribute names an allowlist may be
/// declared under, in lookup order.
pub fn allowlist_attr_names(allowlist_name: &str) -> [String; 2] {
    [
        format!("$whitelist_{allowlist_name}"),
        format!("$allowlist_{allowlist_name}"),
    ]
}

/// `Allowlist.hasAllowlist` / `fetchPackageSpecificationProviderOrNull`: the first of the
/// allowlist's attribute names that the rule defines.
pub fn find_allowlist_attr(
    allowlist_name: &str,
    is_attr_defined: &dyn Fn(&str) -> bool,
) -> Option<String> {
    allowlist_attr_names(allowlist_name)
        .into_iter()
        .find(|n| is_attr_defined(n))
}

/// `Allowlist.isAvailableFor`: whether `label`'s package is contained in the allowlist.
pub fn is_available_for(groups: &[PackageGroupContents], label: &Label) -> bool {
    PackageGroupContents::contains_groups(groups, label.package_identifier())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pkg_spec::PackageSpec;
    use zel_cmdline::{RepositoryMapping, RepositoryName};

    fn label(s: &str) -> Label {
        Label::parse_canonical(s).unwrap()
    }

    fn groups(specs: &[&str]) -> Vec<PackageGroupContents> {
        let specs = specs
            .iter()
            .map(|s| {
                PackageSpec::parse(&RepositoryMapping::default(), &RepositoryName::main(), s)
                    .unwrap()
            })
            .collect();
        vec![PackageGroupContents::from_specs(specs)]
    }

    #[test]
    fn attr_names_prefer_whitelist() {
        assert_eq!(
            allowlist_attr_names("x"),
            ["$whitelist_x".to_string(), "$allowlist_x".to_string()]
        );
        assert_eq!(
            find_allowlist_attr("x", &|n| n == "$allowlist_x").as_deref(),
            Some("$allowlist_x")
        );
        assert_eq!(
            find_allowlist_attr("x", &|n| n.ends_with("_x")).as_deref(),
            Some("$whitelist_x")
        );
        assert_eq!(find_allowlist_attr("x", &|_| false), None);
    }

    #[test]
    fn location_checks() {
        let g = groups(&["//allowed/..."]);
        let inst_ok = label("//allowed/a:t");
        let inst_bad = label("//other:t");
        let def_ok = label("//allowed/rules:defs.bzl");
        let def_bad = label("//rules:defs.bzl");
        let set = |_: &str| true;
        let mk = |lc| AllowlistChecker::new("x", "denied", lc);
        assert!(mk(LocationCheck::Instance)
            .check(&set, &g, &inst_ok, &def_bad)
            .is_ok());
        assert!(mk(LocationCheck::Instance)
            .check(&set, &g, &inst_bad, &def_ok)
            .is_err());
        assert!(mk(LocationCheck::Definition)
            .check(&set, &g, &inst_bad, &def_ok)
            .is_ok());
        assert!(mk(LocationCheck::Definition)
            .check(&set, &g, &inst_ok, &def_bad)
            .is_err());
        let both = mk(LocationCheck::InstanceOrDefinition);
        assert!(both.check(&set, &g, &inst_ok, &def_bad).is_ok());
        assert!(both.check(&set, &g, &inst_bad, &def_ok).is_ok());
        assert_eq!(
            both.check(&set, &g, &inst_bad, &def_bad),
            Err("denied".into())
        );
    }

    #[test]
    fn trigger_attribute_skips_check() {
        let g = groups(&["//allowed/..."]);
        let c = AllowlistChecker::new("x", "denied", LocationCheck::Instance)
            .with_attribute_set_trigger("feature");
        let bad = label("//other:t");
        assert!(c.check(&|_| false, &g, &bad, &bad).is_ok());
        assert!(c.check(&|a| a == "feature", &g, &bad, &bad).is_err());
    }
}
