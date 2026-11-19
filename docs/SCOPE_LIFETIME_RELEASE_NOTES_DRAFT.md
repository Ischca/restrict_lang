# Release notes draft: scope lifetime management

Status: development branch; no release version, tag, upload, or publication.

Restrict now uses each executing scope as a lifetime unit. Temporary data ends
with its execution, while returned values remain usable in the enclosing
execution. This applies to ordinary functions and blocks, recursive calls,
scoped callbacks, and context bodies. No explicit arena block or ordinary-value
lifetime annotation is needed.

Returned records, strings, collections, variants, and closure captures retain
their reachable data. While iterations and fold reductions also reclaim old
replacement state. The compiler shares physical arena storage between scopes;
it does not reserve a new fixed-size arena for every pair of braces.

This implements the storage aspect of Restrict's original scope-centered
idea. It does not restore removed historical syntax or claim that every
historical first-class-scope operation has shipped. Affine reference-use rules
remain independent. Rust-style ownership/borrowing is not added.

`with Arena` now permits useful heap-backed results. The synchronous Core and
B1 Component interfaces remain unchanged; Component `own`/`borrow` and resource
destruction are boundary contracts, not the ordinary-value storage model.

## Limits and compatibility

- Arena capacity still limits genuinely live data. Uncaught traps do not unwind
  Wasm epilogues; inspect diagnostics and discard the instance.
- Active enclosing bindings are conservative roots until their scope ends.
  Last-use collection is not promised. Type-directed compaction adds copying;
  no speedup is claimed before fresh benchmark measurements.
- Three arena-sized scratch/forwarding regions are reserved per module.
  Existing live/peak metrics exclude this reservation and persistent Component
  storage. `__restrict_scope_exit_count` separates logical cleanup from the
  unchanged physical arena-reset counter.
- Experimental TAT File/Database/Transaction cleanup stubs fail closed. They
  did not implement real host destruction; checked synchronous B1 resources
  continue through their existing adapters.
- `return`, `break`, `continue`, and the `??` early-exit forms reclaim the scope
  they leave before branching, so a loop that exits early on every pass runs in
  bounded storage. Scopes whose code cannot allocate emit no exit code, and a
  scope with no surviving heap data exits by moving the arena cursor back.
- Postfix `?`, async suspension/cancellation, arbitrary raw pointers, and a
  source cycle-construction API are not implemented by this change.

## Publication checklist

Formatting, clippy, the workspace tests (including the scope-lifetime and
early-exit regressions), wasm32 source checking, both distribution-example gates,
the web runtime smoke, and the documentation build have passed. The benchmark
regression policy requires identical generated artifacts, so it fails against
`benchmarks/baselines/core-wasm-v0.1.0.json` by construction; the baseline has
not been regenerated. See [implementation evidence](SCOPE_LIFETIME_IMPLEMENTATION.md).

Review the scope implementation and its measured memory behavior; choose the
release version and compatibility wording; rebuild the browser compiler from
this source; rerun distribution/Component gates for that artifact; and obtain
publication authorization before push, merge, tag, release, or blog publication.

The already published v0.1.0 binary does not contain this implementation.
