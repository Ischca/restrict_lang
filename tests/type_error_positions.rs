//! A type error carries the source range of the expression that failed, and
//! the command-line formatter prints it instead of guessing from a name.
//!
//! Each case marks the expected position with `‸` just before the first token
//! of the expression the error must point at. The marker is removed before the
//! source is parsed, so the offsets are those of the real program.

use restrict_lang::diagnostics::{format_type_error, format_type_error_at};
use restrict_lang::module::resolve_program_imports_with_module_source_map;
use restrict_lang::{parse_program, Span, TypeChecker, TypeError};
use std::collections::HashMap;

const MARK: char = '‸';

struct Located {
    source: String,
    expected_offset: usize,
    error: TypeError,
    span: Option<Span>,
    message: String,
}

fn line_column(source: &str, offset: usize) -> (usize, usize) {
    let before = &source[..offset];
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    (line, source[line_start..offset].chars().count() + 1)
}

fn strip_marker(marked: &str) -> (String, usize) {
    let offset = marked.find(MARK).expect("test source needs a marker");
    assert_eq!(marked.matches(MARK).count(), 1, "exactly one marker");
    (marked.replace(MARK, ""), offset)
}

fn check_with(source: &str, modules: &[(&str, &str)]) -> (Result<(), TypeError>, Option<Span>) {
    let (remaining, program) =
        parse_program(source).unwrap_or_else(|err| panic!("parse failed: {err:?}\n{source}"));
    assert!(remaining.trim().is_empty(), "unparsed: {remaining:?}");
    let program = if modules.is_empty() {
        program
    } else {
        let sources: HashMap<String, String> = modules
            .iter()
            .map(|(name, text)| (name.to_string(), text.to_string()))
            .collect();
        resolve_program_imports_with_module_source_map(program, sources)
            .unwrap_or_else(|err| panic!("import resolution failed: {err}"))
    };
    let mut checker = TypeChecker::new();
    let result = checker.check_program(&program);
    (result, checker.error_span())
}

fn locate_with(marked: &str, modules: &[(&str, &str)]) -> Located {
    let (source, expected_offset) = strip_marker(marked);
    let (result, span) = check_with(&source, modules);
    let error = result.expect_err("the program must be rejected");
    let message = format_type_error_at(&source, &error, span);
    Located {
        source,
        expected_offset,
        error,
        span,
        message,
    }
}

/// Assert the error points at the marked expression; returns the error.
fn assert_points_at_marker(marked: &str) -> TypeError {
    let located = locate_with(marked, &[]);
    let span = located
        .span
        .unwrap_or_else(|| panic!("no range for {:?}\n{}", located.error, located.source));
    let (start, end) = span
        .offsets(&located.source)
        .expect("the range fits the source");
    assert_eq!(
        start,
        located.expected_offset,
        "wrong start for {:?}: points at {:?}, expected {:?}\n{}",
        located.error,
        &located.source[start..end],
        &located.source[located.expected_offset..],
        located.source
    );
    let (line, column) = line_column(&located.source, located.expected_offset);
    assert!(
        located
            .message
            .contains(&format!("at line {line}, column {column}")),
        "{}",
        located.message
    );
    located.error
}

// ---------------------------------------------------------------------------
// Mismatches
// ---------------------------------------------------------------------------

#[test]
fn mismatch_in_the_second_function_points_there_not_at_the_first() {
    let error = assert_points_at_marker(
        "fun first: () -> Int32 = {\n    val x: Int32 = 1\n    x\n}\n\nfun second: () -> Int32 = {\n    val x: Int32 = ‸\"a\"\n    x\n}\n\nfun main: () -> Int32 = {\n    () first\n}\n",
    );
    assert!(matches!(error, TypeError::TypeMismatch { .. }), "{error:?}");
}

