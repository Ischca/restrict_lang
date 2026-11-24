//! Pins decision 12 of `docs/NAME_LIFETIME_DESIGN.md`: a name is counted by
//! where it is written, not by how often that place runs.
//!
//! An outer immutable name written once inside a `while` condition or body, or
//! inside a block that a verb may run repeatedly (`map`, `filter`, `fold`), is
//! read on every pass. Writing it at a second place is still an affine
//! violation. Resources (temporal types) stay excluded, and an outer `mut val`
//! that is not a scalar still cannot be read inside a block given to a verb.
//!
//! The runtime tests exist because the checker used to reject all of these
//! programs, so code generation had never run them. Each one holds a heap
//! value across passes that reclaim storage (per-pass scope exits, deferred
//! compaction, callback scope exits), allocates garbage on every pass, and
//! checks the result by value. Several run with small arenas so that
//! reclamation happens often.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::module::resolve_program_imports_with_base_dir;
use restrict_lang::{
    parse_program, TypeChecker, TypeError, WasmCodeGen, WasmOptimizationLevel, WasmTargetProfile,
};
use wasmi::{Engine, Linker, Module, Store};

fn parse(source: &str) -> restrict_lang::Program {
    let (remaining, program) =
        parse_program(source).unwrap_or_else(|err| panic!("parse failed: {err:?}\n{source}"));
    assert!(remaining.trim().is_empty(), "unparsed: {remaining:?}");
    program
}

fn check(source: &str) -> Result<(), TypeError> {
    let program = parse(source);
    TypeChecker::new().check_program(&program)
}

fn compile_program(
    program: &restrict_lang::Program,
    source: &str,
    arena_bytes: Option<u32>,
    optimization: WasmOptimizationLevel,
) -> Vec<u8> {
    let mut checker = TypeChecker::new();
    checker
        .check_program(program)
        .unwrap_or_else(|err| panic!("type check failed: {err}\n{source}"));
    let checked_ir = build_checked_ir(program, &checker).expect("checked IR should build");
    let mut codegen = WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .with_optimization_level(optimization);
    if let Some(bytes) = arena_bytes {
        codegen = codegen
            .with_arena_size_bytes(bytes)
            .expect("arena size is valid");
    }
    let wat = codegen
        .generate_checked(program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}\n{source}"));
    let wasm = wat::parse_str(&wat).unwrap_or_else(|err| panic!("WAT parse failed: {err}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| panic!("invalid Wasm: {err}\n{wat}"));
    wasm
}

fn call_run(wasm: &[u8], source: &str) -> i32 {
    let engine = Engine::default();
    let module = Module::new(&engine, wasm).expect("module loads");
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .expect("module instantiates");
    let run = instance
        .get_typed_func::<(), i32>(&store, "run")
        .expect("export `run`");
    // Calling twice shows that a run leaves the arena as it found it.
    let first = run
        .call(&mut store, ())
        .unwrap_or_else(|err| panic!("run trapped: {err}\n{source}"));
    let second = run
        .call(&mut store, ())
        .unwrap_or_else(|err| panic!("second run trapped: {err}\n{source}"));
    assert_eq!(first, second, "a second run must give the same result");
    first
}

/// Run `run: () -> Int32` with the default arena (4096 bytes), unoptimized and
/// released, and require the same result from both.
fn run(source: &str) -> i32 {
    run_in(source, None)
}

/// Same, with an explicit arena size.
fn run_arena(source: &str, bytes: u32) -> i32 {
    run_in(source, Some(bytes))
}

fn run_in(source: &str, arena_bytes: Option<u32>) -> i32 {
    let program = parse(source);
    let plain = call_run(
        &compile_program(&program, source, arena_bytes, WasmOptimizationLevel::None),
        source,
    );
    let released = call_run(
        &compile_program(
            &program,
            source,
            arena_bytes,
            WasmOptimizationLevel::Release,
        ),
        source,
    );
    assert_eq!(plain, released, "release build must agree\n{source}");
    plain
}

/// Run a program that imports from `std`.
fn run_with_std(source: &str) -> i32 {
    let outside_repo = std::env::temp_dir();
    let program = resolve_program_imports_with_base_dir(parse(source), Some(&outside_repo))
        .unwrap_or_else(|err| panic!("module resolution failed: {err}\n{source}"));
    call_run(
        &compile_program(&program, source, None, WasmOptimizationLevel::None),
        source,
    )
}

fn error_message(result: Result<(), TypeError>) -> String {
    match result {
        Err(err) => err.to_string(),
        Ok(()) => panic!("expected a type error"),
    }
}

fn assert_affine_violation(result: Result<(), TypeError>, name: &str) {
    match result {
        Err(TypeError::AffineViolation(found)) => assert_eq!(found, name),
        other => panic!("expected an affine violation of `{name}`, got {other:?}"),
    }
}

/// Declarations shared by the runtime tests.
const PRELUDE: &str = r#"
record User { name: String, email: String }
record Cfg { label: String, tag: String }

fun kind_of: (i: Int32) -> String = {
    ((i % 3) == 0) then { "ab" + "c" } else {
        ((i % 3) == 1) then { "xy" + "z" } else { "ab" + "d" }
    }
}

fun numbers: (n: Int32) -> List<Int32> = {
    [0..n] map { it }
}

fun words: (n: Int32) -> List<String> = {
    [0..n] map { |i| (i % 2 == 0) then { "ev" + "en" } else { "od" + "d!" } }
}
"#;

fn with_prelude(body: &str) -> String {
    format!("{PRELUDE}\n{body}")
}

fn run_with_prelude(body: &str) -> i32 {
    run(&with_prelude(body))
}

fn run_arena_with_prelude(body: &str, bytes: u32) -> i32 {
    run_arena(&with_prelude(body), bytes)
}

fn check_with_prelude(body: &str) -> Result<(), TypeError> {
    check(&with_prelude(body))
}

// ---------------------------------------------------------------------------
// The three examples of "Names inside loops"
// ---------------------------------------------------------------------------

#[test]
fn a_prefix_is_read_on_every_pass_of_a_filter_block() {
    // `lines filter { (it, prefix) string_starts_with }`
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val prefix = "ab"
    val lines = [0..300] map { (it) kind_of }
    val kept = lines filter { (it, prefix) string_starts_with }
    kept |> list_length
}
"#,
        16384,
    );
    // Residues 0 and 2 of 300 start with "ab".
    assert_eq!(result, 200);
}

