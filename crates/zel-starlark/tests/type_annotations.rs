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
