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

//! Typed rule attributes: `Type`/`BuildType`/`Attribute` of `lib/packages`.

use std::sync::{Arc, Mutex};
use zel_cmdline::{Label, PackageIdentifier, RepositoryMapping};
use zel_starlark::{SelectorElement, StarlarkDict, StarlarkList, Value};

/// Attribute types (`Type.INTEGER`, `BuildType.LABEL_LIST`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttrType {
    Int,
    String,
    Bool,
    Tristate,
    StringList,
    IntList,
    StringDict,
    StringListDict,
    LabelListDict,
    Label,
    LabelList,
    LabelKeyedStringDict,
    StringKeyedLabelDict,
    Output,
    OutputList,
}

impl AttrType {
    /// The type's name as printed by Bazel in error messages (`Type.toString()`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Int => "int",
            Self::String => "string",
            Self::Bool => "bool",
            Self::Tristate => "tristate",
            Self::StringList => "list(string)",
            Self::IntList => "list(int)",
            Self::StringDict => "dict(string, string)",
            Self::StringListDict => "dict(string, list(string))",
            Self::LabelListDict => "dict(string, list(label))",
            Self::Label => "label",
            Self::LabelList => "list(label)",
            Self::LabelKeyedStringDict => "dict(label, string)",
            Self::StringKeyedLabelDict => "dict(string, label)",
            Self::Output => "output",
            Self::OutputList => "list(output)",
        }
    }
}

/// Inserts `(k, v)` into an insertion-ordered dict: an existing key keeps its position and gets the
/// new value (Starlark dict semantics), a new key is appended.
pub fn dict_insert<V>(d: &mut Vec<(String, V)>, k: String, v: V) {
    if let Some(e) = d.iter_mut().find(|(x, _)| *x == k) {
        e.1 = v;
    } else {
        d.push((k, v));
    }
}

/// A converted attribute value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrValue {
    /// An explicitly unset select branch, resolved only after choosing the branch.
    Unset,
    Int(i64),
    BigInt(zel_starlark::BigInt),
    Str(String),
    Bool(bool),
    Tristate(i32),
    StrList(Vec<String>),
    IntList(Vec<i64>),
    StrDict(Vec<(String, String)>),
    StrListDict(Vec<(String, Vec<String>)>),
    LabelListDict(Vec<(String, Vec<Label>)>),
    Label(Option<Label>),
    LabelList(Vec<Label>),
    LabelKeyedStrDict(Vec<(Label, String)>),
    /// `attr.string_keyed_label_dict`.
    StrKeyedLabelDict(Vec<(String, Label)>),
    Output(Option<Label>),
    OutputList(Vec<Label>),
    /// A configurable value: concatenation of plain values and `select()` branches.
    Select(Vec<SelectPart>),
}

/// One element of a `select()` chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectPart {
    Plain(AttrValue),
    Select {
        /// `(condition label, value)`; the default branch has label `//conditions:default`.
        entries: Vec<(Label, AttrValue)>,
        no_match_error: String,
    },
}

/// What kinds of files a label attribute accepts (`FileTypeSet`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FileTypes {
    #[default]
    Any,
    NoFiles,
    Extensions(Vec<String>),
}

/// A rule attribute definition (`Attribute.java`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute {
    pub name: String,
    /// `attr.dormant_label()` / `attr.dormant_label_list()`: the attribute holds possible
    /// dependencies (`DormantDependency`), not real ones.
    pub dormant: bool,
    pub ty: AttrType,
    pub mandatory: bool,
    pub non_empty: bool,
    pub configurable: bool,
    pub default: Option<AttrValue>,
    pub allowed_files: FileTypes,
    /// A Starlark label attribute declared with neither `allow_files` nor `allow_single_file`:
    /// `Attribute.Builder` then allows no files (`FileTypeSet.NO_FILE`).
    pub files_unspecified: bool,
    /// Late-bound default whose rule-based default (shown by `query`) is the raw value of this
    /// attribute of the rule (`label_flag`'s `:alias` -> `build_setting_default`).
    pub rule_based_default: Option<String>,
    /// `AttributeFormatter.maybeSetNoDep` serializes `nodep` for this attribute's type (generated
    /// definitions only; `None` = not known).
    pub nodep_set: Option<bool>,
    pub allow_single_file: bool,
    pub allowed_values: Option<Vec<String>>,
    pub doc: String,
    /// `attr.label(executable = True)`.
    pub executable: bool,
    /// Do not propagate validation outputs from this attribute's dependencies.
    pub skip_validations: bool,
    /// `cfg = "exec"` / `"host"` on a label attribute.
    pub cfg_exec: bool,
    /// `cfg = config.exec(exec_group = "g")`: the exec group whose platform defines the
    /// execution configuration.
    pub cfg_exec_group: Option<String>,
    /// Late-bound default (`default = configuration_field(fragment, name)`): resolved from the
    /// configuration option `name` at analysis time.
    pub late_bound: Option<(String, String)>,
    /// `allow_rules = [...]`: rule classes accepted as dependencies regardless of providers
    /// (`RuleContext.checkRuleDependencyClass`).
    pub allowed_rule_classes: Option<Vec<String>>,
    /// Computed default (`default = fn`): a Starlark function whose parameter names are the
    /// names of the rule's other attributes; precomputed during package loading.
    pub computed_default: Option<zel_starlark::Value>,
    /// Starlark transition (`cfg = my_transition`), if any.
    pub cfg_transition: Option<zel_starlark::Value>,
    /// `providers = [[A, B], [C]]`: each inner list is a conjunction (provider keys).
    pub providers: Vec<Vec<String>>,
    /// `aspects = [...]` raw values.
    pub aspects: Vec<zel_starlark::Value>,
    /// Query-visible `nodep` flag (`NODEP_LABEL_LIST`, `generator_*`, `deprecation`, ...).
    pub nodep: bool,
    /// Copied by a symbolic macro's `inherit_attrs`: omitted values stay `None` rather than
    /// taking the attribute type's default.
    pub inherited: bool,
    /// Whether the attribute's dependencies are tool (exec configuration) deps for
    /// `--notool_deps`, when known from the generated rule definitions (`rule_defs_gen`);
    /// `None` falls back to [`Attribute::cfg_exec`].
    pub tool_dep: Option<bool>,
    /// The `Build.Attribute.Discriminator` Bazel reports for the attribute when it differs from
    /// what the value type implies (`LICENSE`, `STRING_LIST` for nodep label lists,
    /// `LABEL_LIST_DICT`, ...).
    pub proto_type: Option<&'static str>,
    /// `Attribute.orderIndependent()`: plain list values are sorted when converted.
    pub order_independent: bool,
    /// `attr.label(materializer = fn)`: the attribute's dependencies are computed at analysis
    /// time from the rule's `for_dependency_resolution` attributes (`MaterializingDefault`).
    pub materializer: Option<zel_starlark::Value>,
    /// `for_dependency_resolution`: the attribute is visible to materializers
    /// (`Attribute.isForDependencyResolution`).
    pub for_dependency_resolution: bool,
}

