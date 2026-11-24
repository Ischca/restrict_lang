//! Pins the scope opened from several values: `(a, b) { |x, y| ... }` and its
//! piped spelling `(a, b) |> { |x, y| ... }`.
//!
//! Both spellings elaborate to the immediate application of a block-form
//! lambda with one binder per value. The binders are received names, each
//! value is used once by opening the scope, and the number of binders must
//! equal the number of values.

use restrict_lang::diagnostics::format_parse_error;
use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{parse_program, TypeChecker, TypeError, WasmCodeGen, WasmTargetProfile};
use wasmi::{Engine, Linker, Module, Store};

fn parse(source: &str) -> restrict_lang::Program {
    let (remaining, program) =
        parse_program(source).unwrap_or_else(|err| panic!("parse failed: {err:?}\n{source}"));
    assert!(remaining.trim().is_empty(), "unparsed: {remaining:?}");
    program
}

fn check(source: &str) -> Result<(), TypeError> {
    let program = parse(source);
    TypeChecker::new().check_program(&program)
}

fn parse_message(source: &str) -> String {
    let err = parse_program(source).expect_err("the source should not parse");
    format_parse_error(source, err)
}

fn compile(source: &str) -> Vec<u8> {
    let program = parse(source);
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .unwrap_or_else(|err| panic!("type check failed: {err}\n{source}"));
    let checked_ir = build_checked_ir(&program, &checker).expect("checked IR should build");
    let wat = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .generate_checked(&program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}\n{source}"));
    let wasm = wat::parse_str(&wat).unwrap_or_else(|err| panic!("WAT parse failed: {err}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| panic!("invalid Wasm: {err}\n{wat}"));
    wasm
}

fn run(source: &str) -> i32 {
    let wasm = compile(source);
    let engine = Engine::default();
    let module = Module::new(&engine, &wasm[..]).expect("module loads");
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .expect("module instantiates");
    instance
        .get_typed_func::<(), i32>(&store, "run")
        .expect("export `run`")
        .call(&mut store, ())
        .expect("call")
}

const PRELUDE: &str = r#"
record User { name: String, email: String }
record Pair { left: String, right: String }

fun shout: (s: String) -> String = { s + "!" }

fun churn: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < n) while {
        val chunk = "chunk-" + "payload"
        total = total + (chunk |> string_length)
        i = i + 1
    }
    total
}
"#;

fn run_with_prelude(body: &str) -> i32 {
    run(&format!("{PRELUDE}\n{body}"))
}

fn check_with_prelude(body: &str) -> Result<(), TypeError> {
    check(&format!("{PRELUDE}\n{body}"))
}

// ---------------------------------------------------------------------------
// Acceptance and runtime values
// ---------------------------------------------------------------------------

#[test]
fn two_values_open_one_scope_in_both_spellings() {
    let same_line = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val pad = "xyz" + "w"
    (text, pad) { |t, p| ((t + p) |> string_length) * 100 + (t |> string_length) }
}
"#,
    );
    let piped = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val pad = "xyz" + "w"
    (text, pad) |> { |t, p| ((t + p) |> string_length) * 100 + (t |> string_length) }
}
"#,
    );
    let across_lines = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val pad = "xyz" + "w"
    (text, pad)
        |> { |t, p| ((t + p) |> string_length) * 100 + (t |> string_length) }
}
"#,
    );
    assert_eq!(same_line, 804);
    assert_eq!(piped, 804);
    assert_eq!(across_lines, 804);
}

#[test]
fn three_values_open_one_scope_in_both_spellings() {
    let body = |header: &str| {
        run_with_prelude(&format!(
            r#"
export fun run: () -> Int32 = {{
    val a = "ab" + "c"
    val b = "de" + "fg"
    val c = "h" + "i"
    {header}
}}
"#
        ))
    };
    // (x + y + z) is 9 long; the binders are 3, 4, 2, and 3 again.
    let expected = 9 + 3 + 4 + 2 + 3;
    assert_eq!(
        body("(a, b, c) { |x, y, z| ((x + y + z) |> string_length) + (x |> string_length) + (y |> string_length) + (z |> string_length) + (x |> string_length) }"),
        expected
    );
    assert_eq!(
        body("(a, b, c) |> { |x, y, z| ((x + y + z) |> string_length) + (x |> string_length) + (y |> string_length) + (z |> string_length) + (x |> string_length) }"),
        expected
    );
}

#[test]
fn every_binder_is_read_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val first = "ab" + "c"
    val second = "de" + "f"
    (first, second) { |x, y|
        val joined = x + y + x + y
        (joined |> string_length) + (x |> string_length) + (x |> string_length) + (y |> string_length) + (y |> string_length)
    }
}
"#,
    );
    assert_eq!(result, 12 + 12);
}

