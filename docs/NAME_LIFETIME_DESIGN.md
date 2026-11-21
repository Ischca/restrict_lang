# Name Lifetime Design

**Status**: Sections 2 and 3 are decided. Section 4 lists what is still open. The rule of Section 3 is implemented and specified in `LANGUAGE_SPECIFICATION.md` Sections 5.9 and 7.4, including opening one scope from several values. Nothing else in this document is implemented.
**Discussion date**: 2026-11-20
**Scope**: How long a name stays usable, how the same value is read more than once, shared and mutable data, and where copying is reduced

This document records a design discussion about the affine rule.
`LANGUAGE_SPECIFICATION.md` remains authoritative for implemented language
behavior. The philosophy that the candidates are judged against is stated in
the "Language Philosophy" section of the specification.

## 1. The problem

Restrict is affine: a `val` name can be used at most once. The purpose is not
memory safety by itself. The purpose is to remove a state that most languages
have: a declared variable stays referenceable for as long as its scope
continues, even in later code that no longer needs it.

The rule as implemented causes three problems.

1. **Reading a value twice needs an escape hatch.** Checking the length of a
   string and then using its contents is two uses. Writers re-bind the value as
   `mut val` to get past the checker.
2. **`mut val` creates aliases.** Two names can point at the same heap value.
   Combined with in-place mutation this gives a mutable container that several
   places can reach.
3. **Updates copy.** Because aliases may exist, appending to a list or
   concatenating strings copies the whole value every time.

### Measurements (main at `011e686`, 2026-11-20)

`mut val` in `std/*.rl` and `examples/*.rl`, counted with a regular expression:

| Count | What |
|---|---|
| 131 | `mut val` bindings in total |
| 56 | never reassigned, so they exist only to be read again |
| 29 | of those 56 re-bind a function parameter |
| 14 | re-bind a name bound by a `match` arm |
| 9 | bind the result of an expression |
| 3 | re-bind another name |
| 1 | re-binds a scope binder |

The 56 bindings sit in 31 of 525 functions: 13 functions have one, 11 have
two, and 7 have three.

Facts read from the implementation:

- `$list_append` allocates a new block and copies every element
  (`src/codegen.rs`). `$string_concat` allocates and copies both operands.
- `$array_set` writes into the array it is given and returns nothing.
  `Array<T, N>` is Copy when `T` is Copy (`is_copyable` in
  `src/type_checker.rs`). A plain `val` array can therefore be mutated in place
  through several names.
- A `mut val` assignment such as `b = a` copies the address, not the value.

Checker behavior today, confirmed with the compiler:

| Source | Result |
|---|---|
| `text { it \|> string_length }`, and the same with `\|>` before the brace | accepted |
| `it` used twice inside that scope | affine violation |
| a named scope binder `{ \|t\| ... }` used twice | affine violation |
| a function parameter used twice | affine violation |
| a `fold` binder used twice | affine violation |
| two String fields read from one `val` record | affine violation |
| two Int32 fields read from one `val` record | accepted |
| a callback or a `while` body that reads an outer immutable String | rejected |
| `(a, b) \|> { \|x, y\| ... }` | syntax error with a dedicated message |
| `(a, b) { \|x, y\| ... }` | type error: lambda parameter types cannot be inferred |

## 2. Decided

These points were decided by the language author during the discussion.

1. **Names stay affine.** A name that remains usable in later code works
   against the philosophy. Loosening the rule so that names live to the end of
   their block was considered and not chosen.
2. **Scalars are exempt by design.** They are common values that exist
   independently of any program.
3. **A mutable container that several places can reach through `val` is not
   acceptable.** The current behavior of Copy arrays with `array_set` is a
   defect to remove.
4. **No marker that a writer can add to get past the checker.** This rules out
   Rust-style borrows and a `view` annotation on parameters. The concern is
   that a `mut` problem would turn into a `view` problem.
