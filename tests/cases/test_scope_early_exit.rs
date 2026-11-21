//! Scope lifetimes meet early exits (`return`, `break`, `continue`, and the
//! `?? return` / `?? break` / `?? continue` and short-circuit forms), the
//! newer expression syntax, and the standard library.
//!
//! Every fixture runs in Wasm with the default 4096-byte arena. A fixture that
//! loops thousands of times and creates heap values on every pass would
//! exhaust that arena unless each exit path reclaims its iteration or call.
//! Fixtures run with optimization off and in release mode, with memory
//! instrumentation on and off, and instrumented runs must end with an empty
//! arena after every host call.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::module::resolve_program_imports_with_base_dir;
use restrict_lang::{
    parse_program, TypeChecker, WasmCodeGen, WasmOptimizationLevel, WasmTargetProfile,
};
use wasmi::{Engine, Instance, Linker, Module, Store};

fn instantiate(
    source: &str,
    optimization: WasmOptimizationLevel,
    instrument_memory: bool,
) -> (Store<()>, Instance) {
    let (rest, ast) = parse_program(source).unwrap_or_else(|e| panic!("parse: {e:?}\n{source}"));
    assert!(rest.trim().is_empty(), "remaining source: {rest}");
    let outside_repo = std::env::temp_dir();
    let ast = resolve_program_imports_with_base_dir(ast, Some(&outside_repo))
        .unwrap_or_else(|e| panic!("imports: {e}"));
    let mut checker = TypeChecker::new();
    checker
        .check_program(&ast)
        .unwrap_or_else(|e| panic!("typechecks: {e}\n{source}"));
    let checked_ir = build_checked_ir(&ast, &checker).expect("checked IR should build");
    let wat = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .with_optimization_level(optimization)
        .with_memory_instrumentation(instrument_memory)
        .generate_checked(&ast, &checked_ir)
        .unwrap_or_else(|e| panic!("generates: {e}\n{source}"));
    let wasm = wat::parse_str(&wat).unwrap_or_else(|e| panic!("{e}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|e| panic!("valid Wasm: {e}\n{wat}"));
    let engine = Engine::default();
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .unwrap();
    (store, instance)
}

fn global_i32(store: &Store<()>, instance: &Instance, name: &str) -> i32 {
    instance
        .get_global(store, name)
        .unwrap_or_else(|| panic!("missing global {name}"))
        .get(store)
        .i32()
        .unwrap()
}

/// Runs `run(argument)` in every codegen mode. `peak_limit` bounds the arena
/// high-water mark of instrumented runs; `None` only requires that the default
/// arena is not exhausted.
fn check(source: &str, argument: i32, expected: i32, peak_limit: Option<i32>) {
    for optimization in [WasmOptimizationLevel::None, WasmOptimizationLevel::Release] {
        for instrument in [false, true] {
            let (mut store, instance) = instantiate(source, optimization, instrument);
            let run = instance.get_typed_func::<i32, i32>(&store, "run").unwrap();
            for invocation in 0..3 {
                let got = run.call(&mut store, argument).unwrap_or_else(|e| {
                    panic!(
                        "optimization={optimization:?} instrument={instrument} invocation={invocation}: {e}\n{source}"
                    )
                });
                assert_eq!(
                    got, expected,
                    "optimization={optimization:?} instrument={instrument} invocation={invocation}\n{source}"
                );
                if instrument {
                    assert_eq!(
                        global_i32(&store, &instance, "__restrict_arena_live_bytes"),
                        0,
                        "host call must release its arena"
                    );
                }
            }
            if instrument {
                if let Some(limit) = peak_limit {
                    let peak = global_i32(&store, &instance, "__restrict_arena_peak_bytes");
                    assert!(
                        peak < limit,
                        "peak {peak} must stay below {limit} (optimization={optimization:?})\n{source}"
                    );
                }
            }
        }
    }
}

/// A loop that keeps replacing an outer value defers compaction until the
/// storage allocated since the last one is half of what was free after it, so
/// on the 4096-byte arena the high-water mark can reach about half the arena
/// plus one iteration. Loops with nothing to copy stay far below this.
const PEAK_WITH_DEFERRED_COMPACTION: i32 = 3072;

// ---------------------------------------------------------------------------
// continue
// ---------------------------------------------------------------------------

#[test]
fn continue_reclaims_the_iteration_and_keeps_outer_mutable_values() {
    check(
        r#"
record Pair { label: String, items: List<Int32> }

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val kept = "start"
    mut val total = 0
    (i < n) while {
        i = i + 1
        val label = "item" + "!"
        kept = label
        val pair = Pair { label: "unused" + "!", items: [i, i, i, i] }
        (i % 2 == 0) then { continue }
        total = total + (pair.items |> list_count)
    }
    (kept == "item!") then { 1 + total } else { 0 }
}
"#,
        5000,
        10001,
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

#[test]
fn continue_inside_nested_blocks_and_matches_reclaims_the_iteration() {
    check(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    mut val last = "none"
    (i < n) while {
        i = i + 1
        val outer = [i, i, i]
        {
            val inner = "in" + "ner"
            val picked = (i % 3) match {
                0 => { continue }
                1 => { inner }
                _ => { "two" + "!" }
            }
            last = picked
            total = total + (outer |> list_count)
        }
    }
    ((last == "two!") then { 1 } else { 0 }) + total
}
"#,
        3000,
        1 + 6000,
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

// ---------------------------------------------------------------------------
// break
// ---------------------------------------------------------------------------

#[test]
fn break_keeps_outer_mutable_heap_values_and_reclaims_the_rest() {
    check(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val best = "start"
    mut val items = [0]
    (i < 1000000) while {
        i = i + 1
        val label = "n" + "!"
        val scratch = [i, i + 1, i + 2]
        best = label
        items = scratch
        (i >= n) then { break }
    }
    val tail = (items, 2) list_get
    ((best == "n!") then { 1000 } else { 0 }) + tail
}
"#,
        4000,
        1000 + 4002,
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

#[test]
fn break_from_a_nested_loop_only_leaves_the_inner_loop() {
    check(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    mut val name = "x"
    (i < n) while {
        i = i + 1
        mut val j = 0
        (j < 100) while {
            j = j + 1
            val scratch = [i, j]
            name = "k" + "!"
            (j >= 3) then { break }
            total = total + (scratch |> list_count)
        }
    }
    ((name == "k!") then { 1 } else { 0 }) + total
}
"#,
        1500,
        1 + 1500 * 4,
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

// ---------------------------------------------------------------------------
// return
// ---------------------------------------------------------------------------

#[test]
fn return_from_a_loop_preserves_the_returned_record_graph() {
    check(
        r#"
record Found { name: String, items: List<Int32>, tags: List<String> }

fun search: (limit: Int32) -> Found = {
    mut val i = 0
    (i < 1000) while {
        i = i + 1
        val tmp = [i, i + 1]
        val noise = "noise" + "!"
        (i > limit) then {
            return Found { name: "found" + "!", items: tmp, tags: [noise, "t" + "ag"] }
        }
    }
    Found { name: "none", items: [], tags: [] }
}

export fun run: (n: Int32) -> Int32 = {
    mut val k = 0
    mut val total = 0
    (k < n) while {
        val f = (k % 5) search
        f match {
            Found { name, items, tags } => {
                (name == "found!") then { total = total + 1 }
                ((tags, 1) list_get == "tag") then { total = total + 1 }
                total = total + ((items, 0) list_get) - (k % 5) - 1
            }
        }
        k = k + 1
    }
    total
}
"#,
        2000,
        4000,
        Some(1024),
    );
}

#[test]
fn return_from_nested_blocks_and_with_scopes_keeps_the_value() {
    check(
        r#"
fun pick: (n: Int32) -> String = {
    val a = [n, n, n]
    {
        val b = "b" + "b"
        with Arena {
            val c = "c" + "c"
            (n % 2 == 0) then {
                {
                    return b + c
                }
            }
        }
        (n % 3 == 0) then { return "three" + "!" }
    }
    "odd" + "!!!!"
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < n) while {
        val s = i pick
        total = total + (s match {
            "bbcc" => { 1 }
            "three!" => { 10 }
            "odd!!!!" => { 100 }
            _ => { 100000 }
        })
        i = i + 1
    }
    total
}
"#,
        3000,
        // evens: 1500; odd multiples of 3: 500; remaining odds: 1000
        1500 + 500 * 10 + 1000 * 100,
        Some(1024),
    );
}

#[test]
fn return_inside_a_callable_leaves_only_that_callable() {
    check(
        r#"
fun apply_all: (items: List<Int32>) -> List<String> = {
    (items, |x: Int32| {
        val scratch = [x, x]
        (x > 2) then { return "big" + "!" }
        "small" + "?"
    }) map
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < n) while {
        val out = [1, 2, 3, 4] apply_all
        val picked = (out, 2) list_get
        total = total + 4
        picked match {
            "big!" => { total = total + 1 }
            _ => { total = total }
        }
        i = i + 1
    }
    total
}
"#,
        1500,
        1500 * 5,
        Some(1024),
    );
}

// ---------------------------------------------------------------------------
// ?? and short-circuit forms
// ---------------------------------------------------------------------------

#[test]
fn coalesce_with_return_break_and_continue_reclaims_and_preserves() {
    check(
        r#"
fun lookup: (n: Int32) -> Option<String> = {
    (n % 4 == 0) then { () Option::None } else { ("v" + "!") Option::Some }
}

fun via_return: (n: Int32) -> String = {
    val waste = [n, n, n]
    val text = n lookup ?? return "missing" + "?"
    text + "ok"
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    mut val last = "none"
    (i < n) while {
        i = i + 1
        val scratch = [i, i]
        val text = i lookup ?? continue
        last = text
        val r = i via_return
        total = total + (r match {
            "missing?" => { 100 }
            "v!ok" => { 11 }
            _ => { 100000 }
        })
    }
    mut val j = 0
    mut val stopped = 0
    (j < 100000) while {
        j = j + 1
        val scratch = [j, j]
        val text = j lookup ?? break
        stopped = j
    }
    ((last == "v!") then { 1 } else { 0 }) + total + stopped
}
"#,
        2000,
        // i in 1..=2000: 1500 non-multiples of 4 -> total 1500 + 1500*10 + 500 * 0
        // (multiples of 4 are skipped by `continue`, so they never reach via_return)
        1 + 16500 + 3,
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

#[test]
fn short_circuit_right_operand_with_early_exit_reclaims() {
    check(
        r#"
fun lookup: (n: Int32) -> Option<Int32> = {
    (n % 3 == 0) then { () Option::None } else { n Option::Some }
}

fun guarded_or: (ready: Boolean, n: Int32) -> String = {
    val waste = [n, n]
    ((ready) || ((n lookup ?? return "early" + "!") > 0)) then { "yes" + "!" } else { "no" + "!" }
}

fun guarded_and: (ready: Boolean, n: Int32) -> String = {
    val waste = [n, n]
    ((ready) && ((n lookup ?? return "stop" + "!") > 0)) then { "yes" + "!" } else { "no" + "!" }
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 1
    mut val total = 0
    (i <= n) while {
        val a = (false, i) guarded_or
        val b = (true, i) guarded_and
        total = total + (a match {
            "early!" => { 1 }
            "yes!" => { 100 }
            _ => { 100000 }
        })
        total = total + (b match {
            "stop!" => { 10 }
            _ => { 0 }
        })
        i = i + 1
    }
    mut val k = 0
    mut val seen = 0
    (k < 100000) while {
        k = k + 1
        val scratch = [k, k]
        ((k > 1000000) || ((k lookup ?? break) > 0)) then { seen = k } else { seen = 0 }
    }
    total + seen
}
"#,
        1500,
        // multiples of 3 up to 1500: 500 -> early + stop = 11 each
        500 * 11 + 1000 * 100 + 2,
        Some(1024),
    );
}

// ---------------------------------------------------------------------------
// Newer expression syntax
// ---------------------------------------------------------------------------

#[test]
fn index_match_bindings_and_bare_variants_keep_heap_values() {
    check(
        r#"
enum Mode { Quiet, Loud(String) }
record Box { mode: Mode, names: List<String> }

fun make: (n: Int32) -> Box = {
    val waste = [n, n, n]
    val names = ["a" + "1", "b" + "2", "c" + "3"]
    (n % 2 == 0) then {
        Box { mode: Mode::Quiet, names: names }
    } else {
        Box { mode: ("loud" + "!") Mode::Loud, names: names }
    }
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < n) while {
        val box = i make
        val score = box match {
            Box { mode, names } => {
                val second = names[1]
                val weight = mode match {
                    Mode::Quiet => { 1 }
                    Mode::Loud(text) => { (text == "loud!") then { 2 } else { 0 } }
                }
                (second == "b2") then { weight } else { 0 }
            }
        }
        total = total + score
        i = i + 1
    }
    total
}
"#,
        3000,
        1500 + 1500 * 2,
        Some(1024),
    );
}

#[test]
fn bare_variants_and_coalesce_survive_function_exit() {
    check(
        r#"
enum Level { Info, Warn(String) }

fun level_of: (n: Int32) -> Level = {
    val scratch = [n, n]
    (n % 2 == 0) then { Level::Info } else { ("warn" + "!") Level::Warn }
}

fun first_or_default: (items: List<String>) -> String = {
    val head = items |> list_head ?? ("empty" + "!")
    head + "."
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < n) while {
        val level = i level_of
        total = total + (level match {
            Level::Info => { 1 }
            Level::Warn(text) => { (text == "warn!") then { 2 } else { 0 } }
        })
        val nothing: List<String> = []
        ((nothing first_or_default) == "empty!.") then { total = total + 100 }
        ((["x" + "y"] first_or_default) == "xy.") then { total = total + 1000 }
        i = i + 1
    }
    total
}
"#,
        2000,
        1000 + 1000 * 2 + 2000 * 100 + 2000 * 1000,
        Some(1024),
    );
}

#[test]
fn anonymous_scopes_and_scoped_clauses_in_pipe_stages_reclaim_their_temporaries() {
    check(
        r#"
fun build: (n: Int32) -> List<String> = {
    ["a" + "b", "c" + "d", "e" + "f"]
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    mut val last = ""
    (i < n) while {
        val joined = i build |> { |names: List<String>|
            val scratch = [i, i, i]
            (names, 1) list_get + "!"
        }
        val lengths = i build map { |s|
            val scratch = [1, 2]
            s |> string_length
        }
        last = joined
        total = total + (lengths |> list_length)
        i = i + 1
    }
    ((last == "cd!") then { 1 } else { 0 }) + total
}
"#,
        2000,
        1 + 2000 * 3,
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

// ---------------------------------------------------------------------------
// Standard library
// ---------------------------------------------------------------------------

#[test]
fn std_map_updates_in_a_loop_keep_their_contents() {
    check(
        r#"
import std.map.*

export fun run: (n: Int32) -> Int32 = {
    mut val m: StringMap<String> = () smap_empty
    mut val i = 0
    (i < n) while {
        val key = (i % 3 == 0) then { "zero" } else { (i % 3 == 1) then { "one" } else { "two" } }
        m = (m, key, "v" + "!") smap_put
        i = i + 1
    }
    m { |table|
        val a = ((table, "zero") smap_get, "") option_unwrap_or
        val b = ((table, "one") smap_get, "") option_unwrap_or
        val c = ((table, "two") smap_get, "") option_unwrap_or
        val d = ((table, "three") smap_get, "none") option_unwrap_or
        ((a == "v!" && b == "v!" && c == "v!" && d == "none") then { 100 } else { 0 }) + (table |> smap_len)
    }
}
"#,
        1500,
        103,
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

#[test]
fn std_map_counter_values_survive_repeated_replacement() {
    check(
        r#"
import std.map.*

fun key_of: (i: Int32) -> String = {
    (i % 2 == 0) then { "even" } else { "odd" }
}

export fun run: (n: Int32) -> Int32 = {
    mut val counts: StringMap<Int32> = () smap_empty
    mut val i = 0
    (i < n) while {
        counts = counts { |counts|
            val current = ((counts, i key_of) smap_get, 0) option_unwrap_or
            (counts, i key_of, current + 1) smap_put
        }
        i = i + 1
    }
    counts { |counts|
        val evens = ((counts, "even") smap_get, 0) option_unwrap_or
        val odds = ((counts, "odd") smap_get, 0) option_unwrap_or
        evens * 10000 + odds
    }
}
"#,
        1000,
        500 * 10000 + 500,
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

#[test]
fn std_string_and_list_helpers_in_loops_do_not_exhaust_the_arena() {
    check(
        r#"
import std.string.*
import std.list.*

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    mut val last = ""
    (i < n) while {
        val padded = ("ab", 6, "-") string_pad_left
        val replaced = (padded, "-", "+") string_replace
        val head = ("x y z" |> string_words, 2) list_take
        val tail = ("x y z" |> string_words, 1) list_drop
        val upper = "abc" |> string_to_upper_ascii
        val range = (0, 5) list_range
        last = replaced
        total = total + (head |> list_length) + (tail |> list_length) + (range |> list_sum)
        (upper == "ABC") then { total = total + 1 }
        i = i + 1
    }
    ((last == "++++ab") then { 1000000 } else { 0 }) + total
}
"#,
        1500,
        1000000 + 1500 * (2 + 2 + 10 + 1),
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

#[test]
fn std_list_predicates_with_early_exit_inside_the_library_reclaim() {
    check(
        r#"
import std.list.*

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < n) while {
        val found = ([i, i + 1, i + 2, i + 3], |x| x > i + 1) list_find
        val any = ([i, i + 1, i + 2, i + 3], |x| x == i + 3) list_any
        val all = ([i, i + 1, i + 2, i + 3], |x| x >= i) list_all
        total = total + ((found, 0) option_unwrap_or) - i
        (any && all) then { total = total + 10 }
        i = i + 1
    }
    total
}
"#,
        1500,
        1500 * 12,
        Some(2048),
    );
}

// ---------------------------------------------------------------------------
// Return-value survival
// ---------------------------------------------------------------------------

#[test]
fn returned_nested_graphs_survive_later_allocation_pressure() {
    check(
        r#"
record Inner { name: String, scores: List<Int32> }
record Outer { inner: Inner, rows: List<List<Int32>>, label: Option<String> }

fun build: (n: Int32) -> Outer = {
    val waste = [n, n, n, n]
    val inner = Inner { name: "in" + "ner", scores: [n, n + 1] }
    val rows = [[n], [n, n], [n, n, n]]
    Outer { inner: inner, rows: rows, label: ("lab" + "el") Option::Some }
}

fun wrap: (n: Int32) -> Result<Outer, String> = {
    val built = n build
    (n % 2 == 0) then { built Result::Ok } else { ("bad" + "!") Result::Err }
}

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n]
    val s = "pressure" + "!"
    (a |> list_count) + (s |> string_length)
}

fun check_outer: (outer: Outer) -> Int32 = {
    outer match {
        Outer { inner, rows, label } => {
            val text = label ?? "missing"
            val row = (rows, 2) list_get
            val last = (row, 2) list_get
            inner match {
                Inner { name, scores } => {
                    val second = (scores, 1) list_get
                    ((name == "inner") && (text == "label") && (last == 2) && (second == 3)) then { 1 } else { 0 }
                }
            }
        }
    }
}

export fun run: (n: Int32) -> Int32 = {
    val kept = 2 wrap
    val failed = 3 wrap
    mut val i = 0
    mut val noise = 0
    (i < n) while {
        noise = noise + (i pressure)
        i = i + 1
    }
    val ok = kept match {
        Ok(outer) => { outer check_outer }
        Err(message) => { 0 }
    }
    val bad = failed match {
        Ok(outer) => { 0 }
        Err(message) => { (message == "bad!") then { 10 } else { 0 } }
    }
    ok + bad + ((noise > 0) then { 100 } else { 0 })
}
"#,
        2000,
        111,
        Some(2048),
    );
}

// ---------------------------------------------------------------------------
// Names, generics, captures, recursion
// ---------------------------------------------------------------------------

#[test]
fn program_functions_that_shadow_builtins_keep_scope_semantics() {
    check(
        r#"
fun list_length: (items: List<String>) -> Int32 = {
    val scratch = ["w" + "x"]
    (items |> list_count) + 100
}

fun abs: (x: Int32) -> String = {
    val waste = [x, x]
    "abs" + "!"
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    mut val last = ""
    (i < n) while {
        val names = ["a", "b"]
        total = total + (names list_length)
        last = i abs
        i = i + 1
    }
    ((last == "abs!") then { 1 } else { 0 }) + total
}
"#,
        1500,
        1 + 1500 * 102,
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

#[test]
fn generic_functions_preserve_heap_arguments_and_results() {
    check(
        r#"
record Pair<A, B> { first: A, second: B }

fun swap: <A, B>(p: Pair<A, B>) -> Pair<B, A> = {
    val waste = [1, 2, 3]
    p match {
        Pair { first, second } => { Pair { first: second, second: first } }
    }
}

fun twice: <T>(value: T, pick: Boolean) -> T = {
    val scratch = [1, 2]
    pick then { return value } else { value }
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < n) while {
        val p = Pair { first: "s" + "tr", second: [i, i] }
        val q = p swap
        val r = (q, true) twice
        r match {
            Pair { first, second } => {
                ((first |> list_length) == 2) then { total = total + 1 }
                (second == "str") then { total = total + 10 }
            }
        }
        i = i + 1
    }
    total
}
"#,
        1500,
        1500 * 11,
        Some(1024),
    );
}

#[test]
fn lambda_captures_and_recursion_survive_scope_exit() {
    check(
        r#"
fun make_adder: (prefix: String) -> (String) -> String = {
    val waste = [1, 2, 3]
    |suffix: String| prefix + suffix
}

fun count_down: (n: Int32, acc: String) -> String = {
    val waste = [n, n]
    (n == 0) then { return acc } else { (n - 1, acc + "x") count_down }
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < n) while {
        val add = ("pre" + "-") make_adder
        val joined = ("fix") add
        val counted = (3, "") count_down
        joined match {
            "pre-fix" => { total = total + 1 }
            _ => { total = total }
        }
        counted match {
            "xxx" => { total = total + 10 }
            _ => { total = total }
        }
        i = i + 1
    }
    total
}
"#,
        1500,
        1500 * 11,
        Some(2048),
    );
}

#[test]
fn early_exit_inside_a_context_scope_reclaims_the_context() {
    check(
        r#"
context Session {
    name: String
}

fun session_name: (flag: Boolean) -> String = {
    with Session { name: "sess" + "ion" } {
        val waste = [1, 2, 3]
        flag then { return name + "!" } else { name }
    }
}

export fun run: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < n) while {
        val a = (i % 2 == 0) session_name
        a match {
            "session!" => { total = total + 1 }
            "session" => { total = total + 10 }
            _ => { total = total + 100000 }
        }
        i = i + 1
    }
    total
}
"#,
        2000,
        1000 + 10000,
        Some(1024),
    );
}

// ---------------------------------------------------------------------------
// Exits that nothing else would reclaim
//
// In the fixtures above a later normal iteration or call often compacts the
// arena anyway. These ones leave nothing to clean up after an early exit but
// that exit itself, so they fail on an arena of 4096 bytes if it skips cleanup.
// ---------------------------------------------------------------------------

const THIRTY_TWO: &str =
    "[i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i, i]";

#[test]
fn continue_on_every_iteration_but_the_last_reclaims_each_iteration() {
    let source = format!(
        r#"
export fun run: (n: Int32) -> Int32 = {{
    mut val i = 0
    mut val seen = 0
    mut val kept = "k"
    (i < 1000000) while {{
        i = i + 1
        val big = {THIRTY_TWO}
        val label = "x" + "y"
        kept = label
        (i < n) then {{ continue }}
        seen = i + (big |> list_count) - 32
        break
    }}
    ((kept == "xy") then {{ 1 }} else {{ 0 }}) + seen
}}
"#
    );
    check(&source, 3000, 3001, Some(PEAK_WITH_DEFERRED_COMPACTION));
}

#[test]
fn coalesce_continue_on_every_iteration_but_the_last_reclaims_each_iteration() {
    let source = format!(
        r#"
fun lookup: (i: Int32, n: Int32) -> Option<String> = {{
    (i < n) then {{ () Option::None }} else {{ ("hit" + "!") Option::Some }}
}}

export fun run: (n: Int32) -> Int32 = {{
    mut val i = 0
    mut val seen = 0
    mut val kept = "k"
    (i < 1000000) while {{
        i = i + 1
        val big = {THIRTY_TWO}
        val found = (i, n) lookup ?? continue
        kept = found
        seen = i
        break
    }}
    ((kept == "hit!") then {{ 1 }} else {{ 0 }}) + seen
}}
"#
    );
    check(&source, 3000, 3001, Some(1024));
}

#[test]
fn return_from_a_loop_reclaims_the_call_without_any_later_compaction() {
    let calls = (0..40)
        .map(|k| format!("({k} heavy |> string_length)"))
        .collect::<Vec<_>>()
        .join(" + ");
    let source = format!(
        r#"
fun heavy: (n: Int32) -> String = {{
    val i = n
    val big = {THIRTY_TWO}
    mut val j = 0
    (j < 100) while {{
        j = j + 1
        val more = {THIRTY_TWO}
        (j > 2) then {{ return "r" + "!" }}
    }}
    "none"
}}

export fun run: (n: Int32) -> Int32 = {{
    {calls}
}}
"#
    );
    check(&source, 0, 80, Some(2048));
}

#[test]
fn return_from_nested_scopes_reclaims_the_call_without_any_later_compaction() {
    let calls = (0..40)
        .map(|k| format!("({k} heavy |> list_length)"))
        .collect::<Vec<_>>()
        .join(" + ");
    let source = format!(
        r#"
fun heavy: (i: Int32) -> List<String> = {{
    val big = {THIRTY_TWO}
    {{
        val more = {THIRTY_TWO}
        with Arena {{
            val deeper = {THIRTY_TWO}
            (i >= 0) then {{
                {{
                    return ["kept" + "!", "also" + "!"]
                }}
            }}
        }}
    }}
    []
}}

export fun run: (n: Int32) -> Int32 = {{
    {calls}
}}
"#
    );
    check(&source, 0, 80, Some(2048));
}

// ---------------------------------------------------------------------------
// Safety of skipped exits
//
// An early exit leaves the inner scopes without running their own exit code.
// Whatever lives in an enclosing mutable binding must still be intact once the
// enclosing exit has run, even after a lot of later allocation.
// ---------------------------------------------------------------------------

#[test]
fn break_out_of_an_inner_block_keeps_values_assigned_to_outer_bindings() {
    check(
        r#"
record Holder { text: String, items: List<Int32> }

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    val s = "pressure" + "!"
    (a |> list_count) + (s |> string_length)
}

export fun run: (n: Int32) -> Int32 = {
    mut val keep = "a"
    mut val holder = Holder { text: "x", items: [0] }
    mut val i = 0
    (i < 10) while {
        i = i + 1
        {
            val inner = "in" + "ner"
            val items = [i, i + 1, i + 2]
            keep = inner
            holder = Holder { text: "held" + "!", items: items }
            (i >= 3) then {
                {
                    break
                }
            }
        }
    }
    mut val j = 0
    mut val noise = 0
    (j < n) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    val kept_ok = keep match {
        "inner" => { 1 }
        _ => { 0 }
    }
    val held_ok = holder match {
        Holder { text, items } => {
            val last = (items, 2) list_get
            ((text == "held!") && (last == 5)) then { 10 } else { 0 }
        }
    }
    kept_ok + held_ok + ((noise > 0) then { 100 } else { 0 })
}
"#,
        1000,
        111,
        Some(1024),
    );
}

#[test]
fn continue_out_of_blocks_and_arena_scopes_keeps_outer_values() {
    check(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val keep = "a"
    mut val total = 0
    mut val i = 0
    (i < n) while {
        i = i + 1
        {
            val inner = "in" + "ner"
            with Arena {
                val deeper = [i, i, i, i, i, i, i, i]
                keep = inner
                (i % 2 == 0) then { continue }
                total = total + (deeper |> list_count)
            }
        }
    }
    ((keep == "inner") then { 1 } else { 0 }) + total
}
"#,
        3000,
        1 + 1500 * 8,
        Some(PEAK_WITH_DEFERRED_COMPACTION),
    );
}

#[test]
fn return_value_built_in_an_inner_scope_survives_the_skipped_exits() {
    check(
        r#"
record Report { title: String, rows: List<List<Int32>> }

fun build: (n: Int32) -> Report = {
    val outer = [n, n, n, n]
    {
        val rows = [[n], [n, n + 1]]
        with Arena {
            val title = "re" + "port"
            val extra = [n, n]
            return Report { title: title, rows: rows }
        }
    }
    Report { title: "unreachable", rows: [] }
}

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

export fun run: (n: Int32) -> Int32 = {
    val report = 7 build
    mut val j = 0
    mut val noise = 0
    (j < 1000) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    report match {
        Report { title, rows } => {
            val second = (rows, 1) list_get
            val value = (second, 1) list_get
            ((title == "report") && (value == 8)) then { 1 } else { 0 }
        }
    }
}
"#,
        0,
        1,
        Some(1024),
    );
}

// ---------------------------------------------------------------------------
// Cost of exit code
// ---------------------------------------------------------------------------

fn wat_of(source: &str) -> String {
    let (rest, ast) = parse_program(source).expect("parses");
    assert!(rest.trim().is_empty(), "remaining source: {rest}");
    let mut checker = TypeChecker::new();
    checker.check_program(&ast).expect("typechecks");
    let checked_ir = build_checked_ir(&ast, &checker).expect("checked IR should build");
    WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .generate_checked(&ast, &checked_ir)
        .expect("generates")
}

fn function_wat<'a>(wat: &'a str, name: &str) -> &'a str {
    let start = wat
        .find(&format!("(func ${name} "))
        .unwrap_or_else(|| panic!("function {name} is emitted"));
    let rest = &wat[start..];
    let end = rest[1..].find("\n  (func ").map_or(rest.len(), |at| at + 1);
    &rest[..end]
}

#[test]
fn scopes_that_cannot_allocate_emit_no_exit_code() {
    let wat = wat_of(
        r#"
fun add: (a: Int32, b: Int32) -> Int32 = {
    a + b
}

fun sum_to: (limit: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < limit) while {
        i = i + 1
        (i % 2 == 0) then { continue }
        total = total + ((i, 1) add)
    }
    total
}

export fun run: (n: Int32) -> Int32 = { n sum_to }
"#,
    );
    for name in ["add", "sum_to", "run"] {
        let body = function_wat(&wat, name);
        assert!(
            !body.contains("Scope lifetime checkpoint") && !body.contains("$__restrict_scope$"),
            "{name} allocates nothing and needs no scope code:\n{body}"
        );
    }
}

#[test]
fn scopes_without_surviving_heap_data_only_move_the_cursor_back() {
    let wat = wat_of(
        r#"
fun total: (n: Int32) -> Int32 = {
    val scratch = [n, n, n]
    scratch |> list_count
}
"#,
    );
    let body = function_wat(&wat, "total");
    assert!(body.contains("Scope lifetime checkpoint"), "{body}");
    assert!(
        !body.contains("call $__restrict_scope$prepare")
            && !body.contains("call $__restrict_scope$finish"),
        "a scalar result with no heap roots needs no copying:\n{body}"
    );
    assert!(body.contains("i32.store offset=4"), "{body}");
}
