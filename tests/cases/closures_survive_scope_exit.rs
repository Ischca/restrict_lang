//! A function value is a closure object whose environment holds the captured
//! values. Scope exits treat it like any other heap object: an old closure is
//! returned as it is, and a closure created inside the scope is copied together
//! with the values it captured. Nothing writes into an existing environment,
//! so no exit has to visit an old closure.
//!
//! These tests carry closures out of scopes that capture freshly built heap
//! values (strings, lists, records, other closures) and call them after enough
//! churn to reuse every byte that the exit should have reclaimed. They run in
//! the default 4096-byte arena and in a 1024-byte arena, in both optimization
//! levels, so a closure environment that is left behind or not relocated shows
//! up as a wrong result or a trap.
//!
//! The scope exit also relies on the checker rejecting assignment to a captured
//! `mut val`, which is pinned at the end. Those two tests are not about the
//! surface language alone: if they start failing because the rule was relaxed
//! on purpose, captured variables must become scope-exit roots again (see
//! "Roots" in src/codegen/scope_lifetime.rs), which costs closure-heavy loops
//! a measurable share of their run time.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{
    parse_program, TypeChecker, WasmCodeGen, WasmOptimizationLevel, WasmTargetProfile,
};
use wasmi::{Engine, Linker, Module, Store};

fn compile(source: &str, arena_bytes: Option<u32>, optimization: WasmOptimizationLevel) -> Vec<u8> {
    let (rest, program) =
        parse_program(source).unwrap_or_else(|err| panic!("parse failed: {err:?}\n{source}"));
    assert!(rest.trim().is_empty(), "unparsed: {rest:?}");
    let program = restrict_lang::module::resolve_program_imports_with_base_dir(
        program,
        Some(&std::env::temp_dir()),
    )
    .unwrap_or_else(|err| panic!("imports: {err}"));
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .unwrap_or_else(|err| panic!("type check failed: {err}\n{source}"));
    let checked_ir = build_checked_ir(&program, &checker).expect("checked IR should build");
    let mut codegen = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .with_optimization_level(optimization);
    if let Some(bytes) = arena_bytes {
        codegen = codegen
            .with_arena_size_bytes(bytes)
            .expect("arena size is valid");
    }
    let wat = codegen
        .generate_checked(&program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}\n{source}"));
    let wasm = wat::parse_str(&wat).unwrap_or_else(|err| panic!("WAT parse failed: {err}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| panic!("invalid Wasm: {err}\n{wat}"));
    wasm
}

/// Runs `run(n)` three times per arena size and optimization level.
fn run_everywhere(source: &str, n: i32, expected: i32) {
    run_in_arenas(source, &[None, Some(1024)], n, expected);
}

/// The same, with the arena sizes given. A program whose live data does not
/// fit in 1024 bytes uses larger ones.
fn run_in_arenas(source: &str, arenas: &[Option<u32>], n: i32, expected: i32) {
    for &arena in arenas {
        for optimization in [WasmOptimizationLevel::None, WasmOptimizationLevel::Release] {
            let wasm = compile(source, arena, optimization);
            let engine = Engine::default();
            let module = Module::new(&engine, &wasm).expect("module loads");
            let mut store = Store::new(&engine, ());
            let instance = Linker::new(&engine)
                .instantiate_and_start(&mut store, &module)
                .expect("module instantiates");
            let run = instance
                .get_typed_func::<i32, i32>(&store, "run")
                .expect("export `run`");
            for call in 0..3 {
                let got = run.call(&mut store, n).unwrap_or_else(|err| {
                    panic!("arena={arena:?} {optimization:?} call {call}: {err}\n{source}")
                });
                assert_eq!(
                    got, expected,
                    "arena={arena:?} {optimization:?} call {call}\n{source}"
                );
            }
        }
    }
}

const CHURN: &str = r#"
fun churn: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n, n, n, n, n, n, n, n, n, n, n, n, n, n, n, n, n]
    val s = "churn" + (n |> display) + "-padding-padding-padding"
    val t = "again" + (n |> display) + "-padding-padding-padding"
    (a |> list_count) + (s |> string_length) + (t |> string_length)
}

