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

//! Starlark static type checking (`Types.java`, `StarlarkType.java`, `TypeResolver.java`,
//! `TypeChecker.java`).
//!
//! The checker is gradual: anything it cannot model infers as [`StarlarkType::Any`], which is
//! compatible with every type, so unannotated code is never rejected. It only runs when
//! `--experimental_starlark_type_checking` is enabled.

use crate::syntax::ast::{
    AssignOp, AssignTarget, BinaryOpKind, CmpOp, CompClause, Expr, ParamDef, Pattern, Stmt,
    UnaryOpKind,
};
use crate::syntax::location::Location;
use crate::types::value::Value;
use std::collections::HashMap;
use std::fmt;

/// The Starlark type lattice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StarlarkType {
    /// Compatible with every type (top and bottom of the gradual lattice).
    Any,
    /// The empty type: a subtype of every type.
    Never,
    None,
    Bool,
    Int,
    Float,
    Str,
    List(Box<StarlarkType>),
    Dict(Box<StarlarkType>, Box<StarlarkType>),
    Set(Box<StarlarkType>),
    /// A fixed-length tuple.
    Tuple(Vec<StarlarkType>),
    /// A variable-length homogeneous tuple, `tuple[T, ...]`.
    VarTuple(Box<StarlarkType>),
    Collection(Box<StarlarkType>),
    Sequence(Box<StarlarkType>),
    Mapping(Box<StarlarkType>, Box<StarlarkType>),
    /// A union of at least two distinct, non-union types.
    Union(Vec<StarlarkType>),
    /// A type the checker does not model (`depset`, `Label`, provider names, ...). It is only
    /// assignable to and from itself and [`StarlarkType::Any`].
    Named(String),
}

impl StarlarkType {
    /// Builds a normalized union: flattened, deduplicated, `Never` dropped, absorbed by `Any`.
    pub fn union(types: impl IntoIterator<Item = StarlarkType>) -> StarlarkType {
        let mut out: Vec<StarlarkType> = Vec::new();
        for t in types {
            let members = match t {
                StarlarkType::Union(ms) => ms,
                StarlarkType::Never => continue,
                other => vec![other],
            };
            for m in members {
                if m == StarlarkType::Any {
                    return StarlarkType::Any;
                }
                if !out.contains(&m) {
                    out.push(m);
                }
            }
        }
        match out.len() {
            0 => StarlarkType::Never,
            1 => out.pop().unwrap(),
            _ => StarlarkType::Union(out),
        }
    }

    /// Whether a value of type `self` may be used where `target` is expected.
    pub fn is_assignable_to(&self, target: &StarlarkType) -> bool {
        use StarlarkType as T;
        match (self, target) {
            (T::Any, _) | (_, T::Any) | (T::Never, _) => true,
            (T::Union(ms), _) => ms.iter().all(|m| m.is_assignable_to(target)),
            (_, T::Union(ms)) => ms.iter().any(|m| self.is_assignable_to(m)),
            (a, b) if a == b => true,
            (T::List(a), T::List(b)) | (T::Set(a), T::Set(b)) => a.is_assignable_to(b),
            (T::Dict(ak, av), T::Dict(bk, bv)) => {
                ak.is_assignable_to(bk) && av.is_assignable_to(bv)
            }
            (T::Tuple(a), T::Tuple(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.is_assignable_to(y))
            }
            (T::List(a), T::Sequence(b))
            | (T::Sequence(a), T::Sequence(b))
            | (T::List(a), T::Collection(b))
            | (T::Set(a), T::Collection(b))
            | (T::Sequence(a), T::Collection(b))
            | (T::Collection(a), T::Collection(b)) => a.is_assignable_to(b),
            (T::Tuple(items), T::Sequence(b))
            | (T::Tuple(items), T::Collection(b))
            | (T::Tuple(items), T::VarTuple(b)) => items.iter().all(|i| i.is_assignable_to(b)),
            (T::VarTuple(a), T::VarTuple(b))
            | (T::VarTuple(a), T::Sequence(b))
            | (T::VarTuple(a), T::Collection(b)) => a.is_assignable_to(b),
            (T::Dict(k, _), T::Collection(b)) | (T::Mapping(k, _), T::Collection(b)) => {
                k.is_assignable_to(b)
            }
            (T::Dict(ak, av), T::Mapping(bk, bv)) | (T::Mapping(ak, av), T::Mapping(bk, bv)) => {
                ak.is_assignable_to(bk) && av.is_assignable_to(bv)
            }
            _ => false,
        }
    }

