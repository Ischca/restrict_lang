//! Pins `return@label`: leaving one block with a value.
//!
//! A block given to a verb has the label of its verb, a `match` arm has the
//! label `match`, and any scope written in block form may carry an explicit
//! `name@{ ... }` label. `return@label value` ends that block with the value as
//! its result; a bare `return` keeps leaving the enclosing function.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{parse_program, TypeChecker, TypeError, WasmCodeGen, WasmTargetProfile};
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

fn generate_wat(source: &str) -> String {
    let program = parse(source);
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .unwrap_or_else(|err| panic!("type check failed: {err}\n{source}"));
    let checked_ir = build_checked_ir(&program, &checker).expect("checked IR should build");
    WasmCodeGen::new()
        .with_target_profile(WasmTargetProfile::WasmCore)
        .generate_checked(&program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}\n{source}"))
}

fn compile(source: &str) -> Vec<u8> {
    let wat = generate_wat(source);
    let wasm = wat::parse_str(&wat).unwrap_or_else(|err| panic!("WAT parse failed: {err}\n{wat}"));
    wasmparser::Validator::new()
        .validate_all(&wasm)
        .unwrap_or_else(|err| panic!("invalid Wasm: {err}\n{wat}"));
    wasm
}

/// Run `run: () -> Int32`.
fn run(source: &str) -> i32 {
    let wasm = compile(source);
    let engine = Engine::default();
    let module = Module::new(&engine, &wasm[..]).expect("module loads");
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .expect("module instantiates");
    instance
        .get_typed_func::<(), i32>(&store, "run")
        .expect("export `run`")
        .call(&mut store, ())
        .expect("call")
}

const PRELUDE: &str = r#"
record Pair { left: String, right: String }

fun sum: (xs: List<Int32>) -> Int32 = {
    (xs, 0) fold { |acc, x| acc + x }
}

fun len: (s: String) -> Int32 = {
    s |> string_length
}

fun churn: (n: Int32) -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < n) while {
        val chunk = "chunk-" + "payload"
        total = total + (chunk |> string_length)
        i = i + 1
    }
    total
}
"#;

fn run_with_prelude(body: &str) -> i32 {
    run(&format!("{PRELUDE}\n{body}"))
}

fn check_with_prelude(body: &str) -> Result<(), TypeError> {
    check(&format!("{PRELUDE}\n{body}"))
}

fn error_message(result: Result<(), TypeError>) -> String {
    match result {
        Err(err) => err.to_string(),
        Ok(()) => panic!("expected a type error"),
    }
}

// ---------------------------------------------------------------------------
// A block given to a verb
// ---------------------------------------------------------------------------

#[test]
fn return_at_map_gives_the_value_of_that_element() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 0 - 2, 3, 0 - 4]
    val ys = xs map {
        (it < 0) then { return@map 100 }
        it * 2
    }
    ys |> sum
}
"#,
    );
    assert_eq!(result, 2 + 100 + 6 + 100);
}

#[test]
fn return_at_filter_decides_whether_the_element_stays() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 0 - 2, 3, 0 - 4, 5]
    val ys = xs filter {
        (it < 0) then { return@filter true }
        it > 3
    }
    ys |> sum
}
"#,
    );
    assert_eq!(result, (0 - 2) + (0 - 4) + 5);
}

#[test]
fn return_at_fold_replaces_the_accumulator_of_that_step_for_int32_int64_and_string() {
    let int32 = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3, 4]
    (xs, 0) fold { |acc, x|
        (x == 3) then { return@fold acc * 100 }
        acc + x
    }
}
"#,
    );
    assert_eq!(int32, ((1 + 2) * 100) + 4);

    let int64 = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3, 4]
    val zero: Int64 = 0
    val total = (xs, zero) fold { |acc, x|
        (x == 3) then { return@fold acc * 1000 }
        acc + 1
    }
    total as Int32
}
"#,
    );
    assert_eq!(int64, ((1 + 1) * 1000) + 1);

    let text = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    val joined = (xs, "") fold { |acc, x|
        (x == 2) then { return@fold acc + "TWO" }
        acc + "-"
    }
    joined |> len
}
"#,
    );
    assert_eq!(text, 1 + 3 + 1);
}

