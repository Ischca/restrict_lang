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
    call_export::<i32>(source, export_name)
}

fn call_export<R: wasmi::WasmResults>(source: &str, export_name: &str) -> R {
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
        .get_typed_func::<(), R>(&store, export_name)
        .expect("get exported function");
    func.call(&mut store, ()).expect("execute function")
}

#[test]
fn and_skips_right_operand_when_left_is_false() {
    let source = r#"
export fun main: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    ((i < 3) && (xs[i] > 0)) then { 1 } else { 2 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 2);
}

#[test]
fn or_skips_right_operand_when_left_is_true() {
    let source = r#"
export fun main: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    ((i >= 3) || (xs[i] > 0)) then { 1 } else { 2 }
}
"#;
    assert_eq!(call_export_i32(source, "main"), 1);
}

#[test]
fn right_operand_decides_when_left_does_not() {
    let source = r#"
export fun and_true_true: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 1
    ((i < 3) && (xs[i] > 0)) then { 1 } else { 2 }
}
export fun and_true_false: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 1
    ((i < 3) && (xs[i] > 5)) then { 1 } else { 2 }
}
export fun or_false_true: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 1
    ((i >= 3) || (xs[i] > 0)) then { 1 } else { 2 }
}
export fun or_false_false: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 1
    ((i >= 3) || (xs[i] > 5)) then { 1 } else { 2 }
}
export fun and_value: () -> Boolean = {
    (true) && (false)
}
"#;
    assert_eq!(call_export_i32(source, "and_true_true"), 1);
    assert_eq!(call_export_i32(source, "and_true_false"), 2);
    assert_eq!(call_export_i32(source, "or_false_true"), 1);
    assert_eq!(call_export_i32(source, "or_false_false"), 2);
    assert_eq!(call_export_i32(source, "and_value"), 0);
}

#[test]
fn chains_and_mixed_operators_stop_once_decided() {
    // `xs[i]` with i = 5 traps if it is evaluated.
    let source = r#"
export fun and_chain_stops_at_first: () -> Int32 = {
    val xs = [1, 2, 3]
    xs { |xs|
        val i = 5
        ((i < 3) && (xs[i] > 0) && (xs[i] > 1)) then { 1 } else { 2 }
    }
}
export fun and_chain_stops_at_second: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    ((i > 3) && (i < 3) && (xs[i] > 1)) then { 1 } else { 2 }
}
export fun and_chain_all_true: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 2
    ((i > 0) && (i < 3) && (xs[i] > 1)) then { 1 } else { 2 }
}
export fun or_chain_stops_at_first: () -> Int32 = {
    val xs = [1, 2, 3]
    xs { |xs|
        val i = 5
        ((i > 3) || (xs[i] > 0) || (xs[i] > 1)) then { 1 } else { 2 }
    }
}
export fun or_chain_stops_at_second: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    ((i < 3) || (i > 3) || (xs[i] > 1)) then { 1 } else { 2 }
}
export fun or_chain_all_false: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 2
    ((i > 3) || (i < 0) || (xs[i] > 5)) then { 1 } else { 2 }
}
export fun and_or_left_false: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    (((i < 3) && (xs[i] > 0)) || (i > 4)) then { 1 } else { 2 }
}
export fun and_or_left_true_skips_right: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    ((i > 4) || ((i < 3) && (xs[i] > 0))) then { 1 } else { 2 }
}
export fun or_and_left_false_skips_and: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    ((i < 3) && (xs[i] > 0) || (i > 4)) then { 1 } else { 2 }
}
export fun or_and_left_true: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    ((i > 4) || (i < 3) && (xs[i] > 0)) then { 1 } else { 2 }
}
"#;
    assert_eq!(call_export_i32(source, "and_chain_stops_at_first"), 2);
    assert_eq!(call_export_i32(source, "and_chain_stops_at_second"), 2);
    assert_eq!(call_export_i32(source, "and_chain_all_true"), 1);
    assert_eq!(call_export_i32(source, "or_chain_stops_at_first"), 1);
    assert_eq!(call_export_i32(source, "or_chain_stops_at_second"), 1);
    assert_eq!(call_export_i32(source, "or_chain_all_false"), 2);
    assert_eq!(call_export_i32(source, "and_or_left_false"), 1);
    assert_eq!(call_export_i32(source, "and_or_left_true_skips_right"), 1);
    assert_eq!(call_export_i32(source, "or_and_left_false_skips_and"), 1);
    assert_eq!(call_export_i32(source, "or_and_left_true"), 1);
}

