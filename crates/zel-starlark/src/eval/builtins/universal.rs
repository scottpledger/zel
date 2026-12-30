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

use crate::bigint::BigInt;
use crate::semantics::StarlarkSemantics;
use crate::syntax::checks::did_you_mean;
use crate::types::dict::StarlarkDict;
use crate::types::list::{StarlarkError, StarlarkList};
use crate::types::mutability::Mutability;
use crate::types::range::RangeList;
use crate::types::set::StarlarkSet;
use crate::types::value::Value;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

pub const DICT_METHODS: &[&str] = &[
    "clear",
    "get",
    "items",
    "keys",
    "pop",
    "popitem",
    "setdefault",
    "update",
    "values",
];
pub const LIST_METHODS: &[&str] = &[
    "append", "clear", "extend", "index", "insert", "pop", "remove",
];
pub const SET_METHODS: &[&str] = &[
    "add",
    "clear",
    "difference",
    "difference_update",
    "discard",
    "intersection",
    "intersection_update",
    "isdisjoint",
    "issubset",
    "issuperset",
    "pop",
    "remove",
    "symmetric_difference",
    "symmetric_difference_update",
    "union",
    "update",
];
pub const STRING_METHODS: &[&str] = &[
    "capitalize",
    "count",
    "elems",
    "endswith",
    "find",
    "format",
    "index",
    "isalnum",
    "isalpha",
    "isdigit",
    "islower",
    "isspace",
    "istitle",
    "isupper",
    "join",
    "lower",
    "lstrip",
    "partition",
    "removeprefix",
    "removesuffix",
    "replace",
    "rfind",
    "rindex",
    "rpartition",
    "rsplit",
    "rstrip",
    "split",
    "splitlines",
    "startswith",
    "strip",
    "title",
    "upper",
];
pub const LABEL_FIELDS: &[&str] = &[
    "name",
    "package",
    "repo_name",
    "repo_root",
    "workspace_name",
    "workspace_root",
];
pub const LABEL_METHODS: &[&str] = &["relative", "same_package_label"];

pub fn label_attr_enabled(name: &str, semantics: &StarlarkSemantics) -> bool {
    semantics.incompatible_enable_deprecated_label_apis
        || !matches!(name, "workspace_name" | "workspace_root" | "relative")
}

pub fn dir_attrs(x: &Value) -> Vec<String> {
    let mut attrs = Vec::new();
    match x {
        Value::Struct(s) => attrs.extend(s.visible_fields().map(|(k, _)| k.to_string())),
        Value::ProviderInstance { fields, .. } => {
            attrs.extend(fields.keys().map(ToString::to_string))
        }
        Value::Dict(_) => attrs.extend(DICT_METHODS.iter().map(|s| (*s).to_string())),
        Value::List(_) => attrs.extend(LIST_METHODS.iter().map(|s| (*s).to_string())),
        Value::Set(_) => attrs.extend(SET_METHODS.iter().map(|s| (*s).to_string())),
        Value::String(_) => attrs.extend(STRING_METHODS.iter().map(|s| (*s).to_string())),
        Value::Depset(_) => attrs.push("to_list".to_string()),
        Value::Label(_) => {
            attrs.extend(LABEL_FIELDS.iter().map(|s| (*s).to_string()));
            attrs.extend(LABEL_METHODS.iter().map(|s| (*s).to_string()));
        }
        Value::Host(kind, id) => match kind.as_str() {
            "target" => attrs.extend(
                [
                    "actions",
                    "data_runfiles",
                    "default_runfiles",
                    "files",
                    "files_to_run",
                    "label",
                    "output_groups",
                ]
                .iter()
                .map(|s| (*s).to_string()),
            ),
            "file" => attrs.extend(
                [
                    "basename",
                    "dirname",
                    "extension",
                    "is_directory",
                    "is_source",
                    "is_symlink",
                    "owner",
                    "path",
                    "root",
                    "short_path",
                    "tree_relative_path",
                ]
                .iter()
                .map(|s| (*s).to_string()),
            ),
            // `FragmentCollection.getFieldNames`: the id carries the comma-joined fragment names.
            "fragments" => {
                attrs.extend(id.split(',').filter(|n| !n.is_empty()).map(str::to_string));
            }
            "dotted_version" => attrs.extend(
                ["compare_to", "to_string", "version"]
                    .iter()
                    .map(|s| (*s).to_string()),
            ),
            "repository_ctx" => attrs.extend(
                [
                    "attr",
                    "delete",
                    "download",
                    "download_and_extract",
                    "execute",
                    "extract",
                    "file",
                    "getenv",
                    "name",
                    "original_name",
                    "os",
                    "patch",
                    "path",
                    "read",
                    "rename",
                    "repo_metadata",
                    "report_progress",
                    "symlink",
                    "template",
                    "watch",
                    "watch_tree",
                    "which",
                    "workspace_root",
                ]
                .iter()
                .map(|s| (*s).to_string()),
            ),
            "module_ctx" => attrs.extend(
                [
                    "download",
                    "download_and_extract",
                    "execute",
                    "extension_metadata",
                    "extract",
                    "facts",
                    "file",
                    "getenv",
                    "is_dev_dependency",
                    "modules",
                    "os",
                    "path",
                    "read",
                    "report_progress",
                    "root_module_has_non_dev_dependency",
                    "tag_sort_key",
                    "watch",
                    "which",
                ]
                .iter()
                .map(|s| (*s).to_string()),
            ),
            "path" => attrs.extend(
                [
                    "basename",
                    "dirname",
                    "exists",
                    "get_child",
                    "is_dir",
                    "readdir",
                    "realpath",
                ]
                .iter()
                .map(|s| (*s).to_string()),
            ),
            "exec_result" => attrs.extend(
                ["return_code", "stderr", "stdout"]
                    .iter()
                    .map(|s| (*s).to_string()),
            ),
            "pending_download" => attrs.push("wait".to_string()),
            _ => {}
        },
        _ => {}
    }
    attrs.sort();
    attrs.dedup();
    attrs
}

pub fn fallible_merge_sort<T: Clone, F>(items: &mut [T], cmp: &mut F) -> Result<(), StarlarkError>
where
    F: FnMut(&T, &T) -> Result<Ordering, StarlarkError>,
{
    let n = items.len();
    if n <= 1 {
        return Ok(());
    }
    // Sort a permutation of indices (the same top-down split and comparison order as sorting
    // the values, so the same comparisons run and the same error surfaces first) and move
    // each value once at the end, rather than cloning values at every merge level.
    let mut order: Vec<usize> = (0..n).collect();
    let mut scratch: Vec<usize> = Vec::with_capacity(n);
    merge_sort_indices(items, &mut order, &mut scratch, cmp)?;
    let sorted: Vec<T> = order.iter().map(|&i| items[i].clone()).collect();
    for (slot, v) in items.iter_mut().zip(sorted) {
        *slot = v;
    }
    Ok(())
}

