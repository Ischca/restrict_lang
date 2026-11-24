//! Pins decision 17 of `docs/NAME_LIFETIME_DESIGN.md`: a scalar fact of a value
//! can be read without using the name. `text.length` is the spelling, and it is
//! offered by `String`, `List<T>` and `Array<T, N>`.
//!
//! A fact is read like a scalar field of a record already is: the name is not
//! consumed and the read is not a place where the name is written. The value
//! is the one the existing length function reports (`string_length` counts
//! UTF-8 bytes, `list_length` and `array_length` count elements), and code
//! generation emits that function.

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
    arena_bytes: Option<u32>,
    optimization: WasmOptimizationLevel,
) -> (Vec<u8>, String) {
    let mut checker = TypeChecker::new();
    checker
        .check_program(program)
        .unwrap_or_else(|err| panic!("type check failed: {err}\n{source}"));
    let checked_ir = build_checked_ir(program, &checker).expect("checked IR should build");
    let mut codegen = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .with_optimization_level(optimization);
    if let Some(bytes) = arena_bytes {
        codegen = codegen
            .with_arena_size_bytes(bytes)
            .expect("arena size is valid");
    }
    let wat = codegen
        .generate_checked(program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}\n{source}"));
    let wasm = wat::parse_str(&wat).unwrap_or_else(|err| panic!("WAT parse failed: {err}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| panic!("invalid Wasm: {err}\n{wat}"));
    (wasm, wat)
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
    // Calling twice shows that a run leaves the arena as it found it.
    let first = run
        .call(&mut store, ())
        .unwrap_or_else(|err| panic!("run trapped: {err}\n{source}"));
    let second = run
        .call(&mut store, ())
        .unwrap_or_else(|err| panic!("second run trapped: {err}\n{source}"));
    assert_eq!(first, second, "a second run must give the same result");
    first
}

/// Run `run: () -> Int32` with the default arena (4096 bytes), unoptimized and
/// released, and require the same result from both.
fn run(source: &str) -> i32 {
    run_in(source, None)
}

fn run_arena(source: &str, bytes: u32) -> i32 {
    run_in(source, Some(bytes))
}

fn run_in(source: &str, arena_bytes: Option<u32>) -> i32 {
    let program = parse(source);
    let (plain, _) = compile_program(&program, source, arena_bytes, WasmOptimizationLevel::None);
    let plain = call_run(&plain, source);
    let (released, _) = compile_program(
        &program,
        source,
        arena_bytes,
        WasmOptimizationLevel::Release,
    );
    let released = call_run(&released, source);
    assert_eq!(plain, released, "release build must agree\n{source}");
    plain
}

fn wat_of(source: &str) -> String {
    compile_program(&parse(source), source, None, WasmOptimizationLevel::None).1
}

fn error_message(result: Result<(), TypeError>) -> String {
    match result {
        Err(err) => err.to_string(),
        Ok(()) => panic!("expected a type error"),
    }
}

fn assert_affine_violation(result: Result<(), TypeError>, name: &str) {
    match result {
        Err(TypeError::AffineViolation(found)) => assert_eq!(found, name),
        other => panic!("expected an affine violation of `{name}`, got {other:?}"),
    }
}

const PRELUDE: &str = r#"
record User { name: String, email: String }
record Team { lead: User, size: Int32 }
record Weird { length: Int32, other: Int32 }
record Titled { length: String }

fun make_text: (n: Int32) -> String = {
    (n == 0) then { "" } else { "abc" + "de" }
}

fun make_list: (n: Int32) -> List<Int32> = {
    [0..n] map { it }
}
"#;

fn with_prelude(body: &str) -> String {
    format!("{PRELUDE}\n{body}")
}

fn run_p(body: &str) -> i32 {
    run(&with_prelude(body))
}

fn check_p(body: &str) -> Result<(), TypeError> {
    check(&with_prelude(body))
}

// ---------------------------------------------------------------------------
// The value agrees with the existing length function
// ---------------------------------------------------------------------------

#[test]
fn string_length_fact_agrees_with_string_length() {
    for (literal, expected) in [
        (r#""""#, 0),
        (r#""hello""#, 5),
        // `string_length` counts UTF-8 bytes, like `string_byte_length`.
        (r#""é""#, 2),
        (r#""日本""#, 6),
        (r#""a日b""#, 5),
    ] {
        let fact = run_p(&format!(
            "export fun run: () -> Int32 = {{ val s = {literal}\n s.length }}"
        ));
        let call = run_p(&format!(
            "export fun run: () -> Int32 = {{ val s = {literal}\n s |> string_length }}"
        ));
        let bytes = run_p(&format!(
            "export fun run: () -> Int32 = {{ val s = {literal}\n s |> string_byte_length }}"
        ));
        assert_eq!(fact, expected, "length of {literal}");
        assert_eq!(fact, call, "agrees with string_length for {literal}");
        assert_eq!(fact, bytes, "agrees with string_byte_length for {literal}");
    }
}

#[test]
fn list_length_fact_agrees_with_list_length() {
    let cases = [
        ("val xs: List<Int32> = []", 0),
        ("val xs = [10, 20, 30]", 3),
        (r#"val xs = ["a" + "b", "c" + "d"]"#, 2),
        ("val xs = [true, false, true, true]", 4),
        ("val xs = [1.5, 2.5]", 2),
        ("val xs = [[1, 2], [3]]", 2),
        ("val xs = [0..7] map { it }", 7),
    ];
    for (setup, expected) in cases {
        let fact = run_p(&format!(
            "export fun run: () -> Int32 = {{ {setup}\n xs.length }}"
        ));
        let call = run_p(&format!(
            "export fun run: () -> Int32 = {{ {setup}\n xs |> list_length }}"
        ));
        assert_eq!(fact, expected, "{setup}");
        assert_eq!(fact, call, "agrees with list_length for {setup}");
    }
}

#[test]
fn array_length_fact_agrees_with_array_length() {
    let fact = run_p(
        r#"
export fun run: () -> Int32 = {
    val arr: Array<Int32, 3> = [10, 20, 30]
    arr.length
}
"#,
    );
    let call = run_p(
        r#"
export fun run: () -> Int32 = {
    val arr: Array<Int32, 3> = [10, 20, 30]
    arr |> array_length
}
"#,
    );
    assert_eq!(fact, 3);
    assert_eq!(fact, call);

    let strings = run_p(
        r#"
export fun run: () -> Int32 = {
    val arr: Array<String, 2> = ["ab" + "c", "de" + "fg"]
    arr.length
}
"#,
    );
    assert_eq!(strings, 2);
}

#[test]
fn the_fact_emits_the_existing_runtime_function() {
    let wat = wat_of(
        r#"
export fun run: () -> Int32 = {
    val s = "abc" + "d"
    val xs = [1, 2, 3]
    s.length + xs.length
}
"#,
    );
    assert!(wat.contains("call $string_length"), "{wat}");
    assert!(wat.contains("call $list_length"), "{wat}");
    // Exactly one definition of each: no second implementation.
    assert_eq!(wat.matches("(func $string_length").count(), 1);
    assert_eq!(wat.matches("(func $list_length").count(), 1);
}

// ---------------------------------------------------------------------------
// Reading a fact does not use the name
// ---------------------------------------------------------------------------

#[test]
fn a_val_is_read_by_fact_and_then_used_once() {
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val n = text.length
    n + (text |> string_length)
}
"#,
    );
    assert_eq!(result, 10);
}

#[test]
fn a_parameter_is_read_by_fact_and_then_used_once() {
    let result = run_p(
        r#"
fun twice: (text: String) -> Int32 = {
    val n = text.length
    n + (text |> string_length)
}

export fun run: () -> Int32 = { ("abc" + "d") twice }
"#,
    );
    assert_eq!(result, 8);
}

#[test]
fn a_lambda_expression_parameter_is_read_by_fact_and_then_used_once() {
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val measure: String -> Int32 = |text: String| {
        val n = text.length
        n + (text |> string_length)
    }
    ("abc" + "d") measure
}
"#,
    );
    assert_eq!(result, 8);
}

#[test]
fn a_received_name_is_read_by_fact() {
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val words = ["ab" + "c", "d" + "e"]
    words map { it.length } |> list_length
}
"#,
    );
    assert_eq!(result, 2);
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val words = ["ab" + "c", "d" + "e"]
    (words, 0) fold { |sum, word| sum + word.length + (word |> string_length) }
}
"#,
    );
    assert_eq!(result, 10);
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    text { |t| t.length + t.length + (t |> string_length) }
}
"#,
    );
    assert_eq!(result, 15);
}

