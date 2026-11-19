//! A top-level function defined by the program shadows a compiler-registered
//! builtin of the same name. Every call form resolves to the user definition,
//! while code from other modules that was written against the builtin keeps
//! the builtin.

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
// identity
// ---------------------------------------------------------------------------

fn identity_program(call: &str) -> String {
    format!(
        r#"
fun identity: (x: Int32) -> Int32 = {{
    x + 100
}}

export fun main: () -> Int32 = {{
    {call}
}}
"#
    )
}

#[test]
fn user_identity_wins_in_every_call_form() {
    for call in ["(1) identity", "1 identity", "1 |> identity"] {
        assert_eq!(run_main(&identity_program(call)), 101, "call form: {call}");
    }
}

#[test]
fn user_identity_with_a_different_signature_is_called() {
    let source = r#"
fun identity: (left: Int32, right: Int32) -> Int32 = {
    left * 10 + right
}

export fun main: () -> Int32 = {
    (4, 2) identity
}
"#;
    assert_eq!(run_main(source), 42);
}

#[test]
fn user_identity_taking_a_string_returns_its_own_result() {
    let source = r#"
fun identity: (s: String) -> Int32 = {
    (s) string_length
}

export fun main: () -> Int32 = {
    ("four") identity
}
"#;
    assert_eq!(run_main(source), 4);
}

#[test]
fn user_generic_identity_is_called() {
    let source = r#"
fun identity: <T>(first: T, second: T) -> T = {
    second
}

export fun main: () -> Int32 = {
    (1, 7) identity
}
"#;
    assert_eq!(run_main(source), 7);
}

#[test]
fn user_identity_passed_as_a_value_is_called() {
    let source = r#"
fun identity: (x: Int32) -> Int32 = {
    x + 100
}

fun apply_to_one: (f: Int32 -> Int32) -> Int32 = {
    (1) f
}

export fun main: () -> Int32 = {
    (identity) apply_to_one
}
"#;
    assert_eq!(run_main(source), 101);
}

#[test]
fn identity_without_a_user_definition_is_still_the_builtin() {
    let source = r#"
export fun main: () -> Int32 = {
    (5) identity
}
"#;
    assert_eq!(run_main(source), 5);
}

// ---------------------------------------------------------------------------
// map, filter, fold
// ---------------------------------------------------------------------------

#[test]
fn user_map_wins_in_every_call_form() {
    let definition = r#"
fun map: (x: Int32) -> Int32 = {
    x * 2
}
"#;
    for call in ["(3) map", "3 map", "3 |> map"] {
        let source = format!("{definition}\nexport fun main: () -> Int32 = {{\n    {call}\n}}\n");
        assert_eq!(run_main(&source), 6, "call form: {call}");
    }
}

#[test]
fn user_map_with_container_like_arguments_is_called() {
    let source = r#"
fun map: (xs: List<Int32>, offset: Int32) -> Int32 = {
    (xs) list_length + offset
}

export fun main: () -> Int32 = {
    ([1, 2, 3], 10) map
}
"#;
    assert_eq!(run_main(source), 13);
}

#[test]
fn user_map_with_a_function_last_parameter_accepts_a_scoped_verb_clause() {
    let source = r#"
fun map: (n: Int32, f: Int32 -> Int32) -> Int32 = {
    (n) f + 1000
}

export fun main: () -> Int32 = {
    5 map { it * 2 }
}
"#;
    assert_eq!(run_main(source), 1010);
}

#[test]
fn user_map_with_a_function_last_parameter_accepts_a_lambda_argument() {
    let source = r#"
fun map: (n: Int32, f: Int32 -> Int32) -> Int32 = {
    (n) f + 1000
}

export fun main: () -> Int32 = {
    (5, |x| x * 2) map
}
"#;
    assert_eq!(run_main(source), 1010);
}

#[test]
fn user_generic_map_is_called() {
    let source = r#"
fun map: <T>(first: T, second: T) -> T = {
    second
}

export fun main: () -> Int32 = {
    (1, 9) map
}
"#;
    assert_eq!(run_main(source), 9);
}

#[test]
fn user_map_passed_as_a_value_is_called() {
    let source = r#"
fun map: (x: Int32) -> Int32 = {
    x * 2
}

fun apply_to_four: (f: Int32 -> Int32) -> Int32 = {
    (4) f
}

export fun main: () -> Int32 = {
    (map) apply_to_four
}
"#;
    assert_eq!(run_main(source), 8);
}