impl Attribute {
    pub fn new(name: &str, ty: AttrType) -> Self {
        Self {
            name: name.to_string(),
            ty,
            mandatory: false,
            non_empty: false,
            configurable: !matches!(ty, AttrType::Output | AttrType::OutputList),
            default: None,
            allowed_files: FileTypes::Any,
            files_unspecified: false,
            rule_based_default: None,
            nodep_set: None,
            allow_single_file: false,
            allowed_values: None,
            doc: String::new(),
            executable: false,
            skip_validations: false,
            dormant: false,
            cfg_exec: false,
            cfg_exec_group: None,
            late_bound: None,
            computed_default: None,
            allowed_rule_classes: None,
            cfg_transition: None,
            providers: Vec::new(),
            aspects: Vec::new(),
            nodep: false,
            inherited: false,
            tool_dep: None,
            proto_type: None,
            order_independent: false,
            materializer: None,
            for_dependency_resolution: false,
        }
    }

    pub fn mandatory(mut self) -> Self {
        self.mandatory = true;
        self
    }
    pub fn non_empty(mut self) -> Self {
        self.non_empty = true;
        self
    }
    pub fn nonconfigurable(mut self) -> Self {
        self.configurable = false;
        self
    }
    pub fn cfg_exec(mut self) -> Self {
        self.cfg_exec = true;
        self
    }
    pub fn default(mut self, v: AttrValue) -> Self {
        self.default = Some(v);
        self
    }
    pub fn allowed_values(mut self, v: &[&str]) -> Self {
        self.allowed_values = Some(v.iter().map(std::string::ToString::to_string).collect());
        self
    }
    pub fn extensions(mut self, e: &[&str]) -> Self {
        self.allowed_files =
            FileTypes::Extensions(e.iter().map(std::string::ToString::to_string).collect());
        self
    }
    pub fn no_files(mut self) -> Self {
        self.allowed_files = FileTypes::NoFiles;
        self
    }

    /// The value used when the attribute is not set explicitly.
    pub fn default_value(&self) -> AttrValue {
        if let Some(d) = &self.default {
            return d.clone();
        }
        match self.ty {
            AttrType::Int => AttrValue::Int(0),
            AttrType::String => AttrValue::Str(String::new()),
            AttrType::Bool => AttrValue::Bool(false),
            AttrType::Tristate => AttrValue::Tristate(-1),
            AttrType::StringList => AttrValue::StrList(Vec::new()),
            AttrType::IntList => AttrValue::IntList(Vec::new()),
            AttrType::StringDict => AttrValue::StrDict(Vec::new()),
            AttrType::StringListDict => AttrValue::StrListDict(Vec::new()),
            AttrType::LabelListDict => AttrValue::LabelListDict(Vec::new()),
            AttrType::Label => AttrValue::Label(None),
            AttrType::LabelList => AttrValue::LabelList(Vec::new()),
            AttrType::LabelKeyedStringDict => AttrValue::LabelKeyedStrDict(Vec::new()),
            AttrType::StringKeyedLabelDict => AttrValue::StrKeyedLabelDict(Vec::new()),
            AttrType::Output => AttrValue::Output(None),
            AttrType::OutputList => AttrValue::OutputList(Vec::new()),
        }
    }
}

/// Context needed to convert Starlark values into attribute values.
#[derive(Clone)]
pub struct ConvertCtx<'a> {
    pub pkg: &'a PackageIdentifier,
    pub mapping: &'a RepositoryMapping,
    pub rule_class: &'a str,
}

fn type_of(v: &Value) -> &'static str {
    v.type_name()
}

