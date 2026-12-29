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

//! Starlark configuration transitions (`transition(implementation, inputs, outputs)`) and
//! the native exec transition. Option keys are `//command_line_option:<name>` for native
//! options and canonical labels for Starlark build settings.

use crate::build_setting_type::BuildSettingType;
use crate::{BuildConfigurationKey, EXPLICIT_IN_OUTPUT_PATH};
use std::collections::BTreeMap;
use zel_starlark::{BigInt, EvalContext, Value};

const CLO: &str = "//command_line_option:";

fn to_list_value(items: Vec<String>) -> Value {
    Value::List(std::sync::Arc::new(std::sync::Mutex::new(
        zel_starlark::StarlarkList::new(items.into_iter().map(Value::String).collect()),
    )))
}

fn env_var_raw(var: &zel_util::action_env::EnvVar) -> String {
    match var {
        zel_util::action_env::EnvVar::Set(n, v) => format!("{n}={v}"),
        zel_util::action_env::EnvVar::Inherit(n) => n.clone(),
        zel_util::action_env::EnvVar::Unset(n) => format!("={n}"),
    }
}

/// Reads the current value of setting `key` from `cfg`.
pub fn setting_value(cfg: &BuildConfigurationKey, key: &str) -> Value {
    if let Some(name) = key.strip_prefix(CLO) {
        return match name {
            "compilation_mode" => Value::String(cfg.compilation_mode.clone()),
            "cpu" => Value::String(cfg.cpu.clone()),
            "host_cpu" => Value::String(
                cfg.options
                    .get("host_cpu")
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| crate::build_options::auto_host_cpu().to_string()),
            ),
            "platforms" => Value::List(std::sync::Arc::new(std::sync::Mutex::new(
                zel_starlark::StarlarkList::new(
                    cfg.platforms
                        .iter()
                        .map(|p| Value::String(p.clone()))
                        .collect(),
                ),
            ))),
            "define" => Value::List(std::sync::Arc::new(std::sync::Mutex::new(
                zel_starlark::StarlarkList::new(
                    cfg.user_defines
                        .iter()
                        .map(|(k, v)| Value::String(format!("{k}={v}")))
                        .collect(),
                ),
            ))),
            "action_env" | "host_action_env" | "test_env" if !cfg.has_options_override(name) => {
                let vars = match name {
                    "action_env" => &cfg.env.action_env,
                    "host_action_env" => &cfg.env.host_action_env,
                    _ => &cfg.env.test_env,
                };
                to_list_value(vars.iter().map(env_var_raw).collect())
            }
            other if is_list_option(other) => {
                if crate::build_options::find_option(other)
                    .is_some_and(|(_, opt)| opt.java_type.contains("PerLabelOptions"))
                {
                    if cfg.is_exec {
                        if other == "per_file_copt" {
                            if let Some(raw) = cfg.options.get("per_file_copt") {
                                return to_list_value(crate::build_options::decode_unsplit_list(
                                    raw,
                                ));
                            }
                            if cfg.has_options_override("host_per_file_copt") {
                                let raw = cfg
                                    .options
                                    .get("host_per_file_copt")
                                    .map(String::as_str)
                                    .unwrap_or("");
                                return to_list_value(crate::build_options::decode_unsplit_list(
                                    raw,
                                ));
                            }
                            if let Some(n) = cfg.native.get("host_per_file_copt") {
                                if !n.raw.is_empty() {
                                    return to_list_value(
                                        crate::build_options::decode_unsplit_list(&n.raw),
                                    );
                                }
                            }
                        } else if other == "per_file_ltobackendopt" {
                            if let Some(raw) = cfg.options.get("per_file_ltobackendopt") {
                                return to_list_value(crate::build_options::decode_unsplit_list(
                                    raw,
                                ));
                            }
                        } else if cfg.has_options_override(other) {
                            let raw = cfg.options.get(other).map(String::as_str).unwrap_or("");
                            return to_list_value(crate::build_options::decode_unsplit_list(raw));
                        } else if let Some(n) = cfg.native.get(other) {
                            if !n.raw.is_empty() {
                                return to_list_value(crate::build_options::decode_unsplit_list(
                                    &n.raw,
                                ));
                            }
                        }
                    } else if cfg.has_options_override(other) {
                        let raw = cfg.options.get(other).map(String::as_str).unwrap_or("");
                        return to_list_value(crate::build_options::decode_unsplit_list(raw));
                    } else if let Some(n) = cfg.native.get(other) {
                        if !n.raw.is_empty() {
                            return to_list_value(crate::build_options::decode_unsplit_list(
                                &n.raw,
                            ));
                        }
                    }
                    return match cfg.build_options_arc().get(other) {
                        Some(crate::build_options::ConfigValue::List(l)) => to_list_value(
                            l.iter()
                                .map(|e| crate::starlark_rule::reverse_per_label_for_starlark(e))
                                .collect(),
                        ),
                        _ => to_list_value(Vec::new()),
                    };
                }
                if cfg.has_options_override(other) {
                    let raw = cfg.options.get(other).map(String::as_str).unwrap_or("");
                    let splits_commas =
                        crate::build_options::find_option(other).is_some_and(|(_, opt)| {
                            crate::build_options::splits_commas_in_options_map(other, opt)
                        });
                    let items = if splits_commas {
                        raw.split(',')
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    } else {
                        crate::build_options::decode_unsplit_list(raw)
                    };
                    to_list_value(items)
                } else {
                    match cfg.build_options_arc().get(other) {
                        Some(crate::build_options::ConfigValue::List(l)) => {
                            to_list_value(l.clone())
                        }
                        _ => to_list_value(Vec::new()),
                    }
                }
            }
            other => match cfg.options.get(other) {
                // A reset (or literal `null`) on a null-default option reads as unset.
                Some(v)
                    if v == crate::NULL_VALUE
                        || (v == "null"
                            && crate::build_options::find_option(other)
                                .is_some_and(|(_, o)| o.default == "null")) =>
                {
                    Value::String(String::new())
                }
                Some(v) => Value::String(v.clone()),
                None => match cfg.build_options_arc().get(other) {
                    Some(crate::build_options::ConfigValue::Scalar(s)) => Value::String(s.clone()),
                    _ => Value::String(String::new()),
                },
            },
        };
    }
    match cfg.flag_values.get(key) {
        Some(v) => Value::String(v.clone()),
        None => Value::None,
    }
}

fn stringify(v: &Value) -> Result<String, String> {
    Ok(match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Label(l) => l.canonical_form(),
        Value::Set(s) => s
            .lock()
            .unwrap()
            .elements
            .iter()
            .map(stringify)
            .collect::<Result<Vec<_>, _>>()?
            .join(","),
        Value::List(_) | Value::Tuple(_) => zel_starlark::eval::builtins::value_to_sequence(v)
            .map_err(|e| e.0)?
            .iter()
            .map(stringify)
            .collect::<Result<Vec<_>, _>>()?
            .join(","),
        other => {
            return Err(format!(
                "cannot use value of type '{}' as a build setting value",
                other.type_name()
            ))
        }
    })
}

/// Keeps `cfg.env` (the structured environment options) in step with a transition writing one of
/// the environment-related native options.
fn sync_env_config(cfg: &mut BuildConfigurationKey, name: &str, value: &Value) {
    let list = |v: &Value| -> Vec<zel_util::action_env::EnvVar> {
        let items = match v {
            Value::List(_) | Value::Tuple(_) => {
                zel_starlark::eval::builtins::value_to_sequence(v).unwrap_or_default()
            }
            other => vec![other.clone()],
        };
        items
            .iter()
            .filter_map(|i| stringify(i).ok())
            .filter_map(|s| str::parse::<zel_util::action_env::EnvVar>(&s).ok())
            .collect()
    };
    match name {
        "action_env" => cfg.env.action_env = list(value),
        "host_action_env" => cfg.env.host_action_env = list(value),
        "test_env" => cfg.env.test_env = list(value),
        "incompatible_strict_action_env" => {
            if let Value::Bool(b) = value {
                cfg.env.strict_action_env = *b;
            }
        }
        _ => {}
    }
}

/// Native options holding lists (`List.toString` rendering in the `ST-<hash>` input).
fn is_list_option(name: &str) -> bool {
    if let Some((_, opt)) = crate::build_options::find_option(name) {
        return crate::build_options::is_list_option(opt);
    }
    matches!(name, "ltoopt")
}

fn stringify_list_items(v: &Value) -> Result<Vec<String>, String> {
    match v {
        Value::None => Ok(Vec::new()),
        Value::Set(s) => s.lock().unwrap().elements.iter().map(stringify).collect(),
        Value::List(_) | Value::Tuple(_) => zel_starlark::eval::builtins::value_to_sequence(v)
            .map_err(|e| e.0)?
            .iter()
            .map(stringify)
            .collect(),
        other => {
            let item = stringify(other)?;
            Ok(if item.is_empty() {
                Vec::new()
            } else {
                vec![item]
            })
        }
    }
}

