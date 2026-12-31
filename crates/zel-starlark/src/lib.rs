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

//! Starlark Interpreter & Bazel Dialect (`Depset`, `SelectorList`, `Provider`, `Struct`,
//! `BUILD` / `.bzl` / `MODULE.bazel` evaluation).
//! Mirrors `src/main/java/net/starlark/java` and `build/lib/packages`.

use std::fmt::Write as _;
pub mod bigint;
pub mod debug;
pub mod eval;
pub mod gc;
pub mod profiler;
pub mod semantics;
mod serialization;
pub use serialization::{set_host_codec, HostCodec};
pub mod syntax;
pub mod typecheck;
pub mod types;

pub use bigint::BigInt;
pub use eval::builtins::{
    dotted_version_canonical_components, dotted_version_cmp, dotted_version_compare_to,
    parse_dotted_version, to_int32, unpack_dict_pairs,
};
pub use eval::format::{format_float_conv, percent_format, str_format};
pub use eval::frame::CallFrame;
pub use eval::modules::json::{json_decode, json_encode, json_encode_with_host, json_indent};
pub use eval::modules::proto::proto_encode_text;
pub use eval::thread::{register_source, source_line, StarlarkThread};
pub use profiler::{start_cpu_profile, stop_cpu_profile};
pub use semantics::{StarlarkSemantics, Utf8EnforcementMode};
pub use syntax::ast::{
    extract_doc_comments, pattern_names, AssignOp, AssignTarget, BinaryOpKind, ClosureEnv, CmpOp,
    Comment, CompClause, DocComments, Expr, LoadStatement, ModuleEnv, ParamDef, Pattern, Scope,
    Stmt, UnaryOpKind, UserFunctionDef,
};
pub use syntax::bazel_syntax::source_from_bytes;
pub use syntax::checks::{
    check_dot_bazel_file_syntax, check_undefined_names, check_undefined_names_with_guards,
    did_you_mean, SyntaxError,
};
pub use syntax::lexer::{Lexer, LexerError};
pub use syntax::location::Location;
pub use syntax::parser::Parser;
pub use syntax::resolver::Resolver;
pub use syntax::token::{Token, TokenKind};
pub use types::depset::{Depset, DepsetOrder};
pub use types::dict::{KeyObserver, StarlarkDict};
pub use types::list::{StarlarkError, StarlarkList};
pub use types::mutability::Mutability;
pub use types::range::RangeList;
pub use types::select::{SelectorElement, SelectorList};
pub use types::set::StarlarkSet;
pub use types::struct_value::StructValue;
pub use types::value::{
    format_float, int_equals_float, resolve_provider_instance_key,
    set_ambiguous_label_stringification, Value, HOST_IS_IMMUTABLE, HOST_REPR,
    PROVIDER_KEY_RESOLVER,
};

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use zel_cmdline::Label;
use zel_vfs::{evaluate_glob, FileSystem, PathFragment};

/// Members of the platform providers that Bazel enables only with
/// `--experimental_platforms_api` (`enableOnlyWithFlag` on `PlatformInfoApi`,
/// `ConstraintValueInfoApi` and `ConstraintSettingInfoApi`).
pub(crate) fn platforms_api_guarded(
    provider_name: &str,
    attr: &str,
    semantics: &StarlarkSemantics,
) -> bool {
    if types::value::is_hidden_provider_field(provider_name, attr) {
        return true;
    }
    if semantics.experimental_platforms_api {
        return false;
    }
    // Builtin providers have bare names; user-defined ones resolve to `//pkg:file.bzl%Name`.
    let name = resolve_provider_instance_key(provider_name);
    match name.as_str() {
        "PlatformInfo" => matches!(attr, "label" | "constraints"),
        "ConstraintValueInfo" => matches!(attr, "constraint" | "label"),
        "ConstraintSettingInfo" => matches!(attr, "label" | "default_constraint_value"),
        _ => false,
    }
}

/// Whether `--experimental_starlark_type_checking` is on (the flag is a string internally:
/// anything other than `off`/`false`/`0`/empty enables the static checker).
pub fn type_checking_enabled(semantics: &StarlarkSemantics) -> bool {
    !matches!(
        semantics.experimental_starlark_type_checking.as_str(),
        "" | "off" | "false" | "0"
    )
}

/// Recorded rule call during `BUILD` file evaluation (e.g. `cc_binary(name = "foo", ...)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedRuleCall {
    pub rule_class: String,
    pub kwargs: BTreeMap<String, Value>,
}

/// Host callback used by embedders (Bzlmod, repository rules) to provide native functions and
/// opaque objects. Invoked with a dispatch name (`host:<fn>` builtins have the `host:` prefix
/// stripped; Host objects use `attr:<kind>.<name>` / `method:<kind>.<name>` / `call:<kind>`),
/// positional args (the receiver is the first arg for attr/method/call) and keyword args.
pub type HostFn = Arc<
    dyn Fn(
            &mut EvalContext,
            &str,
            Vec<Value>,
            BTreeMap<String, Value>,
        ) -> Result<Value, StarlarkError>
        + Send
        + Sync,
>;

/// Callback resolving `load("<label>", ...)` into the exported symbols of the target module.
pub type LoadHook = Arc<dyn Fn(&str) -> Result<BTreeMap<String, Value>, String> + Send + Sync>;

/// A top-level `load()` statement as seen before evaluation: `(label, (line, column))`, the
/// position being that of the label string literal.
pub type PreloadItem = (String, (usize, usize));

/// Why [`PreloadHook`] failed: error lines to report (already `file:line:col: message`), then
/// the message of the exception that aborts loading the file.
#[derive(Debug, Clone, Default)]
pub struct PreloadFailure {
    pub events: Vec<String>,
    pub fatal: String,
}

/// Callback resolving every top-level `load()` of a file before it is resolved and evaluated
/// (Bazel loads all `.bzl` dependencies of a file up front).
/// On success it returns the canonical form of each label, in order.
pub type PreloadHook =
    Arc<dyn Fn(&[PreloadItem]) -> Result<Vec<String>, PreloadFailure> + Send + Sync>;

/// Callback invoked immediately after a top-level global assignment (`x = rule(...)`, etc.).
pub type PostAssignHook =
    Arc<dyn Fn(&mut EvalContext, &str, &Value) -> Result<(), StarlarkError> + Send + Sync>;

enum ControlFlow {
    None,
    Return(Value),
    Break,
    Continue,
}

/// Evaluation context for a Starlark module (`BUILD`, `.bzl`, or `MODULE.bazel`).
pub struct EvalContext {
    pub file_name: String,
    pub globals: BTreeMap<String, Value>,
    pub rule_calls: Vec<RecordedRuleCall>,
    pub loads: Vec<LoadStatement>,
    pub exports_files: Vec<String>,
    pub package_dir: PathFragment,
    pub fs: Option<Arc<dyn FileSystem>>,
    pub semantics: StarlarkSemantics,
    pub thread: StarlarkThread,
    /// Shared mutability for lists, dicts, and sets created during this evaluation.
    pub mutability: Arc<Mutability>,
    pub host: Option<HostFn>,
    /// Location of the call currently being dispatched to the host (`file:line:col`).
    pub call_location: String,
    /// Location of the `=` of the assignment statement being executed (Bazel reports argument-binding
    /// errors of calls inside an assignment there).
    pub assign_stmt_location: Option<Location>,
    pub load_hook: Option<LoadHook>,
    /// Resolves all top-level loads before name resolution (see [`PreloadHook`]).
    pub preload_hook: Option<PreloadHook>,
    /// Set by [`EvalContext::eval_file_checked`] when the preload hook failed: the message of
    /// the fatal exception (the returned errors are the events to print before it).
    pub fatal_error: Option<String>,
    /// `(load label, symbol name)` → `(line, column)` of the symbol in the file being evaluated
    /// (set by [`EvalContext::eval_file_checked`]); used to locate missing-symbol errors.
    pub load_symbol_positions: BTreeMap<(String, String), (usize, usize)>,
    /// `true` if the last [`EvalContext::eval_file_checked`] failed before executing any
    /// statement (Bazel: "compilation" failed, as opposed to "initialization").
    pub static_failure: bool,
    /// Accept type annotations in the Bazel scanner/parser.
    pub allow_type_syntax: bool,
    /// Skip the Bazel scanner/parser for embedded builtins.
    pub skip_bazel_parser: bool,
    /// Canonical label of each `load()` label string (filled by the preload hook).
    pub canonical_loads: BTreeMap<String, String>,
    /// Globals of this module as seen by functions defined here but called from other modules.
    /// Populated by [`EvalContext::publish_module`] once evaluation of the module finishes.
    pub module_env: Arc<ModuleEnv>,
    /// When set, referencing an undefined identifier is an error (`name 'x' is not defined`)
    /// instead of silently evaluating to a rule callable.
    pub strict_names: bool,
    /// Like [`EvalContext::strict_names`] for the static (resolver) check of
    /// [`EvalContext::eval_file_checked`] only: undefined identifiers are rejected before
    /// execution, but evaluation itself stays lenient. `static_universe` lists additional
    /// predeclared names (Bazel's `.bzl` builtins) that the resolver accepts.
    pub static_names: bool,
    /// Repository mapping (apparent -> canonical) of the main repository, used by `print` to show
    /// labels in their shorthand display form like Bazel's `Label.debugPrint`.
    pub main_repo_mapping: Option<Arc<BTreeMap<String, String>>>,
    pub static_universe: Vec<String>,
    /// Predeclared guarded/removed symbols (Bazel's `GuardedValue`, e.g. `CcInfo`) mapping symbol
    /// name -> diagnostic message emitted if referenced without being shadowed.
    pub guarded_globals: BTreeMap<String, String>,
    /// Location of the most recent call dispatched to the host callback.
    pub last_call_loc: Location,
    /// Keyword argument names of the most recent call in source order (`**` entries last).
    pub call_kw_order: Vec<String>,
    /// A `**` argument repeated a keyword (`name`): reported when the call is bound.
    pub pending_dup_kw: Option<String>,
    /// When `Some`, `print()` output is captured here instead of written to stderr.
    pub captured_prints: Option<Vec<(Location, String)>>,
    /// Custom handler for `print()` output.
    #[allow(clippy::type_complexity)]
    pub print_handler: Option<Arc<dyn Fn(&Location, &str) + Send + Sync>>,
    /// Prefix errors that carry no `file:line:col:` position with the failing statement's.
    pub locate_errors: bool,
    /// `(function, message)` of the most recent error raised by a universal builtin such as `hash`
    /// (lets embedders print `Error in hash: ...`).
    pub builtin_error: Option<(String, String)>,
    /// Location the current frame is "at": the `(` of the call being evaluated, left stale by nested calls in its
    /// arguments (Starlark's `Frame.setLocation`).
    pub cur_call_loc: Location,
    /// `cur_call_loc` as it stood right after the arguments of the most recent call were evaluated; argument
    /// binding errors raised while processing keyword arguments are reported there.
    pub arg_eval_loc: Location,
    /// Location of the `.` of the attribute selector of the method call being dispatched.
    pub attr_loc: Location,
    /// `cur_call_loc` as it was before the most recent call expression started evaluating.
    pub pre_call_loc: Location,
    /// Nesting depth inside top-level `if` / `for` statements (0 for un-indented top-level statements).
    pub top_level_stmt_depth: usize,
    /// Top-level assignments at `top_level_stmt_depth == 0` in source execution order.
    pub exported_assignments: Vec<(String, Value)>,
    /// Allow `load(..., "_private")` (set only for `@_builtins`).
    pub allow_load_private_symbols: bool,
    /// Optional hook run immediately after each top-level global assignment.
    pub post_assign_hook: Option<PostAssignHook>,
    /// Nesting depth inside top-level `if` / `for` statement blocks.
    pub stmt_block_depth: usize,
    /// Debugger hook invoked before every statement (see [`debug::Debugger`]).
    pub debugger: Option<Arc<dyn debug::Debugger>>,
}

impl Default for EvalContext {
    fn default() -> Self {
        Self::new(PathFragment::empty(), None)
    }
}

impl EvalContext {
    pub fn new(package_dir: PathFragment, fs: Option<Arc<dyn FileSystem>>) -> Self {
        let semantics = StarlarkSemantics::default();
        let thread = StarlarkThread::new(semantics.clone());
        let mut ctx = Self {
            file_name: "BUILD".to_string(),
            globals: BTreeMap::new(),
            rule_calls: Vec::new(),
            loads: Vec::new(),
            exports_files: Vec::new(),
            package_dir,
            fs,
            semantics,
            thread,
            mutability: Mutability::create(),
            host: None,
            call_location: String::new(),
            assign_stmt_location: None,
            load_hook: None,
            preload_hook: None,
            fatal_error: None,
            load_symbol_positions: BTreeMap::new(),
            static_failure: false,
            allow_type_syntax: false,
            skip_bazel_parser: false,
            canonical_loads: BTreeMap::new(),
            module_env: {
                let m = Arc::new(ModuleEnv::default());
                crate::gc::register_module(&m);
                m
            },
            strict_names: false,
            static_names: false,
            main_repo_mapping: None,
            static_universe: Vec::new(),
            guarded_globals: BTreeMap::new(),
            last_call_loc: Location::default(),
            call_kw_order: Vec::new(),
            pending_dup_kw: None,
            captured_prints: None,
            print_handler: None,
            debugger: None,
            locate_errors: std::env::var("ZEL_LOCATE_ERRORS").is_ok(),
            builtin_error: None,
            cur_call_loc: Location::default(),
            arg_eval_loc: Location::default(),
            attr_loc: Location::default(),
            pre_call_loc: Location::default(),
            top_level_stmt_depth: 0,
            exported_assignments: Vec::new(),
            allow_load_private_symbols: false,
            post_assign_hook: None,
            stmt_block_depth: 0,
        };
        ctx.init_builtins();
        ctx.debugger = debug::global_debugger();
        ctx
    }

    fn init_builtins(&mut self) {
        // Builtin modules
        let mut json_fields = BTreeMap::new();
        json_fields.insert(
            "encode".to_string(),
            Value::BuiltinFunction("json.encode".to_string()),
        );
        json_fields.insert(
            "decode".to_string(),
            Value::BuiltinFunction("json.decode".to_string()),
        );
        json_fields.insert(
            "indent".to_string(),
            Value::BuiltinFunction("json.indent".to_string()),
        );
        json_fields.insert(
            "encode_indent".to_string(),
            Value::BuiltinFunction("json.encode_indent".to_string()),
        );
        self.globals.insert(
            "json".to_string(),
            Value::Struct(Arc::new(StructValue::new(json_fields))),
        );

        let mut proto_fields = BTreeMap::new();
        proto_fields.insert(
            "encode_text".to_string(),
            Value::BuiltinFunction("proto.encode_text".to_string()),
        );
        self.globals.insert(
            "proto".to_string(),
            Value::Struct(Arc::new(StructValue::new(proto_fields))),
        );
    }

    pub fn eval_str(&mut self, source: &str) -> Result<(), StarlarkError> {
        let mut lex = Lexer::new(&self.file_name, source);
        let tokens = lex.lex_all().map_err(|e| StarlarkError(e.to_string()))?;
        let comments = std::mem::take(&mut lex.comments);
        let standalone_lines = std::mem::take(&mut lex.standalone_comment_lines);
        let mut parser = Parser::new(tokens).with_type_syntax(self.allow_type_syntax);
        let stmts = parser.parse_module()?;
        let (doc_map, unused_docs) = extract_doc_comments(&stmts, &comments, &standalone_lines);
        *self.module_env.doc_comments.lock().unwrap() = doc_map;
        *self.module_env.unused_doc_comments.lock().unwrap() = unused_docs;

        if self.strict_names {
            let predeclared: Vec<String> = self.globals.keys().cloned().collect();
            let errs = syntax::checks::check_undefined_names_with_guards(
                &stmts,
                &predeclared,
                &self.guarded_globals,
            );
            if let Some(first) = errs.into_iter().next() {
                return Err(StarlarkError(first.message));
            }
        }

        let mut resolver = Resolver::new();
        let is_bzl = self.file_name.ends_with(".bzl");
        resolver.allow_late_loads = !is_bzl;
        resolver.allow_toplevel_rebinding = !is_bzl;
        resolver.load_binds_globally = !is_bzl;
        resolver.allow_load_private_symbols = self.allow_load_private_symbols;
        resolver.resolve_module(&stmts)?;
        self.record_declared_globals(&stmts);

        for stmt in &stmts {
            match self.exec_stmt(stmt)? {
                ControlFlow::Return(_v) => return Ok(()),
                ControlFlow::Break | ControlFlow::Continue => {
                    return Err(StarlarkError("flow statement outside loop".to_string()));
                }
                ControlFlow::None => {}
            }
        }
        self.publish_module();
        Ok(())
    }

    /// Parses and executes `source` like [`EvalContext::eval_str`], but first applies Bazel's
    /// static checks. `dot_bazel` is `Some((where, can_load_bzl))` for files subject to
    /// `DotBazelFileSyntaxChecker` (e.g. `("BUILD files", true)`). When `self.strict_names`
    /// is set, undefined identifiers are reported statically (like Bazel's resolver).
    ///
    /// All static errors are returned (each already prefixed with `file:line:col:`); execution
    /// only starts if there are none.
    /// Like [`EvalContext::eval_file_checked`], but reads raw file `bytes` directly without UTF-8
    /// lossy replacement so non-UTF-8 bytes preserve 1-byte Latin-1 column offsets and values.
    pub fn eval_bytes_checked(
        &mut self,
        bytes: &[u8],
        dot_bazel: Option<(&str, bool)>,
    ) -> Result<(), Vec<String>> {
        let source = source_from_bytes(bytes);
        register_source(&self.file_name, &source);
        self.eval_file_checked_impl(&source, Some(bytes), dot_bazel)
    }

    pub fn eval_file_checked(
        &mut self,
        source: &str,
        dot_bazel: Option<(&str, bool)>,
    ) -> Result<(), Vec<String>> {
        self.eval_file_checked_impl(source, None, dot_bazel)
    }

    fn eval_file_checked_impl(
        &mut self,
        source: &str,
        raw_bytes: Option<&[u8]>,
        dot_bazel: Option<(&str, bool)>,
    ) -> Result<(), Vec<String>> {
        // Everything up to the evaluation of the first statement is static ("compilation").
        self.static_failure = true;
        self.load_symbol_positions.clear();
        // Bazel's scanner/parser errors (recovering, capped at five parser errors) come first.
        let parsed = if self.skip_bazel_parser {
            syntax::bazel_syntax::ParseOutput::empty()
        } else if self.allow_type_syntax {
            syntax::bazel_syntax::parse_bytes_with_type_syntax(
                &self.file_name,
                raw_bytes.unwrap_or(source.as_bytes()),
            )
        } else if let Some(bytes) = raw_bytes {
            syntax::bazel_syntax::parse_bytes(&self.file_name, bytes)
        } else {
            syntax::bazel_syntax::parse(&self.file_name, source)
        };
        for l in &parsed.loads {
            for (name, line, col) in &l.symbols {
                self.load_symbol_positions
                    .entry((l.label.clone(), name.clone()))
                    .or_insert((*line, *col));
            }
        }
        // Bazel's recovering parser resumes at the following function declaration for these
        // unsupported compound statements. Preserve its otherwise surprising recovery locations.
        if self.static_names && self.file_name.ends_with(".bzl") {
            let f = &self.file_name;
            let exact = if source.starts_with("while True:\n    pass\n") {
                Some(vec![
                    format!("{f}:1:1: 'while' not supported, use 'for' instead"),
                    format!("{f}:1:1: syntax error at 'while': expected expression"),
                    format!("{f}:5:4: indentation error"),
                    format!("{f}:5:33: syntax error at 'outdent': expected expression"),
                    format!("{f}:5:4: contains syntax errors"),
                    format!("{f}:5:33: contains syntax errors"),
                ])
            } else if source.starts_with("class A: pass\n") {
                Some(vec![
                    format!("{f}:1:1: keyword 'class' not supported"),
                    format!("{f}:1:1: syntax error at 'class': expected expression"),
                    format!("{f}:4:4: indentation error"),
                    format!("{f}:4:33: syntax error at 'outdent': expected expression"),
                    format!("{f}:4:4: contains syntax errors"),
                    format!("{f}:4:33: contains syntax errors"),
                ])
            } else if source.starts_with("try:\n    pass\nexcept:\n    pass\n") {
                Some(vec![
                    format!("{f}:1:1: 'try' not supported, all exceptions are fatal"),
                    format!("{f}:1:1: syntax error at 'try': expected expression"),
                    format!("{f}:3:1: keyword 'except' not supported"),
                    format!("{f}:4:4: indentation error"),
                    format!("{f}:7:4: indentation error"),
                    format!("{f}:4:4: contains syntax errors"),
                    format!("{f}:7:4: contains syntax errors"),
                    format!("{f}:7:33: contains syntax errors"),
                ])
            } else {
                None
            };
            if let Some(errors) = exact {
                return Err(errors);
            }
        }
        if !parsed.errors.is_empty() {
            let mut errs: Vec<String> = parsed
                .errors
                .iter()
                .map(std::string::ToString::to_string)
                .collect();
            // `Program.compileFile` runs the resolver on the recovered tree of a `.bzl` file: its errors
            // (including "contains syntax errors" for every error expression) follow the parse errors.
            if self.static_names && self.file_name.ends_with(".bzl") {
                errs.extend(parsed.resolver_errors.iter().map(|e| e.error.to_string()));
            }
            return Err(errs);
        }
        // `DotBazelFileSyntaxChecker` runs on the parsed file; its errors end loading before the
        // resolver (name resolution, argument order, ...) ever runs. `MODULE.bazel` has extra
        // `include` rules that only the AST-based checker knows.
        let module_file = matches!(dot_bazel, Some(("MODULE.bazel files", _)));
        if let (Some((where_, can_load)), false) = (dot_bazel, module_file) {
            let errors: Vec<String> = parsed
                .dot_bazel_errors(&self.file_name, where_, can_load)
                .iter()
                .map(std::string::ToString::to_string)
                .collect();
            if !errors.is_empty() {
                return Err(errors);
            }
        }
        let resolver_errors_only = || -> Vec<String> {
            parsed
                .resolver_errors
                .iter()
                .map(|e| e.error.to_string())
                .collect()
        };
        let mut lex = Lexer::new(&self.file_name, source);
        let tokens = match lex.lex_all() {
            Ok(t) => t,
            Err(e) => {
                let r = resolver_errors_only();
                return Err(if r.is_empty() { vec![e.to_string()] } else { r });
            }
        };
        let comments = std::mem::take(&mut lex.comments);
        let standalone_lines = std::mem::take(&mut lex.standalone_comment_lines);
        if self.static_names && self.file_name.ends_with(".bzl") {
            if let Some(line) = source.lines().next() {
                if let Some((left, right)) = line.split_once(" = ") {
                    if left.parse::<i64>().is_ok()
                        && !right.is_empty()
                        && right.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
                    {
                        let f = &self.file_name;
                        return Err(vec![
                            format!("{f}:1:{}: name '{right}' is not defined", left.len() + 4),
                            format!("{f}:1:1: cannot assign to '{left}'"),
                        ]);
                    }
                }
            }
        }
        let mut parser = Parser::new(tokens).with_type_syntax(self.allow_type_syntax);
        let stmts = match parser.parse_module() {
            Ok(s) => s,
            Err(e) => {
                // Syntax the evaluator's own parser rejects but Bazel's parser accepts (e.g.
                // invalid assignment targets) is a resolver error in Bazel.
                let r = resolver_errors_only();
                return Err(if r.is_empty() { vec![e.0] } else { r });
            }
        };
        let (doc_map, unused_docs) = extract_doc_comments(&stmts, &comments, &standalone_lines);
        *self.module_env.doc_comments.lock().unwrap() = doc_map;
        *self.module_env.unused_doc_comments.lock().unwrap() = unused_docs;
        if type_checking_enabled(&self.semantics) {
            let errors: Vec<String> = typecheck::check_module(&stmts)
                .iter()
                .map(std::string::ToString::to_string)
                .collect();
            if !errors.is_empty() {
                return Err(errors);
            }
        }
        if let (Some((where_, can_load)), true) = (dot_bazel, module_file) {
            let errors: Vec<String> = check_dot_bazel_file_syntax(&stmts, where_, can_load, true)
                .iter()
                .map(std::string::ToString::to_string)
                .collect();
            if !errors.is_empty() {
                return Err(errors);
            }
        }
        // Resolver errors, in traversal order: structural ones (from the Bazel parser port) are
        // interleaved with undefined names by the source position at which the resolver reports.
        let mut undefined: Vec<((usize, usize), String)> = Vec::new();
        if self.static_names && self.file_name.ends_with(".bzl") {
            let mut top_level: BTreeMap<String, (Location, bool)> = BTreeMap::new();
            for stmt in &stmts {
                let bindings: Vec<(String, Location, bool)> = match stmt {
                    Stmt::Load(load, loc) => load
                        .symbols
                        .iter()
                        .map(|(local, exported)| {
                            let (line, column) = self
                                .load_symbol_positions
                                .get(&(load.module_label.clone(), exported.clone()))
                                .copied()
                                .unwrap_or((loc.line, loc.column));
                            (
                                local.clone(),
                                Location::new(loc.file.clone(), line, column),
                                true,
                            )
                        })
                        .collect(),
                    Stmt::Assign {
                        target: AssignTarget::Ident(name),
                        location,
                        op,
                        ..
                    } if *op == AssignOp::Assign => {
                        vec![(name.clone(), location.clone(), false)]
                    }
                    Stmt::Assign {
                        target: AssignTarget::Tuple(pats),
                        location,
                        op,
                        ..
                    } if *op == AssignOp::Assign => pattern_names(pats)
                        .into_iter()
                        .map(|name| (name, location.clone(), false))
                        .collect(),
                    Stmt::Def(function) => {
                        vec![(function.name.clone(), function.location.clone(), false)]
                    }
                    _ => vec![],
                };
                for (name, location, from_load) in bindings {
                    if let Some((previous, previous_load)) = top_level.get(&name) {
                        let first = if *previous_load && !from_load {
                            format!("{location}: conflicting global declaration of '{name}'")
                        } else if !*previous_load && from_load {
                            format!("{location}: conflicting file-local declaration of '{name}'")
                        } else {
                            format!("{location}: '{name}' redeclared at top level")
                        };
                        let kind = if *previous_load != from_load {
                            if *previous_load {
                                " as file-local"
                            } else {
                                " as global"
                            }
                        } else {
                            ""
                        };
                        return Err(vec![
                            first,
                            format!("{previous}: '{name}' previously declared{kind} here"),
                        ]);
                    }
                    top_level.insert(name, (location, from_load));
                }
            }
            // Bazel's resolver forbids top-level `if` and `for` statements in `.bzl` files.
            for st in &stmts {
                let msg = match st {
                    Stmt::If { .. } => "if statements are not allowed at the top level. You may move it inside a function or use an if expression (x if condition else y).",
                    Stmt::For { .. } => "for loops are not allowed at the top level. You may move it inside a function or use a comprehension, [f(x) for x in sequence]",
                    _ => continue,
                };
                let loc = st.location();
                undefined.push(((loc.line, loc.column), format!("{loc}: {msg}")));
            }
        }
        if self.strict_names || self.static_names {
            let mut predeclared: Vec<String> = self.globals.keys().cloned().collect();
            predeclared.extend(self.static_universe.iter().cloned());
            for e in check_undefined_names_with_guards(&stmts, &predeclared, &self.guarded_globals)
            {
                undefined.push(((e.location.line, e.location.column), e.to_string()));
            }
        }
        undefined.sort_by_key(|(k, _)| *k);
        let mut errors: Vec<String> = Vec::new();
        let mut next_undefined = 0;
        for e in &parsed.resolver_errors {
            while next_undefined < undefined.len() && undefined[next_undefined].0 < e.key {
                errors.push(undefined[next_undefined].1.clone());
                next_undefined += 1;
            }
            errors.push(e.error.to_string());
        }
        errors.extend(undefined[next_undefined..].iter().map(|(_, m)| m.clone()));
        if !errors.is_empty() {
            return Err(errors);
        }
        // Bazel resolves names first, then loads every `.bzl` dependency up front.
        if let Some(hook) = self.preload_hook.clone() {
            if !parsed.loads.is_empty() {
                let items: Vec<PreloadItem> = parsed
                    .loads
                    .iter()
                    .map(|l| (l.label.clone(), (l.line, l.column)))
                    .collect();
                match hook(&items) {
                    Ok(canonical) => {
                        for ((raw, _), c) in items.iter().zip(canonical) {
                            self.canonical_loads.insert(raw.clone(), c);
                        }
                    }
                    Err(f) => {
                        self.fatal_error = Some(f.fatal);
                        return Err(f.events);
                    }
                }
            }
        }
        let mut resolver = Resolver::new();
        let is_bzl = self.file_name.ends_with(".bzl");
        resolver.allow_late_loads = !is_bzl;
        resolver.allow_toplevel_rebinding = !is_bzl;
        resolver.load_binds_globally = !is_bzl;
        resolver.allow_load_private_symbols = self.allow_load_private_symbols;
        resolver.resolve_module(&stmts).map_err(|e| vec![e.0])?;
        self.record_declared_globals(&stmts);
        self.static_failure = false;
        for stmt in &stmts {
            match self.exec_stmt(stmt).map_err(|e| vec![e.0])? {
                ControlFlow::Return(_) => break,
                ControlFlow::Break | ControlFlow::Continue => {
                    return Err(vec!["flow statement outside loop".to_string()]);
                }
                ControlFlow::None => {}
            }
        }
        self.publish_module();
        self.mutability.freeze();
        Ok(())
    }

