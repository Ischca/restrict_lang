//! `first_some` is the early-exit search verb: it runs a block that returns an
//! `Option` on each element in order and gives the first `Some` as it is,
//! without visiting the elements after it. These tests run every program in
//! the default 4096-byte arena and in a 1024-byte arena, in both optimization
//! levels, so a result that is left in storage a scope exit reclaims shows up
//! as a wrong value or a trap.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{
    parse_program, TypeChecker, WasmCodeGen, WasmOptimizationLevel, WasmTargetProfile,
};
use wasmi::{Engine, Linker, Module, Store};

fn check(source: &str) -> Result<(), String> {
    let (rest, program) = parse_program(source).map_err(|err| format!("parse failed: {err:?}"))?;
    if !rest.trim().is_empty() {
        return Err(format!("unparsed: {rest:?}"));
    }
    let program = restrict_lang::module::resolve_program_imports_with_base_dir(
        program,
        Some(&std::env::temp_dir()),
    )
    .map_err(|err| format!("imports: {err}"))?;
    TypeChecker::new()
        .check_program(&program)
        .map(|_| ())
        .map_err(|err| err.to_string())
}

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

fn expect_rejected(source: &str, fragments: &[&str]) {
    let error = check(source).expect_err("the program should be rejected");
    for fragment in fragments {
        assert!(
            error.contains(fragment),
            "expected {fragment:?} in the error:\n{error}\nsource:\n{source}"
        );
    }
}

/// Runs `run(n)` for each `(n, expected)` pair.
fn run_cases(source: &str, cases: &[(i32, i32)]) {
    for &(n, expected) in cases {
        run_everywhere(source, n, expected);
    }
}

// ---------------------------------------------------------------------------
// Where the hit is
// ---------------------------------------------------------------------------

const PICK: &str = r#"
fun pick: (items: List<Int32>, target: Int32) -> Int32 = {
    val hit = items first_some {
        (it == target) then { (it * 2) Option::Some } else { Option::None }
    }
    hit match {
        Some (value) => { value }
        None => { -1 }
    }
}
"#;

#[test]
fn a_list_gives_the_hit_at_the_first_middle_and_last_element_or_none() {
    let source = format!(
        r#"{PICK}
export fun run: (n: Int32) -> Int32 = {{
    ([10, 20, 30, 40], n) pick
}}
"#
    );
    run_cases(
        &source,
        &[(10, 20), (20, 40), (30, 60), (40, 80), (99, -1), (0, -1)],
    );
}

#[test]
fn the_first_of_several_hits_wins() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [3, 5, 9, 7, 11] first_some {
        (it > n) then { (it) Option::Some } else { Option::None }
    }
    hit ?? -1
}
"#,
        4,
        5,
    );
}

#[test]
fn an_empty_list_gives_none() {
    run_everywhere(
        r#"
fun nothing: () -> List<Int32> = { [] }

export fun run: (n: Int32) -> Int32 = {
    val hit = () nothing first_some {
        (it > n) then { (it) Option::Some } else { Option::None }
    }
    hit ?? -1
}
"#,
        0,
        -1,
    );
}

#[test]
fn a_range_gives_the_hit_at_the_first_middle_and_last_element_or_none() {
    let source = r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [0..5] first_some { |i|
        (i == n) then { (i * 3) Option::Some } else { Option::None }
    }
    hit ?? -1
}
"#;
    run_cases(
        source,
        &[(0, 0), (2, 6), (4, 12), (5, -1), (-1, -1), (99, -1)],
    );
}

#[test]
fn an_empty_range_gives_none() {
    let source = r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [n..n] first_some { |i| (i) Option::Some }
    hit ?? -1
}
"#;
    run_cases(source, &[(0, -1), (7, -1)]);
    let backwards = r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [n..0] first_some { |i| (i) Option::Some }
    hit ?? -1
}
"#;
    run_cases(backwards, &[(5, -1)]);
}

