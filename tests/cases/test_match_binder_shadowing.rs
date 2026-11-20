//! Pattern bindings are scoped to their match arm and shadow same-named outer
//! bindings. Each case is compiled and executed in Wasm, so a binding that
//! shares a Wasm local with an outer variable shows up as a wrong value.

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
        .get_typed_func::<(), i32>(&store, export_name)
        .expect("get exported function");
    func.call(&mut store, ()).expect("execute function")
}

#[test]
fn enum_payload_binding_does_not_overwrite_outer_val() {
    let source = r#"
enum Shape {
    Dot,
    Box(Int32)
}

export fun main: () -> Int32 = {
    val side = 5
    val area = (7 Shape::Box) match {
        Shape::Dot => { 0 }
        Shape::Box(side) => { side }
    }
    side + area
}
"#;
    assert_eq!(call_export_i32(source, "main"), 12);
}

#[test]
fn some_binding_does_not_overwrite_outer_val() {
    let source = r#"
export fun main: () -> Int32 = {
    val value = 5
    val opt = 7 Option::Some
    val chosen = opt match {
        Some(value) => { value }
        None => { 0 }
    }
    value + chosen
}
"#;
    assert_eq!(call_export_i32(source, "main"), 12);
}

#[test]
fn binding_with_different_type_does_not_corrupt_outer_val() {
    let source = r#"
fun pick: (opt: Option<String>) -> Int32 = {
    val value = 5
    val n = opt match {
        Some(value) => { value |> string_length }
        None => { 0 }
    }
    value + n
}

export fun main: () -> Int32 = {
    ("abc" Option::Some) pick
}
"#;
    assert_eq!(call_export_i32(source, "main"), 8);
}

#[test]
fn binding_with_same_name_as_parameter_is_a_separate_local() {
    let source = r#"
fun pick: (value: Int32, opt: Option<Int32>) -> Int32 = {
    val n = opt match {
        Some(value) => { value }
        None => { 0 }
    }
    value + n
}

export fun main: () -> Int32 = {
    (5, 7 Option::Some) pick
}
"#;
    assert_eq!(call_export_i32(source, "main"), 12);
}

#[test]
fn outer_val_is_visible_before_and_after_match_and_none_arm() {
    let source = r#"
fun pick: (opt: Option<Int32>) -> Int32 = {
    val value = 100
    val before = value + 1
    val chosen = opt match {
        Some(value) => { value * 2 }
        None => { value }
    }
    before + chosen + value
}

export fun main: () -> Int32 = {
    val a = (4 Option::Some) pick
    val none: Option<Int32> = () Option::None
    val b = none pick
    a + b
}
"#;
    // a = 101 + 8 + 100, b = 101 + 100 + 100
    assert_eq!(call_export_i32(source, "main"), 510);
}

#[test]
fn same_name_bound_with_different_wasm_types_in_two_matches() {
    let source = r#"
fun measure: (reading: Option<Float64>, number: Option<Int32>) -> Int32 = {
    val first = reading match {
        Some(item) => { (item > 2.0) then { 10 } else { 20 } }
        None => { 0 }
    }
    val second = number match {
        Some(item) => { item + 1 }
        None => { 0 }
    }
    first * 10 + second
}

export fun main: () -> Int32 = {
    (2.5 Option::Some, 6 Option::Some) measure
}
"#;
    assert_eq!(call_export_i32(source, "main"), 107);
}

#[test]
fn float_binding_does_not_corrupt_outer_int_val() {
    let source = r#"
fun run: (reading: Option<Float64>) -> Int32 = {
    val item = 1000
    val r = reading match {
        Some(item) => { (item > 2.0) then { 1 } else { 2 } }
        None => { 0 }
    }
    r + item
}

export fun main: () -> Int32 = {
    (2.5 Option::Some) run
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1001);
}

#[test]
fn nested_match_binds_same_name_in_inner_and_outer_arms() {
    let source = r#"
fun nest: (outer: Option<Int32>, inner: Option<Int32>) -> Int32 = {
    val x = 1000
    val r = outer match {
        Some(x) => {
            val inner_result = inner match {
                Some(x) => { x * 10 }
                None => { 0 }
            }
            x + inner_result
        }
        None => { x }
    }
    r + x
}

export fun main: () -> Int32 = {
    (2 Option::Some, 3 Option::Some) nest
}
"#;
    // outer x = 2, inner x = 3 -> 2 + 30 = 32; outer x restored -> 32 + 1000
    assert_eq!(call_export_i32(source, "main"), 1032);
}