#[test]
fn a_map_is_read_on_every_pass_of_a_fold_block() {
    // `(items, 0) fold { |sum, item| sum + ((prices, item) smap_get ?? 0) }`
    let result = run_with_std(
        r#"
import std.map.*

record Cart { items: List<String> }

export fun run: () -> Int32 = {
    val prices = StringMap { keys: ["apple", "pear", "fig"], values: [10, 20, 30] }
    val items = [0..300] map {
        ((it % 4) == 0) then { "apple" } else {
            ((it % 4) == 1) then { "pear" } else {
                ((it % 4) == 2) then { "fig" } else { "none" }
            }
        }
    }
    (items, 0) fold { |sum, item| sum + ((prices, item) smap_get ?? 0) }
}
"#,
    );
    // 75 of each of the four kinds: 75 * (10 + 20 + 30 + 0).
    assert_eq!(result, 75 * 60);
}

#[test]
fn a_string_is_read_on_every_pass_of_a_while_body() {
    // `(i < times) while { total = total + (text |> string_length) ... }`
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "hello" + "!"
    val times = 3000
    mut val i = 0
    mut val total = 0
    (i < times) while {
        total = total + (text |> string_length)
        i = i + 1
    }
    total
}
"#,
    );
    assert_eq!(result, 3000 * 6);
}

// ---------------------------------------------------------------------------
// An outer heap value read on every pass of a loop that allocates garbage
// ---------------------------------------------------------------------------

/// A loop of 3000 passes. Each pass builds garbage, then reads `$value` once
/// through an opened scope and adds the result of `$read`, which can check the
/// content, to the total. The last pass is recorded separately, so that the
/// value is checked at the end of the loop as well.
fn long_loop(setup: &str, read: &str) -> String {
    format!(
        r#"
export fun run: () -> Int32 = {{
    {setup}
    mut val i = 0
    mut val total = 0
    mut val last = 0
    (i < 3000) while {{
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        val measured = {read}
        total = total + measured + ((garbage |> string_length) - 28)
        (i == 2999) then {{ last = measured }}
        i = i + 1
    }}
    (total * 1000) + last
}}
"#
    )
}

#[test]
fn an_outer_string_survives_thousands_of_reclaiming_passes() {
    // garbage has 28 characters, so that part of each pass adds 0.
    let source = long_loop(
        r#"val text = "stable-" + "text""#,
        r#"text { |t| (t |> string_length) + ((t == "stable-text") then { 100 } else { 0 }) }"#,
    );
    let expected_each = 11 + 100;
    assert_eq!(
        run_with_prelude(&source),
        (3000 * expected_each * 1000) + expected_each
    );
}

#[test]
fn an_outer_string_survives_with_a_tiny_arena() {
    let source = long_loop(
        r#"val text = "stable-" + "text""#,
        r#"text { |t| (t |> string_length) + ((t == "stable-text") then { 100 } else { 0 }) }"#,
    );
    let expected_each = 11 + 100;
    assert_eq!(
        run_arena_with_prelude(&source, 1024),
        (3000 * expected_each * 1000) + expected_each
    );
}

#[test]
fn an_outer_list_of_strings_survives_thousands_of_reclaiming_passes() {
    let source = long_loop(
        r#"val names = ["ab" + "c", "de" + "fg", "h" + "ij"]"#,
        r#"names { |ns| (ns |> list_length) + (ns[1] |> string_length) + ((ns[2] == "hij") then { 100 } else { 0 }) }"#,
    );
    let expected_each = 3 + 4 + 100;
    assert_eq!(
        run_with_prelude(&source),
        (3000 * expected_each * 1000) + expected_each
    );
}

#[test]
fn an_outer_record_with_string_fields_survives_thousands_of_passes() {
    let source = long_loop(
        r#"val user = User { name: "an" + "nie", email: "a@" + "x.io" }"#,
        r#"user { |u| (u.name |> string_length) + (u.email |> string_length) + ((u.name == "annie") then { 100 } else { 0 }) }"#,
    );
    let expected_each = 5 + 6 + 100;
    assert_eq!(
        run_with_prelude(&source),
        (3000 * expected_each * 1000) + expected_each
    );
}

