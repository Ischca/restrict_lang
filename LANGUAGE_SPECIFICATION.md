# Restrict Language Specification v1.0

**THE DEFINITIVE SOURCE OF TRUTH FOR RESTRICT LANGUAGE SYNTAX**

This document is the **single authoritative specification** for Restrict Language. All other documentation is superseded by this specification. Any conflicts with other documentation should be resolved by referring to this document.

## Language Philosophy

Restrict means restriction. A design is fixed firmly upstream. Downstream and
leaf code then works with a restricted API, in the broad sense of everything
that code can reach. With few choices left, code can be written without
hesitation, in a way that is close to deterministic.

Affine types exist to serve this goal. In most languages a declared variable
stays referenceable for as long as its scope continues, even in later code that
no longer needs it. Restrict aims to remove that state: leaving a name usable
in later code works against the philosophy.

Scalar values are exempt by design. They are common values that exist
independently of any program, so reusing one leaves nothing program-specific
within reach. Mutable bindings, and the Copy values the language itself
provides beyond scalars (an `Option`, `Result`, or `Array` of Copy values), are
current exceptions.

New language features are judged against this philosophy: a feature should
reduce the choices open to downstream code, not add to them. The design record
for how long a name stays usable is `docs/NAME_LIFETIME_DESIGN.md`.

- **OSV (Object-Subject-Verb)**: Natural function composition: `value |> function`
- **Affine Types**: Each name can be written at one place. A name that a block receives can be written any number of times inside that block (Section 7.4). Copy values are exempt; a `mut val` whose type is not Copy moves when it is read.
- **Temporal Affine Types (TAT)**: Planned/experimental automatic resource cleanup with temporal scopes; outside the default v0.0.1 gate
- **No Side Effects**: Expression statements must be pure
- **Scope Lifetimes**: Each executing scope bounds temporary data; returned values survive in its enclosing execution, using compiler-managed arena storage

## Scope Lifetime Semantics (Post-v0.1.0 Development Implementation)

A function body, lexical block, context body, or callable invocation introduces
an execution lifetime. Lambda definition and lambda invocation are distinct:
definition saves captures; each invocation creates a fresh lifetime. Branch
blocks execute only when selected. Recursive frames, each while iteration,
and each collection callback have their own execution lifetimes.

Ordinary values passed from an outer lifetime remain in that lifetime. New
allocations whose data is needed only inside a scope are reclaimed on normal
exit. A returned value survives in the enclosing execution, recursively
including record fields, list/array elements, strings, variant payloads, and
closure environments. Updating an enclosing mutable binding likewise preserves
its new value. Updating an outer array also preserves newly stored heap-backed
elements while keeping the outer array's address. `with Arena` follows these
same rules and permits heap results.

While and fold reuse their execution storage across repetitions: obsolete
replacement state is reclaimed, while genuinely growing live data consumes
capacity. Lexical bindings and Wasm call frames remain distinct: lexical
visibility governs references, dynamic execution governs allocation cleanup.
All scopes share this logical model; a new physical fixed-capacity arena for
every `{ }` is neither required nor implemented.

The current lowering uses arena cursor checkpoints and type-directed copying
into bounded reusable scratch storage before compacting the surviving suffix.
Forwarding preserves shared substructure. Outer/static pointers are unchanged;
only typed pointer fields are relocated. Active enclosing bindings are
conservative roots until the containing scope ends; last-use reclamation is
not guaranteed. This is deterministic scope-exit compaction, not a tracing
collector running independently of scope execution.

Affine use constraints and temporal escape checks remain independent. No Rust
ownership/borrow system or ordinary-value lifetime annotations are introduced.
Component `own`/`borrow` retain their synchronous ABI meaning, independently of
source storage lifetimes. Core internal pointers remain compiler-private;
Component adapters copy results before invocation storage is reset.

Early exits follow the same rules. `return value` leaves the enclosing
function or callable body, `continue` leaves the current `while` iteration, and
`break` leaves the loop; the `?? return`, `?? break`, `?? continue` forms and an
exit inside the right operand of `&&` or `||` behave the same way. Each exit
first reclaims the scope it leaves, in the same way as a normal exit. A
`return` keeps only its value, and `continue` and `break` keep only the values
held by bindings that outlive the loop. Every scope nested inside the one being
left ends with it, so a loop that exits early on every pass still runs in
bounded storage. Normal `Result::Err` is a value, not an early exit. Postfix
`?`, async suspension, and cancellation are not implemented. An uncaught trap bypasses epilogues; discard the instance after inspecting
diagnostics. Experimental temporal blocks use the same ordinary-value storage,
but the unvalidated File/Database/Transaction destructor-stub path fails closed.
It is not evidence of implemented TAT host cleanup. B1 resources remain supported
through the checked Component ABI.

These semantics describe this development implementation, not the already
published v0.1.0 artifact or every historical first-class-scope proposal.

## Compilation and Host Model

Restrict has one code-generation family: WebAssembly. JavaScript, native
machine code, individual cloud platforms, and container runtimes are not
separate Restrict language backends. A host profile may select imports,
exports, ABI adapters, and packaging without changing Restrict source semantics.

Core language behavior must remain independent of JavaScript objects, DOM APIs,
specific cloud bindings, Docker, and individual WebAssembly runtimes. External
operations are provided by explicit host imports or capabilities. This keeps a
Restrict program portable between native WASI runtimes, component hosts,
browsers, and edge environments when those hosts provide compatible
interfaces.

The current v0.0.1 program output is a Core WebAssembly module. It imports the
WASI Preview 1 `fd_write` and `proc_exit` operations for basic program I/O, and
a zero-argument `main` receives the `_start` wrapper specified below. The
browser playground supplies equivalent behavior through a JavaScript bridge.
That generated or handwritten bridge is host glue, not a JavaScript code-
generation backend.

The ordinary v0.0.1 compiler pipeline remains `.rl -> WAT -> Core Wasm`. This
branch also implements an explicit B1 Component path. In a Warder project, a
schema-v1 or schema-v2 selection from the repository-root `warder.toml` is the
default artifact for `warder build`; `--component` asserts that selection and
`--core` explicitly requests the Core Wasm/Cage artifact. The selection is
checked and monomorphized
into `ComponentInterfaceIr`,
normalized WIT and stable ABI metadata, Canonical ABI adapters, and a validated
WebAssembly Component. Warder publishes the resulting `.component.wasm`,
`.component.wit`, and `.component.toml` files as one transactional artifact
set. `warder run` and the current publish preflight are Core-only and report
that they force the Core profile when `[component]` is present. This project
default does not change the compiler's default Core Wasm ABI, and the
repository is versioned and published as stable `0.1.0`.

External standards and third-party contracts use the complementary WIT-first
path. Rich synchronous guest imports are implemented and exercised by the
Rust-produced Component -> Restrict consumer gate. Restrict implementation of
an externally owned interface is currently implemented for the scalar slice;
rich-value implementation/export and external-WIT resources fail closed with
typed diagnostics. Warder `wrap --wit` remains a different operation: it
stores caller-supplied WIT text in a Core module cage and does not generate or
validate a Component.

A Warder-managed repository has one authored configuration file,
`warder.toml`, at its root. The current implementation describes one
publishable root package plus any direct local source packages selected by the
root `[dependencies]` table. Those local packages need `src/lib.rl`; they do
not carry leaf manifests or leaf lock files. Warder generates one
repository-root `warder.lock` for dependency resolutions that cannot be
reconstructed deterministically from the repository sources. Registry, Git,
foreign-Wasm, and transitive dependency resolution currently fail closed, so a
local-only build has no resolved package entries in that lock.
`warder.lock` is generated rather than hand-authored and is committed when it
exists.

All Warder commands accept `--project DIR`, which selects a project without
requiring the caller to change its shell working directory. `warder build
--watch` performs an initial build, then rebuilds when the root
`warder.toml`, root `.rl` sources, or `.rl` sources in a configured direct
local dependency change. Watch mode does not add transitive dependency
resolution, an incremental compiler, or a JavaScript package/bundler graph.
`warder.toml` may also set `[build] arena-bytes = N` (a multiple of four) to
configure the default arena capacity for Core and Component builds. `warder
check` validates the project without producing build artifacts, `warder clean`
removes generated build outputs, and `warder fmt [--check]` / `restrict_lang
--fmt [--check]` formats Restrict source files while preserving comments and
tokens. `warder run` executes Core Wasm / WASI Preview 1 artifacts directly via
its embedded `wasmi` WASI Preview 1 runner (forwarding CLI arguments after `--`,
environment variables, stdin, stdout/stderr, and exit codes) when external
runtimes are absent or when targeting Core Wasm. `warder build` passes
`--module-root project=<src_dir>` for parity with `warder test`.

`warder test` compiles test files under `tests/` to WASI Preview 1 Core Wasm and executes
source-public, synchronous, non-generic, zero-argument Boolean functions whose
names begin with `test_` or end with `_test`. A return value of `true` passes;
`false`, a trap, an invalid Boolean representation, a compilation error, or a
missing export fails. The optional filter matches function names. This is a
Warder convention over ordinary Restrict functions, not a separate language
declaration syntax. During test and build compilation, the reserved package namespace
`project` maps to the directory containing `package.entry`, so a default
project can import its implementation with `import project.main.{name}`.
Dependency aliases may not use `project`.

The generated `dist/*.component.toml` files are Component artifact metadata,
not additional Warder configuration. Likewise, Cage-internal `manifest.toml`
and temporary Warder build/recovery state are not project manifests. A future
multi-publish workspace graph will extend the same root `warder.toml`; it must
not introduce member or package leaf manifests. Directory placement may help
Warder discover local sources, but public package identity and Component ABI
identity remain explicit, path-independent contract data.

The compiler exposes two artifact target profiles. `wasip1` is the default and
retains the v0.0.1 program-I/O imports plus on-demand WASI Preview 1 imports for
`cli_args`, `env_get`, `stdin_read_all`, and `exit` when referenced. `wasm-core`
emits an import-free Core WebAssembly module for host-neutral workloads and
rejects `print`, `println`, `eprint`, `eprintln`, `print_int`, `print_float`,
`cli_args`, `env_get`, `stdin_read_all`, and `exit`. Both profiles use the
same Restrict source semantics.
The native CLI can encode and validate binary output directly with `--emit
wasm`; text output remains available with `--emit wat`.

Compiler output is unoptimized by default so the complete lowered module stays
available for debugging. `--release` applies the compiler's deterministic
reachability pass after WAT lowering: host-visible exports and the start entry
are roots, direct calls are followed transitively, and unused functions,
function imports, named types, globals, tables, and element segments are
removed when they cannot affect those roots. This release pass does not yet
rewrite instructions or invoke an external `wasm-opt` binary.

Compiler-managed arenas default to 4096 bytes for compatibility. A build may
select a larger multiple-of-four capacity with `--arena-bytes`; this changes
reserved linear-memory capacity, not source semantics or host ABI. Arena
exhaustion deliberately traps and must not be treated as a recoverable
source-level error. Before trapping, generated modules expose a compiler-owned
diagnostic through the `__restrict_arena_error_code`,
`__restrict_arena_error_requested_bytes`, and
`__restrict_arena_capacity_bytes` `i32` globals. Error code `0` means no arena
error, `1` means exhaustion, and `2` means allocation was attempted without an
active arena. Initializing a new arena clears the error code and requested-byte
value. A host may inspect these values after a trap to classify the failure,
but must not resume the trapped call.

`--instrument-memory` additionally exports compiler-owned peak-live-byte,
current-live-byte, allocation-count, and reset-count globals plus
`__restrict_memory_metrics_reset`. This instrumentation is for benchmarks and
diagnostic hosts; it changes generated bookkeeping and therefore must not be
used as the timed artifact in a performance comparison. Peak and live byte
counts exclude the arena header and scratch storage. `__restrict_arena_reset_count`
continues to count physical arena resets. The development backend also exports
`__restrict_scope_exit_count` for logical exits, reset by the same metrics-reset
function. Live and peak counters describe the active invocation arena, not
aggregate Component resource/boundary storage or all reentrant frames.

The version boundary is:

- **v0.1.0 / B1**: the stable synchronous Component Model implementation:
  scalar and rich values (`String`, `List`, `Array`,
  records, `Option`, `Result`, and user enums/variants), synchronous resources,
  value-capturing once-callable resources, and explicitly selected concrete
  generic function instances; generated and consumed WIT; Canonical ABI
  lift/lower adapters; validated packaging, compatibility diffing,
  composition, Rust bindings, and pinned-runtime execution;
- **v0.2.0**: async functions, `await`, structured `spawn`, futures, streams,
  cancellation, backpressure, generic async capability adapters, and
  deterministic resource cleanup across suspension; and
- later generated Web/cloud adapters and direct browser host or DOM interfaces
  if and when portable standards expose them to WebAssembly.

The normative implemented contract and its intentional limits are recorded in
`docs/V010_SYNCHRONOUS_COMPONENT_ABI.md`. B1 implementation completion on this
branch is distinct from publishing a versioned v0.1 release.

