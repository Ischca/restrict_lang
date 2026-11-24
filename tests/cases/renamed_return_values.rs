//! Names inside the value of a `return` (and of `?? return`) are renamed like
//! any other expression: module-private and imported names are mangled, and a
//! program function that shadows a runtime builtin is renamed.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::module::{
    resolve_program_imports_with_base_dir, resolve_program_imports_with_module_source_map,
};
use restrict_lang::{
    check_v001_release_surface, parse_program, Program, TypeChecker, WasmCodeGen, WasmTargetProfile,
};
use std::collections::HashMap;
use wasmi::{Caller, Engine, Instance, Linker, Module, Store};

fn parse_complete(source: &str) -> Program {
    let (remaining, program) =
        parse_program(source).unwrap_or_else(|err| panic!("parse failed: {err:?}\n{source}"));
    assert!(
        remaining.trim().is_empty(),
        "unparsed trailing input: {remaining:?}"
    );
    program
}

/// Same pipeline as the CLI: resolve imports, type check, build the checked IR,
/// then generate from it.
fn compile(source: &str) -> Result<Vec<u8>, String> {
    compile_with_modules(source, &[])
}

fn compile_with_modules(source: &str, modules: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let wat = compile_to_wat(source, modules)?;
    let wasm = wat::parse_str(&wat).map_err(|err| format!("WAT parse failed: {err}\n{wat}"))?;
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .map_err(|err| format!("Wasm validation failed: {err}\n{wat}"))?;
    Ok(wasm)
}

fn compile_to_wat(source: &str, modules: &[(&str, &str)]) -> Result<String, String> {
    let program = parse_complete(source);
    let program = if modules.is_empty() {
        let outside_repo = std::env::temp_dir();
        resolve_program_imports_with_base_dir(program, Some(&outside_repo))
    } else {
        let sources: HashMap<String, String> = modules
            .iter()
            .map(|(name, text)| (name.to_string(), text.to_string()))
            .collect();
        resolve_program_imports_with_module_source_map(program, sources)
    }
    .map_err(|err| format!("module resolution failed: {err}"))?;
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .map_err(|err| format!("type check failed: {err}"))?;
    check_v001_release_surface(&program, &checker)
        .map_err(|err| format!("release surface failed: {err}"))?;
    let checked_ir = build_checked_ir(&program, &checker)
        .map_err(|err| format!("checked IR construction failed: {err:?}"))?;
    WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasiP1)
        .generate_checked(&program, &checked_ir)
        .map_err(|err| format!("codegen failed: {err}"))
}

fn instantiate(wasm: &[u8]) -> (Store<()>, Instance) {
    let engine = Engine::default();
    let module = Module::new(&engine, wasm).expect("valid Wasm module");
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
    (store, instance)
}

fn run_main(source: &str) -> i32 {
    let wasm = compile(source).unwrap_or_else(|err| panic!("{err}\n\nsource:\n{source}"));
    let (mut store, instance) = instantiate(&wasm);
    instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main export")
        .call(&mut store, ())
        .expect("execute main")
}

// ---------------------------------------------------------------------------
// A program function named like a runtime helper
// ---------------------------------------------------------------------------
//
// `allocate` is a runtime function, so the generator gives the program's own
// `allocate` another WebAssembly name by renaming the whole program.

#[test]
fn a_renamed_function_called_in_a_return_value_is_the_user_one() {
    let source = r#"
fun allocate: (x: Int32) -> Int32 = {
    x + 100
}

fun early: (n: Int32) -> Int32 = {
    (n < 0) then { return (n) allocate }
    n
}

export fun main: () -> Int32 = {
    (0 - 5) early
}
"#;
    assert_eq!(run_main(source), 95);
}

#[test]
fn a_renamed_function_called_in_a_fallback_return_value_is_the_user_one() {
    let source = r#"
fun allocate: (x: Int32) -> Int32 = {
    x + 100
}

fun pick: (o: Option<Int32>) -> Int32 = {
    val v = o ?? return (5) allocate
    v
}

export fun main: () -> Int32 = {
    () Option::None pick
}
"#;
    assert_eq!(run_main(source), 105);
}

#[test]
fn a_renamed_function_called_in_a_labelled_return_value_is_the_user_one() {
    let source = r#"
fun allocate: (x: Int32) -> Int32 = {
    x + 100
}

export fun main: () -> Int32 = {
    val ys = [1, 0 - 2] map {
        (it < 0) then { return@map (it) allocate }
        it
    }
    (ys, 0) fold { |acc, x| acc + x }
}
"#;
    assert_eq!(run_main(source), 1 + 98);
}

// ---------------------------------------------------------------------------
// Names of an imported module
// ---------------------------------------------------------------------------

const HELPER: &str = r#"
val bonus = 7

fun secret: (x: Int32) -> Int32 = {
    x * 10
}

pub fun early: (n: Int32) -> Int32 = {
    (n < 0) then { return (n) secret + bonus }
    n
}

pub fun pick: (o: Option<Int32>) -> Int32 = {
    val v = o ?? return (5) secret + bonus
    v
}
"#;

fn run_with_helper(body: &str) -> i32 {
    let source =
        format!("import helper.{{early, pick}}\n\nexport fun main: () -> Int32 = {{\n{body}\n}}\n");
    let wasm = compile_with_modules(&source, &[("helper", HELPER)])
        .unwrap_or_else(|err| panic!("{err}\n\nsource:\n{source}"));
    let (mut store, instance) = instantiate(&wasm);
    instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main export")
        .call(&mut store, ())
        .expect("execute main")
}

#[test]
fn a_return_value_may_use_a_private_helper_and_a_module_level_name() {
    assert_eq!(run_with_helper("(0 - 3) early"), (0 - 3) * 10 + 7);
}

#[test]
fn a_fallback_return_value_may_use_a_private_helper_and_a_module_level_name() {
    assert_eq!(run_with_helper("() Option::None pick"), 5 * 10 + 7);
}

// ---------------------------------------------------------------------------
// Types written inside expressions
// ---------------------------------------------------------------------------

#[test]
fn a_lambda_parameter_annotation_may_name_a_private_record_of_the_module() {
    let module = r#"
record Hidden { value: Int32 }

pub fun read: (n: Int32) -> Int32 = {
    val get = |h: Hidden| h.value
    (Hidden { value: n }) get
}
"#;
    let source = "import helper.{read}\n\nexport fun main: () -> Int32 = {\n(9) read\n}\n";
    let wasm = compile_with_modules(source, &[("helper", module)])
        .unwrap_or_else(|err| panic!("{err}\n\nsource:\n{source}"));
    let (mut store, instance) = instantiate(&wasm);
    let result = instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main export")
        .call(&mut store, ())
        .expect("execute main");
    assert_eq!(result, 9);
}