#[test]
fn an_outer_record_is_read_by_field_on_every_pass() {
    // The record itself is the one use. Each pass reads a field of it.
    let source = long_loop(
        r#"val user = User { name: "an" + "nie", email: "a@" + "x.io" }"#,
        r#"(user.name |> string_length)"#,
    );
    assert_eq!(run_with_prelude(&source), (3000 * 5 * 1000) + 5);
}

#[test]
fn an_outer_option_of_a_string_survives_thousands_of_passes() {
    let source = long_loop(
        r#"val found = ("pa" + "yload") Option::Some"#,
        r#"found match {
            Some(s) => { (s |> string_length) + ((s == "payload") then { 100 } else { 0 }) }
            None => { 0 }
        }"#,
    );
    let expected_each = 7 + 100;
    assert_eq!(
        run_with_prelude(&source),
        (3000 * expected_each * 1000) + expected_each
    );
}

#[test]
fn an_outer_string_survives_a_loop_that_breaks_and_compacts() {
    // Leaving the loop with `break` compacts to the loop's mark. The string is
    // older than that mark.
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "stable-" + "text"
    mut val i = 0
    mut val total = 0
    (i < 100000) while {
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        total = total + (garbage |> string_length)
        i = i + 1
        (i >= 500) then { break }
    }
    total + (text |> string_length)
}
"#,
        1024,
    );
    assert_eq!(result, (500 * 28) + 11);
}

#[test]
fn an_outer_string_is_read_in_the_condition_of_a_loop() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val limit = "abcdefghij" + "klmnopqrst"
    mut val i = 0
    mut val total = 0
    (i < (limit |> string_length)) while {
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        total = total + (garbage |> string_length)
        i = i + 1
    }
    total
}
"#,
    );
    assert_eq!(result, 20 * 28);
}

#[test]
fn an_outer_string_is_read_in_a_condition_that_allocates_on_every_pass() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val limit = "abcdefghij" + "klmnopqrst"
    mut val i = 0
    mut val total = 0
    (i < (((limit + "x") + "y") |> string_length)) while {
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        total = total + (garbage |> string_length)
        i = i + 1
    }
    total
}
"#,
        1024,
    );
    assert_eq!(result, 22 * 28);
}

// ---------------------------------------------------------------------------
// An outer value read inside `map`, `filter` and `fold` blocks, repeated in an
// outer loop
// ---------------------------------------------------------------------------

#[test]
fn a_list_is_read_by_a_map_block_written_once_inside_a_loop() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = (300) words
    mut val i = 0
    mut val total = 0
    (i < 8) while {
        val joined = xs map { |w| (w + "!") |> string_length }
        val sum = (joined, 0) fold { |acc, n| acc + n }
        total = total + sum
        i = i + 1
    }
    total
}
"#,
        16384,
    );
    // `xs` and `tag`-free: the list is written once, inside the loop, and is
    // read on every pass. Each word has 4 characters plus the "!".
    assert_eq!(result, 8 * 300 * 5);
}

#[test]
fn a_string_is_read_in_a_map_block_inside_a_loop() {
    // `tag` is written once, inside the map block, and each pass of the loop
    // builds a new list. `xs` is rebuilt on each pass because it is consumed.
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val tag = "-" + "tag"
    mut val i = 0
    mut val total = 0
    (i < 8) while {
        val xs = (300) words
        val joined = xs map { |w| (w + tag) |> string_length }
        val sum = (joined, 0) fold { |acc, n| acc + n }
        total = total + sum
        i = i + 1
    }
    total
}
"#,
        16384,
    );
    // Each word has 4 characters and the tag has 4.
    assert_eq!(result, 8 * 300 * 8);
}

#[test]
fn a_list_is_read_in_a_map_block_over_a_few_hundred_elements() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val table = ["ab" + "c", "de" + "fg", "h" + "ij"]
    val xs = (300) numbers
    val ys = xs map { |x| (table[x % 3] |> string_length) + x }
    (ys, 0) fold { |acc, n| acc + n }
}
"#,
        16384,
    );
    // 100 each of lengths 3, 4, 3, plus 0 + 1 + ... + 299.
    assert_eq!(result, 100 * 10 + (299 * 300) / 2);
}

#[test]
fn a_record_is_read_in_a_filter_block() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val cfg = Cfg { label: "ab" + "c", tag: "x" + "y" }
    val ws = [0..300] map { (it) kind_of }
    val kept = ws filter { (it, cfg.label) string_starts_with }
    val lens = kept map { |w| (w |> string_length) }
    (lens, 0) fold { |acc, n| acc + n }
}
"#,
        16384,
    );
    // "abc" starts with "abc" once in three; "abd" and "xyz" do not.
    assert_eq!(result, 100 * 3);
}

#[test]
fn a_string_is_read_in_a_fold_block_repeated_in_a_loop() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val pad = "pad" + "ding"
    mut val i = 0
    mut val total = 0
    (i < 6) while {
        val xs = (250) numbers
        val sum = (xs, 0) fold { |acc, n|
            val scratch = ("sc" + "ratch") + ("-" + "space")
            acc + n + ((pad |> string_length) - 7) + ((scratch |> string_length) - 13)
        }
        total = total + sum
        i = i + 1
    }
    total
}
"#,
        8192,
    );
    assert_eq!(result, 6 * ((249 * 250) / 2));
}

