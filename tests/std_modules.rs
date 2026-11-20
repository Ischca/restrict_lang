use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::module::{
    resolve_program_imports_with_base_dir, resolve_program_imports_with_module_source_map,
    ModuleResolver,
};
use restrict_lang::{
    check_v001_release_surface, parse_program, Program, TypeChecker, WasmCodeGen,
    WasmOptimizationLevel, WasmTargetProfile,
};
use wasmi::{Caller, Engine, Instance, Linker, Memory, Module, Store};

#[derive(Default)]
struct CapturedIo {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn parse_complete(source: &str) -> Program {
    let (remaining, program) = parse_program(source)
        .unwrap_or_else(|err| panic!("source should parse: {err:?}\n{source}"));
    assert!(
        remaining.trim().is_empty(),
        "source should parse completely, remaining: {remaining:?}"
    );
    program
}

fn compile_with_std_to_wasm_profile(
    source: &str,
    base_dir: Option<&std::path::Path>,
    profile: WasmTargetProfile,
) -> Result<Vec<u8>, String> {
    compile_with_std_to_wasm_options(source, base_dir, profile, WasmOptimizationLevel::None)
}

fn compile_with_std_to_wasm_options(
    source: &str,
    base_dir: Option<&std::path::Path>,
    profile: WasmTargetProfile,
    opt_level: WasmOptimizationLevel,
) -> Result<Vec<u8>, String> {
    let program = parse_complete(source);
    let resolved = resolve_program_imports_with_base_dir(program, base_dir)
        .map_err(|err| format!("Module resolution error: {err}"))?;

    let mut checker = TypeChecker::new();
    checker
        .check_program(&resolved)
        .map_err(|err| format!("Type error: {err}"))?;

    check_v001_release_surface(&resolved, &checker)
        .map_err(|err| format!("Release surface error: {err}"))?;

    let mut codegen = WasmCodeGen::new()
        .with_target_profile(profile)
        .with_optimization_level(opt_level);
    let checked_ir =
        build_checked_ir(&resolved, &checker).map_err(|e| format!("Checked IR error: {e:?}"))?;
    let wat = codegen
        .generate_checked(&resolved, &checked_ir)
        .map_err(|err| format!("Codegen error: {err}"))?;

    let wasm = wat::parse_str(&wat).map_err(|err| format!("WAT parse error: {err}\n\n{wat}"))?;
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .map_err(|err| format!("Wasm validation error: {err}\n\n{wat}"))?;
    Ok(wasm)
}

fn compile_with_std_to_wasm(source: &str) -> Vec<u8> {
    let outside_repo = std::env::temp_dir();
    compile_with_std_to_wasm_profile(source, Some(&outside_repo), WasmTargetProfile::WasiP1)
        .unwrap_or_else(|err| panic!("compilation failed: {err}\n\nsource:\n{source}"))
}

fn read_i32(memory: Memory, caller: &Caller<'_, CapturedIo>, offset: i32) -> Result<i32, i32> {
    let mut bytes = [0; 4];
    memory
        .read(caller, offset as usize, &mut bytes)
        .map_err(|_| 1)?;
    Ok(i32::from_le_bytes(bytes))
}

fn capture_fd_write(
    mut caller: Caller<'_, CapturedIo>,
    fd: i32,
    iovs: i32,
    iovs_len: i32,
    nwritten: i32,
) -> i32 {
    let Some(memory) = caller
        .get_export("memory")
        .and_then(|export| export.into_memory())
    else {
        return 1;
    };

    let mut written = 0usize;
    let mut captured = Vec::new();
    for i in 0..iovs_len {
        let iov = iovs + (i * 8);
        let base = match read_i32(memory, &caller, iov) {
            Ok(base) => base,
            Err(errno) => return errno,
        };
        let len = match read_i32(memory, &caller, iov + 4) {
            Ok(len) => len,
            Err(errno) => return errno,
        };

        let mut bytes = vec![0; len as usize];
        if memory.read(&caller, base as usize, &mut bytes).is_err() {
            return 1;
        }
        written += bytes.len();
        captured.extend(bytes);
    }

    match fd {
        1 => caller.data_mut().stdout.extend(captured),
        2 => caller.data_mut().stderr.extend(captured),
        _ => return 8,
    }

    if nwritten != 0 {
        let bytes = (written as i32).to_le_bytes();
        if memory
            .write(&mut caller, nwritten as usize, &bytes)
            .is_err()
        {
            return 1;
        }
    }

    0
}

fn instantiate_wasm(wasm: &[u8]) -> (Store<CapturedIo>, Instance) {
    let engine = Engine::default();
    let module = Module::new(&engine, wasm).expect("wasmi should load validated wasm");
    let mut store = Store::new(&engine, CapturedIo::default());
    let mut linker = Linker::new(&engine);

    linker
        .func_wrap("wasi_snapshot_preview1", "fd_write", capture_fd_write)
        .expect("fd_write should wrap");
    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "proc_exit",
            |_caller: Caller<'_, CapturedIo>, _code: i32| {},
        )
        .expect("proc_exit should wrap");

    let instance = linker
        .instantiate_and_start(&mut store, &module)
        .expect("wasmi should instantiate module");
    (store, instance)
}

