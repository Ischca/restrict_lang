use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{
    parse_program, TypeChecker, WasmCodeGen, WasmOptimizationLevel, WasmTargetProfile,
};
use wasmi::{Engine, Instance, Linker, Module, Store};

fn instantiate(source: &str) -> (Store<()>, Instance) {
    instantiate_with_options(source, WasmOptimizationLevel::None, true)
}

fn instantiate_with_options(
    source: &str,
    optimization: WasmOptimizationLevel,
    instrument_memory: bool,
) -> (Store<()>, Instance) {
    let (rest, ast) = parse_program(source).expect("current syntax parses");
    assert!(rest.trim().is_empty(), "remaining source: {rest}");
    let mut checker = TypeChecker::new();
    checker.check_program(&ast).expect("typechecks");
    let checked_ir = build_checked_ir(&ast, &checker).expect("checked IR should build");
    let wat = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .with_optimization_level(optimization)
        .with_memory_instrumentation(instrument_memory)
        .generate_checked(&ast, &checked_ir)
        .expect("generates");
    let wasm = wat::parse_str(&wat).unwrap_or_else(|e| panic!("{e}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .expect("valid Wasm");
    let engine = Engine::default();
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .unwrap();
    (store, instance)
}

fn run_in_codegen_modes(source: &str, expected: i32) {
    for optimization in [WasmOptimizationLevel::None, WasmOptimizationLevel::Release] {
        for instrument_memory in [false, true] {
            let (mut store, instance) =
                instantiate_with_options(source, optimization, instrument_memory);
            let run = instance.get_typed_func::<i32, i32>(&store, "run").unwrap();
            for invocation in 0..4 {
                assert_eq!(
                    run.call(&mut store, 0).expect("scope regression executes"),
                    expected,
                    "optimization={optimization:?}, instrumentation={instrument_memory}, invocation={invocation}"
                );
                if instrument_memory {
                    assert_eq!(
                        instance
                            .get_global(&store, "__restrict_arena_live_bytes")
                            .unwrap()
                            .get(&store)
                            .i32(),
                        Some(0),
                        "host invocation must release its arena"
                    );
                }
            }
        }
    }
}

#[test]
fn loop_function_temporaries_are_reclaimed() {
    let (mut store, instance) = instantiate(
        r#"
fun temporary: (n: Int32) -> Int32 = {
    val values = [n, n + 1, n + 2];
    values |> list_count
}

export fun run: (count: Int32) -> Int32 = {
    mut val i = 0;
    mut val total = 0;
    (i < count) while {
        total = total + (i |> temporary);
        i = i + 1;
    };
    total
}
"#,
    );
    let run = instance.get_typed_func::<i32, i32>(&store, "run").unwrap();
    for _ in 0..3 {
        assert_eq!(
            run.call(&mut store, 1000).expect("bounded live storage"),
            3000
        );
        let peak = instance
            .get_global(&store, "__restrict_arena_peak_bytes")
            .unwrap()
            .get(&store)
            .i32()
            .unwrap();
        assert!(
            peak < 256,
            "peak {peak} should be independent of iteration count"
        );
    }
}

#[test]
fn later_record_context_preserves_unannotated_variant_heap_data() {
    run_i32(
        r#"
record Envelope { selected: Result<String, Int32> }
fun pressure: (n: Int32) -> Int32 = { val scratch = [n, n]; scratch |> list_count }
export fun run: (n: Int32) -> Int32 = {
    val primary = ("scope" + " result") Result::Ok;
    val alias = primary;
    val fallback = (8) Result::Err;
    val selected = (n > 0) then { alias } else { fallback };
    val envelope = Envelope { selected: selected };
    mut val i = 0;
    (i < 1000) while { i |> pressure; i = i + 1; };
    envelope.selected match {
        Ok(message) => { message == "scope result" then { 1 } else { 0 } }
        Err(code) => { code }
    }
}
"#,
        1,
        1,
    );
}

fn run_i32(source: &str, argument: i32, expected: i32) {
    let (mut store, instance) = instantiate(source);
    let run = instance.get_typed_func::<i32, i32>(&store, "run").unwrap();
    for _ in 0..4 {
        assert_eq!(run.call(&mut store, argument).unwrap(), expected);
        assert_eq!(
            instance
                .get_global(&store, "__restrict_arena_live_bytes")
                .unwrap()
                .get(&store)
                .i32(),
            Some(0)
        );
    }
}

#[test]
fn nested_return_data_survives_reuse_of_temporary_storage() {
    run_i32(
        r#"
record Bundle { values: List<String> }
fun make: (n: Int32) -> Bundle = {
    val discarded = [n, n + 1];
    discarded |> list_count;
    Bundle { values: ["nested" + " value"] }
}
fun pressure: (n: Int32) -> Int32 = { val values = [n, n]; values |> list_count }
export fun run: (n: Int32) -> Int32 = {
    val bundle = n |> make;
    mut val i = 0;
    (i < 1000) while { i |> pressure; i = i + 1; };
    (bundle.values, 0) list_get == "nested value" then { 1 } else { 0 }
}
"#,
        2,
        1,
    );
}

#[test]
fn mutable_outer_heap_binding_is_preserved_and_replaced_in_loop() {
    run_i32(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val text = "initial";
    mut val i = 0;
    (i < n) while {
        text = "fresh" + " state";
        i = i + 1;
    };
    text == "fresh state" then { 1 } else { 0 }
}
"#,
        1000,
        1,
    );
}

#[test]
fn recursive_branches_preserve_heap_results() {
    run_i32(
        r#"
fun descend: (n: Int32) -> List<String> = {
    val waste = [n, n];
    waste |> list_count;
    (n == 0) then { ["base" + " case"] } else { (n - 1) |> descend }
}
export fun run: (n: Int32) -> Int32 = {
    val result = n |> descend;
    (result, 0) list_get == "base case" then { 1 } else { 0 }
}
"#,
        60,
        1,
    );
}

#[test]
fn closure_return_preserves_heap_captures_and_definition_is_not_execution() {
    run_i32(
        r#"
fun make: (n: Int32) -> (Int32) -> String = {
    val text = "captured" + " value";
    |unused: Int32| { val waste = [unused, unused]; waste |> list_count; text }
}
export fun run: (n: Int32) -> Int32 = {
    val action = n |> make;
    val waste = [1, 2, 3, 4];
    waste |> list_count;
    (n |> action) == "captured value" then { 1 } else { 0 }
}
"#,
        7,
        1,
    );
}

#[test]
fn map_callbacks_reclaim_temporary_allocations_and_preserve_results() {
    run_i32(
        r#"
fun work: (n: Int32) -> Int32 = {
    val waste = [n, n, n];
    waste |> list_count
}
export fun run: (n: Int32) -> Int32 = {
    mut val i = 0;
    mut val total = 0;
    (i < n) while {
        val values = [1, 2, 3] map { it |> work };
        total = total + ((values, 0) fold { |sum, value| sum + value });
        i = i + 1;
    };
    total
}
"#,
        300,
        2700,
    );
}

#[test]
fn explicit_arena_and_result_error_are_ordinary_value_scopes() {
    run_i32(
        r#"
fun make: (n: Int32) -> Result<List<String>, String> = {
    with Arena { ("err" + "or") Result::Err }
}
export fun run: (n: Int32) -> Int32 = {
    val result = n |> make;
    result match {
        Ok(values) => { values |> list_count }
        Err(text) => { text == "error" then { 1 } else { 0 } }
    }
}
"#,
        0,
        1,
    );
}

#[test]
fn borrowed_outer_data_is_not_relocated_or_destroyed() {
    run_i32(
        r#"
fun identity: (value: List<String>) -> List<String> = {
    val waste = [1, 2, 3];
    waste |> list_count;
    value
}
export fun run: (n: Int32) -> Int32 = {
    val original = ["outer" + " data"];
    val result = original |> identity;
    (result, 0) list_get == "outer data" then { 1 } else { 0 }
}
"#,
        0,
        1,
    );
}

#[test]
fn exported_recursion_preserves_each_callers_allocations() {
    run_i32(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val values = [n];
    (n == 0) then { values |> list_count; 0 } else {
        val subtotal = (n - 1) |> run;
        ((values, 0) list_get) + subtotal
    }
}
"#,
        20,
        210,
    );
}