Docker, containerd, and similar systems may execute or package a WASI artifact,
but do not define a Restrict ABI. Likewise, a browser or cloud host may require
JavaScript glue today without requiring Restrict to compile source code to
JavaScript.

## 1. Lexical Elements

### 1.1 Keywords (Reserved)
```
fun val mut record context enum match then else while break continue return
temporal within where clone freeze pub import export
impl as fatal true false Some None with lifetime await spawn
form takes of
```

Some reserved words are for planned or experimental features. A word being
reserved does not imply that every related syntax form is part of the current
v0.0.1 implementation.

The v0.0.1 release exposes the deliberately small, method-only `form` /
`takes` / `of` slice specified below. Generic forms, associated types, default
methods, generic or conditional adoptions, enum adoptions, and dynamic dispatch
remain future work.

The v0.0.1 release includes compiler-provided `Option<T>` and `Result<T, E>`
sum types plus the closed, non-generic user-defined `enum` slice specified below.
Generic enums, recursive enums, and variants with more than one direct payload
remain future work.
Host-visible WebAssembly exports that would require an exported
generic/composite host ABI, including exported generic functions or direct
exported record values, remain outside default v0.0.1 until that ABI is
implemented and passes the v0.1.0 Component ABI gate.

### 1.2 Operators
```
|>      // Pipe operator (primary)
??      // Fallback operator for Option values
=       // Assignment
=>      // Match arrow
->      // Function return type arrow
+  -    // Arithmetic
*  /  % // Arithmetic
== !=   // Equality
<  <=   // Comparison
>  >=   // Comparison
&&  ||  // Logical
!       // Logical not
~       // Temporal marker
::      // Type/variant namespace separator
```

### 1.3 Delimiters
```
{ }     // Block/Record delimiters
( )     // Expression/Parameter grouping
[ ]     // List/Array literals; index access `container[index]` (Section 5.13)
, ;     // Separators
: .     // Type annotation, field access
::      // Type/variant namespace separator
@       // Labels only: `return@label` and `label@{ ... }` (Section 5.4)
```

`@` is not an operator. It appears only inside the two label forms, written
with no space on either side: `return@map`, `sized@{`. Any other `@` is a
syntax error.

### 1.4 Literals
- **Integers**: `42`, `0xFF`, `1_000_000`
- **Floats**: `3.14`, `1.5e10`, `3.14E-2`
- **Strings**: `"hello"`, with escapes `\n \r \t \\ \" \' \0 \xHH`
- **Characters**: `'a'`, `'\n'`, `'\0'`, `'\x41'`
- **Booleans**: `true`, `false`
- **Unit**: `()`

### 1.5 Comments
- **Single-line**: `// comment`
- **Multi-line**: `/* comment */` (no nesting)

### 1.6 Whitespace and Expression Boundaries

Spaces, tabs, and inline comments are ordinary horizontal whitespace. Line
breaks separate top-level/block statements by bounding direct OSV juxtaposition
and anonymous scopes:

- **Same-line direct OSV and scoped clauses**: Direct bare OSV calls
  (`"hello" println`, `(10, 20) add`, `42 Option::Some`), same-line chained
  scoped clauses (`values map { ... } filter { ... }`), and same-line anonymous
  scopes (`value { |v| ... }`) associate across horizontal whitespace on the
  same line. Inside `{ ... }`, clause and block bodies may span multiple lines
  normally.
- **Line-bounded direct OSV and bare `return`**: Bare direct OSV verbs and
  anonymous `{ ... }` scopes do not cross line breaks. A newline after a
  binding, expression, or completed block ends direct OSV juxtaposition so the
  next line starts a new statement naturally without a semicolon. Similarly, a
  bare `return` followed by a newline returns `()`.
- **Explicit multi-line continuation**: Expressions continue across line breaks
  through explicit continuation syntax: the pipe operator (`|>`), infix binary
  operators (`+`, `-`, `*`, `&&`, `||`, etc.), postfix `.field` / `.clone`, or
  control-flow keywords (`then`, `else`, `match`, `while`).
- **`|>` continues every application form**: Each same-line application
  spelling has a multi-line spelling through `|>`: a direct OSV call
  (`value |> verb`), a tuple call (`(left, right) |> verb`), a scoped verb
  clause (`value |> verb { ... }`), and an anonymous scope
  (`value |> { ... }`). See Section 5.9.
- **`??` continues like `|>`**: The fallback operator (Section 5.12) is a
  pipe-level stage, so `??` may begin a line and continue the expression on the
  previous line, in the middle of a pipeline.
- **A `[` with no space before it is an index**: `xs[0]` is index access
  (Section 5.13), while `xs [0]` is the value `xs` followed by the list literal
  `[0]`. A line break or comment before the `[` also separates it from the
  value.

```rust
// Multi-line statements do not need semicolons
val message = "ready"
message println

// Multi-line composition uses |>
val answer = 41
    |> increment

// Scoped clauses and anonymous scopes continue the same way
val total = values
    |> map { it + 1 }
    |> { (it, 0) |> fold { |sum, value| sum + value } }
```

Semicolons (`;`) remain valid and optional. They are used only when placing
multiple statements on a single line or when explicitly discarding a block's
final expression as `()`:

```rust
val a = 1; val b = 2
do_side_effect;   // block evaluates to ()
```

Idiomatic multi-line Restrict code, standard library modules, and examples are
written semicolon-free. Top-level declarations are never separated by
semicolons. See `docs/NAMING_AND_SYNTAX_DECISIONS.md` for the design record.

### 1.7 Naming Conventions

Restrict standardizes on `UpperCamelCase` for nominal types and type-level
entities, and `snake_case` for values, functions, modules, and lifetimes (see
`docs/NAMING_AND_SYNTAX_DECISIONS.md` for the full rationale, including 1:1
WIT `kebab-case` mapping and parser disambiguation):

- **`UpperCamelCase`**: `record`, `enum`, `form`, and `context` names
  (`UserProfile`, `ParseError`, `Display`), generic type parameters (`T`, `U`,
  `Item`), and qualified variant constructors (`Option::Some`, `Result::Ok`,
  `ParseError::Message`).
- **`snake_case`**: `fun` declarations, `impl` / `form` / `takes` methods,
  `val` / `mut val` bindings, function/lambda parameters, record and context
  fields, module names, source filenames (`my_module.rl`), and temporal
  lifetimes (`~file`, `~tx`).

## 2. Variable Declarations

### 2.1 Immutable Variables
```rust
val x = 42              // Immutable binding
val name = "Alice"      // Type inferred
val pi: Float64 = 3.14  // Explicit type
```

### 2.2 Mutable Variables
```rust
mut val counter = 0     // Mutable binding (mut before val)
mut val items: List<String> = []  // With type annotation
```

**CRITICAL**: The syntax is `mut val`, NOT `val mut`. This is enforced by the parser.

## 3. Function Declarations

### 3.1 Standard Function Syntax
```rust
fun name: (param: Type, ...) -> ReturnType = {
    // body
}

// Examples:
fun add: (x: Int32, y: Int32) -> Int32 = {
    x + y
}

fun greet: (name: String) = {  // Return type inferred
    "Hello, " + name
}

fun main: () = {  // No parameters
    42
}
```

Parameter binders within one function or method signature must be unique.
The same rule applies to form contracts and their `takes` implementations.

### 3.2 Generic Functions
```rust
fun identity: <T>(value: T) -> T = {
    value
}

fun map: <T, U>(list: List<T>, f: T -> U) -> List<U> = {
    // implementation
}

// `of` requires explicit form adoptions. Multiple forms use `+`.
fun render: <T of Display>(value: T) -> String = {
    value |> display
}

fun compare_rendered: <T of Display + Comparable>(left: T, right: T) -> Int32 = {
    (left, right) compare
}
```

`of` appears on a declared type parameter, not on an individual value
parameter. A concrete argument must have a matching adoption for every listed
form. Prelude adoptions may be compiler-provided; source records adopt forms
explicitly. Form bounds do not introduce subtyping or implicit structural
conformance.

### 3.3 Temporal Functions (Experimental / Outside v0.0.1 Default Gate)
```rust
fun process: <~t>(data: Data<~t>) -> Result<Data<~t>, Error> = {
    data |> validate |> transform
}
```

## 4. Types

### 4.1 Basic Types
- `Int32`, `Int64`, `Float64`
- `String`, `Char`, `Boolean`
- `()` (Unit type)

`Char` values support relational comparisons (`<`, `<=`, `>`, `>=`) in addition
to `==`/`!=`, and explicit `Char as Int32` numeric scalar casts (as well as
`char_code` and `char_from_code`).

### 4.2 Generic and Built-in Collection Types
```rust
List<T>           // Dynamic list
Array<T, N>       // Fixed-size array
Option<T>         // Maybe value
Result<T, E>      // Success or error
Range<Int32>      // v0.0.1 range values with Int32 endpoints
```

`Array<T, N>` is a fixed-length public type. The compiler may use an internal
wildcard length for built-in array operations (`array_get`, `array_set`,
`array_length`), but that internal representation is not a source-level
`Array<T, 0>` contract.

An array is an immutable value. `(array, index, value) array_set` does not
change the array it is given: it returns a new `Array<T, N>`, with the same
element type and length, that differs at `index`. An index outside the array
traps, as for `array_get`.

```rust
mut val cells: Array<Int32, 3> = [1, 2, 3]
cells = (cells, 0, 9) array_set          // replace the binding with the new array

val original: Array<Int32, 3> = [1, 2, 3]
val updated = (original, 0, 9) array_set // `original` is still [1, 2, 3]
```

Because the call has no other effect, discarding its result is an error
rather than a silent no-op: `(cells, 0, 9) array_set` written as a statement is
rejected with a message that shows the two forms above.

Range literals are intentionally concrete in v0.0.1. `Range<Int32>` adopts the
built-in `Container` behavior for `map`, `filter`, and `fold` (for example,
`[0..10] map { it * 2 }`), and also provides `range_start`, `range_end`, and
`range_to_list`. Ranges over non-Int32 endpoint types are outside the current
public support surface.

### 4.3 Temporal Types (Experimental / Outside v0.0.1 Default Gate)
```rust
File<~f>          // File with temporal scope ~f
Connection<~db>   // Database connection with scope ~db
```

### 4.4 Function Types
```rust
Int32 -> String         // Function type
(Int32, String) -> Boolean // Multi-parameter function
```

### 4.5 User-Defined Enum Types

```rust
pub enum ParseError {
    Empty
    Message(String)
}
```

An enum is a closed tagged sum. Variant tags follow declaration order starting
at zero, but tag values and payload offsets are compiler-internal details and
are not a source or host ABI.

The current slice has these constraints:

- an enum has at least one variant;
- a variant has either no payload or exactly one payload;
- multiple logical payload values must be wrapped in a record;
- enum declarations are non-generic and non-recursive;
- payload types are concrete, monomorphic, non-temporal, non-function types
  supported by the compiler's internal WebAssembly representation;
- variants are scoped under their enum name and are never injected as bare
  names;
- closed, non-generic user-defined enums may adopt method-only forms via
  `MyEnum takes FormName { ... }` (including `Display`);
- payload-free user-defined enums support `==` and `!=` value equality;
  payload-carrying enum equality, `impl`, `clone`, `freeze`, match guards, and
  first-class constructor values are outside this slice. Use `match` on
  qualified variants when comparing payload-carrying enum values.

An enum value is an ordinary value, whatever its payloads: it is not Copy, and a
name bound to one can be written at one place (Section 7.4). This holds for a
payload-free enum too. The exemption for scalars rests on their existing
independently of any program, and an enum that a program defines does not fit
that reason. To use an enum value several times, open a scope from it or match
on it; a name bound by a `match` arm is a received name.

```rust
mode {
    (it == Mode::Fast) then { 1 } else { it |> cost }
}
```

Constructing a payload variant moves an affine payload, and matching an enum
consumes the scrutinee once. Reading an enum-typed field of a record follows
the rule for any non-Copy field. `Option` and `Result` are provided by the
language and keep their own rule: they are Copy when their payloads are.

## 5. Expressions

### 5.1 Literals and Variables
```rust
42              // Integer
3.14            // Float
"hello"         // String
'x'             // Character
true            // Boolean
()              // Unit
x               // Variable reference
```

### 5.2 Function Calls

#### OSV Style (Object-Subject-Verb) - ONLY SUPPORTED SYNTAX

```rust
// ✅ CORRECT: OSV syntax (Object-Subject-Verb)
value |> function           // Single argument via pipe
value function              // Single argument via direct OSV
(arg1, arg2) function       // Multiple arguments via tuple
(arg1, arg2) |> function    // Multiple arguments via tuple, piped to the verb
() function                 // No arguments via unit

// ❌ COMPILE ERROR: Traditional function calls NOT supported
function(args)              // ERROR: Traditional syntax forbidden
function()                  // ERROR: Traditional syntax forbidden
object.method(args)         // ERROR: Traditional syntax forbidden
```

