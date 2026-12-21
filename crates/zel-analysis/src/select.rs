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

//! `select()` resolution at analysis time (`ConfiguredAttributeMapper.resolveSelector`).
//!
//! Each condition label is analysed (a `config_setting`) and must provide a
//! `ConfigMatchingProvider` with `matches` and a `settings` list used for the
//! "most specialised match wins" rule.

use crate::starlark_rule::DepResolver;
use crate::BuildConfigurationKey;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use zel_cmdline::Label;
use zel_packages::attr::{AttrValue, SelectPart};
use zel_packages::RuleInstance;
use zel_starlark::Value;

/// Reads a `ConfigMatchingProvider` into `(matches, settings)`.
pub fn matching_info(v: &Value) -> Option<(bool, Vec<String>)> {
    let Value::ProviderInstance { fields, .. } = v else {
        return None;
    };
    let matches = matches!(fields.get("matches"), Some(Value::Bool(true)));
    let settings = match fields.get("settings") {
        Some(l) => zel_starlark::eval::builtins::value_to_sequence(l)
            .ok()?
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect(),
        None => Vec::new(),
    };
    Some((matches, settings))
}

fn split_settings(
    items: &[String],
) -> (
    std::collections::BTreeSet<&str>,
    std::collections::BTreeSet<&str>,
    std::collections::BTreeSet<&str>,
    std::collections::BTreeSet<&str>,
) {
    use std::collections::BTreeSet;
    let (mut vals, mut defs, mut flags, mut cvs) = (
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
    );
    for s in items {
        if let Some(define) = s.strip_prefix("values:define=") {
            defs.insert(define);
        } else if let Some(define) = s.strip_prefix("define:") {
            defs.insert(define);
        } else if s.starts_with("values:") {
            vals.insert(s.as_str());
        } else if s.starts_with("flag:") {
            flags.insert(s.as_str());
        } else if s.starts_with("constraint:") {
            cvs.insert(s.as_str());
        } else {
            vals.insert(s.as_str());
        }
    }
    (vals, defs, flags, cvs)
}

fn refines(a: &[String], b: &[String]) -> bool {
    let (av, ad, af, ac) = split_settings(a);
    let (bv, bd, bf, bc) = split_settings(b);
    if !bv.is_subset(&av) || !bd.is_subset(&ad) || !bf.is_subset(&af) || !bc.is_subset(&ac) {
        return false;
    }
    av.len() > bv.len() || ad.len() > bd.len() || af.len() > bf.len() || ac.len() > bc.len()
}

fn is_default(l: &Label) -> bool {
    l.canonical_form() == "//conditions:default"
}

fn concat(a: AttrValue, b: AttrValue, attr: &str) -> Result<AttrValue, String> {
    use AttrValue::*;
    Ok(match (a, b) {
        (Int(x), Int(y)) => Int(i64::from((x as i32).wrapping_add(y as i32))),
        (IntList(mut x), IntList(y)) => {
            x.extend(y);
            IntList(x)
        }
        (StrList(mut x), StrList(y)) => {
            x.extend(y);
            StrList(x)
        }
        (LabelList(mut x), LabelList(y)) => {
            x.extend(y);
            LabelList(x)
        }
        (OutputList(mut x), OutputList(y)) => {
            x.extend(y);
            OutputList(x)
        }
        (Str(x), Str(y)) => Str(x + &y),
        (StrDict(mut x), StrDict(y)) => {
            for (k, val) in y {
                zel_packages::attr::dict_insert(&mut x, k, val);
            }
            StrDict(x)
        }
        (StrListDict(mut x), StrListDict(y)) => {
            for (k, val) in y {
                zel_packages::attr::dict_insert(&mut x, k, val);
            }
            StrListDict(x)
        }
        (LabelKeyedStrDict(mut x), LabelKeyedStrDict(y)) => {
            for (k, v) in y {
                if let Some(slot) = x.iter_mut().find(|(key, _)| key == &k) {
                    slot.1 = v;
                } else {
                    x.push((k, v));
                }
            }
            LabelKeyedStrDict(x)
        }
        (StrKeyedLabelDict(mut x), StrKeyedLabelDict(y)) => {
            for (k, v) in y {
                if let Some(slot) = x.iter_mut().find(|(key, _)| key == &k) {
                    slot.1 = v;
                } else {
                    x.push((k, v));
                }
            }
            StrKeyedLabelDict(x)
        }
        (LabelListDict(mut x), LabelListDict(y)) => {
            for (k, v) in y {
                if let Some(slot) = x.iter_mut().find(|(xk, _)| xk == &k) {
                    slot.1 = v;
                } else {
                    x.push((k, v));
                }
            }
            LabelListDict(x)
        }
        (a, b) => {
            return Err(format!(
                "Cannot concatenate values of attribute '{attr}': {a:?} and {b:?}"
            ))
        }
    })
}

