//! Pins decision 14 of `docs/NAME_LIFETIME_DESIGN.md`: a `mut val` whose type
//! is not Copy moves when it is read. It cannot be read again until it is
//! assigned. `acc = (acc, x) list_append` stays valid, because the read is
//! followed by an assignment.
//!
//! The state is tracked per path of execution. A branch, a `match` arm, a loop
//! pass, `break`, `continue`, `return` and `return@label` each leave the state
//! they have at that point. A `mut val` of a Copy type (a scalar, `Unit`, and
//! an `Option`, `Result` or `Array` of Copy contents) is read any number of
//! times, as before.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{
    parse_program, TypeChecker, TypeError, WasmCodeGen, WasmOptimizationLevel, WasmTargetProfile,
};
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

fn compile_program(
    program: &restrict_lang::Program,
    source: &str,
    optimization: WasmOptimizationLevel,
) -> Vec<u8> {
    let mut checker = TypeChecker::new();
    checker
        .check_program(program)
        .unwrap_or_else(|err| panic!("type check failed: {err}\n{source}"));
    let checked_ir = build_checked_ir(program, &checker).expect("checked IR should build");
    let wat = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .with_optimization_level(optimization)
        .generate_checked(program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}\n{source}"));
    let wasm = wat::parse_str(&wat).unwrap_or_else(|err| panic!("WAT parse failed: {err}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| panic!("invalid Wasm: {err}\n{wat}"));
    wasm
}

fn call_run(wasm: &[u8], source: &str) -> i32 {
    let engine = Engine::default();
    let module = Module::new(&engine, wasm).expect("module loads");
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .expect("module instantiates");
    let run = instance
        .get_typed_func::<(), i32>(&store, "run")
        .expect("export `run`");
    run.call(&mut store, ())
        .unwrap_or_else(|err| panic!("run trapped: {err}\n{source}"))
}

/// Run `run: () -> Int32`, unoptimized and released, and require the same
/// result from both.
fn run(body: &str) -> i32 {
    let source = with_prelude(body);
    let program = parse(&source);
    let plain = compile_program(&program, &source, WasmOptimizationLevel::None);
    let plain = call_run(&plain, &source);
    let released = compile_program(&program, &source, WasmOptimizationLevel::Release);
    let released = call_run(&released, &source);
    assert_eq!(plain, released, "release build must agree\n{source}");
    plain
}

const PRELUDE: &str = r#"
record P { name: String, n: Int32 }
enum Phase { Start Middle Done }

fun pair: (a: List<Int32>, b: List<Int32>) -> Int32 = {
    (a |> list_length) + (b |> list_length)
}

fun with_len: (xs: List<Int32>, n: Int32) -> Int32 = {
    (xs |> list_length) + n
}

fun consume_p: (p: P) -> Int32 = {
    p.n
}

fun contains: (items: List<Int32>, x: Int32) -> Boolean = {
    mut val i = 0
    mut val found = false
    ((i < items.length) && (found |> not)) while {
        (items[i] == x) then { found = true }
        i = i + 1
    }
    found
}
"#;

fn with_prelude(body: &str) -> String {
    format!("{PRELUDE}\n{body}")
}

/// The failure, the source text its location covers, and the trimmed source
/// line it starts on.
fn rejected(body: &str) -> (TypeError, String, String) {
    let source = with_prelude(body);
    let program = parse(&source);
    let mut checker = TypeChecker::new();
    let error = checker
        .check_program(&program)
        .expect_err("the program must be rejected");
    let span = checker.error_span().expect("the error has a location");
    let (start, end) = span.offsets(&source).expect("the span fits the source");
    let line_start = source[..start].rfind('\n').map_or(0, |at| at + 1);
    let line_end = source[start..]
        .find('\n')
        .map_or(source.len(), |at| start + at);
    (
        error,
        source[start..end].to_string(),
        source[line_start..line_end].trim().to_string(),
    )
}

fn assert_moved(body: &str, name: &str, next_pass: bool, covers: &str, line: &str) {
    let (error, text, line_text) = rejected(body);
    match &error {
        TypeError::MovedMutVal {
            name: found,
            next_pass: found_next_pass,
        } => {
            assert_eq!(found, name, "{error}");
            assert_eq!(*found_next_pass, next_pass, "{error}");
        }
        other => panic!("expected a moved read of `{name}`, got {other:?}"),
    }
    assert_eq!(text, covers, "the location covers the offending read");
    assert_eq!(line_text, line, "the location is on the offending line");
    let message = error.to_string();
    assert!(
        message.contains(&format!("Binding {name} is a `mut val`")),
        "{message}"
    );
    assert!(message.contains("reading it moves the value"), "{message}");
    assert!(
        message.contains(&format!("`{name} = ...`"))
            && message.contains(&format!("`{name} {{ ... }}`")),
        "the message shows both fixes: {message}"
    );
    if next_pass {
        assert!(
            message.contains("happens again on the next pass of the loop"),
            "{message}"
        );
    } else {
        assert!(
            message.contains("was read (moved) at an earlier place")
                && message.contains("must be assigned before it is read again"),
            "{message}"
        );
    }
}

// ---------------------------------------------------------------------------
// Rejections
// ---------------------------------------------------------------------------

#[test]
fn two_straight_line_reads_are_rejected_at_the_second() {
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val a = xs |> list_length
    val b = xs |> list_length
    a + b
}
"#,
        "xs",
        false,
        "xs",
        "val b = xs |> list_length",
    );
}