fn merge_sort_indices<T, F>(
    items: &[T],
    order: &mut [usize],
    scratch: &mut Vec<usize>,
    cmp: &mut F,
) -> Result<(), StarlarkError>
where
    F: FnMut(&T, &T) -> Result<Ordering, StarlarkError>,
{
    let n = order.len();
    if n <= 1 {
        return Ok(());
    }
    let mid = n / 2;
    merge_sort_indices(items, &mut order[..mid], scratch, cmp)?;
    merge_sort_indices(items, &mut order[mid..], scratch, cmp)?;
    scratch.clear();
    scratch.extend_from_slice(&order[..mid]);
    let (mut i, mut j, mut k) = (0, mid, 0);
    while i < scratch.len() && j < n {
        if cmp(&items[scratch[i]], &items[order[j]])? != Ordering::Greater {
            order[k] = scratch[i];
            i += 1;
        } else {
            order[k] = order[j];
            j += 1;
        }
        k += 1;
    }
    while i < scratch.len() {
        order[k] = scratch[i];
        i += 1;
        k += 1;
    }
    Ok(())
}

/// Orders strings by UTF-16 code unit, as Java's `String.compareTo` does, without encoding.
/// Code point order (what `str::cmp` gives) differs only when a supplementary character meets a
/// BMP character at or above U+E000.
pub fn cmp_utf16(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let Some(mut i) = ab.iter().zip(bb).position(|(x, y)| x != y) else {
        return ab.len().cmp(&bb.len());
    };
    while !a.is_char_boundary(i) {
        i -= 1;
    }
    let (Some(c1), Some(c2)) = (a[i..].chars().next(), b[i..].chars().next()) else {
        return ab.len().cmp(&bb.len());
    };
    let unit = |c: char| {
        let c = c as u32;
        if c >= 0x1_0000 {
            0xD800 + ((c - 0x1_0000) >> 10)
        } else {
            c
        }
    };
    unit(c1).cmp(&unit(c2)).then(c1.cmp(&c2))
}

pub fn eval_universal_function(
    name: &str,
    pos_args: &[Value],
    kw_args: &BTreeMap<String, Value>,
) -> Result<Option<Value>, StarlarkError> {
    eval_universal_function_in(name, pos_args, kw_args, &Mutability::create())
}

/// Converts `val` to a signed 32-bit integer (`StarlarkInt.toInt`).
pub fn to_int32(val: &Value, what: &str) -> Result<i32, StarlarkError> {
    let Value::Int(i) = val else {
        return Err(StarlarkError(format!(
            "got {} for {what}, want int",
            val.type_name()
        )));
    };
    let Some(v64) = i.to_i64() else {
        return Err(StarlarkError(format!(
            "got {i} for {what}, want value in signed 32-bit range"
        )));
    };
    i32::try_from(v64).map_err(|_| {
        StarlarkError(format!(
            "got {i} for {what}, want value in signed 32-bit range"
        ))
    })
}

fn bind_1pos<'a>(
    fn_name: &str,
    param: &str,
    pos_args: &'a [Value],
    kw_args: &'a BTreeMap<String, Value>,
    optional: bool,
) -> Result<Option<&'a Value>, StarlarkError> {
    if pos_args.len() > 1 {
        return Err(StarlarkError(format!(
            "{fn_name}() accepts no more than 1 positional argument but got {}",
            pos_args.len()
        )));
    }
    for k in kw_args.keys() {
        if k != param {
            return Err(StarlarkError(format!(
                "{fn_name}() got unexpected keyword argument '{k}'"
            )));
        }
    }
    if !pos_args.is_empty() && kw_args.contains_key(param) {
        return Err(StarlarkError(format!(
            "{fn_name}() got multiple values for parameter '{param}'"
        )));
    }
    let val = pos_args.first().or_else(|| kw_args.get(param));
    if val.is_none() && !optional {
        return Err(StarlarkError(format!(
            "{fn_name}() missing 1 required positional argument: {param}"
        )));
    }
    Ok(val)
}

pub fn eval_universal_function_in(
    name: &str,
    pos_args: &[Value],
    kw_args: &BTreeMap<String, Value>,
    mutability: &Arc<Mutability>,
) -> Result<Option<Value>, StarlarkError> {
    eval_universal_function_with_semantics(
        name,
        pos_args,
        kw_args,
        mutability,
        &StarlarkSemantics::default(),
    )
}