#[test]
fn values_of_different_types_bind_in_order() {
    let result = run_with_prelude(
        r#"
fun opt_len: (opt: Option<String>) -> Int32 = {
    opt match {
        Some(s) => { s |> string_length }
        None => { 0 }
    }
}

export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val user = User { name: "ann", email: "a@x" }
    val items = ["p", "qq", "rrr"]
    val maybe = ("hello" + "!") Option::Some
    (text, user, items, maybe) { |t, u, xs, m|
        (t |> string_length)
            + ((u.name + u.email) |> string_length)
            + ((xs |> list_length) * 10)
            + (m |> opt_len)
            + (u.name |> string_length)
            + (t |> string_length)
    }
}
"#,
    );
    assert_eq!(result, 4 + 6 + 30 + 6 + 3 + 4);
}

#[test]
fn binder_types_come_from_the_values_without_annotations() {
    // The same text typed with annotations that agree must also be accepted.
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val user = User { name: "ann", email: "a@x" }
    val items = ["p", "qq"]
    (user, items) { |u: User, xs: List<String>| (u.name |> string_length) + (xs |> list_length) }
}
"#,
    );
    assert_eq!(result, 3 + 2);
}

#[test]
fn value_expressions_are_calls_evaluated_before_the_body() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    (("ab") shout, text |> shout) { |first, second|
        (first |> string_length) + (second |> string_length) + ((first + second) |> string_length)
    }
}
"#,
    );
    assert_eq!(result, 3 + 5 + 8);
}

#[test]
fn the_result_continues_into_a_verb_a_scoped_clause_and_another_scope() {
    let into_verb = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val a = "ab" + "c"
    val b = "de" + "f"
    (a, b) { |x, y| x + y } |> string_length
}
"#,
    );
    let into_clause = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val a = "ab" + "c"
    val b = "de" + "f"
    val doubled = (a, b) { |x, y| [x, y] } map { it + it }
    (doubled, 0) fold { |sum, w| sum + (w |> string_length) }
}
"#,
    );
    let into_scope = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val a = "ab" + "c"
    val b = "de" + "f"
    (a, b) { |x, y| x + y } { |joined| (joined |> string_length) + (joined |> string_length) }
}
"#,
    );
    let piped_into_verb = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val a = "ab" + "c"
    val b = "de" + "f"
    (a, b) |> { |x, y| x + y } |> string_length
}
"#,
    );
    assert_eq!(into_verb, 6);
    assert_eq!(into_clause, 12);
    assert_eq!(into_scope, 12);
    assert_eq!(piped_into_verb, 6);
}

#[test]
fn a_scope_over_several_values_works_inside_functions_with_early_branches() {
    let result = run_with_prelude(
        r#"
fun pick: (left: String, right: String, early: Boolean) -> Int32 = {
    early then {
        return 7
    }
    (left, right) { |l, r| (l + r + l) |> string_length }
}

export fun run: () -> Int32 = {
    val early = ("ab" + "c", "de", true) pick
    val late = ("ab" + "c", "de", false) pick
    early * 100 + late
}
"#,
    );
    assert_eq!(result, 700 + 8);
}

#[test]
fn a_scope_over_several_values_works_in_a_while_loop_with_churn() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 40) while {
        val left = "le" + "ft"
        val right = "ri" + "ght"
        val joined = (left, right) { |l, r|
            val burned = 20 |> churn
            Pair { left: l, right: r }
        }
        total = total + (joined { (it.left |> string_length) + (it.right |> string_length) })
        i = i + 1
    }
    total
}
"#,
    );
    assert_eq!(result, 40 * 9);
}

#[test]
fn received_values_stored_twice_survive_compaction() {
    let result = run_with_prelude(
        r#"
fun build: (a: String, b: String) -> Pair = {
    (a, b) { |x, y|
        val pair = Pair { left: x + y, right: y + x }
        val burned = 300 |> churn
        pair
    }
}

export fun run: () -> Int32 = {
    val pair = ("al" + "pha", "be" + "ta") |> build
    val burned = 300 |> churn
    pair {
        ((it.left == "alphabeta") then { 1 } else { 0 })
            + ((it.right == "betaalpha") then { 10 } else { 0 })
    }
}
"#,
    );
    assert_eq!(result, 11);
}

#[test]
fn an_affine_value_passed_in_is_consumed() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val pad = "x" + "y"
    val n = (text, pad) { |t, p| (t + p) |> string_length }
    val again = text
    n + (again |> string_length)
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::AffineViolation(name)) if name == "text"),
        "{result:?}"
    );
}

#[test]
fn the_same_affine_value_cannot_open_the_scope_twice_over() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    (text, text) { |a, b| (a + b) |> string_length }
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::AffineViolation(name)) if name == "text"),
        "{result:?}"
    );
}

#[test]
fn binders_do_not_outlive_the_scope() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val pad = "x" + "y"
    val n = (text, pad) { |t, p| (t + p) |> string_length }
    p |> string_length
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::UndefinedVariable(name)) if name == "p"),
        "{result:?}"
    );
}