/// Why a Starlark value cannot be converted to an attribute's type (`Attribute.valueToStarlark`
/// / `BuildType.convert`); `Display` matches Bazel's messages.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttrConvertError {
    #[error("expected value of type '{expected}' for attribute '{attr}' in '{rule_class}' rule, but got {got} ({got_type})")]
    TypeMismatch {
        expected: &'static str,
        attr: String,
        rule_class: String,
        got: String,
        got_type: &'static str,
    },
    #[error("expected value of type '{expected}' for element {index} of attribute '{attr}' in '{rule_class}' rule, but got {got} ({got_type})")]
    ElementTypeMismatch {
        expected: &'static str,
        index: usize,
        attr: String,
        rule_class: String,
        got: String,
        got_type: &'static str,
    },
    #[error("integer value '{value}' for attribute '{attr}' in '{rule_class}' rule is out of range for a 32-bit integer")]
    IntOutOfRange {
        value: String,
        attr: String,
        rule_class: String,
    },
    #[error("integer value '{value}' for element {index} of attribute '{attr}' in '{rule_class}' rule is out of range for a 32-bit integer")]
    ElementIntOutOfRange {
        value: i64,
        index: usize,
        attr: String,
        rule_class: String,
    },
    #[error("TriState values is not one of [-1, 0, 1]")]
    TriStateOutOfRange,
    #[error("invalid label '{label}' in attribute '{attr}' in '{rule_class}' rule: {reason}")]
    InvalidLabel {
        label: String,
        attr: String,
        rule_class: String,
        reason: String,
    },
    #[error("invalid label '{label}' in element {index} of attribute '{attr}' in '{rule_class}' rule: {reason}")]
    InvalidElementLabel {
        label: String,
        index: usize,
        attr: String,
        rule_class: String,
        reason: String,
    },
    #[error("label '{0}' is not in the current package")]
    LabelNotInCurrentPackage(String),
    #[error("expected value of type 'string' for dict key element, but got {got} ({got_type})")]
    DictKeyNotString { got: String, got_type: &'static str },
    #[error(
        "expected value of type 'list(label)' for dict value element, but got {got} ({got_type})"
    )]
    DictValueNotLabelList { got: String, got_type: &'static str },
    #[error("duplicate labels in attribute '{attr}' of '{rule_class}': {duplicates}")]
    DuplicateLabels {
        attr: String,
        rule_class: String,
        duplicates: String,
    },
}

impl From<AttrConvertError> for String {
    fn from(e: AttrConvertError) -> String {
        e.to_string()
    }
}

fn mismatch(v: &Value, ty: AttrType, attr: &str, rule_class: &str) -> AttrConvertError {
    AttrConvertError::TypeMismatch {
        expected: ty.name(),
        attr: attr.to_string(),
        rule_class: rule_class.to_string(),
        got: v.repr(),
        got_type: type_of(v),
    }
}

fn seq(v: &Value) -> Option<Vec<Value>> {
    match v {
        Value::List(l) => Some(l.lock().unwrap().elements.clone()),
        Value::Tuple(t) => Some(t.clone()),
        Value::Set(s) => Some(s.lock().unwrap().elements.clone()),
        Value::Range(r) => Some(
            r.to_vec()
                .into_iter()
                .map(|i| Value::Int(zel_starlark::BigInt::from_i64(i)))
                .collect(),
        ),
        Value::Dict(d) => Some(d.lock().unwrap().keys()),
        Value::Depset(ds) => Some(ds.to_list()),
        _ => None,
    }
}

fn dict_items(v: &Value) -> Option<Vec<(Value, Value)>> {
    match v {
        Value::Dict(d) => Some(d.lock().unwrap().items()),
        _ => None,
    }
}

/// Converts a label string relative to the current package (`LabelConverter`).
pub fn convert_label(s: &str, ctx: &ConvertCtx<'_>) -> Result<Label, String> {
    Label::parse_with_package_context(s, ctx.pkg, ctx.mapping).map_err(|e| e.to_string())
}

fn convert_one_label(
    v: &Value,
    attr: &str,
    idx: Option<usize>,
    ctx: &ConvertCtx<'_>,
) -> Result<Label, AttrConvertError> {
    match v {
        Value::Label(l) => Ok(l.clone()),
        Value::String(s) => convert_label(s, ctx).map_err(|reason| match idx {
            Some(index) => AttrConvertError::InvalidElementLabel {
                label: s.clone(),
                index,
                attr: attr.to_string(),
                rule_class: ctx.rule_class.to_string(),
                reason,
            },
            None => AttrConvertError::InvalidLabel {
                label: s.clone(),
                attr: attr.to_string(),
                rule_class: ctx.rule_class.to_string(),
                reason,
            },
        }),
        other => Err(AttrConvertError::ElementTypeMismatch {
            expected: "string",
            index: idx.unwrap_or(0),
            attr: attr.to_string(),
            rule_class: ctx.rule_class.to_string(),
            got: other.repr(),
            got_type: type_of(other),
        }),
    }
}

fn convert_output_label(
    v: &Value,
    attr: &str,
    idx: Option<usize>,
    ctx: &ConvertCtx<'_>,
) -> Result<Label, AttrConvertError> {
    let l = convert_one_label(v, attr, idx, ctx)?;
    if l.package_identifier() != ctx.pkg {
        return Err(AttrConvertError::LabelNotInCurrentPackage(
            l.canonical_form(),
        ));
    }
    Ok(l)
}

