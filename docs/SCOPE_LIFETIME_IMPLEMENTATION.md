# Uniform scope lifetimes

Ported onto `main` at `235c0e1`, after `return`, `break`, `continue`, `??`,
indexing, short-circuit `&&`/`||`, scoped verb clauses, and the standard
library growth. This work does not implement B2 async.

## Rules

Every execution of a function, lexical block, or callable body introduces a
logical lifetime. Defining a callable does not execute its body. An invocation
and each loop iteration have distinct lifetimes, including recursive calls.
Affine use and temporal capability checks remain separate rules.

An outer value passed into a scope retains its storage lifetime. New temporary
allocations end with that execution. A returned value and any replacement of
an enclosing mutable binding survive in the enclosing execution: recursively
preserve their reachable data (records, collections, strings, variants, and
closure environments), then reclaim the remaining allocation suffix.

## Implemented lowering

Use an arena cursor checkpoint per executing scope, stored in Wasm frame
locals. On normal exit, type-directed copying collects surviving new data
into reusable scratch storage, rewrites only pointer fields, and compacts it
at the checkpoint. Forwarding preserves sharing. Outer and static pointers
are unchanged and never visited, whatever their type (see below). Scratch storage is shared across exits, never across a running
callback: exits do not invoke source or host functions. No physical arena is
reserved for every pair of braces. `with Arena` follows the same value rules.

Enclosing mutable bindings are additional roots. Immutable bindings, captured
variables, and lexical locals that end with the scope are not roots. A
discarded block result is not a root. Returning heap values must not be
rejected merely because they were created inside. A `fold`'s input list and
reducer closure are evaluated before its checkpoint, so they are older than
every pass and are not roots; its accumulator is. Context fields have distinct
lexical storage; all initializers see the enclosing environment, while completed
initializer values remain live until the context body takes over their bindings.
Later contextual types are propagated through aliases and branch results;
an unknown return/capture layout fails closed instead of treating an i32
pointer as an integer. Deferred callable specialization retains its own ABI
inference and lexical precedence.

One scratch data region and two forwarding regions are reserved per module,
each arena-sized. The four-byte minimum allocation bounds forwarding capacity
for arena objects. A forwarding-capacity failure traps instead of overwriting
memory. Active enclosing bindings remain conservative roots; no last-use
collection or speed improvement is promised. Instrumentation reports active
arena live/peak bytes separately from scratch and persistent Component memory,
and logical scope exits separately from physical arena resets.

Core and synchronous B1 boundary representations remain unchanged. Component
adapters still copy boundary values and manage own/borrow resources separately.
Uncaught traps do not run Wasm epilogues: discard the instance. Normal
`Result::Err` is an ordinary value and receives normal cleanup.

## Cost of an exit: the old-objects-do-not-point-at-new-ones invariant

