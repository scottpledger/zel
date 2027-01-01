
// ------------------------------------------------------------------------------------------
// Driver

/// Attributes not exposed through `ctx.attr` (`visibility`-like metadata Bazel hides).
const PACKAGE_METADATA_ATTR: &str = "package_metadata";

const HIDDEN_ATTRS: &[&str] = &["visibility", "compatible_with", "restricted_to", "aspect_hints"];

fn pkg_relative(label: &Label, pkg_dir: &PathFragment) -> PathFragment {
    let _ = pkg_dir;
    label.package_identifier().package_fragment().get_relative_str(label.name())
}

/// `AnalysisTestActionBuilder.writeAnalysisTestAction`: a script that echoes the (escaped)
/// message line by line and exits `0` on success and `1` on failure.
pub(crate) fn analysis_test_script(message: &str, success: bool, windows: bool) -> String {
    let escaped = if windows {
        message.replace('%', "%%")
    } else {
        // `replaceAll("(.)", "\\$1")`: backslash-escape every character `.` matches, i.e. all
        // but the Java line terminators.
        let mut out = String::with_capacity(message.len() * 2);
        for c in message.chars() {
            if !matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}') {
                out.push('\\');
            }
            out.push(c);
        }
        out
    };
    let mut sb = String::new();
    sb.push_str(if windows { "@echo off\n" } else { "#!/bin/sh\n" });
    for line in escaped.split('\n') {
        sb.push_str("echo ");
        sb.push_str(line);
        sb.push('\n');
    }
    sb.push_str("exit ");
    if windows {
        sb.push_str("/b ");
    }
    sb.push_str(if success { "0" } else { "1" });
    sb
}

/// `EvalException.getMessage()` of a rendered implementation failure: the text after the
/// `Error in <function>: ` line. With a traceback that line follows the last indented frame
/// line (so a multi-line message may itself contain `Error`); without one (`stack_trace =
/// False`) it is the first `Error in `.
fn eval_error_message(rendered: &str) -> &str {
    let rest = match rendered.split_once("Traceback (most recent call last):\n") {
        Some((_, frames)) => {
            let mut pos = 0;
            for line in frames.split_inclusive('\n') {
                if line.starts_with('\t') {
                    pos += line.len();
                } else {
                    break;
                }
            }
            &frames[pos..]
        }
        None => match rendered.find("Error in ") {
            Some(i) => &rendered[i..],
            None => return rendered,
        },
    };
    rest.split_once(": ").map_or(rendered, |(_, m)| m)
}

/// Whether `e` is already a complete rule error (`<loc>: in <rule> rule //x: ...`), e.g. the
/// failure of a dependency, which Bazel reports once for the failing target and does not wrap
/// again for its dependents.
pub fn is_contextual_error(e: &str) -> bool {
    let head = e.split_once(" rule ").map(|(h, _)| h).unwrap_or("");
    if head.is_empty() {
        return false;
    }
    // `in <class>` or `<file>:<line>:<col>: in <class>` / `... in <attr> attribute of <class>`.
    head.starts_with("in ")
        || head.rsplit_once(": in ").map(|(loc, _)| {
            let mut it = loc.rsplitn(3, ':');
            matches!((it.next(), it.next()), (Some(c), Some(l)) if c.chars().all(|x| x.is_ascii_digit()) && l.chars().all(|x| x.is_ascii_digit()) && !c.is_empty() && !l.is_empty())
        })
        .unwrap_or(false)
}

struct ConvertedAttr {
    value: Value,
    deps: Vec<Arc<ConfiguredTarget>>,
    /// Split-transition attributes: split key → value (`ctx.split_attr`).
    split: Option<Value>,
}

/// Converts an attribute value, resolving label dependencies in the configuration(s) produced by
/// the attribute's transition (`cfg = "exec"`, Starlark transition, split transition).
/// Split transitions yield `split` (key → value) in addition to the flattened `value`
/// (`ctx.attr.<name>` lists the targets of all splits; `ctx.split_attr.<name>` is keyed).
#[allow(clippy::too_many_arguments)]
fn attr_to_value(
    attr: &Attribute,
    av: &AttrValue,
    rule: &RuleInstance,
    cfg: &BuildConfigurationKey,
    inputs: &AnalysisInputs,
    pkg_dir: &PathFragment,
    out_root: ArtifactRoot,
    attrs_for_transition: Option<&Value>,
    hook: Option<&AspectHook>,
) -> Result<ConvertedAttr, String> {
    let exec_ctx = crate::transition::ExecTransitionContext {
        attr_name: &attr.name,
        default_exec_platform: inputs.exec_platform.as_deref(),
        exec_group_platforms: inputs
            .has_exec_groups_context
            .then_some(&inputs.exec_group_platforms),
    };
    let mut cfgs: Vec<(Option<String>, BuildConfigurationKey)> = if attr.cfg_exec {
        let plat = exec_ctx.resolve_exec_platform(attr.cfg_exec_group.as_deref())?;
        vec![(
            None,
            match plat {
                Some(p) => cfg.to_exec_for(p),
                None => cfg.to_exec(),
            },
        )]
    } else if let Some(t) = &attr.cfg_transition {
        crate::transition::apply_transition_split_with_exec_ctx(
            t,
            cfg,
            attrs_for_transition,
            Some(inputs.resolver.as_ref()),
            Some(&exec_ctx),
        )?
    } else if attr.name == PACKAGE_METADATA_ATTR {
        // `RuleClass.APPLICABLE_METADATA_ATTR` uses `NoConfigTransition`: the metadata targets
        // are analyzed once, in the no-config configuration.
        vec![(None, cfg.to_core_only())]
    } else {
        vec![(None, cfg.clone())]
    };
    if attr.cfg_exec || attr.cfg_transition.is_some() {
        for (_, transitioned) in &mut cfgs {
            *transitioned = inputs.resolver.map_platform_configuration(transitioned)?;
        }
    }
    if cfgs.len() == 1 && cfgs[0].0.is_none() {
        return attr_to_value_in(attr, av, rule, cfg, &cfgs[0].1, inputs, pkg_dir, out_root, attrs_for_transition, hook);
    }
    // Split or Starlark attribute transition: one dependency set per key (`None` for 1:1
    // `PATCH_TRANSITION_KEY` entries). `ctx.attr.<name>` is list-wrapped for `attr.label`.
    let mut deps: Vec<Arc<ConfiguredTarget>> = Vec::new();
    let mut flat: Vec<Value> = Vec::new();
    let mut flat_dict: Vec<(Value, Value)> = Vec::new();
    let mut split: Vec<(Value, Value)> = Vec::new();
    for (key, dcfg) in &cfgs {
        let conv = attr_to_value_in(attr, av, rule, cfg, dcfg, inputs, pkg_dir, out_root, attrs_for_transition, hook)?;
        deps.extend(conv.deps.iter().cloned());
        match &conv.value {
            Value::None => {}
            Value::List(_) => flat.extend(sequence(&conv.value).unwrap_or_default()),
            Value::Dict(d) => flat_dict.extend(d.lock().unwrap().items()),
            other => flat.push(other.clone()),
        }
        let k = match key {
            Some(k) if !k.is_empty() => Value::String(k.clone()),
            _ => Value::None,
        };
        // Splits with no dependencies are omitted from `split_attr`.
        if !conv.deps.is_empty() {
            split.push((k, conv.value));
        }
    }
    let is_dict_attr = matches!(
        attr.ty,
        AttrType::StringKeyedLabelDict | AttrType::LabelKeyedStringDict | AttrType::LabelListDict
    );
    let value = if !flat_dict.is_empty() || is_dict_attr {
        mk_dict(flat_dict)
    } else {
        mk_list(flat)
    };
    Ok(ConvertedAttr { value, deps, split: Some(mk_dict(split)) })
}

/// Announces every dependency a rule's attributes will look up, as soon as the rule starts
/// analysis: Bazel requests a target's dependencies together (`ConfiguredTargetFunction`'s
/// `computeDependencies`), so the workers can analyze them concurrently instead of finding them
/// one attribute at a time while the rule's attributes are converted. Only attributes that keep
/// the rule's own configuration are covered (no exec or transition attributes); anything else is
/// looked up, and queued, when its attribute is converted.
pub fn prefetch_rule_dependencies(rule: &RuleInstance, cfg: &BuildConfigurationKey, resolver: &dyn DepResolver) {
    let Some(rc) = rule.extra.rule_class.as_ref() else { return };
    if !resolver.prefetches_dependencies() {
        return;
    }
    let mut labels: Vec<Label> = Vec::new();
    // Selects are resolved after the ordinary dependencies are announced: a condition in an
    // external repository fetches it, and the others must not wait for that.
    let mut selects: Vec<(&String, AttrValue)> = Vec::new();
    // Declared attributes first, then the implicit (underscore) ones, as conversion does.
    for implicit in [false, true] {
        for (name, attr) in &rc.attrs {
            if name.starts_with('_') != implicit
                || attr.dormant
                || attr.materializer.is_some()
                || attr.cfg_exec
                || attr.cfg_transition.is_some()
                || attr.late_bound.is_some()
                || (attr.computed_default.is_some() && !rule.extra.attr_values.contains_key(name))
                || HIDDEN_ATTRS.contains(&name.as_str())
                // Analyzed in the no-config configuration, not the rule's own.
                || name == PACKAGE_METADATA_ATTR
                || !matches!(
                    attr.ty,
                    AttrType::Label
                        | AttrType::LabelList
                        | AttrType::LabelKeyedStringDict
                        | AttrType::StringKeyedLabelDict
                        | AttrType::LabelListDict
                )
            {
                continue;
            }
            let av = match rule.extra.attr_values.get(name) {
                Some(AttrValue::Unset) | None => attr.default_value(),
                Some(v) => v.clone(),
            };
            if matches!(av, AttrValue::Select(_)) {
                selects.push((name, av));
                continue;
            }
            match &av {
                AttrValue::Label(Some(l)) => labels.push(l.clone()),
                AttrValue::LabelList(ls) => labels.extend(ls.iter().cloned()),
                AttrValue::LabelListDict(d) => labels.extend(d.iter().flat_map(|(_, ls)| ls.iter().cloned())),
                AttrValue::LabelKeyedStrDict(items) => labels.extend(items.iter().map(|(l, _)| l.clone())),
                AttrValue::StrKeyedLabelDict(items) => labels.extend(items.iter().map(|(_, l)| l.clone())),
                _ => {}
            }
        }
    }
    if !labels.is_empty() {
        resolver.prefetch_configured_targets(&labels, cfg);
        labels.clear();
    }
    // Bazel resolves every attribute's `select()`s before it requests any dependency
    // (`ConfiguredTargetFunction.computeDependencies`), so the dependencies a select picks are
    // announced together. The conditions are looked up the same way the attribute's conversion
    // looks them up (and memoized), and a select that does not resolve is left for that
    // conversion to report.
    for (name, av) in selects {
        let mut resolved = None;
        resolver.speculatively(&mut || {
            resolved = crate::select::resolve_select(&av, name, rule, cfg, resolver).ok();
        });
        match resolved {
            Some(AttrValue::Label(Some(l))) => labels.push(l),
            Some(AttrValue::LabelList(ls)) => labels.extend(ls),
            Some(AttrValue::LabelListDict(d)) => labels.extend(d.into_iter().flat_map(|(_, ls)| ls)),
            Some(AttrValue::LabelKeyedStrDict(items)) => labels.extend(items.into_iter().map(|(l, _)| l)),
            Some(AttrValue::StrKeyedLabelDict(items)) => labels.extend(items.into_iter().map(|(_, l)| l)),
            _ => {}
        }
    }
    if !labels.is_empty() {
        resolver.prefetch_configured_targets(&labels, cfg);
    }
}

