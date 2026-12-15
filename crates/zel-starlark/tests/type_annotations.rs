use zel_starlark::{EvalContext, Expr, Lexer, Parser, Stmt, Value};

#[test]
fn function_annotations_survive_parsing_and_definition() {
    let source =
        "def f(x: list[int], y = 1, *args: str, **kwargs: bool) -> dict[str, int]:\n    return x\n";
    let tokens = Lexer::new("types.bzl", source).lex_all().unwrap();
    let statements = Parser::new(tokens).parse_module().unwrap();
    let Stmt::Def(parsed) = &statements[0] else {
        panic!("expected function definition");
    };
    assert!(matches!(
        parsed.params[0].type_annotation,
        Some(Expr::Index { .. })
    ));
    assert!(parsed.params[1].type_annotation.is_none());
    assert!(
        matches!(parsed.params[2].type_annotation, Some(Expr::Ident(ref name, _)) if name == "str")
    );
    assert!(
        matches!(parsed.params[3].type_annotation, Some(Expr::Ident(ref name, _)) if name == "bool")
    );
    assert!(matches!(parsed.return_type, Some(Expr::Index { .. })));

    let mut ctx = EvalContext {
        file_name: "types.bzl".into(),
        ..Default::default()
    };
    ctx.eval_str(source).unwrap();
    let Some(Value::UserFunction(defined)) = ctx.globals.get("f") else {
        panic!("expected function value");
    };
    assert_eq!(parsed.params, defined.params);
    assert_eq!(parsed.return_type, defined.return_type);
}

#[test]
fn annotations_are_preserved_when_defaults_are_evaluated() {
    let source = "seed = 42\ndef f(*, x: MissingType = seed) -> MissingReturn:\n    return x\n";
    let tokens = Lexer::new("types.bzl", source).lex_all().unwrap();
    let statements = Parser::new(tokens).parse_module().unwrap();
    let Stmt::Def(parsed) = &statements[1] else {
        panic!("expected function definition");
    };

    let mut ctx = EvalContext {
        file_name: "types.bzl".into(),
        strict_names: true,
        ..Default::default()
    };
    ctx.eval_str(source).unwrap();
    let Some(Value::UserFunction(defined)) = ctx.globals.get("f") else {
        panic!("expected function value");
    };
    assert!(defined.params[0].is_kw_only);
    assert_eq!(
        parsed.params[0].type_annotation,
        defined.params[0].type_annotation
    );
    assert_eq!(parsed.return_type, defined.return_type);
    assert_eq!(
        defined.params[0].default,
        Some(Expr::Literal(Value::Int(42.into())))
    );
}

#[test]
fn unannotated_functions_and_lambdas_have_no_types() {
    let mut ctx = EvalContext::default();
    ctx.eval_str("def f(x): return x\ng = lambda x: x\n")
        .unwrap();
    for name in ["f", "g"] {
        let Some(Value::UserFunction(function)) = ctx.globals.get(name) else {
            panic!("expected function value");
        };
        assert!(function.params[0].type_annotation.is_none());
        assert!(function.return_type.is_none());
    }
}

fn parse_with_types(source: &str) -> Vec<Stmt> {
    let tokens = Lexer::new("types.bzl", source).lex_all().unwrap();
    Parser::new(tokens)
        .with_type_syntax(true)
        .parse_module()
        .unwrap()
}

#[test]
fn var_alias_cast_and_isinstance_nodes_are_preserved() {
    let stmts = parse_with_types(
        "type Num = int | float\nx: Num\ny: int = 1\nz = cast(int, y)\nb = isinstance(y, int)\n",
    );
    assert!(matches!(&stmts[0], Stmt::TypeAlias { name, .. } if name == "Num"));
    assert!(matches!(&stmts[1], Stmt::Var { name, .. } if name == "x"));
    assert!(matches!(
        &stmts[2],
        Stmt::Assign {
            type_annotation: Some(_),
            ..
        }
    ));
    assert!(matches!(
        &stmts[3],
        Stmt::Assign {
            value: Expr::Cast { .. },
            ..
        }
    ));
    assert!(matches!(
        &stmts[4],
        Stmt::Assign {
            value: Expr::IsInstance { .. },
            ..
        }
    ));
}

#[test]
fn isinstance_evaluates_dynamically() {
    let mut ctx = EvalContext {
        file_name: "types.bzl".into(),
        allow_type_syntax: true,
        ..Default::default()
    };
    ctx.eval_str(
        "a = isinstance(1, int)\nb = isinstance('s', int | str)\nc = isinstance([1, 'x'], list[int])\nd = cast(int, 5)\n",
    )
    .unwrap();
    assert_eq!(ctx.globals.get("a"), Some(&Value::Bool(true)));
    assert_eq!(ctx.globals.get("b"), Some(&Value::Bool(true)));
    assert_eq!(ctx.globals.get("c"), Some(&Value::Bool(false)));
    assert!(matches!(ctx.globals.get("d"), Some(Value::Int(_))));
}

#[test]
fn type_checker_is_gated_on_the_flag() {
    let source = "x: int = 'a'\n";
    let mut off = EvalContext {
        file_name: "types.bzl".into(),
        allow_type_syntax: true,
        ..Default::default()
    };
    assert!(off.eval_file_checked(source, None).is_ok());

    let mut on = EvalContext {
        file_name: "types.bzl".into(),
        allow_type_syntax: true,
        ..Default::default()
    };
    on.semantics.experimental_starlark_type_checking = "on".into();
    let errs = on.eval_file_checked(source, None).unwrap_err();
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert!(errs[0].starts_with("types.bzl:1:"), "{errs:?}");
    assert!(errs[0].contains("cannot assign value of type 'str'"));
}

#[test]
fn trailing_doc_comments_attach_to_assignments() {
    let mut ctx = EvalContext {
        file_name: "docs.bzl".into(),
        ..Default::default()
    };
    ctx.eval_file_checked("A = 1  #: trailing doc\n#: block doc\nB = 2\n", None)
        .unwrap();
    let docs = ctx.module_env.doc_comments.lock().unwrap();
    let find = |n: &str| docs.iter().find(|(k, _)| k == n).map(|(_, d)| d.text());
    assert_eq!(find("A").as_deref(), Some("trailing doc"));
    assert_eq!(find("B").as_deref(), Some("block doc"));
}

#[test]
fn variadic_tuple_annotation_parses() {
    let stmts = parse_with_types("x: tuple[int, ...] = (1,)\n");
    assert!(matches!(
        &stmts[0],
        Stmt::Assign {
            type_annotation: Some(_),
            ..
        }
    ));
}
