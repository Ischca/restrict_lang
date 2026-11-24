// Type inference in code generation must not guess `i32` when it cannot find
// a type. Each test places a value of a non-`i32` type where the inference runs
// on it directly, so a silent `i32` fallback becomes an invalid Wasm module or
// a wrong result.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{
    check_v001_release_surface, parse_program, TypeChecker, WasmCodeGen, WasmTargetProfile,
};
use wasmi::{Caller, Engine, Linker, Module, Store};

fn compile_to_wasm(source: &str) -> Vec<u8> {
    let (remaining, program) =
        parse_program(source).unwrap_or_else(|err| panic!("parse failed: {err:?}\n{source}"));
    assert!(
        remaining.trim().is_empty(),
        "unparsed trailing input: {remaining:?}"
    );

    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .unwrap_or_else(|err| panic!("type check failed: {err}\n{source}"));

    check_v001_release_surface(&program, &checker)
        .unwrap_or_else(|err| panic!("release surface failed: {err}\n{source}"));

    let mut codegen = WasmCodeGen::new().with_target_profile(WasmTargetProfile::WasiP1);
    let checked_ir = build_checked_ir(&program, &checker).expect("checked IR should build");
    let wat = codegen
        .generate_checked(&program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}\n{source}"));

    let wasm = wat::parse_str(&wat).unwrap_or_else(|err| panic!("WAT parse failed: {err}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| panic!("Wasm validation failed: {err}\n{wat}"));
    wasm
}

fn call_export_i32(source: &str, export_name: &str) -> i32 {
    call_export::<i32>(source, export_name)
}

fn call_export<R: wasmi::WasmResults>(source: &str, export_name: &str) -> R {
    let wasm = compile_to_wasm(source);
    let engine = Engine::default();
    let module = Module::new(&engine, &wasm).expect("valid Wasm module");
    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_write",
            |_caller: Caller<'_, ()>, _fd: i32, _iovs: i32, _len: i32, _nwritten: i32| -> i32 { 0 },
        )
        .expect("define fd_write");
    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "proc_exit",
            |_caller: Caller<'_, ()>, _code: i32| {},
        )
        .expect("define proc_exit");

    let instance = linker
        .instantiate_and_start(&mut store, &module)
        .expect("instantiate module");
    let func = instance
        .get_typed_func::<(), R>(&store, export_name)
        .expect("get exported function");
    func.call(&mut store, ()).expect("execute function")
}

#[test]
fn block_local_float_under_unary_minus() {
    let source = r#"
export fun main: () -> Int32 = {
    ((-({ val a = 1.5
    a })) < 0.0) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn block_local_float_in_both_comparison_operands() {
    let source = r#"
record RF { f: Float64 }

export fun main: () -> Int32 = {
    (({ val a = RF { f: 1.5 }
    a.f }) < ({ val b = RF { f: 2.5 }
    b.f })) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn block_local_int64_in_both_comparison_operands() {
    let source = r#"
export fun main: () -> Int32 = {
    val big: Int64 = 5000000000
    (({ val a = big
    a }) == ({ val b = big
    b })) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn block_local_float_as_then_branch() {
    let source = r#"
export fun main: () -> Int32 = {
    val flag = 1
    (((flag > 0) then { val t = 1.5
    t } else { 2.5 }) + 1.0 == 2.5) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn block_local_int64_as_then_branch_value() {
    let source = r#"
export fun main: () -> Int32 = {
    val big: Int64 = 5000000000
    val zero: Int64 = 0
    val flag = 1
    val exp: Int64 = 5000000000
    (((flag > 0) then { ({ val t = big
    t }) } else { zero }) == exp) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn block_local_list_index_as_operand() {
    let source = r#"
export fun main: () -> Int32 = {
    val big: Int64 = 5000000000
    val one: Int64 = 1
    val exp: Int64 = 5000000000
    (({ val ll = [big, one]
    ll[0] }) == exp) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn block_local_record_field_after_match_as_operand() {
    let source = r#"
record RF { f: Float64 }

export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    (({ val rr = RF { f: (o match { Some(x) => { x } None => { 0.0 } }) }
    rr.f }) == 1.5) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn cast_of_mapper_parameter_does_not_type_the_list() {
    let source = r#"
export fun main: () -> Int32 = {
    val xs = [1, 2]
    val ys = xs map { |x| (x as Float64) }
    (ys[0] == 1.0) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn immediate_lambda_pipe_as_match_scrutinee() {
    let source = r#"
export fun main: () -> Int32 = {
    val big: Float64 = 2.5
    val one: Float64 = 1.0
    (big |> (|p| { p })) match { s => { (s + one) == 3.5 then { 1 } else { 0 } } }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn nested_immediate_lambda_pipes_keep_float_result() {
    let source = r#"
export fun main: () -> Int32 = {
    val big: Float64 = 2.5
    val flag = 1
    ((flag |> (|u| { (flag |> (|v| { big })) })) == 2.5) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn immediate_lambda_pipe_int64_result_in_arithmetic() {
    let source = r#"
export fun main: () -> Int32 = {
    val big: Int64 = 5000000000
    val one: Int64 = 1
    val flag = 1
    (((flag |> (|u| { big })) + one) == 5000000001) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}
