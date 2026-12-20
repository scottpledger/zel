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

//! Starlark `aspect(...)` definitions (`StarlarkDefinedAspect`): the parsed definition plus a
//! process-wide registry. An aspect value in Starlark is `Value::Host("aspect", <index>)`.

use crate::attr::Attribute;
use std::sync::{Arc, Mutex};
use zel_starlark::Value;

/// A parsed `aspect()` call.
pub struct AspectDef {
    pub id: usize,
    pub implementation: Value,
    /// `attr_aspects`: attribute names along which the aspect propagates (`"*"` = all label
    /// attributes).
    pub attr_aspects: Vec<String>,
    pub attr_aspects_fn: Option<Value>,
    pub toolchains_aspects: Vec<Value>,
    pub toolchains_aspects_fn: Option<Value>,
    pub propagation_predicate: Option<Value>,
    /// The aspect's own attributes (implicit `_x` dependencies and parameters).
    pub attrs: Vec<Attribute>,
    /// `required_providers`: a target is only visited if it advertises/has all providers of one
    /// of the groups (provider references, see [`crate::provider::resolve_provider_ref`]).
    pub required_providers: Vec<Vec<String>>,
    /// `required_aspect_providers`.
    pub required_aspect_providers: Vec<Vec<String>>,
    /// `provides`: provider keys the implementation must return.
    pub provides: Vec<String>,
    /// `requires`: aspects that run before this one on the same target.
    pub requires: Vec<Value>,
    /// `toolchains`: raw toolchain type values.
    pub toolchains: Vec<Value>,
    pub fragments: Vec<String>,
    pub subrules: Vec<Value>,
    pub apply_to_generating_rules: bool,
    pub exec_compatible_with: Vec<String>,
    /// `exec_groups` declared on `aspect(exec_groups = {...})`.
    pub exec_groups: Option<Value>,
    /// Canonical label of the `.bzl` file (set when exported).
    pub defined_in: Mutex<String>,
    /// Exported global name (set when the defining module finishes evaluating).
    pub name: Mutex<Option<String>>,
    pub doc: String,
}

impl AspectDef {
    /// `//pkg:file.bzl%name` once exported, `<unexported aspect #N>` before.
    pub fn display_id(&self) -> String {
        match self.name.lock().unwrap().as_ref() {
            Some(n) => format!("{}%{n}", self.defined_in.lock().unwrap()),
            None => format!("<unexported aspect #{}>", self.id),
        }
    }
}

static ASPECTS: Mutex<Vec<Option<Arc<AspectDef>>>> = Mutex::new(Vec::new());

/// Registers a new aspect; the returned value is what `aspect()` evaluates to.
pub fn register_aspect(mut def: AspectDef) -> Value {
    register_gc();
    let mut reg = ASPECTS.lock().unwrap();
    def.id = reg.len();
    let id = def.id;
    reg.push(Some(Arc::new(def)));
    Value::Host("aspect".to_string(), id.to_string())
}

/// The aspect definition behind an `aspect()` value.
pub fn aspect_of(v: &Value) -> Option<Arc<AspectDef>> {
    match v {
        Value::Host(kind, id) if kind == "aspect" => {
            let idx: usize = id.parse().ok()?;
            ASPECTS.lock().unwrap().get(idx).cloned().flatten()
        }
        _ => None,
    }
}

/// Records the exported name of an aspect (assignment to a global of a `.bzl` file).
pub fn export_aspect(idx: usize, name: &str, defined_in: &str) {
    if let Some(Some(a)) = ASPECTS.lock().unwrap().get(idx) {
        let mut n = a.name.lock().unwrap();
        if n.is_none() {
            *n = Some(name.to_string());
            *a.defined_in.lock().unwrap() = defined_in.to_string();
        }
    }
}

/// A parsed `subrule(implementation, attrs, toolchains, fragments)` definition. A subrule value
/// is `Value::Host("subrule", <index>)`; calling it inside a rule/aspect implementation runs
/// `implementation(ctx, *args, **kwargs, **implicit_attrs)`.
pub struct SubruleDef {
    pub implementation: Value,
    /// Implicit (`_`-prefixed) attributes passed to the implementation as keyword arguments.
    pub attrs: Vec<Attribute>,
    pub toolchains: Vec<Value>,
    pub fragments: Vec<String>,
    pub subrules: Vec<Value>,
}

static SUBRULES: Mutex<Vec<Option<Arc<SubruleDef>>>> = Mutex::new(Vec::new());

pub fn register_subrule(def: SubruleDef) -> Value {
    register_gc();
    let mut reg = SUBRULES.lock().unwrap();
    reg.push(Some(Arc::new(def)));
    Value::Host("subrule".to_string(), (reg.len() - 1).to_string())
}

