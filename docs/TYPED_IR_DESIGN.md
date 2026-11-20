# Typed IR and Optimization Pipeline Design

This document defines the internal pipeline direction for Restrict. It is not a
public language reference. The language specification remains the source of
truth for syntax and v0.0.1 semantics.

## Pipeline

The target pipeline is staged:

```text
AST
  -> Checked IR
  -> Layout IR
  -> Wasm MIR
  -> Optimized Wasm MIR
  -> WAT/Wasm
```

The current compiler still lowers function bodies mostly from AST. Checked IR is
now authoritative for the first production boundary: finalized top-level
function parameter/source types, parameter representations, return/source type,
and return representation. It is also authoritative for the second boundary:
the type of an expression inside a function body (see "Checked Expression
Types Handoff"). Remaining IR work continues one boundary at a time.

The current IR foundation includes a read-only Checked IR builder. It constructs
function signature IR, normalized Apply sites, and a flat `TypedExpr` skeleton
from checked expression facts after type checking. Production CLI, browser, and
LSP compile paths build it from the exact resolved AST and checker, then call
`WasmCodeGen::generate_checked`. `WasmCodeGen::generate` remains a legacy
compatibility path for tests and embedders that have not supplied Checked IR.

## Why Restrict Needs Its Own IR Shape

Restrict should not treat OSV as a parser-only surface. OSV gives the source
language a natural value-flow order:

```restrict
value |> transform |> summarize
```

For A-layer type inference, this order is not the solving order. The constraint
solver remains order independent. For B-layer ownership, the order matters:
values are evaluated and consumed from left to right.

The IR should therefore preserve two facts at once:

- finalized type facts from A-layer inference
- affine/resource flow facts from B-layer validation

## Checked IR

Checked IR records source-level semantics after type inference has completed.
Every expression node should have:

```text
ExprId
FinalType
ValueRepr
FlowSummary
TypedExprKind
```

`FinalType` must not contain `InferVar` or `Projection`. Those are A-layer
implementation details and must not pass into codegen or layout selection.

The current builder creates a flat shadow list of `TypedExpr` entries for AST
expressions that the type checker has already checked. This list is not yet an
authoritative typed tree. It is the first bridge from finalized type facts into
the IR layer, allowing layout selection and later local optimization work to
stop depending on ad hoc AST/type-checker queries one feature family at a time.
Facts that still contain `InferVar` or `Projection` are deliberately not
materialized as `TypedExpr` entries.

The `ApplyIr` values inside that shadow list are shared with normalized apply
site metadata through builder-local `ExprId`s, so source-level call surfaces can
be validated without regenerating placeholder value IDs. The `ValueId`s remain
placeholders for validation and migration tests. They must not be treated as the
final flow graph until stable `BindingId` assignment and the shadow affine
verifier are in place.

During the read-only shadow stage, builder-local `ValueId`s must still be
internally coherent. An `ApplyIr` result must be the value produced by its
matching `TypedExpr`, and apply argument IDs should refer to values already
produced by child shadow expressions. The callee `ValueId` may still be a
synthetic placeholder, but top-level function callees now carry builder-local
`callee_provenance` with the source name, declared type parameters, finalized
declaration signature, return representation, and monomorphic status. Function
values, immediate lambdas, and method-resolution calls remain value-based until
their symbol and receiver identities are represented explicitly. These IDs and
callee facts are provenance links for builder validation and migration tests;
they are not stable `BindingId`s, ownership authorities, region capabilities,
ABI handles, or cross-build identities.

The builder also assigns builder-local `BindingId`s for parameters and simple
identifier bindings such as `val alias = value` or `mut val alias = value`.
Identifier expressions that resolve through this shadow scope are emitted as
`TypedExprKind::Binding`. Complex pattern bindings are not decomposed at this
stage; names introduced by those patterns are installed only as shadow barriers
so later identifier expressions do not accidentally resolve to an outer binding
with the same name. These IDs are useful provenance for diagnostics and
optimization reports, but they are not yet authoritative symbol identities or
rewrite handles.

A read-only shadow invariant validator runs after Checked IR construction. It
only checks builder-local provenance: each `NormalizedApplySite.expr_id` must
point to a `TypedExprKind::Apply` with the same `ApplyIr`, `TypedExpr.value`
must be that `ApplyIr.result`, and the expression's `FlowSummary` must record
that result as produced. For each Apply expression, `FlowSummary.uses()` must
cover `ApplyIr.args` one-for-one in OSV/evaluation order with events at the
Apply `ExprId`; top-level callee placeholders are not treated as ownership uses.
Passing this validator makes only finalized top-level function signatures valid
for the strict codegen handoff. It does not make the shadow expression list the
function-body source of truth, a stable `BindingId` graph, or an ownership
authority.

### Function Signature Handoff and Lowering Readiness

Checked IR also reports a read-only lowering-readiness summary for each
function: whether the source declaration was exported, which type parameters and
temporal constraints were declared, parameter and return `HostAbi` values, the
current body result `ValueId`, required layout descriptors, and separated
readiness for internal lowering versus v0.0.1 host ABI eligibility.

The strict handoff revalidates these summaries, requires a one-to-one mapping
between source and Checked IR top-level functions, and rejects stale parameter,
return, representation, export, type-parameter, or temporal-constraint facts
before emitting WAT. It also binds the facts to the exact resolved source
structure and `NodeId` sequence (equal clones are accepted), so an unannotated
body cannot be paired with return facts inferred from a different AST. A
private construction seal also rejects mutation or transplantation of the
public inspection fields before the strict handoff. Codegen registers and emits
top-level function headers from `CheckedParamIr.repr` and
`CheckedFunctionIr.return_repr`; inferred generic specializations consume the
checked source result rather than re-inferring the declaration body.

This does not authorize a new host-visible ABI surface. `HostAbi::Unit` and
`HostAbi::Scalar` remain the only v0.0.1 host-exportable shapes. Composite,
generic, closure/function-value, temporal, or unfinalized types stay
internal-only unless a future host adapter explicitly defines otherwise.

Function bodies, Apply lowering, ownership effects, record offsets, builtins,
and impl methods remain on the legacy AST path. In particular, builtin Apply
sites retain concrete checked argument/result facts but do not copy symbolic
associated-type declarations such as `C.Item` into `FinalType` provenance.
Checked IR controls only the source top-level signature boundary in this stage.

### Checked Expression Types Handoff

Code generation used to answer "what type is this expression" by inferring it
again from the syntax. The two answers could differ, and every difference was
a defect: a bare integer literal judged `Int32` where the checker had settled
on `Int64`, a call resolved by name where a local alias shadowed it, a lambda
parameter guessed where the checker knew the container type.

Checked IR now carries the checker's finalized expression types in a sealed
table keyed by AST `NodeId`. It is separate from the shadow `TypedExpr` list,
which uses builder-local `ExprId`s and does not cover `impl` methods; the table
covers every checked expression, including those in `impl` methods, lambdas,
and top-level bindings. `generate_checked` hands the table to code generation
for the duration of one generation. The legacy `generate` path has no table.

The three entry points `infer_expr_type`, `infer_expr_source_type`, and
`infer_expr_source_type_with_bindings` ask the table first. They fall back to
the legacy syntax-directed inference only on a miss:

- no table (legacy path)
- a synthesized node (`NodeId::DUMMY`)
- no recorded fact (for example a variant constructor callee, or a bound
  lambda whose parameter type was still an inference variable when recorded)
- a fact that mentions a type parameter and cannot be made concrete (see
  "Generic bodies" below)
- a fact with no source-type form (an array whose length is internal-only)

A miss never produces a default type. There is no exclusion by expression
kind. The rule that makes this sound is that emission and inference share one
answer: the code emitted for a node leaves that node's checked type on the
stack. The integer literal emitter therefore takes its width from the same
entry point instead of from the literal's value. A consumer may still request
a width explicitly through `generate_expr_with_wasm_type`.

Two conditions keep the table trustworthy, and both are enforced:

- `NodeId`s of the source program are unique. Building Checked IR and the
  codegen handoff reject a program that numbers two expressions alike. Any
  code that splices separately parsed declarations into one program must
  renumber the result before type checking.
- A fact describes the node it is keyed by. Code generation must give a node
  it synthesizes `NodeId::DUMMY` rather than reuse the id of the node it
  replaces, unless the two have the same type by construction.

#### Generic bodies

Inside a generic function the checker records types that mention the
function's type parameters, such as `Option<T>`. They become concrete once
code generation knows which specialization it is producing. While a
specialization is generated, a scope record holds the `NodeId` range of the
function's body together with the substitution in force. A fact that mentions
a type parameter is read through the innermost scope whose range contains the
node. A result that still mentions a type parameter is a miss.

The range condition is the safety rule. Type parameter names repeat across
functions, and one specialization can be generated in the middle of another,
so a substitution must only ever be applied to nodes of the function it
belongs to. Numbering is dense and pre-order, so the body of one declaration
is a contiguous range that contains no node of another.

The specialized body also has the function's type parameters substituted in
every type written inside it: binding annotations, lambda parameter
annotations, and cast targets. These are the only positions where a body can
name a type, and a body cannot declare type parameters of its own. The
rewrite changes `Type` fields only, so the `NodeId`s that the facts and the
scope range rely on stay the same.

Not covered: `impl` and `takes` methods that are generated directly rather
than through a specialization, and the two prelude builtins generated without
a substitution. A type parameter there remains a miss.

The legacy inference functions remain as the miss path. They can be removed
family by family as the miss cases above are closed.

## Apply Normalization

The following source surfaces should converge to one IR shape:

- `value |> function`
- `(a, b) function`
- `() function`
- named function value call
- parenthesized function value call
- immediate lambda call
- method-resolution call

The IR node is:

```text
Apply {
  flavor,
  callee,
  callee_provenance,
  args,
  result
}
```

`flavor` is retained for diagnostics and source reconstruction.
`callee_provenance` separates top-level function symbols from value callees
without changing ownership flow: top-level symbols are not recorded as argument
uses, and value callees do not become direct calls until a later authoritative
symbol graph and closure representation exist. Neither field should create
separate type-inference or codegen semantics unless the source form actually
requires it.

## A-Layer Boundary

A-layer inference may use:

- `InferVar`
- associated type `Projection`
- `Constraint`
- `Substitution`
- delayed lambda replay
- built-in `Container` adoption

The IR builder boundary must finalize these into ordinary types. If an
unresolved inference value reaches IR construction, this is an internal compiler
error or a user-facing inference error before codegen.

## B-Layer Flow

B-layer flow is not a constraint bag. It is environment threading:

```text
FlowEnv -> expr -> FlowEnv
```

Initial IR support can mirror the existing affine behavior through use events:

```text
UseEvent {
  value,
  kind: ReadCopy | Move | BorrowShared | BorrowMut | Drop,
  at: ExprId
}
```

The current shadow builder records Apply argument uses in OSV/evaluation order.
For example, `(a, b) f` records uses for `a` then `b`, `value |> f` records the
left-side object as the single argument use, and `() f` records no argument
uses. Scalar and unit arguments are `ReadCopy`; composite reference and closure
arguments are `Move` until a later borrow/copy analysis proves a narrower
effect.

Later, this becomes the authoritative place for:

- branch and match residual environment merge
- record field move tracking
- freeze and clone effects
- context availability
- arena escape validation
- gated temporal cleanup

## Layout IR

Layout IR chooses internal representation without exposing host ABI. It attaches:

```text
ValueRepr
LayoutId
LayoutDescriptor
HostAbi
Region
```

The key rule is separation: `HostAbi` is the export contract, while
`LayoutDescriptor` is compiler-owned internal machinery.

Within one checked IR build, `LayoutTable` canonicalizes identical lowerable
descriptor shapes so repeated values of the same internal shape share a
`LayoutId`. This keeps later optimization facts attached to one handle instead
of scattering them across duplicate descriptors. Opaque unlowered generic
descriptors are intentionally not canonicalized until they carry enough
provenance to preserve diagnostics. The IDs are still build-local compiler
metadata, not source-visible names or host ABI handles.

`Range<Int32>` remains a source-level record-shaped type fact after checking,
but Layout IR gives it a dedicated internal descriptor with `start` and `end`
`i32` endpoints at fixed offsets. This preserves the current v0.0.1 range
surface while giving later lowering and optimization passes the concrete
two-endpoint shape instead of an empty generic record descriptor.

Ordinary source records keep source declaration order in the checked record
metadata and use that order to populate internal `RecordLayout.fields` for
concrete monomorphic record instantiations with field names, offsets, and
`ElementLayout` values. Open generic record layouts keep their fields opaque
until monomorphization supplies stable field sizes. This centralizes the first
record offset facts in Layout IR for later lowering and scalar replacement. It
does not make record pointers host ABI, publish field offsets as stable external
layout, or change the current AST-driven WAT generator.

Sum descriptors for `Option` and `Result` retain logical tags and continue to
use `TaggedPayload` as the concrete layout strategy. They may also carry
advisory optimization candidates such as null niches and scalar tag-payload
pairs. Those candidates are facts for future lowering decisions, not permission
for the current shadow IR builder or WAT generator to change representation.

The optimization stage exposes those layout facts through a read-only Checked IR
layout optimization summary. It walks each function's `required_layouts`,
reports sum descriptors that already have advisory candidates, and reports
concrete source-record field layout facts for later scalar replacement analysis.
Each concrete record fact also carries a scalar-replacement *shape eligibility*
classification: records whose fields are all scalar or unit values are flagged
`ScalarFieldsOnly`, while records with any runtime-reference field are
`HasReferenceFields`. Shape eligibility is necessary but not sufficient, so the
eligible case is explicitly blocked on `EscapeAnalysisRequired` rather than the
generic advisory marker — the record may still be observed by reference, which
flat scalar replacement cannot yet see. Every report remains blocked from any
rewrite. This makes the next optimization boundary visible without treating
`LayoutId` as stable ABI, changing `HostAbi`, or rewriting the current WAT path.

## Wasm MIR

Wasm MIR is deliberately lower level than Checked IR. It is where semantic
metadata is either erased or lowered into concrete Wasm operations.

The first optimization-stage foundation should support:

- hygiene cleanup such as removing `nop`
- local constant folding
- later copy/move elimination
- later direct-call conversion for non-capturing closures
- later scalar replacement of aggregates
- later list pipeline fusion

The current `src/ir/optimize.rs` foundation is intentionally small. It proves
that the pipeline has a distinct optimization stage without committing codegen
to a full rewrite.

Implemented Wasm MIR optimization levels are ordered as validation barriers:

- `() Option::None`: preserve the MIR exactly.
- `Hygiene`: remove semantically empty instructions such as `nop`.
- `Local`: run hygiene first, then local stack rewrites to a fixpoint.

The current local pass folds adjacent `i32.const`, `i32.const` operands feeding
`i32.add`, `i32.sub`, or `i32.mul` using WebAssembly wrapping integer semantics.
It also elides arithmetic identities where a constant operand leaves the other
operand unchanged: `x + 0`, `x - 0`, and `x * 1`. The matched window always
encodes the constant as the right-hand operand, so `i32.sub`'s non-commutativity
is safe; `x * 0` is excluded because it would have to drop `x` rather than simply
remove the operation. The pass intentionally remains below Layout IR: it does not
change `HostAbi`, layout descriptors, regions, or ownership facts.

The local pass may also remove a pure stack value producer immediately followed
by `drop`, such as `i32.const; drop` or `local.get; drop`. This is deliberately
limited to Wasm MIR instructions that cannot allocate, trap, mutate locals, or
observe ownership. It is an actual MIR rewrite, but it stays below Restrict's
affine and ABI layers. Constant folding, identity elimination, and dead-value
cleanup run together to a combined fixpoint so that one rewrite can expose work
for another: a fold can produce an identity operand, and a dead-value cleanup can
expose a later fold.

Planned passes such as copy/move elimination, closure direct-call conversion,
scalar replacement, and list pipeline fusion require stronger flow and layout
metadata before they can become authoritative.

The current optimization foundation also includes a read-only Checked IR
value-use summary. It classifies produced `ValueId`s as body results,
copy-only scalar flows, single affine moves, unused pure values, or apply
results that must not be rewritten while effect information is unknown. This is
an analysis bridge for later move/copy elimination; it does not rewrite Checked
IR, does not change WAT generation, and does not authorize removing Apply nodes.

The first affine forwarding report is similarly conservative. It may flag a
runtime-reference binding value that is moved exactly once into one Apply
argument, preserving the binding id/name, Apply flavor, and argument index for
diagnostics and future lowering. It deliberately excludes direct literal moves
and scalar copy reads, and every candidate remains blocked on stable
authoritative `BindingId` / expression provenance before any rewrite can happen.
This keeps the optimization path tied to Restrict's affine value flow without
introducing hidden clone/copy behavior.

## Invariants

1. IR and codegen never accept `InferVar` or `Projection`.
2. v0.0.1 host exports remain scalar-only.
3. Internal composite representation is not host ABI.
4. OSV order is preserved for ownership flow and diagnostics.
5. A-layer inference remains order-independent.
6. B-layer resource flow remains evaluation-order aware.
7. Arena and future temporal regions are represented as capabilities, not just
   allocator calls.
8. Optimizations may erase metadata, but must not introduce hidden clone or
   implicit copy.
9. The Checked IR builder must not re-run inference or mutate `TypeChecker`
   affine state. Its finalized top-level signature facts and its checked
   expression type table are authoritative today; the shadow `TypedExpr` list
   cannot drive body lowering before its later migration boundary.
10. Checked expression facts are keyed by stable AST `NodeId`s: a dense
    pre-order numbering assigned at parse and re-assigned after import
    resolution. Facts remain valid for clones of the checked program; they
    must never be keyed by allocation addresses. Synthesized desugar nodes
    carry a dummy id and record no facts. `BindingId` is still builder-local
    and must become authoritative before IR rewrites depend on it. The
    production handoff compares both the resolved source structure and the
    complete `NodeId` sequence: neither fact alone proves that the checked
    program and lowered program are identical. Non-dummy `NodeId`s must be
    unique within the source program; the handoff rejects duplicates.
11. `TypedExpr.final_type` must be derived from post-check facts, not from
    fallback codegen inference or by re-checking expressions inside the builder.
12. Shadow `TypedExpr` `ValueId`s are not a control-flow or ownership authority
    yet; they become meaningful only after the flow verifier owns the graph.
13. Shadow `ApplyIr` value flow must be provenance-coherent within one builder
    run, but remains builder-local until stable `ExprId` / `BindingId` and the
    affine flow verifier own the graph.
14. Shadow Apply `FlowSummary` use events must cover `ApplyIr.args` in
    OSV/evaluation order without adding callee ownership semantics for top-level
    function symbols.
15. Builder-local `BindingId`s must identify parameter and simple identifier
    binding provenance only. Complex pattern names must block outer provenance
    but not create partial binding identities. They are not stable symbol
    identities until the authoritative binding graph replaces the shadow scope.
16. Top-level `ApplyIr.callee_provenance` must agree with the normalized callee
    hint and its monomorphic flag must match the finalized declaration
    signature. Value callees must not be promoted to top-level provenance by
    name alone.

17. The code emitted for an expression leaves that expression's checked type
    on the stack, and every "what type is this expression" question in code
    generation is answered through the entry points that consult the checked
    expression type table first. A miss falls back to legacy inference and
    never to a default type.

## Migration Plan

1. Add IR foundations and unit tests.
2. Capture checked expression type facts from `TypeChecker` without mutating
   affine state during IR construction.
3. Introduce authoritative stable `ExprId` / `BindingId` assignment and replace
   temporary AST-instance pointer keys. DONE for expression facts: AST nodes
   carry `NodeId`s (struct `Expr { id, kind }`, dense pre-order numbering at
   parse, renumbered after import resolution), and the `TypeChecker` bridge
   keys `checked_expr_types` by `NodeId`. Tests pin id density, re-parse
   determinism, clone preservation, and that Checked IR builds identically
   from a clone of the checked program. Still open: authoritative
   `BindingId`s (the builder-local ids and binding graph are not yet stable
   symbol identities), and deciding whether builder-local `ExprId`s should
   be unified with AST `NodeId`s.
4. Build Checked IR from AST while existing body codegen remains active. The
   current builder covers function signatures, normalized Apply sites, and a
   flat `TypedExpr` skeleton from checked facts.
5. Make Checked IR authoritative for top-level function signature/source type
   and internal ABI registration. DONE through `generate_checked` in CLI,
   browser, and LSP compile paths; impl methods and bodies remain legacy.
   Expression types inside bodies are also authoritative: DONE through the
   `NodeId`-keyed checked expression type table, with legacy inference kept
   only as the miss path. Generic function bodies are covered through the
   specialization scope. Still open: closing the remaining miss cases (bound
   lambdas, variant constructor callees, directly generated generic methods,
   the legacy `generate` entry point) so the legacy inference can be deleted.
6. Extend Apply normalization with checked function-value and method metadata.
7. Move layout selection behind `LayoutTable`.
8. Add a shadow flow verifier matching current affine behavior.
9. Make codegen consume Layout IR for one feature family at a time.
10. Add Wasm MIR lowering and make the optimizer authoritative.

## Current Scope

This stage makes the builder's finalized top-level function signatures
authoritative through `WasmCodeGen::generate_checked`, together with the
checked type of each expression inside a body; the legacy `generate` entry
point remains for compatibility. Apply sites, the shadow `TypedExpr` list,
body lowering, impl method signatures, and optimization summaries are still
shadow or AST-driven. Generated WAT is expected to remain equivalent for
programs on which the legacy inference already agreed with the checker, and
the release-surface validator remains authoritative for the scalar-only
v0.0.1 host ABI.