#[test]
fn a_range_may_start_anywhere() {
    let source = r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [10..20] first_some { |i|
        (i * i > n) then { (i) Option::Some } else { Option::None }
    }
    hit ?? -1
}
"#;
    // 10 * 10 = 100 is already past 50, so the first element is the hit.
    run_cases(source, &[(50, 10), (120, 11), (350, 19), (361, -1)]);
    let negative = r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [-5..5] first_some { |i|
        (i > n) then { (i + 100) Option::Some } else { Option::None }
    }
    hit ?? -1
}
"#;
    run_cases(negative, &[(-9, 95), (0, 101), (4, -1)]);
}

// ---------------------------------------------------------------------------
// The block does not run after the hit
// ---------------------------------------------------------------------------

#[test]
fn a_list_block_is_not_called_after_the_hit() {
    // Past the hit the block indexes outside a list, which traps.
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val zero = [0]
    val hit = [1, 2, 3, 4] first_some { |x|
        (x == n) then {
            (x) Option::Some
        } else {
            (x > n) then { (zero[5]) Option::Some } else { Option::None }
        }
    }
    hit ?? -1
}
"#,
        3,
        3,
    );
}

#[test]
fn a_range_block_is_not_called_after_the_hit() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val zero = [0]
    val hit = [0..100000] first_some { |i|
        (i == n) then {
            (i) Option::Some
        } else {
            (i > n) then { (zero[5]) Option::Some } else { Option::None }
        }
    }
    hit ?? -1
}
"#,
        7,
        7,
    );
}

#[test]
fn the_blocks_are_called_in_order_from_the_start() {
    // The block traps unless it sees the elements in order: every element
    // before the hit must be one less than the next.
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val zero = [0]
    val hit = [0..n + 1] first_some { |i|
        (i == n) then {
            (i) Option::Some
        } else {
            (i > n) then { (zero[5]) Option::Some } else { Option::None }
        }
    }
    hit ?? -1
}
"#,
        6,
        6,
    );
}

// ---------------------------------------------------------------------------
// Payload types
// ---------------------------------------------------------------------------

#[test]
fn an_int64_payload_is_kept() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [1, 2, 3, 4] first_some { |x|
        (x == n) then { (x as Int64 * 5000000000) Option::Some } else { Option::None }
    }
    hit match {
        Some (value) => { (value == 15000000000) then { 1 } else { 0 } }
        None => { -1 }
    }
}
"#,
        3,
        1,
    );
}

#[test]
fn a_float64_payload_is_kept() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [0..10] first_some { |i|
        (i == n) then { (i as Float64 * 0.5) Option::Some } else { Option::None }
    }
    hit match {
        Some (value) => { (value == 3.5) then { 1 } else { 0 } }
        None => { -1 }
    }
}
"#,
        7,
        1,
    );
}

#[test]
fn a_boolean_payload_is_kept() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [1, 2, 3] first_some { |x|
        (x == n) then { (x > 2) Option::Some } else { Option::None }
    }
    hit match {
        Some (flag) => { flag then { 1 } else { 0 } }
        None => { -1 }
    }
}
"#,
        3,
        1,
    );
}

#[test]
fn a_string_payload_is_kept() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = ["a", "bb", "ccc"] first_some {
        ((it |> string_length) == n) then { (it + "!") Option::Some } else { Option::None }
    }
    hit match {
        Some (text) => { text |> string_length }
        None => { -1 }
    }
}
"#,
        2,
        3,
    );
}

#[test]
fn a_record_payload_is_kept() {
    run_everywhere(
        r#"
record Pair {
    left: Int32,
    right: Int32
}

export fun run: (n: Int32) -> Int32 = {
    val hit = [0..10] first_some { |i|
        (i == n) then { (Pair { left: i, right: i * 2 }) Option::Some } else { Option::None }
    }
    hit match {
        Some (pair) => { pair.left + pair.right }
        None => { -1 }
    }
}
"#,
        4,
        12,
    );
}

