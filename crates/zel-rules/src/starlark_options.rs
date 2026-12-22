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

//! Shared Starlark build-setting option parsing.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;
use zel_analysis::build_setting_type::BuildSettingType;
use zel_cmdline::{Label, RepositoryName};
use zel_options::ParsedCommandOptions;
use zel_packages::{PackageLoader, Target as PkgTarget};

pub struct ValidatedStarlarkOptions {
    /// Canonical label -> (build setting type, raw value, exact list elements).
    pub values: BTreeMap<String, (BuildSettingType, String, Option<Vec<String>>)>,
    /// Canonicalized `--<label>=<value>` lines in sorted label order (for `canonicalize-flags`).
    pub canonical_flags: Vec<String>,
}

enum StarlarkAcc {
    Scalar(String),
    List(Vec<String>),
}

/// Parses and validates all Starlark build settings (`--//...`, `--@...`, `--no//...`,
/// `--no@...`, and `--flag_alias`ed flags), matching `StarlarkOptionsParser.java` and
/// `BlazeOptionHandler.parseStarlarkOptions`.
pub fn parse_and_validate_starlark_options(
    parsed: &ParsedCommandOptions,
    loader: &Arc<PackageLoader>,
    rel: &zel_vfs::PathFragment,
    include_default_values: bool,
) -> Result<ValidatedStarlarkOptions, String> {
    let mut out = ValidatedStarlarkOptions {
        values: BTreeMap::new(),
        canonical_flags: Vec::new(),
    };
    if parsed.raw_starlark_args.is_empty() {
        return Ok(out);
    }

    let pr = zel_packages::PatternResolver::new(Arc::clone(loader), rel.clone());
    let main_mapping = loader
        .config()
        .lookup
        .resolver
        .mapping(&RepositoryName::main());

    // Cache loaded build-setting target metadata by raw flag name.
    // Entry: (canonical_label, rule, ty, is_flag, is_repeatable_or_multi)
    let mut target_cache: HashMap<
        String,
        (
            String,
            zel_packages::RuleInstance,
            BuildSettingType,
            bool,
            bool,
        ),
    > = HashMap::new();
    let mut accumulated: BTreeMap<
        String,
        (
            zel_packages::RuleInstance,
            BuildSettingType,
            bool,
            StarlarkAcc,
        ),
    > = BTreeMap::new();

    for occ in &parsed.raw_starlark_args {
        let (canon_label, rule, ty, is_flag, is_multi) = if let Some(cached) =
            target_cache.get(&occ.flag_name)
        {
            cached.clone()
        } else {
            // Load target via target pattern evaluation (must resolve to exactly 1 target).
            let outcome = pr.resolve_patterns(std::slice::from_ref(&occ.flag_name));
            if let Some(err) = outcome.errors.first() {
                return Err(format!(
                    "Error loading option {}: {}",
                    occ.flag_name, err.message
                ));
            }
            if outcome.targets.len() != 1 {
                return Err(format!(
                    "Error loading option {}: user-defined flags must reference exactly one target",
                    occ.flag_name
                ));
            }
            let mut cur_target = outcome.targets.into_iter().next().unwrap();
            let mut alias_chain: Vec<String> = Vec::new();
            loop {
                let cf = cur_target.label().canonical_form();
                if alias_chain.contains(&cf) {
                    alias_chain.push(cf);
                    return Err(format!(
                        "Failed to load build setting '{}' due to a cycle in alias chain: {}",
                        occ.flag_name,
                        alias_chain.join(" -> ")
                    ));
                }
                alias_chain.push(cf);
                let PkgTarget::Rule(ref r) = cur_target else {
                    return Err(format!("Unrecognized option: {}", alias_chain.join(" -> ")));
                };
                if r.rule_class == "alias" {
                    use zel_packages::attr::AttrValue;
                    let actual_val = r
                        .extra
                        .attr_values
                        .get("actual")
                        .cloned()
                        .or_else(|| r.attr_or_default("actual"));
                    let next_label = match actual_val {
                        Some(AttrValue::Select(_)) => {
                            return Err(format!(
                                "Failed to load build setting '{}' as it resolves to an alias with an actual value that uses select(): {}. This is not supported as build settings are needed to determine the configuration the select is evaluated in.",
                                occ.flag_name,
                                alias_chain.join(" -> ")
                            ));
                        }
                        Some(AttrValue::Label(Some(lbl))) => lbl,
                        Some(AttrValue::Str(s)) => {
                            let pkg_map = loader
                                .config()
                                .lookup
                                .resolver
                                .mapping(r.label.repository());
                            if let Some(t) = s.strip_prefix(':') {
                                Label::create(r.label.package_identifier().clone(), t).map_err(
                                    |e| format!("Error loading option {}: {e}", occ.flag_name),
                                )?
                            } else {
                                Label::parse_with_repo_mapping(&s, &pkg_map).map_err(|e| {
                                    format!("Error loading option {}: {e}", occ.flag_name)
                                })?
                            }
                        }
                        _ => {
                            return Err(format!(
                                "Unrecognized option: {}",
                                alias_chain.join(" -> ")
                            ));
                        }
                    };
                    let pkg = loader
                        .load_package(next_label.package_identifier())
                        .map_err(|e| format!("Error loading option {}: {e}", occ.flag_name))?;
                    cur_target = pkg.targets.get(next_label.name()).cloned().ok_or_else(|| {
                        format!(
                            "Error loading option {}: no such target '{}'",
                            occ.flag_name,
                            next_label.canonical_form()
                        )
                    })?;
                    continue;
                }
                break;
            }

            let PkgTarget::Rule(r) = cur_target else {
                return Err(format!("Unrecognized option: {}", alias_chain.join(" -> ")));
            };
            let is_bs = r.rule_class == "label_flag"
                || r.rule_class == "label_setting"
                || r.extra
                    .rule_class
                    .as_ref()
                    .is_some_and(|rc| rc.build_setting);
            if !is_bs {
                return Err(format!("Unrecognized option: {}", alias_chain.join(" -> ")));
            }
            let (ty, is_flag, is_multi) = if r.rule_class == "label_flag" {
                (BuildSettingType::Label, true, false)
            } else if r.rule_class == "label_setting" {
                (BuildSettingType::Label, false, false)
            } else if let Some(zel_starlark::Value::Struct(st)) = r
                .extra
                .rule_class
                .as_ref()
                .and_then(|rc| rc.starlark.as_ref())
                .and_then(|s| s.kwargs.get("build_setting"))
            {
                let ty = match st.fields.get("_build_setting") {
                    Some(zel_starlark::Value::String(t)) => BuildSettingType::from_decl(t),
                    _ => BuildSettingType::String,
                };
                let is_flag = st.fields.get("flag") == Some(&zel_starlark::Value::Bool(true));
                let is_multi = st.fields.get("repeatable")
                    == Some(&zel_starlark::Value::Bool(true))
                    || st.fields.get("allow_multiple") == Some(&zel_starlark::Value::Bool(true));
                (ty, is_flag, is_multi)
            } else {
                (BuildSettingType::String, false, false)
            };

            let canon_label = r.label.canonical_form();
            let entry = (canon_label, r, ty, is_flag, is_multi);
            target_cache.insert(occ.flag_name.clone(), entry.clone());
            entry
        };

        let unparsed_value = match &occ.value {
            Some(v) => v.clone(),
            None => {
                if ty == BuildSettingType::Bool {
                    if occ.negated {
                        "false".to_string()
                    } else {
                        "true".to_string()
                    }
                } else if occ.negated {
                    return Err(format!(
                        "Illegal use of 'no' prefix on non-boolean option: {}",
                        occ.flag_name
                    ));
                } else {
                    let mut msg = format!("Expected value after {}", occ.raw_arg);
                    if let Some(ref nxt) = occ.next_non_flag_token {
                        let _ = write!(msg, ". Did you mean {}={nxt}?", occ.raw_arg);
                    }
                    return Err(msg);
                }
            }
        };

        if !is_flag {
            return Err(format!(
                "Unrecognized option: {canon_label}={unparsed_value}"
            ));
        }

        // Convert & type-check using BUILD_SETTING_CONVERTERS parity.
        let parse_label_val = |raw_lbl: &str| -> Result<String, String> {
            let abs = if let Some(rest) = raw_lbl.strip_prefix(':') {
                format!("//{}:{rest}", rel.path_string())
            } else if !raw_lbl.starts_with('@') && !raw_lbl.starts_with("//") {
                if raw_lbl.contains(':') {
                    format!("//{raw_lbl}")
                } else {
                    format!("//{}:{raw_lbl}", rel.path_string())
                }
            } else {
                raw_lbl.to_string()
            };
            Label::parse_with_repo_mapping(&abs, &main_mapping)
                .map(|l| l.canonical_form())
                .map_err(|_| format!("While parsing option {canon_label}={unparsed_value}: '{unparsed_value}' is not a label"))
        };

        match ty {
            BuildSettingType::Bool => {
                let b = zel_options::convert_boolean(&unparsed_value).map_err(|_| {
                    format!("While parsing option {canon_label}={unparsed_value}: '{unparsed_value}' is not a boolean")
                })?;
                let val = if b {
                    "true".to_string()
                } else {
                    "false".to_string()
                };
                if is_multi {
                    let entry = accumulated
                        .entry(canon_label)
                        .or_insert_with(|| (rule, ty, is_multi, StarlarkAcc::List(Vec::new())));
                    if let StarlarkAcc::List(ref mut items) = entry.3 {
                        items.push(val);
                    }
                } else {
                    accumulated.insert(canon_label, (rule, ty, is_multi, StarlarkAcc::Scalar(val)));
                }
            }
            BuildSettingType::Int => {
                let n = zel_util::resource_converter::java_decode_long(&unparsed_value).ok_or_else(|| {
                    format!("While parsing option {canon_label}={unparsed_value}: '{unparsed_value}' is not a int")
                })?;
                let val = n.to_string();
                if is_multi {
                    let entry = accumulated
                        .entry(canon_label)
                        .or_insert_with(|| (rule, ty, is_multi, StarlarkAcc::List(Vec::new())));
                    if let StarlarkAcc::List(ref mut items) = entry.3 {
                        items.push(val);
                    }
                } else {
                    accumulated.insert(canon_label, (rule, ty, is_multi, StarlarkAcc::Scalar(val)));
                }
            }
            BuildSettingType::Label => {
                let val = parse_label_val(&unparsed_value)?;
                if is_multi {
                    let entry = accumulated
                        .entry(canon_label)
                        .or_insert_with(|| (rule, ty, is_multi, StarlarkAcc::List(Vec::new())));
                    if let StarlarkAcc::List(ref mut items) = entry.3 {
                        items.push(val);
                    }
                } else {
                    accumulated.insert(canon_label, (rule, ty, is_multi, StarlarkAcc::Scalar(val)));
                }
            }
            BuildSettingType::StringList | BuildSettingType::StringSet => {
                let is_set = ty == BuildSettingType::StringSet;
                if is_multi {
                    let entry = accumulated
                        .entry(canon_label)
                        .or_insert_with(|| (rule, ty, is_multi, StarlarkAcc::List(Vec::new())));
                    if let StarlarkAcc::List(ref mut items) = entry.3 {
                        if !is_set || !items.contains(&unparsed_value) {
                            items.push(unparsed_value);
                        }
                    }
                } else {
                    let mut list: Vec<String> = if unparsed_value.is_empty() {
                        Vec::new()
                    } else {
                        unparsed_value.split(',').map(str::to_string).collect()
                    };
                    if is_set {
                        let mut dedup = Vec::new();
                        for item in list {
                            if !dedup.contains(&item) {
                                dedup.push(item);
                            }
                        }
                        list = dedup;
                    }
                    accumulated.insert(canon_label, (rule, ty, is_multi, StarlarkAcc::List(list)));
                }
            }
            BuildSettingType::LabelList => {
                if is_multi {
                    let val = parse_label_val(&unparsed_value)?;
                    let entry = accumulated
                        .entry(canon_label)
                        .or_insert_with(|| (rule, ty, is_multi, StarlarkAcc::List(Vec::new())));
                    if let StarlarkAcc::List(ref mut items) = entry.3 {
                        items.push(val);
                    }
                } else {
                    let mut list = Vec::new();
                    for part in unparsed_value.split(',').filter(|s| !s.is_empty()) {
                        list.push(parse_label_val(part)?);
                    }
                    accumulated.insert(canon_label, (rule, ty, is_multi, StarlarkAcc::List(list)));
                }
            }
            _ => {
                if is_multi {
                    let entry = accumulated
                        .entry(canon_label)
                        .or_insert_with(|| (rule, ty, is_multi, StarlarkAcc::List(Vec::new())));
                    if let StarlarkAcc::List(ref mut items) = entry.3 {
                        items.push(unparsed_value);
                    }
                } else {
                    accumulated.insert(
                        canon_label,
                        (rule, ty, is_multi, StarlarkAcc::Scalar(unparsed_value)),
                    );
                }
            }
        }
    }

    for (canon, (rule, ty, is_multi, acc)) in accumulated {
        use zel_packages::attr::AttrValue;
        let resolve_rule_label = |raw: &str| -> Option<String> {
            let pkg_map = loader
                .config()
                .lookup
                .resolver
                .mapping(rule.label.repository());
            if let Some(t) = raw.strip_prefix(':') {
                Label::create(rule.label.package_identifier().clone(), t)
                    .ok()
                    .map(|l| l.canonical_form())
            } else if !raw.starts_with('@') && !raw.starts_with("//") && !raw.contains(':') {
                Label::create(rule.label.package_identifier().clone(), raw)
                    .ok()
                    .map(|l| l.canonical_form())
            } else {
                Label::parse_with_repo_mapping(raw, &pkg_map)
                    .ok()
                    .map(|l| l.canonical_form())
            }
        };
        let wrap_multi = |s: String| -> String {
            if is_multi {
                format!("[{s}]")
            } else {
                s
            }
        };
        let default_rendered = match rule.attr_or_default("build_setting_default") {
            Some(AttrValue::Str(d)) => {
                if ty == BuildSettingType::Label {
                    Some(wrap_multi(resolve_rule_label(&d).unwrap_or(d)))
                } else {
                    Some(wrap_multi(d))
                }
            }
            Some(AttrValue::Int(d)) => Some(wrap_multi(d.to_string())),
            Some(AttrValue::Bool(d)) => Some(wrap_multi(if d {
                "true".to_string()
            } else {
                "false".to_string()
            })),
            Some(AttrValue::StrList(d)) => {
                if matches!(ty, BuildSettingType::Label | BuildSettingType::LabelList) {
                    let resolved: Vec<String> = d
                        .into_iter()
                        .map(|item| resolve_rule_label(&item).unwrap_or(item))
                        .collect();
                    Some(format!("[{}]", resolved.join(", ")))
                } else {
                    Some(format!("[{}]", d.join(", ")))
                }
            }
            Some(AttrValue::Label(Some(l))) => Some(wrap_multi(l.canonical_form())),
            Some(AttrValue::LabelList(ls)) => Some(format!(
                "[{}]",
                ls.iter()
                    .map(zel_cmdline::Label::canonical_form)
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            _ => None,
        };

        match acc {
            StarlarkAcc::Scalar(v) => {
                let rendered = zel_analysis::starlark_rule::render_flag_value(ty, &v);
                if !include_default_values && default_rendered.as_deref() == Some(rendered.as_str())
                {
                    continue;
                }
                out.canonical_flags.push(format!("--{canon}={v}"));
                out.values.insert(canon, (ty, v, None));
            }
            StarlarkAcc::List(items) => {
                let default_items = match rule.attr_or_default("build_setting_default") {
                    Some(AttrValue::Str(d)) if is_multi => {
                        Some(vec![if ty == BuildSettingType::Label {
                            resolve_rule_label(&d).unwrap_or(d)
                        } else {
                            d
                        }])
                    }
                    Some(AttrValue::Int(d)) if is_multi => Some(vec![d.to_string()]),
                    Some(AttrValue::Bool(d)) if is_multi => Some(vec![d.to_string()]),
                    Some(AttrValue::StrList(d)) if ty == BuildSettingType::LabelList => Some(
                        d.into_iter()
                            .map(|s| resolve_rule_label(&s).unwrap_or(s))
                            .collect(),
                    ),
                    Some(AttrValue::StrList(d)) => Some(d),
                    Some(AttrValue::Label(Some(l))) if is_multi => Some(vec![l.canonical_form()]),
                    Some(AttrValue::LabelList(ls)) => {
                        Some(ls.iter().map(zel_cmdline::Label::canonical_form).collect())
                    }
                    _ => None,
                };
                if !include_default_values && default_items.as_ref() == Some(&items) {
                    continue;
                }
                if is_multi {
                    for item in &items {
                        out.canonical_flags.push(format!("--{canon}={item}"));
                    }
                } else {
                    out.canonical_flags
                        .push(format!("--{canon}={}", items.join(",")));
                }
                out.values.insert(canon, (ty, items.join(","), Some(items)));
            }
        }
    }

    Ok(out)
}