pub fn eval_universal_function_with_semantics(
    name: &str,
    pos_args: &[Value],
    kw_args: &BTreeMap<String, Value>,
    mutability: &Arc<Mutability>,
    semantics: &StarlarkSemantics,
) -> Result<Option<Value>, StarlarkError> {
    match name {
        "abs" => {
            let x = bind_1pos("abs", "x", pos_args, kw_args, false)?.unwrap();
            match x {
                Value::Int(i) => Ok(Some(Value::Int(i.abs()))),
                Value::Float(f) => Ok(Some(Value::Float(f.abs()))),
                other => Err(StarlarkError(format!(
                    "type '{}' does not support abs()",
                    other.type_name()
                ))),
            }
        }
        "all" => {
            let x = bind_1pos("all", "elements", pos_args, kw_args, false)?.unwrap();
            if let Value::Range(r) = x {
                for i in 0..r.len {
                    let v = r.start + (i as i64) * r.step;
                    if v == 0 {
                        return Ok(Some(Value::Bool(false)));
                    }
                }
                return Ok(Some(Value::Bool(true)));
            }
            let items = value_to_sequence(x)?;
            for item in items {
                if !item.is_truthy() {
                    return Ok(Some(Value::Bool(false)));
                }
            }
            Ok(Some(Value::Bool(true)))
        }
        "any" => {
            let x = bind_1pos("any", "elements", pos_args, kw_args, false)?.unwrap();
            if let Value::Range(r) = x {
                for i in 0..r.len {
                    let v = r.start + (i as i64) * r.step;
                    if v != 0 {
                        return Ok(Some(Value::Bool(true)));
                    }
                }
                return Ok(Some(Value::Bool(false)));
            }
            let items = value_to_sequence(x)?;
            for item in items {
                if item.is_truthy() {
                    return Ok(Some(Value::Bool(true)));
                }
            }
            Ok(Some(Value::Bool(false)))
        }
        "bool" => {
            let x = bind_1pos("bool", "x", pos_args, kw_args, true)?;
            let b = x
                .map(crate::types::value::Value::is_truthy)
                .unwrap_or(false);
            Ok(Some(Value::Bool(b)))
        }
        "dict" => {
            if pos_args.len() > 1 {
                return Err(StarlarkError(format!(
                    "dict() accepts no more than 1 positional argument but got {}",
                    pos_args.len()
                )));
            }
            let mut dict = StarlarkDict::new_in(Arc::clone(mutability));
            if let Some(first) = pos_args.first() {
                for (k, v) in unpack_dict_pairs(first, "dict")? {
                    dict.insert(k, v)?;
                }
            }
            for (k, v) in kw_args {
                dict.insert(Value::String(k.clone()), v.clone())?;
            }
            Ok(Some(Value::Dict(Arc::new(Mutex::new(dict)))))
        }
        "dir" => {
            let x = bind_1pos("dir", "x", pos_args, kw_args, false)?.unwrap();
            let mut attrs = dir_attrs(x);
            if matches!(x, Value::Label(_)) {
                attrs.retain(|name| label_attr_enabled(name, semantics));
            }
            if let Value::ProviderInstance { provider_name, .. } = x {
                attrs.retain(|name| !crate::platforms_api_guarded(provider_name, name, semantics));
                if provider_name == "FeatureFlagInfo"
                    && !attrs.iter().any(|a| a == "is_valid_value")
                {
                    attrs.push("is_valid_value".to_string());
                    attrs.sort();
                }
            }
            Ok(Some(Value::List(Arc::new(Mutex::new(
                StarlarkList::new_in(
                    attrs.into_iter().map(Value::String).collect(),
                    Arc::clone(mutability),
                ),
            )))))
        }
        "enumerate" => {
            if pos_args.len() > 2 {
                return Err(StarlarkError(format!(
                    "enumerate() accepts no more than 2 positional arguments but got {}",
                    pos_args.len()
                )));
            }
            for k in kw_args.keys() {
                if k != "list" && k != "start" {
                    return Err(StarlarkError(format!(
                        "enumerate() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !pos_args.is_empty() && kw_args.contains_key("list") {
                return Err(StarlarkError(
                    "enumerate() got multiple values for parameter 'list'".to_string(),
                ));
            }
            if pos_args.len() >= 2 && kw_args.contains_key("start") {
                return Err(StarlarkError(
                    "enumerate() got multiple values for parameter 'start'".to_string(),
                ));
            }
            let x = pos_args
                .first()
                .or_else(|| kw_args.get("list"))
                .ok_or_else(|| {
                    StarlarkError("enumerate() missing 1 required positional argument: list".into())
                })?;
            let start = match pos_args.get(1).or_else(|| kw_args.get("start")) {
                None => 0i32,
                Some(v) => to_int32(v, "start")?,
            };
            let items = value_to_sequence(x)?;
            let mut pairs = Vec::with_capacity(items.len());
            for (i, item) in items.into_iter().enumerate() {
                let idx = start.wrapping_add(i as i32);
                pairs.push(Value::Tuple(vec![
                    Value::Int(BigInt::from_i64(idx as i64)),
                    item,
                ]));
            }
            Ok(Some(Value::List(Arc::new(Mutex::new(
                StarlarkList::new_in(pairs, Arc::clone(mutability)),
            )))))
        }
        "float" => {
            let x_opt = bind_1pos("float", "x", pos_args, kw_args, true)?;
            let Some(x) = x_opt else {
                return Ok(Some(Value::Float(0.0)));
            };
            let val = match x {
                Value::Float(f) => *f,
                Value::Int(i) => i.to_f64_checked()?,
                Value::Bool(b) => {
                    if *b {
                        1.0
                    } else {
                        0.0
                    }
                }
                Value::String(s) => {
                    // Mirrors MethodLibrary.floatForStarlark.
                    let eq = |t: &str| s.eq_ignore_ascii_case(t);
                    if s.is_empty() {
                        return Err(StarlarkError("empty string".to_string()));
                    }
                    let last = s.chars().last().map(|c| c.to_ascii_lowercase());
                    if matches!(last, Some('n' | 'f' | 'y')) {
                        if eq("nan") || eq("+nan") || eq("-nan") {
                            f64::NAN
                        } else if eq("inf") || eq("+inf") || eq("+infinity") {
                            f64::INFINITY
                        } else if eq("-inf") || eq("-infinity") {
                            f64::NEG_INFINITY
                        } else {
                            return Err(StarlarkError(format!("invalid float literal: {s}")));
                        }
                    } else {
                        // Java's Double.parseDouble trims whitespace (chars <= ' ') and
                        // accepts a trailing d/D/f/F type suffix; hex floats are not supported.
                        let t = s.trim_matches(|c: char| c <= ' ');
                        let t = t.strip_suffix(['d', 'D', 'f', 'F']).unwrap_or(t);
                        let ok = !t.is_empty()
                            && t.bytes().all(|c| {
                                c.is_ascii_digit() || matches!(c, b'+' | b'-' | b'.' | b'e' | b'E')
                            });
                        let f = if ok { t.parse::<f64>().ok() } else { None };
                        let Some(f) = f else {
                            return Err(StarlarkError(format!("invalid float literal: {s}")));
                        };
                        if !f.is_finite() {
                            return Err(StarlarkError(
                                "floating-point number too large".to_string(),
                            ));
                        }
                        f
                    }
                }
                other => {
                    return Err(StarlarkError(format!(
                        "cannot convert {} to float",
                        other.type_name()
                    )))
                }
            };
            Ok(Some(Value::Float(val)))
        }
        "getattr" => {
            if pos_args.len() > 3 {
                return Err(StarlarkError(format!(
                    "getattr() accepts no more than 3 positional arguments but got {}",
                    pos_args.len()
                )));
            }
            for k in kw_args.keys() {
                if k != "x" && k != "name" && k != "default" {
                    return Err(StarlarkError(format!(
                        "getattr() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !pos_args.is_empty() && kw_args.contains_key("x") {
                return Err(StarlarkError(
                    "getattr() got multiple values for parameter 'x'".to_string(),
                ));
            }
            if pos_args.len() >= 2 && kw_args.contains_key("name") {
                return Err(StarlarkError(
                    "getattr() got multiple values for parameter 'name'".to_string(),
                ));
            }
            if pos_args.len() >= 3 && kw_args.contains_key("default") {
                return Err(StarlarkError(
                    "getattr() got multiple values for parameter 'default'".to_string(),
                ));
            }
            let x = pos_args
                .first()
                .or_else(|| kw_args.get("x"))
                .ok_or_else(|| {
                    StarlarkError("getattr() requires at least 2 arguments".to_string())
                })?;
            let name = pos_args
                .get(1)
                .or_else(|| kw_args.get("name"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    StarlarkError("getattr() attribute name must be string".to_string())
                })?;
            let has_default = pos_args.len() >= 3 || kw_args.contains_key("default");
            let default = if has_default {
                Some(
                    pos_args
                        .get(2)
                        .or_else(|| kw_args.get("default"))
                        .cloned()
                        .unwrap_or(Value::None),
                )
            } else {
                None
            };

            match x {
                Value::Struct(s) => match s.get(name) {
                    Ok(val) => Ok(Some(val)),
                    Err(e) => {
                        if let Some(def) = default {
                            Ok(Some(def))
                        } else {
                            Err(e)
                        }
                    }
                },
                Value::ProviderInstance {
                    fields,
                    provider_name,
                } => match fields
                    .get(name)
                    .filter(|_| !crate::platforms_api_guarded(provider_name, name, semantics))
                {
                    Some(v) => Ok(Some(v.clone())),
                    None => match default {
                        Some(d) => Ok(Some(d)),
                        None => {
                            let dym = did_you_mean(
                                name,
                                fields.keys().map(zel_util::field_key::FieldKey::as_str),
                            );
                            Err(StarlarkError(format!(
                                "'{}' value has no field or method '{name}'{dym}",
                                x.type_name()
                            )))
                        }
                    },
                },
                Value::Label(l) if label_attr_enabled(name, semantics) => match name {
                    "name" => Ok(Some(Value::String(l.name().to_string()))),
                    "package" => Ok(Some(Value::String(l.package_name().to_string()))),
                    "repo_name" | "workspace_name" => {
                        if !l.repository().is_visible() {
                            return Err(StarlarkError(format!(
                                "'{name}' is not allowed on invalid Label {l}"
                            )));
                        }
                        Ok(Some(Value::String(l.repository().name().to_string())))
                    }
                    "repo_root" | "workspace_root" => {
                        if !l.repository().is_visible() {
                            return Err(StarlarkError(format!(
                                "'{name}' is not allowed on invalid Label {l}"
                            )));
                        }
                        Ok(Some(Value::String(l.workspace_root(
                            semantics.experimental_sibling_repository_layout,
                        ))))
                    }
                    _ => match default {
                        Some(d) => Ok(Some(d)),
                        None => {
                            let attrs = dir_attrs(x);
                            let dym =
                                did_you_mean(name, attrs.iter().map(std::string::String::as_str));
                            Err(StarlarkError(format!(
                                "'Label' value has no field or method '{name}'{dym}"
                            )))
                        }
                    },
                },
                _ => {
                    if let Some(def) = default {
                        Ok(Some(def))
                    } else {
                        let attrs = dir_attrs(x);
                        let dym = did_you_mean(name, attrs.iter().map(std::string::String::as_str));
                        Err(StarlarkError(format!(
                            "'{}' value has no field or method '{name}'{dym}",
                            x.type_name()
                        )))
                    }
                }
            }
        }
        "hasattr" => {
            if pos_args.len() > 2 {
                return Err(StarlarkError(format!(
                    "hasattr() accepts no more than 2 positional arguments but got {}",
                    pos_args.len()
                )));
            }
            for k in kw_args.keys() {
                if k != "x" && k != "name" {
                    return Err(StarlarkError(format!(
                        "hasattr() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !pos_args.is_empty() && kw_args.contains_key("x") {
                return Err(StarlarkError(
                    "hasattr() got multiple values for parameter 'x'".to_string(),
                ));
            }
            if pos_args.len() >= 2 && kw_args.contains_key("name") {
                return Err(StarlarkError(
                    "hasattr() got multiple values for parameter 'name'".to_string(),
                ));
            }
            let x = pos_args
                .first()
                .or_else(|| kw_args.get("x"))
                .ok_or_else(|| {
                    StarlarkError("hasattr() requires at least 2 arguments".to_string())
                })?;
            let name = pos_args
                .get(1)
                .or_else(|| kw_args.get("name"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    StarlarkError("hasattr() attribute name must be string".to_string())
                })?;

            let res = match x {
                Value::Struct(s) => s.visible_fields().any(|(k, _)| k.as_str() == name),
                Value::Dict(_) => DICT_METHODS.contains(&name),
                Value::ProviderInstance {
                    fields,
                    provider_name,
                } => {
                    (fields.contains_key(name)
                        && !crate::platforms_api_guarded(provider_name, name, semantics))
                        || (provider_name == "FeatureFlagInfo" && name == "is_valid_value")
                }
                Value::Depset(_) => name == "to_list",
                Value::Label(_) => {
                    label_attr_enabled(name, semantics)
                        && (LABEL_FIELDS.contains(&name) || LABEL_METHODS.contains(&name))
                }
                Value::List(_) => LIST_METHODS.contains(&name),
                Value::Set(_) => SET_METHODS.contains(&name),
                Value::Tuple(_) => false,
                Value::String(_) => STRING_METHODS.contains(&name),
                Value::Host(kind, _) => match kind.as_str() {
                    "dotted_version" => {
                        name == "compare_to" || name == "to_string" || name == "version"
                    }
                    _ => false,
                },
                _ => false,
            };
            Ok(Some(Value::Bool(res)))
        }
        "hash" => {
            let v = bind_1pos("hash", "value", pos_args, kw_args, false)?.unwrap();
            let s = match v {
                Value::String(s) => s.as_str(),
                other => {
                    return Err(StarlarkError(format!(
                    "in call to hash(), parameter 'value' got value of type '{}', want 'string'",
                    other.type_name()
                )))
                }
            };
            // Deterministic Java String.hashCode() over UTF-16 code units returning 32-bit int
            let mut h: i32 = 0;
            for u in s.encode_utf16() {
                h = h.wrapping_mul(31).wrapping_add(u as i32);
            }
            Ok(Some(Value::Int(BigInt::from_i64(h as i64))))
        }
        "int" => {
            if pos_args.len() > 2 {
                return Err(StarlarkError(format!(
                    "int() accepts no more than 2 positional arguments but got {}",
                    pos_args.len()
                )));
            }
            for k in kw_args.keys() {
                if k != "x" && k != "base" {
                    return Err(StarlarkError(format!(
                        "int() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !pos_args.is_empty() && kw_args.contains_key("x") {
                return Err(StarlarkError(
                    "int() got multiple values for parameter 'x'".to_string(),
                ));
            }
            if pos_args.len() >= 2 && kw_args.contains_key("base") {
                return Err(StarlarkError(
                    "int() got multiple values for parameter 'base'".to_string(),
                ));
            }
            let x = pos_args
                .first()
                .or_else(|| kw_args.get("x"))
                .ok_or_else(|| {
                    StarlarkError("int() missing 1 required positional argument: x".to_string())
                })?;
            let base_arg = pos_args.get(1).or_else(|| kw_args.get("base"));

            if let Some(b_val) = base_arg {
                if !matches!(x, Value::String(_)) {
                    return Err(StarlarkError(
                        "int() can't convert non-string with explicit base".to_string(),
                    ));
                }
                let base_i32 = to_int32(b_val, "base")?;
                let Value::String(s) = x else { unreachable!() };
                let val = parse_starlark_int_str(s, Some(base_i32))?;
                return Ok(Some(Value::Int(val)));
            }

            let val = match x {
                Value::Int(i) => i.clone(),
                Value::Float(f) => crate::bigint::finite_double_to_int_exact(*f)?,
                Value::Bool(b) => BigInt::from_u64(if *b { 1 } else { 0 }),
                Value::String(s) => parse_starlark_int_str(s, None)?,
                other => {
                    return Err(StarlarkError(format!(
                        "got {} for int(), want int, float, bool, or string",
                        other.type_name()
                    )))
                }
            };
            Ok(Some(Value::Int(val)))
        }
        "len" => {
            let x = bind_1pos("len", "x", pos_args, kw_args, false)?.unwrap();
            let len = match x {
                Value::String(s) if semantics.internal_starlark_utf_8_byte_strings => {
                    // A raw non-UTF-8 byte is stored as a 3-byte marker char but counts as 1 byte.
                    let b = s.as_bytes();
                    let mut n = b.len();
                    let mut i = 0;
                    while let Some(p) = b[i..].iter().position(|&x| x == 0xEF) {
                        let at = i + p;
                        if b.get(at + 1).is_some_and(|&c| (0x9C..=0x9F).contains(&c)) {
                            n -= 2;
                        }
                        i = at + 1;
                    }
                    n
                }
                Value::String(s) => s.encode_utf16().count(),
                Value::List(l) => l.lock().unwrap().elements.len(),
                Value::Tuple(t) => t.len(),
                Value::Dict(d) => d.lock().unwrap().len(),
                Value::Set(s) => s.lock().unwrap().len(),
                Value::Range(r) => r.len,
                Value::ProviderInstance {
                    provider_name,
                    fields,
                } if provider_name == "OutputGroupInfo" => fields.len(),
                other => {
                    return Err(StarlarkError(format!(
                        "{} is not iterable",
                        other.type_name()
                    )))
                }
            };
            Ok(Some(Value::Int(BigInt::from_u64(len as u64))))
        }
        "list" => {
            let x = bind_1pos("list", "x", pos_args, kw_args, true)?;
            let Some(v) = x else {
                return Ok(Some(Value::List(Arc::new(Mutex::new(
                    StarlarkList::new_in(Vec::new(), Arc::clone(mutability)),
                )))));
            };
            let items = value_to_sequence(v)?;
            Ok(Some(Value::List(Arc::new(Mutex::new(
                StarlarkList::new_in(items, Arc::clone(mutability)),
            )))))
        }
        "max" => {
            for k in kw_args.keys() {
                if k != "key" {
                    return Err(StarlarkError(format!(
                        "max() got unexpected keyword argument: {k}"
                    )));
                }
            }
            let items = if pos_args.len() == 1 {
                value_to_sequence(&pos_args[0])?
            } else if pos_args.is_empty() {
                return Err(StarlarkError("expected at least one item".to_string()));
            } else {
                pos_args.to_vec()
            };
            if items.is_empty() {
                return Err(StarlarkError("expected at least one item".to_string()));
            }
            if let Some(k) = kw_args.get("key") {
                if !matches!(k, Value::None) && !is_callable(k) {
                    return Err(StarlarkError(format!(
                        "parameter 'key' got value of type '{}', want 'callable or NoneType'",
                        k.type_name()
                    )));
                }
            }
            let mut max_item = items[0].clone();
            for item in &items[1..] {
                if compare_values(item, &max_item)? == Ordering::Greater {
                    max_item = item.clone();
                }
            }
            Ok(Some(max_item))
        }
        "min" => {
            for k in kw_args.keys() {
                if k != "key" {
                    return Err(StarlarkError(format!(
                        "min() got unexpected keyword argument: {k}"
                    )));
                }
            }
            let items = if pos_args.len() == 1 {
                value_to_sequence(&pos_args[0])?
            } else if pos_args.is_empty() {
                return Err(StarlarkError("expected at least one item".to_string()));
            } else {
                pos_args.to_vec()
            };
            if items.is_empty() {
                return Err(StarlarkError("expected at least one item".to_string()));
            }
            if let Some(k) = kw_args.get("key") {
                if !matches!(k, Value::None) && !is_callable(k) {
                    return Err(StarlarkError(format!(
                        "parameter 'key' got value of type '{}', want 'callable or NoneType'",
                        k.type_name()
                    )));
                }
            }
            let mut min_item = items[0].clone();
            for item in &items[1..] {
                if compare_values(item, &min_item)? == Ordering::Less {
                    min_item = item.clone();
                }
            }
            Ok(Some(min_item))
        }
        "range" => {
            if !kw_args.is_empty() {
                let k = kw_args.keys().next().unwrap();
                return Err(StarlarkError(format!(
                    "range() got unexpected keyword argument '{k}'"
                )));
            }
            let (start, stop, step) = match pos_args {
                [stop_val] => (0i64, to_int32(stop_val, "stop")? as i64, 1i64),
                [start_val, stop_val] => (
                    to_int32(start_val, "start")? as i64,
                    to_int32(stop_val, "stop")? as i64,
                    1i64,
                ),
                [start_val, stop_val, step_val] => (
                    to_int32(start_val, "start")? as i64,
                    to_int32(stop_val, "stop")? as i64,
                    to_int32(step_val, "step")? as i64,
                ),
                _ => {
                    return Err(StarlarkError(
                        "range() requires 1 to 3 positional arguments".to_string(),
                    ))
                }
            };
            let r = RangeList::new(start, stop, step)?;
            Ok(Some(Value::Range(r)))
        }
        "repr" => {
            let x = bind_1pos("repr", "x", pos_args, kw_args, false)?.unwrap();
            Ok(Some(Value::String(x.repr())))
        }
        "reversed" => {
            let x = bind_1pos("reversed", "sequence", pos_args, kw_args, false)?.unwrap();
            if !matches!(x, Value::List(_) | Value::Tuple(_) | Value::Range(_)) {
                return Err(StarlarkError(format!(
                    "in call to reversed(), parameter 'sequence' got value of type '{}', want 'sequence'",
                    x.type_name()
                )));
            }
            let mut items = value_to_sequence(x)?;
            items.reverse();
            Ok(Some(Value::List(Arc::new(Mutex::new(
                StarlarkList::new_in(items, Arc::clone(mutability)),
            )))))
        }
        "set" => {
            if !semantics.experimental_enable_starlark_set {
                return Err(StarlarkError(
                    "Use of set() requires --experimental_enable_starlark_set".to_string(),
                ));
            }
            let x = bind_1pos("set", "elements", pos_args, kw_args, true)?;
            let Some(v) = x else {
                return Ok(Some(Value::Set(Arc::new(Mutex::new(StarlarkSet::new_in(
                    Arc::clone(mutability),
                ))))));
            };
            let items = value_to_sequence(v)?;
            let s = StarlarkSet::from_elements_in(items, Arc::clone(mutability))?;
            Ok(Some(Value::Set(Arc::new(Mutex::new(s)))))
        }
        "sorted" => {
            if pos_args.len() > 3 {
                return Err(StarlarkError(format!(
                    "sorted() accepts no more than 3 positional arguments but got {}",
                    pos_args.len()
                )));
            }
            for k in kw_args.keys() {
                if k != "iterable" && k != "key" && k != "reverse" {
                    return Err(StarlarkError(format!(
                        "sorted() got unexpected keyword argument: {k}"
                    )));
                }
            }
            if !pos_args.is_empty() && kw_args.contains_key("iterable") {
                return Err(StarlarkError(
                    "sorted() got multiple values for parameter 'iterable'".to_string(),
                ));
            }
            if pos_args.len() >= 2 && kw_args.contains_key("key") {
                return Err(StarlarkError(
                    "sorted() got multiple values for parameter 'key'".to_string(),
                ));
            }
            if pos_args.len() >= 3 && kw_args.contains_key("reverse") {
                return Err(StarlarkError(
                    "sorted() got multiple values for parameter 'reverse'".to_string(),
                ));
            }
            let x = pos_args
                .first()
                .or_else(|| kw_args.get("iterable"))
                .ok_or_else(|| {
                    StarlarkError(
                        "sorted() missing 1 required positional argument: iterable".to_string(),
                    )
                })?;
            let key_arg = pos_args.get(1).or_else(|| kw_args.get("key"));
            if let Some(k) = key_arg {
                if !matches!(k, Value::None) && !is_callable(k) {
                    return Err(StarlarkError(format!(
                        "parameter 'key' got value of type '{}', want 'callable or NoneType'",
                        k.type_name()
                    )));
                }
            }
            let rev_arg = pos_args.get(2).or_else(|| kw_args.get("reverse"));
            let reverse = match rev_arg {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(other) => {
                    return Err(StarlarkError(format!(
                        "got value of type '{}' for parameter 'reverse', want 'bool'",
                        other.type_name()
                    )));
                }
            };
            let mut items = value_to_sequence(x)?;
            fallible_merge_sort(&mut items, &mut |a, b| {
                let ord = compare_values(a, b)?;
                Ok(if reverse { ord.reverse() } else { ord })
            })?;
            Ok(Some(Value::List(Arc::new(Mutex::new(
                StarlarkList::new_in(items, Arc::clone(mutability)),
            )))))
        }
        "str" => {
            let x = bind_1pos("str", "x", pos_args, kw_args, false)?.unwrap();
            let s = match x {
                Value::Label(l) => l.unambiguous_canonical_form(),
                v => v.to_string(),
            };
            Ok(Some(Value::String(s)))
        }
        "tuple" => {
            let x = bind_1pos("tuple", "x", pos_args, kw_args, true)?;
            let Some(v) = x else {
                return Ok(Some(Value::Tuple(Vec::new())));
            };
            let items = value_to_sequence(v)?;
            Ok(Some(Value::Tuple(items)))
        }
        "type" => {
            let x = bind_1pos("type", "x", pos_args, kw_args, false)?.unwrap();
            Ok(Some(Value::String(x.type_name().to_string())))
        }
        "zip" => {
            if !kw_args.is_empty() {
                let k = kw_args.keys().next().unwrap();
                return Err(StarlarkError(format!(
                    "zip() got unexpected keyword argument '{k}'"
                )));
            }
            if pos_args.is_empty() {
                return Ok(Some(Value::List(Arc::new(Mutex::new(
                    StarlarkList::new_in(Vec::new(), Arc::clone(mutability)),
                )))));
            }
            let mut seqs = Vec::new();
            for arg in pos_args {
                seqs.push(value_to_sequence(arg)?);
            }
            let min_len = seqs.iter().map(std::vec::Vec::len).min().unwrap_or(0);
            let mut out = Vec::with_capacity(min_len);
            for i in 0..min_len {
                let tuple_items: Vec<Value> = seqs.iter().map(|s| s[i].clone()).collect();
                out.push(Value::Tuple(tuple_items));
            }
            Ok(Some(Value::List(Arc::new(Mutex::new(
                StarlarkList::new_in(out, Arc::clone(mutability)),
            )))))
        }
        "chr" => {
            let x = bind_1pos("chr", "i", pos_args, kw_args, false)?.unwrap();
            let cp = to_int32(x, "i")?;
            if !(0..=0x10ffff).contains(&cp) {
                return Err(StarlarkError(format!(
                    "chr() arg not in range(0x110000) (got {cp})"
                )));
            }
            let ch = char::from_u32(cp as u32).unwrap_or('\u{FFFD}');
            Ok(Some(Value::String(ch.to_string())))
        }
        "ord" => {
            let x = bind_1pos("ord", "s", pos_args, kw_args, false)?.unwrap();
            let Some(s) = x.as_str() else {
                return Err(StarlarkError(format!(
                    "in call to ord(), parameter 's' got value of type '{}', want 'string'",
                    x.type_name()
                )));
            };
            let mut chars = s.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return Err(StarlarkError(format!(
                    "ord() expected a string of length 1, but got length {}",
                    s.encode_utf16().count()
                )));
            };
            Ok(Some(Value::Int(BigInt::from_u64(c as u64))))
        }
        _ => Ok(None),
    }
}

fn parse_starlark_int_str(raw: &str, explicit_base: Option<i32>) -> Result<BigInt, StarlarkError> {
    if let Some(b) = explicit_base {
        if b != 0 && !(2..=36).contains(&b) {
            return Err(StarlarkError(format!(
                "invalid base {b} (want 2 <= base <= 36)"
            )));
        }
    }
    let repr_raw = Value::String(raw.to_string()).repr();
    let base = explicit_base.unwrap_or(10);
    // Bazel StarlarkInt.parse rejects surrounding whitespace.
    if raw.is_empty()
        || raw.chars().next().is_some_and(char::is_whitespace)
        || raw.chars().last().is_some_and(char::is_whitespace)
    {
        let b_disp = if base == 0 { 10 } else { base };
        return Err(StarlarkError(format!(
            "invalid base-{b_disp} literal: {repr_raw}"
        )));
    }
    let (neg, rest) = if let Some(r) = raw.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = raw.strip_prefix('+') {
        (false, r)
    } else {
        (false, raw)
    };
    if rest.is_empty() {
        let b_disp = if base == 0 { 10 } else { base };
        return Err(StarlarkError(format!(
            "invalid base-{b_disp} literal: {repr_raw}"
        )));
    }
    let (eff_base, digits) = if base == 0 {
        if let Some(d) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            (16u32, d)
        } else if let Some(d) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
            (8u32, d)
        } else if let Some(d) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
            (2u32, d)
        } else if rest.starts_with('0') && rest.bytes().any(|b| b != b'0') {
            return Err(StarlarkError(format!(
                "cannot infer base when string begins with a 0: {repr_raw}"
            )));
        } else {
            (10u32, rest)
        }
    } else {
        let bu = base as u32;
        let d = match bu {
            16 => rest
                .strip_prefix("0x")
                .or_else(|| rest.strip_prefix("0X"))
                .unwrap_or(rest),
            8 => rest
                .strip_prefix("0o")
                .or_else(|| rest.strip_prefix("0O"))
                .unwrap_or(rest),
            2 => rest
                .strip_prefix("0b")
                .or_else(|| rest.strip_prefix("0B"))
                .unwrap_or(rest),
            _ => rest,
        };
        (bu, d)
    };
    if digits.is_empty() || digits.starts_with('+') || digits.starts_with('-') {
        return Err(StarlarkError(format!(
            "invalid base-{eff_base} literal: {repr_raw}"
        )));
    }
    let mut val = BigInt::from_str_radix(digits, eff_base)
        .map_err(|_| StarlarkError(format!("invalid base-{eff_base} literal: {repr_raw}")))?;
    if neg && !val.is_zero() {
        val = val.neg();
    }
    Ok(val)
}

pub fn value_to_sequence(val: &Value) -> Result<Vec<Value>, StarlarkError> {
    match val {
        Value::List(l) => Ok(l.lock().unwrap().elements.clone()),
        Value::Tuple(t) => Ok(t.clone()),
        Value::Set(s) => Ok(s.lock().unwrap().elements.clone()),
        Value::Range(r) => Ok(r
            .to_vec()
            .into_iter()
            .map(|i| Value::Int(BigInt::from_i64(i)))
            .collect()),
        Value::Dict(d) => Ok(d.lock().unwrap().keys()),
        Value::ProviderInstance {
            provider_name,
            fields,
        } if provider_name == "OutputGroupInfo" => Ok(fields
            .keys()
            .map(|k| Value::String(k.to_string()))
            .collect()),
        other => Err(StarlarkError(format!(
            "got value of type '{}', want 'iterable'",
            other.type_name()
        ))),
    }
}

pub fn unpack_dict_pairs(val: &Value, fn_name: &str) -> Result<Vec<(Value, Value)>, StarlarkError> {
    if let Value::Dict(d) = val {
        return Ok(d.lock().unwrap().items());
    }
    let seq = value_to_sequence(val).map_err(|_| {
        StarlarkError(format!(
            "in {fn_name}, got {}, want iterable",
            val.type_name()
        ))
    })?;
    let mut pairs = Vec::with_capacity(seq.len());
    for (idx, item) in seq.iter().enumerate() {
        let sub = value_to_sequence(item).map_err(|_| {
            StarlarkError(format!(
                "in {fn_name}, dictionary update sequence element #{idx} is not iterable ({})",
                item.type_name()
            ))
        })?;
        if sub.len() != 2 {
            return Err(StarlarkError(format!(
                "in {fn_name}, item #{idx} has length {}, but exactly two elements are required",
                sub.len()
            )));
        }
        let mut it = sub.into_iter();
        pairs.push((it.next().unwrap(), it.next().unwrap()));
    }
    Ok(pairs)
}

pub fn compare_values(a: &Value, b: &Value) -> Result<Ordering, StarlarkError> {
    match (a, b) {
        (Value::Int(i1), Value::Int(i2)) => Ok(i1.cmp(i2)),
        (Value::Float(f1), Value::Float(f2)) => {
            if f1.is_nan() && f2.is_nan() {
                Ok(Ordering::Equal)
            } else if f1.is_nan() {
                Ok(Ordering::Greater)
            } else if f2.is_nan() {
                Ok(Ordering::Less)
            } else {
                Ok(f1.partial_cmp(f2).unwrap_or(Ordering::Equal))
            }
        }
        (Value::Int(i), Value::Float(f)) => Ok(crate::bigint::compare_int_and_float(i, *f)),
        (Value::Float(f), Value::Int(i)) => {
            Ok(crate::bigint::compare_int_and_float(i, *f).reverse())
        }
        (Value::String(s1), Value::String(s2)) => Ok(cmp_utf16(s1, s2)),
        (Value::Label(l1), Value::Label(l2)) => {
            Ok(cmp_utf16(l1.repository().name(), l2.repository().name())
                .then_with(|| cmp_utf16(l1.package_name(), l2.package_name()))
                .then_with(|| cmp_utf16(l1.name(), l2.name())))
        }
        (Value::Bool(b1), Value::Bool(b2)) => Ok(b1.cmp(b2)),
        // Apple `DottedVersion` host objects are comparable.
        (Value::Host(k1, v1), Value::Host(k2, v2))
            if k1 == "dotted_version" && k2 == "dotted_version" =>
        {
            Ok(dotted_version_cmp(v1, v2))
        }
        (Value::List(l1), Value::List(l2)) => {
            if Arc::ptr_eq(l1, l2) {
                return Ok(Ordering::Equal);
            }
            let e1 = l1.lock().unwrap().elements.clone();
            let e2 = l2.lock().unwrap().elements.clone();
            for (x, y) in e1.iter().zip(e2.iter()) {
                if x == y {
                    continue;
                }
                let ord = compare_values(x, y)?;
                if ord != Ordering::Equal {
                    return Ok(ord);
                }
            }
            Ok(e1.len().cmp(&e2.len()))
        }
        (Value::Tuple(t1), Value::Tuple(t2)) => {
            for (x, y) in t1.iter().zip(t2.iter()) {
                if x == y {
                    continue;
                }
                let ord = compare_values(x, y)?;
                if ord != Ordering::Equal {
                    return Ok(ord);
                }
            }
            Ok(t1.len().cmp(&t2.len()))
        }
        _ => Err(StarlarkError(format!(
            "unsupported comparison: {} <=> {}",
            a.type_name(),
            b.type_name()
        ))),
    }
}

/// Parse a `DottedVersion` string (`DottedVersion.java`) into `(first_num, alpha, second_num)`
/// components, stopping at a descriptive component matching `(?i)^[a-z][a-z0-9_]*$` (after at
/// least one numeric component) and stripping trailing `(0, "", 0)` components.
pub fn parse_dotted_version(raw: &str) -> Result<Vec<(i32, String, i32)>, String> {
    let illegal = || {
        format!(
            "Dotted version components must all start with the form \\d+([a-z0-9]*?)?(\\d+)? but got '{raw}'"
        )
    };
    if raw.is_empty() || raw.ends_with('.') {
        return Err(illegal());
    }
    let mut out: Vec<(i32, String, i32)> = Vec::new();
    for comp in raw.split('.') {
        let mut cs = comp.chars();
        let descriptive = cs.next().is_some_and(|c| c.is_ascii_alphabetic())
            && cs.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if descriptive {
            if out.is_empty() {
                return Err(illegal());
            }
            break;
        }
        let b = comp.as_bytes();
        if b.is_empty()
            || !b[0].is_ascii_digit()
            || !comp.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return Err(illegal());
        }
        let lead_len = comp.bytes().take_while(u8::is_ascii_digit).count();
        let first_num = comp[..lead_len].parse::<i32>().map_err(|_| illegal())?;
        let rem = &comp[lead_len..];
        let (alpha, second_num) = if rem.is_empty() {
            (String::new(), 0i32)
        } else {
            let last_alpha = rem
                .rfind(|c: char| c.is_ascii_alphabetic())
                .ok_or_else(illegal)?;
            let alpha_part = rem[..=last_alpha].to_string();
            let tail_digits = &rem[last_alpha + 1..];
            let sec = if tail_digits.is_empty() {
                0i32
            } else {
                tail_digits.parse::<i32>().map_err(|_| illegal())?
            };
            (alpha_part, sec)
        };
        out.push((first_num, alpha, second_num));
    }
    if out.is_empty() {
        return Err(illegal());
    }
    while out
        .last()
        .is_some_and(|c| c.0 == 0 && c.1.is_empty() && c.2 == 0)
    {
        out.pop();
    }
    Ok(out)
}

/// Canonical `(first_num, alpha, second_num)` components for comparison/equality/hashing.
pub fn dotted_version_canonical_components(v: &str) -> Vec<(i32, String, i32)> {
    if let Ok(c) = parse_dotted_version(v) {
        return c;
    }
    let mut fallback: Vec<(i32, String, i32)> = v
        .split('.')
        .map(|c| {
            let digits: String = c.chars().take_while(char::is_ascii_digit).collect();
            let rest: String = c.chars().skip(digits.len()).collect();
            (digits.parse().unwrap_or(0), rest, 0)
        })
        .collect();
    while fallback
        .last()
        .is_some_and(|c| c.0 == 0 && c.1.is_empty() && c.2 == 0)
    {
        fallback.pop();
    }
    fallback
}

/// `DottedVersion.compareTo` returning signed comparison delta.
pub fn dotted_version_compare_to(a: &str, b: &str) -> i64 {
    let x = dotted_version_canonical_components(a);
    let y = dotted_version_canonical_components(b);
    for i in 0..x.len().max(y.len()) {
        let ca = x.get(i).cloned().unwrap_or((0, String::new(), 0));
        let cb = y.get(i).cloned().unwrap_or((0, String::new(), 0));
        match ca.0.cmp(&cb.0) {
            Ordering::Less => return -1,
            Ordering::Greater => return 1,
            Ordering::Equal => {}
        }
        match (ca.1.is_empty(), cb.1.is_empty()) {
            (true, true) => {}
            (true, false) => return 1,
            (false, true) => return -1,
            (false, false) => {
                for (u1, u2) in ca.1.encode_utf16().zip(cb.1.encode_utf16()) {
                    if u1 != u2 {
                        return (u1 as i64) - (u2 as i64);
                    }
                }
                let l1 = ca.1.encode_utf16().count() as i64;
                let l2 = cb.1.encode_utf16().count() as i64;
                if l1 != l2 {
                    return l1 - l2;
                }
            }
        }
        match ca.2.cmp(&cb.2) {
            Ordering::Less => return -1,
            Ordering::Greater => return 1,
            Ordering::Equal => {}
        }
    }
    0
}

/// Component-wise numeric comparison of dotted versions (`DottedVersion.compareTo`): missing
/// components are 0; an alpha suffix (`beta`) sorts before the bare number.
pub fn dotted_version_cmp(a: &str, b: &str) -> Ordering {
    dotted_version_compare_to(a, b).cmp(&0)
}

pub fn is_callable(v: &Value) -> bool {
    matches!(
        v,
        Value::UserFunction(_)
            | Value::BuiltinFunction(_)
            | Value::Provider { .. }
            | Value::RuleCallable { .. }
    ) || matches!(
        v,
        Value::Host(k, _)
            if matches!(
                k.as_str(),
                "provider" | "provider_raw" | "rule" | "repository_rule" | "module_extension" | "aspect" | "tag_class"
            )
    )
}

/// Stable merge sort over `(key, item)` pairs that propagates comparison errors cleanly.
pub fn merge_sort_keyed(
    mut items: Vec<(Value, Value)>,
    reverse: bool,
) -> Result<Vec<(Value, Value)>, StarlarkError> {
    let n = items.len();
    if n <= 1 {
        return Ok(items);
    }
    let mid = n / 2;
    let right = merge_sort_keyed(items.split_off(mid), reverse)?;
    let left = merge_sort_keyed(items, reverse)?;
    let mut out = Vec::with_capacity(n);
    let mut li = 0;
    let mut ri = 0;
    while li < left.len() && ri < right.len() {
        let ord = compare_values(&left[li].0, &right[ri].0)?;
        let take_left = if reverse {
            ord != Ordering::Less
        } else {
            ord != Ordering::Greater
        };
        if take_left {
            out.push(left[li].clone());
            li += 1;
        } else {
            out.push(right[ri].clone());
            ri += 1;
        }
    }
    out.extend_from_slice(&left[li..]);
    out.extend_from_slice(&right[ri..]);
    Ok(out)
}

#[cfg(test)]
mod utf16_order_tests {
    use super::*;

    #[test]
    fn cmp_utf16_matches_encoded_comparison() {
        let samples = [
            "",
            "a",
            "ab",
            "b",
            "é",
            "\u{e000}",
            "\u{ffff}",
            "\u{10000}",
            "\u{1f600}",
            "a\u{10000}",
            "a\u{e000}",
            "\u{d7ff}",
            "abc",
            "abd",
            "\u{10001}",
        ];
        for a in samples {
            for b in samples {
                assert_eq!(
                    cmp_utf16(a, b),
                    a.encode_utf16().cmp(b.encode_utf16()),
                    "{a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn merge_sort_is_stable_and_compares_like_before() {
        let mut v: Vec<(i32, usize)> = (0..50).map(|i| ((i * 7 % 5) as i32, i)).collect();
        let mut calls = 0;
        fallible_merge_sort(&mut v, &mut |a, b| {
            calls += 1;
            Ok(a.0.cmp(&b.0))
        })
        .unwrap();
        assert!(v
            .windows(2)
            .all(|w| w[0].0 < w[1].0 || (w[0].0 == w[1].0 && w[0].1 < w[1].1)));
        assert!(calls > 0);
        let mut w = vec![3, 1, 2];
        let r = fallible_merge_sort(&mut w, &mut |a, b| {
            if *a == 2 || *b == 2 {
                Err(StarlarkError("boom".into()))
            } else {
                Ok(a.cmp(b))
            }
        });
        assert!(r.is_err());
    }
}