/// Resolves all `select()`s in `av` under `cfg`; non-configurable values are returned as is.
pub fn resolve_select(
    av: &AttrValue,
    attr: &str,
    rule: &RuleInstance,
    cfg: &BuildConfigurationKey,
    resolver: &dyn DepResolver,
) -> Result<AttrValue, String> {
    let value = resolve_select_unset(av, attr, rule, cfg, resolver)?;
    if matches!(value, AttrValue::Unset) {
        let definition = rule
            .extra
            .rule_class
            .as_ref()
            .and_then(|rc| rc.attr(attr))
            .ok_or_else(|| format!("missing definition for attribute '{attr}'"))?;
        if definition.mandatory {
            return Err(format!(
                "missing value for mandatory attribute '{attr}' in '{}' rule",
                rule.rule_class
            ));
        }
        return resolve_default_value(&definition.default_value(), attr, rule, cfg, resolver);
    }
    Ok(value)
}

/// Resolve selectors while retaining an explicitly unset result for default evaluation.
pub fn resolve_select_unset(
    av: &AttrValue,
    attr: &str,
    rule: &RuleInstance,
    cfg: &BuildConfigurationKey,
    resolver: &dyn DepResolver,
) -> Result<AttrValue, String> {
    resolve_select_unset_inner(av, attr, rule, cfg, resolver, None)
}

/// Resolve an attribute default, using the type default for unset branches within it.
pub fn resolve_default_value(
    av: &AttrValue,
    attr: &str,
    rule: &RuleInstance,
    cfg: &BuildConfigurationKey,
    resolver: &dyn DepResolver,
) -> Result<AttrValue, String> {
    if !matches!(av, AttrValue::Select(_) | AttrValue::Unset) {
        return Ok(av.clone());
    }
    let definition = rule
        .extra
        .rule_class
        .as_ref()
        .and_then(|rc| rc.attr(attr))
        .ok_or_else(|| format!("missing definition for attribute '{attr}'"))?;
    let type_default = zel_packages::attr::Attribute::new(attr, definition.ty).default_value();
    let resolved = resolve_select_unset_inner(av, attr, rule, cfg, resolver, Some(&type_default))?;
    Ok(if matches!(resolved, AttrValue::Unset) {
        type_default
    } else {
        resolved
    })
}

fn resolve_select_unset_inner(
    av: &AttrValue,
    attr: &str,
    rule: &RuleInstance,
    cfg: &BuildConfigurationKey,
    resolver: &dyn DepResolver,
    default_override: Option<&AttrValue>,
) -> Result<AttrValue, String> {
    let AttrValue::Select(parts) = av else {
        return Ok(av.clone());
    };
    let mut acc: Option<AttrValue> = None;
    for part in parts {
        let v = match part {
            SelectPart::Plain(v) => {
                resolve_select_unset_inner(v, attr, rule, cfg, resolver, default_override)?
            }
            SelectPart::Select {
                entries,
                no_match_error,
            } => resolve_selector(
                entries,
                no_match_error,
                attr,
                rule,
                cfg,
                resolver,
                default_override,
            )?,
        };
        acc = Some(match acc {
            None => v,
            Some(a) => {
                if matches!(a, AttrValue::Unset) || matches!(v, AttrValue::Unset) {
                    let definition = rule
                        .extra
                        .rule_class
                        .as_ref()
                        .and_then(|rc| rc.attr(attr))
                        .ok_or_else(|| format!("missing definition for attribute '{attr}'"))?;
                    if definition.mandatory {
                        return Err(format!(
                            "missing value for mandatory attribute '{attr}' in '{}' rule",
                            rule.rule_class
                        ));
                    }
                    let default = if let Some(default) = default_override {
                        default.clone()
                    } else {
                        resolve_default_value(
                            &definition.default_value(),
                            attr,
                            rule,
                            cfg,
                            resolver,
                        )?
                    };
                    let a = if matches!(a, AttrValue::Unset) {
                        default.clone()
                    } else {
                        a
                    };
                    let v = if matches!(v, AttrValue::Unset) {
                        default
                    } else {
                        v
                    };
                    concat(a, v, attr)?
                } else {
                    concat(a, v, attr)?
                }
            }
        });
    }
    acc.ok_or_else(|| format!("empty select in attribute '{attr}'"))
}