fun churn_many: (count: Int32) -> Int32 = {
    mut val j = 0
    mut val noise = 0
    (j < count) while {
        noise = noise + (j |> churn)
        j = j + 1
    }
    noise
}
"#;

#[test]
fn a_closure_built_in_a_loop_pass_survives_the_pass_and_later_churn() {
    let source = format!(
        r#"{CHURN}
export fun run: (n: Int32) -> Int32 = {{
    mut val keep: (Int32) -> Int32 = |x: Int32| x
    mut val i = 0
    (i < n) while {{
        val label = "item" + (i |> display)
        val nums = [i, i + 1, i + 2]
        keep = |x: Int32| {{ x + (label |> string_length) + (nums |> list_count) }}
        i = i + 1
    }}
    val noise = 200 churn_many
    noise > 0 then {{ (1000) keep }} else {{ 0 }}
}}
"#
    );
    // The last pass is i = 11: "item11" has 6 characters and nums has 3.
    run_everywhere(&source, 12, 1009);
}

#[test]
fn a_closure_capturing_a_record_survives_the_pass_that_built_it() {
    let source = format!(
        r#"{CHURN}
record Pack {{ label: String, nums: List<Int32> }}

export fun run: (n: Int32) -> Int32 = {{
    mut val keep: (Int32) -> Int32 = |x: Int32| x
    mut val i = 0
    (i < n) while {{
        val pack = Pack {{ label: "pack" + (i |> display), nums: [i, i, i, i] }}
        keep = |x: Int32| {{
            pack match {{
                Pack {{ label, nums }} => {{ x + (label |> string_length) + (nums |> list_count) }}
            }}
        }}
        i = i + 1
    }}
    val noise = 200 churn_many
    noise > 0 then {{ (1000) keep }} else {{ 0 }}
}}
"#
    );
    // The last pass is i = 11: "pack11" has 6 characters and nums has 4.
    run_everywhere(&source, 12, 1010);
}

#[test]
fn a_closure_returned_from_a_function_is_called_after_its_frame_is_reclaimed() {
    let source = format!(
        r#"{CHURN}
fun make_adder: (base: Int32) -> (Int32) -> Int32 = {{
    val tag = "adder" + (base |> display)
    val weights = [base, base + 1, base + 2]
    |x: Int32| {{ x + (tag |> string_length) + (weights |> list_count) }}
}}

export fun run: (n: Int32) -> Int32 = {{
    val add = n |> make_adder
    val noise = 200 churn_many
    noise > 0 then {{ (1000) add }} else {{ 0 }}
}}
"#
    );
    // "adder7" has 6 characters and weights has 3 elements.
    run_everywhere(&source, 7, 1009);
}

#[test]
fn a_closure_that_captures_a_closure_keeps_both_environments() {
    let source = format!(
        r#"{CHURN}
fun make_adder: (base: Int32) -> (Int32) -> Int32 = {{
    val tag = "adder" + (base |> display)
    |x: Int32| {{ x + (tag |> string_length) }}
}}

fun make_twice: (base: Int32) -> (Int32) -> Int32 = {{
    val inner = base |> make_adder
    val note = "twice" + (base |> display)
    val extra = [base, base]
    |x: Int32| {{ ((x) inner) + (note |> string_length) + (extra |> list_count) }}
}}

export fun run: (n: Int32) -> Int32 = {{
    val twice = n |> make_twice
    val noise = 200 churn_many
    noise > 0 then {{ (1000) twice }} else {{ 0 }}
}}
"#
    );
    // "adder7" 6, "twice7" 6, extra 2.
    run_everywhere(&source, 7, 1014);
}

#[test]
fn a_closure_that_returns_a_closure_keeps_the_outer_captures() {
    let source = format!(
        r#"{CHURN}
fun make_outer: (base: Int32) -> (Int32) -> (Int32) -> Int32 = {{
    val tag = "outer" + (base |> display)
    |a: Int32| {{
        val extra = [a, a]
        |b: Int32| {{ a + b + (tag |> string_length) + (extra |> list_count) }}
    }}
}}

export fun run: (n: Int32) -> Int32 = {{
    val outer = n |> make_outer
    val inner = (100) outer
    val noise = 200 churn_many
    noise > 0 then {{ (1000) inner }} else {{ 0 }}
}}
"#
    );
    // a = 100, b = 1000, "outer7" 6, extra 2.
    run_everywhere(&source, 7, 1108);
}

