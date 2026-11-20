//! Pins that a scope opened from values behaves like a block.
//!
//! `value { ... }`, `value |> { ... }`, `(a, b) { |x, y| ... }` and their
//! piped spellings are the immediate application of a block-form lambda. Inside
//! such a scope `return` leaves the enclosing function, `break` and `continue`
//! act on the enclosing loop, outer names follow the plain block rules, and the
//! scope runs inline instead of as a closure.
//!
//! A block given to a verb (`xs map { ... }`) is not a scope: `return` inside it
//! is rejected until it can leave the enclosing function. A lambda written as an
//! expression (`|x| ...`) is a function value and keeps its own `return`.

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

fn generate_wat(source: &str) -> String {
    let program = parse(source);
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .unwrap_or_else(|err| panic!("type check failed: {err}\n{source}"));
    let checked_ir = build_checked_ir(&program, &checker).expect("checked IR should build");
    WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .generate_checked(&program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}\n{source}"))
}

fn compile(source: &str) -> Vec<u8> {
    let wat = generate_wat(source);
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
record Response { status: Int32, body: String }
record Pair { left: String, right: String }

fun code: (r: Response) -> Int32 = {
    r { it.status + ((it.body |> string_length) * 1000) }
}

fun parse_id: (s: String) -> Option<Int32> = {
    (s |> string_length) > 2 then { () Option::None } else { (7) Option::Some }
}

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
// return
// ---------------------------------------------------------------------------

const HANDLER: &str = r#"
fun handle: (body: String) -> Response = {
    val id = body {
        ((it |> string_length) > 5) then {
            return Response { status: 413, body: "payload too large" }
        }
        it |> parse_id ?? return Response { status: 400, body: "bad request" }
    }
    Response { status: 200, body: "ok" + "!" }
}
"#;

#[test]
fn a_handler_returns_from_sibling_scopes_and_through_fallback() {
    let too_large = run_with_prelude(&format!(
        "{HANDLER}\nexport fun run: () -> Int32 = {{ (\"aaaaaaaa\" + \"a\") handle |> code }}"
    ));
    let bad_request = run_with_prelude(&format!(
        "{HANDLER}\nexport fun run: () -> Int32 = {{ (\"aaaa\") handle |> code }}"
    ));
    let ok = run_with_prelude(&format!(
        "{HANDLER}\nexport fun run: () -> Int32 = {{ (\"a\") handle |> code }}"
    ));
    assert_eq!(too_large, 413 + 17 * 1000);
    assert_eq!(bad_request, 400 + 11 * 1000);
    assert_eq!(ok, 200 + 3 * 1000);
}

#[test]
fn a_handler_with_two_scopes_returns_from_each() {
    let source = r#"
fun handle: (body: String, user: String) -> Response = {
    val checked = body {
        ((it |> string_length) > 5) then {
            return Response { status: 413, body: "payload too large" }
        }
        it + "."
    }
    val named = user {
        ((it |> string_length) == 0) then {
            return Response { status: 401, body: "who" + "?" }
        }
        it + checked
    }
    Response { status: 200, body: named }
}

export fun run: () -> Int32 = {
    val a = ("aaaaaaaa", "u") handle |> code
    val b = ("aa", "") handle |> code
    val c = ("aa", "u") handle |> code
    a + b + c
}
"#;
    let expected = (413 + 17 * 1000) + (401 + 4 * 1000) + (200 + 4 * 1000);
    assert_eq!(run_with_prelude(source), expected);
}

#[test]
fn return_from_scopes_nested_in_then_match_while_and_other_scopes() {
    let result = run_with_prelude(
        r#"
fun in_then: (flag: Boolean, text: String) -> Int32 = {
    flag then {
        text { |t| ((t |> string_length) > 1) then { return 11 } }
    }
    1
}

fun in_match: (opt: Option<String>) -> Int32 = {
    opt match {
        Some(s) => { s { |t| ((t |> string_length) > 1) then { return 22 } } }
        None => { () }
    }
    2
}

fun in_while: (text: String) -> Int32 = {
    mut val i = 0
    (i < 5) while {
        i = i + 1
        val copy = "ab" + "c"
        copy { |c| (i == 3) then { return 33 + (c |> string_length) } }
    }
    3
}

fun in_scope: (a: String, b: String) -> Int32 = {
    a { |x|
        b { |y|
            ((x + y) |> string_length) > 3 then { return 44 }
        }
    }
    4
}

export fun run: () -> Int32 = {
    val one = (true, "ab" + "c") in_then
    val two = (("ab" + "c") Option::Some) in_match
    val three = ("xy" + "z") in_while
    val four = ("ab", "cd") in_scope
    val five = ("ab", "c") in_scope
    one * 10000 + two * 1000 + three * 100 + four * 10 + five
}
"#,
    );
    // 11, 22, 36, 44 return early; the last call falls through and returns 4.
    assert_eq!(result, 11 * 10000 + 22 * 1000 + 36 * 100 + 44 * 10 + 4);
}

#[test]
fn return_from_multi_value_scopes_and_piped_spellings() {
    let result = run_with_prelude(
        r#"
fun multi: (a: String, b: String) -> Int32 = {
    (a, b) { |x, y| ((x + y) |> string_length) > 3 then { return 1 } }
    2
}

fun multi_piped: (a: String, b: String) -> Int32 = {
    (a, b) |> { |x, y| ((x + y) |> string_length) > 3 then { return 3 } }
    4
}

fun single_piped: (a: String) -> Int32 = {
    a |> { ((it |> string_length) > 1) then { return 5 } }
    6
}

fun paren_value: (a: String, b: String) -> Int32 = {
    (a + b) { ((it |> string_length) > 3) then { return 7 } }
    8
}

export fun run: () -> Int32 = {
    val results = [
        ("ab", "cd") multi, ("a", "b") multi,
        ("ab", "cd") multi_piped, ("a", "b") multi_piped,
        ("ab" + "c") single_piped, ("a") single_piped,
        ("ab", "cd") paren_value, ("a", "b") paren_value
    ]
    (results, 0) fold { |acc, n| acc * 10 + n }
}
"#,
    );
    assert_eq!(result, 12345678);
}

#[test]
fn a_scope_in_a_lambda_expression_returns_from_that_lambda() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val f = |x: String| {
        val kept = x { |t|
            ((t |> string_length) > 2) then { return 100 }
            (t |> string_length)
        }
        kept + 1000
    }
    val g = |x: String| {
        val kept = x { |t|
            ((t |> string_length) > 2) then { return 100 }
            (t |> string_length)
        }
        kept + 1000
    }
    val long = ("abcd") f
    val short = ("a") g
    long + short
}
"#,
    );
    assert_eq!(result, 100 + 1001);
}

