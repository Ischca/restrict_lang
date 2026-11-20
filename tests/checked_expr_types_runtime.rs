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
    (items, 1, 99) array_set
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
