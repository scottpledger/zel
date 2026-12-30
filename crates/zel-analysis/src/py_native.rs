// Analysis-time natives of `_builtins.internal.py_builtins` (`PyBuiltins.java`) that need the rule
// context. Included into `starlark_rule.rs`.
//
// `create_repo_mapping_manifest` uses `crate::repo_mapping`; `regex_match` only knows the `(?U)\w+` pattern used by
// rules_python, and the `__init__.py` generation (`merge_runfiles_with_generated_inits_...`) is
// computed when the runfiles are merged rather than when the final manifest is built.

fn py_native(
    st: &Arc<CtxState>,
    name: &str,
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
) -> Option<HostResult> {
    let n = name.strip_prefix("builtins.").unwrap_or(name).strip_prefix("py_builtins.")?;
    let a = |i: usize, k: &str| kw.get(k).or_else(|| pos.get(i)).filter(|v| !matches!(v, Value::None));
    Some(match n {
        "is_singleton_depset" => match a(0, "value") {
            Some(Value::Depset(d)) => Ok(Value::Bool(d.to_list().len() == 1)),
            _ => err("is_singleton_depset: expected a depset"),
        },
        "regex_match" => {
            let (Some(subject), Some(pattern)) = (a(0, "subject").and_then(|v| v.as_str()), a(1, "pattern").and_then(|v| v.as_str())) else { return Some(err("regex_match: subject and pattern must be strings")) };
            match zel_util::java_regex::Regex::new(pattern) {
                Ok(re) => Ok(Value::Bool(re.full_match(subject))),
                Err(e) => err(format!("py_builtins.regex_match: invalid regex '{pattern}': {e}")),
            }
        }
        "get_rule_name" => Ok(Value::String(st.rule.rule_class.clone())),
        "get_current_os_name" => Ok(Value::String(
            zel_util::Os::current().canonical_name().to_string(),
        )),
        "get_label_repo_runfiles_path" => match a(0, "label") {
            Some(Value::Label(l)) => {
                let repo = l.package_identifier().repository().name().to_string();
                let pkg = l.package_identifier().package_fragment().path_string().to_string();
                Ok(Value::String(match (repo.is_empty(), pkg.is_empty()) {
                    (true, _) => pkg,
                    (false, true) => format!("../{repo}"),
                    (false, false) => format!("../{repo}/{pkg}"),
                }))
            }
            _ => err("get_label_repo_runfiles_path: expected a Label"),
        },
        "add_py_extra_pseudo_action" => (|| {
            let deps = a(1, "dependency_transitive_python_sources")
                .ok_or_else(|| StarlarkError("add_py_extra_pseudo_action: missing dependency_transitive_python_sources".into()))?;
            if !matches!(deps, Value::Depset(_)) {
                return err("add_py_extra_pseudo_action: dependency_transitive_python_sources must be a depset");
            }
            let deps = files_in(deps, "dependency_transitive_python_sources")?;
            let sources: Vec<_> = st.deps.get("srcs").into_iter().flatten()
                .flat_map(|ct| ct.default_info.files.iter().cloned()).collect();
            let mut action = Action::new(
                st.label.clone(), "Python",
                ActionKind::Spawn { executable: String::new(), arguments: Vec::new(), shell_command: None },
            );
            action.is_pseudo = true;
            action.inputs = sources.iter().chain(&deps).cloned().collect();
            action.python_extra_action = Some(Box::new((sources, deps)));
            st.register(action)?;
            Ok(Value::None)
        })(),
        "declare_constant_metadata_file" => {
            if let Err(e) = st.check_mutable("declare_constant_metadata_file") {
                return Some(Err(e));
            }
            let fname = match a(1, "name") {
                Some(Value::String(s)) => s.clone(),
                _ => return Some(err("declare_constant_metadata_file: name must be a string")),
            };
            let root = match a(2, "root") {
                Some(Value::Struct(s)) => match (s.fields.get("_artifact_root"), s.fields.get("path")) {
                    (Some(Value::String(kind)), Some(Value::String(path))) if kind == "bin" && *path == st.bin_dir() => ArtifactRoot::Bin,
                    (Some(Value::String(kind)), Some(Value::String(path))) if kind == "genfiles" && *path == st.genfiles_dir() => st.cfg.genfiles_root(),
                    _ => return Some(err("declare_constant_metadata_file: root must be an output root")),
                },
                _ => return Some(err("declare_constant_metadata_file: root must be an output root")),
            };
            let frag = st.package_directory().get_relative_str(&fname);
            let pkg = st.package_directory();
            let path = frag.path_string();
            if frag.is_absolute() || path == ".." || path.starts_with("../") || path.contains("/../") || !starts_with_dir(path, pkg.path_string()) {
                return Some(err("declare_constant_metadata_file: name must be under the package directory"));
            }
            let mut artifact = Artifact::derived_in_root_with_layout(
                &st.cfg.mnemonic(), root, frag, st.label.clone(), st.inputs.sibling_repository_layout,
            );
            artifact.is_constant_metadata = true;
            if st.declared_trees.lock().unwrap().contains(artifact.exec_path.path_string()) {
                return Some(err(format!("'{fname}' has already been declared as a directory, not a regular file.")));
            }
            st.declared_files.lock().unwrap().insert(artifact.exec_path.path_string().to_string());
            st.record_declared_artifact(artifact.clone());
            Ok(file_value(&artifact))
        }
        "copy_without_caching" => (|| {
            let from = a(1, "read_from").and_then(artifact_of).ok_or_else(|| StarlarkError("copy_without_caching: read_from must be a File".into()))?;
            let to = a(2, "write_to").and_then(artifact_of).ok_or_else(|| StarlarkError("copy_without_caching: write_to must be a File".into()))?;
            let mut act = Action::new(
                st.label.clone(),
                "PyCopyWithoutCaching",
                ActionKind::Spawn {
                    executable: "/bin/cp".to_string(),
                    arguments: vec![CommandLineArgs { args: vec![jpath(&from), jpath(&to)], param_file: None, deferred: None }],
                    shell_command: None,
                },
            );
            act.progress_message = Some(format!("Copying {} to {} (uncachable action)", jpath(&from), jpath(&to)));
            // `CopyWithoutCachingAction.executeUnconditionally()`.
            act.execute_unconditionally = true;
            // Spawn-level caches (disk/remote) must not serve it either.
            act.execution_requirements = [("no-cache".to_string(), String::new())].into_iter().collect();
            act.inputs = vec![from].into();
            act.outputs = vec![to];
            st.register(act)?;
            Ok(Value::None)
        })(),
        "create_repo_mapping_manifest" => (|| {
            let out = a(2, "output").and_then(artifact_of).ok_or_else(|| StarlarkError("create_repo_mapping_manifest: output must be a File".into()))?;
            let rf = a(1, "runfiles").and_then(runfiles_of).ok_or_else(|| StarlarkError("create_repo_mapping_manifest: runfiles must be a runfiles object".into()))?;
            let entries = st.repo_mapping_for(&rf);
            let mut act = Action::new(
                st.label.clone(),
                "RepoMappingManifest",
                ActionKind::FileWrite { content: FileContent::Literal(crate::repo_mapping::repo_mapping_text(&entries)), is_executable: false },
            );
            act.progress_message = Some(format!("Writing repo mapping manifest for {}", st.label.canonical_form()));
            act.outputs = vec![out];
            st.register(act)?;
            Ok(Value::None)
        })(),
        "merge_runfiles_with_generated_inits_empty_files_supplier" => (|| {
            let rf = a(1, "runfiles").and_then(runfiles_of).ok_or_else(|| StarlarkError("runfiles must be a runfiles object".into()))?;
            if rf.is_empty() {
                return err("input runfiles cannot be empty");
            }
            let mut out = (*rf).clone();
            out.generate_init_py_files = true;
            Ok(runfiles_value(out))
        })(),
        "expand_location_and_make_variables" => (|| {
            let attr = a(1, "attribute_name").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            let expr = a(2, "expression").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            let mut map: BTreeMap<Label, Vec<Artifact>> = BTreeMap::new();
            if let Some(ts) = a(3, "targets") {
                let targets = sequence(ts).ok_or_else(|| StarlarkError("expand_location_and_make_variables: targets must be a sequence".into()))?;
                for t in targets {
                    let ct = target_of(&t).ok_or_else(|| StarlarkError("expand_location_and_make_variables: targets must contain Targets".into()))?;
                    let files = ct.get_actual().default_info.executable.clone().map(|exe| vec![exe]).unwrap_or_else(|| target_files(&ct));
                    insert_target_location_keys(&mut map, &ct, files);
                }
            }
            add_data_location_entries(st, &mut map);
            let mapping = st.repo_mapping();
            let lookup = |n: &str| st.make_vars.get(n).cloned();
            match expand_with_locations(&expr, &lookup, &map, &st.label, LocationMode::Runfiles, &st.inputs.workspace_name, Some(&mapping), false) {
                Ok(expanded) => Ok(Value::String(expanded.text)),
                Err(e) => {
                    st.rule_errors.lock().unwrap().push(format!("in {attr} attribute of {} rule {}: {e}", st.rule.rule_class, st.label.canonical_form()));
                    Ok(Value::String(expr))
                }
            }
        })(),
        // SourceManifestAction with ManifestType.SOURCES_ONLY: one runfiles path per line.
        "create_sources_only_manifest" => (|| {
            let out = a(2, "output").and_then(artifact_of).ok_or_else(|| StarlarkError("create_sources_only_manifest: output must be a File".into()))?;
            let rf = a(1, "runfiles").and_then(runfiles_of).ok_or_else(|| StarlarkError("create_sources_only_manifest: runfiles must be a runfiles object".into()))?;
            let mut text = String::new();
            for k in rf.manifest_entries(&st.inputs.workspace_name).keys() {
                text.push_str(k);
                text.push('\n');
            }
            let mut act = Action::new(
                st.label.clone(),
                "PackagingSourcesManifest",
                ActionKind::FileWrite { content: FileContent::Literal(text), is_executable: false },
            );
            act.progress_message = Some("Creating file sources list".to_string());
            act.inputs = rf.artifacts.clone().into();
            act.outputs = vec![out];
            st.register(act)?;
            Ok(Value::None)
        })(),
        _ => return None,
    })
}

