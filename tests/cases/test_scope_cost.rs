//! Cost of scope exits, and the safety of the shortcuts that keep it small.
//!
//! An exit visits only what the scope created plus the bindings that can still
//! change. It must not walk live data that merely surrounds the scope, so the
//! work of a loop that makes temporary strings has to be independent of how big
//! the live data next to it is. The cost is measured in wasmi fuel (executed
//! instructions), which is deterministic.
//!
//! The second half exercises the one case where an older object can point at a
//! newer one, `array_set` on an array of heap values, and the bindings that the
//! root narrowing keeps or drops.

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
    TypeChecker::new()
        .check_program(&ast)
        .unwrap_or_else(|e| panic!("typechecks: {e}\n{source}"));
    let mut codegen = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .with_optimization_level(optimization)
        .with_memory_instrumentation(true);
    if let Some(bytes) = arena {
        codegen = codegen.with_arena_size_bytes(bytes).unwrap();
    }
    let wat = codegen
        .generate(&ast)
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
// array_set stores a newly built value into an older array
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
        (arr, i % 4, fresh) array_set
        i = i + 1
    }
    mut val j = 0
    mut val noise = 0
    (j < 400) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    val a = (arr, 0) array_get
    val b = (arr, 1) array_get
    val c = (arr, 2) array_get
    val d = (arr, 3) array_get
    ((a == "v8") && (b == "v9") && (c == "v10") && (d == "v11")) then { 1 } else { 0 }
}
"#,
        12,
        1,
    );
}

#[test]
fn array_set_in_an_inner_block_survives_its_exit() {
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
        (arr, 1, inner) array_set
    }
    mut val j = 0
    mut val noise = 0
    (j < 400) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    val first = (arr, 0) array_get
    val second = (arr, 1) array_get
    ((first == "x") && (second == "inner")) then { 1 } else { 0 }
}
"#,
        0,
        1,
    );
}

#[test]
fn array_set_in_a_called_function_survives_the_return() {
    run_checked(
        r#"
fun fill: (arr: Array<String, 3>, base: Int32) -> Int32 = {
    val waste = [base, base, base, base]
    (arr, 2, "tail" + (base |> display)) array_set
    base
}

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

export fun run: (n: Int32) -> Int32 = {
    mut val arr: Array<String, 3> = ["p", "q", "r"]
    val used = (arr, 7) fill
    mut val j = 0
    mut val noise = 0
    (j < 400) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    val last = (arr, 2) array_get
    (last == "tail7") then { used } else { 0 }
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
        (arr, 1, "mid" + (n |> display)) array_set
    }
    (arr, 2, "end" + (n |> display)) array_set
    arr
}

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

export fun run: (n: Int32) -> Int32 = {
    mut val arr = 5 make
    mut val j = 0
    mut val noise = 0
    (j < 400) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    val a = (arr, 0) array_get
    val b = (arr, 1) array_get
    val c = (arr, 2) array_get
    ((a == "a") && (b == "mid5") && (c == "end5")) then { 1 } else { 0 }
}
"#,
        0,
        1,
    );
}

#[test]
fn array_inside_a_record_a_list_and_an_option_keeps_array_set_elements() {
    run_checked(
        r#"
record Holder { cells: Array<String, 2>, tag: String }

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

fun update: (holder: Holder, n: Int32) -> Int32 = {
    holder match {
        Holder { cells, tag } => {
            (cells, 0, "rec" + (n |> display)) array_set
            n
        }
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
    mut val kept = Holder { cells: ["k0", "k1"], tag: "u" }
    mut val in_list: Array<String, 2> = ["l0", "l1"]
    mut val in_option: Array<String, 2> = ["o0", "o1"]
    (in_list, 1, "list" + (n |> display)) array_set
    (in_option, 1, "opt" + (n |> display)) array_set
    val arrays = [in_list]
    val maybe = in_option Option::Some
    val used = (kept, 2) update
    val loud = 400 noise
    val from_kept = kept match {
        Holder { cells, tag } => { (cells, 0) array_get }
    }
    val from_list = arrays pick
    val from_option = maybe peek
    ((from_kept == "rec2") && (from_list == "list0") && (from_option == "opt0")) then { used + 1 } else { 0 }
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
    TypeChecker::new().check_program(&ast).expect("typechecks");
    let wat = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .generate(&ast)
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
