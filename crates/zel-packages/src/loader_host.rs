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

// Host-function half of `loader.rs` (included textually): native functions available to
// BUILD/.bzl files, rule instantiation, symbolic macros.

use std::fmt::Write as _;
type HostResult = Result<Value, StarlarkError>;

fn herr(ctx: &EvalContext, msg: impl std::fmt::Display) -> StarlarkError {
    StarlarkError(format!("{}: {msg}", fmt_loc(&ctx.last_call_loc)))
}

fn type_mismatch(param: &str, v: &Value, want: &str, func: &str) -> String {
    format!(
        "in call to {func}(), parameter '{param}' got value of type '{}', want '{want}'",
        v.type_name()
    )
}

fn is_valid_exec_group_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !matches!(
            name,
            "and"
                | "else"
                | "load"
                | "break"
                | "for"
                | "not"
                | "continue"
                | "if"
                | "or"
                | "def"
                | "in"
                | "pass"
                | "elif"
                | "lambda"
                | "return"
                | "as"
                | "import"
                | "assert"
                | "is"
                | "class"
                | "nonlocal"
                | "del"
                | "raise"
                | "except"
                | "try"
                | "finally"
                | "while"
                | "from"
                | "with"
                | "global"
                | "yield"
        )
}

fn default_test_runner_exec_group() -> Value {
    let lbl = Label::parse_canonical("@bazel_tools//tools/test:default_test_toolchain_type")
        .expect("valid default_test_toolchain_type label");
    let mut tt_fields: BTreeMap<String, Value> = BTreeMap::new();
    tt_fields.insert("toolchain_type".into(), Value::Label(lbl.clone()));
    tt_fields.insert("name".into(), Value::Label(lbl));
    tt_fields.insert("mandatory".into(), Value::Bool(false));
    tt_fields.insert("_toolchain_type".into(), Value::Bool(true));
    let tt_val = Value::Struct(Arc::new(zel_starlark::StructValue::new_builtin(
        tt_fields,
        "toolchain_type",
    )));

    let mut eg_fields: BTreeMap<String, Value> = BTreeMap::new();
    eg_fields.insert("_exec_group".into(), Value::Bool(true));
    eg_fields.insert("_default_test_exec_group".into(), Value::Bool(true));
    // `StarlarkRuleClassFunctions`: the test exec group copies the rule's constraints and toolchains.
    eg_fields.insert("copy_from_rule".into(), Value::Bool(true));
    eg_fields.insert("toolchains".into(), mk_list(vec![tt_val]));
    Value::Struct(Arc::new(zel_starlark::StructValue::new_builtin(
        eg_fields,
        "exec_group",
    )))
}

fn str_list_arg(v: &Value, what: &str) -> Result<Vec<String>, String> {
    sl_values(v).map_err(|_| {
        format!(
            "expected value of type 'list(string)' for {what}, but got {} ({})",
            v.repr(),
            v.type_name()
        )
    })
}

fn to_macro_value(v: &AttrValue) -> Value {
    match v {
        AttrValue::Label(Some(l)) | AttrValue::Output(Some(l)) => Value::Label(l.clone()),
        AttrValue::LabelList(l) | AttrValue::OutputList(l) => {
            mk_list(l.iter().map(|x| Value::Label(x.clone())).collect())
        }
        AttrValue::LabelKeyedStrDict(d) => mk_dict(
            d.iter()
                .map(|(k, v)| (Value::Label(k.clone()), Value::String(v.clone())))
                .collect(),
        ),
        AttrValue::StrKeyedLabelDict(d) => mk_dict(
            d.iter()
                .map(|(k, v)| (Value::String(k.clone()), Value::Label(v.clone())))
                .collect(),
        ),
        AttrValue::LabelListDict(d) => mk_dict(
            d.iter()
                .map(|(k, v)| {
                    (
                        Value::String(k.clone()),
                        mk_list(v.iter().map(|x| Value::Label(x.clone())).collect()),
                    )
                })
                .collect(),
        ),
        other => other.to_value(),
    }
}

/// `nameIsWithinMacroNamespace`.
fn name_within_macro_namespace(name: &str, macro_name: &str) -> bool {
    if name == macro_name {
        return true;
    }
    if let Some(suffix) = name.strip_prefix(macro_name) {
        return suffix.len() >= 2
            && (suffix.starts_with('_') || suffix.starts_with('.') || suffix.starts_with('-'));
    }
    false
}

static REGISTERED_TRANSITIONS: Mutex<Vec<Value>> = Mutex::new(Vec::new());

fn register_host_gc() {
    static GC: std::sync::Once = std::sync::Once::new();
    GC.call_once(|| {
        zel_starlark::gc::register_host_registry(&TransitionRegistry);
        zel_starlark::gc::register_host_registry(&AttrRegistry);
    });
}

fn register_transition_struct(mut fields: BTreeMap<String, Value>) -> Value {
    register_host_gc();
    let mut reg = REGISTERED_TRANSITIONS.lock().unwrap();
    let idx = reg.len();
    fields.insert(
        "and_then".into(),
        Value::BuiltinFunction(format!("host:transition_and_then:{idx}")),
    );
    let val = Value::Struct(Arc::new(StructValue::new(fields)));
    reg.push(val.clone());
    val
}

fn is_transition_value(v: &Value) -> bool {
    match v {
        Value::Struct(s) => {
            s.fields.contains_key("_transition")
                || s.fields.contains_key("_analysis_test_transition")
                || s.fields.contains_key("_composed_transitions")
                || matches!(
                    s.fields.get("_build_setting"),
                    Some(Value::String(k)) if matches!(k.as_str(), "exec" | "target" | "none")
                )
        }
        _ => false,
    }
}

fn flatten_transition_chain(v: &Value) -> Vec<Value> {
    if let Value::Struct(s) = v {
        if let Some(Value::List(l)) = s.fields.get("_composed_transitions") {
            return l.lock().unwrap().elements.clone();
        }
    }
    vec![v.clone()]
}

fn is_exec_transition_step(v: &Value) -> bool {
    matches!(
        v,
        Value::Struct(s)
            if s.fields.get("_build_setting").and_then(|v| v.as_str()) == Some("exec")
    )
}

const FUNCTION_TRANSITION_ALLOWLIST_ATTR: &str = "_allowlist_function_transition";

/// Whether `cfg` is (or composes) a transition whose logic is a Starlark function
/// (`StarlarkDefinedConfigTransition`), as opposed to `config.exec()`/`config.target()`/`"exec"`.
fn is_starlark_defined_transition(v: &Value) -> bool {
    match v {
        Value::Struct(s) => {
            if let Some(Value::List(chain)) = s.fields.get("_composed_transitions") {
                return chain
                    .lock()
                    .unwrap()
                    .elements
                    .iter()
                    .any(is_starlark_defined_transition);
            }
            s.fields.contains_key("implementation") && !s.fields.contains_key("_build_setting")
        }
        _ => false,
    }
}

fn is_attr_only_transition_step(v: &Value) -> bool {
    is_exec_transition_step(v)
        || matches!(
            v,
            Value::Struct(s) if s.fields.contains_key("_analysis_test_transition")
        )
}

fn validate_transition_option_key(
    key: &str,
    cctx: &ConvertCtx<'_>,
    allow_experimental: bool,
    disabled_on: &[String],
) -> Result<String, String> {
    if let Some(opt) = key.strip_prefix("//command_line_option:") {
        if opt.is_empty() || opt.contains(':') || opt.contains('/') {
            return Err(format!(
                "invalid transition option '{key}': invalid command line option name '{opt}'"
            ));
        }
        if disabled_on.iter().any(|d| d == opt) {
            return Err(format!(
                "cannot transition on --{opt}: disabled by --incompatible_disable_transitions_on"
            ));
        }
        if !allow_experimental
            && (opt.starts_with("experimental_") || opt.starts_with("incompatible_"))
            && opt != "incompatible_enable_cc_toolchain_resolution"
            && opt != "incompatible_enable_apple_toolchain_resolution"
        {
            return Err(format!(
                "Invalid transition input/output '{key}'. Cannot transition on --experimental_* or --incompatible_* options"
            ));
        }
        Ok(format!("//command_line_option:{opt}"))
    } else {
        let lbl = convert_label(key, cctx)
            .map_err(|e| format!("invalid transition setting '{key}': {e}"))?;
        if lbl.package_name() == "command_line_option" && lbl.repository().is_main() {
            return validate_transition_option_key(
                &format!("//command_line_option:{}", lbl.name()),
                cctx,
                allow_experimental,
                disabled_on,
            );
        }
        Ok(lbl.canonical_form())
    }
}

fn is_valid_configuration_field(fragment: &str, name: &str) -> bool {
    let valid_fields: Option<&[&str]> = match fragment {
        "apple" => Some(&["xcode_config_label"]),
        "bazel_py" | "py" => Some(&["python_top", "native_rules_allowlist"]),
        "coverage" => Some(&["output_generator"]),
        "cpp" => Some(&[
            "cc_toolchain",
            "crosstool_top",
            "custom_malloc",
            "malloc",
            "stl",
            "libc_top",
            "fdo_optimize",
            "fdo_profile",
            "cs_fdo_profile",
            "fdo_prefetch_hints",
            "propeller_optimize",
            "xbinary_fdo",
            "memprof_profile",
            "proto_profile_path",
            "zipper",
            "lcov_merger",
        ]),
        "java" => Some(&[
            "java_runtime",
            "java_toolchain",
            "launcher",
            "java_plugins",
            "plugin",
            "proguard_top",
            "bytecode_optimizer",
            "java_toolchain_bytecode_optimizer",
            "local_java_optimization_configuration",
            "split_bytecode_optimization_pass",
        ]),
        "j2objc" => Some(&["jre_deps"]),
        "objc" => Some(&["signing_certificate_name", "xcode_config_label"]),
        "proto" => Some(&[
            "proto_compiler",
            "proto_toolchain_for_java",
            "proto_toolchain_for_java_lite",
            "proto_toolchain_for_javalite",
            "proto_toolchain_for_cc",
        ]),
        "android" => Some(&["android_sdk_label"]),
        _ => None,
    };
    valid_fields.is_some_and(|fields| fields.contains(&name))
}

/// `StarlarkNativeModule.starlarkifyValue` for `existing_rule(s)`.
fn starlarkify(v: &AttrValue, pkg: &PackageIdentifier) -> Option<Value> {
    fn lab(l: &Label, pkg: &PackageIdentifier) -> Value {
        if l.package_identifier() == pkg {
            Value::String(format!(":{}", l.name()))
        } else if l.repository() == pkg.repository() {
            Value::String(format!("//{}:{}", l.package_name(), l.name()))
        } else if l.repository().is_main() {
            Value::String(format!("@@//{}:{}", l.package_name(), l.name()))
        } else {
            Value::String(l.canonical_form())
        }
    }
    fn inner(v: &AttrValue, pkg: &PackageIdentifier) -> Option<Value> {
        Some(match v {
            AttrValue::Label(Some(l)) | AttrValue::Output(Some(l)) => lab(l, pkg),
            AttrValue::Label(None) | AttrValue::Output(None) => return None,
            AttrValue::LabelList(l) | AttrValue::OutputList(l) => {
                Value::Tuple(l.iter().map(|x| lab(x, pkg)).collect())
            }
            AttrValue::StrList(l) => {
                Value::Tuple(l.iter().map(|s| Value::String(s.clone())).collect())
            }
            AttrValue::IntList(l) => Value::Tuple(l.iter().map(|i| int(*i)).collect()),
            AttrValue::LabelKeyedStrDict(d) => mk_dict(
                d.iter()
                    .map(|(k, v)| (lab(k, pkg), Value::String(v.clone())))
                    .collect(),
            ),
            AttrValue::StrKeyedLabelDict(d) => mk_dict(
                d.iter()
                    .map(|(k, v)| (Value::String(k.clone()), lab(v, pkg)))
                    .collect(),
            ),
            AttrValue::LabelListDict(d) => mk_dict(
                d.iter()
                    .map(|(k, v)| {
                        (
                            Value::String(k.clone()),
                            Value::Tuple(v.iter().map(|x| lab(x, pkg)).collect()),
                        )
                    })
                    .collect(),
            ),
            AttrValue::Select(parts) => {
                let mut elems = Vec::with_capacity(parts.len());
                for p in parts {
                    match p {
                        SelectPart::Plain(pv) => {
                            if let Some(sv) = inner(pv, pkg) {
                                elems.push(zel_starlark::SelectorElement::Native(sv));
                            }
                        }
                        SelectPart::Select { entries, no_match_error } => {
                            let map = entries
                                .iter()
                                .map(|(cond, ev)| {
                                    (cond.canonical_form(), inner(ev, pkg).unwrap_or(Value::None))
                                })
                                .collect();
                            elems.push(zel_starlark::SelectorElement::Select { entries: map, no_match_error: no_match_error.clone() });
                        }
                    }
                }
                Value::SelectorList(zel_starlark::SelectorList { elements: elems })
            }
            AttrValue::Tristate(t) => int(i64::from(*t)),
            other => other.to_value(),
        })
    }
    inner(v, pkg)
}