/// The label map of `Expander.withDataLocations()`: the rule's own outputs plus the
/// `srcs`/`deps`/`implementation_deps`/`data`/`tools` prerequisites.
fn add_data_location_entries(st: &Arc<CtxState>, map: &mut BTreeMap<Label, Vec<Artifact>>) {
    if st.rule_struct.is_none() {
        let pkg = st.pkg_dir.path_string();
        for out in &st.predeclared {
            let path = out.repository_relative_path();
            let rel = path.path_string();
            let name = if pkg.is_empty() { rel } else { rel.strip_prefix(&format!("{pkg}/")).unwrap_or(rel) };
            if let Ok(label) = Label::create(st.label.package_identifier().clone(), name) {
                map.entry(label).or_default().push(out.clone());
            }
        }
    }
    for attr_name in ["srcs", "deps", "implementation_deps", "data", "tools"] {
        if let Some(rc) = &st.rule.extra.rule_class {
            if !matches!(rc.attrs.get(attr_name).map(|spec| &spec.ty), Some(zel_packages::AttrType::LabelList)) {
                continue;
            }
        }
        if let Some(targets) = st.deps.get(attr_name) {
            for target in targets {
                let files = if attr_name == "srcs" {
                    target_files(target)
                } else {
                    target.get_actual().default_info.executable.clone().map(|exe| vec![exe]).unwrap_or_else(|| target_files(target))
                };
                insert_target_location_keys(map, target, files);
            }
        }
    }
}

