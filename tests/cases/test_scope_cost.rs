//! Cost of scope exits, and the safety of the shortcuts that keep it small.
//!
//! An exit visits only what the scope created plus the bindings that can still
//! change. It must not walk live data that merely surrounds the scope, so the
//! work of a loop that makes temporary strings has to be independent of how big
//! the live data next to it is. The cost is measured in wasmi fuel (executed
//! instructions), which is deterministic.
//!
//! The second half exercises `array_set` on arrays of heap values, which
//! returns a new array that holds pointers to older and to newer elements (the
//! array it is given is never written), and the bindings that the root
//! narrowing keeps or drops.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::module::resolve_program_imports_with_base_dir;
use restrict_lang::{
    parse_program, TypeChecker, WasmCodeGen, WasmOptimizationLevel, WasmTargetProfile,
};
use wasmi::{Config, Engine, Instance, Linker, Module, Store};

const BIG_ARENA: u32 = 1 << 20;

fn build(
    source: &str,
    arena: Option<u32>,
    optimization: WasmOptimizationLevel,
    fuel: bool,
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
    let mut codegen = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .with_optimization_level(optimization)
        .with_memory_instrumentation(true);
    if let Some(bytes) = arena {
        codegen = codegen.with_arena_size_bytes(bytes).unwrap();
    }
    let checked_ir = build_checked_ir(&ast, &checker).expect("checked IR should build");
    let wat = codegen
        .generate_checked(&ast, &checked_ir)
        .unwrap_or_else(|e| panic!("generates: {e}\n{source}"));
    let wasm = wat::parse_str(&wat).unwrap_or_else(|e| panic!("{e}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|e| panic!("valid Wasm: {e}\n{wat}"));
    let mut config = Config::default();
    config.consume_fuel(fuel);
    let engine = Engine::new(&config);
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(&engine, ());
    if fuel {
        store.set_fuel(u64::MAX).unwrap();
    }
    let instance = Linker::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .unwrap();
    (store, instance)
}

/// Instructions that `run(n, m)` executes.
fn fuel_of(source: &str, n: i32, m: i32) -> (u64, i32) {
    let (mut store, instance) = build(source, Some(BIG_ARENA), WasmOptimizationLevel::None, true);
    let run = instance
        .get_typed_func::<(i32, i32), i32>(&store, "run")
        .unwrap();
    let before = store.get_fuel().unwrap();
    let result = run
        .call(&mut store, (n, m))
        .unwrap_or_else(|e| panic!("run({n}, {m}): {e}\n{source}"));
    (before - store.get_fuel().unwrap(), result)
}

/// The instructions of the temporary-string loop alone (`m` passes minus none),
/// for live data of size `n`.
fn loop_fuel(source: &str, n: i32, m: i32) -> u64 {
    let (with_loop, result) = fuel_of(source, n, m);
    let (without_loop, base) = fuel_of(source, n, 0);
    assert_eq!(
        result - base,
        // each pass adds the length of "t" + the decimal digits of j
        (0..m).map(|j| 1 + j.to_string().len() as i32).sum::<i32>(),
        "the loop must compute the same totals whatever the live data is"
    );
    with_loop - without_loop
}

fn assert_independent_of_live_data(label: &str, source: &str, small: i32, large: i32) {
    let m = 500;
    let small_cost = loop_fuel(source, small, m);
    let large_cost = loop_fuel(source, large, m);
    assert!(
        large_cost * 2 <= small_cost * 3,
        "{label}: the loop costs {small_cost} instructions beside {small} live elements \
         and {large_cost} beside {large}; it must not grow with the live data"
    );
}

fn template(declarations: &str, setup: &str, grow: &str, finish: &str) -> String {
    format!(
        r#"
{declarations}

export fun run: (n: Int32, m: Int32) -> Int32 = {{
{setup}
    mut val i = 0
    (i < n) while {{
        {grow}
        i = i + 1
    }}
    mut val j = 0
    mut val total = 0
    (j < m) while {{
        val temp = "t" + (j |> display)
        total = total + (temp |> string_length)
        j = j + 1
    }}
    total + ({finish})
}}
"#
    )
}

#[test]
fn loop_cost_is_independent_of_a_live_list_of_strings() {
    let source = template(
        "",
        r#"    mut val names = ["seed"]"#,
        r#"names = (names, "name") list_append"#,
        "names |> list_length",
    );
    assert_independent_of_live_data("List<String>", &source, 10, 1600);
}

#[test]
fn loop_cost_is_independent_of_a_live_list_of_ints() {
    let source = template(
        "",
        "    mut val numbers = [0]",
        "numbers = (numbers, i) list_append",
        "numbers |> list_length",
    );
    assert_independent_of_live_data("List<Int32>", &source, 10, 1600);
}

#[test]
fn loop_cost_is_independent_of_a_live_list_of_records() {
    let source = template(
        "record Item { name: String, weight: Int32 }",
        r#"    mut val items = [Item { name: "seed", weight: 0 }]"#,
        r#"items = (items, Item { name: "name", weight: i }) list_append"#,
        "items |> list_length",
    );
    assert_independent_of_live_data("List<Item>", &source, 10, 300);
}

#[test]
fn loop_cost_is_independent_of_a_live_list_of_option_strings() {
    let source = template(
        "",
        r#"    mut val items: List<Option<String>> = [("seed") Option::Some]"#,
        r#"items = (items, ("name") Option::Some) list_append"#,
        "items |> list_length",
    );
    assert_independent_of_live_data("List<Option<String>>", &source, 10, 300);
}

#[test]
fn loop_cost_is_independent_of_a_live_record_holding_strings() {
    let source = template(
        "record Big { names: List<String>, label: String }",
        r#"    mut val big = Big { names: ["seed"], label: "label" }"#,
        r#"big = big match { Big { names, label } => { Big { names: (names, "name") list_append, label: label } } }"#,
        r#"big match { Big { names, label } => { (names |> list_length) + (label |> string_length) } }"#,
    );
    assert_independent_of_live_data("Big", &source, 10, 400);
}

#[test]
fn loop_cost_is_independent_of_a_live_string_map() {
    let source = template(
        "import std.map.*",
        "    mut val table: StringMap<String> = () smap_empty",
        r#"table = (table, "k" + (i |> display), "value") smap_put"#,
        "table |> smap_len",
    );
    assert_independent_of_live_data("StringMap<String>", &source, 8, 160);
}

#[test]
fn loop_cost_is_independent_of_immutable_live_data() {
    let source = r#"
fun build: (n: Int32) -> List<String> = {
    mut val names = ["seed"]
    mut val i = 0
    (i < n) while {
        names = (names, "name") list_append
        i = i + 1
    }
    names
}

fun churn: (names: List<String>, m: Int32) -> Int32 = {
    mut val j = 0
    mut val total = 0
    (j < m) while {
        val temp = "t" + (j |> display)
        total = total + (temp |> string_length)
        j = j + 1
    }
    total + (names |> list_length)
}

export fun run: (n: Int32, m: Int32) -> Int32 = {
    val names = n build
    mut val j = 0
    mut val total = 0
    (j < m) while {
        val temp = "t" + (j |> display)
        total = total + (temp |> string_length)
        j = j + 1
    }
    val kept = (names, 0) churn
    total + kept
}
"#;
    // `churn` adds `n` to the result for the same `m = 0` baseline, so only
    // compare costs.
    let m = 300;
    let small = fuel_of(source, 10, m).0 - fuel_of(source, 10, 0).0;
    let large = fuel_of(source, 1500, m).0 - fuel_of(source, 1500, 0).0;
    assert!(
        large * 2 <= small * 3,
        "immutable live data: {small} instructions beside 10 elements, {large} beside 1500"
    );
}

// ---------------------------------------------------------------------------
// array_set returns a new array that holds a newly built value
// ---------------------------------------------------------------------------

fn run_checked(source: &str, n: i32, expected: i32) {
    for optimization in [WasmOptimizationLevel::None, WasmOptimizationLevel::Release] {
        let (mut store, instance) = build(source, None, optimization, false);
        let run = instance.get_typed_func::<i32, i32>(&store, "run").unwrap();
        for _ in 0..3 {
            assert_eq!(
                run.call(&mut store, n)
                    .unwrap_or_else(|e| panic!("{optimization:?}: {e}\n{source}")),
                expected,
                "{optimization:?}\n{source}"
            );
        }
    }
}

#[test]
fn array_set_in_a_loop_survives_the_iteration_exit() {
    run_checked(
        r#"
fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    val s = "pressure" + "!"
    (a |> list_count) + (s |> string_length)
}

export fun run: (n: Int32) -> Int32 = {
    mut val arr: Array<String, 4> = ["a", "b", "c", "d"]
    mut val i = 0
    (i < n) while {
        val fresh = "v" + (i |> display)
        arr = (arr, i % 4, fresh) array_set
        i = i + 1
    }
    mut val j = 0
    mut val noise = 0
    (j < 400) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    arr { |cells|
        val a = (cells, 0) array_get
        val b = (cells, 1) array_get
        val c = (cells, 2) array_get
        val d = (cells, 3) array_get
        ((a == "v8") && (b == "v9") && (c == "v10") && (d == "v11")) then { 1 } else { 0 }
    }
}
"#,
        12,
        1,
    );
}

#[test]
fn array_assigned_from_an_inner_block_survives_its_exit() {
    run_checked(
        r#"
fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

export fun run: (n: Int32) -> Int32 = {
    mut val arr: Array<String, 2> = ["x", "y"]
    {
        val inner = "in" + "ner"
        arr = (arr, 1, inner) array_set
    }
    mut val j = 0
    mut val noise = 0
    (j < 400) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    arr { |cells|
        val first = (cells, 0) array_get
        val second = (cells, 1) array_get
        ((first == "x") && (second == "inner")) then { 1 } else { 0 }
    }
}
"#,
        0,
        1,
    );
}

#[test]
fn array_returned_by_a_callee_after_array_set_leaves_the_argument_unchanged() {
    run_checked(
        r#"
fun fill: (arr: Array<String, 3>, base: Int32) -> Array<String, 3> = {
    val waste = [base, base, base, base]
    (arr, 2, "tail" + (base |> display)) array_set
}

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

export fun run: (n: Int32) -> Int32 = {
    val original: Array<String, 3> = ["p", "q", "r"]
    original { |o|
        val updated = (o, 7) fill
        mut val j = 0
        mut val noise = 0
        (j < 400) while {
            noise = noise + (j pressure)
            j = j + 1
        }
        updated { |u|
            val last = (u, 2) array_get
            val kept = (u, 0) array_get
            val old = (o, 2) array_get
            ((last == "tail7") && (kept == "p") && (old == "r")) then { 7 } else { 0 }
        }
    }
}
"#,
        0,
        7,
    );
}

#[test]
fn array_returned_from_a_scope_after_array_set_keeps_its_elements() {
    run_checked(
        r#"
fun make: (n: Int32) -> Array<String, 3> = {
    mut val arr: Array<String, 3> = ["a", "b", "c"]
    {
        val waste = [n, n, n, n]
        arr = (arr, 1, "mid" + (n |> display)) array_set
    }
    arr = (arr, 2, "end" + (n |> display)) array_set
    arr
}

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

export fun run: (n: Int32) -> Int32 = {
    val made = 5 make
    mut val j = 0
    mut val noise = 0
    (j < 400) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    made { |cells|
        val a = (cells, 0) array_get
        val b = (cells, 1) array_get
        val c = (cells, 2) array_get
        ((a == "a") && (b == "mid5") && (c == "end5")) then { 1 } else { 0 }
    }
}
"#,
        0,
        1,
    );
}

#[test]
fn array_inside_a_record_a_list_and_an_option_keeps_array_set_elements_and_the_originals() {
    run_checked(
        r#"
record Holder { cells: Array<String, 2>, tag: String }

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

fun update: (holder: Holder, n: Int32) -> Holder = {
    holder match {
        Holder { cells, tag } => {
            Holder { cells: (cells, 0, "rec" + (n |> display)) array_set, tag: tag }
        }
    }
}

fun first_cell: (holder: Holder) -> String = {
    holder match {
        Holder { cells, tag } => { (cells, 0) array_get }
    }
}

fun noise: (rounds: Int32) -> Int32 = {
    mut val j = 0
    mut val total = 0
    (j < rounds) while {
        total = total + (j pressure)
        j = j + 1
    }
    total
}

fun pick: (arrays: List<Array<String, 2>>) -> String = {
    val first = (arrays, 0) list_get
    (first, 1) array_get
}

fun peek: (maybe: Option<Array<String, 2>>) -> String = {
    maybe match {
        Some(cells) => { (cells, 1) array_get }
        None => { "none" }
    }
}

export fun run: (n: Int32) -> Int32 = {
    val kept = Holder { cells: ["k0", "k1"], tag: "u" }
    val seed_list: Array<String, 2> = ["l0", "l1"]
    val seed_option: Array<String, 2> = ["o0", "o1"]
    kept { |k|
        seed_list { |l|
            seed_option { |o|
                val in_list = (l, 1, "list" + (n |> display)) array_set
                val in_option = (o, 1, "opt" + (n |> display)) array_set
                val arrays = [in_list]
                val maybe = in_option Option::Some
                val changed = (k, 2) update
                val loud = 400 noise
                val from_changed = changed first_cell
                val from_kept = k first_cell
                val from_list = arrays pick
                val from_option = maybe peek
                val old_list = (l, 1) array_get
                val old_option = (o, 1) array_get
                ((from_changed == "rec2") && (from_kept == "k0") && (from_list == "list0") && (from_option == "opt0") && (old_list == "l1") && (old_option == "o1")) then { 3 } else { 0 }
            }
        }
    }
}
"#,
        0,
        3,
    );
}

// ---------------------------------------------------------------------------
// Root narrowing
// ---------------------------------------------------------------------------

#[test]
fn immutable_binding_consumed_into_an_outer_mutable_binding_survives() {
    run_checked(
        r#"
fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

export fun run: (n: Int32) -> Int32 = {
    val seed = ["a", "b"]
    mut val latest = ["start"]
    {
        val extended = (seed, "c") list_append
        latest = extended
    }
    mut val j = 0
    mut val noise = 0
    (j < 400) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    (latest |> list_length) + ((noise > 0) then { 10 } else { 0 })
}
"#,
        0,
        13,
    );
}

#[test]
fn closure_over_an_immutable_value_is_callable_after_the_scope() {
    run_checked(
        r#"
fun make_greeter: (name: String) -> (String) -> String = {
    val greeting = "hello, " + name
    |suffix: String| greeting + suffix
}

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

export fun run: (n: Int32) -> Int32 = {
    val greet = ("world") make_greeter
    mut val j = 0
    mut val noise = 0
    (j < 400) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    val text = ("!") greet
    (text == "hello, world!") then { 1 } else { 0 }
}
"#,
        0,
        1,
    );
}

#[test]
fn mutable_binding_reassigned_many_times_in_a_scope_keeps_the_last_value() {
    run_checked(
        r#"
record Pair { left: String, right: List<Int32> }

export fun run: (n: Int32) -> Int32 = {
    mut val text = "start"
    mut val pair = Pair { left: "l", right: [0] }
    mut val i = 0
    (i < 2000) while {
        val next = "s" + (i |> display)
        text = next
        pair = Pair { left: "p" + (i |> display), right: [i, i] }
        i = i + 1
    }
    val kept = pair match { Pair { left, right } => { (left == "p1999") then { right |> list_length } else { 0 } } }
    ((text == "s1999") then { 10 } else { 0 }) + kept
}
"#,
        0,
        12,
    );
}

#[test]
fn scalar_callbacks_run_without_iteration_exit_code() {
    let source = r#"
export fun run: (n: Int32) -> Int32 = {
    val items = [1, 2, 3, 4, 5, 6, 7, 8]
    (items, 0, |total, value| total + value) fold
}
"#;
    let (rest, ast) = parse_program(source).expect("parses");
    assert!(rest.trim().is_empty());
    let mut checker = TypeChecker::new();
    checker.check_program(&ast).expect("typechecks");
    let checked_ir = build_checked_ir(&ast, &checker).expect("checked IR should build");
    let wat = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .generate_checked(&ast, &checked_ir)
        .expect("generates");
    let start = wat.find("(func $run ").expect("run is emitted");
    let end = wat[start + 1..]
        .find("\n  (func ")
        .map_or(wat.len(), |at| start + 1 + at);
    let body = &wat[start..end];
    let loop_start = body.find("(loop $fold_loop").expect("fold loop");
    let loop_body = &body[loop_start..];
    let loop_body = &loop_body[..loop_body.find("br $fold_loop").expect("loop branch")];
    assert!(
        !loop_body.contains("$__restrict_scope$") && !loop_body.contains("i32.store offset=4"),
        "an allocation-free reducer needs no iteration exit:\n{loop_body}"
    );
}

// ---------------------------------------------------------------------------
// Building a collection one element at a time
//
// The loop below replaces an outer binding on every pass with a value that
// contains the previous one. Copying it at every pass makes the build cost
// quadratic with a large constant; compaction is deferred until half of the
// free arena has been used. Instruction counts are in wasmi fuel.
// ---------------------------------------------------------------------------

fn build_fuel(source: &str, n: i32) -> u64 {
    fuel_of(source, n, 0).0
}

fn int_list_source() -> String {
    template(
        "",
        "    mut val numbers = [0]",
        "numbers = (numbers, i) list_append",
        "numbers |> list_length",
    )
}

fn fold_loop_body(source: &str) -> String {
    let (rest, ast) = parse_program(source).expect("parses");
    assert!(rest.trim().is_empty());
    let mut checker = TypeChecker::new();
    checker.check_program(&ast).expect("typechecks");
    let checked_ir = build_checked_ir(&ast, &checker).expect("checked IR should build");
    let wat = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .generate_checked(&ast, &checked_ir)
        .expect("generates");
    let start = wat.find("(func $run ").expect("run is emitted");
    let end = wat[start + 1..]
        .find("\n  (func ")
        .map_or(wat.len(), |at| start + 1 + at);
    let body = &wat[start..end];
    let loop_start = body.find("(loop $fold_loop").expect("fold loop");
    let loop_body = &body[loop_start..];
    loop_body[..loop_body.find("br $fold_loop").expect("loop branch")].to_string()
}

#[test]
fn a_fold_with_a_scalar_accumulator_copies_nothing_however_much_the_reducer_captures() {
    // The reducer allocates, so each pass takes a checkpoint. It captures a
    // list and a closure; neither is replaced by a pass, so neither is a root
    // and the pass exit only moves the cursor back.
    let source = r#"
export fun run: (n: Int32) -> Int32 = {
    val names = ["a", "bb", "ccc"]
    val bonus = |value: Int32| value + 1
    val items = [1, 2, 3, 4]
    (items, 0, |total, value| {
        val label = "v" + (value |> display)
        total + (label |> string_length) + ((value) bonus) + ((names[0]) |> string_length)
    }) fold
}
"#;
    let loop_body = fold_loop_body(source);
    assert!(
        !loop_body.contains("call $__restrict_scope$prepare"),
        "a pass whose roots are all scalars only resets the cursor:\n{loop_body}"
    );
    assert!(
        loop_body.contains("i32.store offset=4"),
        "the pass exit resets the cursor:\n{loop_body}"
    );
}

#[test]
fn building_a_list_with_fold_costs_a_small_multiple_of_building_it_with_a_loop() {
    let fold_source = r#"
export fun run: (n: Int32, m: Int32) -> Int32 = {
    val items = [0..n] map { it }
    val built = (items, [0], |acc, x| { (acc, x) list_append }) fold
    built |> list_length
}
"#;
    let while_source = r#"
export fun run: (n: Int32, m: Int32) -> Int32 = {
    val items = [0..n] map { it }
    mut val built = [0]
    mut val i = 0
    (i < n) while {
        built = (built, items[i]) list_append
        i = i + 1
    }
    built |> list_length
}
"#;
    let by_fold = build_fuel(fold_source, 1600);
    let by_loop = build_fuel(while_source, 1600);
    // The reducer is a call through the function table and a loop pass is not,
    // so fold costs more; copying the list at every pass instead of deferring
    // costs well over five times as much.
    assert!(
        by_fold <= by_loop * 5,
        "fold took {by_fold} instructions and the loop {by_loop}; fold defers compaction like a loop"
    );
}

#[test]
fn building_a_list_of_strings_costs_a_small_multiple_of_building_a_list_of_ints() {
    let strings = template(
        "",
        r#"    mut val names = ["seed"]"#,
        r#"names = (names, "name") list_append"#,
        "names |> list_length",
    );
    let ints = int_list_source();
    let (strings_400, strings_1600) = (build_fuel(&strings, 400), build_fuel(&strings, 1600));
    let (ints_400, ints_1600) = (build_fuel(&ints, 400), build_fuel(&ints, 1600));
    assert!(
        strings_1600 <= ints_1600 * 3,
        "List<String> build costs {strings_1600} instructions, List<Int32> {ints_1600}"
    );
    assert!(
        strings_1600 * ints_400 <= ints_1600 * strings_400 * 2,
        "List<String> grows from {strings_400} to {strings_1600}, List<Int32> from {ints_400} to {ints_1600}"
    );
}

#[test]
fn building_lists_of_records_and_options_stays_within_a_small_multiple_of_ints() {
    let ints_1600 = build_fuel(&int_list_source(), 1600);
    let records = template(
        "record Item { name: String, weight: Int32 }",
        r#"    mut val items = [Item { name: "seed", weight: 0 }]"#,
        r#"items = (items, Item { name: "name", weight: i }) list_append"#,
        "items |> list_length",
    );
    let options = template(
        "",
        r#"    mut val items: List<Option<String>> = [("seed") Option::Some]"#,
        r#"items = (items, ("name") Option::Some) list_append"#,
        "items |> list_length",
    );
    for (label, source) in [("List<Item>", records), ("List<Option<String>>", options)] {
        let cost = build_fuel(&source, 1600);
        assert!(
            cost <= ints_1600 * 20,
            "{label} build costs {cost} instructions, List<Int32> {ints_1600}"
        );
    }
}

#[test]
fn building_a_string_map_grows_no_faster_than_its_own_lookups() {
    let source = template(
        "import std.map.*",
        "    mut val table: StringMap<String> = () smap_empty",
        r#"table = (table, "k" + (i |> display), "value") smap_put"#,
        "table |> smap_len",
    );
    let (at_100, at_200) = (build_fuel(&source, 100), build_fuel(&source, 200));
    // Every `smap_put` already walks the whole map, so doubling the size is
    // allowed to cost about four times as much, not more.
    assert!(
        at_200 <= at_100 * 5,
        "StringMap build grows from {at_100} to {at_200} instructions"
    );
}

fn run_bounded(source: &str, n: i32, expected: i32) -> i32 {
    let mut peak = 0;
    for optimization in [WasmOptimizationLevel::None, WasmOptimizationLevel::Release] {
        let (mut store, instance) = build(source, None, optimization, false);
        let run = instance.get_typed_func::<i32, i32>(&store, "run").unwrap();
        for _ in 0..2 {
            assert_eq!(
                run.call(&mut store, n)
                    .unwrap_or_else(|e| panic!("{optimization:?}: {e}\n{source}")),
                expected,
                "{optimization:?}\n{source}"
            );
        }
        peak = instance
            .get_global(&store, "__restrict_arena_peak_bytes")
            .unwrap()
            .get(&store)
            .i32()
            .unwrap();
        assert_eq!(
            instance
                .get_global(&store, "__restrict_arena_live_bytes")
                .unwrap()
                .get(&store)
                .i32(),
            Some(0),
            "a host call must release its arena"
        );
    }
    peak
}

#[test]
fn accumulated_strings_are_all_intact_during_and_after_the_loop() {
    run_bounded(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val names = ["seed"]
    mut val i = 0
    mut val midway = 0
    (i < n) while {
        names = (names, "n" + (i |> display)) list_append
        i = i + 1
        (i == 30) then {
            midway = names.length
        }
    }
    mut val j = 0
    mut val intact = 0
    names { |names|
        (j <= n) while {
            val item = (names, j) list_get
            val wanted = (j == 0) then { "seed" } else { "n" + ((j - 1) |> display) }
            (item == wanted) then { intact = intact + 1 }
            j = j + 1
        }
    }
    intact * 1000 + midway
}
"#,
        60,
        61 * 1000 + 31,
    );
}

