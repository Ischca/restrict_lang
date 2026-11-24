//! Pins the name lifetime rule: a name can be used once, and a name that a
//! block receives can be used any number of times inside that block.
//!
//! Received names are the parameters of a lambda written in block form
//! (`{ ... }` with the implicit `it`, or `{ |a, b| ... }`) and the names bound
//! by the pattern of a `match` arm. Every other name (`val` bindings,
//! destructuring, function parameters, and the parameters of a lambda written
//! as an expression) stays affine when its type is not Copy.
//!
//! Payloads are String, record, List, and Option values on purpose. Scalars
//! were always exempt from the affine rule and would prove nothing here.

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

/// Declarations shared by the runtime tests.
const PRELUDE: &str = r#"
record User { name: String, email: String }
record Pair { left: String, right: String }
enum Msg { Text(String), Empty }

fun first_len: (s: String) -> Int32 = { s |> string_length }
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
// Scope opened from a value
// ---------------------------------------------------------------------------

#[test]
fn it_is_read_several_times_in_a_scope_opened_from_a_value() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    text { ((it |> string_length) * 100) + ((it + it) |> string_length) }
}
"#,
    );
    assert_eq!(result, 408);
}

#[test]
fn it_is_read_several_times_with_the_piped_spelling() {
    let same_line = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    text |> { ((it |> string_length) * 100) + ((it + it) |> string_length) }
}
"#,
    );
    let across_lines = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    text
        |> { ((it |> string_length) * 100) + ((it + it) |> string_length) }
}
"#,
    );
    assert_eq!(same_line, 408);
    assert_eq!(across_lines, 408);
}

#[test]
fn a_named_scope_binder_is_read_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    text { |t| ((t |> string_length) * 100) + ((t + t) |> string_length) }
}
"#,
    );
    assert_eq!(result, 408);
}

#[test]
fn a_received_record_is_read_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val user = User { name: "ann", email: "a@x" }
    user { ((it.name + it.email) |> string_length) + (it.name |> string_length) }
}
"#,
    );
    assert_eq!(result, 6 + 3);
}

#[test]
fn a_received_list_is_read_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val items = ["ab", "cd", "ef"]
    items { |xs| ((xs |> list_length) * 10) + ((xs map { |x| x + x }) |> list_length) }
}
"#,
    );
    assert_eq!(result, 33);
}

#[test]
fn a_received_option_is_read_several_times() {
    let result = run_with_prelude(
        r#"
fun payload_len: (opt: Option<String>) -> Int32 = {
    opt match {
        Some(s) => { s |> string_length }
        None => { 0 }
    }
}

export fun run: () -> Int32 = {
    val maybe = ("hello" + "!") Option::Some
    maybe { |m| (m |> payload_len) + (m |> payload_len) }
}
"#,
    );
    assert_eq!(result, 12);
}

// ---------------------------------------------------------------------------
// Blocks given to a verb
// ---------------------------------------------------------------------------

#[test]
fn map_block_reads_two_non_copy_fields_of_a_record_element() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val users = [User { name: "ann", email: "a@x" }, User { name: "bo", email: "b@y" }]
    val labels = users map { it.name + " <" + it.email + ">" + it.name }
    labels { ((it |> list_length) * 1000) + ((it[0]) |> string_length) }
}
"#,
    );
    // "ann <a@x>ann" is 12 characters.
    assert_eq!(result, 2012);
}

#[test]
fn map_block_reads_a_string_element_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val words = ["ab", "cde"]
    val doubled = words map { it + it + it }
    (doubled, 0) fold { |sum, w| sum + (w |> string_length) }
}
"#,
    );
    assert_eq!(result, 6 + 9);
}

#[test]
fn fold_block_reads_both_binders_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val words = ["ab", "cd", "ef"]
    val joined = (words, "") fold { |acc, w|
        ((acc |> string_length) > 100) then { acc } else { acc + w + "-" + w }
    }
    joined |> string_length
}
"#,
    );
    assert_eq!(result, 15);
}

#[test]
fn filter_block_reads_its_binder_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val words = ["a", "bbb", "cc", "dddd"]
    val long = words filter { ((it |> string_length) > 1) then { ((it + it) |> string_length) > 5 } else { false } }
    long |> list_length
}
"#,
    );
    assert_eq!(result, 2);
}

// ---------------------------------------------------------------------------
// match arm names
// ---------------------------------------------------------------------------

#[test]
fn option_payload_is_read_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val opt = ("hey" + "yo") Option::Some
    opt match {
        Some(s) => { ((s + s) |> string_length) + (s |> string_length) }
        None => { 0 }
    }
}
"#,
    );
    assert_eq!(result, 10 + 5);
}

#[test]
fn enum_payload_is_read_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val msg = ("abc" + "d") Msg::Text
    msg match {
        Msg::Text(t) => { ((t + t) |> string_length) + (t |> string_length) }
        Msg::Empty => { 0 }
    }
}
"#,
    );
    assert_eq!(result, 8 + 4);
}