    /// Dynamic check used by `isinstance(x, T)`.
    pub fn matches(&self, value: &Value) -> bool {
        use StarlarkType as T;
        match self {
            T::Any => true,
            T::Never => false,
            T::None => matches!(value, Value::None),
            T::Bool => matches!(value, Value::Bool(_)),
            T::Int => matches!(value, Value::Int(_)),
            T::Float => matches!(value, Value::Float(_)),
            T::Str => matches!(value, Value::String(_)),
            T::List(e) => match value {
                Value::List(l) => l.lock().unwrap().elements.iter().all(|v| e.matches(v)),
                _ => false,
            },
            T::Set(_) => matches!(value, Value::Set(_)),
            T::Dict(_, _) | T::Mapping(_, _) => matches!(value, Value::Dict(_)),
            T::Tuple(items) => match value {
                Value::Tuple(vs) => {
                    vs.len() == items.len() && items.iter().zip(vs).all(|(t, v)| t.matches(v))
                }
                _ => false,
            },
            T::VarTuple(e) => match value {
                Value::Tuple(vs) => vs.iter().all(|v| e.matches(v)),
                _ => false,
            },
            T::Sequence(e) => match value {
                Value::List(l) => l.lock().unwrap().elements.iter().all(|v| e.matches(v)),
                Value::Tuple(vs) => vs.iter().all(|v| e.matches(v)),
                Value::Range(_) => true,
                _ => false,
            },
            T::Collection(e) => match value {
                Value::List(l) => l.lock().unwrap().elements.iter().all(|v| e.matches(v)),
                Value::Tuple(vs) => vs.iter().all(|v| e.matches(v)),
                Value::Range(_) | Value::Set(_) | Value::Dict(_) => true,
                _ => false,
            },
            T::Union(ms) => ms.iter().any(|m| m.matches(value)),
            T::Named(n) => value.type_name() == n,
        }
    }
}

impl fmt::Display for StarlarkType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use StarlarkType as T;
        match self {
            T::Any => f.write_str("Any"),
            T::Never => f.write_str("Never"),
            T::None => f.write_str("None"),
            T::Bool => f.write_str("bool"),
            T::Int => f.write_str("int"),
            T::Float => f.write_str("float"),
            T::Str => f.write_str("str"),
            T::List(e) => write!(f, "list[{e}]"),
            T::Set(e) => write!(f, "set[{e}]"),
            T::Dict(k, v) => write!(f, "dict[{k}, {v}]"),
            T::Tuple(items) => {
                f.write_str("tuple[")?;
                for (i, t) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{t}")?;
                }
                f.write_str("]")
            }
            T::VarTuple(e) => write!(f, "tuple[{e}, ...]"),
            T::Collection(e) => write!(f, "Collection[{e}]"),
            T::Sequence(e) => write!(f, "Sequence[{e}]"),
            T::Mapping(k, v) => write!(f, "Mapping[{k}, {v}]"),
            T::Union(ms) => {
                for (i, t) in ms.iter().enumerate() {
                    if i > 0 {
                        f.write_str(" | ")?;
                    }
                    write!(f, "{t}")?;
                }
                Ok(())
            }
            T::Named(n) => f.write_str(n),
        }
    }
}

/// A type error with its source location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeError {
    pub location: Location,
    pub message: String,
}