5. **No language-level distinction between functions that only look at an
   argument and functions that take it over.** Values are immutable. An update
   produces a new value. The distinction was only needed to update ordinary
   values in place, and that goal is moved out of the language rules.
6. **Copying is reduced by the compiler, not by a rule.** See Section 5. A
   dedicated builder type remains an option for later.
7. **The "one statement" rule is dropped.** That rule allowed any number of
   reads inside a single statement.
8. **The rule in Section 3 is adopted.**
9. **Parameters of a lambda expression are used once.** A lambda written as
   `|x| expression` is a function value, so its parameters follow the rule for
   function parameters. Only the block form, `{ ... }` or `{ |x| ... }`,
   receives its names. Extracting a lambda expression into a named function
   therefore does not change what the checker accepts.
10. **`return` leaves the enclosing function from any block.** This holds in a
    scope opened from values and in a block given to a verb. A lambda
    expression is a function value and keeps its own `return`. Implemented for
    scopes opened from values, which now run in place as blocks; `break` and
    `continue` pass through them too. Not implemented for blocks given to
    verbs, where it needs a way to unwind through the verb; until then the
    compiler rejects a `return` there.
11. **Leaving only a block is written with a labelled `return`, as in Kotlin.**
    No keyword is added. `return@map value` leaves the block given to `map`
    with that value, the label being the verb's name. `return@match value`
    leaves a `match` arm. A scope can be given a label of its own,
    `name@{ ... }`, and left with `return@name value`. Implemented, except for
    leaving a block from inside a verb's scope that lies in between, which
    needs the same unwinding as point 10. The rules are in
    `LANGUAGE_SPECIFICATION.md` Section 5.4 and in Decision 8 of
    `NAMING_AND_SYNTAX_DECISIONS.md`.

Notation that was shown and rejected: a quote suffix for facts (`text'len`)
and a ruled line between stages (`━━`). Notation that was set aside for now: a
fan-out operator (`x |< a, b >| p, q`), `tap { }`, and an unnamed output sink
(`text { }` with `emit`). Proposals should be written with the existing grammar
first.

## 3. The rule

> A name can be used once. A name that a block receives can be used any number
> of times inside that block.

Three kinds of block receive names:

| Block | Names it receives |
|---|---|
| A scope opened from a value, `value { ... }` | `it`, or the binder in `{ \|name\| ... }` |
| A `match` arm | the names bound by the arm's pattern |
| A block given to a verb such as `fold` or `map` | its binders, or `it` |

When the block ends, the name is gone. `val` bindings and function parameters
are used once. To use one of them several times, open a scope from it.

The scope opened from a value is written `value { ... }`, with the brace on the
same line as the value. `value |> { ... }` is the same scope written across
lines. The specification defines the piped form as the same call as the
same-line form, and this document does not change that.

`it` follows the same rule in every block. A rule under which `it` could be
used many times in a scope opened from a value and once inside `map { ... }`
was considered and not chosen (Section 6).

Several values can open one scope together:

```rust
(text, pad) { |text, pad| ... }

(text, pad)
    |> { |text, pad| ... }
```

Neither spelling was accepted when Section 1 was measured. Both are accepted
now; Decision 7 in `NAMING_AND_SYNTAX_DECISIONS.md` records the grammar and
revises Decision 3. The number of binders must match the number of values, and
`it` is not available in this form.

Because values are immutable (Section 2, point 5), there is no restriction on
how a received name is used inside its block. It can be passed to any function,
stored, or returned. Several places pointing at the same immutable value is
safe.

Of the 56 re-binds in Section 1, 15 disappear with no added scope: the 14 that
re-bind a `match` arm name and the one that re-binds a scope binder. The other
41 need an opened scope or a scalar field.

A scalar fact of a value should be readable without using the name, in the way
a scalar field of a record already is. `text.length` is the proposed spelling.
With that, the common case of "check the length, then use the contents" needs
no scope.

Long-lived shared things, such as configuration, a connection pool, or a
logger, live in a `with` context and not in local names.