#[test]
fn closures_in_a_record_a_list_and_an_option_survive_the_scope_that_built_them() {
    let source = format!(
        r#"{CHURN}
record Handler {{ name: String, act: (Int32) -> Int32 }}

fun make_handler: (seed: Int32) -> Handler = {{
    val label = "handler" + (seed |> display)
    val bonus = [seed, seed + 1]
    Handler {{ name: label, act: |x: Int32| {{ x + (bonus |> list_count) }} }}
}}

fun make_list: (seed: Int32) -> List<(Int32) -> Int32> = {{
    val tag = "listed" + (seed |> display)
    val other = "other" + (seed |> display)
    [|x: Int32| {{ x + (tag |> string_length) }}, |x: Int32| {{ x + (other |> string_length) }}]
}}

fun make_option: (seed: Int32) -> Option<(Int32) -> Int32> = {{
    val tag = "maybe" + (seed |> display)
    (|x: Int32| {{ x + (tag |> string_length) }}) Option::Some
}}

export fun run: (n: Int32) -> Int32 = {{
    val handler = n |> make_handler
    val fns_first = n |> make_list
    val fns_second = n |> make_list
    val maybe = n |> make_option
    val noise = 200 churn_many
    noise > 0 then {{
        val act = handler.act
        val first = (fns_first, 0) list_get
        val second = (fns_second, 1) list_get
        val a = (1000) act
        val b = (1000) first
        val c = (1000) second
        val d = maybe match {{
            Some(f) => {{ (1000) f }}
            None => {{ 0 }}
        }}
        a + b + c + d
    }} else {{
        0
    }}
}}
"#
    );
    // act: 1000 + 2; "listed7" 7: 1007; "other7" 6: 1006; "maybe7" 6: 1006.
    run_everywhere(&source, 7, 4021);
}

#[test]
fn until_with_captured_heap_values_runs_thousands_of_passes_in_a_small_arena() {
    let source = r#"
import std.prelude.{until}

record Cursor { count: Int32, label: String }

export fun run: (n: Int32) -> Int32 = {
    val names = [0..50] map { "name" + (it |> display) }
    val limit = n
    val start = Cursor { count: 0, label: "start" }
    val end = start until { |cursor|
        cursor match {
            Cursor { count, label } => {
                (count >= limit) then {
                    Option::None
                } else {
                    val next_label = names[count % 50]
                    Cursor { count: count + 1, label: next_label } Option::Some
                }
            }
        }
    }
    end.count + (end.label |> string_length)
}
"#;
    // The last label is names[(3000 - 1) % 50] = "name49", 6 characters.
    run_everywhere(source, 3000, 3006);
}

#[test]
fn until_with_a_scalar_state_and_a_captured_list_of_strings() {
    let source = r#"
import std.prelude.{until}

export fun run: (n: Int32) -> Int32 = {
    val names = [0..50] map { "name" + (it |> display) }
    val limit = n
    val total = 0 until {
        (it >= limit) then {
            Option::None
        } else {
            val key = "name" + ((it % 50) |> display)
            (names[it % 50] == key) then { (it + 1) Option::Some } else { Option::None }
        }
    }
    total
}
"#;
    run_everywhere(source, 3000, 3000);
}

