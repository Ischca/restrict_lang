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

    // Same pipeline as the CLI: build the checked IR, then generate from it.
    let checked_ir = build_checked_ir(&program, &checker)
        .unwrap_or_else(|err| panic!("checked IR construction failed: {err:?}\n{source}"));
    let wat = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasiP1)
        .generate_checked(&program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}\n{source}"));
    let wasm = wat::parse_str(&wat).unwrap_or_else(|err| panic!("WAT parse failed: {err}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| panic!("Wasm validation failed: {err}\n{wat}"));
    wasm
}

fn run_main(source: &str) -> i32 {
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
    instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main export")
        .call(&mut store, ())
        .expect("execute main")
}

#[test]
fn unannotated_lambda_with_index_access_runs_with_call_site_type() {
    let source = r#"
export fun main: () -> Int32 = {
    val g = |xs| xs[1]
    [7, 8] g
}
"#;
    assert_eq!(run_main(source), 8);
}

#[test]
fn unannotated_lambda_with_builtin_call_runs_with_call_site_type() {
    let source = r#"
export fun main: () -> Int32 = {
    val g = |xs| (xs, 1) list_get
    [7, 8] g
}
"#;
    assert_eq!(run_main(source), 8);
}

#[test]
fn annotated_lambda_with_index_access_still_runs() {
    let source = r#"
export fun main: () -> Int32 = {
    val g = |xs: List<Int32>| xs[1]
    [7, 8] g
}
"#;
    assert_eq!(run_main(source), 8);
}

#[test]
fn unannotated_lambda_takes_element_type_from_call_site() {
    let source = r#"
export fun main: () -> Int32 = {
    val g = |xs| xs[1]
    val s = ["ab", "cde"] g
    s string_length
}
"#;
    assert_eq!(run_main(source), 3);
}
