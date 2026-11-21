//! Pins from the outside (by running the Wasm) that code generation answers
//! "what type is this expression" from the type checker's recorded type for
//! the node, and that the code emitted for a node leaves that type on the
//! stack.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{parse_program, TypeChecker, WasmCodeGen, WasmTargetProfile};
use wasmi::{Engine, Instance, Linker, Module, Store};

fn compile(source: &str) -> (String, Vec<u8>) {
    let (remaining, program) =
        parse_program(source).unwrap_or_else(|err| panic!("parse failed: {err:?}\n{source}"));
    assert!(remaining.trim().is_empty(), "unparsed: {remaining:?}");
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
    (wat, wasm)
}

fn instantiate(wasm: &[u8]) -> (Store<()>, Instance) {
    let engine = Engine::default();
    let module = Module::new(&engine, wasm).expect("module loads");
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .expect("module instantiates");
    (store, instance)
}

fn call_i64(source: &str, name: &str, args: &[i32]) -> i64 {
    let (_, wasm) = compile(source);
    let (mut store, instance) = instantiate(&wasm);
    match args {
        [] => instance
            .get_typed_func::<(), i64>(&store, name)
            .expect("export")
            .call(&mut store, ())
            .expect("call"),
        [a] => instance
            .get_typed_func::<(i32,), i64>(&store, name)
            .expect("export")
            .call(&mut store, (*a,))
            .expect("call"),
        _ => panic!("unsupported arity"),
    }
}

fn call_i32(source: &str, name: &str) -> i32 {
    let (_, wasm) = compile(source);
    let (mut store, instance) = instantiate(&wasm);
    instance
        .get_typed_func::<(), i32>(&store, name)
        .expect("export")
        .call(&mut store, ())
        .expect("call")
}

#[test]
fn int64_then_else_with_bare_literal_branches() {
    let source = r#"
export fun run: (n: Int32) -> Int64 = {
    val picked: Int64 = (n > 0) then { 1 } else { 2 }
    picked + 4000000000
}
"#;
    assert_eq!(call_i64(source, "run", &[1]), 4_000_000_001);
    assert_eq!(call_i64(source, "run", &[0]), 4_000_000_002);
}

#[test]
fn int64_match_with_bare_literal_branches() {
    let source = r#"
export fun run: (n: Int32) -> Int64 = {
    val picked: Int64 = n match {
        0 => { 10 }
        _ => { 20 }
    }
    picked + 4000000000
}
"#;
    assert_eq!(call_i64(source, "run", &[0]), 4_000_000_010);
    assert_eq!(call_i64(source, "run", &[5]), 4_000_000_020);
}

#[test]
fn int64_literal_flows_through_a_block_result() {
    let source = r#"
export fun run: () -> Int64 = {
    val value: Int64 = {
        val unused = 3
        7
    }
    val negated: Int64 = -9
    value + negated + 4000000000
}
"#;
    assert_eq!(call_i64(source, "run", &[]), 4_000_000_000 + 7 - 9);
}

#[test]
fn list_literal_where_array_is_expected_is_read_and_updated() {
    let source = r#"
export fun run: () -> Int32 = {
    mut val items: Array<Int32, 3> = [10, 20, 30]
    items = (items, 1, 99) array_set
    (items, 1) array_get
}
"#;
    assert_eq!(call_i32(source, "run"), 99);
}

#[test]
fn empty_list_and_none_lambda_parameters_get_their_own_specializations() {
    let source = r#"
fun choose_first: <T>(value: T, fallback: T) -> T = {
    value
}

export fun run: () -> Int32 = {
    val fallback_codes: List<Int32> = [1, 2]
    val codes: List<Int32> = [] |> (|empty| (empty, fallback_codes) choose_first)
    val fallback_owner: Option<Int32> = (7) Option::Some
    val owner: Option<Int32> = () Option::None |> (|empty| (empty, fallback_owner) choose_first)
    val owner_value = owner match {
        Some(value) => { value }
        None => { 5 }
    }
    (codes) list_length + owner_value
}
"#;
    let (wat, wasm) = compile(source);
    assert!(
        wat.contains("(func $choose_first__List_Int32")
            && wat.contains("(func $choose_first__Option_Int32"),
        "list and option arguments must not share the Int32 specialization:\n{wat}"
    );
    let (mut store, instance) = instantiate(&wasm);
    let result = instance
        .get_typed_func::<(), i32>(&store, "run")
        .expect("export")
        .call(&mut store, ())
        .expect("call");
    assert_eq!(result, 5);
}