impl fmt::Display for TypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.location, self.message)
    }
}

/// Type aliases (`type X = ...`) visible to the resolver.
pub type Aliases = HashMap<String, StarlarkType>;

/// Resolves a type expression to a [`StarlarkType`] (`TypeResolver.java`).
pub fn resolve_type(expr: &Expr, aliases: &Aliases) -> Result<StarlarkType, TypeError> {
    use StarlarkType as T;
    let err = |location: Location, message: String| TypeError { location, message };
    match expr {
        Expr::Literal(Value::None) => Ok(T::None),
        Expr::Ident(name, loc) => {
            if let Some(a) = aliases.get(name) {
                return Ok(a.clone());
            }
            let any = || Box::new(T::Any);
            Ok(match name.as_str() {
                "None" => T::None,
                "bool" => T::Bool,
                "int" => T::Int,
                "float" => T::Float,
                "str" => T::Str,
                "Any" | "object" => T::Any,
                "Never" => T::Never,
                "list" => T::List(any()),
                "set" => T::Set(any()),
                "dict" => T::Dict(any(), any()),
                "tuple" => T::VarTuple(any()),
                "Collection" => T::Collection(any()),
                "Sequence" => T::Sequence(any()),
                "Mapping" => T::Mapping(any(), any()),
                "" => return Err(err(loc.clone(), "invalid type expression".into())),
                other => T::Named(other.to_string()),
            })
        }
        Expr::BinaryOp {
            op: BinaryOpKind::BitOr,
            lhs,
            rhs,
            ..
        } => Ok(T::union([
            resolve_type(lhs, aliases)?,
            resolve_type(rhs, aliases)?,
        ])),
        Expr::Index {
            target,
            index,
            location,
        } => {
            let Expr::Ident(name, _) = &**target else {
                return Err(err(location.clone(), "invalid type expression".into()));
            };
            let args: Vec<&Expr> = match &**index {
                Expr::Tuple(items, _) => items.iter().collect(),
                single => vec![single],
            };
            let arity = |n: usize| -> Result<(), TypeError> {
                if args.len() == n {
                    Ok(())
                } else {
                    Err(err(
                        location.clone(),
                        format!(
                            "{name} expects {n} type argument{}, got {}",
                            if n == 1 { "" } else { "s" },
                            args.len()
                        ),
                    ))
                }
            };
            let arg = |i: usize| resolve_type(args[i], aliases).map(Box::new);
            match name.as_str() {
                "list" => arity(1).and_then(|_| Ok(T::List(arg(0)?))),
                "set" => arity(1).and_then(|_| Ok(T::Set(arg(0)?))),
                "Collection" => arity(1).and_then(|_| Ok(T::Collection(arg(0)?))),
                "Sequence" => arity(1).and_then(|_| Ok(T::Sequence(arg(0)?))),
                "dict" => arity(2).and_then(|_| Ok(T::Dict(arg(0)?, arg(1)?))),
                "Mapping" => arity(2).and_then(|_| Ok(T::Mapping(arg(0)?, arg(1)?))),
                "tuple"
                    if args.len() == 2 && matches!(args[1], Expr::Ident(n, _) if n == "...") =>
                {
                    Ok(T::VarTuple(arg(0)?))
                }
                "tuple" => {
                    let items: Result<Vec<_>, _> =
                        args.iter().map(|a| resolve_type(a, aliases)).collect();
                    Ok(T::Tuple(items?))
                }
                other => Err(err(
                    location.clone(),
                    format!("type '{other}' does not take type arguments"),
                )),
            }
        }
        other => Err(err(other.location(), "invalid type expression".into())),
    }
}

#[derive(Clone)]
struct FnSig {
    params: Vec<ParamDef>,
    param_types: Vec<Option<StarlarkType>>,
    ret: Option<StarlarkType>,
}