/// Converts a non-`select` Starlark value to the attribute's type.
pub fn convert_plain(
    v: &Value,
    ty: AttrType,
    attr: &str,
    ctx: &ConvertCtx<'_>,
) -> Result<AttrValue, AttrConvertError> {
    let err = || mismatch(v, ty, attr, ctx.rule_class);
    match ty {
        AttrType::Int => match v {
            Value::Int(i) => i
                .to_i64()
                .filter(|n| i32::try_from(*n).is_ok())
                .map(AttrValue::Int)
                .ok_or_else(|| AttrConvertError::IntOutOfRange {
                    value: i.to_string(),
                    attr: attr.to_string(),
                    rule_class: ctx.rule_class.to_string(),
                }),
            _ => Err(err()),
        },
        AttrType::String => match v {
            Value::String(s) => Ok(AttrValue::Str(s.clone())),
            _ => Err(err()),
        },
        AttrType::Bool => match v {
            Value::Bool(b) => Ok(AttrValue::Bool(*b)),
            Value::Int(i) if i.to_i64() == Some(0) => Ok(AttrValue::Bool(false)),
            Value::Int(i) if i.to_i64() == Some(1) => Ok(AttrValue::Bool(true)),
            _ => Err(err()),
        },
        AttrType::Tristate => match v {
            Value::Bool(b) => Ok(AttrValue::Tristate(i32::from(*b))),
            Value::Int(i) => match i.to_i64() {
                Some(n @ -1..=1) => Ok(AttrValue::Tristate(n as i32)),
                _ => Err(AttrConvertError::TriStateOutOfRange),
            },
            _ => Err(err()),
        },
        AttrType::StringList => {
            let items = seq(v).ok_or_else(err)?;
            let mut out = Vec::with_capacity(items.len());
            for (i, it) in items.iter().enumerate() {
                match it {
                    Value::String(s) => out.push(s.clone()),
                    other => {
                        return Err(AttrConvertError::ElementTypeMismatch {
                            expected: "string",
                            index: i,
                            attr: attr.to_string(),
                            rule_class: ctx.rule_class.to_string(),
                            got: other.repr(),
                            got_type: type_of(other),
                        })
                    }
                }
            }
            Ok(AttrValue::StrList(out))
        }
        AttrType::IntList => {
            let items = seq(v).ok_or_else(err)?;
            let mut out = Vec::with_capacity(items.len());
            for (i, it) in items.iter().enumerate() {
                match it {
                    Value::Int(n) => match n.to_i64() {
                        Some(n) if i32::try_from(n).is_ok() => out.push(n),
                        Some(n) => {
                            return Err(AttrConvertError::ElementIntOutOfRange {
                                value: n,
                                index: i,
                                attr: attr.to_string(),
                                rule_class: ctx.rule_class.to_string(),
                            })
                        }
                        None => return Err(err()),
                    },
                    other => {
                        return Err(AttrConvertError::ElementTypeMismatch {
                            expected: "int",
                            index: i,
                            attr: attr.to_string(),
                            rule_class: ctx.rule_class.to_string(),
                            got: other.repr(),
                            got_type: type_of(other),
                        })
                    }
                }
            }
            Ok(AttrValue::IntList(out))
        }
        AttrType::StringKeyedLabelDict => {
            let items = dict_items(v).ok_or_else(err)?;
            let mut out = Vec::new();
            for (i, (k, val)) in items.iter().enumerate() {
                let Value::String(k) = k else {
                    return Err(err());
                };
                out.push((k.clone(), convert_one_label(val, attr, Some(i), ctx)?));
            }
            Ok(AttrValue::StrKeyedLabelDict(out))
        }
        AttrType::StringDict => {
            let items = dict_items(v).ok_or_else(err)?;
            let mut out = Vec::new();
            for (k, val) in items {
                match (&k, &val) {
                    (Value::String(k), Value::String(val)) => {
                        dict_insert(&mut out, k.clone(), val.clone());
                    }
                    _ => return Err(err()),
                }
            }
            Ok(AttrValue::StrDict(out))
        }
        AttrType::StringListDict => {
            let items = dict_items(v).ok_or_else(err)?;
            let mut out = Vec::new();
            for (k, val) in items {
                let Value::String(k) = k else {
                    return Err(err());
                };
                let list = seq(&val).ok_or_else(err)?;
                let mut strs = Vec::new();
                for e in list {
                    match e {
                        Value::String(s) => strs.push(s),
                        _ => return Err(err()),
                    }
                }
                dict_insert(&mut out, k, strs);
            }
            Ok(AttrValue::StrListDict(out))
        }
        AttrType::LabelListDict => {
            let items = dict_items(v).ok_or_else(err)?;
            let mut out = Vec::new();
            for (k, val) in items {
                let Value::String(k) = k else {
                    return Err(AttrConvertError::DictKeyNotString {
                        got: k.repr(),
                        got_type: type_of(&k),
                    });
                };
                let list = seq(&val).ok_or_else(|| AttrConvertError::DictValueNotLabelList {
                    got: val.repr(),
                    got_type: type_of(&val),
                })?;
                let mut labels = Vec::with_capacity(list.len());
                for (i, e) in list.iter().enumerate() {
                    labels.push(convert_one_label(e, attr, Some(i), ctx)?);
                }
                out.push((k, labels));
            }
            Ok(AttrValue::LabelListDict(out))
        }
        AttrType::Label => match v {
            Value::None => Ok(AttrValue::Label(None)),
            _ => Ok(AttrValue::Label(Some(convert_one_label(
                v, attr, None, ctx,
            )?))),
        },
        AttrType::LabelList => {
            let items = seq(v).ok_or_else(err)?;
            let mut out = Vec::with_capacity(items.len());
            for (i, it) in items.iter().enumerate() {
                out.push(convert_one_label(it, attr, Some(i), ctx)?);
            }
            Ok(AttrValue::LabelList(out))
        }
        AttrType::LabelKeyedStringDict => {
            let items = dict_items(v).ok_or_else(err)?;
            let mut out = Vec::new();
            let mut seen: std::collections::HashMap<Label, Vec<String>> =
                std::collections::HashMap::new();
            for (i, (k, val)) in items.iter().enumerate() {
                let l = convert_one_label(k, attr, Some(i), ctx)?;
                let Value::String(s) = val else {
                    return Err(err());
                };
                seen.entry(l.clone()).or_default().push(k.repr());
                out.push((l, s.clone()));
            }
            if out.len() > seen.len() {
                let mut dups = Vec::new();
                for (l, _) in &out {
                    if let Some(origs) = seen.remove(l) {
                        if origs.len() > 1 {
                            dups.push(format!(
                                "{} (as [{}])",
                                l.canonical_form(),
                                origs.join(", ")
                            ));
                        }
                    }
                }
                return Err(AttrConvertError::DuplicateLabels {
                    attr: attr.to_string(),
                    rule_class: ctx.rule_class.to_string(),
                    duplicates: dups.join(", "),
                });
            }
            Ok(AttrValue::LabelKeyedStrDict(out))
        }
        AttrType::Output => match v {
            Value::None => Ok(AttrValue::Output(None)),
            _ => Ok(AttrValue::Output(Some(convert_output_label(
                v, attr, None, ctx,
            )?))),
        },
        AttrType::OutputList => {
            let items = seq(v).ok_or_else(err)?;
            let mut out = Vec::new();
            for (i, it) in items.iter().enumerate() {
                out.push(convert_output_label(it, attr, Some(i), ctx)?);
            }
            Ok(AttrValue::OutputList(out))
        }
    }
}