#[test]
fn fold_with_a_captured_heap_value_and_a_record_accumulator_over_many_passes() {
    let source = r#"
record Tally { total: Int32, last: String }

export fun run: (n: Int32) -> Int32 = {
    val names = [0..50] map { "name" + (it |> display) }
    mut val r = 0
    mut val grand = 0
    (r < n) while {
        val items = [0..100] map { it }
        val tally = (items, Tally { total: 0, last: "" }, |acc, x| {
            acc match {
                Tally { total, last } => {
                    Tally { total: total + (last |> string_length) + x, last: names[x % 50] + "!" }
                }
            }
        }) fold
        grand = grand + tally.total
        r = r + 1
    }
    grand
}
"#;
    // Each fold: sum of 0..99 is 4950, plus the length of the previous last
    // label for every pass after the first. names[x % 50] + "!" has 6 or 7
    // characters: x % 50 < 10 gives "nameN!" (6), otherwise "nameNN!" (7).
    // The label seen at pass x is the one built at pass x - 1.
    let per_fold: i32 = 4950
        + (0..99)
            .map(|x: i32| if x % 50 < 10 { 6 } else { 7 })
            .sum::<i32>();
    run_in_arenas(source, &[None, Some(3072)], 20, 20 * per_fold);
}

#[test]
fn fold_building_a_list_keeps_every_element_across_deferred_compaction() {
    let source = r#"
export fun run: (n: Int32) -> Int32 = {
    val items = [0..n] map { it }
    val built = (items, [], |acc, x| { (acc, x * 2) list_append }) fold
    (built, 0, |sum, x| ((sum * 7) + x) % 1000003) fold
}
"#;
    // An element that is lost or moved changes the order-sensitive digest.
    let expected = (0..150).fold(0i32, |sum, x| (sum * 7 + x * 2) % 1000003);
    run_in_arenas(source, &[None, Some(2048)], 150, expected);
}

#[test]
fn a_fold_inside_a_loop_keeps_the_outer_mutable_binding() {
    let source = r#"
export fun run: (n: Int32) -> Int32 = {
    mut val log: List<String> = []
    mut val round = 0
    (round < n) while {
        val items = [0..20] map { it }
        val line = (items, "", |acc, x| { (x < 3) then { acc + (x |> display) } else { acc } }) fold
        log = (log, line) list_append
        round = round + 1
    }
    (log, 0, |sum, line| sum + (line |> string_length)) fold
}
"#;
    // Every line is "012".
    run_everywhere(source, 30, 90);
}

// ---------------------------------------------------------------------------
// Fresh values through merged tail scopes
// ---------------------------------------------------------------------------
//
// A `then`, `match` or `{ }` that is the value of the scope around it has no
// exit of its own: that scope's exit reclaims its storage and promotes the
// value. These programs allocate garbage before each value, so the exit has
// to move it, then overwrite the reclaimed storage before reading it.

#[test]
fn map_blocks_return_fresh_strings_from_nested_tail_scopes() {
    let source = format!(
        r#"{CHURN}
export fun run: (n: Int32) -> Int32 = {{
    val texts = [0..n] map {{ |i|
        val junk = "junk-junk-junk-" + (i |> display)
        {{
            (junk |> string_length) > 100 then {{
                "never"
            }} else {{
                (i % 2 == 0) then {{ {{ "even" + (i |> display) }} }} else {{ "odd" + (i |> display) }}
            }}
        }}
    }}
    val noise = 200 churn_many
    val expected = [0..n] map {{ |i| (i % 2 == 0) then {{ "even" + (i |> display) }} else {{ "odd" + (i |> display) }} }}
    val same = ([0..n] map {{ |i| (texts[i] == expected[i]) then {{ 1 }} else {{ 0 }} }}, 0) fold {{ |sum, v| sum + v }}
    (noise > 0) then {{ same }} else {{ -1 }}
}}
"#
    );
    run_everywhere(&source, 12, 12);
}

#[test]
fn a_lone_string_followed_by_garbage_is_still_compacted() {
    // Each block's result is the first thing it allocates, and garbage
    // follows it. Keeping the garbage with the result would need about three
    // times the live data, which does not fit in the 1024-byte arena.
    let source = r#"
export fun run: (n: Int32) -> Int32 = {
    val texts = [0..n] map { |k|
        val text = k |> display
        val pad = "padding-padding-padding-" + (k |> display)
        (pad |> string_length) > 0 then { text } else { "" }
    }
    (texts map { it |> string_length }, 0) fold { |sum, v| sum + v }
}
"#;
    // 0..9 have one digit, 10..39 two: 10 + 60.
    run_everywhere(source, 40, 70);
}