#[test]
fn user_filter_wins_in_every_call_form() {
    let two_args = r#"
fun filter: (left: Int32, right: Int32) -> Int32 = {
    left - right
}

export fun main: () -> Int32 = {
    (10, 3) filter
}
"#;
    assert_eq!(run_main(two_args), 7);

    let one_arg = r#"
fun filter: (x: Int32) -> Int32 = {
    x + 1
}

export fun main: () -> Int32 = {
    (1) filter + (2 |> filter) + (3 filter)
}
"#;
    assert_eq!(run_main(one_arg), 9);
}

#[test]
fn user_filter_with_a_function_last_parameter_accepts_a_scoped_verb_clause() {
    let source = r#"
fun filter: (n: Int32, keep: Int32 -> Boolean) -> Int32 = {
    (n) keep then {
        n
    } else {
        0
    }
}

export fun main: () -> Int32 = {
    7 filter { it > 3 }
}
"#;
    assert_eq!(run_main(source), 7);
}

#[test]
fn user_fold_wins_in_every_call_form() {
    let three_args = r#"
fun fold: (a: Int32, b: Int32, c: Int32) -> Int32 = {
    a * 100 + b * 10 + c
}

export fun main: () -> Int32 = {
    (1, 2, 3) fold
}
"#;
    assert_eq!(run_main(three_args), 123);

    let one_arg = r#"
fun fold: (x: Int32) -> Int32 = {
    x + 1
}

export fun main: () -> Int32 = {
    (1) fold + (2 |> fold) + (3 fold)
}
"#;
    assert_eq!(run_main(one_arg), 9);
}

#[test]
fn user_fold_with_a_function_last_parameter_accepts_a_scoped_verb_clause() {
    let source = r#"
fun fold: (start: Int32, step: Int32, f: Int32 -> Int32) -> Int32 = {
    start + step + (start) f
}

export fun main: () -> Int32 = {
    (1, 10) fold { it * 100 }
}
"#;
    assert_eq!(run_main(source), 111);
}

#[test]
fn user_generic_fold_and_filter_are_called() {
    let source = r#"
fun fold: <T>(a: T, b: T, c: T) -> T = {
    c
}

fun filter: <T>(a: T, b: T) -> T = {
    a
}

export fun main: () -> Int32 = {
    (1, 2, 3) fold + (4, 5) filter
}
"#;
    assert_eq!(run_main(source), 7);
}

#[test]
fn builtin_list_operations_work_when_no_user_definition_exists() {
    let source = r#"
export fun main: () -> Int32 = {
    val doubled = ([1, 2, 3], |x| x * 2) map
    val big = (doubled, |x| x > 2) filter
    (big, 0, |acc, x| acc + x) fold
}
"#;
    assert_eq!(run_main(source), 10);
}

#[test]
fn builtin_scoped_verb_clauses_work_when_no_user_definition_exists() {
    let source = r#"
export fun main: () -> Int32 = {
    [1, 2, 3] map { it * 2 } filter { it > 2 } |> list_length
}
"#;
    assert_eq!(run_main(source), 2);
}

// ---------------------------------------------------------------------------
// Code from other modules keeps the builtin
// ---------------------------------------------------------------------------

#[test]
fn std_list_sum_keeps_the_builtin_fold_when_the_program_defines_fold() {
    let source = r#"
import std.list.{list_sum}

fun fold: (a: Int32, b: Int32, c: Int32) -> Int32 = {
    a * 100 + b * 10 + c
}

export fun main: () -> Int32 = {
    val total = ([1, 2, 3, 4]) list_sum
    total * 1000 + (1, 2, 3) fold
}
"#;
    assert_eq!(run_main(source), 10_123);
}

#[test]
fn std_string_lines_keeps_the_builtin_map_when_the_program_defines_map() {
    let source = r#"
import std.string.{string_lines}

fun map: (x: Int32) -> Int32 = {
    x * 2
}

export fun main: () -> Int32 = {
    val lines = ("a\r\nb\r\nc") string_lines
    (lines) list_length * 100 + (3) map
}
"#;
    assert_eq!(run_main(source), 306);
}

// ---------------------------------------------------------------------------
// Builtins that are WebAssembly functions of the runtime
// ---------------------------------------------------------------------------

#[test]
fn user_functions_shadow_runtime_builtins_of_the_same_name() {
    let source = r#"
fun max: (a: Int32, b: Int32) -> Int32 = {
    a * 10 + b
}

fun min: (a: Int32, b: Int32) -> Int32 = {
    a - b
}

fun abs: (x: Int32) -> Int32 = {
    x + 1000
}

fun not: (x: Int32) -> Int32 = {
    x + 1
}

fun tail: (x: Int32) -> Int32 = {
    x + 2
}

fun list_get: (a: Int32, b: Int32) -> Int32 = {
    a + b
}

export fun main: () -> Int32 = {
    val m = (1, 2) max
    val n = (9, 4) min
    val a = (5) abs
    val t = 5 |> not
    val l = 7 tail
    val g = (3, 4) list_get
    m + n * 100 + a + t * 10000 + l * 1000000 + g * 100000000
}
"#;
    // 12 + 500 + 1005 + 60000 + 9000000 + 700000000
    assert_eq!(run_main(source), 709_061_517);
}