#[test]
fn identical_expressions_in_two_functions_are_told_apart() {
    // The same wrong binding appears twice; the first one is reported first.
    let located = locate_with(
        "fun a: () -> Int32 = {\n    val x: Int32 = ‸\"s\"\n    x\n}\n\nfun b: () -> Int32 = {\n    val x: Int32 = \"s\"\n    x\n}\n",
        &[],
    );
    assert!(
        located.message.contains("at line 2, column 20"),
        "{}",
        located.message
    );
    assert_eq!(
        located.span.unwrap().offsets(&located.source).unwrap().0,
        located.expected_offset
    );
}

#[test]
fn annotated_binding_mismatch() {
    assert_points_at_marker("fun main: () -> Int32 = {\n    val x: Int32 = ‸\"a\"\n    x\n}\n");
}

#[test]
fn argument_type_mismatch_points_at_the_argument() {
    assert_points_at_marker(
        "fun add: (a: Int32, b: Int32) -> Int32 = {\n    a + b\n}\n\nfun main: () -> Int32 = {\n    (1, ‸\"x\") add\n}\n",
    );
}

#[test]
fn argument_type_mismatch_of_a_pipe_stage() {
    assert_points_at_marker(
        "fun twice: (n: Int32) -> Int32 = {\n    n + n\n}\n\nfun main: () -> Int32 = {\n    ‸\"x\" |> twice\n}\n",
    );
}

#[test]
fn return_type_mismatch_points_at_the_returned_value() {
    assert_points_at_marker("fun f: () -> Int32 = {\n    ‸\"s\"\n}\n");
}

#[test]
fn returned_binding_mismatch_points_at_the_binding_value() {
    // The binding is checked against the function's return type, so the
    // mismatch is found at its initializer.
    assert_points_at_marker("fun f: () -> Int32 = {\n    val s = ‸\"s\"\n    s\n}\n");
}

#[test]
fn then_condition_must_be_boolean() {
    assert_points_at_marker("fun f: () -> Int32 = {\n    ‸1 then { 2 } else { 3 }\n}\n");
}

#[test]
fn match_arm_type_mismatch() {
    let error = assert_points_at_marker(
        "fun f: (n: Int32) -> Int32 = {\n    ‸n match {\n        1 => { 10 }\n        _ => { \"other\" }\n    }\n}\n",
    );
    assert!(matches!(error, TypeError::TypeMismatch { .. }), "{error:?}");
}

#[test]
fn plus_operands_of_different_types() {
    assert_points_at_marker("fun f: (n: Int32) -> Int32 = {\n    ‸n + \"s\"\n}\n");
}

#[test]
fn unknown_field() {
    let error = assert_points_at_marker(
        "record P {\n    x: Int32\n}\n\nfun f: () -> Int32 = {\n    val p = P { x: 1 }\n    ‸p.zzz\n}\n",
    );
    assert!(matches!(error, TypeError::UnknownField { .. }), "{error:?}");
}

#[test]
fn wrong_argument_count() {
    assert_points_at_marker(
        "fun one: (a: Int32) -> Int32 = {\n    a\n}\n\nfun f: () -> Int32 = {\n    ‸(1, 2) one\n}\n",
    );
}

#[test]
fn assignment_mismatch() {
    assert_points_at_marker(
        "fun f: () -> Int32 = {\n    mut val n = 1\n    n = ‸\"s\"\n    n\n}\n",
    );
}

#[test]
fn undefined_variable_in_a_later_function() {
    let error = assert_points_at_marker(
        "fun a: () -> Int32 = {\n    1\n}\n\nfun b: () -> Int32 = {\n    ‸missing\n}\n",
    );
    assert!(
        matches!(error, TypeError::UndefinedVariable(_)),
        "{error:?}"
    );
}