### Example

Current Restrict. This compiles and runs today. The three `mut val` bindings
are never reassigned.

```rust
fun handle: (pool: Pool, logger: Logger, request: Request) -> Response = {
    val Request { path, headers, body } = request
    mut val hs = headers
    mut val text = body
    val content_type = hs["content-type"] ?? ""
    (content_type != "application/json") then {
        return Response { status: 415, body: "unsupported media type" }
    }
    ((text |> string_length) > 4096) then {
        return Response { status: 413, body: "payload too large" }
    }
    val trace = hs["x-trace"] ?? "-"
    val user_id = text |> parse_user_id ?? return Response { status: 400, body: "bad request" }
    val user = (pool, user_id) pool_find_user ?? return Response { status: 404, body: "not found" }
    mut val name = user.name
    (logger, "[" + trace + "] found user " + name) log_info
    Response { status: 200, body: path + ": hello, " + name }
}
```

Under the rule. The grammar is the current grammar, and the early returns from
inside the opened scopes are accepted: a scope opened from a value runs in
place, so `return` leaves the function. What keeps this exact text from
compiling is `@App`, the function-level context binding that the specification
lists as future syntax.

```rust
@App
fun handle: (request: Request) -> Response = {
    val Request { path, headers, body } = request
    val trace = headers {
        ((it, "content-type") smap_get ?? "") != "application/json" then {
            return Response { status: 415, body: "unsupported media type" }
        }
        (it, "x-trace") smap_get ?? "-"
    }
    val user_id = body {
        (it |> string_length) > 4096 then {
            return Response { status: 413, body: "payload too large" }
        }
        it |> parse_user_id ?? return Response { status: 400, body: "bad request" }
    }
    val user = (pool, user_id) pool_find_user ?? return Response { status: 404, body: "not found" }
    user.name {
        (logger, "[" + trace + "] found user " + it) log_info
        Response { status: 200, body: path + ": hello, " + it }
    }
}
```

The scopes sit side by side. Each one yields a value that the next statement
binds, so the nesting does not grow. Grouping the reads of one value into one
scope reorders two steps of the original handler.

A `match` arm and a block given to a verb need no extra scope:

```rust
users map { it.name + " <" + it.email + ">" }

found match {
    Some(user) => {
        (logger, user.name) log_info
        user.email |> send_welcome
    }
    None => { () }
}
```

### Origin

Opening a scope from a value is in the first README of the project
(2023-11-08, commit `9a19325`). That README calls the language scope-based,
states that every function is a scope, and shows `scopeA { numA print }`,
`scopeA + scopeB { ... }`, and a block that receives the result of a call. The
same-line form `value { ... }` is what remains of that spelling. The README
also has a section on restricted scopes, in which only permitted functions can
be called.

## 4. Open questions

- **Unwinding through a verb.** A `return` inside a block given to a verb is
  decided to leave the enclosing function (Section 2, point 10). For a verb the
  compiler expands in place this is a jump. For a function the program defines
  and passes a block to, the call has to be unwound, and WebAssembly as used
  here has no exception mechanism. The runtime protocol is not designed.
- **Captures by repeated scopes.** A received name whose type is not Copy
  cannot be captured by a nested `map`, `filter`, or `fold` scope, because a
  scope that may run more than once may capture only immutable Copy bindings.
  `text { |t| users map { |u| u.name + t } }` is rejected. The rule on received
  names did not change this.
- **`mut val`.** Whether it is limited to scalars, and whether a `mut val` that
  is never reassigned becomes an error.
- **Arrays.** Whether arrays become immutable values or a separate type that
  only one name can hold.
- **Resources.** A file or a connection must not be used twice inside an opened
  scope, for example closed twice. The type author would declare such a type
  as not duplicable. The mechanism is not designed.
- **Program-defined enums.** They are Copy by structure today. Whether a name
  bound to a program-defined enum value should be used once by default is
  undecided.
