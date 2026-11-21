//! A payload-free variant is a value without `()`: `Level::Info` is
//! `() Level::Info`. Each position below is run in Wasm in both spellings and
//! the results must agree.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{
    check_v001_release_surface, parse_program, TypeChecker, WasmCodeGen, WasmTargetProfile,
};
use wasmi::{Caller, Engine, Linker, Module, Store};

fn check(source: &str) -> Result<(), String> {
    let (remaining, program) =
        parse_program(source).map_err(|err| format!("parse failed: {err:?}\n{source}"))?;
    assert!(
        remaining.trim().is_empty(),
        "unparsed trailing input: {remaining:?}"
    );
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .map_err(|err| err.to_string())
}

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

/// Runs `template` with the variant spelled bare and with `()`, and returns
/// the shared result. `LEVEL_INFO` / `OPT_NONE` mark where the variant goes.
fn same_both_ways(template: &str, export_name: &str) -> i32 {
    let bare = template
        .replace("MODE_FAST", "Mode::Fast")
        .replace("MODE_SAFE", "Mode::Safe")
        .replace("LEVEL_INFO", "Level::Info")
        .replace("OPT_NONE", "Option::None");
    let unit = template
        .replace("MODE_FAST", "() Mode::Fast")
        .replace("MODE_SAFE", "() Mode::Safe")
        .replace("LEVEL_INFO", "() Level::Info")
        .replace("OPT_NONE", "() Option::None");
    let from_bare = call_export_i32(&bare, export_name);
    let from_unit = call_export_i32(&unit, export_name);
    assert_eq!(from_bare, from_unit, "bare and `()` forms differ");
    from_bare
}

const LEVEL: &str = r#"
enum Level {
    Info,
    Warn(Int32),
    Error
}

enum Mode {
    Fast,
    Safe
}

record Entry {
    level: Level,
    code: Int32
}

fun rank: (level: Level) -> Int32 = {
    level match {
        Level::Info => { 1 }
        Level::Warn(n) => { 10 + n }
        Level::Error => { 100 }
    }
}

fun describe: (level: Level, bonus: Int32) -> Int32 = {
    (level rank) + bonus
}

fun is_none: (value: Option<Int32>) -> Int32 = {
    value match {
        Some(inner) => { inner }
        None => { -1 }
    }
}

"#;

fn with_level(body: &str) -> String {
    format!("{LEVEL}{body}")
}

#[test]
fn bare_variant_as_val_initializer() {
    let source = with_level(
        r#"
export fun run: () -> Int32 = {
    val level = LEVEL_INFO
    level rank
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), 1);
}

#[test]
fn bare_none_as_annotated_val_initializer() {
    let source = with_level(
        r#"
export fun run: () -> Int32 = {
    val none: Option<Int32> = OPT_NONE
    none is_none
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), -1);
}

#[test]
fn bare_variant_as_pipe_object_and_direct_osv_object() {
    let source = with_level(
        r#"
export fun run: () -> Int32 = {
    val piped = LEVEL_INFO |> rank
    val direct = LEVEL_INFO rank
    piped * 10 + direct
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), 11);
}

#[test]
fn bare_variant_inside_argument_tuple() {
    let source = with_level(
        r#"
export fun run: () -> Int32 = {
    (LEVEL_INFO, 3) |> describe
}

export fun run_direct: () -> Int32 = {
    (LEVEL_INFO, 4) describe
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), 4);
    assert_eq!(same_both_ways(&source, "run_direct"), 5);
}

#[test]
fn bare_variant_in_then_else_branches() {
    let source = with_level(
        r#"
fun pick: (found: Boolean) -> Option<Int32> = {
    found then { 80 Option::Some } else { OPT_NONE }
}

export fun run: () -> Int32 = {
    val port = (true) pick
    val missing = (false) pick
    (port is_none) + (missing is_none)
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), 79);

    let user_enum = with_level(
        r#"
fun pick: (found: Boolean) -> Level = {
    found then { LEVEL_INFO } else { LEVEL_INFO }
}

export fun run: () -> Int32 = {
    (true) pick rank
}
"#,
    );
    assert_eq!(same_both_ways(&user_enum, "run"), 1);
}

#[test]
fn bare_variant_as_match_scrutinee() {
    let source = with_level(
        r#"
export fun run: () -> Int32 = {
    LEVEL_INFO match {
        Level::Info => { 7 }
        Level::Warn(n) => { n }
        Level::Error => { 9 }
    }
}

export fun run_none: () -> Int32 = {
    val none: Option<Int32> = OPT_NONE
    none match {
        Some(inner) => { inner }
        None => { 5 }
    }
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), 7);
    assert_eq!(same_both_ways(&source, "run_none"), 5);
}

#[test]
fn bare_variant_in_equality_comparison() {
    let source = with_level(
        r#"
export fun run: () -> Int32 = {
    val mode = MODE_FAST
    (mode == MODE_FAST) then { 1 } else { 0 }
}

export fun run_ne: () -> Int32 = {
    val mode = MODE_SAFE
    (mode == MODE_FAST) then { 1 } else { 0 }
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), 1);
    assert_eq!(same_both_ways(&source, "run_ne"), 0);
}

