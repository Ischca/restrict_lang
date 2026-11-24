//! Pins decision 15 of `docs/NAME_LIFETIME_DESIGN.md`: a program-defined enum
//! is an ordinary value. A name bound to one can be written at one place,
//! whatever the payloads, exactly like a `String`. `Option` and `Result` are
//! provided by the language and keep their payload-based Copy rule.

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
    let mut codegen = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .with_optimization_level(optimization);
    let wat = codegen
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

/// Run `run: () -> Int32` unoptimized and released and require the same result.
fn run(source: &str) -> i32 {
    let program = parse(source);
    let plain = call_run(
        &compile_program(&program, source, WasmOptimizationLevel::None),
        source,
    );
    let released = call_run(
        &compile_program(&program, source, WasmOptimizationLevel::Release),
        source,
    );
    assert_eq!(plain, released, "release build must agree\n{source}");
    plain
}

fn assert_affine_violation(source: &str, name: &str) {
    match check(source) {
        Err(TypeError::AffineViolation(found)) => assert_eq!(found, name, "{source}"),
        other => panic!("expected an affine violation of `{name}`, got {other:?}\n{source}"),
    }
}

const PRELUDE: &str = r#"
enum Mode { Fast Slow }
enum Code {
    Empty
    Value(Int32)
}
record Entry { mode: Mode, code: Int32 }
record Pair { entry: Entry, mode: Mode }

fun rank: (mode: Mode) -> Int32 = {
    mode match {
        Mode::Fast => { 1 }
        Mode::Slow => { 2 }
    }
}

fun is_fast: (mode: Mode) -> Boolean = {
    mode == () Mode::Fast
}

fun code_value: (code: Code) -> Int32 = {
    code match {
        Code::Empty => { 0 }
        Code::Value(value) => { value }
    }
}
"#;

fn with_prelude(body: &str) -> String {
    format!("{PRELUDE}\n{body}")
}

fn run_p(body: &str) -> i32 {
    run(&with_prelude(body))
}

fn assert_affine_p(body: &str, name: &str) {
    assert_affine_violation(&with_prelude(body), name);
}

// ---------------------------------------------------------------------------
// Rejections: the ordinary affine error
// ---------------------------------------------------------------------------

#[test]
fn a_payload_free_enum_val_written_at_two_places_is_rejected() {
    assert_affine_p(
        r#"
export fun run: () -> Int32 = {
    val mode = () Mode::Fast
    val a = mode rank
    val b = mode rank
    a + b
}
"#,
        "mode",
    );
}

#[test]
fn an_enum_parameter_used_twice_is_rejected() {
    assert_affine_p(
        r#"
fun twice: (mode: Mode) -> Int32 = {
    (mode rank) + (mode rank)
}
"#,
        "mode",
    );
}

#[test]
fn an_enum_with_scalar_payloads_matched_twice_is_rejected() {
    assert_affine_p(
        r#"
fun twice: (code: Code) -> Int32 = {
    val a = code match { Code::Empty => { 0 } Code::Value(v) => { v } }
    val b = code match { Code::Empty => { 0 } Code::Value(v) => { v } }
    a + b
}
"#,
        "code",
    );
}

#[test]
fn an_enum_passed_to_two_functions_is_rejected() {
    assert_affine_p(
        r#"
export fun run: () -> Int32 = {
    val mode = () Mode::Slow
    val a = mode rank
    val b = mode is_fast
    a
}
"#,
        "mode",
    );
}

#[test]
fn an_enum_stored_in_a_record_and_also_returned_is_rejected() {
    assert_affine_p(
        r#"
fun pair: (mode: Mode) -> Pair = {
    val entry = Entry { mode: mode, code: 1 }
    Pair { entry: entry, mode: mode }
}
"#,
        "mode",
    );
}

#[test]
fn an_enum_field_read_from_a_val_record_consumes_the_record() {
    assert_affine_p(
        r#"
fun read: (entry: Entry) -> Int32 = {
    val mode = entry.mode
    val again = entry.mode
    0
}
"#,
        "entry",
    );
}

#[test]
fn an_enum_field_read_then_another_non_copy_read_of_the_record_is_rejected() {
    assert_affine_p(
        r#"
fun read: (entry: Entry) -> Int32 = {
    val mode = entry.mode
    val whole = entry
    0
}
"#,
        "entry",
    );
}

#[test]
fn a_scalar_field_read_does_not_consume_a_record_but_an_enum_field_does() {
    // `entry.code` is peeked; `entry.mode` consumes `entry`, like a String field.
    let source = with_prelude(
        r#"
export fun run: () -> Int32 = {
    val entry = Entry { mode: () Mode::Slow, code: 40 }
    val code = entry.code
    val again = entry.code
    val mode = entry.mode
    code + again + (mode rank)
}
"#,
    );
    assert_eq!(run(&source), 82);
}

#[test]
fn a_lambda_expression_parameter_of_enum_type_is_written_once() {
    assert_affine_p(
        r#"
export fun run: () -> Int32 = {
    val twice: Mode -> Int32 = |mode: Mode| { (mode rank) + (mode rank) }
    () Mode::Fast twice
}
"#,
        "mode",
    );
}

// ---------------------------------------------------------------------------
// Acceptances, checked by running
// ---------------------------------------------------------------------------

#[test]
fn one_use_of_an_enum_name_runs() {
    assert_eq!(
        run_p(
            r#"
export fun run: () -> Int32 = {
    val mode = () Mode::Slow
    mode rank
}
"#
        ),
        2
    );
}