// The two programs below produced invalid Wasm while code generation
// re-inferred types from the syntax: it judged the bare literals to be Int32
// although the type checker had settled on Int64.

#[test]
fn int64_match_used_as_an_operand_keeps_its_checked_width() {
    let source = r#"
export fun run: () -> Int64 = {
    mut val total: Int64 = 0
    mut val i: Int64 = 0
    (i < 10) while {
        total = total + (i match {
            3 => { (total > 1) then { 1000 } else { 2000 } }
            _ => { 1 }
        })
        i = i + 1
    }
    total + 4000000000
}
"#;
    assert_eq!(call_i64(source, "run", &[]), 4_000_000_000 + 9 + 1000);
}

#[test]
fn fold_accumulator_takes_the_checked_width_of_its_literal_seed() {
    let source = r#"
export fun run: () -> Int64 = {
    val base: Int64 = 4000000000
    val xs: List<Int64> = [1, 2, 3]
    val shifted = (xs, |x| x + base) map
    val kept = (shifted, |x| x > 4000000001) filter
    (kept, 0, |acc, x| acc + x) fold
}
"#;
    assert_eq!(call_i64(source, "run", &[]), 4_000_000_002 + 4_000_000_003);
}

const WRAP_TWICE: &str = r#"
fun wrap_twice: <T>(value: T, fallback: T, keep: Boolean) -> T = {
    val boxed = (value) Option::Some
    val checked = boxed match {
        Some(inner) => { keep then { (inner) Result::Ok } else { ("dropped") Result::Err } }
        None => { ("empty") Result::Err }
    }
    checked match {
        Ok(v) => { v }
        Err(message) => { fallback }
    }
}
"#;

#[test]
fn generic_body_with_option_and_result_locals_at_int64() {
    let source = format!(
        r#"{WRAP_TWICE}
export fun run: () -> Int64 = {{
    val wide: Int64 = 4000000000
    (wide, 9 as Int64, true) wrap_twice
}}
export fun run_dropped: () -> Int64 = {{
    val wide: Int64 = 4000000000
    (wide, 9 as Int64, false) wrap_twice
}}
"#
    );
    assert_eq!(call_i64(&source, "run", &[]), 4_000_000_000);
    assert_eq!(call_i64(&source, "run_dropped", &[]), 9);
}

#[test]
fn generic_body_with_option_and_result_locals_at_string() {
    let source = format!(
        r#"{WRAP_TWICE}
export fun run: () -> Int32 = {{
    val kept = ("kept", "fallback", true) wrap_twice
    kept == "kept" then {{ 1 }} else {{ 0 }}
}}
export fun run_dropped: () -> Int32 = {{
    val kept = ("kept", "fallback", false) wrap_twice
    kept == "fallback" then {{ 1 }} else {{ 0 }}
}}
"#
    );
    assert_eq!(call_i32(&source, "run"), 1);
    assert_eq!(call_i32(&source, "run_dropped"), 1);
}

#[test]
fn one_generic_function_at_two_types_with_option_and_list_locals() {
    let source = r#"
fun pick: <T>(value: T, fallback: T) -> T = {
    val maybe = (value) Option::Some
    maybe match {
        Some(inner) => { inner }
        None => { fallback }
    }
}

fun pair_count: <T>(first: T, second: T) -> Int32 = {
    val items = [first, second]
    (items) list_length
}

export fun run: () -> Int64 = {
    val wide: Int64 = 4000000000
    val text = ("text", "other") pick
    val count = ("a", "b") pair_count
    val wide_count = (wide, wide) pair_count
    val picked: Int64 = (wide, 1 as Int64) pick
    (text == "text") then { picked + (count + wide_count) as Int64 } else { 0 as Int64 }
}
"#;
    assert_eq!(call_i64(source, "run", &[]), 4_000_000_004);
}