#[test]
fn heap_fold_replaces_obsolete_accumulators() {
    let items = vec!["1"; 300].join(", ");
    let source = format!(
        r#"
export fun run: (n: Int32) -> Int32 = {{
    val values = [{items}];
    val result = (values, "initial") fold {{ |previous, item| "new" + " accumulator" }};
    result == "new accumulator" then {{ 1 }} else {{ 0 }}
}}
"#
    );
    run_i32(&source, 0, 1);
}

#[test]
fn mapped_heap_values_survive_callback_exit_and_scope_chaining() {
    run_i32(
        r#"
fun make: (n: Int32) -> List<String> = {
    [1, 2, 3] map { val waste = [it, it]; waste |> list_count; "map" + "ped" }
}
export fun run: (n: Int32) -> Int32 = {
    val values = n make
    val text = values { |items: List<String>| (items, 2) list_get }
    text { |t: String|
        t == "mapped" then { 1 } else { 0 }
    }
}
"#,
        1,
        1,
    );
}

#[test]
fn arrays_variants_and_scalar_fields_keep_their_layout() {
    run_i32(
        r#"
record Data { scalar: Int32, readings: Array<Float64, 2> }
enum Message { Empty, Value(Data) }
fun make: (n: Int32) -> Message = {
    val waste = [n, n];
    waste |> list_count;
    val data = Data { scalar: n, readings: [1.5, 2.5] };
    data Message::Value
}
export fun run: (n: Int32) -> Int32 = {
    n |> make match {
        Message::Empty => { 0 }
        Message::Value(Data { scalar, readings }) => {
            ((readings, 1) array_get) == 2.5 then { scalar } else { 0 }
        }
    }
}
"#,
        45064,
        45064,
    );
}