#[test]
fn a_lambda_expression_keeps_its_own_return() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val words = ["a", "abcd", "ab"]
    val lengths = (words, |w: String| {
        w {
            ((it |> string_length) > 3) then { return 99 }
            it |> string_length
        }
    }) map
    (lengths, 0) fold { |sum, n| sum + n }
}
"#,
    );
    assert_eq!(result, 1 + 99 + 2);
}

// ---------------------------------------------------------------------------
// break and continue
// ---------------------------------------------------------------------------

#[test]
fn continue_and_break_leave_the_loop_from_inside_a_scope() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 10) while {
        i = i + 1
        val label = "item" + "x"
        label {
            (i == 3) then { continue }
            (i > 6) then { break }
            total = total + (it |> string_length)
        }
    }
    total * 100 + i
}
"#,
    );
    // Five items of 5 characters are counted; the loop stops at i = 7.
    assert_eq!(result, 25 * 100 + 7);
}

#[test]
fn break_and_continue_from_a_multi_value_scope_with_loop_state_assigned_inside() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val i = 0
    mut val skipped = 0
    mut val total = 0
    (i < 20) while {
        i = i + 1
        val a = "ab" + "c"
        val b = "de" + "f"
        (a, b) |> { |x, y|
            (i % 2 == 0) then {
                skipped = skipped + 1
                continue
            }
            (i > 9) then { break }
            total = total + ((x + y) |> string_length)
        }
    }
    total * 10000 + skipped * 100 + i
}
"#,
    );
    // Odd i in 1..=9 add 6 each (five times); even i skip (four times, 2..=8) and
    // i = 10 is skipped too before the break at 11.
    assert_eq!(result, 30 * 10000 + 5 * 100 + 11);
}

#[test]
fn a_scope_can_break_an_inner_loop_only() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val outer = 0
    mut val hits = 0
    (outer < 3) while {
        outer = outer + 1
        mut val inner = 0
        (inner < 10) while {
            inner = inner + 1
            val text = "ab" + "c"
            text { |t| (inner > 2) then { break } }
            hits = hits + 1
        }
    }
    hits
}
"#,
    );
    assert_eq!(result, 3 * 2);
}

// ---------------------------------------------------------------------------
// Outer names follow the plain block rules
// ---------------------------------------------------------------------------

#[test]
fn an_outer_mut_val_is_assigned_inside_a_scope() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val count = 1
    mut val label = "a" + "b"
    val text = "xyz" + "w"
    text { |t|
        count = count + (t |> string_length)
        label = label + t
    }
    (count * 100) + (label |> string_length)
}
"#,
    );
    assert_eq!(result, 5 * 100 + 6);
}