**CRITICAL RULE**: Restrict Language **exclusively** uses OSV syntax.
Ordinary value arguments always come BEFORE the function name. Traditional
parenthetical function calls `function(args)` will cause compilation errors.
The scoped verb clause in Section 5.9 is a separate OSV form: its trailing
block is a scope opened by the verb, not an ordinary value argument.
Direct OSV calls (`value function`) are line-bounded: a newline terminates a
direct OSV chain so the next line starts a new statement naturally. Use `|>`
for multi-line pipelines, and use `;` only when placing multiple statements on
one line or explicitly discarding a final block value as `()`, as specified in
Section 1.6.

**OSV Pattern Examples:**
```rust
// Data flows left-to-right naturally
("hello, " + "Restrict") |> println

// Multiple arguments use tuple syntax
(10, 20) add                    // Invalid traditional form: add(10, 20)
(1, 2, 3, 4) sum_all           // Invalid traditional form: sum_all(1, 2, 3, 4)

// Complex expressions maintain clarity
val result = user_data
    |> validate_input
    |> transform_data
    |> save_to_database
    |> generate_response

// Method-like calls still use OSV
user.profile get_name          // Invalid traditional form: user.profile.get_name()
database.connection close      // Invalid traditional form: database.connection.close()
```

### 5.3 Binary Operations
```rust
x + y           // Addition
x - y           // Subtraction
x * y           // Multiplication
x / y           // Division
x % y           // Modulo
x == y          // Equality
x != y          // Inequality
x < y           // Less than
x <= y          // Less than or equal
x > y           // Greater than
x >= y          // Greater than or equal
x && y          // Logical and
x || y          // Logical or
```

`&&` and `||` short-circuit. `a && b` evaluates `a`; when it is false, the result
is false and `b` is not evaluated, otherwise the value of `b` is the result.
`a || b` evaluates `a`; when it is true, the result is true and `b` is not
evaluated, otherwise the value of `b` is the result. Both operands must be
`Boolean`, and the result is `Boolean`. Operands are evaluated left to right.
For the affine rules, a binding used in the right operand counts as used even
when the right operand is not evaluated, so the check stays conservative.

### 5.4 Conditional Expressions, Loops, and Early Return
```rust
condition then {
    // true branch
} else {
    // false branch
}

condition while {
    // loop body; supports `break` and `continue`
}

return expr    // early return matching function return type (or bare `return` for `()`)

// Example:
age >= 18 then { "adult" } else { "minor" }
```

`break` and `continue` are valid only inside a `while` loop body. `return`
exits the enclosing function early (preserving type compatibility with the
function's return type; bare `return` followed by a newline, `}`, or `;`
returns `()` when the return type is `()`).

The enclosing function of a `return` is the nearest enclosing `fun`, `impl`
method, or lambda expression (`|x| ...`). Blocks do not stop it: `return`,
`break`, and `continue` pass through `then`/`else` branches, `match` arms,
plain blocks, and anonymous scopes opened from values (Section 5.9).

```rust
fun handle: (request: Request) -> Response = {
    val Request { path, body } = request
    val user_id = body {
        ((it |> string_length) > 4096) then {
            return Response { status: 413, body: "payload too large" }
        }
        it |> parse_user_id ?? return Response { status: 400, body: "bad request" }
    }
    Response { status: 200, body: path }
}
```

A scoped verb clause (`values map { ... }`) is different: its scope is passed
to the verb, which decides when and how often it runs. `return` inside such a
scope is defined to leave the enclosing function as well, but that is not
implemented, and until it is the compiler rejects it rather than give it
another meaning. `break` and `continue` cannot leave such a scope. To leave
only the scope, use a labelled `return`.

#### Labelled `return`

`return@label value` ends one block and makes `value` the result of that
block. No keyword is involved beyond `return`; the label names the block.

```rust
values map {
    (it < 0) then { return@map 0 }       // this element maps to 0
    (it > 100) then { return@map 100 }
    it * 2
}

val doubled = found match {
    Some(v) => {
        (v < 0) then { return@match 0 }  // the match has the value 0
        v * 2
    }
    None => { 0 }
}

val size = body sized@{
    (it |> string_is_empty) then { return@sized 0 }
    it |> string_length
}
```

Blocks that have a label:

| Block | Label |
|---|---|
| The scope of a scoped verb clause | the verb's name (`map`, `fold`, a function's name; for `object.method { ... }`, `method`) |
| A `match` arm | `match` |
| Any scope written `{ ... }` or `{ \|a, b\| ... }` | an explicit label written directly before the brace: `name@{ ... }` |

An explicit label can be given to an anonymous scope
(`value name@{ ... }`, `value |> name@{ ... }`,
`(a, b) name@{ |left, right| ... }`) and to the scope of a scoped verb clause
(`values map outer@{ ... }`), which then has both labels. An anonymous scope
has no label unless one is written. `then`/`else` branches, plain blocks, and
`while` have no label and are never the target.

Rules:

- `return`, `@`, and the label are written without spaces, and so are the
  label, `@`, and `{` of `name@{`. A label is an identifier that is not a
  keyword; `match` in `return@match` is the one exception.
- The target is the innermost enclosing block with that label. The search
  stops at the enclosing `fun`, `impl` method, or lambda expression: a label
  outside it is not visible. If no block has the label, the error lists the
  labels that are visible.
- The value's type must agree with the block's result type, in the way a
  `return` value agrees with the function's return type. Without a value,
  `return@label` gives the block the result `()`.
- `return@label value` is valid wherever `return` is, including as the right
  side of `??`. Like `return`, it does not produce a value where it is written.
- Leaving a block from inside the scope of a scoped verb clause that lies
  between the `return@label` and its target is not implemented and is rejected:
  in `values map { others filter { return@map 0 } }` the `filter` scope is
  still running when `map`'s scope would end. The same holds for a `match` arm
  targeted from inside a verb's scope.

### 5.5 Match Expressions
```rust
value match {
    pattern => { result }
    pattern => { result }
    _ => { default }
}

// Example:
x match {
    Some(v) => { v * 2 }
    None => { 0 }
}
```

The names bound by an arm's pattern are received by that arm: inside the arm
they may be used any number of times (Section 7.4). An arm can end early with
`return@match value`, which makes `value` the result of the `match`
(Section 5.4).

```rust
found match {
    Some(user) => { user.name + " <" + user.email + ">" }
    None => { "" }
}
```

### 5.6 List/Array Literals
```rust
[1, 2, 3]           // List literal
[1..10]             // Range (creates Range<Int32>)
[]                  // Empty list
```

**DEPRECATED**: `[|1, 2, 3|]` syntax is no longer supported.

### 5.7 Record Literals
```rust
Person { name: "Alice", age: 30 }
Point { x: 0, y: 0 }
```

### 5.8 Lambda Expressions
```rust
|x| x * 2           // Single parameter
|x, y| x + y        // Multiple parameters
|x: Int32| x + 1    // With type annotations
```

A lambda expression is a function value, so its parameters follow the rule for
function parameters: a parameter whose type is not Copy can be used once
(Section 7.4). To use an element several times, write the block form of
Section 5.9 instead.

```rust
(names, |name| name + " / " + name) map    // ERROR: `name` is used twice
names map { |name| name + " / " + name }   // OK: the block receives `name`
```

### 5.9 Scoped Verb Clauses

A function whose final remaining parameter is a function may open that
function's body as a trailing scope. The ordinary value arguments remain
before the verb:

```rust
val shifted = values map {
    it + 1
}

val total = (values, 0) fold { |sum, value|
    sum + value
}
```

This is a **scoped verb clause**, not a general trailing-argument rule. In the
first example, `values` is the ordinary object of `map`; `map` then opens a
scope focused on each element. The complete clause produces a value that can
become the object of the next clause:

```rust
values map {
    it + 1
} filter {
    it > 2
} |> list_count
```

Scoped verb clauses associate left-to-right. The example above applies
`filter` to the complete result of the `map` clause, then pipes the complete
filtered result to `list_count`.

The compiler elaborates scoped clauses through ordinary lambdas:

```rust
values map { it + 1 }
// elaborates as:
(values, |it| { it + 1 }) map

values map { |value| value + 1 }
// elaborates as:
(values, |value| { value + 1 }) map
```

Rules:

- An unheaded scope introduces the contextual focus binding `it` and therefore
  supplies exactly one lambda parameter.
- `it` is a contextual binding, not a globally reserved name. It exists only
  inside the implicit focus scope that introduces it.
- Explicit binders reuse the lambda parameter syntax at the start of the
  scope: `{ |value| ... }` or `{ |left, right| ... }`.
- A zero-parameter scope uses an explicit empty lambda header: `{ || ... }`.
- The clause supplies only the callable's final remaining parameter, and that
  parameter must have a function type. All earlier parameters use ordinary
  OSV object or tuple syntax.
- Nested implicit focus scopes are rejected because two active `it` bindings
  make affine use and capture intent unclear. Name at least one scope binder.
- The scope receives its binders: `it`, or the names in `{ |left, right| ... }`,
  may be used any number of times inside the scope (Section 7.4). This is the
  one point where a scope differs from the lambda expression it elaborates
  through; a lambda expression's parameters are used once.
- Scope statements, the final result expression, captures, temporal escape
  checks, and type inference follow the ordinary block and lambda rules. The
  syntax does not grant captures additional uses.
- A scoped clause may execute its body zero, one, or many times according to
  the receiving function's contract. The braces express a lexical scope, not
  a guarantee of immediate or single execution.
- For the compiler-provided containers, `Option` callbacks execute at most
  once, while `List` callbacks used by `map`, `filter`, and `fold` may execute
  many times. A scope that runs many times may read an outer immutable name: the
  name is written at one place and read on every pass (Section 7.4). The same
  holds for a `while` condition and body.
- A scope given to a verb takes the values of the outer names it reads when
  the scope is created. It may read an outer `mut val` of a scalar type
  (`Int32`, `Int64`, `Float64`, `Boolean`, `Char`); it cannot read an outer
  `mut val` of another type, and it cannot assign to an outer `mut val`. A
  `while` body is not a function value and uses loop state in `mut val`
  directly.
- A value whose type is or contains a temporal type is a resource. It cannot
  be read on every pass of a loop or of a repeated scope.

This form extends clause-level OSV rather than weakening it: a value precedes
the scope-opening verb, and the resulting complete clause precedes its next
verb. It follows the same value-then-verb-then-scope shape as `value match {
... }` and `condition then { ... }`.

#### Completed values and anonymous scopes

Application does not stop merely because its object was produced by a block,
`match`, `then`, `while`, or another completed clause. A completed value may
continue through direct OSV, a pipe, a named scoped verb, or an anonymous
scope:

```rust
positive match {
    true => { incremented }
    false => { 0 }
} print

positive match {
    true => { incremented }
    false => { 0 }
} |> print

positive match {
    true => { incremented }
    false => { 0 }
} { |value|
    value print
}
```

An anonymous scope is the nameless, exact-once counterpart of a scoped verb
clause. It is a block that receives the object under a name:

```rust
value { it * it }
// has the value of:
{
    val it = value     // except that `it` is a received name (Section 7.4)
    it * it
}

value { |number| number * number }   // the same, with `number` as the name
```

Unlike a lambda expression, the scope is not a function value. It runs in
place, so `return`, `break`, and `continue` inside it act on the enclosing
function and loop, an outer `mut val` can be assigned, and an outer `val` used
inside it is consumed as in any block.

Rules:

- The object expression is evaluated exactly once, before the scope body.
- The scope body is evaluated exactly once and its result is the result of the
  complete expression. This form is result-producing, not an implicit `tap`.
- An unheaded anonymous scope binds the object as `it`. An explicit anonymous
  scope opened from one value must declare exactly one binder. `{ || ... }` and
  `{ |left, right| ... }` are rejected with an anonymous-scope arity
  diagnostic in this position.
- A parenthesized expression is a value like any other:
  `(a + b) { it * 2 }` opens a scope from the sum.
- The scope is an ordinary lexical scope. It does not extend a temporal,
  arena, resource, or host-capability lifetime.
- The binder may shadow an outer name. The object is evaluated before the
  binder exists, so `text { |text| ... }` opens a scope from the outer `text`.
- The scope receives its binder, so the binder may be used any number of times
  inside the scope (Section 7.4). The object itself is used once, by opening
  the scope. This is how a value is read more than once:

  ```rust
  val shown = text {
      ((it |> string_length) > 80) then { "long: " + it } else { it }
  }
  ```
- Exact-once application permits the same affine captures as an ordinary
  immediate unary lambda call. The usual affine and temporal checks still
  apply inside the body.
- Application continuations associate left-to-right. For example,
  `values map { it + 1 } { |mapped| mapped print }` first completes `map`, then
  applies the anonymous scope to the mapped value.

Several values can open one scope together. The values are written as an
argument tuple, and the scope names one binder per value:

```rust
(text, pad) { |text, pad|
    ((text |> string_length) < 8) then { pad + text } else { text }
}

(text, pad)
    |> { |text, pad| pad + text + pad }
```

- It elaborates to the immediate application of a lambda with one parameter per
  value. The values are evaluated once each, left to right, before the body.
  The body is evaluated once and its result is the result of the expression.
- The number of binders must equal the number of values. `it` is not available,
  and an unheaded scope or `{ || ... }` is a syntax error reported at the `{`.
- Each binder has the type of the value in the same position. A type annotation
  on a binder must agree with it.
- Each value is used once, to open the scope. The binders are received names
  and may be used any number of times inside the scope (Section 7.4).
- The argument tuple is still not a value: it cannot be bound, indexed, or
  passed on. Opening a scope is, with supplying a verb, one of the two things
  that can follow it.

Rules that apply to every anonymous scope:

- Direct OSV and anonymous `{ ... }` continuation are line-bounded: a newline
  after a completed expression or block starts a new statement on the following
  line. Use `|>` (or infix operators, `.field` / `.clone`, and control
  keywords) to continue across lines; `;` remains optional for single-line
  multi-statement sequencing or explicit unit discard.

The braces after a completed value denote an anonymous scope. Nominal record
construction remains `UpperCamelName { fields... }`; it is parsed as a record
literal before it can be considered a continuation target.

#### Pipe continuation of scoped clauses, anonymous scopes, and argument tuples

Direct OSV, scoped verb clauses, and anonymous scopes are line-bounded
(Section 1.6). `|>` is the multi-line spelling of each of them. The piped forms
introduce no new semantics; each elaborates to exactly the same call as its
same-line spelling:

```rust
values |> map { it + 1 }
// same as: values map { it + 1 }

value |> { it * it }
// same as: value { it * it }

(values, 0) |> fold { |sum, value| sum + value }
// same as: (values, 0) fold { |sum, value| sum + value }

(left, right) |> add
// same as: (left, right) add
```

This lets a pipeline open a scope at the stage where a further argument first
becomes relevant, instead of wrapping the whole pipeline in parentheses from
its first line:

```rust
// Without a scope stage, the second argument of `fold` forces the grouping
// back to the start of the expression:
val bonus = (([0..entry_count], |i| i + 1) map, 0, |acc, x| acc + x) fold

// With a scope stage, the pipeline keeps flowing and `0` appears where it is
// needed:
val bonus = [0..entry_count]
    |> map { it + 1 }
    |> { (it, 0) |> fold { |acc, x| acc + x } }

// A scope stage is an ordinary block: it may prepare locals first, and it may
// name its object.
val report = entries
    |> { |items|
        val limit = 10
        (items, limit) |> summarize_entries
    }
```

Rules:

- The token after `|>` is always a verb or an opening `{`. A value argument
  never follows `|>` directly, so a pipe stage cannot be mistaken for a lambda
  binder list.
- `value |> verb { ... }` attaches the scope to `verb` when `{` opens on the
  same line as the verb, exactly as `value verb { ... }` does. Further scoped
  clauses may follow on that line (`values |> map { ... } filter { ... }`) or
  on later lines through further pipes.
- `value |> { ... }` is an anonymous exact-once scope and follows every rule of
  the same-line form above, including the single-binder requirement.
- An argument tuple `(a, b, ...)` with two or more elements is not a value.
  `|>` after it supplies the tuple's verb, so the call binds as tightly as
  `(a, b) verb`, and `(a, b) |> add |> double` pipes the result of `add`.
- `(a, b) |> { |left, right| ... }` opens one scope from several values, exactly
  as the same-line form `(a, b) { |left, right| ... }` does. The scope must
  name one binder per value; `(a, b) |> { it }` is a syntax error.
- A single parenthesized expression remains an ordinary value:
  `(1 + 2) |> double` is a plain pipe, and `(1 + 2) |> { it * 2 }` opens an
  anonymous scope.
- The nested implicit focus rule still applies. A scoped clause inside an
  unheaded scope stage must name its binder, or the scope stage must name its
  object: `|> { it map { |item| item + 1 } }` or
  `|> { |items| items map { it + 1 } }`.
- A `{` on the line after a pipe stage starts a new statement; it is not a
  scope for that stage.

### 5.10 User-Defined Enum Construction

A payload-free variant is a value. It is written bare, in any position that
takes a value:

```rust
val level = ParseError::Empty
val errors = [ParseError::Empty, ParseError::Empty]
ParseError::Empty |> describe
(ParseError::Empty, 3) |> describe
(level == ParseError::Empty) then { 1 } else { 0 }
Entry { error: ParseError::Empty, code: 1 }
```

`ParseError::Empty` and `() ParseError::Empty` are the same value. The form
with `()` stays valid.

A variant with a payload is a qualified direct OSV call target. It takes
exactly one value of its declared payload type:

```rust
"invalid input" |> ParseError::Message
("invalid input") ParseError::Message
```

A qualified constructor is not a first-class value (it cannot be stored or
passed as a function), so a variant with a payload must appear as the direct
target of a call or pipe. Written without its payload (`ParseError::Message`
alone) it is an error that names the payload and shows `value ParseError::Message`.
Giving a payload to a payload-free variant (`3 |> ParseError::Empty`) is an
error too. Traditional call order remains invalid:

```rust
ParseError::Message("invalid input") // ERROR: traditional call syntax
```

### 5.11 Built-in Option and Result Construction

`Option` and `Result` use the same qualified OSV constructor form as
user-defined enums. The pipe is optional, and a single direct object does not
need parentheses:

```rust
42 Option::Some
42 |> Option::Some
Option::None
42 Result::Ok
error Result::Err
error |> Result::Err
```

`Option::None` is the one payload-free built-in variant. It is written bare,
and `() Option::None` is the same value. Its type comes from the expected
`Option<T>` exactly as for the `()` form; with no expected type it is an error.
`Option::Some`, `Result::Ok`, and `Result::Err` carry a payload and cannot be
written bare.

The built-in namespaces are required in value expressions. The older
unqualified or traditional forms `Some(42)`, `None`, `Ok(42)`, and
`Err(error)` are invalid. Match patterns remain unqualified because they
decompose an already typed built-in sum value:

```rust
value match {
    Some(inner) => { inner }
    None => { 0 }
}
```

### 5.12 Fallback Operator `??`

`value ?? fallback` takes the payload of an `Option<T>` or, when the option is
empty, the fallback. The expression has type `T`:

```rust
val port = raw_port string_parse_int ?? 8080
val first = names |> list_head ?? "anonymous"
```

The rules are:

1. **Only `Option<T>`.** The left side must be an `Option<T>`. A `Result<T, E>`
   on the left is a type error. Convert it first with `result_ok`:
   `value |> result_ok ?? fallback`. Any other left type is a type error too.
2. **Short-circuit evaluation.** The fallback is evaluated only when the left
   side is `None`.
3. **Same level as the pipe.** `??` is one stage of the pipe chain and takes the
   complete expression on its left. It associates to the left together with
   `|>`:
   - `a |> f ?? 0 |> g` is `((a |> f) ?? 0) |> g`.
   - `1 + 2 |> wrap ?? 0` is `((1 + 2) |> wrap) ?? 0`.
4. **Right side.** The right side is either an expression of binary-operator
   level (arithmetic, comparison, and direct OSV calls included, but no pipe),
   or one of `return`, `return value`, `break`, and `continue`.
   `a ?? b + 1` is `a ?? (b + 1)`. A pipe in the right side needs parentheses:
   `a ?? (key |> load)`. Without them, `a ?? key |> load` pipes the result of
   `a ?? key`. A diverging right side leaves the enclosing function or loop on
   the `None` path:

   ```rust
   val name = opt_name ?? return "missing" Result::Err
   ```

5. **Chains nest to the right.** `a ?? b ?? 0` is `a ?? (b ?? 0)`, where `a`
   and `b` are `Option<T>` and `0` is a `T`. A pipe ends the right side, so
   `a ?? b |> f ?? c` is `((a ?? b) |> f) ?? c`.
6. **Line continuation.** Like `|>`, a `??` at the start of a line continues the
   expression on the previous line:

   ```rust
   val port = raw_port
   |> string_trim
   |> string_parse_int
   ?? 8080
   |> clamp_port
   ```

   Here `clamp_port` receives the parsed port or the default, because `??` and
   `|>` share one level.
7. **Affine types.** The left side is always consumed. A binding used in the
   right side is treated like a binding used in one arm of a `match`: it counts
   as used after the expression.
8. **Existing functions stay.** `option_unwrap_or` and the other `std.option`
   functions remain available and are not deprecated.

`value ?? fallback` is exactly `value match { Some(v) => { v } None =>
{ fallback } }`. The compiler expands it in the parser and adds no separate
typing or code generation rule. Type errors for `??` name the operator: a left
side that is not an `Option`, or a fallback whose type differs from the payload
type. A missing right side (`value ??` followed by nothing usable) is a syntax
error.

### 5.13 Index Access

`container[index]` reads one element of a container. It is sugar for a call of
the get function of the container's type; its meaning is exactly that of the
call:

| Container type | Expands to | Result type |
|---|---|---|
| `List<T>` | `(container, index) list_get` | `T` |
| `Array<T, N>` | `(container, index) array_get` | `T` |
| `StringMap<V>` | `(container, key) smap_get` | `Option<V>` |
| `IntMap<V>` | `(container, key) imap_get` | `Option<V>` |