#[test]
fn user_recursive_function_named_like_a_builtin_calls_itself() {
    let source = r#"
fun factorial: (n: Int32) -> Int32 = {
    n <= 1 then {
        100
    } else {
        n * ((n - 1) factorial)
    }
}

export fun main: () -> Int32 = {
    (3) factorial
}
"#;
    assert_eq!(run_main(source), 600);
}

#[test]
fn user_generic_function_named_like_a_builtin_is_specialized() {
    let source = r#"
fun max: <T>(first: T, second: T) -> T = {
    second
}

export fun main: () -> Int32 = {
    (1, 9) max
}
"#;
    assert_eq!(run_main(source), 9);
}

#[test]
fn user_function_named_like_a_builtin_works_as_a_value_and_in_a_pipe() {
    let source = r#"
fun max: (a: Int32, b: Int32) -> Int32 = {
    a * 10 + b
}

fun abs: (x: Int32) -> Int32 = {
    x + 1000
}

fun apply_to_five: (f: Int32 -> Int32) -> Int32 = {
    (5) f
}

export fun main: () -> Int32 = {
    ((abs) apply_to_five) + (7 |> abs) + ((1, 2) max)
}
"#;
    assert_eq!(run_main(source), 1005 + 1007 + 12);
}

#[test]
fn local_binding_named_like_a_shadowing_function_keeps_its_value() {
    let source = r#"
fun max: (a: Int32, b: Int32) -> Int32 = {
    a * 10 + b
}

fun pick: (max: Int32) -> Int32 = {
    val abs = max + 1
    abs
}

export fun main: () -> Int32 = {
    (4) pick + ((1, 2) max)
}
"#;
    assert_eq!(run_main(source), 5 + 12);
}

#[test]
fn exported_function_named_like_a_builtin_keeps_its_host_name() {
    let source = r#"
fun helper: (a: Int32, b: Int32) -> Int32 = {
    (a, b) max
}

export fun max: (a: Int32, b: Int32) -> Int32 = {
    a * 10 + b
}

export fun main: () -> Int32 = {
    (3, 4) helper
}
"#;
    let wasm = compile(source).unwrap_or_else(|err| panic!("{err}"));
    let (mut store, instance) = instantiate(&wasm);
    let max = instance
        .get_typed_func::<(i32, i32), i32>(&store, "max")
        .expect("the host sees the export under its source name");
    assert_eq!(max.call(&mut store, (1, 2)).expect("call max"), 12);
    let main = instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main export");
    assert_eq!(main.call(&mut store, ()).expect("call main"), 34);
}

#[test]
fn index_access_calls_the_users_list_get() {
    // Section 5.13 rule 9: the get function is resolved in the function
    // namespace, so `xs[i]` is `(xs, i) list_get` and finds the program's
    // own definition.
    let source = r#"
fun list_get: (xs: List<Int32>, i: Int32) -> Int32 = {
    500 + i
}

export fun main: () -> Int32 = {
    val xs = [10, 20, 30]
    xs[2]
}
"#;
    assert_eq!(run_main(source), 502);
}

#[test]
fn index_access_without_a_user_list_get_is_the_builtin() {
    let source = r#"
export fun main: () -> Int32 = {
    val xs = [10, 20, 30]
    xs[2]
}
"#;
    assert_eq!(run_main(source), 30);
}

#[test]
fn std_functions_keep_the_runtime_builtins_when_the_program_shadows_them() {
    // `list_take` uses `list_length`, `min`, `list_append` and `xs[i]` of the
    // runtime. The program replaces three of them with unrelated functions.
    let source = r#"
import std.list.{list_take, list_sum}

fun list_get: (a: Int32, b: Int32) -> Int32 = {
    a + b
}

fun list_length: (x: Int32) -> Int32 = {
    x * 2
}

fun min: (a: Int32, b: Int32) -> Int32 = {
    a - b
}

export fun main: () -> Int32 = {
    val taken = ([10, 20, 30], 2) list_take
    ((taken) list_sum) * 100 + ((7, 3) min) + ((5) list_length) * 10000 + ((1, 2) list_get) * 1000000
}
"#;
    assert_eq!(run_main(source), 3_000 + 4 + 100_000 + 3_000_000);
}