#[test]
fn genuine_live_capacity_exhaustion_reports_a_trap() {
    let (mut store, instance) = instantiate(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val text = "a";
    mut val i = 0;
    (i < n) while { text = text + "0123456789"; i = i + 1; };
    text == "a" then { 1 } else { 0 }
}
"#,
    );
    let run = instance.get_typed_func::<i32, i32>(&store, "run").unwrap();
    assert!(
        run.call(&mut store, 1000).is_err(),
        "a growing live value must exhaust the finite arena"
    );
    assert_eq!(
        instance
            .get_global(&store, "__restrict_arena_error_code")
            .unwrap()
            .get(&store)
            .i32(),
        Some(1)
    );
    // Wasm has no trap unwinding. The instance is discarded after observing diagnostics.
}

#[test]
fn temporal_syntax_uses_the_same_ordinary_value_lifetime() {
    run_i32(
        r#"
fun make: (n: Int32) -> String = {
    with lifetime<~local> { "ordinary" + " data" }
}
export fun run: (n: Int32) -> Int32 = {
    (n |> make) == "ordinary data" then { 1 } else { 0 }
}
"#,
        0,
        1,
    );
}

#[test]
fn experimental_destructor_stubs_fail_closed() {
    let source = r#"
record File { handle: Int32 }
export fun run: () -> Int32 = {
    with lifetime<~local> { val file = File { handle: 1 }; file.handle }
}
"#;
    let (rest, ast) = parse_program(source).expect("current syntax parses");
    assert!(rest.trim().is_empty());
    let mut checker = TypeChecker::new();
    checker.check_program(&ast).expect("value checks succeed");
    let checked_ir = build_checked_ir(&ast, &checker).expect("checked IR should build");
    let error = WasmCodeGen::new()
        .generate_checked(&ast, &checked_ir)
        .expect_err("unvalidated destructor storage must fail closed");
    assert!(error
        .to_string()
        .contains("experimental temporal resource cleanup"));
}

