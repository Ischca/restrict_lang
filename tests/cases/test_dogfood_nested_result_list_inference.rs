use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{parse_program, Program, TypeChecker, WasmCodeGen};
use wasmi::{Caller, Engine, Instance, Linker, Module, Store};

fn parse_source(source: &str) -> Result<Program, String> {
    let (remaining, program) = parse_program(source).map_err(|e| format!("Parse error: {e:?}"))?;
    if !remaining.trim().is_empty() {
        return Err(format!("Unparsed input remaining: {remaining:?}"));
    }

    Ok(program)
}

fn type_check_source(source: &str) -> Result<(), String> {
    let program = parse_source(source)?;
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .map_err(|e| format!("Type error: {e}"))
}

fn compile_to_wat(source: &str) -> Result<String, String> {
    let program = parse_source(source)?;
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .map_err(|e| format!("Type error: {e}"))?;

    let mut codegen = WasmCodeGen::new();
    let checked_ir =
        build_checked_ir(&program, &checker).map_err(|e| format!("Checked IR error: {e:?}"))?;
    codegen
        .generate_checked(&program, &checked_ir)
        .map_err(|e| format!("Codegen error: {e}"))
}

fn instantiate_wat(label: &str, wat: &str) -> (Store<()>, Instance) {
    let wasm = wat::parse_str(wat).unwrap_or_else(|err| {
        panic!("{label} generated invalid WAT: {err}\n\n{wat}");
    });

    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| {
            panic!("{label} generated invalid Wasm binary: {err}\n\n{wat}");
        });

    let engine = Engine::default();
    let module = Module::new(&engine, &wasm[..]).unwrap_or_else(|err| {
        panic!("{label} generated Wasm that wasmi cannot load: {err}\n\n{wat}");
    });
    let mut store = Store::new(&engine, ());
    let mut linker = Linker::new(&engine);

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_write",
            |_caller: Caller<'_, ()>,
             _fd: i32,
             _iovs: i32,
             _iovs_len: i32,
             _nwritten: i32|
             -> i32 { 0 },
        )
        .expect("fd_write stub should be registered");
    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "proc_exit",
            |_caller: Caller<'_, ()>, _code: i32| {},
        )
        .expect("proc_exit stub should be registered");

    let instance = linker
        .instantiate_and_start(&mut store, &module)
        .unwrap_or_else(|err| {
            panic!("{label} generated Wasm that wasmi cannot instantiate: {err}\n\n{wat}");
        });

    (store, instance)
}

#[test]
fn dogfood_nested_result_list_inference_example_type_checks() {
    let source = include_str!("../../examples/dogfood_nested_result_list_inference.rl");

    type_check_source(source)
        .expect("nested Result<List<T>> generic record dogfood should parse and type-check");
}

#[test]
fn dogfood_nested_result_list_inference_example_generates_valid_wat() {
    let source = include_str!("../../examples/dogfood_nested_result_list_inference.rl");
    let wat = compile_to_wat(source).expect("nested Result<List<T>> dogfood should compile to WAT");

    assert!(
        wat.contains("(func $dogfood_nested_result_list_score"),
        "WAT should contain the exported billing import score:\n{wat}"
    );
    assert!(
        wat.contains(";; Ok literal"),
        "WAT should include Result constructor lowering:\n{wat}"
    );
    assert!(
        wat.contains("i64.store"),
        "inferred Result<List<Int64>> payload should store Int64 list elements:\n{wat}"
    );
    assert!(
        wat.contains("call $billable_delta_score"),
        "later match payload use should call the List<Int64> scoring helper:\n{wat}"
    );
    assert!(
        wat.contains(";; fold(list, initial, reducer)"),
        "WAT should include list fold lowering:\n{wat}"
    );

    let wasm = wat::parse_str(&wat).unwrap_or_else(|err| {
        panic!("nested Result<List<T>> dogfood generated invalid WAT: {err}\n\n{wat}");
    });
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| {
            panic!("nested Result<List<T>> dogfood generated invalid Wasm binary: {err}\n\n{wat}");
        });
}

#[test]
fn dogfood_nested_result_list_inference_example_executes() {
    let source = include_str!("../../examples/dogfood_nested_result_list_inference.rl");
    let wat = compile_to_wat(source)
        .expect("nested Result<List<T>> dogfood runtime export should compile to WAT");

    let (mut store, instance) = instantiate_wat("nested Result<List<T>> dogfood runtime", &wat);
    let score = instance
        .get_typed_func::<(), i64>(&store, "dogfood_nested_result_list_score")
        .expect("runtime export should be host-callable");

    assert_eq!(
        score
            .call(&mut store, ())
            .expect("runtime export should execute"),
        18_000_000_000
    );
}