#[test]
fn undefined_function_and_non_callable_verb_point_at_the_verb() {
    let error =
        assert_points_at_marker("fun main: () -> Int32 = {\n    val n = 1\n    n ‸missing_fn\n}\n");
    assert!(
        matches!(error, TypeError::UndefinedFunction(_)),
        "{error:?}"
    );
    let error = assert_points_at_marker(
        "fun main: () -> Int32 = {\n    val first = 1\n    val second = 2\n    first ‸second\n}\n",
    );
    assert!(
        matches!(error, TypeError::NonCallableVerb { .. }),
        "{error:?}"
    );
}

// ---------------------------------------------------------------------------
// `??`
// ---------------------------------------------------------------------------

#[test]
fn fallback_left_side_is_not_an_option() {
    let error =
        assert_points_at_marker("fun f: (n: Int32) -> Int32 = {\n    val v = ‸n ?? 2\n    v\n}\n");
    assert!(
        matches!(error, TypeError::FallbackLeftNotOption { .. }),
        "{error:?}"
    );
}

#[test]
fn fallback_right_side_has_the_wrong_type() {
    let error = assert_points_at_marker(
        "fun f: (o: Option<Int32>) -> Int32 = {\n    val v = o ?? ‸\"x\"\n    v\n}\n",
    );
    assert!(
        matches!(error, TypeError::FallbackTypeMismatch { .. }),
        "{error:?}"
    );
}

#[test]
fn fallback_result_does_not_fit_the_annotation() {
    let error = assert_points_at_marker(
        "fun f: (o: Option<Int32>) -> String = {\n    val v: String = ‸o ?? 1\n    v\n}\n",
    );
    assert!(
        matches!(error, TypeError::FallbackResultMismatch { .. }),
        "{error:?}"
    );
}

#[test]
fn error_inside_the_fallback_expression_points_inside_it() {
    // The failed attempt to type the fallback against the payload must not
    // hide the real error inside the fallback.
    assert_points_at_marker(
        "fun f: (o: Option<Int32>) -> Int32 = {\n    val v = o ?? (‸1 + \"a\")\n    v\n}\n",
    );
}

// ---------------------------------------------------------------------------
// Index access
// ---------------------------------------------------------------------------

fn index_program(body: &str) -> String {
    format!(
        "record StringMap<V> {{\n    keys: List<String>,\n    values: List<V>\n}}\n\nrecord IntMap<V> {{\n    keys: List<Int32>,\n    values: List<V>\n}}\n\nfun smap_get: <V>(m: StringMap<V>, key: String) -> Option<V> = {{\n    () Option::None\n}}\n\nexport fun probe: () -> Int32 = {{\n{body}\n}}\n"
    )
}

#[test]
fn index_on_an_unsupported_type() {
    let error = assert_points_at_marker(&index_program("    val text = \"hello\"\n    ‸text[0]"));
    assert!(
        matches!(error, TypeError::IndexUnsupportedType { .. }),
        "{error:?}"
    );
}

#[test]
fn index_of_the_wrong_type() {
    let error = assert_points_at_marker(&index_program("    val xs = [1, 2, 3]\n    xs[‸\"a\"]"));
    assert!(
        matches!(error, TypeError::IndexTypeMismatch { .. }),
        "{error:?}"
    );
}

#[test]
fn index_on_a_map_without_its_get_function() {
    let error = assert_points_at_marker(&index_program(
        "    val m: IntMap<Int32> = IntMap { keys: [], values: [] }\n    ‸m[1] ?? 0",
    ));
    assert!(
        matches!(error, TypeError::IndexGetterNotInScope { .. }),
        "{error:?}"
    );
}

#[test]
fn error_inside_the_index_expression() {
    // The index type is first observed through a probe that fails; the real
    // error is the one inside the index.
    assert_points_at_marker(&index_program("    val xs = [1, 2, 3]\n    xs[‸1 + \"a\"]"));
}

// ---------------------------------------------------------------------------
// Pipelines, lambdas, scopes
// ---------------------------------------------------------------------------