/// Checks one module's statements; returns all type errors in source order.
pub fn check_module(stmts: &[Stmt]) -> Vec<TypeError> {
    let mut c = Checker::default();
    c.collect_module(stmts);
    c.scopes.push(HashMap::new());
    c.shadows.push(Default::default());
    c.stmts(stmts);
    c.errors
}

#[derive(Default)]
struct Checker {
    errors: Vec<TypeError>,
    aliases: Aliases,
    fns: HashMap<String, FnSig>,
    /// Declared (annotated) variable types, innermost scope last.
    scopes: Vec<HashMap<String, StarlarkType>>,
    /// Names bound without annotation in the current scopes (shadow module-level functions).
    shadows: Vec<std::collections::HashSet<String>>,
    ret_stack: Vec<Option<StarlarkType>>,
}

impl Checker {
    fn error(&mut self, location: &Location, message: String) {
        self.errors.push(TypeError {
            location: location.clone(),
            message,
        });
    }

    fn resolve(&mut self, e: &Expr) -> StarlarkType {
        match resolve_type(e, &self.aliases) {
            Ok(t) => t,
            Err(err) => {
                self.errors.push(err);
                StarlarkType::Any
            }
        }
    }

    /// First pass: aliases and function signatures, in source order.
    fn collect_module(&mut self, stmts: &[Stmt]) {
        for s in stmts {
            match s {
                Stmt::TypeAlias { name, value, .. } => {
                    let t = self.resolve(value);
                    self.aliases.insert(name.clone(), t);
                }
                Stmt::Def(def) => {
                    let sig = self.signature(&def.params, def.return_type.as_ref());
                    self.fns.insert(def.name.clone(), sig);
                }
                _ => {}
            }
        }
    }

    fn signature(&mut self, params: &[ParamDef], ret: Option<&Expr>) -> FnSig {
        let param_types = params
            .iter()
            .map(|p| p.type_annotation.as_ref().map(|t| self.resolve(t)))
            .collect();
        FnSig {
            params: params.to_vec(),
            param_types,
            ret: ret.map(|r| self.resolve(r)),
        }
    }

    fn declared(&self, name: &str) -> Option<&StarlarkType> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    fn bind(&mut self, name: &str, ty: Option<StarlarkType>) {
        if let Some(t) = ty {
            self.scopes.last_mut().unwrap().insert(name.to_string(), t);
        } else if self.declared(name).is_none() {
            if let Some(s) = self.shadows.last_mut() {
                s.insert(name.to_string());
            }
        }
    }

