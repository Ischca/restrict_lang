# Naming and Syntax Decisions

**Status**: Accepted direction
**Decision date**: 2026-11-18
**Scope**: Official identifier naming conventions (`UpperCamelCase` / `snake_case`), line-bounded direct OSV / semicolon-free statement boundaries, pipe stages for scopes and argument tuples (Decision 3, 2026-11-19), the `Option` fallback operator `??` (Decision 4, 2026-11-19), index access `container[index]` (Decision 5, 2026-11-19), and bare payload-free variants (Decision 6, 2026-11-19)

This document records the language-architecture rationale behind Restrict's
identifier naming conventions and line-bounded statement boundaries.
`LANGUAGE_SPECIFICATION.md` remains authoritative for implemented language
behavior.

## Decision 1: Official Naming Conventions (`UpperCamelCase` + `snake_case`)

Restrict standardizes on two complementary casing conventions:

- **`UpperCamelCase`** for nominal types and type-level constructs: `record`,
  `enum`, `form`, `context`, generic type parameters (such as `T`, `U`, `Item`),
  and enum variant constructors (`EnumName::Variant`, including `Option::Some`,
  `Option::None`, `Result::Ok`, and `Result::Err`).
- **`snake_case`** for value-level, executable, and module-level identifiers:
  functions (`fun`), `impl` / `form` / `takes` methods, `val` / `mut val`
  bindings, parameters, record/context fields, module names, source file names
  (`my_module.rl`), and temporal lifetimes (`~file`, `~tx`).

### Rationale: Why `snake_case` Instead of `lowerCamelCase`

1. **Lossless, reversible 1:1 mapping with WebAssembly Component Model (WIT) `kebab-case` identifiers**

   WIT identifiers use lowercase `kebab-case` (for example, `parse-http-url`).
   In Restrict's Component Interface IR emitter (`src/component.rs`,
   `normalize_component_identifier`), `snake_case` identifiers map 1:1 to WIT
   (`parse_http_url` <-> `parse-http-url`). By contrast, `lowerCamelCase`
   introduces acronym-splitting and round-trip collision hazards: splitting on
   every uppercase ASCII letter maps `parseHTTP` to `parse-h-t-t-p`, while
   `parseHttp` maps to `parse-http`, neither of which preserves a clean,
   reversible word boundary without brittle heuristics. Standardizing on
   `snake_case` keeps Component export generation, external WIT binding
   generation, and compatibility diffing deterministic and ambiguity-free.

2. **Visual separation of Nominal Types/Constructors vs. Values/Verbs in parenthesis-free OSV expressions**

   Restrict uses Object-Subject-Verb (OSV) syntax where arguments and verbs
   appear side by side without call parentheses:

   ```restrict
   42 Option::Some
   Notice { text: "ready" } println
   user_input parse_int
   ```

   Using `UpperCamelCase` exclusively for types and constructors and `snake_case`
   for values and verbs makes the boundary between data/types and operations
   immediately readable at a glance. It also aligns directly with the parser's
   disambiguation rule in `src/parser.rs`: `UpperCamelName { ... }` commits to a
   nominal record literal, whereas `lowercase_verb { ... }` retains backtracking
   so higher-order scoped verb clauses such as `values map { it + 1 }` never
   collide with record construction.

3. **Readability of namespace-prefixed free functions in a value-flow language**

   Restrict deliberately avoids `object.method()` dot-call syntax. Standard
   library operations are free functions composed in OSV order and often carry a
   module or type prefix (`string_parse_int`, `option_unwrap_or_else`,
   `result_and_then`, `list_enumerate_from`). Multi-segment prefixes remain easy
   to scan in `snake_case`, whereas `lowerCamelCase` (`optionUnwrapOrElse`)
   blurs prefix and verb boundaries in long pipelines.

4. **Ecosystem consistency with WASI, Rust host bindings, and Warder conventions**

   The convention matches WASI Preview 1/2 identifiers (`fd_write`, `proc_exit`,
   `args_get`), generated Rust host bindings, compiler builtins
   (`string_length`, `char_from_code`, `array_length`), and Warder's test
   discovery convention (`test_*` / `*_test`).

### Historical Context

