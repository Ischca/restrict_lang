<div align="center">
  <img src="assets/logo.svg" alt="Restrict Language Logo" width="200" height="200">

  # Restrict Language

  **A functional programming language with affine types for WebAssembly**

  [![CI](https://github.com/Ischca/restrict_lang/actions/workflows/ci.yml/badge.svg)](https://github.com/Ischca/restrict_lang/actions/workflows/ci.yml)
  [![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
  [![WASM](https://img.shields.io/badge/target-WebAssembly-orange.svg)](https://webassembly.org/)
  [![Documentation](https://img.shields.io/badge/docs-mdBook-green.svg)](https://ischca.github.io/restrict_lang/docs/)

  [Website](https://ischca.github.io/restrict_lang/) · [Playground](https://ischca.github.io/restrict_lang/compiler/) · [Release surface](docs/public/en/reference/release-surface.md)
</div>

---

## 📖 Language Specification

**IMPORTANT**: The authoritative language specification is at [`LANGUAGE_SPECIFICATION.md`](LANGUAGE_SPECIFICATION.md). This document defines all syntax rules, type system behavior, and language semantics. Always refer to this document when implementing features or writing code.

A statically-typed functional programming language that compiles to WebAssembly, featuring an affine type system, pattern matching, lambda expressions with closures, and arena-based memory management.

## WebAssembly-First Execution Model

WebAssembly is Restrict's sole code-generation target. Native WASI runtimes,
browsers, cloud/edge platforms, and container runtimes are hosts for the same
Wasm backend rather than separate JavaScript or native language backends.

```text
Restrict source
    ↓
Core WebAssembly
    ↓
host profile or generated adapter
    ├── native WASI runtime
    ├── Component Model host
    ├── browser host
    └── cloud or edge host
```

The ordinary compiler uses WASI Preview 1 imports for basic program output. The
browser playground implements those imports with a small JavaScript bridge;
Restrict source still compiles only to Wasm. Stable v0.1.0 also
implements the explicit B1 synchronous Component path, including rich values,
generated and consumed WIT, Canonical ABI adapters, validated Components,
compatibility diffing, and Rust interoperability. Full WASI 0.2 and Web/cloud
adapters remain independently scoped host-profile work.

Native WASI runtimes can provide a JavaScript-free application environment.
Browsers do not currently expose the DOM directly to Wasm, so Web applications
still need a host adapter. The compiler keeps that adapter separate so a future
standard browser host interface can replace it without changing the language
backend. Docker and containerd are treated as ways to run or package WASI
artifacts, not as Restrict targets or ABIs.

See [WebAssembly Integration](docs/public/en/advanced/wasm.md) for the public
boundary and [WebAssembly Execution Strategy](docs/WASM_EXECUTION_STRATEGY.md)
for the accepted architecture direction.

### Versioned Interoperability Boundary

- **Stable Core compatibility boundary (v0.0.1)** remains the scalar-only Core
  Wasm host ABI. The opt-in `flat-record-v1` profile is experimental and does
  not generate WIT.
- **Stable v0.1.0** is the explicit synchronous
  Component boundary for `String`, `List`, `Array`, records, `Option`, `Result`,
  user enums/variants, scalar-signature affine resources, value-capturing
  once-callable resources, and explicitly named concrete generic function
  instances. Warder transactionally emits normalized WIT, validated Component
  Wasm, and semantic/content metadata.
- **Target v0.2.0 / B2** adds async functions, `await`, structured `spawn`,
  futures, streams, cancellation, backpressure, generic async Component
  capability adapters, and cleanup across suspension. Complete network/HTTP
  profiles are follow-on host integration.

The compiler's ordinary artifact path is still `.rl -> WAT -> Core Wasm`. A
Warder project with an explicit schema-v1 or schema-v2 `[component]` selection
uses that selection as its default `warder build` artifact. Warder lowers
checked `ComponentInterfaceIr` through normalized WIT, stable metadata, and
Canonical ABI adapters; `warder build` (or the explicit assertion `warder
build --component`) publishes the validated
`.component.wasm`, `.component.wit`, and `.component.toml` set transactionally.
Use `warder build --core` to request the Core Wasm/Cage artifact explicitly.
`wrap --wit` remains unverified caller-supplied text attached to a Core module
cage and is not Component generation.

Interface authority follows API ownership. WASI, standard worlds, and other
externally owned contracts are WIT-first whether Restrict consumes/imports or
implements/exports them. Explicit Restrict-owned component exports are checked
through `ComponentInterfaceIr` and generate normalized WIT; ordinary `pub`
declarations do not become host exports by accident. Rich external-WIT guest
imports and scalar external implementation/export conformance are implemented;
rich external implementations and external-WIT resources fail closed.
Normalized WIT and stable ABI metadata are the compatibility contract, but WIT output alone
is not the gate: Canonical ABI adaptation, Rust bindings,
validation, composition, and runtime execution also pass. Repository E2E covers both
Rust-produced Component -> Restrict consumer and
Restrict-produced Component -> Rust consumer. MoonBit remains a design
precedent and optional external comparison. The complete accepted scope and
release gate are in
[v0.1 Synchronous Component ABI Scope](docs/V010_SYNCHRONOUS_COMPONENT_ABI.md).

## 🚀 Quick Start

The browser playground runs without an installation at the
[Restrict playground](https://ischca.github.io/restrict_lang/compiler/).

### From Source

```bash
git clone https://github.com/Ischca/restrict_lang
cd restrict_lang

# Build the compiler
mise exec -- cargo build --release

# Compile your first program
echo 'fun main: () -> Int32 = { 42 }' > hello.rl
./target/release/restrict_lang --emit wasm hello.rl

# Run the generated WebAssembly
wasmtime hello.wasm
```

For import-free compute modules, select the host-neutral benchmark target:

```bash
./target/release/restrict_lang --target wasm-core --emit wasm compute.rl
./target/release/restrict_lang --target wasm-core --emit wasm --release compute.rl
./target/release/restrict_lang --target wasm-core --emit wasm --release \
  --instrument-memory compute.rl
```

`wasm-core` rejects host I/O (`print`, `println`, `eprint`, `eprintln`,
`print_int`, `print_float`, `cli_args`, `env_get`, `stdin_read_all`, and
`exit`). The default `wasip1` profile supports console I/O and on-demand WASI
Preview 1 CLI arguments, environment lookup, stdin reading, and exit codes.
`--release` removes unreachable generated code; the default artifact remains
unoptimized for compiler debugging. `--instrument-memory` exports arena peak,
allocation, live-byte, and reset metrics for diagnostics; benchmark timing
should continue to use the ordinary release artifact.

For formatting and Warder projects:
- `restrict_lang --fmt [--check] <file.rl>` and `warder fmt [--check]` format
  Restrict sources while preserving comments;
- `warder check` validates a project without emitting artifacts, and
  `warder clean` removes generated build outputs;
- `warder run` executes Core Wasm / WASI Preview 1 artifacts in-process via
  its embedded `wasmi` runner (forwarding CLI args after `--`, env, and stdin);
- `warder build` supports `project.*` module resolution and optional
  `[build] arena-bytes` in `warder.toml`.

## ✨ Features

- **🔒 Affine Type System**: Variables can be used at most once, preventing accidental resource duplication
- **🧠 Arena Memory Management**: No garbage collection, deterministic memory usage with arena allocation
- **🎯 Pattern Matching**: Exhaustive pattern matching with type safety for closed user enums, Option, Result, List, and Record types
- **🌟 Lambda Expressions**: First-class functions with closure capture and bidirectional type inference
- **🧭 Scoped Verb Clauses**: Higher-order verbs open typed focus scopes such as `values map { it + 1 }`
- **⚡ WebAssembly Target**: Compiles to efficient WebAssembly with WASI support for the current concrete ABI surface
- **📝 OSV Syntax**: Object-Subject-Verb syntax for natural function composition (traditional function calls not supported)
- **🧩 Forms**: Explicit `form` / `takes` contracts with static, monomorphized dispatch
- **💬 Comments**: Full support for single-line (`//`) and multi-line (`/* */`) comments
- **🎪 Spread Destructuring**: Extract multiple record fields with rest patterns `{ field1, field2, ...rest }`
- **⏰ Temporal Affine Types**: Experimental and excluded from the default v0.0.1 gate

## Release Design Boundaries

The v0.0.1 release includes a deliberately small user-defined enum and static
form surface while retaining the ABI boundaries below.

- Closed, non-generic, non-recursive user-defined `enum` declarations are
  supported. Variants have zero or one payload, constructors use qualified
  `Type::Variant` names in OSV order, patterns use the same qualified names,
  and matches must be exhaustive. Concrete closed enums may adopt forms via
  `MyEnum takes Form { ... }` (including `Display`), and payload-free enums
  are Copy and support `==` / `!=`. `pub enum` is source-module metadata only:
  user enums have no host WebAssembly ABI.
- The compiler supports non-generic, method-only `form` contracts, concrete
  record and closed-enum `takes` declarations, and `<T of A + B>` generic
  bounds. Dispatch is static and monomorphized. Associated types, generic or
  conditional adoptions, defaults, and dynamic dispatch remain future work. The
  current `Container` behavior used by `map`, `filter`, and `fold` (for `List`,
  `Option`, and `Range<Int32>`) remains compiler-internal.
- Ordinary Core exports of generic functions still have no stable ABI and are
  rejected by v0.0.1 release-surface validation before `--check` success or
  code generation. The explicit B1 Component path may publish a generic
  function only through a concrete instance explicitly selected in the root
  `warder.toml`. Exported
  records remain source-level metadata unless explicitly lowered as a
  Component value or resource.
- Exported top-level constants are host-visible only when their literal value
  has a scalar ABI: `Int32`, `Int64`, `Float64`, `Boolean`, `Char`, or `()`.
  Composite global exports are rejected until that ABI is designed.
- Generic functions, records, `Option`, and `Result` remain supported inside
  Restrict programs. Records may cross source-module boundaries; generic
  functions may not cross the unresolved host export ABI boundary.
- `Result<T, CustomError>` works with a closed user enum as its error type, but
  ergonomic `?` propagation syntax is not implemented yet.

## 📖 Language Overview

### Hello World

```restrict
// hello.rl
fun main: () -> () = {
    "Hello, Restrict Language!" println
}
```

### Basic Arithmetic

```restrict
// arithmetic.rl
fun add: (x: Int32, y: Int32) -> Int32 = {
    x + y
}

fun main: () -> Int32 = {
    val result = (10, 20) add
    "Result: " println
    result println
    result
}
```

### Variables and Affine Types

```restrict
// Copyable primitives can be read more than once
val score: Int32 = 42
val doubled = score + score

// Heap-backed values move when used
val message = "hello"
val next = message

// Mutable bindings can be reassigned
mut val counter = 0
counter = counter + 1
counter = counter + 1
```

### Functions and OSV Syntax

Restrict Language **exclusively uses OSV (Object-Subject-Verb) syntax**. Function-first call syntax is **not supported**.

```restrict
// Function definition
fun add: (x: Int32, y: Int32) -> Int32 = { x + y }

fun double: (value: Int32) -> Int32 = { value * 2 }

fun say_hello: () -> String = { "hello" }

// OSV function calls (ONLY supported syntax)
val result = (5, 10) add      // Multiple arguments: (args) function
val doubled = 21 |> double    // Single argument: value |> function
val direct = 21 double        // Single argument: value function
val greeting = () say_hello   // No arguments: () function

// Pattern: Arguments come BEFORE the function name
val product = (2, 3) multiply             // Direct OSV with multiple args
val message = "Hello, " + "Restrict"      // Current string composition

// Function composition flows naturally left-to-right
val process_data = data
    |> validate
    |> transform
    |> save_to_database
```

Direct OSV calls (`value function`) are line-bounded: they attach on the same
line, so multi-line Restrict code is semicolon-free by default:

```restrict
val message = "ready"
message println
```

Multi-line pipelines continue explicitly with `|>` (or infix operators,
`.field` / `.clone`, and `then` / `else` / `match` / `while`). Semicolons (`;`)
remain optional and are used only for placing multiple statements on one line
(`val a = 1; a println`) or explicitly discarding a block's final expression as
`()`.

Scoped verb clauses keep higher-order transformations concise without extra
bindings:

```restrict
values map { |value|
    value + 1
}
```

Restrict also standardizes on **`UpperCamelCase`** for types, constructors,
forms, and contexts (`Option::Some`, `UserProfile`), and **`snake_case`** for
functions, methods, variables, fields, modules, and lifetimes (`parse_int`,
`user_id`). See [Naming and Syntax Decisions](docs/NAMING_AND_SYNTAX_DECISIONS.md).

### Lambda Expressions and Closures

```restrict
fun apply_int: (f: Int32 -> Int32, value: Int32) -> Int32 = {
    value |> f
}

fun main: () -> Int32 = {
    (|x| x * 2, 21) apply_int
}
```

### Scoped Verb Clauses

A higher-order verb can open its final function parameter as a lexical scope.
The complete clause becomes the object of the next verb, preserving
left-to-right clause-level OSV flow.

```restrict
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

An unheaded unary scope receives the contextual `it` binding. Use an explicit
lambda-style header such as `{ |value| ... }` when naming the focus or handling
multiple parameters.

A completed value can keep flowing through direct OSV, a pipe, or an
anonymous exact-once scope. This applies equally to values produced by
`match`, `then`, blocks, and earlier scoped clauses:

```restrict
positive match {
    true => { 6 }
    false => { 2 }
} { |value|
    value * value
}
```

The anonymous form is an immediate unary lambda application: it evaluates the
left value once, evaluates the body once, and returns the body result. Direct
OSV and anonymous scopes are line-bounded, so a following line starts a new
statement naturally without `;` (use `|>` to continue across lines). By
contrast, `List` callbacks may run many times, so their inline scopes may
capture only immutable Copy values; `Option` callbacks run at most once.

### Pattern Matching

```restrict
record Point { x: Int32, y: Int32 }

fun score_option: (maybe_value: Option<Int32>) -> Int32 = {
    maybe_value match {
        Some(value) => { value * 2 }
        None => { 0 }
    }
}

fun score_list: (numbers: List<Int32>) -> Int32 = {
    numbers match {
        [] => { 0 }
        [head | tail] => { head }
        [a, b] => { a + b }
        _ => { 1 }
    }
}

fun score_point: (point: Point) -> Int32 = {
    point match {
        Point { x: 0, y: 0 } => { 0 }
        Point { x, y } => { x + y }
        _ => { 1 }
    }
}
```

### Spread Destructuring

Spread destructuring allows you to extract specific fields from records while capturing the rest:

```restrict
record User {
    name: String,
    email: String,
    age: Int32,
    department: String,
    role: String
}

fun display_user: (user: User) -> String = {
    user match {
        User { name, role: "Manager", ..._ } => { name + " is a manager" }
        User { name, department: "Engineering", ..._ } => { name + " is an engineer" }
        User { name, ..._ } => { name + " works here" }
    }
}

// Practical example: User profile updates
record UserUpdates {
    name: Option<String>,
    email: Option<String>
}

fun choose_string: (candidate: Option<String>, fallback: String) -> String = {
    candidate match {
        Some(value) => { value }
        None => { fallback }
    }
}

fun update_profile: (updates: UserUpdates) -> User = {
    val current_user = () get_current_user
    val User { name: new_name, email: new_email } = updates
    val User { name, email, age, department, role } = current_user

    User {
        name: (new_name, name) choose_string,
        email: (new_email, email) choose_string,
        age: age,
        department: department,
        role: role
    }
}
```

### Records and Methods

```restrict
// Record definition
record Person {
    name: String,
    age: Int32,
    email: String
}

// Impl functions are type-directed, but calls remain OSV.
impl Person {
    fun is_adult: (self: Person) -> Boolean = {
        self.age >= 18
    }
}

fun greet: (self: Person) -> String = {
    "Hello, " + self.name + "!"
}

// Usage
val alice = Person { name: "Alice", age: 30, email: "alice@example.com" }
val greeting = alice |> greet
val bob = Person { name: "Bob", age: 17, email: "bob@example.com" }
val adult = (bob) is_adult
```

### Forms and Display

Forms describe behavior without runtime vtables. A record adopts a form
explicitly, and generic functions state the required forms with `of`.

```restrict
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
    value label
}
```

The compiler provides `Display` for `String`, all scalar types, and `()`. User
records opt in explicitly. `print` and `println` accept any value that takes
`Display` and are called directly in OSV position; they are not first-class
function values in this initial slice. `print_int` and `print_float` remain
available for compatibility.

```restrict
record Notice {
    text: String
}

Notice takes Display {
    fun display: (self: Notice) -> String = {
        self.text
    }
}

fun main: () -> () = {
    42 print
    " · " print
    Notice { text: "records too" } println
}
```

Passing a non-Copy record or payload enum as `self` consumes it under the
ordinary affine rules. Forms with associated types, generic or conditional
`takes`, default methods, and dynamic dispatch are not in this initial slice.

### Scope Lifetime Management (Development)

Each executing function, block, and callable body bounds its temporary data.
Returned values survive in the enclosing execution, including nested records,
collections, strings, and closure captures. Ordinary scopes use this rule
without explicit arena blocks or lifetime annotations.

```restrict
fun make_message: () -> String = {
    val temporary = [1, 2, 3]
    temporary |> list_count
    "scope" + " result"
}

fun main: () -> Boolean = {
    val message = () make_message
    message == "scope result"
}
```

While iterations and fold reductions reclaim obsolete replacement state, and
`return`, `break`, and `continue` reclaim the scope they leave before they branch.
The compiler shares arena storage and compacts surviving data at scope exit;
it does not allocate a fixed arena for every pair of braces. Affine use remains
a separate constraint. This introduces no Rust ownership or borrowing system.

This is the post-v0.1.0 development implementation, not a claim about the
published binary. Trap unwinding, async cleanup, and experimental TAT destructor
stubs remain outside its guarantees. See [scope lifetimes](docs/public/en/guide/ownership.md)
and the [implementation and validation record](docs/SCOPE_LIFETIME_IMPLEMENTATION.md).

### Temporal Affine Types (TAT)

Temporal Affine Types are part of the long-term Restrict design, but they are
outside the default v0.0.1 quality gate. TAT-specific tests are available behind
the `tat` Cargo feature while the core language release focuses on OSV syntax,
affine checking, type inference, pattern matching, and WebAssembly codegen.

## 📚 Documentation

- **[Quick Start](docs/public/en/getting-started/quick-start.md)** - Build and run a first v0.0.1 project
- **[Language Guide](docs/public/en/guide/README.md)** - Current release-facing syntax and design rules
- **[Naming and Syntax Decisions](docs/NAMING_AND_SYNTAX_DECISIONS.md)** - Official `UpperCamelCase` / `snake_case` rules and semicolon-free OSV design
- **[Release Surface](docs/public/en/reference/release-surface.md)** - Current v0.0.1 language and host ABI boundaries
- **[v0.1 Component ABI Scope](docs/V010_SYNCHRONOUS_COMPONENT_ABI.md)** - Implemented B1 boundary, intentional limits, and v0.2 async split
- **[Examples](examples/)** - Sample programs and use cases
- **[Next.js Component demo](demos/next-component/)** - Server-rendered React and a form calling Restrict pricing rules through the synchronous Component ABI

## 🏗️ Implementation Status

### ✅ Completed Features

- [x] Lexer with comment support
- [x] Parser with OSV syntax (traditional function calls not supported)
- [x] Type system with affine types
- [x] Lambda expressions with closures
- [x] Pattern matching (user enum, Option, Result, List, Record)
- [x] Spread destructuring with `...rest` syntax
- [x] WebAssembly code generation
- [x] Arena memory management
- [x] Bidirectional type inference
- [x] Function tables for indirect calls
- [x] Higher-order functions (`map`, `filter`, `fold`) with typed function values
- [x] Generics and parametric polymorphism inside Restrict programs
- [x] Result types with expected-type inference
- [x] Closed user-defined enums with qualified constructors and exhaustive matching
- [x] Type-directed `impl` method dispatch through grouped OSV calls
- [x] Method-only forms, concrete record and closed-enum adoptions, `of` bounds, and static form dispatch
- [x] Payload-free user enum `==` / `!=` equality and Copy semantics
- [x] Display-polymorphic `print` and `println`, plus on-demand `wasip1` `cli_args`, `env_get`, `stdin_read_all`, `exit`, and stderr `panic`/`assert` diagnostics
- [x] Bundled standard library (`import std.{prelude,math,option,result,list,string,char,map,io,lib}`) and practical String, Math, Char, Array, and Range builtins
- [x] Loop `break`/`continue`, early `return`, `Range<Int32>` `map`/`filter`/`fold`, `\0`/`\xHH` escapes, `Char` relational ops and `Char as Int32`
- [x] Consumed-`val` `.clone { ... }` affine field transfer and chained Copy field reads
- [x] Token- and comment-preserving formatter (`restrict_lang --fmt`, `warder fmt`) and Warder DX (`warder check`, `warder clean`, embedded `wasmi` `warder run`, `project.*`, `build.arena-bytes`)
- [x] Source import resolution through the CLI
- [x] Direct local Warder source packages selected from the root
  `warder.toml`, with no leaf manifests
- [x] Affine checking across complex expressions, OSV calls, field access, and branching
- [x] Conditional expressions with chained/nested runtime coverage
- [x] Recursive functions with direct and mutual runtime coverage
- [x] Explicit B1 Component path with checked CIR, normalized WIT, Canonical
  ABI adapters, validation, compatibility diffing, and Warder publication
- [x] Component values for String/List/Array/Record/Option/Result/enum/variant
- [x] Schema-v2 resources, value-only capture once-callables, and explicit
  generic function instances
- [x] Rust-produced Component -> Restrict consumer and Restrict-produced
  Component -> Rust consumer E2E through WIT only

### 🚧 In Progress

- [ ] Temporal Affine Types (TAT) outside the default v0.0.1 gate
- [ ] Generic, recursive, and host-ABI user enum support beyond the current closed enum slice
- [ ] Registry, Git, foreign-WASM, and transitive Warder dependency resolution
- [ ] Source-level import aliases, re-exports, and capability-profile `std.{filesystem,http,database}` modules
- [ ] Core-Wasm ABI for exported generic functions and host-visible record values
- [ ] Rich external-WIT implementation/export, external-WIT resources, rich
  resource signatures, `many` callables, and generic nominal Component types
- [ ] Associated types, generic/conditional form adoptions, and default form methods

### 📋 Planned Features

- [ ] String interpolation
- [ ] v0.2.0 async/await/spawn, future/stream, cancellation, and backpressure
- [ ] Ergonomic error propagation syntax
- [ ] Generated Web and cloud host adapters
- [ ] SIMD operations
- [ ] WebGPU host integration

### ⚠️ Current Boundaries

- Pattern guards and tuple patterns are future/design gaps; v0.0.1 covers
  Option, Result, List, Record, nested, and spread record patterns
- Source-file imports, bundled pure-Restrict `std.*` modules, and
  root-configuration-bound namespaces for direct local Warder source packages
  are implemented. A managed repository has one `warder.toml` and one generated
  `warder.lock`; local packages need only `src/lib.rl`. Commit `warder.lock`
  when it is generated; do not hand-edit it. Source `import ... as`,
  re-exports, capability-profile `std.{filesystem,http,database}` modules,
  non-local/transitive resolution, and a multi-publish workspace graph remain
  future work
- String interpolation is not part of the v0.0.1 syntax; use concatenation today
- Closed user-defined enums are supported after v0.0.1, including concrete
  `takes` adoptions, payload-free `==`/`!=`, and use as the error type in
  `Result<T, CustomError>`. Generic and recursive user enums, direct host enum
  ABI, and `?` propagation syntax remain future work
- Source forms are intentionally narrow: non-generic method contracts and
  concrete non-generic record or closed-enum adoptions only. `takes` is not
  independently public, and associated types, generic/conditional adoptions,
  defaults, and dynamic dispatch remain future work
- Ordinary Core exports of generic functions remain unsupported; explicit B1
  Component exports require finite concrete function instances. Generic
  nominal Component types and direct Core record exports remain unsupported
- TAT examples and tests are experimental and run outside the default test gate
- Some older examples are design sketches and may use syntax that is not in the v0.0.1 gate
- Mutable variables use `mut val`

## 🔧 Architecture

```
Source Code (.rl)
    ↓
Lexer → Tokens
    ↓
Parser → AST
    ↓
Type Checker → Typed AST
    ↓
Code Generator → WebAssembly (.wat)
    ↓
Host Profile / Generated Adapter
    ↓
WebAssembly Runtime (WASI, Component host, browser, edge, etc.)
```

### Type System

- **Affine Types**: Each variable can be used at most once
- **Arena Allocation**: Memory management without garbage collection
- **Static Type Checking**: Catch errors at compile time
- **Type Inference**: Bidirectional type checking for lambdas

### WebAssembly Backend

- WebAssembly is the sole language backend
- The native compiler emits WAT; Warder also packages binary Wasm
- Current program output uses WASI Preview 1 for basic I/O operations
- Browser and cloud integration belongs in generated host adapters
- The explicit B1 path emits WIT, validated Components, and rich Canonical ABI
  adapters; the default Core path remains separate
- Function tables for lambda/closure calls
- Linear memory management with arenas

## 🧪 Testing

```bash
# Run fast local checks while developing
mise run test-fast

# Run default tests
mise run test

# Run slow release example CLI gates
mise run check

# Run the complete merge preflight in fail-fast order
mise run preflight

# Also rebuild and smoke-test the Pages artifact
mise run preflight-pages

# Run specific test suites
mise exec -- cargo test --lib parser::tests::
mise exec -- cargo test --test integration_07 test_wasm_target_profiles:: -- --test-threads=1
```

## 🤝 Contributing

We welcome contributions! Please see our contributing guidelines:

1. **Fork** the repository
2. **Create** a feature branch (`git checkout -b feature/amazing-feature`)
3. **Commit** your changes (`git commit -m 'Add amazing feature'`)
4. **Push** to the branch (`git push origin feature/amazing-feature`)
5. **Open** a Pull Request

### Development Setup

```bash
# Install Rust (if not already installed)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Clone and build
git clone https://github.com/Ischca/restrict_lang
cd restrict_lang
mise exec -- cargo build

# Run tests
mise run test

# Install WebAssembly runtime for testing
curl https://wasmtime.dev/install.sh -sSf | bash
```

## 📜 License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

## 🙏 Acknowledgments

- Inspired by Rust's affine type system
- WebAssembly community for excellent tooling
- Functional programming language research

## 📊 Project Stats

![GitHub Stars](https://img.shields.io/github/stars/Ischca/restrict_lang)
![GitHub Forks](https://img.shields.io/github/forks/Ischca/restrict_lang)
![GitHub Issues](https://img.shields.io/github/issues/Ischca/restrict_lang)
![License](https://img.shields.io/github/license/Ischca/restrict_lang)

---

**Restrict Language** - Making functional programming efficient and safe for WebAssembly 🚀
