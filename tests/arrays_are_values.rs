//! Pins decision 16 of `docs/NAME_LIFETIME_DESIGN.md`: arrays are immutable
//! values. `(array, index, value) array_set` evaluates to a new array with the
//! element type and the length of its argument, and never changes the argument.
//!
//! The runtime tests hold the original beside the update, read every element of
//! both, and run in the default 4096-byte arena and in small arenas so that the
//! scope exits reclaim storage often. A discarded result is a type error,
//! because it would silently do nothing.

use restrict_lang::ir::builder::build_checked_ir;
use restrict_lang::{
    parse_program, TypeChecker, TypeError, WasmCodeGen, WasmOptimizationLevel, WasmTargetProfile,
};
use wasmi::{Engine, Linker, Module, Store, TrapCode};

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

fn generate_wat(
    source: &str,
    arena_bytes: Option<u32>,
    optimization: WasmOptimizationLevel,
) -> String {
    let program = parse(source);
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
    codegen
        .generate_checked(&program, &checked_ir)
        .unwrap_or_else(|err| panic!("codegen failed: {err}\n{source}"))
}

fn compile_program(
    source: &str,
    arena_bytes: Option<u32>,
    optimization: WasmOptimizationLevel,
) -> Vec<u8> {
    let wat = generate_wat(source, arena_bytes, optimization);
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

/// Run `run: () -> Int32` unoptimized and released, require the same result
/// from both, and return it.
fn run_in(source: &str, arena_bytes: Option<u32>) -> i32 {
    let plain = call_run(
        &compile_program(source, arena_bytes, WasmOptimizationLevel::None),
        source,
    );
    let released = call_run(
        &compile_program(source, arena_bytes, WasmOptimizationLevel::Release),
        source,
    );
    assert_eq!(plain, released, "release build must agree\n{source}");
    plain
}

fn run(source: &str) -> i32 {
    run_in(source, None)
}

/// The default arena and a 1024-byte arena must both give `expected`.
fn assert_runs_in_default_and_small_arena(source: &str, expected: i32) {
    assert_eq!(run_in(source, None), expected, "default arena\n{source}");
    assert_eq!(
        run_in(source, Some(1024)),
        expected,
        "1024-byte arena\n{source}"
    );
}

fn error_message(result: Result<(), TypeError>) -> String {
    match result {
        Err(err) => err.to_string(),
        Ok(()) => panic!("expected a type error"),
    }
}

fn run_traps(source: &str, export: &str) -> Option<TrapCode> {
    let wasm = compile_program(source, None, WasmOptimizationLevel::None);
    let engine = Engine::default();
    let module = Module::new(&engine, &wasm[..]).expect("module loads");
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_and_start(&mut store, &module)
        .expect("module instantiates");
    let func = instance
        .get_typed_func::<(), i32>(&store, export)
        .expect("export exists");
    match func.call(&mut store, ()) {
        Ok(_) => None,
        Err(err) => err.as_trap_code(),
    }
}

// ---------------------------------------------------------------------------
// The original is unchanged: every element type, every path
// ---------------------------------------------------------------------------

/// One element type: how to build three elements and a replacement, and how to
/// compare an element read from an array with the literal it was built from.
struct Elem {
    ty: &'static str,
    declarations: &'static str,
    init: [&'static str; 3],
    lit: [&'static str; 3],
    new_init: &'static str,
    new_lit: &'static str,
    /// Restrict code for `element == literal`, given the element expression.
    eq: fn(&str, &str) -> String,
    /// Whether `Array<T, N>` is Copy for this element type.
    copy: bool,
}

fn eq_plain(element: &str, lit: &str) -> String {
    format!("(({element}) == {lit})")
}

fn eq_cell(element: &str, lit: &str) -> String {
    format!("(((({element}) cell_key)) == \"{lit}\")")
}

fn eq_nested(element: &str, lit: &str) -> String {
    format!("((({element}) first_of) == {lit})")
}

fn eq_option(element: &str, lit: &str) -> String {
    format!("((({element}) opt_text) == \"{lit}\")")
}

fn eq_string(element: &str, lit: &str) -> String {
    format!("(({element}) == \"{lit}\")")
}

fn elems() -> Vec<Elem> {
    vec![
        Elem {
            ty: "Int32",
            declarations: "",
            init: ["10", "20", "30"],
            lit: ["10", "20", "30"],
            new_init: "99",
            new_lit: "99",
            eq: eq_plain,
            copy: true,
        },
        Elem {
            ty: "Int64",
            declarations: "",
            init: ["10000000000", "20000000000", "30000000000"],
            lit: ["10000000000", "20000000000", "30000000000"],
            new_init: "99000000000",
            new_lit: "99000000000",
            eq: eq_plain,
            copy: true,
        },
        Elem {
            ty: "Float64",
            declarations: "",
            init: ["1.5", "2.5", "3.5"],
            lit: ["1.5", "2.5", "3.5"],
            new_init: "9.5",
            new_lit: "9.5",
            eq: eq_plain,
            copy: true,
        },
        Elem {
            ty: "Boolean",
            declarations: "",
            init: ["false", "false", "false"],
            lit: ["false", "false", "false"],
            new_init: "true",
            new_lit: "true",
            eq: eq_plain,
            copy: true,
        },
        Elem {
            ty: "String",
            declarations: "",
            init: ["\"a\" + \"1\"", "\"b\" + \"2\"", "\"c\" + \"3\""],
            lit: ["a1", "b2", "c3"],
            new_init: "\"n\" + \"ew\"",
            new_lit: "new",
            eq: eq_string,
            copy: false,
        },
        Elem {
            ty: "Cell",
            declarations: "record Cell { n: Int32, label: String }\nfun cell_key: (c: Cell) -> String = { c.label }\n",
            init: [
                "Cell { n: 1, label: \"x\" + \"1\" }",
                "Cell { n: 2, label: \"x\" + \"2\" }",
                "Cell { n: 3, label: \"x\" + \"3\" }",
            ],
            lit: ["x1", "x2", "x3"],
            new_init: "Cell { n: 9, label: \"n\" + \"ew\" }",
            new_lit: "new",
            eq: eq_cell,
            copy: false,
        },
        Elem {
            ty: "Array<Int32, 2>",
            declarations: "fun first_of: (a: Array<Int32, 2>) -> Int32 = { (a, 0) array_get }\n",
            init: ["[1, 2]", "[3, 4]", "[5, 6]"],
            lit: ["1", "3", "5"],
            new_init: "[7, 8]",
            new_lit: "7",
            eq: eq_nested,
            copy: true,
        },
        Elem {
            ty: "Option<String>",
            declarations: "fun opt_text: (o: Option<String>) -> String = { o match { Some(s) => { s } None => { \"none\" } } }\n",
            init: [
                "(\"o\" + \"1\") Option::Some",
                "() Option::None",
                "(\"o\" + \"3\") Option::Some",
            ],
            lit: ["o1", "none", "o3"],
            new_init: "(\"n\" + \"ew\") Option::Some",
            new_lit: "new",
            eq: eq_option,
            copy: false,
        },
    ]
}

impl Elem {
    fn array_type(&self) -> String {
        format!("Array<{}, 3>", self.ty)
    }

    fn array_literal(&self) -> String {
        format!("[{}, {}, {}]", self.init[0], self.init[1], self.init[2])
    }

    /// `true` when `array` (a name that may be read any number of times) holds
    /// the three original elements.
    fn original_holds(&self, array: &str) -> String {
        (0..3)
            .map(|i| (self.eq)(&format!("({array}, {i}) array_get"), self.lit[i]))
            .collect::<Vec<_>>()
            .join(" && ")
    }

    /// `true` when `array` holds the original elements except `new` in slot 1.
    fn updated_holds(&self, array: &str) -> String {
        [
            (self.eq)(&format!("({array}, 0) array_get"), self.lit[0]),
            (self.eq)(&format!("({array}, 1) array_get"), self.new_lit),
            (self.eq)(&format!("({array}, 2) array_get"), self.lit[2]),
        ]
        .join(" && ")
    }

    fn program(&self, run_body: &str) -> String {
        format!("{}{}", self.declarations, self.program_body(run_body))
    }

    /// The `run` export alone, for programs that put other declarations after
    /// the element declarations.
    fn program_body(&self, run_body: &str) -> String {
        format!("\nexport fun run: () -> Int32 = {{\n{run_body}\n}}\n")
    }
}

fn assert_all_elems(build: impl Fn(&Elem) -> String) {
    for elem in elems() {
        let source = build(&elem);
        assert_runs_in_default_and_small_arena(&source, 1);
    }
}

#[test]
fn the_original_is_unchanged_after_an_update_through_a_received_name() {
    assert_all_elems(|e| {
        e.program(&format!(
            r#"
    val base: {array_type} = {literal}
    base {{ |a|
        val updated = (a, 1, {new_init}) array_set
        updated {{ |u|
            ({original}) && ({updated_holds}) then {{ 1 }} else {{ 0 }}
        }}
    }}"#,
            array_type = e.array_type(),
            literal = e.array_literal(),
            new_init = e.new_init,
            original = e.original_holds("a"),
            updated_holds = e.updated_holds("u"),
        ))
    });
}

#[test]
fn the_original_is_unchanged_after_an_update_through_a_second_name() {
    // A Copy array has two names with an ordinary `val`.
    for elem in elems().into_iter().filter(|e| e.copy) {
        let source = elem.program(&format!(
            r#"
    val first: {array_type} = {literal}
    val second = first
    val updated = (second, 1, {new_init}) array_set
    ({original}) && ({updated_holds}) then {{ 1 }} else {{ 0 }}"#,
            array_type = elem.array_type(),
            literal = elem.array_literal(),
            new_init = elem.new_init,
            original = elem.original_holds("first"),
            updated_holds = elem.updated_holds("updated"),
        ));
        assert_runs_in_default_and_small_arena(&source, 1);
    }
}

#[test]
fn the_original_is_unchanged_after_an_update_in_a_function_that_receives_it() {
    assert_all_elems(|e| {
        let mut source = format!(
            "fun update: (arr: {array_type}) -> {array_type} = {{\n    (arr, 1, {new_init}) array_set\n}}\n",
            array_type = e.array_type(),
            new_init = e.new_init,
        );
        source.push_str(&e.program(&format!(
            r#"
    val base: {array_type} = {literal}
    base {{ |a|
        val updated = (a) update
        updated {{ |u|
            ({original}) && ({updated_holds}) then {{ 1 }} else {{ 0 }}
        }}
    }}"#,
            array_type = e.array_type(),
            literal = e.array_literal(),
            original = e.original_holds("a"),
            updated_holds = e.updated_holds("u"),
        )));
        source
    });
}

#[test]
fn the_original_is_unchanged_after_an_update_through_a_record_field() {
    assert_all_elems(|e| {
        let mut source = e.declarations.to_string();
        source.push_str(&format!(
            "record Holder {{ items: {array_type}, tag: String }}\n",
            array_type = e.array_type()
        ));
        source.push_str(&e.program_body(&format!(
            r#"
    val holder = Holder {{ items: {literal}, tag: "t" + "ag" }}
    holder {{ |h|
        val updated = (h.items, 1, {new_init}) array_set
        updated {{ |u|
            ({original}) && ({updated_holds}) then {{ 1 }} else {{ 0 }}
        }}
    }}"#,
            literal = e.array_literal(),
            new_init = e.new_init,
            original = e.original_holds("h.items"),
            updated_holds = e.updated_holds("u"),
        )));
        source
    });
}

#[test]
fn the_original_is_unchanged_after_an_update_through_a_received_name_in_a_map_block() {
    assert_all_elems(|e| {
        e.program(&format!(
            r#"
    val base: {array_type} = {literal}
    base {{ |a|
        val flags = [0..4] map {{ |n|
            val updated = (a, 1, {new_init}) array_set
            updated {{ |u|
                ({updated_holds}) then {{ 1 }} else {{ 0 }}
            }}
        }}
        val total = (flags, 0) fold {{ |acc, f| acc + f }}
        (total == 4) && ({original}) then {{ 1 }} else {{ 0 }}
    }}"#,
            array_type = e.array_type(),
            literal = e.array_literal(),
            new_init = e.new_init,
            original = e.original_holds("a"),
            updated_holds = e.updated_holds("u"),
        ))
    });
}

#[test]
fn the_original_is_unchanged_after_an_update_through_a_capture() {
    assert_all_elems(|e| {
        e.program(&format!(
            r#"
    val base: {array_type} = {literal}
    base {{ |a|
        val f = |n: Int32| {{
            val updated = (a, 1, {new_init}) array_set
            updated {{ |u|
                ({updated_holds}) then {{ n }} else {{ 0 }}
            }}
        }}
        val flag = (1) f
        (flag == 1) && ({original}) then {{ 1 }} else {{ 0 }}
    }}"#,
            array_type = e.array_type(),
            literal = e.array_literal(),
            new_init = e.new_init,
            original = e.original_holds("a"),
            updated_holds = e.updated_holds("u"),
        ))
    });
}

// ---------------------------------------------------------------------------
// The result keeps the type and the length
// ---------------------------------------------------------------------------

#[test]
fn the_result_is_accepted_where_the_same_array_type_is_expected() {
    check(
        r#"
fun same: (a: Array<Int32, 3>) -> Array<Int32, 3> = {
    (a, 0, 1) array_set
}
fun main: () -> () = {
    val a: Array<String, 2> = ["x" + "y", "z" + "w"]
    val b: Array<String, 2> = (a, 1, "q" + "r") array_set
}
"#,
    )
    .expect("the result has the length of the argument");
}

#[test]
fn the_result_is_rejected_where_a_different_length_is_expected() {
    let message = error_message(check(
        r#"
fun longer: (a: Array<Int32, 3>) -> Array<Int32, 4> = {
    (a, 0, 1) array_set
}
"#,
    ));
    assert!(
        message.contains("Array<Int32, 4>") && message.contains("Array<Int32, 3>"),
        "{message}"
    );

    let message = error_message(check(
        r#"
fun main: () -> () = {
    val a: Array<Int32, 3> = [1, 2, 3]
    val b: Array<Int32, 2> = (a, 0, 1) array_set
}
"#,
    ));
    assert!(
        message.contains("Array<Int32, 2>") && message.contains("Array<Int32, 3>"),
        "{message}"
    );
}

#[test]
fn the_result_is_rejected_where_a_different_element_type_is_expected() {
    let message = error_message(check(
        r#"
fun main: () -> () = {
    val a: Array<Int32, 3> = [1, 2, 3]
    val b: Array<Int64, 3> = (a, 0, 1) array_set
}
"#,
    ));
    assert!(
        message.contains("Int64") && message.contains("Int32"),
        "{message}"
    );
}

#[test]
fn the_result_is_not_unit() {
    let message = error_message(check(
        r#"
fun main: () -> () = {
    val a: Array<Int32, 3> = [1, 2, 3]
    val b: () = (a, 0, 1) array_set
}
"#,
    ));
    assert!(message.contains("Array<Int32, 3>"), "{message}");
}

#[test]
fn the_length_and_indexing_of_the_result_are_those_of_a_three_element_array() {
    let source = r#"
fun take3: (a: Array<Int32, 3>) -> Int32 = {
    a { |x| (x, 0) array_get + (x, 1) array_get + (x, 2) array_get }
}
export fun run: () -> Int32 = {
    val a: Array<Int32, 3> = [1, 2, 3]
    val b = (a, 1, 40) array_set
    b { |u|
        val len = u.length
        val second = u[1]
        val via_function = (u, 2) array_get
        (len * 1000) + (second * 10) + via_function + ((u |> array_length) * 100000)
    }
}
"#;
    assert_eq!(run(source), 3 * 100000 + 3 * 1000 + 400 + 3);

    let passed = r#"
fun take3: (a: Array<Int32, 3>) -> Int32 = {
    a { |x| (x, 0) array_get + (x, 1) array_get + (x, 2) array_get }
}
export fun run: () -> Int32 = {
    val a: Array<Int32, 3> = [1, 2, 3]
    (a, 1, 40) array_set |> take3
}
"#;
    assert_eq!(run(passed), 1 + 40 + 3);
}

// ---------------------------------------------------------------------------
// Chained updates, loops, containers, returns
// ---------------------------------------------------------------------------

#[test]
fn chained_updates_apply_in_order_and_leave_the_argument_alone() {
    for source in [
        r#"
export fun run: () -> Int32 = {
    val base: Array<Int32, 3> = [1, 2, 3]
    val chained = ((base, 0, 10) array_set, 1, 20) array_set
    ((chained, 0) array_get == 10) && ((chained, 1) array_get == 20) && ((chained, 2) array_get == 3) && ((base, 0) array_get == 1) && ((base, 1) array_get == 2) then { 1 } else { 0 }
}
"#,
        r#"
export fun run: () -> Int32 = {
    val base: Array<String, 3> = ["a" + "1", "b" + "2", "c" + "3"]
    base { |b|
        val chained = (((b, 0, "x" + "0") array_set, 1, "y" + "1") array_set, 2, "z" + "2") array_set
        chained { |c|
            ((c, 0) array_get == "x0") && ((c, 1) array_get == "y1") && ((c, 2) array_get == "z2") && ((b, 0) array_get == "a1") && ((b, 1) array_get == "b2") && ((b, 2) array_get == "c3") then { 1 } else { 0 }
        }
    }
}
"#,
    ] {
        assert_runs_in_default_and_small_arena(source, 1);
    }
}

#[test]
fn thousands_of_updates_in_a_while_loop_keep_every_string() {
    let source = r#"
export fun run: () -> Int32 = {
    mut val arr: Array<String, 4> = ["a" + "0", "b" + "0", "c" + "0", "d" + "0"]
    mut val i = 0
    (i < 5000) while {
        val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
        arr = (arr, i % 4, "v" + (i |> display)) array_set
        i = i + 1
    }
    arr { |cells|
        ((cells, 0) array_get == "v4996") && ((cells, 1) array_get == "v4997") && ((cells, 2) array_get == "v4998") && ((cells, 3) array_get == "v4999") then { 1 } else { 0 }
    }
}
"#;
    assert_runs_in_default_and_small_arena(source, 1);
}

#[test]
fn thousands_of_updates_of_heap_elements_beside_the_older_array_keep_both() {
    // The array before the loop is never changed. Each pass builds a new array
    // from the latest one and from a string built in that pass.
    let source = r#"
export fun run: () -> Int32 = {
    val first: Array<String, 3> = ["p" + "0", "q" + "0", "r" + "0"]
    first { |old|
        mut val latest: Array<String, 3> = old
        mut val i = 0
        (i < 3000) while {
            val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
            latest = (latest, i % 3, "w" + (i |> display)) array_set
            i = i + 1
        }
        latest { |l|
            ((l, 0) array_get == "w2997") && ((l, 1) array_get == "w2998") && ((l, 2) array_get == "w2999") && ((old, 0) array_get == "p0") && ((old, 1) array_get == "q0") && ((old, 2) array_get == "r0") then { 1 } else { 0 }
        }
    }
}
"#;
    assert_runs_in_default_and_small_arena(source, 1);
}

#[test]
fn updates_of_scalar_arrays_in_a_loop_reach_the_final_values() {
    let source = r#"
export fun run: () -> Int32 = {
    mut val arr: Array<Int64, 2> = [1, 2]
    mut val floats: Array<Float64, 2> = [0.5, 1.5]
    mut val i = 0
    (i < 4000) while {
        arr = (arr, i % 2, 5000000000 + 1) array_set
        floats = (floats, (i + 1) % 2, 2.5) array_set
        i = i + 1
    }
    ((arr, 0) array_get == 5000000001) && ((floats, 1) array_get == 2.5) then { 1 } else { 0 }
}
"#;
    assert_runs_in_default_and_small_arena(source, 1);
}

#[test]
fn arrays_stored_in_a_list_a_record_and_an_option_can_be_updated() {
    let source = r#"
record Holder { cells: Array<String, 2>, tag: String }

export fun run: () -> Int32 = {
    val in_list: Array<String, 2> = ["l" + "0", "l" + "1"]
    val in_record: Array<String, 2> = ["r" + "0", "r" + "1"]
    val in_option: Array<String, 2> = ["o" + "0", "o" + "1"]
    val arrays = [in_list]
    val holder = Holder { cells: in_record, tag: "t" + "ag" }
    val maybe = in_option Option::Some
    arrays { |xs|
        holder { |h|
            maybe match {
                Some(cells) => {
                    val from_list = (xs, 0) list_get
                    val list_updated = (from_list, 1, "L" + "!") array_set
                    val record_updated = (h.cells, 1, "R" + "!") array_set
                    val option_updated = (cells, 1, "O" + "!") array_set
                    val wrapped = [list_updated]
                    val boxed = Holder { cells: record_updated, tag: "t" + "wo" }
                    val kept = option_updated Option::Some
                    val a = ((wrapped, 0) list_get, 1) array_get
                    val b = (boxed.cells, 1) array_get
                    val c = kept match {
                        Some(x) => { (x, 1) array_get }
                        None => { "none" }
                    }
                    val old_list = ((xs, 0) list_get, 1) array_get
                    val old_record = (h.cells, 1) array_get
                    val old_option = (cells, 1) array_get
                    (a == "L!") && (b == "R!") && (c == "O!") && (old_list == "l1") && (old_record == "r1") && (old_option == "o1") then { 1 } else { 0 }
                }
                None => { 0 }
            }
        }
    }
}
"#;
    assert_runs_in_default_and_small_arena(source, 1);
}

#[test]
fn an_array_returned_after_updates_keeps_older_and_younger_elements() {
    // The result holds a pointer to an element of the older array (below the
    // function's scope) and pointers to strings built inside the function.
    let source = r#"
fun rebuild: (arr: Array<String, 3>, n: Int32) -> Array<String, 3> = {
    arr { |a|
        mut val acc: Array<String, 3> = a
        mut val i = 0
        (i < n) while {
            val garbage = ("garbage-" + "payload-") + ("padding-" + "text")
            acc = (acc, 1, "m" + (i |> display)) array_set
            i = i + 1
        }
        (acc, 2, "tail" + (n |> display)) array_set
    }
}

fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

export fun run: () -> Int32 = {
    val base: Array<String, 3> = ["k" + "0", "k" + "1", "k" + "2"]
    base { |b|
        val result = (b, 40) rebuild
        mut val j = 0
        mut val noise = 0
        (j < 300) while {
            noise = noise + (j pressure)
            j = j + 1
        }
        result { |r|
            ((r, 0) array_get == "k0") && ((r, 1) array_get == "m39") && ((r, 2) array_get == "tail40") && ((b, 1) array_get == "k1") && ((b, 2) array_get == "k2") then { 1 } else { 0 }
        }
    }
}
"#;
    assert_runs_in_default_and_small_arena(source, 1);
}

#[test]
fn updates_inside_inline_scopes_with_early_returns_keep_their_elements() {
    let source = r#"
fun pressure: (n: Int32) -> Int32 = {
    val a = [n, n, n, n, n, n, n, n]
    a |> list_count
}

fun pick: (flag: Int32) -> Array<String, 2> = {
    val base: Array<String, 2> = ["a" + "b", "c" + "d"]
    val taken = base taken@{ |b|
        val waste = [flag, flag, flag, flag]
        (flag == 0) then { return (b, 0, "e" + "f") array_set }
        (flag == 1) then { return@taken (b, 1, "g" + "h") array_set }
        (b, 0, "i" + "j") array_set
    }
    (flag == 2) then { taken } else { (taken, 1, "k" + "l") array_set }
}

fun label: (arr: Array<String, 2>) -> String = {
    arr { |a| ((a, 0) array_get) + ((a, 1) array_get) }
}

export fun run: () -> Int32 = {
    val zero = (0) pick
    val one = (1) pick
    val two = (2) pick
    val three = (3) pick
    mut val j = 0
    mut val noise = 0
    (j < 300) while {
        noise = noise + (j pressure)
        j = j + 1
    }
    (((zero label) == "efcd") && ((one label) == "abkl") && ((two label) == "ijcd") && ((three label) == "ijkl")) then { 1 } else { 0 }
}
"#;
    assert_runs_in_default_and_small_arena(source, 1);
}

// ---------------------------------------------------------------------------
// Bounds: the same traps as before
// ---------------------------------------------------------------------------

#[test]
fn an_index_that_is_not_smaller_than_the_length_traps() {
    let source = r#"
export fun at_length: () -> Int32 = {
    val readings: Array<Int32, 2> = [10, 20]
    val updated = (readings, 2, 30) array_set
    (updated, 0) array_get
}

export fun negative: () -> Int32 = {
    val readings: Array<Int32, 2> = [10, 20]
    val index = 0 - 1
    val updated = (readings, index, 30) array_set
    (updated, 0) array_get
}

export fun heap_at_length: () -> Int32 = {
    val readings: Array<String, 2> = ["a" + "b", "c" + "d"]
    val updated = (readings, 2, "e" + "f") array_set
    updated { |u| (u, 0) array_get |> string_length }
}

export fun last_index_is_fine: () -> Int32 = {
    val readings: Array<Int32, 2> = [10, 20]
    val updated = (readings, 1, 30) array_set
    (updated, 1) array_get
}
"#;
    for export in ["at_length", "negative", "heap_at_length"] {
        assert_eq!(
            run_traps(source, export),
            Some(TrapCode::UnreachableCodeReached),
            "{export} must trap"
        );
    }
    assert_eq!(run_traps(source, "last_index_is_fine"), None);
}

// ---------------------------------------------------------------------------
// A discarded result is an error
// ---------------------------------------------------------------------------

fn assert_discarded_update(source: &str) {
    match check(source) {
        Err(TypeError::DiscardedArrayUpdate) => {}
        other => panic!("expected the discarded-update error, got {other:?}\n{source}"),
    }
    let message = error_message(check(source));
    assert!(
        message.contains("`array_set` returns a new array"),
        "{message}"
    );
    assert!(
        message.contains("arr = (arr, i, v) array_set"),
        "the message must show the fix for a `mut val`: {message}"
    );
    assert!(
        message.contains("val updated = (arr, i, v) array_set"),
        "the message must show the fix for a new binding: {message}"
    );
}

#[test]
fn a_discarded_result_is_an_error_in_every_statement_position() {
    for source in [
        // A statement, without and with a trailing `;`.
        "fun main: () -> Int32 = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    (arr, 0, 5) array_set\n    0\n}\n",
        "fun main: () -> Int32 = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    (arr, 0, 5) array_set;\n    0\n}\n",
        // The last statement of a block, with a trailing `;`.
        "fun main: () -> Int32 = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    (arr, 0, 5) array_set;\n}\n",
        // An anonymous scope.
        "fun main: () -> Int32 = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    {\n        (arr, 0, 5) array_set\n        0\n    }\n    0\n}\n",
        // The value of an anonymous scope that is itself discarded.
        "fun main: () -> Int32 = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    {\n        (arr, 0, 5) array_set\n    }\n    0\n}\n",
        // A scope opened from a value.
        "fun main: () -> Int32 = {\n    val arr: Array<Int32, 2> = [1, 2]\n    arr { |a|\n        (a, 0, 5) array_set\n        0\n    }\n}\n",
        // A while loop: a statement, the last expression, and a nested block.
        "fun main: () -> Int32 = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    mut val i = 0\n    (i < 3) while {\n        (arr, 0, 5) array_set\n        i = i + 1\n    }\n    0\n}\n",
        "fun main: () -> Int32 = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    mut val i = 0\n    (i < 3) while {\n        i = i + 1\n        (arr, 0, 5) array_set\n    }\n    0\n}\n",
        // A match arm and the branches of then/else, in statement position.
        "fun main: () -> Int32 = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    3 match {\n        3 => { (arr, 0, 5) array_set }\n        _ => { (arr, 1, 5) array_set }\n    }\n    0\n}\n",
        "fun main: () -> Int32 = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    (arr, 0, 5) array_set\n    (1 > 0) then { 1 } else { 2 }\n}\n",
        "fun main: () -> Int32 = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    (1 > 0) then { (arr, 0, 5) array_set } else { (arr, 1, 5) array_set }\n    0\n}\n",
        // A block given to a verb.
        "fun main: () -> Int32 = {\n    val arr: Array<Int32, 2> = [1, 2]\n    val xs = [1, 2, 3] map { |n|\n        (arr, 0, n) array_set\n        n\n    }\n    0\n}\n",
        // A function body of unit type is a statement position too.
        "fun main: () -> () = {\n    mut val arr: Array<Int32, 2> = [1, 2]\n    (arr, 0, 5) array_set;\n}\n",
    ] {
        assert_discarded_update(source);
    }
}

#[test]
fn the_accepted_forms_of_an_update_still_compile() {
    let source = r#"
export fun run: () -> Int32 = {
    mut val arr: Array<Int32, 2> = [1, 2]
    arr = (arr, 0, 5) array_set
    val updated = (arr, 1, 6) array_set
    ((updated, 0) array_get * 10) + (updated, 1) array_get
}
"#;
    assert_eq!(run(source), 56);
}

#[test]
fn a_program_defined_array_set_is_not_the_built_in() {
    // Only the built-in returns a value that would be lost. A function that the
    // program defines under that name is an ordinary function.
    let source = r#"
fun array_set: (n: Int32) -> () = {
    ()
}
export fun run: () -> Int32 = {
    (1) array_set
    7
}
"#;
    check(source).expect("a program-defined array_set may be called as a statement");
}

// ---------------------------------------------------------------------------
// The runtime never writes into an existing array
// ---------------------------------------------------------------------------

#[test]
fn the_array_set_runtime_copies_instead_of_writing_into_its_argument() {
    let source = r#"
export fun run: () -> Int32 = {
    val a: Array<Int32, 2> = [1, 2]
    val b: Array<Int64, 2> = [1, 2]
    val c: Array<Float64, 2> = [1.5, 2.5]
    val ua = (a, 0, 3) array_set
    val ub = (b, 0, 3) array_set
    val uc = (c, 0, 3.5) array_set
    0
}
"#;
    let wat = generate_wat(source, None, WasmOptimizationLevel::None);
    for (name, store) in [
        ("array_set", "i32.store"),
        ("array_set_i64", "i64.store"),
        ("array_set_f64", "f64.store"),
    ] {
        let start = wat
            .find(&format!("(func ${name} "))
            .unwrap_or_else(|| panic!("{name} is generated"));
        let body = &wat[start..];
        let body = &body[..body.find("\n  )\n").expect("function ends")];
        assert!(body.contains("call $allocate"), "{name} allocates:\n{body}");
        assert!(body.contains("memory.copy"), "{name} copies:\n{body}");
        let stores: Vec<&str> = body
            .lines()
            .filter(|line| line.trim().ends_with("store") || line.contains(".store"))
            .collect();
        assert_eq!(stores.len(), 1, "{name} has one store:\n{body}");
        assert_eq!(stores[0].trim(), store, "{name} stores its element");
        // The store goes to the new array: the address is built from `$out`.
        let before_store = &body[..body.find(store).expect("store present")];
        let address_start = before_store.rfind("local.get $out").expect("out address");
        assert!(
            !before_store[address_start..].contains("local.get $array"),
            "{name} must store through $out, never through $array:\n{body}"
        );
    }
}