#[test]
fn return_at_the_verb_of_a_user_defined_function_leaves_its_block() {
    let result = run_with_prelude(
        r#"
fun apply_one: (x: Int32, f: Int32 -> Int32) -> Int32 = {
    x |> f
}

export fun run: () -> Int32 = {
    val a = (3) apply_one {
        (it > 2) then { return@apply_one 50 }
        it + 1
    }
    val b = (1) apply_one {
        (it > 2) then { return@apply_one 50 }
        it + 1
    }
    a + b
}
"#,
    );
    assert_eq!(result, 50 + 2);
}

#[test]
fn return_at_map_from_nested_then_match_plain_block_and_inline_scope() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3, 4, 5]
    val ys = xs map { |x|
        val by_scope = x {
            (it == 2) then { return@map 20 }
            it + 100
        }
        val by_match = x match {
            3 => { return@map 30 }
            _ => { 0 }
        }
        val by_block = {
            (x == 4) then { return@map 40 }
            0
        }
        by_scope + by_match + by_block
    }
    ys |> sum
}
"#,
    );
    assert_eq!(result, 101 + 20 + 30 + 40 + 105);
}

#[test]
fn return_at_map_in_the_piped_spellings() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 0 - 2, 3]
    val ws = [1, 0 - 2, 3]
    val ys = xs |> map {
        (it < 0) then { return@map 10 }
        it
    }
    val zs = (ws, 0) |> fold { |acc, x|
        (x < 0) then { return@fold acc }
        acc + x
    }
    (ys |> sum) + zs
}
"#,
    );
    assert_eq!(result, (1 + 10 + 3) + (1 + 3));
}

#[test]
fn a_fallback_can_leave_a_map_block_with_a_value() {
    let result = run_with_prelude(
        r#"
fun positive: (n: Int32) -> Option<Int32> = {
    (n > 0) then { n Option::Some } else { () Option::None }
}

export fun run: () -> Int32 = {
    val xs = [1, 0 - 2, 3]
    val ys = xs map {
        val v = it |> positive ?? return@map 99
        v * 2
    }
    ys |> sum
}
"#,
    );
    assert_eq!(result, 2 + 99 + 6);
}

#[test]
fn return_at_the_same_verb_leaves_the_innermost_block() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2]
    val rows = xs map { |x|
        val inner = [1, 2, 3] map { |y|
            (y == 2) then { return@map 0 }
            y
        }
        (inner |> sum) + x
    }
    rows |> sum
}
"#,
    );
    assert_eq!(result, (1 + 3 + 1) + (1 + 3 + 2));
}

// ---------------------------------------------------------------------------
// A match arm
// ---------------------------------------------------------------------------

#[test]
fn return_at_match_gives_the_match_its_value_and_code_after_it_runs() {
    let source = r#"
fun scale: (o: Option<Int32>) -> Int32 = {
    val r = o match {
        Some(v) => {
            (v < 0) then { return@match 0 }
            v * 2
        }
        None => { 5 }
    }
    r + 1000
}

export fun run: () -> Int32 = {
    val negative = (0 - 3) Option::Some
    val positive = 4 Option::Some
    val none = () Option::None
    ((negative scale) * 10000) + ((positive scale) * 10) + (none scale - 1000)
}
"#;
    assert_eq!(run(source), 1000 * 10000 + 1008 * 10 + 5);
}