/// Java `toString` rendering of a build-setting value, as hashed by
/// `OutputPathMnemonicComputer.hashChosenOptions`.
pub fn render_java(v: &Value, native_list: bool) -> Result<String, String> {
    Ok(match v {
        Value::Set(s) => {
            let items = s
                .lock()
                .unwrap()
                .elements
                .iter()
                .map(|x| render_java(x, false))
                .collect::<Result<Vec<_>, _>>()?;
            crate::render_list(&items)
        }
        Value::List(_) | Value::Tuple(_) => {
            let items = zel_starlark::eval::builtins::value_to_sequence(v)
                .map_err(|e| e.0)?
                .iter()
                .map(|x| render_java(x, false))
                .collect::<Result<Vec<_>, _>>()?;
            crate::render_list(&items)
        }
        other if native_list => crate::render_list(&[stringify(other)?]),
        other => stringify(other)?,
    })
}

/// Writes `value` for `key` into `cfg`, recording the difference to the baseline configuration
/// in `transition_changes` (`OptionsDiff`; `cpu`/`compilation_mode`/`platform_suffix` are
/// explicit in the directory name and excluded).
pub fn set_setting(
    cfg: &mut BuildConfigurationKey,
    key: &str,
    value: &Value,
) -> Result<(), String> {
    let name = key.strip_prefix(CLO);
    // A Starlark flag whose input had no explicit value reads as None; passing that through
    // leaves the flag at its default.
    if name.is_none() && matches!(value, Value::None) {
        return Ok(());
    }
    let before = setting_value(cfg, key);
    let native_list = name.map(is_list_option).unwrap_or(false);
    let before_java = match (&before, name) {
        (Value::None, _) => None,
        (Value::String(s), Some(_)) if s.is_empty() && !native_list => None,
        (b, _) => Some(render_java(b, native_list)?),
    };
    // `FunctionTransitionUtil.applyAndValidate` converts `None` for a native option to Java
    // `null`, which resets an option whose default is `null` (e.g. `fdo_optimize`).
    if let (Some(name), Value::None) = (name, value) {
        let null_default = crate::build_options::find_option(name)
            .is_some_and(|(_, o)| o.default == "null" && !crate::build_options::is_list_option(o));
        if !null_default {
            return Err(format!(
                "cannot use value of type '{}' as a build setting value",
                value.type_name()
            ));
        }
        if before_java.is_none() && cfg.options.get(name).is_none_or(|v| v == crate::NULL_VALUE) {
            // Already unset: no change to record.
            return Ok(());
        }
        if before_java.is_some()
            && cfg
                .option_str("experimental_output_directory_naming_scheme")
                .is_some_and(|v| v.eq_ignore_ascii_case("legacy"))
        {
            cfg.affected_by_starlark_transition.insert(key.to_string());
        }
        cfg.options
            .insert(name.to_string(), crate::NULL_VALUE.to_string());
        if cfg.is_exec {
            cfg.post_exec
                .insert(name.to_string(), crate::NULL_VALUE.to_string());
        }
        if EXPLICIT_IN_OUTPUT_PATH.contains(&key) {
            return Ok(());
        }
        let baseline = cfg
            .transition_baseline
            .entry(key.to_string())
            .or_insert(before_java)
            .clone();
        if baseline.is_none() {
            cfg.transition_changes.remove(key);
        } else {
            cfg.transition_changes
                .insert(key.to_string(), crate::NULL_VALUE.to_string());
        }
        return Ok(());
    }
    let s = stringify(value)?;
    let new_java = render_java(value, native_list)?;
    if let Some(name) = name {
        match name {
            "compilation_mode" => cfg.compilation_mode = s,
            "cpu" => cfg.cpu = s,
            "platforms" => {
                cfg.platforms = s
                    .split(',')
                    .filter(|x| !x.is_empty())
                    .map(str::to_string)
                    .collect()
            }
            "define" => {
                cfg.user_defines.clear();
                for d in s.split(',').filter(|x| !x.is_empty()) {
                    let (k, v) = d.split_once('=').unwrap_or((d, ""));
                    cfg.user_defines.insert(k.to_string(), v.to_string());
                }
            }
            other => {
                let stored = match crate::build_options::find_option(other) {
                    Some((_, opt))
                        if crate::build_options::is_list_option(opt)
                            && !crate::build_options::splits_commas_in_options_map(other, opt) =>
                    {
                        let items = stringify_list_items(value)?;
                        crate::build_options::encode_unsplit_list(&items)
                    }
                    _ => s,
                };
                cfg.options.insert(other.to_string(), stored.clone());
                if cfg.is_exec {
                    cfg.post_exec.insert(other.to_string(), stored);
                }
                sync_env_config(cfg, other, value);
            }
        }
    } else {
        cfg.flag_list_values.remove(key);
        cfg.flag_values.insert(key.to_string(), s);
    }
    // `FunctionTransitionUtil.updateAffectedByStarlarkTransition` (legacy naming scheme only).
    if before_java.as_deref() != Some(new_java.as_str())
        && cfg
            .option_str("experimental_output_directory_naming_scheme")
            .is_some_and(|v| v.eq_ignore_ascii_case("legacy"))
    {
        cfg.affected_by_starlark_transition.insert(key.to_string());
    }
    if EXPLICIT_IN_OUTPUT_PATH.contains(&key) {
        return Ok(());
    }
    let baseline = cfg
        .transition_baseline
        .entry(key.to_string())
        .or_insert(before_java)
        .clone();
    if baseline.as_deref() == Some(new_java.as_str())
        || (baseline.is_none()
            && !native_list
            && matches!(new_java.as_str(), "" | "false")
            && name.is_some())
    {
        cfg.transition_changes.remove(key);
    } else {
        cfg.transition_changes.insert(key.to_string(), new_java);
    }
    Ok(())
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(x) => zel_starlark::eval::builtins::value_to_sequence(x)
            .unwrap_or_default()
            .iter()
            .filter_map(|e| match e {
                Value::String(s) => Some(s.clone()),
                Value::Label(l) => Some(l.canonical_form()),
                _ => None,
            })
            .collect(),
        None => Vec::new(),
    }
}

/// Normalizes a transition key: `//command_line_option:x` stays, `--x` is rejected by Bazel.
fn norm_key(k: &str) -> String {
    k.to_string()
}

fn parse_transition_ctx<F: zel_util::compact_map::FieldLookup<Value>>(
    fields: &F,
) -> Option<(
    zel_cmdline::PackageIdentifier,
    zel_cmdline::RepositoryMapping,
)> {
    let pkg_str = fields.field("_defining_pkg").and_then(|v| v.as_str())?;
    let pkg = zel_cmdline::Label::parse_canonical(&format!("{pkg_str}:_"))
        .ok()?
        .package_identifier()
        .clone();
    let mut entries = std::collections::HashMap::new();
    if let Some(Value::Dict(d)) = fields.field("_repo_map") {
        for (k, v) in d.lock().unwrap().items() {
            if let (Some(ks), Some(vs)) = (k.as_str(), v.as_str()) {
                entries.insert(
                    ks.to_string(),
                    zel_cmdline::RepositoryName::create_unvalidated(vs),
                );
            }
        }
    }
    let mapping = zel_cmdline::RepositoryMapping::new(entries, pkg.repository().clone());
    Some((pkg, mapping))
}

fn canonicalize_setting(
    raw: &str,
    ctx: Option<&(
        zel_cmdline::PackageIdentifier,
        zel_cmdline::RepositoryMapping,
    )>,
) -> Result<String, String> {
    if raw.starts_with(CLO) {
        return Ok(raw.to_string());
    }
    if let Some((pkg, mapping)) = ctx {
        let lbl = zel_cmdline::Label::parse_with_package_context(raw, pkg, mapping)
            .map_err(|e| format!("Malformed label in transition: '{raw}': {e}"))?;
        return Ok(lbl.canonical_form());
    }
    Ok(zel_cmdline::Label::parse_canonical(raw)
        .map(|l| l.canonical_form())
        .unwrap_or_else(|_| raw.to_string()))
}

/// Canonical settings (inputs, then outputs) a Starlark transition reads or writes, including
/// every step of a composed transition: `//command_line_option:<flag>` for native flags and the
/// canonical label of a Starlark build setting. Relative and apparent-repository labels are
/// resolved in the transition's defining package (`StarlarkTransition.getInputs/getOutputs`).
pub fn transition_setting_names(t: &Value) -> Vec<String> {
    let Value::Struct(s) = t else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(Value::List(chain)) = s.fields.get("_composed_transitions") {
        for step in &chain.lock().unwrap().elements {
            out.extend(transition_setting_names(step));
        }
    }
    let tctx = parse_transition_ctx(&s.fields);
    for field in ["inputs", "outputs"] {
        for raw in str_list(s.fields.get(field)) {
            if let Ok(c) = canonicalize_setting(&raw, tctx.as_ref()) {
                let native = format!("@@{CLO}");
                out.push(match c.strip_prefix(&native) {
                    Some(flag) => format!("{CLO}{flag}"),
                    None => c,
                });
            }
        }
    }
    out
}