#[test]
fn a_string_and_a_list_are_read_in_a_fold_block_over_a_list() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val sep = "-" + "-"
    val table = ["a" + "b", "c" + "de"]
    val xs = (200) words
    (xs, 0) fold { |acc, w|
        acc + ((w + sep) |> string_length) + (table[1] |> string_length)
    }
}
"#,
        8192,
    );
    // Each word has 4 characters, plus 2 for the separator and 3 for the entry.
    assert_eq!(result, 200 * 9);
}

// ---------------------------------------------------------------------------
// Values created inside a pass, and nested repeated blocks
// ---------------------------------------------------------------------------

#[test]
fn a_value_made_in_a_pass_is_read_by_a_repeated_block_in_that_pass() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 40) while {
        val label = ("L" + "abel") + ("-" + "tag")
        val xs = (100) words
        val lens = xs map { |w| (w + label) |> string_length }
        total = total + ((lens, 0) fold { |acc, n| acc + n })
        i = i + 1
    }
    total
}
"#,
        8192,
    );
    // 4 + 9 characters per word.
    assert_eq!(result, 40 * 100 * 13);
}

#[test]
fn a_map_inside_a_fold_inside_a_while_reads_names_of_every_level() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val outer = "o" + "uter"
    mut val i = 0
    mut val total = 0
    (i < 10) while {
        val mid = "m" + "id"
        val ws = (5) words
        val r = ((20) numbers, 0) fold { |acc, x|
            val inner = ("in" + "ner") + "?"
            val ys = ws map { |w| (((w + outer) + mid) + inner) |> string_length }
            acc + ((ys, 0) fold { |a, n| a + n }) + x
        }
        total = total + r
        i = i + 1
    }
    total
}
"#,
        16384,
    );
    // Per word: 4 + 5 + 3 + 6 = 18. Five words per fold step, 20 steps, plus
    // 0 + 1 + ... + 19 from the item.
    assert_eq!(result, 10 * ((20 * 5 * 18) + 190));
}

#[test]
fn a_map_inside_a_fold_inside_a_while_reads_a_name_of_the_outermost_loop() {
    // `ws` is made before the loop and written once, in the innermost block.
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val ws = (6) words
    val sep = "/" + "/"
    mut val i = 0
    mut val total = 0
    (i < 1) while {
        val r = ((30) numbers, 0) fold { |acc, x|
            val ys = ws map { |w| (w + sep) |> string_length }
            acc + ((ys, 0) fold { |a, n| a + n })
        }
        total = total + r
        i = i + 1
    }
    total
}
"#,
        16384,
    );
    // Six words of 4 characters plus a separator of 2, in each of 30 steps.
    assert_eq!(result, 30 * 6 * 6);
}

// ---------------------------------------------------------------------------
// Received names inside nested blocks and loops
// ---------------------------------------------------------------------------

#[test]
fn a_scope_binder_is_read_in_a_nested_map_block() {
    // `text { |t| users map { |u| u.name + t } }`
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val users = [0..120] map { |i| User { name: (i) kind_of, email: "e" + "@x" } }
    val text = "-" + "suffix"
    val tagged = text { |t| users map { |u| u.name + t } }
    val lens = tagged map { |s| s |> string_length }
    (lens, 0) fold { |acc, n| acc + n }
}
"#,
        16384,
    );
    // A name of 3 characters and a suffix of 7.
    assert_eq!(result, 120 * 10);
}

#[test]
fn a_scope_binder_is_read_many_times_in_nested_blocks() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val words_in = (50) words
    val text = "-" + "sfx"
    text { |t|
        val a = words_in map { |w| (w + t) |> string_length }
        val b = ((a, 0) fold { |acc, n| acc + n + (t |> string_length) })
        val c = (b > 0) then { t |> string_length } else { 0 }
        b + c
    }
}
"#,
        16384,
    );
    // Words have 4 characters plus a suffix of 4: 50 * 8, plus 50 * 4 from the
    // fold, plus 4.
    assert_eq!(result, 400 + 200 + 4);
}

#[test]
fn a_match_arm_name_is_read_in_nested_map_and_fold_blocks() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val users = [0..90] map { |i| User { name: (i) kind_of, email: "e" + "@x" } }
    val opt = ("-" + "tail") Option::Some
    opt match {
        Some(t) => {
            val tagged = users map { |u| (u.name + t) |> string_length }
            (tagged, 0) fold { |acc, n| acc + n + (t |> string_length) }
        }
        None => { 0 }
    }
}
"#,
        16384,
    );
    // Name of 3, tail of 5, plus the tail again in the fold.
    assert_eq!(result, 90 * (8 + 5));
}

#[test]
fn a_received_name_is_read_in_the_condition_and_body_of_nested_loops() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "abcde" + "fghij"
    text { |t|
        mut val i = 0
        mut val total = 0
        (i < (t |> string_length)) while {
            mut val j = 0
            (j < (t |> string_length)) while {
                val scratch = ("sc" + "ratch") + ("-" + "space")
                total = total + (t |> string_length) + ((scratch |> string_length) - 13)
                j = j + 1
            }
            i = i + 1
        }
        total
    }
}
"#,
        2048,
    );
    assert_eq!(result, 10 * 10 * 10);
}