    fn stmts(&mut self, stmts: &[Stmt]) {
        for s in stmts {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Def(def) => {
                // Nested defs are checked; only module-level ones are callable by signature.
                let sig = self.signature(&def.params, def.return_type.as_ref());
                self.scopes.push(HashMap::new());
                self.shadows.push(Default::default());
                for (p, t) in def.params.iter().zip(&sig.param_types) {
                    let declared = match (t, p.is_args, p.is_kwargs) {
                        (Some(t), true, _) => Some(StarlarkType::VarTuple(Box::new(t.clone()))),
                        (Some(t), _, true) => Some(StarlarkType::Dict(
                            Box::new(StarlarkType::Str),
                            Box::new(t.clone()),
                        )),
                        (t, _, _) => t.clone(),
                    };
                    self.bind(&p.name, declared);
                    if let Some(d) = &p.default {
                        let dt = self.infer(d);
                        if let (Some(pt), false, false) = (t, p.is_args, p.is_kwargs) {
                            if !dt.is_assignable_to(pt) {
                                self.error(
                                    &d.location(),
                                    format!(
                                        "default value of parameter '{}' has type '{dt}', want '{pt}'",
                                        p.name
                                    ),
                                );
                            }
                        }
                    }
                }
                self.ret_stack.push(sig.ret.clone());
                self.stmts(&def.body);
                if let Some(want) = &sig.ret {
                    if !StarlarkType::None.is_assignable_to(want) && !terminates(&def.body) {
                        self.error(
                            &def.location,
                            format!(
                                "function '{}' may reach its end without returning a value, want '{want}'",
                                def.name
                            ),
                        );
                    }
                }
                self.ret_stack.pop();
                self.shadows.pop();
                self.scopes.pop();
            }
            Stmt::Var {
                name,
                type_annotation,
                ..
            } => {
                let t = self.resolve(type_annotation);
                self.bind(name, Some(t));
            }
            Stmt::TypeAlias { .. } => {}
            Stmt::Assign {
                target,
                op,
                value,
                type_annotation,
                location,
                op_location,
            } => {
                let vt = self.infer(value);
                if let Some(a) = type_annotation {
                    let t = self.resolve(a);
                    if let AssignTarget::Ident(name) = target {
                        self.bind(name, Some(t.clone()));
                    }
                    if !vt.is_assignable_to(&t) {
                        self.error(
                            op_location,
                            format!("cannot assign value of type '{vt}' to variable of type '{t}'"),
                        );
                    }
                } else if let AssignTarget::Ident(name) = target {
                    if *op == AssignOp::Assign {
                        match self.declared(name).cloned() {
                            Some(t) if !vt.is_assignable_to(&t) => self.error(
                                op_location,
                                format!(
                                    "cannot assign value of type '{vt}' to variable '{name}' of type '{t}'"
                                ),
                            ),
                            Some(_) => {}
                            None => self.bind(name, None),
                        }
                    }
                } else if let AssignTarget::Tuple(ps) = target {
                    for p in ps {
                        self.bind_pattern(p);
                    }
                }
                let _ = location;
            }
            Stmt::If {
                branches,
                else_body,
                ..
            } => {
                for (cond, body) in branches {
                    self.infer(cond);
                    self.stmts(body);
                }
                self.stmts(else_body);
            }
            Stmt::For {
                var_names,
                iter,
                body,
                ..
            } => {
                self.infer(iter);
                for p in var_names {
                    self.bind_pattern(p);
                }
                self.stmts(body);
            }
            Stmt::Return(value, location) => {
                let vt = match value {
                    Some(e) => self.infer(e),
                    None => StarlarkType::None,
                };
                if let Some(Some(want)) = self.ret_stack.last().cloned() {
                    if !vt.is_assignable_to(&want) {
                        self.error(
                            location,
                            format!("return value has type '{vt}', want '{want}'"),
                        );
                    }
                }
            }
            Stmt::Expr(e) => {
                self.infer(e);
            }
            Stmt::Pass(_) | Stmt::Break(_) | Stmt::Continue(_) | Stmt::Load(..) => {}
        }
    }

    fn bind_pattern(&mut self, p: &Pattern) {
        for n in p.names() {
            self.bind(&n, None);
        }
    }