#[test]
fn context_binding_allocations_end_with_the_context() {
    run_i32(
        r#"
context Bucket { items: List<Int32> }
export fun run: (n: Int32) -> Int32 = {
    mut val i = 0;
    mut val total = 0;
    (i < n) while {
        total = total + (with Bucket { items: [1, 2, 3] } { items |> list_count });
        i = i + 1;
    };
    total
}
"#,
        1000,
        3000,
    );
}

#[test]
fn release_scope_example_executes_with_bounded_storage() {
    let source = format!(
        "{}\nexport fun run: (n: Int32) -> Int32 = {{ () main then {{ 1 }} else {{ 0 }} }}\n",
        include_str!("../../examples/scope_lifetimes.rl")
    );
    run_i32(&source, 0, 1);
}

#[test]
fn affine_reuse_is_still_rejected_after_heap_return_promotion() {
    let (rest, ast) = parse_program(
        r#"
fun make: () -> List<Int32> = { with Arena { [1, 2, 3] } }
fun main: () -> Int32 = {
    val values = () make;
    values |> list_count;
    values |> list_count
}
"#,
    )
    .expect("current syntax parses");
    assert!(rest.trim().is_empty());
    assert!(
        TypeChecker::new().check_program(&ast).is_err(),
        "scope storage must not relax affine reference-use checks"
    );
}

#[test]
fn synchronous_host_reentry_preserves_outer_scope_storage() {
    let (rest, ast) = parse_program(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val values = [n];
    (n > 0) then { "reenter" |> println };
    (values, 0) list_get
}
"#,
    )
    .expect("current syntax parses");
    assert!(rest.trim().is_empty());
    let mut checker = TypeChecker::new();
    checker.check_program(&ast).expect("typechecks");
    let checked_ir = build_checked_ir(&ast, &checker).expect("checked IR should build");
    let wat = WasmCodeGen::new()
        .generate_checked(&ast, &checked_ir)
        .expect("generates");
    let wasm = wat::parse_str(wat).unwrap();
    wasmparser::Validator::new().validate_all(&wasm).unwrap();
    let engine = Engine::default();
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(&engine, 0_u32);
    let mut linker = Linker::new(&engine);
    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_write",
            |mut caller: wasmi::Caller<'_, u32>,
             _fd: i32,
             _iovs: i32,
             _len: i32,
             _written: i32|
             -> i32 {
                let run = caller
                    .get_export("run")
                    .unwrap()
                    .into_func()
                    .unwrap()
                    .typed::<i32, i32>(&caller)
                    .unwrap();
                assert_eq!(run.call(&mut caller, 0).unwrap(), 0);
                *caller.data_mut() += 1;
                0
            },
        )
        .unwrap();
    linker
        .func_wrap("wasi_snapshot_preview1", "proc_exit", |_code: i32| {})
        .unwrap();
    let instance = linker.instantiate_and_start(&mut store, &module).unwrap();
    let run = instance.get_typed_func::<i32, i32>(&store, "run").unwrap();
    assert_eq!(run.call(&mut store, 41).unwrap(), 41);
    assert!(
        *store.data() > 0,
        "host callback actually reentered the same export"
    );
}