#[test]
fn a_match_arm_name_is_read_in_a_while_inside_a_map_block() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val opt = ("abcd" + "efgh") Option::Some
    opt match {
        Some(t) => {
            val src1 = (30) numbers
            val lens = src1 map { |n|
                mut val k = 0
                mut val sum = 0
                (k < 5) while {
                    sum = sum + (t |> string_length) + n
                    k = k + 1
                }
                sum
            }
            (lens, 0) fold { |acc, v| acc + v }
        }
        None => { 0 }
    }
}
"#,
        8192,
    );
    // Each element adds 5 * (8 + n).
    assert_eq!(result, 5 * (30 * 8 + (29 * 30) / 2));
}

#[test]
fn a_captured_string_is_read_by_a_loop_that_allocates_inside_a_map_block() {
    // The loop inside the callback defers compaction. The captured string is a
    // root of that loop and is older than its marks.
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val tag = "-" + "tag"
    val src = (20) numbers
    val lens = src map { |n|
        mut val k = 0
        mut val acc = ""
        (k < 40) while {
            val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
            acc = (acc + ((garbage |> string_length) > 0 then { "x" } else { "y" })) + (n >= 0 then { "" } else { "z" })
            k = k + 1
        }
        (acc |> string_length) + (tag |> string_length) + n
    }
    (lens, 0) fold { |a, v| a + v }
}
"#,
        1024,
    );
    // 40 characters, a tag of 4, and the item.
    assert_eq!(result, 20 * 44 + 190);
}

#[test]
fn a_value_made_in_a_pass_is_read_by_a_fold_block_that_allocates() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 30) while {
        val label = ("L" + "abel") + ("-" + "tag")
        val src = (60) numbers
        val sum = (src, 0) fold { |acc, n|
            val scratch = ("sc" + "ratch") + ("-" + "space")
            acc + n + ((label |> string_length) - 9) + ((scratch |> string_length) - 13)
        }
        total = total + sum
        i = i + 1
    }
    total
}
"#,
        2048,
    );
    assert_eq!(result, 30 * ((59 * 60) / 2));
}

#[test]
fn a_block_takes_a_scalar_mut_val_as_it_is_on_each_pass_of_a_loop() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val offset = 0
    mut val i = 0
    mut val total = 0
    (i < 5) while {
        val src = (3) numbers
        val ys = src map { |x| x + offset }
        total = total + ((ys, 0) fold { |acc, n| acc + n })
        offset = offset + 10
        i = i + 1
    }
    total
}
"#,
    );
    // Each pass sums 0 + 1 + 2 plus three times the offset 0, 10, ..., 40.
    assert_eq!(result, 5 * 3 + 3 * (10 + 20 + 30 + 40));
}

#[test]
fn a_string_array_received_by_a_map_block_is_not_changed_by_updates_in_the_block() {
    // Every pass of the block builds a new array that holds a string built in
    // that pass and an element of an array that is older than the pass. The
    // older array is reachable from the block's closure and from the scope
    // binder, is not changed by any pass, and is read again after the `map`.
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val arr: Array<String, 2> = ["ab" + "c", "de" + "fg"]
    arr { |a|
        val src = (50) numbers
        val lens = src map { |n|
            val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
            val updated = (a, 1, ("new" + "-") + ((garbage |> string_length) > 0 then { "x" } else { "y" })) array_set
            n + (((updated, 1) array_get) |> string_length)
        }
        // Allocate over whatever the stores left behind before reading again.
        val overwrite = ((("0123456789" + "0123456789") + ("0123456789" + "0123456789")) + (("abcdefghij" + "klmnopqrst") + ("uvwxyz" + "!!!!")))
        val filler = overwrite { |o| ((o + o) + ((o + o) + o)) |> string_length }
        ((lens, 0) fold { |acc, v| acc + v }) + (((a, 1) array_get) |> string_length) + (((a, 0) array_get) |> string_length) + (filler - 350)
    }
}
"#,
        8192,
    );
    // Every new array holds "new-x" (5 characters) in slot 1. The array that
    // was given still holds "defg" (4 characters) there and "abc" in slot 0.
    assert_eq!(result, (50 * 5 + 1225) + 4 + 3);
}

#[test]
fn a_string_array_received_by_a_scope_is_not_changed_by_updates_inside_a_while_loop() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val arr: Array<String, 2> = ["ab" + "c", "de" + "fg"]
    arr { |a|
        mut val i = 0
        mut val total = 0
        (i < 600) while {
            val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
            val updated = (a, 1, ("new" + "-") + ((garbage |> string_length) > 0 then { "x" } else { "y" })) array_set
            total = total + (((updated, 1) array_get) |> string_length) + (((a, 1) array_get) |> string_length) + (((a, 0) array_get) |> string_length)
            i = i + 1
        }
        total
    }
}
"#,
        2048,
    );
    // Each pass adds "new-x" from the new array (5), "defg" from the array that
    // was given (4) and its "abc" (3).
    assert_eq!(result, 600 * 12);
}

// ---------------------------------------------------------------------------
// Accumulating loops that also read an outer value
// ---------------------------------------------------------------------------

