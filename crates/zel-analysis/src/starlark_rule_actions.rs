
// ------------------------------------------------------------------------------------------
// Methods

fn host_method(
    st: &Arc<CtxState>,
    ctx: &mut EvalContext,
    kind: &str,
    method: &str,
    recv: &Value,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
) -> HostResult {
    match kind {
        "actions" => actions_method(st, ctx, method, recv, pos, kw),
        "ctx" => {
            if matches!(recv, Value::Host(_, id) if *id != st.ctx_id) {
                return err(format!(
                    "cannot call {method}() on a rule context from outside of its own rule implementation function"
                ));
            }
            ctx_method(st, ctx, method, pos, kw)
        }
        "constraint_collection" => {
            let cc = crate::constraint_collection_of(recv)
                .ok_or_else(|| StarlarkError("invalid ConstraintCollection".into()))?;
            if !st.cfg.bool_option("experimental_platforms_api", false) {
                return err(format!(
                    "'ConstraintCollection.{method}' is experimental and thus unavailable with the current flags. It may be enabled by setting --experimental_platforms_api"
                ));
            }
            match method {
                "get" => {
                    check_kwargs("get", pos, kw, &["constraint"])?;
                    let c = arg(pos, kw, 0, "constraint").ok_or_else(|| {
                        StarlarkError("get() missing 1 required positional argument: constraint".into())
                    })?;
                    crate::constraint_collection_get(&cc, c).map_err(StarlarkError)
                }
                "has" => {
                    check_kwargs("has", pos, kw, &["constraint"])?;
                    let c = arg(pos, kw, 0, "constraint").ok_or_else(|| {
                        StarlarkError("has() missing 1 required positional argument: constraint".into())
                    })?;
                    crate::constraint_collection_has(&cc, c)
                        .map(Value::Bool)
                        .map_err(StarlarkError)
                }
                "has_constraint_value" => {
                    check_kwargs("has_constraint_value", pos, kw, &["constraint_value"])?;
                    let cv = arg(pos, kw, 0, "constraint_value").ok_or_else(|| {
                        StarlarkError(
                            "has_constraint_value() missing 1 required positional argument: constraint_value".into(),
                        )
                    })?;
                    crate::constraint_collection_has_value(&cc, cv)
                        .map(Value::Bool)
                        .map_err(StarlarkError)
                }
                other => err(format!("'ConstraintCollection' value has no field or method '{other}'")),
            }
        }
        "args" => args_host_method(recv, ctx, method, pos, kw),
        "runfiles" => {
            let r = runfiles_of(recv).ok_or_else(|| StarlarkError("invalid runfiles".into()))?;
            match method {
                "merge" => {
                    check_kwargs("merge", pos, kw, &["other"])?;
                    let o = arg(pos, kw, 0, "other")
                        .and_then(runfiles_of)
                        .ok_or_else(|| StarlarkError("in call to merge(), parameter 'other' must be runfiles".into()))?;
                    Ok(runfiles_value(r.merge(&o)))
                }
                "merge_all" => {
                    check_kwargs("merge_all", pos, kw, &["other"])?;
                    let items = arg(pos, kw, 0, "other").and_then(sequence).ok_or_else(|| {
                        StarlarkError("in call to merge_all(), parameter 'other' must be a sequence or depset of runfiles".into())
                    })?;
                    let mut out = (*r).clone();
                    for i in items {
                        let o = runfiles_of(&i).ok_or_else(|| {
                            StarlarkError(format!(
                                "expected value of type 'runfiles' for a member of parameter 'other' but got {} instead",
                                type_name(&i)
                            ))
                        })?;
                        out.merge_in_place(&o);
                    }
                    Ok(runfiles_value(out))
                }
                other => err(format!("'runfiles' value has no field or method '{other}'")),
            }
        }
        "template_dict" => {
            let Value::Host(k, id) = recv else {
                return err("invalid TemplateDict");
            };
            if k != "template_dict" || id.is_empty() {
                return err("invalid TemplateDict");
            }
            let d = template_dict_of(recv).ok_or_else(|| StarlarkError("invalid TemplateDict".into()))?;
            let key = want_str(
                arg(pos, kw, 0, "key").ok_or_else(|| StarlarkError(format!("{method}() missing 1 required positional argument: key")))?,
                method,
                "key",
            )?;
            match method {
                "add" => {
                    check_kwargs("add", pos, kw, &["key", "value"])?;
                    let v = want_str(arg(pos, kw, 1, "value").ok_or_else(|| StarlarkError("add() missing 1 required positional argument: value".into()))?, "add", "value")?;
                    d.lock().unwrap().push(crate::objects::TemplateDictEntry::Literal(key, v));
                    Ok(recv.clone())
                }
                "add_joined" => {
                    if pos.len() > 2 {
                        return err(format!(
                            "add_joined() accepts no more than 2 positional arguments but got {}",
                            pos.len()
                        ));
                    }
                    check_kwargs("add_joined", pos, kw, &["key", "values", "join_with", "map_each", "uniquify", "format_joined", "allow_closure"])?;
                    let values = arg(pos, kw, 1, "values")
                        .cloned()
                        .ok_or_else(|| StarlarkError("add_joined() missing 1 required positional argument: values".into()))?;
                    if !matches!(values, Value::Depset(_)) {
                        return err(format!(
                            "in call to add_joined(), parameter 'values' got value of type '{}', want 'depset'",
                            type_name(&values)
                        ));
                    }
                    let _ = want_str(
                        kw.get("join_with").ok_or_else(|| StarlarkError("add_joined() missing 1 required named-only argument: 'join_with'".into()))?,
                        "add_joined",
                        "join_with",
                    )?;
                    let Some(map_fn) = kw.get("map_each") else {
                        return err("add_joined() missing 1 required named-only argument: 'map_each'");
                    };
                    if let Value::UserFunction(u) = map_fn {
                        let req_pos = u
                            .params
                            .iter()
                            .filter(|p| !p.is_args && !p.is_kwargs && !p.is_kw_only && p.default.is_none())
                            .count();
                        if req_pos > 1 {
                            return err("map_each must be a function accepting a single positional argument");
                        }
                    }
                    if let Some(fj) = none_or(kw.get("format_joined")) {
                        let s = want_str(fj, "add_joined", "format_joined")?;
                        crate::args::validate_format_str("format_joined", &s)?;
                    }
                    let mut akw = kw.clone();
                    akw.remove("key");
                    akw.remove("values");
                    akw.insert("omit_if_empty".into(), Value::Bool(false));
                    d.lock().unwrap().push(crate::objects::TemplateDictEntry::Joined {
                        key,
                        values,
                        kw: akw,
                    });
                    Ok(recv.clone())
                }
                other => err(format!("'TemplateDict' value has no field or method '{other}'")),
            }
        }
        "template_ctx" => template_ctx_method(st, ctx, method, pos, kw),
        "configuration" => {
            let cfg = st.configuration_of(recv).ok_or_else(|| StarlarkError("invalid configuration".into()))?;
            match method {
            "is_tool_configuration" => Ok(Value::Bool(cfg.is_exec)),
            "is_sibling_repository_layout" => {
                check_kwargs("is_sibling_repository_layout", pos, kw, &[])?;
                Ok(Value::Bool(st.inputs.sibling_repository_layout))
            }
            // `--stamp` defaults to false for `bazel build`.
            "stamp_binaries" => Ok(Value::Bool(
                cfg
                    .options
                    .get("stamp")
                    .is_some_and(|v| parse_bazel_bool(v) == Some(true)),
            )),
            "runfiles_enabled" => Ok(Value::Bool(cfg.env.runfiles_enabled)),
            "has_separate_genfiles_directory" => Ok(Value::Bool(cfg.has_separate_genfiles_directory())),
            "disabled_features" => {
                check_kwargs("disabled_features", pos, kw, &[])?;
                let fs = FeatureSet::parse(&cfg.global_features());
                Ok(mk_list(fs.off.into_iter().map(Value::String).collect()))
            }
            other => err(format!("'configuration' value has no field or method '{other}'")),
        }
        }
        "toolchains" => match method {
            "toolchain_types" => {
                check_kwargs("toolchain_types", pos, kw, &[])?;
                if !has_toolchain_context(st) {
                    return Ok(mk_list(vec![]));
                }
                let list: Vec<Value> = st
                    .inputs
                    .toolchains
                    .keys()
                    .filter_map(|k| Label::parse_canonical(k).ok())
                    .map(Value::Label)
                    .collect();
                Ok(mk_list(list))
            }
            other => err(format!("'toolchains' value has no field or method '{other}'")),
        },
        "subrule_toolchains" => match method {
            "toolchain_types" => {
                check_kwargs("toolchain_types", pos, kw, &[])?;
                let Value::Host(_, id) = recv else { return err("invalid subrule toolchains") };
                let def = subrule_scope(st, id)?;
                let mut list: Vec<Value> = Vec::new();
                for d in &def.toolchains {
                    let k = transform_toolchain_key(st, ctx, d)?;
                    // Only types that actually resolved (optional ones may not have).
                    if st
                        .inputs
                        .toolchains
                        .keys()
                        .any(|c| *c == k || (k.starts_with("//") && c.starts_with("@@") && c.ends_with(&k)))
                    {
                        if let Ok(l) = Label::parse_canonical(&k) {
                            list.push(Value::Label(l));
                        }
                    }
                }
                Ok(mk_list(list))
            }
            other => err(format!("'toolchains' value has no field or method '{other}'")),
        },
        "exec_group_toolchains" => match method {
            "toolchain_types" => {
                check_kwargs("toolchain_types", pos, kw, &[])?;
                let Value::Host(_, group) = recv else { return err("invalid exec group toolchains") };
                let tcs = st.inputs.exec_group_toolchains.get(group);
                let list: Vec<Value> = tcs
                    .into_iter()
                    .flat_map(|m| m.keys())
                    .filter_map(|k| Label::parse_canonical(k).ok())
                    .map(Value::Label)
                    .collect();
                Ok(mk_list(list))
            }
            other => err(format!("'exec_group_toolchains' value has no field or method '{other}'")),
        },
        "rule_toolchains" => match method {
            "toolchain_types" => {
                check_kwargs("toolchain_types", pos, kw, &[])?;
                let list: Vec<Value> = st
                    .base_toolchains
                    .keys()
                    .filter_map(|k| Label::parse_canonical(k).ok())
                    .map(Value::Label)
                    .collect();
                Ok(mk_list(list))
            }
            other => err(format!("'toolchains' value has no field or method '{other}'")),
        },
        "rule_exec_group_toolchains" => match method {
            "toolchain_types" => {
                check_kwargs("toolchain_types", pos, kw, &[])?;
                let Value::Host(_, group) = recv else { return err("invalid exec group toolchains") };
                let tcs = st.base_exec_group_toolchains.get(group);
                let list: Vec<Value> = tcs
                    .into_iter()
                    .flat_map(|m| m.keys())
                    .filter_map(|k| Label::parse_canonical(k).ok())
                    .map(Value::Label)
                    .collect();
                Ok(mk_list(list))
            }
            other => err(format!("'exec_group_toolchains' value has no field or method '{other}'")),
        },
        other => err(format!("'{other}' value has no field or method '{method}'")),
    }
}

/// A depset as the `NestedSet` it is in Bazel (elements: `(exec path, owner repository)` of files).
fn depset_nested(
    d: &Arc<zel_starlark::Depset>,
    memo: &mut std::collections::HashMap<u64, crate::nested_set::NSet<(String, String)>>,
) -> crate::nested_set::NSet<(String, String)> {
    use crate::nested_set::{
        NSet, COMPILE_ORDER, LINK_ORDER, NAIVE_LINK_ORDER, STABLE_ORDER,
    };
    if let Some(s) = memo.get(&d.id) {
        return s.clone();
    }
    let order = match d.order {
        zel_starlark::DepsetOrder::Default => STABLE_ORDER,
        zel_starlark::DepsetOrder::Postorder => COMPILE_ORDER,
        zel_starlark::DepsetOrder::Topological => LINK_ORDER,
        zel_starlark::DepsetOrder::Preorder => NAIVE_LINK_ORDER,
    };
    let mut direct: Vec<(String, String)> = d
        .direct
        .iter()
        .filter_map(artifact_of)
        .map(|a| Runfiles::elem(&a))
        .collect();
    let mut trans: Vec<_> = d.transitive.iter().map(|t| depset_nested(t, memo)).collect();
    // `Depset` reverses `direct` and `transitive` at construction when `Topological`; undo so
    // `NSet::build(LINK_ORDER, ...)` reverses once.
    if d.order == zel_starlark::DepsetOrder::Topological {
        direct.reverse();
        trans.reverse();
    }
    let s = NSet::build(order, direct, trans);
    memo.insert(d.id, s.clone());
    s
}

fn collect_attr_runfiles(st: &Arc<CtxState>, data: bool) -> Runfiles {
    let mut out = Runfiles::default();
    let always_files_in_data = st
        .cfg
        .bool_option("incompatible_always_include_files_in_data", true);
    for attr in ["data", "srcs", "deps"] {
        let is_data_attr = attr == "data";
        if let Some(ts) = st.deps.get(attr) {
            for t in ts {
                if !is_data_attr
                    && matches!(t.actual_rule_class_name(), "source file" | "generated file")
                {
                    continue;
                }
                if is_data_attr && always_files_in_data {
                    out.merge_in_place(&Runfiles {
                        artifacts: t.default_info.files.clone(),
                        ..Default::default()
                    });
                }
                out.merge_in_place(&target_runfiles_with(
                    t,
                    is_data_attr || data,
                    // The flag governs the `data` attribute only.
                    !is_data_attr || always_files_in_data,
                ));
            }
        }
    }
    out
}

/// Runfiles contributed by a dependency (`Runfiles.Builder.addTarget`): its `data_runfiles` /
/// `default_runfiles`, or, for targets without runfiles (plain files), the files themselves.
pub fn target_runfiles(t: &ConfiguredTarget, data: bool) -> Runfiles {
    target_runfiles_with(t, data, true)
}

/// Like [`target_runfiles`], but `include_files` mirrors
/// `--incompatible_always_include_files_in_data`: when false, a data dependency's own files are not
/// added to the runfiles it contributes (file targets always contribute themselves).
pub fn target_runfiles_with(t: &ConfiguredTarget, data: bool, include_files: bool) -> Runfiles {
    // `Runfiles.Builder.addTargetIncludingFileTargets`: file targets (source/generated files)
    // have no `RunfilesProvider` in Bazel and only contribute their `files` to *data* runfiles.
    if matches!(t.actual_rule_class_name(), "source file" | "generated file") {
        return if data {
            Runfiles { artifacts: t.default_info.files.clone(), ..Default::default() }
        } else {
            Runfiles::default()
        };
    }
    let mut rf = if let Some(Value::ProviderInstance { fields, .. }) = t.providers.get("DefaultInfo") {
        let key = if data { "data_runfiles" } else { "default_runfiles" };
        if let Some(r) = fields.get(key).and_then(runfiles_of) {
            (*r).clone()
        } else {
            Runfiles { artifacts: t.default_info.files.clone(), ..Default::default() }
        }
    } else {
        Runfiles { artifacts: t.default_info.files.clone(), ..Default::default() }
    };
    if data && include_files {
        // `--incompatible_always_include_files_in_data` (default true in Bazel 9):
        // targets in `data` also contribute their `DefaultInfo.files`.
        rf.merge_in_place(&Runfiles { artifacts: t.default_info.files.clone(), ..Default::default() });
    }
    rf
}

fn insert_target_location_keys(map: &mut BTreeMap<Label, Vec<Artifact>>, t: &ConfiguredTarget, files: Vec<Artifact>) {
    map.entry(t.label.clone()).or_default().extend(files.iter().cloned());
    for al in &t.alias_targets {
        map.entry(al.clone()).or_default().extend(files.iter().cloned());
    }
}