#[test]
fn replacing_values_for_thousands_of_iterations_never_exhausts_a_small_arena() {
    let peak = run_bounded(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val latest = "start"
    mut val window = [0]
    mut val i = 0
    (i < n) while {
        latest = "v" + (i |> display)
        window = (window.length < 8) then { (window, i) list_append } else { [i] }
        i = i + 1
    }
    ((latest == "v4999") then { 10 } else { 0 }) + window.length
}
"#,
        5000,
        11,
    );
    assert!(peak < 3072, "peak {peak}");
}

#[test]
fn a_pass_that_allocates_under_half_the_arena_does_not_exhaust_it() {
    let big = three_hundred();
    let source = format!(
        r#"
export fun run: (n: Int32) -> Int32 = {{
    mut val latest = "start"
    mut val i = 0
    (i < n) while {{
        val big = {big}
        latest = "v" + (i |> display)
        i = i + 1 + ((big |> list_count) - 300)
    }}
    (latest == "v299") then {{ 1 }} else {{ 0 }}
}}
"#
    );
    let peak = run_bounded(&source, 300, 1);
    // Compaction waits until half of the free space is used, so the high-water
    // mark reaches well above a single pass but stays inside the arena.
    assert!(peak > 1500 && peak < 4096, "peak {peak}");
}