#[test]
fn a_list_payload_is_kept() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [1, 2, 3] first_some { |x|
        (x == n) then { ([x, x + 1, x + 2]) Option::Some } else { Option::None }
    }
    hit match {
        Some (items) => { (items[0] + items[1] + items[2]) }
        None => { -1 }
    }
}
"#,
        2,
        9,
    );
}

#[test]
fn an_enum_payload_is_kept() {
    run_everywhere(
        r#"
enum Shape {
    Dot
    Square(Int32)
}

export fun run: (n: Int32) -> Int32 = {
    val hit = [0..10] first_some { |i|
        (i == n) then { ((i * 4) Shape::Square) Option::Some } else { Option::None }
    }
    hit match {
        Some (shape) => {
            shape match {
                Shape::Dot => { 0 }
                Shape::Square (side) => { side }
            }
        }
        None => { -1 }
    }
}
"#,
        5,
        20,
    );
}

#[test]
fn an_option_payload_is_kept() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [1, 2, 3] first_some { |x|
        (x == n) then {
            ((x > 1) then { (x * 10) Option::Some } else { Option::None }) Option::Some
        } else {
            Option::None
        }
    }
    hit match {
        Some (inner) => { inner ?? 77 }
        None => { -1 }
    }
}
"#,
        1,
        77,
    );
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [1, 2, 3] first_some { |x|
        (x == n) then {
            ((x > 1) then { (x * 10) Option::Some } else { Option::None }) Option::Some
        } else {
            Option::None
        }
    }
    hit match {
        Some (inner) => { inner ?? 77 }
        None => { -1 }
    }
}
"#,
        3,
        30,
    );
}

// ---------------------------------------------------------------------------
// How the result is used
// ---------------------------------------------------------------------------

#[test]
fn the_result_works_with_coalesce_match_and_a_following_pipe() {
    run_everywhere(
        r#"
fun unwrap_or_zero: (value: Option<Int32>) -> Int32 = {
    value ?? 0
}

fun inc: (value: Int32) -> Int32 = { value + 1 }

export fun run: (n: Int32) -> Int32 = {
    val coalesced = [1, 5, 9] first_some {
        (it > n) then { (it) Option::Some } else { Option::None }
    } ?? 100
    val matched = [1, 5, 9] first_some {
        (it > n) then { (it) Option::Some } else { Option::None }
    } match {
        Some (value) => { value * 10 }
        None => { 0 }
    }
    val piped = [1, 5, 9] first_some {
        (it > n) then { (it) Option::Some } else { Option::None }
    } |> unwrap_or_zero |> inc
    coalesced + matched + piped
}
"#,
        4,
        5 + 50 + 6,
    );
}

#[test]
fn a_following_scoped_verb_can_continue_from_the_result() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val found = [1, 5, 9] first_some {
        (it > n) then { (it) Option::Some } else { Option::None }
    }
    val doubled = found map { it * 2 }
    doubled ?? -1
}
"#,
        6,
        18,
    );
}

// ---------------------------------------------------------------------------
// Names the block reads
// ---------------------------------------------------------------------------

#[test]
fn the_block_reads_outer_immutable_names_each_pass() {
    run_everywhere(
        r#"
fun find_word: (words: List<String>, prefix: String) -> Option<String> = {
    words first_some {
        ((it, prefix) string_starts_with) then { (it) Option::Some } else { Option::None }
    }
}

export fun run: (n: Int32) -> Int32 = {
    val words = ["apple", "banana", "blueberry", "cherry"]
    val limit = n
    val scalar_hit = [0..10] first_some { |i|
        (i * i > limit) then { (i) Option::Some } else { Option::None }
    }
    val text_hit = (words, "bl") find_word
    (scalar_hit ?? 0) * 100 + (text_hit match {
        Some (word) => { word |> string_length }
        None => { -1 }
    })
}
"#,
        30,
        6 * 100 + 9,
    );
}