#[test]
fn list_pattern_bindings_shadow_outer_vals() {
    let source = r#"
fun shape_of: (items: List<Int32>) -> Int32 = {
    val head = 1000
    val tail = 2000
    val x = 3000
    val r = items match {
        [] => { 0 }
        [x] => { x }
        [head | tail] => { head }
    }
    r + head + tail + x
}

fun pair_of: (items: List<Int32>) -> Int32 = {
    val x = 100
    val y = 200
    val r = items match {
        [x, y] => { x * 10 + y }
        _ => { 0 }
    }
    r + x + y
}

export fun main: () -> Int32 = {
    val a = ([7]) shape_of
    val b = ([9, 8]) shape_of
    val c = ([3, 4]) pair_of
    a + b + c
}
"#;
    // a = 7 + 6000, b = 9 + 6000, c = 34 + 300
    assert_eq!(call_export_i32(source, "main"), 12350);
}

#[test]
fn list_cons_tail_binding_shadows_outer_val_of_other_type() {
    let source = r#"
fun count: (items: List<Int32>) -> Int32 = {
    val tail = "outer"
    val r = items match {
        [] => { 0 }
        [head | tail] => { head + (tail |> list_length) }
    }
    r + (tail |> string_length)
}

export fun main: () -> Int32 = {
    ([5, 6, 7]) count
}
"#;
    // 5 + 2 + 5
    assert_eq!(call_export_i32(source, "main"), 12);
}

#[test]
fn record_pattern_bindings_shadow_outer_vals() {
    let source = r#"
record Point {
    x: Int32,
    y: Int32
}

fun sum_point: (p: Point) -> Int32 = {
    val x = 1000
    val y = 2000
    val r = p match {
        Point { x, y } => { x + y }
    }
    r + x + y
}

export fun main: () -> Int32 = {
    val p = Point { x: 3, y: 4 }
    p sum_point
}
"#;
    assert_eq!(call_export_i32(source, "main"), 3007);
}

#[test]
fn ok_and_err_bindings_shadow_outer_vals() {
    let source = r#"
fun unwrap: (r: Result<Int32, String>) -> Int32 = {
    val v = 1000
    val e = 2000
    val out = r match {
        Ok(v) => { v }
        Err(e) => { e |> string_length }
    }
    out + v + e
}

export fun main: () -> Int32 = {
    val a = (4) Result::Ok
    val b = ("abc") Result::Err
    (a unwrap) + (b unwrap)
}
"#;
    // a = 4 + 3000, b = 3 + 3000
    assert_eq!(call_export_i32(source, "main"), 6007);
}

#[test]
fn nested_pattern_binding_shadows_outer_val() {
    let source = r#"
fun inner: (o: Option<Option<Int32>>) -> Int32 = {
    val n = 1000
    val r = o match {
        Some(Some(n)) => { n }
        _ => { 0 }
    }
    r + n
}

export fun main: () -> Int32 = {
    ((5 Option::Some) Option::Some) inner
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1005);
}

#[test]
fn identifier_pattern_binding_shadows_outer_val() {
    let source = r#"
fun ident: (n: Int32) -> Int32 = {
    val v = 1000
    val r = n match {
        0 => { 0 }
        v => { v + 1 }
    }
    r + v
}

export fun main: () -> Int32 = {
    (6) ident
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1007);
}

#[test]
fn anonymous_scope_inside_arm_captures_the_binding() {
    let source = r#"
fun run: (opt: Option<Int32>) -> Int32 = {
    val value = 1000
    val r = opt match {
        Some(value) => {
            val n = 1
            n { |n| n + value }
        }
        None => { 0 }
    }
    r + value
}

export fun main: () -> Int32 = {
    (5 Option::Some) run
}
"#;
    // 1 + 5 from the binding; the outer 1000 is restored afterwards
    assert_eq!(call_export_i32(source, "main"), 1006);
}

#[test]
fn lambda_inside_arm_captures_the_binding() {
    let source = r#"
fun run: (opt: Option<Int32>) -> Int32 = {
    val value = 1000
    val r = opt match {
        Some(value) => {
            val add = { |n: Int32| n + value }
            1 add
        }
        None => { 0 }
    }
    r + value
}

export fun main: () -> Int32 = {
    (5 Option::Some) run
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1006);
}

#[test]
fn match_in_while_body_does_not_clobber_outer_val() {
    let source = r#"
fun run: (opt: Option<Int32>) -> Int32 = {
    val value = 1000
    mut val i = 0
    mut val total = 0
    (i < 3) while {
        total = total + (opt match {
            Some(value) => { value }
            None => { 0 }
        })
        i = i + 1
    }
    total + value
}

export fun main: () -> Int32 = {
    (4 Option::Some) run
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1012);
}

#[test]
fn anonymous_scope_binding_regression() {
    let source = r#"
export fun main: () -> Int32 = {
    val x = 5
    val y = 7 { |x| x + 0 }
    x + y
}
"#;
    assert_eq!(call_export_i32(source, "main"), 12);
}

#[test]
fn fold_lambda_parameter_regression() {
    let source = r#"
export fun main: () -> Int32 = {
    val x = 5
    val total = ([1, 2, 3], 0) fold { |acc, x| acc + x }
    x + total
}
"#;
    assert_eq!(call_export_i32(source, "main"), 11);
}