Early documentation, design sketches, and examples mixed Kotlin/Scala-inspired
`lowerCamelCase` (`newObj`, `processFile`, `userId`) with `snake_case`. All new
and maintained Restrict code, standard library modules (`std.*`), examples,
specifications, and guides standardize strictly on `UpperCamelCase` for types
and constructors and `snake_case` for values, functions, fields, modules, and
lifetimes.

---

## Decision 2: Line-Bounded Direct OSV & Principle of Semicolon-Free Code

### Problem Statement

Previously, Restrict treated newlines as ordinary whitespace everywhere,
including bare direct OSV juxtaposition (`value verb`). Because any identifier or
parenthesized expression on the next line could act as a verb, writing:

```restrict
val answer = 41
increment
```

parsed as `val answer = (41 increment)` rather than a `val` binding followed by a
standalone expression. Similarly, a `val` binding, `mut val` reassignment, or
`then` / `match` / `while` block followed by an identifier-started expression
attempted to extend the preceding expression as an OSV call chain unless the
author inserted a defensive `;`:

```restrict
val message = "ready";
message println
```

Requiring defensive semicolons after almost every `val` binding and block
contradicted Restrict's design goal of clean, low-noise, semicolon-free code.

### Considered Alternatives

- **Option A (Chosen): Line-bounded direct OSV and anonymous scopes with explicit multi-line continuations**
  - Direct bare OSV juxtaposition (`"hello" println`, `(10, 20) add`,
    `42 Option::Some`), trailing scoped verb clauses (`values map { ... } filter
    { ... }`), and trailing anonymous scopes (`value { |v| ... }`) remain
    concise and whitespace-driven on the same line (with spaces, tabs, or
    single-line inline comments).
  - Multi-line composition uses explicit continuation syntax that already
    signals continuation unambiguously: the pipe operator (`|>`), infix binary
    operators (`+`, `-`, `*`, `&&`, `||`, etc.), postfix `.field` / `.clone`, or
    control-flow keywords (`then`, `else`, `match`, `while`).
  - Bare direct OSV verbs and anonymous `{ ... }` scopes do not cross line
    breaks. A bare `return` followed by a newline returns `()`.
  - Semicolons `;` remain valid and optional — useful when placing multiple
    statements on one line or when explicitly discarding a block's final
    expression as `()` — while idiomatic multi-line Restrict code is written
    semicolon-free.
- **Option B (Rejected): Statement-start lookahead only**
  - Keeping newlines as pure whitespace in OSV calls while stopping only when
    the next line begins with `val`, `mut`, `return`, or `ident =`.
  - Rejected because it still breaks whenever the next line is a plain
    expression statement or block result starting with an identifier (such as
    `val x = 1\n x println`), forcing semicolons on the very bindings most
    common in Restrict blocks.
- **Option C (Rejected): Formatter-only semicolon insertion**
  - Retaining whitespace-across-newlines OSV parsing and teaching the formatter
    to insert defensive `;` automatically.
  - Rejected because it normalizes noisy semicolons across every multi-line
    block and fails users writing code before formatting runs.

### Normative Rules and Examples

1. **Same-line direct OSV and scoped clauses**

   Direct OSV calls, tuple calls, and chained same-line scoped clauses stay
   unchanged on a single line (and multi-line bodies inside `{ ... }` keep
   working because `{` opens on the same line as the verb):

   ```restrict
   "hello" println
   (10, 20) add
   42 Option::Some

   values map {
       it + 1
   } filter {
       it > 2
   } |> list_count
   ```

2. **Line breaks terminate direct OSV and anonymous scopes**

   A newline after a binding, assignment, expression, or completed control/block
   expression prevents bare OSV verb or anonymous-scope continuation on the
   following line:

   ```restrict
   val message = "ready"
   message println

   positive match {
       true => { 1 }
       false => { 0 }
   }
   summary println
   ```

3. **Explicit multi-line continuation**

   Multi-line pipelines continue with `|>` (or infix operators, `.field` /
   `.clone`, and control keywords):

   ```restrict
   val result = user_data
       |> validate_input
       |> transform_data
       |> save_to_database
   ```