#[test]
fn bare_variant_in_list_literal() {
    let source = with_level(
        r#"
export fun run: () -> Int32 = {
    val levels = [LEVEL_INFO, Level::Error]
    (levels, 0) list_get rank
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), 1);
}

#[test]
fn bare_variant_in_record_initializer() {
    let source = with_level(
        r#"
export fun run: () -> Int32 = {
    val entry = Entry { level: LEVEL_INFO, code: 7 }
    entry { (it.level rank) * 100 + it.code }
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), 107);
}

#[test]
fn bare_none_after_fallback_return() {
    let source = with_level(
        r#"
fun first_of: (xs: List<Int32>) -> Option<Int32> = {
    val head = xs |> list_head ?? return OPT_NONE
    head Option::Some
}

export fun run: () -> Int32 = {
    val empty: List<Int32> = []
    val full = [4, 5]
    ((empty first_of) is_none) * 100 + (full first_of is_none)
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), -96);
}

#[test]
fn bare_variant_as_function_result() {
    let source = with_level(
        r#"
fun default_level: () -> Level = {
    LEVEL_INFO
}

fun nothing: () -> Option<Int32> = {
    OPT_NONE
}

fun early: (flag: Boolean) -> Level = {
    flag then { return LEVEL_INFO }
    Level::Error
}

export fun run: () -> Int32 = {
    ((() default_level) rank) + ((() nothing) is_none) + ((true) early rank)
}
"#,
    );
    assert_eq!(same_both_ways(&source, "run"), 1);
}

#[test]
fn payload_variant_without_payload_is_rejected_with_guidance() {
    let bare = with_level(
        r#"
export fun run: () -> Int32 = {
    val level = Level::Warn
    level rank
}
"#,
    );
    let err = check(&bare).expect_err("a payload variant cannot be written bare");
    assert!(
        err.contains("Level::Warn") && err.contains("carries a payload"),
        "unexpected error: {err}"
    );
    assert!(
        err.contains("value Level::Warn"),
        "the error should show how to write it: {err}"
    );

    for variant in ["Option::Some", "Result::Ok", "Result::Err"] {
        let source =
            format!("export fun run: () -> Int32 = {{\n    val x = {variant}\n    0\n}}\n");
        let err = check(&source).expect_err("a built-in payload variant cannot be written bare");
        assert!(
            err.contains(variant) && err.contains(&format!("value {variant}")),
            "unexpected error for {variant}: {err}"
        );
    }
}

#[test]
fn bare_none_without_expected_type_keeps_the_option_type_error() {
    let source = r#"
export fun run: () -> Int32 = {
    val none = Option::None
    0
}
"#;
    let bare_err = check(source).expect_err("bare Option::None needs an expected type");
    let unit_err = check(&source.replace("Option::None", "() Option::None"))
        .expect_err("`() Option::None` needs an expected type");
    assert_eq!(bare_err, unit_err);
    assert!(
        bare_err.contains("Option::None requires an expected Option type"),
        "unexpected error: {bare_err}"
    );
}

#[test]
fn passing_an_argument_to_a_payload_free_variant_is_still_an_error() {
    for call in ["3 Level::Info", "3 |> Level::Info", "(3) Level::Info"] {
        let source = with_level(&format!(
            "export fun run: () -> Int32 = {{\n    val level = {call}\n    level rank\n}}\n"
        ));
        let err = check(&source).expect_err(&format!("`{call}` must be rejected"));
        assert!(
            err.to_lowercase().contains("arity")
                || err.contains("expected 0")
                || err.contains("takes"),
            "unexpected error for `{call}`: {err}"
        );
    }
}

#[test]
fn bare_variants_compile_through_the_checked_ir_path() {
    // The CLI builds Checked IR and generates from it; the bare form must take
    // the same path as `() Level::Info`.
    let template = with_level(
        r#"
export fun run: () -> Int32 = {
    val level = LEVEL_INFO
    val none: Option<Int32> = OPT_NONE
    (level rank) + (none is_none)
}
"#,
    );
    let mut wats = Vec::new();
    for (info, none) in [
        ("Level::Info", "Option::None"),
        ("() Level::Info", "() Option::None"),
    ] {
        let source = template
            .replace("LEVEL_INFO", info)
            .replace("OPT_NONE", none);
        let (_, program) = parse_program(&source).expect("parse");
        let mut checker = TypeChecker::new();
        checker.check_program(&program).expect("type check");
        let checked = restrict_lang::ir::builder::build_checked_ir(&program, &checker)
            .expect("checked IR should build");
        let wat = WasmCodeGen::new()
            .with_target_profile(WasmTargetProfile::WasiP1)
            .generate_checked(&program, &checked)
            .expect("checked codegen");
        wats.push(wat);
    }
    assert_eq!(
        wats[0], wats[1],
        "bare and `()` forms must generate the same code"
    );
}