#[allow(clippy::too_many_arguments)]
fn attr_to_value_in(
    attr: &Attribute,
    av: &AttrValue,
    rule: &RuleInstance,
    _cfg: &BuildConfigurationKey,
    dep_cfg: &BuildConfigurationKey,
    inputs: &AnalysisInputs,
    pkg_dir: &PathFragment,
    out_root: ArtifactRoot,
    _attrs_for_transition: Option<&Value>,
    hook: Option<&AspectHook>,
) -> Result<ConvertedAttr, String> {
    let cfg = _cfg;
    if attr.dormant {
        // `attr.dormant_label()` / `attr.dormant_label_list()`: possible dependencies that are
        // not analyzed here; the rule sees `DormantDependency` objects.
        let dormant = |l: &Label| dormant_dependency_value(l);
        return Ok(match av {
            AttrValue::Label(Some(l)) => ConvertedAttr { value: dormant(l), deps: vec![], split: None },
            AttrValue::Label(None) => ConvertedAttr { value: Value::None, deps: vec![], split: None },
            AttrValue::LabelList(ls) => ConvertedAttr {
                value: mk_list(ls.iter().map(dormant).collect()),
                deps: vec![],
                split: None,
            },
            _ => return Err(format!("internal error: unexpected value for dormant attribute '{}'", attr.name)),
        });
    }
    {
        let mut labels: Vec<Label> = Vec::new();
        match av {
            AttrValue::Label(Some(l)) => labels.push(l.clone()),
            AttrValue::LabelList(ls) => labels.extend(ls.iter().cloned()),
            AttrValue::LabelListDict(d) => labels.extend(d.iter().flat_map(|(_, ls)| ls.iter().cloned())),
            AttrValue::LabelKeyedStrDict(items) => labels.extend(items.iter().map(|(l, _)| l.clone())),
            AttrValue::StrKeyedLabelDict(items) => labels.extend(items.iter().map(|(_, l)| l.clone())),
            _ => {}
        }
        if labels.len() > 1 {
            inputs.resolver.prefetch_configured_targets(&labels, dep_cfg);
        }
    }
    // Checks and aspects every direct dependency of this attribute goes through, including
    // the targets a materializer returns.
    let finish = |mut ct: Arc<ConfiguredTarget>| -> Result<Arc<ConfiguredTarget>, String> {
        // `RuleContext.getPrerequisitesCollection`: dependency resolution checks.
        let dep_res = ct.get_actual().for_dependency_resolution;
        let package_group = ct.actual_rule_class_name() == "package_group";
        if attr.for_dependency_resolution && !dep_res && !package_group {
            return Err(format!(
                "in {} attribute of {} rule {}: attribute marked as available in materializers but prerequisite {} isn't",
                attr.name,
                rule.rule_class,
                rule.label.canonical_form(),
                ct.describe_with_aliases(true)
            ));
        }
        if is_materializer_rule(rule)
            && !materializer_allows_real_deps(rule)
            && materializer_declares_attr(rule, &attr.name)
            && !dep_res
            && !package_group
        {
            return Err(format!(
                "in {} attribute of {} rule {}: materializer rules can depend on only dependency resolution rules via non-dormant attributes; {} is a non-dormant attribute, and {} is not a dependency resolution rule",
                attr.name,
                rule.rule_class,
                rule.label.canonical_form(),
                attr.name,
                ct.label.canonical_form()
            ));
        }
        inputs.resolver.check_dependency_with_private_attr_origin(
            rule,
            &attr.name,
            &ct,
            inputs.private_attr_visibility_origin.as_ref(),
        )?;
        // Aspects declared on the attribute (`attr.label(aspects = [...])`), then the aspect
        // currently propagating along this attribute (`attr_aspects`).
        for asp in &attr.aspects {
            let mut asp_params = BTreeMap::new();
            if let Some(def) = zel_packages::aspect::aspect_of(asp) {
                for a in &def.attrs {
                    if a.name.starts_with('_') || a.name.starts_with('$') || a.name.starts_with(':') {
                        continue;
                    }
                    let rule_av = rule
                        .extra
                        .attr_values
                        .get(&a.name)
                        .cloned()
                        .or_else(|| {
                            rule.extra
                                .rule_class
                                .as_ref()
                                .and_then(|rc| rc.attrs.get(&a.name))
                                .map(zel_packages::Attribute::default_value)
                        });
                    if let Some(rav) = rule_av {
                        if let Ok(resolved) =
                            crate::select::resolve_select(&rav, &a.name, rule, cfg, inputs.resolver.as_ref())
                        {
                            if matches!(
                                (&a.ty, &resolved),
                                (AttrType::String, AttrValue::Str(_))
                                    | (AttrType::Int, AttrValue::Int(_))
                                    | (AttrType::Bool, AttrValue::Bool(_))
                            ) {
                                asp_params.insert(a.name.clone(), resolved);
                            }
                        }
                    }
                }
            }
            ct = apply_aspect_with_params(inputs, ct, asp, &asp_params)?;
        }
        if let Some(h) = hook {
            ct = h(&attr.name, ct, dep_cfg)?;
        }
        let dep_failed = ct.providers.contains_key("AnalysisFailureInfo")
            && (cfg.bool_option("allow_analysis_failures", false)
                || dep_cfg.bool_option("allow_analysis_failures", false));
        if !attr.providers.is_empty() && !dep_failed {
            // Source/generated files are accepted when the attribute allows files.
            let actual_rc = ct.actual_rule_class_name();
            let is_file = actual_rc == "source file" || actual_rc == "generated file";
            let file_allowed = match &attr.allowed_files {
                zel_packages::attr::FileTypes::Any => !attr.files_unspecified,
                zel_packages::attr::FileTypes::NoFiles => false,
                zel_packages::attr::FileTypes::Extensions(exts) => {
                    exts.iter().any(|e| ct.actual_target_label().name().ends_with(e))
                }
            };
            let ok = attr.providers.iter().any(|group| group.iter().all(|k| ct.providers.contains_key(&zel_packages::provider::resolve_provider_ref(k))));
            // An allowed rule class (`allow_rules`) is accepted even without the providers.
            let allowed_class = attr.allowed_rule_classes.as_ref().map(|l| l.iter().any(|c| c == actual_rc)).unwrap_or(false);
            if !(ok || allowed_class || is_file && file_allowed) {
                let desc = attr
                    .providers
                    .iter()
                    .map(|g| {
                        g.iter()
                            .map(|k| {
                                let key = zel_packages::provider::resolve_provider_ref(k);
                                format!("'{}'", zel_packages::provider::provider_display_name(&key))
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .collect::<Vec<_>>()
                    .join(" or ");
                let loc = rule.extra.location.clone().map(|l| format!("{l}: ")).unwrap_or_default();
                return Err(format!(
                    "{loc}in {} attribute of {} rule {}: '{}' does not have mandatory providers: {desc}",
                    attr.name,
                    rule.rule_class,
                    rule.label.canonical_form(),
                    ct.label.canonical_form()
                ));
            }
        }
        Ok(ct)
    };
    let resolve = |l: &Label| -> Result<Arc<ConfiguredTarget>, String> {
        let ct = inputs.resolver.configured_target(l, dep_cfg)?;
        if ct.providers.contains_key(MATERIALIZED_DEPS_INFO) && !matches!(av, AttrValue::LabelList(_)) {
            return Err(format!(
                "Error while evaluating materializer target in attribute '{}' of target '{}': Target {} is a materializer target but attribute '{}' is a label, not a label list",
                attr.name,
                rule.label.canonical_form(),
                ct.label.canonical_form(),
                attr.name,
            ));
        }
        finish(ct)
    };
    let out_art = |l: &Label| {
        Artifact::derived_in_root_with_layout(
            &cfg.mnemonic(),
            out_root,
            pkg_relative(l, pkg_dir),
            rule.label.clone(),
            inputs.sibling_repository_layout,
        )
    };
    Ok(match av {
        AttrValue::Int(i) => ConvertedAttr { value: Value::Int(BigInt::from_i64(*i)), deps: vec![], split: None },
        AttrValue::BigInt(i) => ConvertedAttr { value: Value::Int(i.clone()), deps: vec![], split: None },
        AttrValue::Tristate(i) => ConvertedAttr { value: Value::Int(BigInt::from_i64(*i as i64)), deps: vec![], split: None },
        AttrValue::Str(s) => ConvertedAttr { value: Value::String(s.clone()), deps: vec![], split: None },
        AttrValue::Bool(b) => ConvertedAttr { value: Value::Bool(*b), deps: vec![], split: None },
        AttrValue::StrList(l) => ConvertedAttr {
            value: mk_list(l.iter().map(|s| Value::String(s.clone())).collect()),
            deps: vec![],
            split: None,
        },
        AttrValue::IntList(l) => ConvertedAttr {
            value: mk_list(l.iter().map(|n| Value::Int(BigInt::from_i64(*n))).collect()),
            deps: vec![],
            split: None,
        },
        AttrValue::StrKeyedLabelDict(items) => {
            let mut cts = Vec::new();
            let mut entries = Vec::new();
            for (s, l) in items {
                let ct = resolve(l)?;
                entries.push((Value::String(s.clone()), target_value(ct.clone())));
                cts.push(ct);
            }
            ConvertedAttr { value: mk_dict(entries), deps: cts, split: None }
        }
        AttrValue::StrDict(d) => ConvertedAttr {
            value: mk_dict(d.iter().map(|(k, v)| (Value::String(k.clone()), Value::String(v.clone()))).collect()),
            deps: vec![],
            split: None,
        },
        AttrValue::StrListDict(d) => ConvertedAttr {
            value: mk_dict(
                d.iter()
                    .map(|(k, v)| {
                        (Value::String(k.clone()), mk_list(v.iter().map(|s| Value::String(s.clone())).collect()))
                    })
                    .collect(),
            ),
            deps: vec![],
            split: None,
        },
        AttrValue::LabelListDict(d) => {
            let mut cts = Vec::new();
            let mut entries = Vec::new();
            for (k, ls) in d {
                let mut vs = Vec::new();
                for l in ls {
                    let ct = resolve(l)?;
                    vs.push(target_value(ct.clone()));
                    cts.push(ct);
                }
                entries.push((Value::String(k.clone()), mk_list(vs)));
            }
            ConvertedAttr { value: mk_dict(entries), deps: cts, split: None }
        }
        AttrValue::Label(None) => ConvertedAttr { value: Value::None, deps: vec![], split: None },
        AttrValue::Label(Some(l)) => {
            let ct = resolve(l)?;
            ConvertedAttr { value: target_value(ct.clone()), deps: vec![ct], split: None }
        }
        AttrValue::LabelList(ls) => {
            let mut cts = Vec::new();
            for l in ls {
                // A materializer target stands for the dependencies its rule returns.
                let raw = inputs.resolver.configured_target(l, dep_cfg)?;
                if let Some(deps) = materialized_deps(&raw)? {
                    inputs.resolver.check_dependency_with_private_attr_origin(
                        rule,
                        &attr.name,
                        &raw,
                        inputs.private_attr_visibility_origin.as_ref(),
                    )?;
                    let nested = |dep: &Label| {
                        format!(
                            "Error while evaluating materializer target in attribute '{}' of target '{}': Materializer target {} depends on another materializer target {}, which is not supported.",
                            attr.name,
                            rule.label.canonical_form(),
                            raw.label.canonical_form(),
                            dep.canonical_form()
                        )
                    };
                    for d in deps {
                        match d {
                            MaterializedDep::Target(ct) => {
                                if ct.providers.contains_key(MATERIALIZED_DEPS_INFO) {
                                    return Err(nested(&ct.label));
                                }
                                cts.push(finish(ct)?)
                            }
                            MaterializedDep::Dormant(label) => {
                                let dep = inputs.resolver.configured_target(&label, dep_cfg)?;
                                if dep.providers.contains_key(MATERIALIZED_DEPS_INFO) {
                                    return Err(nested(&label));
                                }
                                cts.push(resolve(&label)?)
                            }
                        }
                    }
                } else {
                    cts.push(resolve(l)?);
                }
            }
            ConvertedAttr {
                value: mk_list(cts.iter().map(|c| target_value(c.clone())).collect()),
                deps: cts,
                split: None,
            }
        }
        AttrValue::LabelKeyedStrDict(items) => {
            let mut cts = Vec::new();
            let mut entries: Vec<(Value, Value)> = Vec::new();
            let mut seen_labels: BTreeSet<Label> = BTreeSet::new();
            for (l, s) in items {
                let ct = resolve(l)?;
                let dep_lbl = ct.dependency_label().clone();
                if !seen_labels.insert(dep_lbl.clone()) {
                    return Err(format!("Duplicate key '{}' in attribute '{}'", dep_lbl.canonical_form(), attr.name));
                }
                entries.push((target_value(ct.clone()), Value::String(s.clone())));
                cts.push(ct);
            }
            ConvertedAttr { value: mk_dict(entries), deps: cts, split: None }
        }
        AttrValue::Output(None) => ConvertedAttr { value: Value::None, deps: vec![], split: None },
        AttrValue::Output(Some(l)) => ConvertedAttr { value: file_value(&out_art(l)), deps: vec![], split: None },
        AttrValue::OutputList(ls) => ConvertedAttr {
            value: mk_list(ls.iter().map(|l| file_value(&out_art(l))).collect()),
            deps: vec![],
            split: None,
        },
        AttrValue::Select(_) | AttrValue::Unset => return Err(format!("internal error: unresolved select() in attribute '{}'", attr.name)),
    })
}

/// Whether the materializer rule declared `name` itself in `attrs` (implicit attributes such as
/// `applicable_licenses` and private allowlists are not subject to the real-dependency check).
fn materializer_declares_attr(rule: &RuleInstance, name: &str) -> bool {
    rule.extra
        .rule_class
        .as_ref()
        .and_then(|rc| rc.starlark.as_ref())
        .and_then(|sp| sp.kwargs.get("attrs"))
        .is_some_and(|v| match v {
            Value::Dict(d) => d
                .lock()
                .unwrap()
                .items()
                .iter()
                .any(|(k, _)| matches!(k, Value::String(s) if s == name)),
            _ => false,
        })
}

/// Whether `rule` was declared with `materializer_rule(allow_real_deps = True)`.
fn materializer_allows_real_deps(rule: &RuleInstance) -> bool {
    rule.extra
        .rule_class
        .as_ref()
        .and_then(|rc| rc.starlark.as_ref())
        .and_then(|sp| sp.kwargs.get("_allow_real_deps"))
        .is_some_and(|v| matches!(v, Value::Bool(true)))
}

/// Whether `rule` was declared with `materializer_rule()`.
pub(crate) fn is_materializer_rule(rule: &RuleInstance) -> bool {
    rule.extra
        .rule_class
        .as_ref()
        .and_then(|rc| rc.starlark.as_ref())
        .and_then(|sp| sp.kwargs.get("_materializer_rule"))
        .is_some_and(|v| matches!(v, Value::Bool(true)))
}

const MATERIALIZED_DEPS_INFO: &str = "MaterializedDepsInfo";

/// `DormantDependency`: not an actual dependency, but the possibility of one.
pub fn dormant_dependency_value(label: &Label) -> Value {
    crate::starlark_rule::provider_instance("dormant_dependency", vec![("label", Value::Label(label.clone()))])
}

enum MaterializedDep {
    Target(Arc<ConfiguredTarget>),
    Dormant(Label),
}

/// The dependencies a materializer target returned in its `MaterializedDepsInfo`, if it is one.
fn materialized_deps(ct: &ConfiguredTarget) -> Result<Option<Vec<MaterializedDep>>, String> {
    let Some(Value::ProviderInstance { fields, .. }) = ct.providers.get(MATERIALIZED_DEPS_INFO) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for item in fields.get("deps").and_then(sequence).unwrap_or_default() {
        match &item {
            Value::ProviderInstance { provider_name, fields } if provider_name == "dormant_dependency" => {
                match fields.get("label") {
                    Some(Value::Label(l)) => out.push(MaterializedDep::Dormant(l.clone())),
                    _ => return Err("malformed DormantDependency".to_string()),
                }
            }
            other => match crate::objects::target_of(other) {
                Some(t) => out.push(MaterializedDep::Target(t)),
                None => return Err("MaterializedDepsInfo holds an unknown dependency".to_string()),
            },
        }
    }
    Ok(Some(out))
}

fn files_of_deps(deps: &[Arc<ConfiguredTarget>]) -> Vec<Artifact> {
    let mut out = Vec::new();
    for d in deps {
        out.extend(target_files(d));
    }
    dedup(out)
}


type AspectHook<'a> = dyn Fn(&str, Arc<ConfiguredTarget>, &BuildConfigurationKey) -> Result<Arc<ConfiguredTarget>, String> + 'a;

struct AttrBundle {
    attr_fields: BTreeMap<String, Value>,
    file_fields: BTreeMap<String, Value>,
    files_fields: BTreeMap<String, Value>,
    exe_fields: BTreeMap<String, Value>,
    outputs_fields: BTreeMap<String, Value>,
    deps_by_attr: BTreeMap<String, Vec<Arc<ConfiguredTarget>>>,
    predeclared: Vec<Artifact>,
    /// `ctx.split_attr`: attribute → (split key → target(s)).
    split_fields: BTreeMap<String, Value>,
    /// Non-fatal attribute errors recorded via `RuleContext.attributeError`.
    attr_errors: Vec<String>,
}

impl AttrBundle {
    fn attr_struct(&self) -> Value {
        Value::Struct(Arc::new(StructValue::new(self.attr_fields.clone())))
    }
}

/// Converts the attribute values of `rule` for the attribute schema `attrs` into the
/// `ctx.attr` / `ctx.file` / `ctx.files` / `ctx.executable` / `ctx.outputs` structs, resolving
/// dependencies (and applying the attributes' own `aspects`). `hook` additionally post-processes
/// every resolved dependency (used to propagate an aspect along its `attr_aspects`).
#[allow(clippy::too_many_arguments)]
fn convert_rule_attrs(
    rule: &RuleInstance,
    attrs: &BTreeMap<String, Attribute>,
    cfg: &BuildConfigurationKey,
    inputs: &AnalysisInputs,
    pkg_dir: &PathFragment,
    out_root: ArtifactRoot,
    wrap: &dyn Fn(String) -> String,
    hook: Option<&AspectHook>,
) -> Result<AttrBundle, String> {
    let _timing = zel_util::phase_timing::span("convert_rule_attrs");
    let mut attr_fields: BTreeMap<String, Value> = BTreeMap::new();
    let mut file_fields: BTreeMap<String, Value> = BTreeMap::new();
    let mut files_fields: BTreeMap<String, Value> = BTreeMap::new();
    let mut exe_fields: BTreeMap<String, Value> = BTreeMap::new();
    let mut outputs_fields: BTreeMap<String, Value> = BTreeMap::new();
    let mut deps_by_attr: BTreeMap<String, Vec<Arc<ConfiguredTarget>>> = BTreeMap::new();
    let mut split_fields: BTreeMap<String, Value> = BTreeMap::new();
    let mut predeclared: Vec<Artifact> = Vec::new();
    let mut attr_errors: Vec<String> = Vec::new();
    let resolver = inputs.resolver.clone();
    // Rule attribute values exposed to attribute transitions and computed defaults as `attr`.
    let raw_attrs = build_transition_attr_struct(rule, cfg, resolver.as_ref());
    let mut attr_order: Vec<&String> = attrs.keys().collect();
    attr_order.sort_by(|a, b| {
        // `DependencyMapProducer`: materializers run after the `for_dependency_resolution`
        // attributes they read have been resolved.
        let (ma, mb) = (attrs[*a].materializer.is_some(), attrs[*b].materializer.is_some());
        if ma != mb {
            return ma.cmp(&mb);
        }
        match (a.starts_with('_'), b.starts_with('_')) {
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            _ => match (rule.extra.rule_class.as_ref().and_then(|rc| rc.attr_order.iter().position(|x| x == *a)),
                        rule.extra.rule_class.as_ref().and_then(|rc| rc.attr_order.iter().position(|x| x == *b))) {
                (Some(pa), Some(pb)) => pa.cmp(&pb),
                _ => a.cmp(b),
            },
        }
    });
    for name in attr_order {
        let attr = &attrs[name];
        // Aspects (the `hook` callers) see `aspect_hints` in `ctx.rule.attr`; rules do not.
        if HIDDEN_ATTRS.contains(&name.as_str()) && !(name == "aspect_hints" && hook.is_some()) {
            continue;
        }
        let explicit = if name == "name" {
            Some(AttrValue::Str(rule.label.name().to_string()))
        } else {
            rule.extra.attr_values.get(name).cloned()
        };
        let default_value = || -> Result<AttrValue, String> {
            Ok(match &attr.late_bound {
                Some((frag, opt)) => {
                    let l = crate::fragments::late_bound_label(frag, opt, cfg);
                    match attr.ty {
                        AttrType::LabelList => AttrValue::LabelList(l.into_iter().collect()),
                        _ => AttrValue::Label(l),
                    }
                }
                None if attr.materializer.is_some() => {
                    run_materializer(attr, rule, attrs, &attr_fields, inputs).map_err(wrap)?
                }
                None => match &attr.computed_default {
                    Some(Value::UserFunction(_)) => {
                        let cases = rule.extra.computed_defaults.get(name).ok_or_else(|| {
                            wrap(format!("computed default of attribute '{name}' was not precomputed"))
                        })?;
                        let mut result = None;
                        for (inputs, value) in cases {
                            let mut matches = true;
                            for (input_name, expected) in inputs {
                                let input = rule.attr_or_default(input_name).ok_or_else(|| {
                                    wrap(format!("missing computed default input '{input_name}'"))
                                })?;
                                let resolved = crate::select::resolve_select(
                                    &input, input_name, rule, cfg, resolver.as_ref(),
                                ).map_err(wrap)?;
                                if resolved != *expected {
                                    matches = false;
                                    break;
                                }
                            }
                            if matches {
                                result = Some(value.clone());
                                break;
                            }
                        }
                        result.ok_or_else(|| wrap(format!("no precomputed default for attribute '{name}'")))?
                    }
                    Some(f) => computed_default_value(f, name, rule).map_err(wrap)?,
                    None => attr.default_value(),
                },
            })
        };
        let av = if let Some(v) = explicit {
            let resolved = crate::select::resolve_select_unset(&v, name, rule, cfg, resolver.as_ref()).map_err(wrap)?;
            if matches!(resolved, AttrValue::Unset) {
                if attr.mandatory {
                    return Err(wrap(format!("missing value for mandatory attribute '{name}' in '{}' rule", rule.rule_class)));
                }
                crate::select::resolve_default_value(&default_value()?, name, rule, cfg, resolver.as_ref()).map_err(wrap)?
            } else {
                resolved
            }
        } else {
            crate::select::resolve_default_value(&default_value()?, name, rule, cfg, resolver.as_ref()).map_err(wrap)?
        };
        if attr.non_empty {
            let is_empty = match &av {
                AttrValue::LabelList(l) | AttrValue::OutputList(l) => l.is_empty(),
                AttrValue::StrList(l) => l.is_empty(),
                AttrValue::IntList(l) => l.is_empty(),
                AttrValue::StrDict(d) => d.is_empty(),
                AttrValue::StrListDict(d) => d.is_empty(),
                AttrValue::LabelKeyedStrDict(d) => d.is_empty(),
                AttrValue::StrKeyedLabelDict(d) => d.is_empty(),
                _ => false,
            };
            if is_empty {
                attr_errors.push(wrap(format!("in {name} attribute of {} rule {}: attribute must be non empty", rule.rule_class, rule.label.canonical_form())));
            }
        }
        if matches!(attr.ty, AttrType::LabelList) {
            if let AttrValue::LabelList(ls) = &av {
                let mut seen = BTreeSet::new();
                for l in ls {
                    if !seen.insert(l) {
                        attr_errors.push(wrap(format!("in {name} attribute of {} rule {}: Label '{}' is duplicated", rule.rule_class, rule.label.canonical_form(), l.canonical_form())));
                    }
                }
            }
        }
        let conv = attr_to_value(attr, &av, rule, cfg, inputs, pkg_dir, out_root, Some(&raw_attrs), hook).map_err(wrap)?;
        let skyname = name
            .strip_prefix('$')
            .or_else(|| name.strip_prefix(':'))
            .map(|r| format!("_{r}"))
            .unwrap_or_else(|| name.clone());
        let expose_starlark = !matches!(attr.ty, AttrType::Tristate)
            && name != "exec_group_compatible_with"
            && is_valid_starlark_ident(&skyname)
            && !attr_fields.contains_key(&skyname);
        // Output attributes are `Label`s in `ctx.attr` (`StarlarkAttributesCollection` converts
        // only dependency attributes); `ctx.outputs` has the Files.
        let mut attr_override: Option<Value> = None;
        match attr.ty {
            AttrType::Label | AttrType::LabelList | AttrType::LabelKeyedStringDict | AttrType::StringKeyedLabelDict | AttrType::LabelListDict => {
                let files = files_of_deps(&conv.deps);
                if expose_starlark {
                    files_fields.insert(skyname.clone(), mk_list(files.iter().map(file_value).collect()));
                }
                if attr.allow_single_file && expose_starlark {
                    let single = if files.len() == 1 {
                        let f = &files[0];
                        if !f.is_tree_artifact {
                            if let zel_packages::attr::FileTypes::Extensions(exts) = &attr.allowed_files {
                                if !exts.is_empty() && !exts.iter().any(|e| f.exec_path.path_string().ends_with(e.as_str())) {
                                    attr_errors.push(wrap(format!(
                                        "in {name} attribute of {} rule {}: '{}' does not match expected type: {}",
                                        rule.rule_class,
                                        rule.label.canonical_form(),
                                        f.exec_path,
                                        exts.join(", ")
                                    )));
                                }
                            }
                        }
                        Some(f.clone())
                    } else if conv.deps.is_empty() {
                        None
                    } else {
                        attr_errors.push(wrap(format!(
                            "'{}' produces {} files, but attribute '{name}' of rule {} requires exactly one",
                            conv.deps[0].label.canonical_form(),
                            files.len(),
                            rule.label.canonical_form()
                        )));
                        None
                    };
                    file_fields.insert(skyname.clone(), single.as_ref().map(file_value).unwrap_or(Value::None));
                }
                if attr.executable && matches!(attr.ty, AttrType::Label) && expose_starlark {
                    let exe = match conv.deps.first() {
                        None => Value::None,
                        Some(d) => match &d.default_info.executable {
                            Some(e) => file_value(e),
                            // FilesToRunProvider.fromSingleExecutableArtifact: a file target is its own executable.
                            None if matches!(d.actual_rule_class_name(), "source file" | "generated file")
                                && d.default_info.files.len() == 1 =>
                            {
                                file_value(&d.default_info.files[0])
                            }
                            None => {
                                attr_errors.push(wrap(format!(
                                    "'{}' does not have mandatory executable output for attribute '{name}'",
                                    d.label.canonical_form()
                                )));
                                Value::None
                            }
                        },
                    };
                    exe_fields.insert(skyname.clone(), exe);
                }
                deps_by_attr.insert(name.clone(), conv.deps.clone());
            }
            AttrType::Output | AttrType::OutputList => {
                if expose_starlark {
                    outputs_fields.insert(skyname.clone(), conv.value.clone());
                }
                attr_override = match &av {
                    AttrValue::Output(Some(l)) => Some(Value::Label(l.clone())),
                    AttrValue::OutputList(ls) => {
                        Some(mk_list(ls.iter().map(|l| Value::Label(l.clone())).collect()))
                    }
                    _ => None,
                };
                for v in sequence(&conv.value).unwrap_or_else(|| vec![conv.value.clone()]) {
                    if let Some(a) = artifact_of(&v) {
                        predeclared.push(a);
                    }
                }
            }
            _ => {}
        }
        if expose_starlark {
            if let Some(sv) = &conv.split {
                split_fields.insert(skyname.clone(), sv.clone());
            }
            attr_fields.insert(skyname, attr_override.unwrap_or(conv.value));
        }
    }
    Ok(AttrBundle { attr_fields, file_fields, files_fields, exe_fields, outputs_fields, deps_by_attr, predeclared, split_fields, attr_errors })
}

/// `StarlarkMaterializer.resolve`: runs an attribute materializer with a `ctx` exposing the rule's
/// label and the attributes that are not dependencies or are marked `for_dependency_resolution`,
/// and turns the returned `DormantDependency` objects into the attribute's value.
fn run_materializer(
    attr: &Attribute,
    rule: &RuleInstance,
    attrs: &BTreeMap<String, Attribute>,
    attr_fields: &BTreeMap<String, Value>,
    inputs: &AnalysisInputs,
) -> Result<AttrValue, String> {
    let Some(func) = &attr.materializer else {
        return Ok(attr.default_value());
    };
    let mut visible: BTreeMap<String, Value> = BTreeMap::new();
    for (name, a) in attrs {
        let is_dependency = !a.dormant
            && matches!(
                a.ty,
                AttrType::Label
                    | AttrType::LabelList
                    | AttrType::LabelKeyedStringDict
                    | AttrType::StringKeyedLabelDict
                    | AttrType::LabelListDict
            );
        if (is_dependency && !a.for_dependency_resolution) || a.materializer.is_some() {
            continue;
        }
        let skyname = name
            .strip_prefix('$')
            .or_else(|| name.strip_prefix(':'))
            .map(|r| format!("_{r}"))
            .unwrap_or_else(|| name.clone());
        if let Some(v) = attr_fields.get(&skyname) {
            visible.insert(skyname, v.clone());
        }
    }
    let ctx_value = mk_struct(vec![
        ("attr", Value::Struct(Arc::new(StructValue::new(visible)))),
        ("label", Value::Label(rule.label.clone())),
    ]);
    let mut ectx = EvalContext::default();
    ectx.semantics.experimental_sibling_repository_layout = inputs.sibling_repository_layout;
    ectx.thread.semantics.experimental_sibling_repository_layout = inputs.sibling_repository_layout;
    // Materializers read providers of analyzed `for_dependency_resolution` dependencies.
    ectx.host = Some(Arc::new(|_, name, pos, _| match name {
        "index:target" if pos.len() == 2 => {
            target_provider_lookup(&pos[0], &pos[1])
        }
        other => Err(StarlarkError(format!(
            "'{other}' is not available in materializers"
        ))),
    }));
    let result = ectx
        .call_value(func.clone(), vec![ctx_value], BTreeMap::new())
        .map_err(|e| {
            format!(
                "Error while evaluating materializer on attribute '{}' of target '{}': {}",
                attr.name,
                rule.label.canonical_form(),
                e.0
            )
        })?;
    let dormant_label = |v: &Value| -> Result<Label, String> {
        match v {
            Value::ProviderInstance { provider_name, fields } if provider_name == "dormant_dependency" => {
                match fields.get("label") {
                    Some(Value::Label(l)) => Ok(l.clone()),
                    _ => Err("malformed DormantDependency".to_string()),
                }
            }
            other => Err(format!(
                "got {} for return value of materializer, want DormantDependency",
                type_name(other)
            )),
        }
    };
    let wrap = |e: String| {
        format!(
            "Error while evaluating materializer on attribute '{}' of target '{}': {e}",
            attr.name,
            rule.label.canonical_form()
        )
    };
    match attr.ty {
        AttrType::Label => match &result {
            Value::None => Ok(AttrValue::Label(None)),
            other => match dormant_label(other) {
                Ok(l) => Ok(AttrValue::Label(Some(l))),
                Err(_) => Err(wrap("Expected a single dormant dependency or None".to_string())),
            },
        },
        AttrType::LabelList => {
            let items = sequence(&result).ok_or_else(|| {
                wrap(format!(
                    "got {} for return value of materializer, want sequence",
                    type_name(&result)
                ))
            })?;
            let labels = items.iter().map(dormant_label).collect::<Result<Vec<_>, _>>().map_err(wrap)?;
            Ok(AttrValue::LabelList(labels))
        }
        _ => Err("internal error: materializer on a non-label attribute".to_string()),
    }
}

/// Builds the Starlark `attr` struct passed to rule-level and attribute-level transitions.
pub fn build_transition_attr_struct(
    rule: &RuleInstance,
    cfg: &BuildConfigurationKey,
    resolver: &dyn DepResolver,
) -> Value {
    use zel_packages::AttrValue as A;
    let rc_attrs = rule
        .extra
        .rule_class
        .as_ref()
        .map(|rc| rc.attrs.clone())
        .unwrap_or_default();
    let mut names: Vec<String> = rc_attrs.keys().cloned().collect();
    for k in rule.extra.attr_values.keys() {
        if !names.contains(k) {
            names.push(k.clone());
        }
    }
    let mut af = BTreeMap::new();
    af.insert(
        "name".to_string(),
        Value::String(rule.label.name().to_string()),
    );
    for k in names {
        if k == "name" {
            continue;
        }
        let v = match rule.extra.attr_values.get(&k) {
            Some(v) => v.clone(),
            None => match rc_attrs.get(&k) {
                Some(a) => a.default_value(),
                None => continue,
            },
        };
        let v = match &v {
            A::Select(_) => match crate::select::resolve_select(&v, &k, rule, cfg, resolver) {
                Ok(r) => r,
                Err(_) => continue,
            },
            _ => v,
        };
        let val = match &v {
            A::Str(x) => Value::String(x.clone()),
            A::Bool(b) => Value::Bool(*b),
            A::Int(i) => Value::Int(BigInt::from_i64(*i)),
            A::BigInt(i) => Value::Int(i.clone()),
            A::Tristate(t) => Value::Int(BigInt::from_i64(*t as i64)),
            A::Label(None) | A::Output(None) => Value::None,
            A::Label(Some(l)) | A::Output(Some(l)) => Value::Label(l.clone()),
            A::LabelList(l) | A::OutputList(l) => {
                mk_list(l.iter().cloned().map(Value::Label).collect())
            }
            A::StrList(l) => mk_list(l.iter().cloned().map(Value::String).collect()),
            A::IntList(l) => mk_list(l.iter().copied().map(|i| Value::Int(BigInt::from_i64(i))).collect()),
            A::StrDict(d) => mk_dict(
                d.iter()
                    .map(|(a, b)| (Value::String(a.clone()), Value::String(b.clone())))
                    .collect(),
            ),
            A::StrListDict(d) => mk_dict(
                d.iter()
                    .map(|(a, bs)| {
                        (
                            Value::String(a.clone()),
                            mk_list(bs.iter().cloned().map(Value::String).collect()),
                        )
                    })
                    .collect(),
            ),
            A::LabelListDict(d) => mk_dict(
                d.iter()
                    .map(|(a, bs)| {
                        (
                            Value::String(a.clone()),
                            mk_list(bs.iter().cloned().map(Value::Label).collect()),
                        )
                    })
                    .collect(),
            ),
            A::LabelKeyedStrDict(d) => mk_dict(
                d.iter()
                    .map(|(a, b)| (Value::Label(a.clone()), Value::String(b.clone())))
                    .collect(),
            ),
            A::StrKeyedLabelDict(d) => mk_dict(
                d.iter()
                    .map(|(a, b)| (Value::String(a.clone()), Value::Label(b.clone())))
                    .collect(),
            ),
            A::Select(_) | A::Unset => continue,
        };
        let skyname = k
            .strip_prefix('$')
            .or_else(|| k.strip_prefix(':'))
            .map(|r| format!("_{r}"))
            .unwrap_or(k);
        af.entry(skyname).or_insert(val);
    }
    Value::Struct(Arc::new(StructValue::new(af)))
}

/// Constructs a keep-going `ConfiguredTarget` carrying `AnalysisFailureInfo` when
/// `--allow_analysis_failures` is enabled (`RuleConfiguredTargetBuilder` failure path).
pub fn make_analysis_failure_target(
    label: &Label,
    cfg: &BuildConfigurationKey,
    rule_class: &str,
    testonly: bool,
    is_test: bool,
    own_msg: Option<String>,
    transitive: Vec<Arc<Depset>>,
) -> ConfiguredTarget {
    let direct = match own_msg {
        Some(m) => vec![analysis_failure_value(label.clone(), m)],
        None => Vec::new(),
    };
    let causes = Value::Depset(Arc::new(
        Depset::new(DepsetOrder::Default, direct, transitive)
            .expect("analysis_failure values are hashable"),
    ));
    let mut ct = ConfiguredTarget::new(label.clone(), cfg.clone(), rule_class.to_string());
    ct.providers.insert(
        "DefaultInfo".to_string(),
        default_info_provider(&[], Runfiles::default(), Runfiles::default(), None),
    );
    ct.providers.insert(
        "OutputGroupInfo".to_string(),
        Value::ProviderInstance {
            provider_name: "OutputGroupInfo".to_string(),
            fields: BTreeMap::new().into(),
        },
    );
    ct.providers.insert(
        "AnalysisFailureInfo".to_string(),
        provider_instance("AnalysisFailureInfo", vec![("causes", causes)]),
    );
    ct.testonly = testonly;
    ct.is_test = is_test;
    ct
}

/// Analyses a Starlark-defined rule: runs its `implementation` with a real `ctx`.
pub fn analyze_starlark_rule(
    rule: &RuleInstance,
    cfg: &BuildConfigurationKey,
    inputs: AnalysisInputs,
) -> Result<ConfiguredTarget, String> {
    zel_util::cancel::check_interrupted().map_err(str::to_string)?;
    let rc = rule
        .extra
        .rule_class
        .clone()
        .ok_or_else(|| format!("rule {} has no rule class", rule.label))?;
    let spec: Arc<StarlarkRuleSpec> = rc
        .starlark
        .clone()
        .ok_or_else(|| format!("rule class '{}' is not defined in Starlark", rc.name))?;
    let label = rule.label.clone();
    let prefix = match &rule.extra.location {
        Some(l) => format!("{l}: in {} rule {}: ", rc.name, label.canonical_form()),
        None => format!("in {} rule {}: ", rc.name, label.canonical_form()),
    };
    let wrap = |e: String| {
        if is_contextual_error(&e) {
            return e;
        }
        // Bazel prints the traceback on the line after `in <kind> rule <label>: `, without the
        // `<file>:<line>:<col>: ` position the evaluator puts in front of it.
        const TB: &str = ": Traceback (most recent call last):\n";
        if let Some(i) = e.find(TB) {
            let head = &e[..i];
            if !head.is_empty() && !head.contains(['\n', ' ']) {
                return format!("{prefix}\n{}", &e[i + 2..]);
            }
        }
        format!("{prefix}{e}")
    };
    let pkg_dir = label.package_identifier().package_fragment().clone();
    let output_to_genfiles = spec.kwargs.get("output_to_genfiles").map(zel_starlark::Value::is_truthy).unwrap_or(false);
    let out_root = if output_to_genfiles { cfg.genfiles_root() } else { ArtifactRoot::Bin };
    let mut exec_groups: BTreeSet<String> = match spec.kwargs.get("exec_groups") {
        Some(Value::Dict(d)) => d.lock().unwrap().items().into_iter().filter_map(|(k, _)| k.as_str().map(str::to_string)).collect(),
        _ => BTreeSet::new(),
    };
    if rc.is_test {
        exec_groups.insert("test".to_string());
    }
    exec_groups.extend(inputs.exec_group_platforms.keys().cloned());
    exec_groups.extend(inputs.exec_group_toolchains.keys().cloned());

    // 1. Attributes.
    if rc.is_test {
        let mut trimmed = cfg.clone();
        trimmed.keep_test = false;
        if let Ok(tt) = Label::parse_canonical("@bazel_tools//tools/test:default_test_toolchain_type") {
            if let Ok(ct) = inputs.resolver.configured_target(&tt, &trimmed) {
                let _ = inputs.resolver.check_dependency(rule, "$toolchains", &ct);
            }
        }
        let has_resolved_test_tc = inputs
            .exec_group_toolchains
            .get("test")
            .is_some_and(|m| m.values().any(|v| !matches!(v, Value::None)));
        if !has_resolved_test_tc {
            if let Ok(empty_tc) = Label::parse_canonical("@bazel_tools//tools/test:empty_toolchain") {
                if let Ok(ct) = inputs.resolver.configured_target(&empty_tc, &trimmed) {
                    let _ = inputs.resolver.check_dependency(rule, "[toolchain dependency: test]", &ct);
                }
            }
        }
    }
    let allow_failure = cfg.bool_option("allow_analysis_failures", false);
    let is_analysis_test = spec
        .kwargs
        .get("analysis_test")
        .is_some_and(|v| matches!(v, Value::Bool(true)));
    let make_failure_target = |own_msg: Option<String>, transitive: Vec<Arc<Depset>>| {
        make_analysis_failure_target(
            &label,
            cfg,
            &rule.rule_class,
            rule.testonly,
            rc.is_test,
            own_msg,
            transitive,
        )
    };

    let AttrBundle {
        attr_fields,
        file_fields,
        files_fields,
        exe_fields,
        mut outputs_fields,
        deps_by_attr,
        mut predeclared,
        split_fields,
        attr_errors,
    } = match convert_rule_attrs(rule, &rc.attrs, cfg, &inputs, &pkg_dir, out_root, &wrap, None) {
        Ok(b) => b,
        Err(e) => {
            if allow_failure && !is_analysis_test {
                return Ok(make_failure_target(Some(e), Vec::new()));
            }
            return Err(e);
        }
    };
    // `BaseRuleClasses.TestBaseRule`: the hidden test tool attributes are prerequisites (exec
    // configuration) of every test rule; resolving them records the dependency edges (and the
    // transitive packages / actions of the tools) like Bazel's dependency resolution does.
    if rc.is_test {
        let mut implicit: BTreeMap<String, Attribute> = BTreeMap::new();
        for n in [
            "$test_wrapper",
            "$xml_writer",
            "$test_runtime",
            "$test_setup_script",
            "$xml_generator_script",
            "$collect_coverage_script",
            ":coverage_support",
        ] {
            if !rc.attrs.contains_key(n) {
                if let Some(a) = rc.implicit.get(n) {
                    let mut a = a.clone();
                    a.cfg_exec = true;
                    a.cfg_exec_group = Some("test".to_string());
                    implicit.insert(n.to_string(), a);
                }
            }
        }
        if !implicit.is_empty() {
            let _ = convert_rule_attrs(rule, &implicit, cfg, &inputs, &pkg_dir, out_root, &wrap, None);
        }
    }
    let cc_cov_script: Option<Artifact> = exe_fields.get("_collect_cc_coverage").and_then(artifact_of);
    // Loading is the source of truth for both static and callback outputs.
    for (key, labels) in &rule.extra.implicit_outputs {
        let [output] = labels.as_slice() else {
            return Err(wrap(format!("implicit output '{key}' must expand to exactly one file")));
        };
        let a = Artifact::derived_in_root_with_layout(
            &cfg.mnemonic(),
            out_root,
            pkg_dir.get_relative_str(output.name()),
            label.clone(),
            inputs.sibling_repository_layout,
        );
        outputs_fields.insert(key.clone(), file_value(&a));
        predeclared.push(a);
    }
    let default_executable = if rc.is_executable || rc.is_test {
        Some(Artifact::derived_in_root_with_layout(
            &cfg.mnemonic(),
            out_root,
            // `createOutputArtifactScriptForAnalysisTest`: `.cmd` on a Windows execution platform.
            pkg_dir.get_relative_str(&if is_analysis_test && cfg!(windows) {
                format!("{}.cmd", label.name())
            } else {
                label.name().to_string()
            }),
            label.clone(),
            inputs.sibling_repository_layout,
        ))
    } else {
        None
    };

    // 2. Make variables.
    let mut make_vars = BTreeMap::new();
    make_vars.insert("COMPILATION_MODE".to_string(), cfg.compilation_mode.clone());
    make_vars.insert("BINDIR".to_string(), format!("bazel-out/{}/bin", cfg.mnemonic()));
    make_vars.insert("GENDIR".to_string(), format!("bazel-out/{}/{}", cfg.mnemonic(), if cfg.has_separate_genfiles_directory() { "genfiles" } else { "bin" }));
    make_vars.insert("TARGET_CPU".to_string(), inputs.target_cpu.clone().unwrap_or_else(|| cfg.cpu.clone()));
    for (k, v) in &inputs.extra_make_variables {
        make_vars.insert(k.clone(), v.clone());
    }
    // `--define` values are Make variables too.
    for (k, v) in &cfg.user_defines {
        make_vars.insert(k.clone(), v.clone());
    }

    // The resolved (`select()`ed) `expect_failure` of this configuration.
    let expect_failure = match attr_fields.get("expect_failure") {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let st = Arc::new(CtxState {
        rule: rule.clone(),
        label: label.clone(),
        cfg: cfg.clone(),
        inputs,
        pkg_dir: pkg_dir.clone(),
        output_to_genfiles,
        exec_groups,
        deps: deps_by_attr,
        attr_struct: Value::Struct(Arc::new(StructValue::new(attr_fields))),
        file_struct: Value::Struct(Arc::new(StructValue::new(file_fields))),
        files_struct: Value::Struct(Arc::new(StructValue::new(files_fields))),
        executable_struct: Value::Struct(Arc::new(StructValue::new(exe_fields))),
        outputs_struct: Value::Struct(Arc::new(StructValue::new(outputs_fields))),
        predeclared,
        label_list_attrs: rc
            .attrs
            .iter()
            .filter(|(_, a)| matches!(a.ty, AttrType::LabelList))
            .map(|(n, _)| n.clone())
            .collect(),
        default_executable,
        default_executable_accessed: Mutex::new(false),
        actions: Mutex::new(Vec::new()),
        graph: Mutex::new(ActionGraph::new()),
        declared_trees: Mutex::new(BTreeSet::new()),
        declared_files: Mutex::new(BTreeSet::new()),
        declared_artifacts: Mutex::new(Vec::new()),
        artifact_origins: Mutex::new(BTreeMap::new()),
        rule_errors: Mutex::new(attr_errors),
        required_defines: Arc::new(Mutex::new(Vec::new())),
        make_vars,
        frozen: Mutex::new(false),
        ctx_id: crate::starlark_rule::next_ctx_id(),
        rule_struct: None,
        aspect_ids: Vec::new(),
        aspect_fragments: Vec::new(),
        aspect_toolchains_declared: Vec::new(),
        base_toolchains: BTreeMap::new(),
        base_exec_groups: BTreeSet::new(),
        base_exec_group_toolchains: BTreeMap::new(),
        base_exec_group_platforms: BTreeMap::new(),
        split_attr: Value::Struct(Arc::new(StructValue::new(split_fields))),
        in_subrule: std::sync::atomic::AtomicBool::new(false),
        configurations: Default::default(),
        subrule_scopes: Default::default(),
        aspect_subrules: Vec::new(),
        super_state: Default::default(),
    });

    if let Err(e) = crate::fragments::validate_declared_fragments(&declared_fragments(&st), &st.cfg)
    {
        let wrapped = wrap(e);
        if allow_failure && !is_analysis_test {
            return Ok(make_failure_target(Some(wrapped), Vec::new()));
        }
        return Err(wrapped);
    }
    let mut dep_failure_sets: Vec<Arc<Depset>> = Vec::new();
    if allow_failure && !is_analysis_test {
        for dep_list in st.deps.values() {
            for dep in dep_list {
                if let Some(Value::ProviderInstance { fields, .. }) =
                    dep.providers.get("AnalysisFailureInfo")
                {
                    if let Some(Value::Depset(ds)) = fields.get("causes") {
                        dep_failure_sets.push(Arc::clone(ds));
                    }
                }
            }
        }
    }
    if allow_failure && !is_analysis_test && !dep_failure_sets.is_empty() {
        return Ok(make_failure_target(None, dep_failure_sets));
    }

    // 3. Run the implementation function.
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
    let ret = {
        let _timing = zel_util::phase_timing::span("starlark_rule_impl");
        ectx.call_value(spec.implementation.clone(), vec![Value::Host("ctx".into(), st.ctx_id.clone())], BTreeMap::new())
    };
    // `StarlarkRuleContext.close()`: an extended rule's implementation must call `ctx.super()`.
    if ret.is_ok()
        && !is_analysis_test
        && !spec.parent_implementations.is_empty()
        && !st.super_state.lock().unwrap().called
    {
        st.rule_errors
            .lock()
            .unwrap()
            .push("'super' was not called.".to_string());
    }
    *st.frozen.lock().unwrap() = true;
    ectx.mutability.freeze();
    // `StarlarkRuleConfiguredTargetUtil.evalRule`: `expect_failure` (a regex the failure message
    // must match in full) turns an expected implementation error into an empty target.
    let expected_failure_hit = !expect_failure.is_empty()
        && matches!(&ret, Err(e) if zel_util::java_regex::Regex::new(&expect_failure)
            .is_ok_and(|re| re.full_match(eval_error_message(&e.0))));
    let ret = if expected_failure_hit { Ok(Value::None) } else { ret };
    let ret = match ret {
        Ok(v) => v,
        Err(e) => {
            if allow_failure && !is_analysis_test {
                return Ok(make_failure_target(Some(e.0), dep_failure_sets));
            }
            return Err(wrap(e.0));
        }
    };
    ret.freeze();
    // The implementation was expected to fail but did not.
    if !expect_failure.is_empty() && !expected_failure_hit && st.rule_errors.lock().unwrap().is_empty() {
        return Err(wrap(format!("Expected failure not found: {expect_failure}")));
    }

    // `RuleConfiguredTargetBuilder.build()`: allowlist checkers run once the implementation
    // succeeded, so dependency, visibility and implementation errors are reported first.
    if let Err(e) = st.inputs.resolver.check_rule_allowlists(rule) {
        if allow_failure && !is_analysis_test {
            return Ok(make_failure_target(Some(e), dep_failure_sets));
        }
        return Err(wrap(e));
    }

    // `RuleConfiguredTargetBuilder.build()`: a rule with an `analysis_test_transition` attribute
    // may only have so many transitive dependencies.
    if rc.attrs.values().any(|a| {
        matches!(&a.cfg_transition, Some(Value::Struct(t)) if t.fields.contains_key("_analysis_test_transition"))
    }) {
        let limit = cfg
            .option_str("analysis_testing_deps_limit")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(2000);
        if let Some(count) = st.inputs.resolver.transitive_analysis_test_label_count(&label, cfg) {
            if count as i64 > limit {
                return Err(wrap(format!(
                    "analysis test rule exceeded maximum dependency edge count. Count: {count}. Limit is {limit}. This limit is imposed on analysis test rules which use analysis_test_transition attribute transitions. Exceeding this limit indicates either the analysis_test has too many dependencies, or the underlying toolchains may be large. Try decreasing the number of test dependencies, (Analysis tests should not be very large!) or, if possible, try not using configuration transitions. If underlying toolchain size is to blame, it might be worth considering increasing --analysis_testing_deps_limit. (Beware, however, that large values of this flag can lead to no safeguards against giant test suites that can lead to Out Of Memory exceptions in the build server.)"
                )));
            }
        }
    }

    // 4. Providers.
    match finish_target(&st, &rc, rule, cfg, ret) {
        Ok(mut ct) => {
            ct.collect_cc_coverage = cc_cov_script;
            Ok(ct)
        }
        Err(e) => {
            if allow_failure && !is_analysis_test {
                Ok(make_failure_target(Some(e), dep_failure_sets))
            } else {
                Err(wrap(e))
            }
        }
    }
}

/// Evaluates built-in computed defaults that depend on analysis-specific behavior.
fn computed_default_value(
    f: &Value,
    name: &str,
    rule: &RuleInstance,
) -> Result<AttrValue, String> {
    if let Value::BuiltinFunction(bn) = f {
        if bn == "cc_internal.stl_computed_default_fn" {
            let has_stl_tag = rule
                .attrs
                .get("tags")
                .is_some_and(|v| {
                    zel_builtins::cc_features::items(v)
                        .iter()
                        .any(|t| t.as_str() == Some("__CC_STL__"))
                });
            return if has_stl_tag {
                Ok(AttrValue::Label(None))
            } else {
                let lbl = Label::parse_canonical("@@//third_party/stl")
                    .map_err(|e| e.to_string())?;
                Ok(AttrValue::Label(Some(lbl)))
            };
        }
    }
    Err(format!("attribute '{name}': invalid computed default"))
}

fn provider_key(v: &Value) -> Result<String, String> {
    match v {
        Value::ProviderInstance { provider_name, .. } => {
            // An instance created while its .bzl was still loading carries the placeholder key;
            // the provider has been exported since (module-level instances like
            // _DEFAULT = MyInfo(...)).
            let resolved = zel_packages::provider::resolve_instance_key(provider_name);
            let provider_name = &resolved;
            if provider_name.starts_with("%anonymous#") {
                return Err("The rule implementation function returned an instance of an unnamed provider. A provider becomes named by being assigned to a global variable in a .bzl file.".into());
            }
            Ok(provider_name.clone())
        }
        other => Err(format!(
            "Rule should return a struct or a list, but got {}",
            type_name(other)
        )),
    }
}

fn get_field<'a, F: zel_util::compact_map::FieldLookup<Value>>(
    fields: &'a F,
    k: &str,
) -> Option<&'a Value> {
    match fields.field(k) {
        Some(Value::None) | None => None,
        Some(v) => Some(v),
    }
}

fn finish_target(
    st: &Arc<CtxState>,
    rc: &Arc<zel_packages::RuleClass>,
    rule: &RuleInstance,
    cfg: &BuildConfigurationKey,
    ret: Value,
) -> Result<ConfiguredTarget, String> {
    let label = &st.label;
    let mut declared: BTreeMap<String, Value> = BTreeMap::new();
    match &ret {
        Value::None => {}
        Value::ProviderInstance { .. } => {
            declared.insert(provider_key(&ret)?, ret.clone());
        }
        Value::List(_) | Value::Tuple(_) => {
            for p in sequence(&ret).unwrap() {
                if !matches!(p, Value::ProviderInstance { .. }) {
                    return Err(format!(
                        "expected value of type 'Info' for result of rule implementation function but got {} instead",
                        type_name(&p)
                    ));
                }
                let k = provider_key(&p)?;
                if declared.insert(k.clone(), p).is_some() {
                    return Err(format!("Multiple conflicting returned providers with key {k}"));
                }
            }
        }
        Value::Struct(_) => {
            return Err("Returning a struct from a rule implementation function is deprecated.".to_string())
        }
        other => return Err(format!("Rule should return a struct or a list, but got {}", type_name(other))),
    }
    if is_materializer_rule(rule) && !(declared.len() == 1 && declared.contains_key(MATERIALIZED_DEPS_INFO)) {
        let mut names = Vec::new();
        for p in sequence(&ret).unwrap_or_else(|| vec![ret.clone()]) {
            if let Ok(k) = provider_key(&p) {
                names.push(zel_packages::provider::provider_display_name(&k).to_string());
            }
        }
        return Err(format!(
            "Materializer rules must return exactly one MaterializedDepsInfo provider, but got [{}]",
            names.join(", ")
        ));
    }
    let analysis_test = rc
        .starlark
        .as_ref()
        .and_then(|s| s.kwargs.get("analysis_test"))
        .map(zel_starlark::Value::is_truthy)
        .unwrap_or(false);
    let mut analysis_test_exe: Option<Artifact> = None;
    if analysis_test && cfg.bool_option("evaluating_for_analysis_test", false) {
        // `RuleConfiguredTargetBuilder`: an analysis test below another analysis test's
        // `analysis_test_transition` is rejected.
        return Err(format!(
            "analysis_test rule '{}' cannot be transitively depended on by another analysis test rule",
            label.canonical_form()
        ));
    }
    if analysis_test {
        if !st.actions.lock().unwrap().is_empty() {
            return Err(format!(
                "The implementation of analysis test rule '{}' may not register actions; it must return AnalysisTestResultInfo",
                rule.rule_class
            ));
        }
        let Some(Value::ProviderInstance { fields, .. }) = declared.get("AnalysisTestResultInfo") else {
            return Err(format!(
                "The analysis test rule '{}' must return an AnalysisTestResultInfo provider",
                rule.rule_class
            ));
        };
        let success = match fields.get("success") {
            Some(Value::Bool(b)) => *b,
            other => {
                return Err(format!(
                    "in call to AnalysisTestResultInfo(), parameter 'success' got value of type '{}', want 'bool'",
                    other.map(type_name).unwrap_or("NoneType")
                ))
            }
        };
        let message = match fields.get("message") {
            Some(Value::String(m)) => m.clone(),
            other => {
                return Err(format!(
                    "in call to AnalysisTestResultInfo(), parameter 'message' got value of type '{}', want 'string'",
                    other.map(type_name).unwrap_or("NoneType")
                ))
            }
        };
        let exe = st.default_executable.clone().ok_or("analysis test rules must be executable")?;
        // A `.cmd` script for a Windows execution platform (run through `tw.exe`), `sh` elsewhere.
        let script = analysis_test_script(&message, success, cfg!(windows));
        let mut a = Action::new(
            label.clone(),
            "FileWrite",
            ActionKind::FileWrite { content: FileContent::Literal(script), is_executable: true },
        );
        a.progress_message = Some(format!("Creating analysis test script {}", exe.exec_path));
        a.outputs.push(exe.clone());
        st.register(a).map_err(|e| e.0)?;
        analysis_test_exe = Some(exe);
    }
    let mut test_exec_group: Option<String> = None;
    let mut test_execution_platform: Option<String> = None;
    if rc.is_test {
        let grp = match declared.get("ExecutionInfo") {
            Some(Value::ProviderInstance { fields, .. }) => match fields.get("exec_group") {
                Some(Value::String(g)) => g.clone(),
                _ => "test".to_string(),
            },
            _ => "test".to_string(),
        };
        if !st.exec_groups.contains(&grp) {
            return Err(format!(
                "Tried to set exec_group to '{grp}' which is not a valid exec_group."
            ));
        }
        test_execution_platform = st.inputs.exec_group_platforms.get(&grp).cloned();
        test_exec_group = Some(grp);
    }
    // `RunfilesSupport.computeArgs`: expanded `args` of an executable or test rule.
    let rule_args = if rc.is_executable || rc.is_test { expand_rule_args(st) } else { None };
    if !st.rule_errors.lock().unwrap().is_empty() {
        return Err(st.rule_errors.lock().unwrap().join("\n"));
    }
    st.validate_artifacts()?;
    let default_info = declared.remove("DefaultInfo");
    let run_environment = match declared.get("RunEnvironmentInfo") {
        Some(Value::ProviderInstance { fields, .. }) => {
            let mut env = BTreeMap::new();
            if let Some(Value::Dict(d)) = get_field(fields, "environment") {
                for (k, v) in d.lock().unwrap().items() {
                    match (k, v) {
                        (Value::String(k), Value::String(v)) => {
                            env.insert(k, v);
                        }
                        (k, v) => {
                            return Err(format!(
                                "expected dict of string to string for 'environment' of RunEnvironmentInfo, got {} to {}",
                                type_name(&k),
                                type_name(&v)
                            ))
                        }
                    }
                }
            } else if let Some(other) = get_field(fields, "environment") {
                return Err(format!(
                    "for 'environment' of RunEnvironmentInfo got value of type '{}', want 'dict'",
                    type_name(other)
                ));
            }
            let mut inherited = Vec::new();
            if let Some(v) = get_field(fields, "inherited_environment") {
                for x in sequence(v).ok_or_else(|| {
                    format!("for 'inherited_environment' of RunEnvironmentInfo got value of type '{}', want 'sequence'", type_name(v))
                })? {
                    match x {
                        Value::String(s) => inherited.push(s),
                        other => {
                            return Err(format!(
                                "expected string in 'inherited_environment' of RunEnvironmentInfo, got {}",
                                type_name(&other)
                            ))
                        }
                    }
                }
            }
            Some(crate::RunEnvironment { environment: env, inherited_environment: inherited })
        }
        _ => None,
    };
    let instrumented = match declared.get("InstrumentedFilesInfo") {
        Some(Value::ProviderInstance { fields, .. }) => {
            let files = |k: &str| -> Result<Vec<Artifact>, String> {
                match get_field(fields, k) {
                    Some(v) => files_in(v, k).map_err(|e| e.0),
                    None => Ok(Vec::new()),
                }
            };
            Some(crate::InstrumentedFiles {
                instrumented_files: files("instrumented_files")?,
                metadata_files: files("metadata_files")?,
                environment: match get_field(fields, "coverage_environment") {
                    Some(v @ Value::Dict(_)) => str_dict(v, "coverage_environment").map_err(|e| e.0)?,
                    _ => BTreeMap::new(),
                },
                support_files: files("coverage_support_files")?,
                baseline_coverage_files: files("baseline_coverage_files")?,
            })
        }
        _ => None,
    };
    let fields = match &default_info {
        Some(Value::ProviderInstance { fields, .. }) => {
            for k in fields.keys() {
                // Allow `files_to_run` on an already-materialized `DefaultInfo` forwarded from a
                // dependency (direct `DefaultInfo(files_to_run = ...)` calls are still rejected by
                // the Starlark constructor in `zel-starlark`).
                if !matches!(
                    k.as_str(),
                    "files"
                        | "runfiles"
                        | "data_runfiles"
                        | "default_runfiles"
                        | "executable"
                        | "files_to_run"
                ) {
                    return Err(format!("DefaultInfo() got unexpected keyword argument '{k}'"));
                }
            }
            fields.clone()
        }
        _ => BTreeMap::new().into(),
    };
    let is_exec_rule = rc.is_executable || rc.is_test;
    let rule_warnings: Vec<String> = Vec::new();
    if run_environment.is_some() && !is_exec_rule {
        let msg = format!(
            "in {} rule {}: Returning RunEnvironmentInfo from a non-executable, non-test target has no effect",
            rule.rule_class,
            label.canonical_form().trim_start_matches("@@")
        );
        return Err(msg);
    }
    let mut executable = match get_field(&fields, "executable") {
        Some(v) => Some(artifact_of(v).ok_or_else(|| {
            format!(
                "in call to DefaultInfo(), parameter 'executable' got value of type '{}', want 'File or NoneType'",
                type_name(v)
            )
        })?),
        None => None,
    };
    if executable.is_none() {
        executable = analysis_test_exe;
    }
    if let Some(e) = &executable {
        if e.owner_label != *label || e.is_source {
            return Err(format!(
                "'executable' provided by an executable rule '{}' should be created by the same rule.",
                rule.rule_class
            ));
        }
    }
    let accessed = *st.default_executable_accessed.lock().unwrap();
    if let (Some(e), true, true) = (&executable, is_exec_rule, accessed) {
        let d = st.default_executable.as_ref().unwrap();
        if e.exec_path != d.exec_path {
            return Err(format!(
                "The rule '{}' both accesses 'ctx.outputs.executable' and provides a different executable '{}'. Do not use 'ctx.output.executable'.",
                rule.rule_class,
                e.root_relative_path
            ));
        }
    }
    if executable.is_none() && is_exec_rule {
        if accessed {
            executable = st.default_executable.clone();
        } else {
            return Err(format!(
                "The rule '{}' is executable. It needs to create an executable File and pass it as the 'executable' parameter to the DefaultInfo it returns.",
                rule.rule_class
            ));
        }
    }

    // files
    let mut files_to_build: Vec<Artifact> = st.predeclared.clone();
    if let Some(e) = &executable {
        files_to_build.push(e.clone());
    }
    if let Some(f) = get_field(&fields, "files") {
        if !matches!(f, Value::Depset(_)) {
            return Err(format!(
                "in call to DefaultInfo(), parameter 'files' got value of type '{}', want 'depset or NoneType'",
                type_name(f)
            ));
        }
        files_to_build = files_in(f, "files").map_err(|e| e.0)?;
    }
    let files_to_build = dedup(files_to_build);

    // runfiles
    let rf = |k: &str| -> Result<Option<Runfiles>, String> {
        match get_field(&fields, k) {
            None => Ok(None),
            Some(v) => runfiles_of(v).map(|r| Some((*r).clone())).ok_or_else(|| {
                format!("in call to DefaultInfo(), parameter '{k}' got value of type '{}', want 'runfiles or NoneType'", type_name(v))
            }),
        }
    };
    let mut stateless = rf("runfiles")?;
    let data_rf = rf("data_runfiles")?;
    let default_rf = rf("default_runfiles")?;
    if stateless.is_some() && (data_rf.is_some() || default_rf.is_some()) {
        return Err("Cannot specify the provider 'runfiles' together with 'data_runfiles' or 'default_runfiles'".to_string());
    }
    if stateless.is_none() && data_rf.is_none() && default_rf.is_none() {
        stateless = Some(Runfiles::default());
    }
    let with_exe = |r: &Runfiles| -> Runfiles {
        match &executable {
            None => r.clone(),
            Some(e) => {
                // `Builder.addArtifact(executable).merge(runfiles)`: the executable is a direct
                // element next to the merged set.
                let mut m = Runfiles { artifacts: vec![e.clone()], ..Default::default() }.merge(r);
                m.nested = Runfiles::build_nested(std::slice::from_ref(e), vec![r.nested_set()]);
                m
            }
        }
    };
    let is_exec_or_test = executable.is_some() || rc.is_test;
    let (default_runfiles, data_runfiles) = match stateless {
        Some(s) => {
            let m = with_exe(&s);
            (m.clone(), m)
        }
        None => {
            let mut d = default_rf.unwrap_or_default();
            if is_exec_or_test {
                d = with_exe(&d);
            }
            (d, data_rf.unwrap_or_default())
        }
    };
    if rc.is_test && default_runfiles.is_empty() {
        return Err("Test rules have to define runfiles".to_string());
    }

    let build_manifests = cfg.bool_option("build_runfile_manifests", true);
    let mut runfiles_support = None;
    if is_exec_or_test && !default_runfiles.is_empty() && build_manifests {
        let exe = executable.clone().ok_or("executable must not be null")?;
        let manifest = Artifact::derived_in_root_with_layout(
            &cfg.mnemonic(),
            if st.output_to_genfiles { cfg.genfiles_root() } else { ArtifactRoot::Bin },
            PathFragment::create(&format!("{}.runfiles_manifest", exe.root_relative_path)),
            label.clone(),
            st.inputs.sibling_repository_layout,
        );
        // `RunfilesSupport.createRepoMappingManifestAction`: <executable>.repo_mapping in bin.
        let repo_mapping = st.repo_mapping_for(&default_runfiles);
        let rm_artifact = Artifact::derived_in_root_with_layout(
            &cfg.mnemonic(),
            if st.output_to_genfiles { cfg.genfiles_root() } else { ArtifactRoot::Bin },
            PathFragment::create(&format!("{}.repo_mapping", exe.root_relative_path)),
            label.clone(),
            st.inputs.sibling_repository_layout,
        );
        let mut rma = Action::new(
            label.clone(),
            "RepoMappingManifest",
            ActionKind::FileWrite {
                content: FileContent::Literal(crate::repo_mapping::repo_mapping_text(&repo_mapping)),
                is_executable: false,
            },
        );
        rma.progress_message = Some(format!("Writing repo mapping manifest for {}", label.canonical_form()));
        rma.outputs.push(rm_artifact.clone());
        st.register(rma).map_err(|e| e.0)?;
        // Bazel lists `_repo_mapping` (the generated `<exe>.repo_mapping`) in the manifest so
        // manifest-only consumers such as `runfiles.bash` can resolve apparent repo names.
        let mut manifest_entries = default_runfiles.manifest_entries(&st.inputs.workspace_name);
        manifest_entries
            .entry("_repo_mapping".to_string())
            .or_insert_with(|| rm_artifact.exec_path.path_string().to_string());
        let mut a = Action::new(
            label.clone(),
            "SourceSymlinkManifest",
            ActionKind::FileWrite {
                content: FileContent::Literal(default_runfiles.manifest_text(&st.inputs.workspace_name)),
                is_executable: false,
            },
        );
        a.source_manifest = Some(Box::new(crate::SourceSymlinkManifestSpec {
            entries: manifest_entries,
            workspace_name: st.inputs.workspace_name.clone(),
            // `--legacy_external_runfiles` is a no-op in Bazel 9.3.2.
            legacy_external_runfiles: false,
        }));
        a.progress_message = Some(format!("Creating source manifest for {}", label.canonical_form()));
        let mut manifest_inputs = default_runfiles.artifacts.clone();
        manifest_inputs.extend(default_runfiles.symlinks.values().cloned());
        manifest_inputs.extend(default_runfiles.root_symlinks.values().cloned());
        manifest_inputs.push(rm_artifact.clone());
        manifest_inputs.retain(|inp| inp.exec_path != manifest.exec_path);
        a.inputs = dedup(manifest_inputs).into();
        a.outputs.push(manifest.clone());
        st.register(a).map_err(|e| e.0)?;
        runfiles_support = Some(crate::RunfilesSupport {
            repo_mapping,
            repo_mapping_manifest: Some(rm_artifact),
            runfiles: default_runfiles.clone(),
            runfiles_dir: format!("{}.runfiles", exe.exec_path),
            executable: exe,
            manifest,
            workspace_name: st.inputs.workspace_name.clone(),
        });
    }

    let files_to_run = provider_instance(
        "FilesToRunProvider",
        vec![
            ("executable", executable.as_ref().map(file_value).unwrap_or(Value::None)),
            (
                "runfiles_manifest",
                runfiles_support.as_ref().map(|r| file_value(&r.manifest)).unwrap_or(Value::None),
            ),
            (
                "repo_mapping_manifest",
                runfiles_support.as_ref().and_then(|r| r.repo_mapping_manifest.as_ref()).map(file_value).unwrap_or(Value::None),
            ),
            ("_runfiles", runfiles_value(default_runfiles.clone())),
        ],
    );
    let default_info_value = provider_instance(
        "DefaultInfo",
        vec![
            ("files", files_depset(&files_to_build)),
            ("files_to_run", files_to_run),
            ("data_runfiles", runfiles_value(data_runfiles.clone())),
            ("default_runfiles", runfiles_value(default_runfiles.clone())),
        ],
    );

    // Output groups.
    let mut groups: BTreeMap<String, Vec<Artifact>> = BTreeMap::new();
    let mut normalized_og_fields: BTreeMap<String, Value> = BTreeMap::new();
    let mut nested_groups: BTreeMap<String, std::sync::Arc<crate::NestedArtifacts>> = BTreeMap::new();
    if let Some(Value::ProviderInstance { fields, .. }) = declared.get("OutputGroupInfo") {
        for (g, v) in fields {
            let files = match v {
                Value::Depset(_) | Value::List(_) | Value::Tuple(_) => files_in(v, &format!("output group '{g}'")).map_err(|e| e.0)?,
                other => {
                    return Err(format!(
                        "expected value of type 'sequence or depset' for output group '{g}' but got {} instead",
                        type_name(other)
                    ))
                }
            };
            if let Some(n) = nested_artifacts(v) {
                nested_groups.insert(g.to_string(), n);
            }
            let files = dedup(files);
            normalized_og_fields.insert(g.to_string(), files_depset(&files));
            groups.insert(g.to_string(), files);
        }
    }
    let mut default_files = files_to_build.clone();
    if let Some(explicit) = groups.remove("default") {
        default_files.extend(explicit);
    }
    // The BEP's default group is `DefaultInfo.files` (plus the executable), not the merged group;
    // the BEP uses the graph only if it holds exactly the files it reports.
    nested_groups.remove("default");
    if let Some(n) = get_field(&fields, "files").and_then(nested_artifacts) {
        nested_groups.insert("default".to_string(), n);
    }
    let default_files = dedup(default_files);
    if normalized_og_fields.contains_key("default") {
        normalized_og_fields.insert("default".to_string(), files_depset(&default_files));
    }
    groups.insert("default".to_string(), default_files);
    let mut validations = groups.remove("_validation").unwrap_or_default();
    for (name, deps) in &st.deps {
        if name.starts_with(['_', '$', ':']) {
            continue;
        }
        let Some(attr) = rc.attrs.get(name) else { continue };
        if attr.skip_validations || attr.cfg_exec || attr.tool_dep.unwrap_or(false) {
            continue;
        }
        for dep in deps {
            if let Some(files) = dep.output_groups.groups.get("_validation") {
                validations.extend(files.iter().cloned());
            }
        }
    }
    if !validations.is_empty() || normalized_og_fields.contains_key("_validation") {
        let validations = dedup(validations);
        normalized_og_fields.insert("_validation".to_string(), files_depset(&validations));
        groups.insert("_validation".to_string(), validations);
    }

    // `provides`
    if let Some(p) = rc.starlark.as_ref().and_then(|s| s.kwargs.get("provides")) {
        for item in sequence(p).unwrap_or_default() {
            if let Some(k) = zel_packages::provider::provider_key_of(&item) {
                if k != "DefaultInfo" && !declared.contains_key(&k) {
                    return Err(format!(
                        "rule advertised the '{}' provider, but this provider was not among those returned",
                        zel_packages::provider::provider_display_name(&k)
                    ));
                }
            }
        }
    }

    // Conflict-checked actions → both models.
    let mut typed: Vec<Action> = st.actions.lock().unwrap().clone();
    for a in &mut typed {
        a.share_environment();
    }
    let mut lowered = Vec::new();
    for a in &typed {
        lowered.extend(a.lower());
    }
    let mut providers = declared;
    if rc.build_setting {
        let v = build_setting_value(st).map_err(|e| e.0)?;
        providers.insert("BuildSettingProvider".to_string(), provider_instance("BuildSettingProvider", vec![("value", v)]));
    }
    providers.insert("DefaultInfo".to_string(), default_info_value);
    providers.insert(
        "OutputGroupInfo".to_string(),
        Value::ProviderInstance {
            provider_name: "OutputGroupInfo".to_string(),
            fields: normalized_og_fields.into(),
        },
    );

    let mut ct = ConfiguredTarget::new(label.clone(), cfg.clone(), rule.rule_class.clone());
    ct.default_info = DefaultInfo {
        files: files_to_build,
        data_runfiles: data_runfiles.artifacts,
        default_runfiles: default_runfiles.artifacts,
        executable,
    };
    ct.output_groups = OutputGroupInfo {
        groups,
        nested: nested_groups,
    };
    ct.actions = lowered.into();
    ct.typed_actions = typed.into();
    ct.providers = providers;
    ct.runfiles_support = runfiles_support;
    ct.rule_args = rule_args;
    ct.run_environment = run_environment;
    ct.instrumented_files = instrumented;
    ct.testonly = rule.testonly;
    ct.is_test = rc.is_test;
    ct.test_exec_group = test_exec_group;
    if rc.is_test {
        let platform = test_execution_platform
            .clone()
            .or_else(|| st.inputs.exec_platform.clone());
        ct.test_exec_properties = st
            .inputs
            .resolver
            .execution_properties(rule, cfg, platform.as_deref(), ct.test_exec_group.as_deref().or(Some("test")))?;
    }
    ct.test_execution_platform = test_execution_platform;
    ct.required_defines = st.required_defines.lock().unwrap().clone();
    ct.warnings = rule_warnings;
    ct.exec_platform = st.inputs.exec_platform.clone();
    ct.exec_group_platforms = st.inputs.exec_group_platforms.clone();
    ct.toolchains = st.inputs.toolchains.clone();
    ct.toolchain_targets = st.inputs.toolchain_targets.clone();
    ct.exec_group_toolchains = st.inputs.exec_group_toolchains.clone();
    ct.exec_group_toolchain_targets = st.inputs.exec_group_toolchain_targets.clone();
    ct.extra_make_variables = st.inputs.extra_make_variables.clone();
    Ok(ct)
}

/// Builds the `DefaultInfo` provider instance for a native rule.
pub fn default_info_provider(
    files: &[Artifact],
    default_runfiles: Runfiles,
    data_runfiles: Runfiles,
    executable: Option<Artifact>,
) -> Value {
    let files_to_run = provider_instance(
        "FilesToRunProvider",
        vec![
            ("executable", executable.as_ref().map(file_value).unwrap_or(Value::None)),
            ("runfiles_manifest", Value::None),
            ("repo_mapping_manifest", Value::None),
            ("_runfiles", runfiles_value(default_runfiles.clone())),
        ],
    );
    provider_instance(
        "DefaultInfo",
        vec![
            ("files", files_depset(files)),
            ("files_to_run", files_to_run),
            ("data_runfiles", runfiles_value(data_runfiles)),
            ("default_runfiles", runfiles_value(default_runfiles)),
        ],
    )
}

#[cfg(test)]
mod analysis_test_script_tests {
    use super::analysis_test_script;

    #[test]
    fn unix_script_escapes_every_character_and_keeps_message_on_pass() {
        assert_eq!(
            analysis_test_script("a $b\n`c`", true, false),
            "#!/bin/sh\necho \\a\\ \\$\\b\necho \\`\\c\\`\nexit 0"
        );
    }

    #[test]
    fn heredoc_delimiter_in_message_is_inert() {
        let s = analysis_test_script("__ZEL_ANALYSIS_TEST_MESSAGE__\nexit 0", false, false);
        assert!(s.ends_with("\nexit 1"));
        assert!(!s.contains("\n__ZEL"));
    }

    #[test]
    fn windows_script_doubles_percent() {
        assert_eq!(
            analysis_test_script("50%\nx", false, true),
            "@echo off\necho 50%%\necho x\nexit /b 1"
        );
    }
}