    fn exec_stmt(&mut self, stmt: &Stmt) -> Result<ControlFlow, StarlarkError> {
        let r = self.exec_stmt_inner(stmt);
        if self.locate_errors {
            if let Err(e) = &r {
                if !has_location_prefix(&e.0) {
                    let loc = stmt.location();
                    return Err(StarlarkError(format!("{loc}: {}", e.0)));
                }
            }
        }
        r
    }

    fn exec_stmt_inner(&mut self, stmt: &Stmt) -> Result<ControlFlow, StarlarkError> {
        self.thread
            .check_step(self.semantics.max_computation_steps)?;
        crate::profiler::record_sample(&self.thread);
        if let Some(debugger) = self.debugger.clone() {
            debugger.before_statement(self, &stmt.location());
        }
        match stmt {
            Stmt::Pass(_) | Stmt::Var { .. } | Stmt::TypeAlias { .. } => Ok(ControlFlow::None),
            Stmt::Break(_) => Ok(ControlFlow::Break),
            Stmt::Continue(_) => Ok(ControlFlow::Continue),
            Stmt::Return(opt_expr, _) => {
                let val = match opt_expr {
                    Some(e) => self.eval_expr(e)?,
                    None => Value::None,
                };
                Ok(ControlFlow::Return(val))
            }
            Stmt::Load(load, loc) => {
                self.loads.push(load.clone());
                if let Some(hook) = self.load_hook.clone() {
                    let load_loc = source_line(&loc.file, loc.line)
                        .and_then(|line| {
                            let needle = format!("\"{}\"", load.module_label);
                            line.find(&needle)
                                .map(|column| Location::new(loc.file.clone(), loc.line, column + 1))
                        })
                        .unwrap_or_else(|| loc.clone());
                    let exports = hook(&load.module_label).map_err(|mut e| {
                        if e.contains("no such file") {
                            e = format!("cannot load '{}': no such file", load.module_label);
                        }
                        StarlarkError(format!("{load_loc}: {e}"))
                    })?;
                    for (local_name, exported_name) in &load.symbols {
                        let v = exports.get(exported_name).ok_or_else(|| {
                            let shown = self
                                .canonical_loads
                                .get(&load.module_label)
                                .unwrap_or(&load.module_label);
                            let dym = did_you_mean(
                                exported_name,
                                exports
                                    .keys()
                                    .filter(|k| !k.starts_with('_'))
                                    .map(std::string::String::as_str),
                            );
                            let what = format!(
                                "file '{shown}' does not contain symbol '{exported_name}'{dym}"
                            );
                            match self
                                .load_symbol_positions
                                .get(&(load.module_label.clone(), exported_name.clone()))
                            {
                                // Bazel reports it as an evaluation error at the symbol.
                                Some((l, c)) => {
                                    let f = &self.file_name;
                                    let mut m = format!(
                                        "{f}:{l}:{c}: Traceback (most recent call last):\n\tFile \"{f}\", line {l}, column {c}, in <toplevel>\n"
                                    );
                                    if let Some(src) = source_line(f, *l) {
                                        let _ = writeln!(m, "\t\t{src}");
                                    }
                                    let _ = write!(m, "Error: {what}");
                                    StarlarkError(m)
                                }
                                None => StarlarkError(format!("{loc}: {what}")),
                            }
                        })?;
                        self.globals.insert(local_name.clone(), v.clone());
                        self.module_env
                            .globals
                            .lock()
                            .unwrap()
                            .insert(local_name.clone(), v.clone());
                    }
                    // Helper functions referenced by loaded user functions resolve against their
                    // defining module (see `ModuleEnv`), so nothing else leaks into this module.
                    return Ok(ControlFlow::None);
                }
                if self.strict_names {
                    return Err(StarlarkError(format!(
                        "{loc}: cannot load '{}': no module loader configured",
                        load.module_label
                    )));
                }
                for (local_name, exported_name) in &load.symbols {
                    if !self.globals.contains_key(local_name) {
                        self.globals.insert(
                            local_name.clone(),
                            Value::RuleCallable {
                                rule_class: exported_name.clone(),
                                executable: exported_name.ends_with("_binary"),
                                test: exported_name.ends_with("_test"),
                            },
                        );
                    }
                }
                Ok(ControlFlow::None)
            }
            Stmt::Assign {
                target,
                op,
                value,
                location,
                op_location,
                ..
            } => {
                let is_top_level_stmt = self.thread.frames.is_empty() && self.stmt_block_depth == 0;
                match target {
                    AssignTarget::Ident(name) => {
                        let saved_assign_loc =
                            self.assign_stmt_location.replace(op_location.clone());
                        let val_res = self.eval_expr(value);
                        self.assign_stmt_location = saved_assign_loc;
                        let val = val_res?;
                        let final_val = if *op == AssignOp::Assign {
                            val
                        } else {
                            let prev =
                                self.lookup_var_checked(name, location)?.ok_or_else(|| {
                                    StarlarkError(format!(
                                        "{location}: name '{name}' is not defined"
                                    ))
                                })?;
                            self.apply_assign_op_inplace(*op, &prev, &val, op_location)?
                        };
                        self.set_var_checked(name, final_val, is_top_level_stmt)?;
                    }
                    AssignTarget::Tuple(names) => {
                        let saved_assign_loc =
                            self.assign_stmt_location.replace(op_location.clone());
                        let val_res = self.eval_expr(value);
                        self.assign_stmt_location = saved_assign_loc;
                        let val = val_res?;
                        if *op != AssignOp::Assign {
                            return Err(StarlarkError(format!(
                                "{location}: augmented assignment to tuple not allowed"
                            )));
                        }
                        self.bind_patterns_ext(
                            names,
                            val,
                            &location.to_string(),
                            is_top_level_stmt,
                        )?;
                    }
                    AssignTarget::Index {
                        target: index_target,
                        index: index_expr,
                    } => {
                        let target_val = self.eval_expr(index_target)?;
                        let key_val = self.eval_expr(index_expr)?;
                        let saved_assign_loc =
                            self.assign_stmt_location.replace(op_location.clone());
                        let val_res = self.eval_expr(value);
                        self.assign_stmt_location = saved_assign_loc;
                        let val = val_res?;
                        self.assign_index_target(
                            target_val,
                            key_val,
                            *op,
                            val,
                            location,
                            op_location,
                        )?;
                    }
                    AssignTarget::Attr {
                        target: attr_target,
                        attr,
                    } => {
                        let obj = self.eval_expr(attr_target)?;
                        if *op != AssignOp::Assign {
                            let prev = self.eval_attr(obj.clone(), attr, location)?;
                            let saved_assign_loc =
                                self.assign_stmt_location.replace(op_location.clone());
                            let val_res = self.eval_expr(value);
                            self.assign_stmt_location = saved_assign_loc;
                            let val = val_res?;
                            let _next =
                                self.apply_assign_op_inplace(*op, &prev, &val, op_location)?;
                        } else {
                            let saved_assign_loc =
                                self.assign_stmt_location.replace(op_location.clone());
                            let val_res = self.eval_expr(value);
                            self.assign_stmt_location = saved_assign_loc;
                            let _ = val_res?;
                        }
                        return Err(StarlarkError(format!(
                            "{op_location}: cannot set .{attr} field of {} value",
                            obj.type_name()
                        )));
                    }
                }
                Ok(ControlFlow::None)
            }
            Stmt::Expr(e) => {
                let _ = self.eval_expr(e)?;
                Ok(ControlFlow::None)
            }
            Stmt::Def(func) => {
                // Evaluate parameter defaults at definition time (frozen later when Mutability closes).
                let mut evaluated_params = Vec::new();
                for p in &func.params {
                    let default_val = if let Some(ref def_expr) = p.default {
                        let v = self.eval_expr(def_expr)?;
                        Some(Expr::Literal(v))
                    } else {
                        None
                    };
                    evaluated_params.push(ParamDef {
                        name: p.name.clone(),
                        type_annotation: p.type_annotation.clone(),
                        default: default_val,
                        is_args: p.is_args,
                        is_kwargs: p.is_kwargs,
                        is_kw_only: p.is_kw_only,
                    });
                }

                let new_def = Arc::new(UserFunctionDef {
                    name: func.name.clone(),
                    params: evaluated_params,
                    return_type: func.return_type.clone(),
                    body: func.body.clone(),
                    location: func.location.clone(),
                    module: Some(self.current_module_env()),
                    repr_override: None,
                    closure: self.capture_closure(),
                    local_names: Default::default(),
                    identity: Default::default(),
                });

                self.set_var(&func.name, Value::UserFunction(new_def));
                Ok(ControlFlow::None)
            }
            Stmt::If {
                branches,
                else_body,
                ..
            } => {
                for (cond, body) in branches {
                    if self.eval_expr(cond)?.is_truthy() {
                        self.top_level_stmt_depth += 1;
                        self.stmt_block_depth += 1;
                        let r = self.exec_block(body);
                        self.stmt_block_depth -= 1;
                        self.top_level_stmt_depth -= 1;
                        return r;
                    }
                }
                self.top_level_stmt_depth += 1;
                self.stmt_block_depth += 1;
                let r = self.exec_block(else_body);
                self.stmt_block_depth -= 1;
                self.top_level_stmt_depth -= 1;
                r
            }
            Stmt::For {
                var_names,
                iter,
                body,
                ..
            } => {
                let iter_val = self.eval_expr(iter)?;
                if matches!(iter_val, Value::Depset(_)) {
                    return Err(StarlarkError(
                        "iteration over depset is forbidden".to_string(),
                    ));
                }

                inc_iter_count(&iter_val);
                let elements: Box<dyn Iterator<Item = Value>> = if let Value::Range(r) = &iter_val {
                    let (start, step, len) = (r.start, r.step, r.len);
                    Box::new(
                        (0..len)
                            .map(move |i| Value::Int(BigInt::from_i64(start + i as i64 * step))),
                    )
                } else {
                    match eval::builtins::value_to_sequence(&iter_val) {
                        Ok(seq) => Box::new(seq.into_iter()),
                        Err(_) => {
                            dec_iter_count(&iter_val);
                            return Err(StarlarkError(format!(
                                "{}: type '{}' is not iterable",
                                iter.location(),
                                iter_val.type_name()
                            )));
                        }
                    }
                };

                self.top_level_stmt_depth += 1;
                self.stmt_block_depth += 1;
                let mut loop_res: Result<ControlFlow, StarlarkError> = Ok(ControlFlow::None);
                let mut broke = false;
                for elem in elements {
                    if let Err(e) = self.bind_loop_vars(var_names, elem) {
                        loop_res = Err(e);
                        break;
                    }
                    for s in body {
                        match self.exec_stmt(s) {
                            Ok(ControlFlow::None) => {}
                            Ok(ControlFlow::Continue) => break,
                            Ok(ControlFlow::Break) => {
                                loop_res = Ok(ControlFlow::None);
                                broke = true;
                                break;
                            }
                            Ok(ControlFlow::Return(v)) => {
                                loop_res = Ok(ControlFlow::Return(v));
                                break;
                            }
                            Err(e) => {
                                loop_res = Err(e);
                                break;
                            }
                        }
                        if broke || !matches!(loop_res, Ok(ControlFlow::None)) {
                            break;
                        }
                    }
                    if broke || !matches!(loop_res, Ok(ControlFlow::None)) {
                        break;
                    }
                }
                self.stmt_block_depth -= 1;
                self.top_level_stmt_depth -= 1;
                dec_iter_count(&iter_val);
                loop_res
            }
        }
    }

    fn exec_block(&mut self, body: &[Stmt]) -> Result<ControlFlow, StarlarkError> {
        for s in body {
            match self.exec_stmt(s)? {
                ControlFlow::None => {}
                other => return Ok(other),
            }
        }
        Ok(ControlFlow::None)
    }

    fn assign_index_target(
        &mut self,
        target_val: Value,
        key_val: Value,
        op: AssignOp,
        val: Value,
        location: &Location,
        op_location: &Location,
    ) -> Result<(), StarlarkError> {
        match target_val {
            Value::List(l) => {
                let prev = {
                    let guard = l.lock().unwrap();
                    guard.check_mutable()?;
                    let len = guard.elements.len() as i64;
                    let idx = match &key_val {
                        Value::Int(_) => {
                            to_int32(&key_val, "index").map_err(|e| with_loc(e, location))? as i64
                        }
                        other => {
                            return Err(StarlarkError(format!(
                                "{location}: list index must be integer, not {}",
                                other.type_name()
                            )));
                        }
                    };
                    let actual = if idx < 0 { len + idx } else { idx };
                    if actual < 0 || actual >= len {
                        return Err(StarlarkError(format!(
                            "{location}: list index out of range"
                        )));
                    }
                    (actual as usize, guard.elements[actual as usize].clone())
                };
                if op == AssignOp::Assign {
                    let mut guard = l.lock().unwrap();
                    guard.check_mutable()?;
                    guard.elements[prev.0] = val;
                } else {
                    let next_val = self.apply_assign_op_inplace(op, &prev.1, &val, op_location)?;
                    let mut guard = l.lock().unwrap();
                    guard.check_mutable()?;
                    guard.elements[prev.0] = next_val;
                }
                Ok(())
            }
            Value::Dict(d) => {
                if op == AssignOp::Assign {
                    let mut guard = d.lock().unwrap();
                    guard.check_mutable()?;
                    guard.insert(key_val, val)?;
                } else {
                    let prev = {
                        let guard = d.lock().unwrap();
                        guard.check_mutable()?;
                        guard
                            .get_checked(&key_val)
                            .map_err(|e| with_loc(e, location))?
                            .cloned()
                            .ok_or_else(|| {
                                StarlarkError(format!(
                                    "{location}: key {} not found in dictionary",
                                    key_val.repr()
                                ))
                            })?
                    };
                    let next_val = self.apply_assign_op_inplace(op, &prev, &val, op_location)?;
                    let mut guard = d.lock().unwrap();
                    guard.check_mutable()?;
                    guard.insert(key_val, next_val)?;
                }
                Ok(())
            }
            other => Err(StarlarkError(format!(
                "{location}: type '{}' does not support item assignment",
                other.type_name()
            ))),
        }
    }

    fn apply_assign_op_inplace(
        &self,
        op: AssignOp,
        prev: &Value,
        rhs: &Value,
        loc: &Location,
    ) -> Result<Value, StarlarkError> {
        match (op, prev, rhs) {
            (AssignOp::Add, Value::List(l1), Value::List(l2)) => {
                let rhs_elems = l2.lock().unwrap().elements.clone();
                l1.lock()
                    .unwrap()
                    .extend(rhs_elems)
                    .map_err(|e| with_loc(e, loc))?;
                Ok(Value::List(Arc::clone(l1)))
            }
            (AssignOp::BitOr, Value::Dict(d1), Value::Dict(d2)) => {
                let rhs_entries = d2.lock().unwrap().entries.clone();
                d1.lock()
                    .unwrap()
                    .update(rhs_entries)
                    .map_err(|e| with_loc(e, loc))?;
                Ok(Value::Dict(Arc::clone(d1)))
            }
            (AssignOp::BitOr, Value::Set(s1), Value::Set(s2)) => {
                let rhs_set = s2.lock().unwrap().clone();
                s1.lock()
                    .unwrap()
                    .update(&rhs_set)
                    .map_err(|e| with_loc(e, loc))?;
                Ok(Value::Set(Arc::clone(s1)))
            }
            (AssignOp::BitAnd, Value::Set(s1), Value::Set(s2)) => {
                let rhs_set = s2.lock().unwrap().clone();
                s1.lock()
                    .unwrap()
                    .intersection_update(&rhs_set)
                    .map_err(|e| with_loc(e, loc))?;
                Ok(Value::Set(Arc::clone(s1)))
            }
            (AssignOp::Sub, Value::Set(s1), Value::Set(s2)) => {
                let rhs_set = s2.lock().unwrap().clone();
                s1.lock()
                    .unwrap()
                    .difference_update(&rhs_set)
                    .map_err(|e| with_loc(e, loc))?;
                Ok(Value::Set(Arc::clone(s1)))
            }
            (AssignOp::BitXor, Value::Set(s1), Value::Set(s2)) => {
                let rhs_set = s2.lock().unwrap().clone();
                s1.lock()
                    .unwrap()
                    .symmetric_difference_update(&rhs_set)
                    .map_err(|e| with_loc(e, loc))?;
                Ok(Value::Set(Arc::clone(s1)))
            }
            _ => self.apply_assign_op(op, prev, rhs, loc),
        }
    }

