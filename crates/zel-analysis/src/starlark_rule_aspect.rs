// Aspects (`aspect()`): application of a Starlark-defined aspect to a configured target with
// propagation along `attr_aspects`, `required_providers` filtering, `requires`, aspect
// attributes/parameters, `ctx.rule` and the merging of aspect providers/actions into the
// target. Textually included from `starlark_rule.rs` (shares its private helpers).
//
// Mirrors `AspectContext`, `AspectResolutionHelpers`, `ConfiguredAspect`, `MergedConfiguredTarget`.

fn validate_aspect_allowed_value(
    attr: &Attribute,
    v: &AttrValue,
    aspect: Option<&str>,
) -> Result<(), String> {
    let Some(allowed) = &attr.allowed_values else {
        return Ok(());
    };
    let rendered = match v {
        AttrValue::Str(s) => s.clone(),
        AttrValue::Int(n) => n.to_string(),
        AttrValue::BigInt(n) => n.to_string(),
        AttrValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        _ => return Ok(()),
    };
    if !allowed.contains(&rendered) {
        // `StarlarkDefinedAspect.extractTopLevelParameters` prefixes the aspect name.
        let prefix = aspect.map(|a| format!("{a}: ")).unwrap_or_default();
        return Err(format!(
            "{prefix}invalid value in '{}' attribute: has to be one of {} instead of '{rendered}'",
            attr.name,
            allowed
                .iter()
                .map(|a| format!("'{a}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(())
}

/// Converts a `--aspects_parameters` style string into the value of attribute `attr` of the
/// top-level aspect `aspect` (`StarlarkDefinedAspect.extractTopLevelParameters`).
fn aspect_param_value(aspect: &str, attr: &Attribute, raw: &str) -> Result<AttrValue, String> {
    let bad = || {
        format!(
            "{aspect}: expected value of type '{}' for attribute '{}' but got '{raw}'",
            match attr.ty {
                AttrType::Int => "int",
                AttrType::Bool => "bool",
                _ => attr.ty.name(),
            },
            attr.name,
        )
    };
    let v = match attr.ty {
        AttrType::String => AttrValue::Str(raw.to_string()),
        AttrType::Int => {
            let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
            if digits.len() > 1
                && digits.starts_with('0')
                && !matches!(digits.as_bytes()[1], b'x' | b'X' | b'o' | b'O' | b'b' | b'B')
            {
                return Err(bad());
            }
            if raw.trim() != raw || raw.contains('_') {
                return Err(bad());
            }
            let n = BigInt::from_str_auto(raw).map_err(|_| bad())?;
            match n.to_i64() {
                Some(i) => AttrValue::Int(i),
                None => AttrValue::BigInt(n),
            }
        }
        AttrType::Bool => AttrValue::Bool(parse_bazel_bool(raw).ok_or_else(bad)?),
        _ => return Err(bad()),
    };
    validate_aspect_allowed_value(attr, &v, Some(aspect))?;
    Ok(v)
}

fn target_matches_required_providers(ct: &ConfiguredTarget, groups: &[Vec<String>]) -> bool {
    groups.is_empty()
        || groups.iter().any(|g| {
            g.iter().all(|k| ct.providers.contains_key(&zel_packages::provider::resolve_provider_ref(k)))
        })
}

/// Providers a Starlark rule class advertises through `rule(provides = ...)`; `None` for native
/// rule classes, whose advertised providers are not tracked (their actual providers are used).
/// Bazel's `RequiredProviders.isSatisfiedBy` checks an aspect's `required_providers` against the
/// *advertised* providers of the target's rule class, so a rule that returns a provider without
/// advertising it does not get the aspect.
fn starlark_advertised_providers(rc: &zel_packages::RuleClass) -> Option<Vec<String>> {
    let spec = rc.starlark.as_ref()?;
    let provides = spec.kwargs.get("provides");
    Some(
        provides
            .and_then(|p| zel_starlark::eval::builtins::value_to_sequence(p).ok())
            .unwrap_or_default()
            .iter()
            .filter_map(zel_packages::provider::provider_key_of)
            .collect(),
    )
}

fn advertised_matches_required_providers(advertised: &[String], groups: &[Vec<String>]) -> bool {
    groups.is_empty()
        || groups.iter().any(|g| {
            g.iter()
                .all(|k| advertised.contains(&zel_packages::provider::resolve_provider_ref(k)))
        })
}

use zel_packages::aspect::{aspect_requires_other, aspect_sees_aspect};

fn is_aspect_required_by_any(
    candidate_id: usize,
    selected: &[(Value, Arc<zel_packages::aspect::AspectDef>)],
) -> bool {
    selected.iter().any(|(_, d)| aspect_requires_other(d, candidate_id))
}

/// Flattens `aspect_v` and its `requires` DAG into bottom-up order, checking for cycles
/// (`AspectCollection.create` / `InconsistentAspectOrderException`).
fn collect_aspect_path(
    aspect_v: &Value,
    visiting: &mut Vec<usize>,
    visited: &mut Vec<usize>,
    out: &mut Vec<(Value, Arc<zel_packages::aspect::AspectDef>)>,
) -> Result<(), String> {
    let def = zel_packages::aspect::aspect_of(aspect_v)
        .ok_or_else(|| format!("expected an aspect, got value of type '{}'", aspect_v.type_name()))?;
    if visiting.contains(&def.id) {
        return Err(format!(
            "Aspect {} has a cycle in its 'requires' dependencies",
            def.display_id()
        ));
    }
    if visited.contains(&def.id) {
        if let Some(position) = out.iter().position(|(_, previous)| previous.id == def.id) {
            for (_, previous) in &out[position + 1..] {
                if aspect_sees_aspect(&def, previous) {
                    return Err(format!("Aspect {} is applied twice, both before and after aspect {}", def.display_id(), previous.display_id()));
                }
            }
        }
        return Ok(());
    }
    visiting.push(def.id);
    for r in &def.requires {
        collect_aspect_path(r, visiting, visited, out)?;
    }
    visiting.pop();
    visited.push(def.id);
    out.push((aspect_v.clone(), def));
    Ok(())
}

/// Builds the `propagation_ctx` struct passed to `propagation_predicate`, `attr_aspects`, and
/// `toolchains_aspects` functions (`StarlarkAspectPropagationContextApi`).
fn build_propagation_ctx(
    def: &zel_packages::aspect::AspectDef,
    rule: &RuleInstance,
    rc: &zel_packages::RuleClass,
    label: &Label,
    params: &BTreeMap<String, AttrValue>,
) -> Value {
    let mut aspect_attr_fields = BTreeMap::new();
    for a in &def.attrs {
        if a.name.starts_with('_') {
            continue;
        }
        if let Some(v) = params.get(&a.name).or(a.default.as_ref()) {
            aspect_attr_fields.insert(a.name.clone(), v.to_value());
        }
    }
    let mut rule_attr_fields = BTreeMap::new();
    for (k, attr_def) in &rc.attrs {
        if k.starts_with('$') {
            continue;
        }
        let val = rule
            .attr_or_default(k)
            .map(|av| av.to_value())
            .unwrap_or(Value::None);
        let is_tool = attr_def
            .tool_dep
            .unwrap_or(attr_def.cfg_exec || attr_def.cfg_exec_group.is_some());
        rule_attr_fields.insert(
            k.clone(),
            mk_struct(vec![("value", val), ("is_tool", Value::Bool(is_tool))]),
        );
    }
    let file_label = rc
        .starlark
        .as_ref()
        .and_then(|sp| Label::parse_canonical(&sp.defined_in).ok())
        .map(Value::Label)
        .unwrap_or(Value::None);
    let qualified_kind = mk_struct(vec![
        ("file_label", file_label),
        ("rule_name", Value::String(rule.rule_class.clone())),
    ]);
    let rule_v = mk_struct(vec![
        ("label", Value::Label(label.clone())),
        (
            "attr",
            Value::Struct(Arc::new(StructValue::new(rule_attr_fields))),
        ),
        ("qualified_kind", qualified_kind),
    ]);
    mk_struct(vec![
        (
            "attr",
            Value::Struct(Arc::new(StructValue::new(aspect_attr_fields))),
        ),
        ("rule", rule_v),
    ])
}

fn propagation_eval_context(
    def: &zel_packages::aspect::AspectDef,
    inputs: &AnalysisInputs,
) -> Result<EvalContext, String> {
    let mut ectx = EvalContext::default();
    ectx.semantics.experimental_sibling_repository_layout = inputs.sibling_repository_layout;
    ectx.thread.semantics.experimental_sibling_repository_layout = inputs.sibling_repository_layout;
    let deprecated_label_apis = inputs.resolver.package_loader()
        .map(|loader| loader.config().incompatible_enable_deprecated_label_apis)
        .unwrap_or(true);
    ectx.semantics.incompatible_enable_deprecated_label_apis = deprecated_label_apis;
    ectx.thread.semantics.incompatible_enable_deprecated_label_apis = deprecated_label_apis;
    let owner = Label::parse_canonical(&def.defined_in.lock().unwrap())
        .map_err(|e| e.to_string())?.package_identifier().clone();
    let resolver = inputs.resolver.clone();
    ectx.host = Some(Arc::new(move |ctx, name, pos, kw| {
        if name != "Label" {
            return Err(StarlarkError(format!("unknown builtin 'host:{name}'")));
        }
        let value = pos.first().or_else(|| kw.get("input")).ok_or_else(|| {
            StarlarkError("Label() missing 1 required positional argument: input".into())
        })?;
        match value {
            Value::Label(_) => Ok(value.clone()),
            Value::String(raw) => {
                let (pkg, mapping) = ctx.current_label_ctx().unwrap_or_else(|| {
                    let entries = resolver.repo_mapping_entries(owner.repository().name())
                        .into_iter().map(|(a, c)| (a, zel_cmdline::RepositoryName::create_unvalidated(c))).collect();
                    (owner.clone(), zel_cmdline::RepositoryMapping::new_ordered(entries, owner.repository().clone()))
                });
                Label::parse_with_package_context(raw, &pkg, &mapping)
                    .map(Value::Label).map_err(|e| StarlarkError(e.to_string()))
            }
            other => Err(StarlarkError(format!("Label() got {} for 'input', want string or Label", other.type_name()))),
        }
    }));
    Ok(ectx)
}

fn eval_dynamic_attr_aspects(
    def: &zel_packages::aspect::AspectDef,
    prop_ctx: &Value,
    inputs: &AnalysisInputs,
) -> Result<Option<Vec<String>>, String> {
    let Some(func) = &def.attr_aspects_fn else {
        return Ok(None);
    };
    let mut ectx = propagation_eval_context(def, inputs)?;
    let ret = ectx
        .call_value(func.clone(), vec![prop_ctx.clone()], BTreeMap::new())
        .map_err(|e| e.0)?;
    let items = sequence(&ret).ok_or_else(|| {
        format!(
            "attr_aspects function must return a list of strings, got {}",
            type_name(&ret)
        )
    })?;
    let mut out = Vec::with_capacity(items.len());
    for i in items {
        match i {
            Value::String(s) => out.push(s),
            other => {
                return Err(format!(
                    "attr_aspects function elements must be strings, got {}",
                    type_name(&other)
                ))
            }
        }
    }
    Ok(Some(out))
}

fn aspect_toolchain_types(
    def: &zel_packages::aspect::AspectDef,
    prop_ctx: &Value,
    inputs: &AnalysisInputs,
) -> Result<Vec<String>, String> {
    let values = if let Some(func) = &def.toolchains_aspects_fn {
        let mut ctx = propagation_eval_context(def, inputs)?;
        let result = ctx.call_value(func.clone(), vec![prop_ctx.clone()], BTreeMap::new())
            .map_err(|e| e.0)?;
        sequence(&result).ok_or_else(|| format!(
            "toolchains_aspects function must return a list of labels, got {}",
            type_name(&result)
        ))?
    } else {
        def.toolchains_aspects.clone()
    };
    if values.is_empty() {
        return Ok(Vec::new());
    }
    let owner = Label::parse_canonical(&def.defined_in.lock().unwrap()).map_err(|e| e.to_string())?;
    let loader = inputs.resolver.package_loader();
    let mapping = loader.as_ref()
        .map(|loader| loader.config().lookup.resolver.mapping(owner.package_identifier().repository()))
        .unwrap_or_else(zel_cmdline::RepositoryMapping::always_fallback);
    values.iter().enumerate().map(|(index, value)| {
        match value {
            Value::Label(label) => Ok(label.canonical_form()),
            Value::String(_) if def.toolchains_aspects_fn.is_some() => Err(format!(
                "at index {index} of toolchains_aspects, got element of type string, want Label"
            )),
            Value::String(raw) if raw == "*" => Ok(raw.clone()),
            Value::String(raw) => Label::parse_with_package_context(raw, owner.package_identifier(), &mapping)
                .map(|label| label.canonical_form()).map_err(|e| e.to_string()),
            other => Err(format!("toolchains_aspects elements must be labels or strings, got {}", type_name(other))),
        }
    }).collect()
}

/// `AspectResolutionHelpers.collectPropagatingAspects`: walks `aspects_path` backwards
/// (top-down), skipping aspects that own `attr_name`, keeping aspects whose `attr_aspects` match
/// OR that are required by an already-selected aspect, then reverses back to path order.
fn collect_propagating_aspects(
    aspects_path: &[(Value, Arc<zel_packages::aspect::AspectDef>)],
    attr_name: &str,
    dynamic_attrs: &std::collections::HashMap<usize, Vec<String>>,
) -> Vec<(Value, Arc<zel_packages::aspect::AspectDef>)> {
    let mut selected: Vec<(Value, Arc<zel_packages::aspect::AspectDef>)> = Vec::new();
    // `aspect_hints` targets are only read by aspects; aspects never propagate along them.
    if attr_name == "aspect_hints" {
        return selected;
    }
    for (v, def) in aspects_path.iter().rev() {
        // Do not propagate over an attribute owned by the aspect itself.
        if def.attrs.iter().any(|a| aspect_attr_matches(&a.name, attr_name)) {
            continue;
        }
        let attrs_list = dynamic_attrs.get(&def.id).unwrap_or(&def.attr_aspects);
        let matches_attr = attrs_list.iter().any(|a| aspect_attr_matches(a, attr_name));
        if matches_attr || is_aspect_required_by_any(def.id, &selected) {
            selected.push((v.clone(), def.clone()));
        }
    }
    selected.reverse();
    selected
}

fn aspect_attr_matches(aspect_attr: &str, attr_name: &str) -> bool {
    aspect_attr == "*"
        || aspect_attr == attr_name
        || aspect_attr.strip_prefix('_').is_some_and(|suffix| {
            attr_name.strip_prefix(['$', ':']) == Some(suffix)
        })
}

/// Applies the aspect `aspect_v` (and, recursively along `attr_aspects`, to the dependencies of
/// `ct`).
pub fn apply_aspect(
    inputs: &AnalysisInputs,
    ct: Arc<ConfiguredTarget>,
    aspect_v: &Value,
) -> Result<Arc<ConfiguredTarget>, String> {
    apply_aspect_with_params(inputs, ct, aspect_v, &BTreeMap::new())
}

/// Like [`apply_aspect`] with explicit aspect `params` (`--aspects_parameters`).
pub fn apply_aspect_with_params(
    inputs: &AnalysisInputs,
    ct: Arc<ConfiguredTarget>,
    aspect_v: &Value,
    params: &BTreeMap<String, AttrValue>,
) -> Result<Arc<ConfiguredTarget>, String> {
    let mut path = Vec::new();
    collect_aspect_path(aspect_v, &mut Vec::new(), &mut Vec::new(), &mut path)?;
    apply_aspect_path(inputs, ct, &path, params)
}

fn apply_aspect_path(
    inputs: &AnalysisInputs,
    base_ct: Arc<ConfiguredTarget>,
    path: &[(Value, Arc<zel_packages::aspect::AspectDef>)],
    params: &BTreeMap<String, AttrValue>,
) -> Result<Arc<ConfiguredTarget>, String> {
    if path.is_empty() || base_ct.providers.contains_key("AnalysisFailureInfo") {
        return Ok(base_ct);
    }
    // `AspectFunction.createAliasAspect`: an aspect applied to an alias is computed on the aliased
    // target (so `ctx.label`, the generated files and the actions belong to the real target) and
    // its providers are then forwarded to the alias (`ConfiguredAspect.forAlias`; the aspect's
    // actions stay with the real target).
    if let Some(actual) = base_ct.get_actual_no_follow().filter(|_| base_ct.is_alias()) {
        // `actual` already carries the aspects applied before (the alias keeps the decorated
        // target), so aspects chain on top of each other.
        let mut inner = (**actual).clone();
        inner.aspect_path = base_ct.aspect_path.clone();
        let inner = Arc::new(inner);
        let decorated = apply_aspect_path(inputs, inner.clone(), path, params)?;
        let mut out = (*base_ct).clone();
        // Lookups through the alias (`target[Provider]`) read the aliased target, which now has the
        // aspect's providers merged in.
        out.actual = Some(decorated.clone());
        out.aspect_path = decorated.aspect_path.clone();
        out.aspect_name = decorated.aspect_name.clone();
        for (key, value) in &decorated.providers {
            if inner.providers.get(key) == Some(value) {
                continue;
            }
            if key == "OutputGroupInfo" {
                let fields = decorated
                    .output_groups
                    .groups
                    .iter()
                    .filter_map(|(name, files)| {
                        let original = inner.output_groups.groups.get(name);
                        let added: Vec<_> = files
                            .iter()
                            .filter(|file| !original.is_some_and(|existing| existing.contains(file)))
                            .cloned()
                            .collect();
                        (!added.is_empty()).then(|| (name.clone(), files_depset(&added)))
                    })
                    .collect();
                merge_output_groups(
                    &mut out,
                    &Value::ProviderInstance { provider_name: "OutputGroupInfo".into(), fields },
                )?;
            } else if key == "InstrumentedFilesInfo" {
                merge_instrumented_files(&mut out, value)?;
            } else if key == "DefaultInfo" {
                merge_default_info(&mut out, &added_default_info(&inner, &decorated))?;
            } else {
                out.providers.insert(key.clone(), value.clone());
            }
        }
        return Ok(Arc::new(out));
    }
    let mut seen = base_ct.aspect_path.clone();
    // Entries that were on the target before this call; the rest are this call's own path.
    let inherited_aspects = seen.len();
    let mut unique = Vec::new();
    for (value, def) in path {
        let descriptor_params: BTreeMap<_, _> = def.attrs.iter()
            .filter(|a| !a.name.starts_with('_'))
            .filter_map(|a| params.get(&a.name).or(a.default.as_ref()).map(|v| (a.name.clone(), v.clone())))
            .collect();
        if let Some(position) = seen.iter().position(|(id, p)| *id == def.id && *p == descriptor_params) {
            for (id, _) in &seen[position + 1..] {
                let previous = zel_packages::aspect::aspect_of(&Value::Host("aspect".into(), id.to_string()))
                    .ok_or_else(|| format!("unknown aspect {id}"))?;
                if aspect_sees_aspect(def, &previous) {
                    return Err(format!(
                        "Aspect {} is applied twice, both before and after aspect {} (when propagating to {})",
                        def.display_id(), previous.display_id(), base_ct.label.canonical_form()
                    ));
                }
            }
        } else {
            seen.push((def.id, descriptor_params));
            unique.push((value.clone(), def.clone()));
        }
    }
    let mut with_path = (*base_ct).clone();
    with_path.aspect_path = seen;
    let base_ct = Arc::new(with_path);
    // The aspects already applied to this target (e.g. by the rule's own attribute aspects) are
    // dropped from `unique`, but they still have to travel with the aspects that require them
    // when those propagate to the dependencies.
    let full_path = path;
    let path = unique.as_slice();
    if path.is_empty() {
        return Ok(base_ct);
    }
    let resolver = inputs.resolver.clone();
    let Some(rule) = resolver.rule_instance(base_ct.actual_target_label())? else {
        if let Some(label) = resolver.generating_rule(base_ct.actual_target_label())? {
            let mut selected = Vec::new();
            for (v, def) in path.iter().rev() {
                if def.apply_to_generating_rules || is_aspect_required_by_any(def.id, &selected) {
                    selected.push((v.clone(), def.clone()));
                }
            }
            selected.reverse();
            if !selected.is_empty() {
                let gen = resolver.configured_target(&label, &base_ct.configuration)?;
                let decorated = apply_aspect_path(inputs, gen.clone(), &selected, params)?;
                let mut out = (*base_ct).clone();
                for (key, value) in &decorated.providers {
                    if gen.providers.get(key) == Some(value) {
                        continue;
                    }
                    if key == "OutputGroupInfo" {
                        let fields = decorated.output_groups.groups.iter().filter_map(|(name, files)| {
                            let original = gen.output_groups.groups.get(name);
                            let added: Vec<_> = files.iter().filter(|file| {
                                !original.is_some_and(|existing| existing.contains(file))
                            }).cloned().collect();
                            (!added.is_empty()).then(|| (name.clone(), files_depset(&added)))
                        }).collect();
                        merge_output_groups(&mut out, &Value::ProviderInstance {
                            provider_name: "OutputGroupInfo".into(),
                            fields,
                        })?;
                    } else if key == "InstrumentedFilesInfo" {
                        merge_instrumented_files(&mut out, value)?;
                    } else if key == "DefaultInfo" {
                        merge_default_info(&mut out, &added_default_info(&gen, &decorated))?;
                    } else if out.providers.insert(key.clone(), value.clone()).is_some() {
                        return Err(format!("Provider '{key}' provided by the aspect is already provided by the output file"));
                    }
                }
                if decorated.actions.len() > gen.actions.len() {
                    out.actions.extend_from_slice(&decorated.actions[gen.actions.len()..]);
                }
                if decorated.typed_actions.len() > gen.typed_actions.len() {
                    out.typed_actions.extend_from_slice(&decorated.typed_actions[gen.typed_actions.len()..]);
                }
                out.aspect_name = decorated.aspect_name.clone();
                return Ok(Arc::new(out));
            }
        }
        return Ok(base_ct);
    };
    let Some(rc) = rule.extra.rule_class.clone() else {
        return Ok(base_ct);
    };

    // `AspectResolutionHelpers.computeAspectCollection`: filter top-down so an aspect required
    // by an already-kept outer aspect is retained if its own dependencies are present.
    let advertised = starlark_advertised_providers(&rc);
    let mut kept: Vec<(Value, Arc<zel_packages::aspect::AspectDef>)> = Vec::new();
    for (v, def) in path.iter().rev() {
        let satisfied = match &advertised {
            Some(adv) => advertised_matches_required_providers(adv, &def.required_providers),
            None => target_matches_required_providers(&base_ct, &def.required_providers),
        };
        if satisfied
            || is_aspect_required_by_any(def.id, &kept)
        {
            kept.push((v.clone(), def.clone()));
        }
    }
    kept.reverse();
    if kept.is_empty() {
        return Ok(base_ct);
    }

    let mut current_ct = base_ct.clone();
    let is_alias = base_ct.is_alias();

    for idx in 0..kept.len() {
        let (_, ref def) = kept[idx];
        // Re-check required target providers against providers accumulated so far.
        if !target_matches_required_providers(&current_ct, &def.required_providers) {
            continue;
        }
        let prop_ctx = build_propagation_ctx(def, &rule, &rc, current_ct.actual_target_label(), params);
        if let Some(pred) = &def.propagation_predicate {
            let mut pctx = propagation_eval_context(def, inputs)?;
            let keep = pctx
                .call_value(pred.clone(), vec![prop_ctx], BTreeMap::new())
                .map_err(|e| e.0)?;
            match keep {
                Value::Bool(false) => continue,
                Value::Bool(true) => {}
                other => {
                    return Err(format!(
                        "propagation_predicate must return a bool, got {}",
                        type_name(&other)
                    ))
                }
            }
        }

        let applied_so_far = &kept[..=idx];
        // What propagates to the dependencies: the aspects applied here, plus the ones that were
        // already applied to this target (so dropped from `unique`) but are required by them.
        // Aspects removed by `required_providers` stay behind.
        let path_for_hook: Vec<(Value, Arc<zel_packages::aspect::AspectDef>)> = {
            let end = full_path.iter().position(|(_, d)| d.id == def.id).map_or(full_path.len(), |p| p + 1);
            let mut selected: Vec<(Value, Arc<zel_packages::aspect::AspectDef>)> = Vec::new();
            for (v, d) in full_path[..end].iter().rev() {
                let applied_here = applied_so_far.iter().any(|(_, a)| a.id == d.id);
                let already_applied = !unique.iter().any(|(_, u)| u.id == d.id);
                if applied_here || (already_applied && is_aspect_required_by_any(d.id, &selected)) {
                    selected.push((v.clone(), d.clone()));
                }
            }
            selected.reverse();
            selected
        };
        let aspect_id = def.display_id();
        // An aspect's result must not depend on the aspects that merely come later in the path:
        // `a` (requiring `b`, requiring `c`) reaches a dependency once with `[c]`, once with
        // `[c, b]` and once with `[c, b, a]`, and `c` on that dependency is the same
        // `AspectKey` each time.
        let sig_aspect_path: Vec<_> = current_ct
            .aspect_path
            .iter()
            .enumerate()
            .filter(|(i, (id, _))| *i < inherited_aspects || applied_so_far.iter().any(|(_, d)| d.id == *id))
            .map(|(_, entry)| entry.clone())
            .collect();
        let sig_path_for_handle = sig_aspect_path.clone();
        let sig = format!(
            "{}|{}#{}|{}|{}|{}|{}|{:?}|{:?}",
            current_ct.label.canonical_form(),
            current_ct.configuration.mnemonic(),
            current_ct.configuration.short_hash(),
            applied_so_far.iter().map(|(_, d)| d.display_id()).collect::<Vec<_>>().join(","),
            current_ct.providers.keys().cloned().collect::<Vec<_>>().join(","),
            current_ct.typed_actions.len(),
            params.iter().map(|(k, v)| format!("{k}={}", v.to_value().repr())).collect::<Vec<_>>().join(";"),
            sig_aspect_path,
            path_for_hook.iter().map(|(_, d)| d.id).collect::<Vec<_>>()
        );
        if let Some(mut hit) = resolver.aspect_cache_get(&sig) {
            if hit.aspect_path != current_ct.aspect_path {
                let mut with_path = (*hit).clone();
                with_path.aspect_path = current_ct.aspect_path.clone();
                hit = Arc::new(with_path);
            }
            record_aspect_step(inputs, &current_ct, &hit, &aspect_id);
            current_ct = hit;
            continue;
        }

        struct AspectOwnerGuard<'a>(&'a dyn DepResolver);
        impl Drop for AspectOwnerGuard<'_> {
            fn drop(&mut self) {
                self.0.pop_aspect_owner();
            }
        }
        resolver.push_aspect_owner(&current_ct.label, &current_ct.configuration);
        let _aspect_owner_guard = AspectOwnerGuard(resolver.as_ref());

        let loc = rule.extra.location.clone().map(|l| format!("{l}: ")).unwrap_or_default();
        let prefix = format!(
            "{loc}in {aspect_id} aspect on {} rule {}: ",
            rc.name,
            current_ct.label.canonical_form()
        );
        let wrap = |e: String| {
            if is_contextual_error(&e) || (e.starts_with(&loc) && e.contains("aspect on")) {
                e
            } else {
                format!("{prefix}{e}")
            }
        };
        let cfg = current_ct.configuration.clone();
        let pkg_dir = current_ct.actual_target_label().package_identifier().package_fragment().clone();
        let out_root = ArtifactRoot::Bin;

        // 1. `ctx.rule`: rule attributes + base aspects' attributes (`mergeRuleAndBaseAspectsAttributes`),
        // with propagating aspects applied along matching `attr_aspects`.
        let mut dynamic_attrs_map: std::collections::HashMap<usize, Vec<String>> =
            std::collections::HashMap::new();
        for (_, d_item) in applied_so_far {
            let item_pctx = build_propagation_ctx(
                d_item,
                &rule,
                &rc,
                current_ct.actual_target_label(),
                params,
            );
            if let Some(dyn_list) =
                eval_dynamic_attr_aspects(d_item, &item_pctx, inputs)
                    .map_err(wrap)?
            {
                dynamic_attrs_map.insert(d_item.id, dyn_list);
            }
        }
        let dyn_for_retain = dynamic_attrs_map.clone();
        let hook = move |attr_name: &str, dep: Arc<ConfiguredTarget>, _c: &BuildConfigurationKey| {
            let prop = collect_propagating_aspects(&path_for_hook, attr_name, &dyn_for_retain);
            if prop.is_empty() {
                Ok(dep)
            } else {
                apply_aspect_path(inputs, dep, &prop, params)
            }
        };
        let attr_retained = |a: &Attribute| -> bool {
            !a.name.starts_with('_')
                || applied_so_far.iter().any(|(_, d)| {
                    let list = dynamic_attrs_map.get(&d.id).unwrap_or(&d.attr_aspects);
                    list.iter().any(|x| aspect_attr_matches(x, &a.name))
                })
        };
        let build_aspect_exec_inputs =
            |asp_def: &zel_packages::aspect::AspectDef| -> Result<(AnalysisInputs, BTreeSet<String>), String> {
                let mut ai = inputs.clone();
                ai.toolchains = BTreeMap::new();
                ai.toolchain_targets = BTreeMap::new();
                ai.extra_make_variables = BTreeMap::new();
                ai.exec_group_toolchains = BTreeMap::new();
                ai.exec_group_toolchain_targets = BTreeMap::new();
                ai.exec_group_platforms = BTreeMap::new();
                let mut groups: BTreeSet<String> = match &asp_def.exec_groups {
                    Some(Value::Dict(d)) => d
                        .lock()
                        .unwrap()
                        .items()
                        .into_iter()
                        .filter_map(|(k, _)| k.as_str().map(str::to_string))
                        .collect(),
                    _ => BTreeSet::new(),
                };
                if let Some(res) = resolver
                    .resolve_aspect_exec_context(&current_ct.label, asp_def, &cfg)
                    .map_err(wrap)?
                {
                    ai.exec_platform = res.exec_platform;
                    ai.toolchains = res.toolchains;
                    ai.toolchain_targets = res.toolchain_targets;
                    ai.extra_make_variables = res.extra_make_variables;
                    ai.exec_group_platforms = res.exec_group_platforms;
                    ai.exec_group_toolchains = res.exec_group_toolchains;
                    ai.exec_group_toolchain_targets = res.exec_group_toolchain_targets;
                    ai.has_exec_groups_context = true;
                    groups.extend(ai.exec_group_platforms.keys().cloned());
                    groups.extend(ai.exec_group_toolchains.keys().cloned());
                } else {
                    ai.has_exec_groups_context = false;
                }
                Ok((ai, groups))
            };

        let mut base_inputs = inputs.clone();
        base_inputs.toolchains = current_ct.toolchains.clone();
        base_inputs.toolchain_targets = current_ct.toolchain_targets.clone();
        base_inputs.extra_make_variables = current_ct.extra_make_variables.clone();
        base_inputs.exec_group_toolchains = current_ct.exec_group_toolchains.clone();
        base_inputs.exec_group_toolchain_targets = current_ct.exec_group_toolchain_targets.clone();
        base_inputs.exec_group_platforms = current_ct.exec_group_platforms.clone();
        if current_ct.exec_platform.is_some() {
            base_inputs.exec_platform = current_ct.exec_platform.clone();
            base_inputs.has_exec_groups_context = true;
        } else {
            base_inputs.has_exec_groups_context = false;
        }

        let mut toolchain_types = std::collections::HashMap::new();
        for (_, aspect_def) in applied_so_far {
            let ctx = build_propagation_ctx(aspect_def, &rule, &rc, current_ct.actual_target_label(), params);
            toolchain_types.insert(aspect_def.id, aspect_toolchain_types(aspect_def, &ctx, inputs).map_err(wrap)?);
        }
        let propagate_toolchains = |targets: &BTreeMap<String, Arc<ConfiguredTarget>>|
            -> Result<BTreeMap<String, Value>, String> {
            let mut out = BTreeMap::new();
            for (ty, target) in targets {
                let mut selected = Vec::new();
                for (value, aspect_def) in applied_so_far.iter().rev() {
                    let matches_type = targets.iter().any(|(other_type, other_target)| {
                        other_target.label == target.label
                            && other_target.configuration == target.configuration
                            && (toolchain_types[&aspect_def.id].contains(other_type)
                                || toolchain_types[&aspect_def.id].iter().any(|ty| ty == "*"))
                    });
                    if matches_type
                        || is_aspect_required_by_any(aspect_def.id, &selected)
                    {
                        selected.push((value.clone(), aspect_def.clone()));
                    }
                }
                selected.reverse();
                if selected.is_empty() {
                    continue;
                }
                let decorated = apply_aspect_path(inputs, target.clone(), &selected, params)?;
                out.insert(ty.clone(), target_value(decorated));
            }
            Ok(out)
        };
        let mut base_aspect_toolchains = base_inputs.toolchains.clone();
        base_aspect_toolchains.extend(propagate_toolchains(&base_inputs.toolchain_targets).map_err(wrap)?);
        let mut base_aspect_group_toolchains = BTreeMap::new();
        for (group, toolchains) in &base_inputs.exec_group_toolchains {
            let mut decorated = toolchains.clone();
            if let Some(targets) = base_inputs.exec_group_toolchain_targets.get(group) {
                decorated.extend(propagate_toolchains(targets).map_err(wrap)?);
            }
            base_aspect_group_toolchains.insert(group.clone(), decorated);
        }

        let mut seen_rule_attrs: BTreeSet<String> = rc.attrs.keys().cloned().collect();
        let mut only_rule_attrs = rc.attrs.clone();
        only_rule_attrs.retain(|_, a| attr_retained(a));
        let mut rule_bundle = convert_rule_attrs(
            &rule,
            &only_rule_attrs,
            &cfg,
            &base_inputs,
            &pkg_dir,
            out_root,
            &wrap,
            Some(&hook),
        )?;
        // Base aspects' attributes (first name wins; rule attributes already in `rc.attrs` win),
        // resolved against each base aspect's own execution/toolchain context.
        for (_, base_def) in &kept[..idx] {
            let mut base_asp_attrs: BTreeMap<String, Attribute> = BTreeMap::new();
            for a in &base_def.attrs {
                if seen_rule_attrs.insert(a.name.clone()) && attr_retained(a) {
                    base_asp_attrs.insert(a.name.clone(), a.clone());
                }
            }
            if base_asp_attrs.is_empty() {
                continue;
            }
            let mut brule = rule.clone();
            brule.extra.attr_values.clear();
            for a in base_asp_attrs.values() {
                if !a.name.starts_with('_') {
                    if let Some(v) = params.get(&a.name).cloned().or_else(|| a.default.clone()) {
                        brule.extra.attr_values.insert(a.name.clone(), v);
                    }
                }
            }
            let (mut base_asp_inputs, _) = build_aspect_exec_inputs(base_def)?;
            base_asp_inputs.private_attr_visibility_origin =
                Label::parse_canonical(&base_def.defined_in.lock().unwrap()).ok();
            let sub_bundle = convert_rule_attrs(
                &brule,
                &base_asp_attrs,
                &cfg,
                &base_asp_inputs,
                &pkg_dir,
                out_root,
                &wrap,
                Some(&hook),
            )?;
            for (k, v) in sub_bundle.attr_fields {
                rule_bundle.attr_fields.entry(k).or_insert(v);
            }
            for (k, v) in sub_bundle.file_fields {
                rule_bundle.file_fields.entry(k).or_insert(v);
            }
            for (k, v) in sub_bundle.files_fields {
                rule_bundle.files_fields.entry(k).or_insert(v);
            }
            for (k, v) in sub_bundle.exe_fields {
                rule_bundle.exe_fields.entry(k).or_insert(v);
            }
            for (k, v) in sub_bundle.deps_by_attr {
                rule_bundle.deps_by_attr.entry(k).or_insert(v);
            }
            rule_bundle.attr_errors.extend(sub_bundle.attr_errors);
        }

        // 2. Toolchains and `exec_groups` of the main aspect (isolated from base target's and
        // caller's toolchains), resolved before converting the aspect's own attributes so
        // `cfg = config.exec(exec_group = ...)` uses the aspect's execution platforms.
        let (mut ainputs, aspect_exec_groups) = build_aspect_exec_inputs(def)?;
        ainputs.private_attr_visibility_origin =
            Label::parse_canonical(&def.defined_in.lock().unwrap()).ok();

        // 3. The main aspect's own attributes (implicit dependencies and parameters).
        let mut aspect_attr_map: BTreeMap<String, Attribute> = BTreeMap::new();
        for a in &def.attrs {
            aspect_attr_map.insert(a.name.clone(), a.clone());
        }
        let mut arule = rule.clone();
        arule.extra.attr_values.clear();
        for a in &def.attrs {
            if a.name.starts_with('_') {
                continue;
            }
            let v = params
                .get(&a.name)
                .cloned()
                .or_else(|| a.default.clone());
            // A parameter without an explicit default (the implicit "" / 0 / false of
            // `attr.string` / `attr.int` / `attr.bool`) is required
            // (`requiredParams` in `StarlarkRuleClassFunctions.aspect`): when it is omitted and
            // the implicit value is not one of its `values`, report it as missing rather than as
            // an invalid value.
            let implicit_default = matches!(&v, Some(AttrValue::Str(s)) if s.is_empty())
                || matches!(&v, Some(AttrValue::Int(0)));
            if !params.contains_key(&a.name)
                && implicit_default
                && v.as_ref()
                    .is_some_and(|v| validate_aspect_allowed_value(a, v, None).is_err())
            {
                return Err(wrap(format!(
                    "Missing mandatory attribute '{}' for aspect '{}'.",
                    a.name,
                    def.display_id()
                )));
            }
            match v {
                Some(v) => {
                    validate_aspect_allowed_value(a, &v, None).map_err(wrap)?;
                    arule.extra.attr_values.insert(a.name.clone(), v);
                }
                None => {
                    return Err(wrap(format!(
                        "aspect parameter '{}' is mandatory but has no value",
                        a.name
                    )));
                }
            }
        }
        let aspect_bundle = convert_rule_attrs(
            &arule,
            &aspect_attr_map,
            &cfg,
            &ainputs,
            &pkg_dir,
            out_root,
            &wrap,
            None,
        )?;

        // Aspect `ctx.var` omits `--define`; `ctx.rule.var` includes `--define` and base target's toolchains.
        let mut make_vars = BTreeMap::new();
        make_vars.insert("COMPILATION_MODE".to_string(), cfg.compilation_mode.clone());
        make_vars.insert("BINDIR".to_string(), format!("bazel-out/{}/bin", cfg.mnemonic()));
        make_vars.insert("GENDIR".to_string(), format!("bazel-out/{}/{}", cfg.mnemonic(), if cfg.has_separate_genfiles_directory() { "genfiles" } else { "bin" }));
        make_vars.insert("TARGET_CPU".to_string(), ainputs.target_cpu.clone().unwrap_or_else(|| cfg.cpu.clone()));
        for (k, v) in &ainputs.extra_make_variables {
            make_vars.insert(k.clone(), v.clone());
        }
        let mut rule_make_vars = BTreeMap::new();
        rule_make_vars.insert("COMPILATION_MODE".to_string(), cfg.compilation_mode.clone());
        rule_make_vars.insert("BINDIR".to_string(), format!("bazel-out/{}/bin", cfg.mnemonic()));
        rule_make_vars.insert("GENDIR".to_string(), format!("bazel-out/{}/{}", cfg.mnemonic(), if cfg.has_separate_genfiles_directory() { "genfiles" } else { "bin" }));
        rule_make_vars.insert("TARGET_CPU".to_string(), base_inputs.target_cpu.clone().unwrap_or_else(|| cfg.cpu.clone()));
        for (k, v) in &base_inputs.extra_make_variables {
            rule_make_vars.insert(k.clone(), v.clone());
        }
        for (k, v) in &cfg.user_defines {
            rule_make_vars.insert(k.clone(), v.clone());
        }

        let rule_struct = crate::starlark_rule::mk_builtin("rule_attributes", vec![
            ("kind", Value::String(rule.rule_class.clone())),
            ("attr", rule_bundle.attr_struct()),
            ("file", Value::Struct(Arc::new(StructValue::new(rule_bundle.file_fields.clone())))),
            ("files", Value::Struct(Arc::new(StructValue::new(rule_bundle.files_fields.clone())))),
            ("executable", Value::Struct(Arc::new(StructValue::new(rule_bundle.exe_fields.clone())))),
            ("toolchains", Value::Host("rule_toolchains".into(), "0".into())),
            ("exec_groups", Value::Host("rule_exec_groups".into(), "0".into())),
            (
                "var",
                mk_dict(
                    rule_make_vars
                        .into_iter()
                        .map(|(k, v)| (Value::String(k), Value::String(v)))
                        .collect(),
                ),
            ),
        ]);
        let aspect_ids: Vec<String> = applied_so_far.iter().map(|(_, d)| d.display_id()).collect();
        let base_exec_groups: BTreeSet<String> = base_inputs
            .exec_group_platforms
            .keys()
            .chain(base_inputs.exec_group_toolchains.keys())
            .cloned()
            .collect();

        // Seed the aspect's ActionGraph with the base target's actions so conflicts against the
        // underlying rule or earlier aspects are detected.
        let mut graph = ActionGraph::new();
        for existing in &current_ct.typed_actions {
            let _ = graph.register(existing);
        }

        let st = Arc::new(CtxState {
            rule: rule.clone(),
            label: current_ct.label.clone(),
            cfg: cfg.clone(),
            inputs: ainputs,
            pkg_dir: pkg_dir.clone(),
            output_to_genfiles: false,
            exec_groups: aspect_exec_groups,
            deps: aspect_bundle.deps_by_attr.clone(),
            attr_struct: aspect_bundle.attr_struct(),
            file_struct: Value::Struct(Arc::new(StructValue::new(aspect_bundle.file_fields.clone()))),
            files_struct: Value::Struct(Arc::new(StructValue::new(aspect_bundle.files_fields.clone()))),
            executable_struct: Value::Struct(Arc::new(StructValue::new(aspect_bundle.exe_fields.clone()))),
            outputs_struct: Value::Struct(Arc::new(StructValue::new(BTreeMap::new()))),
            predeclared: Vec::new(),
            label_list_attrs: BTreeSet::new(),
            default_executable: None,
            default_executable_accessed: Mutex::new(false),
            actions: Mutex::new(Vec::new()),
            graph: Mutex::new(graph),
            declared_trees: Mutex::new(BTreeSet::new()),
            declared_files: Mutex::new(BTreeSet::new()),
            declared_artifacts: Mutex::new(Vec::new()),
            artifact_origins: Mutex::new(BTreeMap::new()),
            rule_errors: Mutex::new(
                rule_bundle
                    .attr_errors
                    .iter()
                    .chain(aspect_bundle.attr_errors.iter())
                    .cloned()
                    .collect(),
            ),
            required_defines: Arc::new(Mutex::new(Vec::new())),
            make_vars,
            frozen: Mutex::new(false),
            ctx_id: crate::starlark_rule::next_ctx_id(),
            rule_struct: Some(rule_struct),
            aspect_ids,
            aspect_fragments: def.fragments.clone(),
            aspect_toolchains_declared: def.toolchains.clone(),
            base_toolchains: base_aspect_toolchains,
            base_exec_groups,
            base_exec_group_toolchains: base_aspect_group_toolchains,
            base_exec_group_platforms: base_inputs.exec_group_platforms,
            split_attr: Value::None,
            in_subrule: std::sync::atomic::AtomicBool::new(false),
            configurations: Default::default(),
            subrule_scopes: Default::default(),
            aspect_subrules: def.subrules.clone(),
            super_state: Default::default(),
        });

        crate::fragments::validate_declared_fragments(&declared_fragments(&st), &st.cfg)
            .map_err(wrap)?;

        // 4. Run the implementation: `impl(target, ctx)`.
        let mut ectx = EvalContext::new(pkg_dir, None);
        ectx.semantics.nested_set_depth_limit = st.inputs.nested_set_depth_limit;
        ectx.thread.semantics.nested_set_depth_limit = st.inputs.nested_set_depth_limit;
        ectx.semantics.experimental_sibling_repository_layout = st.inputs.sibling_repository_layout;
        ectx.thread.semantics.experimental_sibling_repository_layout =
            st.inputs.sibling_repository_layout;
        let deprecated_label_apis = st.inputs.resolver.package_loader()
            .map(|loader| loader.config().incompatible_enable_deprecated_label_apis)
            .unwrap_or(true);
        ectx.semantics.incompatible_enable_deprecated_label_apis = deprecated_label_apis;
        let print_test_marker = st.inputs.resolver.package_loader()
            .map(|loader| loader.config().semantics.print_test_marker)
            .unwrap_or(false);
        ectx.semantics.print_test_marker = print_test_marker;
        ectx.thread.semantics.print_test_marker = print_test_marker;
        ectx.thread.semantics.incompatible_enable_deprecated_label_apis = deprecated_label_apis;
        let stop_build_file_path = st
            .cfg
            .bool_option("incompatible_stop_exporting_build_file_path", false);
        ectx.semantics.incompatible_stop_exporting_build_file_path = stop_build_file_path;
        ectx.thread.semantics.incompatible_stop_exporting_build_file_path = stop_build_file_path;
        let platforms_api = st.cfg.bool_option("experimental_platforms_api", false);
        ectx.semantics.experimental_platforms_api = platforms_api;
        ectx.thread.semantics.experimental_platforms_api = platforms_api;
        ectx.file_name = rule.extra.location.clone().unwrap_or_else(|| "BUILD".to_string());
        let st2 = st.clone();
        ectx.host = Some(Arc::new(move |c, n, p, k| dispatch(&st2, c, n, p, k)));
        crate::debug_lines::install_print_handler(&mut ectx);
        // The handle given to the implementation (and kept by providers that store `target`) must
        // not depend on the later aspects of this path either, like the cache key above.
        let handle_ct = if current_ct.aspect_path == sig_path_for_handle {
            current_ct.clone()
        } else {
            let mut so_far = (*current_ct).clone();
            so_far.aspect_path = sig_path_for_handle;
            Arc::new(so_far)
        };
        let target_v = target_value(handle_ct);
        let ret = ectx
            .call_value(
                def.implementation.clone(),
                vec![target_v, Value::Host("ctx".into(), st.ctx_id.clone())],
                BTreeMap::new(),
            )
            .map_err(|e| wrap(format!("\n{}", e.0)));
        *st.frozen.lock().unwrap() = true;
        ectx.mutability.freeze();
        let ret = ret?;
        ret.freeze();

        // 5. Providers (`ConfiguredAspect`).
        let mut declared: BTreeMap<String, Value> = BTreeMap::new();
        match &ret {
            Value::ProviderInstance { provider_name, .. } if provider_name == "struct" => {
                return Err(wrap(
                    "Returning a struct from an aspect implementation function is deprecated.".into(),
                ));
            }
            Value::ProviderInstance { .. } => {
                declared.insert(provider_key(&ret).map_err(wrap)?, ret.clone());
            }
            Value::List(_) | Value::Tuple(_) => {
                for (i, p) in sequence(&ret).unwrap().into_iter().enumerate() {
                    if !matches!(p, Value::ProviderInstance { .. }) {
                        return Err(wrap(format!(
                            "\nA return value of an aspect implementation function should be a sequence of declared providers, instead got a {} at index {i}",
                            type_name(&p)
                        )));
                    }
                    let k = provider_key(&p).map_err(wrap)?;
                    if declared.insert(k.clone(), p).is_some() {
                        return Err(wrap(format!("Multiple conflicting returned providers with key {k}")));
                    }
                }
            }
            Value::Struct(_) => {
                return Err(wrap(
                    "Returning a struct from an aspect implementation function is deprecated.".into(),
                ));
            }
            other => {
                return Err(wrap(format!(
                    "Aspect implementation should return a list, or a provider instance, but got {}",
                    type_name(other)
                )));
            }
        }
        for k in def.provides.iter().map(|p| zel_packages::provider::resolve_provider_ref(p)) {
            if !declared.contains_key(&k) {
                return Err(wrap(format!(
                    "Aspect '{aspect_id}', declared to provide '{}', but did not provide it",
                    zel_packages::provider::provider_display_name(&k)
                )));
            }
        }
        if !st.rule_errors.lock().unwrap().is_empty() {
            return Err(wrap(st.rule_errors.lock().unwrap().join("\n")));
        }
        st.validate_artifacts().map_err(wrap)?;

        let mut typed: Vec<Action> = st.actions.lock().unwrap().clone();
        for a in &mut typed {
            a.share_environment();
        }
        let mut out = (*current_ct).clone();
        out.aspect_name = Some(aspect_id.clone());
        // `ConfiguredAspect.forAlias`: aspects forwarded through an alias drop the real aspect's actions.
        // An aspect that registers no actions leaves the copy sharing the target's action lists.
        if !is_alias && !typed.is_empty() {
            for a in &typed {
                out.actions.extend(a.lower());
            }
            out.typed_actions.extend(typed);
        }
        for (k, v) in declared {
            if k == "OutputGroupInfo" {
                merge_output_groups(&mut out, &v).map_err(wrap)?;
                continue;
            }
            if k == "InstrumentedFilesInfo" {
                merge_instrumented_files(&mut out, &v).map_err(wrap)?;
                continue;
            }
            if k == "DefaultInfo" {
                merge_default_info(&mut out, &v).map_err(wrap)?;
                continue;
            }
            if out.providers.contains_key(&k) {
                return Err(wrap(format!(
                    "Provider '{}' provided by the aspect is already provided by the target {}",
                    zel_packages::provider::provider_display_name(&k),
                    current_ct.label.canonical_form()
                )));
            }
            out.providers.insert(k, v);
        }
        let next_ct = Arc::new(out);
        resolver.aspect_cache_put(sig, next_ct.clone());
        record_aspect_step(inputs, &current_ct, &next_ct, &aspect_id);
        current_ct = next_ct;
    }

    Ok(current_ct)
}

/// Records what applying the aspect `name` changed between `prev` and `next` (the outputs of the
/// actions it registered and the artifacts it added per output group) in `inputs.aspect_steps`.
fn record_aspect_step(inputs: &AnalysisInputs, prev: &ConfiguredTarget, next: &ConfiguredTarget, name: &str) {
    let action_outputs = next
        .typed_actions
        .iter()
        .skip(prev.typed_actions.len())
        .flat_map(|a| a.outputs.iter())
        .map(|o| o.exec_path.path_string().to_string())
        .collect();
    let output_groups = next
        .output_groups
        .groups
        .iter()
        .filter_map(|(group, files)| {
            let before: std::collections::HashSet<&Artifact> = prev
                .output_groups
                .groups
                .get(group)
                .map(|b| b.iter().collect())
                .unwrap_or_default();
            let added: Vec<Artifact> = files
                .iter()
                .filter(|f| !before.contains(f))
                .cloned()
                .collect();
            (!added.is_empty()).then(|| (group.clone(), added))
        })
        .collect();
    inputs.aspect_steps.lock().unwrap().push((
        prev.label.clone(),
        crate::TopLevelAspect {
            name: name.to_string(),
            action_outputs,
            output_groups,
        },
    ));
}

/// Merges an aspect's `OutputGroupInfo` into `ct` (union of files per group).
/// A `DefaultInfo` carrying the files an aspect added to `original`'s files-to-build.
fn added_default_info(original: &ConfiguredTarget, decorated: &ConfiguredTarget) -> Value {
    let before: std::collections::HashSet<&Artifact> = original.default_info.files.iter().collect();
    let added: Vec<Artifact> = decorated
        .default_info
        .files
        .iter()
        .filter(|f| !before.contains(f))
        .cloned()
        .collect();
    provider_instance("DefaultInfo", vec![("files", files_depset(&added))])
}

/// `ConfiguredAspect`: the files of an aspect's `DefaultInfo` are unioned into the target's
/// files-to-build; the aspect may set nothing but `files`.
fn merge_default_info(ct: &mut ConfiguredTarget, v: &Value) -> Result<(), String> {
    let Value::ProviderInstance { fields, .. } = v else { return Ok(()) };
    for k in ["runfiles", "data_runfiles", "default_runfiles", "executable", "files_to_run"] {
        if fields.get(k).is_some_and(|f| !matches!(f, Value::None)) {
            return Err("DefaultInfo provided by an aspect must only have the 'files' field set".to_string());
        }
    }
    let added = match fields.get("files") {
        Some(f @ Value::Depset(_)) => files_in(f, "files").map_err(|e| e.0)?,
        Some(Value::None) | None => return Ok(()),
        Some(other) => {
            return Err(format!(
                "in call to DefaultInfo(), parameter 'files' got value of type '{}', want 'depset or NoneType'",
                type_name(other)
            ))
        }
    };
    let merged = dedup(ct.default_info.files.iter().cloned().chain(added.iter().cloned()).collect());
    ct.default_info.files = merged.clone();
    let default_group = ct.output_groups.groups.entry("default".to_string()).or_default();
    *default_group = dedup(default_group.iter().cloned().chain(added).collect());
    ct.output_groups.nested.remove("default");
    if let Some(Value::ProviderInstance { fields, .. }) = ct.providers.get_mut("DefaultInfo") {
        fields.insert("files".to_string(), files_depset(&merged));
    }
    Ok(())
}

fn merge_output_groups(ct: &mut ConfiguredTarget, v: &Value) -> Result<(), String> {
    let Value::ProviderInstance { fields, .. } = v else { return Ok(()) };
    let mut explicit_groups: BTreeSet<String> = match ct.providers.get("OutputGroupInfo") {
        Some(Value::ProviderInstance { fields: existing, .. }) => existing.keys().map(ToString::to_string).collect(),
        _ => BTreeSet::new(),
    };
    for (g, val) in fields {
        let files = match val {
            Value::Depset(_) | Value::List(_) | Value::Tuple(_) => {
                files_in(val, &format!("output group '{g}'")).map_err(|e| e.0)?
            }
            other => {
                return Err(format!(
                    "expected value of type 'sequence or depset' for output group '{g}' but got {} instead",
                    type_name(other)
                ))
            }
        };
        explicit_groups.insert(g.to_string());
        let entry = ct.output_groups.groups.entry(g.to_string()).or_default();
        entry.extend(files);
        let merged = dedup(std::mem::take(entry));
        *entry = merged;
    }
    // Keep the provider instance consistent with the merged groups.
    let fields: Vec<(String, Value)> = ct
        .output_groups
        .groups
        .iter()
        .filter(|(g, _)| explicit_groups.contains(*g))
        .map(|(g, f)| (g.clone(), files_depset(f)))
        .collect();
    ct.providers.insert(
        "OutputGroupInfo".to_string(),
        Value::ProviderInstance {
            provider_name: "OutputGroupInfo".to_string(),
            fields: fields.into_iter().collect(),
        },
    );
    Ok(())
}

/// Merges an aspect's `InstrumentedFilesInfo` into `ct`.
fn merge_instrumented_files(ct: &mut ConfiguredTarget, v: &Value) -> Result<(), String> {
    let Value::ProviderInstance { fields, .. } = v else {
        return Ok(());
    };
    let files = |k: &str| -> Result<Vec<Artifact>, String> {
        match get_field(fields, k) {
            Some(val) => files_in(val, k).map_err(|e| e.0),
            None => Ok(Vec::new()),
        }
    };
    let asp_inst = files("instrumented_files")?;
    let asp_meta = files("metadata_files")?;
    let asp_env = match get_field(fields, "coverage_environment") {
        Some(val @ Value::Dict(_)) => str_dict(val, "coverage_environment").map_err(|e| e.0)?,
        _ => BTreeMap::new(),
    };
    let asp_support = files("coverage_support_files")?;
    let asp_baseline = files("baseline_coverage_files")?;
    // `reported_to_actual_sources`: union of the target's existing mapping and the aspect's.
    let mut reported_parts: Vec<Arc<zel_starlark::Depset>> = Vec::new();
    if let Some(Value::ProviderInstance { fields: prev, .. }) = ct.providers.get("InstrumentedFilesInfo") {
        if let Some(Value::Depset(d)) = get_field(prev, "reported_to_actual_sources") {
            reported_parts.push(d.clone());
        }
    }
    if let Some(Value::Depset(d)) = get_field(fields, "reported_to_actual_sources") {
        reported_parts.push(d.clone());
    }
    let asp_reported = Value::Depset(Arc::new(
        zel_starlark::Depset::new(zel_starlark::DepsetOrder::Default, vec![], reported_parts)
            .map_err(|e| e.0)?,
    ));

    let mut merged = ct.instrumented_files.clone().unwrap_or_default();
    merged.instrumented_files.extend(asp_inst);
    merged.instrumented_files = dedup(merged.instrumented_files);
    merged.metadata_files.extend(asp_meta);
    merged.metadata_files = dedup(merged.metadata_files);
    merged.environment.extend(asp_env);
    merged.support_files.extend(asp_support);
    merged.support_files = dedup(merged.support_files);
    merged.baseline_coverage_files.extend(asp_baseline);
    merged.baseline_coverage_files = dedup(merged.baseline_coverage_files);

    let mut env_dict = StarlarkDict::new();
    for (k, val) in &merged.environment {
        let _ = env_dict.insert(Value::String(k.clone()), Value::String(val.clone()));
    }
    ct.providers.insert(
        "InstrumentedFilesInfo".to_string(),
        provider_instance(
            "InstrumentedFilesInfo",
            vec![
                ("instrumented_files", files_depset(&merged.instrumented_files)),
                ("metadata_files", files_depset(&merged.metadata_files)),
                ("coverage_environment", Value::Dict(Arc::new(Mutex::new(env_dict)))),
                ("coverage_support_files", files_depset(&merged.support_files)),
                (
                    "baseline_coverage_files",
                    files_depset(&merged.baseline_coverage_files),
                ),
                ("reported_to_actual_sources", asp_reported),
            ],
        ),
    );
    ct.instrumented_files = Some(merged);
    Ok(())
}

/// Applies the top-level aspect `aspect_v` (`--aspects`) with raw `--aspects_parameters`
/// values converted to the aspect attributes' types.
pub fn apply_aspect_cli(
    inputs: &AnalysisInputs,
    ct: Arc<ConfiguredTarget>,
    aspect_v: &Value,
    raw_params: &BTreeMap<String, String>,
) -> Result<Arc<ConfiguredTarget>, String> {
    if matches!(aspect_v, Value::Host(kind, name) if kind == "native_aspect" && name == "ValidateTarget") {
        let Some(files) = ct.output_groups.groups.get("_validation").filter(|files| !files.is_empty()) else {
            // `ConfiguredAspect.NonApplicableAspect`: the key exists but contributes nothing.
            record_aspect_step(inputs, &ct, &ct, "ValidateTarget");
            return Ok(ct);
        };
        let provider = provider_instance(
            "OutputGroupInfo",
            vec![("_validation_top_level_INTERNAL_", files_depset(files))],
        );
        let mut out = (*ct).clone();
        merge_output_groups(&mut out, &provider)?;
        out.aspect_name = Some("ValidateTarget".into());
        record_aspect_step(inputs, &ct, &out, "ValidateTarget");
        return Ok(Arc::new(out));
    }
    let def = zel_packages::aspect::aspect_of(aspect_v)
        .ok_or_else(|| format!("expected an aspect, got value of type '{}'", aspect_v.type_name()))?;
    // `--aspects_parameters` apply to the aspect and to every aspect it requires.
    let mut path = Vec::new();
    collect_aspect_path(aspect_v, &mut Vec::new(), &mut Vec::new(), &mut path)?;
    // Parameters travel as one typed value per name, so every aspect that declares the name has
    // to accept the raw string and convert it to the same value; the named aspect is checked
    // first, then what it requires.
    let mut params: BTreeMap<String, (String, AttrValue)> = BTreeMap::new();
    for (_, d) in path.iter().rev() {
        for a in &d.attrs {
            if a.name.starts_with('_') {
                continue;
            }
            let Some(raw) = raw_params.get(&a.name) else {
                continue;
            };
            let value = aspect_param_value(&d.display_id(), a, raw)?;
            match params.get(&a.name) {
                None => {
                    params.insert(a.name.clone(), (d.display_id(), value));
                }
                Some((first_aspect, first)) if *first != value => {
                    return Err(format!(
                        "aspect parameter '{}' is declared with different types by {first_aspect} and {}",
                        a.name,
                        d.display_id()
                    ));
                }
                Some(_) => {}
            }
        }
    }
    let params: BTreeMap<String, AttrValue> = params.into_iter().map(|(k, (_, v))| (k, v)).collect();
    let _ = def;
    apply_aspect_with_params(inputs, ct, aspect_v, &params)
}

#[cfg(test)]
mod aspect_matching_tests {
    use super::aspect_attr_matches;

    #[test]
    fn top_level_aspect_parameter_errors_name_the_aspect() {
        use super::aspect_param_value;
        use zel_packages::attr::{AttrType, Attribute};
        let aspect = "//test:defs.bzl%aspect_a";
        let int = Attribute::new("p", AttrType::Int);
        assert_eq!(
            aspect_param_value(aspect, &int, "val").unwrap_err(),
            "//test:defs.bzl%aspect_a: expected value of type 'int' for attribute 'p' but got 'val'"
        );
        let boolean = Attribute::new("b", AttrType::Bool);
        assert_eq!(
            aspect_param_value(aspect, &boolean, "x").unwrap_err(),
            "//test:defs.bzl%aspect_a: expected value of type 'bool' for attribute 'b' but got 'x'"
        );
        let mut restricted = Attribute::new("s", AttrType::String);
        restricted.allowed_values = Some(vec!["a".into(), "b".into()]);
        assert!(aspect_param_value(aspect, &restricted, "a").is_ok());
        assert_eq!(
            aspect_param_value(aspect, &restricted, "c").unwrap_err(),
            "//test:defs.bzl%aspect_a: invalid value in 's' attribute: has to be one of 'a', 'b' instead of 'c'"
        );
    }

    #[test]
    fn implicit_attribute_names_match_aspect_names() {
        assert!(aspect_attr_matches("_tool", "$tool"));
        assert!(aspect_attr_matches("_tool", ":tool"));
        assert!(aspect_attr_matches("_tool", "_tool"));
        assert!(!aspect_attr_matches("_tool", "$other"));
        assert!(!aspect_attr_matches("tool", "$tool"));
    }
}
