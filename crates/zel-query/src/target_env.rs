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

//! The unconfigured-target query environment (`SkyQueryEnvironment` + `BlazeTargetAccessor`):
//! lazily loads packages through a [`PatternResolver`], exposes attribute values, dependency
//! edges (with `--[no]implicit_deps` / `--[no]tool_deps` filtering), visibility, BUILD/load
//! files, siblings and test-suite expansion.

use crate::engine::{Diag, Node, NodeSet, QueryEnv, QueryError};
use crate::parse::{self, Arg, Expr, FuncSpec};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use zel_cmdline::{Label, PackageIdentifier, RepositoryName};
use zel_packages::attr::{AttrType, AttrValue, SelectPart};
use zel_packages::pkg_spec::{PackageGroupContents, PackageSpec};
use zel_packages::{Package, PatternResolver, RuleInstance, Target};
use zel_vfs::PathFragment;

/// Dependency-edge related options shared by all query flavours.
#[derive(Debug, Clone)]
pub struct QueryOpts {
    pub keep_going: bool,
    pub implicit_deps: bool,
    pub tool_deps: bool,
    pub include_aspects: bool,
    pub strict_test_suite: bool,
    pub universe_scope: Vec<String>,
    pub infer_universe_scope: bool,
    pub package_group_includes_double_slash: bool,
    pub nodep_deps: bool,
    pub aspect_deps: String,
    /// Whether `SkyQueryEnvironment` semantics apply: unordered/streamed output together with a
    /// (constant or inferred) universe scope. Enables `allrdeps`/`rbuildfiles` and strict scope.
    pub sky: bool,
    /// `--experimental_graphless_query` (`TriState`).
    pub graphless_query: GraphlessQuery,
}

/// `--experimental_graphless_query` (Bazel `TriState`): force graphless evaluation, forbid it, or
/// choose automatically from the output format and order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GraphlessQuery {
    #[default]
    Auto,
    Yes,
    No,
}

impl Default for QueryOpts {
    fn default() -> Self {
        QueryOpts {
            keep_going: false,
            implicit_deps: true,
            tool_deps: true,
            include_aspects: true,
            strict_test_suite: false,
            universe_scope: Vec::new(),
            infer_universe_scope: false,
            package_group_includes_double_slash: true,
            nodep_deps: true,
            aspect_deps: "conservative".into(),
            sky: false,
            graphless_query: GraphlessQuery::Auto,
        }
    }
}

/// A loaded target together with its package.
#[derive(Debug, Clone)]
pub struct TInfo {
    pub target: Target,
    pub pkg: Arc<Package>,
}

/// Bazel-style attribute discriminator numbers (`Build.Attribute.Discriminator`).
pub mod disc {
    pub const INTEGER: i32 = 1;
    pub const STRING: i32 = 2;
    pub const LABEL: i32 = 3;
    pub const OUTPUT: i32 = 4;
    pub const STRING_LIST: i32 = 5;
    pub const LABEL_LIST: i32 = 6;
    pub const OUTPUT_LIST: i32 = 7;
    pub const DISTRIBUTION_SET: i32 = 8;
    pub const LICENSE: i32 = 9;
    pub const STRING_DICT: i32 = 10;
    pub const STRING_LIST_DICT: i32 = 13;
    pub const BOOLEAN: i32 = 14;
    pub const TRISTATE: i32 = 15;
    pub const INTEGER_LIST: i32 = 16;
    pub const LABEL_DICT_UNARY: i32 = 19;
    pub const SELECTOR_LIST: i32 = 20;
    pub const LABEL_KEYED_STRING_DICT: i32 = 21;

    /// The discriminator number for a `Build.Attribute.Discriminator` name.
    pub fn from_name(n: &str) -> Option<i32> {
        (1..=21).find(|d| name(*d) == n)
    }

    pub fn name(d: i32) -> &'static str {
        match d {
            1 => "INTEGER",
            2 => "STRING",
            3 => "LABEL",
            4 => "OUTPUT",
            5 => "STRING_LIST",
            6 => "LABEL_LIST",
            7 => "OUTPUT_LIST",
            8 => "DISTRIBUTION_SET",
            9 => "LICENSE",
            10 => "STRING_DICT",
            11 => "FILESET_ENTRY_LIST",
            12 => "LABEL_LIST_DICT",
            13 => "STRING_LIST_DICT",
            14 => "BOOLEAN",
            15 => "TRISTATE",
            16 => "INTEGER_LIST",
            18 => "UNKNOWN",
            19 => "LABEL_DICT_UNARY",
            20 => "SELECTOR_LIST",
            21 => "LABEL_KEYED_STRING_DICT",
            _ => "UNKNOWN",
        }
    }
}

/// One attribute of a rule as `Rule.getAttributes()` exposes it.
#[derive(Debug, Clone)]
pub struct AttrEntry {
    pub name: String,
    pub ty: AttrType,
    pub value: AttrValue,
    pub explicit: bool,
    pub nodep: bool,
    pub tool: bool,
    pub configurable: bool,
    pub disc: i32,
    /// A string attribute whose default is `null` (not set and no default value).
    pub null_default: bool,
    /// Whether the proto `nodep` field is serialized for this attribute (`AttributeFormatter`).
    pub nodep_set: bool,
}

/// Order of the attributes every rule class inherits from `BaseRuleClasses` (after `name`).
const COMMON_ORDER: &[&str] = &[
    "visibility",
    "deprecation",
    "tags",
    "generator_name",
    "generator_function",
    "generator_location",
    "testonly",
    "features",
    "compatible_with",
    "restricted_to",
    "licenses",
    "distribs",
    "target_compatible_with",
    "toolchains",
    "exec_compatible_with",
    "exec_properties",
    "aspect_hints",
    "package_metadata",
];

/// Declaration order of the own attributes of common native rule classes (`RuleClass.Builder`
/// order in Bazel's rule definitions).
fn native_attr_order(rule_class: &str) -> &'static [&'static str] {
    match rule_class {
        "genrule" => &[
            "srcs",
            "outs",
            "cmd",
            "cmd_bash",
            "cmd_ps",
            "cmd_bat",
            "tools",
            "exec_tools",
            "executable",
            "local",
            "message",
            "output_licenses",
            "output_to_bindir",
            "stamp",
        ],
        "filegroup" => &["srcs", "data", "output_group", "path"],
        "alias" => &["actual"],
        "test_suite" => &["tests"],
        "config_setting" => &[
            "values",
            "define_values",
            "flag_values",
            "constraint_values",
        ],
        "cc_library" => &[
            "srcs",
            "hdrs",
            "textual_hdrs",
            "deps",
            "data",
            "copts",
            "defines",
            "includes",
            "linkopts",
            "alwayslink",
        ],
        "cc_binary" => &[
            "srcs",
            "deps",
            "data",
            "copts",
            "defines",
            "includes",
            "linkopts",
            "linkstatic",
        ],
        "cc_test" => &[
            "srcs",
            "deps",
            "data",
            "copts",
            "defines",
            "includes",
            "linkopts",
            "linkstatic",
            "args",
            "env",
        ],
        "java_library" => &[
            "srcs",
            "deps",
            "data",
            "resources",
            "exports",
            "runtime_deps",
            "javacopts",
        ],
        "java_binary" => &[
            "srcs",
            "deps",
            "data",
            "main_class",
            "resources",
            "runtime_deps",
            "jvm_flags",
            "args",
        ],
        "java_test" => &[
            "srcs",
            "deps",
            "data",
            "test_class",
            "resources",
            "runtime_deps",
            "jvm_flags",
            "args",
        ],
        "py_library" => &["srcs", "deps", "data", "imports"],
        "py_binary" => &["srcs", "deps", "data", "main", "imports", "args"],
        "py_test" => &["srcs", "deps", "data", "main", "imports", "args"],
        "proto_library" => &["srcs", "deps", "strip_import_prefix", "import_prefix"],
        _ => &[],
    }
}

fn disc_for(_name: &str, ty: AttrType) -> i32 {
    match ty {
        AttrType::Int => disc::INTEGER,
        AttrType::String => disc::STRING,
        AttrType::Label => disc::LABEL,
        AttrType::Output => disc::OUTPUT,
        AttrType::StringList => disc::STRING_LIST,
        AttrType::LabelList => disc::LABEL_LIST,
        AttrType::OutputList => disc::OUTPUT_LIST,
        AttrType::StringDict => disc::STRING_DICT,
        AttrType::StringListDict => disc::STRING_LIST_DICT,
        AttrType::Bool => disc::BOOLEAN,
        AttrType::Tristate => disc::TRISTATE,
        AttrType::IntList => disc::INTEGER_LIST,
        AttrType::StringKeyedLabelDict => disc::LABEL_DICT_UNARY,
        AttrType::LabelKeyedStringDict => disc::LABEL_KEYED_STRING_DICT,
        AttrType::LabelListDict => 12,
    }
}

fn type_of_value(v: &AttrValue) -> AttrType {
    match v {
        AttrValue::Unset => AttrType::StringList,
        AttrValue::Int(_) | AttrValue::BigInt(_) => AttrType::Int,
        AttrValue::Str(_) => AttrType::String,
        AttrValue::Bool(_) => AttrType::Bool,
        AttrValue::Tristate(_) => AttrType::Tristate,
        AttrValue::StrList(_) => AttrType::StringList,
        AttrValue::IntList(_) => AttrType::IntList,
        AttrValue::StrDict(_) => AttrType::StringDict,
        AttrValue::StrListDict(_) => AttrType::StringListDict,
        AttrValue::Label(_) => AttrType::Label,
        AttrValue::LabelList(_) => AttrType::LabelList,
        AttrValue::LabelKeyedStrDict(_) => AttrType::LabelKeyedStringDict,
        AttrValue::StrKeyedLabelDict(_) => AttrType::StringKeyedLabelDict,
        AttrValue::LabelListDict(_) => AttrType::LabelListDict,
        AttrValue::Output(_) => AttrType::Output,
        AttrValue::OutputList(_) => AttrType::OutputList,
        AttrValue::Select(parts) => parts
            .iter()
            .find_map(|p| match p {
                SelectPart::Plain(v) => Some(type_of_value(v)),
                SelectPart::Select { entries, .. } => entries
                    .iter()
                    .find(|(_, v)| !matches!(v, AttrValue::Unset))
                    .map(|(_, v)| type_of_value(v)),
            })
            .unwrap_or(AttrType::StringList),
    }
}