fn ctx_method(
    st: &Arc<CtxState>,
    _ctx: &mut EvalContext,
    method: &str,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
) -> HostResult {
    match method {
        // `StarlarkRuleContext.callParent`: runs the parent rule's implementation function with
        // this context and returns the providers it produced.
        "super" => {
            st.check_mutable("super")?;
            check_kwargs("super", pos, kw, &[])?;
            if st.rule_struct.is_some() {
                return err("Can't use 'super' call in an aspect.");
            }
            let parents: Vec<Value> = st
                .rule
                .extra
                .rule_class
                .as_ref()
                .and_then(|rc| rc.starlark.as_ref())
                .map(|spec| spec.parent_implementations.clone())
                .unwrap_or_default();
            let depth = {
                let ss = st.super_state.lock().unwrap();
                if ss.depth >= parents.len() {
                    return err("Can't use 'super' call, the rule has no parent.");
                }
                if ss.called {
                    return err("'super' called the second time.");
                }
                ss.depth
            };
            {
                let mut ss = st.super_state.lock().unwrap();
                ss.depth = depth + 1;
                ss.called = false;
            }
            let result = _ctx.call_value(
                parents[depth].clone(),
                vec![Value::Host("ctx".into(), st.ctx_id.clone())],
                BTreeMap::new(),
            );
            let parent_called = {
                let mut ss = st.super_state.lock().unwrap();
                let called = ss.called;
                ss.depth = depth;
                ss.called = false;
                called
            };
            // The parent itself has a parent that it must call (`ruleError` in Bazel).
            if depth + 1 < parents.len() && !parent_called {
                st.rule_errors
                    .lock()
                    .unwrap()
                    .push("'super' was not called.".to_string());
            }
            let raw = result?;
            let providers = match raw {
                Value::Struct(_) => {
                    return err(
                        "Parent rule returned struct providers. Rules returning struct providers can't be extended.",
                    )
                }
                Value::None => Value::List(Arc::new(Mutex::new(StarlarkList::new(Vec::new())))),
                v @ Value::ProviderInstance { .. } => {
                    Value::List(Arc::new(Mutex::new(StarlarkList::new(vec![v]))))
                }
                other => other,
            };
            st.super_state.lock().unwrap().called = true;
            Ok(providers)
        }
        // `StarlarkRuleContext.tokenize`: ShellUtils.tokenize.
        "tokenize" => {
            st.check_mutable("tokenize")?;
            check_kwargs("tokenize", pos, kw, &["option"])?;
            let v = arg(pos, kw, 0, "option").ok_or_else(|| StarlarkError("tokenize() missing 1 required positional argument: option".into()))?;
            let s = want_str(v, "tokenize", "option")?;
            shell_tokenize(&s)
                .map(|t| mk_list(t.into_iter().map(Value::String).collect()))
                .map_err(|e| StarlarkError(format!("{e} while tokenizing '{s}'")))
        }
        "target_platform_has_constraint" => {
            check_kwargs("target_platform_has_constraint", pos, kw, &["constraint_value"])?;
            let cv = arg(pos, kw, 0, "constraint_value")
                .ok_or_else(|| StarlarkError("target_platform_has_constraint() missing 1 required positional argument: constraint_value".into()))?;
            // A `ConstraintValueInfo` provider instance (`ctx.attr.cv[platform_common.ConstraintValueInfo]`).
            let label = match cv {
                Value::ProviderInstance { fields, .. } => match fields.get("label") {
                    Some(Value::Label(l)) => l.clone(),
                    _ => return err("in call to target_platform_has_constraint(), parameter 'constraint_value' is not a ConstraintValueInfo"),
                },
                Value::Label(l) => l.clone(),
                other => {
                    return err(format!(
                        "in call to target_platform_has_constraint(), parameter 'constraint_value' got value of type '{}', want 'ConstraintValueInfo'",
                        type_name(other)
                    ))
                }
            };
            st.inputs.resolver.target_platform_has_constraint(&st.cfg, &label).map(Value::Bool).map_err(StarlarkError)
        }
        "runfiles" => {
            st.check_mutable("runfiles")?;
            check_kwargs(
                "runfiles",
                pos,
                kw,
                &["files", "transitive_files", "collect_data", "collect_default", "symlinks", "root_symlinks", "skip_conflict_checking"],
            )?;
            let skip_conflict_checking = arg(pos, kw, 6, "skip_conflict_checking").map(zel_starlark::Value::is_truthy).unwrap_or(false);
            let mut out = Runfiles::default();
            let mut transitive_sets: Vec<crate::nested_set::NSet<(String, String)>> = Vec::new();
            let mut collected: Vec<Runfiles> = Vec::new();
            // `StarlarkRuleContext.runfiles`: collect_data, then collect_default, then files,
            // then transitive_files, then symlinks, then root_symlinks.
            for (idx, data) in [(2usize, true), (3, false)] {
                if arg(pos, kw, idx, if data { "collect_data" } else { "collect_default" }).map(zel_starlark::Value::is_truthy).unwrap_or(false) {
                    out.merge_in_place(&collect_attr_runfiles(st, data));
                    let always_files_in_data = st
                        .cfg
                        .bool_option("incompatible_always_include_files_in_data", true);
                    for attr in ["data", "srcs", "deps"] {
                        let is_data_attr = attr == "data";
                        if let Some(ts) = st.deps.get(attr) {
                            for t in ts {
                                if is_data_attr && always_files_in_data {
                                    collected.push(Runfiles {
                                        artifacts: t.default_info.files.clone(),
                                        ..Default::default()
                                    });
                                }
                                collected.push(target_runfiles_with(
                                    t,
                                    is_data_attr || data,
                                    !is_data_attr || always_files_in_data,
                                ));
                            }
                        }
                    }
                }
            }
            for c in &collected {
                transitive_sets.push(c.nested_set());
            }
            let explicit: Vec<Artifact> = match arg(pos, kw, 0, "files") {
                Some(f) => files_in(f, "files")?,
                None => Vec::new(),
            };
            if !explicit.is_empty() {
                out.merge_in_place(&Runfiles { artifacts: explicit.clone(), ..Default::default() });
            }
            if let Some(t) = none_or(arg(pos, kw, 1, "transitive_files")) {
                let Value::Depset(d) = t else {
                    return err(format!(
                        "in call to runfiles(), parameter 'transitive_files' got value of type '{}', want 'depset or NoneType'",
                        type_name(t)
                    ));
                };
                if !matches!(d.order, DepsetOrder::Default | DepsetOrder::Postorder) {
                    return err(format!(
                        "order '{}' is invalid for transitive_files",
                        d.order.as_str()
                    ));
                }
                let trans_files = files_in(t, "transitive_files")?;
                if !trans_files.is_empty() {
                    out.merge_in_place(&Runfiles { artifacts: trans_files, ..Default::default() });
                }
                let mut memo = std::collections::HashMap::new();
                transitive_sets.push(depset_nested(d, &mut memo));
            }
            let mut has_symlinks = false;
            for (idx, name, root) in [(4usize, "symlinks", false), (5, "root_symlinks", true)] {
                if let Some(s) = none_or(arg(pos, kw, idx, name)) {
                    let (target, entries_vec) = if root {
                        (&mut out.root_symlinks, &mut out.root_symlink_entries)
                    } else {
                        (&mut out.symlinks, &mut out.symlink_entries)
                    };
                    match s {
                        Value::Dict(d) => {
                            let items = d.lock().unwrap().items();
                            if !items.is_empty() {
                                has_symlinks = true;
                            }
                            for (k, v) in items {
                                let Value::String(k) = k else { return err(format!("{name} keys must be strings")) };
                                let af = want_file(&v, "runfiles", name)?;
                                entries_vec.push((k.clone(), af.clone()));
                                target.insert(k, af);
                            }
                        }
                        other => {
                            let entries = sequence(other).unwrap_or_default();
                            if !entries.is_empty() {
                                has_symlinks = true;
                            }
                            for e in entries {
                                let Value::Struct(sv) = &e else {
                                    return err(format!("expected a dict or a depset of SymlinkEntry for {name}"));
                                };
                                let p = sv.get("path")?;
                                let f = sv.get("target_file")?;
                                let k = want_str(&p, "runfiles", name)?;
                                let af = want_file(&f, "runfiles", name)?;
                                entries_vec.push((k.clone(), af.clone()));
                                target.insert(k, af);
                            }
                        }
                    }
                }
            }
            if has_symlinks && !skip_conflict_checking {
                out.conflict_policy_error = true;
            }
            out.nested = Runfiles::build_nested(&explicit, transitive_sets);
            Ok(runfiles_value(out))
        }
        "expand_location" => {
            st.check_mutable("expand_location")?;
            check_kwargs("expand_location", pos, kw, &["input", "targets", "short_paths"])?;
            let input = want_str(
                arg(pos, kw, 0, "input").ok_or_else(|| StarlarkError("expand_location() missing 1 required positional argument: input".into()))?,
                "expand_location",
                "input",
            )?;
            // `StarlarkRuleContext.makeLabelMap`: only `targets` (default []), rejects duplicates,
            // follows aliases, and under `--incompatible_locations_prefers_executable` prefers the
            // executable when `files_to_build` is not a singleton.
            let prefers_exe = st.cfg.bool_option("incompatible_locations_prefers_executable", true);
            let mut map: BTreeMap<Label, Vec<Artifact>> = BTreeMap::new();
            if let Some(t) = none_or(arg(pos, kw, 1, "targets")) {
                let items = sequence(t).ok_or_else(|| {
                    StarlarkError(format!(
                        "in call to expand_location(), parameter 'targets' got value of type '{}', want 'sequence'",
                        type_name(t)
                    ))
                })?;
                for item in items {
                    let ct = target_of(&item).ok_or_else(|| {
                        StarlarkError(format!(
                            "expected value of type 'Target' for a member of parameter 'targets' but got {} instead",
                            type_name(&item)
                        ))
                    })?;
                    let key_label = ct.alias_chain.first().cloned().unwrap_or_else(|| ct.label.clone());
                    if map.contains_key(&key_label) {
                        return err(format!("Label '{}' is found more than once in 'targets' list.", key_label.canonical_form()));
                    }
                    let files = target_files(&ct);
                    let exe = ct.default_info.executable.clone();
                    let expansion = match exe {
                        Some(exe) if prefers_exe && files.len() != 1 => vec![exe],
                        _ => files,
                    };
                    map.insert(key_label, expansion);
                }
            }
            add_implicit_location_entries(st, &mut map);
            // `short_paths` (keyword-only, undocumented): runfiles paths instead of exec paths.
            let mode = if arg(pos, kw, usize::MAX, "short_paths").map(zel_starlark::Value::is_truthy).unwrap_or(false) {
                LocationMode::Runfiles
            } else {
                LocationMode::Exec
            };
            let repo_map = st.repo_mapping();
            expand_locations_with_mapping(&input, &map, &st.label, mode, &st.inputs.workspace_name, Some(&repo_map))
                .map(Value::String)
                .map_err(StarlarkError)
        }
        "expand_make_variables" => {
            st.check_mutable("expand_make_variables")?;
            check_kwargs("expand_make_variables", pos, kw, &["attribute_name", "command", "additional_substitutions"])?;
            let attr_name = want_str(arg(pos, kw, 0, "attribute_name").ok_or_else(|| StarlarkError("expand_make_variables() missing argument: attribute_name".into()))?, "expand_make_variables", "attribute_name")?;
            let command = want_str(arg(pos, kw, 1, "command").ok_or_else(|| StarlarkError("expand_make_variables() missing argument: command".into()))?, "expand_make_variables", "command")?;
            let extra = match arg(pos, kw, 2, "additional_substitutions") {
                Some(v) => str_dict(v, "additional_substitutions")?,
                None => BTreeMap::new(),
            };
            let lookup = |n: &str| {
                extra.get(n).cloned().or_else(|| {
                    st.note_make_variable(n);
                    st.make_vars.get(n).cloned()
                })
            };
            match expand_make_variables(&command, &lookup) {
                Ok(s) => Ok(Value::String(s)),
                Err(e) => {
                    st.rule_errors.lock().unwrap().push(format!("in {attr_name} attribute of {} rule {}: {e}", st.rule.rule_class, st.label.canonical_form()));
                    Ok(Value::String(command))
                }
            }
        }
        // `StarlarkRuleContext.resolveCommand`: expands `$(location)` / make variables in a shell
        // command and returns `(inputs, [shell, "-c", command], input_manifests)`.
        "resolve_command" => {
            st.check_mutable("resolve_command")?;
            check_kwargs(
                "resolve_command",
                pos,
                kw,
                &["command", "attribute", "expand_locations", "make_variables", "tools", "label_dict", "execution_requirements"],
            )?;
            let command = match arg(pos, kw, 0, "command") {
                Some(v) => want_str(v, "resolve_command", "command")?,
                None => String::new(),
            };
            let attr_name = match arg(pos, kw, 1, "attribute") {
                Some(Value::None) | None => None,
                Some(v) => Some(want_str(v, "resolve_command", "attribute")?),
            };
            let expand_loc = arg(pos, kw, 2, "expand_locations").map(zel_starlark::Value::is_truthy).unwrap_or(false);
            let make_vars = match arg(pos, kw, 3, "make_variables") {
                Some(Value::None) | None => None,
                Some(v) => Some(str_dict(v, "make_variables")?),
            };
            let mut map: BTreeMap<Label, Vec<Artifact>> = BTreeMap::new();
            let mut inputs: Vec<Artifact> = Vec::new();
            if let Some(Value::Dict(d)) = arg(pos, kw, 5, "label_dict") {
                for (k, v) in &d.lock().unwrap().entries {
                    let Value::Label(key_label) = k else {
                        return err(format!("invalid key {} in 'label_dict'", k.repr()));
                    };
                    let items = sequence(v).ok_or_else(|| {
                        StarlarkError(format!("invalid value {} in 'label_dict': expected iterable, but got '{}'", v.repr(), type_name(v)))
                    })?;
                    let mut files = Vec::new();
                    for f in items {
                        let a = artifact_of(&f).ok_or_else(|| StarlarkError(format!("invalid value {} in 'label_dict'", v.repr())))?;
                        files.push(a);
                    }
                    map.entry(key_label.clone()).or_default().extend(files);
                }
            }
            for t in arg(pos, kw, 4, "tools").and_then(sequence).unwrap_or_default() {
                let ct = target_of(&t).ok_or_else(|| StarlarkError("resolve_command: tools must be targets".into()))?;
                // `CommandHelper`: skip tool deps without `FilesToRunProvider`.
                let Some(Value::ProviderInstance { fields, .. }) = ct.providers.get("DefaultInfo").and_then(|d| match d {
                    Value::ProviderInstance { fields, .. } => fields.get("files_to_run"),
                    _ => None,
                }) else {
                    continue;
                };
                let files_to_build = target_files(&ct);
                inputs.extend(files_to_build.iter().cloned());
                let key_label = ct.dependency_label().clone();
                if let Some(exe) = fields.get("executable").and_then(artifact_of) {
                    map.entry(key_label).or_default().push(exe);
                    if let Some(rs) = &ct.runfiles_support {
                        inputs.push(rs.manifest.clone());
                        inputs.extend(rs.runfiles.artifacts.iter().cloned());
                        inputs.push(rs.executable.clone());
                    } else if let Some(r) = fields.get("_runfiles").and_then(runfiles_of) {
                        inputs.extend(r.artifacts.iter().cloned());
                    }
                } else {
                    map.entry(key_label).or_default().extend(files_to_build);
                }
            }
            let mut cmd = command;
            if expand_loc {
                let repo_map = st.repo_mapping();
                let attr_s = attr_name.as_deref().unwrap_or("command");
                cmd = expand_locations_with_mapping(&cmd, &map, &st.label, LocationMode::Exec, &st.inputs.workspace_name, Some(&repo_map))
                    .map_err(|e| StarlarkError(format!("attribute {attr_s}: {e}")))?;
            }
            if let Some(extra) = make_vars {
                let attr_s = attr_name.as_deref().unwrap_or("command");
                let lookup = |n: &str| {
                    extra.get(n).cloned().or_else(|| {
                        st.note_make_variable(n);
                        st.make_vars.get(n).cloned()
                    })
                };
                cmd = expand_make_variables(&cmd, &lookup).map_err(|e| StarlarkError(format!("attribute {attr_s}: {e}")))?;
            }
            let exec_req: BTreeMap<String, String> = match arg(pos, kw, 6, "execution_requirements") {
                Some(Value::None) | None => BTreeMap::new(),
                Some(v) => str_dict(v, "execution_requirements")?.into_iter().collect(),
            };
            let shell_exe = crate::command_helper::resolve_shell(st.cfg.option_str("shell_executable").as_deref(), &exec_req);
            let argv = if crate::command_helper::needs_script(&cmd, exec_os_for_ctx(st) == "WINDOWS") {
                let script = spill_command_script(st, &shell_exe, &cmd)?;
                let path = script.exec_path.path_string().to_string();
                inputs.push(script);
                vec![Value::String(shell_exe), Value::String(path)]
            } else {
                vec![Value::String(shell_exe), Value::String("-c".into()), Value::String(cmd)]
            };
            Ok(Value::Tuple(vec![
                mk_list(dedup(inputs).iter().map(file_value).collect()),
                mk_list(argv),
                mk_list(vec![]),
            ]))
        }
        "coverage_instrumented" => {
            st.check_mutable("coverage_instrumented")?;
            check_kwargs("coverage_instrumented", pos, kw, &["target"])?;
            let target_ct = match none_or(arg(pos, kw, 0, "target")) {
                Some(t) => Some(target_of(t).ok_or_else(|| {
                    StarlarkError(format!(
                        "in call to coverage_instrumented(), parameter 'target' got value of type '{}', want 'Target or NoneType'",
                        type_name(t)
                    ))
                })?),
                None => None,
            };
            if !coverage_enabled(&st.cfg) || st.cfg.is_exec {
                return Ok(Value::Bool(false));
            }
            if let Some(ct) = target_ct {
                let actual = ct.get_actual();
                let has_provider = actual.instrumented_files.is_some()
                    || actual.providers.contains_key("InstrumentedFilesInfo");
                return Ok(Value::Bool(
                    has_provider
                        && should_include_local_sources(&st.cfg, &actual.label, actual.is_test),
                ));
            }
            let is_test = st
                .rule
                .extra
                .rule_class
                .as_ref()
                .is_some_and(|rc| rc.is_test)
                || (st.rule.is_test_rule() && st.rule.rule_class != "test_suite");
            Ok(Value::Bool(should_include_local_sources(
                &st.cfg, &st.label, is_test,
            )))
        }
        "resolve_tools" => {
            st.check_mutable("resolve_tools")?;
            check_kwargs("resolve_tools", pos, kw, &["tools"])?;
            if st.cfg.bool_option("incompatible_disallow_ctx_resolve_tools", true) {
                return err(
                    "Pass an executable or tools argument to ctx.actions.run or ctx.actions.run_shell instead of calling ctx.resolve_tools.\nUse --noincompatible_disallow_ctx_resolve_tools to temporarily disable this check.",
                );
            }
            let mut files = Vec::new();
            for t in arg(pos, kw, 0, "tools").and_then(sequence).unwrap_or_default() {
                let ct = target_of(&t).ok_or_else(|| StarlarkError("resolve_tools: tools must be targets".into()))?;
                files.extend(target_files(&ct));
                if let Some(rs) = &ct.runfiles_support {
                    files.push(rs.manifest.clone());
                    files.extend(rs.runfiles.artifacts.iter().cloned());
                    files.push(rs.executable.clone());
                }
            }
            Ok(Value::Tuple(vec![files_depset(&dedup(files)), mk_list(vec![])]))
        }
        "created_actions" => {
            st.check_mutable("created_actions")?;
            check_kwargs("created_actions", pos, kw, &[])?;
            let testable = st
                .rule
                .extra
                .rule_class
                .as_ref()
                .and_then(|rc| rc.starlark.as_ref())
                .and_then(|sp| sp.kwargs.get("_skylark_testable"))
                .is_some_and(|v| matches!(v, Value::Bool(true)));
            if !testable {
                return Ok(Value::None);
            }
            let mut by_file = StarlarkDict::new();
            let mut seen = std::collections::HashSet::new();
            for a in st.actions.lock().unwrap().iter() {
                let av = action_value(Arc::new(a.clone()));
                for out in &a.outputs {
                    if seen.insert(out.exec_path.path_string().to_string()) {
                        let _ = by_file.insert(file_value(out), av.clone());
                    }
                }
            }
            let d = Value::Dict(Arc::new(Mutex::new(by_file)));
            d.freeze();
            Ok(provider_instance("Actions", vec![("by_file", d)]))
        }
        "check_placeholders" => {
            st.check_mutable("check_placeholders")?;
            check_kwargs("check_placeholders", pos, kw, &["template", "allowed_placeholders"])?;
            let template = want_str(
                arg(pos, kw, 0, "template").ok_or_else(|| StarlarkError("check_placeholders() missing 1 required positional argument: template".into()))?,
                "check_placeholders",
                "template",
            )?;
            let allowed_v = arg(pos, kw, 1, "allowed_placeholders")
                .ok_or_else(|| StarlarkError("check_placeholders() missing 1 required positional argument: allowed_placeholders".into()))?;
            let allowed: BTreeSet<String> = sequence(allowed_v)
                .ok_or_else(|| StarlarkError("check_placeholders(): allowed_placeholders must be a sequence".into()))?
                .into_iter()
                .map(|x| want_str(&x, "check_placeholders", "allowed_placeholders"))
                .collect::<Result<_, _>>()?;
            let mut rest = template.as_str();
            while let Some(i) = rest.find("%{") {
                let after = &rest[i + 2..];
                if let Some(j) = after.find('}') {
                    let ph = &after[..j];
                    if !allowed.contains(ph) {
                        return Ok(Value::Bool(false));
                    }
                    rest = &after[j + 1..];
                } else {
                    break;
                }
            }
            Ok(Value::Bool(true))
        }
        "package_relative_label" => {
            st.check_mutable("package_relative_label")?;
            check_kwargs("package_relative_label", pos, kw, &["input"])?;
            let input = arg(pos, kw, 0, "input")
                .ok_or_else(|| StarlarkError("package_relative_label() missing 1 required positional argument: input".into()))?;
            match input {
                Value::Label(l) => Ok(Value::Label(l.clone())),
                Value::String(s) => {
                    let rm = st.repo_mapping();
                    crate::location::parse_label_with_mapping(s, st.label.package_identifier(), Some(&rm))
                        .map(Value::Label)
                        .map_err(|e| StarlarkError(format!("invalid label in ctx.package_relative_label: {e}")))
                }
                other => err(format!(
                    "in call to package_relative_label(), parameter 'input' got value of type '{}', want 'Label or string'",
                    type_name(other)
                )),
            }
        }
        other => err(format!("'ctx' value has no field or method '{other}'")),
    }
}