4. **Bare `return` across a newline**

   `return` followed by a newline returns `()` rather than consuming the next
   line's expression as its return value:

   ```restrict
   done then {
       return
   } else {
       ()
   }
   ```

5. **Optional `;` semantics**

   Semicolons remain supported for two explicit purposes:
   - separating multiple statements on a single line (`val a = 1; a println`);
   - discarding a block's final expression value so the block evaluates to `()`
     (`do_work;`).

   Idiomatic multi-line Restrict code, standard library modules, and examples
   omit trailing semicolons.

### Design Consequences

- Multi-line Restrict code is semicolon-free by default without introducing
  ambiguous lookahead rules.
- Pipe chains (`|>`) remain the canonical multi-line composition style, while
  same-line direct OSV (`42 Option::Some`, `"hello" println`) stays compact.
- The token- and comment-preserving formatter (`src/formatter.rs`) retains
  explicit `;` where authors intentionally write them on single-line sequences
  or unit-discard statements, without inserting defensive semicolons across
  lines.

---

## Decision 3: Pipe Stages Continue Scopes and Argument Tuples

**Decision date**: 2026-11-19

### Problem Statement

Decision 2 made direct OSV, scoped verb clauses, and anonymous scopes
line-bounded, with `|>` as the multi-line continuation. The parser, however,
accepted only a bare verb after `|>`. Three same-line forms therefore had no
multi-line spelling:

```restrict
(a, b) |> add              // syntax error
values |> map { it + 1 }   // the scope did not attach to `map`
value |> { it + 1 }        // parsed as a plain block; `it` was undefined
```

The practical cost showed up when an additional argument became relevant in
the middle of a flow. Because multi-argument calls group their arguments before
the verb, the grouping had to be carried back to the first line of the
expression:

```restrict
val range_bonus = (([0..entry_count], |i| i + 1) map, 0, |acc, x| acc + x) fold
```

### Considered Alternatives

- **Option A (Chosen): `|>` continues the existing scope forms**
  - `value |> verb { ... }`, `value |> { ... }`, and `(a, b) |> verb` elaborate
    to exactly the same calls as `value verb { ... }`, `value { ... }`, and
    `(a, b) verb`.
  - A pipeline opens an anonymous scope at the stage where a further argument
    appears, and ordinary tuple-call syntax is used inside that scope:
    `|> { (it, 0) |> fold { |acc, x| acc + x } }`.
  - No new operator, keyword, or binding rule is introduced. `it` still exists
    only inside braces.
- **Option B (Rejected): extra value arguments after the pipe (`|> arg verb`)**
  - Rejected because `|` also delimits lambda binders. An identifier directly
    after `|>` reads like a binder name, so the position after `|>` is reserved
    for a verb or an opening `{`.
- **Option C (Rejected): configuration arguments on the verb (`|> verb(arg)`)**
  - Rejected because it reintroduces the `verb(args)` shape that Restrict
    forbids everywhere else, even if only after a pipe.
- **Option D (Rejected): a keyword particle (`|> verb with arg`)**
  - Rejected because it adds a second meaning to `with`, which already
    introduces context blocks, and it is longer than opening a scope.
- **Option E (Deferred): focus tuple shorthand (`|> (it, 0) fold { ... }`)**
  - Would save one pair of braces for single-expression stages.
  - Deferred because `it` would appear outside any braces, which contradicts
    the rule that `it` exists only inside the implicit focus scope that
    introduces it, and because `value |> (expr)` already pipes into a
    parenthesized callable expression. Revisit after the chosen form has been
    used in real programs.

### Normative Rules

1. The token after `|>` is a verb or an opening `{`, never a value argument.
2. `value |> verb { ... }` is a scoped verb clause when `{` opens on the same
   line as the verb.
3. `value |> { ... }` is an anonymous exact-once scope with exactly one binder.
4. `(a, b, ...) |> verb` supplies the verb of an argument tuple. The tuple is
   not a value, so the call binds at grouped-call precedence. *(The original
   rule also said that the tuple cannot open an anonymous scope. Decision 7
   revises that part.)*
5. Nested implicit focus scopes stay rejected. Inside an unheaded scope stage,
   an inner scoped clause names its binder, or the stage names its object.