fn type_supports_concat(ty: AttrType) -> bool {
    matches!(
        ty,
        AttrType::Int
            | AttrType::String
            | AttrType::StringList
            | AttrType::IntList
            | AttrType::StringDict
            | AttrType::StringListDict
            | AttrType::LabelList
            | AttrType::LabelKeyedStringDict
            | AttrType::StringKeyedLabelDict
            | AttrType::OutputList
    )
}

fn concat_attr_values(ty: AttrType, vals: Vec<AttrValue>) -> Result<AttrValue, String> {
    if vals.len() == 1 {
        return Ok(vals.into_iter().next().unwrap());
    }
    match ty {
        AttrType::Int => {
            let mut sum: i32 = 0;
            for v in vals {
                if let AttrValue::Int(n) = v {
                    sum = sum.wrapping_add(n as i32);
                }
            }
            Ok(AttrValue::Int(i64::from(sum)))
        }
        AttrType::String => {
            let mut out = String::new();
            for v in vals {
                if let AttrValue::Str(s) = v {
                    out.push_str(&s);
                }
            }
            Ok(AttrValue::Str(out))
        }
        AttrType::StringList => {
            let mut out = Vec::new();
            for v in vals {
                if let AttrValue::StrList(l) = v {
                    out.extend(l);
                }
            }
            Ok(AttrValue::StrList(out))
        }
        AttrType::IntList => {
            let mut out = Vec::new();
            for v in vals {
                if let AttrValue::IntList(l) = v {
                    out.extend(l);
                }
            }
            Ok(AttrValue::IntList(out))
        }
        AttrType::LabelList => {
            let mut out = Vec::new();
            for v in vals {
                if let AttrValue::LabelList(l) = v {
                    out.extend(l);
                }
            }
            Ok(AttrValue::LabelList(out))
        }
        AttrType::OutputList => {
            let mut out = Vec::new();
            for v in vals {
                if let AttrValue::OutputList(l) = v {
                    out.extend(l);
                }
            }
            Ok(AttrValue::OutputList(out))
        }
        AttrType::StringDict => {
            let mut out = Vec::new();
            for v in vals {
                if let AttrValue::StrDict(d) = v {
                    for (k, val) in d {
                        dict_insert(&mut out, k, val);
                    }
                }
            }
            Ok(AttrValue::StrDict(out))
        }
        AttrType::StringListDict => {
            let mut out = Vec::new();
            for v in vals {
                if let AttrValue::StrListDict(d) = v {
                    for (k, val) in d {
                        dict_insert(&mut out, k, val);
                    }
                }
            }
            Ok(AttrValue::StrListDict(out))
        }
        AttrType::LabelKeyedStringDict => {
            let mut out: Vec<(Label, String)> = Vec::new();
            for v in vals {
                if let AttrValue::LabelKeyedStrDict(d) = v {
                    for (k, val) in d {
                        if let Some(pos) = out.iter().position(|(ek, _)| *ek == k) {
                            out[pos].1 = val;
                        } else {
                            out.push((k, val));
                        }
                    }
                }
            }
            Ok(AttrValue::LabelKeyedStrDict(out))
        }
        AttrType::StringKeyedLabelDict => {
            let mut out: Vec<(String, Label)> = Vec::new();
            for v in vals {
                if let AttrValue::StrKeyedLabelDict(d) = v {
                    for (k, val) in d {
                        if let Some(pos) = out.iter().position(|(ek, _)| *ek == k) {
                            out[pos].1 = val;
                        } else {
                            out.push((k, val));
                        }
                    }
                }
            }
            Ok(AttrValue::StrKeyedLabelDict(out))
        }
        _ => Err(format!(
            "type '{}' doesn't support select concatenation",
            ty.name()
        )),
    }
}

/// Enumerates possible values of a configurable attribute for computed defaults.
pub(crate) fn possible_values(
    value: &AttrValue,
    ty: AttrType,
    default: &AttrValue,
) -> Result<Vec<AttrValue>, String> {
    let AttrValue::Select(parts) = value else {
        return Ok(vec![value.clone()]);
    };
    let key_sets: Vec<Option<Vec<Label>>> = parts
        .iter()
        .map(|part| match part {
            SelectPart::Plain(_) => None,
            SelectPart::Select { entries, .. } => {
                let mut keys: Vec<Label> = entries.iter().map(|(label, _)| label.clone()).collect();
                keys.sort();
                Some(keys)
            }
        })
        .collect();
    let mut combinations = vec![Vec::<(Option<Label>, AttrValue)>::new()];
    for (index, part) in parts.iter().enumerate() {
        let choices: Vec<(Option<&Label>, &AttrValue)> = match part {
            SelectPart::Plain(value) => vec![(None, value)],
            SelectPart::Select { entries, .. } => entries
                .iter()
                .map(|(label, value)| (Some(label), value))
                .collect(),
        };
        // Selectors with identical key sets choose the same condition, regardless of key order.
        let previous = key_sets[index].as_ref().and_then(|keys| {
            key_sets[..index]
                .iter()
                .position(|other| other.as_ref() == Some(keys))
        });
        let mut next = Vec::new();
        for combination in &combinations {
            for (label, value) in &choices {
                if previous.is_some_and(|p| combination[p].0.as_ref() != *label) {
                    continue;
                }
                let mut combination = combination.clone();
                combination.push((label.cloned(), (*value).clone()));
                next.push(combination);
                if next.len() > 64 {
                    return Err("computed default exceeds the maximum of 64 combinations".into());
                }
            }
        }
        combinations = next;
    }
    combinations
        .into_iter()
        .map(|v| {
            concat_attr_values(
                ty,
                v.into_iter()
                    .map(|(_, value)| {
                        if matches!(value, AttrValue::Unset) {
                            default.clone()
                        } else {
                            value
                        }
                    })
                    .collect(),
            )
        })
        .collect()
}