/// `RunfilesSupport.computeArgs`: the rule's `args` attribute expanded with
/// `getExpander().withDataLocations().tokenized("args")` (`$(location ...)`, Make variables, then
/// shell tokenization of every expanded string). `Ok(None)` when the rule has no `args` attribute;
/// expansion errors are reported as rule errors like any other attribute error.
pub(crate) fn expand_rule_args(st: &Arc<CtxState>) -> Option<Vec<String>> {
    let Some(zel_packages::AttrValue::StrList(raw)) = st.rule.attr_or_default("args") else {
        return None;
    };
    if raw.is_empty() {
        return Some(Vec::new());
    }
    let mut map: BTreeMap<Label, Vec<Artifact>> = BTreeMap::new();
    add_data_location_entries(st, &mut map);
    let mapping = st.repo_mapping();
    let lookup = |n: &str| st.make_vars.get(n).cloned();
    let mut out = Vec::new();
    for arg in raw {
        match expand_with_locations(&arg, &lookup, &map, &st.label, LocationMode::Runfiles, &st.inputs.workspace_name, Some(&mapping), false) {
            Ok(expanded) => match crate::location::shell_tokenize(&expanded.text) {
                Ok(toks) => out.extend(toks),
                Err(e) => st.rule_errors.lock().unwrap().push(format!("in args attribute of {} rule {}: {e}", st.rule.rule_class, st.label.canonical_form())),
            },
            Err(e) => st.rule_errors.lock().unwrap().push(format!("in args attribute of {} rule {}: {e}", st.rule.rule_class, st.label.canonical_form())),
        }
    }
    Some(out)
}

#[cfg(test)]
mod py_native_tests {
    use super::*;
    use super::java_compile_lowering_tests::test_ctx_state;