/// The attribute list of a rule in Bazel order: `name`, the common attributes, then the rule
/// class' own attributes, then (for open rule classes) attributes outside the schema.
pub fn rule_attributes(rule: &RuleInstance) -> Vec<AttrEntry> {
    let rc = rule.extra.rule_class.as_ref();
    let mut names: Vec<String> = vec!["name".to_string()];
    let schema_has = |n: &str| {
        rc.map(|rc| rc.attr_or_implicit(n).is_some())
            .unwrap_or(false)
    };
    if let Some(rc) = rc {
        if !rc.attr_order.is_empty() {
            for n in &rc.attr_order {
                if n != "name"
                    && n != "$whitelist_external_network"
                    && !names.contains(n)
                    && (rc.attr_or_implicit(n).is_some() || rule.extra.attr_values.contains_key(n))
                {
                    names.push(n.clone());
                }
            }
        } else {
            for c in COMMON_ORDER {
                if schema_has(c) || rule.extra.attr_values.contains_key(*c) {
                    names.push((*c).to_string());
                }
            }
            for n in native_attr_order(&rc.name) {
                if rc.attrs.contains_key(*n) && !names.contains(&(*n).to_string()) {
                    names.push((*n).to_string());
                }
            }
            for n in rc.attrs.keys() {
                if !names.contains(n) {
                    names.push(n.clone());
                }
            }
        }
    } else {
        for c in COMMON_ORDER {
            if rule.extra.attr_values.contains_key(*c) {
                names.push((*c).to_string());
            }
        }
    }
    for n in rule.extra.attr_values.keys() {
        if !names.contains(n) {
            names.push(n.clone());
        }
    }
    let mut out = Vec::new();
    for n in names {
        let schema = rc.and_then(|rc| rc.attr_or_implicit(&n));
        let (value, explicit) = if n == "name" {
            (AttrValue::Str(rule.label.name().to_string()), true)
        } else if n == "visibility" {
            let v = rule.extra.attr_values.get(&n).cloned().unwrap_or_else(|| {
                if rule.extra.effective_visibility.is_empty() {
                    // Without `default_visibility`, rules are private to their package.
                    let private = Label::parse_canonical("//visibility:private").ok();
                    AttrValue::LabelList(private.into_iter().collect())
                } else {
                    AttrValue::LabelList(rule.extra.effective_visibility.clone())
                }
            });
            (v, rule.extra.visibility_explicit)
        } else if n == "features" && rule.extra.own_features.is_some() {
            (rule.extra.own_features.clone().unwrap(), true)
        } else if rule.extra.pkg_default_attrs.contains(&n) {
            // Populated from `package()`: never *explicitly specified*. `testonly`/`deprecation`/
            // `package_metadata`/`licenses` are computed defaults that evaluate to the package value;
            // `compatible_with`/`restricted_to`/`features` stay at the schema default (the
            // package values live in `PackageArgs`).
            match n.as_str() {
                "testonly" | "deprecation" | "package_metadata" | "licenses" => {
                    (rule.extra.attr_values[&n].clone(), false)
                }
                _ => match schema {
                    Some(a) => (a.default_value(), false),
                    None => continue,
                },
            }
        } else if n == "$config_dependencies" {
            let mut conds: Vec<Label> = Vec::new();
            for v in rule.extra.attr_values.values() {
                if let AttrValue::Select(parts) = v {
                    for p in parts {
                        if let SelectPart::Select { entries, .. } = p {
                            for (k, _) in entries {
                                if k.canonical_form() != "//conditions:default"
                                    && k.canonical_form() != "@@//conditions:default"
                                    && !conds.contains(k)
                                {
                                    conds.push(k.clone());
                                }
                            }
                        }
                    }
                }
            }
            if let Some(AttrValue::LabelList(existing)) =
                rule.extra.attr_values.get("$config_dependencies")
            {
                for l in existing {
                    if !conds.contains(l) {
                        conds.push(l.clone());
                    }
                }
            }
            (AttrValue::LabelList(conds), false)
        } else if let Some(v) = rule.extra.attr_values.get(&n) {
            (v.clone(), true)
        } else if n == "generator_name" && rule.extra.generator_name.is_some() {
            (
                AttrValue::Str(rule.extra.generator_name.clone().unwrap_or_default()),
                true,
            )
        } else if n == "generator_function" && rule.extra.generator_function.is_some() {
            (
                AttrValue::Str(rule.extra.generator_function.clone().unwrap_or_default()),
                true,
            )
        } else if n == "generator_location" && rule.extra.generator_location.is_some() {
            (
                AttrValue::Str(rule.extra.generator_location.clone().unwrap_or_default()),
                true,
            )
        } else if n == "timeout"
            && schema.is_some()
            && rule.extra.attr_values.contains_key("size") | schema.is_some()
        {
            // `timeout` defaults according to `size` (`TestSize.getDefaultTimeout`).
            let size = match rule.extra.attr_values.get("size") {
                Some(AttrValue::Str(s)) => s.clone(),
                _ => match rc
                    .and_then(|rc| rc.attr("size"))
                    .map(zel_packages::Attribute::default_value)
                {
                    Some(AttrValue::Str(s)) => s,
                    _ => "medium".to_string(),
                },
            };
            let d = match size.as_str() {
                "small" => "short",
                "large" => "long",
                "enormous" => "eternal",
                _ => "moderate",
            };
            (AttrValue::Str(d.to_string()), false)
        } else if let Some(src) = schema.and_then(|a| a.rule_based_default.as_ref()) {
            // Late-bound `:alias` of `label_flag`/`label_setting`: query shows the rule-based
            // default, the raw `build_setting_default` label.
            let v = match rule.extra.attr_values.get(src.as_str()) {
                Some(AttrValue::Label(l)) => AttrValue::Label(l.clone()),
                Some(AttrValue::Str(s)) => AttrValue::Label(Label::parse_canonical(s).ok()),
                _ => AttrValue::Label(None),
            };
            (v, false)
        } else if let Some(a) = schema {
            (a.default_value(), false)
        } else {
            continue;
        };
        let ty = schema
            .map(|a| a.ty)
            .unwrap_or_else(|| type_of_value(&value));
        // Generated rule definitions (`rule_defs_gen`) carry Bazel's exact flags; hand-typed
        // classes fall back to the name-based approximation.
        let nodep = match schema {
            Some(a) if a.proto_type.is_some() => a.nodep,
            Some(a) => a.nodep || n == "visibility" || n == "transitive_configs",
            None => matches!(n.as_str(), "visibility" | "transitive_configs"),
        };
        let disc = match schema.and_then(|a| a.proto_type) {
            Some(p) => disc::from_name(p).unwrap_or_else(|| disc_for(&n, ty)),
            None => disc_for(&n, ty),
        };
        let null_default = !explicit
            && ty == AttrType::String
            && !rule.extra.pkg_default_attrs.contains(&n)
            && schema.map(|a| a.default.is_none()).unwrap_or(false);
        let nodep_set = schema.and_then(|a| a.nodep_set).unwrap_or(matches!(
            ty,
            AttrType::String
                | AttrType::Label
                | AttrType::Output
                | AttrType::StringList
                | AttrType::LabelList
                | AttrType::StringKeyedLabelDict
                | AttrType::LabelKeyedStringDict
                | AttrType::OutputList
        ));
        out.push(AttrEntry {
            nodep_set,
            null_default,
            disc,
            configurable: schema.map(|a| a.configurable).unwrap_or(true) && n != "name",
            tool: schema
                .map(|a| a.tool_dep.unwrap_or(a.cfg_exec))
                .unwrap_or(false),
            name: if let Some(rest) = n.strip_prefix('_') {
                if schema.is_some_and(|a| a.late_bound.is_some()) {
                    format!(":{rest}")
                } else {
                    format!("${rest}")
                }
            } else {
                n
            },
            ty,
            value,
            explicit,
            nodep,
        });
    }
    out
}