fn three_hundred() -> String {
    format!("[{}]", vec!["i"; 300].join(", "))
}

#[test]
fn accumulation_with_continue_break_and_return_keeps_the_collected_values() {
    run_bounded(
        r#"
fun gather: (n: Int32, stop: Int32) -> List<String> = {
    mut val acc = ["seed"]
    mut val i = 0
    (i < n) while {
        i = i + 1
        acc = (acc, "k" + (i |> display)) list_append
        val scratch = [i, i, i, i]
        (i % 3 == 0) then { continue }
        (i == stop) then { return acc }
    }
    acc
}

fun gather_until: (n: Int32, stop: Int32) -> List<String> = {
    mut val acc = ["seed"]
    mut val i = 0
    (i < n) while {
        i = i + 1
        acc = (acc, "k" + (i |> display)) list_append
        val scratch = [i, i, i, i]
        (i == stop) then { break }
        (i % 3 == 0) then { continue }
    }
    acc
}

fun score: (items: List<String>, length: Int32, last: String) -> Int32 = {
    val kept = items
    val count = kept.length
    val tail = (kept, count - 1) list_get
    ((count == length) && (tail == last)) then { count } else { 0 }
}

export fun run: (n: Int32) -> Int32 = {
    val returned = (n, 89) gather
    val stopped = (n, 40) gather_until
    val whole = (60, 1000) gather
    ((returned, 90, "k89") score) + ((stopped, 41, "k40") score) + ((whole, 61, "k60") score)
}
"#,
        120,
        90 + 41 + 61,
    );
}