#[test]
fn while_condition_sentinel_stops_at_bounds() {
    let source = r#"
fun find_index: (xs: List<Int32>, target: Int32) -> Int32 = {
    val items = xs
    mut val i = 0
    val len = 3
    (i < len) && (items[i] != target) while {
        i = i + 1
    }
    i
}

export fun found: () -> Int32 = {
    ([4, 5, 6], 5) find_index
}

export fun not_found: () -> Int32 = {
    ([4, 5, 6], 9) find_index
}
"#;
    assert_eq!(call_export_i32(source, "found"), 1);
    assert_eq!(call_export_i32(source, "not_found"), 3);
}

#[test]
fn right_operand_may_be_call_match_fallback_or_scope() {
    let source = r#"
fun boom: (xs: List<Int32>) -> Boolean = {
    mut val items = xs
    items[99] > 0
}

fun is_big: (n: Int32) -> Boolean = {
    n > 10
}

fun lookup: (n: Int32) -> Option<Int32> = {
    (n > 0) then { n Option::Some } else { () Option::None }
}

export fun call_skipped: () -> Int32 = {
    (false) && ([1] boom) then { 1 } else { 2 }
}

export fun call_skipped_or: () -> Int32 = {
    (true) || ([1] boom) then { 1 } else { 2 }
}

export fun call_evaluated: () -> Int32 = {
    (true) && (20 is_big) then { 1 } else { 2 }
}

export fun match_skipped: () -> Int32 = {
    val opt = 3 lookup
    (false) && (opt match { Some(v) => { v > 1 } None => { false } }) then { 1 } else { 2 }
}

export fun match_evaluated: () -> Int32 = {
    val opt = 3 lookup
    (true) && (opt match { Some(v) => { v > 1 } None => { false } }) then { 1 } else { 2 }
}

export fun match_evaluated_or: () -> Int32 = {
    val opt = 0 lookup
    (false) || (opt match { Some(v) => { v > 1 } None => { true } }) then { 1 } else { 2 }
}

export fun fallback_skipped: () -> Int32 = {
    val opt = 3 lookup
    (false) && ((opt ?? 0) > 1) then { 1 } else { 2 }
}

export fun fallback_evaluated: () -> Int32 = {
    val opt = 3 lookup
    (true) && ((opt ?? 0) > 1) then { 1 } else { 2 }
}

export fun scope_skipped: () -> Int32 = {
    mut val xs = [1, 2, 3]
    (false) && ({ val k = xs[50]
        k > 0 }) then { 1 } else { 2 }
}

export fun scope_evaluated: () -> Int32 = {
    (true) && ({ val k = 4
        k > 0 }) then { 1 } else { 2 }
}
"#;
    assert_eq!(call_export_i32(source, "call_skipped"), 2);
    assert_eq!(call_export_i32(source, "call_skipped_or"), 1);
    assert_eq!(call_export_i32(source, "call_evaluated"), 1);
    assert_eq!(call_export_i32(source, "match_skipped"), 2);
    assert_eq!(call_export_i32(source, "match_evaluated"), 1);
    assert_eq!(call_export_i32(source, "match_evaluated_or"), 1);
    assert_eq!(call_export_i32(source, "fallback_skipped"), 2);
    assert_eq!(call_export_i32(source, "fallback_evaluated"), 1);
    assert_eq!(call_export_i32(source, "scope_skipped"), 2);
    assert_eq!(call_export_i32(source, "scope_evaluated"), 1);
}