#[test]
fn return_at_match_carries_int64_float64_string_record_and_unit_values() {
    let int64 = run(r#"
fun pick: (o: Option<Int32>) -> Int64 = {
    val r: Int64 = o match {
        Some(v) => {
            (v < 0) then { return@match 7 }
            70
        }
        None => { 1 }
    }
    r + 1
}

export fun run: () -> Int32 = {
    val a = (0 - 1) Option::Some
    val b = 5 Option::Some
    ((a pick) as Int32) * 1000 + ((b pick) as Int32)
}
"#);
    assert_eq!(int64, 8 * 1000 + 71);

    let float64 = run(r#"
fun pick: (o: Option<Int32>) -> Float64 = {
    val r: Float64 = o match {
        Some(v) => {
            (v < 0) then { return@match 1.5 }
            v as Float64
        }
        None => { 0.5 }
    }
    r * 2.0
}

export fun run: () -> Int32 = {
    val a = (0 - 1) Option::Some
    val b = 6 Option::Some
    ((a pick) as Int32) * 100 + ((b pick) as Int32)
}
"#);
    assert_eq!(float64, 3 * 100 + 12);

    let string = run_with_prelude(
        r#"
fun pick: (o: Option<Int32>) -> String = {
    val r = o match {
        Some(v) => {
            (v < 0) then { return@match "negative" }
            "pos"
        }
        None => { "none" }
    }
    r + "!"
}

export fun run: () -> Int32 = {
    val a = (0 - 1) Option::Some
    val b = 6 Option::Some
    ((a pick) |> len) * 100 + ((b pick) |> len)
}
"#,
    );
    assert_eq!(string, 9 * 100 + 4);

    let record = run_with_prelude(
        r#"
fun pick: (o: Option<Int32>) -> Pair = {
    val r = o match {
        Some(v) => {
            (v < 0) then { return@match Pair { left: "neg" + "ative", right: "x" + "y" } }
            Pair { left: "pos", right: "z" }
        }
        None => { Pair { left: "none", right: "n" } }
    }
    r
}

export fun run: () -> Int32 = {
    val a = (0 - 1) Option::Some
    val made = a pick
    made { ((it.left |> len) * 10) + (it.right |> len) }
}
"#,
    );
    assert_eq!(record, 8 * 10 + 2);

    let unit = run(r#"
export fun run: () -> Int32 = {
    mut val hits = 0
    val a = (0 - 1) Option::Some
    val b = 5 Option::Some
    val ua = a match {
        Some(v) => {
            (v < 0) then { return@match }
            hits = hits + 1
        }
        None => { hits = hits + 10 }
    }
    val ub = b match {
        Some(v) => {
            (v < 0) then { return@match }
            hits = hits + 100
        }
        None => { hits = hits + 1000 }
    }
    hits
}
"#);
    assert_eq!(unit, 100);
}

#[test]
fn return_at_match_in_a_loop_with_break_and_continue_nearby() {
    let result = run(r#"
fun scan: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 10) while {
        i = i + 1
        (i == 3) then { continue }
        val k = (i % 2) match {
            0 => {
                (i == 6) then { break }
                (i == 4) then { return@match 40 }
                2
            }
            _ => { 1 }
        }
        total = total + k
    }
    total
}

export fun run: () -> Int32 = { () scan }
"#);
    assert_eq!(result, 1 + 2 + 40 + 1);
}

#[test]
fn return_at_match_leaves_the_innermost_match() {
    let result = run(r#"
fun nested: (a: Int32, b: Int32) -> Int32 = {
    val outer = (a > 0) match {
        true => {
            val inner = (b > 0) match {
                true => { return@match 1 }
                false => { 2 }
            }
            inner + 10
        }
        false => { 0 }
    }
    outer + 100
}

export fun run: () -> Int32 = {
    ((1, 1) nested) * 1000000 + ((1, 0) nested) * 1000 + (0, 0) nested - 100
}
"#);
    assert_eq!(result, 111 * 1000000 + 112 * 1000);
}

#[test]
fn return_at_match_from_a_fallback_leaves_the_written_match_not_the_fallback() {
    let result = run(r#"
fun positive: (n: Int32) -> Option<Int32> = {
    (n > 0) then { n Option::Some } else { () Option::None }
}

fun pick: (o: Option<Int32>) -> Int32 = {
    val r = o match {
        Some(v) => {
            val w = v |> positive ?? return@match 77
            w * 2
        }
        None => { 5 }
    }
    r + 1000
}

export fun run: () -> Int32 = {
    val a = (0 - 1) Option::Some
    val b = 4 Option::Some
    ((a pick) * 10000) + (b pick)
}
"#);
    assert_eq!(result, 1077 * 10000 + 1008);
}

// ---------------------------------------------------------------------------
// Explicit labels
// ---------------------------------------------------------------------------

#[test]
fn an_explicit_label_on_a_scope_opened_from_one_value() {
    let result = run_with_prelude(
        r#"
fun size: (body: String) -> Int32 = {
    body sized@{
        ((it |> len) == 0) then { return@sized 0 - 1 }
        it |> len
    }
}

fun size_piped: (body: String) -> Int32 = {
    body |> sized@{
        ((it |> len) == 0) then { return@sized 0 - 1 }
        it |> len
    }
}

fun size_parenthesized: (body: String) -> Int32 = {
    (body) sized@{ |text|
        ((text |> len) == 0) then { return@sized 0 - 1 }
        text |> len
    }
}

export fun run: () -> Int32 = {
    val a = ("" + "") size
    val b = ("abc" + "d") size
    val c = ("" + "") size_piped
    val d = ("ab" + "c") size_piped
    val e = ("" + "") size_parenthesized
    val f = ("a" + "") size_parenthesized
    (a + 1) * 100000 + b * 10000 + (c + 1) * 1000 + d * 100 + (e + 1) * 10 + f
}
"#,
    );
    assert_eq!(result, 4 * 10000 + 3 * 100 + 1);
}

#[test]
fn an_explicit_label_on_a_scope_opened_from_several_values() {
    let result = run_with_prelude(
        r#"
fun larger: (a: Int32, b: Int32) -> Int32 = {
    (a, b) both@{ |x, y|
        (x > y) then { return@both x }
        y
    }
}

fun larger_piped: (a: Int32, b: Int32) -> Int32 = {
    (a, b) |> both@{ |x, y|
        (x > y) then { return@both x }
        y
    }
}

export fun run: () -> Int32 = {
    ((7, 3) larger) * 1000 + ((2, 9) larger) * 100 + ((8, 1) larger_piped) * 10 + (1, 5) larger_piped
}
"#,
    );
    assert_eq!(result, 7000 + 900 + 80 + 5);
}

#[test]
fn an_explicit_label_on_a_block_given_to_a_verb() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 0 - 2, 3]
    val ws = [1, 0 - 2, 3]
    val ys = xs map outer@{
        (it < 0) then { return@outer 50 }
        it
    }
    val zs = ws |> map outer@{ |w|
        (w < 0) then { return@outer 60 }
        w
    }
    (ys |> sum) + (zs |> sum)
}
"#,
    );
    assert_eq!(result, (1 + 50 + 3) + (1 + 60 + 3));
}