#[test]
fn nested_accumulating_loops_keep_both_collections() {
    run_bounded(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val outer = ["o"]
    mut val i = 0
    (i < n) while {
        i = i + 1
        mut val inner = ["i"]
        mut val j = 0
        (j < 10) while {
            j = j + 1
            inner = (inner, "x" + (j |> display)) list_append
        }
        outer = (outer, "r" + ((inner |> list_length) |> display)) list_append
    }
    mut val k = 0
    mut val intact = 0
    outer { |outer|
        (k <= n) while {
            val item = (outer, k) list_get
            val wanted = (k == 0) then { "o" } else { "r11" }
            (item == wanted) then { intact = intact + 1 }
            k = k + 1
        }
    }
    intact
}
"#,
        20,
        21,
    );
}

#[test]
fn a_root_that_is_replaced_on_some_passes_and_not_others_stays_correct() {
    run_bounded(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val latest = "init"
    mut val replaced = 0
    mut val i = 0
    (i < n) while {
        i = i + 1
        val scratch = [i, i, i, i, i, i]
        (i % 2 == 0) then {
            latest = "e" + (i |> display)
            replaced = replaced + 1
        }
    }
    ((latest == "e4000") then { 1 } else { 0 }) + replaced
}
"#,
        4000,
        2001,
    );
}