/// Converts any Starlark value (including `select()` chains) to `ty`, simplifying unconditional
/// selects (`BuildType.selectableConvert(..., simplifyUnconditionalSelects = true)`).
/// Returns `Ok(None)` when the value simplifies to `select({"//conditions:default": None})` on a
/// type whose type default is null (`Label` / `Output`), so callers can keep the attribute unset.
pub fn convert_value_opt(
    v: &Value,
    attr: &Attribute,
    ctx: &ConvertCtx<'_>,
) -> Result<Option<AttrValue>, String> {
    if let Value::SelectorList(sl) = v {
        if !attr.configurable {
            return Err(format!("attribute \"{}\" is not configurable", attr.name));
        }
        if sl.elements.len() > 1 && !type_supports_concat(attr.ty) {
            return Err(format!(
                "type '{}' doesn't support select concatenation",
                attr.ty.name()
            ));
        }
        let mut parts = Vec::new();
        let mut all_unconditional = !sl.elements.is_empty();
        let mut uncond_vals: Vec<AttrValue> = Vec::with_capacity(sl.elements.len());
        let mut single_uncond_none = false;

        for el in &sl.elements {
            match el {
                SelectorElement::Native(val) => {
                    let converted = convert_plain(val, attr.ty, &attr.name, ctx)?;
                    uncond_vals.push(converted.clone());
                    parts.push(SelectPart::Plain(converted));
                }
                SelectorElement::Select {
                    entries: map,
                    no_match_error,
                } => {
                    if map.is_empty() {
                        return Err("select({}) with an empty dictionary can never resolve because it includes no conditions to match".to_string());
                    }
                    let mut entries = Vec::with_capacity(map.len());
                    let mut seen_keys = std::collections::HashSet::new();
                    for (k, val) in map {
                        let key = convert_label(k, ctx).map_err(|e| {
                            format!(
                                "invalid label '{k}' in select() key of attribute '{}': {e}",
                                attr.name
                            )
                        })?;
                        if !seen_keys.insert(key.clone()) {
                            return Err(format!(
                                "Multiple entries with same key: {}",
                                key.canonical_form()
                            ));
                        }
                        // `None` in a select branch means the type/attribute default value.
                        let converted = if matches!(val, Value::None) {
                            AttrValue::Unset
                        } else {
                            convert_plain(val, attr.ty, &attr.name, ctx)?
                        };
                        entries.push((key, converted));
                    }
                    if entries.len() == 1 && entries[0].0.canonical_form() == "//conditions:default"
                    {
                        if matches!(entries[0].1, AttrValue::Unset) {
                            if sl.elements.len() == 1
                                && matches!(attr.ty, AttrType::Label | AttrType::Output)
                            {
                                single_uncond_none = true;
                            }
                            uncond_vals.push(Attribute::new(&attr.name, attr.ty).default_value());
                        } else {
                            uncond_vals.push(entries[0].1.clone());
                        }
                    } else {
                        all_unconditional = false;
                    }
                    parts.push(SelectPart::Select {
                        entries,
                        no_match_error: no_match_error.clone(),
                    });
                }
            }
        }
        if all_unconditional {
            if single_uncond_none {
                return Ok(None);
            }
            return concat_attr_values(attr.ty, uncond_vals).map(Some);
        }
        return Ok(Some(AttrValue::Select(parts)));
    }
    convert_plain(v, attr.ty, &attr.name, ctx)
        .map(Some)
        .map_err(String::from)
}

/// Converts any Starlark value (including `select()` chains) to `ty`.
pub fn convert_value(
    v: &Value,
    attr: &Attribute,
    ctx: &ConvertCtx<'_>,
) -> Result<AttrValue, String> {
    convert_value_opt(v, attr, ctx).map(|o| o.unwrap_or_else(|| attr.default_value()))
}

impl AttrValue {
    /// Converts to the value passed to Starlark rule callbacks, preserving Label objects.
    pub fn to_starlark_value(&self) -> Value {
        fn list(values: Vec<Value>) -> Value {
            Value::List(Arc::new(Mutex::new(StarlarkList::new(values))))
        }
        fn dict(values: Vec<(Value, Value)>) -> Value {
            Value::Dict(Arc::new(Mutex::new(
                StarlarkDict::from_entries(values).expect("converted attribute keys are unique"),
            )))
        }
        match self {
            Self::Label(Some(l)) | Self::Output(Some(l)) => Value::Label(l.clone()),
            Self::LabelList(ls) | Self::OutputList(ls) => {
                list(ls.iter().cloned().map(Value::Label).collect())
            }
            Self::LabelListDict(d) => dict(
                d.iter()
                    .map(|(k, vs)| {
                        (
                            Value::String(k.clone()),
                            list(vs.iter().cloned().map(Value::Label).collect()),
                        )
                    })
                    .collect(),
            ),
            Self::LabelKeyedStrDict(d) => dict(
                d.iter()
                    .map(|(k, v)| (Value::Label(k.clone()), Value::String(v.clone())))
                    .collect(),
            ),
            Self::StrKeyedLabelDict(d) => dict(
                d.iter()
                    .map(|(k, v)| (Value::String(k.clone()), Value::Label(v.clone())))
                    .collect(),
            ),
            _ => self.to_value(),
        }
    }