#[derive(Clone, Debug)]
struct BuildSettingSpec {
    resolved_key: String,
    ty: BuildSettingType,
    allow_multiple: bool,
    default_attr: Option<zel_packages::attr::AttrValue>,
    setting_ctx: Option<(
        zel_cmdline::PackageIdentifier,
        zel_cmdline::RepositoryMapping,
    )>,
}

fn resolve_build_setting(
    key: &str,
    cfg: &BuildConfigurationKey,
    resolver: Option<&dyn crate::starlark_rule::DepResolver>,
) -> Result<Option<BuildSettingSpec>, String> {
    let effective_key: String = if let Some(alias_name) = key.strip_prefix(CLO) {
        if let Some(target_label) = cfg.flag_alias_target(alias_name) {
            target_label
        } else {
            return Ok(None);
        }
    } else {
        key.to_string()
    };
    let key = effective_key.as_str();
    let Some(r) = resolver else {
        return Ok(None);
    };
    let Some(loader) = r.package_loader() else {
        return Ok(None);
    };
    let mut cur = zel_cmdline::Label::parse_canonical(key).map_err(|e| e.to_string())?;
    let mut seen = Vec::new();
    let mk_setting_ctx = |lbl: &zel_cmdline::Label| {
        let pkg = lbl.package_identifier().clone();
        let entries = r
            .repo_mapping_entries(pkg.repository().name())
            .into_iter()
            .map(|(a, c)| (a, zel_cmdline::RepositoryName::create_unvalidated(c)))
            .collect();
        let mapping = zel_cmdline::RepositoryMapping::new(entries, pkg.repository().clone());
        Some((pkg, mapping))
    };
    for _ in 0..32 {
        if seen.contains(&cur) {
            return Err(format!("cycle in alias chain for build setting '{key}'"));
        }
        seen.push(cur.clone());
        let pkg = loader
            .load_package(cur.package_identifier())
            .map_err(|e| e.message)?;
        let target = pkg.get_target(cur.name(), &*loader.config().lookup.fs)?;
        let zel_packages::Target::Rule(rule) = target else {
            return Err(format!(
                "attempting to transition on '{key}' which is not a build setting"
            ));
        };
        if rule.rule_class == "alias" {
            match rule.attr_or_default("actual") {
                Some(zel_packages::attr::AttrValue::Label(Some(next))) => {
                    cur = next;
                    continue;
                }
                _ => {
                    return Err(format!(
                        "attempting to transition on '{key}' which is not a build setting"
                    ));
                }
            }
        }
        if rule.rule_class == "label_flag" || rule.rule_class == "label_setting" {
            return Ok(Some(BuildSettingSpec {
                resolved_key: cur.canonical_form(),
                ty: BuildSettingType::Label,
                allow_multiple: false,
                default_attr: rule.attr_or_default("build_setting_default"),
                setting_ctx: mk_setting_ctx(&cur),
            }));
        }
        if rule.rule_class == "config_feature_flag" {
            return Ok(Some(BuildSettingSpec {
                resolved_key: cur.canonical_form(),
                ty: BuildSettingType::String,
                allow_multiple: false,
                default_attr: rule.attr_or_default("default_value"),
                setting_ctx: mk_setting_ctx(&cur),
            }));
        }
        let Some(rc) = rule.extra.rule_class.as_ref() else {
            return Err(format!(
                "attempting to transition on '{key}' which is not a build setting"
            ));
        };
        if !rc.build_setting {
            return Err(format!(
                "attempting to transition on '{key}' which is not a build setting"
            ));
        }
        let (ty, allow_multiple) = match rc
            .starlark
            .as_ref()
            .and_then(|s| s.kwargs.get("build_setting"))
        {
            Some(Value::Struct(s)) => (
                match s.fields.get("_build_setting") {
                    Some(Value::String(t)) => BuildSettingType::from_decl(t),
                    _ => BuildSettingType::String,
                },
                matches!(s.fields.get("allow_multiple"), Some(Value::Bool(true))),
            ),
            _ => (BuildSettingType::String, false),
        };
        let default_attr = rule.attr_or_default("build_setting_default");
        return Ok(Some(BuildSettingSpec {
            resolved_key: cur.canonical_form(),
            ty,
            allow_multiple,
            default_attr,
            setting_ctx: mk_setting_ctx(&cur),
        }));
    }
    Err(format!("alias depth exceeded for build setting '{key}'"))
}

fn default_value_for_spec(spec: &BuildSettingSpec) -> Value {
    use zel_packages::attr::AttrValue;
    let scalar = match &spec.default_attr {
        Some(AttrValue::Str(s)) => Value::String(s.clone()),
        Some(AttrValue::Int(i)) => Value::Int(BigInt::from_i64(*i)),
        Some(AttrValue::Bool(b)) => Value::Bool(*b),
        Some(AttrValue::Label(Some(l))) => Value::Label(l.clone()),
        Some(AttrValue::StrList(l)) => {
            if spec.ty == BuildSettingType::StringSet {
                let mut set = zel_starlark::StarlarkSet::new();
                for s in l {
                    let _ = set.add(Value::String(s.clone()));
                }
                let val = Value::Set(std::sync::Arc::new(std::sync::Mutex::new(set)));
                val.freeze();
                val
            } else {
                Value::List(std::sync::Arc::new(std::sync::Mutex::new(
                    zel_starlark::StarlarkList::new(
                        l.iter().map(|s| Value::String(s.clone())).collect(),
                    ),
                )))
            }
        }
        _ => match spec.ty {
            BuildSettingType::Int => Value::Int(BigInt::from_i64(0)),
            BuildSettingType::Bool => Value::Bool(false),
            BuildSettingType::StringList => Value::List(std::sync::Arc::new(
                std::sync::Mutex::new(zel_starlark::StarlarkList::new(vec![])),
            )),
            BuildSettingType::StringSet => {
                let val = Value::Set(std::sync::Arc::new(std::sync::Mutex::new(
                    zel_starlark::StarlarkSet::new(),
                )));
                val.freeze();
                val
            }
            BuildSettingType::Label => Value::None,
            BuildSettingType::String | BuildSettingType::LabelList => Value::String(String::new()),
        },
    };
    if spec.allow_multiple && !matches!(scalar, Value::List(_)) {
        Value::List(std::sync::Arc::new(std::sync::Mutex::new(
            zel_starlark::StarlarkList::new(vec![scalar]),
        )))
    } else {
        scalar
    }
}

fn setting_value_with_spec(
    cfg: &BuildConfigurationKey,
    key: &str,
    spec: Option<&BuildSettingSpec>,
) -> Result<Value, String> {
    let Some(spec) = spec else {
        return Ok(setting_value(cfg, key));
    };
    if let Some(raw) = cfg.flag_values.get(&spec.resolved_key) {
        if let Some(items) = cfg.flag_list_values.get(&spec.resolved_key) {
            let values: Vec<Value> = items
                .iter()
                .map(|part| {
                    if spec.allow_multiple {
                        crate::starlark_rule::convert_flag_value(spec.ty, part)
                    } else {
                        Ok(Value::String(part.clone()))
                    }
                })
                .collect::<Result<_, _>>()?;
            if spec.ty == BuildSettingType::StringSet && !spec.allow_multiple {
                let set = zel_starlark::StarlarkSet::from_elements(values).map_err(|e| e.0)?;
                let val = Value::Set(std::sync::Arc::new(std::sync::Mutex::new(set)));
                val.freeze();
                return Ok(val);
            }
            return Ok(Value::List(std::sync::Arc::new(std::sync::Mutex::new(
                zel_starlark::StarlarkList::new(values),
            ))));
        }
        if spec.ty == BuildSettingType::StringSet {
            let mut set = zel_starlark::StarlarkSet::new();
            for part in raw.split(',').filter(|s| !s.is_empty()) {
                let _ = set.add(Value::String(part.to_string()));
            }
            let val = Value::Set(std::sync::Arc::new(std::sync::Mutex::new(set)));
            val.freeze();
            return Ok(val);
        }
        if spec.allow_multiple || spec.ty == BuildSettingType::StringList {
            let mut items = Vec::new();
            for part in raw.split(',').filter(|s| !s.is_empty()) {
                if let Ok(v) = crate::starlark_rule::convert_flag_value(spec.ty, part) {
                    items.push(v);
                }
            }
            return Ok(Value::List(std::sync::Arc::new(std::sync::Mutex::new(
                zel_starlark::StarlarkList::new(items),
            ))));
        }
        if let Ok(v) = crate::starlark_rule::convert_flag_value(spec.ty, raw) {
            return Ok(v);
        }
    }
    Ok(default_value_for_spec(spec))
}