### Design Consequences

- Every same-line application form has a multi-line spelling, so Decision 2 no
  longer forces long flows onto one line.
- The parser elaborates the piped forms to the existing call nodes; the type
  checker and code generator need no new cases.
- Index access (`container[key]`) and the remaining brevity proposals are
  separate decisions and are not part of this one. The fallback for `Option`
  (`??`) is recorded in Decision 4, and index access in Decision 5; the
  extension of `??` to `Result` stays open.

---

## Decision 4: Fallback Operator `??`

**Decision date**: 2026-11-19

### Problem Statement

Taking the payload of an `Option` or a default was only possible through
`option_unwrap_or` or a `match`. Inside a pipeline, the function needs its
default as a second argument, and a second argument must be grouped before the
verb. After Decision 3, a pipeline reaches it only through an anonymous scope:

```restrict
val auth_hits = (counts, "auth")
|> smap_get
|> { (it, 0) |> option_unwrap_or }
```

The default is the point of the line, but it sits inside a scope that exists
only to supply a second argument.

### Considered Alternatives

- **Option A (Chosen): a stage `??` at the same level as `|>`**
  - `value ?? fallback` takes the complete expression on its left, associates
    to the left together with `|>`, and continues across lines like `|>`:
    `raw |> string_parse_int ?? 8080 |> clamp_port` is
    `((raw |> string_parse_int) ?? 8080) |> clamp_port`.
  - The right side is a binary-operator-level expression or a diverging
    `return`, `break`, or `continue`. A pipe in the right side is written with
    parentheses (`a ?? (key |> load)`).
  - A directly following `??` nests to the right (`a ?? b ?? 0` is
    `a ?? (b ?? 0)`); a pipe ends the right side.
  - Applies to `Option<T>` only. The result has type `T` and the fallback is
    evaluated only for `None`.
  - The parser expands it to `value match { Some(v) => { v } None =>
    { fallback } }`, so existing typing, affine merging, and code generation
    apply unchanged. The expansion records its origin so that diagnostics speak
    of `??`.
- **Option B (Rejected): one precedence level below `|>`**
  - Rejected because the stage after `?? 8080` would apply only to the default:
    in `raw |> string_parse_int ?? 8080 |> clamp_port`, `clamp_port` would
    receive `8080` and the parsed value would bypass it. When the types agree,
    the program is accepted with a meaning the author did not intend.
- **Option C (Deferred): `Result` on the left**
  - `Result` has an error value that a fallback would silently discard. Whether
    and how to support it is decided together with a postfix `?`, which has the
    same question. Until then, `value |> result_ok ?? fallback` states the
    discard explicitly.

### Normative Rules

1. The left side of `??` is `Option<T>`; the expression has type `T`. Any other
   left side is a type error, and a `Result` gets a hint to use `result_ok`.
2. The fallback is evaluated only when the left side is `None`, and it must
   have type `T`.
3. `??` shares a level with `|>`, associates to the left with it, and may begin
   a line to continue the previous line's expression.
4. The right side is a `binary_expr`, `return [value]`, `break`, or `continue`.
   A directly following `??` nests to the right.
5. The left side is consumed. A binding used in the right side is treated like a
   binding used in one arm of a `match`.
6. `option_unwrap_or` and the other `std.option` functions are kept and are not
   deprecated.

### Design Consequences

- The default value stays in the line where it matters, and no scope is needed
  to supply a second argument.
- A diverging right side makes an early exit read as the `None` path:
  `val name = opt ?? return "missing" Result::Err`.
- Because `??` and `|>` share one level, a stage written after `??` applies to
  the combined value. Authors who want a stage to apply to the default alone
  write it in parentheses.
- The expansion binds the payload under a name containing `$`, which no source
  program can write. A name an author could write would hide an outer variable
  of the same name inside the generated `match` and could change its value.
- No new typing or code generation rule exists; any future change to `match`
  applies to `??` as well.

---

## Decision 5: Index Access `container[index]`

**Decision date**: 2026-11-19

### Problem Statement

Reading one element of a list, array, or map needs a function call with an
argument tuple: `(xs, i) list_get`. Inside an arithmetic expression or an index
loop, the tuple and the verb surround what is the point of the expression:

```restrict
sum = sum + ((xs, i) list_get)
val d = ((grid, row) list_get, col) list_get
```

The call form is correct but hides the shape of the data access, and nested
reads grow in the wrong direction (the container is in the middle).

### Considered Alternatives

- **Option A (Chosen): sugar for the get function of the container type**
  - `container[index]` is exactly a call of the get function of the container's
    type: `List<T>` calls `list_get`, `Array<T, N>` calls `array_get`,
    `StringMap<V>` calls `smap_get`, and `IntMap<V>` calls `imap_get`. The
    result type is the result type of that function (`T` or `Option<V>`).
  - Consumption and out-of-bounds behavior are those of the function call. An
    immutable `val` container is consumed by one index, a `mut val` container
    can be indexed repeatedly, and an index outside a `List` or `Array` traps.
  - The map forms are calls of `std.map` functions, so the function must be in
    scope. The compiler does not import it. A missing import is reported with
    the import to write.
  - A `[` is an index only when it directly follows the previous expression with
    no space. `xs [0]` keeps its current reading as `xs` followed by a list
    literal, so no existing program changes meaning.
  - Index access is a postfix operation at the level of `.field` and chains
    with it: `grid[i][j]`, `rec.items[0]`, `xs[i].name`, `[1, 2, 3][0]`.
  - The parser expands it to a call of a callee name that no program can write
    (it contains `$`). The type checker and code generator replace the callee
    with the get function of the container type through one shared table and
    then treat the node as an ordinary call. Evaluation order, affine use, and
    capture analysis are those of a call without separate rules, and no new
    expression kind has to be handled by every pass over the syntax tree.
- **Option B (Rejected): do not consume the container when the element is a
  `Copy` type**
  - It matches the `.field` rule, where reading a `Copy` field leaves the record
    usable, and it would let `xs[0] + xs[1]` work on an immutable list.
  - Rejected because it makes two rules: index access would consume its
    container for some element types and not for others, and it would differ
    from the call it is documented to equal. The sugar keeps one rule: it is the
    function call. A binding that is read repeatedly is written `mut val`.
- **Option C (Rejected): return `Option<T>` for an out-of-bounds index**
  - Rejected because every read in an index loop would need a default or a
    `match`, even where the loop bound already guarantees the index, and the
    type would differ from `list_get` and `array_get`. A map lookup, where a
    missing key is normal, already returns `Option<V>`.
- **Deferred: a general mechanism for user-defined indexable types**
  - A form that user types adopt to define their own index operation would
    replace the closed table. The current form system cannot target generic
    types, so it cannot describe `List<T>` or `StringMap<V>`. The table of four
    container types is the whole feature until it can.
- **Deferred: indexing a `String`**
  - Whether `text[i]` selects a byte or a character is not decided, and
    `string_byte_at` already returns an `Option<Int32>` for a byte. A `String`
    index is a type error that points to `string_byte_at`.
- **Deferred: assignment to an index**
  - `xs[i] = value` is not part of this decision. `array_set` remains the way to
    replace an array element. *(Since 2026-11-21 arrays are immutable values and
    `array_set` returns a new array; see `LANGUAGE_SPECIFICATION.md` Section
    4.2.)*

### Normative Rules

1. `container[index]` is the call of the get function of the container type:
   `list_get` for `List<T>`, `array_get` for `Array<T, N>`, `smap_get` for
   `StringMap<V>`, and `imap_get` for `IntMap<V>`. No other type can be
   indexed.
2. Consumption and out-of-bounds behavior are those of the function call. There
   is no special case for the element type.
3. The map get function must be in scope; the compiler never imports it.
4. A `[` with no space before it, directly after an expression, is an index.
   `xs [0]` is not.
5. Index access is a postfix operation at the level of `.field` and chains with
   it and with other indexes.
6. The existing get functions stay and are not deprecated.

### Design Consequences

- An index loop reads `sum = sum + xs[i]`, and nested data reads left to right
  (`grid[i][j]`) instead of from the middle outward.
- A repeated read of a list needs `mut val`, as it does for the get function.
- Indexing a map yields an `Option<V>`, so `counts["auth"] ?? 0` combines with
  Decision 4.