    /// Converts back to a Starlark value (labels become canonical strings).
    pub fn to_value(&self) -> Value {
        fn list(items: Vec<Value>) -> Value {
            Value::List(Arc::new(Mutex::new(StarlarkList::new(items))))
        }
        fn dict(items: Vec<(Value, Value)>) -> Value {
            Value::Dict(Arc::new(Mutex::new(
                StarlarkDict::from_entries(items).unwrap_or_default(),
            )))
        }
        match self {
            Self::Unset => Value::None,
            Self::Int(i) => Value::Int(zel_starlark::BigInt::from_i64(*i)),
            Self::BigInt(i) => Value::Int(i.clone()),
            Self::Str(s) => Value::String(s.clone()),
            Self::Bool(b) => Value::Bool(*b),
            Self::Tristate(t) => Value::Int(zel_starlark::BigInt::from_i64(i64::from(*t))),
            Self::StrList(l) => list(l.iter().map(|s| Value::String(s.clone())).collect()),
            Self::IntList(l) => list(
                l.iter()
                    .map(|n| Value::Int(zel_starlark::BigInt::from_i64(*n)))
                    .collect(),
            ),
            Self::StrDict(d) => dict(
                d.iter()
                    .map(|(k, v)| (Value::String(k.clone()), Value::String(v.clone())))
                    .collect(),
            ),
            Self::StrListDict(d) => dict(
                d.iter()
                    .map(|(k, v)| {
                        (
                            Value::String(k.clone()),
                            list(v.iter().map(|s| Value::String(s.clone())).collect()),
                        )
                    })
                    .collect(),
            ),
            Self::LabelListDict(d) => dict(
                d.iter()
                    .map(|(k, v)| {
                        (
                            Value::String(k.clone()),
                            list(
                                v.iter()
                                    .map(|l| Value::String(l.canonical_form()))
                                    .collect(),
                            ),
                        )
                    })
                    .collect(),
            ),
            Self::Label(l) | Self::Output(l) => match l {
                Some(l) => Value::String(l.canonical_form()),
                None => Value::None,
            },
            Self::LabelList(l) | Self::OutputList(l) => list(
                l.iter()
                    .map(|l| Value::String(l.canonical_form()))
                    .collect(),
            ),
            Self::LabelKeyedStrDict(d) => dict(
                d.iter()
                    .map(|(k, v)| (Value::String(k.canonical_form()), Value::String(v.clone())))
                    .collect(),
            ),
            Self::StrKeyedLabelDict(d) => dict(
                d.iter()
                    .map(|(k, v)| (Value::String(k.clone()), Value::String(v.canonical_form())))
                    .collect(),
            ),
            Self::Select(parts) => {
                // Preserve selector structure for query output.
                let mut elems = Vec::new();
                for p in parts {
                    match p {
                        SelectPart::Plain(v) => elems.push(SelectorElement::Native(v.to_value())),
                        SelectPart::Select {
                            entries,
                            no_match_error,
                        } => {
                            let mut map = Vec::new();
                            for (k, v) in entries {
                                map.push((k.canonical_form(), v.to_value()));
                            }
                            elems.push(SelectorElement::Select {
                                entries: map,
                                no_match_error: no_match_error.clone(),
                            });
                        }
                    }
                }
                Value::SelectorList(zel_starlark::SelectorList { elements: elems })
            }
        }
    }