#[test]
fn a_list_accumulator_grows_while_an_outer_list_is_read_on_every_pass() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val base = ["x" + "y", "zw" + "v"]
    mut val acc: List<String> = []
    mut val i = 0
    mut val read = 0
    (i < 300) while {
        val first = base { |b| b[1] }
        acc = (acc, first) list_append
        read = read + acc.length
        i = i + 1
    }
    (read * 1000) + acc.length
}
"#,
        16384,
    );
    assert_eq!(result, ((300 * 301) / 2) * 1000 + 300);
}

#[test]
fn a_string_accumulator_grows_while_an_outer_string_is_read_on_every_pass() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val piece = "ab" + "c"
    mut val acc = ""
    mut val i = 0
    (i < 500) while {
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        acc = (acc + piece) + ((garbage |> string_length) > 0 then { "" } else { "?" })
        i = i + 1
    }
    acc |> string_length
}
"#,
        8192,
    );
    assert_eq!(result, 500 * 3);
}

#[test]
fn an_accumulator_of_records_reads_an_outer_record_on_every_pass() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val cfg = Cfg { label: "lab" + "el", tag: "t" + "g" }
    mut val acc: List<User> = []
    mut val i = 0
    (i < 200) while {
        val name = cfg { |c| c.label + c.tag }
        acc = (acc, User { name: name, email: "e" + "@x" }) list_append
        i = i + 1
    }
    (acc, 0) fold { |n, u| n + (u.name |> string_length) }
}
"#,
        16384,
    );
    assert_eq!(result, 200 * 7);
}

// ---------------------------------------------------------------------------
// Function values
// ---------------------------------------------------------------------------

#[test]
fn a_stored_function_value_that_captured_a_string_is_called_on_every_pass() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val greeting = "hello" + "!!"
    val f = |x: String| x + greeting
    mut val i = 0
    mut val total = 0
    (i < 2000) while {
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        val out = ("ab") f
        total = total + (out |> string_length) + ((garbage |> string_length) - 28)
        i = i + 1
    }
    total
}
"#,
        2048,
    );
    assert_eq!(result, 2000 * 9);
}

#[test]
fn a_stored_function_value_that_captured_a_string_is_called_in_a_map_block() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val greeting = "hello" + "!!"
    val f = |x: String| x + greeting
    val xs = (200) words
    val ys = xs map { |w| (w) f }
    (ys, 0) fold { |acc, s| acc + (s |> string_length) }
}
"#,
        8192,
    );
    assert_eq!(result, 200 * 11);
}

#[test]
fn a_stored_function_value_is_passed_on_inside_a_repeated_block() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val greeting = "hello" + "!!"
    val f = |x: String| x + greeting
    val xs = (100) words
    val rounds = [0..3] map { |round| (xs, f) map }
    (rounds, 0) fold { |acc, ys| acc + ((ys, 0) fold { |a, s| a + (s |> string_length) }) }
}
"#,
        8192,
    );
    assert_eq!(result, 3 * 100 * 11);
}

fn apply_all_source() -> &'static str {
    r#"
fun apply_all: (xs: List<String>, callback: String -> String) -> List<String> = {
    (xs, callback) map
}

fun apply_in_loop: (callback: String -> String) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 300) while {
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        total = total + (("ab") callback |> string_length) + ((garbage |> string_length) - 28)
        i = i + 1
    }
    total
}
"#
}

#[test]
fn a_callable_parameter_is_passed_into_a_repeated_position() {
    let source = format!(
        "{}\n{}",
        apply_all_source(),
        r#"
export fun run: () -> Int32 = {
    val greeting = "hello" + "!!"
    val f = |x: String| x + greeting
    val ys = ((150) words, f) apply_all
    (ys, 0) fold { |acc, s| acc + (s |> string_length) }
}
"#
    );
    assert_eq!(run_arena_with_prelude(&source, 8192), 150 * 11);
}

#[test]
fn a_callable_parameter_is_called_on_every_pass_of_a_loop() {
    let source = format!(
        "{}\n{}",
        apply_all_source(),
        r#"
export fun run: () -> Int32 = {
    val greeting = "hello" + "!!"
    val f = |x: String| x + greeting
    f apply_in_loop
}
"#
    );
    assert_eq!(run_arena_with_prelude(&source, 2048), 300 * 9);
}

#[test]
fn a_function_value_returned_by_a_call_is_used_in_a_repeated_block() {
    // Its captures are not visible here, so nothing is known about them.
    let source = r#"
fun make_adder: (suffix: String) -> String -> String = {
    |x: String| x + suffix
}

export fun run: () -> Int32 = {
    val add = ("!?") make_adder
    val ys = ["a" + "b", "c" + "d"] map { |w| (w) add }
    (ys, 0) fold { |acc, s| acc + (s |> string_length) }
}
"#;
    assert_eq!(run(source), 8);
}

// ---------------------------------------------------------------------------
// Arrays of heap values
// ---------------------------------------------------------------------------

#[test]
fn an_array_of_strings_is_read_on_every_pass() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val arr: Array<String, 2> = ["ab" + "c", "de" + "fg"]
    mut val i = 0
    mut val total = 0
    (i < 1500) while {
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        val item = (arr, 1) array_get
        total = total + (item |> string_length) + ((garbage |> string_length) - 28)
        i = i + 1
    }
    total
}
"#,
        2048,
    );
    assert_eq!(result, 1500 * 4);
}