#[test]
fn a_label_can_select_an_outer_scope_over_an_inner_one() {
    let result = run_with_prelude(
        r#"
fun pick: (n: Int32) -> Int32 = {
    n outer@{ |a|
        val inner = a inner@{ |b|
            (b > 3) then { return@outer 77 }
            b
        }
        inner + 1
    }
}

export fun run: () -> Int32 = {
    ((9) pick) * 100 + (2) pick
}
"#,
    );
    assert_eq!(result, 7700 + 3);
}

#[test]
fn a_labelled_scope_inside_a_verb_block_is_left_from_inside_it() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2, 3]
    val ys = xs map {
        val v = it blk@{ |n|
            (n == 2) then { return@blk 0 - 1 }
            n * 10
        }
        v + 1
    }
    ys |> sum
}
"#,
    );
    assert_eq!(result, 11 + 31);
}

#[test]
fn a_scope_with_an_explicit_label_stays_inline() {
    let wat = generate_wat(
        r#"
export fun run: () -> Int32 = {
    val text = "ab" + "cd"
    text pick@{
        ((it |> string_length) > 100) then { return@pick 1 }
        2
    }
}
"#,
    );
    assert!(
        !wat.contains("lambda_"),
        "a scope with an explicit label must not create a lambda function:\n{wat}"
    );
    assert!(wat.contains("(block $labelled_0 (result i32)"), "{wat}");
}

// ---------------------------------------------------------------------------
// Memory: scope exits skipped by a labelled return
// ---------------------------------------------------------------------------

#[test]
fn a_labelled_return_carries_heap_values_out_of_nested_scopes_ten_thousand_times() {
    let result = run_with_prelude(
        r#"
fun carry: (n: Int32) -> Pair = {
    val a = "al" + "pha"
    val b = "be" + "ta"
    (a, b) pick@{ |x, y|
        x { |inner|
            val scratch = [inner, y]
            inner { |deep|
                val extra = deep + y + x
                (n > 0) then { return@pick Pair { left: deep + y, right: extra } }
                Pair { left: "x", right: "y" }
            }
        }
    }
}

export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 12000) while {
        val made = (i % 2) carry
        total = total + (made { (it.left |> len) + (it.right |> len) })
        i = i + 1
    }
    total
}
"#,
    );
    assert_eq!(result, 6000 * 2 + 6000 * (9 + 14));
}