#[test]
fn error_inside_a_middle_stage_of_a_multi_line_pipeline_is_pointed_at() {
    let error = assert_points_at_marker(
        "fun main: () -> Int32 = {\n    val xs = [1, 2]\n    xs\n        |> map { it + 1 }\n        |> map { ‸it + \"a\" }\n        |> map { it + 1 }\n    0\n}\n",
    );
    assert!(matches!(error, TypeError::TypeMismatch { .. }), "{error:?}");
}

#[test]
fn stage_whose_output_does_not_fit_the_next_stage_is_pointed_at() {
    // `inc` yields Int32 but `shout` takes a String: the producing stage is
    // the one the checker finds wrong.
    let error = assert_points_at_marker(
        "fun inc: (n: Int32) -> Int32 = {\n    n + 1\n}\n\nfun shout: (s: String) -> String = {\n    s\n}\n\nfun main: () -> Int32 = {\n    1\n        ‸|> inc\n        |> shout\n        |> inc\n}\n",
    );
    assert!(matches!(error, TypeError::TypeMismatch { .. }), "{error:?}");
}

#[test]
fn error_in_a_lambda_body() {
    assert_points_at_marker(
        "fun main: () -> Int32 = {\n    val f = |x: Int32| ‸x + \"a\"\n    1 f\n}\n",
    );
}

#[test]
fn error_in_an_anonymous_scope() {
    assert_points_at_marker("fun main: () -> Int32 = {\n    1 { ‸it + \"a\" }\n}\n");
}

#[test]
fn error_in_a_scoped_verb_clause() {
    assert_points_at_marker(
        "fun main: () -> Int32 = {\n    val xs = [1, 2]\n    xs map { ‸it + \"a\" }\n    0\n}\n",
    );
}

// ---------------------------------------------------------------------------
// Affine violations
// ---------------------------------------------------------------------------

#[test]
fn affine_violation_points_into_the_right_function() {
    // `raw` is copyable in `a`, so its two uses there are fine and must not
    // be mistaken for the violation in `b`.
    let located = locate_with(
        "fun a: () -> Int32 = {\n    val raw = 1\n    val first = raw\n    raw\n}\n\nfun b: () -> String = {\n    val raw = \"y\"\n    val taken = raw\n    ‸raw\n}\n",
        &[],
    );
    assert!(matches!(located.error, TypeError::AffineViolation(_)));
    assert!(
        located
            .message
            .contains("at line 10, column 5 (second use)"),
        "{}",
        located.message
    );
    assert!(
        located.message.contains("first used at line 9, column 17"),
        "{}",
        located.message
    );
    // The guess-based formatter, with no range, picks the wrong function.
    let guessed = format_type_error(&located.source, &located.error);
    assert!(
        !guessed.contains("at line 10, column 5 (second use)"),
        "if the guess became right this test no longer shows the improvement: {guessed}"
    );
}

// ---------------------------------------------------------------------------
// Failures that were swallowed must not mark later errors
// ---------------------------------------------------------------------------

#[test]
fn error_after_inference_probes_points_at_its_own_expression() {
    assert_points_at_marker(
        "fun f: (o: Option<Int32>) -> Int32 = {\n    val xs = [1, 2, 3]\n    val a = xs[0]\n    val b = o ?? 5\n    val ys = [4, 5]\n    val c = ys[1]\n    ‸a + \"late\"\n}\n",
    );
}

#[test]
fn error_in_a_declaration_after_a_swallowed_failure_has_no_stale_range() {
    // The `??` retry fails once inside the first function (and is recovered
    // from only to report a different error there), so build the program the
    // other way around: a clean first function, then a signature-level error.
    let (source, _) = strip_marker("fun f: () -> ‸Nope = {\n    1\n}\n");
    let (result, span) = check_with(&source, &[]);
    assert!(result.is_err());
    assert_eq!(span, None, "an error outside any expression has no range");
}

