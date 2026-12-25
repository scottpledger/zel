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

use crate::types::list::StarlarkError;
use crate::types::value::Value;
use std::collections::BTreeMap;
use std::fmt;

/// `opaque_class` prefix marking a builtin (non-`struct`) object type.
const BUILTIN_PREFIX: &str = "builtin:";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StructValue {
    pub fields: zel_util::compact_map::CompactMap<Value>,
    pub is_attr: bool,
    pub is_native: bool,
    /// Java class name Bazel would print for this value (`<unknown object CLASS>`) when it is an
    /// opaque host object that merely behaves like a struct here.
    pub opaque_class: Option<String>,
}

impl StructValue {
    /// A plain struct over fields that are already a [`CompactMap`](zel_util::compact_map::CompactMap),
    /// e.g. a copy of another struct's fields with some replaced.
    pub fn from_compact(fields: zel_util::compact_map::CompactMap<Value>) -> Self {
        Self {
            fields,
            is_attr: false,
            is_native: false,
            opaque_class: None,
        }
    }

    /// Like [`StructValue::new_attr`] over fields that are already a compact map.
    pub fn from_compact_attr(fields: zel_util::compact_map::CompactMap<Value>) -> Self {
        Self {
            is_attr: true,
            ..Self::from_compact(fields)
        }
    }

    pub fn new(fields: BTreeMap<String, Value>) -> Self {
        Self {
            fields: fields.into(),
            is_attr: false,
            is_native: false,
            opaque_class: None,
        }
    }

    pub fn new_native(fields: BTreeMap<String, Value>) -> Self {
        Self {
            fields: fields.into(),
            is_attr: false,
            is_native: true,
            opaque_class: None,
        }
    }

    /// The `attr` of a `repository_ctx`: an opaque `RepoDefinition` for Bazel.
    pub fn new_attr(fields: BTreeMap<String, Value>) -> Self {
        Self {
            fields: fields.into(),
            is_attr: true,
            is_native: false,
            opaque_class: Some(
                "com.google.devtools.build.lib.bazel.repository.RepoDefinition".to_string(),
            ),
        }
    }

    /// A struct-like value that Bazel represents as an opaque object of the given Java class.
    pub fn new_opaque(fields: BTreeMap<String, Value>, class: &str) -> Self {
        Self {
            fields: fields.into(),
            is_attr: false,
            is_native: false,
            opaque_class: Some(class.to_string()),
        }
    }

    /// A builtin Starlark object that Bazel exposes as its own type (not a `struct`): it reports
    /// `type_name`, is unhashable, does not support `+`, and hides `_`-prefixed internal fields.
    pub fn new_builtin(fields: BTreeMap<String, Value>, type_name: &str) -> Self {
        Self {
            fields: fields.into(),
            is_attr: false,
            is_native: false,
            opaque_class: Some(format!("{BUILTIN_PREFIX}{type_name}")),
        }
    }

    /// Fields Starlark can see: all of them, except the internal `_`-prefixed ones of a builtin
    /// object (see [`StructValue::new_builtin`]).
    pub fn visible_fields(&self) -> impl Iterator<Item = (&zel_util::field_key::FieldKey, &Value)> {
        let hide = self.builtin_type().is_some();
        self.fields
            .iter()
            .filter(move |(k, _)| !(hide && k.starts_with('_')))
    }

    /// The builtin type name set by [`StructValue::new_builtin`].
    pub fn builtin_type(&self) -> Option<&str> {
        self.opaque_class.as_deref()?.strip_prefix(BUILTIN_PREFIX)
    }

    /// `repr`/`str` of this struct (`struct(a = "x")`, with strings quoted like Bazel does).
    pub fn repr(&self) -> String {
        let mut out = String::new();
        let mut stack = Vec::new();
        self.repr_into(&mut out, &mut stack);
        out
    }

    pub fn repr_into(&self, out: &mut String, stack: &mut Vec<usize>) {
        if let Some(t) = self.builtin_type() {
            out.push('<');
            out.push_str(t);
            out.push('>');
            return;
        }
        if let Some(c) = &self.opaque_class {
            out.push_str("<unknown object ");
            out.push_str(c);
            out.push('>');
            return;
        }
        out.push_str("struct(");
        for (i, (k, v)) in self.fields.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(k);
            out.push_str(" = ");
            v.repr_into(out, stack);
        }
        out.push(')');
    }

    pub fn get(&self, attr: &str) -> Result<Value, StarlarkError> {
        if let Some(t) = self.builtin_type() {
            return match self.fields.get(attr) {
                Some(v) if !attr.starts_with('_') => Ok(v.clone()),
                _ => Err(StarlarkError(format!(
                    "'{t}' value has no field or method '{attr}'"
                ))),
            };
        }
        if let Some(val) = self.fields.get(attr) {
            Ok(val.clone())
        } else if self.is_attr {
            Err(StarlarkError(format!("unknown attribute {attr}")))
        } else if self.is_native {
            let available = self.fields.keys().cloned().collect::<Vec<_>>().join(", ");
            Err(StarlarkError(format!(
                "no native function or rule '{attr}'\nAvailable attributes: {available}"
            )))
        } else if self.opaque_class.as_deref()
            == Some("com.google.devtools.build.lib.bazel.repository.starlark.StarlarkOS")
        {
            Err(StarlarkError(format!(
                "'repository_os' value has no field or method '{attr}'"
            )))
        } else {
            let available = self.fields.keys().cloned().collect::<Vec<_>>().join(", ");
            Err(StarlarkError(format!(
                "'struct' value has no field or method '{attr}'\nAvailable attributes: {available}"
            )))
        }
    }

    pub fn add(&self, other: &Self) -> Result<Self, StarlarkError> {
        if self.builtin_type().is_some() || other.builtin_type().is_some() {
            return Err(StarlarkError(format!(
                "unsupported binary operation: {} + {}",
                self.builtin_type().unwrap_or("struct"),
                other.builtin_type().unwrap_or("struct")
            )));
        }
        if self.is_attr || other.is_attr {
            return Err(StarlarkError(
                "unsupported binary operation: + on repository attributes".to_string(),
            ));
        }
        let mut fields = self.fields.clone();
        for (k, v) in &other.fields {
            if fields.contains_key(k) {
                return Err(StarlarkError(format!(
                    "cannot add struct instances with common field '{k}'"
                )));
            }
            fields.insert(k.clone(), v.clone());
        }
        Ok(Self {
            fields,
            is_attr: self.is_attr,
            is_native: self.is_native,
            opaque_class: self.opaque_class.clone(),
        })
    }
}

impl fmt::Display for StructValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.repr())
    }
}