#[test]
fn a_labelled_return_carries_a_list_and_a_record_that_are_stored_and_read_back() {
    let result = run_with_prelude(
        r#"
fun build: (seed: String) -> List<String> = {
    seed pick@{ |s|
        val burned = 300 |> churn
        ((burned > 0) then { return@pick [s + "1", s + "2", s + "3"] })
        ["no"]
    }
}

fun build_pair: (seed: String) -> Pair = {
    seed pick@{ |s|
        val burned = 300 |> churn
        ((burned > 0) then { return@pick Pair { left: s + s, right: s + "?" } })
        Pair { left: "no", right: "no" }
    }
}

export fun run: () -> Int32 = {
    val list = ("al" + "pha") |> build
    val pair = ("be" + "ta") |> build_pair
    val burned = 400 |> churn
    val count = list |> list_length
    count * 100 + (pair { (it.left |> len) * 10 + (it.right |> len) })
}
"#,
    );
    assert_eq!(result, 300 + 80 + 5);
}

#[test]
fn return_at_match_carries_heap_values_ten_thousand_times() {
    let result = run_with_prelude(
        r#"
fun choose: (n: Int32) -> Pair = {
    val a = "al" + "pha"
    val o = n Option::Some
    o match {
        Some(v) => {
            val scratch = [a, "x"]
            val first = "be" + "ta"
            val second = "ga" + "mma"
            (v > 0) then { return@match Pair { left: first + "!", right: second + "?" } }
            Pair { left: "no", right: "no" }
        }
        None => { Pair { left: "none", right: "none" } }
    }
}

export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 12000) while {
        val made = (i % 2) choose
        total = total + (made { (it.left |> len) + (it.right |> len) })
        i = i + 1
    }
    total
}
"#,
    );
    assert_eq!(result, 6000 * 4 + 6000 * (5 + 6));
}

#[test]
fn return_at_map_over_a_long_list_carries_strings() {
    let result = run_with_prelude(
        r#"
fun pass: (n: Int32) -> Int32 = {
    val numbers = [0..200] map { it }
    val words = numbers map {
        val scratch = ["pad" + "ding", "more"]
        ((it + n) % 2 == 0) then { return@map "ev" + "en" }
        "o" + "dd"
    }
    (words, 0) fold { |acc, w| acc + (w |> len) }
}

export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 300) while {
        total = total + (i |> pass)
        i = i + 1
    }
    total
}
"#,
    );
    assert_eq!(result, 300 * (100 * 4 + 100 * 3));
}

#[test]
fn a_labelled_return_in_a_loop_leaves_the_arena_usable_afterwards() {
    let result = run_with_prelude(
        r#"
fun mixed: (n: Int32) -> String = {
    mut val i = 0
    mut val acc = ""
    (i < 40) while {
        val piece = i match {
            0 => { return@match "z" + "z" }
            _ => { "ab" + "c" }
        }
        acc = acc + piece
        i = i + 1
        (acc |> len) > 60 then { acc = "" }
    }
    acc
}

export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 400) while {
        total = total + ((i |> mixed) |> len)
        i = i + 1
    }
    total
}
"#,
    );
    assert!(result > 0);
}

// ---------------------------------------------------------------------------
// Rejections
// ---------------------------------------------------------------------------

fn unsupported(result: Result<(), TypeError>) -> String {
    match result {
        Err(TypeError::UnsupportedFeature(message)) => message,
        other => panic!("expected an unsupported-feature error, got {other:?}"),
    }
}

#[test]
fn an_unknown_label_is_rejected_and_the_visible_labels_are_listed() {
    let message = unsupported(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2]
    val ys = xs map outer@{
        val v = it match {
            1 => { return@nothing 3 }
            _ => { 0 }
        }
        v
    }
    ys |> sum
}
"#,
    ));
    assert_eq!(
        message,
        "`return@nothing` does not name a block that encloses it; the labels visible here are `match`, `map`, `outer`"
    );
}

#[test]
fn an_unknown_label_with_nothing_visible_says_so() {
    let message = unsupported(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    return@map 1
}
"#,
    ));
    assert_eq!(
        message,
        "`return@map` does not name a block that encloses it; no block label is visible here"
    );
}

#[test]
fn return_at_match_outside_any_match_is_rejected() {
    let message = unsupported(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2]
    val ys = xs map { return@match 1 }
    ys |> sum
}
"#,
    ));
    assert_eq!(
        message,
        "`return@match` does not name a block that encloses it; the labels visible here are `map`"
    );
}