#[test]
fn a_mut_val_is_read_by_fact_and_used() {
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    mut val text = "abc" + "de"
    val before = text.length
    text = text + "fg"
    before + text.length + (text |> string_length)
}
"#,
    );
    assert_eq!(result, 5 + 7 + 7);
}

#[test]
fn several_fact_reads_do_not_use_the_name() {
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val a = text.length
    val b = text.length
    val c = text.length * 2
    a + b + c + (text |> string_length)
}
"#,
    );
    assert_eq!(result, 5 + 5 + 10 + 5);
}

#[test]
fn a_fact_is_read_after_the_name_is_used_in_the_same_expression_only_before() {
    // Reads on both sides of a use order, in one expression, evaluated left to
    // right: the read is before the use.
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3, 4]
    xs.length + (xs |> list_length)
}
"#,
    );
    assert_eq!(result, 8);
}

#[test]
fn the_fact_before_a_loop_and_the_name_once_inside_it() {
    // The shape of `list_any`: the length is taken first, the contents are
    // indexed at the one place that writes `items`.
    let source = r#"
fun any_over: (items: List<Int32>, limit: Int32) -> Boolean = {
    val len = items.length
    mut val i = 0
    mut val found = false
    (i < len) && (found |> not) while {
        val item = items[i]
        (item > limit) then { found = true } else { i = i + 1 }
    }
    found
}

fun count_over: (items: List<Int32>, limit: Int32) -> Int32 = {
    val len = items.length
    mut val i = 0
    mut val count = 0
    (i < len) while {
        val item = items[i]
        (item > limit) then { count = count + 1 }
        i = i + 1
    }
    count
}

export fun run: () -> Int32 = {
    val a = ([1, 5, 9], 4) any_over
    val b = ([1, 2, 3], 4) any_over
    val empty: List<Int32> = []
    val c = (empty, 0) any_over
    val d = ([1, 5, 9, 12, 3], 4) count_over
    (a then { 1 } else { 0 }) + (b then { 10 } else { 0 }) + (c then { 100 } else { 0 }) + (d * 1000)
}
"#;
    assert_eq!(run_p(source), 1 + 3000);
}