#[test]
fn a_scope_opened_from_an_enum_uses_it_several_times() {
    assert_eq!(
        run_p(
            r#"
fun probe: (mode: Mode) -> Int32 = {
    mode {
        val same = it == () Mode::Slow
        val ranked = it rank
        val by_match = it match { Mode::Fast => { 10 } Mode::Slow => { 20 } }
        (same then { 100 } else { 0 }) + ranked + by_match
    }
}

export fun run: () -> Int32 = { () Mode::Slow probe }
"#
        ),
        122
    );
}

#[test]
fn a_match_arm_name_of_enum_type_is_used_several_times() {
    let source = r#"
enum Mode { Fast Slow }
record Holder { mode: Mode }
enum Wrapper { Wrapped(Holder) }

fun rank: (mode: Mode) -> Int32 = {
    mode match { Mode::Fast => { 1 } Mode::Slow => { 2 } }
}

export fun run: () -> Int32 = {
    val wrapper = Holder { mode: () Mode::Slow } |> Wrapper::Wrapped
    wrapper match {
        Wrapper::Wrapped(holder) => {
            val a = holder.mode rank
            val b = holder.mode rank
            a * 10 + b
        }
    }
}
"#;
    assert_eq!(run(source), 22);
}

#[test]
fn an_enum_payload_name_of_enum_type_is_used_several_times() {
    let source = r#"
enum Mode { Fast Slow }
enum Boxed { Inner(Mode) }

fun rank: (mode: Mode) -> Int32 = {
    mode match { Mode::Fast => { 1 } Mode::Slow => { 2 } }
}

export fun run: () -> Int32 = {
    val boxed = () Mode::Slow |> Boxed::Inner
    boxed match {
        Boxed::Inner(mode) => { (mode rank) * 10 + (mode rank) }
    }
}
"#;
    assert_eq!(run(source), 22);
}

#[test]
fn an_enum_read_once_inside_a_while_loop_is_read_on_every_pass() {
    assert_eq!(
        run_p(
            r#"
export fun run: () -> Int32 = {
    val mode = () Mode::Slow
    mut val i = 0
    mut val total = 0
    (i < 3) while {
        total = total + (mode rank)
        i = i + 1
    }
    total
}
"#
        ),
        6
    );
}

#[test]
fn an_enum_read_once_inside_a_map_block_is_read_for_each_element() {
    assert_eq!(
        run_p(
            r#"
export fun run: () -> Int32 = {
    val mode = () Mode::Slow
    val ranks = [1, 2, 3] map { (mode rank) + it }
    (ranks, 0) fold { |sum, value| sum + value }
}
"#
        ),
        12
    );
}

#[test]
fn an_enum_name_is_gone_after_the_loop() {
    assert_affine_p(
        r#"
export fun run: () -> Int32 = {
    val mode = () Mode::Slow
    mut val i = 0
    mut val total = 0
    (i < 3) while {
        total = total + (mode rank)
        i = i + 1
    }
    total + (mode rank)
}
"#,
        "mode",
    );
}

#[test]
fn equality_of_two_enum_values_each_written_once_runs() {
    assert_eq!(
        run_p(
            r#"
export fun run: () -> Int32 = {
    val left = () Mode::Fast
    val right = () Mode::Fast
    val other = () Mode::Slow
    val same = left == right
    (same then { 1 } else { 0 }) + ((other != () Mode::Slow) then { 10 } else { 0 })
}
"#
        ),
        1
    );
}

#[test]
fn an_enum_inside_option_is_handled_through_received_names() {
    assert_eq!(
        run_p(
            r#"
fun pick: (flag: Boolean) -> Option<Mode> = {
    flag then { () Mode::Slow Option::Some } else { () Option::None }
}

export fun run: () -> Int32 = {
    val chosen = true pick
    chosen match {
        Some(mode) => { (mode rank) * 10 + (mode rank) }
        None => { 0 }
    }
}
"#
        ),
        22
    );
}

#[test]
fn an_enum_in_a_list_is_handled_through_received_names() {
    assert_eq!(
        run_p(
            r#"
export fun run: () -> Int32 = {
    val modes = [() Mode::Fast, () Mode::Slow, () Mode::Slow]
    val ranked = modes map { (it rank) + (it rank) }
    (ranked, 0) fold { |sum, value| sum + value }
}
"#
        ),
        10
    );
}

#[test]
fn option_and_result_of_scalars_are_still_copy() {
    assert_eq!(
        run_p(
            r#"
fun unwrap_or_zero: (o: Option<Int32>) -> Int32 = {
    o match {
        Some(v) => { v }
        None => { 0 }
    }
}

fun result_value: (r: Result<Int32, Int32>) -> Int32 = {
    r match {
        Ok(v) => { v }
        Err(e) => { e }
    }
}

export fun run: () -> Int32 = {
    val o: Option<Int32> = 5 Option::Some
    val r: Result<Int32, Int32> = 7 Result::Ok
    (o unwrap_or_zero) + (o unwrap_or_zero) + (r result_value) + (r result_value)
}
"#
        ),
        24
    );
}

#[test]
fn a_state_machine_in_a_mut_val_of_enum_type_runs() {
    assert_eq!(
        run_p(
            r#"
enum Phase { Start Middle Done }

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
"#
        ),
        2
    );
}