#[test]
fn several_roots_of_which_only_some_change_each_pass_stay_correct() {
    run_bounded(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val a = "a0"
    mut val b = ["b0"]
    mut val c: Option<String> = () Option::None
    mut val i = 0
    (i < n) while {
        i = i + 1
        (i % 3 == 0) then { a = "a" + (i |> display) }
        (i % 3 == 1) then { b = ["b" + (i |> display)] }
        (i % 3 == 2) then { c = ("c" + (i |> display)) Option::Some }
    }
    val first = (a == "a3000") then { 1 } else { 0 }
    val second = ((b, 0) list_get == "b2998") then { 10 } else { 0 }
    val third = c match {
        Some(text) => { (text == "c2999") then { 100 } else { 0 } }
        None => { 0 }
    }
    first + second + third
}
"#,
        3000,
        111,
    );
}

#[test]
fn array_set_mixed_into_an_accumulating_loop_stays_correct() {
    run_bounded(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val arr: Array<String, 2> = ["x", "y"]
    mut val acc = ["seed"]
    mut val i = 0
    (i < n) while {
        i = i + 1
        arr = (arr, i % 2, "s" + (i |> display)) array_set
        acc = (acc, "a" + (i |> display)) list_append
    }
    val size = acc.length
    val tail = (acc, n) list_get
    arr { |cells|
        val zero = (cells, 0) array_get
        val one = (cells, 1) array_get
        ((zero == "s200") && (one == "s199") && (tail == "a200")) then { size } else { 0 }
    }
}
"#,
        200,
        201,
    );
}