#[test]
fn an_outer_affine_val_is_consumed_inside_a_scope() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val outer = "ab" + "cd"
    val text = "xyz" + "w"
    val n = text { |t| (outer + t) |> string_length }
    val again = outer
    n + (again |> string_length)
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::AffineViolation(name)) if name == "outer"),
        "{result:?}"
    );

    let accepted = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val outer = "ab" + "cd"
    val text = "xyz" + "w"
    text { |t| (outer + t) |> string_length }
}
"#,
    );
    assert_eq!(accepted, 8);
}

// ---------------------------------------------------------------------------
// Shadowing
// ---------------------------------------------------------------------------

#[test]
fn a_binder_shadows_an_outer_name_and_the_outer_name_returns_afterwards() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "outer"
    val value = ("in" + "ner") { |text| (text |> string_length) }
    (value * 100) + (text |> string_length)
}
"#,
    );
    assert_eq!(result, 5 * 100 + 5);
}

#[test]
fn a_binder_shadows_an_outer_name_of_another_type() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val n = 7
    val inner = ("abc" + "d") { |n| (n |> string_length) }
    inner * 100 + n
}
"#,
    );
    assert_eq!(result, 4 * 100 + 7);
}

#[test]
fn binders_named_like_the_values_see_the_outer_values_in_the_value_list() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "aaaa" + ""
    val pad = "bb" + ""
    (pad, text) { |text, pad| ((text |> string_length) * 100) + (pad |> string_length) }
}
"#,
    );
    // The binder `text` holds the outer `pad`, and the binder `pad` the outer `text`.
    assert_eq!(result, 2 * 100 + 4);
}

#[test]
fn a_value_expression_reads_the_outer_name_a_binder_shadows() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "abcd" + ""
    (text + "!", "z" + "z") { |text, other|
        ((text |> string_length) * 100) + (other |> string_length)
    }
}
"#,
    );
    assert_eq!(result, 5 * 100 + 2);
}

#[test]
fn a_binder_shadows_a_function_parameter() {
    let result = run_with_prelude(
        r#"
fun swap_len: (text: String, other: String) -> Int32 = {
    (other, text) { |text, other| ((text |> string_length) * 100) + (other |> string_length) }
}

export fun run: () -> Int32 = {
    ("aaaa", "bb") swap_len
}
"#,
    );
    assert_eq!(result, 2 * 100 + 4);
}

#[test]
fn nested_scopes_reuse_a_binder_name_without_clobbering_the_outer_one() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val first = "ab" + "c"
    val second = "d" + "e"
    first { |x|
        val inner = second { |x| (x |> string_length) }
        (inner * 100) + (x |> string_length)
    }
}
"#,
    );
    assert_eq!(result, 2 * 100 + 3);
}

#[test]
fn a_binder_shadows_an_outer_record_of_another_type() {
    let result = run_with_prelude(
        r#"
record Left { n: Int32 }
record Right { m: Int32 }

export fun run: () -> Int32 = {
    val item = Left { n: 5 }
    val inner = (Right { m: 9 }) { |item| item.m }
    inner * 100 + item.n
}
"#,
    );
    assert_eq!(result, 9 * 100 + 5);
}

// ---------------------------------------------------------------------------
// Scope lifetimes
// ---------------------------------------------------------------------------

#[test]
fn a_heap_value_built_in_a_scope_in_a_loop_with_churn_survives() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 3000) while {
        val seed = "se" + "ed"
        val pair = seed { |s|
            val burned = 3 |> churn
            Pair { left: s + "!", right: s }
        }
        total = total + (pair { (it.left |> string_length) + (it.right |> string_length) })
        i = i + 1
    }
    total
}
"#,
    );
    assert_eq!(result, 3000 * 9);
}

#[test]
fn early_return_out_of_nested_scopes_ten_thousand_times_does_not_grow_the_arena() {
    let result = run_with_prelude(
        r#"
fun early: (n: Int32) -> Pair = {
    val a = "al" + "pha"
    val b = "be" + "ta"
    (a, b) { |x, y|
        x {
            |inner|
            val scratch = [inner, y]
            (n > 0) then { return Pair { left: inner + y, right: x + inner } }
        }
    }
    Pair { left: "late", right: "late" }
}

export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 12000) while {
        val made = (i % 2) early
        total = total + (made { (it.left |> string_length) + (it.right |> string_length) })
        i = i + 1
    }
    total
}
"#,
    );
    // Even i: n = 0, falls through to "late"/"late" (8). Odd i: 9 + 10 = 19.
    assert_eq!(result, 6000 * 8 + 6000 * 19);
}

#[test]
fn values_returned_from_scopes_are_stored_and_read_back_after_churn() {
    let result = run_with_prelude(
        r#"
fun build: (seed: String) -> Pair = {
    seed { |s|
        val burned = 300 |> churn
        ((burned > 0) then { return Pair { left: s + s, right: s } })
        Pair { left: "no", right: "no" }
    }
}

export fun run: () -> Int32 = {
    val pair = ("al" + "pha") |> build
    val burned = 400 |> churn
    pair {
        ((it.left == "alphaalpha") then { 1 } else { 0 })
            + ((it.right == "alpha") then { 10 } else { 0 })
    }
}
"#,
    );
    assert_eq!(result, 11);
}