#[test]
fn an_array_of_strings_is_read_on_every_pass_beside_one_updated_with_array_set() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val arr: Array<String, 2> = ["ab" + "c", "de" + "fg"]
    mut val cur: Array<String, 2> = ["a" + "a", "b" + "b"]
    mut val i = 0
    mut val total = 0
    (i < 800) while {
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        val stored = arr { |a| (((a, 0) array_get) + "-") + "x" }
        cur = (cur, 1, stored) array_set
        cur = cur { |c|
            total = total + 3 + (((c, 1) array_get) |> string_length) + ((garbage |> string_length) - 28)
            c
        }
        i = i + 1
    }
    total + (((cur, 0) array_get) |> string_length)
}
"#,
        4096,
    );
    // Item has 3 characters; the updated slot holds "abc-x" after each
    // assignment: 3 + 5 per pass, plus the untouched "aa".
    assert_eq!(result, 800 * 8 + 2);
}

#[test]
fn an_array_of_strings_is_read_in_a_map_block_and_updated_beside_it() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val arr: Array<String, 2> = ["ab" + "c", "de" + "fg"]
    mut val cur: Array<String, 1> = ["a" + "a"]
    mut val round = 0
    mut val total = 0
    (round < 40) while {
        val src2 = (40) words
        val lens = src2 map { |w| (w + ((arr, 1) array_get)) |> string_length }
        cur = (cur, 0, ("n" + "ew") + "!") array_set
        cur = cur { |c|
            total = total + ((lens, 0) fold { |acc, n| acc + n }) + (((c, 0) array_get) |> string_length)
            c
        }
        round = round + 1
    }
    total
}
"#,
        16384,
    );
    // `arr` is written once, in the map block, so it is consumed on the first
    // pass of the outer loop only if that block runs once; it runs on every
    // pass of the loop here, which is one place in the source.
    assert_eq!(result, 40 * (40 * 8 + 4));
}

// ---------------------------------------------------------------------------
// A scalar `mut val` read inside a block given to a verb
// ---------------------------------------------------------------------------

#[test]
fn a_scalar_mut_val_is_read_inside_a_map_block() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val offset = 10
    val src3 = (5) numbers
    val ys = src3 map { |x| x + offset }
    (ys, 0) fold { |acc, n| acc + n }
}
"#,
    );
    assert_eq!(result, 50 + 10);
}

#[test]
fn a_block_takes_a_scalar_mut_val_as_it_is_when_the_block_is_created() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val offset = 10
    val xs = (4) numbers
    val ys = xs map { |x| x + offset }
    offset = 1000
    val src4 = (4) numbers
    val zs = src4 map { |x| x + offset }
    ((ys, 0) fold { |acc, n| acc + n }) + ((zs, 0) fold { |acc, n| acc + n })
}
"#,
    );
    assert_eq!(result, (6 + 40) + (6 + 4000));
}

#[test]
fn scalar_mut_vals_are_read_inside_filter_and_fold_blocks() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val limit = 5
    mut val bonus = 100
    val src5 = (10) numbers
    val big = src5 filter { it >= limit }
    (big, 0) fold { |acc, n| acc + n + bonus }
}
"#,
    );
    assert_eq!(result, (5 + 6 + 7 + 8 + 9) + 500);
}

#[test]
fn a_scalar_mut_val_and_an_outer_string_are_read_in_one_block() {
    let result = run_arena_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val tag = "-" + "tag"
    mut val extra = 7
    val src6 = (60) words
    val ys = src6 map { |w| ((w + tag) |> string_length) + extra }
    (ys, 0) fold { |acc, n| acc + n }
}
"#,
        8192,
    );
    assert_eq!(result, 60 * (8 + 7));
}

// ---------------------------------------------------------------------------
// Rejections
// ---------------------------------------------------------------------------

#[test]
fn a_name_written_at_two_places_in_a_loop_is_an_affine_violation() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    mut val i = 0
    mut val total = 0
    (i < 3) while {
        total = total + (text |> string_length) + (text |> string_length)
        i = i + 1
    }
    total
}
"#,
    );
    assert_affine_violation(result, "text");
}

#[test]
fn a_name_written_in_the_condition_and_the_body_is_an_affine_violation() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    mut val i = 0
    mut val total = 0
    (i < (text |> string_length)) while {
        total = total + (text |> string_length)
        i = i + 1
    }
    total
}
"#,
    );
    assert_affine_violation(result, "text");
}

#[test]
fn a_name_written_in_a_loop_and_after_it_is_an_affine_violation() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    mut val i = 0
    mut val total = 0
    (i < 3) while {
        total = total + (text |> string_length)
        i = i + 1
    }
    total + (text |> string_length)
}
"#,
    );
    assert_affine_violation(result, "text");
}

#[test]
fn a_name_written_before_a_loop_and_inside_it_is_an_affine_violation() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    mut val total = text |> string_length
    mut val i = 0
    (i < 3) while {
        total = total + (text |> string_length)
        i = i + 1
    }
    total
}
"#,
    );
    assert_affine_violation(result, "text");
}