#[test]
fn record_pattern_names_are_read_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val user = User { name: "ann", email: "a@x" }
    user match {
        User { name, email } => {
            ((name + name) |> string_length) + ((email + name) |> string_length) + ((email + email) |> string_length)
        }
    }
}
"#,
    );
    assert_eq!(result, 18);
}

#[test]
fn list_payload_of_an_option_is_read_several_times() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val opt = (["ab", "cd"]) Option::Some
    opt match {
        Some(items) => { ((items |> list_length) * 10) + ((items map { |x| x + x }) |> list_length) }
        None => { 0 }
    }
}
"#,
    );
    assert_eq!(result, 22);
}

#[test]
fn a_matched_record_payload_is_read_through_two_non_copy_fields() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val opt = (User { name: "ann", email: "a@x" }) Option::Some
    opt match {
        Some(user) => { ((user.name + user.email) |> string_length) + (user.email |> string_length) }
        None => { 0 }
    }
}
"#,
    );
    assert_eq!(result, 6 + 3);
}

// ---------------------------------------------------------------------------
// Where a received name may be read
// ---------------------------------------------------------------------------

#[test]
fn a_received_name_is_read_in_then_and_else() {
    let result = run_with_prelude(
        r#"
fun pick: (text: String, wide: Boolean) -> Int32 = {
    text { wide then { (it + it) |> string_length } else { (it |> string_length) + (it |> string_length) } }
}

export fun run: () -> Int32 = {
    ("ab" + "c", true) pick + (("ab" + "c", false) pick * 100)
}
"#,
    );
    assert_eq!(result, 6 + 600);
}

#[test]
fn a_received_name_is_read_in_a_nested_match() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "c"
    val opt = ("xy") Option::Some
    text {
        opt match {
            Some(s) => { ((it + s) |> string_length) + (it |> string_length) }
            None => { (it |> string_length) + (it |> string_length) }
        }
    }
}
"#,
    );
    assert_eq!(result, 5 + 3);
}

#[test]
fn a_received_name_is_read_in_the_condition_and_body_of_a_while() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "abcdef"
    text {
        mut val i = 0
        mut val total = 0
        (i < ((it |> string_length) / 2)) while {
            total = total + (it |> string_length) + ((it + it) |> string_length)
            i = i + 1
        }
        total
    }
}
"#,
    );
    // Three iterations of 6 + 12.
    assert_eq!(result, 54);
}

#[test]
fn a_received_name_is_read_inside_a_nested_plain_block() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "abcd"
    text {
        val inner = {
            val a = (it |> string_length)
            val b = ((it + it) |> string_length)
            a + b
        }
        inner + (it |> string_length)
    }
}
"#,
    );
    assert_eq!(result, 4 + 8 + 4);
}

#[test]
fn a_received_name_is_read_in_a_nested_block_of_another_scope() {
    // `it` of the outer scope is not captured here; each block reads its own.
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val outer = "ab" + "cd"
    val inner = "xyz" + "w"
    outer {
        val first = (it |> string_length) + (it |> string_length)
        val second = inner { |t| (t |> string_length) + ((t + t) |> string_length) }
        first + second
    }
}
"#,
    );
    assert_eq!(result, 8 + 12);
}

#[test]
fn two_non_copy_fields_of_one_received_record_are_passed_on() {
    let result = run_with_prelude(
        r#"
fun both: (a: String, b: String) -> Int32 = { ((a + b) |> string_length) }

export fun run: () -> Int32 = {
    val user = User { name: "ann", email: "a@x" }
    user { |u| (u.name, u.email) both }
}
"#,
    );
    assert_eq!(result, 6);
}

// ---------------------------------------------------------------------------
// Storing, returning, and passing a received name
// ---------------------------------------------------------------------------

#[test]
fn a_received_value_is_returned_from_its_block() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val kept = text { it }
    val items = ["x", "yz"]
    val same = items { |xs| xs }
    (kept |> string_length) + (same |> list_length)
}
"#,
    );
    assert_eq!(result, 4 + 2);
}

#[test]
fn a_received_value_is_passed_to_two_different_functions() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    text { |t| (t |> first_len) + ((t |> shout) |> string_length) + (t |> first_len) }
}
"#,
    );
    assert_eq!(result, 4 + 5 + 4);
}

#[test]
fn a_received_value_stored_twice_survives_compaction() {
    let result = run_with_prelude(
        r#"
fun build: (seed: String) -> Pair = {
    seed {
        val pair = Pair { left: it, right: it }
        val burned = 300 |> churn
        pair
    }
}

export fun run: () -> Int32 = {
    val pair = ("al" + "pha") |> build
    val burned = 300 |> churn
    pair {
        ((it.left == "alpha") then { 1 } else { 0 })
            + ((it.right == "alpha") then { 10 } else { 0 })
            + ((it.left |> string_length) * 100)
    }
}
"#,
    );
    assert_eq!(result, 1 + 10 + 500);
}