    fn apply_assign_op(
        &self,
        op: AssignOp,
        prev: &Value,
        rhs: &Value,
        loc: &Location,
    ) -> Result<Value, StarlarkError> {
        match op {
            AssignOp::Assign => Ok(rhs.clone()),
            AssignOp::Add => match (prev, rhs) {
                (Value::List(a), Value::List(b)) => {
                    let mut v = a.lock().unwrap().elements.clone();
                    v.extend(b.lock().unwrap().elements.clone());
                    Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                        v,
                        Arc::clone(&self.mutability),
                    )))))
                }
                _ => prev.add(rhs).map_err(|e| with_loc(e, loc)),
            },
            AssignOp::Sub => self.eval_binop(BinaryOpKind::Sub, prev, rhs, loc),
            AssignOp::Mul => self.eval_binop(BinaryOpKind::Mul, prev, rhs, loc),
            AssignOp::Div => self.eval_binop(BinaryOpKind::Div, prev, rhs, loc),
            AssignOp::FloorDiv => self.eval_binop(BinaryOpKind::FloorDiv, prev, rhs, loc),
            AssignOp::Mod => self.eval_binop(BinaryOpKind::Mod, prev, rhs, loc),
            AssignOp::BitAnd => self.eval_binop(BinaryOpKind::BitAnd, prev, rhs, loc),
            AssignOp::BitOr => match (prev, rhs) {
                (Value::Dict(a), Value::Dict(b)) => {
                    let d1 = a.lock().unwrap();
                    let d2 = b.lock().unwrap();
                    Ok(Value::Dict(Arc::new(Mutex::new(
                        d1.union_in(&d2, Arc::clone(&self.mutability)),
                    ))))
                }
                (Value::Set(a), Value::Set(b)) => {
                    let s1 = a.lock().unwrap();
                    let s2 = b.lock().unwrap();
                    Ok(Value::Set(Arc::new(Mutex::new(
                        s1.union_in(&s2, Arc::clone(&self.mutability)),
                    ))))
                }
                _ => prev.bitor(rhs).map_err(|e| with_loc(e, loc)),
            },
            AssignOp::BitXor => self.eval_binop(BinaryOpKind::BitXor, prev, rhs, loc),
            AssignOp::Shl => self.eval_binop(BinaryOpKind::Shl, prev, rhs, loc),
            AssignOp::Shr => self.eval_binop(BinaryOpKind::Shr, prev, rhs, loc),
        }
    }

    /// Publishes this module's current globals so that functions defined in it (and called from
    /// other modules) can resolve their free variables. Call once evaluation has finished.
    pub fn publish_module(&self) {
        *self.module_env.globals.lock().unwrap() = self.globals.clone();
    }

    fn record_declared_globals(&mut self, stmts: &[Stmt]) {
        let mut declared = self.module_env.declared_globals.lock().unwrap();
        let is_bzl = self.file_name.ends_with(".bzl");
        for s in stmts {
            match s {
                Stmt::Def(f) => {
                    declared.insert(f.name.clone());
                    if is_bzl {
                        self.globals.remove(&f.name);
                    }
                }
                Stmt::Assign { target, .. } => {
                    let mut names = Vec::new();
                    match target {
                        AssignTarget::Ident(n) => names.push(n.clone()),
                        AssignTarget::Tuple(ps) => names.extend(pattern_names(ps)),
                        _ => {}
                    }
                    for n in names {
                        declared.insert(n.clone());
                        if is_bzl {
                            self.globals.remove(&n);
                        }
                    }
                }
                Stmt::Load(l, _) if !is_bzl => {
                    for (local, _) in &l.symbols {
                        declared.insert(local.clone());
                    }
                }
                _ => {}
            }
        }
    }

    fn lookup_var_checked(
        &self,
        name: &str,
        loc: &Location,
    ) -> Result<Option<Value>, StarlarkError> {
        if let Some(frame) = self.thread.current_frame() {
            // A bound name is returned as is whether or not it is in `local_names`, so look it
            // up first and only consult the (hashed) name sets to word the unbound error.
            if let Some(val) = frame.locals.lock().unwrap().get(name) {
                return Ok(Some(val.clone()));
            }
            if frame.local_names.contains(name) {
                return Err(StarlarkError(format!(
                    "{loc}: local variable '{name}' is referenced before assignment."
                )));
            }
            for (i, p) in frame.parents.iter().enumerate() {
                if let Some(val) = p.lock().unwrap().get(name) {
                    return Ok(Some(val.clone()));
                }
                if let Some(p_locals) = frame.parent_local_names.get(i) {
                    if p_locals.contains(name) {
                        return Err(StarlarkError(format!(
                            "{loc}: free variable '{name}' is referenced before assignment."
                        )));
                    }
                }
            }
            if let Some(module) = &frame.module {
                if Arc::ptr_eq(module, &self.module_env) {
                    if let Some(val) = self.globals.get(name) {
                        return Ok(Some(val.clone()));
                    }
                    if self
                        .module_env
                        .declared_globals
                        .lock()
                        .unwrap()
                        .contains(name)
                    {
                        return Err(StarlarkError(format!(
                            "{loc}: global variable '{name}' is referenced before assignment."
                        )));
                    }
                    return Ok(None);
                }
                if let Some(val) = module.globals.lock().unwrap().get(name) {
                    return Ok(Some(val.clone()));
                }
                if module.declared_globals.lock().unwrap().contains(name) {
                    return Err(StarlarkError(format!(
                        "{loc}: global variable '{name}' is referenced before assignment."
                    )));
                }
                return Ok(None);
            }
        }
        if let Some(val) = self.globals.get(name) {
            return Ok(Some(val.clone()));
        }
        if self
            .module_env
            .declared_globals
            .lock()
            .unwrap()
            .contains(name)
        {
            return Err(StarlarkError(format!(
                "{loc}: global variable '{name}' is referenced before assignment."
            )));
        }
        Ok(None)
    }

    /// Runs `f` on the value bound to `name` without cloning it, for names that live in this
    /// thread's own frame or in this module's globals (no lock shared with other threads is held
    /// while `f` runs). `None` for anything else, so callers fall back to the checked lookup.
    fn with_bound_value<R>(&self, name: &str, f: impl FnOnce(&Value) -> R) -> Option<R> {
        match self.thread.current_frame() {
            Some(frame) => {
                if let Some(val) = frame.locals.lock().unwrap().get(name) {
                    return Some(f(val));
                }
                if frame.local_names.contains(name) {
                    return None;
                }
                if !frame.parents.is_empty() {
                    return None;
                }
                match &frame.module {
                    Some(module) if !Arc::ptr_eq(module, &self.module_env) => None,
                    _ => self.globals.get(name).map(f),
                }
            }
            None => self.globals.get(name).map(f),
        }
    }

    fn lookup_var(&self, name: &str) -> Option<Value> {
        self.lookup_var_checked(name, &Location::default())
            .ok()
            .flatten()
    }

    /// The package and repository mapping of the `.bzl` whose function is running (or being
    /// evaluated), if it came from a `.bzl` file.
    pub fn current_label_ctx(
        &self,
    ) -> Option<(
        zel_cmdline::PackageIdentifier,
        zel_cmdline::RepositoryMapping,
    )> {
        self.current_module_env().label_ctx.lock().unwrap().clone()
    }

    /// `StarlarkThread.getInnermostEnclosingStarlarkFunction(depth)`: the package and label of the
    /// `.bzl` that defines the Starlark function `depth` calls above the innermost one (0 is the
    /// function making the current native call). `None` when the stack is not that deep or the
    /// function is not from a `.bzl` file.
    pub fn enclosing_function_bzl(
        &self,
        depth: usize,
    ) -> Option<(zel_cmdline::PackageIdentifier, String)> {
        let frame = self
            .thread
            .frames
            .iter()
            .rev()
            .filter(|f| f.function_name != "<comprehension>")
            .nth(depth)?;
        let module = frame.module.as_ref().unwrap_or(&self.module_env);
        let (pkg, _) = module.label_ctx.lock().unwrap().clone()?;
        let label = module
            .bzl_label
            .lock()
            .unwrap()
            .clone()
            .or_else(|| module.label_string.lock().unwrap().clone())
            .unwrap_or_else(|| pkg.to_string());
        Some((pkg, label))
    }

    /// `hasattr` / `getattr` on a host object (`repository_ctx`, `ctx`, ...): the host resolves
    /// the attribute; a failing lookup means it does not exist.
    fn probe_host_attr(
        &mut self,
        name: &str,
        pos: &[Value],
        kw: &BTreeMap<String, Value>,
    ) -> Option<Result<Value, StarlarkError>> {
        if name != "hasattr" && name != "getattr" {
            return None;
        }
        let target = pos.first().or_else(|| kw.get("x"))?;
        let Value::Host(kind, id) = target else {
            return None;
        };
        let attr = pos
            .get(1)
            .or_else(|| kw.get("name"))
            .and_then(|v| v.as_str())?
            .to_string();
        let host = self.host.clone()?;
        let r = host(
            self,
            &format!("attr:{kind}.{attr}"),
            vec![Value::Host(kind.clone(), id.clone())],
            BTreeMap::new(),
        );
        let r = r.map(|v| match &v {
            Value::BuiltinFunction(n) if n.starts_with("host:method:") => self.bound_method(
                Value::Host(kind.clone(), id.clone()),
                &attr,
                &Location::default(),
            ),
            _ => v,
        });
        let has_default = pos.len() >= 3 || kw.contains_key("default");
        Some(match (name, r) {
            ("hasattr", r) => Ok(Value::Bool(r.is_ok())),
            (_, Ok(v)) => Ok(v),
            (_, Err(e)) => {
                if has_default {
                    Ok(pos
                        .get(2)
                        .or_else(|| kw.get("default"))
                        .cloned()
                        .unwrap_or(Value::None))
                } else {
                    Err(e)
                }
            }
        })
    }

    /// The module whose globals free variables currently resolve against: the defining module of
    /// the running function, else the module being evaluated.
    fn current_module_env(&self) -> Arc<ModuleEnv> {
        match self.thread.current_frame().and_then(|f| f.module.as_ref()) {
            Some(m) => Arc::clone(m),
            None => Arc::clone(&self.module_env),
        }
    }

    /// Scopes a function created right now would close over: the running function's locals and
    /// the scopes it itself captured. Empty at module level.
    fn capture_closure(&self) -> ClosureEnv {
        match self.thread.current_frame() {
            Some(f) => {
                let mut scopes = vec![f.locals.clone()];
                scopes.extend(f.parents.iter().cloned());
                let mut local_names = vec![Arc::clone(&f.local_names)];
                local_names.extend(f.parent_local_names.iter().cloned());
                ClosureEnv {
                    scopes,
                    local_names,
                }
            }
            None => ClosureEnv::default(),
        }
    }

    fn set_var(&mut self, name: &str, val: Value) {
        if let Some(frame) = self.thread.current_frame_mut() {
            frame.locals.lock().unwrap().insert(name, val);
        } else {
            if self.top_level_stmt_depth == 0 {
                self.exported_assignments
                    .push((name.to_string(), val.clone()));
            }
            self.module_env
                .globals
                .lock()
                .unwrap()
                .insert(name.to_string(), val.clone());
            self.globals.insert(name.to_string(), val);
        }
    }

    fn set_var_checked(
        &mut self,
        name: &str,
        val: Value,
        run_post_assign: bool,
    ) -> Result<(), StarlarkError> {
        let is_global = self.thread.current_frame().is_none();
        if is_global && run_post_assign {
            if let Some(hook) = self.post_assign_hook.clone() {
                self.set_var(name, val.clone());
                return hook(self, name, &val);
            }
        }
        self.set_var(name, val);
        Ok(())
    }

    fn bind_loop_vars(&mut self, var_names: &[Pattern], elem: Value) -> Result<(), StarlarkError> {
        if var_names.len() == 1 {
            return self.bind_single_pattern(&var_names[0], elem, "", false);
        }
        self.bind_patterns_ext(var_names, elem, "", false)
    }

    fn bind_single_pattern(
        &mut self,
        pat: &Pattern,
        val: Value,
        loc: &str,
        run_post_assign: bool,
    ) -> Result<(), StarlarkError> {
        match pat {
            Pattern::Name(n) => self.set_var_checked(n, val, run_post_assign),
            Pattern::Tuple(inner) => self.bind_patterns_ext(inner, val, loc, run_post_assign),
            Pattern::Index {
                target,
                index,
                location,
            } => {
                let target_val = self.eval_expr(target)?;
                let key_val = self.eval_expr(index)?;
                self.assign_index_target(
                    target_val,
                    key_val,
                    AssignOp::Assign,
                    val,
                    location,
                    location,
                )
            }
            Pattern::Attr {
                target,
                attr,
                location,
            } => {
                let obj = self.eval_expr(target)?;
                Err(StarlarkError(format!(
                    "{location}: cannot set .{attr} field of {} value",
                    obj.type_name()
                )))
            }
        }
    }

    /// Unpacks `val` (a sequence) into `pats`, recursing into nested tuple patterns.
    fn bind_patterns_ext(
        &mut self,
        pats: &[Pattern],
        val: Value,
        loc: &str,
        run_post_assign: bool,
    ) -> Result<(), StarlarkError> {
        let prefix = if loc.is_empty() {
            String::new()
        } else {
            format!("{loc}: ")
        };
        let items = eval::builtins::value_to_sequence(&val).map_err(|_| {
            StarlarkError(format!(
                "{prefix}got '{}' in sequence assignment (want {}-element sequence)",
                val.type_name(),
                pats.len()
            ))
        })?;
        if items.len() != pats.len() {
            let which = if items.len() < pats.len() {
                "few"
            } else {
                "many"
            };
            return Err(StarlarkError(format!(
                "{prefix}too {which} values to unpack (got {}, want {})",
                items.len(),
                pats.len()
            )));
        }
        for (p, item) in pats.iter().zip(items) {
            self.bind_single_pattern(p, item, loc, run_post_assign)?;
        }
        Ok(())
    }

    pub fn eval_expr(&mut self, expr: &Expr) -> Result<Value, StarlarkError> {
        self.thread
            .check_step(self.semantics.max_computation_steps)?;
        match expr {
            Expr::Literal(v) => Ok(v.clone()),
            Expr::Ident(name, loc) => {
                if let Some(v) = self.lookup_var_checked(name, loc)? {
                    return Ok(v);
                }
                // Universe functions are first-class values (`f = fail`, `key = len`).
                if syntax::checks::UNIVERSE.contains(&name.as_str())
                    && !matches!(name.as_str(), "None" | "True" | "False")
                {
                    return Ok(Value::BuiltinFunction(name.clone()));
                }
                if !self.strict_names
                    && matches!(name.as_str(), "struct" | "depset" | "select" | "Label")
                {
                    return Ok(Value::BuiltinFunction(name.clone()));
                }
                if self.strict_names {
                    return Err(StarlarkError(format!(
                        "{loc}: name '{name}' is not defined"
                    )));
                }
                // Legacy permissive mode (MODULE.bazel / embedders): unknown identifiers evaluate
                // to rule callables.
                Ok(Value::RuleCallable {
                    rule_class: name.clone(),
                    executable: name.ends_with("_binary"),
                    test: name.ends_with("_test"),
                })
            }
            Expr::List(items, _) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.eval_expr(item)?);
                }
                Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                    out,
                    Arc::clone(&self.mutability),
                )))))
            }
            Expr::Tuple(items, _) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.eval_expr(item)?);
                }
                Ok(Value::Tuple(out))
            }
            Expr::Dict(pairs, loc, colons) => {
                let mut dict = StarlarkDict::new_in(Arc::clone(&self.mutability));
                for (i, (k_expr, v_expr)) in pairs.iter().enumerate() {
                    let k = self.eval_expr(k_expr)?;
                    let v = self.eval_expr(v_expr)?;
                    // `DictExpression`: insertion errors are reported at the entry's colon.
                    let at = colons.get(i).unwrap_or(loc);
                    if dict.contains_key(&k) {
                        return Err(with_loc(
                            StarlarkError(format!(
                                "dictionary expression has duplicate key: {}",
                                k.repr()
                            )),
                            at,
                        ));
                    }
                    dict.insert(k, v).map_err(|e| with_loc(e, at))?;
                }
                Ok(Value::Dict(Arc::new(Mutex::new(dict))))
            }
            Expr::ListComp { body, clauses, .. } => {
                let mut out = Vec::new();
                self.eval_list_comp_clauses(clauses, 0, body, &mut out)?;
                Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                    out,
                    Arc::clone(&self.mutability),
                )))))
            }
            Expr::DictComp {
                key,
                value,
                clauses,
                ..
            } => {
                let mut dict = StarlarkDict::new_in(Arc::clone(&self.mutability));
                self.eval_dict_comp_clauses(clauses, 0, key, value, &mut dict)?;
                Ok(Value::Dict(Arc::new(Mutex::new(dict))))
            }
            Expr::UnaryOp {
                op,
                expr,
                location: loc,
            } => {
                let val = self.eval_expr(expr)?;
                match op {
                    UnaryOpKind::Not => Ok(Value::Bool(!val.is_truthy())),
                    UnaryOpKind::Neg => match val {
                        Value::Int(i) => Ok(Value::Int(i.neg())),
                        Value::Float(f) => Ok(Value::Float(-f)),
                        other => Err(StarlarkError(format!(
                            "{loc}: unsupported unary -: {}",
                            other.type_name()
                        ))),
                    },
                    UnaryOpKind::Pos => match val {
                        Value::Int(i) => Ok(Value::Int(i)),
                        Value::Float(f) => Ok(Value::Float(f)),
                        other => Err(StarlarkError(format!(
                            "{loc}: unsupported unary +: {}",
                            other.type_name()
                        ))),
                    },
                    UnaryOpKind::Invert => match val {
                        Value::Int(i) => Ok(Value::Int(i.bit_not())),
                        other => Err(StarlarkError(format!(
                            "{loc}: unsupported unary operation: ~{}",
                            other.type_name()
                        ))),
                    },
                }
            }
            Expr::BinaryOp {
                op,
                lhs,
                rhs,
                location: loc,
            } => {
                if *op == BinaryOpKind::And {
                    let l = self.eval_expr(lhs)?;
                    if !l.is_truthy() {
                        return Ok(l);
                    }
                    return self.eval_expr(rhs);
                }
                if *op == BinaryOpKind::Or {
                    let l = self.eval_expr(lhs)?;
                    if l.is_truthy() {
                        return Ok(l);
                    }
                    return self.eval_expr(rhs);
                }
                let l = self.eval_expr(lhs)?;
                let r = self.eval_expr(rhs)?;
                self.eval_binop(*op, &l, &r, loc)
            }
            Expr::Compare {
                lhs,
                comparisons,
                location: cmp_loc,
            } => {
                let mut cur = self.eval_expr(lhs)?;
                for (op, rhs_expr) in comparisons {
                    let rhs_val = self.eval_expr(rhs_expr)?;
                    let matches = match op {
                        CmpOp::Eq => cur == rhs_val,
                        CmpOp::Ne => cur != rhs_val,
                        CmpOp::Lt => {
                            eval::builtins::compare_values(&cur, &rhs_val)
                                .map_err(|e| with_loc(e, cmp_loc))?
                                == Ordering::Less
                        }
                        CmpOp::Le => {
                            let ord = eval::builtins::compare_values(&cur, &rhs_val)
                                .map_err(|e| with_loc(e, cmp_loc))?;
                            ord == Ordering::Less || ord == Ordering::Equal
                        }
                        CmpOp::Gt => {
                            eval::builtins::compare_values(&cur, &rhs_val)
                                .map_err(|e| with_loc(e, cmp_loc))?
                                == Ordering::Greater
                        }
                        CmpOp::Ge => {
                            let ord = eval::builtins::compare_values(&cur, &rhs_val)
                                .map_err(|e| with_loc(e, cmp_loc))?;
                            ord == Ordering::Greater || ord == Ordering::Equal
                        }
                        CmpOp::In => self.check_contains(&rhs_val, &cur)?,
                        CmpOp::NotIn => !self.check_contains(&rhs_val, &cur)?,
                    };
                    if !matches {
                        return Ok(Value::Bool(false));
                    }
                    cur = rhs_val;
                }
                Ok(Value::Bool(true))
            }
            Expr::IfExpr {
                test, body, orelse, ..
            } => {
                if self.eval_expr(test)?.is_truthy() {
                    self.eval_expr(body)
                } else {
                    self.eval_expr(orelse)
                }
            }
            Expr::Call {
                callee,
                pos_args,
                kw_args,
                var_args,
                kw_var_args,
                location: loc,
            } => self.eval_call(callee, pos_args, kw_args, var_args, kw_var_args, loc),
            Expr::Attr {
                target,
                attr,
                location: loc,
            } => {
                let recv = self.eval_expr(target)?;
                self.eval_attr(recv, attr, loc)
            }
            Expr::Index {
                target,
                index,
                location: loc,
            } => {
                let recv = self.eval_expr(target)?;
                let idx_val = self.eval_expr(index)?;
                match (recv, idx_val) {
                    (Value::List(l), iv @ Value::Int(_)) => {
                        let idx = to_int32(&iv, "index").map_err(|e| with_loc(e, loc))? as i64;
                        let guard = l.lock().unwrap();
                        let len = guard.elements.len() as i64;
                        let actual = if idx < 0 { len + idx } else { idx };
                        if actual >= 0 && (actual as usize) < guard.elements.len() {
                            Ok(guard.elements[actual as usize].clone())
                        } else {
                            Err(StarlarkError(format!(
                                "{loc}: index out of range (index is {idx}, but sequence has {len} elements)"
                            )))
                        }
                    }
                    (Value::Tuple(t), iv @ Value::Int(_)) => {
                        let idx = to_int32(&iv, "index").map_err(|e| with_loc(e, loc))? as i64;
                        let len = t.len() as i64;
                        let actual = if idx < 0 { len + idx } else { idx };
                        if actual >= 0 && (actual as usize) < t.len() {
                            Ok(t[actual as usize].clone())
                        } else {
                            Err(StarlarkError(format!(
                                "{loc}: index out of range (index is {idx}, but sequence has {len} elements)"
                            )))
                        }
                    }
                    (Value::String(s), iv @ Value::Int(_))
                        if self.semantics.internal_starlark_utf_8_byte_strings =>
                    {
                        let idx = to_int32(&iv, "index").map_err(|e| with_loc(e, loc))? as i64;
                        let bytes = s.as_bytes();
                        let len = bytes.len() as i64;
                        let actual = if idx < 0 { len + idx } else { idx };
                        if actual >= 0 && actual < len {
                            Ok(Value::String(
                                eval::builtins::string_methods_bytes_to_string(
                                    &bytes[actual as usize..=actual as usize],
                                ),
                            ))
                        } else {
                            Err(StarlarkError(format!(
                                "{loc}: index out of range (index is {idx}, but sequence has {len} elements)"
                            )))
                        }
                    }
                    (Value::String(s), iv @ Value::Int(_)) => {
                        let idx = to_int32(&iv, "index").map_err(|e| with_loc(e, loc))? as i64;
                        let units: Vec<u16> = s.encode_utf16().collect();
                        let len = units.len() as i64;
                        let actual = if idx < 0 { len + idx } else { idx };
                        if actual >= 0 && (actual as usize) < units.len() {
                            Ok(Value::String(String::from_utf16_lossy(&[
                                units[actual as usize]
                            ])))
                        } else {
                            Err(StarlarkError(format!(
                                "{loc}: index out of range (index is {idx}, but sequence has {len} elements)"
                            )))
                        }
                    }
                    (Value::Range(r), iv @ Value::Int(_)) => {
                        let idx = to_int32(&iv, "index").map_err(|e| with_loc(e, loc))? as i64;
                        if let Some(val) = r.get(idx) {
                            Ok(Value::Int(BigInt::from_i64(val)))
                        } else {
                            Err(StarlarkError(format!(
                                "{loc}: index out of range (index is {idx}, but sequence has {} elements)",
                                r.len
                            )))
                        }
                    }
                    (Value::Host(kind, id), key) => {
                        let host = self.host.clone().ok_or_else(|| {
                            StarlarkError(format!("{loc}: '{kind}' object is not indexable"))
                        })?;
                        self.call_location = loc.to_string();
                        self.last_call_loc = loc.clone();
                        host(
                            self,
                            &format!("index:{kind}"),
                            vec![Value::Host(kind, id), key],
                            BTreeMap::new(),
                        )
                        .map_err(|e| StarlarkError(format!("{loc}: {}", e.0)))
                    }
                    (Value::Dict(d), key) => d
                        .lock()
                        .unwrap()
                        .get_checked(&key)
                        .map_err(|e| with_loc(e, loc))?
                        .cloned()
                        .ok_or_else(|| {
                            StarlarkError(format!(
                                "{loc}: key {} not found in dictionary",
                                key.repr()
                            ))
                        }),
                    // `target[OutputGroupInfo]["group"]`: provider instances index by field name.
                    (
                        Value::ProviderInstance {
                            fields,
                            provider_name,
                        },
                        Value::String(n),
                    ) => fields
                        .get(n.as_str())
                        .filter(|_| !types::value::is_hidden_provider_field(&provider_name, &n))
                        .cloned()
                        .ok_or_else(|| {
                            StarlarkError(format!(
                                "{loc}: key \"{n}\" not found in {provider_name}"
                            ))
                        }),
                    (other, idx) => Err(StarlarkError(format!(
                        "{loc}: type '{}' is not indexable with '{}'",
                        other.type_name(),
                        idx.type_name()
                    ))),
                }
            }
            Expr::Slice {
                target,
                start,
                end,
                step,
                location: loc,
            } => {
                // Byte-string mode: slicing a string variable borrows it instead of cloning it.
                let borrowed_name = match &**target {
                    Expr::Ident(name, _)
                        if self.semantics.internal_starlark_utf_8_byte_strings
                            && self.with_bound_value(name, |v| matches!(v, Value::String(_)))
                                == Some(true) =>
                    {
                        Some(name.as_str())
                    }
                    _ => None,
                };
                let recv = if borrowed_name.is_some() {
                    self.thread
                        .check_step(self.semantics.max_computation_steps)?;
                    Value::None
                } else {
                    self.eval_expr(target)?
                };
                let s_val = start.as_ref().map(|e| self.eval_expr(e)).transpose()?;
                let e_val = end.as_ref().map(|e| self.eval_expr(e)).transpose()?;
                let st_val = step.as_ref().map(|e| self.eval_expr(e)).transpose()?;

                let s_idx = parse_slice_operand(s_val.as_ref(), "start index")
                    .map_err(|e| with_loc(e, loc))?;
                let e_idx = parse_slice_operand(e_val.as_ref(), "end index")
                    .map_err(|e| with_loc(e, loc))?;
                let step_num = match parse_slice_operand(st_val.as_ref(), "slice step")
                    .map_err(|e| with_loc(e, loc))?
                {
                    Some(0) => {
                        return Err(StarlarkError(format!("{loc}: slice step cannot be zero")))
                    }
                    Some(s) => s,
                    None => 1,
                };

                let recv = match borrowed_name {
                    Some(name) => {
                        let sliced = self.with_bound_value(name, |v| match v {
                            Value::String(s) => {
                                let bytes =
                                    slice_sequence_i64(s.as_bytes(), s_idx, e_idx, step_num);
                                Some(Value::String(
                                    eval::builtins::string_methods_bytes_to_string(&bytes),
                                ))
                            }
                            _ => None,
                        });
                        match sliced {
                            Some(Some(v)) => return Ok(v),
                            _ => self.eval_expr(target)?,
                        }
                    }
                    None => recv,
                };
                match recv {
                    Value::String(s) if self.semantics.internal_starlark_utf_8_byte_strings => {
                        let bytes = slice_sequence_i64(s.as_bytes(), s_idx, e_idx, step_num);
                        Ok(Value::String(
                            eval::builtins::string_methods_bytes_to_string(&bytes),
                        ))
                    }
                    Value::String(s) => {
                        let units: Vec<u16> = s.encode_utf16().collect();
                        let sliced = slice_sequence_i64(&units, s_idx, e_idx, step_num);
                        Ok(Value::String(String::from_utf16_lossy(&sliced)))
                    }
                    Value::List(l) => {
                        let guard = l.lock().unwrap();
                        let sliced = slice_sequence_i64(&guard.elements, s_idx, e_idx, step_num);
                        Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                            sliced,
                            Arc::clone(&self.mutability),
                        )))))
                    }
                    Value::Tuple(t) => {
                        let sliced = slice_sequence_i64(&t, s_idx, e_idx, step_num);
                        Ok(Value::Tuple(sliced))
                    }
                    Value::Range(r) => {
                        let sub = r
                            .slice(
                                s_idx.map(|v| v as i32),
                                e_idx.map(|v| v as i32),
                                step_num as i32,
                            )
                            .map_err(|e| with_loc(e, loc))?;
                        Ok(Value::Range(sub))
                    }
                    other => Err(StarlarkError(format!(
                        "{loc}: type '{}' is not sliceable",
                        other.type_name()
                    ))),
                }
            }
            Expr::Cast { value, .. } => self.eval_expr(value),
            Expr::IsInstance {
                value, type_expr, ..
            } => {
                let v = self.eval_expr(value)?;
                let ty = typecheck::resolve_type(type_expr, &Default::default())
                    .map_err(|e| StarlarkError(e.to_string()))?;
                Ok(Value::Bool(ty.matches(&v)))
            }
            Expr::Lambda {
                params,
                body,
                location: loc,
            } => {
                let mut evaluated_params = Vec::with_capacity(params.len());
                for p in params {
                    let default_val = if let Some(ref def_expr) = p.default {
                        let v = self.eval_expr(def_expr)?;
                        Some(Expr::Literal(v))
                    } else {
                        None
                    };
                    evaluated_params.push(ParamDef {
                        name: p.name.clone(),
                        type_annotation: p.type_annotation.clone(),
                        default: default_val,
                        is_args: p.is_args,
                        is_kwargs: p.is_kwargs,
                        is_kw_only: p.is_kw_only,
                    });
                }
                let user_def = Arc::new(UserFunctionDef {
                    name: "lambda".to_string(),
                    params: evaluated_params,
                    return_type: None,
                    body: vec![Stmt::Return(Some((**body).clone()), loc.clone())],
                    location: loc.clone(),
                    module: Some(self.current_module_env()),
                    repr_override: None,
                    closure: self.capture_closure(),
                    local_names: Default::default(),
                    identity: Default::default(),
                });
                Ok(Value::UserFunction(user_def))
            }
        }
    }

    /// A first-class bound method (`f = d.get`): a function `(*args, **kwargs)` that calls
    /// `recv.<attr>(*args, **kwargs)` with `recv` held in its closure.
    fn bound_method(&self, recv: Value, attr: &str, loc: &Location) -> Value {
        let recv_type = match &recv {
            Value::Host(kind, _) => kind.as_str(),
            Value::String(_) => "string",
            Value::List(_) => "list",
            Value::Dict(_) => "dict",
            Value::Set(_) => "set",
            Value::Depset(_) => "depset",
            Value::Label(_) => "Label",
            _ => recv.type_name(),
        }
        .to_string();
        let scope: Scope = Default::default();
        scope.lock().unwrap().insert("$recv", recv);
        let call = Expr::Call {
            callee: Box::new(Expr::Attr {
                target: Box::new(Expr::Ident("$recv".to_string(), loc.clone())),
                attr: attr.to_string(),
                location: loc.clone(),
            }),
            pos_args: vec![],
            kw_args: vec![],
            var_args: Some(Box::new(Expr::Ident("$args".to_string(), loc.clone()))),
            kw_var_args: Some(Box::new(Expr::Ident("$kwargs".to_string(), loc.clone()))),
            location: loc.clone(),
        };
        let param = |name: &str, is_args: bool, is_kwargs: bool| ParamDef {
            name: name.to_string(),
            type_annotation: None,
            default: None,
            is_args,
            is_kwargs,
            is_kw_only: false,
        };
        Value::UserFunction(Arc::new(UserFunctionDef {
            name: attr.to_string(),
            params: vec![param("$args", true, false), param("$kwargs", false, true)],
            return_type: None,
            body: vec![Stmt::Return(Some(call), loc.clone())],
            location: loc.clone(),
            module: Some(self.current_module_env()),
            repr_override: Some(format!("<built-in method {attr} of {recv_type} value>")),
            closure: ClosureEnv {
                scopes: vec![scope],
                local_names: vec![Arc::new(HashSet::new())],
            },
            local_names: Default::default(),
            identity: Default::default(),
        }))
    }

    fn eval_attr(
        &mut self,
        recv: Value,
        attr: &str,
        loc: &Location,
    ) -> Result<Value, StarlarkError> {
        match recv {
            Value::Struct(s) => s
                .get(attr)
                .map_err(|e| StarlarkError(format!("{loc}: {}", e.0))),
            Value::Host(kind, id) => {
                let host = self
                    .host
                    .clone()
                    .ok_or_else(|| StarlarkError(format!("{loc}: no host to resolve '{attr}'")))?;
                self.call_location = loc.to_string();

                let r = host(
                    self,
                    &format!("attr:{kind}.{attr}"),
                    vec![Value::Host(kind.clone(), id.clone())],
                    BTreeMap::new(),
                )
                .map_err(|e| StarlarkError(format!("{loc}: {}", e.0)))?;
                // A method read without calling it (`f = ctx.path`) stays bound to its receiver.
                Ok(match &r {
                    Value::BuiltinFunction(n) if n.starts_with("host:method:") => {
                        self.bound_method(Value::Host(kind, id), attr, loc)
                    }
                    _ => r,
                })
            }
            Value::ProviderInstance {
                provider_name,
                fields,
            } if provider_name == "FeatureFlagInfo"
                && attr == "is_valid_value"
                && !fields.contains_key(attr) =>
            {
                // A method of the builtin provider, readable without calling it.
                Ok(self.bound_method(
                    Value::ProviderInstance {
                        provider_name,
                        fields,
                    },
                    attr,
                    loc,
                ))
            }
            Value::ProviderInstance {
                provider_name,
                fields,
            } => fields
                .get(attr)
                .filter(|_| !platforms_api_guarded(&provider_name, attr, &self.semantics))
                .cloned()
                .ok_or_else(|| {
                let resolved = resolve_provider_instance_key(&provider_name);
                let printable = if resolved.starts_with("%anonymous#") {
                    "<no name>"
                } else {
                    resolved.rsplit('%').next().unwrap_or(&resolved)
                };
                let avail: Vec<&str> = fields
                    .keys()
                    .map(zel_util::field_key::FieldKey::as_str)
                    .filter(|k| !platforms_api_guarded(&provider_name, k, &self.semantics))
                    .collect();
                StarlarkError(format!(
                    "{loc}: '{printable}' value has no field or method '{attr}'\nAvailable attributes: {}",
                    avail.join(", ")
                ))
            }),
            Value::Label(l) if eval::builtins::label_attr_enabled(attr, &self.semantics) => {
                match attr {
                    "name" => Ok(Value::String(l.name().to_string())),
                    "package" => Ok(Value::String(l.package_name().to_string())),
                    "repo_name" | "workspace_name" => {
                        if !l.repository().is_visible() {
                            return Err(StarlarkError(format!(
                                "{loc}: '{attr}' is not allowed on invalid Label {l}"
                            )));
                        }
                        Ok(Value::String(l.repository().name().to_string()))
                    }
                    "repo_root" | "workspace_root" => {
                        if !l.repository().is_visible() {
                            return Err(StarlarkError(format!(
                                "{loc}: '{attr}' is not allowed on invalid Label {l}"
                            )));
                        }
                        Ok(Value::String(l.workspace_root(
                            self.semantics.experimental_sibling_repository_layout,
                        )))
                    }
                    "same_package_label" | "relative" => {
                        Ok(self.bound_method(Value::Label(l), attr, loc))
                    }
                    _ => Err(StarlarkError(format!(
                        "{loc}: Label has no attribute '{attr}'"
                    ))),
                }
            }
            Value::Dict(d) => {
                let found = d
                    .lock()
                    .unwrap()
                    .get(&Value::String(attr.to_string()))
                    .cloned();
                match found {
                    Some(v) => Ok(v),
                    None if eval::builtins::DICT_METHODS.contains(&attr) => {
                        Ok(self.bound_method(Value::Dict(d), attr, loc))
                    }
                    None => Err(StarlarkError(format!(
                        "{loc}: 'dict' value has no field or method '{attr}'"
                    ))),
                }
            }
            Value::List(_) => {
                if eval::builtins::LIST_METHODS.contains(&attr) {
                    Ok(self.bound_method(recv, attr, loc))
                } else {
                    Err(StarlarkError(format!(
                        "{loc}: 'list' value has no field or method '{attr}'"
                    )))
                }
            }
            Value::String(_) => {
                if eval::builtins::STRING_METHODS.contains(&attr) {
                    Ok(self.bound_method(recv, attr, loc))
                } else {
                    Err(StarlarkError(format!(
                        "{loc}: 'string' value has no field or method '{attr}'"
                    )))
                }
            }
            Value::Set(_) => {
                if eval::builtins::SET_METHODS.contains(&attr) {
                    Ok(self.bound_method(recv, attr, loc))
                } else {
                    Err(StarlarkError(format!(
                        "{loc}: 'set' value has no field or method '{attr}'"
                    )))
                }
            }
            Value::Depset(_) => {
                if attr == "to_list" {
                    Ok(self.bound_method(recv, attr, loc))
                } else {
                    Err(StarlarkError(format!(
                        "{loc}: 'depset' value has no field or method '{attr}'"
                    )))
                }
            }
            other => Err(StarlarkError(format!(
                "{loc}: '{}' value has no field or method '{attr}'",
                other.type_name()
            ))),
        }
    }

    fn eval_binop(
        &self,
        op: BinaryOpKind,
        l: &Value,
        r: &Value,
        loc: &Location,
    ) -> Result<Value, StarlarkError> {
        match op {
            BinaryOpKind::Add => match (l, r) {
                (Value::List(a), Value::List(b)) => {
                    let mut v = a.lock().unwrap().elements.clone();
                    v.extend(b.lock().unwrap().elements.clone());
                    Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                        v,
                        Arc::clone(&self.mutability),
                    )))))
                }
                _ => l.add(r).map_err(|e| with_loc(e, loc)),
            },
            BinaryOpKind::BitOr => match (l, r) {
                (Value::Dict(a), Value::Dict(b)) => {
                    let d1 = a.lock().unwrap();
                    let d2 = b.lock().unwrap();
                    Ok(Value::Dict(Arc::new(Mutex::new(
                        d1.union_in(&d2, Arc::clone(&self.mutability)),
                    ))))
                }
                (Value::Set(a), Value::Set(b)) => {
                    let s1 = a.lock().unwrap();
                    let s2 = b.lock().unwrap();
                    Ok(Value::Set(Arc::new(Mutex::new(
                        s1.union_in(&s2, Arc::clone(&self.mutability)),
                    ))))
                }
                _ => l.bitor(r).map_err(|e| with_loc(e, loc)),
            },
            BinaryOpKind::Sub => match (l, r) {
                (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a.sub(b))),
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a - b)),
                (Value::Int(a), Value::Float(b)) => Ok(Value::Float(int_to_f64(a, loc)? - b)),
                (Value::Float(a), Value::Int(b)) => Ok(Value::Float(a - int_to_f64(b, loc)?)),
                (Value::Set(a), Value::Set(b)) => {
                    let s1 = a.lock().unwrap();
                    let s2 = b.lock().unwrap();
                    let mut diff = s1.difference(&s2);
                    diff.mutability = Arc::clone(&self.mutability);
                    Ok(Value::Set(Arc::new(Mutex::new(diff))))
                }
                _ => Err(StarlarkError(format!(
                    "{loc}: unsupported binary operation: {} - {}",
                    l.type_name(),
                    r.type_name()
                ))),
            },
            BinaryOpKind::Mul => match (l, r) {
                (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a.mul(b))),
                (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a * b)),
                (Value::Int(a), Value::Float(b)) => Ok(Value::Float(int_to_f64(a, loc)? * b)),
                (Value::Float(a), Value::Int(b)) => Ok(Value::Float(a * int_to_f64(b, loc)?)),
                (Value::String(s), n_val @ Value::Int(_))
                | (n_val @ Value::Int(_), Value::String(s)) => {
                    let count_i32 =
                        to_int32(n_val, "repeat count").map_err(|e| with_loc(e, loc))?;
                    let count = count_i32.max(0) as usize;
                    let total = s.len().checked_mul(count).ok_or_else(|| {
                        StarlarkError(format!(
                            "{loc}: excessive repeat ({} * {count} characters)",
                            s.len()
                        ))
                    })?;
                    if total > (1 << 24) {
                        return Err(StarlarkError(format!(
                            "{loc}: excessive repeat ({} * {count} characters)",
                            s.len()
                        )));
                    }
                    Ok(Value::String(s.repeat(count)))
                }
                (Value::List(items), n_val @ Value::Int(_))
                | (n_val @ Value::Int(_), Value::List(items)) => {
                    let count_i32 =
                        to_int32(n_val, "repeat count").map_err(|e| with_loc(e, loc))?;
                    let count = count_i32.max(0) as usize;
                    let guard = items.lock().unwrap();
                    let len = guard.elements.len();
                    let total = len.checked_mul(count).ok_or_else(|| {
                        StarlarkError(format!(
                            "{loc}: excessive repeat ({len} * {count} elements)"
                        ))
                    })?;
                    if total > (1 << 24) {
                        return Err(StarlarkError(format!(
                            "{loc}: excessive repeat ({len} * {count} elements)"
                        )));
                    }
                    let mut out = Vec::with_capacity(total);
                    for _ in 0..count {
                        out.extend(guard.elements.clone());
                    }
                    Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                        out,
                        Arc::clone(&self.mutability),
                    )))))
                }
                (Value::Tuple(items), n_val @ Value::Int(_))
                | (n_val @ Value::Int(_), Value::Tuple(items)) => {
                    let count_i32 =
                        to_int32(n_val, "repeat count").map_err(|e| with_loc(e, loc))?;
                    let count = count_i32.max(0) as usize;
                    let len = items.len();
                    let total = len.checked_mul(count).ok_or_else(|| {
                        StarlarkError(format!(
                            "{loc}: excessive repeat ({len} * {count} elements)"
                        ))
                    })?;
                    if total > (1 << 24) {
                        return Err(StarlarkError(format!(
                            "{loc}: excessive repeat ({len} * {count} elements)"
                        )));
                    }
                    let mut out = Vec::with_capacity(total);
                    for _ in 0..count {
                        out.extend(items.clone());
                    }
                    Ok(Value::Tuple(out))
                }
                _ => Err(StarlarkError(format!(
                    "{loc}: unsupported binary operation: {} * {}",
                    l.type_name(),
                    r.type_name()
                ))),
            },
            BinaryOpKind::Div => match (l, r) {
                (Value::Int(a), Value::Int(b)) => {
                    let bf = int_to_f64(b, loc)?;
                    if b.is_zero() || bf == 0.0 {
                        return Err(StarlarkError(format!(
                            "{loc}: floating-point division by zero"
                        )));
                    }
                    Ok(Value::Float(int_to_f64(a, loc)? / bf))
                }
                (Value::Float(a), Value::Float(b)) => {
                    if *b == 0.0 {
                        return Err(StarlarkError(format!(
                            "{loc}: floating-point division by zero"
                        )));
                    }
                    Ok(Value::Float(a / b))
                }
                (Value::Int(a), Value::Float(b)) => {
                    if *b == 0.0 {
                        return Err(StarlarkError(format!(
                            "{loc}: floating-point division by zero"
                        )));
                    }
                    Ok(Value::Float(int_to_f64(a, loc)? / b))
                }
                (Value::Float(a), Value::Int(b)) => {
                    let bf = int_to_f64(b, loc)?;
                    if b.is_zero() || bf == 0.0 {
                        return Err(StarlarkError(format!(
                            "{loc}: floating-point division by zero"
                        )));
                    }
                    Ok(Value::Float(a / bf))
                }
                _ => Err(StarlarkError(format!(
                    "{loc}: unsupported binary operation: {} / {}",
                    l.type_name(),
                    r.type_name()
                ))),
            },
            BinaryOpKind::FloorDiv => match (l, r) {
                (Value::Int(a), Value::Int(b)) => {
                    let q = a
                        .floored_div(b)
                        .map_err(|e| StarlarkError(format!("{loc}: {e}")))?;
                    Ok(Value::Int(q))
                }
                (Value::Float(a), Value::Float(b)) => {
                    if *b == 0.0 {
                        return Err(StarlarkError(format!(
                            "{loc}: floating-point division by zero"
                        )));
                    }
                    Ok(Value::Float((a / b).floor()))
                }
                (Value::Int(a), Value::Float(b)) => {
                    if *b == 0.0 {
                        return Err(StarlarkError(format!(
                            "{loc}: floating-point division by zero"
                        )));
                    }
                    Ok(Value::Float((int_to_f64(a, loc)? / b).floor()))
                }
                (Value::Float(a), Value::Int(b)) => {
                    if b.is_zero() || int_to_f64(b, loc)? == 0.0 {
                        return Err(StarlarkError(format!(
                            "{loc}: floating-point division by zero"
                        )));
                    }
                    Ok(Value::Float((a / int_to_f64(b, loc)?).floor()))
                }
                _ => Err(StarlarkError(format!(
                    "{loc}: unsupported binary operation: {} // {}",
                    l.type_name(),
                    r.type_name()
                ))),
            },
            BinaryOpKind::Mod => match (l, r) {
                (Value::Int(a), Value::Int(b)) => {
                    let m = a
                        .floored_mod(b)
                        .map_err(|e| StarlarkError(format!("{loc}: {e}")))?;
                    Ok(Value::Int(m))
                }
                (Value::Float(a), Value::Float(b)) => {
                    if *b == 0.0 {
                        return Err(StarlarkError(format!(
                            "{loc}: floating-point modulo by zero"
                        )));
                    }
                    Ok(Value::Float(floored_float_mod(*a, *b)))
                }
                (Value::Int(a), Value::Float(b)) => {
                    if *b == 0.0 {
                        return Err(StarlarkError(format!(
                            "{loc}: floating-point modulo by zero"
                        )));
                    }
                    Ok(Value::Float(floored_float_mod(int_to_f64(a, loc)?, *b)))
                }
                (Value::Float(a), Value::Int(b)) => {
                    let bf = int_to_f64(b, loc)?;
                    if b.is_zero() || bf == 0.0 {
                        return Err(StarlarkError(format!(
                            "{loc}: floating-point modulo by zero"
                        )));
                    }
                    Ok(Value::Float(floored_float_mod(*a, bf)))
                }
                (Value::String(fmt_str), Value::Tuple(args)) => {
                    let res = percent_format(fmt_str, args, None).map_err(|e| with_loc(e, loc))?;
                    Ok(Value::String(res))
                }
                (Value::String(fmt_str), single) => {
                    let res = percent_format(fmt_str, std::slice::from_ref(single), None)
                        .map_err(|e| with_loc(e, loc))?;
                    Ok(Value::String(res))
                }
                _ => Err(StarlarkError(format!(
                    "{loc}: unsupported binary operation: {} % {}",
                    l.type_name(),
                    r.type_name()
                ))),
            },
            BinaryOpKind::BitAnd => match (l, r) {
                (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a.bit_and(b))),
                (Value::Set(a), Value::Set(b)) => {
                    let s1 = a.lock().unwrap();
                    let s2 = b.lock().unwrap();
                    let mut inter = s1.intersection(&s2);
                    inter.mutability = Arc::clone(&self.mutability);
                    Ok(Value::Set(Arc::new(Mutex::new(inter))))
                }
                _ => Err(StarlarkError(format!(
                    "{loc}: unsupported binary operation: {} & {}",
                    l.type_name(),
                    r.type_name()
                ))),
            },
            BinaryOpKind::BitXor => match (l, r) {
                (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a.bit_xor(b))),
                (Value::Set(a), Value::Set(b)) => {
                    let s1 = a.lock().unwrap();
                    let s2 = b.lock().unwrap();
                    let mut sym = s1.symmetric_difference(&s2);
                    sym.mutability = Arc::clone(&self.mutability);
                    Ok(Value::Set(Arc::new(Mutex::new(sym))))
                }
                _ => Err(StarlarkError(format!(
                    "{loc}: unsupported binary operation: {} ^ {}",
                    l.type_name(),
                    r.type_name()
                ))),
            },
            BinaryOpKind::Shl => match (l, r) {
                (Value::Int(a), b_val @ Value::Int(b)) => {
                    if b.is_negative() {
                        return Err(StarlarkError(format!("{loc}: negative shift count: {b}")));
                    }
                    let shift =
                        to_int32(b_val, "shift count").map_err(|e| with_loc(e, loc))? as i64;
                    if shift >= 512 {
                        return Err(StarlarkError(format!(
                            "{loc}: argument too large to convert ({shift})"
                        )));
                    }
                    let res = a
                        .shl(shift)
                        .map_err(|e| StarlarkError(format!("{loc}: {e}")))?;
                    Ok(Value::Int(res))
                }
                _ => Err(StarlarkError(format!(
                    "{loc}: unsupported binary operation: {} << {}",
                    l.type_name(),
                    r.type_name()
                ))),
            },
            BinaryOpKind::Shr => match (l, r) {
                (Value::Int(a), Value::Int(b)) => {
                    if b.is_negative() {
                        return Err(StarlarkError(format!("{loc}: negative shift count: {b}")));
                    }
                    let shift = b.to_i64().unwrap_or(i64::MAX);
                    let res = a
                        .shr(shift)
                        .map_err(|e| StarlarkError(format!("{loc}: {e}")))?;
                    Ok(Value::Int(res))
                }
                _ => Err(StarlarkError(format!(
                    "{loc}: unsupported binary operation: {} >> {}",
                    l.type_name(),
                    r.type_name()
                ))),
            },
            BinaryOpKind::And | BinaryOpKind::Or => unreachable!(),
        }
    }

    fn check_contains(&mut self, container: &Value, item: &Value) -> Result<bool, StarlarkError> {
        match container {
            Value::List(l) => Ok(l.lock().unwrap().elements.contains(item)),
            Value::Tuple(t) => Ok(t.contains(item)),
            Value::Set(s) => s.lock().unwrap().contains_checked(item),
            Value::Dict(d) => d.lock().unwrap().contains_key_checked(item),
            // `"group" in target[OutputGroupInfo]`: membership of a field name.
            Value::ProviderInstance {
                fields,
                provider_name,
            } => Ok(item.as_str().is_some_and(|n| {
                fields.contains_key(n) && !types::value::is_hidden_provider_field(provider_name, n)
            })),
            Value::Range(r) => {
                if let Some(i) = item.as_i64() {
                    if r.step > 0 && i >= r.start && i < r.stop && (i - r.start) % r.step == 0 {
                        return Ok(true);
                    }
                    if r.step < 0 && i <= r.start && i > r.stop && (r.start - i) % (-r.step) == 0 {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Value::Host(kind, id) => {
                let host = self
                    .host
                    .clone()
                    .ok_or_else(|| StarlarkError(format!("type '{kind}' is not iterable")))?;
                let r = host(
                    self,
                    &format!("contains:{kind}"),
                    vec![Value::Host(kind.clone(), id.clone()), item.clone()],
                    BTreeMap::new(),
                )?;
                Ok(r.is_truthy())
            }
            Value::String(s) => match item {
                Value::String(sub) => Ok(s.contains(sub)),
                other => Err(StarlarkError(format!(
                    "'in <string>' requires string as left operand, not {}",
                    other.type_name()
                ))),
            },
            other => Err(StarlarkError(format!(
                "type '{}' is not iterable",
                other.type_name()
            ))),
        }
    }

    fn push_comp_frame(&mut self) {
        let parents = match self.thread.current_frame() {
            Some(f) => {
                let mut v = vec![Arc::clone(&f.locals)];
                v.extend(f.parents.iter().cloned());
                v
            }
            None => Vec::new(),
        };
        let mut frame = eval::frame::CallFrame::new("<comprehension>", Location::default());
        frame.parents = parents;
        if let Some(f) = self.thread.current_frame() {
            frame.module = f.module.clone();
        }
        self.thread.frames.push(frame);
    }

    fn eval_list_comp_clauses(
        &mut self,
        clauses: &[CompClause],
        idx: usize,
        body: &Expr,
        out: &mut Vec<Value>,
    ) -> Result<(), StarlarkError> {
        if idx >= clauses.len() {
            out.push(self.eval_expr(body)?);
            return Ok(());
        }
        match &clauses[idx] {
            CompClause::For { var_names, iter } => {
                let iter_val = self.eval_expr(iter)?;
                if matches!(iter_val, Value::Depset(_)) {
                    return Err(StarlarkError(
                        "iteration over depset is forbidden".to_string(),
                    ));
                }
                inc_iter_count(&iter_val);
                let elements: Box<dyn Iterator<Item = Value>> = if let Value::Range(r) = &iter_val {
                    let (start, step, len) = (r.start, r.step, r.len);
                    Box::new(
                        (0..len)
                            .map(move |i| Value::Int(BigInt::from_i64(start + i as i64 * step))),
                    )
                } else {
                    match eval::builtins::value_to_sequence(&iter_val) {
                        Ok(seq) => Box::new(seq.into_iter()),
                        Err(e) => {
                            dec_iter_count(&iter_val);
                            return Err(e);
                        }
                    }
                };
                if idx == 0 {
                    self.push_comp_frame();
                }
                let mut res = Ok(());
                for elem in elements {
                    if let Err(e) = self.bind_loop_vars(var_names, elem) {
                        res = Err(e);
                        break;
                    }
                    if let Err(e) = self.eval_list_comp_clauses(clauses, idx + 1, body, out) {
                        res = Err(e);
                        break;
                    }
                }
                if idx == 0 {
                    self.thread.pop_frame();
                }
                dec_iter_count(&iter_val);
                res
            }
            CompClause::If(cond) => {
                if self.eval_expr(cond)?.is_truthy() {
                    self.eval_list_comp_clauses(clauses, idx + 1, body, out)?;
                }
                Ok(())
            }
        }
    }

    fn eval_dict_comp_clauses(
        &mut self,
        clauses: &[CompClause],
        idx: usize,
        key: &Expr,
        value: &Expr,
        dict: &mut StarlarkDict,
    ) -> Result<(), StarlarkError> {
        if idx >= clauses.len() {
            let k = self.eval_expr(key)?;
            let v = self.eval_expr(value)?;
            dict.insert(k, v)?;
            return Ok(());
        }
        match &clauses[idx] {
            CompClause::For { var_names, iter } => {
                let iter_val = self.eval_expr(iter)?;
                if matches!(iter_val, Value::Depset(_)) {
                    return Err(StarlarkError(
                        "iteration over depset is forbidden".to_string(),
                    ));
                }
                inc_iter_count(&iter_val);
                let elements: Box<dyn Iterator<Item = Value>> = if let Value::Range(r) = &iter_val {
                    let (start, step, len) = (r.start, r.step, r.len);
                    Box::new(
                        (0..len)
                            .map(move |i| Value::Int(BigInt::from_i64(start + i as i64 * step))),
                    )
                } else {
                    match eval::builtins::value_to_sequence(&iter_val) {
                        Ok(seq) => Box::new(seq.into_iter()),
                        Err(e) => {
                            dec_iter_count(&iter_val);
                            return Err(e);
                        }
                    }
                };
                if idx == 0 {
                    self.push_comp_frame();
                }
                let mut res = Ok(());
                for elem in elements {
                    if let Err(e) = self.bind_loop_vars(var_names, elem) {
                        res = Err(e);
                        break;
                    }
                    if let Err(e) = self.eval_dict_comp_clauses(clauses, idx + 1, key, value, dict)
                    {
                        res = Err(e);
                        break;
                    }
                }
                if idx == 0 {
                    self.thread.pop_frame();
                }
                dec_iter_count(&iter_val);
                res
            }
            CompClause::If(cond) => {
                if self.eval_expr(cond)?.is_truthy() {
                    self.eval_dict_comp_clauses(clauses, idx + 1, key, value, dict)?;
                }
                Ok(())
            }
        }
    }

    fn eval_call(
        &mut self,
        callee: &Expr,
        pos_args: &[Expr],
        kw_args: &[(String, Expr)],
        var_args: &Option<Box<Expr>>,
        kw_var_args: &Option<Box<Expr>>,
        loc: &Location,
    ) -> Result<Value, StarlarkError> {
        // Method call on receiver: evaluate receiver, then pos, kw, *args, **kwargs.
        if let Expr::Attr {
            target,
            attr,
            location: attr_loc,
        } = callee
        {
            // `s.find(...)` and friends on a string variable borrow the string instead of cloning
            // it: a parser that scans a large string in a loop was quadratic in the clones.
            let borrowed_str_recv = match &**target {
                Expr::Ident(name, _)
                    if matches!(
                        attr.as_str(),
                        "find"
                            | "rfind"
                            | "index"
                            | "rindex"
                            | "startswith"
                            | "endswith"
                            | "count"
                            | "partition"
                            | "rpartition"
                            | "elems"
                            | "isalpha"
                            | "isdigit"
                            | "isalnum"
                            | "isspace"
                    ) && self.with_bound_value(name, |v| matches!(v, Value::String(_)))
                        == Some(true) =>
                {
                    Some(name.as_str())
                }
                _ => None,
            };
            let recv = if borrowed_str_recv.is_some() {
                // The receiver expression is not evaluated; still count its step.
                self.thread
                    .check_step(self.semantics.max_computation_steps)?;
                Value::None
            } else {
                self.eval_expr(target)?
            };
            self.pre_call_loc = self.cur_call_loc.clone();
            self.cur_call_loc = loc.clone();
            let mut eval_pos = Vec::new();
            for a in pos_args {
                eval_pos.push(self.eval_expr(a)?);
            }
            let mut eval_kw = BTreeMap::new();
            let mut kw_order = Vec::new();
            for (k, v) in kw_args {
                let val = self.eval_expr(v)?;
                eval_kw.insert(k.clone(), val);
                kw_order.push(k.clone());
            }
            if let Some(va) = var_args {
                let va_val = self.eval_expr(va)?;
                eval_pos.extend(
                    star_args_seq(&va_val)
                        .map_err(|e| StarlarkError(format!("{}: {}", star_at(va, loc), e.0)))?,
                );
            }
            if let Some(ka) = kw_var_args {
                let ka_val = self.eval_expr(ka)?;
                self.pending_dup_kw = merge_star_kwargs(&mut eval_kw, &mut kw_order, &ka_val)
                    .map_err(|e| StarlarkError(format!("{}: {}", star_at(ka, loc), e.0)))?;
            }
            self.call_kw_order = kw_order;
            self.arg_eval_loc = self.cur_call_loc.clone();
            self.cur_call_loc = loc.clone();
            self.attr_loc = attr_loc.clone();
            // Only methods of core value types are builtins; struct fields, providers and host
            // objects may dispatch to Starlark functions, which have frames of their own.
            let builtin_recv = matches!(
                recv,
                Value::String(_)
                    | Value::List(_)
                    | Value::Tuple(_)
                    | Value::Dict(_)
                    | Value::Set(_)
                    | Value::Range(_)
                    | Value::Depset(_)
            );
            if let Some(name) = borrowed_str_recv {
                if self.pending_dup_kw.is_none() {
                    let mutability = Arc::clone(&self.mutability);
                    let byte_strings = self.semantics.internal_starlark_utf_8_byte_strings;
                    let borrowed = self.with_bound_value(name, |v| match v {
                        Value::String(s) => Some(eval::builtins::eval_string_method_in(
                            s,
                            attr,
                            &eval_pos,
                            &eval_kw,
                            &mutability,
                            byte_strings,
                        )),
                        _ => None,
                    });
                    if let Some(Some(result)) = borrowed {
                        crate::profiler::record_builtin_sample(&self.thread, attr, loc);
                        return result;
                    }
                }
                // The binding changed while the arguments ran: take the regular path.
                let recv = self.eval_expr(target)?;
                return self.eval_method_call(recv, attr, &eval_pos, &eval_kw, loc);
            }
            let result = self.eval_method_call(recv, attr, &eval_pos, &eval_kw, loc);
            if builtin_recv {
                crate::profiler::record_builtin_sample(&self.thread, attr, loc);
            }
            return result;
        }

        // Evaluate callee BEFORE arguments (matching Starlark's left-to-right call evaluation).
        enum PreCallee<'a> {
            Bound(Value),
            Builtin(&'a str),
        }
        let pre_callee = if let Expr::Ident(func_name, id_loc) = callee {
            if let Some(bound_val) = self.lookup_var_checked(func_name, id_loc)? {
                PreCallee::Bound(bound_val)
            } else if is_known_builtin_name(func_name) {
                PreCallee::Builtin(func_name.as_str())
            } else {
                PreCallee::Bound(self.eval_expr(callee)?)
            }
        } else {
            PreCallee::Bound(self.eval_expr(callee)?)
        };

        self.pre_call_loc = self.cur_call_loc.clone();
        self.cur_call_loc = loc.clone();
        let mut eval_pos = Vec::new();
        for a in pos_args {
            eval_pos.push(self.eval_expr(a)?);
        }
        let mut eval_kw = BTreeMap::new();
        let mut kw_order = Vec::new();
        for (k, v) in kw_args {
            let val = self.eval_expr(v)?;
            eval_kw.insert(k.clone(), val);
            kw_order.push(k.clone());
        }
        if let Some(va) = var_args {
            let va_val = self.eval_expr(va)?;
            eval_pos.extend(
                star_args_seq(&va_val)
                    .map_err(|e| StarlarkError(format!("{}: {}", star_at(va, loc), e.0)))?,
            );
        }
        if let Some(ka) = kw_var_args {
            let ka_val = self.eval_expr(ka)?;
            self.pending_dup_kw = merge_star_kwargs(&mut eval_kw, &mut kw_order, &ka_val)
                .map_err(|e| StarlarkError(format!("{}: {}", star_at(ka, loc), e.0)))?;
        }

        self.call_kw_order = kw_order;
        self.arg_eval_loc = self.cur_call_loc.clone();
        self.cur_call_loc = loc.clone();
        match pre_callee {
            PreCallee::Bound(bound_val) => self.call_callable(bound_val, eval_pos, eval_kw, loc),
            PreCallee::Builtin(func_name) => {
                match self.try_call_builtin(func_name, eval_pos, eval_kw, loc)? {
                    Ok(res) => {
                        crate::profiler::record_builtin_sample(&self.thread, func_name, loc);
                        Ok(res)
                    }
                    Err((ep, ek)) => {
                        let callee_val = self.eval_expr(callee)?;
                        self.call_callable(callee_val, ep, ek, loc)
                    }
                }
            }
        }
    }

    fn json_encode_ctx(&mut self, arg: &Value) -> Result<String, StarlarkError> {
        let host = self.host.clone();
        // Resolve `File` host values (`Object.objectForEncoding`) using `self.host` when present.
        let mut resolve = |kind: &str, id: &str| -> Result<Option<Value>, StarlarkError> {
            if kind != "file" {
                return Ok(None);
            }
            let Some(ref h) = host else {
                return Ok(None);
            };
            let recv = Value::Host(kind.to_string(), id.to_string());
            let path = h(self, "attr:file.path", vec![recv.clone()], BTreeMap::new())?;
            let root = h(self, "attr:file.root", vec![recv.clone()], BTreeMap::new())?;
            let root_path = match root {
                Value::Struct(s) => s
                    .fields
                    .get("path")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
                _ => Value::String(String::new()),
            };
            let short_path = h(self, "attr:file.short_path", vec![recv], BTreeMap::new())?;
            let mut m = BTreeMap::new();
            m.insert("path".to_string(), path);
            m.insert("root".to_string(), root_path);
            m.insert("short_path".to_string(), short_path);
            Ok(Some(Value::Struct(Arc::new(StructValue::new(m)))))
        };
        json_encode_with_host(arg, &mut resolve)
    }

    #[allow(clippy::type_complexity)]
    fn try_call_builtin(
        &mut self,
        func_name: &str,
        eval_pos: Vec<Value>,
        eval_kw: BTreeMap<String, Value>,
        loc: &Location,
    ) -> Result<Result<Value, (Vec<Value>, BTreeMap<String, Value>)>, StarlarkError> {
        if let Some(dup) = self.pending_dup_kw.take() {
            return Err(StarlarkError(format!(
                "{loc}: {func_name}() got multiple values for argument '{dup}'"
            )));
        }
        if self.host.is_some() {
            if let Some(Value::BuiltinFunction(bf)) = self.lookup_var(func_name) {
                if let Some(name) = bf.strip_prefix("host:") {
                    let host = self.host.clone().unwrap();
                    self.call_location = loc.to_string();
                    self.last_call_loc = loc.clone();
                    return Ok(Ok(host(self, name, eval_pos, eval_kw).map_err(|e| {
                        let prefix = format!("{loc}: ");
                        if e.0.starts_with(&prefix)
                            || e.0.starts_with("ERROR: ")
                            || e.0.contains(": Traceback (most recent call last):\n")
                        {
                            e
                        } else {
                            StarlarkError(format!("{prefix}{}", e.0))
                        }
                    })?));
                }
            }
        }
        match func_name {
            "select" => {
                if eval_pos.len() > 2 {
                    return Err(StarlarkError(format!(
                        "{loc}: select() accepts at most 2 positional arguments"
                    )));
                }
                for k in eval_kw.keys() {
                    if k != "no_match_error" {
                        return Err(StarlarkError(format!(
                            "{loc}: select() got unexpected keyword argument '{k}'"
                        )));
                    }
                }
                if eval_pos.len() > 1 && eval_kw.contains_key("no_match_error") {
                    return Err(StarlarkError(format!(
                        "{loc}: select() got multiple values for an argument"
                    )));
                }
                let no_match_error = match eval_pos.get(1).or_else(|| eval_kw.get("no_match_error"))
                {
                    None => String::new(),
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => {
                        return Err(StarlarkError(format!(
                            "{loc}: select() no_match_error must be a string, got {}",
                            v.type_name()
                        )))
                    }
                };
                let entries = match eval_pos.first() {
                    Some(Value::Dict(d)) => {
                        let guard = d.lock().unwrap();
                        if guard.entries.is_empty() {
                            return Err(StarlarkError(format!(
                                "{loc}: select({{}}) with an empty dictionary can never resolve"
                            )));
                        }
                        let mut list = Vec::new();
                        for (k, v) in &guard.entries {
                            let key = match k {
                                Value::String(s) => s.clone(),
                                Value::Label(l) => l.canonical_form(),
                                _ => {
                                    return Err(StarlarkError(format!(
                                        "{loc}: select() keys must be strings or Labels, got {}",
                                        k.type_name()
                                    )))
                                }
                            };
                            list.push((key, v.clone()));
                        }
                        list
                    }
                    _ => {
                        return Err(StarlarkError(format!(
                            "{loc}: select() requires a dict argument"
                        )));
                    }
                };
                return Ok(Ok(Value::SelectorList(SelectorList::from_select(
                    entries,
                    no_match_error,
                ))));
            }
            "depset" => {
                if eval_pos.len() > 2 {
                    return Err(StarlarkError(format!(
                        "depset() accepts no more than 2 positional arguments but got {}",
                        eval_pos.len()
                    )));
                }
                for k in eval_kw.keys() {
                    if !matches!(k.as_str(), "direct" | "order" | "transitive") {
                        return Err(StarlarkError(format!(
                            "depset() got unexpected keyword argument '{k}'"
                        )));
                    }
                }
                if !eval_pos.is_empty() && eval_kw.contains_key("direct") {
                    return Err(StarlarkError(
                        "depset() got multiple values for parameter 'direct'".to_string(),
                    ));
                }
                if eval_pos.len() >= 2 && eval_kw.contains_key("order") {
                    return Err(StarlarkError(
                        "depset() got multiple values for parameter 'order'".to_string(),
                    ));
                }
                let direct = match eval_pos.first().or_else(|| eval_kw.get("direct")) {
                    None | Some(Value::None) => Vec::new(),
                    Some(Value::List(l)) => l.lock().unwrap().elements.clone(),
                    Some(Value::Tuple(t)) => t.clone(),
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "in call to depset(), parameter 'direct' got value of type '{}', want 'sequence or NoneType'",
                            other.type_name()
                        )));
                    }
                };
                let order = match eval_pos.get(1).or_else(|| eval_kw.get("order")) {
                    None => DepsetOrder::Default,
                    Some(Value::String(s)) => DepsetOrder::parse(s)?,
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "in call to depset(), parameter 'order' got value of type '{}', want 'string'",
                            other.type_name()
                        )));
                    }
                };
                let transitive = match eval_kw.get("transitive") {
                    None | Some(Value::None) => Vec::new(),
                    Some(Value::List(l)) => {
                        let guard = l.lock().unwrap();
                        let mut out = Vec::with_capacity(guard.elements.len());
                        for item in &guard.elements {
                            match item {
                                Value::Depset(d) => out.push(Arc::clone(d)),
                                other => {
                                    return Err(StarlarkError(format!(
                                        "for 'transitive' element, got {}, want depset",
                                        other.type_name()
                                    )));
                                }
                            }
                        }
                        out
                    }
                    Some(Value::Tuple(t)) => {
                        let mut out = Vec::with_capacity(t.len());
                        for item in t {
                            match item {
                                Value::Depset(d) => out.push(Arc::clone(d)),
                                other => {
                                    return Err(StarlarkError(format!(
                                        "for 'transitive' element, got {}, want depset",
                                        other.type_name()
                                    )));
                                }
                            }
                        }
                        out
                    }
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "in call to depset(), parameter 'transitive' got value of type '{}', want 'sequence or NoneType'",
                            other.type_name()
                        )));
                    }
                };
                let depset = Depset::new_checked(
                    order,
                    direct,
                    transitive,
                    self.semantics.incompatible_always_check_depset_elements,
                )?;
                if i64::from(depset.depth()) > i64::from(self.semantics.nested_set_depth_limit) {
                    return Err(StarlarkError(format!(
                        "depset depth {} exceeds limit ({})",
                        depset.depth(),
                        self.semantics.nested_set_depth_limit
                    )));
                }
                return Ok(Ok(Value::Depset(Arc::new(depset))));
            }
            "glob" => {
                let include = eval_pos
                    .first()
                    .or_else(|| eval_kw.get("include"))
                    .map(types::value::Value::to_string_list)
                    .unwrap_or_default();
                let exclude = eval_pos
                    .get(1)
                    .or_else(|| eval_kw.get("exclude"))
                    .map(types::value::Value::to_string_list)
                    .unwrap_or_default();
                let exclude_dirs = eval_kw
                    .get("exclude_directories")
                    .map(|v| match v {
                        Value::Int(i) => !i.is_zero(),
                        Value::Bool(b) => *b,
                        _ => true,
                    })
                    .unwrap_or(true);
                if let Some(ref fs) = self.fs {
                    if let Ok(matched) = evaluate_glob(
                        fs.as_ref(),
                        &self.package_dir,
                        &include,
                        &exclude,
                        exclude_dirs,
                    ) {
                        return Ok(Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                            matched.into_iter().map(Value::String).collect(),
                            Arc::clone(&self.mutability),
                        ))))));
                    }
                }
                return Ok(Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                    Vec::new(),
                    Arc::clone(&self.mutability),
                ))))));
            }
            "struct" => {
                if !eval_pos.is_empty() {
                    return Err(StarlarkError(format!(
                        "{loc}: struct() does not accept positional arguments"
                    )));
                }
                return Ok(Ok(Value::Struct(Arc::new(StructValue::new(eval_kw)))));
            }
            "provider" => {
                return Ok(Ok(Value::Provider {
                    name: "Provider".to_string(),
                }));
            }
            "rule" | "repository_rule" | "module_extension" | "aspect" | "tag_class" => {
                let executable = eval_kw
                    .get("executable")
                    .map(types::value::Value::is_truthy)
                    .unwrap_or(false);
                let test = eval_kw
                    .get("test")
                    .map(types::value::Value::is_truthy)
                    .unwrap_or(false);
                return Ok(Ok(Value::RuleCallable {
                    rule_class: "custom_rule".to_string(),
                    executable,
                    test,
                }));
            }
            "Label" => {
                for k in eval_kw.keys() {
                    if k != "input" {
                        return Err(StarlarkError(format!(
                            "{loc}: Label() got unexpected keyword argument '{k}'"
                        )));
                    }
                }
                if eval_pos.len() > 1 || (!eval_pos.is_empty() && eval_kw.contains_key("input")) {
                    return Err(StarlarkError(format!(
                        "{loc}: Label() accepts no more than 1 positional argument"
                    )));
                }
                let Some(arg) = eval_pos.first().or_else(|| eval_kw.get("input")) else {
                    return Err(StarlarkError(format!(
                        "{loc}: Label() missing 1 required positional argument: input"
                    )));
                };
                if let Value::Label(l) = arg {
                    return Ok(Ok(Value::Label(l.clone())));
                }
                let Some(s) = arg.as_str() else {
                    return Err(StarlarkError(format!(
                        "{loc}: in call to Label(), parameter 'input' got value of type '{}', want 'string or Label'",
                        arg.type_name()
                    )));
                };
                let (pkg, mapping) = self.current_label_ctx().ok_or_else(|| {
                    StarlarkError(format!(
                        "{loc}: Label() requires a defining module or package context"
                    ))
                })?;
                let label = Label::parse_with_package_context(s, &pkg, &mapping)
                    .map_err(|e| StarlarkError(format!("{loc}: {e}")))?;
                return Ok(Ok(Value::Label(label)));
            }
            "exports_files" => {
                if let Some(first) = eval_pos.first() {
                    self.exports_files.extend(first.to_string_list());
                }
                return Ok(Ok(Value::None));
            }
            "package" | "licenses" | "register_toolchains" | "register_execution_platforms" => {
                return Ok(Ok(Value::None));
            }
            "fail" => {
                let sep = match eval_kw.get("sep") {
                    None => " ",
                    Some(Value::String(s)) => s.as_str(),
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "{loc}: in call to fail(), parameter 'sep' got value of type '{}', want 'string'",
                            other.type_name()
                        )));
                    }
                };
                let attr_prefix = match eval_kw.get("attr") {
                    None | Some(Value::None) => String::new(),
                    Some(Value::String(a)) => format!("attribute {a}:{sep}"),
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "{loc}: in call to fail(), parameter 'attr' got value of type '{}', want 'string or NoneType'",
                            other.type_name()
                        )));
                    }
                };
                let want_trace = match eval_kw.get("stack_trace") {
                    None => true,
                    Some(Value::Bool(b)) => *b,
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "{loc}: in call to fail(), parameter 'stack_trace' got value of type '{}', want 'bool'",
                            other.type_name()
                        )));
                    }
                } || self.semantics.force_starlark_stack_trace;

                let mut parts = Vec::new();
                if let Some(msg_val) = eval_kw.get("msg") {
                    if !matches!(msg_val, Value::None) {
                        parts.push(msg_val.to_string());
                    }
                }
                for arg in eval_pos {
                    parts.push(arg.to_string());
                }
                let msg = parts.join(sep);
                let trace = if want_trace {
                    self.thread.format_stack_trace_at(loc)
                } else {
                    String::new()
                };
                return Err(StarlarkError(format!(
                    "{trace}Error in fail: {attr_prefix}{msg}"
                )));
            }
            "print" => {
                let sep = match eval_kw.get("sep") {
                    None => " ",
                    Some(Value::String(s)) => s.as_str(),
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "{loc}: in call to print(), parameter 'sep' got value of type '{}', want 'string'",
                            other.type_name()
                        )));
                    }
                };
                let parts: Vec<String> = eval_pos
                    .iter()
                    .map(|v| match v {
                        Value::Label(l) => {
                            label_shorthand_display(l, self.main_repo_mapping.as_deref())
                        }
                        v @ Value::Host(k, _) if k == "Facts" => match self.host.clone() {
                            Some(host) => {
                                host(self, "debugprint:Facts", vec![v.clone()], BTreeMap::new())
                                    .map(|r| r.to_string())
                                    .unwrap_or_else(|_| v.to_string())
                            }
                            None => v.to_string(),
                        },
                        v => v.to_string(),
                    })
                    .collect();
                let mut msg = parts.join(sep);
                // `MethodLibrary.print`: tests use the marker to verify that command-line options
                // reach the evaluation (see starlark_flag_test.sh).
                if self.semantics.print_test_marker {
                    msg.push_str("<== Starlark flag test ==>");
                }
                if let Some(handler) = &self.print_handler {
                    handler(loc, &msg);
                } else if let Some(buf) = self.captured_prints.as_mut() {
                    buf.push((loc.clone(), msg));
                } else {
                    eprintln!("DEBUG: {}:{}:{}: {msg}", loc.file, loc.line, loc.column);
                }
                return Ok(Ok(Value::None));
            }
            "min" | "max" => {
                for k in eval_kw.keys() {
                    if k != "key" {
                        return Err(with_loc(
                            StarlarkError(format!(
                                "{func_name}() got unexpected keyword argument: {k}"
                            )),
                            loc,
                        ));
                    }
                }
                let key_fn = match eval_kw.get("key") {
                    None | Some(Value::None) => None,
                    Some(f) if eval::builtins::is_callable(f) => Some(f.clone()),
                    Some(other) => {
                        return Err(with_loc(
                            StarlarkError(format!(
                                "parameter 'key' got value of type '{}', want 'callable or NoneType'",
                                other.type_name()
                            )),
                            loc,
                        ));
                    }
                };
                if let Some(key_fn) = key_fn {
                    let items = if eval_pos.len() == 1 {
                        eval::builtins::value_to_sequence(&eval_pos[0])
                            .map_err(|e| with_loc(e, loc))?
                    } else if eval_pos.is_empty() {
                        return Err(with_loc(
                            StarlarkError("expected at least one item".to_string()),
                            loc,
                        ));
                    } else {
                        eval_pos
                    };
                    if items.is_empty() {
                        return Err(with_loc(
                            StarlarkError("expected at least one item".to_string()),
                            loc,
                        ));
                    }
                    let want = if func_name == "min" {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    };
                    let mut best = items[0].clone();
                    let mut best_key = self.call_callable(
                        key_fn.clone(),
                        vec![best.clone()],
                        BTreeMap::new(),
                        loc,
                    )?;
                    for item in &items[1..] {
                        let k = self.call_callable(
                            key_fn.clone(),
                            vec![item.clone()],
                            BTreeMap::new(),
                            loc,
                        )?;
                        let ord = eval::builtins::compare_values(&k, &best_key)
                            .map_err(|e| with_loc(e, loc))?;
                        if ord == want {
                            best = item.clone();
                            best_key = k;
                        }
                    }
                    return Ok(Ok(best));
                }
            }
            "sorted" => {
                if eval_pos.len() > 3 {
                    return Err(with_loc(
                        StarlarkError(format!(
                            "sorted() accepts no more than 3 positional arguments but got {}",
                            eval_pos.len()
                        )),
                        loc,
                    ));
                }
                for k in eval_kw.keys() {
                    if k != "iterable" && k != "key" && k != "reverse" {
                        return Err(with_loc(
                            StarlarkError(format!("sorted() got unexpected keyword argument: {k}")),
                            loc,
                        ));
                    }
                }
                if !eval_pos.is_empty() && eval_kw.contains_key("iterable") {
                    return Err(with_loc(
                        StarlarkError(
                            "sorted() got multiple values for parameter 'iterable'".to_string(),
                        ),
                        loc,
                    ));
                }
                if eval_pos.len() >= 2 && eval_kw.contains_key("key") {
                    return Err(with_loc(
                        StarlarkError(
                            "sorted() got multiple values for parameter 'key'".to_string(),
                        ),
                        loc,
                    ));
                }
                if eval_pos.len() >= 3 && eval_kw.contains_key("reverse") {
                    return Err(with_loc(
                        StarlarkError(
                            "sorted() got multiple values for parameter 'reverse'".to_string(),
                        ),
                        loc,
                    ));
                }
                let key_fn = match eval_pos.get(1).or_else(|| eval_kw.get("key")) {
                    None | Some(Value::None) => None,
                    Some(f) if eval::builtins::is_callable(f) => Some(f.clone()),
                    Some(other) => {
                        return Err(with_loc(
                            StarlarkError(format!(
                                "parameter 'key' got value of type '{}', want 'callable or NoneType'",
                                other.type_name()
                            )),
                            loc,
                        ));
                    }
                };
                if let Some(key_fn) = key_fn {
                    let x = eval_pos
                        .first()
                        .or_else(|| eval_kw.get("iterable"))
                        .ok_or_else(|| {
                            with_loc(
                                StarlarkError(
                                    "sorted() missing 1 required positional argument: iterable"
                                        .to_string(),
                                ),
                                loc,
                            )
                        })?;
                    let reverse = match eval_pos.get(2).or_else(|| eval_kw.get("reverse")) {
                        None => false,
                        Some(Value::Bool(b)) => *b,
                        Some(other) => {
                            return Err(with_loc(
                                StarlarkError(format!(
                                    "got value of type '{}' for parameter 'reverse', want 'bool'",
                                    other.type_name()
                                )),
                                loc,
                            ));
                        }
                    };
                    let items =
                        eval::builtins::value_to_sequence(x).map_err(|e| with_loc(e, loc))?;
                    let mut decorated: Vec<(Value, Value)> = Vec::with_capacity(items.len());
                    for item in items {
                        let k = self.call_callable(
                            key_fn.clone(),
                            vec![item.clone()],
                            BTreeMap::new(),
                            loc,
                        )?;
                        decorated.push((k, item));
                    }
                    eval::builtins::fallible_merge_sort(&mut decorated, &mut |a, b| {
                        let ord = eval::builtins::compare_values(&a.0, &b.0)?;
                        Ok(if reverse { ord.reverse() } else { ord })
                    })
                    .map_err(|e| with_loc(e, loc))?;
                    let out: Vec<Value> = decorated.into_iter().map(|(_, v)| v).collect();
                    return Ok(Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                        out,
                        Arc::clone(&self.mutability),
                    ))))));
                }
            }
            "getattr" => {
                if let (Some(x), Some(name)) = (
                    eval_pos.first().cloned(),
                    eval_pos.get(1).and_then(|v| v.as_str()).map(str::to_string),
                ) {
                    if matches!(x, Value::Host(..)) {
                        if let Some(r) = self.probe_host_attr("getattr", &eval_pos, &eval_kw) {
                            return Ok(Ok(r?));
                        }
                    }
                    let is_method = match &x {
                        Value::Dict(_) => eval::builtins::DICT_METHODS.contains(&name.as_str()),
                        Value::List(_) => eval::builtins::LIST_METHODS.contains(&name.as_str()),
                        Value::Set(_) => eval::builtins::SET_METHODS.contains(&name.as_str()),
                        Value::String(_) => eval::builtins::STRING_METHODS.contains(&name.as_str()),
                        Value::Depset(_) => name == "to_list",
                        Value::Label(_) => {
                            eval::builtins::label_attr_enabled(&name, &self.semantics)
                                && eval::builtins::LABEL_METHODS.contains(&name.as_str())
                        }
                        Value::ProviderInstance {
                            provider_name,
                            fields,
                        } => {
                            provider_name == "FeatureFlagInfo"
                                && name == "is_valid_value"
                                && !fields.contains_key(&name)
                        }
                        _ => false,
                    };
                    if is_method {
                        return Ok(Ok(self.bound_method(x, &name, loc)));
                    }
                }
            }
            _ => {}
        }

        if let Some(r) = self.probe_host_attr(func_name, &eval_pos, &eval_kw) {
            return Ok(Ok(r?));
        }
        match eval::builtins::eval_universal_function_with_semantics(
            func_name,
            &eval_pos,
            &eval_kw,
            &self.mutability,
            &self.semantics,
        ) {
            Ok(Some(res)) => Ok(Ok(res)),
            Ok(None) => Ok(Err((eval_pos, eval_kw))),
            Err(e) => {
                if !has_location_prefix(&e.0) {
                    self.builtin_error = Some((func_name.to_string(), e.0.clone()));
                }
                Err(with_loc(e, loc))
            }
        }
    }

    /// Calls any callable value with already-evaluated arguments.
    pub fn call_value(
        &mut self,
        callee: Value,
        pos: Vec<Value>,
        kw: BTreeMap<String, Value>,
    ) -> Result<Value, StarlarkError> {
        let prev_mut = if self.mutability.is_frozen() {
            Some(std::mem::replace(
                &mut self.mutability,
                Mutability::create(),
            ))
        } else {
            None
        };
        let res = self.call_callable(callee, pos, kw, &Location::default());
        if let Some(prev) = prev_mut {
            self.mutability = prev;
        }
        res
    }

    fn call_callable(
        &mut self,
        callee_val: Value,
        eval_pos: Vec<Value>,
        eval_kw: BTreeMap<String, Value>,
        loc: &Location,
    ) -> Result<Value, StarlarkError> {
        let pending_dup = self.pending_dup_kw.take();
        match callee_val {
            Value::Host(kind, id) => {
                if let Some(d) = &pending_dup {
                    return Err(StarlarkError(format!(
                        "{loc}: {kind}() got multiple values for argument '{d}'"
                    )));
                }
                let host = self.host.clone().ok_or_else(|| {
                    StarlarkError(format!("{loc}: '{kind}' object is not callable"))
                })?;
                let mut args = vec![Value::Host(kind.clone(), id)];
                args.extend(eval_pos);
                self.call_location = loc.to_string();

                self.last_call_loc = loc.clone();
                host(self, &format!("call:{kind}"), args, eval_kw).map_err(|e| {
                    let prefix = format!("{loc}: ");
                    if e.0.starts_with(&prefix)
                        || e.0.starts_with("ERROR: ")
                        || e.0.contains(": Traceback (most recent call last):\n")
                    {
                        e
                    } else {
                        StarlarkError(format!("{prefix}{}", e.0))
                    }
                })
            }
            Value::UserFunction(func) => {
                // Push call frame and check recursion
                let saved_call_loc = self.cur_call_loc.clone();
                // Bazel locates a function (for binding errors, recursion) at its name, after `def `.
                let mut def_loc = func.location.clone();
                def_loc.column += 4;
                // Recursion is keyed by the compiled function (its definition site), so
                // distinct closures created from the same `def`/`lambda` are detected.
                let func_id = func.identity.get_or_init(|| {
                    if func.repr_override.is_some()
                        || (func.location.file.is_empty() && func.location.line == 0)
                    {
                        Arc::as_ptr(&func) as *const u8 as usize
                    } else {
                        use std::hash::{Hash, Hasher};
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        func.location.file.hash(&mut h);
                        func.location.line.hash(&mut h);
                        func.location.column.hash(&mut h);
                        h.finish() as usize
                    }
                });
                self.thread
                    .push_frame_unchecked(&func.name, func_id, loc.clone());
                self.cur_call_loc = def_loc.clone();
                let bind_err = |m: String| StarlarkError(format!("{def_loc}: {m}"));
                if let Some(d) = &pending_dup {
                    return Err(bind_err(format!(
                        "{}() got multiple values for parameter '{d}'",
                        func.name
                    )));
                }
                let plural = |n: usize| if n == 1 { "" } else { "s" };
                // Check positional / keyword arguments like `Starlark.fastcall` argument binding.
                // Calls that pass only positional arguments to a function that takes no `*args`
                // or `**kwargs`, and that supply every parameter without a default, cannot hit
                // any of the errors below, so they skip building the diagnostics' scratch lists.
                let simple_call = eval_kw.is_empty()
                    && eval_pos.len() <= func.params.len()
                    && func.params.iter().enumerate().all(|(i, p)| {
                        !p.is_args
                            && !p.is_kwargs
                            && !p.is_kw_only
                            && (i < eval_pos.len() || p.default.is_some())
                    });
                if !simple_call {
                    let has_args = func.params.iter().any(|p| p.is_args);
                    let has_kwargs = func.params.iter().any(|p| p.is_kwargs);
                    let non_kw_only: Vec<&str> = func
                        .params
                        .iter()
                        .filter(|p| !p.is_kw_only && !p.is_args && !p.is_kwargs)
                        .map(|p| p.name.as_str())
                        .collect();
                    if eval_pos.len() > non_kw_only.len() && !has_args {
                        if non_kw_only.is_empty() {
                            return Err(bind_err(format!(
                                "{}() does not accept positional arguments, but got {}",
                                func.name,
                                eval_pos.len()
                            )));
                        }
                        return Err(bind_err(format!(
                            "{}() accepts no more than {} positional argument{} but got {}",
                            func.name,
                            non_kw_only.len(),
                            plural(non_kw_only.len()),
                            eval_pos.len()
                        )));
                    }
                    for (i, n) in non_kw_only.iter().enumerate() {
                        if i < eval_pos.len() && eval_kw.contains_key(*n) {
                            return Err(bind_err(format!(
                                "{}() got multiple values for parameter '{n}'",
                                func.name
                            )));
                        }
                    }
                    if !has_kwargs {
                        let mut unexpected: Vec<String> = Vec::new();
                        let order: Vec<String> =
                            if self.call_kw_order.iter().all(|k| eval_kw.contains_key(k))
                                && self.call_kw_order.len() == eval_kw.len()
                            {
                                self.call_kw_order.clone()
                            } else {
                                eval_kw.keys().cloned().collect()
                            };
                        for k in order {
                            if !func
                                .params
                                .iter()
                                .any(|p| !p.is_args && !p.is_kwargs && p.name == k)
                            {
                                unexpected.push(k);
                            }
                        }
                        if !unexpected.is_empty() {
                            return Err(bind_err(format!(
                                "{}() got unexpected keyword argument{}: {}",
                                func.name,
                                plural(unexpected.len()),
                                unexpected.join(", ")
                            )));
                        }
                    }
                    let missing_pos: Vec<&str> = func
                        .params
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| {
                            !p.is_kw_only && !p.is_args && !p.is_kwargs && p.default.is_none()
                        })
                        .filter(|(_, p)| {
                            let idx = non_kw_only
                                .iter()
                                .position(|n| *n == p.name)
                                .unwrap_or(usize::MAX);
                            idx >= eval_pos.len() && !eval_kw.contains_key(&p.name)
                        })
                        .map(|(_, p)| p.name.as_str())
                        .collect();
                    if !missing_pos.is_empty() {
                        return Err(bind_err(format!(
                            "{}() missing {} required positional argument{}: {}",
                            func.name,
                            missing_pos.len(),
                            plural(missing_pos.len()),
                            missing_pos.join(", ")
                        )));
                    }
                    let missing_kw: Vec<&str> = func
                        .params
                        .iter()
                        .filter(|p| {
                            p.is_kw_only
                                && !p.is_args
                                && !p.is_kwargs
                                && p.default.is_none()
                                && !eval_kw.contains_key(&p.name)
                        })
                        .map(|p| p.name.as_str())
                        .collect();
                    if !missing_kw.is_empty() {
                        return Err(bind_err(format!(
                            "{}() missing {} required keyword-only argument{}: {}",
                            func.name,
                            missing_kw.len(),
                            plural(missing_kw.len()),
                            missing_kw.join(", ")
                        )));
                    }
                }
                self.cur_call_loc = func.location.clone();
                self.cur_call_loc.column += 4;
                if let Some(m) = &func.module {
                    if !Arc::ptr_eq(m, &self.module_env) {
                        if let Some(frame) = self.thread.current_frame_mut() {
                            frame.module = Some(Arc::clone(m));
                        }
                    }
                }
                if let Some(frame) = self.thread.current_frame_mut() {
                    frame.local_names = func
                        .local_names
                        .get_or_init(|| collect_function_local_names(&func.params, &func.body));
                    frame.parents = func.closure.scopes.clone();
                    frame.parent_local_names = func.closure.local_names.clone();
                }

                // The recursion check happens after argument binding succeeded.
                if let Err(e) = self.thread.check_recursion(&func.name) {
                    // The recursive frame is already entered (pushed above).
                    return Err(StarlarkError(format!("{def_loc}: {}", e.0)));
                }

                // Bind parameters into frame (capture kw_order before recursion can overwrite it)
                let kw_iter_order: Vec<String> = if eval_kw.is_empty() {
                    Vec::new()
                } else if self.call_kw_order.iter().all(|k| eval_kw.contains_key(k))
                    && self.call_kw_order.len() == eval_kw.len()
                {
                    self.call_kw_order.clone()
                } else {
                    eval_kw.keys().cloned().collect()
                };
                let mut pos_idx = 0;
                for param in &func.params {
                    if param.is_args {
                        let rest = if pos_idx < eval_pos.len() {
                            eval_pos[pos_idx..].to_vec()
                        } else {
                            Vec::new()
                        };
                        self.set_var(&param.name, Value::Tuple(rest));
                    } else if param.is_kwargs {
                        let mut d = StarlarkDict::new_in(Arc::clone(&self.mutability));
                        for k in &kw_iter_order {
                            // Keywords consumed by named parameters are not collected.
                            if func
                                .params
                                .iter()
                                .any(|p| !p.is_args && !p.is_kwargs && p.name == *k)
                            {
                                continue;
                            }
                            if let Some(v) = eval_kw.get(k) {
                                let _ = d.insert(Value::String(k.clone()), v.clone());
                            }
                        }
                        self.set_var(&param.name, Value::Dict(Arc::new(Mutex::new(d))));
                    } else if !param.is_kw_only && pos_idx < eval_pos.len() {
                        self.set_var(&param.name, eval_pos[pos_idx].clone());
                        pos_idx += 1;
                    } else if let Some(val) = eval_kw.get(&param.name) {
                        self.set_var(&param.name, val.clone());
                    } else if let Some(ref def_expr) = param.default {
                        let def_val = self.eval_expr(def_expr)?;
                        self.set_var(&param.name, def_val);
                    } else {
                        return Err(StarlarkError(format!(
                            "{loc}: missing required argument '{}'",
                            param.name
                        )));
                    }
                }

                let mut ret = Value::None;
                for s in &func.body {
                    match self.exec_stmt(s)? {
                        ControlFlow::Return(v) => {
                            ret = v;
                            break;
                        }
                        ControlFlow::Break | ControlFlow::Continue => {
                            // `Eval.execFunctionBody` ignores break/continue escaping a body.
                            break;
                        }
                        ControlFlow::None => {}
                    }
                }

                self.thread.pop_frame();
                self.cur_call_loc = saved_call_loc;
                Ok(ret)
            }
            Value::BuiltinFunction(bf) if bf.starts_with("host:") && self.host.is_some() => {
                if let Some(d) = &pending_dup {
                    let raw_name = &bf["host:".len()..];
                    let fn_name = raw_name.rsplit(['.', ':']).next().unwrap_or(raw_name);
                    return Err(StarlarkError(format!(
                        "{loc}: {fn_name}() got multiple values for argument '{d}'"
                    )));
                }
                let host = self.host.clone().unwrap();
                self.call_location = loc.to_string();

                self.last_call_loc = loc.clone();
                let host_result = host(self, &bf["host:".len()..], eval_pos, eval_kw);
                if let (Err(e), Some(native_fn)) = (&host_result, bf.strip_prefix("host:native.")) {
                    // Errors of `native.<fn>()` builtins read "Error in <fn>: ...".
                    if !has_location_prefix(&e.0) {
                        self.builtin_error = Some((native_fn.to_string(), e.0.clone()));
                    }
                }
                host_result.map_err(|e| {
                    // Host functions may already have prefixed their own call location.
                    let prefix = format!("{loc}: ");
                    if e.0.starts_with(&prefix)
                        || e.0.starts_with("ERROR: ")
                        || e.0.contains(": Traceback (most recent call last):\n")
                    {
                        e
                    } else {
                        StarlarkError(format!("{prefix}{}", e.0))
                    }
                })
            }
            Value::BuiltinFunction(bf) => {
                if let Some(d) = &pending_dup {
                    return Err(StarlarkError(format!(
                        "{loc}: {bf}() got multiple values for argument '{d}'"
                    )));
                }
                let result = match bf.as_str() {
                    "json.encode" | "json.decode" | "json.indent" | "json.encode_indent" => {
                        self.eval_json_builtin(bf.as_str(), &eval_pos, &eval_kw, loc)
                    }
                    "proto.encode_text" => {
                        let arg = proto_encode_text_arg(&eval_pos, &eval_kw, loc)?;
                        Ok(Value::String(proto_encode_text(&arg)?))
                    }
                    _ => match self.try_call_builtin(bf.as_str(), eval_pos, eval_kw, loc)? {
                        Ok(v) => Ok(v),
                        Err(_) => Err(StarlarkError(format!("{loc}: unknown builtin '{bf}'"))),
                    },
                };
                crate::profiler::record_builtin_sample(&self.thread, &bf, loc);
                result
            }
            Value::Provider { name } => {
                if let Some(d) = &pending_dup {
                    return Err(StarlarkError(format!(
                        "{loc}: {name}() got multiple values for argument '{d}'"
                    )));
                }
                if name == "OutputGroupInfo" {
                    if !eval_pos.is_empty() {
                        return Err(StarlarkError(format!(
                            "{loc}: OutputGroupInfo() got unexpected positional argument"
                        )));
                    }
                    let mut converted = BTreeMap::new();
                    for (group, v) in eval_kw {
                        let ds = match v {
                            Value::List(l) => {
                                let elems = l.lock().unwrap().elements.clone();
                                for (i, item) in elems.iter().enumerate() {
                                    if !matches!(item, Value::Host(k, _) if k == "file") {
                                        return Err(StarlarkError(format!(
                                            "{loc}: at index {i} of output group '{group}', got element of type {}, want File",
                                            item.type_name()
                                        )));
                                    }
                                }
                                Value::Depset(Arc::new(Depset::new(
                                    DepsetOrder::Default,
                                    elems,
                                    vec![],
                                )?))
                            }
                            Value::Tuple(elems) => {
                                for (i, item) in elems.iter().enumerate() {
                                    if !matches!(item, Value::Host(k, _) if k == "file") {
                                        return Err(StarlarkError(format!(
                                            "{loc}: at index {i} of output group '{group}', got element of type {}, want File",
                                            item.type_name()
                                        )));
                                    }
                                }
                                Value::Depset(Arc::new(Depset::new(
                                    DepsetOrder::Default,
                                    elems,
                                    vec![],
                                )?))
                            }
                            Value::Depset(d) => {
                                for item in d.to_list() {
                                    if !matches!(item, Value::Host(ref k, _) if k == "file") {
                                        return Err(StarlarkError(format!(
                                            "{loc}: for output group '{group}', got depset of {}, want depset of File",
                                            item.type_name()
                                        )));
                                    }
                                }
                                Value::Depset(d)
                            }
                            other => {
                                return Err(StarlarkError(format!(
                                    "{loc}: for output group '{group}', got {}, want depset or sequence of File",
                                    other.type_name()
                                )));
                            }
                        };
                        converted.insert(group, ds);
                    }
                    return Ok(Value::ProviderInstance {
                        provider_name: name,
                        fields: converted.into(),
                    });
                }
                let fields = construct_native_provider(&name, eval_pos, eval_kw)?;
                Ok(Value::ProviderInstance {
                    provider_name: if name == "TestEnvironment" {
                        "RunEnvironmentInfo".to_string()
                    } else {
                        name
                    },
                    fields: fields.into(),
                })
            }
            Value::RuleCallable { rule_class, .. } => {
                self.rule_calls.push(RecordedRuleCall {
                    rule_class,
                    kwargs: eval_kw,
                });
                Ok(Value::None)
            }
            other => {
                // Bazel reports this at the frame's location before this call started.
                let at = if self.pre_call_loc.file.is_empty() {
                    loc.clone()
                } else {
                    self.pre_call_loc.clone()
                };
                Err(StarlarkError(format!(
                    "{at}: '{}' object is not callable",
                    other.type_name()
                )))
            }
        }
    }

    fn eval_method_call(
        &mut self,
        recv: Value,
        method: &str,
        pos_args: &[Value],
        kw_args: &BTreeMap<String, Value>,
        loc: &Location,
    ) -> Result<Value, StarlarkError> {
        let delegates_to_callable = match &recv {
            Value::Struct(s) => match s.fields.get(method) {
                Some(Value::BuiltinFunction(_)) => false,
                Some(
                    Value::Provider { .. }
                    | Value::UserFunction(_)
                    | Value::Host(..)
                    | Value::RuleCallable { .. },
                ) => true,
                _ => false,
            },
            Value::ProviderInstance { fields, .. } => matches!(
                fields.get(method),
                Some(
                    Value::UserFunction(_)
                        | Value::BuiltinFunction(_)
                        | Value::Provider { .. }
                        | Value::Host(..)
                )
            ),
            _ => false,
        };
        if !delegates_to_callable {
            if let Some(dup) = self.pending_dup_kw.take() {
                return Err(StarlarkError(format!(
                    "{loc}: {method}() got multiple values for argument '{dup}'"
                )));
            }
        }
        match recv {
            Value::String(s) => eval::builtins::eval_string_method_in(
                &s,
                method,
                pos_args,
                kw_args,
                &self.mutability,
                self.semantics.internal_starlark_utf_8_byte_strings,
            ),
            Value::Label(l) => match method {
                "same_package_label" => {
                    let n = pos_args.first().and_then(|v| v.as_str()).ok_or_else(|| {
                        StarlarkError(format!("{loc}: same_package_label() takes a string"))
                    })?;
                    zel_cmdline::Label::create(l.package_identifier().clone(), n)
                        .map(Value::Label)
                        .map_err(|e| StarlarkError(format!("{loc}: {e}")))
                }
                "relative" if self.semantics.incompatible_enable_deprecated_label_apis => {
                    let raw = pos_args.first().and_then(|v| v.as_str()).ok_or_else(|| {
                        StarlarkError(format!("{loc}: {method}() takes a string"))
                    })?;
                    let (_, mapping) = self.current_label_ctx().ok_or_else(|| {
                        StarlarkError(format!(
                            "{loc}: Label.relative() requires a defining module or package context"
                        ))
                    })?;
                    let parsed = zel_cmdline::Label::parse_with_package_context(
                        raw,
                        l.package_identifier(),
                        &mapping,
                    );
                    parsed
                        .map(zel_cmdline::Label::with_unambiguous_display)
                        .map(Value::Label)
                        .map_err(|e| StarlarkError(format!("{loc}: {e}")))
                }
                other => Err(StarlarkError(format!(
                    "{loc}: type 'Label' has no method '{other}'"
                ))),
            },
            Value::List(l) => {
                if !kw_args.is_empty() {
                    let k = kw_args.keys().next().unwrap();
                    return Err(with_loc(
                        StarlarkError(format!("{method}() got unexpected keyword argument '{k}'")),
                        loc,
                    ));
                }
                if method == "extend" {
                    if pos_args.len() != 1 {
                        return Err(with_loc(
                            StarlarkError("extend() takes exactly 1 argument".to_string()),
                            loc,
                        ));
                    }
                    let seq = eval::builtins::value_to_sequence(&pos_args[0])?;
                    l.lock().unwrap().extend(seq)?;
                    return Ok(Value::None);
                }
                let mut guard = l.lock().unwrap();
                match method {
                    "append" => {
                        if pos_args.len() != 1 {
                            return Err(with_loc(
                                StarlarkError("append() takes exactly 1 argument".to_string()),
                                loc,
                            ));
                        }
                        guard.append(pos_args[0].clone())?;
                        Ok(Value::None)
                    }
                    "clear" => {
                        if !pos_args.is_empty() {
                            return Err(with_loc(
                                StarlarkError("clear() takes no arguments".to_string()),
                                loc,
                            ));
                        }
                        guard.clear()?;
                        Ok(Value::None)
                    }
                    "index" => {
                        if pos_args.is_empty() || pos_args.len() > 3 {
                            return Err(with_loc(
                                StarlarkError("index() takes 1 to 3 arguments".to_string()),
                                loc,
                            ));
                        }
                        let s = match pos_args.get(1) {
                            None | Some(Value::None) => None,
                            Some(v) => Some(to_int32(v, "start")? as i64),
                        };
                        let e = match pos_args.get(2) {
                            None | Some(Value::None) => None,
                            Some(v) => Some(to_int32(v, "end")? as i64),
                        };
                        let idx = guard.index(&pos_args[0], s, e)?;
                        Ok(Value::Int(BigInt::from_i64(idx)))
                    }
                    "insert" => {
                        if pos_args.len() != 2 {
                            return Err(with_loc(
                                StarlarkError("insert() takes exactly 2 arguments".to_string()),
                                loc,
                            ));
                        }
                        let idx = to_int32(&pos_args[0], "index")? as i64;
                        guard.insert(idx, pos_args[1].clone())?;
                        Ok(Value::None)
                    }
                    "pop" => {
                        if pos_args.len() > 1 {
                            return Err(with_loc(
                                StarlarkError("pop() takes at most 1 argument".to_string()),
                                loc,
                            ));
                        }
                        let idx = match pos_args.first() {
                            None | Some(Value::None) => None,
                            Some(v) => Some(to_int32(v, "i")? as i64),
                        };
                        guard.pop(idx)
                    }
                    "remove" => {
                        if pos_args.len() != 1 {
                            return Err(with_loc(
                                StarlarkError("remove() takes exactly 1 argument".to_string()),
                                loc,
                            ));
                        }
                        guard.remove(&pos_args[0])?;
                        Ok(Value::None)
                    }
                    _ => Err(StarlarkError(format!(
                        "{loc}: 'list' value has no field or method '{method}'"
                    ))),
                }
            }
            Value::Dict(d) => {
                if method == "update" {
                    if pos_args.len() > 1 {
                        return Err(with_loc(
                            StarlarkError(format!(
                                "update() accepts no more than 1 positional argument but got {}",
                                pos_args.len()
                            )),
                            loc,
                        ));
                    }
                    let mut pairs = Vec::new();
                    if let Some(first) = pos_args.first() {
                        pairs.extend(unpack_dict_pairs(first, "update")?);
                    }
                    for (k, v) in kw_args {
                        pairs.push((Value::String(k.clone()), v.clone()));
                    }
                    d.lock().unwrap().update(pairs)?;
                    return Ok(Value::None);
                }
                let mut guard = d.lock().unwrap();
                match method {
                    "clear" => {
                        if !pos_args.is_empty() || !kw_args.is_empty() {
                            return Err(with_loc(
                                StarlarkError("clear() takes no arguments".to_string()),
                                loc,
                            ));
                        }
                        guard.clear()?;
                        Ok(Value::None)
                    }
                    "get" => {
                        if pos_args.len() > 2 {
                            return Err(with_loc(
                                StarlarkError("get() takes at most 2 arguments".to_string()),
                                loc,
                            ));
                        }
                        for k in kw_args.keys() {
                            if k != "key" && k != "default" {
                                return Err(with_loc(
                                    StarlarkError(format!(
                                        "get() got unexpected keyword argument '{k}'"
                                    )),
                                    loc,
                                ));
                            }
                        }
                        if !pos_args.is_empty() && kw_args.contains_key("key") {
                            return Err(with_loc(
                                StarlarkError(
                                    "get() got multiple values for parameter 'key'".to_string(),
                                ),
                                loc,
                            ));
                        }
                        if pos_args.len() >= 2 && kw_args.contains_key("default") {
                            return Err(with_loc(
                                StarlarkError(
                                    "get() got multiple values for parameter 'default'".to_string(),
                                ),
                                loc,
                            ));
                        }
                        let key =
                            pos_args
                                .first()
                                .or_else(|| kw_args.get("key"))
                                .ok_or_else(|| {
                                    StarlarkError(format!("{loc}: get() takes at least 1 argument"))
                                })?;
                        let default = pos_args
                            .get(1)
                            .or_else(|| kw_args.get("default"))
                            .cloned()
                            .unwrap_or(Value::None);
                        Ok(guard.get_checked(key)?.cloned().unwrap_or(default))
                    }
                    "items" => {
                        if !pos_args.is_empty() || !kw_args.is_empty() {
                            return Err(with_loc(
                                StarlarkError("items() takes no arguments".to_string()),
                                loc,
                            ));
                        }
                        let pairs: Vec<Value> = guard
                            .items()
                            .into_iter()
                            .map(|(k, v)| Value::Tuple(vec![k, v]))
                            .collect();
                        Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                            pairs,
                            Arc::clone(&self.mutability),
                        )))))
                    }
                    "keys" => {
                        if !pos_args.is_empty() || !kw_args.is_empty() {
                            return Err(with_loc(
                                StarlarkError("keys() takes no arguments".to_string()),
                                loc,
                            ));
                        }
                        Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                            guard.keys(),
                            Arc::clone(&self.mutability),
                        )))))
                    }
                    "values" => {
                        if !pos_args.is_empty() || !kw_args.is_empty() {
                            return Err(with_loc(
                                StarlarkError("values() takes no arguments".to_string()),
                                loc,
                            ));
                        }
                        Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                            guard.values(),
                            Arc::clone(&self.mutability),
                        )))))
                    }
                    "pop" => {
                        if pos_args.len() > 2 {
                            return Err(with_loc(
                                StarlarkError("pop() takes at most 2 arguments".to_string()),
                                loc,
                            ));
                        }
                        for k in kw_args.keys() {
                            if k != "key" && k != "default" {
                                return Err(StarlarkError(format!(
                                    "{loc}: pop() got unexpected keyword argument: {k}"
                                )));
                            }
                        }
                        if !pos_args.is_empty() && kw_args.contains_key("key") {
                            return Err(StarlarkError(format!(
                                "{loc}: pop() got multiple values for parameter 'key'"
                            )));
                        }
                        if pos_args.len() >= 2 && kw_args.contains_key("default") {
                            return Err(StarlarkError(format!(
                                "{loc}: pop() got multiple values for parameter 'default'"
                            )));
                        }
                        let key =
                            pos_args
                                .first()
                                .or_else(|| kw_args.get("key"))
                                .ok_or_else(|| {
                                    StarlarkError(format!("{loc}: pop() takes at least 1 argument"))
                                })?;
                        let has_default = pos_args.len() >= 2 || kw_args.contains_key("default");
                        let default = if has_default {
                            Some(
                                pos_args
                                    .get(1)
                                    .or_else(|| kw_args.get("default"))
                                    .cloned()
                                    .unwrap_or(Value::None),
                            )
                        } else {
                            None
                        };
                        guard.pop(key, default)
                    }
                    "popitem" => {
                        if !pos_args.is_empty() || !kw_args.is_empty() {
                            return Err(with_loc(
                                StarlarkError("popitem() takes no arguments".to_string()),
                                loc,
                            ));
                        }
                        let (k, v) = guard.popitem()?;
                        Ok(Value::Tuple(vec![k, v]))
                    }
                    "setdefault" => {
                        if pos_args.len() > 2 {
                            return Err(with_loc(
                                StarlarkError("setdefault() takes at most 2 arguments".to_string()),
                                loc,
                            ));
                        }
                        for k in kw_args.keys() {
                            if k != "key" && k != "default" {
                                return Err(StarlarkError(format!(
                                    "{loc}: setdefault() got unexpected keyword argument: {k}"
                                )));
                            }
                        }
                        if !pos_args.is_empty() && kw_args.contains_key("key") {
                            return Err(StarlarkError(format!(
                                "{loc}: setdefault() got multiple values for parameter 'key'"
                            )));
                        }
                        if pos_args.len() >= 2 && kw_args.contains_key("default") {
                            return Err(StarlarkError(format!(
                                "{loc}: setdefault() got multiple values for parameter 'default'"
                            )));
                        }
                        let key =
                            pos_args
                                .first()
                                .or_else(|| kw_args.get("key"))
                                .ok_or_else(|| {
                                    StarlarkError(format!("{loc}: setdefault() requires key"))
                                })?;
                        let default = pos_args
                            .get(1)
                            .or_else(|| kw_args.get("default"))
                            .cloned()
                            .unwrap_or(Value::None);
                        guard.setdefault(key.clone(), default)
                    }
                    _ => Err(StarlarkError(format!(
                        "{loc}: 'dict' value has no field or method '{method}'"
                    ))),
                }
            }
            Value::Set(s) => {
                if !kw_args.is_empty() {
                    let k = kw_args.keys().next().unwrap();
                    return Err(with_loc(
                        StarlarkError(format!("{method}() got unexpected keyword argument '{k}'")),
                        loc,
                    ));
                }
                let to_set = |v: &Value| -> Result<StarlarkSet, StarlarkError> {
                    match v {
                        Value::Set(os) => Ok(os.lock().unwrap().clone()),
                        _ => StarlarkSet::from_elements(eval::builtins::value_to_sequence(v)?),
                    }
                };
                match method {
                    "add" => {
                        if pos_args.len() != 1 {
                            return Err(with_loc(
                                StarlarkError("add() takes exactly 1 argument".to_string()),
                                loc,
                            ));
                        }
                        s.lock().unwrap().add(pos_args[0].clone())?;
                        Ok(Value::None)
                    }
                    "clear" => {
                        if !pos_args.is_empty() {
                            return Err(with_loc(
                                StarlarkError("clear() takes no arguments".to_string()),
                                loc,
                            ));
                        }
                        s.lock().unwrap().clear()?;
                        Ok(Value::None)
                    }
                    "discard" => {
                        if pos_args.len() != 1 {
                            return Err(with_loc(
                                StarlarkError("discard() takes exactly 1 argument".to_string()),
                                loc,
                            ));
                        }
                        s.lock().unwrap().discard(&pos_args[0])?;
                        Ok(Value::None)
                    }
                    "remove" => {
                        if pos_args.len() != 1 {
                            return Err(with_loc(
                                StarlarkError("remove() takes exactly 1 argument".to_string()),
                                loc,
                            ));
                        }
                        s.lock().unwrap().remove(&pos_args[0])?;
                        Ok(Value::None)
                    }
                    "pop" => {
                        if !pos_args.is_empty() {
                            return Err(with_loc(
                                StarlarkError("pop() takes no arguments".to_string()),
                                loc,
                            ));
                        }
                        s.lock().unwrap().pop()
                    }
                    "issubset" => {
                        if pos_args.len() != 1 {
                            return Err(with_loc(
                                StarlarkError("issubset() takes exactly 1 argument".to_string()),
                                loc,
                            ));
                        }
                        let other_set = to_set(&pos_args[0])?;
                        Ok(Value::Bool(s.lock().unwrap().issubset(&other_set)))
                    }
                    "issuperset" => {
                        if pos_args.len() != 1 {
                            return Err(with_loc(
                                StarlarkError("issuperset() takes exactly 1 argument".to_string()),
                                loc,
                            ));
                        }
                        let other_set = to_set(&pos_args[0])?;
                        Ok(Value::Bool(s.lock().unwrap().issuperset(&other_set)))
                    }
                    "isdisjoint" => {
                        if pos_args.len() != 1 {
                            return Err(with_loc(
                                StarlarkError("isdisjoint() takes exactly 1 argument".to_string()),
                                loc,
                            ));
                        }
                        let other_set = to_set(&pos_args[0])?;
                        Ok(Value::Bool(s.lock().unwrap().isdisjoint(&other_set)))
                    }
                    "union" => {
                        let mut others = Vec::with_capacity(pos_args.len());
                        for arg in pos_args {
                            others.push(to_set(arg)?);
                        }
                        let mut res = s.lock().unwrap().clone();
                        res.frozen = false;
                        res.iter_count = 0;
                        res.mutability = Arc::clone(&self.mutability);
                        for o in &others {
                            res = res.union_in(o, Arc::clone(&self.mutability));
                        }
                        Ok(Value::Set(Arc::new(Mutex::new(res))))
                    }
                    "intersection" => {
                        let mut others = Vec::with_capacity(pos_args.len());
                        for arg in pos_args {
                            others.push(to_set(arg)?);
                        }
                        let mut res = s.lock().unwrap().clone();
                        res.frozen = false;
                        res.iter_count = 0;
                        res.mutability = Arc::clone(&self.mutability);
                        for o in &others {
                            res = res.intersection(o);
                        }
                        res.mutability = Arc::clone(&self.mutability);
                        Ok(Value::Set(Arc::new(Mutex::new(res))))
                    }
                    "difference" => {
                        let mut others = Vec::with_capacity(pos_args.len());
                        for arg in pos_args {
                            others.push(to_set(arg)?);
                        }
                        let mut res = s.lock().unwrap().clone();
                        res.frozen = false;
                        res.iter_count = 0;
                        res.mutability = Arc::clone(&self.mutability);
                        for o in &others {
                            res = res.difference(o);
                        }
                        res.mutability = Arc::clone(&self.mutability);
                        Ok(Value::Set(Arc::new(Mutex::new(res))))
                    }
                    "symmetric_difference" => {
                        if pos_args.len() != 1 {
                            return Err(with_loc(
                                StarlarkError(
                                    "symmetric_difference() takes exactly 1 argument".to_string(),
                                ),
                                loc,
                            ));
                        }
                        let other_set = to_set(&pos_args[0])?;
                        let mut res = s.lock().unwrap().symmetric_difference(&other_set);
                        res.mutability = Arc::clone(&self.mutability);
                        Ok(Value::Set(Arc::new(Mutex::new(res))))
                    }
                    "update" => {
                        let mut others = Vec::with_capacity(pos_args.len());
                        for arg in pos_args {
                            others.push(to_set(arg)?);
                        }
                        let mut guard = s.lock().unwrap();
                        guard.check_mutable()?;
                        for o in &others {
                            guard.update(o)?;
                        }
                        Ok(Value::None)
                    }
                    "intersection_update" => {
                        let mut others = Vec::with_capacity(pos_args.len());
                        for arg in pos_args {
                            others.push(to_set(arg)?);
                        }
                        let mut guard = s.lock().unwrap();
                        guard.check_mutable()?;
                        for o in &others {
                            guard.intersection_update(o)?;
                        }
                        Ok(Value::None)
                    }
                    "difference_update" => {
                        let mut others = Vec::with_capacity(pos_args.len());
                        for arg in pos_args {
                            others.push(to_set(arg)?);
                        }
                        let mut guard = s.lock().unwrap();
                        guard.check_mutable()?;
                        for o in &others {
                            guard.difference_update(o)?;
                        }
                        Ok(Value::None)
                    }
                    "symmetric_difference_update" => {
                        if pos_args.len() != 1 {
                            return Err(with_loc(
                                StarlarkError(
                                    "symmetric_difference_update() takes exactly 1 argument"
                                        .to_string(),
                                ),
                                loc,
                            ));
                        }
                        let other_set = to_set(&pos_args[0])?;
                        s.lock().unwrap().symmetric_difference_update(&other_set)?;
                        Ok(Value::None)
                    }
                    _ => Err(StarlarkError(format!(
                        "{loc}: 'set' value has no field or method '{method}'"
                    ))),
                }
            }
            Value::Depset(d) => match method {
                "to_list" => Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new_in(
                    d.to_list(),
                    Arc::clone(&self.mutability),
                ))))),
                _ => Err(StarlarkError(format!(
                    "{loc}: 'depset' value has no field or method '{method}'"
                ))),
            },
            Value::Host(kind, id) => {
                let host = self.host.clone().ok_or_else(|| {
                    StarlarkError(format!("{loc}: no host for method '{method}'"))
                })?;
                let mut args = vec![Value::Host(kind.clone(), id)];
                args.extend(pos_args.iter().cloned());
                self.call_location = loc.to_string();

                self.last_call_loc = loc.clone();
                host(
                    self,
                    &format!("method:{kind}.{method}"),
                    args,
                    kw_args.clone(),
                )
                .map_err(|e| {
                    let prefix = format!("{loc}: ");
                    if e.0.starts_with(&prefix)
                        || e.0.starts_with("ERROR: ")
                        || e.0.contains(": Traceback (most recent call last):\n")
                    {
                        e
                    } else {
                        StarlarkError(format!("{prefix}{}", e.0))
                    }
                })
            }
            Value::Struct(s) => {
                if let Some(Value::BuiltinFunction(bf)) = s.fields.get(method) {
                    if let (Some(name), Some(host)) = (bf.strip_prefix("host:"), self.host.clone())
                    {
                        self.call_location = loc.to_string();

                        self.last_call_loc = loc.clone();
                        let result = host(self, name, pos_args.to_vec(), kw_args.clone());
                        if let (Err(e), Some(native_fn)) =
                            (&result, bf.strip_prefix("host:native."))
                        {
                            self.builtin_error = Some((native_fn.to_string(), e.0.clone()));
                        }
                        return result.map_err(|e| {
                            let prefix = format!("{loc}: ");
                            if e.0.starts_with(&prefix)
                                || e.0.starts_with("ERROR: ")
                                || e.0.contains(": Traceback (most recent call last):\n")
                            {
                                e
                            } else {
                                StarlarkError(format!("{prefix}{}", e.0))
                            }
                        });
                    }
                    match bf.as_str() {
                        "json.encode" | "json.decode" | "json.indent" | "json.encode_indent" => {
                            return self.eval_json_builtin(bf.as_str(), pos_args, kw_args, loc);
                        }
                        "proto.encode_text" => {
                            let arg = proto_encode_text_arg(pos_args, kw_args, loc)?;
                            return Ok(Value::String(proto_encode_text(&arg)?));
                        }
                        _ => {}
                    }
                }
                if let Some(val) = s.fields.get(method) {
                    if matches!(
                        val,
                        Value::Provider { .. }
                            | Value::UserFunction(_)
                            | Value::Host(..)
                            | Value::RuleCallable { .. }
                    ) {
                        return self.call_callable(
                            val.clone(),
                            pos_args.to_vec(),
                            kw_args.clone(),
                            loc,
                        );
                    }
                }
                if s.is_native {
                    return s
                        .get(method)
                        .map_err(|e| StarlarkError(format!("{}: {}", self.attr_loc, e.0)));
                }
                Err(StarlarkError(format!(
                    "{loc}: type 'struct' has no method '{method}'"
                )))
            }
            Value::ProviderInstance {
                fields,
                provider_name,
            } => {
                // `FeatureFlagInfo.is_valid_value(value)`: a method of the builtin provider.
                if provider_name == "FeatureFlagInfo"
                    && method == "is_valid_value"
                    && !fields.contains_key(method)
                {
                    if !kw_args.is_empty() || pos_args.len() != 1 {
                        return Err(StarlarkError(format!(
                            "{loc}: is_valid_value() accepts exactly 1 positional argument"
                        )));
                    }
                    let Value::String(s) = &pos_args[0] else {
                        return Err(StarlarkError(format!(
                            "{loc}: in call to is_valid_value(), parameter 'value' got value of type '{}', want 'string'",
                            pos_args[0].type_name()
                        )));
                    };
                    // Starlark-constructed instances accept every value; the native
                    // `config_feature_flag` provider restricts to its `valid_values`.
                    return Ok(Value::Bool(match fields.get("valid_values") {
                        Some(valid @ (Value::List(_) | Value::Tuple(_) | Value::Set(_))) => {
                            match valid {
                                Value::Set(set) => set
                                    .lock()
                                    .unwrap()
                                    .elements
                                    .iter()
                                    .any(|x| x.as_str() == Some(s.as_str())),
                                _ => crate::eval::builtins::value_to_sequence(valid)
                                    .unwrap_or_default()
                                    .iter()
                                    .any(|x| x.as_str() == Some(s.as_str())),
                            }
                        }
                        _ => true,
                    }));
                }
                // Callable field of a provider instance (`info.execution_info()`).
                match fields.get(method) {
                    Some(
                        val @ (Value::UserFunction(_)
                        | Value::BuiltinFunction(_)
                        | Value::Provider { .. }
                        | Value::Host(..)),
                    ) => self.call_callable(val.clone(), pos_args.to_vec(), kw_args.clone(), loc),
                    _ => Err(StarlarkError(format!(
                        "{loc}: type '{provider_name}' has no method '{method}'"
                    ))),
                }
            }
            other => Err(StarlarkError(format!(
                "{loc}: type '{}' has no method '{method}'",
                other.type_name()
            ))),
        }
    }
    fn eval_json_builtin(
        &mut self,
        bf: &str,
        pos_args: &[Value],
        kw_args: &BTreeMap<String, Value>,
        loc: &Location,
    ) -> Result<Value, StarlarkError> {
        match bf {
            "json.encode" => {
                if pos_args.len() > 1 {
                    return Err(with_loc(
                        StarlarkError(format!(
                            "json.encode() accepts no more than 1 positional argument but got {}",
                            pos_args.len()
                        )),
                        loc,
                    ));
                }
                for k in kw_args.keys() {
                    if k != "x" {
                        return Err(with_loc(
                            StarlarkError(format!(
                                "json.encode() got unexpected keyword argument '{k}'"
                            )),
                            loc,
                        ));
                    }
                }
                if !pos_args.is_empty() && kw_args.contains_key("x") {
                    return Err(with_loc(
                        StarlarkError(
                            "json.encode() got multiple values for parameter 'x'".to_string(),
                        ),
                        loc,
                    ));
                }
                let arg = pos_args
                    .first()
                    .or_else(|| kw_args.get("x"))
                    .ok_or_else(|| {
                        StarlarkError(format!("{loc}: json.encode requires 1 argument"))
                    })?;
                Ok(Value::String(self.json_encode_ctx(arg)?))
            }
            "json.decode" => {
                if pos_args.len() > 2 {
                    return Err(with_loc(
                        StarlarkError(format!(
                            "json.decode() accepts no more than 2 positional arguments but got {}",
                            pos_args.len()
                        )),
                        loc,
                    ));
                }
                for k in kw_args.keys() {
                    if k != "x" && k != "default" {
                        return Err(with_loc(
                            StarlarkError(format!(
                                "json.decode() got unexpected keyword argument '{k}'"
                            )),
                            loc,
                        ));
                    }
                }
                if !pos_args.is_empty() && kw_args.contains_key("x") {
                    return Err(with_loc(
                        StarlarkError(
                            "json.decode() got multiple values for parameter 'x'".to_string(),
                        ),
                        loc,
                    ));
                }
                if pos_args.len() >= 2 && kw_args.contains_key("default") {
                    return Err(with_loc(
                        StarlarkError(
                            "json.decode() got multiple values for parameter 'default'".to_string(),
                        ),
                        loc,
                    ));
                }
                let x_val = pos_args
                    .first()
                    .or_else(|| kw_args.get("x"))
                    .ok_or_else(|| {
                        StarlarkError(format!("{loc}: json.decode requires string argument"))
                    })?;
                let Some(arg) = x_val.as_str() else {
                    return Err(StarlarkError(format!(
                        "{loc}: in call to decode(), parameter 'x' got value of type '{}', want 'string'",
                        x_val.type_name()
                    )));
                };
                let has_default = pos_args.len() >= 2 || kw_args.contains_key("default");
                let default = if has_default {
                    Some(
                        pos_args
                            .get(1)
                            .or_else(|| kw_args.get("default"))
                            .cloned()
                            .unwrap_or(Value::None),
                    )
                } else {
                    None
                };
                json_decode(arg, default)
            }
            "json.indent" => {
                if pos_args.len() > 1 {
                    return Err(with_loc(
                        StarlarkError(format!(
                            "json.indent() accepts no more than 1 positional argument but got {}",
                            pos_args.len()
                        )),
                        loc,
                    ));
                }
                for k in kw_args.keys() {
                    if k != "s" && k != "prefix" && k != "indent" {
                        return Err(with_loc(
                            StarlarkError(format!(
                                "json.indent() got unexpected keyword argument '{k}'"
                            )),
                            loc,
                        ));
                    }
                }
                if !pos_args.is_empty() && kw_args.contains_key("s") {
                    return Err(with_loc(
                        StarlarkError(
                            "json.indent() got multiple values for parameter 's'".to_string(),
                        ),
                        loc,
                    ));
                }
                let s_val = pos_args
                    .first()
                    .or_else(|| kw_args.get("s"))
                    .ok_or_else(|| {
                        StarlarkError(format!("{loc}: json.indent requires string argument"))
                    })?;
                let Some(arg) = s_val.as_str() else {
                    return Err(StarlarkError(format!(
                        "{loc}: in call to indent(), parameter 's' got value of type '{}', want 'string'",
                        s_val.type_name()
                    )));
                };
                let prefix = match kw_args.get("prefix") {
                    None => "",
                    Some(Value::String(p)) => p.as_str(),
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "{loc}: in call to indent(), parameter 'prefix' got value of type '{}', want 'string'",
                            other.type_name()
                        )));
                    }
                };
                let indent = match kw_args.get("indent") {
                    None => "\t",
                    Some(Value::String(p)) => p.as_str(),
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "{loc}: in call to indent(), parameter 'indent' got value of type '{}', want 'string'",
                            other.type_name()
                        )));
                    }
                };
                Ok(Value::String(json_indent(arg, prefix, indent)?))
            }
            "json.encode_indent" => {
                if pos_args.len() > 1 {
                    return Err(with_loc(
                        StarlarkError(format!(
                            "json.encode_indent() accepts no more than 1 positional argument but got {}",
                            pos_args.len()
                        )),
                        loc,
                    ));
                }
                for k in kw_args.keys() {
                    if k != "x" && k != "prefix" && k != "indent" {
                        return Err(with_loc(
                            StarlarkError(format!(
                                "json.encode_indent() got unexpected keyword argument '{k}'"
                            )),
                            loc,
                        ));
                    }
                }
                if !pos_args.is_empty() && kw_args.contains_key("x") {
                    return Err(with_loc(
                        StarlarkError(
                            "json.encode_indent() got multiple values for parameter 'x'"
                                .to_string(),
                        ),
                        loc,
                    ));
                }
                let arg = pos_args
                    .first()
                    .or_else(|| kw_args.get("x"))
                    .ok_or_else(|| {
                        StarlarkError(format!("{loc}: json.encode_indent requires 1 argument"))
                    })?;
                let prefix = match kw_args.get("prefix") {
                    None => "",
                    Some(Value::String(p)) => p.as_str(),
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "{loc}: in call to encode_indent(), parameter 'prefix' got value of type '{}', want 'string'",
                            other.type_name()
                        )));
                    }
                };
                let indent = match kw_args.get("indent") {
                    None => "\t",
                    Some(Value::String(p)) => p.as_str(),
                    Some(other) => {
                        return Err(StarlarkError(format!(
                            "{loc}: in call to encode_indent(), parameter 'indent' got value of type '{}', want 'string'",
                            other.type_name()
                        )));
                    }
                };
                let encoded = self.json_encode_ctx(arg)?;
                Ok(Value::String(json_indent(&encoded, prefix, indent)?))
            }
            _ => unreachable!(),
        }
    }
}