/// Java `toString` of an attribute value (as `attr()` matches against).
pub fn java_string(v: &AttrValue) -> Option<String> {
    fn list<T: ToString>(l: &[T]) -> String {
        format!(
            "[{}]",
            l.iter()
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
    Some(match v {
        AttrValue::Int(i) => i.to_string(),
        AttrValue::BigInt(i) => i.to_string(),
        AttrValue::Str(s) => s.clone(),
        AttrValue::Bool(b) => if *b { "1" } else { "0" }.to_string(),
        AttrValue::Tristate(t) => match *t {
            t if t < 0 => "-1".to_string(),
            0 => "0".to_string(),
            _ => "1".to_string(),
        },
        AttrValue::StrList(l) => list(l),
        AttrValue::IntList(l) => list(l),
        AttrValue::StrDict(d) => format!(
            "{{{}}}",
            d.iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        AttrValue::StrListDict(d) => format!(
            "{{{}}}",
            d.iter()
                .map(|(k, v)| format!("{k}={}", list(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        AttrValue::Label(l) | AttrValue::Output(l) => l.as_ref()?.to_string(),
        AttrValue::LabelList(l) | AttrValue::OutputList(l) => list(l),
        AttrValue::LabelKeyedStrDict(d) => format!(
            "{{{}}}",
            d.iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        AttrValue::StrKeyedLabelDict(d) => format!(
            "{{{}}}",
            d.iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        AttrValue::LabelListDict(d) => format!(
            "{{{}}}",
            d.iter()
                .map(|(k, v)| format!("{k}={}", list(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        AttrValue::Select(_) | AttrValue::Unset => return None,
    })
}

/// `AggregatingAttributeMapper.visitAttribute` (`getAllValues`): enumerates all possible
/// combinations of `select()` branches, specializing identical key sets and concatenating parts
/// according to attribute type.
pub fn visit_attribute_values(v: &AttrValue) -> Vec<AttrValue> {
    fn is_null_branch(v: &AttrValue) -> bool {
        matches!(
            v,
            AttrValue::Unset | AttrValue::Label(None) | AttrValue::Output(None)
        )
    }
    let AttrValue::Select(parts) = v else {
        return vec![v.clone()];
    };
    if parts.is_empty() {
        return Vec::new();
    }
    if parts.len() == 1 {
        return match &parts[0] {
            SelectPart::Plain(val) => {
                if is_null_branch(val) {
                    Vec::new()
                } else {
                    vec![val.clone()]
                }
            }
            SelectPart::Select { entries, .. } => entries
                .iter()
                .filter_map(|(_, val)| {
                    if is_null_branch(val) {
                        None
                    } else {
                        Some(val.clone())
                    }
                })
                .collect(),
        };
    }

    #[derive(Clone)]
    enum Part {
        Plain(AttrValue),
        Select(Vec<(Label, AttrValue)>, BTreeSet<Label>),
    }

    let norm_parts: Vec<Part> = parts
        .iter()
        .map(|p| match p {
            SelectPart::Plain(v) => Part::Plain(v.clone()),
            SelectPart::Select { entries, .. } => {
                let keys: BTreeSet<Label> = entries.iter().map(|(k, _)| k.clone()).collect();
                Part::Select(entries.clone(), keys)
            }
        })
        .collect();

    fn dfs(
        parts: &[Part],
        offset: usize,
        bound_key: Option<&Label>,
        prev_keys: Option<&BTreeSet<Label>>,
        value_so_far: Option<AttrValue>,
        bound_map: &mut HashMap<BTreeSet<Label>, (Label, usize)>,
        out: &mut Vec<AttrValue>,
    ) {
        if offset >= parts.len() {
            if let Some(v) = value_so_far {
                if !is_null_branch(&v) {
                    out.push(v);
                }
            }
            return;
        }
        let combine = |acc: Option<AttrValue>, rhs: &AttrValue| -> Option<AttrValue> {
            match acc {
                None => Some(rhs.clone()),
                Some(a) => concat_values(&[a, rhs.clone()]),
            }
        };
        match &parts[offset] {
            Part::Plain(val) => {
                let next_val = combine(value_so_far, val);
                dfs(parts, offset + 1, None, None, next_val, bound_map, out);
            }
            Part::Select(entries, keys) => {
                if offset > 0 {
                    if let Some((bkey, boff)) = bound_map.get(keys).cloned() {
                        if boff < offset - 1 {
                            if let Some((_, val)) = entries.iter().find(|(k, _)| *k == bkey) {
                                let next_val = combine(value_so_far, val);
                                dfs(
                                    parts,
                                    offset + 1,
                                    Some(&bkey),
                                    Some(keys),
                                    next_val,
                                    bound_map,
                                    out,
                                );
                                return;
                            }
                        }
                    }
                    if let (Some(pk), Some(bk)) = (prev_keys, bound_key) {
                        if pk == keys {
                            if let Some((_, val)) = entries.iter().find(|(k, _)| *k == *bk) {
                                let next_val = combine(value_so_far, val);
                                dfs(
                                    parts,
                                    offset + 1,
                                    Some(bk),
                                    Some(keys),
                                    next_val,
                                    bound_map,
                                    out,
                                );
                                return;
                            }
                        }
                    }
                }
                let prev_entry = bound_map.get(keys).cloned();
                for (k, val) in entries {
                    bound_map.insert(keys.clone(), (k.clone(), offset));
                    let next_val = combine(value_so_far.clone(), val);
                    dfs(
                        parts,
                        offset + 1,
                        Some(k),
                        Some(keys),
                        next_val,
                        bound_map,
                        out,
                    );
                }
                match prev_entry {
                    Some(e) => {
                        bound_map.insert(keys.clone(), e);
                    }
                    None => {
                        bound_map.remove(keys);
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut bound_map = HashMap::new();
    dfs(&norm_parts, 0, None, None, None, &mut bound_map, &mut out);
    out
}

/// `PossibleAttributeValues`-style enumeration: every value the attribute can take (one per
/// `select()` branch combination, with list-typed selects collapsed to a single superset).
pub fn possible_values(v: &AttrValue) -> Vec<AttrValue> {
    match v {
        AttrValue::Label(None) | AttrValue::Output(None) => Vec::new(),
        AttrValue::Select(parts) => {
            // List-typed selects: one value holding every branch's elements (a superset), like
            // `getConcatenatedSelectorListsOfListType` / `getReachableLabels`.
            let first = parts
                .iter()
                .find_map(|p| match p {
                    SelectPart::Plain(v) => Some(v.clone()),
                    SelectPart::Select { entries, .. } => entries.first().map(|(_, v)| v.clone()),
                })
                .unwrap_or(AttrValue::StrList(Vec::new()));
            if matches!(first, AttrValue::LabelList(_)) {
                let mut seen = Vec::new();
                for p in parts {
                    match p {
                        SelectPart::Plain(val) => {
                            for l in val.labels() {
                                if !seen.contains(&l) {
                                    seen.push(l);
                                }
                            }
                        }
                        SelectPart::Select { entries, .. } => {
                            for (_, val) in entries {
                                for l in val.labels() {
                                    if !seen.contains(&l) {
                                        seen.push(l);
                                    }
                                }
                            }
                        }
                    }
                }
                return vec![AttrValue::LabelList(seen)];
            }
            if matches!(
                first,
                AttrValue::StrList(_) | AttrValue::OutputList(_) | AttrValue::IntList(_)
            ) {
                let mut all: Vec<AttrValue> = Vec::new();
                for p in parts {
                    match p {
                        SelectPart::Plain(val) => {
                            if !matches!(val, AttrValue::Label(None) | AttrValue::Output(None)) {
                                all.push(val.clone());
                            }
                        }
                        SelectPart::Select { entries, .. } => {
                            for (_, val) in entries {
                                if !matches!(val, AttrValue::Label(None) | AttrValue::Output(None))
                                {
                                    all.push(val.clone());
                                }
                            }
                        }
                    }
                }
                return concat_values(&all).into_iter().collect();
            }
            let mut out = Vec::new();
            for val in visit_attribute_values(v) {
                if !out.contains(&val) {
                    out.push(val);
                }
            }
            out
        }
        other => vec![other.clone()],
    }
}

fn concat_values(vs: &[AttrValue]) -> Option<AttrValue> {
    let mut it = vs.iter();
    let mut acc = it.next()?.clone();
    for v in it {
        acc = match (acc, v) {
            (AttrValue::Str(a), AttrValue::Str(b)) => AttrValue::Str(format!("{a}{b}")),
            (AttrValue::Int(a), AttrValue::Int(b)) => {
                AttrValue::Int((a as i32).wrapping_add(*b as i32) as i64)
            }
            (AttrValue::StrList(mut a), AttrValue::StrList(b)) => {
                a.extend(b.iter().cloned());
                AttrValue::StrList(a)
            }
            (AttrValue::LabelList(mut a), AttrValue::LabelList(b)) => {
                a.extend(b.iter().cloned());
                AttrValue::LabelList(a)
            }
            (AttrValue::OutputList(mut a), AttrValue::OutputList(b)) => {
                a.extend(b.iter().cloned());
                AttrValue::OutputList(a)
            }
            (AttrValue::IntList(mut a), AttrValue::IntList(b)) => {
                a.extend(b.iter().copied());
                AttrValue::IntList(a)
            }
            (AttrValue::StrDict(mut a), AttrValue::StrDict(b)) => {
                for (k, v) in b {
                    zel_packages::attr::dict_insert(&mut a, k.clone(), v.clone());
                }
                AttrValue::StrDict(a)
            }
            (AttrValue::StrListDict(mut a), AttrValue::StrListDict(b)) => {
                for (k, v) in b {
                    zel_packages::attr::dict_insert(&mut a, k.clone(), v.clone());
                }
                AttrValue::StrListDict(a)
            }
            (AttrValue::LabelKeyedStrDict(mut a), AttrValue::LabelKeyedStrDict(b)) => {
                for (k, val) in b {
                    if let Some((_, slot)) = a.iter_mut().find(|(ek, _)| ek == k) {
                        *slot = val.clone();
                    } else {
                        a.push((k.clone(), val.clone()));
                    }
                }
                AttrValue::LabelKeyedStrDict(a)
            }
            (AttrValue::StrKeyedLabelDict(mut a), AttrValue::StrKeyedLabelDict(b)) => {
                for (k, val) in b {
                    if let Some((_, slot)) = a.iter_mut().find(|(ek, _)| ek == k) {
                        *slot = val.clone();
                    } else {
                        a.push((k.clone(), val.clone()));
                    }
                }
                AttrValue::StrKeyedLabelDict(a)
            }
            (_, b) => b.clone(),
        };
    }
    Some(acc)
}

/// Labels referenced by `visibility` that are real targets (`package_group`s).
pub fn visibility_group_labels(labels: &[Label]) -> Vec<Label> {
    labels
        .iter()
        .filter(|l| {
            let n = l.name();
            n != "__pkg__"
                && n != "__subpackages__"
                && !(l.package_identifier().package_fragment().path_string() == "visibility"
                    && (n == "public" || n == "private"))
        })
        .cloned()
        .collect()
}

/// Output labels of a rule: the `OutputFile` targets of the package it generates, in declaration order (`Rule.getOutputFiles`).
pub fn rule_outputs(pkg: &Package, rule: &Label) -> Vec<Label> {
    if let Some(Target::Rule(r)) = pkg.targets.get(rule.name()) {
        if !r.outs.is_empty() {
            return r
                .outs
                .iter()
                .filter_map(|name| Label::create(rule.package_identifier().clone(), name).ok())
                .collect();
        }
    }
    let mut v: Vec<Label> = pkg
        .targets
        .values()
        .filter_map(|t| match t {
            Target::OutputFile {
                label,
                generating_rule,
            } if generating_rule == rule => Some(label.clone()),
            _ => None,
        })
        .collect();
    v.sort_by(crate::engine::label_cmp);
    v
}

/// All labels a rule depends on, with the attribute each one comes from, in attribute order.
/// `filter` mirrors `DependencyFilter` (`implicit`, `tool`).
pub fn rule_deps(rule: &RuleInstance, implicit: bool, tool: bool) -> Vec<(Label, String)> {
    rule_deps_ext(rule, implicit, tool, true)
}

pub fn rule_deps_ext(
    rule: &RuleInstance,
    implicit: bool,
    tool: bool,
    nodep: bool,
) -> Vec<(Label, String)> {
    let mut out: Vec<(Label, String)> = Vec::new();
    let mut seen: HashSet<Label> = HashSet::new();
    for a in rule_attributes(rule) {
        if matches!(a.ty, AttrType::Output | AttrType::OutputList) {
            continue;
        }
        if !implicit && !a.explicit {
            continue;
        }
        if !tool && a.tool {
            continue;
        }
        if !nodep && a.nodep {
            continue;
        }
        // `AggregatingAttributeMapper.visitLabels` never visits `NODEP_LABEL`/`NODEP_LABEL_LIST`
        // attributes (`build_setting_default`, `toolchain`, `transitive_configs`, ...): only the
        // visibility labels are visited, separately (`visitTargetVisibility`).
        if a.nodep && a.name != "visibility" {
            continue;
        }
        let labels = if a.name == "visibility" {
            visibility_group_labels(&a.value.labels())
        } else {
            a.value.labels()
        };
        for l in labels {
            if seen.insert(l.clone()) {
                out.push((l, a.name.clone()));
            }
        }
    }
    if implicit {
        for (name, cases) in &rule.extra.computed_defaults {
            let Some(attr) = rule.extra.rule_class.as_ref().and_then(|rc| rc.attr(name)) else {
                continue;
            };
            if (!tool && attr.tool_dep.unwrap_or(attr.cfg_exec)) || attr.nodep {
                continue;
            }
            for (_, value) in cases {
                for label in value.labels() {
                    if seen.insert(label.clone()) {
                        let shown_name = name
                            .strip_prefix('_')
                            .map(|rest| format!("${rest}"))
                            .unwrap_or_else(|| name.clone());
                        out.push((label, shown_name));
                    }
                }
            }
        }
    }
    // `LabelVisitationUtils.visitRuleToolchains`: toolchain types of the rule class (implicit deps).
    if implicit {
        for l in rule_class_toolchain_types(rule) {
            if seen.insert(l.clone()) {
                out.push((l, "_hidden_toolchain_types".to_string()));
            }
        }
    }
    out
}

/// `RuleClass.getToolchainTypes()` of a Starlark rule (`rule(toolchains = [...])`).
pub fn rule_class_toolchain_types(rule: &RuleInstance) -> Vec<Label> {
    use zel_starlark::Value;
    let Some(spec) = rule
        .extra
        .rule_class
        .as_ref()
        .and_then(|rc| rc.starlark.as_ref())
    else {
        return Vec::new();
    };
    let Some(v) = spec.kwargs.get("toolchains") else {
        return Vec::new();
    };
    zel_starlark::eval::builtins::value_to_sequence(v)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|x| match &x {
            Value::Struct(s)
                if s.fields.contains_key("toolchain_type")
                    || s.fields.contains_key("_toolchain_type") =>
            {
                match s
                    .fields
                    .get("toolchain_type")
                    .or_else(|| s.fields.get("name"))
                {
                    Some(Value::Label(l)) => Some(l.clone()),
                    Some(Value::String(n)) => Label::parse_canonical(n).ok(),
                    _ => None,
                }
            }
            Value::Label(l) => Some(l.clone()),
            Value::String(s) => Label::parse_canonical(s).ok(),
            _ => None,
        })
        .collect()
}

fn rule_advertised_providers(rule: &RuleInstance) -> HashSet<String> {
    let mut out = HashSet::new();
    match rule.rule_class.as_str() {
        "cc_library" | "cc_binary" | "cc_test" | "cc_import" | "cc_shared_library" => {
            out.insert("CcInfo".to_string());
        }
        "java_library" | "java_binary" | "java_test" | "java_import" => {
            out.insert("JavaInfo".to_string());
        }
        "py_library" | "py_binary" | "py_test" => {
            out.insert("PyInfo".to_string());
        }
        "proto_library" => {
            out.insert("ProtoInfo".to_string());
        }
        _ => {}
    }
    if let Some(spec) = rule
        .extra
        .rule_class
        .as_ref()
        .and_then(|rc| rc.starlark.as_ref())
    {
        if let Some(v) = spec.kwargs.get("provides") {
            for item in zel_starlark::eval::builtins::value_to_sequence(v).unwrap_or_default() {
                if let Some(r) = zel_packages::provider::provider_ref_of(&item) {
                    let resolved = zel_packages::provider::resolve_provider_ref(&r);
                    out.insert(
                        zel_packages::provider::provider_display_name(&resolved).to_string(),
                    );
                    out.insert(resolved);
                }
            }
        }
    }
    out
}

fn rule_satisfies_aspect(
    dep_rule: &RuleInstance,
    asp_def: &zel_packages::aspect::AspectDef,
) -> bool {
    if asp_def.required_providers.is_empty() {
        return true;
    }
    let adv = rule_advertised_providers(dep_rule);
    asp_def.required_providers.iter().any(|group| {
        group.iter().all(|req| {
            let resolved = zel_packages::provider::resolve_provider_ref(req);
            adv.contains(&resolved)
                || adv.contains(zel_packages::provider::provider_display_name(&resolved))
        })
    })
}

fn collect_transitive_aspects(
    asp_v: &zel_starlark::Value,
    seen: &mut HashSet<usize>,
    out: &mut Vec<Arc<zel_packages::aspect::AspectDef>>,
) {
    let Some(asp_def) = zel_packages::aspect::aspect_of(asp_v) else {
        return;
    };
    if !seen.insert(asp_def.id) {
        return;
    }
    for req in &asp_def.requires {
        collect_transitive_aspects(req, seen, out);
    }
    out.push(asp_def);
}

/// Aspect attributes active on `rule`, returning `(source_aspect_name, AttrEntry)` pairs.
pub fn aspect_attrs_for_rule(
    env: Option<&TargetEnv<'_>>,
    rule: &RuleInstance,
    implicit: bool,
    tool: bool,
    nodep: bool,
    aspect_deps_mode: &str,
) -> Vec<(String, AttrEntry)> {
    if !implicit || aspect_deps_mode.eq_ignore_ascii_case("off") {
        return Vec::new();
    }
    let Some(rc) = &rule.extra.rule_class else {
        return Vec::new();
    };
    let precise = aspect_deps_mode.eq_ignore_ascii_case("precise");
    let mut out = Vec::new();
    let mut active_aspects: Vec<Arc<zel_packages::aspect::AspectDef>> = Vec::new();
    let mut seen_aspect_ids: HashSet<usize> = HashSet::new();

    for (attr_name, attr) in &rc.attrs {
        if attr.aspects.is_empty() || attr.nodep {
            continue;
        }
        let attr_val = rule
            .extra
            .attr_values
            .get(attr_name)
            .or(attr.default.as_ref());
        let dep_labels: Vec<Label> = attr_val
            .map(zel_packages::AttrValue::labels)
            .unwrap_or_default();
        if precise && dep_labels.is_empty() {
            continue;
        }
        for asp_v in &attr.aspects {
            let Some(root_asp) = zel_packages::aspect::aspect_of(asp_v) else {
                continue;
            };
            if precise {
                if let Some(env_ref) = env {
                    let any_match = dep_labels.iter().any(|dl| {
                        env_ref
                            .info(dl)
                            .ok()
                            .map(|ti| match &ti.target {
                                Target::Rule(dr) => rule_satisfies_aspect(dr, &root_asp),
                                _ => false,
                            })
                            .unwrap_or(false)
                    });
                    if !any_match {
                        continue;
                    }
                }
            }
            collect_transitive_aspects(asp_v, &mut seen_aspect_ids, &mut active_aspects);
        }
    }

    for asp_def in active_aspects {
        let source_name = asp_def.display_id();
        for asp_attr in &asp_def.attrs {
            if !tool && asp_attr.cfg_exec {
                continue;
            }
            let is_nodep = asp_attr.nodep
                || matches!(
                    asp_attr.name.as_str(),
                    "visibility" | "deprecation" | "licenses"
                );
            if !nodep && is_nodep {
                continue;
            }
            let val = asp_attr.default.clone().unwrap_or(AttrValue::Label(None));
            let null_default = asp_attr.ty == AttrType::String && asp_attr.default.is_none();
            let nodep_set = asp_attr.nodep_set.unwrap_or(matches!(
                asp_attr.ty,
                AttrType::String
                    | AttrType::Label
                    | AttrType::Output
                    | AttrType::StringList
                    | AttrType::LabelList
                    | AttrType::StringKeyedLabelDict
                    | AttrType::LabelKeyedStringDict
                    | AttrType::OutputList
            ));
            let shown_name = if let Some(rest) = asp_attr.name.strip_prefix('_') {
                format!("${rest}")
            } else {
                asp_attr.name.clone()
            };
            let d = match asp_attr.proto_type {
                Some(p) => disc::from_name(p).unwrap_or_else(|| disc_for(&shown_name, asp_attr.ty)),
                None => disc_for(&shown_name, asp_attr.ty),
            };
            out.push((
                source_name.clone(),
                AttrEntry {
                    name: shown_name,
                    ty: asp_attr.ty,
                    disc: d,
                    value: val,
                    explicit: false,
                    null_default,
                    tool: asp_attr.tool_dep.unwrap_or(asp_attr.cfg_exec),
                    nodep: is_nodep,
                    configurable: asp_attr.configurable,
                    nodep_set,
                },
            ));
        }
    }
    out
}

pub fn aspect_deps(rule: &RuleInstance, tool: bool, nodep: bool) -> Vec<(Label, String)> {
    aspect_deps_with_env(None, rule, true, tool, nodep, "conservative")
}

pub fn aspect_deps_with_env(
    env: Option<&TargetEnv<'_>>,
    rule: &RuleInstance,
    implicit: bool,
    tool: bool,
    nodep: bool,
    aspect_deps_mode: &str,
) -> Vec<(Label, String)> {
    let mut out = Vec::new();
    let mut seen: HashSet<Label> = HashSet::new();
    for (_, entry) in aspect_attrs_for_rule(env, rule, implicit, tool, nodep, aspect_deps_mode) {
        if entry.nodep && entry.name != "visibility" {
            continue;
        }
        for l in entry.value.labels() {
            if seen.insert(l.clone()) {
                out.push((l, entry.name.clone()));
            }
        }
    }
    out
}

pub fn rule_deps_with_aspect_opt(
    rule: &RuleInstance,
    implicit: bool,
    tool: bool,
    nodep: bool,
    aspect_deps_mode: &str,
) -> Vec<(Label, String)> {
    rule_deps_with_aspect_env(None, rule, implicit, tool, nodep, aspect_deps_mode)
}

pub fn rule_deps_with_aspect_env(
    env: Option<&TargetEnv<'_>>,
    rule: &RuleInstance,
    implicit: bool,
    tool: bool,
    nodep: bool,
    aspect_deps_mode: &str,
) -> Vec<(Label, String)> {
    let mut out = rule_deps_ext(rule, implicit, tool, nodep);
    let mut seen: HashSet<Label> = out.iter().map(|(l, _)| l.clone()).collect();
    for (l, name) in aspect_deps_with_env(env, rule, implicit, tool, nodep, aspect_deps_mode) {
        if seen.insert(l.clone()) {
            out.push((l, name));
        }
    }
    out
}

/// `TestTargetUtils.sortTagsBySense` / `TestsFunction.sortTagsBySense`: splits tags into
/// required (`+foo` or `foo`, ignoring `manual` unless `+manual`) and excluded (`-foo`).
pub(crate) fn sort_tags_by_sense(tags: &[String]) -> (Vec<String>, Vec<String>) {
    let mut required = Vec::new();
    let mut excluded = Vec::new();
    for t in tags {
        if let Some(rest) = t.strip_prefix('-') {
            excluded.push(rest.to_string());
        } else if let Some(rest) = t.strip_prefix('+') {
            required.push(rest.to_string());
        } else if t == "manual" {
            continue;
        } else {
            required.push(t.clone());
        }
    }
    (required, excluded)
}

pub(crate) fn test_matches_filters(
    test_tags: &[String],
    required: &[String],
    excluded: &[String],
) -> bool {
    !test_tags.iter().any(|t| excluded.contains(t))
        && required.iter().all(|r| test_tags.contains(r))
}

/// Whether the rule is a test rule (`TargetUtils.isTestRule`).
pub fn is_test_rule(rule: &RuleInstance) -> bool {
    match &rule.extra.rule_class {
        Some(rc) => rc.is_test && rc.name != "test_suite",
        None => rule.rule_class.ends_with("_test"),
    }
}

pub fn is_test_suite(rule: &RuleInstance) -> bool {
    rule.rule_class == "test_suite"
}

/// `TargetUtils.isExecutableNonTestRule`.
pub fn is_executable_non_test(rule: &RuleInstance) -> bool {
    // Native `genrule(executable = True)` is executable only with exactly one output
    // (`GenRuleBase`); the class itself is not marked executable.
    let exec = if rule.rule_class == "genrule" {
        rule.executable && rule.outs.len() == 1
    } else {
        match &rule.extra.rule_class {
            Some(rc) => rc.is_executable,
            None => rule.executable,
        }
    };
    exec && !is_test_rule(rule)
}

/// Root of the source tree a package lives in (workspace root or external repo root).
pub fn package_root(pkg: &Package) -> PathFragment {
    let mut dir = pkg
        .build_file
        .parent_directory()
        .unwrap_or_else(PathFragment::empty);
    for _ in 0..pkg.id.package_fragment().segments().len() {
        dir = dir.parent_directory().unwrap_or_else(|| {
            pkg.build_file
                .parent_directory()
                .unwrap_or_else(PathFragment::empty)
        });
    }
    dir
}

fn relativize(path: &str, root: &PathFragment) -> String {
    let r = root.path_string();
    if path == r {
        return String::new();
    }
    if r == "/" {
        return path.strip_prefix('/').unwrap_or(path).to_string();
    }
    match path.strip_prefix(r) {
        Some(rest) if rest.starts_with('/') && !r.is_empty() => rest[1..].to_string(),
        _ => path.to_string(),
    }
}

/// Splits a `file:line:col` location from the right so colons inside the path (such as Windows
/// drive letters or path segments) are preserved in the file component.
pub fn split_location_line_col(loc: &str) -> (&str, &str) {
    let bytes = loc.as_bytes();
    if let Some(last_colon) = loc.rfind(':') {
        let col = &loc[last_colon + 1..];
        if !col.is_empty() && col.bytes().all(|b| b.is_ascii_digit()) {
            let head = &loc[..last_colon];
            if let Some(prev_colon) = head.rfind(':') {
                let line = &head[prev_colon + 1..];
                if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) {
                    let _ = bytes;
                    return (&loc[..prev_colon], &loc[prev_colon..]);
                }
            }
        }
    }
    (loc, "")
}

/// `FormatUtils.getLocation` for `FakeLoadTarget`: returns the referencing package's `buildFileLocation`
/// (`pkg.build_file` without `:line:col`).
pub fn fake_load_target_location(ref_pkg: &Package, relative: bool) -> String {
    let file = ref_pkg.build_file.path_string();
    if relative {
        relativize(file, &package_root(ref_pkg))
    } else {
        file.to_string()
    }
}

/// `FormatUtils.getLocation`.
pub fn target_location(info: &TInfo, relative: bool) -> String {
    let pkg = &info.pkg;
    let loc = match &info.target {
        Target::Rule(r) => r
            .extra
            .location
            .clone()
            .unwrap_or_else(|| format!("{}:1:1", pkg.build_file)),
        Target::InputFile { label } => {
            let dir = pkg
                .build_file
                .parent_directory()
                .unwrap_or_else(PathFragment::empty);
            format!("{}:1:1", dir.get_relative_str(label.name()))
        }
        t => pkg
            .target_locations
            .get(t.label().name())
            .cloned()
            .unwrap_or_else(|| format!("{}:1:1", pkg.build_file)),
    };
    if relative {
        let (file, rest) = split_location_line_col(&loc);
        if !rest.is_empty() {
            return format!("{}{}", relativize(file, &package_root(pkg)), rest);
        }
    }
    loc
}

/// Parses all `load()` statements of a `.bzl` source into canonical label strings.
fn parse_loads(path: &str, src: &str) -> Vec<String> {
    let mut lexer = zel_starlark::Lexer::new(path, src);
    let Ok(tokens) = lexer.lex_all() else {
        return Vec::new();
    };
    let mut parser = zel_starlark::Parser::new(tokens);
    let Ok(stmts) = parser.parse_module() else {
        return Vec::new();
    };
    stmts
        .into_iter()
        .filter_map(|s| match s {
            zel_starlark::syntax::ast::Stmt::Load(l, _) => Some(l.module_label),
            _ => None,
        })
        .collect()
}

/// Scope universe for `genquery` (`GenQueryPackageProvider` + `AbstractBlazeQueryEnvironment.validateScopeOfTargets`).
#[derive(Debug, Clone)]
pub struct GenQueryScope {
    pub allowed_targets: BTreeSet<Label>,
    pub allowed_packages: BTreeSet<PackageIdentifier>,
    pub strict: bool,
}

/// The environment.
pub struct TargetEnv<'a> {
    pub resolver: &'a PatternResolver,
    pub opts: QueryOpts,
    cache: RefCell<HashMap<Label, Option<Rc<TInfo>>>>,
    /// Pretty-printed top-level expression (for error messages).
    pub toplevel: String,
    groups: RefCell<HashMap<Label, Rc<PackageGroupContents>>>,
    pending_events: RefCell<Vec<zel_packages::PackageEvent>>,
    bzl_loads: RefCell<HashMap<Label, Vec<Label>>>,
    /// Results of `preload_patterns`, keyed by the raw pattern.
    preloaded: RefCell<HashMap<String, Vec<Node>>>,
    /// Packages whose `package contains errors` events were already emitted.
    pkg_error_reported: RefCell<HashSet<String>>,
    /// When true (aquery top-level pattern expansion), wildcards (`:all`, `...`) filter `manual` tags.
    pub filter_manual_on_wildcards: bool,
    /// Fake load targets created by `buildfiles()` and `loadfiles()`, mapping label -> referencing package.
    pub fake_load_targets: RefCell<HashMap<Label, Arc<Package>>>,
    /// Package `BUILD` file targets emitted by `buildfiles()`, permitted through `GenQueryScope`.
    pub buildfiles_targets: RefCell<HashSet<Label>>,
    /// Restricted universe for `genquery` (`GenQueryPackageProvider`).
    pub genquery_scope: Option<GenQueryScope>,
    /// When true (`labels(...)`), only edges among pattern-expanded nodes exist in the Digraph (`BlazeQueryEnvironment`).
    pub digraph_no_edges: RefCell<bool>,
    pub pattern_nodes: RefCell<HashSet<Node>>,
    /// When true, `BlazeQueryEnvironment` (Digraph) is used instead of `GraphlessBlazeQueryEnvironment` / `SkyQueryEnvironment`.
    pub graphless: bool,
    pub output_format: String,
    pub order_output: Option<crate::format::OrderOutput>,
    /// Structured repository fetch / module extension errors encountered while resolving patterns.
    pub(crate) repo_fetch_errors: RefCell<Vec<zel_packages::lookup::RepoFetchError>>,
    /// Preformatted stderr preamble lines (e.g. `INFO: Repo ...` + Starlark traceback) for `query`.
    pub(crate) raw_stderr: RefCell<Vec<String>>,
}

impl<'a> TargetEnv<'a> {
    pub fn new(resolver: &'a PatternResolver, opts: QueryOpts) -> Self {
        TargetEnv {
            resolver,
            opts,
            cache: RefCell::new(HashMap::new()),
            toplevel: String::new(),
            groups: RefCell::new(HashMap::new()),
            pending_events: RefCell::new(Vec::new()),
            bzl_loads: RefCell::new(HashMap::new()),
            preloaded: RefCell::new(HashMap::new()),
            pkg_error_reported: RefCell::new(HashSet::new()),
            filter_manual_on_wildcards: false,
            fake_load_targets: RefCell::new(HashMap::new()),
            buildfiles_targets: RefCell::new(HashSet::new()),
            genquery_scope: None,
            digraph_no_edges: RefCell::new(false),
            pattern_nodes: RefCell::new(HashSet::new()),
            graphless: true,
            output_format: String::new(),
            order_output: None,
            repo_fetch_errors: RefCell::new(Vec::new()),
            raw_stderr: RefCell::new(Vec::new()),
        }
    }

    fn record_repo_fetch_error(&self, err: &zel_packages::lookup::RepoFetchError) {
        let mut errs = self.repo_fetch_errors.borrow_mut();
        if !errs.iter().any(|e| e == err) {
            errs.push(err.clone());
        }
        if let Some(pre) = zel_packages::lookup::repo_fetch_error_preamble(&err.message) {
            let formatted = zel_packages::lookup::format_repo_fetch_error(pre);
            let mut out = self.raw_stderr.borrow_mut();
            if !out.contains(&formatted) {
                out.push(formatted);
            }
        }
    }

    pub(crate) fn take_raw_stderr(&self) -> Vec<String> {
        std::mem::take(&mut *self.raw_stderr.borrow_mut())
    }

    fn is_in_genquery_universe(&self, label: &Label) -> bool {
        let Some(gs) = &self.genquery_scope else {
            return true;
        };
        gs.allowed_targets.contains(label)
            || self.fake_load_targets.borrow().contains_key(label)
            || self.buildfiles_targets.borrow().contains(label)
    }

    fn genquery_out_of_scope_error(&self, gs: &GenQueryScope, label: &Label) -> String {
        if !gs.allowed_packages.contains(label.package_identifier()) {
            format!(
                "no such package '{}': is not within the scope of the query",
                label.package_identifier().package_fragment()
            )
        } else {
            format!("no such target '{label}': is not within the scope of the query")
        }
    }

    /// Computes the `GenQueryPackageProvider` closure (`deps(scope)` under
    /// `DependencyFilter.NO_NODEP_ATTRIBUTES_EXCEPT_VISIBILITY` plus aspect dependencies).
    pub fn compute_genquery_scope(
        &self,
        scope: &[String],
        strict: bool,
    ) -> Result<GenQueryScope, String> {
        let mut allowed_targets = BTreeSet::new();
        let mut allowed_packages = BTreeSet::new();
        let mut queue = std::collections::VecDeque::new();

        for raw in scope {
            match zel_cmdline::TargetPattern::parse_with(
                raw,
                &self.resolver.relative_dir,
                &RepositoryName::main(),
                &self.resolver.main_mapping,
            ) {
                Ok(zel_cmdline::TargetPattern::SingleTarget(lbl)) => queue.push_back(lbl),
                _ => {
                    let (nodes, errors) = self.resolve_one(raw);
                    if let Some(err) = errors.first() {
                        let clean = err.trim_start_matches('\0');
                        if clean.is_empty() {
                            return Err(
                                "errors were encountered while computing transitive closure of the scope"
                                    .to_string(),
                            );
                        }
                        return Err(format!(
                            "errors were encountered while computing transitive closure of the scope: {clean}"
                        ));
                    }
                    for n in nodes {
                        queue.push_back(n.label);
                    }
                }
            }
        }

        while let Some(lbl) = queue.pop_front() {
            if !allowed_targets.insert(lbl.clone()) {
                continue;
            }
            let info = self.info_unscoped(&lbl, false).map_err(|msg| {
                format!(
                    "errors were encountered while computing transitive closure of the scope: {msg}"
                )
            })?;
            if info.pkg.contains_errors {
                return Err(format!(
                    "errors were encountered while computing transitive closure of the scope: Target '{lbl}' contains an error and its package is in error"
                ));
            }
            allowed_packages.insert(info.pkg.id.clone());

            match &info.target {
                Target::Rule(r) => {
                    for (dep_lbl, _) in
                        rule_deps_with_aspect_env(Some(self), r, true, true, true, "conservative")
                    {
                        if !allowed_targets.contains(&dep_lbl) {
                            queue.push_back(dep_lbl);
                        }
                    }
                }
                Target::OutputFile {
                    generating_rule, ..
                } => {
                    if !allowed_targets.contains(generating_rule) {
                        queue.push_back(generating_rule.clone());
                    }
                    for vis_lbl in visibility_group_labels(&self.visibility_labels(&info)) {
                        if !allowed_targets.contains(&vis_lbl) {
                            queue.push_back(vis_lbl);
                        }
                    }
                }
                Target::InputFile { .. } => {
                    for vis_lbl in visibility_group_labels(&self.visibility_labels(&info)) {
                        if !allowed_targets.contains(&vis_lbl) {
                            queue.push_back(vis_lbl);
                        }
                    }
                }
                Target::PackageGroup { label, .. } => {
                    if let Some(incl) = info.pkg.group_includes.get(label.name()) {
                        for inc in incl {
                            if !allowed_targets.contains(inc) {
                                queue.push_back(inc.clone());
                            }
                        }
                    }
                }
                Target::EnvironmentGroup { .. } => {}
            }
        }

        Ok(GenQueryScope {
            allowed_targets,
            allowed_packages,
            strict,
        })
    }

    fn check_genquery_pattern(&self, pattern: &str) -> Option<String> {
        self.genquery_scope.as_ref()?;
        match zel_cmdline::TargetPattern::parse_with(
            pattern,
            &self.resolver.relative_dir,
            &RepositoryName::main(),
            &self.resolver.main_mapping,
        ) {
            Ok(zel_cmdline::TargetPattern::TargetsBelowDirectory { .. }) => Some(format!(
                "recursive target patterns are not permitted: '{pattern}'"
            )),
            Ok(zel_cmdline::TargetPattern::PathAsTarget { .. }) => Some(format!(
                "couldn't determine target from filename '{pattern}'"
            )),
            _ => None,
        }
    }

    fn validate_genquery_targets(
        &self,
        expr: &Expr,
        nodes: Vec<Node>,
    ) -> Result<Vec<Node>, QueryError> {
        let Some(gs) = &self.genquery_scope else {
            return Ok(nodes);
        };
        let mut kept = Vec::with_capacity(nodes.len());
        for n in nodes {
            if gs.allowed_targets.contains(&n.label) {
                kept.push(n);
            } else if gs.strict {
                return Err(QueryError::for_expr(
                    expr,
                    format!(
                        "target '{}' is not within the scope of the query",
                        n.label.canonical_form()
                    ),
                ));
            } else {
                self.report_event(zel_packages::PackageEvent {
                    kind: zel_packages::lookup::EventKind::Warning,
                    location: None,
                    message: format!(
                        "target '{}' is not within the scope of the query. Skipping",
                        n.label.canonical_form()
                    ),
                });
            }
        }
        Ok(kept)
    }

    #[allow(dead_code)]
    fn fs_exists(&self, p: &PathFragment) -> bool {
        self.resolver
            .loader()
            .config()
            .lookup
            .fs
            .stat(p, true)
            .is_ok()
    }

    /// `Package.getTarget` including the implicit BUILD-file target, enforcing `GenQueryScope`
    /// when active (`GenQueryPackageProvider.getTarget`).
    /// Labels of the direct dependency edges of `info`, before they are resolved to targets.
    fn raw_direct_deps(&self, info: &TInfo) -> Vec<(Label, Option<Label>)> {
        let mut raw: Vec<(Label, Option<Label>)> = Vec::new();
        match &info.target {
            Target::Rule(r) => {
                for (l, _) in rule_deps_with_aspect_env(
                    Some(self),
                    r,
                    self.opts.implicit_deps,
                    self.opts.tool_deps,
                    self.opts.nodep_deps,
                    &self.opts.aspect_deps,
                ) {
                    raw.push((l, Some(r.label.clone())));
                }
            }
            Target::OutputFile {
                generating_rule, ..
            } => raw.push((generating_rule.clone(), None)),
            Target::InputFile { label } => {
                if self.opts.nodep_deps {
                    for l in visibility_group_labels(&self.visibility_labels(info)) {
                        raw.push((l, Some(label.clone())));
                    }
                }
            }
            Target::PackageGroup { label, .. } => {
                if let Some(incl) = info.pkg.group_includes.get(label.name()) {
                    for l in incl {
                        raw.push((l.clone(), Some(label.clone())));
                    }
                }
            }
            // An environment group has no dependency edges (`EnvironmentGroup` is a leaf target).
            Target::EnvironmentGroup { .. } => {}
        }
        raw
    }

    pub fn info(&self, label: &Label) -> Result<Rc<TInfo>, String> {
        if let Some(gs) = &self.genquery_scope {
            if !self.is_in_genquery_universe(label) {
                return Err(self.genquery_out_of_scope_error(gs, label));
            }
        }
        self.info_unscoped(label, true)
    }

    fn info_unscoped(&self, label: &Label, cache_hit: bool) -> Result<Rc<TInfo>, String> {
        if let Some(c) = self.cache.borrow().get(label) {
            return match c {
                Some(i) => Ok(i.clone()),
                None => Err(self.missing_message(label)),
            };
        }
        let pkg = self
            .resolver
            .package(label.package_identifier())
            .map_err(|e| e.message)?;
        let fs = self.resolver.loader().config().lookup.fs.clone();
        let r = match pkg.get_target(label.name(), fs.as_ref()) {
            Ok(t) => Ok(t.clone()),
            Err(e) => {
                if label.name() == pkg.build_file.base_name()
                    || label.name().ends_with(".bzl")
                    || (Self::assumed_input_file(&pkg, label)
                        && self
                            .resolver
                            .loader()
                            .config()
                            .lookup
                            .label_crossing_subpackage_error(label)
                            .is_none())
                {
                    Ok(Target::InputFile {
                        label: label.clone(),
                    })
                } else {
                    Err(e)
                }
            }
        };
        match r {
            Ok(t) => {
                let info = Rc::new(TInfo { target: t, pkg });
                if cache_hit {
                    self.cache
                        .borrow_mut()
                        .insert(label.clone(), Some(info.clone()));
                }
                Ok(info)
            }
            Err(e) => Err(e),
        }
    }

    /// `Package.Builder.createAssumedInputFiles`: a label in a label-typed attribute of a rule
    /// that is not declared by a symbolic macro, pointing into the same package, becomes a source
    /// file target even if the file does not exist.
    fn assumed_input_file(pkg: &Package, label: &Label) -> bool {
        if label.package_identifier() != &pkg.id {
            return false;
        }
        for t in pkg.targets.values() {
            if let Target::Rule(r) = t {
                if r.extra.macro_instance.is_some() {
                    continue;
                }
                if r.extra.computed_defaults.values().any(|cases| {
                    cases
                        .iter()
                        .any(|(_, value)| value.labels().contains(label))
                }) {
                    return true;
                }
                for (an, v) in &r.extra.attr_values {
                    let is_output = r
                        .extra
                        .rule_class
                        .as_ref()
                        .and_then(|rc| rc.attr(an))
                        .map(|a| matches!(a.ty, AttrType::Output | AttrType::OutputList))
                        .unwrap_or(false);
                    if !is_output && v.labels().iter().any(|l| l == label) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn missing_message(&self, label: &Label) -> String {
        format!("no such target '{label}'")
    }

    fn info_of(&self, n: &Node) -> Option<Rc<TInfo>> {
        self.info(&n.label).ok()
    }

    pub fn is_cached(&self, label: &Label) -> bool {
        if !self.is_in_genquery_universe(label) {
            return false;
        }
        self.cache
            .borrow()
            .get(label)
            .and_then(|v| v.as_ref())
            .is_some()
    }

    fn build_group_contents(
        &self,
        label: &Label,
        seen: &mut BTreeSet<Label>,
    ) -> Result<PackageGroupContents, String> {
        if !seen.insert(label.clone()) {
            return Ok(PackageGroupContents::default());
        }
        let info = self.info(label)?;
        let Target::PackageGroup { packages, .. } = &info.target else {
            return Err(format!(
                "target '{}' does not refer to a package group",
                label.canonical_form()
            ));
        };
        let mapping = self
            .resolver
            .loader()
            .config()
            .lookup
            .resolver
            .mapping(label.repository());
        let mut out = PackageGroupContents::default();
        for p in packages {
            if let Ok(spec) = PackageSpec::parse(&mapping, label.repository(), p) {
                out.specs.push(spec);
            }
        }
        if let Some(incl) = info.pkg.group_includes.get(label.name()) {
            for inc in incl {
                let mut branch_seen = seen.clone();
                let child = self.build_group_contents(inc, &mut branch_seen)?;
                out.includes.push(child);
            }
        }
        Ok(out)
    }

    /// Package group contents (transitively through `includes`).
    fn group_contents_checked(&self, label: &Label) -> Result<Rc<PackageGroupContents>, String> {
        if let Some(g) = self.groups.borrow().get(label) {
            return Ok(g.clone());
        }
        let mut seen = BTreeSet::new();
        let out = self.build_group_contents(label, &mut seen)?;
        let rc = Rc::new(out);
        self.groups.borrow_mut().insert(label.clone(), rc.clone());
        Ok(rc)
    }

    /// Visibility specification labels of a target (`getVisibilityDeclaredLabels`).
    pub fn visibility_labels(&self, info: &TInfo) -> Vec<Label> {
        match &info.target {
            Target::Rule(r) => {
                if r.rule_class == "bind" {
                    return vec![Label::parse_canonical("//visibility:public").unwrap()];
                }
                if r.rule_class == "config_setting"
                    && !r.extra.attr_values.contains_key("visibility")
                    && !r.extra.pkg_default_attrs.iter().any(|a| a == "visibility")
                    && info.pkg.args.default_visibility.is_none()
                {
                    return vec![Label::parse_canonical("//visibility:public").unwrap()];
                }
                r.extra.effective_visibility.clone()
            }
            Target::InputFile { label } => info
                .pkg
                .exported_files
                .get(label.name())
                .cloned()
                .unwrap_or_else(|| {
                    // `InputFile.getVisibility`: the package default, else private.
                    let d = self.default_visibility(&info.pkg);
                    if d.is_empty() {
                        vec![Label::parse_canonical("//visibility:private").unwrap()]
                    } else {
                        d
                    }
                }),
            Target::OutputFile {
                generating_rule, ..
            } => match self.info(generating_rule) {
                Ok(i) => self.visibility_labels(&i),
                Err(_) => Vec::new(),
            },
            Target::PackageGroup { .. } => {
                vec![Label::parse_canonical("//visibility:public").unwrap()]
            }
            Target::EnvironmentGroup { .. } => {
                vec![Label::parse_canonical("//visibility:private").unwrap()]
            }
        }
    }

    fn default_visibility(&self, pkg: &Package) -> Vec<Label> {
        pkg.args.default_visibility.clone().unwrap_or_default()
    }

    fn same_package_or_javatests(owner: &PackageIdentifier, from: &PackageIdentifier) -> bool {
        if owner == from {
            return true;
        }
        if owner.repository() != from.repository() {
            return false;
        }
        let owner_pkg = owner.package_fragment().path_string();
        let from_pkg = from.package_fragment().path_string();
        if owner_pkg == "java" && from_pkg == "javatests" {
            return true;
        }
        if let Some(rest) = owner_pkg.strip_prefix("java/") {
            if from_pkg.strip_prefix("javatests/") == Some(rest) {
                return true;
            }
        }
        if let Some(idx) = owner_pkg.find("/java/") {
            let expected = format!("{}/javatests/{}", &owner_pkg[..idx], &owner_pkg[idx + 6..]);
            if from_pkg == expected {
                return true;
            }
        }
        if let Some(prefix) = owner_pkg.strip_suffix("/java") {
            if from_pkg == format!("{prefix}/javatests") {
                return true;
            }
        }
        false
    }

    /// Whether package `from_pkg` is allowed by the visibility labels (owned by `owner`).
    fn spec_contains_checked(
        &self,
        vis: &[Label],
        owner: &PackageIdentifier,
        from: &PackageIdentifier,
    ) -> Result<bool, Box<(Label, String)>> {
        let mut allowed = Self::same_package_or_javatests(owner, from);
        for l in vis {
            let n = l.name();
            let pkgpath = l.package_identifier().package_fragment().path_string();
            // `//visibility:public` written in an external repository's BUILD file is the same
            // special label (`RuleVisibility.PUBLIC_LABEL` is parsed repository-independently).
            if pkgpath == "visibility" {
                if n == "public" {
                    allowed = true;
                }
                continue;
            }
            if n == "__pkg__" {
                if l.package_identifier() == from {
                    allowed = true;
                }
            } else if n == "__subpackages__" {
                if l.repository() == from.repository()
                    && from
                        .package_fragment()
                        .starts_with(l.package_identifier().package_fragment())
                {
                    allowed = true;
                }
            } else {
                let g = self
                    .group_contents_checked(l)
                    .map_err(|msg| Box::new((l.clone(), msg)))?;
                if g.contains(from) {
                    allowed = true;
                }
            }
        }
        Ok(allowed)
    }

    fn label_package_id(l: &Label) -> PackageIdentifier {
        l.package_identifier().clone()
    }

    /// Loads referenced by a package's BUILD file or bzl file, as labels.
    fn load_labels_of_package(&self, pkg: &Package) -> Vec<Label> {
        let mut out = Vec::new();
        for l in &pkg.loads {
            if let Some(label) = self.resolve_load_label(&l.module_label, &pkg.id) {
                if !out.contains(&label) {
                    out.push(label);
                }
            }
        }
        out
    }

    fn resolve_load_label(&self, raw: &str, pkg: &PackageIdentifier) -> Option<Label> {
        if let Some(rest) = raw.strip_prefix(':') {
            return Label::create(pkg.clone(), rest).ok();
        }
        if !raw.starts_with('/') && !raw.starts_with('@') {
            return Label::create(pkg.clone(), raw).ok();
        }
        let mapping = self
            .resolver
            .loader()
            .config()
            .lookup
            .resolver
            .mapping(pkg.repository());
        Label::parse_with_repo_mapping(raw, &mapping).ok()
    }

    /// Source path of a `.bzl` label, if resolvable.
    fn bzl_path(&self, l: &Label) -> Option<PathFragment> {
        let lookup = &self.resolver.loader().config().lookup;
        let root = lookup.resolver.repo_root(l.repository())?;
        Some(
            root.get_relative(l.package_identifier().package_fragment())
                .get_relative_str(l.name()),
        )
    }

    fn bzl_direct_loads(&self, l: &Label) -> Vec<Label> {
        if let Some(c) = self.bzl_loads.borrow().get(l) {
            return c.clone();
        }
        let mut out = Vec::new();
        if let Some(p) = self.bzl_path(l) {
            let fs = &self.resolver.loader().config().lookup.fs;
            if let Ok(bytes) = fs.read_file(&p) {
                let src = String::from_utf8_lossy(&bytes).to_string();
                for raw in parse_loads(p.path_string(), &src) {
                    if let Some(x) = self.resolve_load_label(&raw, l.package_identifier()) {
                        if !out.contains(&x) {
                            out.push(x);
                        }
                    }
                }
            }
        }
        self.bzl_loads.borrow_mut().insert(l.clone(), out.clone());
        out
    }

    /// Transitively loaded `.bzl` files of a package, in discovery order.
    fn transitive_bzl_loads(&self, pkg: &Package) -> Vec<Label> {
        let mut out: Vec<Label> = Vec::new();
        let mut stack: Vec<Label> = self.load_labels_of_package(pkg);
        stack.reverse();
        while let Some(l) = stack.pop() {
            if out.contains(&l) {
                continue;
            }
            out.push(l.clone());
            let mut sub = self.bzl_direct_loads(&l);
            sub.reverse();
            stack.extend(sub);
        }
        out
    }

    /// Transitively loaded `.bzl` files of the package's BUILD file (`computeBuildFileDependencies`).
    pub fn build_file_loads(&self, pkg: &Package) -> Vec<Label> {
        self.transitive_bzl_loads(pkg)
    }

    fn build_file_label(pkg: &Package) -> Label {
        Label::create(pkg.id.clone(), pkg.build_file.base_name()).unwrap()
    }

    fn universe_patterns(&self, expr_patterns: &[String]) -> Vec<String> {
        if !self.opts.universe_scope.is_empty() {
            self.opts.universe_scope.clone()
        } else {
            expr_patterns.to_vec()
        }
    }

    /// Resolves one pattern; `//pkg:BUILD` (the implicit BUILD-file target) is handled here
    /// because the pattern resolver only knows declared targets.
    fn resolve_one(&self, pattern: &str) -> (Vec<Node>, Vec<String>) {
        if pattern.starts_with("@@") {
            let repo = pattern
                .trim_start_matches("@@")
                .split("//")
                .next()
                .unwrap_or("");
            if !repo.is_empty() {
                let name = RepositoryName::create_unvalidated(repo);
                match self
                    .resolver
                    .loader()
                    .config()
                    .lookup
                    .resolver
                    .resolve_repo_root(&name)
                {
                    Ok(_) => {}
                    Err(zel_packages::lookup::RepoRootError::NotFound) => {
                        return (
                            Vec::new(),
                            vec![format!("\0Target parsing failed due to unexpected exception: Repository '@@{repo}' is not defined")],
                        );
                    }
                    Err(zel_packages::lookup::RepoRootError::FetchFailed(fetch_err)) => {
                        self.record_repo_fetch_error(&fetch_err);
                        let short =
                            zel_packages::lookup::short_repo_fetch_error(&fetch_err.message);
                        if pattern.ends_with("//...") || fetch_err.is_module_extension() {
                            return (
                                Vec::new(),
                                vec![format!(
                                    "\0Target parsing failed due to unexpected exception: {short}"
                                )],
                            );
                        }
                        let pkg = pattern
                            .split_once("//")
                            .map(|(_, rest)| rest.split(':').next().unwrap_or(""))
                            .unwrap_or("");
                        return (
                            Vec::new(),
                            vec![format!("no such package '@@{repo}//{pkg}': {short}")],
                        );
                    }
                }
            }
        }
        // `//dir/...`: packages with errors are reported (`package contains errors: <pkg>`) but do
        // not fail the pattern: the targets of all other packages stay in the result.
        if let Ok(zel_cmdline::TargetPattern::TargetsBelowDirectory {
            directory,
            include_files,
        }) = zel_cmdline::TargetPattern::parse_with(
            pattern,
            &self.resolver.relative_dir,
            &RepositoryName::main(),
            &self.resolver.main_mapping,
        ) {
            let mut pkgs = Vec::new();
            if let Err((m, fetch_err)) = self
                .resolver
                .find_packages_below_detailed(&directory, &mut pkgs)
            {
                if let Some(raw) = fetch_err {
                    self.record_repo_fetch_error(&raw);
                    return (
                        Vec::new(),
                        vec![format!(
                            "\0Target parsing failed due to unexpected exception: {m}"
                        )],
                    );
                }
                if self.toplevel == pattern
                    && pattern.starts_with("@@")
                    && pattern.ends_with("//...")
                {
                    let repo = pattern
                        .trim_start_matches("@@")
                        .split("//")
                        .next()
                        .unwrap_or("");
                    return (
                        Vec::new(),
                        vec![format!("\0Target parsing failed due to unexpected exception: Repository '@@{repo}' is not defined")],
                    );
                }
                if self.toplevel == pattern
                    && pattern.starts_with('@')
                    && !pattern.starts_with("@@")
                    && pattern.ends_with("//...")
                {
                    if let Some(rest) = m.strip_prefix("no such package '@@[unknown repo '") {
                        let apparent = rest.split('\'').next().unwrap_or("");
                        if apparent
                            == pattern
                                .trim_start_matches('@')
                                .split("//")
                                .next()
                                .unwrap_or("")
                        {
                            let silent = if self.opts.keep_going { "" } else { "\0" };
                            return (
                                Vec::new(),
                                vec![format!("{silent}Target parsing failed due to unexpected exception: No repository visible as '@{apparent}' from main repository")],
                            );
                        } else if apparent.ends_with('+') {
                            return (
                                Vec::new(),
                                vec![format!("\0Target parsing failed due to unexpected exception: to fix, run\n\tbazel fetch //...\nExternal repository @@{apparent} not found and fetching repositories is disabled.")],
                            );
                        } else if apparent.contains("++") {
                            let mod_repo = apparent.split("++").next().unwrap_or("");
                            return (
                                Vec::new(),
                                vec![format!("\0Target parsing failed due to unexpected exception: no such package '@@{mod_repo}+//': to fix, run\n\tbazel fetch //...\nExternal repository @@{mod_repo}+ not found and fetching repositories is disabled.")],
                            );
                        }
                    }
                }
                return (Vec::new(), vec![m]);
            }
            if pkgs.len() > 1 && pkgs[0].package_fragment().is_empty() {
                // Keep pkgs in find_packages_below order for query/aquery
            }
            // Load the packages in parallel; the loops below read them back in order.
            self.resolver.prefetch(&pkgs);
            let mut nodes: Vec<Node> = Vec::new();
            let mut errors: Vec<String> = Vec::new();
            // Without `--keep_going`, a package that cannot be loaded at all (`NoSuchPackageException`,
            // e.g. a failing `load()`) aborts the whole `//dir/...` evaluation with
            // `error loading package under directory '<dir>': <message>`; the packages that merely
            // contain errors are then not reported (`RecursivePackageProviderBackedTargetPatternResolver`).
            if !self.opts.keep_going {
                let mut fatal: Option<String> = None;
                for id in &pkgs {
                    // Packages are loaded in parallel: every package's events are reported.
                    if let Err(e) = self.resolver.package(id) {
                        fatal.get_or_insert(e.message);
                    }
                }
                if let Some(m) = fatal {
                    let evs = self.resolver.drain_new_events();
                    self.pending_events.borrow_mut().extend(evs);
                    return (
                        Vec::new(),
                        vec![format!(
                            "error loading package under directory '{}': {m}",
                            directory.package_fragment()
                        )],
                    );
                }
            }
            for id in pkgs {
                match self.resolver.package(&id) {
                    Ok(pkg) => {
                        let evs = self.resolver.drain_new_events();
                        self.pending_events.borrow_mut().extend(evs);
                        if pkg.contains_errors {
                            let frag = id.package_fragment().to_string();
                            let first = pkg
                                .events
                                .iter()
                                .find(|e| e.kind == zel_packages::lookup::EventKind::Error)
                                .map(|e| e.message.clone())
                                .unwrap_or_default();
                            if self.pkg_error_reported.borrow_mut().insert(frag.clone()) {
                                let mut pe = self.pending_events.borrow_mut();
                                pe.push(zel_packages::PackageEvent::error(
                                    None,
                                    format!("package contains errors: {frag}"),
                                ));
                                pe.push(zel_packages::PackageEvent::error(
                                    None,
                                    format!("package contains errors: {frag}: {first}"),
                                ));
                            }
                            let msg = format!(
                                "error loading package '{frag}': Package '{frag}' contains errors"
                            );
                            errors.push(if self.toplevel == pattern && directory.package_fragment().is_empty() {
                                format!("\0Error evaluating '{pattern}': {msg}")
                            } else {
                                format!("\0Target parsing failed due to unexpected exception: {msg}")
                            });
                        }
                        nodes.extend(
                            zel_packages::PatternResolver::rules_or_all_iter(&pkg, include_files)
                                .filter(|t| {
                                    !(self.filter_manual_on_wildcards && t.has_tag("manual"))
                                })
                                .map(|t| node(t.label())),
                        );
                    }
                    Err(e) => {
                        let evs = self.resolver.drain_new_events();
                        self.pending_events.borrow_mut().extend(evs);
                        let key = format!(
                            "err:{}//{}",
                            id.repository().canonical_form(),
                            id.package_fragment()
                        );
                        if self.pkg_error_reported.borrow_mut().insert(key) {
                            self.pending_events
                                .borrow_mut()
                                .push(zel_packages::PackageEvent::error(None, e.message.clone()));
                        }
                        errors.push(format!("\0{}", e.message));
                    }
                }
            }
            return (nodes, errors);
        }
        let outcome = self
            .resolver
            .resolve_patterns_filtered(&[pattern.to_string()], self.filter_manual_on_wildcards);
        {
            let mut pe = self.pending_events.borrow_mut();
            for ev in &outcome.events {
                if !pe.contains(ev) {
                    pe.push(ev.clone());
                }
            }
        }
        let mut nodes: Vec<Node> = outcome.targets.iter().map(|t| node(t.label())).collect();
        let mut errors: Vec<String> = Vec::new();
        for e in &outcome.errors {
            match &e.package_errors {
                // A package that loaded with errors is not a pattern failure in Bazel: it reports
                // `package contains errors: <pkg>: <first error>` and (without `--keep_going`)
                // fails the evaluation with an empty message (`describe` omits the colon).
                // The package's declared targets stay usable.
                Some(pe) => {
                    self.pending_events
                        .borrow_mut()
                        .push(zel_packages::PackageEvent::error(
                            None,
                            format!(
                                "package contains errors: {}: {}",
                                pe.package.package_fragment(),
                                pe.first_error
                            ),
                        ));
                    if let Ok(pkg) = self.resolver.package(&pe.package) {
                        nodes.extend(
                            zel_packages::PatternResolver::rules_or_all_iter(
                                &pkg,
                                pe.include_files,
                            )
                            .map(|t| node(t.label())),
                        );
                    }
                    errors.push(String::new());
                }
                None => {
                    if let Some(fetch_err) = &e.repo_fetch_error {
                        self.record_repo_fetch_error(fetch_err);
                        if fetch_err.is_module_extension() {
                            let short =
                                zel_packages::lookup::short_repo_fetch_error(&fetch_err.message);
                            errors.push(format!(
                                "\0Target parsing failed due to unexpected exception: {short}"
                            ));
                        } else {
                            errors.push(e.message.clone());
                        }
                    } else {
                        errors.push(e.message.clone());
                    }
                }
            }
        }
        for error in &mut errors {
            if pattern.starts_with("@@") && error.contains("@@[unknown repo '") {
                let repo = pattern
                    .trim_start_matches("@@")
                    .split("//")
                    .next()
                    .unwrap_or("");
                *error = format!("\0Target parsing failed due to unexpected exception: Repository '@@{repo}' is not defined");
                continue;
            }
            if let Some(rest) = error.strip_prefix("no such package '@@[unknown repo '") {
                let canonical = rest.split('\'').next().unwrap_or("");
                if canonical.ends_with('+') {
                    *error = format!(
                        "no such package '@@{canonical}//': to fix, run\n\tbazel fetch //...\nExternal repository @@{canonical} not found and fetching repositories is disabled."
                    );
                }
            }
        }
        if !errors.is_empty() {
            if let Ok(zel_cmdline::TargetPattern::SingleTarget(l)) =
                zel_cmdline::TargetPattern::parse_with(
                    pattern,
                    &self.resolver.relative_dir,
                    &RepositoryName::main(),
                    &self.resolver.main_mapping,
                )
            {
                let cache_hit = self.genquery_scope.is_none();
                if self.info_unscoped(&l, cache_hit).is_ok() {
                    nodes.push(node(&l));
                    errors.clear();
                }
            }
        }
        (nodes, errors)
    }

    pub fn report_event(&self, ev: zel_packages::PackageEvent) {
        self.pending_events.borrow_mut().push(ev);
    }

    /// Events (errors, warnings, `print()` output) of every package loaded so far that have not
    /// been reported yet.
    pub fn take_events(&self) -> Vec<zel_packages::PackageEvent> {
        let mut v: Vec<_> = self.pending_events.borrow_mut().drain(..).collect();
        v.extend(self.resolver.drain_new_events());
        v
    }
}

/// A pattern error that was already reported through `package contains errors` events.
fn silent(e: &str) -> bool {
    e.is_empty() || e.starts_with('\0')
}

fn node(l: &Label) -> Node {
    Node::new(l.clone())
}

impl QueryEnv for TargetEnv<'_> {
    fn functions(&self) -> Vec<FuncSpec> {
        let mut f = parse::DEFAULT_FUNCTIONS.to_vec();
        if self.opts.sky {
            f.push(parse::ALLRDEPS);
            f.push(parse::RBUILDFILES);
        }
        f
    }

    fn prefetch(&mut self, nodes: &[Node]) {
        // `--aspect_deps=precise` inspects dependency targets while computing edges, which would
        // load packages (and report their errors) ahead of the sequential walk.
        if self.genquery_scope.is_some() || self.opts.aspect_deps.eq_ignore_ascii_case("precise") {
            return;
        }
        // The packages holding the dependencies of this level are what the walk loads next; a
        // node whose target has not been inspected yet (a pattern-resolved root) is itself about
        // to be loaded.
        let mut ids = Vec::new();
        for n in nodes {
            let info = match self.cache.borrow().get(&n.label) {
                Some(Some(i)) => Some(i.clone()),
                Some(None) => continue,
                None => None,
            };
            let Some(info) = info else {
                ids.push(n.label.package_identifier().clone());
                continue;
            };
            for (l, _) in self.raw_direct_deps(&info) {
                if !self.cache.borrow().contains_key(&l) {
                    ids.push(l.package_identifier().clone());
                }
            }
        }
        self.resolver.prefetch(&ids);
    }

    fn preload_patterns(&mut self, patterns: &[String], diag: &mut Diag) -> Result<(), QueryError> {
        if self.opts.sky {
            return Ok(());
        }
        for p in patterns {
            if self.preloaded.borrow().contains_key(p) {
                continue;
            }
            if let Some(err) = self.check_genquery_pattern(p) {
                return Err(QueryError::raw(err));
            }
            let (nodes, errors) = self.resolve_one(p);
            if let Some(err) = errors.first() {
                if !diag.keep_going {
                    if let Some(raw) = err.strip_prefix('\0') {
                        return Err(QueryError::raw(raw.to_string()));
                    }
                    if err.is_empty() {
                        let mut qe = QueryError::new(String::new());
                        qe.expr = Some(self.toplevel.clone());
                        return Err(qe);
                    }
                    return Err(QueryError::raw(err.clone()));
                }
                // The error was already reported as `package contains errors` events
                // (or per-package load errors under a recursive `//...` pattern).
                diag.had_error |= errors.iter().any(|e| silent(e));
                for e in errors.iter().filter(|e| !silent(e)) {
                    diag.report(format!("Skipping '{p}': {e}"));
                }
                self.preloaded.borrow_mut().insert(p.clone(), nodes);
            } else {
                self.preloaded.borrow_mut().insert(p.clone(), nodes);
            }
        }
        Ok(())
    }

    fn resolve_pattern(
        &mut self,
        expr: &Expr,
        pattern: &str,
        diag: &mut Diag,
    ) -> Result<Vec<Node>, QueryError> {
        if let Some(err) = self.check_genquery_pattern(pattern) {
            return Err(QueryError::for_expr(expr, err));
        }
        if let Some(n) = self.preloaded.borrow().get(pattern).cloned() {
            let validated = self.validate_genquery_targets(expr, n)?;
            self.pattern_nodes
                .borrow_mut()
                .extend(validated.iter().cloned());
            return Ok(validated);
        }
        let (nodes, errors) = self.resolve_one(pattern);
        if let Some(err) = errors.first() {
            if !diag.keep_going {
                // `SkyQueryEnvironment` fails while building the universe when `--infer_universe_scope`
                // included the pattern in the universe; with an explicit `--universe_scope`,
                // the universe already succeeded and the pattern fails during literal evaluation.
                if self.opts.sky && self.opts.universe_scope.is_empty() {
                    let mut qe = QueryError::new(format!("Building universe scope failed: {err}"));
                    qe.expr = Some(self.toplevel.clone());
                    return Err(qe);
                }
                return Err(QueryError::for_expr(expr, err.clone()));
            }
            diag.had_error |= errors.iter().any(|e| silent(e));
            for e in errors.iter().filter(|e| !silent(e)) {
                diag.report(e.clone());
            }
        }
        let validated = self.validate_genquery_targets(expr, nodes)?;
        self.pattern_nodes
            .borrow_mut()
            .extend(validated.iter().cloned());
        Ok(validated)
    }

    fn location_prefix(&mut self, n: &Node) -> String {
        match self.info_of(n).as_deref().map(|i| &i.target) {
            Some(Target::Rule(r)) => r
                .extra
                .location
                .clone()
                .map(|x| format!("{x}: "))
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    fn direct_deps(
        &mut self,
        expr: &Expr,
        n: &Node,
        diag: &mut Diag,
    ) -> Result<Vec<Node>, QueryError> {
        let Ok(info) = self.info(&n.label) else {
            return Ok(Vec::new());
        };
        let raw = self.raw_direct_deps(&info);
        let mut out = Vec::new();
        for (l, referrer) in raw {
            match self.info(&l) {
                Ok(_) => out.push(node(&l)),
                Err(msg) => {
                    let loc = match &info.target {
                        Target::Rule(r) => r
                            .extra
                            .location
                            .clone()
                            .map(|x| format!("{x}: "))
                            .unwrap_or_default(),
                        _ => String::new(),
                    };
                    let _ = referrer;
                    diag.edge_errs.push(crate::engine::EdgeErr {
                        from: n.clone(),
                        dep: node(&l),
                        loc,
                        msg,
                    });
                    diag.closure_error = true;
                    let _ = expr;
                }
            }
        }
        Ok(out)
    }

    fn universe_roots(
        &mut self,
        _expr: &Expr,
        patterns: &[String],
        diag: &mut Diag,
    ) -> Result<Vec<Node>, QueryError> {
        let pats = self.universe_patterns(patterns);
        let mut roots = Vec::new();
        let mut roots_seen: HashSet<Node> = HashSet::new();
        if pats.is_empty() {
            return Ok(roots);
        }
        for p in &pats {
            let (nodes, errors) = self.resolve_one(p);
            if let Some(err) = errors.first() {
                if !diag.keep_going {
                    let is_syntax = zel_cmdline::SignedTargetPattern::parse_with(
                        p,
                        &self.resolver.relative_dir,
                        &RepositoryName::main(),
                        &self.resolver.main_mapping,
                    )
                    .is_err();
                    if is_syntax {
                        diag.report(format!("Skipping '{p}': {err}"));
                        diag.report(format!("Skipping '{p}': {err}"));
                    } else {
                        diag.report(format!("Skipping '{p}': {err}"));
                    }
                    let qe = QueryError::raw(format!(
                        "Evaluation of query \"{}\" failed due to BUILD file errors",
                        self.toplevel
                    ));
                    return Err(qe);
                }
            }
            for n in nodes {
                if roots_seen.insert(n.clone()) {
                    roots.push(n);
                }
            }
        }
        Ok(roots)
    }

    fn target_kind(&mut self, n: &Node) -> String {
        match self.info_of(n).map(|i| i.target.clone()) {
            Some(t) => t.target_kind(),
            None => "unknown".to_string(),
        }
    }

    fn is_rule(&mut self, n: &Node) -> bool {
        matches!(
            self.info_of(n).as_deref().map(|i| &i.target),
            Some(Target::Rule(_))
        )
    }

    fn is_test_rule(&mut self, n: &Node) -> bool {
        match self.info_of(n).as_deref().map(|i| &i.target) {
            Some(Target::Rule(r)) => is_test_rule(r),
            _ => false,
        }
    }

    fn is_test_suite(&mut self, n: &Node) -> bool {
        match self.info_of(n).as_deref().map(|i| &i.target) {
            Some(Target::Rule(r)) => is_test_suite(r),
            _ => false,
        }
    }

    fn is_executable_non_test_rule(&mut self, n: &Node) -> bool {
        match self.info_of(n).as_deref().map(|i| &i.target) {
            Some(Target::Rule(r)) => is_executable_non_test(r),
            _ => false,
        }
    }

    fn same_pkg_direct_deps(&mut self, n: &Node) -> Option<Vec<Node>> {
        let info = self.info_of(n)?;
        let mut out = Vec::new();
        let mut push = |l: Label| {
            if l.package_identifier() == n.label.package_identifier() {
                out.push(node(&l));
            }
        };
        match &info.target {
            Target::Rule(r) => {
                for (l, _) in rule_deps_ext(
                    r,
                    self.opts.implicit_deps,
                    self.opts.tool_deps,
                    self.opts.nodep_deps,
                ) {
                    push(l);
                }
            }
            Target::OutputFile {
                generating_rule, ..
            } => push(generating_rule.clone()),
            Target::InputFile { .. } => {
                if self.opts.nodep_deps {
                    for l in visibility_group_labels(&self.visibility_labels(&info)) {
                        push(l);
                    }
                }
            }
            Target::PackageGroup { label, .. } => {
                if let Some(incl) = info.pkg.group_includes.get(label.name()) {
                    for l in incl {
                        push(l.clone());
                    }
                }
            }
            Target::EnvironmentGroup { .. } => {}
        }
        Some(out)
    }

    fn package_name(&mut self, n: &Node) -> String {
        n.label.package_name().to_string()
    }

    fn attr_strings(&mut self, n: &Node, attr: &str) -> Vec<String> {
        let Some(info) = self.info_of(n) else {
            return Vec::new();
        };
        let Target::Rule(r) = &info.target else {
            return Vec::new();
        };
        let Some(a) = rule_attributes(r).into_iter().find(|a| a.name == attr) else {
            return Vec::new();
        };
        if a.null_default {
            return Vec::new();
        }
        visit_attribute_values(&a.value)
            .iter()
            .filter_map(java_string)
            .collect()
    }

    fn string_attr(&mut self, n: &Node, attr: &str) -> String {
        let Some(info) = self.info_of(n) else {
            return String::new();
        };
        let Target::Rule(r) = &info.target else {
            return String::new();
        };
        if let Some(AttrValue::Str(s)) = r.attr_or_default(attr) {
            return s;
        }
        if attr == "size" && is_test_rule(r) {
            return "medium".to_string();
        }
        String::new()
    }

    fn string_list_attr(&mut self, n: &Node, attr: &str) -> Vec<String> {
        let Some(info) = self.info_of(n) else {
            return Vec::new();
        };
        let Target::Rule(r) = &info.target else {
            return Vec::new();
        };
        match r.attr_or_default(attr) {
            Some(AttrValue::StrList(l)) => l,
            Some(v @ AttrValue::Select(_)) => possible_values(&v)
                .into_iter()
                .flat_map(|v| {
                    if let AttrValue::StrList(l) = v {
                        l
                    } else {
                        Vec::new()
                    }
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    fn prerequisites(
        &mut self,
        expr: &Expr,
        n: &Node,
        attr: &str,
        err_prefix: &str,
        diag: &mut Diag,
    ) -> Result<Vec<Node>, QueryError> {
        *self.digraph_no_edges.borrow_mut() = true;
        let Some(info) = self.info_of(n) else {
            return Ok(Vec::new());
        };
        let Target::Rule(r) = &info.target else {
            return Ok(Vec::new());
        };
        if attr == "$implicit_tests" && is_test_suite(r) {
            let explicit_empty = match r.attr_or_default("tests") {
                None => true,
                Some(AttrValue::LabelList(l)) => l.is_empty(),
                _ => false,
            };
            if !explicit_empty {
                return Ok(Vec::new());
            }
            let suite_tags = match r.attr_or_default("tags") {
                Some(AttrValue::StrList(t)) => t,
                _ => Vec::new(),
            };
            let (required, excluded) = sort_tags_by_sense(&suite_tags);
            let mut labels: Vec<Label> = info
                .pkg
                .targets
                .values()
                .filter_map(|t| match t {
                    Target::Rule(x) if is_test_rule(x) => {
                        let mut ttags = match x.attr_or_default("tags") {
                            Some(AttrValue::StrList(t)) => t,
                            _ => Vec::new(),
                        };
                        if ttags.iter().any(|s| s == "manual") {
                            return None;
                        }
                        let size = match x.attr_or_default("size") {
                            Some(AttrValue::Str(s)) if !s.is_empty() => s,
                            _ => "medium".to_string(),
                        };
                        ttags.push(size);
                        if test_matches_filters(&ttags, &required, &excluded) {
                            if let Some(gs) = &self.genquery_scope {
                                if !gs.allowed_targets.contains(&x.label) {
                                    return None;
                                }
                            }
                            Some(x.label.clone())
                        } else {
                            None
                        }
                    }
                    _ => None,
                })
                .collect();
            labels.sort_by(crate::engine::label_cmp);
            return Ok(labels.into_iter().map(|l| node(&l)).collect());
        }
        let entries = rule_attributes(r);
        let Some(a) = entries.iter().find(|a| a.name == attr) else {
            return Ok(Vec::new());
        };
        let computed_name = attr.strip_prefix('$').map(|rest| format!("_{rest}"));
        let labels = if let Some(cases) = computed_name
            .as_ref()
            .and_then(|name| r.extra.computed_defaults.get(name))
        {
            cases.iter().flat_map(|(_, value)| value.labels()).collect()
        } else if a.name == "visibility" {
            visibility_group_labels(&a.value.labels())
        } else {
            // `labels()` does not include the condition keys of `select()`s.
            fn no_keys(v: &AttrValue) -> Vec<Label> {
                match v {
                    AttrValue::Select(parts) => {
                        let mut out = Vec::new();
                        for p in parts {
                            match p {
                                SelectPart::Plain(v) => out.extend(no_keys(v)),
                                SelectPart::Select { entries, .. } => {
                                    for (_, v) in entries {
                                        out.extend(no_keys(v));
                                    }
                                }
                            }
                        }
                        out
                    }
                    other => other.labels(),
                }
            }
            match &a.value {
                // `labels(outs, ...)`: the declared output files.
                AttrValue::OutputList(l) => l.clone(),
                AttrValue::Output(Some(l)) => vec![l.clone()],
                v => no_keys(v),
            }
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for l in labels {
            if !seen.insert(l.clone()) {
                continue;
            }
            match self.info(&l) {
                Ok(_) => out.push(node(&l)),
                Err(msg) => diag.handle_error(expr, format!("{err_prefix}{msg}"))?,
            }
        }
        Ok(out)
    }

    fn siblings(&mut self, n: &Node, _diag: &mut Diag) -> Result<Vec<Node>, QueryError> {
        let Some(info) = self.info_of(n) else {
            return Ok(Vec::new());
        };
        let mut out: Vec<Node> = info
            .pkg
            .targets
            .values()
            .filter(|t| self.is_in_genquery_universe(t.label()))
            .map(|t| node(t.label()))
            .collect();
        let bf = Self::build_file_label(&info.pkg);
        if self.is_in_genquery_universe(&bf) && !out.iter().any(|x| x.label == bf) {
            out.push(node(&bf));
        }
        Ok(out)
    }

    fn visible(
        &mut self,
        expr: &Expr,
        to: &Node,
        from: &Node,
        diag: &mut Diag,
    ) -> Result<bool, QueryError> {
        let Some(info) = self.info_of(from) else {
            return Ok(false);
        };
        let vis = self.visibility_labels(&info);
        let owner = Self::label_package_id(&from.label);
        let to_pkg = Self::label_package_id(&to.label);
        match self.spec_contains_checked(&vis, &owner, &to_pkg) {
            Ok(allowed) => Ok(allowed),
            Err(err) => {
                let (bad_label, msg) = *err;
                diag.handle_error(
                    expr,
                    format!(
                        "Invalid visibility label '{}': {msg}",
                        bad_label.canonical_form()
                    ),
                )?;
                Ok(false)
            }
        }
    }

    fn buildfiles(
        &mut self,
        _expr: &Expr,
        set: &NodeSet,
        _diag: &mut Diag,
    ) -> Result<Vec<Node>, QueryError> {
        let mut out = Vec::new();
        let mut pkgs: Vec<Arc<Package>> = Vec::new();
        for n in set.iter() {
            if let Some(info) = self.info_of(n) {
                if !pkgs.iter().any(|p| p.id == info.pkg.id) {
                    pkgs.push(info.pkg.clone());
                }
                // Also the BUILD files of packages whose package groups are referenced.
                if let Target::Rule(r) = &info.target {
                    for l in visibility_group_labels(&r.extra.effective_visibility) {
                        if let Ok(gi) = self.info(&l) {
                            if !pkgs.iter().any(|p| p.id == gi.pkg.id) {
                                pkgs.push(gi.pkg.clone());
                            }
                        }
                    }
                }
            }
        }
        for p in pkgs {
            if self.graphless || self.opts.sky {
                let bf_lbl = Self::build_file_label(&p);
                self.buildfiles_targets.borrow_mut().insert(bf_lbl.clone());
                let bfn = node(&bf_lbl);
                if !out.contains(&bfn) {
                    out.push(bfn);
                }
            }
            for l in self.transitive_bzl_loads(&p) {
                self.fake_load_targets
                    .borrow_mut()
                    .entry(l.clone())
                    .or_insert_with(|| p.clone());
                let ln = node(&l);
                if !out.contains(&ln) {
                    out.push(ln);
                }
                let bzl_pkg_allowed = match &self.genquery_scope {
                    Some(gs) => gs.allowed_packages.contains(l.package_identifier()),
                    None => true,
                };
                if bzl_pkg_allowed {
                    if let Ok(bzl_pkg) = self.resolver.package(l.package_identifier()) {
                        let bfl_lbl = Self::build_file_label(&bzl_pkg);
                        let bfl = node(&bfl_lbl);
                        if !out.contains(&bfl) {
                            self.fake_load_targets
                                .borrow_mut()
                                .entry(bfl_lbl)
                                .or_insert_with(|| p.clone());
                            out.push(bfl);
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    fn loadfiles(
        &mut self,
        _expr: &Expr,
        set: &NodeSet,
        _diag: &mut Diag,
    ) -> Result<Vec<Node>, QueryError> {
        let mut out = Vec::new();
        let mut seen_pkgs = HashSet::new();
        for n in set.iter() {
            if let Some(info) = self.info_of(n) {
                if seen_pkgs.insert(info.pkg.id.clone()) {
                    for l in self.transitive_bzl_loads(&info.pkg) {
                        self.fake_load_targets
                            .borrow_mut()
                            .entry(l.clone())
                            .or_insert_with(|| info.pkg.clone());
                        out.push(node(&l));
                    }
                }
            }
        }
        Ok(out)
    }

    fn rbuildfiles(
        &mut self,
        expr: &Expr,
        words: &[String],
        diag: &mut Diag,
    ) -> Result<Vec<Node>, QueryError> {
        // Resolve each word to a file path / label by walking ancestor packages for path inputs.
        let mut files: Vec<Label> = Vec::new();
        // `WORKSPACE`/`WORKSPACE.bazel` seed the main repository mapping, which every
        // main-repo package depends on.
        let mut workspace_seed = false;
        for raw_w in words {
            // Backslash is a path separator only on Windows.
            let norm = if cfg!(windows) {
                raw_w.replace('\\', "/")
            } else {
                raw_w.clone()
            };
            if norm.starts_with("//") || norm.starts_with('@') || norm.contains(':') {
                if let Ok(zel_cmdline::TargetPattern::SingleTarget(l)) =
                    zel_cmdline::TargetPattern::parse(&norm, &PathFragment::empty())
                {
                    files.push(l);
                    continue;
                }
            }
            let frag = PathFragment::create_for_os(&norm, zel_vfs::OsPathPolicy::host());
            let full_str = frag.path_string();
            if full_str.is_empty() {
                continue;
            }
            if full_str == "WORKSPACE" || full_str == "WORKSPACE.bazel" {
                workspace_seed = true;
                continue;
            }
            let mut candidate_pkg = frag.parent_directory();
            loop {
                let pkg_frag = candidate_pkg.clone().unwrap_or_else(PathFragment::empty);
                if let Ok(pkg_id) =
                    PackageIdentifier::create(RepositoryName::main(), pkg_frag.clone())
                {
                    if self.resolver.package(&pkg_id).is_ok() {
                        let pfx = pkg_frag.path_string();
                        let rel = if pfx.is_empty() {
                            full_str.to_string()
                        } else {
                            full_str
                                .strip_prefix(pfx)
                                .and_then(|r| r.strip_prefix('/'))
                                .unwrap_or(full_str)
                                .to_string()
                        };
                        if let Ok(l) = Label::create(pkg_id, &rel) {
                            files.push(l);
                        }
                        break;
                    }
                }
                match candidate_pkg {
                    Some(cur) if !cur.is_empty() => {
                        candidate_pkg = cur.parent_directory();
                    }
                    _ => break,
                }
            }
        }
        if files.is_empty() && !workspace_seed {
            return Ok(Vec::new());
        }
        // Universe: every package below the universe patterns (including packages with zero targets).
        let mut pkgs: Vec<Arc<Package>> = Vec::new();
        let mut seen = HashSet::new();
        if let Some(gs) = &self.genquery_scope {
            for id in &gs.allowed_packages {
                if seen.insert(id.clone()) {
                    if let Ok(p) = self.resolver.package(id) {
                        pkgs.push(p);
                    }
                }
            }
        } else if self.opts.universe_scope.is_empty() {
            if let Ok(root_id) = PackageIdentifier::create_in_main_repo("") {
                let mut pkg_ids = Vec::new();
                let _ = self.resolver.find_packages_below(&root_id, &mut pkg_ids);
                for id in pkg_ids {
                    if seen.insert(id.clone()) {
                        if let Ok(p) = self.resolver.package(&id) {
                            pkgs.push(p);
                        }
                    }
                }
            }
        } else {
            let pats = self.universe_patterns(&["//...".to_string()]);
            let roots = self.universe_roots(expr, &pats, diag)?;
            // The universe is the transitive closure of its roots.
            let mut visited: HashSet<Node> = roots.iter().cloned().collect();
            let mut queue: Vec<Node> = roots;
            while let Some(r) = queue.pop() {
                if let Some(i) = self.info_of(&r) {
                    if seen.insert(i.pkg.id.clone()) {
                        pkgs.push(i.pkg.clone());
                    }
                }
                // SkyQuery's universe is the unfiltered closure.
                for d in self.unfiltered_direct_deps(&r).unwrap_or_default() {
                    if visited.insert(d.clone()) {
                        queue.push(d);
                    }
                }
            }
        }
        let mut out = Vec::new();
        for p in pkgs {
            let bf = Self::build_file_label(&p);
            let loads = self.transitive_bzl_loads(&p);
            if (workspace_seed && p.id.repository().is_main())
                || files.contains(&bf)
                || files.iter().any(|f| loads.contains(f))
            {
                self.buildfiles_targets.borrow_mut().insert(bf.clone());
                out.push(node(&bf));
            }
        }
        Ok(out)
    }

    fn strict_test_suite(&self) -> bool {
        self.opts.strict_test_suite
    }

    fn strict_universe(&self) -> bool {
        self.opts.sky
    }

    fn is_sky_query(&self) -> bool {
        self.opts.sky
    }

    fn unfiltered_direct_deps(&mut self, n: &Node) -> Option<Vec<Node>> {
        let Ok(info) = self.info(&n.label) else {
            return Some(Vec::new());
        };
        let mut raw: Vec<Label> = Vec::new();
        match &info.target {
            Target::Rule(r) => {
                for (l, _) in rule_deps_with_aspect_env(
                    Some(self),
                    r,
                    true,
                    true,
                    true,
                    &self.opts.aspect_deps,
                ) {
                    raw.push(l);
                }
            }
            Target::OutputFile {
                generating_rule, ..
            } => raw.push(generating_rule.clone()),
            Target::InputFile { .. } => {
                for l in visibility_group_labels(&self.visibility_labels(&info)) {
                    raw.push(l);
                }
            }
            Target::PackageGroup { label, .. } => {
                if let Some(incl) = info.pkg.group_includes.get(label.name()) {
                    raw.extend(incl.iter().cloned());
                }
            }
            Target::EnvironmentGroup { .. } => {}
        }
        let mut out = Vec::new();
        for l in raw {
            if self.info(&l).is_ok() {
                out.push(node(&l));
            }
        }
        Some(out)
    }

    fn output_format_hint(&self) -> &str {
        &self.output_format
    }

    fn order_output_hint(&self) -> Option<crate::format::OrderOutput> {
        self.order_output
    }
}

/// `--query_file`/residue joining and other command-line helpers live in the server.
pub fn sorted_labels(set: &[Node]) -> Vec<Node> {
    let mut v = set.to_vec();
    v.sort_by(|a, b| crate::engine::label_cmp(&a.label, &b.label));
    v
}

/// Adds package-level information used by the `package` and `location` formatters.
pub fn package_display(l: &Label) -> String {
    let id = l.package_identifier().canonical_form();
    id.strip_prefix("//")
        .map(std::string::ToString::to_string)
        .unwrap_or(id)
}

#[allow(dead_code)]
fn _unused(_: BTreeMap<String, String>, _: Arg) {}