    fn infer(&mut self, e: &Expr) -> StarlarkType {
        use StarlarkType as T;
        match e {
            Expr::Literal(v) => match v {
                Value::None => T::None,
                Value::Bool(_) => T::Bool,
                Value::Int(_) => T::Int,
                Value::Float(_) => T::Float,
                Value::String(_) => T::Str,
                _ => T::Any,
            },
            Expr::Ident(name, _) => self.declared(name).cloned().unwrap_or(T::Any),
            Expr::List(items, _) => {
                T::List(Box::new(T::union(items.iter().map(|i| self.infer(i)))))
            }
            Expr::Tuple(items, _) => T::Tuple(items.iter().map(|i| self.infer(i)).collect()),
            Expr::Dict(entries, ..) => {
                let mut ks = Vec::new();
                let mut vs = Vec::new();
                for (k, v) in entries {
                    ks.push(self.infer(k));
                    vs.push(self.infer(v));
                }
                T::Dict(Box::new(T::union(ks)), Box::new(T::union(vs)))
            }
            Expr::ListComp { body, clauses, .. } => {
                self.enter_comp(clauses);
                self.infer(body);
                self.exit_comp();
                T::List(Box::new(T::Any))
            }
            Expr::DictComp {
                key,
                value,
                clauses,
                ..
            } => {
                self.enter_comp(clauses);
                self.infer(key);
                self.infer(value);
                self.exit_comp();
                T::Dict(Box::new(T::Any), Box::new(T::Any))
            }
            Expr::UnaryOp { op, expr, .. } => {
                let t = self.infer(expr);
                match op {
                    UnaryOpKind::Not => T::Bool,
                    UnaryOpKind::Neg | UnaryOpKind::Pos => match t {
                        T::Int | T::Float => t,
                        _ => T::Any,
                    },
                    UnaryOpKind::Invert => T::Any,
                }
            }
            Expr::BinaryOp {
                op,
                lhs,
                rhs,
                location,
            } => {
                let (l, r) = (self.infer(lhs), self.infer(rhs));
                self.binary(*op, l, r, location)
            }
            Expr::Compare {
                lhs, comparisons, ..
            } => {
                self.infer(lhs);
                for (op, rhs) in comparisons {
                    let _: &CmpOp = op;
                    self.infer(rhs);
                }
                T::Bool
            }
            Expr::IfExpr {
                test, body, orelse, ..
            } => {
                self.infer(test);
                let (b, o) = (self.infer(body), self.infer(orelse));
                T::union([b, o])
            }
            Expr::Call {
                callee,
                pos_args,
                kw_args,
                var_args,
                kw_var_args,
                location,
            } => {
                let arg_types: Vec<StarlarkType> = pos_args.iter().map(|a| self.infer(a)).collect();
                let kw_types: Vec<(String, StarlarkType)> = kw_args
                    .iter()
                    .map(|(n, a)| (n.clone(), self.infer(a)))
                    .collect();
                if let Some(v) = var_args {
                    self.infer(v);
                }
                if let Some(v) = kw_var_args {
                    self.infer(v);
                }
                self.infer(callee);
                let Expr::Ident(name, _) = &**callee else {
                    return T::Any;
                };
                if self.shadows.iter().any(|s| s.contains(name)) || self.declared(name).is_some() {
                    return T::Any;
                }
                let Some(sig) = self.fns.get(name).cloned() else {
                    return T::Any;
                };
                if var_args.is_none() {
                    self.check_positional(name, &sig, &arg_types, location);
                }
                for (n, t) in &kw_types {
                    if let Some(i) = sig.params.iter().position(|p| &p.name == n) {
                        self.check_arg(name, &sig, i, t, location);
                    }
                }
                sig.ret.unwrap_or(T::Any)
            }
            Expr::Attr { target, .. } => {
                self.infer(target);
                T::Any
            }
            Expr::Index { target, index, .. } => {
                let t = self.infer(target);
                self.infer(index);
                match t {
                    T::List(e) | T::Sequence(e) | T::VarTuple(e) => *e,
                    T::Dict(_, v) | T::Mapping(_, v) => *v,
                    T::Str => T::Str,
                    _ => T::Any,
                }
            }
            Expr::Slice {
                target,
                start,
                end,
                step,
                ..
            } => {
                let t = self.infer(target);
                for x in [start, end, step].into_iter().flatten() {
                    self.infer(x);
                }
                match t {
                    T::List(_) | T::Str => t,
                    _ => T::Any,
                }
            }
            Expr::Lambda { params, body, .. } => {
                self.scopes.push(HashMap::new());
                self.shadows.push(Default::default());
                for p in params {
                    self.bind(&p.name, None);
                }
                self.infer(body);
                self.shadows.pop();
                self.scopes.pop();
                T::Any
            }
            Expr::Cast {
                type_expr, value, ..
            } => {
                self.infer(value);
                self.resolve(type_expr)
            }
            Expr::IsInstance {
                value, type_expr, ..
            } => {
                self.infer(value);
                self.resolve(type_expr);
                T::Bool
            }
        }
    }