fn validate_scalar_for_spec(
    key: &str,
    ty: BuildSettingType,
    v: &Value,
    tctx: Option<&(
        zel_cmdline::PackageIdentifier,
        zel_cmdline::RepositoryMapping,
    )>,
) -> Result<String, String> {
    match ty {
        BuildSettingType::String => match v {
            Value::String(s) => Ok(s.clone()),
            other => Err(format!(
                "expected value of type 'string' for {key}, but got {} ({})",
                other.repr(),
                other.type_name()
            )),
        },
        BuildSettingType::Int => match v {
            Value::Int(i) => {
                let n = i
                    .to_i64()
                    .and_then(|v| i32::try_from(v).ok())
                    .ok_or_else(|| {
                        format!(
                            "signed 32-bit int expected for {key}, got out-of-range value {}",
                            i
                        )
                    })?;
                Ok(n.to_string())
            }
            other => Err(format!(
                "expected value of type 'int' for {key}, but got {} ({})",
                other.repr(),
                other.type_name()
            )),
        },
        BuildSettingType::Bool => match v {
            Value::Bool(b) => Ok(if *b { "true" } else { "false" }.to_string()),
            Value::Int(i) if i.to_i64() == Some(0) => Ok("false".to_string()),
            Value::Int(i) if i.to_i64() == Some(1) => Ok("true".to_string()),
            other => Err(format!(
                "expected value of type 'bool' for {key}, but got {} ({})",
                other.repr(),
                other.type_name()
            )),
        },
        BuildSettingType::Label => match v {
            Value::Label(l) => Ok(l.canonical_form()),
            Value::String(s) => canonicalize_setting(s, tctx),
            other => Err(format!(
                "expected value of type 'Label' for {key}, but got {} ({})",
                other.repr(),
                other.type_name()
            )),
        },
        BuildSettingType::StringList
        | BuildSettingType::StringSet
        | BuildSettingType::LabelList => stringify(v),
    }
}

fn set_setting_with_spec(
    cfg: &mut BuildConfigurationKey,
    key: &str,
    value: &Value,
    spec: Option<&BuildSettingSpec>,
    tctx: Option<&(
        zel_cmdline::PackageIdentifier,
        zel_cmdline::RepositoryMapping,
    )>,
) -> Result<(), String> {
    let Some(spec) = spec else {
        return set_setting(cfg, key, value);
    };
    if matches!(value, Value::None) {
        return Ok(());
    }
    let resolved = &spec.resolved_key;
    let eff_ctx = spec.setting_ctx.as_ref().or(tctx);
    let mut list_new = None;
    let raw_new = if spec.allow_multiple {
        if !matches!(value, Value::List(_) | Value::Tuple(_)) {
            return Err(format!(
                "'{resolved}' allows multiple values and must be set in transition using a starlark list instead of single value '{}'",
                value.repr()
            ));
        }
        let seq = zel_starlark::eval::builtins::value_to_sequence(value).map_err(|e| e.0)?;
        let mut parts = Vec::with_capacity(seq.len());
        for item in &seq {
            parts.push(validate_scalar_for_spec(key, spec.ty, item, eff_ctx)?);
        }
        let raw = parts.join(",");
        list_new = Some(parts);
        raw
    } else if spec.ty == BuildSettingType::StringList {
        if !matches!(value, Value::List(_) | Value::Tuple(_)) {
            return Err(format!(
                "expected value of type 'list(string)' for {key}, but got {} ({})",
                value.repr(),
                value.type_name()
            ));
        }
        let seq = zel_starlark::eval::builtins::value_to_sequence(value).map_err(|e| e.0)?;
        let mut parts = Vec::with_capacity(seq.len());
        for item in &seq {
            parts.push(validate_scalar_for_spec(
                key,
                BuildSettingType::String,
                item,
                eff_ctx,
            )?);
        }
        let raw = parts.join(",");
        list_new = Some(parts);
        raw
    } else if spec.ty == BuildSettingType::StringSet {
        let items: Vec<Value> = match value {
            Value::Set(s) => s.lock().unwrap().elements.clone(),
            Value::List(_) | Value::Tuple(_) => {
                zel_starlark::eval::builtins::value_to_sequence(value).map_err(|e| e.0)?
            }
            other => {
                return Err(format!(
                    "expected value of type 'set(string)' for {key}, but got {} ({})",
                    other.repr(),
                    other.type_name()
                ))
            }
        };
        let mut seen = Vec::new();
        for item in &items {
            let s = validate_scalar_for_spec(key, BuildSettingType::String, item, tctx)?;
            if !seen.contains(&s) {
                seen.push(s);
            }
        }
        let raw = seen.join(",");
        list_new = Some(seen);
        raw
    } else {
        validate_scalar_for_spec(key, spec.ty, value, eff_ctx)?
    };

    let def_val = default_value_for_spec(spec);
    let def_rendered = if matches!(def_val, Value::None) {
        String::new()
    } else if let Value::Set(s) = &def_val {
        let elems: Vec<String> = s
            .lock()
            .unwrap()
            .elements
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        format!("[{}]", elems.join(", "))
    } else {
        render_java(&def_val, false)?
    };
    let new_rendered = match &list_new {
        Some(items) => format!("[{}]", items.join(", ")),
        None => crate::starlark_rule::render_flag_value(spec.ty, &raw_new),
    };
    let before_val = setting_value_with_spec(cfg, key, Some(spec))?;
    let before_java = if cfg.flag_values.contains_key(resolved) {
        if let Value::Set(s) = &before_val {
            let elems: Vec<String> = s
                .lock()
                .unwrap()
                .elements
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            Some(format!("[{}]", elems.join(", ")))
        } else {
            Some(render_java(&before_val, false)?)
        }
    } else {
        None
    };

    cfg.flag_transition_baseline
        .entry(resolved.clone())
        .or_insert_with(|| {
            cfg.flag_values.get(resolved).map(|v| {
                (
                    v.clone(),
                    spec.ty,
                    cfg.flag_list_values.get(resolved).cloned(),
                )
            })
        });
    let is_default = match (&list_new, &def_val) {
        (Some(items), Value::Set(set)) => {
            let default = set.lock().unwrap();
            items.len() == default.elements.len()
                && items
                    .iter()
                    .all(|item| default.elements.iter().any(|v| v.as_str() == Some(item)))
        }
        (Some(items), Value::List(_) | Value::Tuple(_)) => {
            let default =
                zel_starlark::eval::builtins::value_to_sequence(&def_val).map_err(|e| e.0)?;
            let default = default
                .iter()
                .map(stringify)
                .collect::<Result<Vec<_>, _>>()?;
            items == &default
        }
        _ => new_rendered == def_rendered,
    };
    if is_default {
        cfg.flag_values.remove(resolved);
        cfg.flag_list_values.remove(resolved);
        cfg.flag_types.remove(resolved);
    } else {
        cfg.flag_values.insert(resolved.clone(), raw_new);
        if let Some(items) = list_new {
            cfg.flag_list_values.insert(resolved.clone(), items);
        } else {
            cfg.flag_list_values.remove(resolved);
        }
        cfg.flag_types.insert(resolved.clone(), spec.ty);
    }

    // `FunctionTransitionUtil.updateAffectedByStarlarkTransition` (legacy naming scheme only).
    // An unset flag reads as its default, so writing the default is not a change.
    if before_java.as_deref() != Some(new_rendered.as_str())
        && !(before_java.is_none() && is_default)
        && cfg
            .option_str("experimental_output_directory_naming_scheme")
            .is_some_and(|v| v.eq_ignore_ascii_case("legacy"))
    {
        cfg.affected_by_starlark_transition.insert(resolved.clone());
    }
    let baseline = cfg
        .transition_baseline
        .entry(resolved.clone())
        .or_insert(before_java)
        .clone();
    if baseline.as_deref() == Some(new_rendered.as_str()) || (baseline.is_none() && is_default) {
        cfg.transition_changes.remove(resolved);
    } else {
        // A flag set back to its default is removed from the options, so the change that
        // `OutputPathMnemonicComputer` hashes is `<label>@null` (not `<label>=<default>`).
        let change = if is_default {
            crate::NULL_VALUE.to_string()
        } else {
            new_rendered
        };
        cfg.transition_changes.insert(resolved.clone(), change);
    }
    Ok(())
}

/// Applies the Starlark transition `trans` (the struct produced by `transition(...)`) to `cfg`.
/// `attrs` is the `attr` struct passed to rule-level/attribute transitions. A split transition
/// (implementation returning a dict of dicts) is an error here; see [`apply_transition_split`].
pub fn apply_transition(
    trans: &Value,
    cfg: &BuildConfigurationKey,
    attrs: Option<&Value>,
) -> Result<BuildConfigurationKey, String> {
    apply_transition_with_resolver(trans, cfg, attrs, None)
}