impl PackageLoader {
    #[allow(clippy::too_many_arguments)]
    fn dispatch_host(
        self: &Arc<Self>,
        ctx: &mut EvalContext,
        state: Option<&Arc<Mutex<PackageState>>>,
        bzl_init: Option<&Arc<Mutex<crate::loader::BzlInitSlot>>>,
        owner: &PackageIdentifier,
        name: &str,
        pos: Vec<Value>,
        kw: BTreeMap<String, Value>,
    ) -> HostResult {
        if crate::loader::is_external_host_call(name) {
            if let Some(h) = self.cfg.external_host.clone() {
                return h(ctx, name, pos, kw);
            }
        }
        if name == "cc_internal.check_private_api" {
            return zel_builtins::cc_internal::check_private_api_in(ctx, &pos, &kw, &|| {
                    self.cfg
                        .lookup
                        .resolver
                        .root_module_repo_name()
                        .into_iter()
                        .collect()
                })
                .map_err(|e| herr(ctx, e.0));
        }
        if zel_builtins::handles(name) {
            if let Some(r) = zel_builtins::call(name, pos, kw) {
                return r;
            }
            return Err(herr(ctx, format!("unknown builtin '{name}'")));
        }
        if let Some(sym) = name.strip_prefix("autoload_missing.") {
            return Err(herr(ctx, crate::autoload::missing_autoload_error(sym)));
        }
        // `--incompatible_enable_proto_toolchain_resolution` defaults to true in Bazel 9.
        if name == "proto_common_do_not_use.incompatible_enable_proto_toolchain_resolution" {
            return Ok(Value::Bool(self.cfg.incompatible_enable_proto_toolchain_resolution));
        }
        if name == "proto_common_do_not_use.external_proto_infos" {
            return Ok(Value::Tuple(crate::provider::external_proto_infos()));
        }
        if name == "proto_common_do_not_use.direct_dependencies_violation_msg" {
            let Some(lbl) = pos.first() else {
                return Err(herr(
                    ctx,
                    "direct_dependencies_violation_msg() missing required label argument",
                ));
            };
            let s = match lbl {
                Value::Label(l) => l.to_string(),
                Value::String(s) => s.clone(),
                other => {
                    return Err(herr(
                        ctx,
                        format!(
                            "direct_dependencies_violation_msg(): got '{}', want Label or string",
                            other.type_name()
                        ),
                    ))
                }
            };
            return Ok(Value::String(format!(
                "--direct_dependencies_violation_msg=%s is imported, but {s} doesn't directly depend on a proto_library that 'srcs' it."
            )));
        }
        if name == "__do_not_use_fail_with_incompatible_use_cc_configure_from_rules_cc" {
            if self.cfg.incompatible_use_cc_configure_from_rules_cc {
                return Err(herr(
                    ctx,
                    "Incompatible flag --incompatible_use_cc_configure_from_rules_cc has been flipped. Please use cc_configure and related logic from https://github.com/bazelbuild/rules_cc. See https://github.com/bazelbuild/bazel/issues/10134 for details and migration instructions.",
                ));
            }
            return Ok(Value::None);
        }
        if let Some(id_str) = name.strip_prefix("pkg_spec_contains:") {
            if pos.len() + kw.len() != 1 {
                return Err(herr(
                    ctx,
                    "PackageSpecificationInfo.contains() requires exactly 1 argument (target)",
                ));
            }
            let arg_val = pos
                .first()
                .or_else(|| kw.get("target"))
                .ok_or_else(|| herr(ctx, "PackageSpecificationInfo.contains() missing argument 'target'"))?;
            let (pkg, mapping) = match ctx.current_label_ctx() {
                Some((p, m)) => (p, m),
                None => (owner.clone(), self.cfg.lookup.resolver.mapping(owner.repository())),
            };
            let cctx = ConvertCtx {
                pkg: &pkg,
                mapping: &mapping,
                rule_class: "PackageSpecificationInfo.contains",
            };
            let target_lbl = match arg_val {
                Value::Label(l) => l.clone(),
                Value::String(s) => convert_label(s, &cctx).map_err(|e| herr(ctx, e))?,
                Value::Struct(st) => match st.fields.get("label") {
                    Some(Value::Label(l)) => l.clone(),
                    _ => {
                        return Err(herr(
                            ctx,
                            type_mismatch("target", arg_val, "Label, string, or Target", "contains"),
                        ))
                    }
                },
                _ => {
                    return Err(herr(
                        ctx,
                        type_mismatch("target", arg_val, "Label, string, or Target", "contains"),
                    ))
                }
            };
            let ok = crate::pkg_spec::package_spec_groups_contain(
                id_str,
                target_lbl.package_identifier(),
            );
            return Ok(Value::Bool(ok));
        }
        if let Some(idx_str) = name.strip_prefix("transition_and_then:") {
            if !kw.is_empty() || pos.len() != 1 {
                return Err(herr(
                    ctx,
                    "and_then() accepts exactly 1 positional argument",
                ));
            }
            let idx: usize = idx_str.parse().unwrap_or(usize::MAX);
            let first = REGISTERED_TRANSITIONS
                .lock()
                .unwrap()
                .get(idx)
                .cloned()
                .ok_or_else(|| herr(ctx, "invalid transition handle"))?;
            let second = &pos[0];
            if !is_transition_value(second) {
                return Err(herr(
                    ctx,
                    type_mismatch("transition", second, "transition", "and_then"),
                ));
            }
            let mut chain = flatten_transition_chain(&first);
            chain.extend(flatten_transition_chain(second));
            let mut f = BTreeMap::new();
            f.insert("_composed_transitions".into(), mk_list(chain));
            f.insert("_transition".into(), Value::Bool(true));
            f.insert("location".into(), Value::String(fmt_loc(&ctx.last_call_loc)));
            return Ok(register_transition_struct(f));
        }
        if name == "visibility" {
            return self.set_bzl_visibility(ctx, state, bzl_init, owner, pos, kw);
        }
        if name == "cc_common.internal_DO_NOT_USE" {
            return Ok(zel_builtins::cc_internal::internal_struct());
        }
        if name.starts_with("cc_internal.") {
            if let Some(r) = zel_builtins::call(name, pos.clone(), kw.clone()) {
                return r;
            }
        }
        match name {
            "rule" => return self.define_rule(ctx, owner, pos, kw),
            "materializer_rule" => return self.define_materializer_rule(ctx, owner, pos, kw),
            "macro" => return self.define_macro(ctx, owner, pos, kw),
            "aspect" => return self.define_aspect(ctx, owner, pos, kw),
            "subrule" => return self.define_subrule(ctx, owner, pos, kw),
            "Label" => return self.label_fn(ctx, &pos, &kw),
            n if n.starts_with("attr.") => return self.attr_fn(ctx, &n[5..], pos, kw),
            "call:rule" => return self.call_starlark_rule(ctx, state, pos, kw),
            "provider" => return crate::provider::define_provider(ctx, pos, kw),
            "transition" | "exec_transition" => {
                let is_exec_tr = name == "exec_transition";
                let (pkg, mapping) = match ctx.current_label_ctx() {
                    Some((p, m)) => (p, m),
                    None => (owner.clone(), self.cfg.lookup.resolver.mapping(owner.repository())),
                };
                if is_exec_tr && pkg.repository().name() != "_builtins" {
                    return Err(herr(
                        ctx,
                        format!("file '{}' cannot use private @_builtins API", ctx.file_name),
                    ));
                }
                if pos.len() > 1 {
                    return Err(herr(
                        ctx,
                        format!("{name}() accepts no more than 1 positional argument but got {}", pos.len()),
                    ));
                }
                if !pos.is_empty() && kw.contains_key("implementation") {
                    return Err(herr(
                        ctx,
                        format!("{name}() got multiple values for argument 'implementation'"),
                    ));
                }
                check_kwargs(name, &kw, &["implementation", "inputs", "outputs"])
                    .map_err(|e| herr(ctx, e))?;
                let implementation = arg(&pos, &kw, 0, "implementation").cloned().ok_or_else(|| {
                    herr(ctx, format!("{name}() missing 1 required positional argument: implementation"))
                })?;
                if !matches!(implementation, Value::UserFunction(_) | Value::BuiltinFunction(_)) {
                    return Err(herr(
                        ctx,
                        type_mismatch("implementation", &implementation, "function", name),
                    ));
                }
                let inputs_val = kw.get("inputs").cloned().ok_or_else(|| {
                    herr(ctx, format!("{name}() missing 1 required named argument: inputs"))
                })?;
                let outputs_val = kw.get("outputs").cloned().ok_or_else(|| {
                    herr(ctx, format!("{name}() missing 1 required named argument: outputs"))
                })?;
                let raw_inputs = str_list_arg(&inputs_val, "'inputs'").map_err(|e| herr(ctx, e))?;
                let raw_outputs =
                    str_list_arg(&outputs_val, "'outputs'").map_err(|e| herr(ctx, e))?;
                let cctx = ConvertCtx {
                    pkg: &pkg,
                    mapping: &mapping,
                    rule_class: name,
                };
                let check_repo_visible = |raw: &str, kind_label: &str| -> Result<(), zel_starlark::StarlarkError> {
                    if !raw.starts_with("//command_line_option:") {
                        if let Ok(lbl) = Label::parse_with_package_context(raw, &pkg, &mapping) {
                            if raw.starts_with('@')
                                && !raw.starts_with("@@")
                                && !raw.starts_with("@//")
                                && !lbl.repository().is_main()
                                && lbl.repository().name() != "bazel_tools"
                                && lbl.repository().name() != "_builtins"
                                && self.cfg.lookup.resolver.repo_root(lbl.repository()).is_none()
                            {
                                let apparent = raw[1..].split("//").next().unwrap_or(&raw[1..]);
                                return Err(herr(
                                    ctx,
                                    format!(
                                        "invalid transition {kind_label} '{raw}': no repository visible as '@{apparent}' from repository '{}'",
                                        pkg.repository().canonical_form()
                                    ),
                                ));
                            }
                        }
                    }
                    Ok(())
                };
                let mut seen_in = BTreeSet::new();
                for inp in &raw_inputs {
                    check_repo_visible(inp, "input")?;
                    let canon = validate_transition_option_key(
                        inp,
                        &cctx,
                        is_exec_tr,
                        &self.cfg.incompatible_disable_transitions_on,
                    )
                    .map_err(|e| herr(ctx, e))?;
                    if !seen_in.insert(canon) {
                        return Err(herr(
                            ctx,
                            format!("duplicate transition input '{inp}'"),
                        ));
                    }
                }
                let mut seen_out = BTreeSet::new();
                for out in &raw_outputs {
                    check_repo_visible(out, "output")?;
                    let canon = validate_transition_option_key(
                        out,
                        &cctx,
                        is_exec_tr,
                        &self.cfg.incompatible_disable_transitions_on,
                    )
                    .map_err(|e| herr(ctx, e))?;
                    if !seen_out.insert(canon) {
                        return Err(herr(
                            ctx,
                            format!("duplicate transition output '{out}'"),
                        ));
                    }
                }
                let mut f: BTreeMap<String, Value> = BTreeMap::new();
                f.insert("implementation".into(), implementation);
                f.insert("inputs".into(), inputs_val);
                f.insert("outputs".into(), outputs_val);
                f.insert("_defining_pkg".into(), Value::String(pkg.canonical_form()));
                let mut rm = zel_starlark::StarlarkDict::new();
                for (k, v) in mapping.entries() {
                    let _ = rm.insert(Value::String(k.clone()), Value::String(v.name().to_string()));
                }
                f.insert("_repo_map".into(), Value::Dict(Arc::new(Mutex::new(rm))));
                f.insert("_transition".into(), Value::Bool(true));
                if is_exec_tr {
                    f.insert("_exec_transition".into(), Value::Bool(true));
                }
                // `StarlarkDefinedConfigTransition.getLocation()` (printed by `cquery --transitions`).
                f.insert("location".into(), Value::String(fmt_loc(&ctx.last_call_loc)));
                return Ok(register_transition_struct(f));
            }
            "config_common.config_feature_flag_transition" => {
                check_kwargs("config_feature_flag_transition", &kw, &["attribute"])
                    .map_err(|e| herr(ctx, e))?;
                let attr_val = arg(&pos, &kw, 0, "attribute").ok_or_else(|| {
                    herr(
                        ctx,
                        "config_feature_flag_transition() missing 1 required positional argument: attribute",
                    )
                })?;
                let Value::String(attr_name) = attr_val else {
                    return Err(herr(
                        ctx,
                        type_mismatch("attribute", attr_val, "string", "config_feature_flag_transition"),
                    ));
                };
                let (pkg, mapping) = match ctx.current_label_ctx() {
                    Some((p, m)) => (p, m),
                    None => (owner.clone(), self.cfg.lookup.resolver.mapping(owner.repository())),
                };
                let mut f: BTreeMap<String, Value> = BTreeMap::new();
                f.insert("attribute".into(), Value::String(attr_name.clone()));
                f.insert("_defining_pkg".into(), Value::String(pkg.canonical_form()));
                let mut rm = zel_starlark::StarlarkDict::new();
                for (k, v) in mapping.entries() {
                    let _ = rm.insert(Value::String(k.clone()), Value::String(v.name().to_string()));
                }
                f.insert("_repo_map".into(), Value::Dict(Arc::new(Mutex::new(rm))));
                f.insert("_config_feature_flag_transition".into(), Value::Bool(true));
                f.insert("_transition".into(), Value::Bool(true));
                f.insert("location".into(), Value::String(fmt_loc(&ctx.last_call_loc)));
                return Ok(register_transition_struct(f));
            }
            "testing.analysis_test" => {
                let Some(st) = state else {
                    return Err(herr(
                        ctx,
                        "analysis_test can only be called in a BUILD thread",
                    ));
                };
                check_kwargs(
                    "analysis_test",
                    &kw,
                    &[
                        "name",
                        "implementation",
                        "attrs",
                        "fragments",
                        "toolchains",
                        "attr_values",
                    ],
                )
                .map_err(|e| herr(ctx, e))?;
                let raw_name = arg(&pos, &kw, 0, "name").cloned().ok_or_else(|| {
                    herr(
                        ctx,
                        "analysis_test() missing 1 required argument: name",
                    )
                })?;
                let Value::String(target_name) = raw_name else {
                    return Err(herr(
                        ctx,
                        type_mismatch("name", &raw_name, "string", "analysis_test"),
                    ));
                };
                let valid_name = !target_name.is_empty()
                    && target_name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && target_name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !valid_name {
                    return Err(herr(
                        ctx,
                        format!(
                            "'name' must be a valid Starlark identifier matching '[A-Za-z_][A-Za-z0-9_]*', got '{target_name}'"
                        ),
                    ));
                }
                let imp = arg(&pos, &kw, 1, "implementation").cloned().ok_or_else(|| {
                    herr(
                        ctx,
                        "analysis_test() missing 1 required argument: implementation",
                    )
                })?;
                let mut inst_kw: BTreeMap<String, Value> = BTreeMap::new();
                if let Some(av) = kw.get("attr_values").or_else(|| pos.get(5)) {
                    let Value::Dict(d) = av else {
                        return Err(herr(
                            ctx,
                            type_mismatch("attr_values", av, "dict", "analysis_test"),
                        ));
                    };
                    for (k, v) in d.lock().unwrap().items() {
                        let Value::String(ks) = k else {
                            return Err(herr(ctx, "attr_values keys must be strings"));
                        };
                        if ks == "name" {
                            return Err(herr(
                                ctx,
                                "'name' cannot be set or overridden in 'attr_values'",
                            ));
                        }
                        inst_kw.insert(ks, v);
                    }
                }
                let mut rule_kw: BTreeMap<String, Value> = BTreeMap::new();
                rule_kw.insert("implementation".into(), imp);
                rule_kw.insert("test".into(), Value::Bool(true));
                rule_kw.insert("analysis_test".into(), Value::Bool(true));
                for (i, k) in [(2usize, "attrs"), (3, "fragments"), (4, "toolchains")] {
                    if let Some(v) = arg(&pos, &kw, i, k) {
                        rule_kw.insert(k.to_string(), v.clone());
                    }
                }
                let Value::Host(_, id) = self.define_rule(ctx, owner, Vec::new(), rule_kw)? else {
                    return Err(herr(ctx, "internal error creating analysis_test rule"));
                };
                let idx: usize = id.parse().unwrap_or(usize::MAX);
                let rc_name = if target_name.ends_with("_test") {
                    target_name.clone()
                } else {
                    format!("{target_name}_test")
                };
                let rc_arc = {
                    let mut reg = self.caches.registry.lock().unwrap();
                    let r = reg
                        .rules
                        .get_mut(idx)
                        .ok_or_else(|| herr(ctx, "internal error looking up analysis_test rule"))?;
                    r.name = Some(rc_name.clone());
                    let mut rc = crate::rule_class::starlark_rule_class(
                        &rc_name,
                        r.attrs.clone(),
                        r.executable,
                        r.test,
                        r.outputs.clone(),
                        r.build_setting,
                    );
                    rc.outputs_fn = r.outputs_fn.clone();
                    rc.starlark = Some(Arc::new(crate::rule_class::StarlarkRuleSpec {
                        implementation: r.implementation.clone(),
                        parent_implementations: r.parent_implementations.clone(),
                        kwargs: r.kwargs.clone(),
                        defined_in: format!("{}//BUILD", owner.canonical_form()),
                        definition_digest: String::new(),
                        definition_stack: r.definition_stack.clone(),
                        initializers: r.initializers.clone(),
                        build_setting_flag: r.build_setting_flag,
                        allowlist_checkers: crate::allowlist::function_transition_checkers(
                            r.has_starlark_transition,
                            owner.repository().name() == "_builtins",
                        ),
                    }));
                    let arc = Arc::new(rc);
                    r.class = Some(arc.clone());
                    arc
                };
                inst_kw.insert("name".into(), Value::String(target_name));
                return self.instantiate_rule(ctx, st, &rc_arc, &[], inst_kw);
            }
            "analysis_test_transition" => {
                if !pos.is_empty() {
                    return Err(herr(
                        ctx,
                        format!(
                            "analysis_test_transition() accepts no positional arguments (got {})",
                            pos.len()
                        ),
                    ));
                }
                check_kwargs("analysis_test_transition", &kw, &["settings"])
                    .map_err(|e| herr(ctx, e))?;
                let settings = kw.get("settings").cloned().ok_or_else(|| {
                    herr(
                        ctx,
                        "analysis_test_transition() missing 1 required named argument: settings",
                    )
                })?;
                let Value::Dict(sd) = &settings else {
                    return Err(herr(
                        ctx,
                        type_mismatch("settings", &settings, "dict", "analysis_test_transition"),
                    ));
                };
                let (pkg, mapping) = match ctx.current_label_ctx() {
                    Some((p, m)) => (p, m),
                    None => (owner.clone(), self.cfg.lookup.resolver.mapping(owner.repository())),
                };
                let cctx = ConvertCtx {
                    pkg: &pkg,
                    mapping: &mapping,
                    rule_class: "analysis_test_transition",
                };
                let mut seen = BTreeSet::new();
                for (k, _) in sd.lock().unwrap().items() {
                    let Value::String(ks) = k else {
                        return Err(herr(
                            ctx,
                            "analysis_test_transition settings keys must be strings",
                        ));
                    };
                    let canon = validate_transition_option_key(
                        &ks,
                        &cctx,
                        // Bazel exempts analysis_test_transition from the
                        // experimental_*/incompatible_* check.
                        true,
                        &self.cfg.incompatible_disable_transitions_on,
                    )
                    .map_err(|e| herr(ctx, e))?;
                    if !seen.insert(canon) {
                        return Err(herr(
                            ctx,
                            format!("duplicate analysis_test_transition setting '{ks}'"),
                        ));
                    }
                }
                let mut f: BTreeMap<String, Value> = BTreeMap::new();
                f.insert("settings".into(), settings);
                f.insert("_defining_pkg".into(), Value::String(pkg.canonical_form()));
                let mut rm = zel_starlark::StarlarkDict::new();
                for (k, v) in mapping.entries() {
                    let _ = rm.insert(Value::String(k.clone()), Value::String(v.name().to_string()));
                }
                f.insert("_repo_map".into(), Value::Dict(Arc::new(Mutex::new(rm))));
                f.insert("_analysis_test_transition".into(), Value::Bool(true));
                return Ok(register_transition_struct(f));
            }
            "configuration_field" => {
                check_kwargs("configuration_field", &kw, &["fragment", "name"])
                    .map_err(|e| herr(ctx, e))?;
                if pos.len() > 2 {
                    return Err(herr(
                        ctx,
                        format!(
                            "configuration_field() accepts no more than 2 positional arguments (got {})",
                            pos.len()
                        ),
                    ));
                }
                let mut f: BTreeMap<String, Value> = BTreeMap::new();
                let mut frag_str = String::new();
                let mut name_str = String::new();
                for (i, k) in ["fragment", "name"].iter().enumerate() {
                    match arg(&pos, &kw, i, k) {
                        Some(v @ Value::String(s)) => {
                            if *k == "fragment" {
                                frag_str = s.clone();
                            } else {
                                name_str = s.clone();
                            }
                            f.insert((*k).to_string(), v.clone());
                        }
                        _ => {
                            return Err(herr(
                                ctx,
                                format!("configuration_field() missing or non-string argument '{k}'"),
                            ))
                        }
                    }
                }
                if !is_valid_configuration_field(&frag_str, &name_str) {
                    return Err(herr(
                        ctx,
                        format!(
                            "invalid configuration field '{name_str}' on fragment '{frag_str}'"
                        ),
                    ));
                }
                f.insert("_configuration_field".into(), Value::Bool(true));
                return Ok(Value::Struct(Arc::new(StructValue::new_builtin(
                    f,
                    "configuration_field",
                ))));
            }
            "exec_group" => {
                let mut f = kw;
                f.insert("_exec_group".into(), Value::Bool(true));
                return Ok(Value::Struct(Arc::new(StructValue::new_builtin(f, "exec_group"))));
            }
            "apple_common.apple_toolchain" => {
                return Ok(Value::Struct(Arc::new(StructValue::default())));
            }
            "config_common.toolchain_type" => {
                check_kwargs("toolchain_type", &kw, &["name", "mandatory"])
                    .map_err(|e| herr(ctx, e))?;
                if pos.len() > 1 {
                    return Err(herr(
                        ctx,
                        format!(
                            "toolchain_type() accepts no more than 1 positional argument but got {}",
                            pos.len()
                        ),
                    ));
                }
                if !pos.is_empty() && kw.contains_key("name") {
                    return Err(herr(
                        ctx,
                        "toolchain_type() got multiple values for argument 'name'",
                    ));
                }
                let raw_name = arg(&pos, &kw, 0, "name").ok_or_else(|| {
                    herr(
                        ctx,
                        "toolchain_type() missing 1 required positional argument: name",
                    )
                })?;
                let mandatory = match kw.get("mandatory") {
                    None => true,
                    Some(Value::Bool(b)) => *b,
                    Some(other) => {
                        return Err(herr(
                            ctx,
                            type_mismatch("mandatory", other, "bool", "toolchain_type"),
                        ))
                    }
                };
                let (pkg, mapping) = match ctx.current_label_ctx() {
                    Some((p, m)) => (p, m),
                    None => (owner.clone(), self.cfg.lookup.resolver.mapping(owner.repository())),
                };
                let cctx = ConvertCtx {
                    pkg: &pkg,
                    mapping: &mapping,
                    rule_class: "toolchain_type",
                };
                let lbl = match raw_name {
                    Value::Label(l) => l.clone(),
                    Value::String(s) => convert_label(s, &cctx).map_err(|e| herr(ctx, e))?,
                    other => {
                        return Err(herr(
                            ctx,
                            type_mismatch("name", other, "Label or string", "toolchain_type"),
                        ))
                    }
                };
                let mut f: BTreeMap<String, Value> = BTreeMap::new();
                f.insert("toolchain_type".into(), Value::Label(lbl.clone()));
                f.insert("name".into(), Value::Label(lbl));
                f.insert("mandatory".into(), Value::Bool(mandatory));
                f.insert("_toolchain_type".into(), Value::Bool(true));
                return Ok(Value::Struct(Arc::new(StructValue::new_builtin(
                    f,
                    "toolchain_type",
                ))));
            }
            n if n.starts_with("config.") => {
                return self.config_fn(ctx, &n[7..], pos, kw);
            }
            "call:provider" => return crate::provider::call_provider(ctx, false, pos, kw),
            "call:provider_raw" => return crate::provider::call_provider(ctx, true, pos, kw),
            "call:macro" => return self.call_macro(ctx, state, pos, kw),
            "repository_rule" | "module_extension" | "tag_class" => {
                return Ok(Value::RuleCallable {
                    rule_class: "custom_rule".to_string(),
                    executable: false,
                    test: false,
                });
            }
            _ => {}
        }
        if let Some(class) = name.strip_prefix("rule.") {
            let rc = self
                .rule_classes
                .get(class)
                .cloned()
                .ok_or_else(|| herr(ctx, format!("unknown rule class '{class}'")))?;
            let st = state.ok_or_else(|| {
                herr(
                    ctx,
                    format!(
                        "{class}() can only be used while evaluating a BUILD file (and macros called from it)"
                    ),
                )
            })?;
            return self.instantiate_rule(ctx, st, &rc, &pos, kw);
        }
        let Some(st) = state else {
            return Err(herr(
                ctx,
                format!(
                    "{name}() can only be used while evaluating a BUILD file (and macros called from it)"
                ),
            ));
        };
        match name {
            "glob" => self.native_glob(ctx, st, &pos, &kw),
            "subpackages" => self.native_subpackages(ctx, st, &pos, &kw),
            "package" => self.native_package(ctx, st, &pos, &kw),
            "exports_files" => self.native_exports_files(ctx, st, &pos, &kw),
            "package_group" => self.native_package_group(ctx, st, &pos, &kw),
            "licenses" => {
                if !st.lock().unwrap().macro_stack.is_empty() {
                    return Err(herr(ctx, "licenses() cannot be used inside a symbolic macro"));
                }
                check_kwargs("licenses", &kw, &["license_strings", "license_types"])
                    .map_err(|e| herr(ctx, e))?;
                if pos.len() > 1 {
                    return Err(herr(
                        ctx,
                        format!(
                            "licenses() accepts no more than 1 positional argument but got {}",
                            pos.len()
                        ),
                    ));
                }
                let l = pos
                    .first()
                    .or_else(|| kw.get("license_strings"))
                    .or_else(|| kw.get("license_types"))
                    .ok_or_else(|| {
                        herr(
                            ctx,
                            "licenses() missing 1 required positional argument: license_strings",
                        )
                    })?;
                        let l = str_list_arg(l, "'licenses' operand").map_err(|e| herr(ctx, e))?;
                        let loc = fmt_loc(&ctx.last_call_loc);
                        let mut s = st.lock().unwrap();
                        let id = s.id.clone();
                let mapping = s.mapping.clone();
                let cctx = ConvertCtx {
                    pkg: &id,
                    mapping: &mapping,
                    rule_class: "licenses",
                };
                match parse_license_strings(&l, &cctx) {
                    Ok(parsed) => {
                        s.args.licenses = parsed;
                        s.args.licenses_set = true;
                    }
                    Err(e) => {
                        s.error(Some(loc), e);
                    }
                }
                Ok(Value::None)
            }
            "existing_rule" => {
                {
                    let s = st.lock().unwrap();
                    if s.macro_stack.last().is_some_and(|(_, _, is_fin)| !*is_fin) {
                        return Err(herr(
                            ctx,
                            "existing_rule() can only be used while evaluating a BUILD file or a rule finalizer",
                        ));
                    }
                }
                let n = arg(&pos, &kw, 0, "name")
                    .ok_or_else(|| herr(ctx, "existing_rule() missing 1 required positional argument: name"))?;
                let Value::String(n) = n else {
                    return Err(herr(ctx, type_mismatch("name", n, "string", "existing_rule")));
                };
                let s = st.lock().unwrap();
                if s.in_finalizer_phase {
                    let found = s
                        .finalizer_rule_snapshot
                        .as_ref()
                        .and_then(|snap| snap.iter().find(|(rn, _)| rn == n).map(|(_, v)| v.clone()));
                    return Ok(found.unwrap_or(Value::None));
                }
                Ok(self.existing_rule_view(&s, n).unwrap_or(Value::None))
            }
            "existing_rules" => {
                let s = st.lock().unwrap();
                if s.macro_stack.last().is_some_and(|(_, _, is_fin)| !*is_fin) {
                    return Err(herr(
                        ctx,
                        "existing_rules() can only be used while evaluating a BUILD file or a rule finalizer",
                    ));
                }
                if s.in_finalizer_phase {
                    let items: Vec<(Value, Value)> = s
                        .finalizer_rule_snapshot
                        .as_ref()
                        .map(|snap| {
                            snap.iter()
                                .map(|(rn, v)| (Value::String(rn.clone()), v.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let d = mk_dict(items);
                    d.freeze();
                    return Ok(d);
                }
                let mut items = Vec::new();
                for n in &s.rule_order {
                    if let Some(v) = self.existing_rule_view(&s, n) {
                        items.push((Value::String(n.clone()), v));
                    }
                }
                let d = mk_dict(items);
                d.freeze();
                Ok(d)
            }
            "package_name" => Ok(Value::String(
                st.lock().unwrap().id.package_fragment().path_string().to_string(),
            )),
            "repository_name" => Ok(Value::String(
                format!("@{}", st.lock().unwrap().id.repository().name()),
            )),
            "repo_name" => Ok(Value::String(
                st.lock().unwrap().id.repository().name().to_string(),
            )),
            "module_name" => {
                let repo = st.lock().unwrap().id.repository().clone();
                let mv = self.cfg.lookup.resolver.module_name_and_version(&repo);
                Ok(match mv {
                    Some((name, _)) => Value::String(name),
                    None => Value::None,
                })
            }
            "module_version" => {
                let repo = st.lock().unwrap().id.repository().clone();
                let mv = self.cfg.lookup.resolver.module_name_and_version(&repo);
                Ok(match mv {
                    Some((_, ver)) => Value::String(ver),
                    None => Value::None,
                })
            }
            "package_default_visibility" => {
                let s = st.lock().unwrap();
                let labels = s
                    .args
                    .default_visibility
                    .clone()
                    .unwrap_or_else(|| vec![Label::parse_canonical("//visibility:private").unwrap()]);
                let combined = crate::pkg_spec::concat_visibility_with_package(&labels, &s.id);
                Ok(mk_list(combined.into_iter().map(Value::Label).collect()))
            }
            "package_relative_label" => {
                let v = arg(&pos, &kw, 0, "input")
                    .ok_or_else(|| herr(ctx, "package_relative_label() missing 1 required positional argument: input"))?;
                match v {
                    Value::Label(_) => Ok(v.clone()),
                    Value::String(s) => {
                        let s2 = st.lock().unwrap();
                        let cctx = ConvertCtx {
                            pkg: &s2.id,
                            mapping: &s2.mapping,
                            rule_class: "package_relative_label",
                        };
                        convert_label(s, &cctx)
                            .map(Value::Label)
                            .map_err(|e| herr(ctx, format!("in call to package_relative_label(): {e}")))
                    }
                    other => Err(herr(
                        ctx,
                        format!(
                            "in call to package_relative_label(), parameter 'input' got value of type '{}', want 'string or Label'",
                            other.type_name()
                        ),
                    )),
                }
            }
            "environment_group" => self.native_environment_group(ctx, st, &pos, &kw),
            other => Err(herr(ctx, format!("unknown native function '{other}'"))),
        }
    }

    fn config_fn(
        &self,
        ctx: &EvalContext,
        kind: &str,
        pos: Vec<Value>,
        kw: BTreeMap<String, Value>,
    ) -> HostResult {
        let fname = format!("config.{kind}");
        let bool_arg = |p_idx: Option<usize>, key: &str| -> Result<bool, StarlarkError> {
            let Some(v) = p_idx.and_then(|i| pos.get(i)).or_else(|| kw.get(key)) else { return Ok(false) };
            if p_idx.and_then(|i| pos.get(i)).is_some() && kw.contains_key(key) {
                return Err(herr(
                    ctx,
                    format!("{fname}() got multiple values for argument '{key}'"),
                ));
            }
            match v {
                Value::Bool(b) => Ok(*b),
                other => Err(herr(ctx, type_mismatch(key, other, "bool", &fname))),
            }
        };
        let mut f = BTreeMap::new();
        f.insert("_build_setting".into(), Value::String(kind.to_string()));
        match kind {
            "int" | "bool" => {
                check_kwargs(&fname, &kw, &["flag"]).map_err(|e| herr(ctx, e))?;
                if pos.len() > 1 {
                    return Err(herr(
                        ctx,
                        format!(
                            "{fname}() accepts no more than 1 positional argument but got {}",
                            pos.len()
                        ),
                    ));
                }
                let flag = bool_arg(Some(0), "flag")?;
                f.insert("flag".into(), Value::Bool(flag));
            }
            "string" => {
                check_kwargs(&fname, &kw, &["flag", "allow_multiple"]).map_err(|e| herr(ctx, e))?;
                if !pos.is_empty() && pos.len() > 1 {
                    return Err(herr(
                        ctx,
                        format!(
                            "{fname}() accepts no more than 1 positional argument but got {}",
                            pos.len()
                        ),
                    ));
                }
                let flag = bool_arg(Some(0), "flag")?;
                let allow_multiple = bool_arg(None, "allow_multiple")?;
                if allow_multiple && !flag {
                    return Err(herr(
                        ctx,
                        "'allow_multiple' can only be set if 'flag' is also set",
                    ));
                }
                f.insert("flag".into(), Value::Bool(flag));
                f.insert("allow_multiple".into(), Value::Bool(allow_multiple));
            }
            "string_list" | "string_set" => {
                check_kwargs(&fname, &kw, &["flag", "repeatable"]).map_err(|e| herr(ctx, e))?;
                if pos.len() > 1 {
                    return Err(herr(
                        ctx,
                        format!(
                            "{fname}() accepts no more than 1 positional argument but got {}",
                            pos.len()
                        ),
                    ));
                }
                let flag = bool_arg(Some(0), "flag")?;
                let repeatable = bool_arg(None, "repeatable")?;
                if repeatable && !flag {
                    return Err(herr(
                        ctx,
                        "'repeatable' can only be set for a setting with 'flag = True'",
                    ));
                }
                f.insert("flag".into(), Value::Bool(flag));
                f.insert("repeatable".into(), Value::Bool(repeatable));
            }
            "exec" => {
                check_kwargs(&fname, &kw, &["exec_group"]).map_err(|e| herr(ctx, e))?;
                if pos.len() > 1 {
                    return Err(herr(
                        ctx,
                        format!(
                            "{fname}() accepts no more than 1 positional argument but got {}",
                            pos.len()
                        ),
                    ));
                }
                if !pos.is_empty() && kw.contains_key("exec_group") {
                    return Err(herr(
                        ctx,
                        "config.exec() got multiple values for argument 'exec_group'",
                    ));
                }
                match pos.first().or_else(|| kw.get("exec_group")) {
                    None | Some(Value::None) => {
                        f.insert("exec_group".into(), Value::None);
                    }
                    Some(Value::String(s)) => {
                        f.insert("exec_group".into(), Value::String(s.clone()));
                    }
                    Some(other) => {
                        return Err(herr(
                            ctx,
                            type_mismatch("exec_group", other, "string or NoneType", &fname),
                        ))
                    }
                }
                return Ok(register_transition_struct(f));
            }
            "target" | "none" => {
                check_kwargs(&fname, &kw, &[]).map_err(|e| herr(ctx, e))?;
                if !pos.is_empty() {
                    return Err(herr(ctx, format!("{fname}() accepts no positional arguments")));
                }
                return Ok(register_transition_struct(f));
            }
            other => return Err(herr(ctx, format!("unknown config function 'config.{other}'"))),
        }
        Ok(Value::Struct(Arc::new(StructValue::new(f))))
    }

    fn set_bzl_visibility(
        &self,
        ctx: &EvalContext,
        state: Option<&Arc<Mutex<PackageState>>>,
        bzl_init: Option<&Arc<Mutex<crate::loader::BzlInitSlot>>>,
        owner: &PackageIdentifier,
        pos: Vec<Value>,
        kw: BTreeMap<String, Value>,
    ) -> HostResult {
        if !self.cfg.experimental_bzl_visibility {
            return Err(herr(
                ctx,
                "Use of `visibility()` requires `--experimental_bzl_visibility`",
            ));
        }
        let Some(slot_arc) = bzl_init.filter(|_| state.is_none()) else {
            return Err(herr(
                ctx,
                "visibility() can only be used during .bzl initialization (top-level evaluation)",
            ));
        };
        if !ctx.thread.frames.is_empty() {
            return Err(herr(
                ctx,
                "load visibility may only be set at the top level, not inside a function",
            ));
        }
        if let Some(k) = kw.keys().next() {
            return Err(herr(
                ctx,
                format!("visibility() got an unexpected keyword argument '{k}'"),
            ));
        }
        if pos.is_empty() {
            return Err(herr(
                ctx,
                "visibility() missing 1 required positional argument: value",
            ));
        }
        if pos.len() > 1 {
            return Err(herr(
                ctx,
                format!(
                    "visibility() accepts no more than 1 positional argument but got {}",
                    pos.len()
                ),
            ));
        }
        let raw_items: Vec<String> = match &pos[0] {
            Value::String(s) => vec![s.clone()],
            Value::List(l) => {
                let elems = l.lock().unwrap().elements.clone();
                let mut out = Vec::with_capacity(elems.len());
                for (i, item) in elems.iter().enumerate() {
                    match item {
                        Value::String(s) => out.push(s.clone()),
                        other => {
                            return Err(herr(
                                ctx,
                                format!(
                                    "in call to visibility(), parameter 'value' got element of type '{}' at index {i}, want 'string'",
                                    other.type_name()
                                ),
                            ));
                        }
                    }
                }
                out
            }
            other => {
                return Err(herr(
                    ctx,
                    format!(
                        "in call to visibility(), parameter 'value' got value of type '{}', want 'list or string'",
                        other.type_name()
                    ),
                ));
            }
        };
        {
            let guard = slot_arc.lock().unwrap();
            if !guard.initializing {
                return Err(herr(
                    ctx,
                    "visibility() can only be used during .bzl initialization (top-level evaluation)",
                ));
            }
            if guard.visibility.is_some() {
                return Err(herr(ctx, "load visibility may not be set more than once"));
            }
        }
        let mapping = self.cfg.lookup.resolver.mapping(owner.repository());
        let mut specs = Vec::with_capacity(raw_items.len());
        let mut is_public = false;
        for raw in &raw_items {
            if raw.starts_with('-') {
                return Err(herr(
                    ctx,
                    format!("Cannot use negative package patterns here: '{raw}'"),
                ));
            }
            let spec = PackageSpec::parse(&mapping, owner.repository(), raw)
                .map_err(|e| herr(ctx, e.to_string()))?;
            if matches!(spec, PackageSpec::Negative(_)) {
                return Err(herr(
                    ctx,
                    format!("Cannot use negative package patterns here: '{raw}'"),
                ));
            }
            if matches!(spec, PackageSpec::AllPackages) {
                is_public = true;
            }
            specs.push(spec);
        }
        let vis = if is_public {
            crate::loader::BzlVisibility::Public
        } else {
            crate::loader::BzlVisibility::Restricted(specs)
        };
        slot_arc.lock().unwrap().visibility = Some(vis);
        Ok(Value::None)
    }

    fn label_fn(&self, ctx: &EvalContext, pos: &[Value], kw: &BTreeMap<String, Value>) -> HostResult {
        check_kwargs("Label", kw, &["input"]).map_err(|e| herr(ctx, e))?;
        if pos.len() > 1 || (!pos.is_empty() && kw.contains_key("input")) {
            return Err(herr(ctx, "Label() accepts no more than 1 positional argument"));
        }
        let v = pos
            .first()
            .or_else(|| kw.get("input"))
            .ok_or_else(|| herr(ctx, "Label() missing 1 required positional argument: input"))?;
        match v {
            Value::Label(_) => Ok(v.clone()),
            Value::String(s) => {
                // A function defined in a .bzl resolves labels against that .bzl's repository,
                // even when it is called from a BUILD file of another repository.
                let (pkg, mapping) = ctx.current_label_ctx().ok_or_else(|| {
                    herr(ctx, "Label() requires a defining module or package context")
                })?;
                let cctx = ConvertCtx {
                    pkg: &pkg,
                    mapping: &mapping,
                    rule_class: "Label",
                };
                convert_label(s, &cctx).map(Value::Label).map_err(|e| herr(ctx, e))
            }
            other => Err(herr(
                ctx,
                format!(
                    "in call to Label(), parameter 'input' got value of type '{}', want 'string or Label'",
                    other.type_name()
                ),
            )),
        }
    }

    // ------------------------------------------------------------------ native functions

    fn native_glob(
        &self,
        ctx: &EvalContext,
        st: &Arc<Mutex<PackageState>>,
        pos: &[Value],
        kw: &BTreeMap<String, Value>,
    ) -> HostResult {
        check_positional_args("glob", pos, kw, &["include", "exclude", "exclude_directories", "allow_empty"])
            .map_err(|e| herr(ctx, e))?;
        check_kwargs("glob", kw, &["include", "exclude", "exclude_directories", "allow_empty"])
            .map_err(|e| herr(ctx, e))?;
        let include = match arg(pos, kw, 0, "include") {
            Some(v) => str_list_arg(v, "'glob' argument").map_err(|e| herr(ctx, e))?,
            None => Vec::new(),
        };
        let exclude = match arg(pos, kw, 1, "exclude") {
            Some(v) => str_list_arg(v, "'glob' argument").map_err(|e| herr(ctx, e))?,
            None => Vec::new(),
        };
        let op = match arg(pos, kw, 2, "exclude_directories") {
            None => GlobOp::Files,
            Some(Value::Int(i)) => {
                if i.is_zero() {
                    GlobOp::FilesAndDirs
                } else {
                    GlobOp::Files
                }
            }
            Some(other) => {
                return Err(herr(
                    ctx,
                    type_mismatch("exclude_directories", other, "int", "glob"),
                ))
            }
        };
        let allow_empty = match arg(pos, kw, 3, "allow_empty") {
            None => self.cfg.allow_empty_glob,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                return Err(herr(
                    ctx,
                    format!(
                        "expected boolean for argument `allow_empty`, got `{}`",
                        other.repr()
                    ),
                ))
            }
        };
        let mut matches: Vec<String> = self
            .run_glob(ctx, st, &include, &exclude, op, allow_empty)?
            .into_iter()
            .map(|m| if m.starts_with('@') { format!(":{m}") } else { m })
            .collect();
        matches.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        // `glob()` returns a fresh mutable list (`StarlarkList.copyOf(thread.mutability(), ..)`),
        // so macros may `append`/`extend` it (e.g. rules_python's `distribution_filegroup`).
        Ok(mk_mutable_list(
            matches.into_iter().map(Value::String).collect(),
            &ctx.mutability,
        ))
    }

    fn run_glob(
        &self,
        ctx: &EvalContext,
        st: &Arc<Mutex<PackageState>>,
        include: &[String],
        exclude: &[String],
        op: GlobOp,
        allow_empty: bool,
    ) -> Result<Vec<String>, StarlarkError> {
        let (pkg_id, pkg_dir, cost_holder, cache_holder) = {
            let s = st.lock().unwrap();
            (
                s.id.clone(),
                s.pkg_dir.clone(),
                Arc::clone(&s.glob_cost),
                Arc::clone(&s.glob_cache),
            )
        };
        let gctx = GlobContext {
            cache: Some(&*cache_holder),
            cost: Some(&*cost_holder),
            fs: self.fs(),
            package_dir: &pkg_dir,
            lookup: Some((&self.cfg.lookup, &pkg_id)),
        };
        let r = match glob::evaluate_checked(&gctx, include, exclude, op) {
            Ok(r) => r,
            Err(glob::GlobEvalError::BadPattern(e)) => return Err(herr(ctx, e.to_string())),
            Err(glob::GlobEvalError::IoError(e)) => {
                let msg = format!(
                    "error globbing [{}]{} op={}: {e}",
                    include.join(", "),
                    if exclude.is_empty() {
                        String::new()
                    } else {
                        format!(" - [{}]", exclude.join(", "))
                    },
                    op.bazel_name()
                );
                let mut s = st.lock().unwrap();
                s.error(Some(fmt_loc(&ctx.last_call_loc)), msg.clone());
                if s.glob_io_error.is_none() {
                    s.glob_io_error = Some(msg);
                }
                return Ok(Vec::new());
            }
        };
        if !allow_empty {
            let what = if op == GlobOp::Subpackages { "subpackages" } else { "glob" };
            if let Some(p) = r.empty_includes.first() {
                return Err(herr(
                    ctx,
                    if op == GlobOp::Subpackages {
                        format!("subpackages pattern '{p}' didn't match anything, but allow_empty is set to False (the default value)")
                    } else {
                        format!("glob pattern '{p}' didn't match anything, but allow_empty is set to False (the default value of allow_empty can be set with --incompatible_disallow_empty_glob).")
                    },
                ));
            }
            if r.all_excluded || (include.is_empty() && r.matches.is_empty()) {
                let _ = what;
                return Err(herr(
                    ctx,
                    if op == GlobOp::Subpackages {
                        "all subpackages in subpackages() have been excluded, but allow_empty is set to False ".to_string()
                    } else {
                        "all files in the glob have been excluded, but allow_empty is set to False (the default value of allow_empty can be set with --incompatible_disallow_empty_glob).".to_string()
                    },
                ));
            }
        }
        Ok(r.matches)
    }

    fn native_subpackages(
        &self,
        ctx: &EvalContext,
        st: &Arc<Mutex<PackageState>>,
        pos: &[Value],
        kw: &BTreeMap<String, Value>,
    ) -> HostResult {
        if pos.len() > 1 {
            return Err(herr(
                ctx,
                format!(
                    "subpackages() accepts no more than 1 positional argument but got {}",
                    pos.len()
                ),
            ));
        }
        check_kwargs("subpackages", kw, &["include", "exclude", "allow_empty"])
            .map_err(|e| herr(ctx, e))?;
        let include = match arg(pos, kw, 0, "include") {
            Some(v) => str_list_arg(v, "'subpackages' argument").map_err(|e| herr(ctx, e))?,
            None => {
                return Err(herr(
                    ctx,
                    "subpackages() missing 1 required named argument: include",
                ))
            }
        };
        let exclude = match kw.get("exclude") {
            Some(v) => str_list_arg(v, "'subpackages' argument").map_err(|e| herr(ctx, e))?,
            None => Vec::new(),
        };
        let allow_empty = match kw.get("allow_empty") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                return Err(herr(
                    ctx,
                    type_mismatch("allow_empty", other, "bool", "subpackages"),
                ))
            }
        };
        let mut m = self.run_glob(ctx, st, &include, &exclude, GlobOp::Subpackages, allow_empty)?;
        m.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        // Mutable like `glob()` (`StarlarkList.copyOf(thread.mutability(), ..)`).
        Ok(mk_mutable_list(
            m.into_iter().map(Value::String).collect(),
            &ctx.mutability,
        ))
    }

    fn native_package(
        &self,
        ctx: &EvalContext,
        st: &Arc<Mutex<PackageState>>,
        pos: &[Value],
        kw: &BTreeMap<String, Value>,
    ) -> HostResult {
        let mut s = st.lock().unwrap();
        if !s.macro_stack.is_empty() {
            return Err(herr(
                ctx,
                "package() can only be used while evaluating a BUILD file (not a symbolic macro)",
            ));
        }
        if s.package_called {
            return Err(herr(ctx, "'package' can only be used once per BUILD file"));
        }
        if !pos.is_empty() {
            return Err(herr(ctx, "package() accepts no positional arguments"));
        }
        if kw.is_empty() {
            return Err(herr(
                ctx,
                "at least one argument must be given to the 'package' function",
            ));
        }
        s.package_called = true;
        let id = s.id.clone();
        let mapping = s.mapping.clone();
        let cctx = ConvertCtx {
            pkg: &id,
            mapping: &mapping,
            rule_class: "package",
        };
        let mut new_args = PackageArgs::default();
        apply_package_args(&mut new_args, kw, &cctx).map_err(|e| herr(ctx, e))?;
        s.args.merge_from(&new_args);
        Ok(Value::None)
    }

    fn native_exports_files(
        &self,
        ctx: &EvalContext,
        st: &Arc<Mutex<PackageState>>,
        pos: &[Value],
        kw: &BTreeMap<String, Value>,
    ) -> HostResult {
        check_positional_args("exports_files", pos, kw, &["srcs", "visibility", "licenses"])
            .map_err(|e| herr(ctx, e))?;
        check_kwargs("exports_files", kw, &["srcs", "visibility", "licenses"])
            .map_err(|e| herr(ctx, e))?;
        let srcs = arg(pos, kw, 0, "srcs")
            .ok_or_else(|| herr(ctx, "exports_files() missing 1 required positional argument: srcs"))?;
        let files = str_list_arg(srcs, "'exports_files' operand").map_err(|e| herr(ctx, e))?;
        let mut s = st.lock().unwrap();
        let id = s.id.clone();
        let mapping = s.mapping.clone();
        let cctx = ConvertCtx {
            pkg: &id,
            mapping: &mapping,
            rule_class: "exports_files",
        };
        let explicit_vis = match arg(pos, kw, 1, "visibility") {
            None | Some(Value::None) => None,
            Some(v) => {
                let a = Attribute::new("visibility", AttrType::LabelList);
                match convert_value(v, &a, &cctx).map_err(|e| herr(ctx, e))? {
                    AttrValue::LabelList(l) => {
                        let simplified = crate::pkg_spec::validate_and_simplify_visibility(&l)
                            .map_err(|e| herr(ctx, e))?;
                        Some(simplified)
                    }
                    _ => None,
                }
            }
        };
        let mut visibility = explicit_vis

            .unwrap_or_else(|| vec![Label::parse_canonical("//visibility:public").unwrap()]);
        if let Some((_, def_pkg, _)) = s.macro_stack.last() {
            visibility = crate::pkg_spec::concat_visibility_with_package(&visibility, def_pkg);
        }
        let explicit_licenses: Option<Vec<String>> = match arg(pos, kw, 2, "licenses") {
            None | Some(Value::None) => None,
            Some(v) => {
                let AttrValue::StrList(raw) = convert_plain(v, AttrType::StringList, "licenses", &cctx)
                    .map_err(|e| herr(ctx, e))? else { unreachable!() };
                Some(parse_license_strings(&raw, &cctx).map_err(|e| herr(ctx, e))?)
            }
        };
        let is_singleton_vis = |vis: &[Label]| -> bool {
            vis.len() == 1
                && (vis[0].canonical_form() == "//visibility:public"
                    || vis[0].canonical_form() == "//visibility:private")
        };
        let loc = fmt_loc(&ctx.last_call_loc);
        for f in files {
            if let Err(e) = zel_cmdline::validator::validate_target_name(&f) {
                return Err(herr(ctx, e.to_string()));
            }
            match s.targets.get(&f) {
                Some(Target::InputFile { .. }) => {
                    if let Some(prev) = s.exported_files.get(&f) {
                        // Bazel compares RuleVisibility by reference identity; only the
                        // PUBLIC and PRIVATE singletons compare equal across separate calls.
                        let same_singleton = is_singleton_vis(prev)
                            && is_singleton_vis(&visibility)
                            && *prev == visibility;
                        if !same_singleton {
                            return Err(herr(
                                ctx,
                                format!("visibility for exported file '{f}' declared twice"),
                            ));
                        }
                    }
                    if explicit_licenses.is_some() && s.exported_licenses.contains_key(&f) {
                        return Err(herr(
                            ctx,
                            format!("licenses for exported file '{f}' declared twice"),
                        ));
                    }
                }
                Some(_) => {
                    let e = Self::conflict_message(&s, &f, "source file", None);
                    return Err(herr(ctx, e));
                }
                None => {
                    let label = Label::create(id.clone(), &f).map_err(|e| herr(ctx, e.to_string()))?;
                    s.targets.insert(f.clone(), Target::InputFile { label });
                    s.target_locations.insert(f.clone(), loc.clone());
                    s.any_target_declared = true;
                }
            }
            if !s.macro_stack.is_empty() {
                s.macro_created_sources.insert(f.clone());
            }
            s.exported_files.insert(f.clone(), visibility.clone());
            if let Some(lic) = &explicit_licenses {
                s.exported_licenses.insert(f, lic.clone());
            }
        }
        Ok(Value::None)
    }

    fn conflict_message(s: &PackageState, name: &str, kind: &str, extra: Option<&str>) -> String {
        let existing = &s.targets[name];
        let subject = format!("{kind} '{name}'{}", extra.unwrap_or(""));
        let object = match existing {
            Target::OutputFile { generating_rule, .. } => {
                format!("generated file from rule '{}'", generating_rule.name())
            }
            other => other.target_kind(),
        };
        format!(
            "{subject} conflicts with existing {object}, defined at {}",
            s.target_locations.get(name).cloned().unwrap_or_default()
        )
    }

    fn native_package_group(
        &self,
        ctx: &EvalContext,
        st: &Arc<Mutex<PackageState>>,
        pos: &[Value],
        kw: &BTreeMap<String, Value>,
    ) -> HostResult {
        if !pos.is_empty() {
            return Err(herr(ctx, "package_group() accepts no positional arguments"));
        }
        check_kwargs("package_group", kw, &["name", "packages", "includes"])
            .map_err(|e| herr(ctx, e))?;
        let Some(name_v) = kw.get("name") else {
            return Err(herr(ctx, "package_group() missing 1 required named argument: name"));
        };
        let Value::String(name) = name_v else {
            return Err(herr(ctx, type_mismatch("name", name_v, "string", "package_group")));
        };
        let packages = match kw.get("packages") {
            Some(v) => str_list_arg(v, "'packages' argument").map_err(|e| herr(ctx, e))?,
            None => Vec::new(),
        };
        let mut s = st.lock().unwrap();
        let id = s.id.clone();
        let mapping = s.mapping.clone();
        let label = Label::create(id.clone(), name).map_err(|e| {
            herr(ctx, format!("package group has invalid name: {name}: {e}"))
        })?;
        let includes: Vec<Label> = match kw.get("includes") {
            Some(v) => {
                let cctx = ConvertCtx {
                    pkg: &id,
                    mapping: &mapping,
                    rule_class: "package_group",
                };
                match convert_plain(v, AttrType::LabelList, "includes", &cctx).map_err(|e| herr(ctx, e))? {
                    AttrValue::LabelList(l) => l,
                    _ => Vec::new(),
                }
            }
            None => Vec::new(),
        };
        let loc = fmt_loc(&ctx.last_call_loc);
        let mut valid_packages = Vec::with_capacity(packages.len());
        for spec in packages {
            match PackageSpec::parse(&mapping, id.repository(), &spec) {
                Ok(_) => valid_packages.push(spec),
                Err(e) => {
                    s.error(
                        Some(loc.clone()),
                        format!("package group '{}': {e}", label.canonical_form()),
                    );
                }
            }
        }
        if s.targets.contains_key(name) {
            let e = Self::conflict_message(&s, name, "package group", None);
            return Err(herr(ctx, e));
        }
        s.targets.insert(
            name.clone(),
            Target::PackageGroup {
                label,
                packages: valid_packages,
            },
        );
        s.target_locations.insert(name.clone(), loc);
        s.group_includes.insert(name.clone(), includes);
        s.any_target_declared = true;
        Ok(Value::None)
    }

    fn native_environment_group(
        &self,
        ctx: &EvalContext,
        st: &Arc<Mutex<PackageState>>,
        pos: &[Value],
        kw: &BTreeMap<String, Value>,
    ) -> HostResult {
        if !pos.is_empty() {
            return Err(herr(ctx, "environment_group() accepts no positional arguments"));
        }
        check_kwargs("environment_group", kw, &["name", "environments", "defaults"])
            .map_err(|e| herr(ctx, e))?;
        let mut s = st.lock().unwrap();
        if !s.macro_stack.is_empty() {
            return Err(herr(ctx, "environment_group() cannot be used inside a symbolic macro"));
        }
        let id = s.id.clone();
        let mapping = s.mapping.clone();
        let cctx = ConvertCtx {
            pkg: &id,
            mapping: &mapping,
            rule_class: "environment_group",
        };
        let name = match kw.get("name") {
            Some(Value::String(n)) => n.clone(),
            Some(other) => {
                return Err(herr(ctx, type_mismatch("name", other, "string", "environment_group")))
            }
            None => return Err(herr(ctx, "environment_group() missing 1 required named argument: name")),
        };
        let get_labels = |key: &str| -> Result<Vec<Label>, StarlarkError> {
            match kw.get(key) {
                Some(v) => match convert_plain(v, AttrType::LabelList, key, &cctx).map_err(|e| herr(ctx, e))? {
                    AttrValue::LabelList(l) => Ok(l),
                    _ => Ok(Vec::new()),
                },
                None => Err(herr(
                    ctx,
                    format!("environment_group() missing 1 required named argument: {key}"),
                )),
            }
        };
        let environments = get_labels("environments")?;
        let defaults = get_labels("defaults")?;
        if environments.is_empty() {
            return Err(herr(ctx, "environment_group() requires at least one environment"));
        }
        let mut seen = std::collections::HashSet::new();
        for environment in &environments {
            if !seen.insert(environment) {
                return Err(herr(
                    ctx,
                    format!("duplicate environment '{}' in environment group '{name}'", environment.canonical_form()),
                ));
            }
        }
        for d in &defaults {
            if !environments.contains(d) {
                return Err(herr(
                    ctx,
                    format!(
                        "default environment '{}' is not a member of environment group '{name}'",
                        d.canonical_form()
                    ),
                ));
            }
        }
        if s.environment_groups.contains_key(&name) {
            return Err(herr(
                ctx,
                format!("environment group '{name}' conflicts with an existing environment group"),
            ));
        }
        if s.targets.contains_key(&name) {
            let e = Self::conflict_message(&s, &name, "environment group", None);
            return Err(herr(ctx, e));
        }
        let label = Label::create(id.clone(), &name).map_err(|e| herr(ctx, e.to_string()))?;
        let loc = fmt_loc(&ctx.last_call_loc);
        s.targets.insert(
            name.clone(),
            Target::EnvironmentGroup { label, environments: environments.clone(), defaults: defaults.clone() },
        );
        s.target_locations.insert(name.clone(), loc);
        s.any_target_declared = true;
        s.environment_groups.insert(name, (environments, defaults));
        Ok(Value::None)
    }

    fn existing_rule_view(&self, s: &PackageState, name: &str) -> Option<Value> {
        let Some(Target::Rule(r)) = s.targets.get(name) else {
            return None;
        };
        let mut items = vec![
            (Value::String("name".into()), Value::String(name.to_string())),
            (Value::String("kind".into()), Value::String(r.rule_class.clone())),
        ];
        let rc = r.extra.rule_class.as_ref();
        // Attributes in rule-class declaration order, then any extra open attributes.
        let mut ordered_names: Vec<String> = Vec::new();
        if let Some(rc) = rc {
            for an in &rc.attr_order {
                if an != "name" && an.chars().next().map(char::is_alphabetic).unwrap_or(false) {
                    ordered_names.push(an.clone());
                }
            }
        }
        for an in r.extra.attr_values.keys() {
            if an != "name"
                && an.chars().next().map(char::is_alphabetic).unwrap_or(false)
                && !ordered_names.contains(an)
            {
                ordered_names.push(an.clone());
            }
        }
        for n in ordered_names {
            if !r.extra.attr_values.contains_key(&n) {
                if let Some(attr) = rc.and_then(|c| c.attr(&n)) {
                    if attr.computed_default.is_some() || attr.late_bound.is_some() {
                        continue;
                    }
                }
            }
            let Some(v) = r.attr_or_default(&n) else { continue };
            if let Some(val) = starlarkify(&v, &s.id) {
                items.push((Value::String(n), val));
            }
        }
        let d = mk_dict(items);
        d.freeze();
        Some(d)
    }

    // ------------------------------------------------------------------ rule instantiation

    fn instantiate_rule(
        &self,
        ctx: &mut EvalContext,
        st: &Arc<Mutex<PackageState>>,
        rc: &Arc<RuleClass>,
        pos: &[Value],
        kw: BTreeMap<String, Value>,
    ) -> HostResult {
        self.instantiate_rule_with_private(ctx, st, rc, pos, kw, &BTreeSet::new())
    }

    /// `private_from_initializer` names the private (`_x`) attributes that a rule `initializer`
    /// returned values for; unlike user-supplied keyword arguments, Bazel's
    /// `StarlarkRuleClassFunctions` stores those under the private native name (`$x`) instead of
    /// rejecting them.
    fn instantiate_rule_with_private(
        &self,
        ctx: &mut EvalContext,
        st: &Arc<Mutex<PackageState>>,
        rc: &Arc<RuleClass>,
        pos: &[Value],
        mut kw: BTreeMap<String, Value>,
        private_from_initializer: &BTreeSet<String>,
    ) -> HostResult {
        if !pos.is_empty() {
            return Err(herr(ctx, format!("{}() accepts no positional arguments", rc.name)));
        }
        {
            let s_guard = st.lock().unwrap();
            if !s_guard.macro_stack.is_empty() && rc.name == "environment" {
                return Err(herr(
                    ctx,
                    "environment() cannot be instantiated inside a symbolic macro",
                ));
            }
        }
        let loc = fmt_loc(&ctx.last_call_loc);
        let mut s = st.lock().unwrap();
        let id = s.id.clone();
        let mapping = s.mapping.clone();
        let cctx = ConvertCtx {
            pkg: &id,
            mapping: &mapping,
            rule_class: &rc.name,
        };

        // name
        let name = match kw.get("name") {
            None | Some(Value::None) => {
                return Err(herr(
                    ctx,
                    format!("missing value for mandatory attribute 'name' in '{}' rule", rc.name),
                ))
            }
            Some(Value::String(n)) => n.clone(),
            Some(other) => {
                return Err(herr(
                    ctx,
                    format!(
                        "expected value of type 'string' for attribute 'name' in '{}' rule, but got {} ({})",
                        rc.name,
                        other.repr(),
                        other.type_name()
                    ),
                ))
            }
        };
        let label = Label::create(id.clone(), &name).map_err(|e| herr(ctx, e.to_string()))?;

        // `AttributeProvider`: the legacy spelling `applicable_licenses` means `package_metadata`.
        if let Some(v) = kw.remove(RuleClass_APPLICABLE_METADATA_ATTR_ALT) {
            kw.entry("package_metadata".to_string()).or_insert(v);
        }
        // attributes
        let mut values: BTreeMap<String, AttrValue> = BTreeMap::new();
        for (k, v) in &kw {
            if k == "name" {
                continue;
            }
            if matches!(v, Value::None) {
                if rc.attr(k).map(|a| a.mandatory).unwrap_or(false) {
                    return Err(herr(
                        ctx,
                        format!("missing value for mandatory attribute '{k}' in '{}' rule", rc.name),
                    ));
                }
                if rc.attr(k).is_none() && !rc.open {
                    return Err(herr(ctx, no_such_attribute(&label, k, rc)));
                }
                continue;
            }
            let attr = match rc.attr(k) {
                Some(a) if !k.starts_with('_') || private_from_initializer.contains(k) => a.clone(),
                Some(_) | None if rc.open && !k.starts_with('_') => {
                    infer_attribute(k, v, &rc.name).map_err(|e| herr(ctx, e))?
                }
                _ => {
                    return Err(herr(ctx, no_such_attribute(&label, k, rc)))
                }
            };
            let Some(conv) = convert_value_opt(v, &attr, &cctx).map_err(|e| herr(ctx, e))? else {
                // `select({"//conditions:default": None})` on a type with a null default leaves
                // the attribute unset so late-bound / computed defaults still apply.
                continue;
            };
            if let Some(allowed) = &attr.allowed_values {
                check_allowed_values(allowed, &conv, k).map_err(|e| herr(ctx, e))?;
            }
            if k == "shard_count" && rc.name.ends_with("_test") {
                // Only a literal value is checked here; a `select()` is resolved per
                // configuration, so its unselected branches must not fail loading.
                if let AttrValue::Int(n) = &conv {
                    let msg = if *n < 0 {
                        Some("Must not be negative.")
                    } else if *n > 50 {
                        Some("Having more than 50 shards is indicative of poor test organization. Please reduce the number of shards.")
                    } else {
                        None
                    };
                    if let Some(msg) = msg {
                        return Err(herr(
                            ctx,
                            format!(
                                "in shard_count attribute of {} rule {}: {msg}",
                                rc.name,
                                label.canonical_form()
                            ),
                        ));
                    }
                }
            }
            if attr.non_empty && conv.is_empty() {
                return Err(herr(
                    ctx,
                    format!(
                        "in {k} attribute of {} rule {}: attribute must be non empty",
                        rc.name,
                        label.canonical_form()
                    ),
                ));
            }
            values.insert(k.clone(), sort_order_independent(conv, &attr));
        }
        for (an, a) in &rc.attrs {
            if a.mandatory && an != "name" && !values.contains_key(an) {
                return Err(herr(
                    ctx,
                    format!("missing value for mandatory attribute '{an}' in '{}' rule", rc.name),
                ));
            }
        }

        // Package-level defaults.
        let visibility_explicit = values.contains_key("visibility");
        if let Some(AttrValue::LabelList(l)) = values.get("visibility").cloned() {
            let simplified = crate::pkg_spec::validate_and_simplify_visibility(&l)
                .map_err(|e| herr(ctx, e))?;
            values.insert("visibility".into(), AttrValue::LabelList(simplified));
        }
        let macro_ctx = s.macro_stack.last().cloned();
        let mut effective_vis: Vec<Label> = match values.get("visibility") {
            Some(AttrValue::LabelList(l)) => l.clone(),
            Some(AttrValue::Select(_)) => Vec::new(),
            _ if rc.name == "config_setting"
                && !(self.cfg.incompatible_enforce_config_setting_visibility
                    && self.cfg.incompatible_config_setting_private_default_visibility) => {
                vec![Label::parse_canonical("//visibility:public").unwrap()]
            }
            _ if macro_ctx.is_some() => {
                vec![Label::parse_canonical("//visibility:private").unwrap()]
            }
            _ => s.args.default_visibility.clone().unwrap_or_default(),
        };
        if let Some((_, def_pkg, _)) = &macro_ctx {
            effective_vis = crate::pkg_spec::concat_visibility_with_package(&effective_vis, def_pkg);
        }
        if !visibility_explicit {
            if rc.name == "config_setting"
                && !(self.cfg.incompatible_enforce_config_setting_visibility
                    && self.cfg.incompatible_config_setting_private_default_visibility) {
                let pub_vis = vec![Label::parse_canonical("//visibility:public").unwrap()];
                values.insert("visibility".into(), AttrValue::LabelList(pub_vis));
            } else if macro_ctx.is_none() {
                if let Some(dv) = &s.args.default_visibility {
                    values.insert("visibility".into(), AttrValue::LabelList(dv.clone()));
                }
            }
        }
        // Attributes populated from `package()` defaults are not *explicitly specified*
        // (`Rule.isAttributeValueExplicitlySpecified`): `testonly`/`deprecation` are
        // `ComputedDefault`s over `PackageArgs`, so query output omits them.
        let mut pkg_default_attrs: Vec<String> = Vec::new();
        let mut own_features: Option<AttrValue> = None;
        if !rc.is_test
            && rc.name != "test_suite"
            && rc.attr("testonly").is_some()
            && !values.contains_key("testonly")
        {
            if let Some(t) = s.args.default_testonly {
                values.insert("testonly".into(), AttrValue::Bool(t));
                pkg_default_attrs.push("testonly".into());
            }
        }
        if rc.attr("deprecation").is_some() && !values.contains_key("deprecation") {
            if let Some(d) = &s.args.default_deprecation {
                values.insert("deprecation".into(), AttrValue::Str(d.clone()));
                pkg_default_attrs.push("deprecation".into());
            }
        }
        if rc.attr("licenses").is_some() && !values.contains_key("licenses") && !s.args.licenses.is_empty() {
            values.insert(
                "licenses".into(),
                AttrValue::StrList(s.args.licenses.iter().map(|x| x.to_ascii_uppercase()).collect()),
            );
            pkg_default_attrs.push("licenses".into());
        }
        if !values.contains_key("compatible_with") && !s.args.default_compatible_with.is_empty() {
            values.insert(
                "compatible_with".into(),
                AttrValue::LabelList(s.args.default_compatible_with.clone()),
            );
            pkg_default_attrs.push("compatible_with".into());
        }
        if !values.contains_key("restricted_to") && !s.args.default_restricted_to.is_empty() {
            values.insert(
                "restricted_to".into(),
                AttrValue::LabelList(s.args.default_restricted_to.clone()),
            );
            pkg_default_attrs.push("restricted_to".into());
        }
        if !s.args.features.is_empty() {
            // (A configurable `features = select(...)` keeps its select; package defaults are
            // merged only into plain lists.)
            if !matches!(values.get("features"), Some(AttrValue::Select(_))) {
                // Bazel keeps the attribute as written and merges the package features elsewhere:
                // remember what query must show.
                match values.get("features") {
                    Some(own) => own_features = Some(own.clone()),
                    None => pkg_default_attrs.push("features".into()),
                }
                let own = match values.get("features") {
                    Some(AttrValue::StrList(l)) => l.clone(),
                    _ => Vec::new(),
                };
                let merged = PackageArgs::merge_feature_lists(&s.args.features, &own);
                values.insert("features".into(), AttrValue::StrList(merged));
            }
        }
        if !values.contains_key("package_metadata") && !s.args.default_package_metadata.is_empty() {
            values.insert(
                "package_metadata".into(),
                AttrValue::LabelList(s.args.default_package_metadata.clone()),
            );
            pkg_default_attrs.push("package_metadata".into());
        }

        // Evaluate each possible configurable input during loading. Analysis selects from these
        // results, while query sees dependencies from every possible result.
        let mut computed_defaults = BTreeMap::new();
        for (attr_name, attr) in &rc.attrs {
            let Some(Value::UserFunction(def)) = &attr.computed_default else { continue };
            if values.contains_key(attr_name) {
                continue;
            }
            let mut combinations: Vec<Vec<(String, AttrValue)>> = vec![Vec::new()];
            for param in &def.params {
                if param.is_args || param.is_kwargs {
                    return Err(herr(ctx, format!("invalid parameter '{}' in computed default", param.name)));
                }
                let param_value = if param.name == "name" {
                    AttrValue::Str(name.clone())
                } else {
                    let Some(dep) = rc.attr(&param.name).filter(|_| !param.name.starts_with('_')) else {
                        return Err(herr(ctx, format!("Cannot compute default value of attribute '{attr_name}' in rule '{}': No such attribute {} in rule", label.canonical_form(), param.name)));
                    };
                    if dep.computed_default.is_some() || dep.late_bound.is_some() || (rc.is_test && param.name == "timeout") {
                        return Err(herr(ctx, format!("Cannot compute default value of attribute '{attr_name}' in rule '{}': No such regular (non computed) attribute '{}'", label.canonical_form(), param.name)));
                    }
                    values.get(&param.name).cloned().unwrap_or_else(|| dep.default_value())
                };
                let ty = if param.name == "name" { AttrType::String } else { rc.attr(&param.name).unwrap().ty };
                let default = rc.attr(&param.name).map(super::attr::Attribute::default_value).unwrap_or_else(|| AttrValue::Str(String::new()));
                let choices = crate::attr::possible_values(&param_value, ty, &default).map_err(|e| herr(ctx, e))?;
                if combinations.len().saturating_mul(choices.len()) > 64 {
                    return Err(herr(ctx, format!("computed default of attribute '{attr_name}' exceeds the maximum of 64 combinations")));
                }
                let mut next = Vec::new();
                for combination in &combinations {
                    for choice in &choices {
                        let mut combination = combination.clone();
                        combination.push((param.name.clone(), choice.clone()));
                        next.push(combination);
                    }
                }
                combinations = next;
            }
            let mut results = Vec::new();
            for combination in combinations {
                let args = combination.iter().map(|(name, value)| (name.clone(), value.to_starlark_value())).collect();
                drop(s);
                let result = ctx.call_value(attr.computed_default.clone().unwrap(), Vec::new(), args)
                    .map_err(|e| herr(ctx, format!("Cannot compute default value of attribute '{attr_name}' in rule '{}': {}", label.canonical_form(), e.0)))?;
                s = st.lock().unwrap();
                let converted = if matches!(result, Value::None) {
                    attr.default_value()
                } else {
                    match (&attr.ty, &result) {
                        (AttrType::Label, Value::Label(_)) => {}
                        (AttrType::LabelList, Value::List(_) | Value::Tuple(_)) => {
                            let items = zel_starlark::eval::builtins::value_to_sequence(&result).map_err(|e| herr(ctx, e.to_string()))?;
                            if items.iter().any(|v| !matches!(v, Value::Label(_))) {
                                return Err(herr(ctx, format!("computed default of attribute '{attr_name}' expected a list of labels")));
                            }
                        }
                        _ => return Err(herr(ctx, format!("computed default of attribute '{attr_name}' returned {}, expected {}", result.type_name(), attr.ty.name()))),
                    }
                    convert_plain(&result, attr.ty, attr_name, &cctx).map_err(|e| herr(ctx, e))?
                };
                results.push((combination, converted));
            }
            computed_defaults.insert(attr_name.clone(), results);
        }

        // Non-fatal validations.
        let mut soft_errors: Vec<String> = Vec::new();
        if rc.attr("size").is_some() {
            let size = match values.get("size").cloned().or_else(|| rc.attr("size").map(super::attr::Attribute::default_value)) {
                Some(AttrValue::Str(v)) => v,
                _ => "medium".to_string(),
            };
            if !["small", "medium", "large", "enormous"].contains(&size.as_str()) {
                soft_errors.push(format!("In rule '{name}', size '{size}' is not a valid size."));
            }
        }
        if let Some(AttrValue::Str(t)) = values.get("timeout") {
            if !["short", "moderate", "long", "eternal"].contains(&t.as_str()) {
                soft_errors.push(format!("In rule '{name}', timeout '{t}' is not a valid timeout."));
            }
        }
        for (an, v) in &values {
            if an == "visibility" || rc.attr_or_implicit(an).is_some_and(|a| a.nodep) {
                continue;
            }
            let mut check = |labels: &[Label]| {
                let mut seen = BTreeSet::new();
                let mut reported = BTreeSet::new();
                for l in labels {
                    let f = l.canonical_form();
                    if !seen.insert(f.clone()) && reported.insert(f.clone()) {
                        soft_errors.push(format!(
                            "Label '{f}' is duplicated in the '{an}' attribute of rule '{name}'"
                        ));
                    }
                }
            };
            match v {
                AttrValue::LabelList(l) => check(l),
                AttrValue::Select(parts) => {
                    for p in parts {
                        match p {
                            SelectPart::Plain(AttrValue::LabelList(l)) => check(l),
                            SelectPart::Select { entries, .. } => {
                                for (_, ev) in entries {
                                    if let AttrValue::LabelList(l) = ev {
                                        check(l)
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }

        // Outputs: implicit outputs first (in function/dict order), then explicit outputs in
        // rule-class attribute declaration order (`Rule.java`, `ImplicitOutputsFunction.java`).
        let mut out_labels: Vec<Label> = Vec::new();
        let implicit_templates: Vec<(String, String)> = if let Some(cb) = &rc.outputs_fn {
            let Value::UserFunction(def) = cb else {
                return Err(herr(ctx, "invalid implicit outputs function"));
            };
            let mut args = BTreeMap::new();
            for param in &def.params {
                let an = &param.name;
                let val = if an == "name" {
                    AttrValue::Str(name.clone())
                } else {
                    let Some(attr_def) = rc.attr_or_implicit(an) else {
                        return Err(herr(ctx, format!("Attribute '{an}' either doesn't exist or uses a select()")));
                    };
                    if matches!(values.get(an), Some(AttrValue::Select(_))) {
                        return Err(herr(ctx, format!("Attribute '{an}' either doesn't exist or uses a select()")));
                    }
                    values.get(an).cloned().unwrap_or_else(|| attr_def.default_value())
                };
                args.insert(an.clone(), val.to_starlark_value());
            }
            drop(s);
            let res = ctx.call_value(cb.clone(), vec![], args)?;
            s = st.lock().unwrap();
            let Value::Dict(d) = res else {
                return Err(herr(
                    ctx,
                    format!(
                        "got {} for 'implicit outputs function return value', want dict",
                        res.type_name()
                    ),
                ));
            };
            let mut tmpls = Vec::new();
            for (k, v) in d.lock().unwrap().items() {
                match (k, v) {
                    (Value::String(k), Value::String(v)) => tmpls.push((k, v)),
                    _ => {
                        return Err(herr(
                            ctx,
                            "implicit outputs function return value must be a dict of strings",
                        ))
                    }
                }
            }
            tmpls
        } else {
            rc.implicit_outputs.clone()
        };
        let mut seen_implicit: BTreeSet<String> = BTreeSet::new();
        let mut implicit_outputs = Vec::new();
        for (okey, tmpl) in &implicit_templates {
            let expanded = expand_implicit_outputs(tmpl, &name, &values, rc)
                .map_err(|e| herr(ctx, format!("For attribute '{okey}' in outputs: {e}")))?;
            if rc.is_starlark && expanded.len() != 1 {
                return Err(herr(
                    ctx,
                    format!("For attribute '{okey}' in outputs: Invalid placeholder(s) in template"),
                ));
            }
            let mut labels = Vec::new();
            for text in expanded {
                if text == "." {
                    return Err(herr(ctx, "output file name can't be equal '.'"));
                }
                let l = Label::create(id.clone(), &text).map_err(|e| herr(ctx, e.to_string()))?;
                if seen_implicit.insert(text) {
                    out_labels.push(l.clone());
                }
                labels.push(l);
            }
            implicit_outputs.push((okey.clone(), labels));
        }
        for an in &rc.attr_order {
            match values.get(an) {
                Some(AttrValue::Output(Some(l))) => {
                    if l.name() == "." {
                        return Err(herr(ctx, "output file name can't be equal '.'"));
                    }
                    out_labels.push(l.clone());
                }
                Some(AttrValue::OutputList(l)) => {
                    for ol in l {
                        if ol.name() == "." {
                            return Err(herr(ctx, "output file name can't be equal '.'"));
                        }
                        out_labels.push(ol.clone());
                    }
                }
                _ => {}
            }
        }

        // Name conflicts (TargetRecorder.checkRuleAndOutputs).
        let kind = format!("{} rule", rc.name);
        if s.targets.contains_key(&name) {
            // `NameConflictException` is an `EvalException` of the rule function: it carries the
            // Starlark traceback of the BUILD call.
            let e = Self::conflict_message(&s, &name, &kind, None);
            let trace = ctx.thread.format_stack_trace_at(&ctx.last_call_loc);
            return Err(StarlarkError(format!("{trace}Error in {}: {e}", rc.name)));
        }
        if let Some(mloc) = s.macro_names.get(&name) {
            let in_own_macro = macro_ctx.as_ref().map(|(m, _, _)| m == &name).unwrap_or(false);
            if !in_own_macro {
                return Err(herr(
                    ctx,
                    format!(
                        "{kind} '{name}' conflicts with an existing macro (and was not created by it), defined at {mloc}"
                    ),
                ));
            }
        }
        let mut seen_outs: BTreeMap<String, ()> = BTreeMap::new();
        let mut new_prefixes: Vec<(String, String)> = Vec::new();
        for ol in &out_labels {
            let on = ol.name().to_string();
            if seen_outs.insert(on.clone(), ()).is_some() {
                return Err(herr(
                    ctx,
                    format!("rule '{name}' has more than one generated file named '{on}'"),
                ));
            }
            if s.targets.contains_key(&on) {
                let e = Self::conflict_message(&s, &on, "generated file", Some(&format!(" in rule '{name}'")));
                return Err(herr(ctx, e));
            }
            if on == name {
                s.events.push(PackageEvent {
                    kind: EventKind::Warning,
                    location: Some(loc.clone()),
                    message: format!(
                        "target '{name}' is both a rule and a file; please choose another name for the rule"
                    ),
                });
            }
            if let Some(other) = s.output_prefixes.get(&on) {
                return Err(herr(
                    ctx,
                    format!(
                        "output file '{on}' of rule '{name}' conflicts with output file '{other}' of rule '{}'",
                        s.targets.get(other).and_then(|t| match t {
                            Target::OutputFile { generating_rule, .. } => Some(generating_rule.name().to_string()),
                            _ => None,
                        }).unwrap_or_default()
                    ),
                ));
            }
            // An earlier output of this rule lives under this one (`outs = ["d/x", "d"]`).
            if let Some((_, longer)) = new_prefixes.iter().find(|(p, _)| p == &on) {
                return Err(herr(
                    ctx,
                    format!("rule '{name}' has conflicting output files '{longer}' and '{on}'"),
                ));
            }
            let out_frag = PathFragment::create(&on);
            let seg_count = out_frag.segment_count();
            for k in 1..seg_count {
                let prefix = out_frag.sub_fragment_range(0, k).path_string().to_string();
                if seen_outs.contains_key(&prefix) {
                    return Err(herr(
                        ctx,
                        format!("rule '{name}' has conflicting output files '{on}' and '{prefix}'"),
                    ));
                }
                if let Some(Target::OutputFile { generating_rule, .. }) = s.targets.get(&prefix) {
                    return Err(herr(
                        ctx,
                        format!(
                            "output file '{on}' of rule '{name}' conflicts with output file '{prefix}' of rule '{}'",
                            generating_rule.name()
                        ),
                    ));
                }
                new_prefixes.push((prefix, on.clone()));
            }
        }
        // Same file as input and output.
        for v in values.values().chain(
            computed_defaults.values().flat_map(|cases| cases.iter().map(|(_, value)| value)),
        ) {
            for l in v.labels() {
                if l.package_identifier() == &id && seen_outs.contains_key(l.name()) {
                    return Err(herr(
                        ctx,
                        format!(
                            "rule '{name}' has file '{}' as both an input and an output",
                            l.name()
                        ),
                    ));
                }
            }
        }
        for (p, o) in new_prefixes {
            s.output_prefixes.entry(p).or_insert(o);
        }

        // Build the rule.
        let flat = |keys: &[&str]| -> Vec<String> {
            let mut out = Vec::new();
            for k in keys {
                if let Some(v) = values.get(*k) {
                    out.extend(v.flat_strings());
                }
            }
            out
        };
        let srcs = flat(&["srcs", "src"]);
        let deps = flat(&["deps", "actual", "crate"]);
        let tools = flat(&["tools", "tool", "exec_tools"]);
        let data = flat(&["data"]);
        let outs: Vec<String> = out_labels.iter().map(|l| l.name().to_string()).collect();
        let cmd = match values.get("cmd") {
            Some(AttrValue::Str(c)) => Some(c.clone()),
            _ => None,
        };
        let testonly = match values.get("testonly") {
            Some(AttrValue::Bool(b)) => *b,
            _ => rc
                .attr("testonly")
                .and_then(|a| match a.default_value() {
                    AttrValue::Bool(b) => Some(b),
                    _ => None,
                })
                .unwrap_or(rc.is_test),
        };
        let executable = match values.get("executable") {
            Some(AttrValue::Bool(b)) => *b,
            _ => rc.is_executable,
        };
        let mut attrs: BTreeMap<String, Value> = BTreeMap::new();
        attrs.insert("name".into(), Value::String(name.clone()));
        for (k, v) in &values {
            attrs.insert(k.clone(), v.to_value());
        }
        let generator_name = if let Some(AttrValue::Str(gn)) = values.get("generator_name") {
            Some(gn.clone())
        } else {
            macro_ctx.as_ref().map(|(m, _, _)| m.clone()).or_else(|| {
                if !ctx.thread.frames.is_empty() {
                    let macro_name = ctx.thread.frames.first().and_then(|f| {
                        match f.locals.lock().unwrap().get("name") {
                            Some(Value::String(s)) => Some(s.clone()),
                            _ => None,
                        }
                    });
                    macro_name.or_else(|| Some(name.clone()))
                } else {
                    None
                }
            })
        };
        let macro_frames = s.macro_frames.clone();
        let generator_function = match values.get("generator_function") {
            Some(AttrValue::Str(s)) if !s.is_empty() => Some(s.clone()),
            _ => {
                if let Some((_, sym, _, _)) = macro_frames.last() {
                    Some(sym.clone())
                } else {
                    ctx.thread.frames.first().map(|f| f.function_name.clone())
                }
            }
        };
        let rule_loc = if let Some((call, _, _, _)) = macro_frames.first() {
            call.clone()
        } else if let Some(f) = ctx.thread.frames.first() {
            f.location.to_string()
        } else {
            loc.clone()
        };
        // `Rule.java`: the generator location is made relative with the quirk
        // `absolutePath.substring(absolutePath.indexOf(packageName))`.
        let generator_location = match values.get("generator_location") {
            Some(AttrValue::Str(s)) if !s.is_empty() => Some(s.clone()),
            _ => {
                let raw = if let Some((call, _, _, _)) = macro_frames.first() {
                    Some(call.clone())
                } else {
                    ctx.thread.frames.first().map(|f| f.location.to_string())
                };
                raw.map(|raw| {
                    let pkg_str = id.package_fragment().path_string();
                    if !pkg_str.is_empty() {
                        match raw.find(pkg_str) {
                            Some(pos) => raw[pos..].to_string(),
                            None => raw,
                        }
                    } else if id.repository().is_main() {
                        if let Some(pos) = raw.find("BUILD") {
                            raw[pos..].to_string()
                        } else {
                            raw
                        }
                    } else {
                        raw
                    }
                })
            }
        };
        let mut instantiation_stack = Vec::new();
        if let Some((call, _, _, _)) = macro_frames.first() {
            instantiation_stack.push((call.clone(), "<toplevel>".to_string()));
            for (_, sym, dloc, _) in &macro_frames {
                instantiation_stack.push((dloc.clone(), sym.clone()));
            }
            // The call inside the macro's implementation function.
            let imp_name = ctx.thread.frames.last().map(|f| f.function_name.clone()).unwrap_or_default();
            instantiation_stack.push((loc.clone(), imp_name));
        } else if ctx.thread.frames.is_empty() {
            instantiation_stack.push((loc.clone(), "<toplevel>".to_string()));
        } else {
            instantiation_stack.push((ctx.thread.frames[0].location.to_string(), "<toplevel>".to_string()));
            for i in 1..ctx.thread.frames.len() {
                instantiation_stack.push((ctx.thread.frames[i].location.to_string(), ctx.thread.frames[i - 1].function_name.clone()));
            }
            let last_func = ctx.thread.frames.last().unwrap().function_name.clone();
            instantiation_stack.push((loc.clone(), last_func));
        }
        let symbolic_macro_instance = macro_ctx.as_ref().map(|(m, _, _)| m.clone());
        let rule = RuleInstance {
            label: label.clone(),
            rule_class: rc.name.clone(),
            attrs: attrs.into(),
            srcs,
            deps,
            outs,
            tools,
            data,
            visibility: effective_vis.iter().map(zel_cmdline::Label::canonical_form).collect(),
            cmd,
            executable,
            testonly,
            extra: RuleExtra {
                rule_class: Some(Arc::clone(rc)),
                attr_values: values,
                implicit_outputs,
                computed_defaults,
                location: Some(rule_loc.clone()),
                generator_name: generator_name.clone(),
                generator_function,
                generator_location,
                instantiation_stack,
                macro_instance: symbolic_macro_instance,
                macro_visibility_chain: s.macro_visibility_chain.clone(),
                effective_visibility: effective_vis,
                visibility_explicit,
                pkg_default_attrs,
                own_features,
                pkg_features: s.args.features.clone(),
                pkg_default_hdrs_check: s.args.default_hdrs_check.clone(),
            },
        };
        for ol in out_labels {
            s.targets.insert(
                ol.name().to_string(),
                Target::OutputFile {
                    label: ol.clone(),
                    generating_rule: label.clone(),
                },
            );
            s.target_locations.insert(ol.name().to_string(), rule_loc.clone());
            // Only symbolic macros (`macro()`) have a namespace; legacy macros may name targets freely.
            if let (Some(m), true) = (&generator_name, macro_ctx.is_some()) {
                if !name_within_macro_namespace(ol.name(), m) {
                    s.macro_violations.insert(ol.name().to_string(), m.clone());
                }
            }
        }
        if let (Some(m), true) = (&generator_name, macro_ctx.is_some()) {
            if !name_within_macro_namespace(&name, m) {
                s.macro_violations.insert(name.clone(), m.clone());
            }
        }
        s.targets.insert(name.clone(), Target::Rule(rule));
        s.rule_order.push(name.clone());
        s.target_locations.insert(name, rule_loc);
        s.any_target_declared = true;
        for e in soft_errors {
            s.error(Some(loc.clone()), e);
        }
        Ok(Value::None)
    }

    // ------------------------------------------------------------------ rule()/attr/macro

    fn attr_fn(
        &self,
        ctx: &EvalContext,
        kind: &str,
        pos: Vec<Value>,
        mut kw: BTreeMap<String, Value>,
    ) -> HostResult {
        if (kind == "dormant_label" || kind == "dormant_label_list")
            && !self.cfg.experimental_dormant_deps
        {
            return Err(herr(
                ctx,
                format!("attr.{kind}() requires --experimental_dormant_deps"),
            ));
        }
        if kind == "license" && self.cfg.incompatible_no_attr_license {
            return Err(herr(
                ctx,
                "attr.license() is disabled by --incompatible_no_attr_license",
            ));
        }
        let allowed: &[&str] = match kind {
            "int" | "string" => &["default", "doc", "mandatory", "values", "configurable"],
            "bool" | "license" => &["default", "doc", "mandatory", "configurable"],
            "string_list" | "int_list" => &[
                "mandatory",
                "allow_empty",
                "default",
                "doc",
                "configurable",
            ],
            "string_dict" | "string_list_dict" => &[
                "allow_empty",
                "mandatory",
                "default",
                "doc",
                "configurable",
            ],
            "label" => &[
                "default",
                "doc",
                "executable",
                "allow_files",
                "allow_single_file",
                "mandatory",
                "providers",
                "allow_rules",
                "cfg",
                "aspects",
                "flags",
                "configurable",
                "skip_validations",
                "materializer",
                "for_dependency_resolution",
            ],
            "label_list" => &[
                "allow_empty",
                "default",
                "doc",
                "allow_files",
                "allow_rules",
                "providers",
                "flags",
                "mandatory",
                "cfg",
                "aspects",
                "configurable",
                "skip_validations",
                "materializer",
                "for_dependency_resolution",
            ],
            "label_keyed_string_dict" => &[
                "allow_empty",
                "default",
                "doc",
                "allow_files",
                "allow_rules",
                "providers",
                "flags",
                "mandatory",
                "cfg",
                "aspects",
                "configurable",
                "skip_validations",
                "for_dependency_resolution",
            ],
            "string_keyed_label_dict" | "label_list_dict" => &[
                "allow_empty",
                "default",
                "doc",
                "allow_files",
                "allow_rules",
                "providers",
                "flags",
                "mandatory",
                "cfg",
                "aspects",
                "configurable",
                "for_dependency_resolution",
            ],
            "dormant_label" => &["default", "doc", "mandatory", "configurable"],
            "dormant_label_list" => &["allow_empty", "default", "doc", "mandatory", "configurable"],
            "output" => &["doc", "mandatory"],
            "output_list" => &["allow_empty", "doc", "mandatory"],
            other => {
                return Err(herr(
                    ctx,
                    format!("attr.{other}() is not supported by this loader"),
                ))
            }
        };
        let fname = format!("attr.{kind}");
        check_kwargs(&fname, &kw, allowed).map_err(|e| herr(ctx, e))?;
        let positional: &[&str] = match kind {
            "string_list" | "int_list" => &["mandatory", "allow_empty"],
            "string_dict" | "string_list_dict" | "label_list"
            | "label_keyed_string_dict" | "string_keyed_label_dict" | "label_list_dict"
            | "dormant_label_list" | "output_list" => &["allow_empty"],
            _ => &[],
        };
        check_positional_args(&fname, &pos, &kw, positional).map_err(|e| herr(ctx, e))?;
        for (name, value) in positional.iter().zip(pos) {
            kw.insert((*name).to_string(), value);
        }
        if !matches!(kind, "label" | "label_list")
            && matches!(kw.get("default"), Some(Value::UserFunction(_)))
        {
            return Err(herr(ctx, format!("function defaults are not allowed for attr.{kind}")));
        }
        for bkey in ["mandatory", "allow_empty", "executable", "skip_validations"] {
            if let Some(v) = kw.get(bkey) {
                if !matches!(v, Value::Bool(_)) {
                    return Err(herr(ctx, type_mismatch(bkey, v, "bool", &fname)));
                }
            }
        }
        if let Some(v) = kw.get("configurable") {
            if !matches!(v, Value::Bool(_) | Value::None) {
                return Err(herr(ctx, type_mismatch("configurable", v, "bool", &fname)));
            }
        }
        if let Some(v) = kw.get("doc") {
            if !matches!(v, Value::String(_) | Value::None) {
                return Err(herr(ctx, type_mismatch("doc", v, "string or NoneType", &fname)));
            }
        }
        // `StarlarkAttrModule.createAttributeDescriptor`: a materializer replaces the value, so it
        // excludes the parameters that would also provide one.
        if let Some(m) = kw
            .get("materializer")
            .filter(|m| !matches!(m, Value::None) && self.cfg.experimental_dormant_deps)
        {
            if !matches!(m, Value::UserFunction(_)) {
                return Err(herr(
                    ctx,
                    format!(
                        "Expected a function in 'materializer' parameter, got '{}'",
                        m.type_name()
                    ),
                ));
            }
            let default_set = match kw.get("default") {
                None | Some(Value::None) => false,
                // `attr.label_list` defaults to `[]`; `attr.label` defaults to `None`.
                Some(Value::List(l)) if kind == "label_list" => {
                    !l.lock().unwrap().elements.is_empty()
                }
                Some(_) => true,
            };
            if default_set {
                return Err(herr(
                    ctx,
                    "The 'materializer' and 'default' parameters are incompatible",
                ));
            }
            if matches!(kw.get("mandatory"), Some(Value::Bool(true))) {
                return Err(herr(
                    ctx,
                    "The 'materializer' and 'mandatory' parameters are incompatible",
                ));
            }
            if matches!(kw.get("configurable"), Some(v) if !matches!(v, Value::None)) {
                return Err(herr(
                    ctx,
                    "The 'materializer' and 'configurable' parameters are incompatible",
                ));
            }
        }
        if matches!(kw.get("executable"), Some(Value::Bool(true))) && !kw.contains_key("cfg") {
            return Err(herr(
                ctx,
                "cfg parameter is mandatory when executable=True is provided.",
            ));
        }
        if let Some(Value::Struct(cs)) = kw.get("cfg") {
            if let Some(Value::List(chain)) = cs.fields.get("_composed_transitions") {
                let exec_count = chain
                    .lock()
                    .unwrap()
                    .elements
                    .iter()
                    .filter(|step| is_exec_transition_step(step))
                    .count();
                if exec_count > 1 {
                    let loc = cs
                        .fields
                        .get("location")
                        .and_then(|v| v.as_str())
                        .unwrap_or("<unknown>");
                    return Err(herr(
                        ctx,
                        format!(
                            "invalid composed transition for `cfg`: can't compose two exec transitions (composed at {loc})"
                        ),
                    ));
                }
            }
        }
        if kw.get("allow_files").is_some_and(|v| !matches!(v, Value::None))
            && kw
                .get("allow_single_file")
                .is_some_and(|v| !matches!(v, Value::None | Value::Bool(false)))
        {
            return Err(herr(
                ctx,
                "Cannot specify both allow_files and allow_single_file",
            ));
        }
        for skey in ["allow_files", "allow_single_file"] {
            if let Some(v) = kw.get(skey) {
                match v {
                    Value::Bool(_) | Value::None => {}
                    Value::List(_) | Value::Tuple(_) => {
                        sl_values(v).map_err(|_| {
                            herr(
                                ctx,
                                type_mismatch(skey, v, "bool or sequence of strings", &fname),
                            )
                        })?;
                    }
                    other => {
                        return Err(herr(
                            ctx,
                            type_mismatch(skey, other, "bool or sequence of strings", &fname),
                        ))
                    }
                }
            }
        }
        if let Some(v) = kw.get("allow_rules") {
            if !matches!(v, Value::None) {
                sl_values(v).map_err(|_| {
                    herr(ctx, type_mismatch("allow_rules", v, "sequence of strings", &fname))
                })?;
            }
        }
        if let Some(v) = kw.get("values") {
            let items = zel_starlark::eval::builtins::value_to_sequence(v)
                .map_err(|_| herr(ctx, type_mismatch("values", v, "sequence", &fname)))?;
            for item in &items {
                match kind {
                    "string" if !matches!(item, Value::String(_)) => {
                        return Err(herr(
                            ctx,
                            type_mismatch("values", v, "sequence of strings", &fname),
                        ));
                    }
                    "int" if !matches!(item, Value::Int(_)) => {
                        return Err(herr(
                            ctx,
                            type_mismatch("values", v, "sequence of ints", &fname),
                        ));
                    }
                    _ => {}
                }
            }
        }
        let mut fields: BTreeMap<String, Value> = BTreeMap::new();
        fields.insert("_attr_type".into(), Value::String(kind.to_string()));
        for (k, v) in kw {
            fields.insert(k, v);
        }
        // `StarlarkAttrModule.createAttribute`: a label default written as a string is resolved
        // when `attr.label()` runs, against the repository of the .bzl evaluating it (the thread's
        // `LabelConverter`), not later against whichever .bzl passes the attribute to `rule()`.
        // E.g. rules_go's `attr.label(default = "//go/config:pure")` used from a rule defined in
        // another repository must still mean `@io_bazel_rules_go//go/config:pure`.
        if matches!(kind, "label" | "label_list") {
            if let (Some(d), Some((pkg, mapping))) =
                (fields.get("default").cloned(), ctx.current_label_ctx())
            {
                let cctx = ConvertCtx {
                    pkg: &pkg,
                    mapping: &mapping,
                    rule_class: "attr",
                };
                let resolve = |v: &Value| match v {
                    Value::String(sv) => convert_label(sv, &cctx).map(Value::Label).ok(),
                    _ => None,
                };
                let resolved = match &d {
                    Value::String(_) if kind == "label" => resolve(&d),
                    Value::List(l) if kind == "label_list" => {
                        let items = l.lock().unwrap().elements.clone();
                        items
                            .iter()
                            .map(|i| resolve(i).or_else(|| Some(i.clone()).filter(|v| matches!(v, Value::Label(_)))))
                            .collect::<Option<Vec<_>>>()
                            .map(|out| Value::List(Arc::new(Mutex::new(zel_starlark::StarlarkList::new(out)))))
                    }
                    _ => None,
                };
                if let Some(r) = resolved {
                    fields.insert("default".into(), r);
                }
            }
        }
        Ok(register_attr_descriptor(fields))
    }
}

static ATTR_DEFS: Mutex<Vec<Option<Arc<StructValue>>>> = Mutex::new(Vec::new());

/// Registers an `attr.*()` descriptor in the shared process-wide registry and returns the opaque
/// `Value::Host("attribute", id)` value (`type(...) == "Attribute"`).
pub fn register_attr_descriptor(fields: BTreeMap<String, Value>) -> Value {
    register_host_gc();
    let mut reg = ATTR_DEFS.lock().unwrap();
    let idx = reg.len();
    reg.push(Some(Arc::new(StructValue::new(fields))));
    Value::Host("attribute".to_string(), idx.to_string())
}

/// Resolves an opaque `Value::Host("attribute", id)` descriptor back to its underlying fields.
pub fn lookup_attr_descriptor(v: &Value) -> Option<Arc<StructValue>> {
    let Value::Host(kind, id) = v else {
        return None;
    };
    if kind != "attribute" {
        return None;
    }
    let idx: usize = id.parse().ok()?;
    ATTR_DEFS.lock().unwrap().get(idx).cloned().flatten()
}

fn resolve_attr_struct(v: &Value) -> Result<Arc<StructValue>, Option<&'static str>> {
    if let Some(s) = lookup_attr_descriptor(v) {
        return Ok(s);
    }
    match v {
        Value::Struct(s) if s.fields.contains_key("_attr_type") => Ok(Arc::clone(s)),
        Value::Struct(_) => Err(Some("struct")),
        _ => Err(None),
    }
}

impl PackageLoader {
    fn attr_from_value(
        &self,
        name: &str,
        v: &Value,
        pkg: &PackageIdentifier,
    ) -> Result<Attribute, String> {
        let s = match resolve_attr_struct(v) {
            Ok(s) => s,
            Err(Some("struct")) => {
                return Err(format!(
                    "got struct for dictionary value of attrs entry '{name}', want Attribute"
                ));
            }
            Err(_) => {
                return Err(format!(
                    "got {} for dictionary value of attrs entry '{name}', want Attribute",
                    v.type_name()
                ));
            }
        };
        let Some(Value::String(kind)) = s.fields.get("_attr_type") else {
            return Err(format!(
                "got struct for dictionary value of attrs entry '{name}', want Attribute"
            ));
        };
        let ty = match kind.as_str() {
            "int" => AttrType::Int,
            "string" => AttrType::String,
            "bool" => AttrType::Bool,
            "license" => AttrType::StringList,
            "string_list" => AttrType::StringList,
            "string_dict" => AttrType::StringDict,
            "string_list_dict" => AttrType::StringListDict,
            "label_list_dict" => AttrType::LabelListDict,
            "label" | "dormant_label" => AttrType::Label,
            "label_list" | "dormant_label_list" => AttrType::LabelList,
            "label_keyed_string_dict" => AttrType::LabelKeyedStringDict,
            "string_keyed_label_dict" => AttrType::StringKeyedLabelDict,
            "int_list" => AttrType::IntList,
            "output" => AttrType::Output,
            "output_list" => AttrType::OutputList,
            other => return Err(format!("unsupported attribute type attr.{other}")),
        };
        let mut a = Attribute::new(name, ty);
        a.dormant = matches!(kind.as_str(), "dormant_label" | "dormant_label_list");
        if self.cfg.experimental_dormant_deps {
            a.materializer = s
                .fields
                .get("materializer")
                .filter(|m| matches!(m, Value::UserFunction(_)))
                .cloned();
            a.for_dependency_resolution = matches!(
                s.fields.get("for_dependency_resolution"),
                Some(Value::Bool(true))
            );
        }
        if let Some(Value::String(doc_str)) = s.fields.get("doc") {
            a.doc = doc_str.clone();
        }
        if let Some(Value::Bool(true)) = s.fields.get("mandatory") {
            a.mandatory = true;
        }
        if matches!(s.fields.get("allow_empty"), Some(Value::Bool(false)))
            || matches!(s.fields.get("non_empty"), Some(Value::Bool(true)))
        {
            if !matches!(
                ty,
                AttrType::StringList
                    | AttrType::IntList
                    | AttrType::LabelList
                    | AttrType::OutputList
                    | AttrType::StringDict
                    | AttrType::StringListDict
                    | AttrType::LabelListDict
                    | AttrType::LabelKeyedStringDict
                    | AttrType::StringKeyedLabelDict
            ) {
                return Err(format!(
                    "attribute '{name}' cannot be non-empty because it is not a list or dict"
                ));
            }
            a.non_empty = true;
        }
        if let Some(vals) = s.fields.get("values") {
            let items = zel_starlark::eval::builtins::value_to_sequence(vals)
                .map_err(|e| format!("in attribute '{name}': {}", e.0))?;
            if !items.is_empty() {
                let mapping = self.cfg.lookup.resolver.mapping(pkg.repository());
                let cctx = ConvertCtx {
                    pkg,
                    mapping: &mapping,
                    rule_class: "rule",
                };
                let mut out = Vec::with_capacity(items.len());
                for item in &items {
                    match convert_plain(item, ty, name, &cctx)? {
                        AttrValue::Str(sv) => out.push(sv),
                        AttrValue::Int(iv) => out.push(iv.to_string()),
                        AttrValue::Bool(bv) => out.push(if bv { "True" } else { "False" }.to_string()),
                        _ => return Err(format!("values is not supported for attribute '{name}'")),
                    }
                }
                a.allowed_values = Some(out);
            }
        }
        if let Some(Value::Bool(true)) = s.fields.get("executable") {
            a.executable = true;
        }
        if let Some(Value::Bool(true)) = s.fields.get("skip_validations") {
            a.skip_validations = true;
        }
        match s.fields.get("cfg") {
            Some(Value::String(c)) if c == "exec" || c == "host" => a.cfg_exec = true,
            Some(Value::String(_)) | Some(Value::None) | None => {}
            // `config.exec()` / `config.exec(exec_group = ...)`, `config.target()`, `config.none()`.
            Some(Value::Struct(cs))
                if cs.fields.contains_key("_build_setting")
                    && !cs.fields.contains_key("implementation")
                    && !cs.fields.contains_key("_composed_transitions") =>
            {
                match cs.fields.get("_build_setting") {
                    Some(Value::String(k)) if k == "exec" => {
                        a.cfg_exec = true;
                        if let Some(Value::String(g)) = cs.fields.get("exec_group") {
                            a.cfg_exec_group = Some(g.clone());
                        }
                    }
                    Some(Value::String(k)) if k == "none" => {
                        a.cfg_transition = Some(Value::Struct(Arc::clone(cs)));
                    }
                    _ => {}
                }
            }
            Some(other) => {
                if let Value::Struct(cs) = other {
                    if let Some(Value::List(chain)) = cs.fields.get("_composed_transitions") {
                        if chain
                            .lock()
                            .unwrap()
                            .elements
                            .iter()
                            .any(is_exec_transition_step)
                        {
                            a.tool_dep = Some(true);
                        }
                    }
                }
                a.cfg_transition = Some(other.clone());
            }
        }
        if let Some(p) = s.fields.get("providers") {
            let items = zel_starlark::eval::builtins::value_to_sequence(p).unwrap_or_default();
            let all_lists = !items.is_empty()
                && items.iter().all(|i| matches!(i, Value::List(_) | Value::Tuple(_)));
            let groups: Vec<Vec<Value>> = if all_lists {
                items
                    .iter()
                    .map(|i| zel_starlark::eval::builtins::value_to_sequence(i).unwrap_or_default())
                    .collect()
            } else if items.is_empty() {
                Vec::new()
            } else {
                vec![items]
            };
            a.providers = groups
                .iter()
                .map(|g| g.iter().filter_map(crate::provider::provider_ref_of).collect())
                .collect();
        }
        if let Some(asp) = s.fields.get("aspects") {
            a.aspects = zel_starlark::eval::builtins::value_to_sequence(asp).unwrap_or_default();
        }
        if let Some(v @ (Value::List(_) | Value::Tuple(_))) = s.fields.get("allow_rules") {
            if let Ok(l) = sl_values(v) {
                a.allowed_rule_classes = Some(l);
            }
        }
        match s.fields.get("allow_single_file") {
            Some(Value::Bool(true)) => a.allow_single_file = true,
            // `allow_single_file = [".so", ...]`: a single file restricted to these extensions.
            Some(v @ (Value::List(_) | Value::Tuple(_))) => {
                a.allow_single_file = true;
                if let Ok(l) = sl_values(v) {
                    a.allowed_files = crate::attr::FileTypes::Extensions(l);
                }
            }
            _ => {}
        }
        // `configurable = False` (symbolic macro attributes): no `select()` values.
        // Output attributes are always nonconfigurable (`Attribute.java` / `BuildType.whyNotConfigurable`).
        if let Some(Value::Bool(false)) = s.fields.get("configurable") {
            a.configurable = false;
        }
        if matches!(a.ty, AttrType::Output | AttrType::OutputList) {
            a.configurable = false;
        }
        if matches!(
            a.ty,
            AttrType::Label
                | AttrType::LabelList
                | AttrType::LabelKeyedStringDict
                | AttrType::StringKeyedLabelDict
                | AttrType::LabelListDict
        ) && matches!(s.fields.get("allow_files"), None | Some(Value::None))
            && matches!(s.fields.get("allow_single_file"), None | Some(Value::None))
        {
            a.files_unspecified = true;
            if !name.starts_with('$') && !name.starts_with(':') {
                a.allowed_files = crate::attr::FileTypes::NoFiles;
            }
        }
        match s.fields.get("allow_files") {
            Some(Value::Bool(false)) => a.allowed_files = crate::attr::FileTypes::NoFiles,
            Some(Value::List(_)) | Some(Value::Tuple(_)) => {
                if let Ok(l) = sl_values(s.fields.get("allow_files").unwrap()) {
                    a.allowed_files = crate::attr::FileTypes::Extensions(l);
                }
            }
            _ => {}
        }
        match s.fields.get("allow_single_file") {
            Some(Value::Bool(false)) => a.allowed_files = crate::attr::FileTypes::NoFiles,
            Some(Value::List(_)) | Some(Value::Tuple(_)) => {
                if let Ok(l) = sl_values(s.fields.get("allow_single_file").unwrap()) {
                    a.allowed_files = crate::attr::FileTypes::Extensions(l);
                }
            }
            _ => {}
        }
        if let Some(Value::Struct(cf)) = s.fields.get("default") {
            if cf.fields.contains_key("_configuration_field") {
                if let (Some(Value::String(frag)), Some(Value::String(n))) =
                    (cf.fields.get("fragment"), cf.fields.get("name"))
                {
                    a.late_bound = Some((frag.clone(), n.clone()));
                }
            }
        }
        if let Some(d @ (Value::UserFunction(_) | Value::BuiltinFunction(_))) =
            s.fields.get("default")
        {
            a.computed_default = Some(d.clone());
        }
        if let Some(d) = s.fields.get("default") {
            let skip = a.late_bound.is_some()
                || matches!(d, Value::None | Value::UserFunction(_) | Value::BuiltinFunction(_));
            if !skip {
                let mapping = self.cfg.lookup.resolver.mapping(pkg.repository());
                let cctx = ConvertCtx {
                    pkg,
                    mapping: &mapping,
                    rule_class: "rule",
                };
                let converted = convert_value(d, &a, &cctx)
                    .map_err(|e| format!("for attribute '{name}': {e}"))?;
                // `StarlarkAttrModule.createAttribute` / `Attribute.Builder` accept `mandatory = True`
                // together with a `default`: the attribute still has to be set explicitly by every
                // rule instance ("missing value for mandatory attribute"), the default is just kept.
                a.default = Some(converted);
            }
        } else if !a.mandatory && ty == AttrType::String {
            a.default = Some(AttrValue::Str(String::new()));
        }
        Ok(a)
    }

    /// `subrule(implementation, attrs, toolchains, fragments, subrules)`.
    fn define_subrule(
        &self,
        ctx: &mut EvalContext,
        owner: &PackageIdentifier,
        pos: Vec<Value>,
        kw: BTreeMap<String, Value>,
    ) -> HostResult {
        if !pos.is_empty() {
            return Err(herr(ctx, "subrule() accepts keyword-only arguments"));
        }
        check_kwargs(
            "subrule",
            &kw,
            &["implementation", "attrs", "toolchains", "fragments", "subrules"],
        )
        .map_err(|e| herr(ctx, e))?;
        let implementation = kw
            .get("implementation")
            .cloned()
            .ok_or_else(|| herr(ctx, "subrule() missing 1 required named argument: implementation"))?;
        let mut attrs = Vec::new();
        if let Some(a) = kw.get("attrs") {
            let Value::Dict(d) = a else {
                return Err(herr(ctx, type_mismatch("attrs", a, "dict", "subrule")));
            };
            for (k, v) in d.lock().unwrap().items() {
                let Value::String(k) = k else {
                    return Err(herr(ctx, "attrs keys must be strings"));
                };
                if !k.starts_with('_') {
                    return Err(herr(
                        ctx,
                        format!(
                            "illegal attribute name '{k}': subrule attributes must be implicit (start with '_')"
                        ),
                    ));
                }
                let attr = self.attr_from_value(&k, &v, owner).map_err(|e| herr(ctx, e))?;
                if !matches!(attr.ty, AttrType::Label | AttrType::LabelList) {
                    return Err(herr(
                        ctx,
                        format!(
                            "bad type for attribute '{k}': subrule attributes may only be label or list of labels"
                        ),
                    ));
                }
                attrs.push(attr);
            }
        }
        let seq = |k: &str| -> Result<Vec<Value>, StarlarkError> {
            match kw.get(k) {
                None | Some(Value::None) => Ok(Vec::new()),
                Some(v) => zel_starlark::eval::builtins::value_to_sequence(v)
                    .map_err(|_| herr(ctx, type_mismatch(k, v, "sequence", "subrule"))),
            }
        };
        // Resolve string toolchain types against the defining package/repo mapping now, so
        // later consumers (rule and aspect toolchain resolution) see canonical labels.
        let mapping = self.cfg.lookup.resolver.mapping(owner.repository());
        let cctx = ConvertCtx {
            pkg: owner,
            mapping: &mapping,
            rule_class: "subrule",
        };
        let toolchains: Vec<Value> = seq("toolchains")?
            .into_iter()
            .map(|v| match &v {
                Value::String(s) => {
                    crate::attr::convert_label(s, &cctx).map(Value::Label).unwrap_or(v)
                }
                _ => v,
            })
            .collect();
        let raw_fragments = seq("fragments")?;
        let mut fragments = Vec::with_capacity(raw_fragments.len());
        for fv in raw_fragments {
            let Value::String(fs) = fv else {
                return Err(herr(
                    ctx,
                    type_mismatch("fragments", &fv, "sequence of strings", "subrule"),
                ));
            };
            fragments.push(fs);
        }
        let subrules = seq("subrules")?;
        for sr in &subrules {
            if crate::aspect::subrule_of(sr).is_none() {
                return Err(herr(
                    ctx,
                    type_mismatch("subrules", sr, "sequence of subrules", "subrule"),
                ));
            }
        }
        Ok(crate::aspect::register_subrule(crate::aspect::SubruleDef {
            implementation,
            attrs,
            toolchains,
            fragments,
            subrules,
        }))
    }

    /// `aspect(implementation, attr_aspects, attrs, required_providers, ...)`.
    fn define_aspect(
        &self,
        ctx: &mut EvalContext,
        owner: &PackageIdentifier,
        pos: Vec<Value>,
        kw: BTreeMap<String, Value>,
    ) -> HostResult {
        check_kwargs(
            "aspect",
            &kw,
            &[
                "implementation", "attr_aspects", "attrs", "required_providers",
                "required_aspect_providers", "provides", "requires", "propagation_predicate",
                "fragments", "host_fragments", "toolchains", "doc", "apply_to_generating_rules",
                "exec_compatible_with", "exec_groups", "subrules", "toolchains_aspects",
            ],
        )
        .map_err(|e| herr(ctx, e))?;
        let implementation = arg(&pos, &kw, 0, "implementation")
            .cloned()
            .ok_or_else(|| herr(ctx, "aspect() missing 1 required positional argument: implementation"))?;
        let strs = |k: &str| -> Result<Vec<String>, String> {
            match kw.get(k) {
                None | Some(Value::None) => Ok(Vec::new()),
                Some(v) => sl_values(v).map_err(|e| format!("for parameter '{k}': {e}")),
            }
        };
        let (attr_aspects, attr_aspects_fn) = match kw.get("attr_aspects") {
            None | Some(Value::None) => (Vec::new(), None),
            Some(f @ (Value::UserFunction(_) | Value::BuiltinFunction(_))) => {
                (Vec::new(), Some(f.clone()))
            }
            Some(v @ (Value::List(_) | Value::Tuple(_))) => {
                (sl_values(v).map_err(|e| herr(ctx, format!("for parameter 'attr_aspects': {e}")))?, None)
            }
            Some(other) => {
                return Err(herr(
                    ctx,
                    format!(
                        "in call to aspect(), parameter 'attr_aspects' got value of type '{}', want 'sequence or function'",
                        other.type_name()
                    ),
                ))
            }
        };
        if attr_aspects.len() > 1 && attr_aspects.iter().any(|x| x == "*") {
            return Err(herr(
                ctx,
                "'*' must be the only string in 'attr_aspects' list",
            ));
        }
        let (toolchains_aspects, toolchains_aspects_fn) = match kw.get("toolchains_aspects") {
            None | Some(Value::None) => (Vec::new(), None),
            Some(f @ (Value::UserFunction(_) | Value::BuiltinFunction(_))) => {
                (Vec::new(), Some(f.clone()))
            }
            Some(v @ (Value::List(_) | Value::Tuple(_))) => (
                zel_starlark::eval::builtins::value_to_sequence(v).map_err(|e| herr(ctx, e.0))?,
                None,
            ),
            Some(other) => {
                return Err(herr(
                    ctx,
                    format!(
                        "in call to aspect(), parameter 'toolchains_aspects' got value of type '{}', want 'sequence or function'",
                        other.type_name()
                    ),
                ))
            }
        };
        if toolchains_aspects.len() > 1
            && toolchains_aspects.iter().any(|v| matches!(v, Value::String(s) if s == "*"))
        {
            return Err(herr(ctx, "'*' must be the only item in 'toolchains_aspects' list"));
        }
        let propagation_predicate = match kw.get("propagation_predicate") {
            None | Some(Value::None) => None,
            Some(f @ (Value::UserFunction(_) | Value::BuiltinFunction(_))) => Some(f.clone()),
            Some(other) => {
                return Err(herr(
                    ctx,
                    format!(
                        "in call to aspect(), parameter 'propagation_predicate' got value of type '{}', want 'function or NoneType'",
                        other.type_name()
                    ),
                ))
            }
        };
        let groups = |k: &str| -> Vec<Vec<String>> {
            let Some(p) = kw.get(k) else { return Vec::new() };
            let items = zel_starlark::eval::builtins::value_to_sequence(p).unwrap_or_default();
            if items.is_empty() {
                return Vec::new();
            }
            let any_list = items.iter().any(|i| matches!(i, Value::List(_) | Value::Tuple(_)));
            if any_list {
                items
                    .iter()
                    .filter_map(|i| {
                        if matches!(i, Value::List(_) | Value::Tuple(_)) {
                            let sub: Vec<String> = zel_starlark::eval::builtins::value_to_sequence(i)
                                .unwrap_or_default()
                                .iter()
                                .filter_map(crate::provider::provider_ref_of)
                                .collect();
                            if sub.is_empty() { None } else { Some(sub) }
                        } else {
                            crate::provider::provider_ref_of(i).map(|p| vec![p])
                        }
                    })
                    .collect()
            } else {
                // A flat list is a single conjunction (all listed providers must be present).
                let conj: Vec<String> = items.iter().filter_map(crate::provider::provider_ref_of).collect();
                if conj.is_empty() { Vec::new() } else { vec![conj] }
            }
        };
        let mut attrs = Vec::new();
        if let Some(a) = kw.get("attrs") {
            let Value::Dict(d) = a else {
                return Err(herr(ctx, type_mismatch("attrs", a, "dict", "aspect")));
            };
            for (k, v) in d.lock().unwrap().items() {
                let Value::String(k) = k else {
                    return Err(herr(ctx, "attrs keys must be strings"));
                };
                let attr = self.attr_from_value(&k, &v, owner).map_err(|e| herr(ctx, e))?;
                if attr.computed_default.is_some() {
                    return Err(herr(ctx, format!("Aspect attribute '{k}' ({}) with computed default value is unsupported.", attr.ty.name())));
                }
                if !k.starts_with('_') {
                    let simple = matches!(attr.ty, AttrType::Bool | AttrType::Int | AttrType::String);
                    if !simple {
                        return Err(herr(
                            ctx,
                            format!(
                                "Aspect parameter attribute '{k}' must have type 'bool', 'int' or 'string' and use the 'values' restriction."
                            ),
                        ));
                    }
                    if let Some(allowed) = &attr.allowed_values {
                        // `hasDefault` in `StarlarkRuleClassFunctions.aspect`: the implicit
                        // defaults of `attr.string` (""), `attr.int` (0) and `attr.bool` (false)
                        // do not count as a default, so they are not checked against `values`
                        // (such a parameter is required on the command line instead).
                        let def_str = match &attr.default {
                            Some(AttrValue::Str(s)) if !s.is_empty() => Some(s.clone()),
                            Some(AttrValue::Int(i)) if *i != 0 => Some(i.to_string()),
                            _ => None,
                        };
                        if let Some(ds) = def_str {
                            if !allowed.is_empty() && !allowed.contains(&ds) {
                                return Err(herr(
                                    ctx,
                                    format!(
                                        "Aspect parameter attribute '{k}' has a bad default value: has to be one of {} instead of '{ds}'",
                                        allowed.iter().map(|x| format!("'{x}'")).collect::<Vec<_>>().join(", ")
                                    ),
                                ));
                            }
                        }
                    }
                }
                attrs.push(attr);
            }
        }
        let seq = |k: &str| match kw.get(k) {
            None | Some(Value::None) => Vec::new(),
            Some(v) => zel_starlark::eval::builtins::value_to_sequence(v).unwrap_or_default(),
        };
        let provides: Vec<String> =
            seq("provides").iter().filter_map(crate::provider::provider_ref_of).collect();
        let apply_to_generating_rules =
            matches!(kw.get("apply_to_generating_rules"), Some(Value::Bool(true)));
        let required_providers = groups("required_providers");
        if apply_to_generating_rules && !required_providers.is_empty() {
            return Err(herr(
                ctx,
                "An aspect cannot simultaneously have required providers and apply to generating rules.",
            ));
        }
        if apply_to_generating_rules
            && kw
                .get("propagation_predicate")
                .map(|v| !matches!(v, Value::None))
                .unwrap_or(false)
        {
            return Err(herr(
                ctx,
                "An aspect cannot simultaneously have a propagation predicate and apply to generating rules.",
            ));
        }
        let mapping = self.cfg.lookup.resolver.mapping(owner.repository());
        let cctx = ConvertCtx {
            pkg: owner,
            mapping: &mapping,
            rule_class: "aspect",
        };
        let conv_aspect_str = |s: &str| -> Result<Label, String> {
            if s.starts_with("//") && !owner.repository().is_main() && mapping.get("").is_main() {
                let pkg_body = s.trim_start_matches("//");
                let (p, n) = match pkg_body.split_once(':') {
                    Some((p, n)) => (p, n),
                    None => (pkg_body, pkg_body.rsplit('/').next().unwrap_or("")),
                };
                if p == "conditions" || p == "visibility" {
                    crate::attr::convert_label(s, &cctx)
                } else {
                    let pid = PackageIdentifier::create(
                        owner.repository().clone(),
                        zel_vfs::PathFragment::create(p),
                    )
                    .map_err(|e| e.to_string())?;
                    Label::create(pid, n).map_err(|e| e.to_string())
                }
            } else {
                crate::attr::convert_label(s, &cctx)
            }
        };
        let conv_aspect_tc = |v: &Value| -> Value {
            match v {
                Value::String(s) if s.starts_with('@') || s.starts_with("//") || s.starts_with(':') => {
                    conv_aspect_str(s).map(Value::Label).unwrap_or_else(|_| v.clone())
                }
                Value::Struct(st) if st.fields.contains_key("_toolchain_type") => {
                    let mut f = st.fields.clone();
                    if let Some(Value::String(n)) = f.get("name").cloned() {
                        if let Ok(l) = conv_aspect_str(&n) {
                            f.insert("name", Value::Label(l.clone()));
                            f.insert("toolchain_type", Value::Label(l));
                        }
                    }
                    Value::Struct(Arc::new(zel_starlark::StructValue::from_compact(f)))
                }
                o => o.clone(),
            }
        };
        let mut exec_compatible_with = Vec::new();
        for v in seq("exec_compatible_with") {
            match v {
                Value::Label(l) => exec_compatible_with.push(l.canonical_form()),
                Value::String(s) => {
                    let l = conv_aspect_str(&s).map_err(|e| herr(ctx, e))?;
                    exec_compatible_with.push(l.canonical_form());
                }
                other => {
                    return Err(herr(
                        ctx,
                        format!(
                            "expected value of type 'string' for element of 'exec_compatible_with', but got {}",
                            other.type_name()
                        ),
                    ))
                }
            }
        }
        let toolchains: Vec<Value> = seq("toolchains").iter().map(&conv_aspect_tc).collect();
        let toolchains_aspects: Vec<Value> = toolchains_aspects.iter().map(&conv_aspect_tc).collect();
        let exec_groups = match kw.get("exec_groups") {
            None | Some(Value::None) => None,
            Some(Value::Dict(d)) => {
                let items = d.lock().unwrap().items();
                let mut new_entries = Vec::with_capacity(items.len());
                for (gk, gv) in items {
                    let Value::String(group_name) = &gk else {
                        return Err(herr(
                            ctx,
                            format!(
                                "at key of dict: got {}, want string",
                                gk.type_name()
                            ),
                        ));
                    };
                    if !is_valid_exec_group_name(group_name) {
                        return Err(herr(
                            ctx,
                            format!("Exec group name '{group_name}' is not a valid name."),
                        ));
                    }
                    let Value::Struct(gs) = &gv else {
                        return Err(herr(
                            ctx,
                            format!(
                                "at value of dict: got {}, want exec_group",
                                gv.type_name()
                            ),
                        ));
                    };
                    if !gs.fields.contains_key("_exec_group") {
                        return Err(herr(
                            ctx,
                            format!(
                                "at value of dict: got {}, want exec_group",
                                gv.type_name()
                            ),
                        ));
                    }
                    let mut gf = gs.fields.clone();
                    for key in ["toolchains", "exec_compatible_with"] {
                        if let Some(v) = gf.get(key).cloned() {
                            if let Ok(seq_items) = zel_starlark::eval::builtins::value_to_sequence(&v) {
                                let out: Vec<Value> = seq_items.iter().map(&conv_aspect_tc).collect();
                                gf.insert(key.to_string(), mk_list(out));
                            }
                        }
                    }
                    new_entries.push((gk, Value::Struct(Arc::new(zel_starlark::StructValue::from_compact(gf)))));
                }
                Some(mk_dict(new_entries))
            }
            Some(other) => {
                return Err(herr(ctx, type_mismatch("exec_groups", other, "dict or NoneType", "aspect")));
            }
        };
        let def = crate::aspect::AspectDef {
            id: 0,
            implementation,
            attr_aspects,
            attr_aspects_fn,
            toolchains_aspects,
            toolchains_aspects_fn,
            propagation_predicate,
            attrs,
            required_providers,
            required_aspect_providers: groups("required_aspect_providers"),
            provides,
            requires: seq("requires"),
            toolchains,
            fragments: strs("fragments").map_err(|e| herr(ctx, e))?,
            subrules: seq("subrules"),
            apply_to_generating_rules,
            exec_compatible_with,
            exec_groups,
            defined_in: Mutex::new(String::new()),
            name: Mutex::new(None),
            doc: match kw.get("doc") {
                Some(Value::String(s)) => s.trim().to_string(),
                _ => String::new(),
            },
        };
        Ok(crate::aspect::register_aspect(def))
    }

    /// `materializer_rule(implementation, attrs, doc, allow_real_deps)`: a rule whose targets are
    /// replaced, in the attributes of the targets that depend on them, by the dependencies their
    /// implementation returns in `MaterializedDepsInfo`.
    fn define_materializer_rule(
        &self,
        ctx: &mut EvalContext,
        owner: &PackageIdentifier,
        pos: Vec<Value>,
        mut kw: BTreeMap<String, Value>,
    ) -> HostResult {
        if !pos.is_empty() {
            return Err(herr(
                ctx,
                format!(
                    "materializer_rule() accepts no positional arguments, but got {}",
                    pos.len()
                ),
            ));
        }
        check_kwargs(
            "materializer_rule",
            &kw,
            &["implementation", "attrs", "doc", "allow_real_deps"],
        )
        .map_err(|e| {
            let trace = ctx.thread.format_stack_trace_at(&ctx.last_call_loc);
            StarlarkError(format!("{trace}Error in materializer_rule: {e}"))
        })?;
        let allow_real_deps = match kw.remove("allow_real_deps") {
            None | Some(Value::None) => false,
            Some(Value::Bool(b)) => b,
            Some(other) => {
                return Err(herr(
                    ctx,
                    type_mismatch("allow_real_deps", &other, "bool", "materializer_rule"),
                ))
            }
        };
        kw.insert("_materializer_rule".into(), Value::Bool(true));
        kw.insert("_allow_real_deps".into(), Value::Bool(allow_real_deps));
        self.define_rule(ctx, owner, Vec::new(), kw)
    }

    fn define_rule(
        &self,
        ctx: &mut EvalContext,
        owner: &PackageIdentifier,
        pos: Vec<Value>,
        kw: BTreeMap<String, Value>,
    ) -> HostResult {
        if pos.len() > 1 || (pos.len() == 1 && kw.contains_key("implementation")) {
            return Err(herr(
                ctx,
                format!("rule() accepts at most 1 positional argument (got {})", pos.len()),
            ));
        }
        check_kwargs(
            "rule",
            &kw,
            &[
                "implementation",
                "test",
                "attrs",
                "outputs",
                "executable",
                "build_setting",
                "cfg",
                "fragments",
                "host_fragments",
                "toolchains",
                "doc",
                "provides",
                "exec_compatible_with",
                "analysis_test",
                "output_to_genfiles",
                "exec_groups",
                "compile_one_filetype",
                "name",
                "initializer",
                "parent",
                "extendable",
                "subrules",
                "_skylark_testable",
                "dependency_resolution_rule",
                "_materializer_rule",
                "_allow_real_deps",
            ],
        )
        .map_err(|e| {
            let trace = ctx.thread.format_stack_trace_at(&ctx.last_call_loc);
            StarlarkError(format!("{trace}Error in rule: {e}"))
        })?;
        let implementation = arg(&pos, &kw, 0, "implementation")
            .cloned()
            .ok_or_else(|| herr(ctx, "rule() missing 1 required positional argument: implementation"))?;
        let bool_kw = |k: &str| -> Result<bool, StarlarkError> {
            match kw.get(k) {
                None | Some(Value::None) => Ok(false),
                Some(Value::Bool(b)) => Ok(*b),
                Some(other) => Err(herr(ctx, type_mismatch(k, other, "bool", "rule"))),
            }
        };
        let analysis_test = bool_kw("analysis_test")?;
        let own_test = bool_kw("test")? || analysis_test;
        let own_exec = bool_kw("executable")?;
        let output_to_genfiles = bool_kw("output_to_genfiles")?;
        let skylark_testable = bool_kw("_skylark_testable")?;
        let dependency_resolution_rule = bool_kw("dependency_resolution_rule")?;
        let is_materializer_rule = bool_kw("_materializer_rule")?;
        let raw_extendable = match kw.get("extendable") {
            None | Some(Value::None) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(Value::Label(_)) | Some(Value::String(_)) => Some(true),
            Some(other) => {
                return Err(herr(
                    ctx,
                    type_mismatch("extendable", other, "bool or Label", "rule"),
                ))
            }
        };
        let explicit_name = match kw.get("name") {
            None | Some(Value::None) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => return Err(herr(ctx, type_mismatch("name", other, "string", "rule"))),
        };
        if let Some(cfg_v) = kw.get("cfg") {
            if let Value::Struct(cs) = cfg_v {
                if let Some(Value::List(chain)) = cs.fields.get("_composed_transitions") {
                    let has_attr_only = chain
                        .lock()
                        .unwrap()
                        .elements
                        .iter()
                        .any(is_attr_only_transition_step);
                    if has_attr_only {
                        let loc = cs
                            .fields
                            .get("location")
                            .and_then(|v| v.as_str())
                            .unwrap_or("<unknown>");
                        return Err(herr(
                            ctx,
                            format!(
                                "invalid composed transition for `cfg`: it contains a native transition that can only be used as an attribute transition, such as the exec transition (composed at {loc})"
                            ),
                        ));
                    }
                } else if is_attr_only_transition_step(cfg_v) {
                    return Err(herr(
                        ctx,
                        "`cfg` must be set to a transition object initialized by the transition() function.",
                    ));
                }
            }
        }
        let mut initializers: Vec<Value> = Vec::new();
        let mut initializer_owners: Vec<usize> = Vec::new();
        let mut own_initializer = false;
        let mut parent_attrs: Vec<Attribute> = Vec::new();
        let mut parent_test = false;
        let mut parent_exec = false;
        let mut outputs: Vec<(String, String)> = Vec::new();
        let mut outputs_fn: Option<Value> = None;
        let mut parent_kwargs: BTreeMap<String, Value> = BTreeMap::new();
        let mut parent_implementations: Vec<Value> = Vec::new();
        if let Some(p) = kw.get("parent") {
            if !matches!(p, Value::None) {
                let Value::Host(kind, pid) = p else {
                    return Err(herr(
                        ctx,
                        type_mismatch("parent", p, "RuleFunction or NoneType", "rule"),
                    ));
                };
                if kind != "rule" {
                    return Err(herr(
                        ctx,
                        type_mismatch("parent", p, "RuleFunction or NoneType", "rule"),
                    ));
                }
                let pidx: usize = pid.parse().unwrap_or(usize::MAX);
                let reg = self.caches.registry.lock().unwrap();
                let Some(pr) = reg.rules.get(pidx) else {
                    return Err(herr(ctx, "unknown parent rule"));
                };
                // `StarlarkRuleClassFunctions.createRule`.
                if is_materializer_rule {
                    return Err(herr(ctx, "materializer rules cannot have a parent"));
                }
                if dependency_resolution_rule {
                    return Err(herr(
                        ctx,
                        "rules used in dependency resolution cannot have a parent",
                    ));
                }
                let flag = |k: &str| matches!(pr.kwargs.get(k), Some(Value::Bool(true)));
                if flag("dependency_resolution_rule") {
                    return Err(herr(ctx, "dependency resolution rules cannot be parents"));
                }
                if flag("_materializer_rule") {
                    return Err(herr(ctx, "materializer rules cannot be parents"));
                }
                // Bazel 9 `StarlarkRuleClassFunctions.createRule`.
                let Some(parent_name) = pr.name.clone() else {
                    return Err(herr(
                        ctx,
                        "Please export the parent rule before extending it.",
                    ));
                };
                if !pr.extendable {
                    return Err(herr(
                        ctx,
                        format!(
                            "The rule '{parent_name}' is not extendable. Only Starlark rules not using deprecated features (like implicit outputs, output to genfiles) may be extended. Special rules like analysis tests or rules using build_settings cannot be extended."
                        ),
                    ));
                }
                if pr.test && !own_test && kw.contains_key("test") {
                    return Err(herr(
                        ctx,
                        "Cannot set test = False when extending a test rule",
                    ));
                }
                parent_attrs = pr.attrs.clone();
                parent_test = pr.test;
                parent_exec = pr.executable;
                initializers.extend(pr.initializers.iter().cloned());
                initializer_owners.extend(pr.initializer_owners.iter().copied());
                outputs.extend(pr.outputs.clone());
                outputs_fn = pr.outputs_fn.clone();
                parent_kwargs = pr.kwargs.clone();
                parent_implementations.push(pr.implementation.clone());
                parent_implementations.extend(pr.parent_implementations.iter().cloned());
            }
        }
        if let Some(init) = kw.get("initializer") {
            if !matches!(init, Value::None) {
                if !matches!(init, Value::UserFunction(_) | Value::BuiltinFunction(_)) {
                    return Err(herr(
                        ctx,
                        type_mismatch("initializer", init, "function or NoneType", "rule"),
                    ));
                }
                initializers.push(init.clone());
                own_initializer = true;
            }
        }
        let mut rest_kwargs = kw.clone();
        rest_kwargs.remove("implementation");
        for list_key in ["toolchains", "fragments", "provides", "exec_compatible_with", "subrules"] {
            if let Some(pv) = parent_kwargs.get(list_key) {
                let mut merged =
                    zel_starlark::eval::builtins::value_to_sequence(pv).unwrap_or_default();
                if let Some(cv) = rest_kwargs.get(list_key) {
                    merged.extend(
                        zel_starlark::eval::builtins::value_to_sequence(cv).unwrap_or_default(),
                    );
                }
                rest_kwargs.insert(list_key.to_string(), mk_list(merged));
            }
        }
        if let Some(Value::Dict(pd)) = parent_kwargs.get("exec_groups") {
            let mut merged = pd.lock().unwrap().items();
            if let Some(Value::Dict(cd)) = rest_kwargs.get("exec_groups") {
                for (gk, gv) in cd.lock().unwrap().items() {
                    merged.retain(|(ek, _)| ek != &gk);
                    merged.push((gk, gv));
                }
            }
            rest_kwargs.insert("exec_groups".to_string(), mk_dict(merged));
        }
        {
            let mapping = self.cfg.lookup.resolver.mapping(owner.repository());
            let cctx = crate::attr::ConvertCtx {
                pkg: owner,
                mapping: &mapping,
                rule_class: "rule",
            };
            let conv_str = |s: &str| -> Result<Label, String> {
                if s.starts_with("//") && !owner.repository().is_main() && mapping.get("").is_main() {
                    let pkg_body = s.trim_start_matches("//");
                    let (p, n) = match pkg_body.split_once(':') {
                        Some((p, n)) => (p, n),
                        None => (pkg_body, pkg_body.rsplit('/').next().unwrap_or("")),
                    };
                    if p == "conditions" || p == "visibility" {
                        crate::attr::convert_label(s, &cctx)
                    } else {
                        let pid = PackageIdentifier::create(
                            owner.repository().clone(),
                            zel_vfs::PathFragment::create(p),
                        )
                        .map_err(|e| e.to_string())?;
                        Label::create(pid, n).map_err(|e| e.to_string())
                    }
                } else {
                    crate::attr::convert_label(s, &cctx)
                }
            };
            let conv = |v: &Value| -> Value {
                match v {
                    Value::String(s) if s.starts_with('@') || s.starts_with("//") || s.starts_with(':') => {
                        conv_str(s).map(Value::Label).unwrap_or_else(|_| v.clone())
                    }
                    Value::Struct(st)
                        if st.fields.contains_key("toolchain_type")
                            || st.fields.contains_key("_toolchain_type") =>
                    {
                        let mut f = st.fields.clone();
                        for fnm in ["toolchain_type", "name"] {
                            if let Some(Value::String(n)) = f.get(fnm).cloned() {
                                if let Ok(l) = conv_str(&n) {
                                    f.insert(fnm, Value::Label(l));
                                }
                            }
                        }
                        Value::Struct(Arc::new(zel_starlark::StructValue::from_compact(f)))
                    }
                    o => o.clone(),
                }
            };
            for key in ["toolchains", "exec_compatible_with"] {
                if let Some(v) = rest_kwargs.get(key).cloned() {
                    if let Ok(items) = zel_starlark::eval::builtins::value_to_sequence(&v) {
                        let out: Vec<Value> = items.iter().map(&conv).collect();
                        rest_kwargs.insert(
                            key.to_string(),
                            Value::List(Arc::new(Mutex::new(zel_starlark::StarlarkList::new(out)))),
                        );
                    }
                }
            }
            if let Some(eg_raw) = rest_kwargs.get("exec_groups").cloned() {
                match eg_raw {
                    Value::None => {
                        rest_kwargs.remove("exec_groups");
                    }
                    Value::Dict(d) => {
                        let items = d.lock().unwrap().items();
                        let mut new_entries = Vec::with_capacity(items.len());
                        for (gk, gv) in items {
                            let Value::String(group_name) = &gk else {
                                return Err(herr(
                                    ctx,
                                    format!("at key of dict: got {}, want string", gk.type_name()),
                                ));
                            };
                            if !is_valid_exec_group_name(group_name) {
                                return Err(herr(
                                    ctx,
                                    format!("Exec group name '{group_name}' is not a valid name."),
                                ));
                            }
                            if let Value::Struct(gs) = &gv {
                                let mut gf = gs.fields.clone();
                                for key in ["toolchains", "exec_compatible_with"] {
                                    if let Some(v) = gf.get(key).cloned() {
                                        if let Ok(seq) = zel_starlark::eval::builtins::value_to_sequence(&v) {
                                            let out: Vec<Value> = seq.iter().map(&conv).collect();
                                            gf.insert(key.to_string(), mk_list(out));
                                        }
                                    }
                                }
                                new_entries.push((gk, Value::Struct(Arc::new(zel_starlark::StructValue::from_compact(gf)))));
                            } else {
                                new_entries.push((gk, gv));
                            }
                        }
                        rest_kwargs.insert("exec_groups".to_string(), mk_dict(new_entries));
                    }
                    other => {
                        return Err(herr(
                            ctx,
                            type_mismatch("exec_groups", &other, "dict or NoneType", "rule"),
                        ));
                    }
                }
            }
        }
        let test = own_test || parent_test;
        if test {
            let mut entries = match rest_kwargs.get("exec_groups") {
                Some(Value::Dict(d)) => d.lock().unwrap().items(),
                _ => Vec::new(),
            };
            if !entries.iter().any(|(k, _)| k.as_str() == Some("test")) {
                entries.push((Value::String("test".to_string()), default_test_runner_exec_group()));
                rest_kwargs.insert("exec_groups".to_string(), mk_dict(entries));
            }
        }
        let executable = own_exec || parent_exec || test;
        let mut attrs = parent_attrs;
        let mut dormant_attrs: Vec<String> = Vec::new();
        if let Some(a) = kw.get("attrs") {
            let Value::Dict(d) = a else {
                return Err(herr(ctx, type_mismatch("attrs", a, "dict", "rule")));
            };
            for (k, v) in d.lock().unwrap().items() {
                let Value::String(k) = k else {
                    return Err(herr(ctx, "attrs keys must be strings"));
                };
                if let Ok(s) = resolve_attr_struct(&v) {
                    if s.fields.contains_key("configurable") {
                        return Err(herr(
                            ctx,
                            format!(
                                "attribute '{k}' has the 'configurable' argument set, which is not allowed in rule definitions"
                            ),
                        ));
                    }
                }
                let mut parsed = self.attr_from_value(&k, &v, owner).map_err(|e| herr(ctx, e))?;
                if let Some(s) = resolve_attr_struct(&v)
                    .ok()
                    .filter(|_| self.cfg.experimental_dormant_deps)
                {
                    let materializing = s
                        .fields
                        .get("materializer")
                        .is_some_and(|m| !matches!(m, Value::None));
                    if materializing && !k.starts_with('_') {
                        return Err(herr(ctx, format!("When an attribute value is a function, the attribute must be private (i.e. start with '_'). Found '{k}'")));
                    }
                    let is_dependency = !parsed.dormant
                        && matches!(
                            parsed.ty,
                            AttrType::Label
                                | AttrType::LabelList
                                | AttrType::LabelKeyedStringDict
                                | AttrType::StringKeyedLabelDict
                                | AttrType::LabelListDict
                        );
                    if dependency_resolution_rule && materializing {
                        return Err(herr(
                            ctx,
                            format!("attribute '{k}' has a materializer which is not allowed on rules for dependency resolution"),
                        ));
                    }
                    if dependency_resolution_rule && is_dependency {
                        if matches!(s.fields.get("for_dependency_resolution"), Some(Value::Bool(false))) {
                            return Err(herr(
                                ctx,
                                format!("attribute '{k}' is explicitly marked as not for dependency resolution, which is disallowed on rules for dependency resolution"),
                            ));
                        }
                        // `nonconfigurable("On a rule used in dependency resolution")`.
                        parsed.configurable = false;
                        parsed.for_dependency_resolution = true;
                    }
                }
                if parsed.dormant {
                    dormant_attrs.push(k.clone());
                }
                if matches!(parsed.computed_default, Some(Value::UserFunction(_))) {
                    if !matches!(parsed.ty, AttrType::Label | AttrType::LabelList) {
                        return Err(herr(ctx, format!("function defaults are not allowed for attribute type '{}'", parsed.ty.name())));
                    }
                    if !k.starts_with('_') {
                        return Err(herr(ctx, format!("When an attribute value is a function, the attribute must be private (i.e. start with '_'). Found '{k}'")));
                    }
                }
                if parsed.late_bound.is_some() && !k.starts_with('_') {
                    return Err(herr(ctx, format!("When an attribute value is a function, the attribute must be private (i.e. start with '_'). Found '{k}'")));
                }
                if let Some(pos) = attrs.iter().position(|existing| existing.name == k) {
                    attrs[pos] = parsed;
                } else {
                    attrs.push(parsed);
                }
            }
        }
        if dependency_resolution_rule {
            let nonempty = |k: &str| {
                rest_kwargs.get(k).is_some_and(|v| {
                    zel_starlark::eval::builtins::value_to_sequence(v).is_ok_and(|l| !l.is_empty())
                })
            };
            if nonempty("subrules") {
                return Err(herr(
                    ctx,
                    "Rules that can be required for materializers cannot have subrules",
                ));
            }
            // The user-declared groups: `rest_kwargs` also holds the implicit default `test` group.
            let group_toolchains = match kw.get("exec_groups") {
                Some(Value::Dict(d)) => d.lock().unwrap().items().iter().any(|(_, g)| {
                    matches!(g, Value::Struct(st) if st.fields.get("toolchains").is_some_and(|t| {
                        zel_starlark::eval::builtins::value_to_sequence(t).is_ok_and(|l| !l.is_empty())
                    }))
                }),
                _ => false,
            };
            if nonempty("toolchains") || group_toolchains {
                return Err(herr(
                    ctx,
                    "Rules that can be required for materializers cannot depend on toolchains",
                ));
            }
            if attrs.iter().any(|a| !a.aspects.is_empty()) {
                return Err(herr(
                    ctx,
                    "Rules that can be required for materializes cannot propagate aspects",
                ));
            }
        }
        if self.cfg.experimental_dormant_deps
            && !dormant_attrs.is_empty()
            && !dependency_resolution_rule
            && !is_materializer_rule
        {
            return Err(herr(
                ctx,
                format!(
                    "Has dormant attributes ({}) but is not marked as allowed in materializers",
                    dormant_attrs
                        .iter()
                        .map(|n| format!("'{n}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
        if let Some(o) = kw.get("outputs") {
            match o {
                Value::None => {}
                Value::Dict(d) => {
                    outputs.clear();
                    for (k, v) in d.lock().unwrap().items() {
                        match (k, v) {
                            (Value::String(k), Value::String(v)) => outputs.push((k, v)),
                            _ => return Err(herr(ctx, "outputs must be a dict of strings")),
                        }
                    }
                }
                cb @ Value::UserFunction(_) => {
                    outputs_fn = Some(cb.clone());
                }
                other => return Err(herr(ctx, type_mismatch("outputs", other, "dict or function", "rule"))),
            }
        }
        if attrs.len() > 200 {
            return Err(herr(
                ctx,
                format!(
                    "rule() may not declare more than 200 attributes (got {})",
                    attrs.len()
                ),
            ));
        }
        // `StarlarkRuleClassFunctions.checkAndAddAllowlistIfNecessary` for the function-based
        // transition allowlist: validate a declared `_allowlist_function_transition` attribute and
        // reject it when the rule uses no Starlark-defined transition.
        let has_starlark_transition = {
            let has_starlark_transition = kw
                .get("cfg")
                .into_iter()
                .chain(parent_kwargs.get("cfg"))
                .any(is_starlark_defined_transition)
                || attrs
                    .iter()
                    .filter_map(|a| a.cfg_transition.as_ref())
                    .any(is_starlark_defined_transition);
            if let Some(a) = attrs.iter().find(|a| a.name == FUNCTION_TRANSITION_ALLOWLIST_ATTR) {
                if !matches!(a.ty, AttrType::Label) {
                    return Err(herr(
                        ctx,
                        format!("{FUNCTION_TRANSITION_ALLOWLIST_ATTR} attribute must be a label type"),
                    ));
                }
                let Some(AttrValue::Label(Some(default_label))) = &a.default else {
                    return Err(herr(
                        ctx,
                        format!(
                            "{FUNCTION_TRANSITION_ALLOWLIST_ATTR} attribute must have a default value"
                        ),
                    ));
                };
                let expected = "tools/allowlists/function_transition_allowlist";
                if default_label.package_identifier().package_fragment().to_string() != expected
                    || default_label.name() != "function_transition_allowlist"
                {
                    return Err(herr(
                        ctx,
                        format!(
                            "{FUNCTION_TRANSITION_ALLOWLIST_ATTR} attribute ({}) does not have the expected value //{expected}:function_transition_allowlist",
                            default_label.canonical_form()
                        ),
                    ));
                }
                if !has_starlark_transition {
                    return Err(herr(
                        ctx,
                        "Unused function-based split transition allowlist: rule()",
                    ));
                }
            }
            has_starlark_transition
        };
        let build_setting = kw.get("build_setting").map(|v| !matches!(v, Value::None)).unwrap_or(false);
        let mut build_setting_flag = false;
        if build_setting {
            let (bs_ty, bs_flag) = match kw.get("build_setting") {
                Some(Value::Struct(s)) => {
                    let t = match s.fields.get("_build_setting") {
                        Some(Value::String(t)) => t.clone(),
                        _ => "string".to_string(),
                    };
                    let fl = matches!(s.fields.get("flag"), Some(Value::Bool(true)));
                    (t, fl)
                }
                _ => ("string".to_string(), false),
            };
            build_setting_flag = bs_flag;
            let ty = match bs_ty.as_str() {
                "int" => AttrType::Int,
                "bool" => AttrType::Bool,
                "string_list" | "string_set" => AttrType::StringList,
                "label" => AttrType::Label,
                _ => AttrType::String,
            };
            for builtin_attr in ["build_setting_default", "help"] {
                if attrs.iter().any(|a: &Attribute| a.name == builtin_attr) {
                    return Err(herr(
                        ctx,
                        format!(
                            "rule(): Attribute '{builtin_attr}': There is already a built-in attribute '{builtin_attr}' which cannot be overridden."
                        ),
                    ));
                }
            }
            let mut bsd = Attribute::new("build_setting_default", ty)
                .mandatory()
                .nonconfigurable();
            if bs_ty == "string_set" {
                bsd.order_independent = true;
                bsd.proto_type = Some("DISTRIBUTION_SET");
            }
            attrs.push(bsd);
            // Build settings implicitly get a `help` string attribute.
            attrs.push(Attribute::new("help", AttrType::String).nonconfigurable());
        }
        let can_extend = !build_setting && !analysis_test && !skylark_testable && !output_to_genfiles;
        let extendable = match raw_extendable {
            // `RuleClass.Builder.build`: a Starlark rule that can be extended at all (no
            // build_setting, analysis_test, `_skylark_testable` or genfiles output) is
            // extendable by default, subject to the default allowlist.
            None => can_extend,
            Some(true) => {
                if !can_extend {
                    return Err(herr(
                        ctx,
                        "This rule cannot be made extendable (build_setting, analysis_test, _skylark_testable, and output_to_genfiles rules cannot be extended)",
                    ));
                }
                true
            }
            Some(false) => false,
        };
        let mut definition_stack = Vec::new();
        if ctx.thread.frames.is_empty() {
            definition_stack.push((fmt_loc(&ctx.last_call_loc), "<toplevel>".to_string()));
        } else {
            definition_stack.push((ctx.thread.frames[0].location.to_string(), "<toplevel>".to_string()));
            for i in 1..ctx.thread.frames.len() {
                definition_stack.push((ctx.thread.frames[i].location.to_string(), ctx.thread.frames[i - 1].function_name.clone()));
            }
            let last_func = ctx.thread.frames.last().unwrap().function_name.clone();
            definition_stack.push((fmt_loc(&ctx.last_call_loc), last_func));
        }
        let mut reg = self.caches.registry.lock().unwrap();
        if own_initializer {
            initializer_owners.push(reg.rules.len());
        }
        reg.rules.push(RuleDef {
            name: None,
            explicit_name,
            attrs,
            executable,
            test,
            outputs,
            outputs_fn,
            build_setting,
            build_setting_flag,
            extendable,
            initializers,
            initializer_owners,
            class: None,
            implementation,
            parent_implementations,
            kwargs: rest_kwargs,
            definition_stack,
            has_starlark_transition,
        });
        Ok(Value::Host("rule".to_string(), (reg.rules.len() - 1).to_string()))
    }

    fn call_starlark_rule(
        &self,
        ctx: &mut EvalContext,
        state: Option<&Arc<Mutex<PackageState>>>,
        mut pos: Vec<Value>,
        mut kw: BTreeMap<String, Value>,
    ) -> HostResult {
        let Some(Value::Host(_, id)) = pos.first().cloned() else {
            return Err(herr(ctx, "internal error: rule call without receiver"));
        };
        pos.remove(0);
        let idx: usize = id.parse().unwrap_or(usize::MAX);
        let (class, initializers, mut initializer_labels) = {
            let reg = self.caches.registry.lock().unwrap();
            match reg.rules.get(idx) {
                Some(r) => {
                    // The definition label of the rule that declared each initializer.
                    let labels: Vec<Option<String>> = r
                        .initializer_owners
                        .iter()
                        .map(|o| {
                            reg.rules
                                .get(*o)
                                .and_then(|d| d.class.as_ref())
                                .and_then(|c| c.starlark.as_ref())
                                .map(|s| s.defined_in.clone())
                        })
                        .collect();
                    (r.class.clone(), r.initializers.clone(), labels)
                }
                None => (None, Vec::new(), Vec::new()),
            }
        };
        let Some(rc) = class else {
            return Err(herr(
                ctx,
                "Invalid rule class hasn't been exported by a bzl file",
            ));
        };
        let Some(st) = state else {
            return Err(herr(
                ctx,
                format!(
                    "{}() can only be used while evaluating a BUILD file (and macros called from it)",
                    rc.name
                ),
            ));
        };
        if rc.is_test && !rc.name.ends_with("_test") {
            return Err(herr(
                ctx,
                format!(
                    "Invalid rule class name '{}', test rule class names must end with '_test'",
                    rc.name
                ),
            ));
        }
        let mut initializer_private: BTreeSet<String> = BTreeSet::new();
        // Private keys the caller supplied itself stay rejected even if an initializer echoes them.
        let caller_private: BTreeSet<String> =
            kw.keys().filter(|k| k.starts_with('_')).cloned().collect();
        if !initializers.is_empty() && pos.is_empty() {
            let attr_zero_default = |attr: &Attribute| -> Value {
                if let Some(d) = &attr.default {
                    return d.to_value();
                }
                match attr.ty {
                    AttrType::LabelList
                    | AttrType::StringList
                    | AttrType::IntList
                    | AttrType::OutputList => mk_list(Vec::new()),
                    AttrType::StringDict
                    | AttrType::StringListDict
                    | AttrType::LabelListDict
                    | AttrType::LabelKeyedStringDict
                    | AttrType::StringKeyedLabelDict => mk_dict(Vec::new()),
                    AttrType::String => Value::String(String::new()),
                    AttrType::Int => Value::Int(0.into()),
                    AttrType::Bool => Value::Bool(false),
                    AttrType::Tristate => Value::Int((-1).into()),
                    AttrType::Label | AttrType::Output => Value::None,
                }
            };
            initializer_labels.resize(initializers.len(), None);
            for (init_fn, init_label) in initializers.into_iter().zip(initializer_labels).rev() {
                let required_params: Vec<String> = match &init_fn {
                    Value::UserFunction(uf) => uf
                        .params
                        .iter()
                        .filter(|p| !p.is_args && !p.is_kwargs && p.default.is_none())
                        .map(|p| p.name.clone())
                        .collect(),
                    _ => Vec::new(),
                };
                let mut init_kw = BTreeMap::new();
                for (k, v) in &kw {
                    if !matches!(v, Value::None) {
                        init_kw.insert(k.clone(), v.clone());
                    }
                }
                for req in &required_params {
                    if !init_kw.contains_key(req) {
                        if let Some(attr) = rc.attrs.get(req) {
                            init_kw.insert(req.clone(), attr_zero_default(attr));
                        }
                    }
                }
                let res = ctx.call_value(init_fn, Vec::new(), init_kw)?;
                match res {
                    Value::None => {}
                    Value::Dict(d) => {
                        for (rk, rv) in d.lock().unwrap().items() {
                            let Value::String(rk) = rk else {
                                return Err(herr(ctx, "initializer return dict keys must be strings"));
                            };
                            if rk.starts_with('_') && !caller_private.contains(&rk) {
                                // `BuiltinRestriction.failIfLabelOutsideAllowlist(definitionLabel,
                                // ALLOWLIST_RULE_EXTENSION_API_EXPERIMENTAL)`.
                                if let Some(defined_in) = init_label.as_deref() {
                                    if !initializer_private_keys_allowed(defined_in) {
                                        return Err(herr(
                                            ctx,
                                            format!("file '{defined_in}' cannot use private API"),
                                        ));
                                    }
                                }
                                initializer_private.insert(rk.clone());
                            }
                            if matches!(rv, Value::None) {
                                kw.remove(&rk);
                            } else {
                                kw.insert(rk, rv);
                            }
                        }
                    }
                    other => {
                        return Err(herr(
                            ctx,
                            format!(
                                "got {} for 'initializer return value', want dict or NoneType",
                                other.type_name()
                            ),
                        ))
                    }
                }
            }
        }
        self.instantiate_rule_with_private(ctx, st, &rc, &pos, kw, &initializer_private)
    }

    fn define_macro(
        &self,
        ctx: &mut EvalContext,
        owner: &PackageIdentifier,
        pos: Vec<Value>,
        kw: BTreeMap<String, Value>,
    ) -> HostResult {
        if !pos.is_empty() {
            return Err(herr(ctx, "macro() accepts no positional arguments"));
        }
        check_kwargs(
            "macro",
            &kw,
            &["implementation", "attrs", "inherit_attrs", "finalizer", "doc"],
        )
        .map_err(|e| herr(ctx, e))?;
        let imp = kw
            .get("implementation")
            .cloned()
            .ok_or_else(|| herr(ctx, "macro() missing 1 required named argument: implementation"))?;
        let Value::UserFunction(imp_fn) = &imp else {
            return Err(herr(ctx, type_mismatch("implementation", &imp, "function", "macro")));
        };
        let finalizer = match kw.get("finalizer") {
            None | Some(Value::None) => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => return Err(herr(ctx, type_mismatch("finalizer", other, "bool", "macro"))),
        };
        let mut attrs = vec![
            Attribute::new("name", AttrType::String).mandatory().nonconfigurable(),
            Attribute::new("visibility", AttrType::LabelList).nonconfigurable(),
        ];
        if let Some(ia) = kw.get("inherit_attrs") {
            if !matches!(ia, Value::None) {
                if !imp_fn.params.iter().any(|p| p.is_kwargs) {
                    return Err(herr(
                        ctx,
                        "If inherit_attrs is set, implementation function must accept **kwargs",
                    ));
                }
                let copy_inherited = |src_attrs: &[Attribute], dst: &mut Vec<Attribute>| {
                    for a in src_attrs {
                        if a.name != "name"
                            && a.name != "visibility"
                            && !a.name.starts_with('_')
                            && !a.name.starts_with('$')
                            && !a.name.starts_with(':')
                            && !a.name.starts_with("generator_")
                        {
                            let mut c = a.clone();
                            c.mandatory = false;
                            c.default = None;
                            c.inherited = true;
                            dst.retain(|x| x.name != c.name);
                            dst.push(c);
                        }
                    }
                };
                match ia {
                    Value::String(s) if s == "common" => {
                        let base = crate::rule_class::starlark_rule_class(
                            "_common",
                            Vec::new(),
                            false,
                            false,
                            Vec::new(),
                            false,
                        );
                        let ordered: Vec<Attribute> = base
                            .attr_order
                            .iter()
                            .filter_map(|n| base.attrs.get(n).cloned())
                            .collect();
                        copy_inherited(&ordered, &mut attrs);
                    }
                    Value::BuiltinFunction(bf) if bf.starts_with("host:rule.") => {
                        let rn = &bf["host:rule.".len()..];
                        let Some(rc) = self.rule_classes.get(rn) else {
                            return Err(herr(ctx, format!("unknown rule class '{rn}' in inherit_attrs")));
                        };
                        let ordered: Vec<Attribute> = rc
                            .attr_order
                            .iter()
                            .filter_map(|n| rc.attrs.get(n).cloned())
                            .collect();
                        copy_inherited(&ordered, &mut attrs);
                    }
                    Value::RuleCallable { rule_class, .. } => {
                        let Some(rc) = self.rule_classes.get(rule_class) else {
                            return Err(herr(
                                ctx,
                                format!("unknown native rule '{rule_class}' in inherit_attrs"),
                            ));
                        };
                        let ordered: Vec<Attribute> = rc
                            .attr_order
                            .iter()
                            .filter_map(|n| rc.attrs.get(n).cloned())
                            .collect();
                        copy_inherited(&ordered, &mut attrs);
                    }
                    Value::Host(k, id) if k == "rule" => {
                        let reg = self.caches.registry.lock().unwrap();
                        if let Ok(idx) = id.parse::<usize>() {
                            if let Some(r) = reg.rules.get(idx) {
                                let rc = r.class.clone().unwrap_or_else(|| {
                                    Arc::new(crate::rule_class::starlark_rule_class(
                                        r.name.as_deref().unwrap_or("_"),
                                        r.attrs.clone(),
                                        r.executable,
                                        r.test,
                                        vec![],
                                        r.build_setting,
                                    ))
                                });
                                let ordered: Vec<Attribute> = rc
                                    .attr_order
                                    .iter()
                                    .filter_map(|n| rc.attrs.get(n).cloned())
                                    .collect();
                                copy_inherited(&ordered, &mut attrs);
                            }
                        }
                    }
                    Value::Host(k, id) if k == "macro" => {
                        let reg = self.caches.registry.lock().unwrap();
                        if let Ok(idx) = id.parse::<usize>() {
                            if let Some(m) = reg.macros.get(idx) {
                                copy_inherited(&m.attrs, &mut attrs);
                            }
                        }
                    }
                    other => {
                        return Err(herr(
                            ctx,
                            format!(
                                "Invalid 'inherit_attrs' value {}: want a rule, macro, or \"common\"",
                                other.repr()
                            ),
                        ))
                    }
                }
            }
        }
        if let Some(a) = kw.get("attrs") {
            let Value::Dict(d) = a else {
                return Err(herr(ctx, type_mismatch("attrs", a, "dict", "macro")));
            };
            for (k, v) in d.lock().unwrap().items() {
                let Value::String(k) = k else {
                    return Err(herr(ctx, "attrs keys must be strings"));
                };
                if k == "name" || k == "visibility" {
                    return Err(herr(
                        ctx,
                        format!("Cannot declare a macro attribute named '{k}'"),
                    ));
                }
                if matches!(v, Value::None) {
                    attrs.retain(|x| x.name != k);
                    continue;
                }
                let attr = self.attr_from_value(&k, &v, owner).map_err(|e| herr(ctx, e))?;
                attrs.retain(|x| x.name != k);
                attrs.push(attr);
            }
        }
        let mut reg = self.caches.registry.lock().unwrap();
        reg.macros.push(MacroDef {
            name: None,
            attrs,
            implementation: imp,
            finalizer,
            bzl_label: None,
            def_pkg: owner.clone(),
            def_location: {
                // `macro_name = macro(...)`: Bazel reports the start of the defining statement.
                let l = fmt_loc(&ctx.last_call_loc);
                match l.rsplitn(3, ':').collect::<Vec<_>>()[..] {
                    [_, line, file] => format!("{file}:{line}:1"),
                    _ => l,
                }
            },
        });
        Ok(Value::Host("macro".to_string(), (reg.macros.len() - 1).to_string()))
    }

    fn call_macro(
        self: &Arc<Self>,
        ctx: &mut EvalContext,
        state: Option<&Arc<Mutex<PackageState>>>,
        mut pos: Vec<Value>,
        kw: BTreeMap<String, Value>,
    ) -> HostResult {
        let Some(Value::Host(_, id)) = pos.first().cloned() else {
            return Err(herr(ctx, "internal error: macro call without receiver"));
        };
        pos.remove(0);
        let idx: usize = id.parse().unwrap_or(usize::MAX);
        let (mname, attrs, is_finalizer, definition_package) = {
            let reg = self.caches.registry.lock().unwrap();
            let Some(m) = reg.macros.get(idx) else {
                return Err(herr(ctx, "unknown macro"));
            };
            (m.name.clone(), m.attrs.clone(), m.finalizer, m.def_pkg.clone())
        };
        let Some(mname) = mname else {
            return Err(herr(ctx, "Invalid macro hasn't been exported by a bzl file"));
        };
        let Some(st) = state else {
            return Err(herr(
                ctx,
                "Cannot instantiate a macro when loading a .bzl file. Macros may only be instantiated while evaluating a BUILD file or another macro.",
            ));
        };
        if !pos.is_empty() {
            return Err(herr(ctx, format!("{mname}() accepts no positional arguments")));
        }
        let loc = fmt_loc(&ctx.last_call_loc);
        let (call_obj, is_top_level_call) = {
            let mut s = st.lock().unwrap();
            if is_finalizer && s.macro_stack.last().is_some_and(|(_, _, parent_fin)| !*parent_fin) {
                return Err(herr(
                    ctx,
                    "Cannot instantiate a rule finalizer within a non-finalizer symbolic macro",
                ));
            }
            let id_pkg = s.id.clone();
            let mapping = s.mapping.clone();
            let cctx = ConvertCtx {
                pkg: &id_pkg,
                mapping: &mapping,
                rule_class: &mname,
            };
            let fix =
                |m: String| m.replace(&format!("in '{mname}' rule"), &format!("in '{mname}' macro"));
            let by_name: BTreeMap<&str, &Attribute> =
                attrs.iter().map(|a| (a.name.as_str(), a)).collect();
            let mut values: BTreeMap<String, AttrValue> = BTreeMap::new();
            for (k, v) in &kw {
                if k.starts_with('_') {
                    return Err(herr(
                        ctx,
                        format!("cannot set non-public attribute '{k}' in '{mname}' macro"),
                    ));
                }
                let Some(a) = by_name.get(k.as_str()) else {
                    return Err(herr(ctx, format!("no such attribute '{k}' in '{mname}' macro")));
                };
                if matches!(v, Value::None) {
                    if a.mandatory {
                        return Err(herr(
                            ctx,
                            format!("missing value for mandatory attribute '{k}' in '{mname}' macro"),
                        ));
                    }
                    continue;
                }
                let mut conv = convert_value(v, a, &cctx).map_err(|e| herr(ctx, fix(e)))?;
                if k == "visibility" {
                    if let AttrValue::LabelList(ref l) = conv {
                        let simplified = crate::pkg_spec::validate_and_simplify_visibility(l)
                            .map_err(|e| herr(ctx, e))?;
                        conv = AttrValue::LabelList(simplified);
                    }
                }
                values.insert(k.clone(), conv);
            }
            for a in &attrs {
                if a.mandatory && !values.contains_key(&a.name) {
                    return Err(herr(
                        ctx,
                        format!(
                            "missing value for mandatory attribute '{}' in '{mname}' macro",
                            a.name
                        ),
                    ));
                }
            }
            let AttrValue::Str(inst_name) = values.get("name").cloned().unwrap() else {
                unreachable!()
            };
            Label::create(id_pkg.clone(), &inst_name).map_err(|e| herr(ctx, e.to_string()))?;
            if let Some((_, anc_name, _, _)) = s
                .active_macro_ids
                .iter()
                .rev()
                .find(|(active_id, _, _, _)| *active_id == idx)
            {
                let is_direct = s.active_macro_ids.last().map(|x| x.0) == Some(idx);
                let kind_phrase = if is_direct {
                    "a direct"
                } else {
                    "an indirect"
                };
                let mut tb = format!(
                    "macro '{inst_name}' is {kind_phrase} recursive call of '{anc_name}'. Macro instantiation traceback (most recent call last):"
                );
                for (_, f_inst, f_pkg, f_type) in &s.active_macro_ids {
                    let _ = write!(tb,
                        "\n\tPackage {}, macro '{f_inst}' of type {f_type}",
                        Self::fmt_pkg_display(f_pkg)
                    );
                }
                return Err(herr(ctx, tb));
            }
            if let Some(prev) = s.macro_names.get(&inst_name).cloned() {
                // One main submacro whose name equals its parent macro's name is allowed when no
                // sibling submacro of that name has been declared yet (`TargetRecorder.java`).
                let is_parent_name = s
                    .macro_stack
                    .last()
                    .map(|(parent_name, _, _)| *parent_name == inst_name)
                    .unwrap_or(false);
                let allowed_main_submacro = is_parent_name
                    && s.macro_frames
                        .last_mut()
                        .map(|(_, _, _, main_sub_defined)| {
                            if !*main_sub_defined {
                                *main_sub_defined = true;
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false);
                if !allowed_main_submacro {
                    return Err(herr(
                        ctx,
                        format!(
                            "macro '{inst_name}' conflicts with an existing macro (and was not created by it), defined at {prev}"
                        ),
                    ));
                }
            } else if s.targets.contains_key(&inst_name) {
                return Err(herr(
                    ctx,
                    format!("macro '{inst_name}' conflicts with an existing target."),
                ));
            }
            if let Some((parent_name, _, _)) = s.macro_stack.last() {
                if !name_within_macro_namespace(&inst_name, parent_name) {
                    return Err(herr(
                        ctx,
                        format!(
                            "macro '{parent_name}' cannot declare submacro named '{inst_name}'. Macro names must match the parent macro's name or be '<parent>_<suffix>', '<parent>-<suffix>', or '<parent>.<suffix>'."
                        ),
                    ));
                }
            }
            if s.macro_stack.is_empty() && s.lazy_target.is_none() {
                for (k, v) in &values {
                    if k == "visibility"
                        || k == "compatible_with"
                        || k == "restricted_to"
                        || k == "package_metadata"
                    {
                        continue;
                    }
                    for l in v.labels() {
                        s.top_level_macro_labels.push((l, loc.clone()));
                    }
                }
            }
            for a in &attrs {
                if !values.contains_key(&a.name) {
                    if a.name == "visibility" {
                        let dv = s.args.default_visibility.clone();
                        values.insert(
                            a.name.clone(),
                            dv.map(AttrValue::LabelList)
                                .unwrap_or_else(|| a.default_value()),
                        );
                    } else if let Some(def) = &a.default {
                        values.insert(a.name.clone(), def.clone());
                    } else if !a.mandatory
                        && !a.inherited
                        && matches!(
                            a.ty,
                            AttrType::LabelList
                                | AttrType::StringList
                                | AttrType::IntList
                                | AttrType::StringDict
                                | AttrType::StringListDict
                                | AttrType::LabelListDict
                                | AttrType::LabelKeyedStringDict
                                | AttrType::StringKeyedLabelDict
                                | AttrType::OutputList
                        )
                    {
                        // An omitted list or dict attribute declared in `attrs` reaches the
                        // implementation as an empty collection, not `None`. Inherited
                        // attributes stay `None` so they do not override the wrapped rule's
                        // defaults.
                        values.insert(a.name.clone(), a.default_value());
                    }
                }
            }
            fn delegation_labels(value: &AttrValue) -> Vec<Label> {
                match value {
                    AttrValue::Select(parts) => parts
                        .iter()
                        .flat_map(|part| match part {
                            crate::attr::SelectPart::Plain(value) => delegation_labels(value),
                            crate::attr::SelectPart::Select { entries, .. } => entries
                                .iter()
                                .flat_map(|(_, value)| delegation_labels(value))
                                .collect(),
                        })
                        .collect(),
                    _ => value.labels(),
                }
            }
            let delegated_labels = attrs
                .iter()
                .filter(|a| {
                    !a.name.starts_with('_')
                        && !matches!(a.name.as_str(), "visibility" | "compatible_with" | "restricted_to" | "package_metadata")
                        && matches!(a.ty, AttrType::Label | AttrType::LabelList | AttrType::LabelListDict | AttrType::LabelKeyedStringDict | AttrType::StringKeyedLabelDict)
                })
                .filter_map(|a| values.get(&a.name))
                .flat_map(delegation_labels)
                .collect();
            let mut visibility_chain = s.macro_visibility_chain.clone();
            visibility_chain.push(crate::MacroVisibilityContext {
                definition_package,
                delegated_labels,
                is_finalizer,
            });
            // `MacroClass.instantiateAndAddMacro`: the macro's `visibility` is what was passed (else the
            // package default, or private inside another macro) concatenated with the instantiation
            // site's package (`RuleVisibility.concatWithPackage`).
            {
                let public = Label::parse_canonical("//visibility:public").unwrap();
                let private = Label::parse_canonical("//visibility:private").unwrap();
                let parent_macro = s.macro_stack.last().cloned();
                let parsed: Vec<Label> = match kw.get("visibility") {
                    Some(v) if !matches!(v, Value::None) => match values.get("visibility") {
                        Some(AttrValue::LabelList(l)) => l.clone(),
                        _ => Vec::new(),
                    },
                    _ => match (&parent_macro, &s.args.default_visibility) {
                        (None, Some(d)) => d.clone(),
                        _ => vec![private.clone()],
                    },
                };
                let loc_pkg = match &parent_macro {
                    None => id_pkg.clone(),
                    Some((_, def_pkg, _)) => def_pkg.clone(),
                };
                let site = Label::create(loc_pkg, "__pkg__").unwrap();
                let mut out: Vec<Label> = if parsed.contains(&public) {
                    vec![public]
                } else {
                    let mut o: Vec<Label> =
                        parsed.iter().filter(|l| **l != private).cloned().collect();
                    if !o.contains(&site) {
                        o.push(site);
                    }
                    o
                };
                out.dedup();
                if values.contains_key("visibility") || attrs.iter().any(|a| a.name == "visibility") {
                    values.insert("visibility".to_string(), AttrValue::LabelList(out));
                }
            }
            values.remove("name");
            let parent = s.macro_stack.last().map(|(n, _, _)| n.clone());
            // A symbolic macro instantiated from a legacy macro is located at the legacy macro's
            // call in the BUILD file (the outermost frame), not at the call inside its `.bzl`.
            let location = if s.macro_stack.is_empty() {
                // Frames without a location (such as a BUILD comprehension) are skipped.
                ctx.thread
                    .frames
                    .iter()
                    .map(|f| f.location.to_string())
                    .find(|l| !l.is_empty())
                    .unwrap_or(loc)
            } else {
                loc
            };
            s.macro_names.insert(inst_name.clone(), location.clone());
            let call = MacroCall {
                macro_id: idx,
                name: inst_name,
                values,
                parent,
                visibility_chain,
                location,
            };
            s.any_target_declared = true;
            let defer = is_finalizer && !s.in_finalizer_phase;
            let top = s.macro_stack.is_empty();
            if defer {
                s.finalizer_queue.push_back(call);
                return Ok(Value::None);
            }
            if top && s.lazy_target.is_some() {
                s.macro_queue.push_back(call);
                return Ok(Value::None);
            }
            (call, top)
        };
        if let Err(e) = self.invoke_macro_call(ctx, st, call_obj) {
            if is_top_level_call {
                let (eloc, msg) = split_location(&dedup_location(&e.0));
                st.lock().unwrap().error(eloc, msg);
                return Ok(Value::None);
            }
            return Err(e);
        }
        Ok(Value::None)
    }

    fn invoke_macro_call(
        self: &Arc<Self>,
        ctx: &mut EvalContext,
        st: &Arc<Mutex<PackageState>>,
        call: MacroCall,
    ) -> Result<(), StarlarkError> {
        let (imp, def_name, dloc, def_pkg, is_finalizer, macro_type_str, attr_names) = {
            let reg = self.caches.registry.lock().unwrap();
            let m = &reg.macros[call.macro_id];
            let sym = m.name.clone().unwrap_or_default();
            let mtype = match &m.bzl_label {
                Some(bl) => format!("{}%{sym}", Self::fmt_bzl_label(bl)),
                None => sym.clone(),
            };
            (
                m.implementation.clone(),
                sym,
                m.def_location.clone(),
                m.def_pkg.clone(),
                m.finalizer,
                mtype,
                m.attrs.iter().map(|a| a.name.clone()).collect::<Vec<_>>(),
            )
        };
        let previous_visibility_chain = {
            let mut s = st.lock().unwrap();
            let pkg_id = s.id.clone();
            s.macro_stack
                .push((call.name.clone(), def_pkg, is_finalizer));
            s.macro_frames
                .push((call.location.clone(), def_name.clone(), dloc, false));
            s.active_macro_ids
                .push((call.macro_id, call.name.clone(), pkg_id, macro_type_str));
            std::mem::replace(&mut s.macro_visibility_chain, call.visibility_chain.clone())
        };
        let mut kwargs: BTreeMap<String, Value> = BTreeMap::new();
        for k in &attr_names {
            kwargs.insert(k.clone(), Value::None);
        }
        kwargs.insert("name".into(), Value::String(call.name.clone()));
        for (k, v) in &call.values {
            kwargs.insert(k.clone(), to_macro_value(v));
        }
        let _ = (&call.parent, &def_name);
        let res = ctx.call_value(imp, Vec::new(), kwargs);
        {
            let mut s = st.lock().unwrap();
            s.macro_stack.pop();
            s.macro_frames.pop();
            s.active_macro_ids.pop();
            s.macro_visibility_chain = previous_visibility_chain;
        }
        match res {
            Ok(Value::None) => Ok(()),
            Ok(other) => Err(StarlarkError(format!(
                "{}: macro '{}' may not return a non-None value (got {})",
                call.location,
                call.name,
                other.repr()
            ))),
            Err(e) => Err(e),
        }
    }

    /// Snapshots non-finalizer rules and transitions the package into finalizer expansion.
    fn prepare_finalizer_phase(&self, st: &Arc<Mutex<PackageState>>) {
        let mut s = st.lock().unwrap();
        let mut snapshot = Vec::with_capacity(s.rule_order.len());
        for n in &s.rule_order {
            if let Some(v) = self.existing_rule_view(&s, n) {
                snapshot.push((n.clone(), v));
            }
        }
        s.finalizer_rule_snapshot = Some(snapshot);
        s.in_finalizer_phase = true;
        let finalizers = std::mem::take(&mut s.finalizer_queue);
        s.macro_queue.extend(finalizers);
    }

    /// Expands queued symbolic macros (FIFO, including deferred finalizers).
    fn run_macro_queue(
        self: &Arc<Self>,
        ctx: &mut EvalContext,
        st: &Arc<Mutex<PackageState>>,
    ) -> bool {
        let mut all_ok = true;
        loop {
            let call = {
                let mut s = st.lock().unwrap();
                match s.macro_queue.pop_front() {
                    Some(c) => c,
                    None => return all_ok,
                }
            };
            if let Err(e) = self.invoke_macro_call(ctx, st, call) {
                let (loc, msg) = split_location(&dedup_location(&e.0));
                st.lock().unwrap().error(loc, msg);
                all_ok = false;
            }
        }
    }

    fn run_macro_queue_for_target(
        self: &Arc<Self>,
        ctx: &mut EvalContext,
        st: &Arc<Mutex<PackageState>>,
        target_name: &str,
    ) -> bool {
        fn needs_full_expansion(state: &PackageState) -> bool {
            !state.finalizer_queue.is_empty()
                || !state.environment_groups.is_empty()
                || state.targets.values().any(
                    |target| matches!(target, Target::Rule(rule) if rule.rule_class == "test_suite"),
                )
        }

        fn add_references(
            state: &PackageState,
            target_name: &str,
            needed_names: &mut BTreeSet<String>,
        ) {
            let Some(Target::Rule(rule)) = state.targets.get(target_name) else {
                return;
            };
            for (attr_name, value) in &rule.extra.attr_values {
                let output = rule
                    .extra
                    .rule_class
                    .as_ref()
                    .and_then(|class| class.attr(attr_name))
                    .is_some_and(|attr| {
                        matches!(
                            attr.ty,
                            AttrType::Output | AttrType::OutputList
                        )
                    });
                if !output {
                    for label in value.labels() {
                        if label.package_identifier() == &state.id {
                            needed_names.insert(label.name().to_string());
                        }
                    }
                }
            }
            for cases in rule.extra.computed_defaults.values() {
                for (_, value) in cases {
                    for label in value.labels() {
                        if label.package_identifier() == &state.id {
                            needed_names.insert(label.name().to_string());
                        }
                    }
                }
            }
        }

        {
            let state = st.lock().unwrap();
            if needs_full_expansion(&state) {
                drop(state);
                return self.run_macro_queue(ctx, st);
            }
        }

        let mut needed_names = BTreeSet::from([target_name.to_string()]);
        {
            let state = st.lock().unwrap();
            add_references(&state, target_name, &mut needed_names);
        }

        let mut all_ok = true;
        loop {
            let calls = {
                let mut state = st.lock().unwrap();
                std::mem::take(&mut state.macro_queue)
            };
            if calls.is_empty() {
                return all_ok;
            }

            let mut pending = std::collections::VecDeque::new();
            let mut expanded = false;
            for call in calls {
                if !needed_names
                    .iter()
                    .any(|target| name_within_macro_namespace(target, &call.name))
                {
                    pending.push_back(call);
                    continue;
                }

                {
                    let mut state = st.lock().unwrap();
                    for (name, value) in &call.values {
                        if matches!(
                            name.as_str(),
                            "visibility" | "compatible_with" | "restricted_to" | "package_metadata"
                        ) {
                            continue;
                        }
                        for label in value.labels() {
                            if label.package_identifier() == &state.id {
                                needed_names.insert(label.name().to_string());
                            }
                            state
                                .top_level_macro_labels
                                .push((label, call.location.clone()));
                        }
                    }
                }

                let previous_targets: BTreeSet<String> = st
                    .lock()
                    .unwrap()
                    .targets
                    .keys()
                    .cloned()
                    .collect();
                if let Err(error) = self.invoke_macro_call(ctx, st, call) {
                    let (location, message) = split_location(&dedup_location(&error.0));
                    st.lock().unwrap().error(location, message);
                    all_ok = false;
                }
                {
                    let state = st.lock().unwrap();
                    let new_targets: Vec<String> = state
                        .targets
                        .keys()
                        .filter(|name| !previous_targets.contains(*name))
                        .cloned()
                        .collect();
                    for name in new_targets {
                        add_references(&state, &name, &mut needed_names);
                    }
                    if needs_full_expansion(&state) {
                        drop(state);
                        let mut state = st.lock().unwrap();
                        state.macro_queue = pending;
                        drop(state);
                        return all_ok && self.run_macro_queue(ctx, st);
                    }
                }
                expanded = true;
            }

            let mut state = st.lock().unwrap();
            state.macro_queue = pending;
            if !expanded {
                state.lazy_skipped_macros |= !state.macro_queue.is_empty();
                state.macro_queue.clear();
                return all_ok;
            }
        }
    }

    /// Final checks after all BUILD/macro code ran (`Package.Builder.beforeBuild`).
    fn finish_package(&self, st: &Arc<Mutex<PackageState>>, run_checks: bool) {
        let mut s = st.lock().unwrap();
        let id = s.id.clone();
        let default_vis = s.args.default_visibility.clone();
        // `test_suite`s with empty `tests` get `$implicit_tests`: the package's non-manual tests
        // matching the suite's tags (`TestSuiteImplicitTestsAccumulator`), sorted.
        if run_checks {
            let tests: Vec<(Label, Vec<String>)> = s
                .targets
                .values()
                .filter_map(|t| match t {
                    Target::Rule(r)
                        if r.extra
                            .rule_class
                            .as_ref()
                            .map(|rc| rc.is_test && rc.name != "test_suite")
                            .unwrap_or(false) =>
                    {
                        let tags = r.rule_tags();
                        if tags.iter().any(|t| t == "manual") {
                            return None;
                        }
                        Some((r.label.clone(), tags))
                    }
                    _ => None,
                })
                .collect();
            for t in s.targets.values_mut() {
                let Target::Rule(r) = t else { continue };
                let is_native_suite = r.rule_class == "test_suite"
                    && r.extra.rule_class.as_ref().map(|rc| !rc.is_starlark && rc.implicit.contains_key("$implicit_tests")).unwrap_or(false);
                if !is_native_suite {
                    continue;
                }
                let empty = match r.extra.attr_values.get("tests") {
                    None => true,
                    Some(v) => v.is_empty(),
                };
                if !empty {
                    continue;
                }
                let suite_tags = match r.extra.attr_values.get("tags") {
                    Some(AttrValue::StrList(l)) => l.clone(),
                    _ => Vec::new(),
                };
                let mut labels: Vec<Label> =
                    tests.iter().filter(|(_, tt)| test_matches_suite_tags(tt, &suite_tags)).map(|(l, _)| l.clone()).collect();
                labels.sort_by(java_label_cmp);
                r.extra.attr_values.insert("$implicit_tests".into(), AttrValue::LabelList(labels));
            }
        }
        // Collect in-package label references from non-symbolic-macro rules and top-level macro
        // explicit attributes (`Package.java` / `TargetRecorder.java`).
        let mut refs: Vec<(Label, String)> = Vec::new();
        for (target_name, t) in &s.targets {
            if let Target::Rule(r) = t {
                if s.lazy_target
                    .as_deref()
                    .is_some_and(|lazy_target| lazy_target != target_name)
                {
                    continue;
                }
                if r.extra.macro_instance.is_some() {
                    continue;
                }
                let rloc = r.extra.location.clone().unwrap_or_default();
                for (an, v) in &r.extra.attr_values {
                    let is_output = r
                        .extra
                        .rule_class
                        .as_ref()
                        .and_then(|rc| rc.attr(an))
                        .map(|a| matches!(a.ty, AttrType::Output | AttrType::OutputList))
                        .unwrap_or(false);
                    if is_output {
                        continue;
                    }
                    for l in v.labels() {
                        refs.push((l, rloc.clone()));
                    }
                }
                for cases in r.extra.computed_defaults.values() {
                    for (_, value) in cases {
                        for label in value.labels() {
                            refs.push((label, rloc.clone()));
                        }
                    }
                }
            }
        }
        refs.extend(s.top_level_macro_labels.iter().cloned());
        let mut reported: BTreeSet<String> = BTreeSet::new();
        for (l, rloc) in refs {
            if l.package_identifier() != &id {
                continue;
            }
            if s.targets.contains_key(l.name()) {
                continue;
            }
            if let Some(msg) = self.cfg.lookup.label_crossing_subpackage_error(&l) {
                if reported.insert(msg.clone()) {
                    s.error(Some(rloc), msg);
                }
                continue;
            }
            s.targets.insert(
                l.name().to_string(),
                Target::InputFile { label: l.clone() },
            );
            if self.cfg.semantics.incompatible_no_implicit_file_export {
                s.exported_files.insert(
                    l.name().to_string(),
                    vec![Label::parse_canonical("//visibility:private").unwrap()],
                );
            } else if let Some(dv) = &default_vis {
                s.exported_files
                    .entry(l.name().to_string())
                    .or_insert_with(|| dv.clone());
            }
        }
        // Validate environment_group member environments and `fulfills` cycles (`EnvironmentGroup.java`).
        let mut env_errors: Vec<(Option<String>, String)> = Vec::new();
        for (gname, (envs, _)) in &s.environment_groups {
            let gloc = s.target_locations.get(gname).cloned();
            let glabel = format!("{}:{}", id.canonical_form(), gname);
            let mut direct_fulfillers: BTreeMap<Label, Vec<Label>> = BTreeMap::new();
            for env_label in envs {
                if env_label.package_identifier() != &id {
                    env_errors.push((
                        gloc.clone(),
                        format!(
                            "{} is not in the same package as group {}",
                            env_label.canonical_form(),
                            glabel
                        ),
                    ));
                    continue;
                }
                match s.targets.get(env_label.name()) {
                    None => {
                        env_errors.push((
                            gloc.clone(),
                            format!("environment {} does not exist", env_label.canonical_form()),
                        ));
                    }
                    Some(Target::Rule(r)) if r.rule_class == "environment" => {
                        if let Some(AttrValue::LabelList(fulfills)) = r.extra.attr_values.get("fulfills") {
                            for fl in fulfills {
                                if fl.package_identifier() != &id {
                                    env_errors.push((
                                        gloc.clone(),
                                        format!(
                                            "in \"fulfills\" attribute of {}: environment {} does not exist",
                                            env_label.canonical_form(),
                                            fl.canonical_form()
                                        ),
                                    ));
                                    continue;
                                }
                                match s.targets.get(fl.name()) {
                                    None => {
                                        env_errors.push((
                                            gloc.clone(),
                                            format!(
                                                "in \"fulfills\" attribute of {}: environment {} does not exist",
                                                env_label.canonical_form(),
                                                fl.canonical_form()
                                            ),
                                        ));
                                    }
                                    Some(Target::Rule(fr)) if fr.rule_class == "environment" => {
                                        if !envs.contains(fl) {
                                            env_errors.push((
                                                gloc.clone(),
                                                format!(
                                                    "in \"fulfills\" attribute of {}: {} is not a member of this group",
                                                    env_label.canonical_form(),
                                                    fl.canonical_form()
                                                ),
                                            ));
                                        } else {
                                            direct_fulfillers
                                                .entry(fl.clone())
                                                .or_default()
                                                .push(env_label.clone());
                                        }
                                    }
                                    Some(_) => {
                                        env_errors.push((
                                            gloc.clone(),
                                            format!(
                                                "in \"fulfills\" attribute of {}: {} is not a valid environment",
                                                env_label.canonical_form(),
                                                fl.canonical_form()
                                            ),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    Some(_) => {
                        env_errors.push((
                            gloc.clone(),
                            format!("{} is not a valid environment", env_label.canonical_form()),
                        ));
                    }
                }
            }
            // Detect cycles in `direct_fulfillers` without recursing unboundedly.
            let mut state: BTreeMap<Label, u8> = BTreeMap::new(); // 1=visiting, 2=done
            fn visit_fulfills(
                cur: &Label,
                adj: &BTreeMap<Label, Vec<Label>>,
                state: &mut BTreeMap<Label, u8>,
            ) -> Option<Label> {
                match state.get(cur).copied() {
                    Some(1) => return Some(cur.clone()),
                    Some(2) => return None,
                    _ => {}
                }
                state.insert(cur.clone(), 1);
                if let Some(nexts) = adj.get(cur) {
                    for nxt in nexts {
                        if let Some(cyc) = visit_fulfills(nxt, adj, state) {
                            return Some(cyc);
                        }
                    }
                }
                state.insert(cur.clone(), 2);
                None
            }
            for env_label in envs {
                if let Some(cyc) = visit_fulfills(env_label, &direct_fulfillers, &mut state) {
                    env_errors.push((
                        gloc,
                        format!(
                            "cycle detected in environment_group '{gname}' involving environment {}",
                            cyc.canonical_form()
                        ),
                    ));
                    break;
                }
            }
        }
        for (eloc, emsg) in env_errors {
            s.error(eloc, emsg);
        }
    }
}

/// `Label.compareTo`: repository name, then package path segment-wise, then target name.
pub fn java_label_cmp(a: &Label, b: &Label) -> std::cmp::Ordering {
    let key = |l: &Label| -> (String, Vec<String>, String) {
        (
            l.repository().name().to_string(),
            l.package_name().split('/').filter(|s| !s.is_empty()).map(str::to_string).collect(),
            l.name().to_string(),
        )
    };
    key(a).cmp(&key(b))
}

fn remove_extension(s: &str) -> String {
    match s.rfind('.') {
        Some(idx) if idx > 0 && !s[idx + 1..].contains('/') => s[..idx].to_string(),
        _ => s.to_string(),
    }
}

/// Expands an `ImplicitOutputsFunction` template (`%{name}`, `%{dirname}`, `%{basename}`,
/// `%{attr}` cross product, `%%` escaping) matching `ImplicitOutputsFunction.java`.
fn expand_implicit_outputs(
    template: &str,
    rule_name: &str,
    values: &BTreeMap<String, AttrValue>,
    rc: &RuleClass,
) -> Result<Vec<String>, String> {
    let mut literals: Vec<String> = Vec::new();
    let mut placeholders: Vec<String> = Vec::new();
    let mut rest = template;
    loop {
        let Some(start) = rest.find("%{") else {
            literals.push(rest.replace("%%", "%"));
            break;
        };
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find('}') else {
            literals.push(rest.replace("%%", "%"));
            break;
        };
        literals.push(rest[..start].replace("%%", "%"));
        placeholders.push(after_open[..end].to_string());
        rest = &after_open[end + 1..];
    }
    if placeholders.is_empty() {
        return Ok(vec![literals.concat()]);
    }
    let mut sets: Vec<Vec<String>> = Vec::with_capacity(placeholders.len());
    for ph in &placeholders {
        let vals: Vec<String> = if ph == "dirname" {
            let dir = PathFragment::create(rule_name)
                .parent_directory()
                .unwrap_or_else(PathFragment::empty);
            if dir.is_empty() {
                vec![String::new()]
            } else {
                vec![format!("{}/", dir.path_string())]
            }
        } else if ph == "basename" {
            vec![PathFragment::create(rule_name).base_name().to_string()]
        } else if ph == "name" {
            vec![rule_name.to_string()]
        } else {
            if let Some(AttrValue::Select(_)) = values.get(ph) {
                return Err(format!(
                    "Attribute {ph} is configurable and cannot be used in outputs"
                ));
            }
            let av = values
                .get(ph)
                .cloned()
                .or_else(|| rc.attr_or_implicit(ph).map(super::attr::Attribute::default_value));
            let Some(av) = av else {
                return Ok(Vec::new());
            };
            let mut raw = match av {
                AttrValue::Str(s) => vec![s],
                AttrValue::StrList(l) => l,
                AttrValue::Label(Some(l)) => vec![remove_extension(l.name())],
                AttrValue::Label(None) | AttrValue::Output(None) => return Ok(Vec::new()),
                AttrValue::LabelList(l) => l.iter().map(|x| remove_extension(x.name())).collect(),
                AttrValue::Output(Some(l)) => vec![l.name().to_string()],
                AttrValue::OutputList(l) => l.iter().map(|x| x.name().to_string()).collect(),
                _ => {
                    return Err(format!(
                        "Attributes of this type cannot be used in an outputs substitution template (attribute '{ph}')"
                    ))
                }
            };
            // Preserve insertion order while deduplicating like ImmutableSet.
            let mut seen = BTreeSet::new();
            raw.retain(|x| seen.insert(x.clone()));
            raw
        };
        if vals.is_empty() {
            return Ok(Vec::new());
        }
        sets.push(vals);
    }
    let mut combos: Vec<String> = vec![literals[0].clone()];
    for (i, set) in sets.iter().enumerate() {
        let suffix = &literals[i + 1];
        let mut next = Vec::with_capacity(combos.len() * set.len());
        for prefix in &combos {
            for val in set {
                next.push(format!("{prefix}{val}{suffix}"));
            }
        }
        combos = next;
    }
    Ok(combos)
}

fn parse_license_strings(raw: &[String], cctx: &ConvertCtx<'_>) -> Result<Vec<String>, String> {
    const ENUM_ORDER: &[&str] = &[
        "BY_EXCEPTION_ONLY",
        "RESTRICTED",
        "RESTRICTED_IF_STATICALLY_LINKED",
        "RECIPROCAL",
        "NOTICE",
        "PERMISSIVE",
        "UNENCUMBERED",
        "NONE",
    ];
    let mut enums: BTreeSet<usize> = BTreeSet::new();
    let mut exceptions: BTreeSet<String> = BTreeSet::new();
    for s in raw {
        if let Some(lbl) = s.strip_prefix("exception=") {
            let l = convert_label(lbl, cctx)
                .map_err(|e| format!("invalid license exception label '{lbl}': {e}"))?;
            exceptions.insert(format!("exception={}", l.canonical_form()));
        } else {
            let up = s.to_ascii_uppercase();
            if let Some(idx) = ENUM_ORDER.iter().position(|&k| k == up) {
                enums.insert(idx);
            } else {
                return Err(format!("invalid license type: '{s}'"));
            }
        }
    }
    let mut out: Vec<String> = enums.into_iter().map(|i| ENUM_ORDER[i].to_string()).collect();
    out.extend(exceptions);
    Ok(out)
}

fn join_english_list_single_quoted(items: &[String]) -> String {
    match items.len() {
        0 => String::new(),
        1 => format!("'{}'", items[0]),
        2 => format!("'{}' or '{}'", items[0], items[1]),
        n => {
            let prefix: Vec<String> = items[..n - 1].iter().map(|s| format!("'{s}'")).collect();
            format!("{}, or '{}'", prefix.join(", "), items[n - 1])
        }
    }
}

fn check_allowed_values(allowed: &[String], val: &AttrValue, attr: &str) -> Result<(), String> {
    let check_scalar = |v: &AttrValue| -> Result<(), String> {
        let repr = match v {
            AttrValue::Str(s) => Some(s.clone()),
            AttrValue::Int(i) => Some(i.to_string()),
            AttrValue::Bool(b) => Some(if *b { "True" } else { "False" }.to_string()),
            _ => None,
        };
        if let Some(sv) = repr {
            if !allowed.contains(&sv) {
                let list = join_english_list_single_quoted(allowed);
                return Err(format!(
                    "invalid value in '{attr}' attribute: has to be one of {list} instead of '{sv}'"
                ));
            }
        }
        Ok(())
    };
    match val {
        AttrValue::Select(parts) => {
            for p in parts {
                match p {
                    SelectPart::Plain(v) => check_scalar(v)?,
                    SelectPart::Select { entries, .. } => {
                        for (_, ev) in entries {
                            check_scalar(ev)?;
                        }
                    }
                }
            }
            Ok(())
        }
        other => check_scalar(other),
    }
}

/// `BuildType.convertFromBuildLangType`: plain list values of `orderIndependent()` attributes
/// (`tags`, `features`, `visibility`, `tests`, ...) are canonicalised to natural order. Selects keep
/// their order.
fn sort_order_independent(v: AttrValue, attr: &Attribute) -> AttrValue {
    if !attr.order_independent {
        return v;
    }
    match v {
        AttrValue::StrList(mut l) => {
            if attr.proto_type == Some("DISTRIBUTION_SET") {
                let mut seen = BTreeSet::new();
                l.retain(|s| seen.insert(s.clone()));
            } else {
                l.sort();
            }
            AttrValue::StrList(l)
        }
        AttrValue::LabelList(mut l) => {
            l.sort_by(java_label_cmp);
            AttrValue::LabelList(l)
        }
        other => other,
    }
}

/// `TestTargetUtils.sortTagsBySense` + `testMatchesFilters`: whether a test's tags (plus its size)
/// satisfy a test_suite's tag filter (`-tag` excludes, any other tag is required).
fn test_matches_suite_tags(test_tags: &[String], suite_tags: &[String]) -> bool {
    suite_tags
        .iter()
        .filter(|t| !t.is_empty() && t.as_str() != "manual")
        .all(|t| match t.strip_prefix('-') {
            Some(ex) => !test_tags.iter().any(|x| x == ex),
            None => {
                let req = t.strip_prefix('+').unwrap_or(t);
                test_tags.iter().any(|x| x == req)
            }
        })
}

/// Collapses `loc: loc: msg` into `loc: msg` (host calls get the location prefixed twice when the
/// interpreter also prefixes identifier calls).
#[allow(non_upper_case_globals)]
const RuleClass_APPLICABLE_METADATA_ATTR_ALT: &str = "applicable_licenses";

fn dedup_location(msg: &str) -> String {
    let (l1, rest) = split_location(msg);
    if let Some(l1) = l1 {
        let (l2, rest2) = split_location(&rest);
        if l2.as_deref() == Some(l1.as_str()) {
            return format!("{l1}: {rest2}");
        }
    }
    msg.to_string()
}

/// `StarlarkRuleClassFunctions.ALLOWLIST_RULE_EXTENSION_API_EXPERIMENTAL` together with the
/// builtins-repository exemption of `BuiltinRestriction.isNotAllowed`: whether a rule defined in
/// the `.bzl` file `defined_in` (a canonical label) may have its initializer set private
/// attributes. Unparseable labels are allowed (no definition label to restrict).
fn initializer_private_keys_allowed(defined_in: &str) -> bool {
    let Ok(label) = Label::parse_canonical(defined_in) else {
        return true;
    };
    let repo = label.repository().name();
    if repo == "_builtins" {
        return true;
    }
    let pkg = label.package_name();
    let in_package = |prefix: &str| {
        pkg == prefix || pkg.strip_prefix(prefix).is_some_and(|r| r.starts_with('/'))
    };
    if repo.is_empty() {
        return in_package("initializer_testing/builtins")
            || in_package("third_party/bazel_rules/rules_cc");
    }
    // Any version of `rules_cc` and the repositories its extensions generate (`rules_cc+`,
    // `rules_cc+ext+x`), plus the bare name for repositories defined without Bzlmod.
    repo == "rules_cc" || repo.starts_with("rules_cc+") || repo.starts_with("rules_cc~")
}

/// `AttributeProvider`: `<label>: no such attribute '<k>' in '<class>' rule` plus
/// `SpellChecker.didYouMean` over the documented attributes (not `$`/`:` private, not the
/// `undocumented("internal")` `generator_*` ones).
fn no_such_attribute(label: &Label, k: &str, rc: &RuleClass) -> String {
    let mut best: Option<&String> = None;
    let mut best_d = std::cmp::min(5, k.chars().count().div_ceil(2));
    let input = k.to_lowercase();
    for cand in &rc.attr_order {
        if cand.starts_with('$') || cand.starts_with(':') || cand.starts_with("generator_") {
            continue;
        }
        if let Some(d) = zel_util::spellcheck::edit_distance(&input, &cand.to_lowercase(), best_d) {
            if d < best_d {
                best_d = d;
                best = Some(cand);
            }
        }
    }
    let dym = best.map(|s| format!(" (did you mean '{s}'?)")).unwrap_or_default();
    format!("{}: no such attribute '{k}' in '{}' rule{dym}", label.canonical_form(), rc.name)
}


/// Lets the Starlark collector reclaim `transition()` values of unreachable modules (#54). A
/// transition is referenced through its `and_then` builtin (`host:transition_and_then:<idx>`).
struct TransitionRegistry;

impl zel_starlark::gc::HostRegistry for TransitionRegistry {
    fn name(&self) -> &'static str {
        "transitions"
    }
    fn resolve(&self, v: &Value) -> Option<usize> {
        match v {
            Value::BuiltinFunction(n) => n.strip_prefix("host:transition_and_then:")?.parse().ok(),
            _ => None,
        }
    }
    fn slots(&self) -> usize {
        REGISTERED_TRANSITIONS.lock().unwrap().len()
    }
    fn children(&self, id: usize, out: &mut Vec<Value>) {
        if let Some(v) = REGISTERED_TRANSITIONS.lock().unwrap().get(id) {
            if !matches!(v, Value::None) {
                out.push(v.clone());
            }
        }
    }
    fn clear(&self, ids: &[usize]) {
        let taken: Vec<Value> = {
            let mut reg = REGISTERED_TRANSITIONS.lock().unwrap();
            ids.iter()
                .filter_map(|&i| reg.get_mut(i).map(|v| std::mem::replace(v, Value::None)))
                .collect()
        };
        drop(taken);
    }
}

/// Lets the Starlark collector reclaim `attr.*()` descriptors of unreachable modules (#54).
struct AttrRegistry;

impl zel_starlark::gc::HostRegistry for AttrRegistry {
    fn name(&self) -> &'static str {
        "attributes"
    }
    fn resolve(&self, v: &Value) -> Option<usize> {
        match v {
            Value::Host(kind, id) if kind == "attribute" => id.parse().ok(),
            _ => None,
        }
    }
    fn slots(&self) -> usize {
        ATTR_DEFS.lock().unwrap().len()
    }
    fn children(&self, id: usize, out: &mut Vec<Value>) {
        if let Some(Some(s)) = ATTR_DEFS.lock().unwrap().get(id) {
            out.push(Value::Struct(Arc::clone(s)));
        }
    }
    fn clear(&self, ids: &[usize]) {
        let taken: Vec<_> = {
            let mut reg = ATTR_DEFS.lock().unwrap();
            ids.iter()
                .filter_map(|&i| reg.get_mut(i).and_then(Option::take))
                .collect()
        };
        drop(taken);
    }
}
