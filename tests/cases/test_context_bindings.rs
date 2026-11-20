use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{parse_program, TypeChecker, WasmCodeGen, WasmTargetProfile};
use wasmi::{Engine, Linker, Module, Store};

fn type_check(input: &str) -> Result<(), String> {
    let (remaining, program) = parse_program(input).map_err(|e| format!("Parse error: {:?}", e))?;
    if !remaining.trim().is_empty() {
        return Err(format!("Unparsed input remaining: {:?}", remaining));
    }

    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .map_err(|e| format!("Type error: {}", e))
}

#[test]
fn context_binding_is_available_in_body() {
    let input = r#"
context Config {
    limit: Int32
}

fun main: () -> Int32 = {
    val source = 41;
    with Config { limit: source } {
        limit + 1
    }
}
"#;

    type_check(input).expect("context binding should be scoped into the with body");
}

#[test]
fn context_binding_supplies_expected_type_to_empty_collection() {
    let input = r#"
context Bucket {
    items: List<Int32>
}

fun main: () -> List<Int32> = {
    with Bucket { items: [] } {
        items
    }
}
"#;

    type_check(input).expect("context field type should infer empty collection bindings");
}

#[test]
fn context_binding_rejects_unknown_field() {
    let input = r#"
context Config {
    limit: Int32
}

fun main: () -> Int32 = {
    with Config { missing: 1 } {
        1
    }
}
"#;

    let err = type_check(input).expect_err("unknown context fields should be rejected");
    assert!(
        err.contains("Unknown field missing in record Config"),
        "unexpected error: {err}"
    );
}

#[test]
fn context_binding_rejects_type_mismatch() {
    let input = r#"
context Config {
    limit: Int32
}

fun main: () -> Int32 = {
    with Config { limit: "slow" } {
        limit
    }
}
"#;

    let err = type_check(input).expect_err("context field bindings should be type checked");
    assert!(err.contains("Type mismatch"), "unexpected error: {err}");
}

fn run_context_program(source: &str, expected: i32) {
    let (remaining, program) = parse_program(source).expect("context program parses");
    assert!(remaining.trim().is_empty(), "remaining source: {remaining}");
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .expect("context program typechecks");
    let checked_ir = build_checked_ir(&program, &checker).expect("checked IR should build");
    let wat = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .generate_checked(&program, &checked_ir)
        .expect("context program generates");
    let wasm = wat::parse_str(&wat).expect("context program is valid WAT");
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .expect("context program is valid Wasm");
    let engine = Engine::default();
    let module = Module::new(&engine, &wasm).expect("context module loads");
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .expect("context module instantiates");
    let run = instance
        .get_typed_func::<(), i32>(&store, "run")
        .expect("run export exists");
    for _ in 0..3 {
        assert_eq!(
            run.call(&mut store, ()).expect("context program runs"),
            expected
        );
    }
}

#[test]
fn context_shadow_preserves_outer_heap_binding() {
    run_context_program(
        r#"
context Config { text: String }
export fun run: () -> Int32 = {
    val text = "outer" + " value";
    val inner = with Config { text: "inner" + " value" } {
        (text == "inner value") then { 1 } else { 0 }
    };
    (text == "outer value") then { inner + 1 } else { 0 }
}
"#,
        2,
    );
}

#[test]
fn context_shadow_keeps_distinct_wasm_types() {
    run_context_program(
        r#"
context Config { value: String }
export fun run: () -> Int32 = {
    val value: Float64 = 42.5;
    val inner = with Config { value: "inner" + " value" } {
        (value == "inner value") then { 1 } else { 0 }
    };
    (value == 42.5) then { inner + 1 } else { 0 }
}
"#,
        2,
    );
}

#[test]
fn nested_context_shadows_restore_each_enclosing_binding() {
    run_context_program(
        r#"
context Config { limit: Int32 }
export fun run: () -> Int32 = {
    val limit = 1;
    val nested = with Config { limit: 2 } {
        val inner = with Config { limit: 3 } { limit };
        limit * 10 + inner
    };
    limit * 100 + nested
}
"#,
        123,
    );
}

#[test]
fn context_initializers_all_read_the_enclosing_environment() {
    run_context_program(
        r#"
context Pair { left: Int32, right: Int32 }
export fun run: () -> Int32 = {
    val left = 1;
    val right = 2;
    val swapped = with Pair { left: right, right: left } { left * 10 + right };
    right * 1000 + left * 100 + swapped
}
"#,
        2121,
    );
}

#[test]
fn context_initializers_keep_heap_values_across_nested_scopes() {
    run_context_program(
        r#"
context Config { text: String, score: Int32 }
export fun run: () -> Int32 = {
    with Config {
        text: "kept" + " value",
        score: with Arena { val scratch = "temporary" + " value"; 7 }
    } {
        (text == "kept value") then { score } else { 0 }
    }
}
"#,
        7,
    );
}

#[test]
fn escaped_closure_captures_the_context_shadow() {
    run_context_program(
        r#"
context Config { text: String }
export fun run: () -> Int32 = {
    val text = "outer" + " value";
    val action: (Int32) -> String = with Config { text: "inner" + " value" } {
        |unused: Int32| text
    };
    val waste = ["temporary" + " value"];
    waste |> list_count;
    val actual = 0 |> action;
    val inner = (actual == "inner value") then { 1 } else { 0 };
    (text == "outer value") then { inner + 1 } else { 0 }
}
"#,
        2,
    );
}

#[test]
fn context_inside_closure_shadows_and_restores_a_capture() {
    run_context_program(
        r#"
context Config { limit: Int32 }
export fun run: () -> Int32 = {
    val limit = 40;
    val action: (Int32) -> Int32 = |input: Int32| {
        val inner = with Config { limit: input } { limit };
        limit + inner
    };
    2 |> action
}
"#,
        42,
    );
}

#[test]
fn context_storage_survives_initializer_generic_specialization() {
    run_context_program(
        r#"
context Config { limit: Int32 }
fun pass: <T>(value: T) -> T = { value }
export fun run: () -> Int32 = {
    val limit = 40;
    val inner = with Config { limit: 2 |> pass } { limit };
    limit + inner
}
"#,
        42,
    );
}

#[test]
fn context_storage_does_not_collide_with_source_identifiers() {
    run_context_program(
        r#"
context Config { limit: Int32 }
export fun run: () -> Int32 = {
    val __context_0_limit = 40;
    val inner = with Config { limit: 2 } { limit };
    __context_0_limit + inner
}
"#,
        42,
    );
}