#[test]
fn two_direct_uses_in_one_operation_are_two_reads() {
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    (xs, xs) pair
}
"#,
        "xs",
        false,
        "xs",
        "(xs, xs) pair",
    );
    // The location is the second one: its column is past the first.
    let source = with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    (xs, xs) pair
}
"#,
    );
    let program = parse(&source);
    let mut checker = TypeChecker::new();
    assert!(checker.check_program(&program).is_err());
    let (start, _) = checker
        .error_span()
        .and_then(|span| span.offsets(&source))
        .expect("the error has a location");
    assert_eq!(start, source.rfind("xs) pair").expect("second use"));
}

#[test]
fn a_read_in_a_loop_condition_without_an_assignment_is_rejected_on_the_next_pass() {
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    mut val i = 0
    ((xs |> list_length) > i) while {
        i = i + 1
    }
    i
}
"#,
        "xs",
        true,
        "xs",
        "((xs |> list_length) > i) while {",
    );
}

#[test]
fn a_read_in_a_loop_body_without_an_assignment_is_rejected_on_the_next_pass() {
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    mut val i = 0
    mut val total = 0
    (i < 3) while {
        total = total + (xs |> list_length)
        i = i + 1
    }
    total
}
"#,
        "xs",
        true,
        "xs",
        "total = total + (xs |> list_length)",
    );
}

#[test]
fn a_read_after_a_loop_whose_last_pass_did_not_assign_is_rejected() {
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val xs = [1]
    mut val i = 0
    (i < 3) while {
        xs = [i]
        i = i + 1
        val n = xs |> list_length
    }
    xs |> list_length
}
"#,
        "xs",
        false,
        "xs",
        "xs |> list_length",
    );
}

#[test]
fn a_read_in_a_branch_and_after_it_is_rejected_at_the_read_after() {
    assert_moved(
        r#"
export fun run: (flag: Boolean) -> Int32 = {
    mut val xs = [1, 2, 3]
    flag then {
        val n = xs |> list_length
    }
    xs |> list_length
}
"#,
        "xs",
        false,
        "xs",
        "xs |> list_length",
    );
}

#[test]
fn a_match_on_a_mut_val_twice_is_rejected() {
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val phase = () Phase::Start
    val a = phase match {
        Phase::Start => { 1 }
        Phase::Middle => { 2 }
        Phase::Done => { 3 }
    }
    val b = phase match {
        Phase::Start => { 1 }
        Phase::Middle => { 2 }
        Phase::Done => { 3 }
    }
    a + b
}
"#,
        "phase",
        false,
        "phase",
        "val b = phase match {",
    );
}

#[test]
fn a_function_value_in_a_mut_val_called_twice_is_rejected() {
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val add_one = |x: Int32| x + 1
    val a = (1) add_one
    val b = (2) add_one
    a + b
}
"#,
        "add_one",
        false,
        "(2) add_one",
        "val b = (2) add_one",
    );
}

#[test]
fn an_option_of_a_string_in_a_mut_val_read_twice_is_rejected() {
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val maybe: Option<String> = ("a" + "b") Option::Some
    val a = maybe match { Some(s) => { s.length } None => { 0 } }
    val b = maybe match { Some(s) => { s.length } None => { 0 } }
    a + b
}
"#,
        "maybe",
        false,
        "maybe",
        "val b = maybe match { Some(s) => { s.length } None => { 0 } }",
    );
}