#[test]
fn the_block_reads_a_received_name_of_an_enclosing_scope() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    n { |k|
        val hit = [1, 2, 3, 4, 5] first_some {
            (it * k > 20) then { (it + k) Option::Some } else { Option::None }
        }
        (hit ?? -1) + k
    }
}
"#,
        6,
        4 + 6 + 6,
    );
}

#[test]
fn the_block_reads_a_match_arm_name() {
    run_everywhere(
        r#"
fun limit_of: (n: Int32) -> Option<Int32> = {
    (n > 0) then { (n) Option::Some } else { Option::None }
}

export fun run: (n: Int32) -> Int32 = {
    n |> limit_of match {
        Some (limit) => {
            val hit = [3, 6, 9, 12] first_some {
                (it > limit) then { (it - limit) Option::Some } else { Option::None }
            }
            hit ?? -1
        }
        None => { -2 }
    }
}
"#,
        7,
        2,
    );
}

#[test]
fn the_block_reads_an_outer_scalar_mut_val() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    mut val target = n
    target = target + 1
    val hit = [1, 2, 3, 4, 5] first_some {
        (it == target) then { (it * 100) Option::Some } else { Option::None }
    }
    hit ?? -1
}
"#,
        2,
        300,
    );
}

// ---------------------------------------------------------------------------
// return@first_some
// ---------------------------------------------------------------------------

#[test]
fn a_labelled_return_gives_some_or_none_for_one_invocation() {
    let source = r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [1, 2, 3, 4, 5] first_some {
        (it == n) then { return@first_some ((it * 7) Option::Some) }
        (it == 2) then { return@first_some Option::None }
        Option::None
    }
    hit ?? -1
}
"#;
    // For n = 4 the element 2 ends its invocation with `None`, so the search
    // goes on to the element 4. For n = 2 the `Some` return comes first.
    run_cases(source, &[(4, 28), (2, 14), (9, -1), (5, 35)]);
}

#[test]
fn a_labelled_return_with_a_label_on_the_block() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [1, 2, 3, 4, 5] first_some found@{ |x|
        (x > n) then { return@found ((x * 2) Option::Some) }
        Option::None
    }
    hit ?? -1
}
"#,
        3,
        8,
    );
}

// ---------------------------------------------------------------------------
// Heap payloads and reclamation
// ---------------------------------------------------------------------------

#[test]
fn a_heap_payload_built_in_the_block_survives_the_scope_exit() {
    run_everywhere(
        r#"
fun label_of: (n: Int32) -> String = {
    val hit = [0..8] first_some { |i|
        (i == n - (n / 8) * 8) then {
            ("item-" + (i |> display) + "-padding-padding") Option::Some
        } else {
            Option::None
        }
    }
    hit ?? "none"
}

export fun run: (n: Int32) -> Int32 = {
    mut val total = 0
    mut val i = 0
    (i < n) while {
        total = total + (i |> label_of |> string_length)
        i = i + 1
    }
    total
}
"#,
        3000,
        // "item-D-padding-padding" is 22 characters for a single digit D.
        3000 * 22,
    );
}

#[test]
fn a_heap_payload_built_from_a_list_element_survives_the_scope_exit() {
    run_everywhere(
        r#"
fun joined: (words: List<String>, wanted: Int32) -> String = {
    val hit = words first_some {
        ((it |> string_length) == wanted) then {
            (it + "/" + it + "/" + it) Option::Some
        } else {
            Option::None
        }
    }
    hit ?? "none"
}

export fun run: (n: Int32) -> Int32 = {
    mut val total = 0
    mut val i = 0
    (i < n) while {
        val words = ["a" + (i |> display), "bb" + (i |> display), "ccc" + (i |> display)]
        total = total + ((words, 3 + (i |> display |> string_length)) joined |> string_length)
        i = i + 1
    }
    total
}
"#,
        2000,
        // "ccc" followed by the digits of i, repeated three times with two
        // separators; the digit count is added after the loop below.
        (0..2000)
            .map(|i: i32| {
                let digits = i.to_string().len() as i32;
                3 * (3 + digits) + 2
            })
            .sum(),
    );
}