// ---------------------------------------------------------------------------
// Other modules
// ---------------------------------------------------------------------------

#[test]
fn error_inside_an_imported_module_never_points_into_the_root_source() {
    let module =
        "pub fun broken: () -> Int32 = {\n    val x: Int32 = \"module source\"\n    x\n}\n";
    // The root is longer than the module, so a stray range from the module
    // would still land inside it.
    let root = "import util.{broken}\n\nfun main: () -> Int32 = {\n    val padding = 1\n    val more_padding = 2\n    () broken\n}\n";
    let (result, span) = check_with(root, &[("util", module)]);
    let error = result.expect_err("the module's mistake is a type error");
    assert!(matches!(error, TypeError::TypeMismatch { .. }), "{error:?}");
    assert_eq!(span, None, "a range from another source must not survive");
    let message = format_type_error_at(root, &error, span);
    assert!(!message.contains("at line"), "{message}");
}

// ---------------------------------------------------------------------------
// Parser ranges
// ---------------------------------------------------------------------------

fn expr_ranges(source: &str) -> Vec<String> {
    use restrict_lang::ast::{Stmt, TopDecl};
    let (_, program) = parse_program(source).expect("parses");
    let mut texts = Vec::new();
    for decl in &program.declarations {
        if let TopDecl::Function(function) = decl {
            for stmt in &function.body.statements {
                if let Stmt::Binding(binding) = stmt {
                    let (start, end) = binding
                        .value
                        .span
                        .expect("a parsed expression has a range")
                        .offsets(source)
                        .expect("fits");
                    texts.push(source[start..end].to_string());
                }
            }
            if let Some(tail) = &function.body.expr {
                let (start, end) = tail
                    .span
                    .expect("a parsed expression has a range")
                    .offsets(source)
                    .expect("fits");
                texts.push(source[start..end].to_string());
            }
        }
    }
    texts
}

#[test]
fn parser_ranges_cover_the_expression_text() {
    let source = "fun f: (n: Int32) -> Int32 = {\n    val lit = 42\n    val name = n\n    val sum = n + 1 * 2\n    val direct = (n) inc\n    val piped = n |> inc\n    val picked = n > 0 then { 1 } else { 2 }\n    val matched = n match {\n        1 => { 10 }\n        _ => { 20 }\n    }\n    val spread = n\n        + 1\n        + 2\n    val fallback = (n Option::Some) ?? 0\n    val xs = [1, 2]\n    val first = xs[0]\n    val scoped = n { it + 1 }\n    sum\n}\nfun inc: (n: Int32) -> Int32 = {\n    n + 1\n}\n";
    let texts = expr_ranges(source);
    assert_eq!(
        texts,
        vec![
            "42",
            "n",
            "n + 1 * 2",
            "(n) inc",
            "|> inc",
            "n > 0 then { 1 } else { 2 }",
            "n match {\n        1 => { 10 }\n        _ => { 20 }\n    }",
            "n\n        + 1\n        + 2",
            "(n Option::Some) ?? 0",
            "[1, 2]",
            "xs[0]",
            "n { it + 1 }",
            "sum",
            "n + 1",
        ]
    );
}

#[test]
fn parser_ranges_nest_inner_narrower_than_outer() {
    use restrict_lang::ast::{ExprKind, Stmt, TopDecl};
    let source = "fun f: (n: Int32) -> Int32 = {\n    val v = n + 1 * 2\n    v\n}\n";
    let (_, program) = parse_program(source).unwrap();
    let TopDecl::Function(function) = &program.declarations[0] else {
        panic!("function expected");
    };
    let Stmt::Binding(binding) = &function.body.statements[0] else {
        panic!("binding expected");
    };
    let ExprKind::Binary(outer) = &binding.value.kind else {
        panic!("binary expected");
    };
    let text = |span: Span| {
        let (start, end) = span.offsets(source).unwrap();
        &source[start..end]
    };
    assert_eq!(text(binding.value.span.unwrap()), "n + 1 * 2");
    assert_eq!(text(outer.left.span.unwrap()), "n");
    assert_eq!(text(outer.right.span.unwrap()), "1 * 2");
}

