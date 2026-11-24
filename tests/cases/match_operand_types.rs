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
fn coalesce_float_in_comparison() {
    let source = r#"
export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    ((o ?? 0.0) > 1.0) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_float_in_comparison() {
    let source = r#"
export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    ((o match { Some(v) => { v } None => { 0.0 } }) > 1.0) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn coalesce_int64_in_comparison() {
    let source = r#"
fun mk: (n: Int32) -> Option<Int64> = {
    val big: Int64 = 5000000000
    (n > 0) then { big Option::Some } else { Option::None }
}

export fun main: () -> Int32 = {
    val zero: Int64 = 0
    val limit: Int64 = 4000000000
    (((1 mk) ?? zero) > limit) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn coalesce_float_in_addition() {
    let source = r#"
export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    val sum = (o ?? 0.0) + 1.0
    (sum > 2.0) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn coalesce_int64_in_arithmetic() {
    let source = r#"
fun mk: (n: Int32) -> Option<Int64> = {
    val big: Int64 = 5000000000
    (n > 0) then { big Option::Some } else { Option::None }
}

export fun main: () -> Int32 = {
    val zero: Int64 = 0
    val one: Int64 = 1
    val r = ((1 mk) ?? zero) - one
    (r == 4999999999) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_float_unary_minus() {
    let source = r#"
export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    val n = -(o ?? 0.0)
    (n < -1.0) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_int64_unary_minus() {
    let source = r#"
fun mk: (n: Int32) -> Option<Int64> = {
    val big: Int64 = 5000000000
    (n > 0) then { big Option::Some } else { Option::None }
}

export fun main: () -> Int32 = {
    val zero: Int64 = 0
    val n = -((1 mk) ?? zero)
    (n < zero) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_float_as_argument() {
    let source = r#"
fun twice: (x: Float64) -> Float64 = {
    x * 2.0
}

export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    val r = (o ?? 0.0) twice
    (r > 2.5) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_int64_as_argument() {
    let source = r#"
fun mk: (n: Int32) -> Option<Int64> = {
    val big: Int64 = 5000000000
    (n > 0) then { big Option::Some } else { Option::None }
}

fun inc: (x: Int64) -> Int64 = {
    x + 1
}

export fun main: () -> Int32 = {
    val zero: Int64 = 0
    val r = ((1 mk) ?? zero) inc
    (r > 4000000000) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_float_in_then_condition() {
    let source = r#"
export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    ((o ?? 0.0) > 1.0) then { ((o ?? 0.0) < 2.0) then { 1 } else { 0 } } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_int32_in_index() {
    let source = r#"
export fun main: () -> Int32 = {
    val xs = [10, 20, 30]
    val i: Option<Int32> = 1 Option::Some
    xs[(i ?? 0)]  == 20 then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_float_in_record_init() {
    let source = r#"
record P { x: Float64 }

export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    val p = P { x: (o ?? 0.0) }
    (p.x > 1.0) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_float_in_list_literal() {
    let source = r#"
export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    val xs = [(o ?? 0.0), 2.0]
    (xs[0] > 1.0) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_float_as_return() {
    let source = r#"
fun pick: (o: Option<Float64>) -> Float64 = {
    o ?? 0.0
}

export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    ((o pick) > 1.0) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_int64_as_return() {
    let source = r#"
fun mk: (n: Int32) -> Option<Int64> = {
    val big: Int64 = 5000000000
    (n > 0) then { big Option::Some } else { Option::None }
}

fun pick: (o: Option<Int64>) -> Int64 = {
    val zero: Int64 = 0
    o ?? zero
}

export fun main: () -> Int32 = {
    ((1 mk) pick > 4000000000) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn nested_match_float() {
    let source = r#"
export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    val p: Option<Float64> = Option::None
    ((o match { Some(v) => { p ?? v } None => { 0.0 } }) > 1.0) then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_float_as_scrutinee() {
    let source = r#"
export fun main: () -> Int32 = {
    val o: Option<Float64> = 1.5 Option::Some
    val r = (o ?? 0.0) match { _ => { 1 } }
    r
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_string_as_argument() {
    let source = r#"
fun len2: (s: String) -> Int32 = {
    s string_length
}

export fun main: () -> Int32 = {
    val o: Option<String> = "abc" Option::Some
    ((o ?? "") len2) == 3 then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn match_record_as_argument() {
    let source = r#"
record P { x: Int32 }

fun getx: (p: P) -> Int32 = {
    p.x
}

export fun main: () -> Int32 = {
    val o: Option<P> = (P { x: 7 }) Option::Some
    ((o ?? P { x: 0 }) getx) == 7 then { 1 } else { 0 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}