```rust
val xs = [10, 20, 30]
val first = xs[0]                       // (xs, 0) list_get
val sum = xs { it[0] + it[2] }          // read twice inside a scope
val cell = grid[row][col]               // chains with other indexes
val width = shape.sides[0]              // and with `.field`
val name = people[i].name
val head = [1, 2, 3][0]                 // any expression may precede `[`
val port = ports[i + 1]                 // any expression may be inside `[ ]`

import std.map.{smap_get}
val auth = counts["auth"] ?? 0          // (counts, "auth") smap_get ?? 0
```

The rules are:

1. **Same consumption as the call.** `container[index]` consumes its container
   and its index exactly like the corresponding function call. An immutable
   `val` container is consumed by one index: after `val xs = [1, 2, 3]`, the
   expression `xs[0] + xs[1]` is an affine violation (the second use of `xs`).
   A `mut val` container can be indexed repeatedly, under the current rules
   for mutable bindings. The element type makes no difference.
2. **Out of bounds.** Index access behaves like the get function. `list_get`
   and `array_get` check the index against the length and trap
   (`unreachable`) when it is not smaller than the length. The index is
   compared as an unsigned value, so a negative `Int32` index traps as well.
   There is no compile-time bounds check, not even for a literal index. Guard
   an index with a short-circuit sentinel such as `(i < len) && (xs[i] > 0)`:
   the right operand is not evaluated when `i` is out of range. For
   `List<T>` and `Array<T, N>` there is no `Option` result: use the `StringMap`
   and `IntMap` forms when a missing entry is expected.
3. **Maps.** `StringMap<V>` and `IntMap<V>` are records of the standard library
   module `std.map`, so `m[k]` is a call of `smap_get` or `imap_get`, and that
   function must be in scope, for example through `import std.map.{smap_get}`
   or `import std.map.*`. The compiler never imports it by itself. When the
   function is not in scope, the type error says so and shows the import. The
   type is recognized by the record name `StringMap` or `IntMap`. The result
   is an `Option<V>`; take the value with `??` or `match`.
4. **Index type.** The index of a `List<T>`, `Array<T, N>`, or `IntMap<V>` is an
   `Int32`; the key of a `StringMap<V>` is a `String`. A different type is a
   type error that names the container, the expected index type, and the found
   type: ``the index of `List<Int32>` must be `Int32`, found `String` ``.
5. **Other types.** Index access on any other type, such as `String`, is a type
   error that lists the types it works on (`List<T>`, `Array<T, N>`,
   `StringMap<V>`, `IntMap<V>`). For a `String`, the error points to
   `string_byte_at`. The type of the container must be known where it is
   indexed; the compiler never picks a get function by default, so a value
   whose type is still undetermined, such as the parameter of a lambda that has
   no type context, is an error that asks for an annotation.
6. **Syntax.** A `[` is an index only when it directly follows the previous
   expression with no space, line break, or comment in between. `xs[0]` is an
   index; `xs [0]` keeps its current reading as `xs` followed by the list
   literal `[0]`. Index access is a postfix operation at the level of `.field`
   (Section 13, level 1), so it chains with `.field`, `.clone`, and further
   indexes: `grid[i][j]`, `rec.items[0]`, `xs[i].name`, `[1, 2, 3][0]`. The
   text between `[` and `]` is any expression, and the closing `]` is
   required. The formatter keeps the space before `[` exactly as written.
   A parenthesized single expression can be indexed too: `(xs)[1]`,
   `(1 make_list)[1]`, and `([4, 5, 6])[1]` index the value of the expression
   in the parentheses, and the result continues like any other index with
   `.field`, further indexes, a direct OSV verb, `|>`, and `??`:
   `(xs)[1].name`, `(grid)[0][1]`, `(xs)[1] double`, `(m)["k"] ?? 0`. An
   argument tuple is not a value, so `(a, b)[0]` is a syntax error at the `[`;
   pipe the tuple to a verb and index the result. With a space, `(xs) [1]`
   keeps its current reading: the value `(xs)` followed by the list literal
   `[1]` as a verb.
7. **Not an assignment target.** `xs[i] = value` is not part of the language.
   Values are immutable; `array_set` returns a new array with one element
   replaced (Section 4.2).
8. **Existing functions stay.** `list_get`, `array_get`, `smap_get`, and
   `imap_get` remain available and are not deprecated.
9. **The get function is resolved among functions only.** `list_get` and
   `array_get` are built-in functions; `smap_get` and `imap_get` are the
   functions of that name in the scope of the module that contains the access,
   whether imported or defined there. A local variable, parameter, lambda
   parameter, or pattern binder with the same name does not hide the get
   function and is never called in its place: with `val list_get = 5` in
   scope, `xs[1]` still reads the list. The same name used as an ordinary
   value or index expression, such as `xs[list_get]`, still refers to the
   local.

The compiler expands the syntax in the parser to a call of a reserved callee
that no program can write, and the type checker and code generator replace the
callee with the get function of the container type before treating the node as
an ordinary call. Errors for index access name the index and the container;
the reserved callee never appears in a message.

## 6. Patterns (for match expressions)

### 6.1 Basic Patterns
```rust
_               // Wildcard
x               // Variable binding
42              // Literal
true            // Boolean literal
"hello"         // String literal
```

### 6.2 Option Patterns
```rust
Some(x)         // Extract value from Some
None            // Match None
```

### 6.3 User-Defined Enum Patterns

```rust
error match {
    ParseError::Empty => { 0 }
    ParseError::Message(message) => { 1 }
}
```

Variant patterns are always qualified. A payload-free variant has no payload
pattern; a payload variant has exactly one nested pattern. Match exhaustiveness
is checked across all variants of the enum. Payload bindings obey the ordinary
affine-use rules, and an enum variant pattern is refutable, so it cannot be
used as a standalone `val` binding pattern.

### 6.4 List Patterns
```rust
[]              // Empty list
[x]             // Single element
[x, y]          // Exact elements
[head | tail]   // Head and tail (cons pattern)
```

### 6.5 Record Patterns
```rust
Person { name, age }                    // Extract all fields
Person { name: "Alice", age }          // Partial match with literal
Point { x: 0, y: 0 }                   // Exact match
```

### 6.6 Spread Destructuring Patterns

Spread destructuring allows extraction of specific fields while capturing remaining fields in a rest binding:

```rust
// Basic spread pattern
Person { name, email, ...rest }         // Extract name and email, rest gets remaining fields

// Spread with explicit field patterns
User { id: user_id, name, ...user_meta }  // Extract id as user_id, name as name, rest as user_meta

// Spread in match expressions
value match {
    User { role: "admin", ..._ } => { "Administrator access" }
    User { department: "IT", name, ..._ } => { "IT user: " + name }
    User { name, ...profile } => { (name, profile) process_user }
}

// Future/planned: nested spread patterns in backend codegen
// Shown as a planned match-arm shape, not a current v0.0.1 guarantee.
Company {
    name: company_name,
    contact: Contact { email, ...contact_info },
    ...company_details
} => {
    // Extract company name, contact email, and group remaining fields
    (company_name, email, contact_info, company_details) process_company
}

// Wildcard spread (ignore remaining fields)
Point { x, y, ..._ } => { (x, y) calculate_distance }
```

**Spread Pattern Rules:**
- Spread pattern `...rest` must be the last element in a record pattern
- Rest binding captures all unmatched fields as a new record
- Use `..._` to ignore remaining fields
- Rest binding maintains the original record type but only with remaining fields

### 6.7 Binding Scope

A name bound by a pattern is visible only inside the arm of its `match`, and it
hides any outer binding or parameter with the same name there. When the arm
ends, the outer binding is visible again with its original value and type.
Each arm, and each `match`, binds its own names, so the same name may bind
values of different types in different arms or different matches.

```rust
val side = 5
val area = shape match {
    Shape::Box(side) => { side }   // `side` is the payload here
    Shape::Dot => { 0 }
}
side + area                         // `side` is 5 again
```

## 7. Statements

### 7.1 Variable Declarations
```rust
val x = 42              // Immutable
mut val counter = 0     // Mutable
```

### 7.2 Assignments
```rust
counter = counter + 1   // Only for mutable variables
```

### 7.3 Expression Statements
```rust
42                      // Expression as statement
"hello" |> println      // Function call
x + y                   // Must be pure (no side effects)
```

Multi-line statements are naturally separated by newlines because direct OSV
juxtaposition and anonymous scopes do not cross line breaks (Section 1.6).
Semicolons (`;`) are optional and are only needed when placing multiple
statements on the same line or when explicitly discarding a block's final
expression as `()`.

### 7.4 Name Use

> A name can be written at one place. A name that a block receives can be
> written any number of times inside that block.

**Names written once.** A `val` binding (including each name bound by a
destructuring `val`), a function parameter, and a parameter of a lambda
expression (`|x| ...`) can be written at one place when the type is not Copy.
Writing it at a second place is an affine violation.

The count is of places in the source, taken along each path of execution. The
two branches of a `then`/`else`, or the arms of a `match`, are separate paths
and each may write the name once. How often a place runs is not counted: a name
written once inside a `while` condition or body, or inside a scope that a verb
runs repeatedly, is read on every pass.

```rust
fun count_prefixed: (lines: List<String>, prefix: String) -> Int32 = {
    lines filter { (it, prefix) string_starts_with } |> list_length
}

fun total_length: (text: String, times: Int32) -> Int32 = {
    mut val total = 0
    mut val i = 0
    (i < times) while {
        total = total + (text |> string_length)
        i = i + 1
    }
    total
}
```

`prefix` and `text` are each written at one place. After the loop or the
scope the name is gone, as after any other use; writing it at a second place,
inside the loop or after it, is an error and needs an opened scope.

**The meaning is a copy.** A value is used at most once. Where a name is read
several times — a scalar, a received name inside its block, a name written
inside a loop on its next pass — each read receives a copy of the value. A copy
of an immutable value allocates nothing: it refers to the same storage.

**Received names.** Two kinds of block receive names:

| Block | Names it receives |
|---|---|
| A scope written `{ ... }` or `{ |a, b| ... }`: an anonymous scope opened from one value (`value { ... }`, `value |> { ... }`) or from several (`(a, b) { |left, right| ... }`), or a scoped verb clause (`values map { ... }`, `(values, 0) fold { |sum, value| ... }`) | `it`, or the binders in the header |
| A `match` arm | the names bound by the arm's pattern |

A received name:

- may be used any number of times inside its block, including inside nested
  blocks, `then`/`else` branches, nested `match` arms, and `while` conditions
  and bodies within that block;
- is not consumed by a use, whatever its type, and reading a field of a
  received record does not consume the record;
- is immutable: it cannot be assigned;
- no longer exists when the block ends.

To use a `val` or a parameter several times, open a scope from it. The value
is used once, to open the scope, and the scope's binder is then a received
name. Several values open one scope together as
`(a, b) { |left, right| ... }` (Section 5.9):

```rust
fun describe: (text: String) -> String = {
    text {
        ((it |> string_length) > 80) then { "long: " + it } else { it }
    }
}
```

**Exempt from the rule.** A value of a Copy type may be used any number of
times through any name. The Copy types are the scalars (`Int32`, `Int64`,
`Float64`, `Boolean`, `Char`), `Unit`, and an `Option`, `Result`, or `Array`
whose contents are Copy. A program-defined enum is not Copy (Section 4.5).

**Mutable bindings.** A `mut val` whose type is Copy may be read any number of
times. A `mut val` whose type is not Copy moves when it is read: after a read
it cannot be read again until it is assigned. Assignment makes it readable
again, and its right side is evaluated first, so an accumulator is written as
usual:

```rust
mut val names: List<String> = []
mut val i = 0
(i < count) while {
    names = (names, (i) label) list_append   // read, then assign
    i = i + 1
}
names
```

- A read is any use of the name that is not a scalar fact and not the target
  of an assignment: an argument, a pipe, an index, a `match`, a comparison, a
  call of a function value held in the name, a read of a non-Copy field.
  `names.length` is not a read.
- The state follows each path. After `then`/`else` or a `match`, the name is
  moved if any path that continues past the construct moved it; a path that
  ends with `return`, `break`, `continue`, or a labelled `return` out of the
  construct does not count.
- In a `while` loop a read is checked against every pass: a body that reads
  the name without assigning it before the next pass is an error, and so is a
  condition that reads it while the body does not assign it.
- To read the value several times, open a scope from it; the scope may assign
  the result back: `seen = seen { |s| ... }`.
- A loop that checks its state and then updates it carries the state as a
  received name instead of in a `mut val`: `start until { |s| ... }`
  (`std.prelude`, Section 14.4). `(text != "aaaa") while { text = text + "a" }`
  is an error, because the condition reads `text` and the body reads it again
  before assigning it.
- A lambda expression that captures such a `mut val` reads it where the lambda
  is written.

Two names can therefore never refer to one value through `mut val`.

**Scalar facts.** A scalar fact of a value is read without using the name.
The one fact is `length`, of type `Int32`, on `String`, `List<T>`, and
`Array<T, N>`. `text.length` equals `text |> string_length` (the number of
UTF-8 bytes), `items.length` equals `items |> list_length`, and an array's
`length` is its element count.

```rust
fun describe: (text: String) -> String = {
    (text.length > 80) then { "long: " + text } else { text }
}

fun any_of: <T>(items: List<T>, pred: T -> Boolean) -> Boolean = {
    val len = items.length
    mut val i = 0
    mut val found = false
    (i < len) && (found |> not) while {
        val item = items[i]
        (item |> pred) then { found = true } else { i = i + 1 }
    }
    found
}
```

- Reading `name.length` is not a place where `name` is written, and it does
  not consume the name. It may be written any number of times.
- It is valid while the name has not yet been used on that path. After the
  name's one use the value is gone and `name.length` is an affine violation.
  A name is used when the operation that receives it runs, and an operation
  runs after all of its operands are evaluated. A fact may therefore be read
  in an operand of the same operation, wherever it is written:
  `items[items.length - 1]` and `(text, text.length) f` are valid. A nested
  operation runs first and uses its operands then: `(items |> g, items.length) f`
  is an affine violation, because `items |> g` has used `items` before
  `items.length` is read. Two direct uses in one operation, `(s, s) f`, remain
  two uses.
- The same holds through record fields: `user.name.length` consumes neither
  `user` nor its field.
- On an expression that is not a name, such as `(a + b).length`, the expression
  is evaluated once and its length is the result.
- A record with a field named `length` is unaffected, and `length` is not a
  keyword.
- A type that has no fact `length` gives a type error that names the type.

**Function values.** A function value held in a name follows the same rule: it
can be called, or passed on, at one place, and that place may be inside a loop
or a repeated scope. A scope or lambda reads outer names as described in
Section 5.9; reading a received name there does not consume it.

**Resources.** A value whose type is or contains a temporal type cannot be
read on every pass of a loop or a repeated scope: a resource cannot be copied.

The design record is `docs/NAME_LIFETIME_DESIGN.md`.

## 8. Record Types

### 8.1 Basic Records
```rust
record Person {
    name: String
    age: Int32
}

record Point<T> {
    x: T
    y: T
}
```

### 8.2 Temporal Records
```rust
record File<~t> {
    path: String
    handle: FileHandle<~t>
}

record Connection<~db> where ~tx within ~db {
    url: String
    session: Session<~tx>
}
```

### 8.3 Implementation Blocks

Implementation blocks attach type-directed functions to a record name without
introducing object-style call syntax.

```rust
record Score {
    value: Int32
}

impl Score {
    fun bump: (self: Score, amount: Int32) -> Int32 = {
        self.value + amount
    }
}

fun main: () -> Int32 = {
    val score = Score { value: 40 }
    (score, 2) bump
}
```

Rules:

- The `impl` target must be a known record declaration name.
- An impl function is still a function. Calls remain grouped OSV:
  `(receiver) method` or `(receiver, args...) method`.
- Traditional object calls such as `score.bump(2)` are invalid.
- The first parameter of an impl method must be `self: Target`, where `Target`
  is the impl block's record name.
- Impl methods may be generic, and unannotated method returns may be inferred
  when the body supplies a concrete type.
- Impl blocks do not introduce class inheritance or open-ended OOP dispatch.
  They are a scoped, type-directed function namespace that preserves Restrict's
  value-flow-first OSV model.

### 8.4 Forms, Adoptions, and Form Bounds

A `form` is an explicit, compile-time behavioral contract. The initial source
surface is intentionally method-only: forms are non-generic, every method has
a fully typed signature, and form declarations do not contain method bodies.

```rust
pub form Labelled {
    fun label: (self: Self) -> String
}

record Badge {
    text: String
}

Badge takes Labelled {
    fun label: (self: Badge) -> String = {
        self.text
    }
}

fun read_label: <T of Labelled>(value: T) -> String = {
    value |> label
}
```

Rules:

- A form method must declare `self: Self` as its first parameter and must have
  an explicit return type. `Self` is available only in the form contract.
- A `takes` declaration targets one concrete, non-generic record (or one
  concrete, closed user-defined enum). It provides
  exactly the methods required by the form using fully typed `fun`
  declarations with bodies. Missing, extra, duplicate, generic, temporal, or
  signature-incompatible methods are errors.
- `takes` declarations cannot be marked `pub`. Export the form and nominal
  record or enum instead. A `pub form` is source-module metadata and can be
  imported by other Restrict modules; it does not create a host-visible
  WebAssembly export.
- A type parameter may require one or more forms with `<T of A + B>`. The
  concrete argument must have one compiler-provided or explicit adoption for
  every bound. An ordinary `impl` method with a matching name does not satisfy
  a form.
- Calls remain OSV: `receiver |> method` for one argument and
  `(receiver, args...) method` for multiple arguments. Traditional object calls
  such as `receiver.method()` remain invalid.
- Form resolution is closed-world and static. A canonical type may adopt a
  canonical form at most once. In the initial slice, ordinary `impl` methods
  and all form adoptions for one concrete type share one selector namespace:
  the type cannot expose the same method name through two declarations. A
  generic parameter with multiple bounds that expose the same selector is
  likewise ambiguous. Compilation fails rather than choosing by priority.
- The compiler monomorphizes form-bounded generic calls and emits a direct call
  to the selected adoption. Forms do not use vtables, runtime dictionaries,
  type-tag dispatch, or dynamic dispatch.
- Form calls use ordinary affine function semantics. Passing a non-Copy value
  as `self` consumes it; compiler-provided Copy scalars remain reusable. Form
  lookup itself is type inference and must not consume or replay an expression.

The initial form slice does not include associated types, generic forms,
generic or conditional `takes`, form default bodies, negative bounds,
first-class existential form values, or selective adoption imports. Form method
compatibility is positional: parameter names may differ,
but arity and parameter and return types must match after replacing `Self` with
the target record or enum. The compiler-internal `Container.Item` /
`Container.Mapped<U>` machinery used by current collection builtins does not
make `Container` or associated-type syntax source-visible.

The compiler prelude provides this method-only form:

```rust
pub form Display {
    fun display: (self: Self) -> String
}
```

`String`, `Int32`, `Int64`, `Float64`, `Boolean`, `Char`, and `()` have
compiler-provided `Display` adoptions. A user record or closed user enum adopts
the form explicitly with a `TypeName takes Display` declaration. Its `display`
method consumes a non-Copy `self` in the same way
as any other affine call.

`display`, `print`, and `println` are compiler-reserved call targets in this
initial slice. They cannot be redeclared as source functions or ordinary method
selectors; `display` inside `RecordName takes Display` is the sole method
exception. These three polymorphic builtins must be called directly and cannot
yet be captured as first-class function values.

## 9. Context Declarations

### 9.1 Basic Context
```rust
context Database {
    connection: Connection
    timeout: Int32
}
```

### 9.2 Context-Bound Functions (Future / Planned)

Context declarations and `with Context { ... } { ... }` expressions are current
syntax. Function-level context annotations are planned and are shown here only
as future syntax.

```rust
@Database
fun query: (sql: String) -> Result<Data, Error> = {
    // Can access connection and timeout implicitly
    (connection, sql) execute
}
```

## 10. Temporal Resource Management (Experimental / Outside v0.0.1 Default Gate)

### 10.1 Temporal Scopes
```rust
temporal ~t {
    val resource = Resource<~t> { ... }
    // resource automatically cleaned up when ~t ends
}
```

### 10.2 With Expressions
```rust
with Database { connection: conn } {
    "SELECT * FROM users" |> query
}

with lifetime<~f> {
    val file = File<~f> { path: "/tmp/data" }
    file |> read
}
```

### 10.3 Temporal Constraints
```rust
where ~inner within ~outer     // inner lifetime contained in outer
```

## 11. Prototype Operations

### 11.1 Clone
```rust
val new_obj = obj.clone { field: new_value }
```

When `.clone { ... }` consumes an owned `val` base record once under affine
rules, unmentioned non-Copy fields transfer into the newly constructed record
without duplicating live references. When the base is a `mut val` that remains
live after `.clone { ... }`, unmentioned non-Copy fields cannot be implicitly
aliased and must be overridden or transferred explicitly. Chained Copy field
reads (such as `outer.inner.x` when `x` is Copy) do not consume `outer`.

### 11.2 Freeze
```rust
val frozen = obj freeze         // Make immutable
val clone_and_freeze = obj.clone { field: value } freeze
```

## 12. Import/Export

### 12.1 Imports
```rust
import release.policy.{score}
import release.policy.*
import release.policy
import std.math.{clamp, gcd}
import std.list.*
```

Imports are source-level declarations. The implementation supports dotted
module paths with named imports, wildcard imports, or whole-module imports.
String paths, source-level import aliases, and re-exports are unsupported in
this release. A build tool may bind the first dotted path segment to a
package source root; that root-configuration/compiler binding is not an `import ... as`
source alias.

The compiler embeds the bundled pure-Restrict standard library under the
reserved `std` namespace, supporting `import std.<module>.*`,
`import std.<module>.{...}`, and `import std.<module>` without requiring
filesystem access to the repository's `std/` directory:

- shipped bundled modules: `std.prelude`, `std.math`, `std.option`,
  `std.result`, `std.list`, `std.string`, `std.char`, `std.map`, `std.io`, and
  `std.lib`;
- planned capability-profile modules (`std.filesystem`, `std.http`,
  `std.database`) and unknown `std.<name>` paths are rejected with explicit
  diagnostics; and
- `--module-root std=...` and virtual `std.*` source overrides remain rejected
  so user files cannot shadow compiler-bundled standard library modules.

Within one compilation, a source declaration has one canonical identity: its
dotted module path plus its declaration name. Splitting named imports across
multiple statements, or reaching the same declaration through both direct and
transitive imports, must not create distinct nominal types or duplicate module
bodies. Duplicate exports, duplicate virtual sources that normalize to the
same module path, ambiguous configured search roots, and cyclic imports are
resolver errors. A failed resolution is not cached as a complete module and
may be retried after the missing source becomes available. When compiling a
source file, its parent directory is searched before the process working
directory fallback.

The native compiler accepts repeatable `--module-root ALIAS=DIR` bindings for
package builds. `ALIAS` must be one complete, non-keyword Restrict identifier;
`std` is reserved. A configured namespace has these mappings:

- `import ALIAS.{item}` loads `DIR/lib.rl`;
- `import ALIAS.foo.bar.{item}` loads `DIR/foo/bar.rl`;
- an unqualified import inside a mounted package is resolved inside the same
  `ALIAS` namespace;
- `ALIAS.lib` is rejected because it would give `lib.rl` two canonical module
  identities;
- a missing file under a configured namespace does not fall back to an
  application source directory.

Explicit application search roots and package source roots are canonicalized
and must be pairwise disjoint: equal, ancestor, and descendant roots are
rejected. This keeps one physical source file from acquiring both an
application identity and a package-qualified identity.

Warder uses this binding for direct local path dependencies selected centrally
from the repository-root `warder.toml`. A local source package needs only
`src/lib.rl`; its `[dependencies]` key is the source namespace. It does not
have a leaf manifest or leaf lock. The current implementation has one
publishable root package plus these direct local source packages. Registry,
Git, foreign-Wasm, transitive dependency resolution, and a multi-publish
workspace graph remain outside this buildable slice and must fail explicitly
rather than producing unresolved `warder.lock` entries.

### 12.2 Exports
```rust
pub fun public_function: () = { ... }
pub record PublicType { ... }
pub enum PublicError { Missing Invalid(String) }
pub form PublicContract { fun render: (self: Self) -> String }
pub val release_bias: Int32 = 3
```

For the v0.0.1 implementation, exported records are source-level module
metadata. Exported enums have the same source-module-only meaning.
Records, enums, and forms can be imported and used by other Restrict source modules,
but they do not emit direct host-visible WebAssembly exports. Importing an enum
imports its type namespace; callers continue to spell constructors and patterns
as `EnumName::Variant`. Importing a form makes its canonical contract available
to `of` bounds and concrete record adoptions. Exported generic functions also remain outside the
current concrete WebAssembly ABI surface.
Host-visible exported top-level bindings are limited to scalar literal
constants with `Int32`, `Int64`, `Float64`, `Boolean`, `Char`, or `()` ABI.
Composite constants such as `String`, records, lists, `Option`, and `Result`
or user-defined enums remain source-level values unless a concrete host ABI is
designed. Host-visible function parameters and results involving user-defined
enums are rejected by both the default ABI and `flat-record-v1`.

### 12.3 Experimental Flat Record Host ABI (Opt-in)

The default v0.0.1 host ABI remains the scalar-only surface described above. A
compiler invocation may explicitly select the experimental core-WebAssembly
profile `--host-abi flat-record-v1`. This opt-in does not change what an
invocation without the flag accepts, and it is not part of the published
v0.0.1 compatibility boundary.

`flat-record-v1` extends function exports with a deliberately narrow record
adapter. A record used in an exported function parameter or result is eligible
only when all of the following hold:

- the function and record are concrete and non-generic;
- the record declaration itself is source-exported with `pub record`;
- neither the function nor the record has temporal parameters or constraints;
- the record declares between 1 and 16 fields, inclusive; and
- every field is directly `Int32`, `Int64`, `Float64`, `Boolean`, or `Char`.

`()` fields, nested records, and every other composite field type are not part
of this profile. A generic declaration does not become eligible merely because
one call site could be monomorphized.

The generated host wrapper flattens parameters in function parameter order.
Each record parameter contributes its fields in source declaration order, and
each ordinary scalar parameter contributes one value. A `()` parameter keeps
the existing one-dummy-`i32` convention; a `()` result contributes no value.
The complete flattened
parameter vector must contain at most 16 core-WebAssembly value slots. `i64`
and `f64` each count as one slot, not two 32-bit words.

A record result is returned as core-WebAssembly multi-value results in source
field order. The complete flattened result vector must also contain at most 16
slots. Scalar and unit results retain their existing one-slot and zero-slot
representations.

Only the generated wrapper is exported under the source export name. The
Restrict implementation body and its internal calling convention remain
private. In particular, the wrapper must not expose an arena pointer,
`LayoutId`, record byte offset, or any other internal representation detail.
The external field order therefore remains source-defined even if the internal
record layout changes.

Unsupported signatures are rejected rather than silently falling back to an
internal pointer ABI. This initial profile does not cover `String`, `List`,
`Array`, `Option`, `Result`, range, nested-record, function, generic, temporal,
or global composite values. It does not generate WIT or a WebAssembly
Component Model interface. Source-level `pub record` declarations continue to
be module metadata and do not by themselves create a host-visible Wasm export.

A core-WebAssembly trap that escapes a `flat-record-v1` wrapper bypasses its
normal arena restoration. The host must treat that module instance as invalid
for subsequent `flat-record-v1` calls and instantiate a fresh module. A nested
same-export call that traps may be caught by the host only when the outer call
then returns normally, allowing the outer wrapper to restore its entry state.

### 12.4 B1 v0.1.0 Synchronous Component ABI

This section specifies the explicit B1 Component path implemented on this
branch. It does not change the ordinary v0.0.1 Core Wasm output: the default
ABI remains the scalar profile and `flat-record-v1` remains experimental.
B1 implementation completion is not a claim that a v0.1 package has already
been released.

The public Component interface is not the compiler's arena representation.
Interface authority follows API ownership, not import/export direction:

- for a Restrict-owned API, an explicitly selected component export is type
  checked and monomorphized into `ComponentInterfaceIr` (Component Interface
  IR), from which the compiler generates normalized WIT and Canonical ABI
  adapters. Ordinary source-level `pub` continues to mean module visibility
  and is not an implicit component export;
- for WASI, standard worlds, third-party APIs, and other externally owned
  contracts, external WIT is authoritative whether Restrict consumes/imports
  the API or implements/exports it. The toolchain generates typed Restrict
  bindings or implementation obligations and verifies the resulting component
  against that WIT; and
- normalized WIT plus stable ABI-profile metadata is the final compatibility
  authority for both ownership paths.

The implemented Restrict-owned selection surface is versioned `[component]`
metadata in the repository-root `warder.toml`, not a new language keyword. A
declaration enters the Component ABI only when both conditions hold:

1. it is source-public under the existing `pub` / `export` declaration
   surface; and
2. a schema-versioned `[component]` entry selects it explicitly.

Neither `pub` nor `export` alone publishes a Component ABI, and this explicit
selection rule does not change their current Core Wasm or source-module
behavior. Schema v1 uses this manifest shape:

```toml
[component]
schema = 1
package = "acme:checkout@0.1.0"
world = "checkout"
abi = "canonical-v1-sync"

[[component.exports]]
interface = "api"
source = "quote"
name = "quote"
```

`package` is the complete WIT package identity in
`namespace:name@semver` form. In schema v1 its name and version must equal
`[package].name` and `[package].version`; `abi` must be
`canonical-v1-sync`. `world`, `interface`, and `name` are validated WIT
identifiers. For schema v1, `source` names one source-public
function in the package root module. An absent selection exports nothing to a
Component; an unknown schema, ABI profile, or field, a private or missing
declaration, duplicate selection, or external-name collision is an error.
Cross-module selectors are not accepted until module resolution preserves a
stable canonical declaration identity independent of its internal mangled
name.

Warder parses and validates the root configuration, resolves the selection
through the compiler library, and transactionally publishes normalized WIT,
validated Component bytes, and metadata. A future language edition may
distinguish `pub` package visibility from `export` Component publication and
derive ordinary concrete exports from typed source. That source-first surface
is not implemented: today the explicit source-public plus `[component]`
double gate remains required. Any future source sugar must lower to the same
checked selection model and cannot become a second interface authority. The
detailed invariants are specified in the
[B1 Component Implementation Design](docs/B1_COMPONENT_IMPLEMENTATION_DESIGN.md).

Restrict-owned APIs do not require a second handwritten WIT declaration. That
would duplicate Restrict types, invite drift, and discard affine ownership and
capture facts plus source-span diagnostics before interface checking. External
standards and third-party contracts remain WIT-first because Restrict does not
own those interfaces.

WIT file emission alone does not describe the implemented B1 stack. The
synchronous
interoperability stack includes normalized WIT, Component Model packaging,
Canonical ABI lift/lower and cleanup, Rust language bindings, component composition,
compatibility diffing, and execution in pinned Component runtimes. The
repository proves both Rust interoperability directions through
the versioned WIT world; WIT-only output is not reported as Component support.

The v0.1.0 synchronous type mapping is:

- `Int32`, `Int64`, `Float64`, `Boolean`, `Char`, and `()` map to the
  corresponding WIT scalar or empty result;
- `String` maps to WIT `string` with validated UTF-8 conversion;
- `List<T>` maps recursively to `list<T>`;
- `Array<T, N>` maps to `list<T>` plus stable exact-length metadata and a
  generated length check at every boundary;
- records map recursively to WIT `record` in source declaration order;
- `Option<T>` and `Result<T, E>` map recursively to WIT `option` and `result`;
- payload-free user enums map to WIT `enum`, while payload-carrying user enums
  map to WIT `variant` by source case identity rather than internal tag layout;
- explicitly declared synchronous host resources map to WIT `resource`, where
  `own` transfers affine ownership, `borrow` is call-scoped, and destruction
  occurs exactly once;
- each exported closure/function-value signature maps to a generated once-
  callable resource, which owns value-only captured state and exposes a
  synchronous call operation; raw table indexes and arena pointers never cross
  the boundary. Captures containing another resource or callable fail closed;
  and
- a generic function can cross the boundary only through a finite, explicit
  set of concrete monomorphized instances with deterministic external names.
  WIT never contains an unresolved Restrict type parameter. Generic nominal
  boundary types are not part of this B1 implementation.

Manifest schema v2 implements the declaration contract for synchronous
resources, once-callable resources, and concrete generic function instances.
Warder parses and normalizes it into a manifest-neutral compiler model that is
connected to Component Interface IR, code generation, adapters, validation,
runtime execution, and transactional artifact publication. Schema v1 remains
valid and continues to reject every v2-only field.

```toml
[component]
schema = 2
package = "acme:checkout@0.1.0"
world = "checkout"
abi = "canonical-v1-sync"

[[component.exports]]
interface = "api"
source = "identity"
name = "identity-string"
type-args = { T = "String" }

[[component.resources]]
interface = "api"
source = "FileHandle"
name = "file-handle"
destructor = "close_file"
destructor-visibility = "private"
methods = [
  { source = "read_file", name = "read", receiver = "borrow" },
  { source = "finish_file", name = "finish", receiver = "own" },
]

[[component.callables]]
interface = "api"
name = "transform"
params = [{ name = "value", type = "List<String>" }]
result = "Result<String, TransformError>"
multiplicity = "once"
```

Every entry is explicit. A resource `source` must resolve to one named public
root record. Its destructor identity is explicit even when the implementation
is private; `destructor-visibility` records whether source resolution must find
a `private` or `public` declaration. Each method records an external name,
source identity, and receiver fact: `own` consumes the affine handle, while
`borrow` is valid only for the dynamic extent of one synchronous call. These
facts are stable contract input; they do not infer a resource from record shape
or method spelling. The destructor source cannot also be listed as an ordinary
resource method.

A callable declares a concrete parameter/result signature and capture-call
multiplicity. The field is mandatory and accepts the vocabulary `once` and
`many`, but the initial synchronous v0.1 contract accepts only `once`; `many`
is rejected with a typed unsupported-multiplicity diagnostic until its affine
capture semantics and adapters are implemented.

`type-args` maps declared source type-parameter names to closed Restrict type
expressions. The accepted expression grammar covers `()`, scalar types,
root-nominal types with concrete arguments, `List`, `Array<T, N>`, `Option`,
`Result`, and concrete function types. Temporal types, `Self`, wildcards,
malformed arities, symbolic array lengths, and trailing input are rejected
during manifest normalization. Nominal names are still resolved and bounds are
still checked by the compiler; parsing a name does not prove that the type
exists. Map and manifest order are non-semantic, and the specialization pass
restores declaration order before computing its stable identity.

Schema v2 remains root-only until durable `CanonicalDeclId` resolution lands.
Types not listed above, including `Range<Int32>`, do not acquire an ABI by
implication. A source byte type and direct `list<u8>` mapping are separate
follow-on design work; `Char` is not a byte substitute.

WIT alone cannot represent Restrict open generics, first-class closures,
affine capture multiplicity, or a stable `Array<T, N>` length constraint.
Explicit concrete instantiation, callable resources, ownership metadata and
drop adapters, and `list<T>` length validation are therefore normative v0.1.0
adapter rules rather than optional implementation conventions.

Lifted arguments cannot expose host-retained pointers into a Restrict arena.
Composite results must be copied or transferred to Canonical ABI-owned storage
before invocation-arena reset. Generated post-return and drop paths must cover
normal return, source `Result::Err`, host error, allocation failure, and trap.
After an uncaught component trap the instance is terminal. Synchronous callback
re-entry must preserve the outer arena and all resource/callable ownership.

The B1 conformance gate covers rich external-WIT consumer bindings, scalar
external implementation/export conformance, Canonical ABI lift/lower and
post-return or drop cleanup, component packaging/validation/composition/runtime
execution, resource-lifecycle negative tests, and breaking/non-breaking
compatibility diffs over normalized WIT plus stable ABI metadata. Rich-value
external implementation/export and external-WIT resources currently fail
closed and remain follow-on work. Repository release gates use two
independently compiled end-to-end paths:

- Rust-produced Component -> Restrict consumer; and
- Restrict-produced Component -> Rust consumer.

These paths may share only the versioned WIT package/world; they must not share
an allocator, linear memory, arena layout, runtime representation, or a bridge
that bypasses the Canonical ABI. MoonBit remains an external design precedent
and optional comparison target, not a required repository E2E toolchain.

v0.1.0 retains the current Core Wasm and WASI Preview 1 outputs. It consumes
synchronous WIT capability imports and runs its conformance world in a pinned
Component host, adapting the current basic output/exit behavior where needed.
Full WASI 0.2 command-interface coverage is a separate host-profile milestone,
not part of this ABI gate. Async functions, `future`, `stream`, cancellation,
backpressure, and ownership across suspension are excluded from v0.1.0 and
form the v0.2.0 boundary. Complete network/HTTP profiles are follow-on host
integration rather than implied core-language semantics.

## 13. Operator Precedence (Highest to Lowest)

1. Field access, index access, qualified variant names, grouped direct OSV
   calls, and scoped verb clauses: `.field`, `container[index]` (the `[` follows
   the value with no space), `.clone`, `Type::Variant`, `freeze`, `(value) f`,
   `() f`, `values map { ... }`
2. Unary: `!`, `-`
3. Multiplicative: `*`, `/`, `%`
4. Additive: `+`, `-`
5. Relational: `<`, `<=`, `>`, `>=`
6. Equality: `==`, `!=`
7. Logical AND: `&&`
8. Logical OR: `||`
9. Pipe `|>` and fallback `??` (one level, left associative together). The
   right side of `??` is a binary-operator-level expression or a diverging
   `return`, `break`, or `continue`; a directly following `??` nests to the
   right (`a ?? b ?? 0` is `a ?? (b ?? 0)`)
10. Completed-value application continuation (left associative): direct OSV,
    a following pipe, a named scoped verb, or an anonymous scope after a
    complete `match`, `then`, `while`, block, or preceding clause

Single-argument calls may use pipe form (`value |> f`) or direct OSV form
(`value f`). Parentheses are optional for a single simple direct object, as in
`42 Option::Some`. Unit and tuple objects stay grouped (`() now`, `(left,
right) max`), and compound objects should be grouped when precedence would
otherwise change their meaning (`(1 + 2) double`). Pipe starts from a complete
expression, so `1 + 2 |> double` is parsed as `(1 + 2) |> double`.
Likewise, a scoped verb clause is complete before a following pipe:
`values map { it + 1 } |> list_count` pipes the mapped collection.
A pipe stage may itself be a scoped verb clause or an anonymous scope
(`value |> verb { ... }`, `value |> { ... }`); each receives the complete
expression to the left of its `|>`. An argument tuple binds to the verb that
follows its `|>` at grouped-call precedence, as specified in Section 5.9.
An anonymous scope also receives the complete expression to its left, so
`1 + 2 { |value| value * value }` applies the scope to `1 + 2`, not only to
`2`.

## 14. Standard Library Types, Builtins, and Modules

### 14.1 Collections
- `List<T>` - Dynamic list (`list_get`; `xs[i]` is sugar for `(xs, i) list_get`, Section 5.13)
- `Array<T, N>` - Fixed-size array (`array_get`, `array_length`, and `array_set`, which returns a new array; `xs[i]` is sugar for `(xs, i) array_get`, Section 5.13)
- `Range<Int32>` - Range type from `[start..end]` with `Int32` endpoints (`map`, `filter`, `fold`, `first_some`, `range_start`, `range_end`, `range_to_list`)

### 14.2 Error Handling
- `Option<T>` - May contain `value Option::Some` or `Option::None`. Use
  `option ?? fallback` to take the payload or a default (Section 5.12)
- `Result<T, E>` - Success via `value Result::Ok` or error via `error Result::Err`

A user-defined enum may be used as the error parameter of `Result<T, E>`:

```rust
enum DecodeError {
    Empty
    Invalid(String)
}

fun fail: (message: String) -> Result<Int32, DecodeError> = {
    (message |> DecodeError::Invalid) Result::Err
}
```

Error propagation is explicit through `match` (or `std.result` / `std.option`
combinators) in the current compiler. The fallback operator `??` covers
`Option<T>` only; for a `Result<T, E>`, write `value |> result_ok ?? fallback`.
A
postfix `?` operator remains future work until the language specifies a real
early-exit operation together with affine branch merging and deterministic
cleanup of arena and temporal resources.

### 14.3 Compiler-Registered Builtins
```rust
// Display and I/O (`print*`/`eprint*` require `wasip1`; `display` works in both profiles)
println: <T of Display>(T) -> ()
print: <T of Display>(T) -> ()
display: <T of Display>(T) -> String
print_int: (Int32) -> ()
print_float: (Float64) -> ()
eprint: (String) -> ()
eprintln: (String) -> ()

// On-demand WASI Preview 1 CLI, environment, stdin, and exit (`wasip1` only)
cli_args: () -> List<String>
env_get: (String) -> Option<String>
stdin_read_all: () -> String
exit: (Int32) -> ()

// String & text primitives
string_length: (String) -> Int32
string_byte_length: (String) -> Int32
string_byte_at: (String, Int32) -> Option<Int32>
string_slice: (String, Int32, Int32) -> Option<String>
string_index_of: (String, String) -> Option<Int32>
string_contains: (String, String) -> Boolean
string_starts_with: (String, String) -> Boolean
string_ends_with: (String, String) -> Boolean
string_trim: (String) -> String
string_split: (String, String) -> List<String>
string_join: (List<String>, String) -> String
string_parse_int: (String) -> Option<Int32>
string_parse_int64: (String) -> Option<Int64>
string_parse_float: (String) -> Option<Float64>

// Math, Char, Array, Option, Range, and Prelude builtins
sqrt: (Float64) -> Float64
floor: (Float64) -> Float64
ceil: (Float64) -> Float64
round: (Float64) -> Float64
trunc: (Float64) -> Float64
char_code: (Char) -> Int32
char_from_code: (Int32) -> Option<Char>
array_length: <T>(Array<T, N>) -> Int32
range_start: (Range<Int32>) -> Int32
range_end: (Range<Int32>) -> Int32
range_to_list: (Range<Int32>) -> List<Int32>

// Traversal verbs (also usable as scoped verb clauses: `values map { ... }`)
map: <T, U>(List<T>, T -> U) -> List<U>               // and Range<Int32>
filter: <T>(List<T>, T -> Boolean) -> List<T>         // and Range<Int32>
fold: <T, A>(List<T>, A, (A, T) -> A) -> A            // and Range<Int32>
first_some: <T, U>(List<T>, T -> Option<U>) -> Option<U>   // and Range<Int32>
```

`first_some` runs its block on the elements in order and returns the first
`Some(value)` the block gives, without running the block on the remaining
elements. If no element gives `Some`, the result is `None`. It is the search
verb: a find, an "any", and a key lookup are each one `first_some`.

```rust
val long = names first_some {
    (it.length > 2) then { (it) Option::Some } else { Option::None }
}

val price = [0..keys.length] first_some { |i|
    (keys[i] == key) then { (prices[i]) Option::Some } else { Option::None }
}
```

`print` and `println` statically select the argument type's `Display` adoption.
`print_int` and `print_float` remain available as compatibility helpers;
`eprint` and `eprintln` remain String-only. No runtime type tag or dynamic
dispatch is used. Under `wasip1`, `panic` and failed `assert` write their
message to stderr (`fd=2`) before trapping, and `cli_args`, `env_get`,
`stdin_read_all`, and `exit` emit their `wasi_snapshot_preview1` imports on
demand only when called (and are rejected under `wasm-core`).

**Shadowing.** A top-level function defined by the program shadows the builtin
of the same name. Every call of that name resolves to the program's
definition, whatever the call form: `(a, b) f`, `a f`, `a |> f`, a scoped verb
clause `xs f { ... }`, a function passed as a value, and the `container[index]`
sugar, which is a call of `list_get` or `array_get` (Section 5.13). The
definition need not have the builtin's arity or types, and it may be generic.
A function imported into the program shadows in the same way.

```rust
fun max: (a: Int32, b: Int32) -> Int32 = {
    a * 10 + b
}

fun main: () -> Int32 = {
    (1, 2) max    // 12: the program's `max`, not the builtin
}
```

Shadowing is limited to the program's own scope. Code of an imported module
that calls a builtin keeps calling the builtin, even when the importing program
defines a function of that name: `import std.list.{list_sum}` still folds with
the builtin `fold` after the program defines its own `fold`. A local binding,
a parameter, or a method of the same name hides nothing and is hidden by
nothing; only the top-level function namespace is involved.

A shadowing function that is exported (`export fun max`) keeps its source name
as the host-visible export name. Names that the runtime uses internally
(`allocate`, `arena_*`, the `wasi_snapshot_preview1` import names such as
`fd_write`, and similar helpers) can be shadowed too. The following cannot:

- `display`, `print`, and `println`, which are compiler intrinsics for the
  `Display` form and are rejected as top-level function names;
- under Component output, an exported function whose name is a
  runtime function name, which is rejected with a request to rename it.

### 14.4 Bundled Standard Library Modules (`std.*`)
Programs may import bundled pure-Restrict modules via `import std.<module>.*`,
`import std.<module>.{...}`, or `import std.<module>`:
- `std.prelude`: `identity_val`, `bool_xor`, `bool_implies`, `bool_to_int`, `eq_int`, `ne_int`, `cmp_int`, `cmp_int64`, `cmp_float`, and the loop verb `until`: `initial until { |state| ... }` runs the block with the current state as a received name; `Some(next)` continues with `next`, and `None` ends the loop and returns the current state. Use it for a loop that checks its state and then updates it, where a `mut val` would have to be read twice (Section 7.4):

  ```rust
  val text = "a" until {
      (it == "aaaa") then { Option::None } else { (it + "a") Option::Some }
  }
  ```
- `std.char`: `is_ascii_digit`, `is_ascii_alpha`, `is_ascii_alphanumeric`, `is_ascii_whitespace`, `is_ascii_upper`, `is_ascii_lower`, `to_ascii_upper`, `to_ascii_lower`, `char_digit_value`
- `std.math`: `clamp`, `signum`, `is_even`, `is_odd`, `gcd`, `lcm`, `abs_i64`, `min_i64`, `max_i64`, `clamp_i64`, `signum_i64`, `clamp_f`, `lerp_f`, `approx_eq_f`
- `std.option`: `option_or`, `option_unwrap_or_else`, `option_and_then`, `option_ok_or`, `option_flatten`, `option_zip_with`
- `std.result`: `result_is_ok`, `result_is_err`, `result_unwrap_or`, `result_unwrap_or_else`, `result_map`, `result_map_err`, `result_and_then`, `result_ok`, `result_err`
- `std.list`: `IndexedInt`, `list_any`, `list_all`, `list_find`, `list_take`, `list_drop`, `list_range`, `list_sum`, `list_sum_i64`, `list_sum_f`, `list_product`, `list_enumerate_from`, `list_zip_with`
- `std.map`: `StringMap<V>` (`smap_empty`, `smap_put`, `smap_get`, `smap_contains`, `smap_remove`, `smap_keys`, `smap_values`, `smap_len`) and `IntMap<V>` (`imap_*`). `m[key]` is sugar for `(m, key) smap_get` / `(m, key) imap_get` and requires that get function to be imported (Section 5.13)
- `std.string`: `string_is_empty`, `string_non_empty`, `string_repeat`, `string_join_simple`, `string_lines`, `string_words`, `string_replace`, `string_pad_left`, `string_pad_right`, `string_to_upper_ascii`, `string_to_lower_ascii`
- `std.io`: `format_kv`, `println_kv`, `eprintln_labeled`
- `std.lib`: `std_version`

## 15. DEPRECATED AND REMOVED SYNTAX

The following syntax is **NO LONGER SUPPORTED** and will cause compilation errors:

### 15.1 Removed Keywords
- `let` (use `val` instead)
- `fn` (use `fun` instead)
- `if` (use `then/else` instead)
- `Unit` as type name (use `()`)

### 15.2 Removed Operators
- `|>>` mutable pipe operator (removed)
- Binding a variable with the pipe: `value |> name` never creates `name`. The
  token after `|>` is a verb, so a `name` that is no function, callable
  variable, or method is the error `Function name is not defined`, and a
  variable that holds a non-callable value is a non-callable verb error (the
  same errors as the direct call `value name`). Write `val name = value`.

### 15.3 Removed Syntax Patterns
- `val mut x = 5` (use `mut val x = 5`)
- `fun name = ...` (use `fun name: (...) = ...`)
- `fun name: param: Type ...` (function parameter lists require parentheses)
- `[|1, 2, 3|]` array literals (use `[1, 2, 3]`)
- `if condition { ... }` (use `condition then { ... }`)
- `while condition { ... }` (use `condition while { ... }`)
- `Some(value)` / `None` in value expressions (use qualified `Option::Some` /
  `Option::None` OSV calls; unqualified forms remain match patterns)
- `Ok(value)` / `Err(error)` in value expressions (use qualified
  `Result::Ok` / `Result::Err` OSV calls)

## 16. EXAMPLES

### 16.1 Hello World
```rust
fun main: () = {
    "Hello, Restrict Language!" |> println
}
```

### 16.2 Basic Arithmetic
```rust
fun add: (x: Int32, y: Int32) -> Int32 = {
    x + y
}

fun main: () = {
    val result = (10, 20) add
    result |> println
}
```

### 16.3 Forms and Display
```rust
record Notice {
    text: String
}

Notice takes Display {
    fun display: (self: Notice) -> String = {
        self.text
    }
}

fun main: () -> () = {
    42 |> print
    " · " |> print
    Notice { text: "records too" } |> println
}
```

### 16.4 Pattern Matching
```rust
fun describe: (x: Option<Int32>) -> String = {
    x match {
        Some(n) => { "Got number" }
        None => { "No number" }
    }
}
```

### 16.5 Comprehensive Pattern Matching Examples
```rust
// Advanced Option pattern matching
fun process_maybe: (data: Option<User>) -> String = {
    data match {
        Some(User { name, role: "admin", ..._ }) => { "Admin: " + name }
        Some(User { name, department: "IT", ..._ }) => { "IT user: " + name }
        Some(User { name, ..._ }) => { "Regular user: " + name }
        None => { "No user data" }
    }
}

// List pattern matching with spread
fun analyze_list: (numbers: List<Int32>) -> Int32 = {
    numbers match {
        [] => { 0 }
        [single] => { single }
        [first, second] => { first + second }
        [head | tail] => { head + (tail |> list_length) }
    }
}

// Complex nested pattern matching
record Address { street: String, city: String, zipcode: String }
record Person { name: String, age: Int32, address: Address, tags: List<String> }

fun categorize_person: (person: Person) -> String = {
    person match {
        // Pattern with nested record destructuring
        Person {
            age,
            address: Address { city: "Tokyo", ..._ },
            tags,
            ..._
        } => { "Tokyo resident" }

        // Pattern with list matching
        Person { name, tags: ["VIP" | _], ..._ } => { "VIP member: " + name }
        Person { name, tags: [], ..._ } => { "Untagged user: " + name }

        // Catch-all with spread
        Person { name, age, ...profile } => {
            "Regular user: " + name
        }
    }
}
```

### 16.5 User-Defined Errors

```rust
enum CheckoutError {
    InvalidSku
    PaymentDeclined(String)
}

fun classify: (error: CheckoutError) -> Int32 = {
    error match {
        CheckoutError::InvalidSku => { 1 }
        CheckoutError::PaymentDeclined(message) => { 2 }
    }
}

fun reject: (message: String) -> Result<Int32, CheckoutError> = {
    (message |> CheckoutError::PaymentDeclined) Result::Err
}
```

### 16.6 Records and Methods
```rust
record Point {
    x: Int32
    y: Int32
}

impl Point {
    fun distance: (self: Point, other: Point) -> Float64 = {
        val dx = self.x - other.x
        val dy = self.y - other.y
        ((dx * dx + dy * dy) as Float64) |> sqrt
    }
}

fun main: () -> Float64 = {
    val start = Point { x: 0, y: 0 }
    val end = Point { x: 3, y: 4 }
    (start, end) distance
}
```

### 16.7 Scoped Collection Flow

```rust
fun main: () -> Int32 = {
    val values = [1, 2, 3]
    val shifted = values map {
        it + 1
    }
    (shifted, 0) fold { |total, value|
        total + value
    }
}
```

The same flow as a single multi-line pipeline:

```rust
fun main: () -> Int32 = {
    [1, 2, 3]
        |> map { it + 1 }
        |> { (it, 0) |> fold { |total, value| total + value } }
}
```

### 16.8 Temporal Resource Management
```rust
fun process_file: (path: String) -> Result<String, Error> = {
    temporal ~file {
        val file = File<~file> { path: path }
        file |> read
        // file automatically closed when ~file scope ends
    }
}
```

## 17. MIGRATION GUIDE

If you have existing code using deprecated syntax:

### 17.1 Variable Declarations
```rust
// OLD (incorrect)
val mut x = 5
let x = 5

// NEW (correct)
mut val x = 5
val x = 5
```

### 17.2 Function Declarations
```rust
// OLD (some docs show this)
fun add = x:Int y:Int { x + y }

// NEW (correct)
fun add: (x: Int32, y: Int32) -> Int32 = { x + y }
```

### 17.3 Array Literals
```rust
// OLD (deprecated)
[|1, 2, 3|]

// NEW (correct)
[1, 2, 3]
```

### 17.4 Conditionals
```rust
// OLD (not supported)
if condition { ... } else { ... }

// NEW (correct)
condition then { ... } else { ... }
```

### 17.5 Built-in Sum Constructors

```rust
// OLD (not supported in value expressions)
Some(42)
None
Ok(42)
Err("missing")

// NEW (qualified OSV; pipe and direct forms are both valid)
42 Option::Some
42 |> Option::Some
Option::None
42 Result::Ok
"missing" Result::Err
```

---

## COMPLIANCE

This specification defines Restrict Language specification v1.0. Its document
version is independent of compiler product releases such as v0.0.1, v0.1.0,
and v0.2.0. All implementations, documentation, tutorials, and examples MUST
conform to the implemented sections of this specification and must not present
planned sections as current behavior.

**Parser Implementation**: The official parser in `src/parser.rs` is the
authority for the current implementation. Sections marked future, planned, or
experimental are intentionally outside the default v0.0.1 gate unless tests
explicitly include them.

**Documentation**: All other documentation files are superseded by this specification.

**Last Updated**: 2026-11-18
**Version**: 1.0.0
**Status**: CANONICAL SOURCE OF TRUTH