pub fn apply_transition_with_resolver(
    trans: &Value,
    cfg: &BuildConfigurationKey,
    attrs: Option<&Value>,
    resolver: Option<&dyn crate::starlark_rule::DepResolver>,
) -> Result<BuildConfigurationKey, String> {
    let mut v = apply_transition_split_with_resolver(trans, cfg, attrs, resolver)?;
    if v.len() == 1 {
        Ok(v.remove(0).1)
    } else {
        Err(
            "Rule transition only allowed to return a single transitioned configuration."
                .to_string(),
        )
    }
}

/// Applies a (possibly split) transition. Native non-split transitions (`config.exec()`,
/// `config.target()`, `config.none()`, feature-flag transitions) return a single entry with key
/// `None`. Starlark transitions (`transition(...)`, `analysis_test_transition(...)`) always behave
/// as split-capable transitions in Bazel (`StarlarkAttributeTransitionProvider.isSplit() == true`):
/// 1:1 outputs return a single entry with key `Some(String::new())` (Bazel's
/// `PATCH_TRANSITION_KEY`, mapped to `None` in `ctx.split_attr` and list-wrapped in `ctx.attr`),
/// and split outputs (`{"key": {setting: value, ...}, ...}`) return one entry per key in dict
/// order.
pub fn apply_transition_split(
    trans: &Value,
    cfg: &BuildConfigurationKey,
    attrs: Option<&Value>,
) -> Result<Vec<(Option<String>, BuildConfigurationKey)>, String> {
    apply_transition_split_with_resolver(trans, cfg, attrs, None)
}

/// Execution-platform resolution context (`AttributeTransitionData` +
/// `DependencyResolutionHelpers.getExecutionPlatformLabel`) used when evaluating `config.exec(...)`
/// transitions (standalone or composed via `.and_then(...)`).
#[derive(Clone, Copy)]
pub struct ExecTransitionContext<'a> {
    pub attr_name: &'a str,
    pub default_exec_platform: Option<&'a str>,
    pub exec_group_platforms: Option<&'a BTreeMap<String, String>>,
}

impl<'a> ExecTransitionContext<'a> {
    pub fn resolve_exec_platform(
        &self,
        exec_group: Option<&str>,
    ) -> Result<Option<&'a str>, String> {
        match exec_group {
            None => Ok(self.default_exec_platform),
            Some(g) => match self.exec_group_platforms {
                Some(groups) => match groups.get(g) {
                    Some(p) => Ok(Some(p.as_str())),
                    None => Err(format!(
                        "Attr '{}' declares a transition for non-existent exec group '{g}'",
                        self.attr_name
                    )),
                },
                None => Ok(self.default_exec_platform),
            },
        }
    }
}

fn compose_split_keys(key1: Option<&str>, key2: Option<String>) -> Option<String> {
    match (key1, key2) {
        (None, k) => k,
        (Some(a), None) => Some(a.to_string()),
        (Some(""), Some(b)) => Some(b),
        (Some(a), Some(b)) if b.is_empty() => Some(a.to_string()),
        (Some(a), Some(b)) => Some(format!("{a},{b}")),
    }
}

fn is_exec_transition_step(v: &Value) -> bool {
    matches!(
        v,
        Value::Struct(s)
            if s.fields.get("_build_setting").and_then(|v| v.as_str()) == Some("exec")
    )
}

pub fn apply_transition_split_with_resolver(
    trans: &Value,
    cfg: &BuildConfigurationKey,
    attrs: Option<&Value>,
    resolver: Option<&dyn crate::starlark_rule::DepResolver>,
) -> Result<Vec<(Option<String>, BuildConfigurationKey)>, String> {
    apply_transition_split_with_exec_ctx(trans, cfg, attrs, resolver, None)
}

/// Result of applying a transition: the split key and the resulting configuration of each split.
pub type TransitionResult = Vec<(Option<String>, BuildConfigurationKey)>;

/// Upper bound on memoized `(transition, attributes)` pairs.
const TRANSITION_CACHE_LIMIT: usize = 4096;

#[derive(Default)]
struct TransitionCacheInner {
    /// `(transition identity, attributes repr)` -> input configuration -> result. The first
    /// element of the value keeps the transition alive so its identity (address) is not reused.
    entries: std::collections::HashMap<
        (usize, String),
        (
            Value,
            std::collections::HashMap<BuildConfigurationKey, TransitionResult>,
        ),
    >,
}

/// Memo of Starlark transition results (`StarlarkTransitionCache`): applying the same
/// transition with the same attributes to the same configuration runs the implementation once.
#[derive(Default)]
pub struct TransitionCache {
    inner: std::sync::Mutex<TransitionCacheInner>,
    hits: std::sync::atomic::AtomicU64,
    misses: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for TransitionCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransitionCache")
            .field("stats", &self.stats())
            .finish()
    }
}

impl TransitionCache {
    /// `(hits, misses)` since creation or the last [`TransitionCache::clear`].
    pub fn stats(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.hits.load(Relaxed), self.misses.load(Relaxed))
    }

    pub fn clear(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.inner.lock().unwrap().entries.clear();
        self.hits.store(0, Relaxed);
        self.misses.store(0, Relaxed);
    }

    fn get(&self, id: &(usize, String), cfg: &BuildConfigurationKey) -> Option<TransitionResult> {
        use std::sync::atomic::Ordering::Relaxed;
        let found = self
            .inner
            .lock()
            .unwrap()
            .entries
            .get(id)
            .and_then(|(_, m)| m.get(cfg))
            .cloned();
        if found.is_some() {
            self.hits.fetch_add(1, Relaxed);
        } else {
            self.misses.fetch_add(1, Relaxed);
        }
        found
    }

    fn insert(
        &self,
        id: (usize, String),
        trans: &Value,
        cfg: &BuildConfigurationKey,
        result: &TransitionResult,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if inner.entries.len() >= TRANSITION_CACHE_LIMIT {
            inner.entries.clear();
        }
        inner
            .entries
            .entry(id)
            .or_insert_with(|| (trans.clone(), std::collections::HashMap::new()))
            .1
            .insert(cfg.clone(), result.clone());
    }
}

/// Whether `trans` is a plain Starlark transition (an `implementation` function) whose result
/// depends only on the input configuration and attributes, and so can be memoized.
fn memoizable_transition(s: &zel_starlark::StructValue) -> bool {
    s.fields.contains_key("implementation")
        && [
            "_composed_transitions",
            "_build_setting",
            "_feature_flag_transition_attr",
            "_analysis_test_transition",
            "_config_feature_flag_transition",
        ]
        .iter()
        .all(|k| !s.fields.contains_key(k))
}

pub fn apply_transition_split_with_exec_ctx(
    trans: &Value,
    cfg: &BuildConfigurationKey,
    attrs: Option<&Value>,
    resolver: Option<&dyn crate::starlark_rule::DepResolver>,
    exec_ctx: Option<&ExecTransitionContext<'_>>,
) -> Result<TransitionResult, String> {
    if let (Value::Struct(s), Some(cache)) = (trans, resolver.and_then(|r| r.transition_cache())) {
        if memoizable_transition(s) {
            let id = (
                std::sync::Arc::as_ptr(s) as usize,
                attrs.map(Value::repr).unwrap_or_default(),
            );
            if let Some(hit) = cache.get(&id, cfg) {
                return Ok(hit);
            }
            let result = apply_transition_split_uncached(trans, cfg, attrs, resolver, exec_ctx)?;
            cache.insert(id, trans, cfg, &result);
            return Ok(result);
        }
    }
    apply_transition_split_uncached(trans, cfg, attrs, resolver, exec_ctx)
}