fn path_of_frag(f: &PathFragment) -> String {
    f.path_string().to_string()
}

fn starts_with_dir(frag: &str, dir: &str) -> bool {
    dir.is_empty() || frag == dir || frag.starts_with(&format!("{dir}/"))
}

fn declare(
    st: &Arc<CtxState>,
    what: &str,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
    tree: bool,
    symlink: bool,
    cfg: Option<&BuildConfigurationKey>,
) -> HostResult {
    declare_ext(st, what, pos, kw, tree, symlink, false, cfg)
}

#[allow(clippy::too_many_arguments)]
fn declare_ext(
    st: &Arc<CtxState>,
    what: &str,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
    tree: bool,
    symlink: bool,
    constant_metadata: bool,
    cfg: Option<&BuildConfigurationKey>,
) -> HostResult {
    let func = format!("declare_{what}");
    st.check_mutable(&format!("actions.{func}"))?;
    check_kwargs(&func, pos, kw, &["filename", "sibling"])?;
    let filename = want_str(
        arg(pos, kw, 0, "filename").ok_or_else(|| StarlarkError(format!("{func}() missing 1 required positional argument: filename")))?,
        &func,
        "filename",
    )?;
    if symlink && !st.inputs.allow_unresolved_symlinks {
        return err("actions.declare_symlink() is not allowed; use the --allow_unresolved_symlinks command line option");
    }
    let pkg_dir = st.package_directory();
    let pkg = path_of_frag(&pkg_dir);
    let frag = match none_or(arg(pos, kw, 1, "sibling")) {
        None => pkg_dir.get_relative_str(&filename),
        Some(s) => {
            let sib = want_file(s, &func, "sibling")?;
            let orig = sib
                .output_dir_relative_path(st.inputs.sibling_repository_layout)
                .path_string()
                .to_string();
            let dir = orig.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
            if dir.is_empty() {
                PathFragment::create(&filename)
            } else {
                PathFragment::create(&format!("{dir}/{filename}"))
            }
        }
    };
    let fs = path_of_frag(&frag);
    let uplevel = fs == ".." || fs.starts_with("../") || fs.contains("/../");
    if symlink {
        if uplevel {
            return err(format!(
                "the output symlink '{fs}' contains uplevel references for target '{}'",
                st.label.canonical_form()
            ));
        }
    } else if uplevel || !starts_with_dir(&fs, &pkg) {
        return err(format!(
            "the output {} '{fs}' is not under package directory '{pkg}' for target '{}'",
            if tree { "directory" } else { "artifact" },
            st.label.canonical_form()
        ));
    }
    let mut a = match cfg {
        Some(cfg) => st.derived_in(cfg, frag),
        None => st.derived(frag),
    };
    if tree {
        a.is_tree_artifact = true;
        if st.declared_files.lock().unwrap().contains(a.exec_path.path_string()) {
            return err(format!("'{filename}' has already been declared as a regular file, not directory."));
        }
        st.declared_trees.lock().unwrap().insert(a.exec_path.path_string().to_string());
    } else {
        if st.declared_trees.lock().unwrap().contains(a.exec_path.path_string()) {
            return err(format!("'{filename}' has already been declared as a directory, not a regular file."));
        }
        st.declared_files.lock().unwrap().insert(a.exec_path.path_string().to_string());
    }
    if symlink {
        a.is_unresolved_symlink = true;
    }
    if constant_metadata {
        a.is_constant_metadata = true;
    }
    st.record_declared_artifact(a.clone());
    Ok(file_value(&a))
}

fn command_line(
    args: &Value,
    what: &str,
) -> Result<Vec<CommandLineArgs>, StarlarkError> {
    let items = sequence(args).ok_or_else(|| {
        StarlarkError(format!(
            "in call to {what}(), parameter 'arguments' got value of type '{}', want 'sequence'",
            type_name(args)
        ))
    })?;
    let mut out: Vec<CommandLineArgs> = Vec::new();
    let mut strings: Vec<String> = Vec::new();
    for v in items {
        match &v {
            Value::String(s) => strings.push(s.clone()),
            Value::Host(k, _) if k == "args" => {
                if !strings.is_empty() {
                    out.push(CommandLineArgs { args: std::mem::take(&mut strings), param_file: None, deferred: None });
                }
                let a = args_of(&v).unwrap();
                let guard = a.lock().unwrap();
                out.push(guard.finish());
            }
            other => {
                return err(format!(
                    "expected list of strings or ctx.actions.args() for arguments instead of {}",
                    type_name(other)
                ))
            }
        }
    }
    if !strings.is_empty() {
        out.push(CommandLineArgs { args: strings, param_file: None, deferred: None });
    }
    Ok(out)
}

/// `Label.getDisplayForm(mainRepoMapping)`: `//pkg:name` for the main repository, `@apparent//pkg:name`
/// when the main repository's mapping has an apparent name for the label's repository, otherwise
/// the canonical `@@repo//pkg:name`.
fn display_label(st: &CtxState, label: &Label) -> String {
    let repo = label.package_identifier().repository();
    if repo.is_main() {
        return label.canonical_form();
    }
    let canonical = label.canonical_form();
    for (apparent, canon) in st.inputs.resolver.repo_mapping_entries("") {
        if !apparent.is_empty() && canon == repo.name() {
            return canonical.replacen("@@", "@", 1).replacen(repo.name(), &apparent, 1);
        }
    }
    canonical
}

/// Writes a spilled command (`CommandHelper`) to a `<target>.run_shell_<N>.sh` script and returns
/// its artifact; the caller adds it to the action's inputs.
fn spill_command_script(st: &CtxState, shell: &str, command: &str) -> Result<Artifact, StarlarkError> {
    let idx = st.actions.lock().unwrap().len();
    let rel = st
        .package_directory()
        .get_relative_str(&format!("{}.run_shell_{idx}.sh", st.label.name()));
    let art = st.derived(rel);
    let mut w = Action::new(
        st.label.clone(),
        "FileWrite",
        ActionKind::FileWrite {
            content: FileContent::Literal(crate::command_helper::script_content(shell, command)),
            is_executable: true,
        },
    );
    w.outputs.push(art.clone());
    w.progress_message = Some(format!("Writing script {}", art.root_relative_path));
    st.register(w)?;
    Ok(art)
}

/// Expands `%{label}` (display form, with ` [for tool]` in tool configurations), `%{input}` and
/// `%{output}` like `StarlarkActionFactory`'s progress-message expansion.
fn substitute_progress(
    st: &CtxState,
    label: &Label,
    inputs: &crate::action_inputs::ActionInputs,
    outputs: &[Artifact],
    msg: &str,
) -> String {
    let mut label_str = display_label(st, label);
    if st.cfg.is_exec {
        label_str.push_str(" [for tool]");
    }
    msg.replace("%{label}", &label_str)
        .replace(
            "%{input}",
            if msg.contains("%{input}") {
                inputs.first().map(|a| a.root_relative_path.path_string().to_string()).unwrap_or_default()
            } else {
                String::new()
            }
            .as_str(),
        )
        .replace("%{output}", outputs.first().map(|a| a.root_relative_path.path_string()).unwrap_or(""))
}