Heap objects are not modified after they are initialised. There is no
exception: since arrays became immutable values (2026-11-21), `array_set`
allocates a new array, copies the old one, and stores the new element in the
copy. Every pointer an object holds therefore refers to storage that existed
when the object was created, so an object that is older than a scope (below the
scope's checkpoint) cannot point at an object created inside that scope. Exit
code returns such an old pointer unchanged and never walks its children, so the
cost of an exit depends on the data the scope created, not on the live data
around it. `src/codegen/scope_lifetime.rs` repeats this section at the top of
the file.

Operations that write a pointer into an existing object (surveyed 2026-11-20 by
listing every runtime function that contains a store and the stores that
generated code emits outside a fresh allocation):

| Operation | Where | Can an old object gain a new pointer? |
| --- | --- | --- |
| `array_set`, `array_set_i64`, `array_set_f64` | runtime | No. Each allocates a new array, copies the argument, and stores into the copy. Until 2026-11-21 `array_set` on an array of heap values wrote into its argument and was the only exception. |
| `list_append`, `list_prepend`, `list_concat`, `list_tail`, `list_head`, `list_reverse`, `tail`, `string_*`, `range_to_list`, `__restrict_make_*`, display forms | runtime | No. Each writes an object it has just allocated, with no scope exit between the allocation and the store. |
| `map` / `filter` output lists | generated loop | No. The list is allocated before the loop, but a callback's scope has ended before its result is stored, and every callback checkpoint lies above the list. |
| Record, list, array, variant, closure literals; `clone`; `freeze` | generated code | No. They initialise a new object; a field that contains a scope stores the value after that scope has ended. |
| Closure environments, `mut val` captures | generated code | No. Captures are copied when the closure is created. |
| `with` / context fields, `fold` temporaries | Wasm locals | Not objects. |
| `register_resource` | runtime | Writes a global list head, not a heap object; experimental temporal cleanup fails closed. |
| Host imports | host | Write into buffers allocated for them. |

Every type is handled alike. Until 2026-11-22 a type whose contents are not
visible in the type (a function value, a temporal type, an unresolved type)
was treated as "may hold an updatable pointer" and took slower paths: in-place
traversal of old objects, extra roots, and compaction on every pass of a loop.
Each case was checked and found unnecessary, and the machinery
(`type_may_hold_updatable_pointers`) was removed:

- a closure environment is written once, when the closure is created, and the
  checker rejects assignment to a captured `mut val`; a young closure is
  promoted by a dispatcher on its table index that uses the capture types
  recorded when the lambda was generated;
- a temporal value is the record of its base type at run time and is never
  written after creation;
- a type whose layout the compiler cannot determine has no promoter, so a value
  of that type that must be preserved is a compile-time error, never a guess.

So:

- every promoter starts with the `is_inner` test and returns an old pointer at
  once;
- a child that is an old pointer is left alone by a check inside the parent's
  promoter, without calling the child's promoter;
- only `mut val` bindings of the enclosing function are roots; an immutable
  binding or a captured variable points at older storage and cannot be
  reassigned;
- an inline reducer or callback whose body cannot allocate runs without a
  per-iteration checkpoint.

**Anyone who adds a runtime operation or generated code that writes a pointer
into an existing object breaks this invariant, and there is no slower path to
fall back on. Such an operation must allocate a new object instead.** Otherwise
a scope exit can reclaim storage that an older object still points to. The
tests that guard the promotion of young closures are in
`tests/cases/closures_survive_scope_exit.rs`; they fail when the closure promoter
returns its pointer unchanged or skips the captures. The tests that
guard the promotion of a newly built array out of a scope are `array_*` in
`tests/cases/test_scope_cost.rs`,
`heap_replacements_of_an_outer_array_survive_inner_scope_exit_and_leave_the_original`
in `tests/cases/test_scope_lifetimes.rs`, and `tests/cases/arrays_are_values.rs`;
they fail when the array promoter returns its pointer unchanged or skips the
array's children.

## Shortcuts at an exit (2026-12-02)

Each shortcut follows from the invariant above. It changes how much work an
exit does, never what survives.

- **Tail scopes merge.** A `then`/`else` branch, a `match` arm, a `{ }`, or a
  lambda body whose value is the value of the scope around it, with nothing
  after it there, has no checkpoint and no exit of its own. The enclosing
  scope's exit reclaims the same storage and promotes the same value once.
  Early exits are unaffected: they reclaim to the checkpoint of the function,
  loop, or labelled scope they leave.
- **Old survivors skip the copy.** When the result and every root lie below the
  scope's mark, the exit only moves the cursor back.
- **A lone new string stays put.** When the result is a `String` at the mark
  and nothing else was allocated after it, it is already where promotion would
  put it.
- **Payload-free variants are static.** `Option::None` and every payload-free
  enum variant is one object per tag in a data segment below every arena, so
  it is never allocated and always old.

Measured with wasmi instruction counts: a `first_some` miss over 300 strings
went from 177,563 to 15,242 (a `while` loop takes 14,914), and a `map` block
building strings from 105,158 to 36,454. Scope exits per element in
`first_some` went from 5 to 2.

## Dependencies on the type checker

The scope-exit code relies on rules that the type checker enforces. A change
to one of them is a change to memory reclamation, not only to the surface
language.

| Checker rule | Where | What scope exits rely on | If the rule is relaxed |
| --- | --- | --- | --- |
| Assignment to a captured `mut val` is rejected | `lookup_var_for_assignment` in `src/type_checker.rs` | A captured variable is not a root: it holds the value it had when the closure was created, which is older than every scope in the closure body. `first_some` also relies on it: its loop has no roots at all (`generate_first_some_call`), because a callback cannot make an enclosing binding hold a value a pass created | Captured variables must be roots again (`begin_scope_lifetime_if`). Dropping them cut the instructions of `until` and `fold` loops whose body allocates by 20 to 45 percent (2026-11-22), so restoring them costs about that much. If the assignment is also meant to be seen through the closure, the environment is written after its creation, which breaks the invariant above and needs a new design. |
| A value is never written after it is initialised (arrays are values, `array_set` returns a copy) | the runtime and every builtin | Old objects are never visited | There is no slower path left; such an operation would have to allocate a new object. |

The first rule is pinned by the last two tests of
`tests/cases/closures_survive_scope_exit.rs`; their failure message points here.

## Deferred compaction in accumulating loops

A loop such as `names = (names, x) list_append` replaces an outer binding on
every pass with a new value that contains the old one. Compacting after every
pass copies all of the live data each time. A `while` loop therefore decides at
the end of each pass (the end of the body, and `continue`), in
`emit_loop_iteration_end`:

1. No root needs copying: the cursor goes back to the loop's mark.
2. Otherwise, at run time:
   - If every root points below the pass's mark (`B`), the pass replaced no
     surviving value, so the cursor goes back to `B`.
   - If a root was replaced, the new value is above `B`. It is left where it is
     until the storage allocated since the last compaction is at least half of
     what was free after it (`pending * 2 >= room`, with `live_end` the cursor
     after the last compaction). Then the loop compacts to its own mark `L`,
     copying everything the roots reach above `L`, and records the new cursor
     in `live_end`. The condition bounds the extra room a deferred loop uses to
     half of the free space, and amortises the copy over the data allocated
     since the last one.

After a deferred pass, live data and garbage are mixed between `L` and the next
pass's mark. A replaced root then lies below the next `B`, so the next pass sees
it as old unless that pass replaces it again. This is safe because skipping an
exit only delays reclamation: the loop's own exit after the loop, and every
`break`, compacts to `L` with the same roots. A single pass that allocates more
than half of the free space can exhaust an arena that compacting every pass
would not; with the default 4096-byte arena and a small live set, a pass needs
to stay under about 2 KiB. Loops whose only roots are scalars or that replace
nothing never leave the cursor above their pass mark, so their peak is unchanged;
a loop that keeps replacing a heap-valued outer binding can reach about half the
arena (the high-water mark in `--instrument-memory` grows accordingly).

`fold` over a list follows the same rule since 2026-11-22: its accumulator is
the only root, each pass has its own mark, and compaction is deferred in the
same way, with one compaction after the loop. A `fold` that builds a string or
a list can therefore reach a higher peak than before (about 14% for a
100-item string build in an 8 KiB arena). `fold` over a range has no per-pass
scope.

Copying a new list or array copies the block at once and then visits only the
children that are new (length read once, addresses advanced by addition); an
old child is neither called nor written back. The forwarding entries that keep shared objects shared are found
through an open-addressing index (one arena-sized region), so one compaction
costs time proportional to the live data rather than to its square.

## Early exits

`return`, `break`, `continue`, the `?? return`/`?? break`/`?? continue` forms
(which expand to a `match` whose `None` arm leaves early), and exits inside the
right operand of `&&` and `||` skip the exit code of the scopes between the exit
and its target. That is safe, and the target's own exit code now runs before the
branch, so the skipped storage is still reclaimed.

Safety of a skipped inner exit. Exit code runs only between
`__restrict_scope$prepare` and `__restrict_scope$finish`, and nothing in
between runs source code, so a branch can never land in the middle of it and
the scratch and forwarding state is always either idle or about to be
re-initialised by `prepare`. A skipped exit leaves its allocations above the
cursor of an enclosing scope. Those bytes are unreachable from live data except
through bindings that the enclosing exit treats as roots, and the enclosing exit
(or, failing that, a later one) compacts to a mark below them. Skipping can
therefore leak storage until some enclosing exit runs; it cannot overwrite live
data or leave a dangling pointer.

Reclaiming at the exit. The code generator keeps a stack of exit targets
(`exit_scopes`), saved and replaced around every function and callable body:

- the body of a function or callable registers a `Function` target with its
  checkpoint and source result type;
- a `while` loop registers a `Loop` target with the checkpoint taken before the
  loop.

`return value` evaluates the value, runs the innermost function target's exit
(only the value survives; every scope nested inside, including loop iterations
and `with` blocks, ends with it because its storage lies above the function's
checkpoint), then resets the entry-point arena if the function owns one and
returns. `continue` runs the loop target's exit with no result, so only
bindings that were active when the loop began survive, and then branches to the
loop head. `break` branches to `$while_break`; the loop's exit after that label
reclaims the iteration. If the type of a returned value cannot be determined,
code generation fails with `CannotInferType` rather than guessing a layout.

`with Arena` and temporal blocks no longer allocate a physical arena of their
own, so no arena unwinding is needed on an early exit; they are ordinary scopes.

## Exit code that is not emitted

A scope whose code provably allocates nothing takes no checkpoint and emits no
exit code. This covers literals, reads of bindings, arithmetic and comparison on
scalars, assignments, conditionals, loops, matches, and calls to non-generic
program functions with a scalar result (which reclaim their own scope). Any
other call, constructor, string, or collection operation counts as allocating.
The analysis only decides whether a scope has code; a conservative answer costs
size, and a skipped scope leaves its storage to the enclosing exit.

A scope that allocates but whose result and active bindings contain no heap
data (nothing needs relocating) still takes a checkpoint but exits by writing
the cursor back, without `prepare`, copying, or `finish`.

## Verification

Run locally on 2026-11-20, on top of `main` at `235c0e1`:

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` | Passed |
| `cargo clippy --workspace --locked --all-targets -- -D warnings` | Passed |
| `cargo check -p restrict_lang --locked --target wasm32-unknown-unknown --lib` | Passed |
| `cargo test --workspace --no-fail-fast` | 2222 passed, 0 failed, 16 ignored (plus the 2 explicit ignored example gates below) |
| `test_release_example_hygiene::standalone_release_examples_compile_through_cli` (ignored gate) | Passed |
| `test_release_example_hygiene::vscode_release_examples_compile_through_cli` (ignored gate) | Passed |
| `node scripts/smoke-web-runtime.mjs` | Passed |
| `mdbook build docs` | Passed |

The test total covers the whole workspace, including the scope-lifetime
regressions in `tests/cases/test_scope_lifetimes.rs` and the early-exit and cost
regressions in `tests/cases/test_scope_early_exit.rs`, and the exit-cost,
`array_set` and root-narrowing regressions in `tests/cases/test_scope_cost.rs`.

Scope fixtures first parse with no remaining input, typecheck, generate WAT,
encode and validate Wasm, then execute in wasmi. The temporary-list loop makes
1000 calls with a peak below 256 bytes in the default 4096-byte arena; repeating
host calls also succeeds. Nested returned heap graphs survive subsequent
pressure. Tests cover recursive frames, mapped strings, heap fold replacement,
closure captures, explicit Arena and temporal blocks, context initializers,
outer mutable bindings and aliased outer arrays, unannotated Result context,
and synchronous same-export host re-entry. The growing-live-string fixture
traps with exhaustion code 1, then discards its instance. Affine repeated-use
rejection and experimental destructor-stub rejection are also tested.

Early-exit fixtures run with the default 4096-byte arena for thousands of
iterations or calls, in optimization levels `None` and `Release`, with memory
instrumentation off and on, and instrumented runs must leave the arena empty
after every host call. They cover `continue`, `break`, and `return` from loops,
nested blocks, `with Arena` and context scopes and callables, `??` with each of
the three exits, exits in the right operand of `&&` and `||`, indexing, `match`
bindings, bare variants, anonymous scopes and scoped verb clauses, `std.map`,
`std.string`, and `std.list` calls in loops, generic functions, closures,
recursion, and program functions that shadow builtins. Four fixtures (a
`continue` on every iteration, a `?? continue` on every iteration, and a
`return` from a loop or from nested scopes in 40 calls evaluated in one
expression) leave nothing else to compact after the exit, so they trap on a
4096-byte arena if an exit skips its cleanup; they fail when early-exit cleanup
is disabled and pass with it. The suite also checks that scopes that cannot
allocate emit no exit code.

Review regressions cover inline and named fold inputs with aliased heap-backed
array elements, a reducer-only captured graph, and map/filter controls. These
run in raw/release modes with instrumentation both off and on. Context coverage
includes same-name and different-ABI shadows, nested bindings, simultaneous
initializer lookup, escaping closures, captured-name restoration, generic
specialization, and compiler-storage/source-name collisions.

### Benchmarks

`restrict_bench` (release build, Apple M5 Pro, single run; timings are
informational) against `benchmarks/baselines/core-wasm-v0.1.0.json`. The
regression policy requires identical artifact hashes, so the comparison fails
by construction; the baseline was not updated.

| Workload | Raw Wasm bytes | Raw zstd bytes | Release Wasm bytes | Release zstd bytes | Median ns (baseline, two runs) | Peak arena bytes |
| --- | --- | --- | --- | --- | --- | --- |
| scalar-loop | 30792 -> 31371 | 6984 -> 7319 | 1413 -> 1292 | 762 -> 743 | 94667, 103417 / 70334 | 0 -> 0 |
| recursive-fibonacci | 31540 -> 31967 | 7105 -> 7403 | 2158 -> 1885 | 866 -> 827 | 3572208, 4605708 / 4688417 | 0 -> 0 |
| record-loop | 31645 -> 32206 | 7163 -> 7507 | 2467 -> 2321 | 1068 -> 1081 | 486125, 656042 / 658208 | 80000 -> 8 |
| collection-pipeline | 33874 -> 34304 | 7596 -> 7983 | 4738 -> 5170 | 1519 -> 1898 | 482041, 1680167 / 1693875 | 86400 -> 432 |

The baseline file was generated at source revision `d05505a`, not at `235c0e1`,
so differences include unrelated changes to `main` since then (for example, the
release sizes of three workloads are below the baseline); this document cannot
separate the two. The comparison needs a baseline built from `main` itself.

After the invariant-based change, `restrict_bench` (minimum of three runs on a
noisy machine) gave `scalar-loop` 77959 ns, `recursive-fibonacci` 4660792 ns,
`record-loop` 665125 ns, and `collection-pipeline` 548709 ns. In wasmi fuel
(executed instructions), a loop of 2000 temporary strings beside a live
`List<String>` costs 644479 instructions whether the list has 10 or 1600
elements; building a list of 1600 strings still copies the new list at every
exit (about 55 million instructions) because that list is new data. Deferred
compaction (below) later reduced that build to about 0.32 million instructions
for `List<String>` against 0.20 million for `List<Int32>` (n = 1600).

Exit code was the main cost. Before the no-allocation and cursor-only exits
described above, the same build measured `scalar-loop` at about 3.5 ms,
`recursive-fibonacci` at about 60 ms, `record-loop` at about 5.9 ms, and
`collection-pipeline` at about 4.8 ms, because every loop condition, loop
iteration, and branch ran `prepare` and `finish`. A function that adds two
integers emits no scope code. A function that builds a list but returns an
`Int32` gains six instructions (a checkpoint and a cursor store). A function that
returns a `String` gains about ten lines (checkpoint, `prepare`, one promoter
call, `finish`) plus a shared promoter helper. A module with scopes also carries
the scope runtime (seven helper functions and three reserved arena-sized
regions); release builds remove the runtime when nothing uses it.

These changes do not implement context requirements, transitive operation
restrictions, or TAT host resource cleanup.

Workspace tests include rich/scalar/resource/generic Component paths and both
Rust/Restrict producer-consumer directions. Sixteen workspace cases remain
intentionally ignored by the existing harness; the two distribution-example
gates are run explicitly (see the table). The web smoke uses the checked-in
browser compiler, so it verifies that artifact's existing behavior, not the new
source implementation. The wasm32 check verifies portability; a new browser
compiler distribution still requires rebuilding and testing before publication.