    fn call(st: &Arc<CtxState>, name: &str, args: Vec<Value>) -> HostResult {
        py_native(st, &format!("py_builtins.{name}"), &args, &BTreeMap::new()).unwrap()
    }

    fn target(name: &str, files: &[&str], executable: Option<&str>) -> Arc<ConfiguredTarget> {
        let label = Label::parse_canonical(&format!("//pkg:{name}")).unwrap();
        let artifact = |path: &str| Artifact::derived("k8-fastbuild", PathFragment::create(path), label.clone());
        let mut target = ConfiguredTarget::new(label.clone(), BuildConfigurationKey::default(), "test".into());
        target.default_info.files = files.iter().map(|p| artifact(p)).collect();
        target.default_info.executable = executable.map(artifact);
        Arc::new(target)
    }

    #[test]
    fn expands_locations_make_variables_and_errors() {
        let label = Label::parse_canonical("//pkg:rule").unwrap();
        let mut state = Arc::try_unwrap(test_ctx_state(&label)).ok().unwrap();
        let tool = target("tool", &["pkg/tool.data", "pkg/tool with space"], Some("pkg/tool with space"));
        let extra = target("extra", &["pkg/extra.data", "pkg/extra"], Some("pkg/extra"));
        state.make_vars.insert("VAR".into(), "value".into());
        state.deps.insert("tools".into(), vec![tool]);
        for attr in ["srcs", "deps", "implementation_deps", "data"] {
            state.deps.insert(attr.into(), vec![target(attr, &[&format!("pkg/{attr}.txt")], None)]);
        }
        state.predeclared.push(Artifact::derived("k8-fastbuild", PathFragment::create("pkg/out.txt"), label));
        let st = Arc::new(state);
        let expr = "$(VAR) $(location :tool) $(location :extra) $(location :srcs) $(location :deps) $(location :implementation_deps) $(location :data) $(location :out.txt)";
        let args = vec![Value::None, Value::String("args".into()), Value::String(expr.into()), mk_list(vec![target_value(extra)])];
        assert_eq!(call(&st, "expand_location_and_make_variables", args).unwrap(), Value::String("value 'pkg/tool with space' pkg/extra pkg/srcs.txt pkg/deps.txt pkg/implementation_deps.txt pkg/data.txt pkg/out.txt".into()));
        for expr in ["$(UNKNOWN)", "$(location :missing)"] {
            let args = vec![Value::None, Value::String("args".into()), Value::String(expr.into()), mk_list(vec![])];
            assert_eq!(call(&st, "expand_location_and_make_variables", args).unwrap(), Value::String(expr.into()));
        }
        let errors = st.rule_errors.lock().unwrap();
        assert_eq!(errors.len(), 2);
        assert!(errors.iter().all(|e| e.contains("in args attribute")));
    }

    #[test]
    fn declares_constant_metadata_in_requested_root() {
        let st = test_ctx_state(&Label::parse_canonical("//pkg:rule").unwrap());
        for root in [ArtifactRoot::Bin, ArtifactRoot::Genfiles] {
            let value = call(&st, "declare_constant_metadata_file", vec![
                Value::None,
                Value::String("metadata.txt".into()),
                file_root_value(st.bin_dir(), root),
            ]).unwrap();
            let artifact = artifact_of(&value).unwrap();
            assert_eq!(artifact.root, root);
            assert!(artifact.is_constant_metadata);
            assert_eq!(artifact.root_relative_path.path_string(), "pkg/metadata.txt");
        }
        assert!(call(&st, "declare_constant_metadata_file", vec![Value::None, Value::String("x".into()), Value::None]).is_err());
        assert!(call(&st, "declare_constant_metadata_file", vec![Value::None, Value::String("/outside".into()), file_root_value(st.bin_dir(), ArtifactRoot::Bin)]).is_err());
        assert!(st.validate_artifacts().unwrap_err().contains("pkg/metadata.txt"));
    }