fn actions_method(
    st: &Arc<CtxState>,
    ctx: &mut EvalContext,
    method: &str,
    recv: &Value,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
) -> HostResult {
    // `cc_internal.wrap_link_actions` (`WrappedStarlarkActionFactory`): non-shareable link
    // artifacts must live under the package directory (`RuleContext.getDerivedArtifact`).
    // The id is `[link:]<n>`: `link:` marks non-shareable artifacts, `<n>` the configuration the
    // artifacts are rooted in (`WrappedStarlarkActionFactory`'s `build_configuration`).
    let wrapped_unshareable = matches!(recv, Value::Host(k, id) if k == "actions" && id.starts_with("link:"));
    let wrapped_cfg: Option<BuildConfigurationKey> = match recv {
        Value::Host(k, id) if k == "actions" => {
            match id.strip_prefix("link:").unwrap_or(id).parse::<usize>() {
                Ok(n) if n > 0 => st.configuration_of(&Value::Host("configuration".into(), n.to_string())),
                _ => None,
            }
        }
        _ => None,
    };
    let wrapped_cfg = wrapped_cfg.as_ref();
    match method {
        "declare_file" => declare(st, "file", pos, kw, false, false, wrapped_cfg),
        "declare_directory" => declare(st, "directory", pos, kw, true, false, wrapped_cfg),
        "declare_symlink" => declare(st, "symlink", pos, kw, false, true, wrapped_cfg),
        // `declare_shareable_artifact(path)`: an output at an arbitrary root-relative path of the
        // configuration's bin directory (used for solib symlinks, linkstamps, ...).
        "declare_shareable_artifact" | "declare_shareable_directory" => {
            st.check_mutable(&format!("actions.{method}"))?;
            let path = want_str(
                arg(pos, kw, 0, "path").ok_or_else(|| StarlarkError(format!("{method}() missing 1 required positional argument: path")))?,
                method,
                "path",
            )?;
            if wrapped_unshareable {
                let frag = PathFragment::create(&path);
                let pkg = st.package_directory();
                if !starts_with_dir(frag.path_string(), pkg.path_string()) {
                    return err(format!(
                        "Output artifact '{}' not under package directory '{}' for target '{}'",
                        frag.path_string(),
                        pkg.path_string(),
                        st.label.canonical_form()
                    ));
                }
            }
            // A root-relative path may not leave the root (`Artifact` rejects uplevel references
            // and absolute paths), now that no `external/<repo>/` prefix is prepended to it.
            let frag = PathFragment::create(&path);
            let fs = path_of_frag(&frag);
            if fs == ".." || fs.starts_with("../") || frag.is_absolute() {
                return err(format!(
                    "the output artifact '{fs}' contains uplevel references or is absolute for target '{}'",
                    st.label.canonical_form()
                ));
            }
            let mut a = st.shareable(wrapped_cfg, frag);
            if method == "declare_shareable_directory" {
                a.is_tree_artifact = true;
                st.declared_trees.lock().unwrap().insert(a.exec_path.path_string().to_string());
            }
            Ok(file_value(&a))
        }
        "args" => {
            check_kwargs("args", pos, kw, &[])?;
            Ok(args_value(ArgsBuilder {
                context_factory: Some(args_context_factory(st)),
                ..ArgsBuilder::default()
            }))
        }
        "do_nothing" => {
            st.check_mutable("actions.do_nothing")?;
            check_kwargs("do_nothing", pos, kw, &["mnemonic", "inputs"])?;
            let mnemonic = want_str(
                arg(pos, kw, 0, "mnemonic").ok_or_else(|| StarlarkError("do_nothing() missing 1 required positional argument: mnemonic".into()))?,
                "do_nothing",
                "mnemonic",
            )?;
            let inputs = match none_or(arg(pos, kw, 1, "inputs")) {
                Some(v) => files_in(v, "inputs")?,
                None => Vec::new(),
            };
            let mut a = Action::new(
                st.label.clone(),
                &mnemonic,
                ActionKind::Spawn { executable: String::new(), arguments: Vec::new(), shell_command: None },
            );
            a.is_pseudo = true;
            a.inputs = inputs.into();
            st.register(a)?;
            Ok(Value::None)
        }
        "write" => {
            st.check_mutable("actions.write")?;
            check_kwargs("write", pos, kw, &["output", "content", "is_executable", "mnemonic", "execution_requirements"])?;
            let out = want_file(arg(pos, kw, 0, "output").ok_or_else(|| StarlarkError("write() missing 1 required positional argument: output".into()))?, "write", "output")?;
            check_output(&out, "write")?;
            let content = arg(pos, kw, 1, "content").ok_or_else(|| StarlarkError("write() missing 1 required positional argument: content".into()))?;
            let is_exec = arg(pos, kw, 2, "is_executable").map(zel_starlark::Value::is_truthy).unwrap_or(false);
            let mnemonic = match none_or(arg(pos, kw, 3, "mnemonic")) {
                Some(m) => want_str(m, "write", "mnemonic")?,
                None => "FileWrite".to_string(),
            };
            let mut write_inputs: Vec<Artifact> = Vec::new();
            let content = match content {
                Value::String(s) => FileContent::Literal(s.clone()),
                v @ Value::Host(k, _) if k == "args" => {
                    let b = args_of(v).unwrap();
                    let b = b.lock().unwrap();
                    let a = b.finish();
                    // `set_param_file_format` alone selects the file format (Args.getParameterFileType).
                    let format = b.format.or_else(|| a.param_file.as_ref().map(|p| p.format)).unwrap_or(ParamFileFormat::Shell);
                    write_inputs.extend(b.directory_artifacts.iter().cloned());
                    FileContent::Args {
                        args: b.args.clone(),
                        format,
                        flag_groups: b.groups.clone(),
                        deferred: b.deferred_plan(),
                    }
                }
                other => {
                    return err(format!(
                        "in call to write(), parameter 'content' got value of type '{}', want 'string or Args'",
                        type_name(other)
                    ))
                }
            };
            let mut a = Action::new(st.label.clone(), &mnemonic, ActionKind::FileWrite { content, is_executable: is_exec });
            a.progress_message = Some(format!("{} {}", if is_exec { "Writing script" } else { "Writing file" }, out.root_relative_path));
            if let Some(er) = none_or(arg(pos, kw, 4, "execution_requirements")) {
                a.execution_requirements = str_dict(er, "execution_requirements")?.into();
            }
            a.inputs.extend(write_inputs);
            a.outputs.push(out);
            st.register(a)?;
            Ok(Value::None)
        }
        "expand_template" => {
            st.check_mutable("actions.expand_template")?;
            check_kwargs("expand_template", pos, kw, &["template", "output", "substitutions", "is_executable", "computed_substitutions"])?;
            let template = want_file(arg(pos, kw, 0, "template").ok_or_else(|| StarlarkError("expand_template() missing 1 required positional argument: template".into()))?, "expand_template", "template")?;
            let out = want_file(arg(pos, kw, 1, "output").ok_or_else(|| StarlarkError("expand_template() missing 1 required positional argument: output".into()))?, "expand_template", "output")?;
            check_output(&out, "expand_template")?;
            let subs = match arg(pos, kw, 2, "substitutions") {
                Some(v) => str_dict_ordered(v, "substitutions")?,
                None => Vec::new(),
            };
            let is_exec = arg(pos, kw, 3, "is_executable").map(zel_starlark::Value::is_truthy).unwrap_or(false);
            let mut computed = Vec::new();
            if let Some(cs) = none_or(arg(pos, kw, 4, "computed_substitutions")) {
                match cs {
                    Value::Host(k, id) if k == "template_dict" => {
                        for entry in crate::objects::template_dict_entries(id).unwrap_or_default() {
                            match entry {
                                crate::objects::TemplateDictEntry::Literal(k, v) => {
                                    computed.push((k, v));
                                }
                                crate::objects::TemplateDictEntry::Joined { key, values, kw: akw } => {
                                    let mut b = ArgsBuilder::default();
                                    args_method(&mut b, ctx, "add_joined", &[values], &akw)?;
                                    computed.push((key, b.args.pop().unwrap_or_default()));
                                }
                            }
                        }
                    }
                    other => {
                        return err(format!(
                            "in call to expand_template(), parameter 'computed_substitutions' got value of type '{}', want 'TemplateDict or NoneType'",
                            type_name(other)
                        ));
                    }
                }
            }
            let mut seen_keys = std::collections::HashSet::new();
            for (k, _) in subs.iter().chain(computed.iter()) {
                if !seen_keys.insert(k.clone()) {
                    return err(format!("Multiple entries with same key: {k}"));
                }
            }
            let mut a = Action::new(
                st.label.clone(),
                "TemplateExpand",
                ActionKind::TemplateExpand { template: template.clone(), substitutions: subs, is_executable: is_exec, computed_substitutions: computed },
            );
            a.progress_message = Some(format!("Expanding template {}", out.root_relative_path));
            a.inputs.push(template);
            a.outputs.push(out);
            st.register(a)?;
            Ok(Value::None)
        }
        "transform_version_file" | "transform_info_file" => {
            st.check_mutable(&format!("actions.{method}"))?;
            check_kwargs(method, pos, kw, &["transform_func", "template", "output_file_name"])?;
            let func = arg(pos, kw, 0, "transform_func").cloned().ok_or_else(|| StarlarkError(format!("{method}() missing argument: transform_func")))?;
            if !matches!(func, Value::UserFunction(_) | Value::BuiltinFunction(_)) {
                return Err(StarlarkError(format!(
                    "in call to {method}(), parameter 'transform_func' got value of type '{}', want 'callable'",
                    func.type_name()
                )));
            }
            let template = want_file(arg(pos, kw, 1, "template").ok_or_else(|| StarlarkError(format!("{method}() missing argument: template")))?, method, "template")?;
            let name = want_str(arg(pos, kw, 2, "output_file_name").ok_or_else(|| StarlarkError(format!("{method}() missing argument: output_file_name")))?, method, "output_file_name")?;
            let is_volatile = method == "transform_version_file";
            let status_file = Artifact::from(crate::ArtifactData {
                is_source: false,
                is_tree_artifact: false,
                root: ArtifactRoot::Bin,
                is_unresolved_symlink: false,
                is_constant_metadata: is_volatile,
                exec_path: zel_vfs::typed_paths::ExecPath::from_fragment(PathFragment::create(if is_volatile {
                    "bazel-out/volatile-status.txt"
                } else {
                    "bazel-out/stable-status.txt"
                })),
                root_relative_path: zel_vfs::typed_paths::RootRelativePath::from_fragment(PathFragment::create(if is_volatile {
                    "volatile-status.txt"
                } else {
                    "stable-status.txt"
                })),
                owner_label: st.label.clone(),
            });
            let out_v = declare_ext(
                st,
                "file",
                &[Value::String(name)],
                &BTreeMap::new(),
                false,
                false,
                is_volatile,
                None,
            )?;
            let out = want_file(&out_v, method, "output_file_name")?;
            let func_key = format!("{}:{method}:{func:?}", st.rule.rule_class);
            let globals = ctx.globals.clone();
            let host = ctx.host.clone();
            let semantics = ctx.semantics.clone();
            let translator = crate::BuildInfoTranslator::new(
                func_key,
                Arc::new(move |status_map: &BTreeMap<String, String>| {
                    let mut eval = EvalContext::new(PathFragment::empty(), None);
                    eval.semantics = semantics.clone();
                    eval.thread.semantics = semantics.clone();
                    for (k, v) in &globals {
                        eval.globals.insert(k.clone(), v.clone());
                    }
                    eval.host = host.clone();
                    let mut d = StarlarkDict::new();
                    for (k, v) in status_map {
                        let _ = d.insert(Value::String(k.clone()), Value::String(v.clone()));
                    }
                    let arg_dict = Value::Dict(Arc::new(Mutex::new(d)));
                    let result = eval
                        .call_value(func.clone(), vec![arg_dict], BTreeMap::new())
                        .map_err(|e| e.0)?;
                    str_dict_ordered(&result, "transform_func result").map_err(|e| e.0)
                }),
            );
            // `BuildInfoFileWriteAction`: mnemonic `TranslateBuildInfo`.
            let mut a = Action::new(
                st.label.clone(),
                "TranslateBuildInfo",
                ActionKind::BuildInfoTranslate {
                    template: template.clone(),
                    status_file: status_file.clone(),
                    is_volatile,
                    translator,
                },
            );
            a.progress_message = Some(
                if is_volatile {
                    "Translating volatile BuildInfo file"
                } else {
                    "Translating stable BuildInfo file"
                }
                .to_string(),
            );
            a.inputs.push(status_file);
            a.inputs.push(template);
            a.outputs.push(out);
            st.register(a)?;
            Ok(out_v)
        }
        "template_dict" => Ok(crate::objects::new_template_dict()),
        "symlink" => {
            st.check_mutable("actions.symlink")?;
            check_kwargs("symlink", pos, kw, &["output", "target_file", "target_path", "is_executable", "progress_message", "target_type", "use_exec_root_for_source"])?;
            let out = want_file(arg(pos, kw, 0, "output").ok_or_else(|| StarlarkError("symlink() missing 1 required positional argument: output".into()))?, "symlink", "output")?;
            let tf = none_or(arg(pos, kw, 1, "target_file"));
            let tp = none_or(arg(pos, kw, 2, "target_path"));
            let tt = none_or(kw.get("target_type"));
            let is_exec = arg(pos, kw, 3, "is_executable").map(zel_starlark::Value::is_truthy).unwrap_or(false);
            let use_exec_root_for_source = none_or(kw.get("use_exec_root_for_source")).map(zel_starlark::Value::is_truthy).unwrap_or(false);
            if tf.is_some() == tp.is_some() {
                return err("Exactly one of \"target_file\" or \"target_path\" is required");
            }
            let progress = none_or(arg(pos, kw, 4, "progress_message"))
                .map(|v| want_str(v, "symlink", "progress_message"))
                .transpose()?;
            let mut a;
            if let Some(tf) = tf {
                if tt.is_some() {
                    return err("\"target_type\" cannot be used with \"target_file\"");
                }
                let input = want_file(tf, "symlink", "target_file")?;
                if out.is_unresolved_symlink {
                    return err("symlink() with \"target_file\" param requires that \"output\" be declared as a file or directory, not a symlink (did you mean to use declare_file() or declare_directory() instead of declare_symlink()?)");
                }
                if input.is_tree_artifact != out.is_tree_artifact {
                    let it = if input.is_tree_artifact { "directory" } else { "file" };
                    let ot = if out.is_tree_artifact { "directory" } else { "file" };
                    return err(format!("symlink() with \"target_file\" {it} param requires that \"output\" be declared as a {it} (did you mean to use declare_{it}() instead of declare_{ot}()?)"));
                }
                if is_exec && out.is_tree_artifact {
                    return err("symlink() with \"output\" directory param cannot be executable");
                }
                a = Action::new(
                    st.label.clone(),
                    // `SymlinkAction.getMnemonic`: `TargetType.EXECUTABLE` (`is_executable = True`).
                    if is_exec { "ExecutableSymlink" } else { "Symlink" },
                    ActionKind::Symlink { target_file: Some(input.clone()), target_path: None, is_executable: is_exec },
                );
                a.symlink_target_type = if is_exec { crate::SymlinkTargetType::Executable } else { crate::SymlinkTargetType::Other };
                a.use_exec_root_for_source = use_exec_root_for_source;
                a.inputs.push(input);
            } else {
                if !out.is_unresolved_symlink {
                    return err("symlink() with \"target_path\" param requires that \"output\" be declared as a symlink, not a file or directory (did you mean to use declare_symlink() instead of declare_file() or declare_directory()?)");
                }
                if is_exec {
                    return err("\"is_executable\" cannot be True when using \"target_path\"");
                }
                let mut sym_tt = crate::SymlinkTargetType::Unspecified;
                if let Some(t) = tt {
                    let t = want_str(t, "symlink", "target_type")?;
                    sym_tt = match t.as_str() {
                        "file" => crate::SymlinkTargetType::File,
                        "directory" => crate::SymlinkTargetType::Directory,
                        _ => return err("\"target_type\" must be one of \"file\" or \"directory\""),
                    };
                }
                let path = want_str(tp.unwrap(), "symlink", "target_path")?;
                a = Action::new(
                    st.label.clone(),
                    "UnresolvedSymlink",
                    ActionKind::Symlink { target_file: None, target_path: Some(path), is_executable: false },
                );
                a.symlink_target_type = sym_tt;
            }
            a.outputs.push(out.clone());
            a.progress_message = Some(match progress {
                Some(p) => substitute_progress(st, &st.label, &a.inputs, &a.outputs, &p),
                None => format!("Creating symlink {}", out.root_relative_path),
            });
            st.register(a)?;
            Ok(Value::None)
        }
        "run" => run_action(st, ctx, false, pos, kw),
        "run_shell" => run_action(st, ctx, true, pos, kw),
        "map_directory" => map_directory_action(st, ctx, pos, kw),
        other => err(format!("'actions' value has no field or method '{other}'")),
    }
}

fn check_output(out: &Artifact, func: &str) -> Result<(), StarlarkError> {
    if out.is_source {
        return err(format!("in call to {func}(), parameter 'output' may not be a source file"));
    }
    Ok(())
}

const RUN_PARAMS: &[&str] = &[
    "outputs", "inputs", "unused_inputs_list", "executable", "tools", "arguments", "mnemonic",
    "progress_message", "use_default_shell_env", "env", "execution_requirements", "input_manifests",
    "exec_group", "shadowed_action", "resource_set", "toolchain", "stdout",
];
const RUN_SHELL_PARAMS: &[&str] = &[
    "outputs", "inputs", "tools", "arguments", "mnemonic", "command", "progress_message",
    "use_default_shell_env", "env", "execution_requirements", "input_manifests", "exec_group",
    "shadowed_action", "resource_set", "toolchain",
];