#[test]
fn binders_are_immutable() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val pad = "x" + "y"
    (text, pad) { |t, p|
        t = "other"
        t |> string_length
    }
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::ImmutableReassignment(name)) if name == "t"),
        "{result:?}"
    );
}

// ---------------------------------------------------------------------------
// Rejections
// ---------------------------------------------------------------------------

const CORRECT_FORM: &str = "as in `(a, b) { |left, right| ... }`";

fn assert_located_at_scope(source: &str, line: usize, column: usize, message: &str) {
    let text = parse_message(source);
    assert!(text.contains(message), "{text}");
    assert!(text.contains(CORRECT_FORM), "{text}");
    assert!(
        text.contains(&format!("at line {line}, column {column}")),
        "{text}"
    );
}

#[test]
fn too_few_or_too_many_binders_are_rejected() {
    for (header, column) in [
        ("(a, b) { |x| x }", 12),
        ("(a, b) { |x, y, z| x }", 12),
        ("(a, b) |> { |x| x }", 15),
        ("(a, b, c) |> { |x, y| x }", 18),
    ] {
        let source = format!(
            "fun main: () -> Int32 = {{\n    val a = 1\n    val b = 2\n    val c = 3\n    {header}\n}}\n"
        );
        assert_located_at_scope(
            &source,
            5,
            column,
            "the number of binders must match the number of values",
        );
    }
}

#[test]
fn the_implicit_it_is_rejected_for_several_values() {
    for (header, column) in [("(a, b) { it }", 12), ("(a, b) |> { it }", 15)] {
        let source =
            format!("fun main: () -> Int32 = {{\n    val a = 1\n    val b = 2\n    {header}\n}}\n");
        assert_located_at_scope(
            &source,
            4,
            column,
            "`it` is only available when a scope is opened from one value",
        );
    }
}

#[test]
fn an_empty_binder_list_is_rejected_for_several_values() {
    for (header, column) in [("(a, b) { || 1 }", 12), ("(a, b) |> { || 1 }", 15)] {
        let source =
            format!("fun main: () -> Int32 = {{\n    val a = 1\n    val b = 2\n    {header}\n}}\n");
        assert_located_at_scope(&source, 4, column, "`{ || ... }` has no binders");
    }
}

#[test]
fn an_annotation_that_disagrees_with_the_value_type_is_rejected() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val user = User { name: "ann", email: "a@x" }
    (text, user) { |t: Int32, u| 1 }
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::TypeMismatch { .. })),
        "{result:?}"
    );
}

#[test]
fn an_argument_tuple_is_still_not_a_value() {
    let indexed = parse_message("fun main: () -> Int32 = {\n    val a = (1, 2)[0]\n    a\n}\n");
    assert!(indexed.contains("cannot be indexed"), "{indexed}");
    // The brace on the next line is a new statement, so the tuple has no verb.
    let source = "fun main: () -> Int32 = {\n    val a = 1\n    val b = 2\n    (a, b)\n    { |x, y| x }\n}\n";
    assert!(
        parse_program(source).is_err() || {
            let (_, program) = parse_program(source).unwrap();
            TypeChecker::new().check_program(&program).is_err()
        }
    );
}

// ---------------------------------------------------------------------------
// One parenthesized value is still one value
// ---------------------------------------------------------------------------

#[test]
fn a_parenthesized_value_opens_the_same_scope_as_a_plain_value() {
    let same_line = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val a = "x"
    val b = "yz"
    (a + b) { (it + it) |> string_length }
}
"#,
    );
    let piped = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val a = "x"
    val b = "yz"
    (a + b) |> { (it + it) |> string_length }
}
"#,
    );
    assert_eq!(same_line, 6);
    assert_eq!(piped, 6);
}

#[test]
fn a_parenthesized_call_result_opens_a_scope() {
    let result = run_with_prelude(
        r#"
fun make: (n: String) -> User = { n { User { name: it, email: "e" } } }

export fun run: () -> Int32 = {
    val seed = "ab" + "c"
    ((seed) make) { (it.name + it.email + it.name) |> string_length }
}
"#,
    );
    assert_eq!(result, 3 + 1 + 3);
}

#[test]
fn a_parenthesized_value_scope_with_one_named_binder_reads_it_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val a = "ab"
    val b = "cde"
    (a + b) { |t| (t |> string_length) + ((t + t) |> string_length) + (t |> string_length) }
}
"#,
    );
    assert_eq!(result, 5 + 10 + 5);
}

#[test]
fn a_parenthesized_value_is_consumed_by_its_scope() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val a = "ab" + "cd"
    val n = (a) { it |> string_length }
    val again = a
    n + (again |> string_length)
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::AffineViolation(name)) if name == "a"),
        "{result:?}"
    );
}