#[test]
fn an_array_of_strings_in_a_mut_val_read_twice_is_rejected() {
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val cells: Array<String, 2> = ["a" + "b", "c" + "d"]
    val a = (cells, 0) array_get
    val b = (cells, 1) array_get
    a.length + b.length
}
"#,
        "cells",
        false,
        "cells",
        "val b = (cells, 1) array_get",
    );
}

#[test]
fn a_non_copy_field_read_uses_the_record_and_a_copy_field_read_does_not() {
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val p = P { name: "a" + "b", n: 4 }
    val a = p.name
    val b = p |> consume_p
    a.length + b
}
"#,
        "p",
        false,
        "p",
        "val b = p |> consume_p",
    );
    // A Copy field is read without using the record, as for a `val`.
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val p = P { name: "a" + "b", n: 4 }
    val a = p.n
    val b = p.n
    val c = p |> consume_p
    a + b + c
}
"#);
    assert_eq!(value, 12);
    // A fact is read without using the record either, until the record is used.
    let (error, _, _) = rejected(
        r#"
export fun run: () -> Int32 = {
    mut val p = P { name: "a" + "b", n: 4 }
    val c = p |> consume_p
    p.name.length + c
}
"#,
    );
    assert!(matches!(error, TypeError::MovedMutVal { .. }), "{error:?}");
}

#[test]
fn the_variables_some_and_none_get_the_moved_read_message() {
    for name in ["some", "none"] {
        let body = format!(
            r#"
export fun run: () -> Int32 = {{
    mut val {name} = [1, 2, 3]
    val a = {name} |> list_length
    val b = {name} |> list_length
    a + b
}}
"#
        );
        let (error, _, _) = rejected(&body);
        let message = error.to_string();
        assert!(
            matches!(&error, TypeError::MovedMutVal { name: found, .. } if found == name),
            "{error:?}"
        );
        assert!(
            !message.contains("not an Option constructor"),
            "the constructor message must not replace the moved read: {message}"
        );
        assert!(
            message.contains(&format!("Binding {name} is a `mut val`")),
            "{message}"
        );
    }
}

#[test]
fn a_direct_state_machine_that_compares_and_matches_the_state_is_rejected() {
    // The condition reads `phase` and the body reads it again in the same pass.
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val phase = () Phase::Start
    mut val steps = 0
    (phase != () Phase::Done) while {
        phase = phase match {
            Phase::Start => { () Phase::Middle }
            Phase::Middle => { () Phase::Done }
            Phase::Done => { () Phase::Done }
        }
        steps = steps + 1
    }
    steps
}
"#,
        "phase",
        false,
        "phase",
        "phase = phase match {",
    );
}

#[test]
fn a_labelled_return_from_a_match_arm_leaves_the_moves_it_has() {
    // The arm reads `xs` and leaves the match with `return@match`, so `xs` is
    // moved after the match.
    assert_moved(
        r#"
export fun run: (flag: Boolean) -> Int32 = {
    mut val xs = [1, 2, 3]
    val r = flag match {
        true => { return@match (xs |> list_length) }
        false => { 0 }
    }
    r + (xs |> list_length)
}
"#,
        "xs",
        false,
        "xs",
        "r + (xs |> list_length)",
    );
}

#[test]
fn a_labelled_return_from_a_scope_leaves_the_moves_it_has() {
    assert_moved(
        r#"
export fun run: (flag: Boolean) -> Int32 = {
    mut val xs = [1, 2, 3]
    val r = 7 body@{
        flag then { return@body (xs |> list_length) }
        it
    }
    r + (xs |> list_length)
}
"#,
        "xs",
        false,
        "xs",
        "r + (xs |> list_length)",
    );
}

#[test]
fn a_function_value_that_reads_a_mut_val_moves_it_where_it_is_created() {
    // The checker reads a captured name where the lambda expression is
    // written, and a lambda expression is a function value that may run many
    // times.
    assert_moved(
        r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val f = |y: Int32| y + (xs |> list_length)
    val a = (1) f
    val n = xs |> list_length
    a + n
}
"#,
        "xs",
        false,
        "xs",
        "val n = xs |> list_length",
    );
}

#[test]
fn a_block_given_to_a_repeating_verb_still_cannot_read_a_non_scalar_mut_val() {
    let message = check(&with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val ys = [1, 2] map { it + (xs |> list_length) }
    ys |> list_length
}
"#,
    ))
    .expect_err("the block would see the value of block creation")
    .to_string();
    assert!(message.contains("mutable List<Int32>"), "{message}");
    assert!(
        message.contains("bind the value to an immutable `val` before the block"),
        "{message}"
    );
}

// ---------------------------------------------------------------------------
// Acceptances, run by value
// ---------------------------------------------------------------------------