fn run_action(
    st: &Arc<CtxState>,
    ctx: &mut EvalContext,
    shell: bool,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
) -> HostResult {
    let func = if shell { "run_shell" } else { "run" };
    st.check_mutable(&format!("actions.{func}"))?;
    let params = if shell { RUN_SHELL_PARAMS } else { RUN_PARAMS };
    check_kwargs(func, &[], kw, params)?;
    if !pos.is_empty() {
        return err(format!("{func}() accepts no positional arguments but got {}", pos.len()));
    }
    let get = |n: &str| none_or(kw.get(n));

    // outputs
    let outputs_v = kw
        .get("outputs")
        .ok_or_else(|| StarlarkError(format!("{func}() missing 1 required keyword-only argument: outputs")))?;
    let outputs = files_in(outputs_v, "outputs")?;
    let stdout = match get("stdout") {
        Some(v) => {
            let a = want_file(v, func, "stdout")?;
            if a.is_source {
                return err("param 'stdout' may not be a source file");
            }
            if a.is_tree_artifact {
                return err("param 'stdout' may not be a declared directory");
            }
            if a.is_unresolved_symlink {
                return err("param 'stdout' may not be a declared symlink");
            }
            if outputs.iter().any(|o| o.exec_path == a.exec_path) {
                return err(format!(
                    "file '{}' passed to 'stdout' may not also be listed in 'outputs'",
                    a.exec_path
                ));
            }
            Some(a)
        }
        None => None,
    };
    if outputs.is_empty() && stdout.is_none() {
        return err("param 'outputs' may not be empty while 'stdout' is not set");
    }

    // inputs
    let mut inputs: crate::action_inputs::ActionInputs = match get("inputs") {
        Some(v) => files_in_set(v, "inputs")?,
        None => Default::default(),
    };
    let mut unused_inputs_list: Option<Artifact> = None;
    if !shell {
        if let Some(u) = get("unused_inputs_list") {
            unused_inputs_list = Some(want_file(u, func, "unused_inputs_list")?);
        }
    }
    let mut shadowed_env: BTreeMap<String, String> = BTreeMap::new();
    if let Some(sa) = get("shadowed_action") {
        let act = action_of(sa).ok_or_else(|| {
            StarlarkError(format!(
                "in call to {func}(), parameter 'shadowed_action' got value of type '{}', want 'Action or NoneType'",
                type_name(sa)
            ))
        })?;
        inputs.extend(act.inputs.iter());
        let env_map = match &act.action_env {
            Some(ae) => ae.fixed_env(),
            None => &act.env,
        };
        for (k, v) in env_map {
            shadowed_env.insert(k.clone(), v.clone());
        }
    }
    let mut tool_files: Vec<Artifact> = Vec::new();

    // tools
    if let Some(t) = get("tools") {
        let items = match t {
            Value::Depset(_) | Value::List(_) | Value::Tuple(_) => sequence(t).unwrap(),
            other => {
                return err(format!(
                    "expected value of type 'sequence or depset' for 'tools' but got {} instead",
                    type_name(other)
                ))
            }
        };
        for item in items {
            if let Some(a) = artifact_of(&item) {
                tool_files.push(a);
            } else if let Value::ProviderInstance { provider_name, fields } = &item {
                if provider_name != "FilesToRunProvider" {
                    return err(format!("expected value of type 'File, FilesToRunProvider or Depset of Files' for a member of parameter 'tools' but got {} instead", provider_name));
                }
                add_files_to_run_inputs(fields, &mut tool_files);
            } else if let Value::Depset(d) = &item {
                for f in d.to_list() {
                    tool_files.push(artifact_of(&f).ok_or_else(|| StarlarkError("expected value of type 'File, FilesToRunProvider or Depset of Files' for a member of parameter 'tools' but depset has non-File member".into()))?);
                }
            } else {
                return err(format!(
                    "expected value of type 'File, FilesToRunProvider or Depset of Files' for a member of parameter 'tools' but got {} instead",
                    type_name(&item)
                ));
            }
        }
    }

    // arguments
    let arguments = match get("arguments") {
        Some(v) => command_line(v, func)?,
        None => Vec::new(),
    };

    let mut spawn_exec: String;
    let mut spawn_args: Vec<CommandLineArgs> = Vec::new();
    let mut shell_command = None;
    let mut string_command: Option<(String, bool)> = None;
    if shell {
        let cmd = kw
            .get("command")
            .ok_or_else(|| StarlarkError("run_shell() missing 1 required keyword-only argument: command".into()))?;
        let pad = !arguments.is_empty();
        match cmd {
            Value::String(c) => {
                // The shell and any script spilling are decided once `execution_requirements`
                // are known (below).
                spawn_exec = String::new();
                string_command = Some((c.clone(), pad));
                shell_command = Some(c.clone());
            }
            Value::List(_) | Value::Tuple(_) => {
                if st.cfg.bool_option("incompatible_run_shell_command_string", true) {
                    return err("'command' must be of type string. passing a sequence of strings as 'command' is deprecated. To temporarily disable this check, set --incompatible_run_shell_command_string=false.");
                }
                if !arguments.is_empty() {
                    return err("'arguments' must be empty if 'command' is a sequence of strings");
                }
                // `StarlarkActionFactory.runShell`: the sequence is the whole command line
                // (`SpawnAction.Builder.setShellCommand(List<String>)`).
                let items = match cmd {
                    Value::List(l) => l.lock().unwrap().elements.clone(),
                    Value::Tuple(t) => t.clone(),
                    _ => unreachable!(),
                };
                let mut argv = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    match item {
                        Value::String(s) => argv.push(s.clone()),
                        other => {
                            return err(format!(
                                "at index {i} of command, got element of type {}, want string",
                                type_name(other)
                            ))
                        }
                    }
                }
                if argv.is_empty() {
                    return err("'command' must not be an empty sequence");
                }
                spawn_exec = argv.remove(0);
                spawn_args.push(CommandLineArgs { args: argv, param_file: None, deferred: None });
            }
            other => {
                return err(format!(
                    "expected string or list of strings for command instead of {}",
                    type_name(other)
                ))
            }
        }
        spawn_args.extend(arguments);
    } else {
        let ex = kw
            .get("executable")
            .ok_or_else(|| StarlarkError("run() missing 1 required keyword-only argument: executable".into()))?;
        match ex {
            Value::String(s) => spawn_exec = s.clone(),
            v if artifact_of(v).is_some() => {
                let a = artifact_of(v).unwrap();
                spawn_exec = crate::location::callable_path(a.exec_path.path_string());
                // `StarlarkActionFactory.run`: if `executable` came from a dependency's
                // `FilesToRunProvider`, include its runfiles too (`getExecutableRunfiles`).
                for deps in st.deps.values() {
                    for dep in deps {
                        if let Some(Value::ProviderInstance { fields, .. }) = dep.providers.get("DefaultInfo") {
                            if let Some(Value::ProviderInstance { provider_name, fields: ftr }) = fields.get("files_to_run") {
                                if provider_name == "FilesToRunProvider"
                                    && ftr.get("executable").and_then(artifact_of).as_ref().map(|e| &e.exec_path) == Some(&a.exec_path)
                                {
                                    add_files_to_run_inputs(ftr, &mut tool_files);
                                }
                            }
                        }
                    }
                }
                tool_files.push(a);
            }
            Value::ProviderInstance { provider_name, fields } if provider_name == "FilesToRunProvider" => {
                match fields.get("executable").and_then(artifact_of) {
                    Some(a) => {
                        spawn_exec = crate::location::callable_path(a.exec_path.path_string());
                        add_files_to_run_inputs(fields, &mut tool_files);
                    }
                    None => return err("run(): FilesToRunProvider has no executable"),
                }
            }
            other => {
                return err(format!(
                    "expected file or string for \"executable\" but got {} instead",
                    type_name(other)
                ))
            }
        }
        spawn_args.extend(arguments);
    }
    let _ = &mut spawn_exec;

    // mnemonic
    let mnemonic = match get("mnemonic") {
        Some(m) => {
            let m = want_str(m, func, "mnemonic")?;
            if m.is_empty() || !m.chars().all(char::is_alphanumeric) {
                return err(format!("mnemonic must only contain letters and/or digits, and have non-zero length, was: \"{m}\""));
            }
            m
        }
        None => "Action".to_string(),
    };

    let mut env = shadowed_env;
    if let Some(v) = get("env") {
        env.extend(str_dict(v, "env")?);
    }
    let mut exec_req = match get("execution_requirements") {
        Some(v) => str_dict(v, "execution_requirements")?
            .into_iter()
            .filter(|(k, _)| is_legal_exec_info_key(k))
            .collect(),
        None => BTreeMap::new(),
    };
    if st.cfg.bool_option("incompatible_allow_tags_propagation", true) {
        if let Some(zel_packages::attr::AttrValue::StrList(tags)) = st.rule.attr_or_default("tags") {
            for tag in tags {
                if is_legal_exec_info_key(&tag) {
                    exec_req.entry(tag).or_insert_with(String::new);
                }
            }
        }
    }
    if st.in_subrule.load(std::sync::atomic::Ordering::Relaxed) {
        for k in ["exec_group", "toolchain"] {
            if get(k).is_some_and(|v| !matches!(v, Value::None)) {
                return err(format!(
                    "in call to {func}(), parameter '{k}' cannot be used inside a subrule (subrule actions run in the parent rule's default exec group)"
                ));
            }
        }
    }
    let mut exec_group = match get("exec_group") {
        Some(g) => {
            let g = want_str(g, func, "exec_group")?;
            if !st.exec_groups.contains(&g) {
                return err(format!("Action declared for non-existent exec group '{g}'."));
            }
            if g == "default-exec-group" || !is_valid_starlark_ident(&g) {
                return err(format!("Invalid name for exec group '{g}'."));
            }
            Some(g)
        }
        None => None,
    };
    if let Some(tc_v) = get("toolchain") {
        let k = transform_toolchain_key(st, ctx, tc_v)?;
        let matches_key = |m: &BTreeMap<String, Value>| {
            m.contains_key(&k)
                || (k.starts_with("//") && m.keys().any(|c| c.starts_with("@@") && c.ends_with(&k)))
        };
        if let Some(ref eg) = exec_group {
            let in_eg = st
                .inputs
                .exec_group_toolchains
                .get(eg)
                .is_some_and(matches_key);
            if !in_eg {
                return err(format!(
                    "Action declared for exec group '{eg}', which does not have toolchain '{k}'"
                ));
            }
        } else if matches_key(&st.inputs.toolchains) {
            // Default exec group declares this toolchain.
        } else {
            let matching_egs: Vec<String> = st
                .inputs
                .exec_group_toolchains
                .iter()
                .filter(|(_, m)| matches_key(m))
                .map(|(g, _)| g.clone())
                .collect();
            if matching_egs.len() == 1 {
                exec_group = Some(matching_egs[0].clone());
            } else if matching_egs.is_empty() {
                return err(format!(
                    "Action declared for non-existent toolchain '{k}'."
                ));
            } else {
                return err(format!(
                    "Toolchain '{k}' is declared in multiple exec groups [{}]; specify 'exec_group' explicitly",
                    matching_egs.join(", ")
                ));
            }
        }
    }
    if let Some((command, pad)) = string_command {
        // `CommandHelper`: shell selection honors `requires-darwin`, and over-long commands are
        // spilled into a script.
        let shell_exe = crate::command_helper::resolve_shell(st.cfg.option_str("shell_executable").as_deref(), &exec_req);
        spawn_exec = shell_exe.clone();
        let head = if crate::command_helper::needs_script(&command, exec_os_for_group(st, exec_group.as_deref()) == "WINDOWS") {
            let script = spill_command_script(st, &shell_exe, &command)?;
            let path = script.exec_path.path_string().to_string();
            inputs.push(script);
            shell_command = None;
            vec![path]
        } else {
            let mut head = vec!["-c".to_string(), command];
            if pad {
                head.push(String::new());
            }
            head
        };
        spawn_args.insert(0, CommandLineArgs { args: head, param_file: None, deferred: None });
    }
    inputs.extend(tool_files.iter().cloned());
    let mut resource_set = ResourceSet::default();
    if let Some(rs) = get("resource_set") {
        let os = if cfg!(target_os = "macos") { "osx" } else { "linux" };
        let d = match rs {
            Value::Dict(_) => rs.clone(),
            f @ (Value::UserFunction(_) | Value::BuiltinFunction(_)) => {
                if let Value::UserFunction(u) = f {
                    if !u.closure.scopes.is_empty() || u.name == "<lambda>" {
                        return err(format!(
                            "to avoid unintended retention of analysis data structures, the function (declared at {}) must be declared by a top-level def statement",
                            u.location
                        ));
                    }
                }
                ctx.call_value(
                    f.clone(),
                    vec![Value::String(os.to_string()), Value::Int(BigInt::from_i64(inputs.raw_len() as i64))],
                    BTreeMap::new(),
                )?
            }
            other => {
                return err(format!(
                    "in call to {func}(), parameter 'resource_set' got value of type '{}', want 'callable, dict or NoneType'",
                    type_name(other)
                ))
            }
        };
        let Value::Dict(dd) = d else { return err("resource_set callback must return a dict") };
        let items_rs = dd.lock().unwrap().items();
        let mut illegal = Vec::new();
        for (k, _) in &items_rs {
            let Value::String(k) = k else { return err("resource_set keys must be strings") };
            if !matches!(k.as_str(), "cpu" | "memory" | "local_test") {
                illegal.push(k.clone());
            }
        }
        if !illegal.is_empty() {
            return err(format!("Illegal resource keys: ({})", illegal.join(",")));
        }
        for (k, v) in items_rs {
            let Value::String(k) = k else { unreachable!() };
            let num = match &v {
                Value::Int(i) => i.to_f64(),
                Value::Float(f) => *f,
                _ => return err(format!("Illegal resource value type for key {k}: got {}, want int or float", type_name(&v))),
            };
            match k.as_str() {
                "cpu" => resource_set.cpu = num,
                "memory" => resource_set.memory_mb = num,
                "local_test" => resource_set.local_test_count = num as i32,
                _ => unreachable!(),
            }
        }
    }
    let progress = get("progress_message")
        .map(|p| want_str(p, func, "progress_message"))
        .transpose()?
        .map(|p| substitute_progress(st, &st.label, &inputs, &outputs, &p));
    let mut all_outputs = outputs;
    if let Some(s) = &stdout {
        all_outputs.push(s.clone());
    }
    if let Some(ref ua) = unused_inputs_list {
        exec_req.insert(
            "internal-inline-outputs".to_string(),
            ua.exec_path.path_string().to_string(),
        );
    }
    let mut a = Action::new(
        st.label.clone(),
        &mnemonic,
        ActionKind::Spawn { executable: spawn_exec, arguments: spawn_args, shell_command },
    );
    a.progress_message = progress;
    a.env = env.into();
    a.execution_requirements = exec_req.into();
    a.inputs = inputs;
    a.tools = dedup(tool_files);
    a.outputs = all_outputs;
    a.unused_inputs_list = unused_inputs_list;
    a.resource_set = resource_set;
    a.use_default_shell_env = get("use_default_shell_env").map(zel_starlark::Value::is_truthy).unwrap_or(false);
    a.exec_group = exec_group;
    st.register(a)?;
    Ok(Value::None)
}

fn is_legal_exec_info_key(tag: &str) -> bool {
    tag.starts_with("block-")
        || tag.starts_with("requires-")
        || tag.starts_with("no-")
        || tag.starts_with("supports-")
        || tag.starts_with("disable-")
        || tag.starts_with("cpu:")
        || tag.starts_with("resources:")
        || tag == "local"
        || tag == "worker-key-mnemonic"
}