#[test]
fn a_generic_list_any_runs_for_each_specialization() {
    let source = r#"
fun any_of: <T>(items: List<T>, pred: T -> Boolean) -> Boolean = {
    val len = items.length
    mut val i = 0
    mut val found = false
    (i < len) && (found |> not) while {
        val item = items[i]
        (item |> pred) then { found = true } else { i = i + 1 }
    }
    found
}

fun last_of: <T>(items: List<T>) -> Int32 = {
    val n = items.length
    n - 1
}

export fun run: () -> Int32 = {
    val ints = (([1, 5, 9], |x: Int32| x > 8) any_of) then { 1 } else { 0 }
    val strs = ((["a" + "b", "cd" + "e"], |s: String| s == "cde") any_of) then { 10 } else { 0 }
    val none = (([1, 2], |x: Int32| x > 8) any_of) then { 100 } else { 0 }
    val l1 = [1, 2, 3, 4] last_of
    val l2 = ["x" + "y"] last_of
    ints + strs + none + (l1 * 1000) + (l2 * 10000)
}
"#;
    assert_eq!(run_p(source), 1 + 10 + 3000);
}

#[test]
fn check_the_length_then_use_the_contents() {
    // Both branches use `text` once each.
    let source = r#"
fun describe: (text: String) -> String = {
    (text.length > 8) then { "long: " + text } else { text }
}

export fun run: () -> Int32 = {
    val a = ("short") describe
    val b = ("a considerably longer text" + "!") describe
    (a |> string_length) * 1000 + (b |> string_length)
}
"#;
    assert_eq!(run_p(source), 5 * 1000 + (6 + 27));
}

#[test]
fn a_fact_is_read_in_a_loop_that_reclaims_storage() {
    // The name is written once inside the loop; the length is read before and
    // inside it. A small arena makes reclamation happen often.
    let source = r#"
export fun run: () -> Int32 = {
    val text = "stable-" + "text"
    val len = text.length
    mut val i = 0
    mut val total = 0
    (i < 2000) while {
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        total = total + text.length + (garbage |> string_length) - 28
        i = i + 1
    }
    total + len
}
"#;
    assert_eq!(run_arena(&with_prelude(source), 1024), 2000 * 11 + 11);
}

#[test]
fn a_fact_is_read_inside_a_block_a_lambda_and_a_match_arm() {
    // The name is read by fact inside a block given to a verb (run on every
    // element), inside a lambda, and inside a match arm, and is then used once.
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val shifted = [1, 2, 3] map { it + text.length }
    (shifted |> list_length) * 100 + (text |> string_length)
}
"#,
    );
    assert_eq!(result, 305);
    let result = run_p(
        r#"
fun pick: (xs: List<Int32>) -> Int32 = {
    val below = |i: Int32| i < xs.length
    ((3) below) then { xs |> list_length } else { 0 }
}

export fun run: () -> Int32 = { [1, 2, 3, 4] pick }
"#,
    );
    assert_eq!(result, 4);
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val o: Option<Int32> = 3 Option::Some
    val n = o match {
        Some(n) => { n + text.length }
        None => { 0 }
    }
    n + (text |> string_length)
}
"#,
    );
    assert_eq!(result, 13);
}

#[test]
fn a_mutable_non_scalar_is_still_not_read_inside_a_repeated_block() {
    // A fact read is not an exception to the rule for a `mut val` read inside a
    // block given to a verb: the block would see the value of block creation.
    let message = error_message(check_p(
        r#"
export fun run: () -> Int32 = {
    mut val text = "abc" + "de"
    val shifted = [1, 2, 3] map { it + text.length }
    shifted |> list_length
}
"#,
    ));
    assert!(message.contains("mutable String"), "{message}");
}

#[test]
fn a_fact_read_does_not_make_a_loop_allocate() {
    // A loop whose condition reads `xs.length` allocates nothing, so it needs
    // no scope checkpoint; the explicit call is not known to be scalar and
    // keeps the checkpoint it always had.
    let with_fact = wat_of(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    mut val i = 0
    (i < xs.length) while { i = i + 1 }
    i
}
"#,
    );
    let with_call = wat_of(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    mut val i = 0
    (i < (xs |> list_length)) while { i = i + 1 }
    i
}
"#,
    );
    let checkpoints = |wat: &str| wat.matches(";; Scope lifetime checkpoint").count();
    assert!(
        checkpoints(&with_fact) < checkpoints(&with_call),
        "fact: {}, call: {}",
        checkpoints(&with_fact),
        checkpoints(&with_call)
    );
}

// ---------------------------------------------------------------------------
// Through record fields
// ---------------------------------------------------------------------------