#[test]
fn a_name_written_in_a_map_block_and_after_it_is_an_affine_violation() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val tag = "-" + "tag"
    val src7 = (4) words
    val ys = src7 map { |w| (w + tag) |> string_length }
    (tag |> string_length) + (ys |> list_length)
}
"#,
    );
    assert_affine_violation(result, "tag");
}

#[test]
fn a_name_written_at_two_places_in_a_map_block_is_an_affine_violation() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val tag = "-" + "tag"
    val src8 = (4) words
    val ys = src8 map { |w| ((w + tag) + tag) |> string_length }
    ys |> list_length
}
"#,
    );
    assert_affine_violation(result, "tag");
}

#[test]
fn a_name_written_in_two_blocks_is_an_affine_violation() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val tag = "-" + "tag"
    val src9 = (4) words
    val ys = src9 map { |w| (w + tag) |> string_length }
    val src10 = (4) words
    val zs = src10 filter { |w| (w == tag) }
    (ys |> list_length) + (zs |> list_length)
}
"#,
    );
    assert_affine_violation(result, "tag");
}

#[test]
fn separate_paths_may_each_write_the_name_once() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val tag = "-" + "tag"
    val flag = 1
    val ys = (flag > 0) then {
        val src11 = (4) words
        src11 map { |w| (w + tag) |> string_length }
    } else {
        val src12 = (4) words
        src12 map { |w| ((w + tag) |> string_length) + 100 }
    }
    (ys, 0) fold { |acc, n| acc + n }
}
"#,
    );
    assert_eq!(result, 4 * 8);
}

#[test]
fn a_non_scalar_mut_val_is_rejected_inside_a_block_given_to_a_verb() {
    let message = error_message(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val label = "ab" + "c"
    val src13 = (4) words
    val ys = src13 map { |w| (w + label) |> string_length }
    ys |> list_length
}
"#,
    ));
    assert!(
        message.contains("Binding label is a mutable String")
            && message.contains("map callback")
            && message.contains("only a mutable Int32, Int64, Float64, Boolean or Char")
            && !message.contains("immutable Copy values"),
        "{message}"
    );
}

#[test]
fn a_mutable_list_is_rejected_inside_a_fold_block() {
    let message = error_message(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val extra: List<Int32> = [1, 2]
    ((4) numbers, 0) fold { |acc, n| acc + n + (extra |> list_length) }
}
"#,
    ));
    assert!(
        message.contains("Binding extra is a mutable List<Int32>")
            && message.contains("fold callback"),
        "{message}"
    );
}

#[test]
fn a_non_scalar_mut_val_is_rejected_in_a_stored_lambda_passed_to_a_verb() {
    let message = error_message(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val label = "ab" + "c"
    val f = |w: String| (w + label)
    val ys = ((4) words, f) map
    ys |> list_length
}
"#,
    ));
    assert!(
        message.contains("Binding label is a mutable String") && message.contains("map callback"),
        "{message}"
    );
}

#[test]
fn assigning_an_outer_mut_val_inside_a_block_given_to_a_verb_is_rejected() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val count = 0
    val src14 = (4) numbers
    val ys = src14 map { |x| count = count + 1 }
    count
}
"#,
    );
    assert!(result.is_err(), "{result:?}");
    let message = error_message(result);
    assert!(message.contains("count"), "{message}");
}

#[test]
fn a_stored_function_value_written_at_two_places_is_an_affine_violation() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val greeting = "hello"
    val f = |x: String| x + greeting
    mut val i = 0
    mut val total = 0
    (i < 3) while {
        total = total + (("a") f |> string_length) + (("b") f |> string_length)
        i = i + 1
    }
    total
}
"#,
    );
    assert_affine_violation(result, "f");
}

#[test]
fn a_stored_function_value_written_in_a_loop_and_after_it_is_an_affine_violation() {
    let result = check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val greeting = "hello"
    val f = |x: String| x + greeting
    mut val i = 0
    mut val total = 0
    (i < 3) while {
        total = total + (("a") f |> string_length)
        i = i + 1
    }
    total + (("b") f |> string_length)
}
"#,
    );
    assert_affine_violation(result, "f");
}

#[test]
fn a_resource_stays_excluded_from_a_loop() {
    let message = error_message(check(
        r#"
record File<~f> {
    path: String
}

fun main: () -> Int32 = {
    with lifetime<~f> {
        val file: File<~f> = File { path: "ab" }
        mut val i = 0
        mut val total = 0
        (i < 3) while {
            val p = file.path
            total = total + (p |> string_length)
            i = i + 1
        }
        total
    }
}
"#,
    ));
    assert!(
        message.contains("Binding file has type File<f>")
            && message.contains("resource")
            && message.contains("while loop"),
        "{message}"
    );
}

#[test]
fn a_resource_stays_excluded_from_a_block_given_to_a_verb() {
    let message = error_message(check(
        r#"
record File<~f> {
    path: String
}

fun main: () -> Int32 = {
    with lifetime<~f> {
        val file: File<~f> = File { path: "ab" }
        val ys = [1, 2, 3] map { |x| x + (file.path |> string_length) }
        ys |> list_length
    }
}
"#,
    ));
    assert!(
        message.contains("Binding file has type File<f>")
            && message.contains("resource")
            && message.contains("map callback"),
        "{message}"
    );
}