pub fn subrule_of(v: &Value) -> Option<Arc<SubruleDef>> {
    match v {
        Value::Host(kind, id) if kind == "subrule" => SUBRULES
            .lock()
            .unwrap()
            .get(id.parse::<usize>().ok()?)
            .cloned()
            .flatten(),
        _ => None,
    }
}

fn register_gc() {
    static GC: std::sync::Once = std::sync::Once::new();
    GC.call_once(|| {
        zel_starlark::gc::register_host_registry(&AspectRegistry);
        zel_starlark::gc::register_host_registry(&SubruleRegistry);
    });
}

fn host_index(v: &Value, want: &str) -> Option<usize> {
    match v {
        Value::Host(kind, id) if kind == want => id.parse().ok(),
        _ => None,
    }
}

fn attr_values(attrs: &[Attribute], out: &mut Vec<Value>) {
    for a in attrs {
        out.extend(a.computed_default.iter().cloned());
        out.extend(a.cfg_transition.iter().cloned());
        out.extend(a.aspects.iter().cloned());
    }
}

/// Lets the Starlark collector reclaim aspect definitions together with their module (#54).
struct AspectRegistry;

impl zel_starlark::gc::HostRegistry for AspectRegistry {
    fn name(&self) -> &'static str {
        "aspects"
    }
    fn resolve(&self, v: &Value) -> Option<usize> {
        host_index(v, "aspect")
    }
    fn slots(&self) -> usize {
        ASPECTS.lock().unwrap().len()
    }
    fn children(&self, id: usize, out: &mut Vec<Value>) {
        let Some(Some(a)) = ASPECTS.lock().unwrap().get(id).cloned() else {
            return;
        };
        out.push(a.implementation.clone());
        out.extend(a.attr_aspects_fn.iter().cloned());
        out.extend(a.toolchains_aspects.iter().cloned());
        out.extend(a.toolchains_aspects_fn.iter().cloned());
        out.extend(a.propagation_predicate.iter().cloned());
        out.extend(a.requires.iter().cloned());
        out.extend(a.toolchains.iter().cloned());
        out.extend(a.subrules.iter().cloned());
        out.extend(a.exec_groups.iter().cloned());
        attr_values(&a.attrs, out);
    }
    fn clear(&self, ids: &[usize]) {
        let taken: Vec<_> = {
            let mut reg = ASPECTS.lock().unwrap();
            ids.iter()
                .filter_map(|&i| reg.get_mut(i).and_then(Option::take))
                .collect()
        };
        drop(taken);
    }
}

/// Lets the Starlark collector reclaim subrule definitions together with their module (#54).
struct SubruleRegistry;

impl zel_starlark::gc::HostRegistry for SubruleRegistry {
    fn name(&self) -> &'static str {
        "subrules"
    }
    fn resolve(&self, v: &Value) -> Option<usize> {
        host_index(v, "subrule")
    }
    fn slots(&self) -> usize {
        SUBRULES.lock().unwrap().len()
    }
    fn children(&self, id: usize, out: &mut Vec<Value>) {
        let Some(Some(d)) = SUBRULES.lock().unwrap().get(id).cloned() else {
            return;
        };
        out.push(d.implementation.clone());
        out.extend(d.toolchains.iter().cloned());
        out.extend(d.subrules.iter().cloned());
        attr_values(&d.attrs, out);
    }
    fn clear(&self, ids: &[usize]) {
        let taken: Vec<_> = {
            let mut reg = SUBRULES.lock().unwrap();
            ids.iter()
                .filter_map(|&i| reg.get_mut(i).and_then(Option::take))
                .collect()
        };
        drop(taken);
    }
}

/// Whether `outer` transitively lists the aspect `inner_id` in its `requires`.
pub fn aspect_requires_other(outer: &AspectDef, inner_id: usize) -> bool {
    outer.requires.iter().any(|r| {
        aspect_of(r).is_some_and(|d| d.id == inner_id || aspect_requires_other(&d, inner_id))
    })
}

/// Whether `aspect` sees `previous` on the same dependency edge: it requires it, or its
/// `required_aspect_providers` are all advertised by `previous` (`AspectCollection`).
pub fn aspect_sees_aspect(aspect: &AspectDef, previous: &AspectDef) -> bool {
    aspect_requires_other(aspect, previous.id)
        || (!aspect.required_aspect_providers.is_empty()
            && aspect.required_aspect_providers.iter().any(|group| {
                group.iter().all(|provider| {
                    let key = crate::provider::resolve_provider_ref(provider);
                    previous
                        .provides
                        .iter()
                        .any(|p| crate::provider::resolve_provider_ref(p) == key)
                })
            }))
}