- **Closures.** A closure that captures a shared value has not been exercised.
  The checker rejects such captures today.
- **State inside a context.** A connection pool holds mutable state and is
  shared by every request. How that is expressed is not designed.

## 5. Reducing copies

The rule gives the compiler the fact it needs. Outside an opened scope a value
has exactly one name, so updating it in place cannot be observed.

Candidates, in the order they are expected to matter:

1. Append in place to a `fold` accumulator and to a reassigned `mut val`.
2. Fuse pipelines such as `map` then `filter`, so that intermediate lists are
   not built. An intermediate value in a pipe has no name and cannot be
   observed.
3. Share an immutable value that is used at two places instead of copying it.
4. Represent a string as an address and a length, so that a substring does not
   copy.

The weakness is that performance stops being readable from the source. Opening
a scope on an accumulator removes the guarantee that it has one name, and an
append becomes a full copy with no change in behavior. Two measures are
proposed and not yet decided:

- Specify the optimizations that are guaranteed, by the shape of the code that
  triggers them.
- Have the compiler report where a full copy happens and why.

Across a function call the callee cannot tell whether its argument has one
name. Specializing functions, passing a flag, or whole-program analysis are the
options. None is designed.

## 6. Alternatives considered

| Alternative | Outcome |
|---|---|
| Rust-style borrows, or `view` on parameters | Rejected. A marker to add when the checker complains. |
| Freely copyable strings and data | Not chosen. Names stay usable to the end of the block. |
| Annotations on a binding for its use count or end point | Not pursued. |
| Reads allowed any number of times until the block ends | Not chosen. Lifetime grows. The code is close to Kotlin or TypeScript. |
| Once only, with library functions that hand the rest back or split a value | Not chosen as the whole answer. Names such as `value`, `rest`, `first`, `second` multiply, and the library needs a function for each case. It remains the default outside an opened scope. |
| `with name { ... }` | Superseded. The same idea, but it extends `with` beyond contexts. The value-opened scope needs no new syntax. |
| Reads allowed inside one statement | Dropped by the author. |
| Many uses only inside an explicitly opened scope | Not chosen. See below. |
| Function parameters as scope binders | Not chosen. See below. |

### Many uses only inside an explicitly opened scope

Under this alternative a name bound by a `match` arm or received by a block
given to a verb is used once, like a `val`. It keeps the lifetime of a name as
short as possible and puts every place of repeated use behind one construct.

It was not chosen for two reasons. The rule for `it` would depend on the kind
of block: many uses in a scope opened from a value, one use inside
`map { ... }`. And in the two
most common blocks of the language, a writer who uses a received name twice
would have to choose between destructuring, opening another scope, and
extracting a function.

In the worked examples the nesting depth was the same under both rules, because
computed values and parameters need an opened scope either way. The difference
is limited to short callbacks and `match` arms.

### Parameters as scope binders

Treating parameters, `match` arm names, scope binders, and `it` as readable any
number of times within their scope would remove 44 of the 56 re-binds with no
added scope. Five concerns were recorded:

1. A parameter name stays usable to the end of the function.
2. For parameters the result is the same as allowing reads until the block
   ends. A handler can read `request.headers` anywhere without opening a scope.
3. The same value follows different rules as a `val` and as a parameter, so
   extracting or inlining a function changes what the checker accepts.
4. Whether a function takes over its parameter does not show in the signature.
5. A closure that captures a parameter needs an escape check.

Keeping parameters at one use removes concerns 1 to 3. Concerns 4 and 5 go away
with immutable values (Section 2, point 5). Parameters stay at one use.

## 7. Evidence

### Shared immutable values are handled correctly

Twenty programs aliased one string through `mut val` and were run on the
`wasm-core` target in the default and `--release` builds. Covered: two record
fields, three list elements, a block result together with an outer binding,
two parameters of one call, two nested function returns, `map`, a loop that
re-creates the alias every iteration, a loop that replaces one name while an
older alias stays live, `fold` results that point into the input list, `break`,
and an early `return`. All produced the expected values.