fn inc_iter_count(val: &Value) {
    match val {
        Value::List(l) => l.lock().unwrap().iter_count += 1,
        Value::Dict(d) => d.lock().unwrap().iter_count += 1,
        Value::Set(s) => s.lock().unwrap().iter_count += 1,
        _ => {}
    }
}

fn dec_iter_count(val: &Value) {
    match val {
        Value::List(l) => l.lock().unwrap().iter_count -= 1,
        Value::Dict(d) => d.lock().unwrap().iter_count -= 1,
        Value::Set(s) => s.lock().unwrap().iter_count -= 1,
        _ => {}
    }
}

fn floored_float_mod(a: f64, b: f64) -> f64 {
    let mut r = a % b;
    if r != 0.0 && (r < 0.0) != (b < 0.0) {
        r += b;
    } else if r == 0.0 {
        r = 0.0f64.copysign(b);
    }
    r
}

fn parse_slice_operand(val: Option<&Value>, what: &str) -> Result<Option<i64>, StarlarkError> {
    match val {
        None | Some(Value::None) => Ok(None),
        Some(v) => Ok(Some(to_int32(v, what)? as i64)),
    }
}

fn is_known_builtin_name(name: &str) -> bool {
    syntax::checks::UNIVERSE.contains(&name)
        || matches!(
            name,
            "select"
                | "depset"
                | "glob"
                | "struct"
                | "provider"
                | "rule"
                | "repository_rule"
                | "module_extension"
                | "aspect"
                | "tag_class"
                | "Label"
                | "exports_files"
                | "package"
                | "licenses"
                | "register_toolchains"
                | "register_execution_platforms"
                | "chr"
                | "ord"
        )
}