#[test]
fn a_received_value_stored_in_two_list_elements_survives_compaction() {
    let result = run_with_prelude(
        r#"
fun build: (seed: String) -> List<String> = {
    seed {
        val twice = [it, it]
        val burned = 300 |> churn
        twice
    }
}

export fun run: () -> Int32 = {
    val twice = ("be" + "ta") |> build
    val burned = 300 |> churn
    twice {
        ((it[0] == "beta") then { 1 } else { 0 })
            + ((it[1] == "beta") then { 10 } else { 0 })
            + ((it |> list_length) * 100)
    }
}
"#,
    );
    assert_eq!(result, 1 + 10 + 200);
}

#[test]
fn a_matched_value_stored_twice_survives_loop_churn() {
    let result = run_with_prelude(
        r#"
fun make: (n: Int32) -> Option<Pair> = {
    mut val i = 0
    mut val last = ("seed" + "!") Option::Some
    (i < n) while {
        val next = ("s" + "tep") Option::Some
        last = next
        i = i + 1
    }
    last match {
        Some(s) => { (Pair { left: s, right: s }) Option::Some }
        None => { () Option::None }
    }
}

export fun run: () -> Int32 = {
    val made = 50 |> make
    val burned = 400 |> churn
    made match {
        Some(pair) => {
            ((pair.left == "step") then { 1 } else { 0 }) + ((pair.right == "step") then { 10 } else { 0 })
        }
        None => { 0 }
    }
}
"#,
    );
    assert_eq!(result, 11);
}

#[test]
fn a_map_binder_stored_twice_survives_churn_between_elements() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val words = ["ab", "cd", "ef"]
    val pairs = words map { val burned = 100 |> churn
        Pair { left: it, right: it } }
    val burned = 300 |> churn
    (pairs, 0) fold { |sum, p|
        sum + ((p.left == p.right) then { 1 } else { 0 })
    }
}
"#,
    );
    assert_eq!(result, 3);
}

// ---------------------------------------------------------------------------
// Names that stay affine
// ---------------------------------------------------------------------------

fn assert_affine_violation(result: Result<(), TypeError>, name: &str) {
    match result {
        Err(TypeError::AffineViolation(found)) => assert_eq!(found, name),
        other => panic!("expected an affine violation of `{name}`, got {other:?}"),
    }
}

#[test]
fn a_lambda_expression_parameter_is_used_once() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val twice = |x: String| x + x
    val joined = ("ab") twice
    joined |> string_length
}
"#,
    );
    assert_affine_violation(result, "x");
}

#[test]
fn a_lambda_expression_passed_to_a_verb_uses_its_parameter_once() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val words = ["ab", "cd"]
    val doubled = (words, |x| x + x) map
    doubled |> list_length
}
"#,
    );
    assert_affine_violation(result, "x");
}

#[test]
fn a_function_parameter_is_used_once() {
    let result = check_with_prelude(
        r#"
fun twice: (s: String) -> String = { s + s }

export fun run: () -> Int32 = {
    ("ab") twice |> string_length
}
"#,
    );
    assert_affine_violation(result, "s");
}

#[test]
fn a_val_binding_is_used_once() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    (text + text) |> string_length
}
"#,
    );
    assert_affine_violation(result, "text");
}

#[test]
fn a_name_from_val_destructuring_is_used_once() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val user = User { name: "ann", email: "a@x" }
    val User { name, email } = user
    ((name + name) |> string_length) + (email |> string_length)
}
"#,
    );
    assert_affine_violation(result, "name");
}

#[test]
fn a_received_name_is_immutable() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    text {
        it = "other"
        it |> string_length
    }
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::ImmutableReassignment(name)) if name == "it"),
        "expected an immutable reassignment error for `it`, got {result:?}"
    );
}

#[test]
fn a_matched_name_is_immutable() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val opt = ("ab") Option::Some
    opt match {
        Some(s) => {
            s = "other"
            s |> string_length
        }
        None => { 0 }
    }
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::ImmutableReassignment(name)) if name == "s"),
        "expected an immutable reassignment error for `s`, got {result:?}"
    );
}

#[test]
fn the_value_a_scope_is_opened_from_is_used_once() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val n = text { it |> string_length }
    val again = text
    n + (again |> string_length)
}
"#,
    );
    assert_affine_violation(result, "text");
}

#[test]
fn a_received_name_does_not_outlive_its_block() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    val n = text { |t| t |> string_length }
    t |> string_length
}
"#,
    );
    assert!(
        matches!(&result, Err(TypeError::UndefinedVariable(name)) if name == "t"),
        "expected `t` to be undefined after its block, got {result:?}"
    );
}