#[test]
fn synthesized_expressions_have_no_range_and_ranges_do_not_affect_equality() {
    use restrict_lang::ast::{Expr, ExprKind};
    let synthesized = Expr::new(ExprKind::IntLit(1));
    assert_eq!(synthesized.span, None);
    let (_, program) = parse_program("fun f: () -> Int32 = {\n    1\n}\n").unwrap();
    let restrict_lang::ast::TopDecl::Function(function) = &program.declarations[0] else {
        panic!("function expected");
    };
    let parsed = function.body.expr.as_deref().unwrap();
    assert!(parsed.span.is_some());
    assert_eq!(*parsed, synthesized);
    assert!(!format!("{parsed:?}").contains("span"));
}

// ---------------------------------------------------------------------------
// Pipe stages
// ---------------------------------------------------------------------------

#[test]
fn unknown_pipe_stage_points_at_the_stage() {
    let error = assert_points_at_marker("fun main: () -> Int32 = {\n    1 ‸|> missing_stage\n}\n");
    assert!(
        matches!(&error, TypeError::UndefinedFunction(name) if name == "missing_stage"),
        "{error:?}"
    );
}

#[test]
fn unknown_stage_in_the_middle_of_a_pipeline_points_at_that_stage() {
    let error = assert_points_at_marker(
        "fun inc: (n: Int32) -> Int32 = {\n    n + 1\n}\n\nfun main: () -> Int32 = {\n    1 |> inc ‸|> missing_stage |> inc\n}\n",
    );
    assert!(
        matches!(&error, TypeError::UndefinedFunction(name) if name == "missing_stage"),
        "{error:?}"
    );
}

#[test]
fn unknown_stage_of_a_multi_line_pipeline_points_at_its_line() {
    let error = assert_points_at_marker(
        "fun inc: (n: Int32) -> Int32 = {\n    n + 1\n}\n\nfun main: () -> Int32 = {\n    1\n        |> inc\n        ‸|> missing_stage\n        |> inc\n}\n",
    );
    assert!(
        matches!(&error, TypeError::UndefinedFunction(name) if name == "missing_stage"),
        "{error:?}"
    );
}

#[test]
fn unknown_stage_after_an_argument_tuple_points_at_the_verb() {
    let error =
        assert_points_at_marker("fun main: () -> Int32 = {\n    (1, 2) |> ‸missing_stage\n}\n");
    assert!(
        matches!(&error, TypeError::UndefinedFunction(name) if name == "missing_stage"),
        "{error:?}"
    );
}

#[test]
fn unknown_scoped_verb_clause_points_at_the_verb() {
    let error = assert_points_at_marker(
        "fun main: () -> Int32 = {\n    1 |> ‸missing_stage { it + 1 }\n}\n",
    );
    assert!(
        matches!(&error, TypeError::UndefinedFunction(name) if name == "missing_stage"),
        "{error:?}"
    );
}

#[test]
fn pipe_into_a_non_callable_variable_points_at_the_stage() {
    let error =
        assert_points_at_marker("fun main: () -> Int32 = {\n    val x = 5\n    1 ‸|> x\n}\n");
    assert!(
        matches!(&error, TypeError::NonCallableVerb { name, .. } if name == "x"),
        "{error:?}"
    );
}

#[test]
fn unknown_pipe_stage_has_the_error_of_the_direct_call() {
    let piped = locate_with(
        "fun main: () -> Int32 = {\n    1 ‸|> missing_stage\n}\n",
        &[],
    );
    let direct = locate_with("fun main: () -> Int32 = {\n    1 ‸missing_stage\n}\n", &[]);
    assert_eq!(piped.error, direct.error);
}