Promotion at scope exit copies a shared string once. Eight aliases of one
80-byte string peaked at 140 bytes; eight distinct strings peaked at 728 bytes.
One hundred strings with four aliases each ran in a 24576-byte arena, where 400
distinct strings ran out of capacity.

Not covered: closures that capture a shared value, `with` contexts, the
`wasip1` target, and the Component boundary. This was testing by execution, not
a proof.

### Worked examples

Four tasks were written in current Restrict, in each candidate, and in Kotlin,
Go, Rust, and TypeScript in a procedural and an idiomatic style: padding a
string, an HTTP handler, a log summary, and starting a long-running server.
The current Restrict versions were compiled and run. Rust, Go, and TypeScript
were executed. Kotlin was not verified.

Observations:

- The log summary in current Restrict has nine `mut val` bindings, five of
  them never reassigned.
- Starting a server cannot register a handler today, because a function cannot
  capture the pool. In every candidate that task is written with a context and
  the name rule does not come into play.
- Idiomatic Kotlin and TypeScript for the log summary are a single expression
  with no named intermediate values. Idiomatic Rust for the handler starts by
  destructuring the request, which ends that name.
- The handler stays procedural in every language: checks in order, leaving
  early.

### Applying the rule to `std/` and `examples/` (2026-11-21)

The 56 re-binds of Section 1 were rewritten under the implemented rule, with
behavior pinned before and after (every runnable example compared, and a test
over the rewritten library helpers written against the old code first).

| Outcome | Count |
|---|---|
| Removed | 52 |
| - deleted outright, because a `match` arm name is used directly | 14 |
| - a scope opened from one value | 19 |
| - a scope opened from several values (8 scopes) | 17 |
| - a lambda expression turned into a scoped verb clause | 1 |
| - `mut val` on a Copy literal that never needed it | 1 |
| Left as they were | 4 |

Observations:

- **A function that reads a parameter more than once wraps its whole body in a
  scope.** This happened in 16 functions: 7 of the 12 in `std/list.rl`, 7 of
  the 11 in `std/string.rl`, and 2 in `examples/practical_log_analyzer.rl`.
  `list_any` begins `(items, pred) { |xs, check|` and ends one level deeper
  than before. Where a parameter is read only during one stretch, as the key
  is in `smap_get`, a side-by-side scope that yields a value was enough and
  nothing was wrapped.
- **Three of the four that were left need several facts of one value in later
  statements.** `samples |> list_length` and `samples[0]` are both needed long
  after, and a scope yields one value. The scalar-fact spelling proposed in
  Section 3 (`text.length`) would remove two of them without a scope.
- **The fourth is the array alias** that Section 2, point 3 calls a defect:
  `mut val working = checkpoints` followed by `array_set` on `working`.
- **No rewrite needed a labelled `return`, a `return` out of a verb's scope,
  or a capture of a non-Copy name in a repeated scope.** The code had not been
  using flags or nesting to leave one block.
- **A verb's result has to be parenthesized to open a scope from it.**
  `(p, n) string_repeat { |r| ... }` reads the scope as an argument of
  `string_repeat`; `((p, n) string_repeat) { |r| ... }` or the piped spelling
  is required.
- Generated code got smaller: no closure is allocated for a scope opened from
  values. A program calling every rewritten helper went from 438,747 to
  418,219 bytes in a release build.

## 8. Order of work

This is a proposal, not a commitment.

1. Put the rule in: immutable values, one use per name, any number of uses of a
   received name inside its block. Copying stays as it is today.
2. Measure where copying costs, with the existing benchmark tooling.
3. Add the guaranteed optimizations, starting with in-place append to
   accumulators.
4. Consider a builder type if that is not enough.

The optimizations need checked type information to reach code generation, so
they follow the typed IR work in `TYPED_IR_DESIGN.md`.
