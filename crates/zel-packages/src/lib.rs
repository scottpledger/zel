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

//! Bazel Package model (`Package`, `Target`, `Rule`, `InputFile`, `OutputFile`) and Starlark
//! `BUILD` / `.bzl` evaluator.
//! Mirrors `src/main/java/com/google/devtools/build/lib/packages`.

pub mod allowlist;
pub mod aspect;
pub mod attr;
pub mod autoload;
pub mod builtins;
pub mod glob;
pub mod loader;
pub mod lookup;
pub mod metrics;
pub mod pkg_spec;
pub mod provider;
pub mod resolve;
pub mod rule_class;
pub mod rule_defs_gen;
mod serialization;

use std::collections::BTreeMap;
use std::sync::Arc;
use zel_cmdline::{Label, PackageIdentifier};
use zel_starlark::{LoadStatement, Value};
use zel_vfs::{FileSystem, PathFragment};

pub use attr::{AttrType, AttrValue, Attribute};
pub use autoload::AutoloadSymbols;
pub use loader::{
    lookup_attr_descriptor, register_attr_descriptor, BzlOverride, LoaderCaches, LoaderConfig,
    PackageCache, PackageLoadError, PackageLoader,
};
pub use lookup::{PackageEvent, PackageLookupConfig, RepoResolver, SimpleRepoResolver};
pub use resolve::{PackageErrors, PatternError, PatternResolver, ResolveOutcome};
pub use rule_class::RuleClass;
pub use zel_cmdline::{InvalidPackageNameError, RelativePackageNameResolver};

/// Visibility context of one symbolic macro in an enclosing macro chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroVisibilityContext {
    pub definition_package: PackageIdentifier,
    pub delegated_labels: Vec<Label>,
    pub is_finalizer: bool,
}

/// Input attribute values and the corresponding result of a computed default.
pub type ComputedDefaultCase = (Vec<(String, AttrValue)>, AttrValue);

/// Extra per-rule information of the typed model (`Rule.java`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuleExtra {
    /// The rule class (schema) this rule was instantiated from.
    pub rule_class: Option<Arc<RuleClass>>,
    /// Explicitly-set, type-converted attribute values (defaults are *not* stored; see
    /// [`RuleInstance::attr_or_default`]).
    pub attr_values: BTreeMap<String, AttrValue>,
    /// Implicit output names and labels, expanded during loading in declaration order.
    pub implicit_outputs: Vec<(String, Vec<Label>)>,
    /// Precomputed values indexed by the input attribute values used for each computation.
    pub computed_defaults: BTreeMap<String, Vec<ComputedDefaultCase>>,
    /// `/path/BUILD:line:col` of the call that created the rule.
    pub location: Option<String>,
    /// `generator_name` (the enclosing macro's `name`), if created by a macro.
    pub generator_name: Option<String>,
    /// `generator_function` (the macro function name).
    pub generator_function: Option<String>,
    /// `generator_location` (BUILD file location of the macro call).
    pub generator_location: Option<String>,
    /// Call stack frames from BUILD down to instantiation.
    pub instantiation_stack: Vec<(String, String)>,
    /// Name of the symbolic macro instance that declared this rule.
    pub macro_instance: Option<String>,
    /// Symbolic macro contexts, outermost first.
    pub macro_visibility_chain: Vec<MacroVisibilityContext>,
    /// Visibility after applying `package(default_visibility = ...)`.
    pub effective_visibility: Vec<Label>,
    /// `true` if the `visibility` attribute was set explicitly.
    pub visibility_explicit: bool,
    /// Attributes whose value comes from a `package()` default, not from the rule call (they are
    /// present in `attr_values` but not *explicitly specified*).
    pub pkg_default_attrs: Vec<String>,
    /// The `features` the rule call itself passed, when the package merged its own features
    /// into `attr_values["features"]` (query shows only the rule's own list).
    pub own_features: Option<AttrValue>,
    /// The `package(features = [...])` tokens of the package declaring this rule.
    pub pkg_features: Vec<String>,
    /// The `package(default_hdrs_check = ...)` value of the package declaring this rule, if set.
    pub pkg_default_hdrs_check: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleInstance {
    pub label: Label,
    pub rule_class: String,
    pub attrs: zel_util::shared_map::SharedMap<String, Value>,
    pub srcs: Vec<String>,
    pub deps: Vec<String>,
    pub outs: Vec<String>,
    pub tools: Vec<String>,
    pub data: Vec<String>,
    pub visibility: Vec<String>,
    pub cmd: Option<String>,
    pub executable: bool,
    pub testonly: bool,
    pub extra: RuleExtra,
}