    fn enter_comp(&mut self, clauses: &[CompClause]) {
        self.scopes.push(HashMap::new());
        self.shadows.push(Default::default());
        for c in clauses {
            match c {
                CompClause::For { var_names, iter } => {
                    self.infer(iter);
                    for p in var_names {
                        self.bind_pattern(p);
                    }
                }
                CompClause::If(e) => {
                    self.infer(e);
                }
            }
        }
    }

    fn exit_comp(&mut self) {
        self.shadows.pop();
        self.scopes.pop();
    }

    fn binary(
        &mut self,
        op: BinaryOpKind,
        l: StarlarkType,
        r: StarlarkType,
        location: &Location,
    ) -> StarlarkType {
        use StarlarkType as T;
        let simple = |t: &T| matches!(t, T::Int | T::Float | T::Str | T::Bool | T::None);
        let numeric = |t: &T| matches!(t, T::Int | T::Float);
        match op {
            BinaryOpKind::And | BinaryOpKind::Or => T::union([l, r]),
            BinaryOpKind::Add | BinaryOpKind::Sub if simple(&l) && simple(&r) => {
                let ok = (numeric(&l) && numeric(&r))
                    || (op == BinaryOpKind::Add && l == T::Str && r == T::Str);
                if !ok {
                    let sym = if op == BinaryOpKind::Add { "+" } else { "-" };
                    self.error(
                        location,
                        format!("unsupported binary operation: {l} {sym} {r}"),
                    );
                    return T::Any;
                }
                if l == T::Float || r == T::Float {
                    T::Float
                } else {
                    l
                }
            }
            BinaryOpKind::Add => match (&l, &r) {
                (T::List(a), T::List(b)) => {
                    T::List(Box::new(T::union([(**a).clone(), (**b).clone()])))
                }
                _ => T::Any,
            },
            BinaryOpKind::Div if numeric(&l) && numeric(&r) => T::Float,
            BinaryOpKind::FloorDiv | BinaryOpKind::Mul if numeric(&l) && numeric(&r) => {
                if l == T::Float || r == T::Float {
                    T::Float
                } else {
                    T::Int
                }
            }
            BinaryOpKind::Mod if l == T::Str => T::Str,
            BinaryOpKind::BitAnd | BinaryOpKind::BitXor | BinaryOpKind::Shl | BinaryOpKind::Shr
                if l == T::Int && r == T::Int =>
            {
                T::Int
            }
            _ => T::Any,
        }
    }

    fn check_positional(
        &mut self,
        fname: &str,
        sig: &FnSig,
        args: &[StarlarkType],
        location: &Location,
    ) {
        for (i, t) in args.iter().enumerate() {
            // Stop at `*args` / keyword-only parameters.
            match sig.params.get(i) {
                Some(p) if !p.is_args && !p.is_kwargs && !p.is_kw_only => {
                    self.check_arg(fname, sig, i, t, location)
                }
                _ => break,
            }
        }
    }

    fn check_arg(
        &mut self,
        fname: &str,
        sig: &FnSig,
        index: usize,
        got: &StarlarkType,
        location: &Location,
    ) {
        let (Some(want), Some(p)) = (&sig.param_types[index], sig.params.get(index)) else {
            return;
        };
        if p.is_args || p.is_kwargs {
            return;
        }
        if !got.is_assignable_to(want) {
            self.error(
                location,
                format!(
                    "in call to '{fname}', parameter '{}' got value of type '{got}', want '{want}'",
                    p.name
                ),
            );
        }
    }
}