#[test]
fn lambda_in_a_generic_body_uses_a_t_typed_value() {
    let source = r#"
fun choose: <T>(value: T, other: T) -> T = {
    val pick = |flag: Boolean| flag then { value } else { other }
    (true) pick
}

export fun run: () -> Int64 = {
    val wide: Int64 = 4000000000
    (wide, 1 as Int64) choose
}
"#;
    assert_eq!(call_i64(source, "run", &[]), 4_000_000_000);
}

#[test]
fn nested_generic_calls_reuse_the_type_parameter_name_at_different_types() {
    let source = r#"
fun inner: <T>(value: T, fallback: T) -> T = {
    val boxed = (value) Option::Some
    boxed match {
        Some(v) => { v }
        None => { fallback }
    }
}

fun outer: <T>(value: T, fallback: T) -> T = {
    val text = ("abc", "def") inner
    (text == "abc") then { (value, fallback) inner } else { (fallback, value) inner }
}

export fun run: () -> Int64 = {
    val wide: Int64 = 4000000000
    (wide, 5 as Int64) outer
}
"#;
    assert_eq!(call_i64(source, "run", &[]), 4_000_000_000);
}

#[test]
fn recursive_generic_function_keeps_one_substitution_per_specialization() {
    let source = r#"
fun count_down: <T>(value: T, fallback: T, n: Int32) -> T = {
    (n == 0) then { value } else { (value, fallback, n - 1) count_down }
}

export fun run: () -> Int64 = {
    val wide: Int64 = 4000000000
    val text = ("end", "unused", 3) count_down
    (text == "end") then { (wide, 1 as Int64, 4) count_down } else { 0 as Int64 }
}
"#;
    assert_eq!(call_i64(source, "run", &[]), 4_000_000_000);
}

#[test]
fn annotated_generic_locals_feed_a_second_generic_call() {
    let source = r#"
fun inner: <T>(value: T, spare: T, first: Boolean) -> T = {
    val pair = (value) Option::Some
    pair match {
        Some(v) => { first then { v } else { spare } }
        None => { spare }
    }
}
fun outer: <T>(value: T, other: T) -> Int32 = {
    val one: List<T> = [value]
    val two: List<T> = [other]
    val picked = (one, two, false) inner
    (picked) list_length
}
export fun run: () -> Int64 = {
    val a = (4000000000, 5 as Int64) outer
    val b = ("x", "y") outer
    ((a + b) as Int64) + ((7 as Int64, 8 as Int64, true) inner)
}
"#;
    assert_eq!(call_i64(source, "run", &[]), 9);
}

#[test]
fn annotated_generic_locals_of_t_option_list_and_result_at_three_types() {
    let source = r#"
fun annotated: <T>(value: T, other: T) -> Int32 = {
    val kept: T = value
    val maybe: Option<T> = (other) Option::Some
    val items: List<T> = [kept]
    val checked: Result<T, String> = ("n") Result::Err
    val count = (items) list_length
    val some_points = maybe match {
        Some(v) => { 10 }
        None => { 0 }
    }
    val result_points = checked match {
        Ok(v) => { 100 }
        Err(message) => { 1000 }
    }
    count + some_points + result_points
}

export fun run: () -> Int32 = {
    val wide: Int64 = 4000000000
    val int64_points = (wide, 1 as Int64) annotated
    val float_points = (1.5, 2.5) annotated
    val string_points = ("a", "b") annotated
    int64_points + float_points + string_points
}
"#;
    assert_eq!(call_i32(source, "run"), 3 * 1011);
}

#[test]
fn lambda_in_a_generic_body_with_an_annotated_t_parameter() {
    let source = r#"
fun apply_keep: <T>(value: T, other: T) -> T = {
    val keep = |x: T| x
    (value) keep
}

export fun run: () -> Int64 = {
    val wide: Int64 = 4000000000
    val text = ("kept", "other") apply_keep
    (text == "kept") then { (wide, 1 as Int64) apply_keep } else { 0 as Int64 }
}
"#;
    assert_eq!(call_i64(source, "run", &[]), 4_000_000_000);
}