impl RuleInstance {
    pub fn is_test_rule(&self) -> bool {
        self.rule_class.ends_with("_test") || self.rule_class == "test_suite"
    }

    pub fn is_binary_rule(&self) -> bool {
        self.rule_class.ends_with("_binary") || self.executable
    }

    /// Like [`Self::dependency_labels`] but without the values of `select()` branches, so it only
    /// names labels this rule needs in every configuration (condition keys included).
    pub fn unconditional_dependency_labels(&self) -> Vec<Label> {
        const NON_DEPS: &[&str] = &[
            "visibility",
            "compatible_with",
            "restricted_to",
            "package_metadata",
            "aspect_hints",
        ];
        let mut out: Vec<Label> = Vec::new();
        for (name, v) in &self.extra.attr_values {
            if NON_DEPS.contains(&name.as_str()) {
                continue;
            }
            let is_output = self
                .extra
                .rule_class
                .as_ref()
                .and_then(|rc| rc.attr(name))
                .is_some_and(|a| matches!(a.ty, AttrType::Output | AttrType::OutputList));
            if !is_output {
                out.extend(v.unconditional_labels());
            }
        }
        out
    }

    /// Labels this rule depends on: the labels of all label-typed attributes (including every
    /// `select()` branch and key) except visibility/compatibility metadata and outputs.
    pub fn dependency_labels(&self) -> Vec<Label> {
        const NON_DEPS: &[&str] = &[
            "visibility",
            "compatible_with",
            "restricted_to",
            "package_metadata",
            "aspect_hints",
        ];
        let mut out: Vec<Label> = Vec::new();
        // First-seen order with O(1) membership: targets can have tens of thousands of deps.
        let mut seen: std::collections::HashSet<Label> = std::collections::HashSet::new();
        for (name, v) in &self.extra.attr_values {
            if NON_DEPS.contains(&name.as_str()) {
                continue;
            }
            let is_output = self
                .extra
                .rule_class
                .as_ref()
                .and_then(|rc| rc.attr(name))
                .map(|a| matches!(a.ty, AttrType::Output | AttrType::OutputList))
                .unwrap_or(false);
            if is_output {
                continue;
            }
            for l in v.labels() {
                if seen.insert(l.clone()) {
                    out.push(l);
                }
            }
        }
        for values in self.extra.computed_defaults.values() {
            for (_, value) in values {
                for label in value.labels() {
                    if seen.insert(label.clone()) {
                        out.push(label);
                    }
                }
            }
        }
        out
    }

    /// The value of attribute `name`: explicit value, else the rule class default.
    pub fn attr_or_default(&self, name: &str) -> Option<AttrValue> {
        if name == "name" {
            return Some(AttrValue::Str(self.label.name().to_string()));
        }
        if let Some(v) = self.extra.attr_values.get(name) {
            return Some(v.clone());
        }
        let rc = self.extra.rule_class.as_ref()?;
        if name == "timeout" && rc.is_test {
            let size = match self.attr_or_default("size") {
                Some(AttrValue::Str(s)) => s,
                _ => String::new(),
            };
            let timeout = match size.as_str() {
                "small" => "short",
                "medium" => "moderate",
                "large" => "long",
                "enormous" => "eternal",
                _ => "illegal",
            };
            return Some(AttrValue::Str(timeout.to_string()));
        }
        rc.attr(name).map(attr::Attribute::default_value)
    }

    /// All rule tags (`Rule.getRuleTags()`): `tags` list, plus for taggable attributes `size`,
    /// `timeout`, `flaky`/`noflaky`, `local`/`nolocal`, deduplicated in attribute order.
    pub fn rule_tags(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut push = |t: String| {
            if !out.contains(&t) {
                out.push(t);
            }
        };
        if let Some(AttrValue::StrList(l)) = self.attr_or_default("tags") {
            for s in l {
                push(s);
            }
        }
        if self
            .extra
            .rule_class
            .as_ref()
            .map(|rc| rc.is_test)
            .unwrap_or(false)
        {
            if let Some(AttrValue::Str(s)) = self.attr_or_default("size") {
                if !s.is_empty() {
                    push(s);
                }
            }
            if let Some(AttrValue::Str(t)) = self.attr_or_default("timeout") {
                if !t.is_empty() {
                    push(t);
                }
            }
            if let Some(AttrValue::Bool(b)) = self.attr_or_default("flaky") {
                push(if b { "flaky" } else { "noflaky" }.to_string());
            }
        }
        if let Some(AttrValue::Bool(b)) = self.attr_or_default("local") {
            push(if b { "local" } else { "nolocal" }.to_string());
        }
        out
    }
}