/// Whether control can never fall off the end of `stmts`.
fn terminates(stmts: &[Stmt]) -> bool {
    stmts.iter().any(|s| match s {
        Stmt::Return(..) => true,
        Stmt::Expr(Expr::Call { callee, .. }) => {
            matches!(&**callee, Expr::Ident(n, _) if n == "fail")
        }
        Stmt::If {
            branches,
            else_body,
            ..
        } => {
            !else_body.is_empty()
                && terminates(else_body)
                && branches.iter().all(|(_, b)| terminates(b))
        }
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Lexer, Parser};

    fn check(src: &str) -> Vec<String> {
        let tokens = Lexer::new("t.bzl", src).lex_all().unwrap();
        let stmts = Parser::new(tokens)
            .with_type_syntax(true)
            .parse_module()
            .unwrap();
        check_module(&stmts)
            .iter()
            .map(std::string::ToString::to_string)
            .collect()
    }

    #[test]
    fn lattice_subtyping() {
        use StarlarkType as T;
        let list_int = T::List(Box::new(T::Int));
        assert!(list_int.is_assignable_to(&T::Sequence(Box::new(T::Int))));
        assert!(list_int.is_assignable_to(&T::Collection(Box::new(T::Int))));
        assert!(!list_int.is_assignable_to(&T::List(Box::new(T::Str))));
        assert!(T::List(Box::new(T::Never)).is_assignable_to(&list_int));
        assert!(T::Int.is_assignable_to(&T::union([T::Int, T::Str])));
        assert!(!T::union([T::Int, T::None]).is_assignable_to(&T::Int));
        assert!(T::Any.is_assignable_to(&T::Int));
        assert_eq!(T::union([T::Int, T::Int]), T::Int);
        assert_eq!(T::union([T::Int, T::Any]), T::Any);
        assert_eq!(T::union([T::Int, T::None]).to_string(), "int | None");
    }

    #[test]
    fn well_typed_code_passes() {
        assert_eq!(
            check(
                "type Num = int | float\n\
                 def f(x: int, y: Num = 1) -> list[int]:\n    return [x, 2]\n\
                 z: list[int] = f(1)\n\
                 w: dict[str, int] = {}\n\
                 v: tuple[int, str] = (1, 'a')\n"
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn reports_mismatches() {
        let errs = check(
            "def f(x: int) -> str:\n    return x\n\
             f('a')\n\
             y: int = 'a'\n\
             z: list[int] = ['a']\n",
        );
        assert_eq!(errs.len(), 4, "{errs:?}");
        assert!(errs[0].contains("return value has type 'int', want 'str'"));
        assert!(errs[1].contains("parameter 'x' got value of type 'str', want 'int'"));
        assert!(errs[2].contains("cannot assign value of type 'str'"));
        assert!(errs[3].contains("list[str]"));
    }

    #[test]
    fn reports_bad_type_expressions_and_arity() {
        let errs = check("x: list[int, str] = []\ny: 3 = 1\n");
        assert_eq!(errs.len(), 2, "{errs:?}");
        assert!(errs[0].contains("list expects 1 type argument, got 2"));
    }

    #[test]
    fn cast_and_isinstance() {
        assert!(check("x: int = cast(int, 'a')\nb: bool = isinstance(1, int)\n").is_empty());
        let errs = check("x: str = cast(int, 'a')\n");
        assert_eq!(errs.len(), 1, "{errs:?}");
    }

    #[test]
    fn variadic_tuples() {
        assert!(check("x: tuple[int, ...] = (1, 2, 3)\ny: tuple[int, ...] = ()\n").is_empty());
        let errs = check("x: tuple[int, ...] = (1, 'a')\n");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("tuple[int, ...]"));
    }

    #[test]
    fn missing_return_is_reported() {
        let errs = check("def f(x) -> int:\n    if x:\n        return 1\n");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("may reach its end"));
        assert!(check(
            "def g(x) -> int:\n    if x:\n        return 1\n    else:\n        fail('no')\n"
        )
        .is_empty());
        assert!(check("def h(x) -> int | None:\n    pass\n").is_empty());
    }

    #[test]
    fn untyped_code_is_never_rejected() {
        assert!(check("def f(a, b):\n    return a + b\nx = f(1, 'a')\n").is_empty());
    }
}