- Errors name the index, the container type, and the expected index type. The
  reserved callee never appears in a diagnostic.
- The formatter keeps the presence or absence of the space before `[`, because
  that space decides the meaning.

---

## Decision 6: Bare Payload-Free Variants

**Decision date**: 2026-11-19

### Problem Statement

A variant with no payload had to be written with a unit object in front of it,
even where the value is all the line says:

```restrict
val level = () LogLevel::Info
(level == () LogLevel::Error) then { 1 } else { 0 }
val port = (found) then { 80 Option::Some } else { () Option::None }
```

The `()` carries nothing. It exists only because the constructor is a call
target, and a variant without a payload has no object to put before it.

### Considered Alternatives

- **Option A (Chosen): a payload-free variant is a value, written bare**
  - `Level::Info` is `() Level::Info`, and `Option::None` is
    `() Option::None`. The spelling with `()` stays valid, so existing code is
    unchanged.
  - A variant with a payload (`Level::Warn`, `Option::Some`, `Result::Ok`,
    `Result::Err`) is still only a call or pipe target. Written bare, it is an
    error that says a payload is needed and shows `value Level::Warn`.
  - A payload given to a payload-free variant (`x Level::Info`) is still an
    error.
- **Option B (Rejected): keep `()` as the only spelling**
  - Rejected because the noise sits on the most common variants (`None`, and
    every unit case of an enum).
- **Out of scope: make every constructor a first-class value**
  - Not part of this decision. Section 5.10 keeps constructors as call and pipe
    targets, which is what lets a bare payload-free variant be read as a value
    without a second meaning.
- **Proposed in the same set and not adopted: omit the braces of a `match` arm
  whose body is one expression**
  - `Some(n) => n + 1` was proposed alongside this change as another brevity
    measure. It is not adopted: every arm body stays a braced block, so an arm
    boundary is always marked by a symbol.

### Normative Rules

1. A payload-free variant of a user enum, and `Option::None`, may be written
   without `()` wherever a value is expected. It is the same value as the form
   with `()`.
2. The form with `()` stays valid.
3. A variant with a payload may be written only as the direct target of a call
   or pipe (`value Level::Warn`, `value |> Level::Warn`). Written bare it is an
   error. Constructors are not first-class values.
4. A bare `Option::None` gets its type the way `() Option::None` does: an
   expected `Option<T>` is required.
5. A payload given to a payload-free variant is an error, as before.

### Design Consequences

- The parser still reads `Level::Info` as a variant reference. It cannot see
  enum declarations, so the type checker and code generator treat a variant
  reference in value position as the constructor call with no payload, and the
  checker reports a variant that has a payload.
- Because constructors are not values, a bare variant never collides with
  another meaning of the same text.
- The formatter keeps both spellings as written.

---

## Decision 7: Several Values Open One Scope

**Decision date**: 2026-11-20

### Problem Statement

The name rule (`LANGUAGE_SPECIFICATION.md` Section 7.4,
`docs/NAME_LIFETIME_DESIGN.md`) lets a block use the names it receives any
number of times, and a `val` or a parameter is read several times by opening a
scope from it. A function that reads two or three values repeatedly at the same
time would have to nest one scope per value, because Decision 3 let an
anonymous scope take exactly one object and made `(a, b) |> { ... }` a syntax
error. Of the 31 functions in `std/` and `examples/` that re-bind a value as
`mut val` only to read it again, 18 read two or three values this way.

### Considered Alternatives

- **Option A (Chosen): an argument tuple opens one scope with one binder per
  value**
  - `(a, b) { |left, right| ... }`, and `(a, b) |> { |left, right| ... }` as its
    multi-line spelling. The same-line form is the base form, as for a scope
    opened from one value; the specification already defines the piped form as
    the same call.
  - No new syntax: it is the immediate application of a block with several
    binders, which the checker and code generator already supported.
- **Option B (Not chosen): nest one scope per value**
  - Works with no change, but the nesting depth grows with the number of
    values and the body moves to the right.