// `Rule` dominates the size by design (Bazel's Rule is also the large common case); boxing it
// would add an indirection on every target access for no real saving.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Rule(RuleInstance),
    InputFile {
        label: Label,
    },
    OutputFile {
        label: Label,
        generating_rule: Label,
    },
    PackageGroup {
        label: Label,
        packages: Vec<String>,
    },
    /// `environment_group()` (a target of kind `environment group`).
    EnvironmentGroup {
        label: Label,
        environments: Vec<Label>,
        defaults: Vec<Label>,
    },
}

impl Target {
    pub fn label(&self) -> &Label {
        match self {
            Self::Rule(r) => &r.label,
            Self::InputFile { label } => label,
            Self::OutputFile { label, .. } => label,
            Self::PackageGroup { label, .. } => label,
            Self::EnvironmentGroup { label, .. } => label,
        }
    }

    pub fn target_kind(&self) -> String {
        match self {
            Self::Rule(r) => format!("{} rule", r.rule_class),
            Self::InputFile { .. } => "source file".to_string(),
            Self::OutputFile { .. } => "generated file".to_string(),
            Self::PackageGroup { .. } => "package group".to_string(),
            Self::EnvironmentGroup { .. } => "environment group".to_string(),
        }
    }

    pub fn has_tag(&self, tag: &str) -> bool {
        match self {
            Self::Rule(r) => {
                if let Some(crate::attr::AttrValue::StrList(l)) = r.attr_or_default("tags") {
                    for s in l {
                        if s == tag {
                            return true;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }
}

/// Package-wide defaults set by `package()` / `repo()` (`PackageArgs.java`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PackageArgs {
    pub default_visibility: Option<Vec<Label>>,
    pub default_testonly: Option<bool>,
    pub default_deprecation: Option<String>,
    pub default_compatible_with: Vec<Label>,
    pub default_compatible_with_set: bool,
    pub default_restricted_to: Vec<Label>,
    pub default_restricted_to_set: bool,
    pub features: Vec<String>,
    pub licenses: Vec<String>,
    pub licenses_set: bool,
    pub default_package_metadata: Vec<Label>,
    pub default_package_metadata_set: bool,
    pub default_hdrs_check: Option<String>,
    pub transitive_visibility: Option<Label>,
}

impl PackageArgs {
    /// Returns `default_hdrs_check` if set, otherwise `"strict"` (`PackageArgs.getDefaultHdrsCheck`).
    pub fn default_hdrs_check_or_strict(&self) -> &str {
        self.default_hdrs_check.as_deref().unwrap_or("strict")
    }

    /// Parses a feature list into `(on, off)` sets per `FeatureSet.parse`:
    /// `-x` turns `x` off (and overrides any `+x`/`x`), `no_layering_check` turns `layering_check`
    /// off, and any other string turns that feature on unless disabled.
    pub fn parse_feature_set(
        features: &[String],
    ) -> (
        std::collections::BTreeSet<String>,
        std::collections::BTreeSet<String>,
    ) {
        let mut on = std::collections::BTreeSet::new();
        let mut off = std::collections::BTreeSet::new();
        for f in features {
            if let Some(rest) = f.strip_prefix('-') {
                on.remove(rest);
                off.insert(rest.to_string());
            } else if f == "no_layering_check" {
                on.remove("layering_check");
                off.insert("layering_check".to_string());
            } else if !off.contains(f) {
                on.insert(f.clone());
            }
        }
        (on, off)
    }

    /// Formats `(on, off)` back to `FeatureSet.toStringList` order (`on` sorted, then `"-"` + `off` sorted).
    pub fn format_feature_set(
        on: &std::collections::BTreeSet<String>,
        off: &std::collections::BTreeSet<String>,
    ) -> Vec<String> {
        let mut out: Vec<String> = on.iter().cloned().collect();
        out.extend(off.iter().map(|s| format!("-{s}")));
        out
    }

    /// Non-commutative `FeatureSet.merge(coarse, fine)` where `fine` overrides `coarse`.
    pub fn merge_feature_lists(coarse: &[String], fine: &[String]) -> Vec<String> {
        let (mut on, mut off) = Self::parse_feature_set(coarse);
        let (fon, foff) = Self::parse_feature_set(fine);
        for x in fon {
            off.remove(&x);
            on.insert(x);
        }
        for x in foff {
            on.remove(&x);
            off.insert(x);
        }
        Self::format_feature_set(&on, &off)
    }

    /// Merges `other` over `self` (`PackageArgs.merge`): non-default fields from `other` win,
    /// and `features` merges via `FeatureSet.merge`.
    pub fn merge_from(&mut self, other: &PackageArgs) {
        if let Some(v) = &other.default_visibility {
            self.default_visibility = Some(v.clone());
        }
        if let Some(t) = other.default_testonly {
            self.default_testonly = Some(t);
        }
        if let Some(d) = &other.default_deprecation {
            self.default_deprecation = Some(d.clone());
        }
        if !other.features.is_empty() {
            self.features = Self::merge_feature_lists(&self.features, &other.features);
        }
        if other.licenses_set || !other.licenses.is_empty() {
            self.licenses = other.licenses.clone();
            self.licenses_set = true;
        }
        if other.default_compatible_with_set || !other.default_compatible_with.is_empty() {
            self.default_compatible_with = other.default_compatible_with.clone();
            self.default_compatible_with_set = true;
        }
        if other.default_restricted_to_set || !other.default_restricted_to.is_empty() {
            self.default_restricted_to = other.default_restricted_to.clone();
            self.default_restricted_to_set = true;
        }
        if other.default_package_metadata_set || !other.default_package_metadata.is_empty() {
            self.default_package_metadata = other.default_package_metadata.clone();
            self.default_package_metadata_set = true;
        }
        if let Some(h) = &other.default_hdrs_check {
            self.default_hdrs_check = Some(h.clone());
        }
        if let Some(tv) = &other.transitive_visibility {
            self.transitive_visibility = Some(tv.clone());
        }
    }
}

/// An evaluated Bazel `BUILD` / `BUILD.bazel` package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub id: PackageIdentifier,
    pub build_file: PathFragment,
    pub targets: zel_util::shared_map::SharedMap<String, Target>,
    pub loads: Vec<LoadStatement>,
    pub default_visibility: Vec<String>,
    pub args: PackageArgs,
    /// Visibility declared through `exports_files(..., visibility = ...)`, by file name.
    pub exported_files: zel_util::shared_map::SharedMap<String, Vec<Label>>,
    /// `package_group` includes, by group name.
    pub group_includes: zel_util::shared_map::SharedMap<String, Vec<Label>>,
    /// `/path/BUILD:line:col` of the call that declared each target, by target name (for
    /// package groups, files declared by `exports_files` and generated files).
    pub target_locations: zel_util::shared_map::SharedMap<String, String>,
    /// `environment_group()` declarations: name → (environments, defaults).
    pub environment_groups: zel_util::shared_map::SharedMap<String, (Vec<Label>, Vec<Label>)>,
    /// Targets declared by a symbolic macro outside that macro's namespace
    /// (`target name → macro instance name`); enforced at analysis time.
    pub macro_namespace_violating_targets: zel_util::shared_map::SharedMap<String, String>,
    /// Source files originally declared by symbolic macros.
    pub macro_created_sources: std::collections::BTreeSet<String>,
    /// Messages produced while loading (errors, warnings, `print()` output).
    pub events: Vec<PackageEvent>,
    /// `true` if loading reported errors (the package may be partial).
    pub contains_errors: bool,
}

impl Package {
    /// Evaluates a `BUILD` file's Starlark source (and any `.bzl` files it loads) into a `Package`.
    ///
    /// Convenience wrapper over [`PackageLoader`] for a workspace rooted at `workspace_root`.
    /// Returns `Err` with the rendered error events if the package contains errors.
    pub fn evaluate_build_file(
        id: PackageIdentifier,
        workspace_root: &PathFragment,
        build_file: PathFragment,
        source: &str,
        fs: Arc<dyn FileSystem>,
    ) -> Result<Self, String> {
        let resolver: Arc<dyn lookup::RepoResolver> =
            Arc::new(SimpleRepoResolver::new(workspace_root.clone()));
        Self::evaluate_build_file_with(id, build_file, source, fs, resolver)
    }

    /// Like [`evaluate_build_file`](Self::evaluate_build_file) with an explicit external
    /// repository resolver.
    pub fn evaluate_build_file_with(
        id: PackageIdentifier,
        build_file: PathFragment,
        source: &str,
        fs: Arc<dyn FileSystem>,
        resolver: Arc<dyn lookup::RepoResolver>,
    ) -> Result<Self, String> {
        let loader = PackageLoader::new(LoaderConfig::new(fs, resolver));
        let pkg = loader.evaluate_source(&id, &build_file, source);
        if pkg.contains_errors {
            return Err(pkg
                .events
                .iter()
                .filter(|e| e.kind == lookup::EventKind::Error)
                .map(lookup::PackageEvent::render)
                .collect::<Vec<_>>()
                .join("\n"));
        }
        Ok(pkg)
    }

    pub fn rules(&self) -> impl Iterator<Item = &RuleInstance> {
        self.targets.values().filter_map(|t| match t {
            Target::Rule(r) => Some(r),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests;