#[test]
fn a_miss_in_a_long_list_does_not_pile_up_storage() {
    // Every pass builds a string that is dropped when the block returns
    // `None`. In a 1024-byte arena this only fits if each pass is reclaimed.
    run_in_arenas(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [0..n] first_some { |i|
        ("garbage-garbage-" + (i |> display) |> string_length) > 1000 then {
            (i) Option::Some
        } else {
            Option::None
        }
    }
    hit ?? -1
}
"#,
        &[None, Some(1024)],
        5000,
        -1,
    );
}

#[test]
fn a_miss_in_a_long_list_value_does_not_pile_up_storage() {
    let items = (0..600)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    run_in_arenas(
        &format!(
            r#"
export fun run: (n: Int32) -> Int32 = {{
    val hit = [{items}] first_some {{
        (("garbage-garbage-" + (it |> display) |> string_length) > 1000) then {{
            (it) Option::Some
        }} else {{
            Option::None
        }}
    }}
    hit ?? -1
}}
"#
        ),
        &[None, Some(8192)],
        0,
        -1,
    );
}

// ---------------------------------------------------------------------------
// Nesting
// ---------------------------------------------------------------------------

#[test]
fn first_some_nests_inside_first_some() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [1, 2, 3, 4] first_some { |a|
        [1..6] first_some { |b|
            (a * b == n) then { (a * 10 + b) Option::Some } else { Option::None }
        }
    }
    hit ?? -1
}
"#,
        6,
        // The first `a` that has a `b` below 6 with a * b = 6 is a = 2, b = 3.
        23,
    );
}

#[test]
fn first_some_nests_inside_map_and_fold() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val mapped = [2, 3, 5] map { |a|
        ([1..9] first_some { |b| (a * b > n) then { (b) Option::Some } else { Option::None } }) ?? 0
    }
    val folded = ([2, 3, 5], 0) fold { |acc, a|
        acc + (([1..9] first_some { |b| (a * b > n) then { (b) Option::Some } else { Option::None } }) ?? 0)
    }
    (mapped, folded) { |m, f|
        (m[0] * 100 + m[1] * 10 + m[2]) * 1000 + f
    }
}
"#,
        10,
        // a = 2 -> b = 6, a = 3 -> b = 4, a = 5 -> b = 3
        (6 * 100 + 4 * 10 + 3) * 1000 + 13,
    );
}

#[test]
fn map_and_fold_nest_inside_first_some() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val hit = [1, 2, 3, 4] first_some { |a|
        val total = ([1..a + 1] map { it * 2 }, 0) fold { |acc, v| acc + v }
        (total > n) then { (total) Option::Some } else { Option::None }
    }
    hit ?? -1
}
"#,
        10,
        // a = 1: 2, a = 2: 6, a = 3: 12 is the first above 10
        12,
    );
}

// ---------------------------------------------------------------------------
// Spellings
// ---------------------------------------------------------------------------