#[test]
fn a_label_is_not_visible_across_a_lambda_expression() {
    let message = unsupported(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val v = 3 outer@{ |a|
        val f = |b: Int32| {
            return@outer 5
        }
        a
    }
    v
}
"#,
    ));
    assert_eq!(
        message,
        "`return@outer` does not name a block that encloses it; no block label is visible here; a block labelled `outer` exists, but it lies outside the enclosing function or lambda expression, and `return@outer` cannot leave it from inside"
    );
}

#[test]
fn a_label_is_not_visible_across_a_function() {
    // Labels of the scope in `outer` are not visible in the other function.
    let message = unsupported(check_with_prelude(
        r#"
fun other: (n: Int32) -> Int32 = {
    return@outer n
}

export fun run: () -> Int32 = {
    3 outer@{ |a| a }
}
"#,
    ));
    assert_eq!(
        message,
        "`return@outer` does not name a block that encloses it; no block label is visible here"
    );
}

#[test]
fn leaving_a_block_from_inside_a_block_given_to_a_verb_is_not_implemented() {
    let verb_in_verb = unsupported(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val xs = [1, 2]
    val ys = xs map { |x|
        val inner = [1, 2] filter { return@map true }
        x
    }
    ys |> sum
}
"#,
    ));
    assert_eq!(
        verb_in_verb,
        "leaving `map` from inside the block given to `filter` is not implemented yet; `return@map` can only leave a block that runs in the same function body as the `return`"
    );

    let match_in_verb = unsupported(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val o = 1 Option::Some
    val r = o match {
        Some(v) => {
            val ys = [1, 2] map { return@match 0 }
            ys |> sum
        }
        None => { 0 }
    }
    r
}
"#,
    ));
    assert_eq!(
        match_in_verb,
        "leaving `match` from inside the block given to `map` is not implemented yet; `return@match` can only leave a block that runs in the same function body as the `return`"
    );
}

#[test]
fn a_value_that_disagrees_with_the_block_result_is_rejected() {
    let in_match = error_message(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val o = 1 Option::Some
    val r: Int32 = o match {
        Some(v) => {
            (v < 0) then { return@match "text" }
            v
        }
        None => { 0 }
    }
    r
}
"#,
    ));
    assert!(
        in_match.contains("expected Int32") && in_match.contains("String"),
        "{in_match}"
    );

    let in_verb_block = error_message(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val ys = [1, 2] map {
        (it > 5) then { return@map "text" }
        it
    }
    ys |> sum
}
"#,
    ));
    assert!(
        in_verb_block.contains("Int32") && in_verb_block.contains("String"),
        "{in_verb_block}"
    );

    let inferred = error_message(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val o = 1 Option::Some
    val r = o match {
        Some(v) => {
            (v < 0) then { return@match "text" }
            v
        }
        None => { 0 }
    }
    r
}
"#,
    ));
    assert!(
        inferred.contains("Int32") && inferred.contains("String"),
        "{inferred}"
    );
}

#[test]
fn a_bare_return_in_a_verb_block_is_still_rejected_with_the_new_advice() {
    let message = unsupported(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val ys = [1, 2] map { return 5 }
    ys |> sum
}
"#,
    ));
    assert_eq!(
        message,
        "`return` inside a block given to `map` will leave the enclosing function, which is not implemented yet; use `return@map value` to leave only the block, or produce the block's value with `then`/`else` or `match` instead"
    );
}

#[test]
fn a_labelled_return_inside_a_lambda_expression_cannot_name_the_enclosing_verb() {
    let message = unsupported(check_with_prelude(
        r#"
export fun run: () -> Int32 = {
    val ys = [1, 2] map { |x|
        val f = |y: Int32| { return@map 1 }
        x
    }
    ys |> sum
}
"#,
    ));
    assert!(
        message.starts_with("`return@map` does not name a block that encloses it"),
        "{message}"
    );
}

// ---------------------------------------------------------------------------
// More positions
// ---------------------------------------------------------------------------