    /// Flat list of strings for the "legacy" convenience fields (`srcs`, `deps`, ...): labels in
    /// canonical form; for `select()` the default branch (or the first branch) is used.
    pub fn flat_strings(&self) -> Vec<String> {
        match self {
            Self::Str(s) => vec![s.clone()],
            Self::StrList(l) => l.clone(),
            Self::Label(Some(l)) | Self::Output(Some(l)) => vec![l.canonical_form()],
            Self::LabelList(l) | Self::OutputList(l) => {
                l.iter().map(zel_cmdline::Label::canonical_form).collect()
            }
            Self::LabelKeyedStrDict(d) => d.iter().map(|(k, _)| k.canonical_form()).collect(),
            Self::StrKeyedLabelDict(d) => d.iter().map(|(_, v)| v.canonical_form()).collect(),
            Self::Select(parts) => {
                let mut out = Vec::new();
                for p in parts {
                    match p {
                        SelectPart::Plain(v) => out.extend(v.flat_strings()),
                        SelectPart::Select { entries, .. } => {
                            let chosen = entries
                                .iter()
                                .find(|(k, _)| k.canonical_form() == "//conditions:default")
                                .or_else(|| entries.first());
                            if let Some((_, v)) = chosen {
                                out.extend(v.flat_strings());
                            }
                        }
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// All labels referenced by this value, including every `select()` branch and key.
    pub fn labels(&self) -> Vec<Label> {
        match self {
            Self::Label(Some(l)) => vec![l.clone()],
            Self::LabelList(l) => l.clone(),
            Self::LabelKeyedStrDict(d) => d.iter().map(|(k, _)| k.clone()).collect(),
            Self::StrKeyedLabelDict(d) => d.iter().map(|(_, v)| v.clone()).collect(),
            Self::LabelListDict(d) => d.iter().flat_map(|(_, vs)| vs.iter().cloned()).collect(),
            Self::Select(parts) => {
                let mut out = Vec::new();
                for p in parts {
                    match p {
                        SelectPart::Plain(v) => out.extend(v.labels()),
                        SelectPart::Select { entries, .. } => {
                            for (k, v) in entries {
                                if k.canonical_form() != "//conditions:default" {
                                    out.push(k.clone());
                                }
                                out.extend(v.labels());
                            }
                        }
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// The labels this value always refers to: [`Self::labels`] without the values of `select()`
    /// branches (the condition keys stay, every analysis evaluates them), which only the branch
    /// that matches the configuration needs.
    pub fn labels_outside_select_branches(&self) -> Vec<Label> {
        match self {
            Self::Select(parts) => {
                let mut out = Vec::new();
                for p in parts {
                    match p {
                        SelectPart::Plain(v) => out.extend(v.labels_outside_select_branches()),
                        SelectPart::Select { entries, .. } => {
                            let only_default = entries
                                .iter()
                                .all(|(k, _)| k.canonical_form() == "//conditions:default");
                            for (k, v) in entries {
                                if k.canonical_form() != "//conditions:default" {
                                    out.push(k.clone());
                                } else if only_default {
                                    // A select with nothing but the default always picks it.
                                    out.extend(v.labels_outside_select_branches());
                                }
                            }
                        }
                    }
                }
                out
            }
            _ => self.labels(),
        }
    }

    pub fn is_select(&self) -> bool {
        matches!(self, Self::Select(_))
    }

    /// Whether this (non-select) value is empty, for `non_empty` checks.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::StrList(l) => l.is_empty(),
            Self::StrDict(d) => d.is_empty(),
            Self::StrListDict(d) => d.is_empty(),
            Self::LabelListDict(d) => d.is_empty(),
            Self::LabelList(l) | Self::OutputList(l) => l.is_empty(),
            Self::LabelKeyedStrDict(d) => d.is_empty(),
            Self::StrKeyedLabelDict(d) => d.is_empty(),
            Self::IntList(l) => l.is_empty(),
            _ => false,
        }
    }
}

/// Infers an [`AttrValue`] for attributes of "open" rule classes that have no schema entry.
pub fn infer_attribute(name: &str, v: &Value, rule_class: &str) -> Result<Attribute, String> {
    let ty = match v {
        Value::String(_) => AttrType::String,
        Value::Int(_) => AttrType::Int,
        Value::Bool(_) => AttrType::Bool,
        Value::List(_) | Value::Tuple(_) => AttrType::StringList,
        Value::Dict(_) => AttrType::StringDict,
        Value::SelectorList(_) => AttrType::StringList,
        other => {
            return Err(format!(
                "unsupported value of type '{}' for attribute '{name}' in '{rule_class}' rule",
                type_of(other)
            ))
        }
    };
    Ok(Attribute::new(name, ty))
}

#[cfg(test)]
mod attr_convert_error_tests {
    use super::*;

    #[test]
    fn attr_convert_error_messages_are_unchanged() {
        let a = || "a".to_string();
        let r = || "cc_library".to_string();
        let cases: Vec<(AttrConvertError, &str)> = vec![
            (
                AttrConvertError::TypeMismatch {
                    expected: "int",
                    attr: a(),
                    rule_class: r(),
                    got: "\"x\"".into(),
                    got_type: "string",
                },
                "expected value of type 'int' for attribute 'a' in 'cc_library' rule, but got \"x\" (string)",
            ),
            (
                AttrConvertError::ElementTypeMismatch {
                    expected: "string",
                    index: 2,
                    attr: a(),
                    rule_class: r(),
                    got: "1".into(),
                    got_type: "int",
                },
                "expected value of type 'string' for element 2 of attribute 'a' in 'cc_library' rule, but got 1 (int)",
            ),
            (
                AttrConvertError::IntOutOfRange {
                    value: "99999999999".into(),
                    attr: a(),
                    rule_class: r(),
                },
                "integer value '99999999999' for attribute 'a' in 'cc_library' rule is out of range for a 32-bit integer",
            ),
            (
                AttrConvertError::ElementIntOutOfRange {
                    value: 99999999999,
                    index: 1,
                    attr: a(),
                    rule_class: r(),
                },
                "integer value '99999999999' for element 1 of attribute 'a' in 'cc_library' rule is out of range for a 32-bit integer",
            ),
            (
                AttrConvertError::TriStateOutOfRange,
                "TriState values is not one of [-1, 0, 1]",
            ),
            (
                AttrConvertError::InvalidLabel {
                    label: "//:".into(),
                    attr: a(),
                    rule_class: r(),
                    reason: "bad".into(),
                },
                "invalid label '//:' in attribute 'a' in 'cc_library' rule: bad",
            ),
            (
                AttrConvertError::InvalidElementLabel {
                    label: "//:".into(),
                    index: 3,
                    attr: a(),
                    rule_class: r(),
                    reason: "bad".into(),
                },
                "invalid label '//:' in element 3 of attribute 'a' in 'cc_library' rule: bad",
            ),
            (
                AttrConvertError::LabelNotInCurrentPackage("//x:y".into()),
                "label '//x:y' is not in the current package",
            ),
            (
                AttrConvertError::DuplicateLabels {
                    attr: a(),
                    rule_class: r(),
                    duplicates: "//x:y (as [\"a\", \"b\"])".into(),
                },
                "duplicate labels in attribute 'a' of 'cc_library': //x:y (as [\"a\", \"b\"])",
            ),
        ];
        for (e, msg) in cases {
            assert_eq!(e.to_string(), msg);
        }
    }
}
