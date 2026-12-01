# Name Lifetime Design

**Status**: Sections 2 and 3 are decided. Section 4 lists what is still open. The rule of Section 3 is implemented and specified in `LANGUAGE_SPECIFICATION.md` Sections 5.9 and 7.4, including opening one scope from several values. Points 12 to 18 of Section 2 were decided on 2026-11-21 and are not implemented; Section 7 lists how they differ from the implementation. Nothing else in this document is implemented.
**Discussion date**: 2026-11-20 and 2026-11-21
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
  through several names. *(True when measured. Since point 16 of Section 2 was
  implemented, `array_set` returns a new array and writes into nothing.)*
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

Points 12 to 18 were decided on 2026-11-21. Points 12 to 17 are implemented
and specified in `LANGUAGE_SPECIFICATION.md` Sections 4.2, 4.5, 5.9, and 7.4;
point 18 is not. Point 14 is implemented for a `mut val` whose type is not
Copy, which is the boundary a `val` already has; a `mut val` of
`Option<Int32>` or `Array<Int32, N>` is read like a `val` of that type. Point 16 changed what `array_set`
does; whether an array of Copy elements stays Copy is open (Section 4).

12. **A name is counted by where it is written.** A name can be written at one
    place in the source. How often that place runs is not counted. A name
    written once inside a loop, or inside a block that runs repeatedly, is read
    on every pass. The rule that a repeated region may capture only immutable
    Copy values is removed, except for resources (point 18).
13. **The meaning is a copy and the implementation is sharing.** A value is
    used at most once. Where a name appears to be used several times, each use
    receives a copy. Copies arise at three places only: when a scalar is used,
    when a received name is used a second or later time inside its block, and
    when a name written inside a loop is used on the next pass. A copy of an
    immutable value allocates nothing; it refers to the same storage. The
    specification is to state this as a guarantee.
14. **A `mut val` that is not a scalar moves when it is read.** It cannot be
    read again until it is assigned. `acc = (acc, x) list_append` stays valid,
    because the read is followed by an assignment. Two names can no longer
    refer to one value through `mut val`.
15. **A program-defined enum is an ordinary value.** A name bound to one can be
    written at one place. The exemption of point 2 covers scalars, which exist
    independently of any program; an enum that a program defines does not fit
    that reason.
16. **Arrays are immutable values.** An operation that changes an array returns
    a new array. This removes the defect of point 3.
17. **A scalar fact of a value can be read without using the name.**
    `text.length` is the spelling. Which facts each type offers is open
    (Section 4).
18. **Resources are received by blocks and cannot leave them.** A resource,
    such as a file or a connection, cannot be copied. The function that opens a
    resource takes a block, and that block opens a span of time, as a `with`
    block does. The block receives the resource and can use it any number of
    times, inside loops too. A function called from inside the block inherits
    the time; the resource reaches it as an argument or through a context. The
    time of a nested block is contained in the time of the outer one. Leaving
    the block runs the cleanup. A resource cannot leave the block that received
    it. `~` is not written at a call site.

Notation that was shown and rejected: a quote suffix for facts (`text'len`)
and a ruled line between stages (`━━`). Notation that was set aside for now: a
fan-out operator (`x |< a, b >| p, q`), `tap { }`, and an unnamed output sink
(`text { }` with `emit`). Proposals should be written with the existing grammar
first.

## 3. The rule

> A name can be written at one place. A name that a block receives can be
> written any number of times inside that block.

The count is of places in the source, taken along each path of execution
(Section 2, point 12). `LANGUAGE_SPECIFICATION.md` Section 7.4 states the rule
in these words.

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

A scalar fact of a value is readable without using the name, in the way a
scalar field of a record already is (Section 2, point 17). `text.length` is the
spelling. With that, the common case of "check the length, then use the
contents" needs no scope.

Long-lived shared things, such as configuration, a connection pool, or a
logger, live in a `with` context and not in local names.

### Names inside loops

A name written at one place may sit inside a loop or inside a block given to a
verb. It is then read on every pass (Section 2, point 12). Implemented; all
three examples are accepted and run.

```rust
lines filter { (it, prefix) string_starts_with }

(items, 0) fold { |sum, item| sum + ((prices, item) smap_get ?? 0) }

(i < times) while {
    total = total + (text |> string_length)
    i = i + 1
}
```

`prefix`, `prices`, and `text` are each written once. After the loop the name
is gone, as after any other use. Writing the name at a second place, inside the
same block or after the loop, is still an error; that needs an opened scope.