#[test]
fn right_operand_with_return_keeps_early_exit_correct() {
    let source = r#"
fun lookup: (n: Int32) -> Option<Int32> = {
    (n > 0) then { n Option::Some } else { () Option::None }
}

fun guarded_or: (ready: Boolean, n: Int32) -> Int32 = {
    val opt = n lookup
    ((ready) || ((opt ?? return 9) > 0)) then { 1 } else { 2 }
}

fun guarded_and: (ready: Boolean, n: Int32) -> Int32 = {
    val opt = n lookup
    ((ready) && ((opt ?? return 9) > 0)) then { 1 } else { 2 }
}

export fun or_ready_skips_return: () -> Int32 = { (true, 0) guarded_or }
export fun or_not_ready_returns: () -> Int32 = { (false, 0) guarded_or }
export fun or_not_ready_continues: () -> Int32 = { (false, 4) guarded_or }
export fun and_not_ready_skips_return: () -> Int32 = { (false, 0) guarded_and }
export fun and_ready_returns: () -> Int32 = { (true, 0) guarded_and }
export fun and_ready_continues: () -> Int32 = { (true, 4) guarded_and }

export fun break_in_loop: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 10) while {
        i = i + 1
        val opt = (i == 4) then { () Option::None } else { i Option::Some }
        ((i > 100) || ((opt ?? break) > 0)) then { total = total + i } else { total = total }
    }
    total
}

export fun continue_in_loop: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 6) while {
        i = i + 1
        val opt = (i == 4) then { () Option::None } else { i Option::Some }
        ((i > 100) || ((opt ?? continue) > 0)) then { total = total + i } else { total = total }
    }
    total
}
"#;
    assert_eq!(call_export_i32(source, "or_ready_skips_return"), 1);
    assert_eq!(call_export_i32(source, "or_not_ready_returns"), 9);
    assert_eq!(call_export_i32(source, "or_not_ready_continues"), 1);
    assert_eq!(call_export_i32(source, "and_not_ready_skips_return"), 2);
    assert_eq!(call_export_i32(source, "and_ready_returns"), 9);
    assert_eq!(call_export_i32(source, "and_ready_continues"), 1);
    assert_eq!(call_export_i32(source, "break_in_loop"), 1 + 2 + 3);
    assert_eq!(
        call_export_i32(source, "continue_in_loop"),
        1 + 2 + 3 + 5 + 6
    );
}

#[test]
fn negation_combines_with_short_circuit() {
    let source = r#"
fun not_: (b: Boolean) -> Boolean = {
    !b
}

export fun not_and: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    (!((i < 3) && (xs[i] > 0))) then { 1 } else { 2 }
}

export fun not_and_true: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 1
    (!((i < 3) && (xs[i] > 0))) then { 1 } else { 2 }
}

export fun pipe_not_or: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    (((i < 3) |> not_) || (xs[i] > 0)) then { 1 } else { 2 }
}

export fun not_right_operand: () -> Int32 = {
    mut val xs = [1, 2, 3]
    val i = 5
    ((i < 3) && !(xs[i] > 0)) then { 1 } else { 2 }
}
"#;
    assert_eq!(call_export_i32(source, "not_and"), 1);
    assert_eq!(call_export_i32(source, "not_and_true"), 2);
    assert_eq!(call_export_i32(source, "pipe_not_or"), 1);
    assert_eq!(call_export_i32(source, "not_right_operand"), 2);
}

#[test]
fn operands_are_evaluated_left_to_right() {
    // Each operand appends one decimal digit to `trace`.
    let source = r#"
export fun and_all: () -> Int32 = {
    mut val trace = 0
    val r = ({ trace = trace * 10 + 1
        true }) && ({ trace = trace * 10 + 2
        true }) && ({ trace = trace * 10 + 3
        true })
    r then { trace } else { 0 - trace }
}

export fun and_stops: () -> Int32 = {
    mut val trace = 0
    val r = ({ trace = trace * 10 + 1
        true }) && ({ trace = trace * 10 + 2
        false }) && ({ trace = trace * 10 + 3
        true })
    r then { trace } else { 0 - trace }
}

export fun or_stops: () -> Int32 = {
    mut val trace = 0
    val r = ({ trace = trace * 10 + 1
        false }) || ({ trace = trace * 10 + 2
        true }) || ({ trace = trace * 10 + 3
        true })
    r then { trace } else { 0 - trace }
}
"#;
    assert_eq!(call_export_i32(source, "and_all"), 123);
    assert_eq!(call_export_i32(source, "and_stops"), -12);
    assert_eq!(call_export_i32(source, "or_stops"), 12);
}