fn run_main_i32(source: &str) -> i32 {
    let wasm = compile_with_std_to_wasm(source);
    let (mut store, instance) = instantiate_wasm(&wasm);
    let main_fn = instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main() -> Int32 should be exported");
    main_fn.call(&mut store, ()).expect("main should execute")
}

fn run_main_i64(source: &str) -> i64 {
    let wasm = compile_with_std_to_wasm(source);
    let (mut store, instance) = instantiate_wasm(&wasm);
    let main_fn = instance
        .get_typed_func::<(), i64>(&store, "main")
        .expect("main() -> Int64 should be exported");
    main_fn.call(&mut store, ()).expect("main should execute")
}

fn run_main_f64(source: &str) -> f64 {
    let wasm = compile_with_std_to_wasm(source);
    let (mut store, instance) = instantiate_wasm(&wasm);
    let main_fn = instance
        .get_typed_func::<(), f64>(&store, "main")
        .expect("main() -> Float64 should be exported");
    main_fn.call(&mut store, ()).expect("main should execute")
}

#[test]
fn std_math_module_executes_in_wasm() {
    let result = run_main_i32(
        r#"
import std.math.*

export fun main: () -> Int32 = {
    val c1 = (15, 0, 10) clamp;
    val c2 = (-5, 0, 10) clamp;
    val c3 = (4, 0, 10) clamp;
    val s1 = -9 |> signum;
    val s2 = 0 |> signum;
    val s3 = 7 |> signum;
    val g = (48, 18) gcd;
    val l = (12, 18) lcm;
    val parity = (4 |> is_even) && (7 |> is_odd);
    val bonus = parity then { 100 } else { 0 };
    c1 + c2 + c3 + s1 + s2 + s3 + g + l + bonus
}
"#,
    );
    // 10 + 0 + 4 + (-1) + 0 + 1 + 6 + 36 + 100 = 156
    assert_eq!(result, 156);
}

#[test]
fn std_math_i64_and_f64_execute_in_wasm() {
    let i64_result = run_main_i64(
        r#"
import std.math.{abs_i64, min_i64, max_i64, clamp_i64, signum_i64}

export fun main: () -> Int64 = {
    val a = -5_000_000_000 |> abs_i64;
    val b = (10_000_000_000, 3_000_000_000) min_i64;
    val c = (10_000_000_000, 3_000_000_000) max_i64;
    val d = (20_000_000_000, 0, 5_000_000_000) clamp_i64;
    val s = -42 |> signum_i64;
    a + b + c + d + (s as Int64)
}
"#,
    );
    // 5e9 + 3e9 + 10e9 + 5e9 - 1 = 22_999_999_999
    assert_eq!(i64_result, 22_999_999_999);

    let f64_result = run_main_f64(
        r#"
import std.math.{clamp_f, lerp_f, approx_eq_f}

export fun main: () -> Float64 = {
    val c = (1.5, 0.0, 1.0) clamp_f;
    val l = (10.0, 20.0, 0.25) lerp_f;
    val ok = (l, 12.5, 0.001) approx_eq_f;
    ok then { c + l } else { -1.0 }
}
"#,
    );
    assert!((f64_result - 13.5).abs() < 1e-9);
}

#[test]
fn std_prelude_module_executes_in_wasm() {
    let result = run_main_i32(
        r#"
import std.prelude.*

export fun main: () -> Int32 = {
    val id = 21 |> identity_val;
    val x1 = (true, false) bool_xor;
    val x2 = (true, true) bool_xor;
    val imp = (false, false) bool_implies;
    val c1 = (3, 7) cmp_int;
    val c2 = (7, 7) cmp_int;
    val c3 = (9, 7) cmp_int;
    val eq = (5, 5) eq_int;
    val ne = (5, 6) ne_int;
    id + (x1 |> bool_to_int) + (x2 |> bool_to_int) + (imp |> bool_to_int) + c1 + c2 + c3 + (eq |> bool_to_int) + (ne |> bool_to_int)
}
"#,
    );
    // 21 + 1 + 0 + 1 + (-1) + 0 + 1 + 1 + 1 = 25
    assert_eq!(result, 25);
}

#[test]
fn std_option_module_executes_in_wasm() {
    let result = run_main_i32(
        r#"
import std.option.*

fun none_int_err: () -> Option<Int32> = {
    () Option::None
}

export fun main: () -> Int32 = {
    val some_ten: Option<Int32> = (10) Option::Some;
    val none_int: Option<Int32> = () Option::None;

    val o1 = ((none_int, some_ten) option_or, 0) option_unwrap_or;
    val o2 = (((20) Option::Some, () Option::None) option_or, 0) option_unwrap_or;

    val none_for_else: Option<Int32> = () Option::None;
    val u1 = (none_for_else, || 7) option_unwrap_or_else;

    val mapper: Int32 -> Option<Int32> = |x| (x * 3) Option::Some;
    val mapped: Option<Int32> = ((4) Option::Some, mapper) option_and_then;
    val m1 = (mapped, 0) option_unwrap_or;

    val nested: Option<Option<Int32>> = ((8) Option::Some) Option::Some;
    val f1 = (nested |> option_flatten, 0) option_unwrap_or;

    val combine_add: (Int32, Int32) -> Int32 = |a, b| a + b;
    val zipped: Option<Int32> = ((3) Option::Some, (5) Option::Some, combine_add) option_zip_with;
    val z1 = (zipped, 0) option_unwrap_or;

    val as_res: Result<Int32, Int32> = (() none_int_err, 99) option_ok_or;
    val r1 = as_res match {
        Ok(v) => { v }
        Err(e) => { e }
    };

    o1 + o2 + u1 + m1 + f1 + z1 + r1
}
"#,
    );
    // 10 + 20 + 7 + 12 + 8 + 8 + 99 = 164
    assert_eq!(result, 164);
}