#[test]
fn an_accumulator_that_is_read_and_assigned_each_pass_is_accepted() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val acc: List<Int32> = []
    mut val text = ""
    mut val i = 0
    (i < 5) while {
        acc = (acc, i * 10) list_append
        text = text + "ab"
        i = i + 1
    }
    acc.length * 100 + text.length
}
"#);
    assert_eq!(value, 5 * 100 + 10);
}

#[test]
fn a_read_then_an_assignment_then_a_read_is_accepted() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val a = xs |> list_length
    xs = [9, 9]
    val b = xs |> list_length
    xs = [7]
    a * 100 + b * 10 + (xs |> list_length)
}
"#);
    assert_eq!(value, 321);
}

#[test]
fn a_read_in_one_branch_and_an_assignment_in_both_is_accepted() {
    for (flag, expected) in [("true", 3 * 10 + 2), ("false", 5)] {
        let value = run(&format!(
            r#"
export fun run: () -> Int32 = {{
    mut val xs = [1, 2, 3]
    val flag = {flag}
    mut val seen = 0
    flag then {{
        seen = xs |> list_length
        xs = [8, 8]
    }} else {{
        xs = [4, 4, 4, 4, 4]
    }}
    seen * 10 + (xs |> list_length)
}}
"#
        ));
        assert_eq!(value, expected, "flag {flag}");
    }
}

#[test]
fn a_branch_that_reads_and_then_returns_does_not_move_the_name_for_the_other_path() {
    for (flag, expected) in [("true", 3), ("false", 30)] {
        let value = run(&format!(
            r#"
fun pick: (flag: Boolean) -> Int32 = {{
    mut val xs = [1, 2, 3]
    flag then {{ return (xs |> list_length) }}
    (xs |> list_length) * 10
}}

export fun run: () -> Int32 = {{
    {flag} pick
}}
"#
        ));
        assert_eq!(value, expected, "flag {flag}");
    }
}

#[test]
fn a_branch_that_reads_and_then_breaks_does_not_move_the_name_for_the_rest_of_the_pass() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [1]
    mut val i = 0
    mut val seen = 0
    (i < 6) while {
        i = i + 1
        (i == 4) then {
            seen = xs |> list_length
            break
        }
        xs = (xs, i) list_append
    }
    seen * 10 + i
}
"#);
    assert_eq!(value, 4 * 10 + 4);
}

#[test]
fn a_branch_that_reads_and_then_continues_does_not_move_the_name_for_the_rest_of_the_pass() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [0]
    mut val i = 0
    mut val seen = 0
    (i < 5) while {
        i = i + 1
        xs = [i]
        (i % 2 == 0) then {
            seen = seen + (xs |> list_length)
            continue
        }
        val n = xs |> list_length
        seen = seen + n * 10
    }
    seen
}
"#);
    // Three odd passes add 10 each; two even passes add 1 each.
    assert_eq!(value, 3 * 10 + 2);
}

#[test]
fn a_match_arm_that_returns_does_not_move_the_name_for_the_others() {
    let value = run(r#"
fun pick: (n: Int32) -> Int32 = {
    mut val xs = [1, 2, 3]
    val r = n match {
        0 => { return (xs |> list_length) }
        _ => { 1 }
    }
    r + (xs |> list_length)
}

export fun run: () -> Int32 = {
    (0 pick) * 100 + (5 pick)
}
"#);
    assert_eq!(value, 3 * 100 + 4);
}

#[test]
fn array_set_in_a_loop_with_one_read_per_pass_is_accepted() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val arr: Array<String, 3> = ["a" + "a", "b" + "b", "c" + "c"]
    mut val i = 0
    (i < 6) while {
        arr = (arr, i % 3, "n" + (i |> display)) array_set
        i = i + 1
    }
    arr { |cells|
        ((cells, 0) array_get).length + ((cells, 1) array_get).length + ((cells, 2) array_get).length
    }
}
"#);
    assert_eq!(value, 6);
}

#[test]
fn a_fact_is_read_beside_the_use_of_a_mut_val_in_one_operation() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [10, 20, 30]
    xs[xs.length - 1]
}
"#);
    assert_eq!(value, 30);
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [10, 20, 30]
    (xs, xs.length) with_len
}
"#);
    assert_eq!(value, 6);
}

#[test]
fn a_length_is_read_many_times_without_using_a_mut_val() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [10, 20, 30]
    mut val text = "abcd"
    mut val i = 0
    mut val total = 0
    (i < xs.length) while {
        total = total + xs.length + text.length
        i = i + 1
    }
    total + xs.length
}
"#);
    assert_eq!(value, 3 * (3 + 4) + 3);
}