#[test]
fn the_scoped_clause_the_pipe_and_the_tuple_spell_the_same_call() {
    run_everywhere(
        r#"
export fun run: (n: Int32) -> Int32 = {
    val clause = [2, 4, 6, 8] first_some {
        (it > n) then { (it) Option::Some } else { Option::None }
    }
    val piped = [2, 4, 6, 8] |> first_some {
        (it > n) then { (it) Option::Some } else { Option::None }
    }
    val tupled = ([2, 4, 6, 8], |x: Int32| (x > n) then { (x) Option::Some } else { Option::None }) first_some
    val ranged = ([0..9], |x: Int32| (x * 2 > n) then { (x) Option::Some } else { Option::None }) first_some
    val piped_range = [0..9] |> first_some { |x|
        (x * 2 > n) then { (x) Option::Some } else { Option::None }
    }
    ((clause ?? -1) * 1000) + ((piped ?? -1) * 100) + ((tupled ?? -1) * 10) + (ranged ?? -1) + (piped_range ?? -1) * 10000
}
"#,
        5,
        3 * 10000 + 6 * 1000 + 6 * 100 + 6 * 10 + 3,
    );
}

#[test]
fn a_named_function_is_a_valid_finder() {
    run_everywhere(
        r#"
fun big_square: (x: Int32) -> Option<Int32> = {
    (x * x > 30) then { (x * x) Option::Some } else { Option::None }
}

export fun run: (n: Int32) -> Int32 = {
    val listed = ([1, 3, 5, 7], big_square) first_some
    val ranged = ([0..n], big_square) first_some
    (listed ?? -1) * 100 + (ranged ?? -1)
}
"#,
        10,
        49 * 100 + 36,
    );
}

// ---------------------------------------------------------------------------
// Rejections
// ---------------------------------------------------------------------------

#[test]
fn a_block_that_does_not_return_an_option_is_rejected() {
    expect_rejected(
        r#"
fun main: () -> Int32 = {
    val hit = [1, 2, 3] first_some { it + 1 }
    0
}
"#,
        &["Type mismatch: expected Option<unknown type>, found Int32"],
    );
}

#[test]
fn a_payload_that_disagrees_with_the_annotated_result_is_rejected() {
    expect_rejected(
        r#"
fun main: () -> Int32 = {
    val hit: Option<String> = [1, 2, 3] first_some {
        (it > 1) then { (it) Option::Some } else { Option::None }
    }
    0
}
"#,
        &["Type mismatch: expected String, found Int32"],
    );
}

#[test]
fn a_bare_return_in_the_block_is_the_not_implemented_error() {
    expect_rejected(
        r#"
fun main: () -> Int32 = {
    val hit = [1, 2, 3] first_some {
        (it > 1) then { return 5 }
        Option::None
    }
    0
}
"#,
        &["`return` inside a block given to `first_some` will leave the enclosing function, which is not implemented yet; use `return@first_some value` to leave only the block"],
    );
}

#[test]
fn a_non_scalar_outer_mut_val_cannot_be_read_in_the_block() {
    expect_rejected(
        r#"
fun main: () -> Int32 = {
    mut val needle = "b"
    needle = needle + "c"
    val hit = ["a", "bc"] first_some {
        (it == needle) then { (it) Option::Some } else { Option::None }
    }
    0
}
"#,
        &["Binding needle is a mutable String and cannot be read inside first_some callback, which may execute more than once; only a mutable Int32, Int64, Float64, Boolean or Char can be read there"],
    );
}

#[test]
fn a_string_is_not_something_first_some_can_search() {
    expect_rejected(
        r#"
fun main: () -> Int32 = {
    val hit = "abc" first_some { (it) Option::Some }
    0
}
"#,
        &["Type mismatch: expected List<unknown type>, found String (argument 1 of first_some)"],
    );
}

#[test]
fn a_map_is_not_something_first_some_can_search() {
    expect_rejected(
        r#"
import std.map.{StringMap, smap_empty}

fun main: () -> Int32 = {
    val m: StringMap<Int32> = () smap_empty
    val hit = m first_some { (it) Option::Some }
    0
}
"#,
        &["Type mismatch: expected List<unknown type>, found StringMap<Int32> (argument 1 of first_some)"],
    );
}