The meaning is that each pass receives a copy of the value. The copy allocates
nothing (Section 2, point 13). The rule therefore stays "a value is used at
most once", and the places where a copy arises are fixed by the specification.

Other languages with linear or unique values reject an outer value inside a
loop body. Austral and OCaml with modes both document this. Their reason is
that a use consumes the value, so a second pass would free or overwrite it
twice. Values here are immutable and storage is reclaimed by scope, so a use
consumes nothing. Resources are the exception and are handled by point 18.

### Resources

A resource is received by a block (Section 2, point 18). Not implemented.

```rust
"data.txt" file_open { |file|
    val header = file |> read_line
    val body = file |> read_rest
    (header, body) parse
}

with Database { url: db_url } {
    db transaction { |tx|
        (tx, order) insert_order
        (tx, order) insert_items
    }
}
```

`file_open` plays the part of `with`: its block opens the time in which the
file exists. `tx` exists inside the block of `transaction`, whose time is
contained in the time of `with Database`. Nothing here writes `~`. Opening a
file inside a loop opens and closes it on each pass, because each pass runs
the block of `file_open` once.

The temporal rules in `TEMPORAL_CONSTRAINT_RULES.md` already state three of
these points: a `with` context creates a temporal scope (rule 3), a value with
a temporal cannot escape the scope that defines it (rule 5), and nested scopes
give nested temporals (rule 6).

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
- **A non-scalar `mut val` read inside a scope given to a verb.** Point 12 is
  implemented for immutable names and for scalar `mut val`s. A scope given to
  a verb still cannot read an outer `mut val` of another type; how that reads
  is settled by point 14, which is not implemented.
- **`Option`, `Result`, and `Array` of scalars.** `Option<Int32>`,
  `Result<Int32, Int32>`, and `Array<Int32, N>` are Copy today and can be used
  through a name any number of times. Point 15 of Section 2 covers
  program-defined enums only, and point 16 makes arrays immutable without
  saying whether they stay Copy. By the reason given in point 15 they would
  not. It matters for point 14: a `mut val` of one of these types would move
  when read, while a `val` of the same type could be written anywhere.
- **A discarded value.** The specification says an expression statement must
  be pure, but the checker does not reject a statement whose value is thrown
  away; `{ 5; }` even has type `Int32`. Only a discarded `array_set` is
  rejected, because after point 16 it would silently do nothing. A general
  rule would reject 20 tests and one example today, mostly
  `scratch |> list_count;` written as a statement.
- **Which scalar facts.** Point 17 of Section 2 fixes the spelling. Implemented
  so far: `length` on `String`, `List<T>`, and `Array<T, N>`, which is what the
  functions that wrapped their whole body needed. `String.length` counts UTF-8
  bytes, as `string_length` does. Whether other facts exist (`is_empty`, the
  size of the library maps), and whether a type author declares them, is open.
- **A fact of a name that the same expression uses.** Settled: a name is used
  when the operation that receives it runs, after all of its operands are
  evaluated, so `items[items.length - 1]` is valid. One order dependence remains
  in the implementation: a name whose type is still being inferred is used
  where it is checked.
- **A loop condition that reads its own state.** Settled without an exception
  (2026-11-22). Under points 14 and 15 the loop
  `(phase != Phase::Done) while { phase = phase match { ... } }` is rejected:
  the condition reads `phase`, and the body reads it again before it assigns
  it. Making a comparison not count as a read was considered and not chosen,
  because it adds an exception to the name rule. The state is carried as a
  received name instead, by the library verb `until` in `std.prelude`: the
  block receives the state and returns `Some(next)` to continue or `None` to
  stop, as Kotlin's `generateSequence` and Rust's `successors` do. A form that
  took the stop condition as a second lambda argument was considered and not
  chosen, because a lambda between the value and the verb breaks the OSV
  order. Stopping a traversal of a list early, Kotlin's `for ... break`, has no
  verb yet.
- **A never-reassigned `mut val`.** Whether a `mut val` that is never assigned
  is itself an error is open.
- **Resource details.** Whether a function may return a resource it received,
  what happens when cleanup fails, who writes the opening functions, and how
  this relates to the resource declarations of the Component manifest. Cleanup
  for temporal types is not implemented; the specification says the destructor
  path fails closed.