- **Option C (Not chosen): a focus name for tuples (`it.0`, `it.1`)**
  - Would make the argument tuple a value with positional fields, which
    Decision 3 and Decision 5 deliberately avoid.

### Normative Rules

1. `(v1, ..., vN) { |b1, ..., bN| ... }` with two or more values opens one
   scope. `(v1, ..., vN) |> { |b1, ..., bN| ... }` is the same expression.
2. The scope names exactly one binder per value. `it` is not available, and an
   unheaded scope or `{ || ... }` is a syntax error at the `{`.
3. The values are evaluated once each, left to right, before the body. Each
   binder has the type of its value.
4. The argument tuple is still not a value. Supplying a verb and opening a
   scope are the only things that can follow it.
5. A single parenthesized value followed by `{` on the same line opens the
   ordinary anonymous scope, as `value { ... }` does. Before this decision that
   position applied the argument to a brace block that had to evaluate to a
   function (`(x) { f }` meaning `f(x)`); that reading is removed. No program
   in the repository used it.

### Design Consequences

- Decision 3 rule 4 is revised: an argument tuple can open an anonymous scope
  when the scope names one binder per value.
- The parser change is local to the argument-tuple form. The type checker and
  code generator needed no change.
- The binders are received names under the name rule, so each can be used any
  number of times inside the scope.
- `() { ... }` (no values) is unchanged: the brace block there still has to
  evaluate to a function that is called with no arguments.

---

## Decision 8: `return` Leaves the Function; a Label Leaves One Block

**Decision date**: 2026-11-21

### Problem Statement

Every scope written `{ ... }` used to be a lambda, so `return` inside one left
only that scope. The handler style that the name rule is meant for opens a
scope from a value, checks it, and leaves the function early; that could not
be written. Making `return` leave the function from a scope raises the
opposite question: how to end only the scope early, which is what `return`
inside a `map` scope used to do.

### Considered Alternatives

- **Option A (Chosen): `return` always leaves the enclosing function, and a
  labelled `return` leaves one block, as in Kotlin**
  - `return@map value`, `return@match value`, and `return@name value` for a
    scope labelled `name@{ ... }`.
  - No keyword is added. The label says which block ends, so nested blocks
    need no rule about "the nearest scope of the right kind".
- **Option B (Not chosen): a new keyword for leaving a scope (`give`, `yield`,
  `leave`)**
  - Considered and set aside by the language author in favor of adding no
    keyword. `yield` also carries the generator meaning from other languages.
- **Option C (Not chosen): `return` leaves a verb's scope but leaves the
  function from a scope opened from a value**
  - The same `{ ... }` would give `return` two meanings.
- **Option D (Not chosen): no `return` inside a verb's scope at all**
  - Leaves `then`/`else` nesting as the only way to end a long scope early.

### Normative Rules

1. `return` leaves the nearest enclosing `fun`, `impl` method, or lambda
   expression. `then`/`else`, `match` arms, plain blocks, and scopes opened
   from values do not stop it. Nor do `break` and `continue` stop at them.
2. A scope opened from values is a block that runs in place, not a function
   value.
3. `return@label value` ends the innermost enclosing block with that label and
   gives it `value`. Labels: the verb's name for the scope of a scoped verb
   clause, `match` for a `match` arm, and an explicit `name@{ ... }` on any
   scope written in block form.
4. `@` appears only in `return@label` and `label@{`, with no spaces. A label
   does not cross a `fun`, method, or lambda expression.
5. A lambda expression `|x| ...` is a function value: `return` inside it
   leaves the lambda.

### Not Implemented

- `return` inside the scope of a scoped verb clause is defined by rule 1 to
  leave the enclosing function. The verb has to be unwound, and WebAssembly as
  used here has no exception mechanism, so the runtime protocol is still to be
  designed. The compiler rejects such a `return` until then, so that no code
  is written against a different meaning.
- For the same reason a labelled `return` cannot leave a block from inside a
  verb's scope that lies between it and the target.

### Design Consequences

- A scope opened from values allocates no closure. `return@label` to such a
  scope or to a `match` arm is a branch inside the function; to a verb's scope
  it is a return from that scope's own function.
- The one existing use of `return` inside a verb's scope in the repository was
  a test, which was rewritten.