fn is_valid_starlark_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false };
    (first.is_ascii_alphabetic() || first == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn add_files_to_run_inputs<F: zel_util::compact_map::FieldLookup<Value>>(
    fields: &F,
    out: &mut Vec<Artifact>,
) {
    if let Some(e) = fields.field("executable").and_then(artifact_of) {
        out.push(e);
    }
    if let Some(m) = fields.field("runfiles_manifest").and_then(artifact_of) {
        out.push(m);
    }
    if let Some(rm) = fields.field("repo_mapping_manifest").and_then(artifact_of) {
        out.push(rm);
    }
    if let Some(r) = fields.field("_runfiles").and_then(runfiles_of) {
        out.extend(r.artifacts.iter().cloned());
        out.extend(r.symlinks.values().cloned());
        out.extend(r.root_symlinks.values().cloned());
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FingerprintNodeKind {
    List,
    Dict,
    Set,
    Struct,
    UserFunction,
    ClosureScope,
    Module,
}

#[derive(Default)]
struct StarlarkFingerprintState {
    active: Vec<(FingerprintNodeKind, usize)>,
    memo: std::collections::HashMap<(FingerprintNodeKind, usize), String>,
    /// Fingerprint user functions by identity instead of by code (see
    /// [`fingerprint_args_identity`]); the functions seen are kept alive in `pins`.
    functions_by_identity: bool,
    pins: Vec<Arc<dyn std::any::Any + Send + Sync>>,
}

fn merge_min_anc(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

impl StarlarkFingerprintState {
    fn enter_node<F>(
        &mut self,
        fp: &mut zel_util::Fingerprint,
        kind: FingerprintNodeKind,
        tag: &str,
        ptr: usize,
        build: F,
    ) -> Option<usize>
    where
        F: FnOnce(&mut Self, &mut zel_util::Fingerprint) -> Option<usize>,
    {
        let my_depth = self.active.len();
        if let Some(pos) = self.active.iter().rposition(|&(k, p)| k == kind && p == ptr) {
            let rel_depth = (my_depth - 1 - pos) as u64;
            fp.add_str("Cycle").add_str(tag).add_u64(rel_depth);
            return Some(pos);
        }
        if let Some(cached) = self.memo.get(&(kind, ptr)) {
            fp.add_str(tag).add_str(cached);
            return None;
        }
        self.active.push((kind, ptr));
        let mut sub_fp = zel_util::Fingerprint::new();
        let min_anc = build(self, &mut sub_fp);
        self.active.pop();
        let digest = sub_fp.hex_digest_and_reset();
        fp.add_str(tag).add_str(&digest);
        let self_contained = match min_anc {
            None => true,
            Some(idx) => idx >= my_depth,
        };
        if self_contained {
            self.memo.insert((kind, ptr), digest);
            None
        } else {
            min_anc
        }
    }
}

/// Digests of depset nodes, shared by every action of the process (Bazel's
/// `NestedSetFingerprintCache`): a node's digest covers its order, the fingerprints of its direct
/// elements and the digests of its children, so a depset shared by many actions is walked once
/// instead of being flattened for each of them. A node never changes after it was built and
/// depset ids are unique per process (deserialized nodes get content-addressed ids), so the
/// cache needs no invalidation; it is emptied when it grows past [`DEPSET_DIGESTS_MAX`].
static DEPSET_DIGESTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<DepsetDigestKey, Arc<str>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

const DEPSET_DIGESTS_MAX: usize = 2_000_000;

type DepsetDigestKey = (u64, &'static str, &'static str);

fn depset_digest_key(d: &zel_starlark::Depset) -> DepsetDigestKey {
    (d.id, d.order.as_str(), d.node_order().as_str())
}

// Depsets and shared functions/modules whose digest is being computed on this thread.
//
// Digests are cached for the whole process, so a cached digest must depend only on the node it
// belongs to. Depset digests are cached at any depth (depsets nest through their elements, and
// walking them again for every outer depset is exponential) unless they were cut short at a
// depset further up the stack. Function and module digests cover cyclic structures (a module
// and its functions reach each other), so only a walk that starts with an empty stack reads or
// fills those caches; everything it reaches is walked inline, with the ordinary cycle handling
// of [`StarlarkFingerprintState`].
thread_local! {
    static DIGEST_STACK: std::cell::RefCell<Vec<DepsetDigestKey>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Depset back edges cut on this thread; digests computed while it changed depend on where
    /// the walk started.
    static DEPSET_CYCLE_CUTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn digest_stack_is_empty() -> bool {
    DIGEST_STACK.with(|s| s.borrow().is_empty())
}

/// Marks a top-level shared function or module as being digested, so that walks nested in it
/// are not top-level. Pops on drop, including when unwinding.
struct DigestFrame {
    index: usize,
}

impl DigestFrame {
    fn enter(key: DepsetDigestKey) -> Self {
        DIGEST_STACK.with(|s| {
            let mut s = s.borrow_mut();
            s.push(key);
            Self { index: s.len() - 1 }
        })
    }
}

impl Drop for DigestFrame {
    fn drop(&mut self) {
        DIGEST_STACK.with(|s| s.borrow_mut().truncate(self.index));
    }
}

/// The key under which a shared function or module is on the stack: no depset has id 0 with
/// these order names.
fn shared_stack_key(ptr: usize) -> DepsetDigestKey {
    (ptr as u64, "shared", "shared")
}

fn depset_digest(root: &Arc<zel_starlark::Depset>) -> Arc<str> {
    let top_level = digest_stack_is_empty();
    let cached = |key: &DepsetDigestKey| {
        DEPSET_DIGESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    };
    let root_key = depset_digest_key(root);
    // A depset reached again from its own elements (through a function's closure or globals) is
    // digested as a cycle instead of recursing forever.
    let on_stack = DIGEST_STACK.with(|s| {
        let s = s.borrow();
        s.iter().position(|k| *k == root_key).map(|pos| s.len() - pos)
    });
    if let Some(distance) = on_stack {
        // Say which ancestor the edge closes on, as the per-walk cycle markers do.
        DEPSET_CYCLE_CUTS.with(|c| c.set(c.get() + 1));
        return Arc::from(format!("Cycle{distance}"));
    }
    // Only after the check above, so that another thread publishing a depset this walk has in
    // progress cannot replace a cut with its digest.
    if let Some(digest) = cached(&root_key) {
        return digest;
    }
    let cuts_before = DEPSET_CYCLE_CUTS.with(std::cell::Cell::get);
    let _frame = DigestFrame::enter(root_key);
    // Post-order over the DAG without recursion: depset chains can be thousands of nodes deep.
    let mut computed: std::collections::HashMap<DepsetDigestKey, Arc<str>> =
        std::collections::HashMap::new();
    let mut stack: Vec<(Arc<zel_starlark::Depset>, bool)> = vec![(root.clone(), false)];
    while let Some((node, children_done)) = stack.pop() {
        let key = depset_digest_key(&node);
        if computed.contains_key(&key) {
            continue;
        }
        if !children_done {
            if let Some(digest) = cached(&key) {
                computed.insert(key, digest);
                continue;
            }
            stack.push((node.clone(), true));
            for child in &node.transitive {
                stack.push((child.clone(), false));
            }
            continue;
        }
        let mut fp = zel_util::Fingerprint::new();
        fp.add_str(node.order.as_str())
            .add_str(node.node_order().as_str())
            .add_u64(node.direct.len() as u64);
        let mut state = StarlarkFingerprintState::default();
        for item in &node.direct {
            fingerprint_starlark_value(&mut fp, item, &mut state);
        }
        fp.add_u64(node.transitive.len() as u64);
        for child in &node.transitive {
            let child_key = depset_digest_key(child);
            let digest = computed
                .get(&child_key)
                .cloned()
                .or_else(|| cached(&child_key))
                .expect("children are digested before their parent");
            fp.add_str(&digest);
        }
        computed.insert(key, Arc::from(fp.hex_digest_and_reset()));
    }
    let digest = computed
        .get(&depset_digest_key(root))
        .cloned()
        .expect("the root was digested");
    if DEPSET_CYCLE_CUTS.with(std::cell::Cell::get) != cuts_before {
        // A digest cut short at a depset further up depends on where the walk started. Only a
        // walk that started with nothing in progress cuts at its own root, whose digest is then
        // its own; the nodes below were cut at the root.
        if !top_level {
            return digest;
        }
        computed.retain(|key, _| *key == root_key);
    }
    let mut shared = DEPSET_DIGESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if shared.len() + computed.len() > DEPSET_DIGESTS_MAX {
        shared.clear();
    }
    shared.extend(computed);
    digest
}


type SharedDigests<T> =
    std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<usize, (Arc<T>, Arc<str>)>>>;

/// Digests of module-level functions and of modules, by identity. The cache holds an `Arc` of
/// each node, so an address is never reused for another node while its digest is cached. Functions
/// without a closure and modules do not change once their module finished loading, which is
/// before any action that uses them is created.
static USER_FUNCTION_DIGESTS: SharedDigests<zel_starlark::syntax::ast::UserFunctionDef> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
static MODULE_DIGESTS: SharedDigests<zel_starlark::syntax::ast::ModuleEnv> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

const SHARED_DIGESTS_MAX: usize = 200_000;

/// [`StarlarkFingerprintState::enter_node`] for a node whose digest is cached process-wide.
#[allow(clippy::too_many_arguments)]
fn fingerprint_shared_node<T>(
    fp: &mut zel_util::Fingerprint,
    state: &mut StarlarkFingerprintState,
    cache: &'static SharedDigests<T>,
    node: &Arc<T>,
    kind: FingerprintNodeKind,
    tag: &str,
    build: impl FnOnce(&mut StarlarkFingerprintState, &mut zel_util::Fingerprint) -> Option<usize>,
) -> Option<usize> {
    let ptr = Arc::as_ptr(node) as usize;
    if !digest_stack_is_empty() {
        // Inside another digest: walk inline, without reading or filling the caches.
        return state.enter_node(fp, kind, tag, ptr, build);
    }
    let cached = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&ptr)
        .map(|(_, digest)| digest.clone());
    if let Some(digest) = cached {
        fp.add_str(tag).add_str(&digest);
        return None;
    }
    let digest: Arc<str> = {
        let _frame = DigestFrame::enter(shared_stack_key(ptr));
        let mut fresh = StarlarkFingerprintState::default();
        let mut scratch = zel_util::Fingerprint::new();
        fresh.enter_node(&mut scratch, kind, tag, ptr, build);
        match fresh.memo.remove(&(kind, ptr)) {
            Some(d) => Arc::from(d),
            None => Arc::from(scratch.hex_digest_and_reset()),
        }
    };
    {
        let mut shared = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if shared.len() >= SHARED_DIGESTS_MAX {
            shared.clear();
        }
        shared.insert(ptr, (node.clone(), digest.clone()));
    }
    fp.add_str(tag).add_str(&digest);
    None
}

fn fingerprint_user_function(
    u: &Arc<zel_starlark::syntax::ast::UserFunctionDef>,
    st: &mut StarlarkFingerprintState,
    sub: &mut zel_util::Fingerprint,
) -> Option<usize> {
    sub.add_str(&u.name)
        .add_str(&u.location.to_string())
        .add_str(u.repr_override.as_deref().unwrap_or(""))
        .add_str(&format!("{:?}", u.params))
        .add_str(&format!("{:?}", u.body));
    sub.add_u64(u.closure.scopes.len() as u64);
    let mut min_anc = None;
    for scope in &u.closure.scopes {
        let sptr = Arc::as_ptr(scope) as usize;
        min_anc = merge_min_anc(
            min_anc,
            st.enter_node(
                sub,
                FingerprintNodeKind::ClosureScope,
                "ClosureScope",
                sptr,
                |st2, ssub| {
                    let vars: Vec<(String, Value)> = scope
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    ssub.add_u64(vars.len() as u64);
                    let mut sm = None;
                    for (k, v) in &vars {
                        ssub.add_str(k);
                        sm = merge_min_anc(sm, fingerprint_starlark_value(ssub, v, st2));
                    }
                    sm
                },
            ),
        );
    }
    if let Some(m) = &u.module {
        let mlabel = m.label_string.lock().unwrap().clone().unwrap_or_default();
        sub.add_str(&mlabel);
        min_anc = merge_min_anc(
            min_anc,
            fingerprint_shared_node(
                sub,
                st,
                &MODULE_DIGESTS,
                m,
                FingerprintNodeKind::Module,
                "Module",
                |st2, msub| {
                    let globals: Vec<(String, Value)> = m
                        .globals
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    msub.add_u64(globals.len() as u64);
                    let mut mm = None;
                    for (k, v) in &globals {
                        msub.add_str(k);
                        mm = merge_min_anc(mm, fingerprint_starlark_value(msub, v, st2));
                    }
                    mm
                },
            ),
        );
    }
    min_anc
}

fn fingerprint_starlark_value(
    fp: &mut zel_util::Fingerprint,
    val: &Value,
    state: &mut StarlarkFingerprintState,
) -> Option<usize> {
    if let Some(art) = artifact_of(val) {
        fp.add_str("Artifact")
            .add_str(art.exec_path.path_string())
            .add_bool(art.is_source)
            .add_bool(art.is_tree_artifact)
            .add_bool(art.is_unresolved_symlink)
            // `map_each` can read `owner` and `short_path`, which the execution path alone
            // does not determine.
            .add_str(&format!("{:?}", art.owner_label))
            .add_str(art.root_relative_path.path_string());
        return None;
    }
    if let Some(rf) = runfiles_of(val) {
        fp.add_str("Runfiles")
            .add_u64(rf.artifacts.len() as u64);
        for a in &rf.artifacts {
            fp.add_str(a.exec_path.path_string());
        }
        let syms = rf.ordered_symlinks();
        fp.add_u64(syms.len() as u64);
        for (k, a) in syms {
            fp.add_str(&k).add_str(a.exec_path.path_string());
        }
        let rsyms = rf.ordered_root_symlinks();
        fp.add_u64(rsyms.len() as u64);
        for (k, a) in rsyms {
            fp.add_str(&k).add_str(a.exec_path.path_string());
        }
        return None;
    }
    match val {
        Value::None => {
            fp.add_str("None");
            None
        }
        Value::Bool(b) => {
            fp.add_str("Bool").add_bool(*b);
            None
        }
        Value::Int(i) => {
            fp.add_str("Int").add_str(&i.to_string());
            None
        }
        Value::Float(f) => {
            fp.add_str("Float").add_u64(f.to_bits());
            None
        }
        Value::String(s) => {
            fp.add_str("String").add_str(s);
            None
        }
        Value::Label(l) => {
            fp.add_str("Label").add_str(&l.unambiguous_canonical_form());
            None
        }
        Value::Range(_) => {
            fp.add_str("Range").add_str(&val.repr());
            None
        }
        Value::SelectorList(sel) => {
            fp.add_str("SelectorList").add_u64(sel.elements.len() as u64);
            let mut min_anc = None;
            for elem in &sel.elements {
                match elem {
                    zel_starlark::SelectorElement::Native(v) => {
                        fp.add_str("Native");
                        min_anc = merge_min_anc(min_anc, fingerprint_starlark_value(fp, v, state));
                    }
                    zel_starlark::SelectorElement::Select { entries, no_match_error } => {
                        fp.add_str("Select").add_str(no_match_error).add_u64(entries.len() as u64);
                        for (k, v) in entries {
                            fp.add_str(k);
                            min_anc =
                                merge_min_anc(min_anc, fingerprint_starlark_value(fp, v, state));
                        }
                    }
                }
            }
            min_anc
        }
        Value::List(l) => {
            let ptr = Arc::as_ptr(l) as usize;
            state.enter_node(fp, FingerprintNodeKind::List, "List", ptr, |st, sub| {
                let elems = l.lock().unwrap().elements.clone();
                sub.add_u64(elems.len() as u64);
                let mut min_anc = None;
                for e in &elems {
                    min_anc = merge_min_anc(min_anc, fingerprint_starlark_value(sub, e, st));
                }
                min_anc
            })
        }
        Value::Tuple(elems) => {
            fp.add_str("Tuple").add_u64(elems.len() as u64);
            let mut min_anc = None;
            for e in elems {
                min_anc = merge_min_anc(min_anc, fingerprint_starlark_value(fp, e, state));
            }
            min_anc
        }
        Value::Dict(d) => {
            let ptr = Arc::as_ptr(d) as usize;
            state.enter_node(fp, FingerprintNodeKind::Dict, "Dict", ptr, |st, sub| {
                let items = d.lock().unwrap().items();
                sub.add_u64(items.len() as u64);
                let mut min_anc = None;
                for (k, v) in &items {
                    min_anc = merge_min_anc(min_anc, fingerprint_starlark_value(sub, k, st));
                    min_anc = merge_min_anc(min_anc, fingerprint_starlark_value(sub, v, st));
                }
                min_anc
            })
        }
        Value::Set(s) => {
            let ptr = Arc::as_ptr(s) as usize;
            state.enter_node(fp, FingerprintNodeKind::Set, "Set", ptr, |st, sub| {
                let elems = s.lock().unwrap().elements.clone();
                sub.add_u64(elems.len() as u64);
                let mut min_anc = None;
                let mut elem_digests = Vec::with_capacity(elems.len());
                for e in &elems {
                    let mut efp = zel_util::Fingerprint::new();
                    min_anc = merge_min_anc(min_anc, fingerprint_starlark_value(&mut efp, e, st));
                    elem_digests.push(efp.hex_digest_and_reset());
                }
                elem_digests.sort();
                for d in &elem_digests {
                    sub.add_str(d);
                }
                min_anc
            })
        }
        Value::Depset(d) => {
            fp.add_str("Depset").add_str(&depset_digest(d));
            None
        }
        Value::Struct(s) => {
            let ptr = Arc::as_ptr(s) as usize;
            state.enter_node(fp, FingerprintNodeKind::Struct, "Struct", ptr, |st, sub| {
                sub.add_str(s.opaque_class.as_deref().unwrap_or(""))
                    .add_u64(s.fields.len() as u64);
                let mut min_anc = None;
                for (k, v) in &s.fields {
                    sub.add_str(k);
                    min_anc = merge_min_anc(min_anc, fingerprint_starlark_value(sub, v, st));
                }
                min_anc
            })
        }
        Value::Provider { name } => {
            fp.add_str("Provider").add_str(name);
            None
        }
        Value::ProviderInstance {
            provider_name,
            fields,
        } => {
            fp.add_str("ProviderInstance")
                .add_str(provider_name)
                .add_u64(fields.len() as u64);
            let mut min_anc = None;
            for (k, v) in fields {
                fp.add_str(k);
                min_anc = merge_min_anc(min_anc, fingerprint_starlark_value(fp, v, state));
            }
            min_anc
        }
        Value::RuleCallable {
            rule_class,
            executable,
            test,
        } => {
            fp.add_str("RuleCallable")
                .add_str(rule_class)
                .add_bool(*executable)
                .add_bool(*test);
            None
        }
        Value::BuiltinFunction(name) => {
            fp.add_str("BuiltinFunction").add_str(name);
            None
        }
        Value::UserFunction(u) if state.functions_by_identity => {
            fp.add_str("UserFunctionIdentity")
                .add_u64(Arc::as_ptr(u) as usize as u64);
            state.pins.push(u.clone());
            None
        }
        Value::UserFunction(u) if u.closure.scopes.is_empty() => {
            // A module-level function (a typical `map_each`) is the same value in every action
            // that uses it: digest it, and the module it lives in, once per process.
            fingerprint_shared_node(
                fp,
                state,
                &USER_FUNCTION_DIGESTS,
                u,
                FingerprintNodeKind::UserFunction,
                "UserFunction",
                |st, sub| fingerprint_user_function(u, st, sub),
            )
        }
        Value::UserFunction(u) => {
            let ptr = Arc::as_ptr(u) as usize;
            state.enter_node(
                fp,
                FingerprintNodeKind::UserFunction,
                "UserFunction",
                ptr,
                |st, sub| fingerprint_user_function(u, st, sub),
            )
        }
        Value::Host(k, id) => {
            fp.add_str("Host").add_str(k);
            if k == "path" || k == "dotted_version" || k == "obj" {
                fp.add_str(id);
            }
            None
        }
    }
}

const MAP_DIRECTORY_PARAMS: &[&str] = &[
    "input_directories",
    "additional_inputs",
    "output_directories",
    "tools",
    "additional_params",
    "execution_requirements",
    "exec_group",
    "toolchain",
    "use_default_shell_env",
    "env",
    "mnemonic",
    "resource_set",
    "implementation",
];

fn validate_map_dir_inputs_dict(
    entries: Vec<(Value, Value)>,
    what: &str,
    all_inputs: &mut Vec<Artifact>,
    tool_files: Option<&mut Vec<Artifact>>,
) -> Result<Vec<(Value, Value)>, StarlarkError> {
    let mut tool_out = tool_files;
    let mut validated = Vec::with_capacity(entries.len());
    for (k, v) in entries {
        let ks = want_str(&k, "map_directory", what)?;
        if let Some(a) = artifact_of(&v) {
            all_inputs.push(a.clone());
            if let Some(tf) = tool_out.as_deref_mut() {
                tf.push(a);
            }
        } else if let Value::ProviderInstance {
            provider_name,
            fields,
        } = &v
        {
            if provider_name != "FilesToRunProvider" {
                return err(format!(
                    "Expected one of [File, FilesToRunProvider, depset]; but got {provider_name} in {what}['{ks}']."
                ));
            }
            let mut ftr_files = Vec::new();
            add_files_to_run_inputs(fields, &mut ftr_files);
            all_inputs.extend(ftr_files.iter().cloned());
            if let Some(tf) = tool_out.as_deref_mut() {
                tf.extend(ftr_files);
            }
        } else if let Value::Depset(d) = &v {
            for item in d.to_list() {
                let a = artifact_of(&item).ok_or_else(|| {
                    StarlarkError(format!(
                        "Expected a Depset of Files in {what}['{ks}'], got member of type {}",
                        type_name(&item)
                    ))
                })?;
                all_inputs.push(a.clone());
                if let Some(tf) = tool_out.as_deref_mut() {
                    tf.push(a);
                }
            }
        } else {
            return err(format!(
                "Expected one of [File, FilesToRunProvider, depset]; but got {} in {what}['{ks}'].",
                type_name(&v)
            ));
        }
        v.freeze();
        validated.push((Value::String(ks), v));
    }
    Ok(validated)
}

#[derive(Clone)]
struct StarlarkMapDirectoryExpander {
    base_state: Arc<CtxState>,
    semantics: zel_starlark::StarlarkSemantics,
    globals: BTreeMap<String, Value>,
    main_repo_mapping: Option<Arc<BTreeMap<String, String>>>,
    input_directories: Vec<(String, Artifact)>,
    output_directories: Vec<(String, Artifact)>,
    additional_inputs: Vec<(Value, Value)>,
    tools: Vec<(Value, Value)>,
    additional_params: Vec<(Value, Value)>,
    implementation: Value,
    expanded_mnemonic: String,
    env: BTreeMap<String, String>,
    use_default_shell_env: bool,
    execution_requirements: BTreeMap<String, String>,
    exec_group: Option<String>,
    resource_set: ResourceSet,
    fingerprint: String,
}

impl std::fmt::Debug for StarlarkMapDirectoryExpander {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StarlarkMapDirectoryExpander")
            .field("owner", &self.base_state.label)
            .field("expanded_mnemonic", &self.expanded_mnemonic)
            .finish()
    }
}

struct TemplateCallState {
    sub_st: Arc<CtxState>,
    allowed_output_dirs: BTreeSet<String>,
    expanded_mnemonic: String,
    env: BTreeMap<String, String>,
    use_default_shell_env: bool,
    execution_requirements: BTreeMap<String, String>,
    exec_group: Option<String>,
    resource_set: ResourceSet,
}

impl crate::MapDirectoryExpander for StarlarkMapDirectoryExpander {
    fn key_fingerprint(&self) -> String {
        self.fingerprint.clone()
    }

    fn expand(
        &self,
        discovered_children: &BTreeMap<String, Vec<(String, Artifact)>>,
    ) -> Result<Vec<crate::ActionAnalysisMetadata>, String> {
        let b = &self.base_state;
        let sub_st = fresh_execution_state(b);

        let allowed_output_dirs: BTreeSet<String> = self
            .output_directories
            .iter()
            .map(|(_, a)| a.exec_path.path_string().to_string())
            .collect();

        let tcall = Arc::new(TemplateCallState {
            sub_st: sub_st.clone(),
            allowed_output_dirs,
            expanded_mnemonic: self.expanded_mnemonic.clone(),
            env: self.env.clone(),
            use_default_shell_env: self.use_default_shell_env,
            execution_requirements: self.execution_requirements.clone(),
            exec_group: self.exec_group.clone(),
            resource_set: self.resource_set.clone(),
        });

        let mut in_dirs_entries = Vec::with_capacity(self.input_directories.len());
        for (k, dir) in &self.input_directories {
            let children_vals: Vec<Value> = discovered_children
                .get(k)
                .map(|kids| {
                    kids.iter()
                        .map(|(rel, art)| crate::objects::tree_file_value(art, rel.clone()))
                        .collect()
                })
                .unwrap_or_default();
            in_dirs_entries.push((
                Value::String(k.clone()),
                expanded_directory_value(dir.clone(), children_vals),
            ));
        }
        let out_dirs_entries: Vec<(Value, Value)> = self
            .output_directories
            .iter()
            .map(|(k, dir)| (Value::String(k.clone()), file_value(dir)))
            .collect();

        let mut cb_kw = BTreeMap::new();
        cb_kw.insert("input_directories".to_string(), mk_dict_frozen(in_dirs_entries));
        cb_kw.insert("output_directories".to_string(), mk_dict_frozen(out_dirs_entries));
        cb_kw.insert(
            "additional_inputs".to_string(),
            mk_dict_frozen(self.additional_inputs.clone()),
        );
        cb_kw.insert("tools".to_string(), mk_dict_frozen(self.tools.clone()));
        cb_kw.insert(
            "additional_params".to_string(),
            mk_dict_frozen(self.additional_params.clone()),
        );

        let mut ectx = EvalContext::new(b.pkg_dir.clone(), None);
        ectx.semantics = self.semantics.clone();
        ectx.thread.semantics = self.semantics.clone();
        for (k, v) in &self.globals {
            ectx.globals.insert(k.clone(), v.clone());
        }
        ectx.main_repo_mapping = self.main_repo_mapping.clone();
        ectx.file_name = b
            .rule
            .extra
            .location
            .clone()
            .unwrap_or_else(|| "BUILD".to_string());
        let tcall2 = tcall;
        ectx.host = Some(Arc::new(move |c, name, mut pos, kw| {
            if let Some(rest) = name.strip_prefix("method:") {
                let (kind, method) = rest.split_once('.').unwrap_or((rest, ""));
                if kind == "template_ctx" {
                    if !pos.is_empty() {
                        pos.remove(0);
                    }
                    return eval_template_ctx_method(&tcall2, c, method, &pos, &kw);
                }
            }
            dispatch(&tcall2.sub_st, c, name, pos, kw)
        }));

        let tctx = Value::Host("template_ctx".into(), "0".into());
        let ret = ectx
            .call_value(self.implementation.clone(), vec![tctx], cb_kw)
            .map_err(|e| e.0)?;
        *sub_st.frozen.lock().unwrap() = true;
        ectx.mutability.freeze();

        if ret != Value::None {
            let (fn_name, fn_loc) = match &self.implementation {
                Value::UserFunction(u) => (u.name.clone(), u.location.to_string()),
                Value::BuiltinFunction(n) => (n.clone(), "<builtin>".to_string()),
                _ => ("<callable>".to_string(), "<unknown>".to_string()),
            };
            return Err(format!(
                "actions.map_directory() implementation {fn_name} at {fn_loc} may not return a non-None value (got {})",
                ret.repr()
            ));
        }

        sub_st.validate_artifacts()?;
        let actions = sub_st.actions.lock().unwrap();
        let mut lowered = Vec::new();
        for a in actions.iter() {
            lowered.extend(a.lower());
        }
        Ok(lowered)
    }
}

fn fresh_execution_state(b: &CtxState) -> Arc<CtxState> {
    Arc::new(CtxState {
        rule: b.rule.clone(),
        label: b.label.clone(),
        cfg: b.cfg.clone(),
        inputs: b.inputs.clone(),
        pkg_dir: b.pkg_dir.clone(),
        output_to_genfiles: b.output_to_genfiles,
        exec_groups: b.exec_groups.clone(),
        deps: b.deps.clone(),
        attr_struct: b.attr_struct.clone(),
        file_struct: b.file_struct.clone(),
        files_struct: b.files_struct.clone(),
        executable_struct: b.executable_struct.clone(),
        outputs_struct: b.outputs_struct.clone(),
        predeclared: Vec::new(),
            label_list_attrs: BTreeSet::new(),
        default_executable: None,
        default_executable_accessed: Mutex::new(false),
        actions: Mutex::new(Vec::new()),
        graph: Mutex::new(ActionGraph::new()),
        declared_trees: Mutex::new(BTreeSet::new()),
        declared_files: Mutex::new(BTreeSet::new()),
        declared_artifacts: Mutex::new(Vec::new()),
        artifact_origins: Mutex::new(BTreeMap::new()),
        rule_errors: Mutex::new(Vec::new()),
        required_defines: Arc::new(Mutex::new(Vec::new())),
        make_vars: b.make_vars.clone(),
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
        split_attr: Value::None,
        in_subrule: std::sync::atomic::AtomicBool::new(false),
        configurations: Default::default(),
        subrule_scopes: Default::default(),
        aspect_subrules: Vec::new(),
        super_state: Default::default(),
    })
}

pub(crate) type ArgsContextFactory = Arc<
    dyn Fn(&EvalContext) -> Result<Arc<ArgsExecutionContext>, StarlarkError> + Send + Sync,
>;

fn args_context_factory(st: &Arc<CtxState>) -> ArgsContextFactory {
    let state = Arc::downgrade(st);
    Arc::new(move |ctx| {
        let state = state
            .upgrade()
            .ok_or_else(|| StarlarkError("Args analysis context is no longer available".into()))?;
        Ok(Arc::new(ArgsExecutionContext::snapshot(&state, ctx)))
    })
}

/// Identifies the arguments of one vector operation by what they are made of: values by
/// content, user functions by identity. Returns the pins that keep those functions alive for as
/// long as the identity is used as a key.
pub(crate) fn fingerprint_args_identity(
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
) -> (String, Vec<Arc<dyn std::any::Any + Send + Sync>>) {
    let mut fp = zel_util::Fingerprint::new();
    let mut state = StarlarkFingerprintState {
        functions_by_identity: true,
        ..Default::default()
    };
    for v in pos {
        fingerprint_starlark_value(&mut fp, v, &mut state);
    }
    for (key, value) in kw {
        fp.add_str(key);
        fingerprint_starlark_value(&mut fp, value, &mut state);
    }
    (fp.hex_digest_and_reset(), state.pins)
}

pub(crate) fn fingerprint_args_values(pos: &[Value], kw: &BTreeMap<String, Value>) -> String {
    let mut fp = zel_util::Fingerprint::new();
    let mut state = StarlarkFingerprintState::default();
    for v in pos {
        fingerprint_starlark_value(&mut fp, v, &mut state);
    }
    for (key, value) in kw {
        fp.add_str(key);
        fingerprint_starlark_value(&mut fp, value, &mut state);
    }
    fp.hex_digest_and_reset()
}

pub(crate) struct ArgsExecutionContext {
    state: Arc<CtxState>,
    semantics: zel_starlark::StarlarkSemantics,
    globals: BTreeMap<String, Value>,
    main_repo_mapping: Option<Arc<BTreeMap<String, String>>>,
    file_name: String,
}

impl ArgsExecutionContext {
    fn snapshot(st: &CtxState, ctx: &EvalContext) -> Self {
        let state = fresh_execution_state(st);
        *state.frozen.lock().unwrap() = true;
        Self {
            state,
            semantics: ctx.semantics.clone(),
            globals: ctx.globals.clone(),
            main_repo_mapping: ctx.main_repo_mapping.clone(),
            file_name: ctx.file_name.clone(),
        }
    }

    /// What the context contributes to the strings an expansion produces.
    pub(crate) fn add_identity(&self, fp: &mut zel_util::Fingerprint) {
        fp.add_str(&self.file_name);
        match &self.main_repo_mapping {
            Some(mapping) => {
                fp.add_u64(mapping.len() as u64 + 1);
                for (k, v) in mapping.iter() {
                    fp.add_str(k).add_str(v);
                }
            }
            None => {
                fp.add_u64(0);
            }
        }
    }

    pub(crate) fn evaluator(
        &self,
        inputs: Arc<BTreeSet<String>>,
        trees: Arc<BTreeMap<String, Vec<Value>>>,
    ) -> EvalContext {
        let mut ctx = EvalContext::new(self.state.pkg_dir.clone(), None);
        ctx.semantics = self.semantics.clone();
        ctx.thread.semantics = self.semantics.clone();
        ctx.globals.extend(self.globals.clone());
        ctx.main_repo_mapping = self.main_repo_mapping.clone();
        ctx.file_name = self.file_name.clone();
        ctx.captured_prints = Some(Vec::new());
        let state = self.state.clone();
        ctx.host = Some(Arc::new(move |ctx, name, pos, kw| {
            if name == "method:tree_expander.expand" {
                if pos.len() != 2 || !kw.is_empty() {
                    return err("DirectoryExpander.expand() requires exactly one positional File");
                }
                let file = &pos[1];
                let artifact = artifact_of(file)
                    .ok_or_else(|| StarlarkError("DirectoryExpander.expand() expects a File".into()))?;
                let path = artifact.exec_path.path_string();
                return if artifact.is_tree_artifact {
                    if !inputs.contains(path) {
                        return err(format!(
                            "Failed to expand directory '{}'. Only directories that are action inputs can be expanded.",
                            artifact.root_relative_path
                        ));
                    }
                    trees.get(path).cloned().map(mk_list)
                        .ok_or_else(|| StarlarkError(format!("DirectoryExpander.expand: no contents for '{path}'")))
                } else {
                    Ok(mk_list(vec![file.clone()]))
                };
            }
            dispatch(&state, ctx, name, pos, kw)
        }));
        ctx
    }
}

fn mk_dict_frozen(entries: Vec<(Value, Value)>) -> Value {
    let d = mk_dict(entries);
    d.freeze();
    d
}

fn map_directory_action(
    st: &Arc<CtxState>,
    ctx: &mut EvalContext,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
) -> HostResult {
    if !st.cfg.bool_option("experimental_allow_map_directory", true) {
        return err(
            "actions.map_directory() is an experimental API and is subjected to change. Please set the flag --experimental_allow_map_directory to enable it.",
        );
    }
    st.check_mutable("actions.map_directory")?;
    check_kwargs("map_directory", &[], kw, MAP_DIRECTORY_PARAMS)?;
    if !pos.is_empty() {
        return err(format!(
            "map_directory() accepts no positional arguments but got {}",
            pos.len()
        ));
    }
    let want_dict = |name: &str, required: bool| -> Result<Vec<(Value, Value)>, StarlarkError> {
        match kw.get(name) {
            Some(Value::Dict(d)) => Ok(d.lock().unwrap().items()),
            Some(other) => err(format!(
                "in call to map_directory(), parameter '{name}' got value of type '{}', want 'dict'",
                type_name(other)
            )),
            None if required => err(format!(
                "map_directory() missing 1 required keyword-only argument: {name}"
            )),
            None => Ok(Vec::new()),
        }
    };
    let in_dirs_raw = want_dict("input_directories", true)?;
    let add_in_raw = want_dict("additional_inputs", false)?;
    let out_dirs_raw = want_dict("output_directories", true)?;
    let tools_raw = want_dict("tools", false)?;
    let add_params_raw = want_dict("additional_params", false)?;
    let imp = kw.get("implementation").cloned().ok_or_else(|| {
        StarlarkError(
            "map_directory() missing 1 required keyword-only argument: implementation".into(),
        )
    })?;

    if in_dirs_raw.is_empty() {
        return err("actions.map_directory() requires at least one input.");
    }
    if out_dirs_raw.is_empty() {
        return err("actions.map_directory() requires at least one output.");
    }

    match &imp {
        Value::UserFunction(u) => {
            if !u.closure.scopes.is_empty() || u.name == "<lambda>" {
                return err(format!(
                    "Error in map_directory: to avoid unintended retention of analysis data structures, the function (declared at {}) must be declared by a top-level def statement",
                    u.location
                ));
            }
        }
        other => {
            return err(format!(
                "in call to map_directory(), parameter 'implementation' got value of type '{}', want 'function'",
                type_name(other)
            ));
        }
    }

    let mut all_inputs: Vec<Artifact> = Vec::new();
    let mut tool_files: Vec<Artifact> = Vec::new();

    let mut input_directories = Vec::with_capacity(in_dirs_raw.len());
    for (k, v) in in_dirs_raw {
        let ks = want_str(&k, "map_directory", "input_directories")?;
        let af = want_file(&v, "map_directory", "input_directories")?;
        if !af.is_tree_artifact {
            return err(format!(
                "Expected a directory (SpecialArtifact) in input_directories['{ks}'], got '{}'",
                af.exec_path
            ));
        }
        all_inputs.push(af.clone());
        input_directories.push((ks, af));
    }

    let additional_inputs =
        validate_map_dir_inputs_dict(add_in_raw, "additional_inputs", &mut all_inputs, None)?;

    let mut output_directories = Vec::with_capacity(out_dirs_raw.len());
    let mut outputs_vec = Vec::with_capacity(out_dirs_raw.len());
    for (k, v) in out_dirs_raw {
        let ks = want_str(&k, "map_directory", "output_directories")?;
        let af = want_file(&v, "map_directory", "output_directories")?;
        if !af.is_tree_artifact || af.is_source {
            return err(format!(
                "Expected a declared output directory in output_directories['{ks}'], got '{}'",
                af.exec_path
            ));
        }
        outputs_vec.push(af.clone());
        output_directories.push((ks, af));
    }

    let tools = validate_map_dir_inputs_dict(
        tools_raw,
        "tools",
        &mut all_inputs,
        Some(&mut tool_files),
    )?;

    let mut additional_params = Vec::with_capacity(add_params_raw.len());
    for (k, v) in add_params_raw {
        let ks = want_str(&k, "map_directory", "additional_params")?;
        match &v {
            Value::Bool(_) | Value::Int(_) | Value::String(_) => {}
            other => {
                return err(format!(
                    "Expected one of [bool, int, string]; but got {} in additional_params['{ks}'].",
                    type_name(other)
                ));
            }
        }
        additional_params.push((Value::String(ks), v));
    }

    let get = |k: &str| none_or(kw.get(k));
    let expanded_mnemonic = match get("mnemonic") {
        Some(m) => {
            let m = want_str(m, "map_directory", "mnemonic")?;
            if m.is_empty() || !m.chars().all(char::is_alphanumeric) {
                return err(format!(
                    "mnemonic must only contain letters and/or digits, and have non-zero length, was: \"{m}\""
                ));
            }
            m
        }
        None => "ExpandedTemplateAction".to_string(),
    };

    let mut env = BTreeMap::new();
    if let Some(v) = get("env") {
        env.extend(str_dict(v, "env")?);
    }
    let use_default_shell_env = get("use_default_shell_env")
        .map(zel_starlark::Value::is_truthy)
        .unwrap_or(false);

    let mut exec_req = match get("execution_requirements") {
        Some(v) => str_dict(v, "execution_requirements")?
            .into_iter()
            .filter(|(k, _)| is_legal_exec_info_key(k))
            .collect(),
        None => BTreeMap::new(),
    };
    if st.cfg.bool_option("incompatible_allow_tags_propagation", true) {
        if let Some(zel_packages::attr::AttrValue::StrList(tags)) = st.rule.attr_or_default("tags")
        {
            for tag in tags {
                if is_legal_exec_info_key(&tag) {
                    exec_req.entry(tag).or_insert_with(String::new);
                }
            }
        }
    }

    if st.in_subrule.load(std::sync::atomic::Ordering::Relaxed) {
        for k in ["exec_group", "toolchain"] {
            if get(k).is_some_and(|v| !matches!(v, Value::None)) {
                return err(format!(
                    "in call to map_directory(), parameter '{k}' cannot be used inside a subrule (subrule actions run in the parent rule's default exec group)"
                ));
            }
        }
    }
    let mut exec_group = match get("exec_group") {
        Some(g) => {
            let g = want_str(g, "map_directory", "exec_group")?;
            if !st.exec_groups.contains(&g) {
                return err(format!("Action declared for non-existent exec group '{g}'."));
            }
            if g == "default-exec-group" || !is_valid_starlark_ident(&g) {
                return err(format!("Invalid name for exec group '{g}'."));
            }
            Some(g)
        }
        None => None,
    };
    if let Some(tc_v) = get("toolchain") {
        let k = transform_toolchain_key(st, ctx, tc_v)?;
        let matches_key = |m: &BTreeMap<String, Value>| {
            m.contains_key(&k)
                || (k.starts_with("//") && m.keys().any(|c| c.starts_with("@@") && c.ends_with(&k)))
        };
        if let Some(ref eg) = exec_group {
            let in_eg = st
                .inputs
                .exec_group_toolchains
                .get(eg)
                .is_some_and(matches_key);
            if !in_eg {
                return err(format!(
                    "Action declared for exec group '{eg}', which does not have toolchain '{k}'"
                ));
            }
        } else if matches_key(&st.inputs.toolchains) {
            // Default exec group declares this toolchain.
        } else {
            let matching_egs: Vec<String> = st
                .inputs
                .exec_group_toolchains
                .iter()
                .filter(|(_, m)| matches_key(m))
                .map(|(g, _)| g.clone())
                .collect();
            if matching_egs.len() == 1 {
                exec_group = Some(matching_egs[0].clone());
            } else if matching_egs.is_empty() {
                return err(format!(
                    "Action declared for non-existent toolchain '{k}'."
                ));
            } else {
                return err(format!(
                    "Toolchain '{k}' is declared in multiple exec groups [{}]; specify 'exec_group' explicitly",
                    matching_egs.join(", ")
                ));
            }
        }
    }

    let mut resource_set = ResourceSet::default();
    if let Some(rs) = get("resource_set") {
        let os = if cfg!(target_os = "macos") { "osx" } else { "linux" };
        let d = match rs {
            Value::Dict(_) => rs.clone(),
            f @ (Value::UserFunction(_) | Value::BuiltinFunction(_)) => {
                if let Value::UserFunction(u) = f {
                    if !u.closure.scopes.is_empty() || u.name == "<lambda>" {
                        return err(format!(
                            "to avoid unintended retention of analysis data structures, the function (declared at {}) must be declared by a top-level def statement",
                            u.location
                        ));
                    }
                }
                ctx.call_value(
                    f.clone(),
                    vec![
                        Value::String(os.to_string()),
                        Value::Int(BigInt::from_i64(all_inputs.len() as i64)),
                    ],
                    BTreeMap::new(),
                )?
            }
            other => {
                return err(format!(
                    "in call to map_directory(), parameter 'resource_set' got value of type '{}', want 'callable, dict or NoneType'",
                    type_name(other)
                ));
            }
        };
        let Value::Dict(dd) = d else {
            return err("resource_set callback must return a dict");
        };
        let items_rs = dd.lock().unwrap().items();
        let mut illegal = Vec::new();
        for (k, _) in &items_rs {
            let Value::String(k) = k else {
                return err("resource_set keys must be strings");
            };
            if !matches!(k.as_str(), "cpu" | "memory" | "local_test") {
                illegal.push(k.clone());
            }
        }
        if !illegal.is_empty() {
            return err(format!("Illegal resource keys: ({})", illegal.join(",")));
        }
        for (k, v) in items_rs {
            let Value::String(k) = k else { unreachable!() };
            let num = match &v {
                Value::Int(i) => i.to_f64(),
                Value::Float(f) => *f,
                _ => {
                    return err(format!(
                        "Illegal resource value type for key {k}: got {}, want int or float",
                        type_name(&v)
                    ));
                }
            };
            match k.as_str() {
                "cpu" => resource_set.cpu = num,
                "memory" => resource_set.memory_mb = num,
                "local_test" => resource_set.local_test_count = num as i32,
                _ => unreachable!(),
            }
        }
    }

    let mut semantics = ctx.semantics.clone();
    semantics.experimental_sibling_repository_layout = st.inputs.sibling_repository_layout;

    let mut fp = zel_util::Fingerprint::new();
    let mut fp_state = StarlarkFingerprintState::default();
    fingerprint_starlark_value(&mut fp, &imp, &mut fp_state);
    fp.add_bool(semantics.experimental_sibling_repository_layout);
    fp.add_bool(semantics.incompatible_enable_deprecated_label_apis);
    fp.add_str(&expanded_mnemonic);
    fp.add_u64(input_directories.len() as u64);
    for (k, a) in &input_directories {
        fp.add_str(k).add_str(a.exec_path.path_string());
    }
    fp.add_u64(output_directories.len() as u64);
    for (k, a) in &output_directories {
        fp.add_str(k).add_str(a.exec_path.path_string());
    }
    fp.add_u64(additional_params.len() as u64);
    for (k, v) in &additional_params {
        fingerprint_starlark_value(&mut fp, k, &mut fp_state);
        fingerprint_starlark_value(&mut fp, v, &mut fp_state);
    }
    fp.add_u64(additional_inputs.len() as u64);
    for (k, v) in &additional_inputs {
        fingerprint_starlark_value(&mut fp, k, &mut fp_state);
        fingerprint_starlark_value(&mut fp, v, &mut fp_state);
    }
    fp.add_u64(tools.len() as u64);
    for (k, v) in &tools {
        fingerprint_starlark_value(&mut fp, k, &mut fp_state);
        fingerprint_starlark_value(&mut fp, v, &mut fp_state);
    }
    let fingerprint = fp.hex_digest_and_reset();

    let expander = Arc::new(StarlarkMapDirectoryExpander {
        base_state: st.clone(),
        semantics,
        globals: ctx.globals.clone(),
        main_repo_mapping: ctx.main_repo_mapping.clone(),
        input_directories: input_directories.clone(),
        output_directories: output_directories.clone(),
        additional_inputs,
        tools,
        additional_params,
        implementation: imp,
        expanded_mnemonic: expanded_mnemonic.clone(),
        env: env.clone(),
        use_default_shell_env,
        execution_requirements: exec_req.clone(),
        exec_group: exec_group.clone(),
        resource_set: resource_set.clone(),
        fingerprint,
    });

    let mut a = Action::new(
        st.label.clone(),
        "StarlarkMapActionTemplate",
        ActionKind::MapDirectory {
            input_directories,
            output_directories,
            expanded_mnemonic,
            expander: crate::MapDirectoryExpanderHandle(expander),
        },
    );
    a.env = env.into();
    a.execution_requirements = exec_req.into();
    a.inputs = all_inputs.into();
    a.tools = dedup(tool_files);
    a.outputs = outputs_vec;
    a.resource_set = resource_set;
    a.use_default_shell_env = use_default_shell_env;
    a.exec_group = exec_group;
    st.register(a)?;
    Ok(Value::None)
}

fn eval_template_ctx_method(
    tcall: &TemplateCallState,
    ctx: &mut EvalContext,
    method: &str,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
) -> HostResult {
    let st = &tcall.sub_st;
    match method {
        "declare_file" => {
            check_kwargs("declare_file", pos, kw, &["filename", "directory"])?;
            if pos.len() > 1 {
                return err(format!(
                    "declare_file() accepts no more than 1 positional argument but got {}",
                    pos.len()
                ));
            }
            let filename = want_str(
                pos.first().or_else(|| kw.get("filename")).ok_or_else(|| {
                    StarlarkError(
                        "declare_file() missing 1 required positional argument: filename".into(),
                    )
                })?,
                "declare_file",
                "filename",
            )?;
            let dir_v = kw.get("directory").ok_or_else(|| {
                StarlarkError(
                    "declare_file() missing 1 required keyword-only argument: directory".into(),
                )
            })?;
            let dir = want_file(dir_v, "declare_file", "directory")?;
            if !dir.is_tree_artifact
                || dir.is_source
                || !tcall
                    .allowed_output_dirs
                    .contains(dir.exec_path.path_string())
            {
                return err(format!(
                    "Cannot declare file `{filename}` in non-output directory {}",
                    dir_v.repr()
                ));
            }
            let norm = filename.replace('\\', "/");
            if norm.is_empty()
                || norm.starts_with('/')
                || norm.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
            {
                return err(format!(
                    "declare_file(): invalid relative filename '{filename}'"
                ));
            }
            let a = Artifact::from(crate::ArtifactData {
                is_source: false,
                is_tree_artifact: false,
                root: dir.root,
                is_unresolved_symlink: false,
                is_constant_metadata: false,
                exec_path: zel_vfs::typed_paths::ExecPath::from_fragment(dir.exec_path.get_relative_str(&norm)),
                root_relative_path: zel_vfs::typed_paths::RootRelativePath::from_fragment(dir.root_relative_path.get_relative_str(&norm)),
                owner_label: dir.owner_label.clone(),
            });
            st.declared_files
                .lock()
                .unwrap()
                .insert(a.exec_path.path_string().to_string());
            st.record_declared_artifact(a.clone());
            Ok(crate::objects::tree_file_value(&a, norm))
        }
        "args" => {
            check_kwargs("args", pos, kw, &[])?;
            Ok(args_value(ArgsBuilder::default()))
        }
        "run" => {
            check_kwargs(
                "run",
                &[],
                kw,
                &[
                    "outputs",
                    "inputs",
                    "executable",
                    "tools",
                    "arguments",
                    "progress_message",
                ],
            )?;
            if !pos.is_empty() {
                return err(format!(
                    "run() accepts no positional arguments but got {}",
                    pos.len()
                ));
            }
            let out_v = kw.get("outputs").ok_or_else(|| {
                StarlarkError("run() missing 1 required keyword-only argument: outputs".into())
            })?;
            let out_items = sequence(out_v).ok_or_else(|| {
                StarlarkError(format!(
                    "in call to run(), parameter 'outputs' got value of type '{}', want 'sequence'",
                    type_name(out_v)
                ))
            })?;
            {
                let declared = st.declared_files.lock().unwrap();
                for item in &out_items {
                    let af = want_file(item, "run", "outputs")?;
                    if !declared.contains(af.exec_path.path_string()) {
                        return err(format!(
                            "Action has conflicting output '{}' that is an output of another action, thus causing an action conflict. `template_ctx.run()` should only use outputs declared by `template_ctx.declare_file()` within the same Starlark implementation function.",
                            af.exec_path
                        ));
                    }
                }
            }
            let mut sub_kw = kw.clone();
            sub_kw.insert(
                "mnemonic".to_string(),
                Value::String(tcall.expanded_mnemonic.clone()),
            );
            sub_kw.insert(
                "use_default_shell_env".to_string(),
                Value::Bool(tcall.use_default_shell_env),
            );
            if !tcall.env.is_empty() {
                sub_kw.insert(
                    "env".to_string(),
                    mk_dict(
                        tcall
                            .env
                            .iter()
                            .map(|(k, v)| (Value::String(k.clone()), Value::String(v.clone())))
                            .collect(),
                    ),
                );
            }
            if !tcall.execution_requirements.is_empty() {
                sub_kw.insert(
                    "execution_requirements".to_string(),
                    mk_dict(
                        tcall
                            .execution_requirements
                            .iter()
                            .map(|(k, v)| (Value::String(k.clone()), Value::String(v.clone())))
                            .collect(),
                    ),
                );
            }
            if let Some(ref eg) = tcall.exec_group {
                sub_kw.insert("exec_group".to_string(), Value::String(eg.clone()));
            }
            run_action(st, ctx, false, &[], &sub_kw)?;
            if let Some(last) = st.actions.lock().unwrap().last_mut() {
                last.resource_set = tcall.resource_set.clone();
            }
            Ok(Value::None)
        }
        other => err(format!(
            "'template_ctx' value has no field or method '{other}'"
        )),
    }
}

fn template_ctx_method(
    _st: &Arc<CtxState>,
    _ctx: &mut EvalContext,
    method: &str,
    _pos: &[Value],
    _kw: &BTreeMap<String, Value>,
) -> HostResult {
    err(format!(
        "cannot call template_ctx.{method}() outside of a map_directory implementation"
    ))
}

/// `LocationExpander.buildLocationMap`: besides the explicit `targets`, `$(location)` also resolves
/// the rule's own declared outputs (not in aspects), its `srcs` attribute (all labels of an
/// alias chain, `FileProvider.getFilesToBuild`), and `deps` / `implementation_deps` / `tools`
/// (the executable when there is one, else the files to build).
fn add_implicit_location_entries(st: &CtxState, map: &mut BTreeMap<Label, Vec<Artifact>>) {
    // Own outputs: `OutputFile.getLabel()` is `<package>:<path relative to the package dir>`.
    let repo = st.label.package_identifier().repository();
    let repo_prefix = if repo.is_main() || st.inputs.sibling_repository_layout {
        String::new()
    } else {
        format!("external/{}/", repo.name())
    };
    let pkg_dir = st.pkg_dir.path_string();
    for a in &st.predeclared {
        let rel = a.root_relative_path.path_string();
        let rel = rel.strip_prefix(repo_prefix.as_str()).unwrap_or(rel);
        let name = if pkg_dir.is_empty() {
            Some(rel)
        } else {
            rel.strip_prefix(pkg_dir).and_then(|r| r.strip_prefix('/'))
        };
        if let Some(Ok(l)) = name.map(|n| Label::create(st.label.package_identifier().clone(), n)) {
            let files = map.entry(l).or_default();
            if !files.contains(a) {
                files.push(a.clone());
            }
        }
    }
    let mut add = |attr: &str, prefer_exe: bool| {
        if !st.label_list_attrs.contains(attr) {
            return;
        }
        for ct in st.deps.get(attr).into_iter().flatten() {
            let files = target_files(ct);
            let values = match (&ct.default_info.executable, prefer_exe) {
                (Some(exe), true) => vec![exe.clone()],
                _ => files,
            };
            let mut labels: Vec<Label> = ct.alias_chain.clone();
            if !labels.contains(&ct.label) {
                labels.push(ct.label.clone());
            }
            for l in labels {
                let entry = map.entry(l).or_default();
                for v in &values {
                    if !entry.contains(v) {
                        entry.push(v.clone());
                    }
                }
            }
        }
    };
    add("srcs", false);
    add("deps", true);
    add("implementation_deps", true);
    add("tools", true);
}
