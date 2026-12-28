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

//! Platforms and toolchain resolution (`ToolchainResolutionFunction`,
//! `SingleToolchainResolutionFunction`, `PlatformLookupUtil`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use zel_analysis::starlark_rule::{mk_dict, provider_instance, DepResolver};
use zel_analysis::{BuildConfigurationKey, ConfiguredTarget, DefaultInfo};
use zel_cmdline::Label;
use zel_starlark::Value;

/// Host operating-system constraint value label (`@platforms//os:*`).
fn host_os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "osx"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

fn host_cpu_name() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    }
}

fn lab(s: &str) -> Label {
    Label::parse_canonical(s).expect("valid built-in label")
}

/// The auto-detected host platform (`@platforms//host`): the host OS and CPU constraints.
pub fn host_platform(platforms_repo: &str) -> Arc<ConfiguredTarget> {
    // A pure function of the repository name (and the host): built once instead of on every
    // target-cpu and toolchain lookup, each of which kept its own copy of the providers alive.
    static MEMO: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, Arc<ConfiguredTarget>>>,
    > = std::sync::LazyLock::new(Default::default);
    if let Some(hit) = MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(platforms_repo)
    {
        return Arc::clone(hit);
    }
    let built = build_host_platform(platforms_repo);
    MEMO.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(platforms_repo.to_string())
        .or_insert(built)
        .clone()
}

fn build_host_platform(platforms_repo: &str) -> Arc<ConfiguredTarget> {
    let r = platforms_repo.trim_start_matches('@');
    let r = if r.is_empty() { "platforms" } else { r };
    let label = lab(&format!("@{r}//host:host"));
    let mut ct = ConfiguredTarget::new(
        label.clone(),
        BuildConfigurationKey::target("host", "fastbuild"),
        "platform".into(),
    );
    ct.default_info = DefaultInfo::default();
    let os_setting = provider_instance(
        "ConstraintSettingInfo",
        vec![
            ("label", Value::Label(lab(&format!("@{r}//os:os")))),
            ("default_constraint_value", Value::None),
            ("has_default_constraint_value", Value::Bool(false)),
            (
                "refines_constraint_values",
                zel_analysis::starlark_rule::mk_list(vec![]),
            ),
        ],
    );
    let os_val = provider_instance(
        "ConstraintValueInfo",
        vec![
            ("constraint", os_setting.clone()),
            (
                "label",
                Value::Label(lab(&format!("@{r}//os:{}", host_os_name()))),
            ),
            ("refines", zel_analysis::starlark_rule::mk_list(vec![])),
        ],
    );
    let cpu_setting = provider_instance(
        "ConstraintSettingInfo",
        vec![
            ("label", Value::Label(lab(&format!("@{r}//cpu:cpu")))),
            ("default_constraint_value", Value::None),
            ("has_default_constraint_value", Value::Bool(false)),
            (
                "refines_constraint_values",
                zel_analysis::starlark_rule::mk_list(vec![]),
            ),
        ],
    );
    let cpu_val = provider_instance(
        "ConstraintValueInfo",
        vec![
            ("constraint", cpu_setting.clone()),
            (
                "label",
                Value::Label(lab(&format!("@{r}//cpu:{}", host_cpu_name()))),
            ),
            ("refines", zel_analysis::starlark_rule::mk_list(vec![])),
        ],
    );
    let constraints = zel_analysis::register_constraint_collection(
        vec![(os_setting, os_val), (cpu_setting, cpu_val)],
        None,
    );
    ct.providers.insert(
        "PlatformInfo".into(),
        provider_instance(
            "PlatformInfo",
            vec![
                ("label", Value::Label(label)),
                ("parent", Value::None),
                ("constraints", constraints),
                ("flags", zel_analysis::starlark_rule::mk_list(vec![])),
                ("exec_properties", mk_dict(vec![])),
                ("remote_execution_properties", Value::String(String::new())),
            ],
        ),
    );
    Arc::new(ct)
}

/// The host platform: `--host_platform` when set, else the auto-detected one.
pub fn configured_host_platform(
    cfg: &BuildConfigurationKey,
    resolver: &Arc<dyn DepResolver>,
    acfg: &crate::AnalysisConfig,
) -> Result<Arc<ConfiguredTarget>, String> {
    let core_cfg = BuildConfigurationKey::target(&cfg.cpu, "fastbuild").to_core_only();
    if let Some(l) = &acfg.host_platform {
        let ct = resolver.configured_target(l, &core_cfg)?;
        if !ct.providers.contains_key("PlatformInfo") {
            return Err(format!(
                "Target {} was referenced as a platform, but does not provide PlatformInfo",
                l.canonical_form()
            ));
        }
        return Ok(ct);
    }
    let default_lbl = Label::parse_canonical("@bazel_tools//tools:host_platform").ok();
    if let Some(ref l) = default_lbl {
        if let Ok(ct) = resolver.configured_target(l, &core_cfg) {
            if ct.providers.contains_key("PlatformInfo") {
                return Ok(ct);
            }
        }
    }
    Ok(host_platform(&acfg.platforms_repo))
}

/// The target platform of `cfg`: the first `--platforms` entry, else the host platform.
pub fn target_platform(
    cfg: &BuildConfigurationKey,
    resolver: &Arc<dyn DepResolver>,
    acfg: &crate::AnalysisConfig,
) -> Result<Option<Arc<ConfiguredTarget>>, String> {
    let core_cfg = BuildConfigurationKey::target(&cfg.cpu, "fastbuild").to_core_only();
    match cfg.platforms.first() {
        Some(p) => {
            let l = Label::parse_canonical(p).map_err(|e| e.to_string())?;
            let ct = match resolver.configured_target(&l, &core_cfg) {
                Ok(ct) => ct,
                Err(_)
                    if cfg.is_exec
                        && acfg.host_platform.is_none()
                        && l == host_platform(&acfg.platforms_repo).label =>
                {
                    configured_host_platform(cfg, resolver, acfg)?
                }
                Err(e) => return Err(e),
            };
            if !ct.providers.contains_key("PlatformInfo") {
                return Err(format!(
                    "Target {} was referenced as a platform, but does not provide PlatformInfo",
                    l.canonical_form()
                ));
            }
            Ok(Some(ct))
        }
        None => Ok(Some(configured_host_platform(cfg, resolver, acfg)?)),
    }
}