#[test]
fn a_field_fact_does_not_consume_the_record_or_the_field() {
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val user = User { name: "an" + "nie", email: "a@" + "x.io" }
    val n = user.name.length
    val m = user.name.length
    n + m + (user.email |> string_length)
}
"#,
    );
    assert_eq!(result, 5 + 5 + 6);
    // After the facts, the whole record is used once.
    let result = run_p(
        r#"
fun email_of: (user: User) -> String = { user.email }

export fun run: () -> Int32 = {
    val user = User { name: "an" + "nie", email: "a@" + "x.io" }
    val n = user.name.length
    val m = user.name.length
    n + m + ((user |> email_of) |> string_length)
}
"#,
    );
    assert_eq!(result, 5 + 5 + 6);
}

#[test]
fn a_nested_record_field_fact_does_not_consume_anything() {
    let result = run_p(
        r#"
export fun run: () -> Int32 = {
    val team = Team { lead: User { name: "an" + "nie", email: "a@" + "x.io" }, size: 3 }
    val a = team.lead.name.length
    val b = team.lead.email.length
    val c = team.lead.name.length
    a + b + c + (team.lead.name |> string_length)
}
"#,
    );
    assert_eq!(result, 5 + 6 + 5 + 5);
}

#[test]
fn a_fact_of_a_parameter_record_field_is_read_before_the_record_is_used() {
    let result = run_p(
        r#"
fun summary: (user: User) -> Int32 = {
    val n = user.name.length
    n + (user.email |> string_length)
}

export fun run: () -> Int32 = {
    User { name: "an" + "nie", email: "a@" + "x.io" } summary
}
"#,
    );
    assert_eq!(result, 11);
}

#[test]
fn a_field_fact_after_the_record_was_used_is_an_error() {
    assert_affine_violation(
        check_p(
            r#"
fun email_of: (user: User) -> String = { user.email }

export fun run: () -> Int32 = {
    val user = User { name: "an" + "nie", email: "a@" + "x.io" }
    val moved = user |> email_of
    user.name.length
}
"#,
        ),
        "user",
    );
}

// ---------------------------------------------------------------------------
// On expressions that are not name paths
// ---------------------------------------------------------------------------

#[test]
fn a_fact_of_an_expression_is_read_from_the_temporary() {
    assert_eq!(
        run_p(r#"export fun run: () -> Int32 = { ("ab" + "cde").length }"#),
        5
    );
    assert_eq!(
        run_p(r#"export fun run: () -> Int32 = { (3 make_text).length }"#),
        5
    );
    assert_eq!(
        run_p(r#"export fun run: () -> Int32 = { (0 make_text).length }"#),
        0
    );
    assert_eq!(
        run_p(r#"export fun run: () -> Int32 = { [1, 2, 3].length }"#),
        3
    );
    assert_eq!(
        run_p(r#"export fun run: () -> Int32 = { (4 make_list).length }"#),
        4
    );
    assert_eq!(
        run_p(
            r#"export fun run: () -> Int32 = { (("abc" + "de") |> bang).length }
fun bang: (s: String) -> String = { s + "!" }"#
        ),
        6
    );
}

#[test]
fn an_expression_fact_consumes_its_temporary_name() {
    // `(text).length` on a name inside parentheses is still a name path, but
    // `(text |> id).length` evaluates `text` once, which is its use.
    assert_affine_violation(
        check_p(
            r#"
fun same: (s: String) -> String = { s }

export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val n = (text |> same).length
    n + text.length
}
"#,
        ),
        "text",
    );
}

// ---------------------------------------------------------------------------
// Records keep their own `length` field
// ---------------------------------------------------------------------------

#[test]
fn a_record_field_named_length_is_unchanged() {
    assert_eq!(
        run_p(
            r#"
export fun run: () -> Int32 = {
    val w = Weird { length: 7, other: 5 }
    w.length + w.other
}
"#
        ),
        12
    );
    // A non-scalar `length` field is an ordinary field: reading it consumes the
    // record, as before.
    assert_eq!(
        run_p(
            r#"
export fun run: () -> Int32 = {
    val t = Titled { length: "abc" + "de" }
    t.length |> string_length
}
"#
        ),
        5
    );
    assert_affine_violation(
        check_p(
            r#"
export fun run: () -> Int32 = {
    val t = Titled { length: "abc" + "de" }
    val a = t.length
    val b = t.length
    0
}
"#,
        ),
        "t",
    );
    // A fact of that field's value is a fact of a String.
    assert_eq!(
        run_p(
            r#"
export fun run: () -> Int32 = {
    val t = Titled { length: "abc" + "de" }
    t.length.length
}
"#
        ),
        5
    );
}

#[test]
fn length_is_still_a_name() {
    // A function, a local and a field can all be called `length`.
    assert_eq!(
        run_p(
            r#"
fun length: (x: Int32) -> Int32 = { x + 1 }

fun with_local: (xs: List<Int32>) -> Int32 = {
    val length = 10
    length + xs.length
}

export fun run: () -> Int32 = {
    val a = (5) length
    val b = [1, 2, 3] with_local
    a + b
}
"#
        ),
        6 + 13
    );
}

#[test]
fn a_program_that_defines_the_runtime_functions_still_gets_the_runtime_length() {
    let result = run_p(
        r#"
fun list_length: (xs: List<Int32>) -> Int32 = { 100 }
fun string_length: (s: String) -> Int32 = { 200 }

export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    val s = "ab" + "c"
    val a = xs.length
    val b = s.length
    val c = xs |> list_length
    val d = s |> string_length
    a + b * 10 + c * 100 + d * 1000
}
"#,
    );
    assert_eq!(result, 3 + 30 + 10000 + 200000);
}

// ---------------------------------------------------------------------------
// Rejections
// ---------------------------------------------------------------------------

#[test]
fn a_fact_on_a_type_without_it_names_the_type_and_the_types_that_have_it() {
    for (setup, shown) in [
        ("val x = 5", "Int32"),
        ("val x = true", "Boolean"),
        ("val x: Option<Int32> = 5 Option::Some", "Option<Int32>"),
    ] {
        let message = error_message(check_p(&format!(
            "export fun run: () -> Int32 = {{ {setup}\n x.length }}"
        )));
        assert!(
            message.contains(&format!("`{shown}` has no fact `length`")),
            "{message}"
        );
        assert!(
            message.contains("`length` is a fact of String, List<T> and Array<T, N>"),
            "{message}"
        );
        assert!(!message.contains("expected record"), "{message}");
    }
}

#[test]
fn a_fact_on_a_function_value_is_rejected() {
    let message = error_message(check_p(
        r#"
fun inc: (x: Int32) -> Int32 = { x + 1 }

export fun run: () -> Int32 = {
    val f: Int32 -> Int32 = |x: Int32| x + 1
    f.length
}
"#,
    ));
    assert!(message.contains("has no fact `length`"), "{message}");
    assert!(
        message.contains("Int32 -> Int32") || message.contains("(Int32)"),
        "{message}"
    );
}

#[test]
fn a_fact_on_a_record_without_the_field_is_rejected() {
    let message = error_message(check_p(
        r#"
export fun run: () -> Int32 = {
    val user = User { name: "a", email: "b" }
    user.length
}
"#,
    ));
    assert!(
        message.contains("`User` has no field or fact `length`"),
        "{message}"
    );
    assert!(
        message.contains("`length` is a fact of String, List<T> and Array<T, N>"),
        "{message}"
    );
}

#[test]
fn the_fact_after_the_name_was_consumed_is_the_ordinary_error() {
    assert_affine_violation(
        check_p(
            r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val n = text |> string_length
    n + text.length
}
"#,
        ),
        "text",
    );
    assert_affine_violation(
        check_p(
            r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    val ys = xs
    xs.length
}
"#,
        ),
        "xs",
    );
}

#[test]
fn the_name_still_has_one_place_after_a_fact() {
    assert_affine_violation(
        check_p(
            r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val n = text.length
    (text |> string_length) + (text |> string_length) + n
}
"#,
        ),
        "text",
    );
}