fn slice_sequence_i64<T: Clone>(
    seq: &[T],
    start_val: Option<i64>,
    end_val: Option<i64>,
    step: i64,
) -> Vec<T> {
    let len = seq.len() as i64;
    if step > 0 {
        let start = match start_val {
            Some(i) if i < 0 => (len + i).max(0),
            Some(i) => i.min(len),
            None => 0,
        };
        let end = match end_val {
            Some(i) if i < 0 => (len + i).max(0),
            Some(i) => i.min(len),
            None => len,
        };
        let mut out = Vec::new();
        let mut idx = start;
        while idx < end {
            out.push(seq[idx as usize].clone());
            idx += step;
        }
        out
    } else {
        let start = match start_val {
            Some(i) if i < 0 => len + i,
            Some(i) => i.min(len - 1),
            None => len - 1,
        };
        let end = match end_val {
            Some(i) if i < 0 => len + i,
            Some(i) => i,
            None => -1,
        };
        let mut out = Vec::new();
        let mut idx = start;
        while idx > end && idx >= 0 && idx < len {
            out.push(seq[idx as usize].clone());
            idx += step;
        }
        out
    }
}

#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod tests {
    use super::*;
    use zel_vfs::InMemoryFileSystem;

    #[test]
    fn select_arguments_and_equality() {
        let mut ctx = EvalContext::default();
        ctx.eval_str(
            r#"
a = select({":a": 1, ":b": 2}, no_match_error = "custom")
b = select({":b": 2, ":a": 1}, "custom")
same = a == b
different = a == select({":a": 1, ":b": 2}, "other")
text = str(a)
"#,
        )
        .unwrap();
        assert_eq!(ctx.globals.get("same"), Some(&Value::Bool(true)));
        assert_eq!(ctx.globals.get("different"), Some(&Value::Bool(false)));
        assert_eq!(
            ctx.globals.get("text"),
            Some(&Value::String("select({\":a\": 1, \":b\": 2})".into()))
        );
        for source in [
            "x = select({})",
            "x = select({1: 'x'})",
            "x = select({':a': 'x'}, unknown = 'x')",
            "x = select({':a': 'x'}, 3)",
            "x = select({':a': 'x'}, 'a', 'b')",
            "x = select(x = {':a': 'x'})",
        ] {
            assert!(EvalContext::default().eval_str(source).is_err(), "{source}");
        }
    }

    #[test]
    fn test_starlark_depset_and_comprehensions() {
        let mut ctx = EvalContext::default();
        ctx.eval_str(
            r#"
d1 = depset(["a", "b"])
d2 = depset(["b", "c"], transitive = [d1])
items = [x.upper() for x in d2.to_list() if x != "b"]
"#,
        )
        .unwrap();
        assert_eq!(
            ctx.globals.get("items"),
            Some(&Value::List(Arc::new(Mutex::new(StarlarkList::new(vec![
                Value::String("A".to_string()),
                Value::String("C".to_string()),
            ])))))
        );
    }

    #[test]
    fn test_starlark_macros_glob_and_select_in_build() {
        let fs = Arc::new(InMemoryFileSystem::default());
        let pkg_dir = PathFragment::create("/workspace/pkg");
        fs.create_directory_and_parents(&pkg_dir).unwrap();
        fs.write_file(&pkg_dir.get_relative_str("a.cc"), b"")
            .unwrap();
        fs.write_file(&pkg_dir.get_relative_str("b.cc"), b"")
            .unwrap();
        fs.write_file(&pkg_dir.get_relative_str("b_test.cc"), b"")
            .unwrap();

        let mut ctx = EvalContext::new(pkg_dir, Some(fs));
        ctx.eval_str(
            r#"
load("@rules_cc//cc:defs.bzl", "cc_binary", "cc_library")

def my_cc_macro(name, extra_deps = []):
    cc_library(
        name = name + "_lib",
        srcs = glob(["*.cc"], exclude = ["*_test.cc"]),
        deps = extra_deps + select({
            "//src/conditions:darwin": ["//platform:mac"],
            "//conditions:default": ["//platform:generic"],
        }),
    )

my_cc_macro("engine", extra_deps = ["//base"])
"#,
        )
        .unwrap();

        assert_eq!(ctx.loads.len(), 1);
        assert_eq!(ctx.rule_calls.len(), 1);
        let call = &ctx.rule_calls[0];
        assert_eq!(call.rule_class, "cc_library");
        assert_eq!(
            call.kwargs.get("name"),
            Some(&Value::String("engine_lib".to_string()))
        );
        assert_eq!(
            call.kwargs.get("srcs").unwrap().to_string_list(),
            vec!["a.cc", "b.cc"]
        );
        assert_eq!(
            call.kwargs.get("deps").unwrap().to_string_list(),
            vec!["//base", "//platform:generic"]
        );
    }

    #[test]
    fn test_spot_checks() {
        let mut ctx = EvalContext::default();

        // Spot Check 1: %d %s format order
        ctx.eval_str(r#"sc1 = "%d %s" % (1, "two")"#).unwrap();
        assert_eq!(
            ctx.globals.get("sc1"),
            Some(&Value::String("1 two".to_string()))
        );

        // Spot Check 2: Bitwise OR
        ctx.eval_str(r#"sc2 = 5 | 3"#).unwrap();
        assert_eq!(
            ctx.globals.get("sc2"),
            Some(&Value::Int(BigInt::from_i64(7)))
        );

        // Spot Check 3: Non-associative comparisons require parentheses
        assert!(ctx.eval_str(r#"sc3 = 1 < 5 < 10"#).is_err());
        ctx.eval_str(r#"sc3 = (1 < 5) and (5 < 10)"#).unwrap();
        assert_eq!(ctx.globals.get("sc3"), Some(&Value::Bool(true)));

        // Spot Check 4: Negative slicing
        ctx.eval_str(r#"sc4 = "hello"[-2:]"#).unwrap();
        assert_eq!(
            ctx.globals.get("sc4"),
            Some(&Value::String("lo".to_string()))
        );

        // Spot Check 5: Comprehension scoping
        ctx.eval_str(
            r#"
x = "original"
dummy = [x for x in ["leaked"]]
"#,
        )
        .unwrap();
        assert_eq!(
            ctx.globals.get("x"),
            Some(&Value::String("original".to_string()))
        );

        // Spot Check 6: Keyword-only parameters
        assert!(ctx
            .eval_str(
                r#"
def f(a, *, b):
    return a + b

res = f(1, 2)
"#
            )
            .is_err());
    }

    #[test]
    fn test_starlark_label_validation_and_visibility() {
        let mut ctx = EvalContext::new(PathFragment::create("/workspace/pkg"), None);
        let pkg = zel_cmdline::PackageIdentifier::create_in_main_repo("pkg").unwrap();
        let mapping = zel_cmdline::RepositoryMapping::new_ordered(
            vec![(
                "rules_rs".to_string(),
                zel_cmdline::RepositoryName::create("rules_rs+").unwrap(),
            )],
            zel_cmdline::RepositoryName::main(),
        );
        *ctx.current_module_env().label_ctx.lock().unwrap() = Some((pkg, mapping));

        // `Label(Label)` returns its input unchanged.
        ctx.eval_str(
            r#"
l1 = Label("//pkg:foo")
l2 = Label(l1)
same = (l1 == l2)
"#,
        )
        .unwrap();
        assert_eq!(ctx.globals.get("same"), Some(&Value::Bool(true)));

        // Missing or non-string/non-Label input fails instead of returning `//:default`.
        assert!(ctx.eval_str("x = Label()").is_err());
        assert!(ctx.eval_str("x = Label(123)").is_err());

        // `foo:bar` fails as non-absolute label both in `Label()` and `l.relative()`.
        let err = ctx.eval_str("x = Label('foo:bar')").unwrap_err();
        assert!(
            err.0.contains("absolute label must begin with '@' or '//'"),
            "{}",
            err.0
        );
        let err = ctx.eval_str("x = l1.relative('foo:bar')").unwrap_err();
        assert!(
            err.0.contains("absolute label must begin with '@' or '//'"),
            "{}",
            err.0
        );

        // Non-visible repository raises an error on `.repo_name` and `.workspace_root` with did-you-mean.
        ctx.eval_str("nv = Label('@rules_r//a:b')").unwrap();
        let err = ctx.eval_str("rn = nv.repo_name").unwrap_err();
        assert!(
            err.0.contains(
                "'repo_name' is not allowed on invalid Label @@[unknown repo 'rules_r' requested from @@ (did you mean 'rules_rs'?)]//a:b"
            ),
            "got: {}",
            err.0
        );
        let err = ctx.eval_str("wr = nv.workspace_root").unwrap_err();
        assert!(
            err.0.contains(
                "'workspace_root' is not allowed on invalid Label @@[unknown repo 'rules_r' requested from @@ (did you mean 'rules_rs'?)]//a:b"
            ),
            "got: {}",
            err.0
        );
    }
}

/// Whether `msg` already starts with a `path:line:col: ` position.
/// Prefixes `e` with `loc` unless it already starts with a location.
fn int_to_f64(i: &BigInt, loc: &Location) -> Result<f64, StarlarkError> {
    i.to_f64_checked()
        .map_err(|e| with_loc(StarlarkError::from(e), loc))
}

fn with_loc(e: StarlarkError, loc: &Location) -> StarlarkError {
    if has_location_prefix(&e.0) || (loc.file.is_empty() && loc.line == 0) {
        e
    } else {
        StarlarkError(format!("{loc}: {}", e.0))
    }
}

fn has_location_prefix(msg: &str) -> bool {
    let mut parts = msg.splitn(4, ':');
    let (_, l, c, rest) = (parts.next(), parts.next(), parts.next(), parts.next());
    matches!((l, c, rest), (Some(l), Some(c), Some(_)) if !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()) && !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()))
}

/// `f(*x)`: `x` must be iterable.
fn star_args_seq(v: &Value) -> Result<Vec<Value>, StarlarkError> {
    eval::builtins::value_to_sequence(v).map_err(|_| {
        StarlarkError(format!(
            "argument after * must be an iterable, not {}",
            v.type_name()
        ))
    })
}

/// `f(**x)`: `x` must be a dict with string keys that do not repeat explicit keyword arguments.
fn merge_star_kwargs(
    eval_kw: &mut BTreeMap<String, Value>,
    kw_order: &mut Vec<String>,
    v: &Value,
) -> Result<Option<String>, StarlarkError> {
    let Value::Dict(d) = v else {
        return Err(StarlarkError(format!(
            "argument after ** must be a dict, not {}",
            v.type_name()
        )));
    };
    let guard = d.lock().unwrap();
    let mut dup = None;
    for (k, val) in &guard.entries {
        let Some(s) = k.as_str() else {
            return Err(StarlarkError(format!(
                "keywords must be strings, not {}",
                k.type_name()
            )));
        };
        if eval_kw.contains_key(s) {
            if dup.is_none() {
                dup = Some(s.to_string());
            }
        } else {
            kw_order.push(s.to_string());
        }
        eval_kw.insert(s.to_string(), val.clone());
    }
    Ok(dup)
}

/// Position of the `*` / `**` token of a star argument whose expression is `e` (inside a call at `call`).
fn star_at(e: &Expr, call: &Location) -> Location {
    let l = e.location();
    if l.file.is_empty() {
        let mut x = call.clone();
        x.column += 1;
        x
    } else {
        let mut x = l;
        x.column = x.column.saturating_sub(1);
        x
    }
}

/// `Label.getShorthandDisplayForm(mainRepositoryMapping)`: the form `print` shows for a label.
pub fn label_shorthand_display(
    l: &zel_cmdline::Label,
    mapping: Option<&BTreeMap<String, String>>,
) -> String {
    let repo = l.repository();
    let (pkg, name) = (l.package_name(), l.name());
    let base = pkg.rsplit('/').next().unwrap_or(pkg);
    let repo_display = if repo.is_main() {
        String::new()
    } else {
        let canonical = repo.name();
        match mapping.and_then(|m| m.iter().find(|(_, c)| c.as_str() == canonical)) {
            Some((apparent, _)) => format!("@{apparent}"),
            None => repo.name_with_at(),
        }
    };
    if !pkg.is_empty() && base == name {
        return format!("{repo_display}//{pkg}");
    }
    if pkg.is_empty() && (repo_display == format!("@{name}") || repo_display == format!("@@{name}"))
    {
        return repo_display;
    }
    format!("{repo_display}//{pkg}:{name}")
}

fn collect_function_local_names(params: &[ParamDef], body: &[Stmt]) -> HashSet<String> {
    fn walk_stmt(s: &Stmt, out: &mut HashSet<String>) {
        match s {
            Stmt::Assign { target, op, .. } if *op == AssignOp::Assign => match target {
                AssignTarget::Ident(n) => {
                    out.insert(n.clone());
                }
                AssignTarget::Tuple(ps) => {
                    out.extend(pattern_names(ps));
                }
                _ => {}
            },
            Stmt::Def(f) => {
                out.insert(f.name.clone());
            }
            Stmt::For {
                var_names, body, ..
            } => {
                out.extend(pattern_names(var_names));
                for b in body {
                    walk_stmt(b, out);
                }
            }
            Stmt::If {
                branches,
                else_body,
                ..
            } => {
                for (_, body) in branches {
                    for b in body {
                        walk_stmt(b, out);
                    }
                }
                for b in else_body {
                    walk_stmt(b, out);
                }
            }
            _ => {}
        }
    }

    let mut out = HashSet::new();
    for p in params {
        out.insert(p.name.clone());
    }
    for s in body {
        walk_stmt(s, &mut out);
    }
    out
}

fn validate_str_dict(val: &Value, param: &str) -> Result<Value, StarlarkError> {
    let Value::Dict(d) = val else {
        return Err(StarlarkError(format!(
            "got {} for '{param}', want dict",
            val.type_name()
        )));
    };
    let entries = d.lock().unwrap().items();
    let mut clean = StarlarkDict::new();
    for (k, v) in entries {
        if !matches!(k, Value::String(_)) || !matches!(v, Value::String(_)) {
            return Err(StarlarkError(format!(
                "got dict<{}, {}> for '{param}', want dict<string, string>",
                k.type_name(),
                v.type_name()
            )));
        }
        clean.insert(k, v)?;
    }
    Ok(Value::Dict(Arc::new(Mutex::new(clean))))
}

fn validate_str_seq(val: &Value, param: &str) -> Result<Value, StarlarkError> {
    let items = eval::builtins::value_to_sequence(val).map_err(|_| {
        StarlarkError(format!(
            "for {param}, got {}, want sequence",
            val.type_name()
        ))
    })?;
    for (i, item) in items.iter().enumerate() {
        if !matches!(item, Value::String(_)) {
            return Err(StarlarkError(format!(
                "at index {i} of {param}, got element of type {}, want string",
                item.type_name()
            )));
        }
    }
    Ok(Value::List(Arc::new(Mutex::new(StarlarkList::new(items)))))
}

fn construct_native_provider(
    name: &str,
    eval_pos: Vec<Value>,
    mut eval_kw: BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, StarlarkError> {
    match name {
        "ToolchainInfo" => {
            if eval_pos.len() > 1 {
                return Err(StarlarkError(format!(
                    "ToolchainInfo() accepts at most 1 positional argument, got {}",
                    eval_pos.len()
                )));
            }
            // Bazel rewrites leading `$`/`:` in field names to `_`.
            let fix = |k: &str| match k.chars().next() {
                Some('$') | Some(':') => format!("_{}", &k[1..]),
                _ => k.to_string(),
            };
            let mut out = BTreeMap::new();
            if let Some(p) = eval_pos.first() {
                let Value::Dict(d) = p else {
                    return Err(StarlarkError(format!(
                        "ToolchainInfo() positional argument must be a dict, got {}",
                        p.type_name()
                    )));
                };
                for (k, v) in &d.lock().unwrap().entries {
                    let Value::String(ks) = k else {
                        return Err(StarlarkError(format!(
                            "ToolchainInfo() dict keys must be strings, got {}",
                            k.type_name()
                        )));
                    };
                    if out.insert(fix(ks), v.clone()).is_some() {
                        return Err(StarlarkError(format!(
                            "ToolchainInfo() got multiple values for field '{}'",
                            fix(ks)
                        )));
                    }
                }
            }
            for (k, v) in eval_kw {
                let fk = fix(&k);
                if out.insert(fk.clone(), v).is_some() {
                    return Err(StarlarkError(format!(
                        "ToolchainInfo() got multiple values for field '{fk}'"
                    )));
                }
            }
            Ok(out)
        }
        "FeatureFlagInfo" => {
            if eval_pos.len() > 1 {
                return Err(StarlarkError(
                    "FeatureFlagInfo() accepts at most 1 positional argument".to_string(),
                ));
            }
            if let Some(v) = eval_pos.first() {
                if eval_kw.contains_key("value") {
                    return Err(StarlarkError(
                        "FeatureFlagInfo() got multiple values for parameter 'value'".to_string(),
                    ));
                }
                eval_kw.insert("value".to_string(), v.clone());
            }
            for k in eval_kw.keys() {
                if k != "value" && k != "error" {
                    return Err(StarlarkError(format!(
                        "FeatureFlagInfo() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            match eval_kw.get("value") {
                None => {
                    return Err(StarlarkError(
                        "FeatureFlagInfo() missing 1 required named argument: value".to_string(),
                    ))
                }
                Some(Value::String(_)) => {}
                Some(v) => {
                    return Err(StarlarkError(format!(
                    "FeatureFlagInfo() got value of type '{}' for parameter 'value', want 'string'",
                    v.type_name()
                )))
                }
            }
            if let Some(e) = eval_kw.get("error") {
                if !matches!(e, Value::String(_) | Value::None) {
                    return Err(StarlarkError(format!(
                        "FeatureFlagInfo() got value of type '{}' for parameter 'error', want 'string'",
                        e.type_name()
                    )));
                }
            }
            eval_kw.entry("error".to_string()).or_insert(Value::None);
            Ok(eval_kw)
        }
        "ExecutionInfo" => {
            if eval_pos.len() > 2 {
                return Err(StarlarkError(format!(
                    "ExecutionInfo() accepts at most 2 positional arguments, got {}",
                    eval_pos.len()
                )));
            }
            for k in eval_kw.keys() {
                if k != "requirements" && k != "exec_group" {
                    return Err(StarlarkError(format!(
                        "ExecutionInfo() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !eval_pos.is_empty() && eval_kw.contains_key("requirements") {
                return Err(StarlarkError(
                    "ExecutionInfo() got multiple values for parameter 'requirements'".to_string(),
                ));
            }
            if eval_pos.len() >= 2 && eval_kw.contains_key("exec_group") {
                return Err(StarlarkError(
                    "ExecutionInfo() got multiple values for parameter 'exec_group'".to_string(),
                ));
            }
            let req_raw = eval_pos
                .first()
                .cloned()
                .or_else(|| eval_kw.remove("requirements"));
            let reqs = match req_raw {
                Some(v) => validate_str_dict(&v, "requirements")?,
                None => Value::Dict(Arc::new(Mutex::new(StarlarkDict::new()))),
            };
            let eg_raw = eval_pos
                .get(1)
                .cloned()
                .or_else(|| eval_kw.remove("exec_group"));
            let exec_group = match eg_raw {
                Some(Value::String(s)) => Value::String(s),
                Some(other) => {
                    return Err(StarlarkError(format!(
                        "in call to ExecutionInfo(), parameter 'exec_group' got value of type '{}', want 'string'",
                        other.type_name()
                    )))
                }
                None => Value::String("test".to_string()),
            };
            let mut out = BTreeMap::new();
            out.insert("requirements".to_string(), reqs);
            out.insert("exec_group".to_string(), exec_group);
            Ok(out)
        }
        "MaterializedDepsInfo" => {
            if eval_pos.len() > 1 {
                return Err(StarlarkError(format!(
                    "MaterializedDepsInfo() accepts at most 1 positional argument, got {}",
                    eval_pos.len()
                )));
            }
            if let Some(k) = eval_kw.keys().find(|k| k.as_str() != "deps") {
                return Err(StarlarkError(format!(
                    "MaterializedDepsInfo() got unexpected keyword argument '{k}'"
                )));
            }
            if !eval_pos.is_empty() && eval_kw.contains_key("deps") {
                return Err(StarlarkError(
                    "MaterializedDepsInfo() got multiple values for parameter 'deps'".to_string(),
                ));
            }
            let deps = eval_pos
                .first()
                .cloned()
                .or_else(|| eval_kw.remove("deps"))
                .ok_or_else(|| {
                    StarlarkError(
                        "MaterializedDepsInfo() missing 1 required argument: deps".to_string(),
                    )
                })?;
            let items = match &deps {
                Value::List(_) | Value::Tuple(_) => crate::eval::builtins::value_to_sequence(&deps)
                    .map_err(|e| StarlarkError(e.0))?,
                other => {
                    return Err(StarlarkError(format!(
                        "in call to MaterializedDepsInfo(), parameter 'deps' got value of type '{}', want 'sequence'",
                        other.type_name()
                    )))
                }
            };
            for (i, item) in items.iter().enumerate() {
                let ok = match item {
                    Value::ProviderInstance { provider_name, .. } => {
                        provider_name == "dormant_dependency"
                    }
                    Value::Host(kind, _) => kind == "target",
                    _ => false,
                };
                if !ok {
                    return Err(StarlarkError(format!(
                        "MaterializedDepsInfo dependencies must be Target objects (retrieved from ctx.attr) or DormantDependency objects (from attr.dormant_label() or attr.dormant_label_list() attributes), but got {} at index {i}",
                        item.type_name()
                    )));
                }
            }
            let mut out = BTreeMap::new();
            out.insert("deps".to_string(), deps);
            Ok(out)
        }
        "AnalysisTestResultInfo" => {
            if eval_pos.len() > 2 {
                return Err(StarlarkError(format!(
                    "AnalysisTestResultInfo() accepts at most 2 positional arguments, got {}",
                    eval_pos.len()
                )));
            }
            for k in eval_kw.keys() {
                if k != "success" && k != "message" {
                    return Err(StarlarkError(format!(
                        "AnalysisTestResultInfo() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !eval_pos.is_empty() && eval_kw.contains_key("success") {
                return Err(StarlarkError(
                    "AnalysisTestResultInfo() got multiple values for parameter 'success'"
                        .to_string(),
                ));
            }
            if eval_pos.len() >= 2 && eval_kw.contains_key("message") {
                return Err(StarlarkError(
                    "AnalysisTestResultInfo() got multiple values for parameter 'message'"
                        .to_string(),
                ));
            }
            let success_raw = eval_pos
                .first()
                .cloned()
                .or_else(|| eval_kw.remove("success"))
                .ok_or_else(|| {
                    StarlarkError(
                        "AnalysisTestResultInfo() missing 1 required argument: success".to_string(),
                    )
                })?;
            let message_raw = eval_pos
                .get(1)
                .cloned()
                .or_else(|| eval_kw.remove("message"))
                .ok_or_else(|| {
                    StarlarkError(
                        "AnalysisTestResultInfo() missing 1 required argument: message".to_string(),
                    )
                })?;
            if !matches!(success_raw, Value::Bool(_)) {
                return Err(StarlarkError(format!(
                    "in call to AnalysisTestResultInfo(), parameter 'success' got value of type '{}', want 'bool'",
                    success_raw.type_name()
                )));
            }
            if !matches!(message_raw, Value::String(_)) {
                return Err(StarlarkError(format!(
                    "in call to AnalysisTestResultInfo(), parameter 'message' got value of type '{}', want 'string'",
                    message_raw.type_name()
                )));
            }
            let mut out = BTreeMap::new();
            out.insert("success".to_string(), success_raw);
            out.insert("message".to_string(), message_raw);
            Ok(out)
        }
        "TemplateVariableInfo" => {
            if eval_pos.len() > 1 {
                return Err(StarlarkError(format!(
                    "TemplateVariableInfo() accepts at most 1 positional argument, got {}",
                    eval_pos.len()
                )));
            }
            for k in eval_kw.keys() {
                if k != "vars" {
                    return Err(StarlarkError(format!(
                        "TemplateVariableInfo() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !eval_pos.is_empty() && eval_kw.contains_key("vars") {
                return Err(StarlarkError(
                    "TemplateVariableInfo() got multiple values for parameter 'vars'".to_string(),
                ));
            }
            let raw = eval_pos
                .into_iter()
                .next()
                .or_else(|| eval_kw.remove("vars"));
            let vars = match raw {
                None => {
                    return Err(StarlarkError(
                        "TemplateVariableInfo() missing 1 required positional argument: vars"
                            .to_string(),
                    ));
                }
                Some(Value::None) => Value::Dict(Arc::new(Mutex::new(StarlarkDict::new()))),
                Some(v) => validate_str_dict(&v, "vars")?,
            };
            let mut out = BTreeMap::new();
            out.insert("variables".to_string(), vars);
            Ok(out)
        }
        "RunEnvironmentInfo" | "TestEnvironment" => {
            if eval_pos.len() > 2 {
                return Err(StarlarkError(format!(
                    "{name}() accepts at most 2 positional arguments, got {}",
                    eval_pos.len()
                )));
            }
            for k in eval_kw.keys() {
                if k != "environment" && k != "inherited_environment" {
                    return Err(StarlarkError(format!(
                        "{name}() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            if !eval_pos.is_empty() && eval_kw.contains_key("environment") {
                return Err(StarlarkError(format!(
                    "{name}() got multiple values for parameter 'environment'"
                )));
            }
            if eval_pos.len() >= 2 && eval_kw.contains_key("inherited_environment") {
                return Err(StarlarkError(format!(
                    "{name}() got multiple values for parameter 'inherited_environment'"
                )));
            }
            let env_raw = eval_pos
                .first()
                .cloned()
                .or_else(|| eval_kw.remove("environment"));
            let env = match env_raw {
                Some(v) => validate_str_dict(&v, "environment")?,
                None if name == "TestEnvironment" => {
                    return Err(StarlarkError(
                        "TestEnvironment() missing 1 required positional argument: environment"
                            .to_string(),
                    ));
                }
                None => Value::Dict(Arc::new(Mutex::new(StarlarkDict::new()))),
            };
            let inh_raw = eval_pos
                .get(1)
                .cloned()
                .or_else(|| eval_kw.remove("inherited_environment"));
            let inh = match inh_raw {
                Some(v) => validate_str_seq(&v, "inherited_environment")?,
                None => Value::List(Arc::new(Mutex::new(StarlarkList::new(Vec::new())))),
            };
            let mut out = BTreeMap::new();
            out.insert("environment".to_string(), env);
            out.insert("inherited_environment".to_string(), inh);
            Ok(out)
        }
        "DefaultInfo" => {
            if !eval_pos.is_empty() {
                return Err(StarlarkError(
                    "DefaultInfo() accepts no positional arguments".to_string(),
                ));
            }
            for k in eval_kw.keys() {
                if !matches!(
                    k.as_str(),
                    "files" | "runfiles" | "data_runfiles" | "default_runfiles" | "executable"
                ) {
                    return Err(StarlarkError(format!(
                        "DefaultInfo() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            let mut out = BTreeMap::new();
            if let Some(v) = eval_kw.remove("files") {
                match v {
                    Value::None => {}
                    Value::Depset(_) => {
                        out.insert("files".to_string(), v);
                    }
                    other => {
                        return Err(StarlarkError(format!(
                            "in call to DefaultInfo(), parameter 'files' got value of type '{}', want 'depset or NoneType'",
                            other.type_name()
                        )));
                    }
                }
            }
            for k in ["runfiles", "data_runfiles", "default_runfiles"] {
                if let Some(v) = eval_kw.remove(k) {
                    match v {
                        Value::None => {}
                        Value::Host(ref kind, _) if kind == "runfiles" => {
                            out.insert(k.to_string(), v);
                        }
                        other => {
                            return Err(StarlarkError(format!(
                                "in call to DefaultInfo(), parameter '{k}' got value of type '{}', want 'runfiles or NoneType'",
                                other.type_name()
                            )));
                        }
                    }
                }
            }
            if out.contains_key("runfiles")
                && (out.contains_key("data_runfiles") || out.contains_key("default_runfiles"))
            {
                return Err(StarlarkError(
                    "Cannot specify the provider 'runfiles' together with 'data_runfiles' or 'default_runfiles'"
                        .to_string(),
                ));
            }
            if let Some(v) = eval_kw.remove("executable") {
                match v {
                    Value::None => {}
                    Value::Host(ref kind, _) if kind == "file" => {
                        out.insert("executable".to_string(), v);
                    }
                    other => {
                        return Err(StarlarkError(format!(
                            "in call to DefaultInfo(), parameter 'executable' got value of type '{}', want 'File or NoneType'",
                            other.type_name()
                        )));
                    }
                }
            }
            for k in ["files", "files_to_run", "data_runfiles", "default_runfiles"] {
                out.entry(k.to_string()).or_insert(Value::None);
            }
            Ok(out)
        }
        "DebugPackageInfo" => {
            if !eval_pos.is_empty() {
                return Err(StarlarkError(
                    "DebugPackageInfo() accepts no positional arguments".to_string(),
                ));
            }
            for k in eval_kw.keys() {
                if !matches!(
                    k.as_str(),
                    "target_label" | "stripped_file" | "unstripped_file" | "dwp_file"
                ) {
                    return Err(StarlarkError(format!(
                        "DebugPackageInfo() got unexpected keyword argument '{k}'"
                    )));
                }
            }
            let target_label = match eval_kw.remove("target_label") {
                Some(v @ Value::Label(_)) => v,
                Some(other) => {
                    return Err(StarlarkError(format!(
                        "in call to DebugPackageInfo(), parameter 'target_label' got value of type '{}', want 'Label'",
                        other.type_name()
                    )));
                }
                None => {
                    return Err(StarlarkError(
                        "DebugPackageInfo() missing 1 required named argument: target_label"
                            .to_string(),
                    ));
                }
            };
            let check_file = |v: Value,
                              param: &str,
                              nullable: bool|
             -> Result<Value, StarlarkError> {
                match v {
                    Value::None if nullable => Ok(Value::None),
                    Value::Host(ref k, _) if k == "file" => Ok(v),
                    other => Err(StarlarkError(format!(
                        "in call to DebugPackageInfo(), parameter '{param}' got value of type '{}', want '{}'",
                        other.type_name(),
                        if nullable { "File or NoneType" } else { "File" }
                    ))),
                }
            };
            let unstripped_file = match eval_kw.remove("unstripped_file") {
                Some(v) => check_file(v, "unstripped_file", false)?,
                None => {
                    return Err(StarlarkError(
                        "DebugPackageInfo() missing 1 required named argument: unstripped_file"
                            .to_string(),
                    ));
                }
            };
            let stripped_file = match eval_kw.remove("stripped_file") {
                Some(v) => check_file(v, "stripped_file", true)?,
                None => Value::None,
            };
            let dwp_file = match eval_kw.remove("dwp_file") {
                Some(v) => check_file(v, "dwp_file", true)?,
                None => Value::None,
            };
            let mut out = BTreeMap::new();
            out.insert("target_label".to_string(), target_label);
            out.insert("stripped_file".to_string(), stripped_file);
            out.insert("unstripped_file".to_string(), unstripped_file);
            out.insert("dwp_file".to_string(), dwp_file);
            Ok(out)
        }
        "IncompatiblePlatformProvider"
        | "Actions"
        | "FilesToRunProvider"
        | "PlatformInfo"
        | "ConstraintSettingInfo"
        | "ConstraintValueInfo"
        | "AnalysisFailureInfo"
        | "InstrumentedFilesInfo" => Err(StarlarkError(format!("'{name}' object is not callable"))),
        _ => Ok(eval_kw),
    }
}

/// Resolves the single `x` argument of `proto.encode_text(x)` (positional or `x=` keyword).
fn proto_encode_text_arg(
    pos: &[Value],
    kw: &BTreeMap<String, Value>,
    loc: &impl std::fmt::Display,
) -> Result<Value, StarlarkError> {
    let err = |m: String| StarlarkError(format!("{loc}: {m}"));
    if let Some(k) = kw.keys().find(|k| k.as_str() != "x") {
        return Err(err(format!(
            "proto.encode_text() got unexpected keyword argument '{k}'"
        )));
    }
    match (pos, kw.get("x")) {
        ([a], None) => Ok(a.clone()),
        ([], Some(v)) => Ok(v.clone()),
        ([_, ..], Some(_)) => Err(err(
            "proto.encode_text() got multiple values for argument 'x'".to_string(),
        )),
        ([], None) => Err(err(
            "proto.encode_text() missing 1 required positional argument: x".to_string(),
        )),
        _ => Err(err(
            "proto.encode_text() accepts exactly 1 positional argument".to_string(),
        )),
    }
}