/// Toolchain resolution (`SkyFunctions.TOOLCHAIN_RESOLUTION`) loads the auto-detected host platform
/// `@platforms//host:host` as an execution platform candidate; `PostAnalysisQueryEnvironment.targetifyValues`
/// flattens the resolution's direct deps into the rule's, so cquery shows it as a direct dep.
pub fn record_exec_platform_edge(
    rule: &zel_packages::RuleInstance,
    cfg: &BuildConfigurationKey,
    resolver: &Arc<dyn DepResolver>,
    acfg: &crate::AnalysisConfig,
) {
    let core_cfg = BuildConfigurationKey::target(&cfg.cpu, "fastbuild").to_core_only();
    let r = acfg.platforms_repo.trim_start_matches('@');
    if let Ok(l) = Label::parse_canonical(&format!("@{r}//host:host")) {
        if let Ok(ct) = resolver.configured_target(&l, &core_cfg) {
            let _ = resolver.check_dependency(rule, "$exec_platform", &ct);
        }
    }
    if acfg.host_platform.is_none() {
        if let Ok(l) = Label::parse_canonical("@bazel_tools//tools:host_platform") {
            if let Ok(ct) = resolver.configured_target(&l, &core_cfg) {
                let _ = resolver.check_dependency(rule, "$exec_platform", &ct);
            }
        }
    }
}

fn platform_constraints(p: &ConfiguredTarget) -> BTreeMap<String, Label> {
    let mut m = BTreeMap::new();
    if let Some(Value::ProviderInstance { fields, .. }) = p.providers.get("PlatformInfo") {
        if let Some(c) = fields.get("constraints") {
            for (k, (_, v)) in zel_analysis::platform_constraint_map(c) {
                m.insert(k, v);
            }
        }
    }
    m
}

pub fn target_cpu(
    cfg: &BuildConfigurationKey,
    resolver: &Arc<dyn DepResolver>,
    acfg: &crate::AnalysisConfig,
) -> Result<String, String> {
    if !cfg.bool_option("incompatible_target_cpu_from_platform", true) {
        return Ok(cfg.cpu.clone());
    }
    if cfg.core_only {
        return Ok(String::new());
    }
    let default_host = cfg.platforms.first().is_some_and(|p| {
        p == "@@platforms//host:host"
            || p == "@platforms//host:host"
            || p == &format!(
                "@@{}//host:host",
                acfg.platforms_repo.trim_start_matches('@')
            )
    });
    let platform = if default_host {
        Some(host_platform(&acfg.platforms_repo))
    } else {
        target_platform(cfg, resolver, acfg)?
    };
    let Some(platform) = platform else {
        return Ok(String::new());
    };
    let platform_label = cfg
        .platforms
        .first()
        .and_then(|p| Label::parse_canonical(p).ok())
        .or_else(|| acfg.host_platform.clone())
        .unwrap_or_else(|| lab("@bazel_tools//tools:host_platform"));
    if let Some(name) = cfg.platform_cpu_name_override(&platform_label) {
        return Ok(name);
    }
    Ok(platform_constraints(&platform)
        .into_iter()
        .find_map(|(setting, value)| {
            let setting = Label::parse_canonical(&setting).ok()?;
            let package = setting.package_identifier();
            let repo = package.repository().name();
            if (repo == "platforms"
                || repo.starts_with("platforms+")
                || repo.starts_with("platforms~"))
                && package.package_fragment().path_string() == "cpu"
                && setting.name() == "cpu"
            {
                Some(value.name().to_string())
            } else {
                None
            }
        })
        .unwrap_or_default())
}

/// Whether platform `p` has constraint value `cv` (`PlatformInfo.constraints.has`):
/// an explicit value for the setting, or the setting's default.
pub fn platform_has_value(p: &ConfiguredTarget, cv: &ConfiguredTarget) -> bool {
    let Some(Value::ProviderInstance { fields, .. }) = cv.providers.get("ConstraintValueInfo")
    else {
        return false;
    };
    // The value's own label (an alias to a constraint_value reports the aliased target's).
    let cv_label = match fields.get("label") {
        Some(Value::Label(l)) => l.clone(),
        _ => cv.label.clone(),
    };
    let (setting, default) = match fields.get("constraint") {
        Some(Value::ProviderInstance { fields, .. }) => (
            match fields.get("label") {
                Some(Value::Label(l)) => l.canonical_form(),
                _ => return false,
            },
            match fields.get("default_constraint_value") {
                Some(Value::Label(l)) => Some(l.clone()),
                Some(Value::ProviderInstance { fields: dv, .. }) => match dv.get("label") {
                    Some(Value::Label(l)) => Some(l.clone()),
                    _ => None,
                },
                _ => None,
            },
        ),
        _ => return false,
    };
    match platform_constraints(p).get(&setting) {
        Some(v) => *v == cv_label,
        None => default.as_ref() == Some(&cv_label),
    }
}

/// A requested toolchain type.
#[derive(Debug, Clone)]
pub struct ToolchainTypeRequest {
    pub toolchain_type: Label,
    pub mandatory: bool,
}

/// Outcome of toolchain resolution.
#[derive(Debug, Clone)]
pub struct ResolvedToolchains {
    pub execution_platform: Arc<ConfiguredTarget>,
    /// toolchain type → label of the selected `toolchain()`'s implementation target (`None` for
    /// optional types with no match).
    pub toolchains: BTreeMap<String, Option<Label>>,
}

fn list_labels(v: Option<&Value>) -> Vec<Label> {
    match v {
        Some(l) => zel_starlark::eval::builtins::value_to_sequence(l)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|x| {
                if let Value::Label(l) = x {
                    Some(l)
                } else {
                    None
                }
            })
            .collect(),
        None => vec![],
    }
}

fn platform_label(platform: &ConfiguredTarget) -> &Label {
    match platform.providers.get("PlatformInfo") {
        Some(Value::ProviderInstance { fields, .. }) => match fields.get("label") {
            Some(Value::Label(label)) => label,
            _ => &platform.label,
        },
        _ => &platform.label,
    }
}