#[test]
fn a_fact_cannot_be_assigned() {
    // `name.length = 3` is not an assignment form of the language: the
    // statement is rejected before type checking, so a fact is never a place.
    let source = with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val text = "abc" + "de"
    text.length = 3
    0
}
"#,
    );
    match parse_program(&source) {
        Err(_) => {}
        Ok((remaining, _)) => assert!(
            !remaining.trim().is_empty(),
            "assigning a fact must not parse"
        ),
    }
}

#[test]
fn a_misspelled_fact_says_which_facts_exist() {
    for (setup, shown) in [
        (r#"val x = "abc" + "d""#, "String"),
        ("val x = [1, 2]", "List<Int32>"),
        ("val x: Array<Int32, 2> = [1, 2]", "Array<Int32, 2>"),
    ] {
        let message = error_message(check_p(&format!(
            "export fun run: () -> Int32 = {{ {setup}\n x.lenght }}"
        )));
        assert!(
            message.contains(&format!("`{shown}` has no fact `lenght`")),
            "{message}"
        );
        assert!(message.contains("is `length`"), "{message}");
        assert!(!message.contains("expected record"), "{message}");
    }
}

#[test]
fn a_fact_on_a_type_parameter_is_rejected() {
    let message = error_message(check_p(
        r#"
fun bad: <T>(x: T) -> Int32 = { x.length }

export fun run: () -> Int32 = { 1 }
"#,
    ));
    assert!(message.contains("has no fact `length`"), "{message}");
}

#[test]
fn a_fact_result_is_an_int32_and_has_no_fields() {
    let message = error_message(check_p(
        r#"
export fun run: () -> Int32 = {
    val text = "abc"
    text.length.length
}
"#,
    ));
    assert!(
        message.contains("`Int32` has no fact `length`"),
        "{message}"
    );
    // The result is an Int32 and not a String.
    let message = error_message(check_p(
        r#"
export fun run: () -> String = {
    val text = "abc"
    text.length
}
"#,
    ));
    assert!(
        message.contains("Int32") && message.contains("String"),
        "{message}"
    );
}

// ---------------------------------------------------------------------------
// Expressions, adjacency and pipes
// ---------------------------------------------------------------------------

#[test]
fn a_fact_takes_part_in_expressions_like_any_int32() {
    let source = r#"
export fun run: () -> Int32 = {
    val xs = [10, 20, 30]
    xs { |xs|
        val a = "abc" + "de"
        val b = "xy"
        val last = xs[xs.length - 1]
        val mid = (xs.length > 2) then { 100 } else { 0 }
        mut val i = 0
        mut val acc = 0
        (i < xs.length) while {
            acc = acc + xs[i]
            i = i + 1
        }
        last + mid + acc + a.length + b.length
    }
}
"#;
    assert_eq!(run_p(source), 30 + 100 + 60 + 5 + 2);
}

#[test]
fn a_fact_sums_with_a_fact() {
    let source = r#"
export fun run: () -> Int32 = {
    val a = "abc" + "de"
    val b = [1, 2, 3]
    a.length + b.length
}
"#;
    assert_eq!(run_p(source), 8);
}

#[test]
fn a_fact_feeds_a_pipe() {
    let source = r#"
fun double: (n: Int32) -> Int32 = { n * 2 }

export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    xs.length |> double
}
"#;
    assert_eq!(run_p(source), 6);
    let source = r#"
fun double: (n: Int32) -> Int32 = { n * 2 }

export fun run: () -> Int32 = {
    val text = "abc" + "de"
    (text.length |> double) + (text |> string_length)
}
"#;
    assert_eq!(run_p(source), 15);
}

