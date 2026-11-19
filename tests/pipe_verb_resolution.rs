//! `value |> name` always applies `name` as a verb. A pipe never binds a new
//! variable, so a name that is no function, callable variable, or method is
//! rejected exactly like the direct call `value name`, and every verb that
//! does resolve keeps working.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::module::resolve_program_imports_with_module_source_map;
use restrict_lang::{
    check_v001_release_surface, parse_program, TypeChecker, WasmCodeGen, WasmTargetProfile,
};
use std::collections::HashMap;
use wasmi::{Caller, Engine, Linker, Module, Store};

fn compile(source: &str, modules: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let (remaining, program) =
        parse_program(source).map_err(|err| format!("parse failed: {err:?}"))?;
    assert!(remaining.trim().is_empty(), "unparsed: {remaining:?}");
    let program = if modules.is_empty() {
        program
    } else {
        let sources: HashMap<String, String> = modules
            .iter()
            .map(|(name, text)| (name.to_string(), text.to_string()))
            .collect();
        resolve_program_imports_with_module_source_map(program, sources)
            .map_err(|err| format!("module resolution failed: {err}"))?
    };
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .map_err(|err| format!("type check failed: {err}"))?;
    check_v001_release_surface(&program, &checker)
        .map_err(|err| format!("release surface failed: {err}"))?;
    let checked_ir = build_checked_ir(&program, &checker)
        .map_err(|err| format!("checked IR construction failed: {err:?}"))?;
    let wat = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasiP1)
        .generate_checked(&program, &checked_ir)
        .map_err(|err| format!("codegen failed: {err}"))?;
    let wasm = wat::parse_str(&wat).map_err(|err| format!("WAT parse failed: {err}\n{wat}"))?;
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .map_err(|err| format!("Wasm validation failed: {err}\n{wat}"))?;
    Ok(wasm)
}

fn run_main_with(source: &str, modules: &[(&str, &str)]) -> i32 {
    let wasm = compile(source, modules).unwrap_or_else(|err| panic!("{err}\n\nsource:\n{source}"));
    let engine = Engine::default();
    let module = Module::new(&engine, &wasm[..]).expect("valid Wasm module");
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

fn run_main(source: &str) -> i32 {
    run_main_with(source, &[])
}

fn rejection(source: &str) -> String {
    compile(source, &[]).expect_err("the program must be rejected")
}

// ---------------------------------------------------------------------------
// Rejected: the stage names nothing callable
// ---------------------------------------------------------------------------

#[test]
fn unknown_pipe_stage_is_rejected_like_a_direct_call() {
    let piped = rejection("export fun main: () -> Int32 = {\n    1 |> missing_stage\n}\n");
    let direct = rejection("export fun main: () -> Int32 = {\n    1 missing_stage\n}\n");
    assert!(
        piped.contains("Function missing_stage is not defined"),
        "{piped}"
    );
    assert_eq!(piped, direct);
}

#[test]
fn unknown_stage_in_the_middle_of_a_pipeline_is_rejected() {
    let error = rejection(
        "fun inc: (n: Int32) -> Int32 = {\n    n + 1\n}\n\nexport fun main: () -> Int32 = {\n    1 |> inc |> missing_stage |> inc\n}\n",
    );
    assert!(
        error.contains("Function missing_stage is not defined"),
        "{error}"
    );
}

#[test]
fn unknown_stage_of_a_multi_line_pipeline_is_rejected() {
    let error = rejection(
        "fun inc: (n: Int32) -> Int32 = {\n    n + 1\n}\n\nexport fun main: () -> Int32 = {\n    1\n        |> inc\n        |> missing_stage\n        |> inc\n}\n",
    );
    assert!(
        error.contains("Function missing_stage is not defined"),
        "{error}"
    );
}

#[test]
fn unknown_stage_after_an_argument_tuple_is_rejected() {
    let error = rejection("export fun main: () -> Int32 = {\n    (1, 2) |> missing_stage\n}\n");
    assert!(
        error.contains("Function missing_stage is not defined"),
        "{error}"
    );
}

#[test]
fn unknown_scoped_verb_clause_is_rejected() {
    let piped =
        rejection("export fun main: () -> Int32 = {\n    1 |> missing_stage { it + 1 }\n}\n");
    assert!(
        piped.contains("Function missing_stage is not defined"),
        "{piped}"
    );
}

#[test]
fn pipe_into_a_name_the_pipe_would_have_bound_is_rejected_at_use() {
    // The name is not introduced, so a later read is also undefined.
    let error = rejection("export fun main: () -> Int32 = {\n    1 |> total;\n    total\n}\n");
    assert!(error.contains("total"), "{error}");
}

#[test]
fn pipe_into_a_non_callable_variable_is_a_non_callable_verb() {
    let piped = rejection("export fun main: () -> Int32 = {\n    val x = 5\n    1 |> x\n}\n");
    let direct = rejection("export fun main: () -> Int32 = {\n    val x = 5\n    1 x\n}\n");
    assert!(piped.contains("x"), "{piped}");
    assert_eq!(piped, direct);
}

// ---------------------------------------------------------------------------
// Accepted: every verb that resolves still does
// ---------------------------------------------------------------------------

#[test]
fn pipe_into_a_function() {
    assert_eq!(
        run_main("fun inc: (n: Int32) -> Int32 = {\n    n + 1\n}\n\nexport fun main: () -> Int32 = {\n    1 |> inc |> inc\n}\n"),
        3
    );
}

#[test]
fn pipe_into_a_variable_holding_a_function() {
    assert_eq!(
        run_main("fun inc: (n: Int32) -> Int32 = {\n    n + 1\n}\n\nexport fun main: () -> Int32 = {\n    val f = inc\n    5 |> f\n}\n"),
        6
    );
}

#[test]
fn pipe_into_a_variable_holding_a_lambda() {
    assert_eq!(
        run_main(
            "export fun main: () -> Int32 = {\n    val add_one = |x| x + 1\n    5 |> add_one\n}\n"
        ),
        6
    );
}

#[test]
fn pipe_into_a_form_method() {
    let source = r#"
form Scored {
    fun score: (self: Self) -> Int32
}

record Item {
    value: Int32
}

Item takes Scored {
    fun score: (self: Item) -> Int32 = {
        self.value * 2
    }
}

export fun main: () -> Int32 = {
    Item { value: 21 } |> score
}
"#;
    assert_eq!(run_main(source), 42);
}

#[test]
fn pipe_into_a_builtin() {
    assert_eq!(
        run_main("export fun main: () -> Int32 = {\n    7 |> identity\n}\n"),
        7
    );
}

#[test]
fn pipe_into_a_function_imported_from_a_module() {
    let source = "import helper.{triple}\n\nexport fun main: () -> Int32 = {\n    4 |> triple\n}\n";
    let value = run_main_with(
        source,
        &[("helper", "pub fun triple: (n: Int32) -> Int32 = { n * 3 }")],
    );
    assert_eq!(value, 12);
}

#[test]
fn pipe_into_a_user_function_named_like_a_builtin() {
    let source = "fun identity: (x: Int32) -> Int32 = {\n    x + 100\n}\n\nexport fun main: () -> Int32 = {\n    1 |> identity\n}\n";
    assert_eq!(run_main(source), 101);
}

#[test]
fn val_binding_replaces_the_removed_pipe_binding() {
    assert_eq!(
        run_main("export fun main: () -> Int32 = {\n    val total = 40 + 2\n    total\n}\n"),
        42
    );
}