#[test]
fn a_scope_opened_from_a_mut_val_reads_it_many_times() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [10, 20, 30]
    xs { |items|
        items[0] + items[1] + items[2] + (items |> list_length)
    }
}
"#);
    assert_eq!(value, 63);
}

#[test]
fn a_scope_in_a_loop_can_assign_the_name_it_was_opened_from() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [1]
    mut val i = 0
    mut val total = 0
    (i < 4) while {
        xs { |items|
            total = total + items[0]
            xs = (items, i) list_append
        }
        i = i + 1
    }
    total * 10 + xs.length
}
"#);
    assert_eq!(value, 4 * 10 + 5);
}

#[test]
fn a_look_then_update_loop_written_with_a_scope_is_accepted() {
    let value = run(r#"
export fun run: () -> Int32 = {
    val input = [1, 2, 1, 3, 2, 1]
    mut val seen: List<Int32> = []
    mut val i = 0
    (i < input.length) while {
        val x = input[i]
        seen = seen { |s|
            ((s, x) contains) then { s } else { (s, x) list_append }
        }
        i = i + 1
    }
    seen.length
}
"#);
    assert_eq!(value, 3);
}

#[test]
fn a_look_then_update_loop_written_with_fold_is_accepted() {
    let value = run(r#"
export fun run: () -> Int32 = {
    val input = [1, 2, 1, 3, 2, 1]
    val empty: List<Int32> = []
    val seen = (input, empty) fold { |acc, x|
        ((acc, x) contains) then { acc } else { (acc, x) list_append }
    }
    seen.length
}
"#);
    assert_eq!(value, 3);
}

#[test]
fn a_mut_val_of_a_copy_type_is_read_many_times() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val n = 5
    mut val maybe = (7) Option::Some
    mut val cells: Array<Int32, 3> = [1, 2, 3]
    val a = n + n + n
    val b = (maybe match { Some(v) => { v } None => { 0 } }) + (maybe match { Some(v) => { v } None => { 0 } })
    val c = (cells, 0) array_get + (cells, 1) array_get + (cells, 2) array_get
    mut val i = 0
    mut val total = 0
    (i < 3) while {
        total = total + n + (cells, i) array_get
        i = i + 1
    }
    a * 10000 + b * 100 + c + total
}
"#);
    assert_eq!(value, 15 * 10000 + 14 * 100 + 6 + (15 + 6));
}

#[test]
fn an_enum_state_machine_that_decides_inside_a_scope_runs() {
    // The state is read at one place per pass: the scope opened from it.
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val phase = () Phase::Start
    mut val steps = 0
    (true) while {
        phase = phase { |p|
            (p == () Phase::Done) then { break }
            p match {
                Phase::Start => { () Phase::Middle }
                Phase::Middle => { () Phase::Done }
                Phase::Done => { () Phase::Done }
            }
        }
        steps = steps + 1
    }
    steps
}
"#);
    assert_eq!(value, 2);
}

#[test]
fn an_enum_state_machine_that_keeps_a_flag_for_its_condition_runs() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val phase = () Phase::Start
    mut val steps = 0
    mut val running = true
    (running) while {
        phase = phase { |p|
            running = p != () Phase::Done
            p match {
                Phase::Start => { () Phase::Middle }
                Phase::Middle => { () Phase::Done }
                Phase::Done => { () Phase::Done }
            }
        }
        steps = steps + 1
    }
    steps
}
"#);
    // The flag is computed from the state before each step, so the pass that
    // finds `Done` is counted too.
    assert_eq!(value, 3);
}

#[test]
fn a_labelled_return_that_does_not_read_leaves_the_name_unmoved() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val r = true match {
        true => { return@match 5 }
        false => { xs |> list_length }
    }
    xs = [1]
    r + (xs |> list_length)
}
"#);
    assert_eq!(value, 6);
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val r = 7 body@{
        true then { return@body 0 }
        val n = xs |> list_length
        n + it
    }
    xs = [1, 2]
    r + (xs |> list_length)
}
"#);
    assert_eq!(value, 2);
}

#[test]
fn an_assignment_inside_a_scope_makes_the_name_readable_after_it() {
    let value = run(r#"
export fun run: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val a = xs |> list_length
    7 {
        xs = [4, 5]
    }
    a * 10 + (xs |> list_length)
}
"#);
    assert_eq!(value, 32);
}