#[test]
fn a_space_before_a_bracket_is_not_an_index_after_a_fact() {
    // `xs.length` followed by `[0]` on the next token is an index of the
    // Int32, which is a type error, exactly as `n [0]`/`n[0]` is for any other
    // Int32; the point is that the fact does not swallow the bracket.
    let message = error_message(check_p(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    xs.length[0]
}
"#,
    ));
    assert!(!message.is_empty());
}

// ---------------------------------------------------------------------------
// Parser, precedence, formatter
// ---------------------------------------------------------------------------

fn expr_of(source: &str) -> restrict_lang::Expr {
    let program = parse(&format!("fun f: () -> Int32 = {{ {source} }}"));
    match &program.declarations[0] {
        restrict_lang::TopDecl::Function(func) => {
            match (&func.body.expr, func.body.statements.last()) {
                (Some(expr), _) => (**expr).clone(),
                (None, Some(restrict_lang::Stmt::Expr(expr))) => (**expr).clone(),
                _ => panic!("no expression in body"),
            }
        }
        other => panic!("not a function: {other:?}"),
    }
}

fn shape(expr: &restrict_lang::Expr) -> String {
    use restrict_lang::ExprKind;
    match &expr.kind {
        ExprKind::Ident(name) => name.clone(),
        ExprKind::IntLit(n) => n.to_string(),
        ExprKind::FieldAccess(inner, field) => format!("{}.{field}", shape(inner)),
        ExprKind::Binary(binary) => format!(
            "({} {:?} {})",
            shape(&binary.left),
            binary.op,
            shape(&binary.right)
        ),
        ExprKind::Call(call) => format!(
            "call({}; {})",
            shape(&call.function),
            call.args
                .iter()
                .map(|a| shape(a))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => format!("{other:?}"),
    }
}

#[test]
fn a_fact_binds_tighter_than_arithmetic() {
    assert_eq!(shape(&expr_of("xs.length - 1")), "(xs.length Sub 1)");
    assert_eq!(
        shape(&expr_of("a.length + b.length")),
        "(a.length Add b.length)"
    );
    assert_eq!(
        shape(&expr_of("a.length * b.length + 1")),
        "((a.length Mul b.length) Add 1)"
    );
}

#[test]
fn an_index_may_contain_a_fact() {
    let shown = shape(&expr_of("xs[xs.length - 1]"));
    assert!(shown.contains("xs.length"), "{shown}");
    assert!(shown.contains("Sub"), "{shown}");
}

#[test]
fn a_fact_chains_with_fields_and_indexes() {
    assert_eq!(shape(&expr_of("user.name.length")), "user.name.length");
    let shown = shape(&expr_of("people[i].name.length"));
    assert!(shown.ends_with(".name.length"), "{shown}");
}

fn format_source(source: &str) -> String {
    restrict_lang::formatter::format_source(source)
        .unwrap_or_else(|err| panic!("format failed: {err}\n{source}"))
}

#[test]
fn the_formatter_prints_a_fact_back_unchanged() {
    let source = r#"fun describe: (text: String, xs: List<Int32>) -> Int32 = {
    val n = text.length
    val last = xs[xs.length - 1]
    val total = a.length + b.length
    (text.length > 80) then { xs.length |> double } else { n + last + total }
}
"#;
    let formatted = format_source(source);
    for needle in [
        "val n = text.length",
        "val last = xs[xs.length - 1]",
        "a.length + b.length",
        "(text.length > 80)",
        "xs.length |> double",
    ] {
        assert!(
            formatted.contains(needle),
            "missing `{needle}` in\n{formatted}"
        );
    }
    assert_eq!(
        format_source(&formatted),
        formatted,
        "formatting is idempotent"
    );
}

// ---------------------------------------------------------------------------
// A fact read beside the use of the same name in one operation
//
// A name is used when the operation that receives it runs, and an operation
// runs after all of its operands have been evaluated. An operand that is
// directly a name, or a field path rooted in one, is used by the application;
// a fact read anywhere inside an operand of that application is before the
// use. An operand that is a complete nested application uses its own names
// when it runs, which is before the outer application runs.
// ---------------------------------------------------------------------------