- **Closures that assign what they capture.** A closure cannot assign a
  captured `mut val`. Scope exits rely on that rule: a captured variable is not
  a root. Allowing the assignment would make captured variables roots again,
  at a measured cost of 20 to 45 percent of the instructions of closure-heavy
  loops, and making the assignment visible through the closure would mean an
  environment written after its creation, which the scope-exit design does not
  allow (`docs/SCOPE_LIFETIME_IMPLEMENTATION.md`, "Dependencies on the type
  checker").
- **State inside a context.** A connection pool holds mutable state and is
  shared by every request. How that is expressed is not designed.

## 5. Reducing copies

The rule gives the compiler the fact it needs. Outside an opened scope a value
has exactly one name, so updating it in place cannot be observed. A value that
has been copied (Section 2, point 13) is shared in the implementation, so it is
not a candidate for update in place; an update of it builds a new value.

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
| A keyword on a parameter that allows many reads | Rejected. A handler would put it on its request as a matter of course, and the request would stay readable to the end of the function. |
| Copying the value on every pass of a loop | Not chosen as an implementation. The cost is the number of passes times the size of the value. It is kept as the meaning (Section 2, point 13). |
| Resources that live on when returned, as memory does | Not chosen. When a resource is cleaned up would depend on who returned it and would not show in the shape of the blocks. |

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

### The decisions of 2026-11-21 against the implementation

Twenty-seven small programs were type-checked with the compiler at `71a8c55`,
one for each rule.

Sixteen situations give the same result under the decisions as today. They
include a `val`, a parameter, or a lambda parameter written at two places
(rejected), a received name used twice in a scope, a `match` arm, or a `fold`
block (accepted), a function value written once inside a `fold` block
(accepted), and a stored function value called from two places (rejected).

Four situations are rejected today and accepted under point 12 of Section 2.
The message is the same in each: a repeated region may capture only immutable
Copy values.

| Situation | Today |
|---|---|
| an outer `val` String written once in a `while` body | rejected |
| an outer `val` String written once in a `while` condition | rejected |
| an outer `val` String written once in a `filter` block | rejected |
| a received name used inside a nested `map` block | rejected |

Points 14 to 17 change these:

| Situation | Today | After |
|---|---|---|
| a `mut val` String read twice without an assignment | accepted | rejected |
| `b = a` on a `mut val`, then `a` read again | accepted | rejected |
| `acc = (acc, x) list_append` | accepted | accepted |
| a Copy array changed through one name and read through another | accepted, and the change is visible (run to confirm) | the operation returns a new array |
| a payload-free program-defined enum written at two places | accepted | rejected |
| `text.length` | rejected: "expected record, found String" | accepted |

The functions that wrap their whole body in a scope were also examined. A
regular expression finds fifteen. Ten use an index loop: they take a length
and then read by index on every pass. Three check a length and then use the
contents. One looks a map up and then stores into it. Five of them were
rewritten without an index loop, as a `fold` or as a split and join, and
type-checked and ran with correct results under the current compiler; none
needs a wrapper. What that style gives up is leaving early, and, where a result
list is built, a copy on each append. `fold`, `map`, and `filter` are compiler
builtins and are not written in Restrict.

### Rewriting the index loops of `std/` with verbs (2026-11-22)

With names counted by place and `length` as a fact, the whole-body scopes were
removed: all 7 in `std/list.rl`, 4 of the 7 in `std/string.rl`, and 3 in
`std/map.rl`. Behavior is unchanged and pinned by two tests written against the
old code, one of which records the order of predicate calls so that an early
exit cannot silently become a full traversal.

| Form used | Functions |
|---|---|
| `map` or `filter` over a `Range` | `list_take`, `list_drop`, `list_enumerate_from`, `list_zip_with`, `string_repeat`, the replace and remove branches of `smap_put`/`imap_put`/`smap_remove`/`imap_remove` |
| a chain of verbs | `string_words` (replace the other whitespace by spaces, split, drop empty parts) |
| the wrapper removed, `.length` facts | `string_replace`, `string_pad_left`, `string_pad_right` |
| the `while` kept, the wrapper removed | `list_any`, `list_all`, `list_find`, the find loops of `std/map.rl` |
| the wrapper kept | `string_lines`, `string_to_upper_ascii`, `string_to_lower_ascii`, the key in `smap_put` |

Findings:

- **`until` was slow.** Each pass promoted the `step` closure at several scope
  exits, because a function value was treated as a type whose contents are not
  visible. Building a 50-entry map with an `until`-based find took 125 ms
  against 6 ms with a `while` loop in a debug build, so `until` was not used in
  `std/`. The first report called this quadratic; a later measurement showed
  the cost per pass is a constant factor, not proportional to the captured
  data. The conservative default was removed afterwards (2026-11-22), which
  cut the same program's instruction count from 2.37M to 1.34M; a `while`
  loop takes 0.20M. The rest is the closure call and the scopes inside the
  step, each promoting an `Option` result.
- **`until` cannot stop with a different value.** The block can say `None`,
  which stops with the state it received, but it cannot hand back a value it
  found; a search has to store the hit and run one more pass.
- **The missing verb is an early-exit search.** A verb like Kotlin's
  `indexOfFirst` or `firstOrNull` would make `list_find`, `list_any`,
  `list_all`, and the eight find loops of `std/map.rl` natural. A `fold` over
  the whole list gives the same results and the same order of predicate
  calls, but visits every element (12 times slower for a hit at the front of
  300 elements). `return@fold` and `return@map` were not needed anywhere.
- **Verbs cost size and time today.** Each `map` or `filter` block is a closure
  of its own: a program calling every rewritten helper grew from 85,316 to
  91,082 bytes in a release build, and `take`, `drop`, and `enumerate_from`
  became 1.2 to 1.5 times slower. `list_find` became up to 2.1 times slower,
  because it opens a scope for each element to read it twice. `string_words`
  became 5 times faster with a quarter of the peak memory.
- **No verb maps over the bytes of a string.** The ASCII case conversions
  read `text` at three places and keep their scope; a version over
  `[0..len]` with slices changes the result for multi-byte text.

### The search verb `first_some` (2026-11-23)

`first_some` was added as a compiler builtin beside `map`, `filter`, and
`fold`, for lists and ranges: the block returns `Option<U>`, and the first
`Some` ends the traversal. It is the early-exit search that Section 7 found
missing; `list_find`, `list_any`, `list_all`, and the find loops of
`std/map.rl` can each be written as one `first_some`.

The library was **not** rewritten with it. A rewrite was made and measured:
the code was simpler, but a scan cost 560 to 600 instructions per element
against 30 to 190 for the `while` loops, so a miss in a 300-element list went
from 13,559 to 174,104 instructions and a release program calling every helper
grew from 34,595 to 46,243 bytes. The cost is not in `first_some`'s loop
(about 15 instructions per element). The block returns a newly allocated
`Option`, even `None`, and every scope it passes through on the way out (the
block, the `then`/`else` branch) promotes it. Any block that returns a fresh
heap value pays this.

That cost was reduced on 2026-12-02 (`docs/SCOPE_LIFETIME_IMPLEMENTATION.md`,
"Shortcuts at an exit"): a miss in a 300-element list now costs 15,242
instructions against 14,914 for the `while` loop. The library was then
rewritten where `first_some` is within 1.5 times the `while` loop in every
case measured: `list_find`, and the put and remove functions of both maps.
`list_any`, `list_all`, and the contains and get functions of the maps keep
their `while` loops. They scan as fast with `first_some`, but a hit on the
first element costs 150 to 190 more instructions (the closure, the range, and
one promoting exit), which is 1.7 to 3.4 times the loop for that case.

## 8. Order of work

This is a proposal, not a commitment.

1. Put the rule in: immutable values, one use per name, any number of uses of a
   received name inside its block. Copying stays as it is today. Done.
2. Count names by where they are written: remove the restriction on what a
   repeated region may capture, and state the copy meaning in the
   specification (Section 2, points 12 and 13). Done. The code generator
   needed no change: a value held across passes is older than every mark taken
   inside the loop or the callback, and exits move only what lies above their
   own mark. Sixty-three programs were run on small arenas to check it,
   including arrays of heap values updated in place.
3. Close the remaining exceptions: arrays, `mut val`, program-defined enums,
   and scalar facts (Section 2, points 14 to 17).
4. Rewrite the index loops of the standard library with verbs. Done where a
   verb fits; see Section 7 for what is missing.
5. Measure where copying costs, with the existing benchmark tooling.
6. Add the guaranteed optimizations, starting with in-place append to
   accumulators.
7. Resources (Section 2, point 18).
8. Consider a builder type if that is not enough.

The optimizations need checked type information to reach code generation, so
they follow the typed IR work in `TYPED_IR_DESIGN.md`.
