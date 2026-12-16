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

#[derive(Debug, Clone)]
pub enum SelectorElement {
    Select {
        entries: Vec<(String, Value)>,
        no_match_error: String,
    },
    Native(Value),
}

impl PartialEq for SelectorElement {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Native(a), Self::Native(b)) => a == b,
            (
                Self::Select {
                    entries: a,
                    no_match_error: ae,
                },
                Self::Select {
                    entries: b,
                    no_match_error: be,
                },
            ) => {
                ae == be
                    && a.len() == b.len()
                    && a.iter()
                        .all(|(k, v)| b.iter().any(|(bk, bv)| k == bk && v == bv))
            }
            _ => false,
        }
    }
}
impl Eq for SelectorElement {}

/// Represents a configurable attribute value (`select({...}) + [...]` or `select({...}) | {...}`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SelectorList {
    pub elements: Vec<SelectorElement>,
}

impl SelectorList {
    pub fn from_select(entries: Vec<(String, Value)>, no_match_error: String) -> Self {
        Self {
            elements: vec![SelectorElement::Select {
                entries,
                no_match_error,
            }],
        }
    }

    /// Returns the representative element type name (e.g. `"list"`, `"dict"`, `"int"`) across
    /// non-`None` branches, or `None` if all branches are `None`/empty.
    pub fn elem_type_name(&self) -> Option<&'static str> {
        for elem in &self.elements {
            match elem {
                SelectorElement::Native(v) if !matches!(v, Value::None) => {
                    return Some(v.type_name());
                }
                SelectorElement::Select {
                    entries: branches, ..
                } => {
                    for (_, v) in branches {
                        if !matches!(v, Value::None) {
                            return Some(v.type_name());
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }

    pub fn display_type_name(&self) -> String {
        match self.elem_type_name() {
            Some(t) => format!("select of {t}"),
            None => "select".to_string(),
        }
    }

    /// Resolves the `SelectorList` against a set of active `config_setting` conditions
    /// (falling back to `//conditions:default`).
    pub fn resolve(&self, active_conditions: &[String]) -> Result<Value, StarlarkError> {
        let mut acc: Option<Value> = None;
        for elem in &self.elements {
            let chosen = match elem {
                SelectorElement::Native(v) => v.clone(),
                SelectorElement::Select {
                    entries: branches,
                    no_match_error,
                } => {
                    let mut matched = None;
                    for cond in active_conditions {
                        if let Some((_, v)) = branches.iter().find(|(k, _)| k == cond) {
                            matched = Some(v.clone());
                            break;
                        }
                    }
                    if matched.is_none() {
                        matched = branches
                            .iter()
                            .find(|(k, _)| k == "//conditions:default")
                            .map(|(_, v)| v.clone());
                    }
                    match matched {
                        Some(val) => val,
                        None => {
                            return Err(StarlarkError(if no_match_error.is_empty() {
                                "Configurable attribute doesn't match this configuration (no matching condition)".to_string()
                            } else {
                                no_match_error.clone()
                            }));
                        }
                    }
                }
            };
            acc = Some(match acc {
                None => chosen,
                Some(prev) => match (&prev, &chosen) {
                    (Value::Dict(_), Value::Dict(_)) => prev.bitor(&chosen)?,
                    _ => prev.add(&chosen)?,
                },
            });
        }
        Ok(acc.unwrap_or(Value::None))
    }
}