const OPERAND_HELPERS: &str = r#"
record Tagged { tags: List<Int32>, label: String }
record Boxed { body: String, size: Int32 }

fun keep: (xs: List<Int32>) -> List<Int32> = { xs }
fun with_len: (xs: List<Int32>, n: Int32) -> Int32 = { n + (xs |> list_length) }
fun len_first: (n: Int32, xs: List<Int32>) -> Int32 = { n + (xs |> list_length) }
fun n_of: (s: String, n: Int32) -> Int32 = { n + (s |> string_length) }
fun n_of_rev: (n: Int32, s: String) -> Int32 = { n + (s |> string_length) }
fun same: (a: String, b: String) -> Int32 = { (a |> string_length) + (b |> string_length) }
"#;

fn run_o(body: &str) -> i32 {
    run_p(&format!("{OPERAND_HELPERS}\n{body}"))
}

fn check_o(body: &str) -> Result<(), TypeError> {
    check_p(&format!("{OPERAND_HELPERS}\n{body}"))
}

#[test]
fn the_last_element_is_taken_from_a_val() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val items = [10, 20, 30]
    items[items.length - 1]
}
"#,
    );
    assert_eq!(result, 30);
}

#[test]
fn the_last_element_is_taken_from_a_parameter() {
    let result = run_o(
        r#"
fun last_of: (items: List<Int32>) -> Int32 = { items[items.length - 1] }

export fun run: () -> Int32 = { [10, 20, 30, 40] last_of }
"#,
    );
    assert_eq!(result, 40);
}

#[test]
fn the_last_element_is_taken_from_a_received_name() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val xs = [10, 20, 30]
    xs { |items| items[items.length - 1] }
}
"#,
    );
    assert_eq!(result, 30);
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val xs = [10, 20, 30]
    xs { it[it.length - 1] }
}
"#,
    );
    assert_eq!(result, 30);
}

#[test]
fn the_last_element_is_taken_from_a_mut_val() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    mut val items = [10, 20, 30]
    items[items.length - 1]
}
"#,
    );
    assert_eq!(result, 30);
}

#[test]
fn the_last_element_is_taken_from_an_array() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val items: Array<Int32, 3> = [10, 20, 30]
    items[items.length - 1]
}
"#,
    );
    assert_eq!(result, 30);
}

#[test]
fn the_last_element_is_taken_through_a_record_field_path() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val user = Tagged { tags: [10, 20, 30], label: "a" + "b" }
    user.tags[user.tags.length - 1]
}
"#,
    );
    assert_eq!(result, 30);
}

#[test]
fn a_fact_beside_the_name_is_valid_wherever_it_is_written_in_a_call() {
    let before = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    (text.length, text) n_of_rev
}
"#,
    );
    let after = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    (text, text.length) n_of
}
"#,
    );
    assert_eq!(before, 10);
    assert_eq!(after, 10);
    // The fact may also sit inside arithmetic in an operand.
    let nested = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    (text, text.length * 2 + 1) n_of
}
"#,
    );
    assert_eq!(nested, 16);
}

#[test]
fn a_fact_beside_the_name_is_valid_in_a_call_of_a_parameter() {
    let result = run_o(
        r#"
fun measure: (text: String) -> Int32 = { (text, text.length) n_of }

export fun run: () -> Int32 = { ("abc" + "d") measure }
"#,
    );
    assert_eq!(result, 8);
}

#[test]
fn a_fact_beside_a_function_value_call_is_valid() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val f: (String, Int32) -> Int32 = |s: String, n: Int32| { n + (s |> string_length) }
    val text = "abc" + "de"
    (text, text.length) f
}
"#,
    );
    assert_eq!(result, 10);
}

#[test]
fn a_fact_beside_a_scope_opened_from_values_is_valid() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    (text, text.length) { |s, n| n + (s |> string_length) }
}
"#,
    );
    assert_eq!(result, 10);
}

#[test]
fn a_fact_beside_the_name_in_a_binary_operator_is_valid() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "c"
    val joined = text + (text.length |> make_text)
    joined |> string_length
}
"#,
    );
    // `text.length` is 3, and `3 make_text` is the five-letter text.
    assert_eq!(result, 3 + 5);
}

#[test]
fn facts_alone_in_one_operation_do_not_use_the_name() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val n = text.length + text.length
    n + (text |> string_length)
}
"#,
    );
    assert_eq!(result, 15);
}

#[test]
fn a_fact_beside_the_name_in_a_record_literal_is_valid() {
    let after = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val boxed = Boxed { body: text, size: text.length }
    boxed.size + (boxed.body |> string_length)
}
"#,
    );
    let before = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val boxed = Boxed { size: text.length, body: text }
    boxed.size + (boxed.body |> string_length)
}
"#,
    );
    assert_eq!(after, 10);
    assert_eq!(before, 10);
}

#[test]
fn a_fact_beside_the_name_in_a_list_literal_is_valid() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val items = [10, 20, 30]
    val both = [items, [items.length]]
    both |> list_length
}
"#,
    );
    assert_eq!(result, 2);
}