#[test]
fn return_at_match_from_inside_a_loop_inside_the_arm_ten_thousand_times() {
    let result = run_with_prelude(
        r#"
fun first_hit: (n: Int32) -> String = {
    val o = n Option::Some
    o match {
        Some(v) => {
            mut val i = 0
            mut val acc = ""
            (i < 50) while {
                acc = acc + "xy"
                (i == v) then { return@match acc + "!" }
                i = i + 1
            }
            "done"
        }
        None => { "none" }
    }
}

export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 10000) while {
        total = total + ((i % 60) first_hit |> len)
        i = i + 1
    }
    total
}
"#,
    );
    // v in 0..49 hits at length 2 * (v + 1) + 1; v in 50..59 never hits ("done").
    let per_cycle: i32 = (0..50).map(|v| 2 * (v + 1) + 1).sum::<i32>() + 10 * 4;
    let full_cycles = 10000 / 60;
    let rest = 10000 % 60;
    let tail: i32 = (0..rest)
        .map(|v| if v < 50 { 2 * (v + 1) + 1 } else { 4 })
        .sum();
    assert_eq!(result, full_cycles * per_cycle + tail);
}

#[test]
fn return_at_match_inside_a_verb_block_and_in_a_function_tail() {
    let result = run_with_prelude(
        r#"
fun tail_match: (o: Option<Int32>) -> Int32 = {
    o match {
        Some(v) => {
            (v < 0) then { return@match 1 }
            2
        }
        None => { 3 }
    }
}

export fun run: () -> Int32 = {
    val xs = [1, 0 - 2, 3]
    val ys = xs map { |x|
        val o = x Option::Some
        o match {
            Some(v) => {
                (v < 0) then { return@match 100 }
                v
            }
            None => { 0 }
        }
    }
    val a = (0 - 5) Option::Some
    val b = 5 Option::Some
    val c = () Option::None
    (ys |> sum) * 1000 + (a tail_match) * 100 + (b tail_match) * 10 + (c tail_match)
}
"#,
    );
    assert_eq!(result, (1 + 100 + 3) * 1000 + 100 + 20 + 3);
}

#[test]
fn break_and_continue_pass_through_a_labelled_scope() {
    let result = run_with_prelude(
        r#"
export fun run: () -> Int32 = {
    mut val i = 0
    mut val total = 0
    (i < 10) while {
        i = i + 1
        val k = i inner@{ |n|
            (n == 3) then { continue }
            (n == 7) then { break }
            (n % 2 == 0) then { return@inner 10 }
            1
        }
        total = total + k
    }
    total
}
"#,
    );
    // i = 1: 1, 2: 10, 3: continue, 4: 10, 5: 1, 6: 10, 7: break.
    assert_eq!(result, 1 + 10 + 10 + 1 + 10);
}

#[test]
fn a_bare_return_still_leaves_the_function_from_inside_a_labelled_scope() {
    let result = run_with_prelude(
        r#"
fun f: (n: Int32) -> Int32 = {
    val v = n sc@{ |a|
        (a == 1) then { return 500 }
        (a == 2) then { return@sc 20 }
        a
    }
    v + 1000
}

export fun run: () -> Int32 = {
    ((1) f) * 100000 + ((2) f) * 100 + (3) f - 1000
}
"#,
    );
    assert_eq!(result, 500 * 100000 + 1020 * 100 + 3);
}

#[test]
fn a_labelled_return_merges_affine_use_like_a_plain_return() {
    // A name consumed on the path that leaves early is still seen as used
    // afterwards, for the labelled return exactly as for `return`.
    let labelled = check_with_prelude(
        r#"
fun consume: (s: String) -> Int32 = { s |> len }

fun f: (o: Option<Int32>) -> Int32 = {
    val s = "x" + "y"
    val r = o match {
        Some(v) => {
            (v < 0) then {
                val used = s |> consume
                return@match used
            }
            v
        }
        None => { 0 }
    }
    val again = s |> consume
    r + again
}

export fun run: () -> Int32 = { 0 }
"#,
    );
    let plain = check_with_prelude(
        r#"
fun consume: (s: String) -> Int32 = { s |> len }

fun f: (o: Option<Int32>) -> Int32 = {
    val s = "x" + "y"
    val r = o match {
        Some(v) => {
            (v < 0) then {
                val used = s |> consume
                return used
            }
            v
        }
        None => { 0 }
    }
    val again = s |> consume
    r + again
}

export fun run: () -> Int32 = { 0 }
"#,
    );
    assert!(
        matches!(labelled, Err(TypeError::AffineViolation(ref name)) if name == "s"),
        "{labelled:?}"
    );
    assert_eq!(format!("{labelled:?}"), format!("{plain:?}"));
}