fn platform_settings_match(
    platform: &ConfiguredTarget,
    cfg: &BuildConfigurationKey,
    resolver: &Arc<dyn DepResolver>,
) -> Result<bool, String> {
    let Some(Value::ProviderInstance { fields, .. }) = platform.providers.get("PlatformInfo")
    else {
        return Err(format!("{} does not provide PlatformInfo", platform.label));
    };
    for label in list_labels(fields.get("required_settings")) {
        let setting = resolver.configured_target(&label, cfg)?;
        let Some(info @ Value::ProviderInstance { fields, .. }) =
            setting.providers.get("ConfigMatchingProvider")
        else {
            return Err(format!(
                "{}: required_settings entry {} does not provide ConfigMatchingProvider",
                platform.label, label
            ));
        };
        if let Some(Value::List(errors)) = fields.get("errors") {
            let errors: Vec<String> = errors
                .lock()
                .unwrap()
                .elements
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if !errors.is_empty() {
                return Err(format!(
                    "config_setting {} is unresolvable because: {}",
                    label.canonical_form(),
                    errors.join(", ")
                ));
            }
        }
        if !zel_analysis::select::matching_info(info).is_some_and(|(matched, _)| matched) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn platform_allows_toolchain(platform: &ConfiguredTarget, toolchain_type: Option<&Label>) -> bool {
    match platform.providers.get("PlatformInfo") {
        Some(Value::ProviderInstance { fields, .. })
            if matches!(fields.get("check_toolchain_types"), Some(Value::Bool(true))) =>
        {
            toolchain_type
                .is_some_and(|ty| list_labels(fields.get("allowed_toolchain_types")).contains(ty))
        }
        _ => true,
    }
}

/// Resolves a `toolchain_type` label through static `alias` chains to its canonical
/// `ToolchainTypeInfo.type_label`, memoized on `acfg`.
fn resolve_toolchain_type_label(
    raw_ty: &Label,
    core_cfg: &BuildConfigurationKey,
    resolver: &Arc<dyn DepResolver>,
    acfg: &crate::AnalysisConfig,
) -> Label {
    if let Some(cached) = acfg.cached_toolchain_type(raw_ty) {
        return cached;
    }
    let mut cur = raw_ty.clone();
    let mut visited = std::collections::HashSet::new();
    let mut static_resolved = None;
    for _ in 0..16 {
        if !visited.insert(cur.clone()) {
            break;
        }
        match resolver.rule_instance(&cur) {
            Ok(Some(r)) => match r.rule_class.as_str() {
                "toolchain_type" => {
                    static_resolved = Some(cur);
                    break;
                }
                "alias" => match r.attr_or_default("actual") {
                    Some(zel_packages::AttrValue::Label(Some(next))) => {
                        cur = next;
                        continue;
                    }
                    _ => break,
                },
                _ => break,
            },
            _ => break,
        }
    }
    if let Some(resolved) = static_resolved {
        acfg.cache_toolchain_type(raw_ty.clone(), resolved.clone());
        return resolved;
    }
    resolver
        .configured_target(raw_ty, core_cfg)
        .ok()
        .and_then(|tt| match tt.providers.get("ToolchainTypeInfo") {
            Some(Value::ProviderInstance { fields: tf, .. }) => match tf.get("type_label") {
                Some(Value::Label(rl)) => Some(rl.clone()),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| raw_ty.clone())
}

fn raw_toolchain_type_of(label: &Label, resolver: &Arc<dyn DepResolver>) -> Option<Label> {
    let r = resolver.rule_instance(label).ok()??;
    if r.rule_class != "toolchain" {
        return None;
    }
    match r.attr_or_default("toolchain_type") {
        Some(zel_packages::AttrValue::Label(Some(tl))) => Some(tl),
        _ => None,
    }
}

fn satisfies(p: &ConfiguredTarget, cvs: &[Arc<ConfiguredTarget>]) -> bool {
    cvs.iter().all(|cv| platform_has_value(p, cv))
}

/// Rejection reasons recorded while `ZEL_TOOLCHAIN_DEBUG` is set, appended to the "No matching
/// toolchains" error to explain why each candidate was skipped.
static TOOLCHAIN_DEBUG_LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn toolchain_debug_enabled() -> bool {
    std::env::var_os("ZEL_TOOLCHAIN_DEBUG").is_some()
}

fn toolchain_debug(msg: impl FnOnce() -> String) {
    if toolchain_debug_enabled() {
        let mut log = TOOLCHAIN_DEBUG_LOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if log.len() < 400 {
            log.push(msg());
        }
    }
}

fn constraint_summary(ct: &ConfiguredTarget) -> String {
    platform_constraints(ct)
        .iter()
        .map(|(k, v)| format!("{k:?}={v:?}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// State of `--toolchain_resolution_debug`: the toolchain type filter, the events produced so far
/// (each one `INFO:` message) and the resolutions already reported. Bazel memoizes toolchain
/// resolution in Skyframe, so each distinct resolution is reported once per command.
/// Decides whether a toolchain type label is traced.
pub type ResolutionDebugFilter = Box<dyn Fn(&str) -> bool + Send + Sync>;

struct ResolutionDebug {
    filter: ResolutionDebugFilter,
    events: Vec<String>,
    seen: std::collections::HashSet<String>,
}

static RESOLUTION_DEBUG: std::sync::Mutex<Option<ResolutionDebug>> = std::sync::Mutex::new(None);

/// Enables (or, with `None`, disables) `--toolchain_resolution_debug`: `filter` decides, for a
/// toolchain type label, whether resolutions involving it are traced.
pub fn set_resolution_debug(filter: Option<ResolutionDebugFilter>) {
    *RESOLUTION_DEBUG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        filter.map(|filter| ResolutionDebug {
            filter,
            events: Vec::new(),
            seen: std::collections::HashSet::new(),
        });
}

/// Whether `--toolchain_resolution_debug` is on.
pub fn resolution_debug_enabled() -> bool {
    RESOLUTION_DEBUG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
}

/// Takes the `INFO` messages produced by toolchain resolution debugging since the last call.
pub fn take_resolution_debug_events() -> Vec<String> {
    RESOLUTION_DEBUG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
        .map(|d| std::mem::take(&mut d.events))
        .unwrap_or_default()
}

/// `PlatformConfiguration.debugToolchainResolution`: whether the filter selects `label`, which
/// may be a toolchain type or a specific target.
fn resolution_debug_matches(label: &str) -> bool {
    RESOLUTION_DEBUG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|d| (d.filter)(label))
}

/// `debugToolchainResolution(Collection<Label>)` for a resolution of `types` for `owner`; an
/// empty collection checks the empty string, in case the filter is `.*`.
fn resolution_debug_wanted(owner: &Label, types: &[ToolchainTypeRequest]) -> bool {
    resolution_debug_matches(&owner.canonical_form())
        || if types.is_empty() {
            resolution_debug_matches("")
        } else {
            types
                .iter()
                .any(|t| resolution_debug_matches(&t.toolchain_type.canonical_form()))
        }
}

/// Records `key` as reported; false when it already was.
fn resolution_debug_first(key: String) -> bool {
    let mut guard = RESOLUTION_DEBUG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.as_mut().is_some_and(|d| d.seen.insert(key))
}

fn resolution_debug_emit(message: String) {
    if let Some(d) = RESOLUTION_DEBUG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        d.events.push(message);
    }
}

/// The constraint setting and value names of the constraint values of `cvs` that `platform`
/// does not have, ordered by setting (`ConstraintCollection.diff`).
fn constraint_mismatches(
    platform: &ConfiguredTarget,
    cvs: &[Arc<ConfiguredTarget>],
) -> Vec<(String, String)> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for cv in cvs {
        if platform_has_value(platform, cv) {
            continue;
        }
        let Some(Value::ProviderInstance { fields, .. }) = cv.providers.get("ConstraintValueInfo")
        else {
            continue;
        };
        let setting = match fields.get("constraint") {
            Some(Value::ProviderInstance { fields, .. }) => match fields.get("label") {
                Some(Value::Label(l)) => l.canonical_form(),
                _ => continue,
            },
            _ => continue,
        };
        let value = match fields.get("label") {
            Some(Value::Label(l)) => l.name().to_string(),
            _ => cv.label.name().to_string(),
        };
        out.entry(setting)
            .and_modify(|v| {
                v.push_str(", ");
                v.push_str(&value);
            })
            .or_insert(value);
    }
    out.into_iter().collect()
}

/// `SingleToolchainResolutionFunction` with `SingleToolchainResolutionDebugPrinter`: the trace of
/// resolving toolchain type `ty` for `target` over the available execution platforms.
#[allow(clippy::too_many_arguments)]
fn trace_single_resolution(
    ty: &Label,
    target: &ConfiguredTarget,
    exec_platforms: &[Arc<ConfiguredTarget>],
    candidates: &[crate::RegisteredToolchain],
    cfg: &BuildConfigurationKey,
    core_cfg: &BuildConfigurationKey,
    resolver: &Arc<dyn DepResolver>,
    acfg: &crate::AnalysisConfig,
) -> Result<(), String> {
    struct Trace(Vec<String>);
    impl Trace {
        fn add(&mut self, indent: &str, message: String) {
            let padding = if self.0.is_empty() { "" } else { "      " };
            self.0
                .push(format!("{padding}ToolchainResolution: {indent}{message}"));
        }
    }
    const TOOLCHAIN: &str = "  ";
    const EXEC: &str = "    ";
    let mut trace = Trace(Vec::new());
    let target_label = platform_label(target).canonical_form();
    trace.add(
        "",
        format!(
            "Performing resolution of {} for target platform {target_label}",
            ty.canonical_form()
        ),
    );
    // `RegisteredToolchainsFunction`: toolchains whose `target_settings` do not match.
    struct Declared {
        label: Label,
        resolved: Label,
        target_cvs: Vec<Arc<ConfiguredTarget>>,
        exec_cvs: Vec<Arc<ConfiguredTarget>>,
        use_target_constraints: bool,
    }
    let mut declared: Vec<Declared> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for tc in candidates {
        if !seen.insert(tc.label.clone()) {
            continue;
        }
        let Ok(ct) = resolver.configured_target(&tc.label, cfg) else {
            continue;
        };
        let Some(Value::ProviderInstance { fields: f, .. }) =
            ct.providers.get("DeclaredToolchainInfo")
        else {
            continue;
        };
        let Some(Value::Label(raw_ty)) = f.get("toolchain_type") else {
            continue;
        };
        if resolve_toolchain_type_label(raw_ty, core_cfg, resolver, acfg) != *ty {
            continue;
        }
        let mut non_matching: Vec<String> = Vec::new();
        let mut unresolvable = false;
        for setting in list_labels(f.get("target_settings")) {
            let Ok(st) = resolver.configured_target(&setting, cfg) else {
                // Selection stops at the first mismatch, so a later broken setting does not hide
                // an earlier rejection.
                unresolvable = non_matching.is_empty();
                break;
            };
            if let Some(Value::ProviderInstance { fields, .. }) =
                st.providers.get("ConfigMatchingProvider")
            {
                if matches!(fields.get("errors"), Some(Value::List(e)) if !e.lock().unwrap().elements.is_empty())
                {
                    // Selection fails on this `config_setting`; there is nothing to trace
                    // unless an earlier setting already rejected the toolchain.
                    unresolvable = non_matching.is_empty();
                    break;
                }
            }
            let matched = st
                .providers
                .get("ConfigMatchingProvider")
                .and_then(zel_analysis::select::matching_info)
                .map(|(m, _)| m)
                .unwrap_or(false);
            if !matched && !non_matching.iter().any(|n| n == setting.name()) {
                non_matching.push(setting.name().to_string());
            }
        }
        if unresolvable {
            continue;
        }
        if !non_matching.is_empty() {
            trace.add(
                TOOLCHAIN,
                format!(
                    "Rejected toolchain {}; mismatching target_settings: {}",
                    tc.label.canonical_form(),
                    non_matching.join(", ")
                ),
            );
            continue;
        }
        let configured = |name: &str| -> Result<Vec<Arc<ConfiguredTarget>>, String> {
            list_labels(f.get(name))
                .iter()
                .map(|l| resolver.configured_target(l, cfg))
                .collect()
        };
        let (Ok(target_cvs), Ok(exec_cvs)) = (
            configured("target_compatible_with"),
            configured("exec_compatible_with"),
        ) else {
            continue;
        };
        declared.push(Declared {
            label: tc.label.clone(),
            resolved: match f.get("toolchain") {
                Some(Value::Label(l)) => l.clone(),
                _ => tc.label.clone(),
            },
            target_cvs,
            exec_cvs,
            use_target_constraints: matches!(
                f.get("use_target_platform_constraints"),
                Some(Value::Bool(true))
            ),
        });
    }
    let values = |m: &[(String, String)]| -> String {
        if m.is_empty() {
            String::new()
        } else {
            format!(
                "; mismatching values: {}",
                m.iter()
                    .map(|(_, v)| v.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    };
    let mut platforms_seen: std::collections::HashSet<Label> = std::collections::HashSet::new();
    let mut resolved: Vec<(Label, Label)> = Vec::new();
    for d in &declared {
        let resolves = d.resolved.canonical_form();
        let label = d.label.canonical_form();
        if !d.use_target_constraints {
            let mismatch = constraint_mismatches(target, &d.target_cvs);
            if !mismatch.is_empty() {
                trace.add(
                    TOOLCHAIN,
                    format!(
                        "Rejected toolchain {label} (resolves to {resolves}) {}",
                        values(&mismatch)
                    ),
                );
                continue;
            }
        }
        trace.add(
            TOOLCHAIN,
            format!(
                "Toolchain {label} (resolves to {resolves}) is compatible with target platform, searching for execution platforms:"
            ),
        );
        let mut done = true;
        for ep in exec_platforms {
            let ep_label = platform_label(ep).clone();
            if platforms_seen.contains(&ep_label) {
                trace.add(
                    EXEC,
                    format!(
                        "Skipping execution platform {}; it has already selected a toolchain",
                        ep_label.canonical_form()
                    ),
                );
                continue;
            }
            if !platform_allows_toolchain(ep, Some(ty)) {
                trace.add(
                    EXEC,
                    format!(
                        "Skipping execution platform {}; its allowed toolchain types does not contain the current toolchain type {}",
                        ep_label.canonical_form(),
                        ty.canonical_form()
                    ),
                );
                done = false;
                continue;
            }
            let mismatch: Vec<(String, String)> = if d.use_target_constraints {
                // Selection compares the target platform's explicit constraint values with the
                // execution platform's (no setting defaults), so the trace does too.
                let ep_c = platform_constraints(ep);
                platform_constraints(target)
                    .iter()
                    .filter(|(k, v)| ep_c.get(*k) != Some(*v))
                    .map(|(k, v)| (k.clone(), v.name().to_string()))
                    .collect()
            } else {
                constraint_mismatches(ep, &d.exec_cvs)
            };
            if !mismatch.is_empty() {
                trace.add(
                    EXEC,
                    format!(
                        "Incompatible execution platform {}{}",
                        ep_label.canonical_form(),
                        values(&mismatch)
                    ),
                );
                done = false;
                continue;
            }
            trace.add(
                EXEC,
                format!(
                    "Compatible execution platform {}",
                    ep_label.canonical_form()
                ),
            );
            resolved.push((ep_label.clone(), d.resolved.clone()));
            platforms_seen.insert(ep_label);
        }
        if done {
            trace.add(
                TOOLCHAIN,
                format!(
                    "All execution platforms have been assigned a {} toolchain, stopping",
                    ty.canonical_form()
                ),
            );
            break;
        }
    }
    if resolved.is_empty() {
        trace.add(
            "",
            format!(
                "No {} toolchain found for target platform {target_label}.",
                ty.canonical_form()
            ),
        );
    } else {
        trace.add(
            "",
            format!(
                "Recap of selected {} toolchains for target platform {target_label}:",
                ty.canonical_form()
            ),
        );
        for (ep, tc) in &resolved {
            trace.add(
                TOOLCHAIN,
                format!(
                    "Selected {} to run on execution platform {}",
                    tc.canonical_form(),
                    ep.canonical_form()
                ),
            );
        }
    }
    resolution_debug_emit(trace.0.join("\n"));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn check_toolchain_candidate(
    tc: &crate::RegisteredToolchain,
    wanted_ty: &Label,
    ep: &ConfiguredTarget,
    target: &ConfiguredTarget,
    cfg: &BuildConfigurationKey,
    core_cfg: &BuildConfigurationKey,
    resolver: &Arc<dyn DepResolver>,
    acfg: &crate::AnalysisConfig,
) -> Result<Option<Label>, String> {
    if let Some(raw_ty) = &tc.raw_toolchain_type {
        let resolved_ty = resolve_toolchain_type_label(raw_ty, core_cfg, resolver, acfg);
        if resolved_ty != *wanted_ty {
            return Ok(None);
        }
    }
    let ct = resolver.configured_target(&tc.label, cfg)?;
    let Some(Value::ProviderInstance { fields: f, .. }) = ct.providers.get("DeclaredToolchainInfo")
    else {
        return Ok(None);
    };
    let Some(Value::Label(raw_ty)) = f.get("toolchain_type") else {
        return Ok(None);
    };
    let resolved_ty = resolve_toolchain_type_label(raw_ty, core_cfg, resolver, acfg);
    if resolved_ty != *wanted_ty {
        return Ok(None);
    }
    let use_target_exec = matches!(
        f.get("use_target_platform_constraints"),
        Some(Value::Bool(true))
    );
    let exec_ok = if use_target_exec {
        let target_c = platform_constraints(target);
        let ep_c = platform_constraints(ep);
        target_c.iter().all(|(k, v)| ep_c.get(k) == Some(v))
    } else {
        let exec_cv: Vec<Arc<ConfiguredTarget>> = list_labels(f.get("exec_compatible_with"))
            .iter()
            .map(|l| resolver.configured_target(l, cfg))
            .collect::<Result<_, _>>()?;
        satisfies(ep, &exec_cv)
    };
    if !exec_ok {
        toolchain_debug(|| {
            format!(
                "  rejected {}: exec constraints {:?} (use_target_platform_constraints={}) not satisfied by exec platform [{}]",
                tc.label.canonical_form(),
                list_labels(f.get("exec_compatible_with"))
                    .iter()
                    .map(zel_cmdline::Label::canonical_form)
                    .collect::<Vec<_>>(),
                use_target_exec,
                constraint_summary(ep)
            )
        });
        return Ok(None);
    }
    let target_cv: Vec<Arc<ConfiguredTarget>> = list_labels(f.get("target_compatible_with"))
        .iter()
        .map(|l| resolver.configured_target(l, cfg))
        .collect::<Result<_, _>>()?;
    if !satisfies(target, &target_cv) {
        toolchain_debug(|| {
            format!(
                "  rejected {}: target constraints {:?} not satisfied by target platform [{}]",
                tc.label.canonical_form(),
                list_labels(f.get("target_compatible_with"))
                    .iter()
                    .map(zel_cmdline::Label::canonical_form)
                    .collect::<Vec<_>>(),
                constraint_summary(target)
            )
        });
        return Ok(None);
    }
    for s in list_labels(f.get("target_settings")) {
        let st = resolver.configured_target(&s, cfg)?;
        if let Some(Value::ProviderInstance { fields, .. }) =
            st.providers.get("ConfigMatchingProvider")
        {
            if let Some(Value::List(errors)) = fields.get("errors") {
                let errors: Vec<String> = errors
                    .lock()
                    .unwrap()
                    .elements
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if !errors.is_empty() {
                    return Err(format!(
                        "config_setting {} is unresolvable because: {}",
                        s.canonical_form(),
                        errors.join(", ")
                    ));
                }
            }
        }
        let matched = st
            .providers
            .get("ConfigMatchingProvider")
            .and_then(zel_analysis::select::matching_info)
            .map(|(m, _)| m)
            .unwrap_or(false);
        if !matched {
            toolchain_debug(|| {
                format!(
                    "  rejected {}: target_settings {} did not match",
                    tc.label.canonical_form(),
                    s.canonical_form()
                )
            });
            return Ok(None);
        }
    }
    Ok(match f.get("toolchain") {
        Some(Value::Label(imp)) => Some(imp.clone()),
        _ => None,
    })
}

fn toolchain_context_key(
    types: &[ToolchainTypeRequest],
    exec_compatible_with: &[Label],
    extra_exec_platforms: &[Label],
) -> String {
    let mut key = String::new();
    for t in types {
        let _ = write!(
            key,
            "{}{},",
            t.toolchain_type.canonical_form(),
            if t.mandatory { "" } else { "?" }
        );
    }
    key.push('|');
    for l in exec_compatible_with {
        let _ = write!(key, "{},", l.canonical_form());
    }
    key.push('|');
    for l in extra_exec_platforms {
        let _ = write!(key, "{},", l.canonical_form());
    }
    key
}

/// Resolves toolchains for a target using incremental, memoized pattern expansion and
/// `toolchain_type` pre-filtering so unrelated registered toolchains (and their external repos)
/// are not analyzed or fetched when earlier registrations already satisfy the requested types.
pub(crate) fn resolve_toolchains_lazy(
    owner: &Label,
    types: &[ToolchainTypeRequest],
    exec_compatible_with: &[Label],
    cfg: &BuildConfigurationKey,
    extra_exec_platforms: &[Label],
    resolver: &Arc<dyn DepResolver>,
    acfg: &crate::AnalysisConfig,
) -> Result<ResolvedToolchains, String> {
    // `ToolchainResolutionFunction`: debugging is decided per resolution key and reported once.
    let wanted = resolution_debug_wanted(owner, types);
    let trace = wanted
        && resolution_debug_first(format!(
            "{}|{}|{}|{}|{}",
            types
                .iter()
                .map(|t| format!(
                    "{}{}",
                    t.toolchain_type.canonical_form(),
                    if t.mandatory { "" } else { "?" }
                ))
                .collect::<Vec<_>>()
                .join(","),
            exec_compatible_with
                .iter()
                .map(Label::canonical_form)
                .collect::<Vec<_>>()
                .join(","),
            extra_exec_platforms
                .iter()
                .map(Label::canonical_form)
                .collect::<Vec<_>>()
                .join(","),
            cfg.checksum(),
            // A requesting target selected by the debug filter traces every type, so it must not
            // be suppressed by an earlier resolution that only matched by toolchain type.
            if resolution_debug_matches(&owner.canonical_form()) {
                owner.canonical_form()
            } else {
                String::new()
            }
        ));
    // `ToolchainContextKey`: the result depends on the requested types, `exec_compatible_with`,
    // the extra execution platforms and the configuration (target platform), not on the
    // requesting target. Debug-traced resolutions are not memoized so they emit the same output.
    let memo_key =
        (!wanted).then(|| toolchain_context_key(types, exec_compatible_with, extra_exec_platforms));
    if let Some(key) = &memo_key {
        if let Some(hit) = acfg.cached_toolchain_resolution(key, cfg) {
            return Ok(hit);
        }
    }
    let resolved = resolve_toolchains_lazy_impl(
        owner,
        types,
        exec_compatible_with,
        cfg,
        extra_exec_platforms,
        resolver,
        acfg,
        wanted,
        trace,
    )?;
    if let Some(key) = memo_key {
        acfg.cache_toolchain_resolution(key, cfg, resolved.clone());
    }
    if trace {
        let target = target_platform(cfg, resolver, acfg)?.expect("platform");
        let selected = resolved
            .toolchains
            .iter()
            .filter_map(|(ty, tc)| {
                tc.as_ref()
                    .map(|tc| format!("type {ty} -> toolchain {}", tc.canonical_form()))
            })
            .collect::<Vec<_>>()
            .join(", ");
        resolution_debug_emit(format!(
            "ToolchainResolution: Target platform {}: Selected execution platform {}, {selected}",
            platform_label(&target).canonical_form(),
            platform_label(&resolved.execution_platform).canonical_form()
        ));
    }
    Ok(resolved)
}

#[allow(clippy::too_many_arguments)]
fn resolve_toolchains_lazy_impl(
    owner: &Label,
    types: &[ToolchainTypeRequest],
    exec_compatible_with: &[Label],
    cfg: &BuildConfigurationKey,
    extra_exec_platforms: &[Label],
    resolver: &Arc<dyn DepResolver>,
    acfg: &crate::AnalysisConfig,
    wanted: bool,
    trace: bool,
) -> Result<ResolvedToolchains, String> {
    let target = target_platform(cfg, resolver, acfg)?.expect("platform");
    let plat_core_cfg = BuildConfigurationKey::target(&cfg.cpu, "fastbuild").to_core_only();
    let mut exec_platforms: Vec<Arc<ConfiguredTarget>> = Vec::new();
    for l in extra_exec_platforms {
        let ep = resolver.configured_target(l, &plat_core_cfg)?;
        if !ep.providers.contains_key("PlatformInfo") {
            return Err(format!(
                "Target {} was referenced as a platform, but does not provide PlatformInfo",
                l.canonical_form()
            ));
        }
        if platform_settings_match(&ep, cfg, resolver)? {
            exec_platforms.push(ep);
        }
    }
    let host = configured_host_platform(cfg, resolver, acfg)?;
    if !exec_platforms
        .iter()
        .any(|ep| platform_label(ep) == platform_label(&host))
    {
        exec_platforms.push(host);
    }

    let ecw: Vec<Arc<ConfiguredTarget>> = exec_compatible_with
        .iter()
        .map(|l| {
            let ct = resolver.configured_target(l, cfg)?;
            if !ct.providers.contains_key("ConstraintValueInfo") {
                return Err(format!(
                    "Target {} was referenced as a constraint_value, but does not provide ConstraintValueInfo",
                    l.canonical_form()
                ));
            }
            Ok(ct)
        })
        .collect::<Result<_, _>>()?;

    if wanted {
        // `PlatformKeys.filterPlatform`: execution platforms removed by `exec_compatible_with`
        // (also for requests that name no toolchain types).
        for ep in exec_platforms.iter().filter(|_| trace) {
            for cv in &ecw {
                if !platform_has_value(ep, cv) {
                    resolution_debug_emit(format!(
                        "ToolchainResolution: Removed execution platform {} from available execution platforms, it is missing constraint {}",
                        platform_label(ep).canonical_form(),
                        cv.label.canonical_form()
                    ));
                }
            }
        }
    }

    if types.is_empty() {
        for ep in &exec_platforms {
            if platform_allows_toolchain(ep, None) && satisfies(ep, &ecw) {
                return Ok(ResolvedToolchains {
                    execution_platform: ep.clone(),
                    toolchains: BTreeMap::new(),
                });
            }
        }
        return Err(format!(
            "While resolving toolchains for target {}: No execution platforms are compatible with the target's exec_compatible_with constraints",
            owner.canonical_form()
        ));
    }

    // `RegisteredToolchainsFunction`: once any toolchain type is requested, every registered
    // toolchain pattern (`--extra_toolchains`, the main module's and every dependency's
    // `register_toolchains`) is expanded and its packages are loaded, whether or not the requested
    // types are provided by an earlier pattern. A pattern that cannot be loaded (for example a
    // dependency registering `@go_toolchains//:all` whose BUILD file fails) therefore fails
    // resolution for every target that needs a toolchain, as in Bazel. Expansions are memoized.
    let has_exclusions = acfg.toolchain_patterns.iter().any(|p| p.starts_with('-'));
    let _ctx = zel_util::phase_timing::context(|| {
        format!("toolchain patterns for {}", owner.canonical_form())
    });
    acfg.prefetch_toolchain_patterns();
    for pat in &acfg.toolchain_patterns {
        if !pat.starts_with('-') {
            acfg.expand_toolchain_pattern(pat)?;
        }
    }

    let core_cfg = cfg.to_core_only();
    let registrations = if has_exclusions {
        acfg.all_registered_toolchains()?
    } else {
        acfg.registered_toolchains.clone()
    };
    let explicit_candidates: Vec<crate::RegisteredToolchain> = registrations
        .iter()
        .map(|l| crate::RegisteredToolchain {
            label: l.clone(),
            raw_toolchain_type: raw_toolchain_type_of(l, resolver),
        })
        .collect();

    if wanted {
        let available: Vec<Arc<ConfiguredTarget>> = exec_platforms
            .iter()
            .filter(|ep| satisfies(ep, &ecw))
            .cloned()
            .collect();
        let mut all_candidates = explicit_candidates.clone();
        if !has_exclusions {
            for pat in &acfg.toolchain_patterns {
                if let Ok(expanded) = acfg.expand_toolchain_pattern(pat) {
                    all_candidates.extend(expanded.iter().cloned());
                }
            }
        }
        let owner_selected = resolution_debug_matches(&owner.canonical_form());
        for t in types {
            if !owner_selected && !resolution_debug_matches(&t.toolchain_type.canonical_form()) {
                continue;
            }
            // `SingleToolchainResolutionFunction` is memoized per type, target platform,
            // available execution platforms and whether the requesting target is a debug target
            // (`SingleToolchainResolutionKey.debugTarget`), so a type is traced once however it is
            // requested.
            let single_key = format!(
                "single|{owner_selected}|{}|{}|{}|{}",
                t.toolchain_type.canonical_form(),
                platform_label(&target).canonical_form(),
                available
                    .iter()
                    .map(|p| platform_label(p).canonical_form())
                    .collect::<Vec<_>>()
                    .join(","),
                cfg.checksum()
            );
            if !resolution_debug_first(single_key) {
                continue;
            }
            // Tracing is best-effort: a candidate that fails to analyze must not fail a build
            // that succeeds without `--toolchain_resolution_debug`.
            let _ = trace_single_resolution(
                &t.toolchain_type,
                &target,
                &available,
                &all_candidates,
                cfg,
                &core_cfg,
                resolver,
                acfg,
            );
        }
    }

    let has_optional = types.iter().any(|t| !t.mandatory);
    let mut best: Option<(usize, ResolvedToolchains)> = None;
    let mut missing_for_all: Vec<Label> = Vec::new();
    for ep in &exec_platforms {
        if !satisfies(ep, &ecw) {
            continue;
        }
        let mut chosen: BTreeMap<String, Option<Label>> = BTreeMap::new();
        let mut missing: Vec<Label> = Vec::new();
        for t in types {
            if !platform_allows_toolchain(ep, Some(&t.toolchain_type)) {
                if t.mandatory {
                    missing.push(t.toolchain_type.clone());
                }
                chosen.insert(t.toolchain_type.canonical_form(), None);
                continue;
            }
            let mut found: Option<Label> = None;
            let mut seen = std::collections::HashSet::new();
            for tc in &explicit_candidates {
                if !seen.insert(tc.label.clone()) {
                    continue;
                }
                if let Some(imp) = check_toolchain_candidate(
                    tc,
                    &t.toolchain_type,
                    ep,
                    &target,
                    cfg,
                    &core_cfg,
                    resolver,
                    acfg,
                )? {
                    found = Some(imp);
                    break;
                }
            }
            if found.is_none() && !has_exclusions {
                for pat in &acfg.toolchain_patterns {
                    let expanded = acfg.expand_toolchain_pattern(pat)?;
                    for tc in &expanded {
                        if !seen.insert(tc.label.clone()) {
                            continue;
                        }
                        if let Some(imp) = check_toolchain_candidate(
                            tc,
                            &t.toolchain_type,
                            ep,
                            &target,
                            cfg,
                            &core_cfg,
                            resolver,
                            acfg,
                        )? {
                            found = Some(imp);
                            break;
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
            }
            if found.is_none() && t.mandatory {
                missing.push(t.toolchain_type.clone());
            }
            chosen.insert(t.toolchain_type.canonical_form(), found);
        }
        if missing.is_empty() {
            let resolved_count = chosen.values().filter(|v| v.is_some()).count();
            let cand = ResolvedToolchains {
                execution_platform: ep.clone(),
                toolchains: chosen,
            };
            if !has_optional || resolved_count == types.len() {
                return Ok(cand);
            }
            if best.as_ref().is_none_or(|(c, _)| resolved_count > *c) {
                best = Some((resolved_count, cand));
            }
        } else if missing_for_all.is_empty() {
            missing_for_all = missing;
        }
    }
    if let Some((_, win)) = best {
        return Ok(win);
    }
    if missing_for_all.is_empty() {
        return Err(format!(
            "While resolving toolchains for target {}: No execution platforms are compatible with the target's exec_compatible_with constraints",
            owner.canonical_form()
        ));
    }
    let tp_label = match target.providers.get("PlatformInfo") {
        Some(Value::ProviderInstance { fields, .. }) => match fields.get("label") {
            Some(Value::Label(l)) => l.canonical_form(),
            _ => String::new(),
        },
        _ => String::new(),
    };
    let mut missing_descriptions = toolchain_type_errors(&missing_for_all, &core_cfg, resolver)?;
    if toolchain_debug_enabled() {
        let log = TOOLCHAIN_DEBUG_LOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = write!(
            missing_descriptions,
            "\nZEL_TOOLCHAIN_DEBUG ({} entries):\n{}",
            log.len(),
            log.join("\n")
        );
    }
    Err(format!(
        "While resolving toolchains for target {}: No matching toolchains found for target platform {}:\n{}\nTo debug, rerun with --toolchain_resolution_debug='{}'\n",
        owner.canonical_form(),
        tp_label,
        missing_descriptions,
        missing_for_all.iter().map(zel_cmdline::Label::canonical_form).collect::<Vec<_>>().join("|")
    ))
}

fn toolchain_type_errors(
    missing: &[Label],
    cfg: &BuildConfigurationKey,
    resolver: &Arc<dyn DepResolver>,
) -> Result<String, String> {
    let mut messages = Vec::new();
    for label in missing {
        let target = resolver.configured_target(label, cfg)?;
        let mut description = format!("  {}", label.canonical_form());
        if let Some(Value::ProviderInstance { fields, .. }) =
            target.providers.get("ToolchainTypeInfo")
        {
            if let Some(Value::String(message)) = fields.get("no_match_error") {
                if !message.is_empty() {
                    description.push_str(": ");
                    description.push_str(message);
                }
            }
        }
        messages.push(description);
    }
    Ok(messages.join("\n"))
}

/// Resolves toolchains for a target: picks the first execution platform (extra execution
/// platforms in order, then the host platform) that satisfies `exec_compatible_with` and has a
/// matching registered toolchain for every mandatory type.
#[allow(clippy::too_many_arguments)]
pub fn resolve_toolchains(
    owner: &Label,
    types: &[ToolchainTypeRequest],
    exec_compatible_with: &[Label],
    cfg: &BuildConfigurationKey,
    registered_toolchains: &[Label],
    extra_exec_platforms: &[Label],
    resolver: &Arc<dyn DepResolver>,
    acfg: &crate::AnalysisConfig,
) -> Result<ResolvedToolchains, String> {
    let target = target_platform(cfg, resolver, acfg)?.expect("platform");
    let plat_core_cfg = BuildConfigurationKey::target(&cfg.cpu, "fastbuild").to_core_only();
    let mut exec_platforms: Vec<Arc<ConfiguredTarget>> = Vec::new();
    for l in extra_exec_platforms {
        let ep = resolver.configured_target(l, &plat_core_cfg)?;
        if !ep.providers.contains_key("PlatformInfo") {
            return Err(format!(
                "Target {} was referenced as a platform, but does not provide PlatformInfo",
                l.canonical_form()
            ));
        }
        if platform_settings_match(&ep, cfg, resolver)? {
            exec_platforms.push(ep);
        }
    }
    let host = configured_host_platform(cfg, resolver, acfg)?;
    if !exec_platforms
        .iter()
        .any(|ep| platform_label(ep) == platform_label(&host))
    {
        exec_platforms.push(host);
    }

    let core_cfg = cfg.to_core_only();
    let candidates: Vec<crate::RegisteredToolchain> = registered_toolchains
        .iter()
        .map(|l| crate::RegisteredToolchain {
            label: l.clone(),
            raw_toolchain_type: raw_toolchain_type_of(l, resolver),
        })
        .collect();
    let ecw: Vec<Arc<ConfiguredTarget>> = exec_compatible_with
        .iter()
        .map(|l| {
            let ct = resolver.configured_target(l, cfg)?;
            if !ct.providers.contains_key("ConstraintValueInfo") {
                return Err(format!(
                    "Target {} was referenced as a constraint_value, but does not provide ConstraintValueInfo",
                    l.canonical_form()
                ));
            }
            Ok(ct)
        })
        .collect::<Result<_, _>>()?;

    let has_optional = types.iter().any(|t| !t.mandatory);
    let mut best: Option<(usize, ResolvedToolchains)> = None;
    let mut missing_for_all: Vec<Label> = Vec::new();
    'platform: for ep in &exec_platforms {
        if !satisfies(ep, &ecw) || (types.is_empty() && !platform_allows_toolchain(ep, None)) {
            continue;
        }
        let mut chosen: BTreeMap<String, Option<Label>> = BTreeMap::new();
        let mut missing: Vec<Label> = Vec::new();
        for t in types {
            if !platform_allows_toolchain(ep, Some(&t.toolchain_type)) {
                if t.mandatory {
                    missing.push(t.toolchain_type.clone());
                }
                chosen.insert(t.toolchain_type.canonical_form(), None);
                continue;
            }
            let mut found: Option<Label> = None;
            for tc in &candidates {
                if let Some(imp) = check_toolchain_candidate(
                    tc,
                    &t.toolchain_type,
                    ep,
                    &target,
                    cfg,
                    &core_cfg,
                    resolver,
                    acfg,
                )? {
                    found = Some(imp);
                    break;
                }
            }
            if found.is_none() && t.mandatory {
                missing.push(t.toolchain_type.clone());
            }
            chosen.insert(t.toolchain_type.canonical_form(), found);
        }
        if missing.is_empty() {
            let resolved_count = chosen.values().filter(|v| v.is_some()).count();
            let cand = ResolvedToolchains {
                execution_platform: ep.clone(),
                toolchains: chosen,
            };
            if !has_optional || resolved_count == types.len() {
                return Ok(cand);
            }
            if best.as_ref().is_none_or(|(c, _)| resolved_count > *c) {
                best = Some((resolved_count, cand));
            }
        } else if missing_for_all.is_empty() {
            missing_for_all = missing;
        }
        continue 'platform;
    }
    if let Some((_, win)) = best {
        return Ok(win);
    }
    if missing_for_all.is_empty() {
        return Err(format!(
            "While resolving toolchains for target {}: No execution platforms are compatible with the target's exec_compatible_with constraints",
            owner.canonical_form()
        ));
    }
    let tp_label = match target.providers.get("PlatformInfo") {
        Some(Value::ProviderInstance { fields, .. }) => match fields.get("label") {
            Some(Value::Label(l)) => l.canonical_form(),
            _ => String::new(),
        },
        _ => String::new(),
    };
    let mut missing_descriptions = toolchain_type_errors(&missing_for_all, &core_cfg, resolver)?;
    if toolchain_debug_enabled() {
        let log = TOOLCHAIN_DEBUG_LOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = write!(
            missing_descriptions,
            "\nZEL_TOOLCHAIN_DEBUG ({} entries):\n{}",
            log.len(),
            log.join("\n")
        );
    }
    Err(format!(
        "While resolving toolchains for target {}: No matching toolchains found for target platform {}:\n{}\nTo debug, rerun with --toolchain_resolution_debug='{}'\n",
        owner.canonical_form(),
        tp_label,
        missing_descriptions,
        missing_for_all.iter().map(zel_cmdline::Label::canonical_form).collect::<Vec<_>>().join("|")
    ))
}