#[test]
fn imported_function_named_like_a_builtin_shadows_it() {
    let wasm = compile_with_modules(
        r#"
import helper.{max}

export fun main: () -> Int32 = {
    (3, 4) max
}
"#,
        &[(
            "helper",
            "pub fun max: (a: Int32, b: Int32) -> Int32 = { a * 10 + b }",
        )],
    )
    .unwrap_or_else(|err| panic!("{err}"));
    let (mut store, instance) = instantiate(&wasm);
    let main = instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main export");
    assert_eq!(main.call(&mut store, ()).expect("call main"), 34);
}

#[test]
fn functions_named_like_runtime_helpers_and_wasi_imports_compile() {
    let source = r#"
fun allocate: (n: Int32) -> Int32 = {
    n + 1
}

fun fd_write: (a: Int32, b: Int32) -> Int32 = {
    a * 10 + b
}

fun string_concat: (a: Int32) -> Int32 = {
    a + 5
}

fun arena_alloc: (a: Int32) -> Int32 = {
    a + 6
}

export fun main: () -> Int32 = {
    val s = "kept" + " runtime"
    ((1) allocate) + ((2, 3) fd_write) + ((1) string_concat) + ((1) arena_alloc) + (s |> string_length)
}
"#;
    assert_eq!(run_main(source), 2 + 23 + 6 + 7 + 12);
}

#[test]
fn only_a_shadowing_function_is_emitted_under_a_different_name() {
    let plain = compile_to_wat(
        r#"
fun my_max: (a: Int32, b: Int32) -> Int32 = {
    (a, b) max
}

export fun main: () -> Int32 = {
    (3, 4) my_max
}
"#,
        &[],
    )
    .unwrap_or_else(|err| panic!("{err}"));
    assert!(
        !plain.contains("__restrict_user@"),
        "no function is renamed"
    );
    assert!(plain.contains("(func $my_max"));

    let shadowing = compile_to_wat(
        r#"
fun max: (a: Int32, b: Int32) -> Int32 = {
    a * 10 + b
}

fun my_min: (a: Int32, b: Int32) -> Int32 = {
    a - b
}

export fun main: () -> Int32 = {
    ((3, 4) max) + ((9, 4) my_min)
}
"#,
        &[],
    )
    .unwrap_or_else(|err| panic!("{err}"));
    assert!(shadowing.contains("(func $__restrict_user@max"));
    assert!(shadowing.contains("(func $max "), "the runtime keeps `max`");
    assert!(
        shadowing.contains("(func $my_min"),
        "other names are unchanged"
    );
}

#[test]
fn every_runtime_name_can_be_shadowed_by_a_program_function() {
    for name in restrict_lang::codegen::RESERVED_WAT_FUNCTION_NAMES {
        let source = format!(
            r#"
fun {name}: (x: Int32) -> Int32 = {{
    x + 41
}}

export fun main: () -> Int32 = {{
    (1) {name}
}}
"#
        );
        let wasm = compile(&source).unwrap_or_else(|err| panic!("shadowing '{name}': {err}"));
        let (mut store, instance) = instantiate(&wasm);
        let main = instance
            .get_typed_func::<(), i32>(&store, "main")
            .expect("main export");
        assert_eq!(
            main.call(&mut store, ()).expect("call main"),
            42,
            "shadowing '{name}'"
        );
    }
}

#[test]
fn every_runtime_name_can_be_shadowed_and_exported() {
    for name in restrict_lang::codegen::RESERVED_WAT_FUNCTION_NAMES {
        let source = format!(
            r#"
export fun {name}: (x: Int32) -> Int32 = {{
    x + 41
}}

export fun main: () -> Int32 = {{
    (1) {name}
}}
"#
        );
        let wasm = compile(&source).unwrap_or_else(|err| panic!("shadowing '{name}': {err}"));
        let (mut store, instance) = instantiate(&wasm);
        let export = instance
            .get_typed_func::<i32, i32>(&store, name)
            .unwrap_or_else(|err| panic!("export '{name}': {err}"));
        assert_eq!(export.call(&mut store, 1).expect("call export"), 42);
    }
}

#[test]
fn method_and_top_level_function_with_the_same_builtin_name_stay_separate() {
    let source = r#"
record Score { value: Int32 }

impl Score {
    fun max: (self: Score, i: Int32) -> Int32 = {
        self.value + i
    }
}

fun max: (a: Int32, b: Int32) -> Int32 = {
    a * 10 + b
}

export fun main: () -> Int32 = {
    val s = Score { value: 5 }
    ((s, 1) max) + ((1, 2) max)
}
"#;
    assert_eq!(run_main(source), 6 + 12);
}