#[test]
fn early_exits_from_merged_scopes_keep_their_values() {
    let source = format!(
        r#"{CHURN}
fun pick: (n: Int32) -> String = {{
    val junk = "junk-junk-junk-" + (n |> display)
    val key = (n % 3) Option::Some
    key match {{
        Some (r) => {{
            (r == 0) then {{
                return "zero-" + (n |> display)
            }} else {{
                (r == 1) then {{ "one-" + ((junk |> string_length) |> display) }} else {{ "two" }}
            }}
        }}
        None => {{ "none" }}
    }}
}}

fun labelled: (n: Int32) -> String = {{
    val key = (n) Option::Some
    key match {{
        Some (v) => {{
            val junk = "junk-junk-junk-" + (v |> display)
            (v > 5) then {{
                return@match "big-" + (v |> display)
            }} else {{
                "small-" + ((junk |> string_length) |> display)
            }}
        }}
        None => {{ "none" }}
    }}
}}

fun last_long: (n: Int32) -> String = {{
    mut val best = "none"
    mut val i = 0
    (i < n) while {{
        val text = "item-" + (i |> display)
        val long = i >= 10
        i = i + 1
        long then {{
            best = text + "!"
            (i > 12) then {{ break }} else {{ continue }}
        }} else {{
            best = "short"
        }}
    }}
    best
}}

export fun run: (n: Int32) -> Int32 = {{
    val a = n pick
    val b = (n + 1) pick
    val c = (n + 2) pick
    val d = n labelled
    val e = (n - 4) labelled
    val f = 20 last_long
    val g = n last_long
    val noise = 200 churn_many
    val ok = (a == "zero-6") && (b == "one-16") && (c == "two") && (d == "big-6")
        && (e == "small-16") && (f == "item-12!") && (g == "short")
    (noise > 0) && ok then {{ 1 }} else {{ 0 }}
}}
"#
    );
    run_everywhere(&source, 6, 1);
}

/// Shown when a test below fails: the scope-exit code depends on this rule.
const CAPTURED_ASSIGNMENT_DEPENDENCY: &str =
    "The checker now accepts assignment to a captured `mut val`. \
Scope exits do not treat captured variables as roots because of that rule \
(src/codegen/scope_lifetime.rs, \"Roots\"; docs/SCOPE_LIFETIME_IMPLEMENTATION.md, \
\"Dependencies on the type checker\"). If the change is intended, make captured \
variables roots again in `begin_scope_lifetime_if` and expect closure-heavy loops \
to slow down; if the assignment must be visible through the closure, the \
environment becomes a written object and the scope-exit invariant needs a new design.";

fn check_error(source: &str) -> String {
    let (rest, program) = parse_program(source).expect("parses");
    assert!(rest.trim().is_empty(), "unparsed: {rest:?}");
    let program = restrict_lang::module::resolve_program_imports_with_base_dir(
        program,
        Some(&std::env::temp_dir()),
    )
    .unwrap_or_else(|err| panic!("imports: {err}"));
    match TypeChecker::new().check_program(&program) {
        Ok(_) => panic!("expected a type error\n{source}"),
        Err(err) => err.to_string(),
    }
}

#[test]
fn assigning_a_captured_mut_val_inside_a_lambda_is_rejected() {
    let message = check_error(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val text = "a"
    val f = |k: Int32| {
        text = text + "b"
        k
    }
    (1) f
}
"#,
    );
    assert!(
        message.contains("cannot mutate captured variable 'text'"),
        "{message}\n\n{CAPTURED_ASSIGNMENT_DEPENDENCY}"
    );
}

#[test]
fn assigning_a_captured_mut_val_inside_an_until_block_is_rejected() {
    let message = check_error(
        r#"
import std.prelude.{until}

export fun run: (n: Int32) -> Int32 = {
    mut val text = "a"
    val r = 0 until {
        text = text + "b"
        (it < 3) then { (it + 1) Option::Some } else { Option::None }
    }
    r
}
"#,
    );
    assert!(
        message.contains("cannot mutate captured variable 'text'"),
        "{message}\n\n{CAPTURED_ASSIGNMENT_DEPENDENCY}"
    );
}