#[test]
fn a_fact_beside_the_name_in_an_array_literal_is_valid() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val items = [10, 20, 30]
    val both: Array<List<Int32>, 2> = [items, [items.length]]
    both.length
}
"#,
    );
    assert_eq!(result, 2);
}

#[test]
fn a_fact_in_a_then_condition_is_before_the_use_in_a_branch() {
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    (text.length > 3) then { text |> string_length } else { 0 }
}
"#,
    );
    assert_eq!(result, 5);
}

#[test]
fn a_fact_in_the_left_operand_of_and_is_before_the_use_in_the_right_one() {
    // `&&` short-circuits, and its operands are applications that run on
    // their own, left to right.
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    ((text.length > 0) && (text == "abcde")) then { 1 } else { 0 }
}
"#,
    );
    assert_eq!(result, 1);
}

#[test]
fn a_fact_in_the_right_operand_of_and_is_after_the_use_in_the_left_one() {
    assert_affine_violation(
        check_o(
            r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    ((text == "abcde") && (text.length > 0)) then { 1 } else { 0 }
}
"#,
        ),
        "text",
    );
}

#[test]
fn a_fact_beside_a_nested_application_that_uses_the_name_is_an_error() {
    // The nested pipe runs, and uses `items`, before the call runs, and the
    // fact is read after it.
    assert_affine_violation(
        check_o(
            r#"
export fun run: () -> Int32 = {
    val items = [10, 20, 30]
    (items |> keep, items.length) with_len
}
"#,
        ),
        "items",
    );
    assert_affine_violation(
        check_o(
            r#"
export fun run: () -> Int32 = {
    val items = [10, 20, 30]
    ((items) keep)[items.length - 1]
}
"#,
        ),
        "items",
    );
}

#[test]
fn a_fact_before_a_nested_application_that_uses_the_name_is_valid() {
    // The fact is read before the nested pipe runs, left to right.
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val items = [10, 20, 30]
    (items.length, items |> keep) len_first
}
"#,
    );
    assert_eq!(result, 6);
}

#[test]
fn a_direct_use_and_a_nested_use_of_one_name_are_two_uses() {
    assert_affine_violation(
        check_o(
            r#"
export fun run: () -> Int32 = {
    val items = [10, 20, 30]
    (items, items |> keep) same_list
}

fun same_list: (a: List<Int32>, b: List<Int32>) -> Int32 = { 0 }
"#,
        ),
        "items",
    );
}

#[test]
fn two_direct_uses_of_one_name_in_one_application_are_two_uses() {
    assert_affine_violation(
        check_o(
            r#"
export fun run: () -> Int32 = {
    val s = "abc" + "de"
    (s, s) same
}
"#,
        ),
        "s",
    );
    assert_affine_violation(
        check_o(
            r#"
export fun run: () -> Int32 = {
    val s = "abc" + "de"
    val joined = s + s
    joined |> string_length
}
"#,
        ),
        "s",
    );
    assert_affine_violation(
        check_o(
            r#"
export fun run: () -> Int32 = {
    val user = Boxed { body: "abc" + "de", size: 3 }
    (user.body, user.body) same
}
"#,
        ),
        "user",
    );
}

#[test]
fn a_fact_after_the_name_was_used_in_an_earlier_statement_is_an_error() {
    assert_affine_violation(
        check_o(
            r#"
export fun run: () -> Int32 = {
    val items = [10, 20, 30]
    val moved = items |> keep
    items[items.length - 1]
}
"#,
        ),
        "items",
    );
    assert_affine_violation(
        check_o(
            r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val first = (text, 0) n_of
    (text, text.length) n_of
}
"#,
        ),
        "text",
    );
}

#[test]
fn the_name_is_used_after_a_call_that_read_a_fact_beside_it() {
    assert_affine_violation(
        check_o(
            r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    val n = (text, text.length) n_of
    n + text.length
}
"#,
        ),
        "text",
    );
}

#[test]
fn a_name_that_is_written_once_inside_a_loop_may_have_a_fact_beside_it() {
    // The repeated-region rule is unchanged: the name is written at one place
    // inside the loop, read on every pass by the same call.
    let result = run_o(
        r#"
export fun run: () -> Int32 = {
    val text = "abc" + "de"
    mut val i = 0
    mut val total = 0
    (i < 3) while {
        total = total + ((text, text.length) n_of)
        i = i + 1
    }
    total
}
"#,
    );
    assert_eq!(result, 30);
}

#[test]
fn an_error_for_two_direct_uses_points_at_the_second_use() {
    let source = format!(
        "{}\n{}",
        with_prelude(OPERAND_HELPERS),
        "export fun run: () -> Int32 = {\n    val s = \"abc\" + \"de\"\n    (s, s) same\n}\n"
    );
    let program = parse(&source);
    let mut checker = TypeChecker::new();
    let result = checker.check_program(&program);
    assert_affine_violation(result, "s");
    let span = checker.error_span().expect("the error has a location");
    let second = source.rfind("s) same").expect("second use");
    let (start, _) = span.offsets(&source).expect("the span fits the source");
    assert_eq!(start, second, "the second use of `s`");
}