#[test]
fn std_result_module_executes_in_wasm() {
    let result = run_main_i32(
        r#"
import std.result.*

export fun main: () -> Int32 = {
    val ok1: Result<Int32, Int32> = (10) Result::Ok;
    val err1: Result<Int32, Int32> = (5) Result::Err;

    val flags = (ok1 |> result_is_ok) && (err1 |> result_is_err);
    val base = flags then { 1 } else { 0 };

    val ok2: Result<Int32, Int32> = (15) Result::Ok;
    val err2: Result<Int32, Int32> = (4) Result::Err;
    val u1 = (ok2, 0) result_unwrap_or;
    val u2 = (err2, |e| e * 3) result_unwrap_or_else;

    val ok3: Result<Int32, Int32> = (7) Result::Ok;
    val mapped: Result<Int32, Int32> = (ok3, |x| x + 5) result_map;
    val m1 = (mapped, 0) result_unwrap_or;

    val err3: Result<Int32, Int32> = (2) Result::Err;
    val mapped_err: Result<Int32, Int32> = (err3, |e| e + 10) result_map_err;
    val m2 = (mapped_err, |e| e) result_unwrap_or_else;

    val ok4: Result<Int32, Int32> = (6) Result::Ok;
    val next_fn: Int32 -> Result<Int32, Int32> = |x| (x * 4) Result::Ok;
    val chained: Result<Int32, Int32> = (ok4, next_fn) result_and_then;
    val c1 = (chained, 0) result_unwrap_or;

    val ok5: Result<Int32, Int32> = (9) Result::Ok;
    val err4: Result<Int32, Int32> = (11) Result::Err;
    val opt_ok = (ok5 |> result_ok, 0) option_unwrap_or;
    val opt_err = (err4 |> result_err, 0) option_unwrap_or;

    base + u1 + u2 + m1 + m2 + c1 + opt_ok + opt_err
}
"#,
    );
    // 1 + 15 + 12 + 12 + 12 + 24 + 9 + 11 = 96
    assert_eq!(result, 96);
}

#[test]
fn std_list_module_executes_in_wasm() {
    let result = run_main_i32(
        r#"
import std.list.*

export fun main: () -> Int32 = {
    mut val rng = (1, 6) list_range;
    val sum_all = rng |> list_sum;
    val prod_first3 = (rng, 3) list_take |> list_product;
    val dropped_sum = (rng, 3) list_drop |> list_sum;

    val has_four = ([1, 2, 3, 4], |x| x == 4) list_any;
    val all_pos = ([1, 2, 3, 4], |x| x > 0) list_all;
    val found = ([3, 8, 12], |x| x > 5) list_find;
    val found_val = (found, 0) option_unwrap_or;
    val not_found = ([1, 2, 3], |x| x > 10) list_find;
    val not_found_val = (not_found, 7) option_unwrap_or;

    val add_pair: (Int32, Int32) -> Int32 = |a, b| a + b;
    val zipped: List<Int32> = ([1, 2, 3], [10, 20], add_pair) list_zip_with;
    val zipped_sum = zipped |> list_sum;

    val enumerated = ([100, 200], 5) list_enumerate_from;
    val second_entry = (enumerated, 1) list_get;
    val enum_score = second_entry.index + second_entry.value;

    val flags = (has_four && all_pos) then { 1 } else { 0 };
    sum_all + prod_first3 + dropped_sum + found_val + not_found_val + zipped_sum + enum_score + flags
}
"#,
    );
    // 15 + 6 + 9 + 8 + 7 + 33 + 206 + 1 = 285
    assert_eq!(result, 285);
}

#[test]
fn std_string_and_io_modules_execute_in_wasm() {
    let wasm = compile_with_std_to_wasm(
        r#"
import std.string.*
import std.io.*

export fun main: () -> Int32 = {
    val empty_ok = "" |> string_is_empty;
    val non_empty_ok = "ok" |> string_non_empty;
    val rep = ("ab", 3) string_repeat;
    mut val padded = ("x", 4, "0") string_pad_left;
    mut val joined = (["a", "b", "c"], "-") string_join_simple;

    ("joined", joined) println_kv;
    ("padded", padded) eprintln_labeled;

    val ok = empty_ok && non_empty_ok && (rep == "ababab") && (padded == "000x") && (joined == "a-b-c");
    ok then { 42 } else { 0 }
}
"#,
    );

    let (mut store, instance) = instantiate_wasm(&wasm);
    let main_fn = instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main() -> Int32 should be exported");
    let result = main_fn.call(&mut store, ()).expect("main should execute");
    assert_eq!(result, 42);

    let io = store.data();
    assert_eq!(String::from_utf8_lossy(&io.stdout), "joined: a-b-c\n");
    assert_eq!(String::from_utf8_lossy(&io.stderr), "padded: 000x\n");
}