#[test]
fn heap_replacements_of_an_outer_array_survive_inner_scope_exit_and_leave_the_original() {
    run_i32(
        r#"
record Holder { values: Array<String, 1> }
fun pressure: (n: Int32) -> Int32 = { val scratch = [n, n]; scratch |> list_count }
fun replace: (values: Array<String, 1>) -> Array<String, 1> = {
    (values, 0, "inner" + " value") array_set
}
export fun run: (n: Int32) -> Int32 = {
    val base: Array<String, 1> = ["initial"];
    base { |b|
        val holder = Holder { values: b };
        mut val current: Array<String, 1> = b;
        mut val i = 0;
        (i < 1000) while { current = current |> replace; i |> pressure; i = i + 1; };
        ((holder.values, 0) array_get == "initial") && ((current, 0) array_get == "inner value") then { 1 } else { 0 }
    }
}
"#,
        1,
        1,
    );
}

#[test]
fn fold_inline_shared_heap_input_is_not_changed_and_updates_survive_iteration_compaction() {
    for input in ["() input", "values"] {
        let binding = if input == "values" {
            "val values = () input;"
        } else {
            ""
        };
        let source = format!(
            r#"
fun input: () -> List<Array<String, 1>> = {{
    val item: Array<String, 1> = ["initial"];
    item {{ [it, it] }}
}}
export fun run: (n: Int32) -> Int32 = {{
    {binding}
    ({input}, 0) fold {{ |acc, item|
        val scratch = [0, 0, 0, 0];
        scratch |> list_count;
        val seen_before = (item, 0) array_get == "new value";
        val updated = (item, 0, "new" + " value") array_set;
        val seen_after = (updated, 0) array_get == "new value";
        acc + (seen_before then {{ 10 }} else {{ 0 }}) + (seen_after then {{ 1 }} else {{ 0 }})
    }}
}}
"#
        );
        // Both input elements are one array. No pass changes it, so each pass
        // sees "initial" in it and "new value" in its own update. The input is
        // older than every pass, so a pass exit leaves it where it is.
        run_in_codegen_modes(&source, 2);
    }
}

#[test]
fn fold_inline_reducer_capture_survives_iteration_compaction() {
    run_in_codegen_modes(
        r#"
export fun run: (n: Int32) -> Int32 = {
    ([7, 8], 0, (n >= 0) then {
        val slots: Array<Array<Int32, 1>, 1> = [[0]];
        |sum: Int32, item: Int32| {
            val scratch = [0, 0, 0, 0];
            scratch |> list_count;
            val previous = ((slots, 0) array_get, 0) array_get;
            val next = (slots, 0, [item]) array_set;
            sum + previous + (((next, 0) array_get, 0) array_get)
        }
    } else {
        |sum: Int32, item: Int32| sum + item
    }) fold
}
"#,
        // The Copy array capture is supported for repeated callbacks. The
        // branch-local binding is gone; the closure environment holds the
        // capture, and the closure is older than every pass, so a pass exit
        // leaves both where they are. The capture is never changed, so
        // `previous` stays 0 and each pass adds its own item from the new
        // array: 0 + 0 + 7, then 7 + 0 + 8.
        15,
    );
}

#[test]
fn map_and_filter_leave_shared_inline_input_unchanged_by_updates() {
    for operation in [
        "val selected = () input map { it |> update }; (selected, 0) fold { |total, seen| total + (seen then { 1 } else { 0 }) }",
        "() input filter { it |> update } |> list_count",
    ] {
        let source = format!(
            r#"
fun input: () -> List<Array<String, 1>> = {{
    val item: Array<String, 1> = ["initial"];
    item {{ [it, it] }}
}}
fun update: (item: Array<String, 1>) -> Boolean = {{
    item {{ |it|
        val scratch = [0, 0, 0, 0];
        scratch |> list_count;
        val before = (it, 0) array_get == "new value";
        val updated = (it, 0, "new" + " value") array_set;
        val after = (updated, 0) array_get == "new value";
        before then {{ false }} else {{ after }}
    }}
}}
export fun run: (n: Int32) -> Int32 = {{
    {operation}
}}
"#
        );
        // Both elements are one array that no update changes: every call
        // sees the original and its own update.
        run_in_codegen_modes(&source, 2);
    }
}