#[allow(clippy::too_many_arguments)]
fn resolve_selector(
    entries: &[(Label, AttrValue)],
    no_match_error: &str,
    attr: &str,
    rule: &RuleInstance,
    cfg: &BuildConfigurationKey,
    resolver: &dyn DepResolver,
    default_override: Option<&AttrValue>,
) -> Result<AttrValue, String> {
    let label = &rule.label;
    let mut matching: Vec<(Label, AttrValue, Vec<String>)> = Vec::new();
    let mut condition_labels: Vec<&Label> = Vec::new();
    let mut default: Option<&AttrValue> = None;
    let mut errors: Vec<String> = Vec::new();
    for (cond, value) in entries {
        if is_default(cond) {
            default = Some(value);
            continue;
        }
        condition_labels.push(cond);
        let ct = resolver.configured_target(cond, cfg)?;
        resolver.check_dependency(rule, "$config_dependencies", &ct)?;
        // A constraint_value is a valid select() key: it matches when the target platform
        // has it (evaluated lazily to avoid cycles through the platform's own constraints).
        let synthesized;
        let info = if let Some(i) = ct.providers.get("ConfigMatchingProvider") {
            Some(i)
        } else if let Some(Value::ProviderInstance {
            fields: cv_fields, ..
        }) = ct
            .providers
            .get("ConstraintValueInfo")
            .filter(|_| !cfg.core_only)
        {
            let real_cv = match cv_fields.get("label") {
                Some(Value::Label(l)) => l.clone(),
                _ => cond.clone(),
            };
            match resolver.target_platform_has_constraint(cfg, &real_cv) {
                Ok(m) => {
                    let mut settings_vec = vec![Value::String(format!(
                        "constraint:{}",
                        real_cv.canonical_form()
                    ))];
                    if let Some(Value::List(refs)) = cv_fields.get("refines") {
                        for r in &refs.lock().unwrap().elements {
                            if let Value::Label(rl) = r {
                                settings_vec.push(Value::String(format!(
                                    "constraint:{}",
                                    rl.canonical_form()
                                )));
                            }
                        }
                    }
                    synthesized = crate::starlark_rule::provider_instance(
                        "ConfigMatchingProvider",
                        vec![
                            ("matches", Value::Bool(m)),
                            ("settings", crate::starlark_rule::mk_list(settings_vec)),
                            ("label", Value::Label(cond.clone())),
                        ],
                    );
                    Some(&synthesized)
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let Some(info) = info else {
            return Err(format!(
                "{} is not a valid select() condition for {}.\nNote: Currently, only config_setting targets are allowed as select() conditions.",
                cond.canonical_form(),
                label.canonical_form()
            ));
        };
        if let Value::ProviderInstance { fields, .. } = info {
            if let Some(Value::List(l)) = fields.get("errors") {
                let msgs: Vec<String> = l
                    .lock()
                    .unwrap()
                    .elements
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if !msgs.is_empty() {
                    errors.push(format!(
                        "config_setting {} is unresolvable because: {}",
                        cond.canonical_form(),
                        msgs.join(", ")
                    ));
                    continue;
                }
            }
        }
        let (m, settings) = matching_info(info).unwrap();
        if m {
            let mut suppressed = false;
            let mut i = 0;
            while i < matching.len() {
                if refines(&settings, &matching[i].2) {
                    matching.remove(i);
                    continue;
                } else if refines(&matching[i].2, &settings) {
                    suppressed = true;
                    break;
                }
                i += 1;
            }
            if !suppressed {
                matching.push((cond.clone(), value.clone(), settings));
            }
        }
    }
    if !errors.is_empty() {
        return Err(format!(
            "Unresolvable config_settings for configurable attribute \"{attr}\" in {}:\n{}",
            label.canonical_form(),
            errors.join("\n")
        ));
    }
    let mut distinct: Vec<&AttrValue> = Vec::new();
    for (_, v, _) in &matching {
        if !distinct.contains(&v) {
            distinct.push(v);
        }
    }
    if distinct.len() > 1 {
        return Err(format!(
            "Illegal ambiguous match on configurable attribute \"{attr}\" in {}:\n{}\nMultiple matches are not allowed unless one is unambiguously more specialized or they resolve to the same value. See https://bazel.build/reference/be/functions#select.",
            label.canonical_form(),
            matching.iter().map(|(l, _, _)| l.canonical_form()).collect::<Vec<_>>().join("\n")
        ));
    }
    if let Some((_, v, _)) = matching.into_iter().next() {
        return resolve_select_unset_inner(&v, attr, rule, cfg, resolver, default_override);
    }
    if let Some(d) = default {
        return resolve_select_unset_inner(d, attr, rule, cfg, resolver, default_override);
    }
    if cfg.bool_option("experimental_debug_selects_always_succeed", false) {
        let definition = rule
            .extra
            .rule_class
            .as_ref()
            .and_then(|rc| rc.attr(attr))
            .ok_or_else(|| format!("missing definition for attribute '{attr}'"))?;
        return Ok(zel_packages::attr::Attribute::new(attr, definition.ty).default_value());
    }
    let mut error = format!(
        "configurable attribute \"{attr}\" in {} doesn't match this configuration",
        label.canonical_form()
    );
    if !no_match_error.is_empty() {
        let _ = writeln!(error, ": {no_match_error}");
    } else {
        let _ = write!(error,
            ". Would a default condition help?\n\nConditions checked:\n {}\n\nTo see a condition's definition, run: bazel query --output=build <condition label>.\n",
            condition_labels.iter().map(|l| l.canonical_form()).collect::<Vec<_>>().join("\n ")
        );
    }
    let short = cfg.short_hash();
    let _ = write!(error,
        "\nThis instance of {} has configuration identifier {short}. To inspect its configuration, run: bazel config {short}.\n",
        label.canonical_form()
    );
    error.push_str("\nFor more help, see https://bazel.build/docs/configurable-attributes#faq-select-choose-condition.\n\n");
    Err(error)
}

#[allow(dead_code)]
fn _unused(_: BTreeMap<String, String>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn define_refinement_is_canonical() {
        let one = vec!["values:define=a=b".to_string()];
        let equivalent = vec!["define:a=b".to_string()];
        let refined = vec!["define:a=b".to_string(), "define:c=d".to_string()];
        assert!(!refines(&one, &equivalent));
        assert!(!refines(&equivalent, &one));
        assert!(refines(&refined, &one));
    }

    #[test]
    fn concatenates_typed_values_with_overwrite() {
        use AttrValue::*;
        assert_eq!(
            concat(Int(i32::MAX.into()), Int(1), "x").unwrap(),
            Int(i32::MIN.into())
        );
        assert_eq!(
            concat(IntList(vec![1]), IntList(vec![2]), "x").unwrap(),
            IntList(vec![1, 2])
        );
        assert_eq!(
            concat(
                StrDict(vec![("a".into(), "1".into())]),
                StrDict(vec![("a".into(), "2".into())]),
                "x"
            )
            .unwrap(),
            StrDict(vec![("a".into(), "2".into())])
        );
        let a = zel_cmdline::Label::parse_canonical("//:a").unwrap();
        let b = zel_cmdline::Label::parse_canonical("//:b").unwrap();
        assert_eq!(
            concat(
                StrKeyedLabelDict(vec![("k".into(), a.clone())]),
                StrKeyedLabelDict(vec![("k".into(), b.clone())]),
                "x"
            )
            .unwrap(),
            StrKeyedLabelDict(vec![("k".into(), b)])
        );
        assert_eq!(
            concat(
                LabelKeyedStrDict(vec![(a.clone(), "old".into())]),
                LabelKeyedStrDict(vec![(a.clone(), "new".into())]),
                "x"
            )
            .unwrap(),
            LabelKeyedStrDict(vec![(a, "new".into())])
        );
    }
}