fn apply_transition_split_uncached(
    trans: &Value,
    cfg: &BuildConfigurationKey,
    attrs: Option<&Value>,
    resolver: Option<&dyn crate::starlark_rule::DepResolver>,
    exec_ctx: Option<&ExecTransitionContext<'_>>,
) -> Result<TransitionResult, String> {
    let Value::Struct(s) = trans else {
        return Err(format!(
            "unsupported transition value of type '{}'",
            trans.type_name()
        ));
    };
    if let Some(Value::List(chain)) = s.fields.get("_composed_transitions") {
        let steps = chain.lock().unwrap().elements.clone();
        if steps
            .iter()
            .filter(|step| is_exec_transition_step(step))
            .count()
            > 1
        {
            return Err("can't compose two exec transitions".to_string());
        }
        let mut current: Vec<(Option<String>, BuildConfigurationKey)> = vec![(None, cfg.clone())];
        for step in &steps {
            let mut next = Vec::new();
            for (k0, c0) in current {
                for (k1, c1) in
                    apply_transition_split_with_exec_ctx(step, &c0, attrs, resolver, exec_ctx)?
                {
                    next.push((compose_split_keys(k0.as_deref(), k1), c1));
                }
            }
            current = next;
        }
        return Ok(current);
    }
    match s.fields.get("_build_setting").and_then(|v| v.as_str()) {
        Some("none") => {
            return Ok(vec![(None, cfg.to_core_only())]);
        }
        Some("target") => {
            return Ok(vec![(None, cfg.clone())]);
        }
        Some("exec") => {
            let exec_group = s.fields.get("exec_group").and_then(|v| v.as_str());
            let plat = match exec_ctx {
                Some(ec) => ec.resolve_exec_platform(exec_group)?,
                None => None,
            };
            let next_cfg = match plat {
                Some(p) => cfg.to_exec_for(p),
                None => cfg.to_exec(),
            };
            return Ok(vec![(None, next_cfg)]);
        }
        _ => {}
    }
    let tctx = parse_transition_ctx(&s.fields);
    if let Some(Value::String(attr_name)) = s.fields.get("_feature_flag_transition_attr") {
        let mut out = cfg.clone();
        if let Some(Value::Struct(attr_s)) = attrs {
            if let Some(Value::Dict(d)) = attr_s.fields.get(attr_name) {
                for (k, v) in d.lock().unwrap().items() {
                    let key_str = match &k {
                        Value::Label(l) => l.canonical_form(),
                        Value::String(st) => canonicalize_setting(st, tctx.as_ref())?,
                        _ => continue,
                    };
                    let spec = resolve_build_setting(&key_str, &out, resolver)?;
                    set_setting_with_spec(&mut out, &key_str, &v, spec.as_ref(), tctx.as_ref())?;
                }
            }
        }
        return Ok(vec![(None, out)]);
    }
    // `analysis_test_transition(settings = {...})`: sets the given build settings.
    if let Some(Value::Dict(d)) = s
        .fields
        .get("settings")
        .filter(|_| s.fields.contains_key("_analysis_test_transition"))
    {
        let mut out = cfg.clone();
        for (k, v) in d.lock().unwrap().items() {
            let Some(k) = k.as_str().map(str::to_string) else {
                return Err("analysis_test_transition settings keys must be strings".to_string());
            };
            let ck = canonicalize_setting(&k, tctx.as_ref())?;
            let spec = resolve_build_setting(&ck, &out, resolver)?;
            set_setting_with_spec(&mut out, &ck, &v, spec.as_ref(), tctx.as_ref())?;
        }
        // `AnalysisTestTransition`: the dependencies are analyzed only for the sake of the test
        // (`--evaluating_for_analysis_test`), which forbids nested analysis tests.
        // As in `FunctionTransitionUtil`, a transition that changes nothing returns the original
        // options untouched, so the flag is only set when some setting changed.
        if out != *cfg {
            out.options.insert(
                "evaluating_for_analysis_test".to_string(),
                "true".to_string(),
            );
        }
        // Like Bazel's `PATCH_TRANSITION_KEY`: a split with a single anonymous entry, so that
        // `ctx.attr.<name>` is a list (`target_under_test[0]`).
        return Ok(vec![(Some(String::new()), out)]);
    }
    if let Some(Value::String(attr_name)) = s
        .fields
        .get("attribute")
        .filter(|_| s.fields.contains_key("_config_feature_flag_transition"))
    {
        let mut out = cfg.clone();
        if let Some(Value::Struct(attr_st)) = attrs {
            if let Some(Value::Dict(d)) = attr_st.fields.get(attr_name) {
                for (k, v) in d.lock().unwrap().items() {
                    let ck = match &k {
                        Value::Label(l) => l.canonical_form(),
                        Value::String(ks) => canonicalize_setting(ks, tctx.as_ref())?,
                        _ => continue,
                    };
                    if let Value::String(vs) = v {
                        out.flag_list_values.remove(&ck);
                        out.flag_values.insert(ck.clone(), vs.clone());
                        out.transition_changes.insert(ck, vs);
                    }
                }
            }
        }
        return Ok(vec![(None, out)]);
    }
    let Some(imp) = s.fields.get("implementation") else {
        // `config.exec()` / `config.target()` / `config.none()` are handled by the caller; a
        // struct without implementation is not a transition.
        return Err("transition has no implementation".to_string());
    };
    let inputs = str_list(s.fields.get("inputs"));
    let outputs = str_list(s.fields.get("outputs"));
    let mut canonical_inputs = Vec::with_capacity(inputs.len());
    for i in &inputs {
        canonical_inputs.push(canonicalize_setting(i, tctx.as_ref())?);
    }
    let mut canonical_outputs = Vec::with_capacity(outputs.len());
    for o in &outputs {
        canonical_outputs.push(canonicalize_setting(o, tctx.as_ref())?);
    }
    let mut input_specs: BTreeMap<String, Option<BuildSettingSpec>> = BTreeMap::new();
    let mut output_specs: BTreeMap<String, Option<BuildSettingSpec>> = BTreeMap::new();
    for ci in &canonical_inputs {
        input_specs.insert(ci.clone(), resolve_build_setting(ci, cfg, resolver)?);
    }
    for co in &canonical_outputs {
        output_specs.insert(co.clone(), resolve_build_setting(co, cfg, resolver)?);
    }
    let mut settings: Vec<(Value, Value)> = Vec::new();
    for (i, ci) in inputs.iter().zip(canonical_inputs.iter()) {
        let spec = input_specs.get(ci).and_then(|s| s.as_ref());
        settings.push((
            Value::String(norm_key(i)),
            setting_value_with_spec(cfg, ci, spec)?,
        ));
    }
    let settings_dict = Value::Dict(std::sync::Arc::new(std::sync::Mutex::new(
        zel_starlark::StarlarkDict::from_entries(settings).map_err(|e| e.0)?,
    )));
    let mut ctx = EvalContext::default();
    let sibling_layout = resolver
        .and_then(super::starlark_rule::DepResolver::package_loader)
        .map(|l| l.config().sibling_repository_layout)
        .unwrap_or(false);
    ctx.semantics.experimental_sibling_repository_layout = sibling_layout;
    ctx.thread.semantics.experimental_sibling_repository_layout = sibling_layout;
    let deprecated_label_apis = resolver
        .and_then(super::starlark_rule::DepResolver::package_loader)
        .map(|l| l.config().incompatible_enable_deprecated_label_apis)
        .unwrap_or(true);
    ctx.semantics.incompatible_enable_deprecated_label_apis = deprecated_label_apis;
    ctx.thread
        .semantics
        .incompatible_enable_deprecated_label_apis = deprecated_label_apis;
    ctx.host = Some(std::sync::Arc::new(move |ctx, host_name, pos, _kw| {
        if host_name == "Label" {
            let v = pos.first().ok_or_else(|| {
                zel_starlark::StarlarkError(
                    "Label() missing 1 required positional argument: input".into(),
                )
            })?;
            return match v {
                Value::Label(_) => Ok(v.clone()),
                Value::String(s) => {
                    let (pkg, mapping) = ctx.current_label_ctx().ok_or_else(|| {
                        zel_starlark::StarlarkError(
                            "Label() requires a defining module or package context".into(),
                        )
                    })?;
                    zel_cmdline::Label::parse_with_package_context(s, &pkg, &mapping)
                        .map(Value::Label)
                        .map_err(|e| zel_starlark::StarlarkError(e.to_string()))
                }
                other => Err(zel_starlark::StarlarkError(format!(
                    "Label() got {} for 'input', want string or Label",
                    other.type_name()
                ))),
            };
        }
        Err(zel_starlark::StarlarkError(format!(
            "unknown builtin 'host:{host_name}'"
        )))
    }));
    let mut args = vec![settings_dict];
    if let Some(a) = attrs {
        args.push(a.clone());
    } else {
        args.push(Value::Struct(std::sync::Arc::new(
            zel_starlark::StructValue::default(),
        )));
    }
    let r = ctx
        .call_value(imp.clone(), args, BTreeMap::new())
        .map_err(|e| e.0)?;
    if matches!(r, Value::None) {
        return Ok(vec![(Some(String::new()), cfg.clone())]);
    }
    let apply_one = |entries: Vec<(Value, Value)>| -> Result<BuildConfigurationKey, String> {
        if entries.is_empty() && canonical_outputs.is_empty() {
            return Ok(cfg.clone());
        }
        let mut canon_entries: Vec<(String, Value)> = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            let Some(ks) = k.as_str() else {
                return Err(format!(
                    "transition output key must be a string, got {}",
                    k.type_name()
                ));
            };
            let ck = canonicalize_setting(ks, tctx.as_ref())?;
            canon_entries.push((ck, v));
        }
        let returned: Vec<&String> = canon_entries.iter().map(|(k, _)| k).collect();
        // The implementation must return exactly the declared outputs.
        for co in &canonical_outputs {
            if !returned.contains(&co) {
                return Err(format!(
                    "transition function returned dictionary with missing key '{co}'; declared outputs are {canonical_outputs:?}"
                ));
            }
        }
        for r in &returned {
            if !canonical_outputs.contains(*r) {
                return Err(format!(
                    "transition function returned undeclared output '{r}'; declared outputs are {canonical_outputs:?}"
                ));
            }
        }
        let mut out = cfg.clone();
        let old_cpu = out.cpu.clone();
        for (ck, v) in canon_entries {
            let spec = output_specs.get(&ck).and_then(|s| s.as_ref());
            set_setting_with_spec(&mut out, &ck, &v, spec, tctx.as_ref())?;
        }
        if out.cpu != old_cpu
            && !canonical_outputs
                .iter()
                .any(|o| o == "//command_line_option:platforms")
        {
            out.platforms.clear();
        }
        Ok(out)
    };
    match r {
        Value::List(l) => {
            let elems = l.lock().unwrap().elements.clone();
            if elems.is_empty() {
                return Ok(Vec::new());
            }
            let mut res = Vec::with_capacity(elems.len());
            for (idx, elem) in elems.into_iter().enumerate() {
                let Value::Dict(inner) = elem else {
                    return Err(format!(
                        "transition split list element must be a dict, got {}",
                        elem.type_name()
                    ));
                };
                let entries = inner.lock().unwrap().items();
                res.push((Some(idx.to_string()), apply_one(entries)?));
            }
            Ok(res)
        }
        Value::Dict(d) => {
            let items = d.lock().unwrap().items();
            if items.is_empty() {
                return Ok(vec![(Some(String::new()), cfg.clone())]);
            }
            let is_split =
                !items.is_empty() && items.iter().all(|(_, v)| matches!(v, Value::Dict(_)));
            if is_split {
                let mut res = Vec::new();
                for (k, v) in items {
                    let Some(key) = k.as_str().map(str::to_string) else {
                        return Err(format!(
                            "transition split key must be a string, got {}",
                            k.type_name()
                        ));
                    };
                    let Value::Dict(inner) = v else {
                        unreachable!()
                    };
                    let entries = inner.lock().unwrap().items();
                    res.push((Some(key), apply_one(entries)?));
                }
                Ok(res)
            } else {
                Ok(vec![(Some(String::new()), apply_one(items)?)])
            }
        }
        other => Err(format!(
            "transition function returned {}, want dict or list of dicts",
            other.type_name()
        )),
    }
}