#[test]
fn std_modules_deduplicate_across_diamond_and_split_imports_and_ignore_local_std_dir() {
    let temp_dir = std::env::temp_dir().join(format!(
        "restrict_std_diamond_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let fake_std_dir = temp_dir.join("std");
    fs::create_dir_all(&fake_std_dir).expect("temp std dir should be created");
    // Even if a project has a local ./std/math.rl on disk, compiler-embedded std.math wins.
    fs::write(
        fake_std_dir.join("math.rl"),
        "pub fun clamp: (x: Int32, lo: Int32, hi: Int32) -> Int32 = { 9999 }\n",
    )
    .expect("decoy file should be written");
    fs::write(
        temp_dir.join("helper.rl"),
        r#"
import std.math.{clamp, gcd}

export fun helper_score: (n: Int32) -> Int32 = {
    ((n, 0, 10) clamp) + ((12, 8) gcd)
}
"#,
    )
    .expect("helper module should be written");

    let source = r#"
import helper.{helper_score}
import std.math.{clamp}
import std.math.{lcm}
import std.lib.{std_version}

export fun main: () -> Int32 = {
    val v = () std_version;
    val v_ok = v == "0.1.0";
    val a = 25 |> helper_score;
    val b = (-3, 0, 10) clamp;
    val c = (6, 8) lcm;
    v_ok then { a + b + c } else { -1 }
}
"#;

    let wasm =
        compile_with_std_to_wasm_profile(source, Some(&temp_dir), WasmTargetProfile::WasmCore)
            .expect("diamond/split std imports should compile in wasm-core");
    let (mut store, instance) = instantiate_wasm(&wasm);
    let main_fn = instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main should export");
    // helper_score(25) = 10 + 4 = 14, clamp(-3,0,10)=0, lcm(6,8)=24 => 38
    assert_eq!(main_fn.call(&mut store, ()).expect("main should run"), 38);

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn bare_payload_free_variants_of_an_imported_enum_match_the_unit_form() {
    let temp_dir = std::env::temp_dir().join(format!(
        "restrict_bare_variants_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&temp_dir).expect("temp dir should be created");
    fs::write(
        temp_dir.join("levels.rl"),
        r#"
export enum Level {
    Info,
    Warn(Int32),
    Error
}

export fun level_rank: (level: Level) -> Int32 = {
    level match {
        Level::Info => { 1 }
        Level::Warn(n) => { 10 + n }
        Level::Error => { 100 }
    }
}

export fun default_level: () -> Level = {
    Level::Error
}
"#,
    )
    .expect("levels module should be written");

    let template = r#"
import levels.{Level, level_rank, default_level}

export fun main: () -> Int32 = {
    val level = LEVEL_INFO
    val from_default = () default_level
    val piped = LEVEL_INFO |> level_rank
    val levels = [LEVEL_INFO, Level::Error]
    val none: Option<Int32> = OPT_NONE
    val none_score = none match {
        Some(inner) => { inner }
        None => { 1000 }
    }
    (level level_rank) + (from_default level_rank) + piped + ((levels, 1) list_get level_rank) + none_score
}
"#;
    let mut results = Vec::new();
    for (info, none) in [
        ("Level::Info", "Option::None"),
        ("() Level::Info", "() Option::None"),
    ] {
        let source = template
            .replace("LEVEL_INFO", info)
            .replace("OPT_NONE", none);
        let wasm =
            compile_with_std_to_wasm_profile(&source, Some(&temp_dir), WasmTargetProfile::WasiP1)
                .unwrap_or_else(|err| panic!("compilation failed: {err}\n\nsource:\n{source}"));
        let (mut store, instance) = instantiate_wasm(&wasm);
        let main_fn = instance
            .get_typed_func::<(), i32>(&store, "main")
            .expect("main should export");
        results.push(main_fn.call(&mut store, ()).expect("main should run"));
    }
    // 1 + 100 + 1 + 100 + 1000
    assert_eq!(results, vec![1202, 1202]);

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn std_module_diagnostics_reject_overrides_unknowns_and_planned_profiles() {
    let mut resolver = ModuleResolver::new();
    let temp_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("std");
    let root_err = resolver
        .add_package_root("std".to_string(), temp_dir)
        .expect_err("--module-root std=... must remain rejected");
    assert!(
        root_err.to_string().contains("reserved"),
        "unexpected error for std package root: {root_err}"
    );

    let mut virtual_sources = HashMap::new();
    virtual_sources.insert(
        "std.math".to_string(),
        "pub fun clamp: (a: Int32, b: Int32, c: Int32) -> Int32 = { 0 }".to_string(),
    );
    let root = parse_complete(
        r#"
import std.math.*
fun main: () -> Int32 = { 0 }
"#,
    );
    let virtual_err = resolve_program_imports_with_module_source_map(root, virtual_sources)
        .expect_err("virtual std override must be rejected");
    assert!(
        virtual_err.to_string().contains("reserved"),
        "unexpected error for virtual std override: {virtual_err}"
    );

    for (import_stmt, expected_fragment) in [
        ("import std.unknown.*", "Unknown standard library module"),
        ("import std.http.*", "planned capability profile"),
        ("import std.database.*", "planned capability profile"),
        ("import std.filesystem.*", "planned capability profile"),
        ("import std", "cannot be imported directly"),
    ] {
        let program = parse_complete(&format!("{import_stmt}\nfun main: () -> Int32 = {{ 0 }}\n"));
        let mut r = ModuleResolver::new();
        let err = r
            .resolve_program_imports(program)
            .expect_err(&format!("{import_stmt} should fail"));
        assert!(
            err.to_string().contains(expected_fragment),
            "{import_stmt} error should contain {expected_fragment:?}, got: {err}"
        );
    }
}

#[test]
fn std_edge_cases_and_release_mode_execute_in_wasm() {
    let i64_sum = run_main_i64(
        r#"
import std.list.{list_sum_i64}
import std.prelude.{cmp_int64}

export fun main: () -> Int64 = {
    val nums: List<Int64> = [1_000_000_000, 2_000_000_000, 3_000_000_000];
    val sum = nums |> list_sum_i64;
    val cmp = (sum, 6_000_000_000) cmp_int64;
    sum + (cmp as Int64)
}
"#,
    );
    assert_eq!(i64_sum, 6_000_000_000);

    let f64_sum = run_main_f64(
        r#"
import std.list.{list_sum_f}
import std.prelude.{cmp_float}

export fun main: () -> Float64 = {
    val nums: List<Float64> = [1.5, 2.25, 0.25];
    val sum = nums |> list_sum_f;
    val cmp = (sum, 3.0) cmp_float;
    sum + (cmp as Float64)
}
"#,
    );
    assert!((f64_sum - 5.0).abs() < 1e-9);

    let edge_source = r#"
import std.math
import std.option.{option_or, option_unwrap_or_else, option_and_then, option_ok_or, option_flatten, option_zip_with}
import std.result.{result_is_ok, result_is_err, result_unwrap_or, result_unwrap_or_else, result_map, result_map_err, result_and_then, result_ok, result_err}
import std.list.{list_any, list_all, list_find, list_take, list_drop, list_range, list_zip_with}
import std.string.{string_repeat, string_join_simple}

export fun main: () -> Int32 = {
    mut val empty_ints: List<Int32> = [];
    val empty_any = (empty_ints, |x| x > 0) list_any;
    val empty_all = (empty_ints, |x| x > 0) list_all;
    val empty_find = ((empty_ints, |x| x > 0) list_find, 11) option_unwrap_or;
    val empty_take = ([1, 2], 0) list_take |> list_length;
    val neg_drop = ([1, 2], -3) list_drop |> list_length;
    val empty_range = (5, 5) list_range |> list_length;
    val add_pair: (Int32, Int32) -> Int32 = |a, b| a + b;
    val empty_zip: List<Int32> = (empty_ints, [1, 2], add_pair) list_zip_with;
    val empty_zip_len = empty_zip |> list_length;

    val zero_rep = ("x", 0) string_repeat;
    val empty_parts: List<String> = [];
    val empty_join = (empty_parts, ",") string_join_simple;
    val single_join = (["solo"], ",") string_join_simple;
    val str_ok = (zero_rep == "") && (empty_join == "") && (single_join == "solo");

    val none_i: Option<Int32> = () Option::None;
    val opt_none_and = ((none_i, |x| (x + 1) Option::Some) option_and_then, 13) option_unwrap_or;
    val opt_some_else = ((17) Option::Some, || 99) option_unwrap_or_else;
    val opt_some_ok = ((19) Option::Some, 0) option_ok_or;
    val opt_ok_val = (opt_some_ok, 0) result_unwrap_or;
    val opt_flat_none: Option<Option<Int32>> = (() Option::None) Option::Some;
    val flat_val = (opt_flat_none |> option_flatten, 23) option_unwrap_or;
    val add_pair_opt: (Int32, Int32) -> Int32 = |a, b| a + b;
    val zip_none: Option<Int32> = ((1) Option::Some, () Option::None, add_pair_opt) option_zip_with;
    val zip_none_val = (zip_none, 29) option_unwrap_or;

    val err_res: Result<Int32, Int32> = (31) Result::Err;
    val err_unwrap = (err_res, 37) result_unwrap_or;
    val ok_res: Result<Int32, Int32> = (41) Result::Ok;
    val ok_else = (ok_res, |e| e) result_unwrap_or_else;
    val err_map_val = ((err_res, |x| x + 1) result_map, 43) result_unwrap_or;
    val ok_map_err: Result<Int32, Int32> = (ok_res |> result_is_ok) then { (47) Result::Ok } else { (0) Result::Err };
    val mapped_ok_err = (ok_map_err, |e| e + 1) result_map_err;
    val ok_map_err_val = (mapped_ok_err, 0) result_unwrap_or;
    val chain_fn: Int32 -> Result<Int32, Int32> = |x| (x + 1) Result::Ok;
    val err_chain: Result<Int32, Int32> = (err_res, chain_fn) result_and_then;
    val err_chain_val = (err_chain |> result_err, 0) option_unwrap_or;
    val err_ok_none = (err_res |> result_ok, 53) option_unwrap_or;
    val ok_err_none = (ok_res |> result_err, 59) option_unwrap_or;

    val bool_sum = ((empty_any |> not) && empty_all && str_ok && (err_res |> result_is_err)) then { 1 } else { 0 };
    val bare_import_clamp = (12, 0, 5) clamp;

    bool_sum
        + bare_import_clamp
        + empty_find
        + empty_take
        + neg_drop
        + empty_range
        + empty_zip_len
        + opt_none_and
        + opt_some_else
        + opt_ok_val
        + flat_val
        + zip_none_val
        + err_unwrap
        + ok_else
        + err_map_val
        + ok_map_err_val
        + err_chain_val
        + err_ok_none
        + ok_err_none
}
"#;

    let release_wasm = compile_with_std_to_wasm_options(
        edge_source,
        None,
        WasmTargetProfile::WasmCore,
        WasmOptimizationLevel::Release,
    )
    .expect("release-mode std edge cases should compile");
    let (mut store, instance) = instantiate_wasm(&release_wasm);
    let main_fn = instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main should be exported");
    // 1 + 5 + 11 + 0 + 2 + 0 + 0 + 13 + 17 + 19 + 23 + 29 + 37 + 41 + 43 + 47 + 31 + 53 + 59 = 431
    assert_eq!(main_fn.call(&mut store, ()).expect("main should run"), 431);
}

#[test]
fn std_char_module_executes_in_wasm() {
    let result = run_main_i32(
        r#"
import std.char.*

export fun main: () -> Int32 = {
    val d = ('7' |> is_ascii_digit) && (('a' |> is_ascii_digit) |> not);
    val a = ('Z' |> is_ascii_alpha) && ('m' |> is_ascii_alpha) && (('9' |> is_ascii_alpha) |> not);
    val alnum = ('9' |> is_ascii_alphanumeric) && ('q' |> is_ascii_alphanumeric) && (('!' |> is_ascii_alphanumeric) |> not);
    val ws = (' ' |> is_ascii_whitespace) && ('\t' |> is_ascii_whitespace) && ('\n' |> is_ascii_whitespace) && ('\r' |> is_ascii_whitespace) && (('x' |> is_ascii_whitespace) |> not);
    val cases = ('A' |> is_ascii_upper) && ('z' |> is_ascii_lower) && (('a' |> is_ascii_upper) |> not) && (('Z' |> is_ascii_lower) |> not);
    val conv = (('m' |> to_ascii_upper) == 'M') && (('M' |> to_ascii_upper) == 'M') && (('Q' |> to_ascii_lower) == 'q') && (('q' |> to_ascii_lower) == 'q');
    val dv_hit = ('8' |> char_digit_value, -1) option_unwrap_or;
    val dv_miss = ('x' |> char_digit_value, 100) option_unwrap_or;
    val flags = (d && a && alnum && ws && cases && conv) then { 1 } else { 0 };
    flags + dv_hit + dv_miss
}
"#,
    );
    // 1 + 8 + 100 = 109
    assert_eq!(result, 109);
}

#[test]
fn map_index_float_coalesce_in_comparison_executes_in_wasm() {
    let result = run_main_i32(
        r#"
import std.map.*

export fun main: () -> Int32 = {
    val m0: StringMap<Float64> = () smap_empty
    val m1 = (m0, "a", 1.5) smap_put
    ((m1["a"] ?? 0.0) > 1.0) then { 1 } else { 0 }
}
"#,
    );
    assert_eq!(result, 1);
}

#[test]
fn std_map_module_executes_in_wasm() {
    let result = run_main_i32(
        r#"
import std.map.*

export fun main: () -> Int32 = {
    val m0: StringMap<Int32> = () smap_empty;
    val m1 = (m0, "alpha", 10) smap_put;
    val m2 = (m1, "beta", 20) smap_put;
    val m3 = (m2, "gamma", 30) smap_put;
    // Overwrite middle and head entries
    val m4 = (m3, "beta", 25) smap_put;
    val m4b = (m4, "gamma", 35) smap_put;
    val m4c = (m4b, "nonexistent") smap_remove;
    mut val m5 = (m4c, "alpha", 15) smap_put;

    val len_ok = (m5 |> smap_len) == 3;
    val has_beta = (m5, "beta") smap_contains;
    val missing_delta = ((m5, "delta") smap_contains) |> not;
    val beta_val = ((m5, "beta") smap_get, 0) option_unwrap_or;
    val alpha_val = ((m5, "alpha") smap_get, 0) option_unwrap_or;
    val miss_val = ((m5, "delta") smap_get, 7) option_unwrap_or;

    val keys_len = (m5 |> smap_keys) |> list_length;
    val vals_sum = (m5 |> smap_values, 0, |acc, x| acc + x) fold;

    val m6 = (m5, "beta") smap_remove;
    val m7 = (m6, "alpha") smap_remove;
    mut val m8 = (m7, "gamma") smap_remove;
    val emptied = ((m8 |> smap_len) == 0) && (((m8, "alpha") smap_contains) |> not);

    // Non-Copy String values in StringMap<String> and IntMap<String>
    val sm0: StringMap<String> = () smap_empty;
    val sm1 = (sm0, "host", "localhost") smap_put;
    val sm2 = (sm1, "port", "8080") smap_put;
    val sm3 = (sm2, "host", "127.0.0.1") smap_put;
    val host_val = ((sm3, "host") smap_get, "") option_unwrap_or;
    val sm_ok = host_val == "127.0.0.1";

    // IntMap<Int32>
    val im0: IntMap<Int32> = () imap_empty;
    val im1 = (im0, 100, 3) imap_put;
    val im2 = (im1, 200, 4) imap_put;
    mut val im3 = (im2, 100, 9) imap_put;
    val im_hit = ((im3, 100) imap_get, 0) option_unwrap_or;
    val im_miss = ((im3, 999) imap_get, 2) option_unwrap_or;
    mut val im4 = (im3, 200) imap_remove;
    val im_ok = ((im4 |> imap_len) == 1) && ((im4, 100) imap_contains) && (((im4, 200) imap_contains) |> not);
    val im_keys_len = (im4 |> imap_keys) |> list_length;
    val im_vals_len = (im4 |> imap_values) |> list_length;

    val ok = len_ok && has_beta && missing_delta && emptied && sm_ok && im_ok;
    val bonus = ok then { 1000 } else { 0 };
    bonus + beta_val + alpha_val + miss_val + keys_len + vals_sum + im_hit + im_miss + im_keys_len + im_vals_len
}
"#,
    );
    // 1000 + 25 + 15 + 7 + 3 + (15+25+35=75) + 9 + 2 + 1 + 1 = 1138
    assert_eq!(result, 1138);
}

#[test]
fn std_string_upgraded_helpers_execute_in_wasm() {
    let result = run_main_i32(
        r#"
import std.string.*

export fun main: () -> Int32 = {
    mut val lines_unix = "one\ntwo\n" |> string_lines;
    mut val lines_crlf = "a\r\nb\r\nc" |> string_lines;
    val lines_empty = "" |> string_lines;
    val lines_ok = ((lines_unix |> list_length) == 2)
        && (((lines_unix, 1) list_get) == "two")
        && ((lines_crlf |> list_length) == 3)
        && (((lines_crlf, 0) list_get) == "a")
        && (((lines_crlf, 2) list_get) == "c")
        && ((lines_empty |> list_length) == 0);

    mut val words = "  hello\tworld \n restrict  " |> string_words;
    val words_empty = "   \t\n " |> string_words;
    val words_ok = ((words |> list_length) == 3)
        && (((words, 0) list_get) == "hello")
        && (((words, 1) list_get) == "world")
        && (((words, 2) list_get) == "restrict")
        && ((words_empty |> list_length) == 0);

    val rep_sub = ("foo-bar-foo", "foo", "baz") string_replace;
    val rep_noop = ("abc", "", "x") string_replace;
    val rep_ok = (rep_sub == "baz-bar-baz") && (rep_noop == "abc");

    val pl = ("42", 5, "0") string_pad_left;
    val pl_multi = ("x", 4, "ab") string_pad_left;
    val pl_wide = ("hello", 3, "0") string_pad_left;
    val pr = ("ok", 5, ".") string_pad_right;
    val pad_ok = (pl == "00042") && (pl_multi == "abax") && (pl_wide == "hello") && (pr == "ok...");

    val up = ("Hello, Rust-123 日本語!" |> string_to_upper_ascii) == "HELLO, RUST-123 日本語!";
    val lo = ("HeLLo, RUST-123 日本語!" |> string_to_lower_ascii) == "hello, rust-123 日本語!";

    (lines_ok && words_ok && rep_ok && pad_ok && up && lo) then { 1 } else { 0 }
}
"#,
    );
    assert_eq!(result, 1);
}

#[test]
fn index_access_reads_string_and_int_maps_with_fallbacks_in_wasm() {
    let result = run_main_i32(
        r#"
import std.map.*

export fun main: () -> Int32 = {
    val m0: StringMap<Int32> = () smap_empty
    val m1 = (m0, "alpha", 10) smap_put
    mut val m2 = (m1, "beta", 20) smap_put
    val hit = m2["beta"] ?? 0
    val miss = m2["delta"] ?? 7
    val first = m2["alpha"] ?? 0

    val sm0: StringMap<String> = () smap_empty
    mut val sm1 = (sm0, "host", "localhost") smap_put
    val host = sm1["host"] ?? ""
    val port = sm1["port"] ?? "80"

    val im0: IntMap<Int32> = () imap_empty
    val im1 = (im0, 100, 3) imap_put
    mut val im2 = (im1, 200, 4) imap_put
    val im_hit = im2[200] ?? 0
    val im_miss = im2[999] ?? 2

    hit + miss + first + (host string_length) + (port string_length) + im_hit + im_miss
}
"#,
    );
    // 20 + 7 + 10 + 9 + 2 + 4 + 2
    assert_eq!(result, 54);
}

#[test]
fn index_access_on_a_map_returns_the_same_option_as_the_get_function_in_wasm() {
    let result = run_main_i32(
        r#"
import std.map.{StringMap, smap_empty, smap_put, smap_get}

fun payload: (found: Option<Int32>) -> Int32 = {
    found match {
        Some(value) => { value }
        None => { -1 }
    }
}

export fun main: () -> Int32 = {
    val m0: StringMap<Int32> = () smap_empty
    mut val m1 = (m0, "k", 5) smap_put
    val by_index = m1["k"] payload
    val by_call = ((m1, "k") smap_get) payload
    val missing = m1["z"] payload
    (by_index == by_call) then { 100 + missing } else { 0 }
}
"#,
    );
    assert_eq!(result, 99);
}

fn temp_module_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "restrict_index_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("temp module dir should be created");
    dir
}

#[test]
fn index_access_in_an_imported_module_uses_that_modules_get_functions_in_wasm() {
    // The helper module imports the map functions and indexes a map. The root
    // program imports neither, so module resolution renames the helper's
    // `std.map` declarations; the index must still find them.
    let temp_dir = temp_module_dir("module");
    fs::write(
        temp_dir.join("lookup.rl"),
        r#"
import std.map.*

export fun lookup_score: (n: Int32) -> Int32 = {
    val m0: StringMap<Int32> = () smap_empty
    val m1 = (m0, "auth", 4) smap_put
    mut val m2 = (m1, "db", 6) smap_put
    val i0: IntMap<Int32> = () imap_empty
    mut val i1 = (i0, n, 100) imap_put
    (m2["auth"] ?? 0) + (m2["db"] ?? 0) + (m2["none"] ?? 1) + (i1[n] ?? 0) + (i1[0 - 1] ?? 2)
}
"#,
    )
    .expect("lookup module should be written");

    let source = r#"
import lookup.{lookup_score}

export fun main: () -> Int32 = {
    7 lookup_score
}
"#;
    let wasm = compile_with_std_to_wasm_profile(source, Some(&temp_dir), WasmTargetProfile::WasiP1)
        .expect("a module that indexes maps should compile");
    let (mut store, instance) = instantiate_wasm(&wasm);
    let main_fn = instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main should export");
    // 4 + 6 + 1 + 100 + 2
    assert_eq!(main_fn.call(&mut store, ()).expect("main should run"), 113);

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn index_access_in_an_imported_module_without_the_get_function_is_rejected() {
    // The root imports `smap_get`, but the helper module does not: its index
    // access must not borrow the root's function.
    let temp_dir = temp_module_dir("scope");
    fs::write(
        temp_dir.join("lookup.rl"),
        r#"
import std.map.{StringMap, smap_empty, smap_put}

export fun lookup_score: (n: Int32) -> Int32 = {
    val m0: StringMap<Int32> = () smap_empty
    mut val m1 = (m0, "auth", 4) smap_put
    m1["auth"] ?? n
}
"#,
    )
    .expect("lookup module should be written");

    let source = r#"
import lookup.{lookup_score}
import std.map.{smap_get}

export fun main: () -> Int32 = {
    7 lookup_score
}
"#;
    let err = compile_with_std_to_wasm_profile(source, Some(&temp_dir), WasmTargetProfile::WasiP1)
        .expect_err("the module has no smap_get in scope");
    assert!(
        err.contains("`smap_get`, which is not in scope") && !err.contains("index$"),
        "{err}"
    );

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn index_access_on_maps_returned_by_imported_functions_in_wasm() {
    // The root names neither map record, so its map value has the renamed
    // module type; only `smap_get` is imported there.
    let temp_dir = temp_module_dir("returned");
    fs::write(
        temp_dir.join("maps.rl"),
        r#"
import std.map.*

export fun make_map: () -> StringMap<Int32> = {
    val m0: StringMap<Int32> = () smap_empty
    (m0, "k", 5) smap_put
}
"#,
    )
    .expect("maps module should be written");

    let source = r#"
import maps.{make_map}
import std.map.{smap_get}

export fun main: () -> Int32 = {
    mut val m = () make_map
    (m["k"] ?? 0) + (m["z"] ?? 10)
}
"#;
    let wasm = compile_with_std_to_wasm_profile(source, Some(&temp_dir), WasmTargetProfile::WasiP1)
        .expect("indexing a renamed map record should compile");
    let (mut store, instance) = instantiate_wasm(&wasm);
    let main_fn = instance
        .get_typed_func::<(), i32>(&store, "main")
        .expect("main should export");
    assert_eq!(main_fn.call(&mut store, ()).expect("main should run"), 15);

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn index_access_on_maps_ignores_locals_named_like_the_get_functions_in_wasm() {
    let result = run_main_i32(
        r#"
import std.map.*

fun fake_smap: (m: StringMap<Int32>, key: String) -> Int32 = {
    99
}

fun fake_imap: (m: IntMap<Int32>, key: Int32) -> Int32 = {
    99
}

fun with_smap_param: (smap_get: (StringMap<Int32>, String) -> Int32, m: StringMap<Int32>) -> Int32 = {
    m["k"] ?? 0
}

fun with_imap_param: (imap_get: (IntMap<Int32>, Int32) -> Int32, m: IntMap<Int32>) -> Int32 = {
    m[3] ?? 0
}

fun with_smap_value: (smap_get: Int32, m: StringMap<Int32>) -> Int32 = {
    (m["k"] ?? 0) + smap_get
}

export fun main: () -> Int32 = {
    val m0: StringMap<Int32> = () smap_empty
    val m1 = (m0, "k", 5) smap_put
    val m2: StringMap<Int32> = () smap_empty
    val m3 = (m2, "k", 6) smap_put
    val m4: StringMap<Int32> = () smap_empty
    val m5 = (m4, "k", 7) smap_put
    val i0: IntMap<Int32> = () imap_empty
    val i1 = (i0, 3, 11) imap_put
    val i2: IntMap<Int32> = () imap_empty
    val i3 = (i2, 3, 12) imap_put

    val a = (fake_smap, m1) with_smap_param
    val b = (fake_imap, i1) with_imap_param
    val c = (100, m3) with_smap_value

    val smap_get = 1000
    val imap_get = 10000
    mut val m6 = m5
    mut val i4 = i3
    val d = (m6["k"] ?? 0) + (i4[3] ?? 0)
    a + b + c + d + (smap_get / 1000) + (imap_get / 10000)
}
"#,
    );
    // 5 + 11 + 106 + (7 + 12) + 1 + 1
    assert_eq!(result, 143);
}