    #[test]
    fn metadata_respects_configured_genfiles_root_and_file_identity() {
        let label = Label::parse_canonical("//pkg:rule").unwrap();
        for separate in [false, true] {
            let mut state = Arc::try_unwrap(test_ctx_state(&label)).ok().unwrap();
            state.cfg.options.insert("incompatible_merge_genfiles_directory".into(), (!separate).to_string());
            let st = Arc::new(state);
            let root = st.cfg.genfiles_root();
            let ctx_root = ctx_attr(&st, "genfiles_dir").unwrap();
            let configuration_root = host_attr(&st, "configuration", "genfiles_dir", &[Value::Host("configuration".into(), "0".into())]).unwrap();
            assert_eq!(ctx_root, configuration_root);
            let make_file = |name: &str, root: Value| {
                call(&st, "declare_constant_metadata_file", vec![Value::None, Value::String(name.into()), root]).unwrap()
            };
            let gen = make_file("metadata.txt", ctx_root);
            let bin = make_file("metadata.txt", ctx_attr(&st, "bin_dir").unwrap());
            let gen_artifact = artifact_of(&gen).unwrap();
            let bin_artifact = artifact_of(&bin).unwrap();
            assert_eq!(gen_artifact.root, root);
            assert!(gen_artifact.is_constant_metadata && bin_artifact.is_constant_metadata);
            assert_eq!(gen_artifact.exec_path.path_string(), format!("{}/pkg/metadata.txt", st.genfiles_dir()));
            assert_eq!(bin_artifact.exec_path.path_string(), format!("{}/pkg/metadata.txt", st.bin_dir()));
            assert_eq!(gen_artifact.exec_path == bin_artifact.exec_path, !separate);
            assert_ne!(gen, bin);
            let mut same_path = bin_artifact;
            same_path.root = ArtifactRoot::SeparateGenfiles;
            assert_ne!(file_value(&same_path), bin);
            assert_eq!(artifact_of(&file_value(&same_path)).unwrap().root, ArtifactRoot::SeparateGenfiles);
            assert_eq!(artifact_of(&make_file("metadata.txt", configuration_root)).unwrap().root, root);
        }
    }

    #[test]
    fn constant_metadata_output_requires_a_generating_action() {
        use zel_packages::rule_class::RuleClass;

        let mut ctx = EvalContext::new(PathFragment::empty(), None);
        ctx.globals.insert(
            "declare_metadata".into(),
            Value::BuiltinFunction("host:builtins.py_builtins.declare_constant_metadata_file".into()),
        );
        ctx.eval_str(r#"
def generated(ctx):
    out = declare_metadata(ctx = ctx, name = "metadata.txt", root = ctx.bin_dir)
    ctx.actions.write(out, "build data")
    return []

def orphan(ctx):
    declare_metadata(ctx = ctx, name = "metadata.txt", root = ctx.bin_dir)
    return []

def ordinary_orphan(ctx):
    ctx.actions.declare_file("ordinary.txt")
    return []
"#).unwrap();
        let label = Label::parse_canonical("//pkg:rule").unwrap();
        let state = test_ctx_state(&label);
        let make_rule = |name: &str| {
            let mut rule = state.rule.clone();
            rule.extra.rule_class = Some(Arc::new(RuleClass {
                name: "probe".into(),
                attrs: BTreeMap::new(),
                attr_order: vec!["name".into()],
                implicit: BTreeMap::new(),
                is_test: false,
                is_executable: false,
                open: false,
                implicit_outputs: Vec::new(),
                outputs_fn: None,
                is_starlark: true,
                build_setting: false,
                build_setting_is_flag: false,
                starlark: Some(Arc::new(StarlarkRuleSpec {
                    implementation: ctx.globals.get(name).unwrap().clone(),
                    parent_implementations: Vec::new(),
                    kwargs: BTreeMap::new(),
                    defined_in: "//:defs.bzl".into(),
                    definition_digest: String::new(),
                    definition_stack: Vec::new(),
                    initializers: Vec::new(),
                    build_setting_flag: false,
                    allowlist_checkers: Vec::new(),
                })),
            }));
            rule
        };
        let analyze = |name| analyze_starlark_rule(&make_rule(name), &state.cfg, state.inputs.clone());
        let result = analyze("generated").unwrap();
        assert_eq!(result.typed_actions.len(), 1);
        assert!(result.typed_actions[0].outputs[0].is_constant_metadata);
        for (name, filename) in [("orphan", "pkg/metadata.txt"), ("ordinary_orphan", "pkg/ordinary.txt")] {
            let error = analyze(name).unwrap_err();
            assert!(error.contains("have no generating action") && error.contains(filename), "{error}");
        }

        let mut extended_cfg = state.cfg.clone();
        extended_cfg
            .options
            .insert("experimental_extended_sanity_checks".into(), "true".into());
        let error = analyze_starlark_rule(
            &make_rule("ordinary_orphan"),
            &extended_cfg,
            state.inputs.clone(),
        )
        .unwrap_err();
        assert!(
            error.contains("Origin stack:\n") && error.contains("record_declared_artifact"),
            "{error}"
        );
    }
}