#[allow(dead_code)]
fn _int(i: i64) -> Value {
    Value::Int(BigInt::from_i64(i))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_and_read_settings() {
        let mut c = BuildConfigurationKey::target("k8", "fastbuild");
        set_setting(
            &mut c,
            "//command_line_option:compilation_mode",
            &Value::String("opt".into()),
        )
        .unwrap();
        assert_eq!(c.compilation_mode, "opt");
        // compilation_mode is explicit in the directory name: no ST-hash.
        assert_eq!(c.mnemonic(), "k8-opt");
        // No change → no ST suffix.
        let mut d = BuildConfigurationKey::target("k8", "fastbuild");
        set_setting(
            &mut d,
            "//command_line_option:compilation_mode",
            &Value::String("fastbuild".into()),
        )
        .unwrap();
        assert_eq!(d.mnemonic(), "k8-fastbuild");
        set_setting(&mut d, "//a:flag", &Value::Bool(true)).unwrap();
        assert_eq!(d.flag_values["//a:flag"], "true");
        assert!(d.mnemonic().contains("-ST-"));
    }

    #[test]
    fn none_resets_null_default_native_option() {
        let key = "//command_line_option:fdo_optimize";
        // Unset already: None is a no-op.
        let mut c = BuildConfigurationKey::target("k8", "fastbuild");
        let before = c.mnemonic();
        set_setting(&mut c, key, &Value::None).unwrap();
        assert_eq!(c.mnemonic(), before);
        // Set then reset: back to the baseline.
        set_setting(&mut c, key, &Value::String("//a:profile".into())).unwrap();
        assert_ne!(c.mnemonic(), before);
        set_setting(&mut c, key, &Value::None).unwrap();
        assert_eq!(c.mnemonic(), before);
        // The sentinel does not leak into reads.
        set_setting(&mut c, key, &Value::String("//a:profile".into())).unwrap();
        set_setting(&mut c, key, &Value::None).unwrap();
        assert_eq!(setting_value(&c, key), Value::String(String::new()));
        // A literal "null" stored on a null-default option is already unset: no legacy marking.
        let mut l = BuildConfigurationKey::target("k8", "fastbuild");
        l.options.insert("fdo_optimize".into(), "null".into());
        l.options.insert(
            "experimental_output_directory_naming_scheme".into(),
            "legacy".into(),
        );
        set_setting(&mut l, key, &Value::None).unwrap();
        assert!(l.affected_by_starlark_transition.is_empty());
        // Non-null-default options still reject None.
        let err = set_setting(
            &mut c,
            "//command_line_option:copt_nonexistent",
            &Value::None,
        );
        assert!(err.is_err());
    }

    #[test]
    fn exec_config_has_bazels_real_st_hash() {
        // Bazel 9 (`SkyframeExecutor.setBaselineConfiguration`): the exec baseline is the exec
        // transition on the host platform, so a default exec configuration has no ST suffix
        // (`bazel-out/<cpu>-opt-exec`), while a different exec platform does.
        let host_cpu = crate::build_options::auto_host_cpu();
        let t = BuildConfigurationKey::target(host_cpu, "fastbuild");
        assert_eq!(t.to_exec().mnemonic(), format!("{host_cpu}-opt-exec"));
        assert!(t.to_exec_for("//p:other").mnemonic().contains("-ST-"));
        // Transition back to the baseline value removes the change.
        let mut c = BuildConfigurationKey::target("k8", "fastbuild");
        set_setting(&mut c, "//a:flag", &Value::String("x".into())).unwrap();
        assert!(c.mnemonic().contains("-ST-"));
        let st = c.mnemonic();
        set_setting(&mut c, "//b:flag", &Value::Bool(true)).unwrap();
        assert_ne!(c.mnemonic(), st);
        let mut d = BuildConfigurationKey::target("k8", "fastbuild");
        set_setting(&mut d, "//a:flag", &Value::String("x".into())).unwrap();
        set_setting(&mut d, "//b:flag", &Value::Bool(true)).unwrap();
        assert_eq!(c.mnemonic(), d.mnemonic());
        set_setting(&mut d, "//b:flag", &Value::None).ok();
    }

    #[test]
    fn compose_split_keys_absorbs_patch_keys_and_joins_splits_with_comma() {
        assert_eq!(compose_split_keys(None, None), None);
        assert_eq!(compose_split_keys(None, Some("k".into())), Some("k".into()));
        assert_eq!(compose_split_keys(Some("k"), None), Some("k".into()));
        assert_eq!(
            compose_split_keys(Some(""), Some("k".into())),
            Some("k".into())
        );
        assert_eq!(
            compose_split_keys(Some("k"), Some(String::new())),
            Some("k".into())
        );
        assert_eq!(
            compose_split_keys(Some(""), Some(String::new())),
            Some(String::new())
        );
        assert_eq!(
            compose_split_keys(Some("stub_split0"), Some("stub_split1".into())),
            Some("stub_split0,stub_split1".into())
        );
    }

    fn eval_fn(src: &str, name: &str) -> Value {
        let mut ctx = EvalContext::default();
        ctx.eval_str(src).unwrap();
        ctx.globals.get(name).unwrap().clone()
    }

    fn starlark_transition(imp_src: &str, outputs: &[&str]) -> Value {
        let imp = eval_fn(imp_src, "_impl");
        let mut f = BTreeMap::new();
        f.insert("_transition".into(), Value::Bool(true));
        f.insert("implementation".into(), imp);
        f.insert("inputs".into(), to_list_value(Vec::new()));
        f.insert(
            "outputs".into(),
            to_list_value(outputs.iter().map(|s| (*s).to_string()).collect()),
        );
        Value::Struct(std::sync::Arc::new(zel_starlark::StructValue::new(f)))
    }

    fn native_transition(kind: &str) -> Value {
        let mut f = BTreeMap::new();
        f.insert("_build_setting".into(), Value::String(kind.into()));
        Value::Struct(std::sync::Arc::new(zel_starlark::StructValue::new(f)))
    }

    struct CachingResolver(TransitionCache);

    impl crate::starlark_rule::DepResolver for CachingResolver {
        fn configured_target(
            &self,
            label: &zel_cmdline::Label,
            _cfg: &BuildConfigurationKey,
        ) -> Result<std::sync::Arc<crate::ConfiguredTarget>, String> {
            Err(format!("unexpected lookup of {}", label.canonical_form()))
        }

        fn transition_cache(&self) -> Option<&TransitionCache> {
            Some(&self.0)
        }
    }

    #[test]
    fn starlark_transition_results_are_memoized_per_cfg_and_attrs() {
        let t = starlark_transition(
            "def _impl(settings, attr):\n    return {\"//command_line_option:compilation_mode\": \"opt\"}\n",
            &["//command_line_option:compilation_mode"],
        );
        let resolver = CachingResolver(TransitionCache::default());
        let base = BuildConfigurationKey::target("k8", "fastbuild");
        let first = apply_transition_split_with_resolver(&t, &base, None, Some(&resolver)).unwrap();
        assert_eq!(first[0].1.compilation_mode, "opt");
        assert_eq!(resolver.0.stats(), (0, 1));
        for _ in 0..3 {
            let again =
                apply_transition_split_with_resolver(&t, &base, None, Some(&resolver)).unwrap();
            assert_eq!(again, first);
        }
        assert_eq!(resolver.0.stats(), (3, 1));
        // A different input configuration is a different entry.
        let other = BuildConfigurationKey::target("k8", "dbg");
        apply_transition_split_with_resolver(&t, &other, None, Some(&resolver)).unwrap();
        assert_eq!(resolver.0.stats(), (3, 2));
        // So are different attributes.
        let attrs = Value::Struct(std::sync::Arc::new(zel_starlark::StructValue::new(
            BTreeMap::from([("x".to_string(), Value::String("1".into()))]),
        )));
        apply_transition_split_with_resolver(&t, &base, Some(&attrs), Some(&resolver)).unwrap();
        assert_eq!(resolver.0.stats(), (3, 3));
        // Native transitions are not memoized.
        apply_transition_split_with_resolver(
            &native_transition("target"),
            &base,
            None,
            Some(&resolver),
        )
        .unwrap();
        assert_eq!(resolver.0.stats(), (3, 3));
        resolver.0.clear();
        assert_eq!(resolver.0.stats(), (0, 0));
    }

    #[test]
    fn none_transition_discards_configuration_state() {
        let mut cfg = BuildConfigurationKey::target("arm", "opt").to_exec_for("//p:exec");
        cfg.options.insert("copt".into(), "-DTEST".into());
        cfg.user_defines.insert("key".into(), "value".into());
        cfg.flag_values.insert("//p:flag".into(), "a,b".into());
        cfg.flag_list_values
            .insert("//p:flag".into(), vec!["a,b".into()]);
        cfg.flag_types
            .insert("//p:flag".into(), BuildSettingType::StringList);
        cfg.transition_changes
            .insert("//p:flag".into(), "[a,b]".into());
        cfg.transition_baseline.insert("//p:flag".into(), None);
        let out =
            apply_transition_split_with_resolver(&native_transition("none"), &cfg, None, None)
                .unwrap()
                .remove(0)
                .1;
        assert_eq!(out, BuildConfigurationKey::default().to_core_only());
        assert!(out.build_options().has_no_config());
    }

    #[test]
    fn list_setting_transition_preserves_elements() {
        use zel_packages::attr::AttrValue;
        for (ty, multiple) in [
            ("string", true),
            ("string_list", false),
            ("string_set", false),
        ] {
            let spec = BuildSettingSpec {
                resolved_key: "//p:flag".into(),
                ty: ty.parse().unwrap(),
                allow_multiple: multiple,
                default_attr: Some(if multiple {
                    AttrValue::Str("default".into())
                } else {
                    AttrValue::StrList(vec!["a".into(), "b".into()])
                }),
                setting_ctx: None,
            };
            let value = to_list_value(vec!["a,b".into(), String::new()]);
            let mut cfg = BuildConfigurationKey::default();
            set_setting_with_spec(&mut cfg, "//p:flag", &value, Some(&spec), None).unwrap();
            assert_eq!(cfg.flag_list_values["//p:flag"], vec!["a,b", ""]);
            let result = setting_value_with_spec(&cfg, "//p:flag", Some(&spec)).unwrap();
            let items = match result {
                Value::Set(s) => s.lock().unwrap().elements.clone(),
                v => zel_starlark::eval::builtins::value_to_sequence(&v).unwrap(),
            };
            assert_eq!(
                items,
                vec![Value::String("a,b".into()), Value::String(String::new())]
            );
        }
    }

    #[test]
    fn resetting_a_flag_to_its_default_records_a_null_change_for_the_st_hash() {
        // rules_go's `go_reset_transition` sets `//go/config:pure` back to its default: the flag
        // leaves the options, so `OutputPathMnemonicComputer` hashes `<label>@null`, not
        // `<label>=false`.
        let spec = BuildSettingSpec {
            resolved_key: "//p:flag".into(),
            ty: BuildSettingType::Bool,
            allow_multiple: false,
            default_attr: Some(zel_packages::attr::AttrValue::Bool(false)),
            setting_ctx: None,
        };
        let mut cfg = BuildConfigurationKey::default();
        cfg.flag_values.insert("//p:flag".into(), "true".into());
        cfg.flag_types
            .insert("//p:flag".into(), BuildSettingType::Bool);
        set_setting_with_spec(&mut cfg, "//p:flag", &Value::Bool(false), Some(&spec), None)
            .unwrap();
        assert!(!cfg.flag_values.contains_key("//p:flag"));
        assert_eq!(cfg.transition_changes["//p:flag"], crate::NULL_VALUE);
    }

    #[test]
    fn empty_element_and_empty_list_have_distinct_configuration_checksums() {
        let spec = BuildSettingSpec {
            resolved_key: "//p:flag".into(),
            ty: BuildSettingType::StringList,
            allow_multiple: false,
            default_attr: Some(zel_packages::attr::AttrValue::StrList(vec![
                "default".into()
            ])),
            setting_ctx: None,
        };
        let mut empty = BuildConfigurationKey::default();
        let mut singleton = empty.clone();
        set_setting_with_spec(
            &mut empty,
            "//p:flag",
            &to_list_value(vec![]),
            Some(&spec),
            None,
        )
        .unwrap();
        set_setting_with_spec(
            &mut singleton,
            "//p:flag",
            &to_list_value(vec![String::new()]),
            Some(&spec),
            None,
        )
        .unwrap();
        assert_ne!(empty.checksum(), singleton.checksum());
        assert!(!empty.build_options().matches(&singleton.build_options()));
    }

    fn composed_transition(steps: Vec<Value>) -> Value {
        let mut f = BTreeMap::new();
        f.insert("_transition".into(), Value::Bool(true));
        f.insert(
            "_composed_transitions".into(),
            Value::List(std::sync::Arc::new(std::sync::Mutex::new(
                zel_starlark::StarlarkList::new(steps),
            ))),
        );
        Value::Struct(std::sync::Arc::new(zel_starlark::StructValue::new(f)))
    }

    #[test]
    fn starlark_1to1_and_composed_transitions_use_patch_key_while_native_stays_none() {
        let base = BuildConfigurationKey::target("k8", "fastbuild");

        let t_1to1 = starlark_transition(
            "def _impl(s, a):\n  return {'//command_line_option:compilation_mode': 'opt'}\n",
            &["//command_line_option:compilation_mode"],
        );
        let res = apply_transition_split(&t_1to1, &base, None).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0.as_deref(), Some(""));
        assert_eq!(res[0].1.compilation_mode, "opt");

        let t_noop = starlark_transition("def _impl(s, a):\n  return {}\n", &[]);
        let res = apply_transition_split(&t_noop, &base, None).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0.as_deref(), Some(""));

        let t_none = starlark_transition("def _impl(s, a):\n  return None\n", &[]);
        let res = apply_transition_split(&t_none, &base, None).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0.as_deref(), Some(""));

        let t_split = starlark_transition(
            "def _impl(s, a):\n  return {'a': {'//command_line_option:compilation_mode': 'opt'}, 'b': {'//command_line_option:compilation_mode': 'dbg'}}\n",
            &["//command_line_option:compilation_mode"],
        );
        let res = apply_transition_split(&t_split, &base, None).unwrap();
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].0.as_deref(), Some("a"));
        assert_eq!(res[1].0.as_deref(), Some("b"));

        for kind in ["exec", "target", "none"] {
            let native = native_transition(kind);
            let res = apply_transition_split(&native, &base, None).unwrap();
            assert_eq!(res.len(), 1);
            assert_eq!(res[0].0, None, "native {kind} must stay non-split");
        }

        let native_only =
            composed_transition(vec![native_transition("target"), native_transition("exec")]);
        let res = apply_transition_split(&native_only, &base, None).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0, None);
        assert!(res[0].1.is_exec);

        let starlark_then_native =
            composed_transition(vec![t_1to1.clone(), native_transition("exec")]);
        let res = apply_transition_split(&starlark_then_native, &base, None).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0.as_deref(), Some(""));
        assert!(res[0].1.is_exec);

        let native_then_starlark = composed_transition(vec![native_transition("exec"), t_1to1]);
        let res = apply_transition_split(&native_then_starlark, &base, None).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0.as_deref(), Some(""));
        assert_eq!(res[0].1.compilation_mode, "opt");
    }
}