#[test]
fn a_scope_is_generated_inline_without_a_closure() {
    let source = format!(
        "{PRELUDE}\n{}",
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val pad = "x" + "y"
    (text, pad) { |t, p| ((t + p) |> string_length) }
}
"#
    );
    let wat = generate_wat(&source);
    assert!(
        !wat.contains("lambda_"),
        "a scope opened from values must not create a lambda function:\n{wat}"
    );
}

// ---------------------------------------------------------------------------
// A block given to a verb
// ---------------------------------------------------------------------------

fn assert_return_in_verb_block(result: Result<(), TypeError>, verb: &str) {
    match result {
        Err(TypeError::UnsupportedFeature(message)) => {
            let expected = format!(
                "`return` inside a block given to `{verb}` will leave the enclosing function, which is not implemented yet; use `return@{verb} value` to leave only the block, or produce the block's value with `then`/`else` or `match` instead"
            );
            assert_eq!(message, expected);
        }
        other => panic!("expected the verb-block return error for `{verb}`, got {other:?}"),
    }
}

#[test]
fn return_directly_in_a_map_block_is_rejected() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    val ys = xs map { return 5 }
    ys |> list_length
}
"#,
    );
    assert_return_in_verb_block(result, "map");
}

#[test]
fn return_in_a_fold_block_is_rejected() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    (xs, 0) fold { |acc, x| return acc }
}
"#,
    );
    assert_return_in_verb_block(result, "fold");
}

#[test]
fn return_nested_in_then_inside_a_filter_block_is_rejected() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    val kept = xs filter { (it > 1) then { return 0 } else { true } }
    kept |> list_length
}
"#,
    );
    assert_return_in_verb_block(result, "filter");
}

#[test]
fn return_inside_a_scope_inside_a_map_block_is_rejected() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    val ys = xs map { |x| x { |v| return 3 } }
    ys |> list_length
}
"#,
    );
    assert_return_in_verb_block(result, "map");
}

#[test]
fn return_in_a_block_given_to_a_user_defined_function_is_rejected() {
    let result = check_with_prelude(
        r#"
fun apply_one: (x: Int32, f: Int32 -> Int32) -> Int32 = {
    x |> f
}

export fun run: () -> Int32 = {
    (3) apply_one { |x| return x }
}
"#,
    );
    assert_return_in_verb_block(result, "apply_one");
}

#[test]
fn return_in_a_piped_verb_block_is_rejected() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    val ys = xs |> map { return 1 }
    ys |> list_length
}
"#,
    );
    assert_return_in_verb_block(result, "map");
}

#[test]
fn break_inside_a_verb_block_keeps_its_error() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    mut val i = 0
    (i < 3) while {
        i = i + 1
        val ys = xs map { break }
    }
    i
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::UnsupportedFeature(message)) if message == "'break' can only be used inside a while loop"),
        "{result:?}"
    );
}

#[test]
fn a_lambda_expression_inside_a_verb_block_may_return_from_itself() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    val ys = xs map { |x|
        val pick = |y: Int32| {
            (y > 1) then { return 10 }
            1
        }
        (x) pick
    }
    (ys, 0) fold { |sum, n| sum + n }
}
"#,
    );
    assert_eq!(result, 1 + 10 + 10);
}

// ---------------------------------------------------------------------------
// Rejections
// ---------------------------------------------------------------------------

#[test]
fn break_outside_a_loop_inside_a_scope_is_rejected() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    text { |t| break }
    1
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::UnsupportedFeature(message)) if message == "'break' can only be used inside a while loop"),
        "{result:?}"
    );
}

#[test]
fn a_return_type_mismatch_inside_a_scope_is_reported_against_the_function() {
    let result = check_with_prelude(
        r#"
fun answer: (text: String) -> Int32 = {
    text { |t| return t }
    0
}
"#,
    );
    match result {
        Err(TypeError::TypeMismatch { expected, found }) => {
            assert_eq!(expected, "Int32");
            assert_eq!(found, "String");
        }
        other => panic!("expected a mismatch against the function's return type: {other:?}"),
    }
}

#[test]
fn return_in_a_scope_outside_any_function_value_is_checked_against_the_function() {
    let result = check_with_prelude(
        r#"
fun answer: (text: String) -> String = {
    text { |t| return 5 }
    "x"
}
"#,
    );
    match result {
        Err(TypeError::TypeMismatch { expected, found }) => {
            assert_eq!(expected, "String");
            assert_eq!(found, "Int32");
        }
        other => panic!("expected a mismatch against the function's return type: {other:?}"),
    }
}
