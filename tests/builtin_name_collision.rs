use std::collections::HashMap;

use restrict_lang::codegen::RESERVED_WAT_FUNCTION_NAMES;
use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::module::resolve_program_imports_with_module_source_map;
use restrict_lang::{
    check_v001_release_surface, parse_program, Program, TypeChecker, WasmCodeGen, WasmTargetProfile,
};
use wasmi::{Caller, Engine, Linker, Module, Store};

fn parse_complete(source: &str) -> Program {
    let (remaining, program) =
        parse_program(source).unwrap_or_else(|err| panic!("parse failed: {err:?}\n{source}"));
    assert!(
        remaining.trim().is_empty(),
        "unparsed trailing input: {remaining:?}"
    );
    program
}

fn check(program: &Program) -> Result<(), String> {
    checked(program).map(|_| ())
}

fn checked(program: &Program) -> Result<TypeChecker, String> {
    let mut checker = TypeChecker::new();
    checker
        .check_program(program)
        .map_err(|err| err.to_string())?;
    check_v001_release_surface(program, &checker).map_err(|err| err.to_string())?;
    Ok(checker)
}

fn generate_wat(program: &Program) -> String {
    // Same pipeline as the CLI: build the checked IR, then generate from it.
    let checker = checked(program).unwrap_or_else(|err| panic!("type check failed: {err}"));
    let checked_ir = build_checked_ir(program, &checker)
        .unwrap_or_else(|err| panic!("checked IR construction failed: {err:?}"));
    WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasiP1)
        .generate_checked(program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}"))
}

fn run_main(source: &str) -> i32 {
    let program = parse_complete(source);
    let wat = generate_wat(&program);
    let wasm = wat::parse_str(&wat).unwrap_or_else(|err| panic!("WAT parse failed: {err}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| panic!("Wasm validation failed: {err}"));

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

fn assert_rejected_as_builtin(source: &str, name: &str) {
    let program = parse_complete(source);
    let err = check(&program).expect_err("a built-in name must be rejected by the type checker");
    assert!(
        err.contains(&format!("function name '{name}'")) && err.contains("built-in"),
        "unexpected error: {err}"
    );
}

#[test]
fn top_level_function_named_like_builtin_is_rejected() {
    assert_rejected_as_builtin(
        r#"
fun list_get: (xs: List<Int32>, i: Int32) -> Int32 = {
    i
}

export fun main: () -> Int32 = {
    ([1, 2], 0) list_get
}
"#,
        "list_get",
    );
}

#[test]
fn exported_function_named_like_builtin_is_rejected() {
    assert_rejected_as_builtin(
        r#"
export fun string_length: (s: String) -> Int32 = {
    0
}

export fun main: () -> Int32 = {
    1
}
"#,
        "string_length",
    );
}

#[test]
fn function_named_like_internal_runtime_helper_is_rejected() {
    assert_rejected_as_builtin(
        r#"
fun allocate: (n: Int32) -> Int32 = {
    n
}

export fun main: () -> Int32 = {
    1
}
"#,
        "allocate",
    );
}

#[test]
fn imported_function_named_like_builtin_is_rejected() {
    let mut sources = HashMap::new();
    sources.insert(
        "helper".to_string(),
        "pub fun list_get: (xs: List<Int32>, i: Int32) -> Int32 = { i }".to_string(),
    );
    let root = parse_complete(
        r#"
import helper.{list_get}

export fun main: () -> Int32 = {
    ([1, 2], 1) list_get
}
"#,
    );
    let resolved = resolve_program_imports_with_module_source_map(root, sources)
        .expect("module should resolve");
    let err = check(&resolved).expect_err("imported built-in name must be rejected");
    assert!(
        err.contains("function name 'list_get'") && err.contains("built-in"),
        "unexpected error: {err}"
    );
}

#[test]
fn impl_method_named_like_builtin_still_compiles_and_calls_the_method() {
    let source = r#"
record Score { value: Int32 }

impl Score {
    fun list_get: (self: Score, i: Int32) -> Int32 = {
        self.value + i
    }
}

export fun main: () -> Int32 = {
    val s = Score { value: 5 }
    (s, 1) list_get
}
"#;
    assert_eq!(run_main(source), 6);
}

#[test]
fn form_adoption_method_named_like_builtin_still_compiles() {
    let source = r#"
form Shape {
    fun list_get: (self: Self, i: Int32) -> Int32
}

record Sq { side: Int32 }

Sq takes Shape {
    fun list_get: (self: Sq, i: Int32) -> Int32 = {
        self.side + i
    }
}

export fun main: () -> Int32 = {
    val s = Sq { side: 5 }
    (s, 1) list_get
}
"#;
    assert_eq!(run_main(source), 6);
}

#[test]
fn reserved_names_cover_every_unmangled_function_in_the_emitted_runtime() {
    let program = parse_complete(
        r#"
export fun main: () -> Int32 = {
    1
}
"#,
    );
    let wat = generate_wat(&program);
    let mut missing = Vec::new();
    for line in wat.lines() {
        let Some(rest) = line.trim_start().strip_prefix("(func $") else {
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty()
            || name.starts_with("__restrict")
            || name == "main"
            || RESERVED_WAT_FUNCTION_NAMES.contains(&name.as_str())
        {
            continue;
        }
        missing.push(name);
    }
    assert!(
        missing.is_empty(),
        "emitted runtime functions missing from RESERVED_WAT_FUNCTION_NAMES: {missing:?}"
    );
}