#[test]
fn a_block_that_assigns_an_outer_mut_val_is_rejected() {
    expect_rejected(
        r#"
fun main: () -> Int32 = {
    mut val seen = 0
    val hit = [1, 2, 3] first_some {
        seen = seen + 1
        (it > 1) then { (it) Option::Some } else { Option::None }
    }
    seen
}
"#,
        &["cannot mutate captured variable 'seen' inside a lambda"],
    );
}

// ---------------------------------------------------------------------------
// Shadowing
// ---------------------------------------------------------------------------

#[test]
fn a_program_function_named_first_some_shadows_the_builtin() {
    run_everywhere(
        r#"
fun first_some: (a: Int32, b: Int32) -> Int32 = {
    a * 10 + b
}

export fun run: (n: Int32) -> Int32 = {
    (n, 2) first_some
}
"#,
        4,
        42,
    );
}

#[test]
fn a_user_first_some_accepts_a_scoped_verb_clause() {
    run_everywhere(
        r#"
fun first_some: (start: Int32, f: Int32 -> Int32) -> Int32 = {
    (start) f
}

export fun run: (n: Int32) -> Int32 = {
    n first_some { it * 100 }
}
"#,
        3,
        300,
    );
}

#[test]
fn a_user_first_some_over_a_range_is_not_taken_for_the_builtin() {
    run_everywhere(
        r#"
fun first_some: (range: Range<Int32>, f: Int32 -> Int32) -> Int32 = {
    (range |> range_start) f
}

export fun run: (n: Int32) -> Int32 = {
    ([n..n + 5], |x: Int32| x * 3) first_some
}
"#,
        4,
        12,
    );
}

#[test]
fn std_helpers_keep_the_builtin_first_some_when_the_program_defines_one() {
    run_everywhere(
        r#"
import std.list.{list_find, list_any, list_all}
import std.map.{IntMap, imap_empty, imap_put, imap_get}

fun first_some: (a: Int32, b: Int32) -> Int32 = {
    a * 1000 + b
}

export fun run: (n: Int32) -> Int32 = {
    val found = ([1, 5, 9, 12], |x: Int32| x > n) list_find
    val any = ([1, 5, 9, 12], |x: Int32| x > n) list_any
    val all = ([1, 5, 9, 12], |x: Int32| x > 0) list_all
    val empty: IntMap<Int32> = () imap_empty
    val m = (((empty, 3, 30) imap_put, 4, 40) imap_put, 3, 31) imap_put
    val got = (m, 3) imap_get
    ((1, 2) first_some) + (found ?? 0) * 10 + (any then { 1 } else { 0 }) + (all then { 1 } else { 0 }) + (got ?? 0) * 100000
}
"#,
        6,
        1002 + 90 + 1 + 1 + 3100000,
    );
}

// ---------------------------------------------------------------------------
// Fresh results that pass through several scopes
// ---------------------------------------------------------------------------
//
// A block's `then`, `match` and nested `{ }` in tail position share the
// block's storage and its single exit. These programs allocate garbage before
// the value, so the exit has to move the value down, and then overwrite the
// reclaimed storage before reading the value.

const CHURN: &str = r#"
fun churn: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n, n, n, n, n, n, n, n, n]
    val s = "churn" + (n |> display) + "-padding-padding-padding"
    (a |> list_count) + (s |> string_length)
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
fn a_fresh_result_from_nested_tail_scopes_survives() {
    let source = format!(
        r#"{CHURN}
export fun run: (n: Int32) -> Int32 = {{
    val hit = [0..12] first_some {{ |i|
        val junk = "junk-junk-junk-" + (i |> display)
        {{
            (junk |> string_length) > 0 then {{
                {{
                    (i == n) then {{ ("found-" + (i |> display)) Option::Some }} else {{ Option::None }}
                }}
            }} else {{
                Option::None
            }}
        }}
    }}
    val noise = 40 churn_many
    hit match {{
        Some (text) => {{
            val same = text == ("found-" + (n |> display))
            (noise > 0) && same then {{ 1 }} else {{ 0 }}
        }}
        None => {{ -1 }}
    }}
}}
"#
    );
    run_cases(&source, &[(0, 1), (7, 1), (11, 1), (12, -1)]);
}

