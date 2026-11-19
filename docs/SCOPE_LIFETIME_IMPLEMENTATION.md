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
are unchanged. Outer composite graphs are traversed in place so an inner
execution can store a new heap-backed array element without losing its data.
Forwarding also records visited outer objects to avoid revisiting aliases
after pointer fields have been rewritten. Scratch storage is shared across exits, never across a running
callback: exits do not invoke source or host functions. No physical arena is
reserved for every pair of braces. `with Arena` follows the same value rules.

Enclosing mutable bindings are additional roots. Lexical locals that end with
the scope are not roots. A discarded block result is not a root. Returning
heap values must not be rejected merely because they were created inside.
Fold also retains its input graph and reducer closure at each iteration exit,
including values held only in compiler temporaries. Context fields have distinct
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
| `cargo test --workspace --no-fail-fast` | 2195 passed, 0 failed, 16 ignored (plus the 2 explicit ignored example gates below) |
| `test_release_example_hygiene::standalone_release_examples_compile_through_cli` (ignored gate) | Passed |
| `test_release_example_hygiene::vscode_release_examples_compile_through_cli` (ignored gate) | Passed |
| `node scripts/smoke-web-runtime.mjs` | Passed |
| `mdbook build docs` | Passed |

The test total covers the whole workspace, including the scope-lifetime
regressions in `tests/cases/test_scope_lifetimes.rs` and the early-exit and cost
regressions in `tests/cases/test_scope_early_exit.rs`.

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

Exit code is the main cost. Before the no-allocation and cursor-only exits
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