#[test]
fn a_then_inside_a_match_inside_the_block_keeps_its_fresh_result() {
    let source = format!(
        r#"{CHURN}
export fun run: (n: Int32) -> Int32 = {{
    val words = ["aa", "bbb", "c", "dddd", "ee"]
    val hit = words first_some {{ |word|
        val size = (word |> string_length) Option::Some
        size match {{
            Some (s) => {{
                (s == n) then {{ (word + "-" + word) Option::Some }} else {{ Option::None }}
            }}
            None => {{ Option::None }}
        }}
    }}
    val noise = 40 churn_many
    hit match {{
        Some (text) => {{ (noise > 0) then {{ text |> string_length }} else {{ 0 }} }}
        None => {{ -1 }}
    }}
}}
"#
    );
    // "aa-aa" for n = 2 (the first two-letter word), "dddd-dddd" for n = 4.
    run_cases(&source, &[(2, 5), (4, 9), (1, 3), (5, -1)]);
}

#[test]
fn payload_free_variants_keep_their_meaning_in_records_lists_and_options() {
    let source = format!(
        r#"{CHURN}
enum Mode {{
    Fast
    Slow
    Custom(Int32)
}}

enum Phase {{ Start Done }}

record Slot {{
    label: String,
    value: Option<Int32>,
    mode: Mode
}}

fun slot: (i: Int32) -> Slot = {{
    (i % 2 == 0) then {{
        Slot {{ label: "even" + (i |> display), value: Option::None, mode: () Mode::Fast }}
    }} else {{
        Slot {{ label: "odd" + (i |> display), value: (i) Option::Some, mode: () Mode::Slow }}
    }}
}}

fun score: (s: Slot) -> Int32 = {{
    s match {{
        Slot {{ label, value, mode }} => {{
            val from_value = value match {{
                Some (v) => {{ v * 100 }}
                None => {{ 1 }}
            }}
            val from_mode = mode match {{
                Mode::Fast => {{ 10 }}
                Mode::Slow => {{ 20 }}
                Mode::Custom(c) => {{ c }}
            }}
            from_value + from_mode + (label |> string_length)
        }}
    }}
}}

export fun run: (n: Int32) -> Int32 = {{
    val slots = [0..n] map {{ it |> slot }}
    val phases = [0..n] map {{ |i| (i == 0) then {{ () Phase::Done }} else {{ () Phase::Start }} }}
    val nested: Option<Option<Int32>> = (Option::None) Option::Some
    val none_found = [1, 3, 5] first_some {{ |x| (x == 4) then {{ (x) Option::Some }} else {{ Option::None }} }}
    val noise = 40 churn_many
    val total = (slots map {{ it |> score }}, 0) fold {{ |sum, value| sum + value }}
    val inner = nested match {{
        Some (o) => {{ o match {{ Some (v) => {{ v }} None => {{ 1000 }} }} }}
        None => {{ 2000 }}
    }}
    val done = (phases map {{ (it == () Phase::Done) then {{ 1 }} else {{ 0 }} }}, 0) fold {{ |sum, v| sum + v }}
    val same_mode = done == 1
    val missed = none_found ?? 3000
    (noise > 0) && same_mode then {{ total + inner + missed }} else {{ 0 }}
}}
"#
    );
    // n = 4: slots 0 and 2 score 1 + 10 + 5 ("even0"), slots 1 and 3 score
    // 100 + 20 + 4 and 300 + 20 + 4: 16 + 124 + 16 + 324 = 480; plus 1000
    // for the inner None and 3000 for the missed search. n = 2: 16 + 124.
    run_cases(&source, &[(4, 4480), (2, 4140)]);
}
