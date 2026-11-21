//! Type-directed scope suffix compaction. No source/host calls occur during exit.
//!
//! # Invariant that bounds the cost of an exit
//!
//! Heap objects are not modified after they are initialised, without
//! exception. Every pointer an object holds therefore refers to storage that
//! existed when the object was created. Consequently **an object that is older
//! than a scope (below the scope's checkpoint) cannot point at an object
//! created inside that scope**, so exit code returns an old pointer as it is
//! and never visits its children. Exit cost depends on the data created in the
//! scope, not on how much live data surrounds it.
//!
//! No operation stores a pointer into an *existing* object, so the list of
//! operations that would break the invariant is empty. In particular `array_set`
//! (and `array_set_i64`, `array_set_f64`) allocates a new array, copies the
//! argument into it and stores the new element in the copy; the argument is
//! never written.
//!
//! Everything that stores a pointer writes an object that is still being
//! initialised in the scope that allocated it, with no scope exit between the
//! allocation and the store: literals, constructors, `array_set` (the copy it
//! returns), `list_*`, `string_*`, `range_to_list`, `map`/`filter` output lists
//! (the callback's own scope has ended before its result is stored), closure
//! environments (captures are copied at creation), and records and variants.
//! Host imports write only into buffers allocated for them. `register_resource`
//! links a new entry to a global list head that is not a heap object and is
//! unreachable because experimental temporal cleanup fails closed.
//!
//! [`WasmCodeGen::type_may_hold_updatable_pointers`] is the static form of the
//! (empty) exception list: it asks whether a value can reach an object that an
//! operation may modify after creation. Because there is no such operation,
//! the answer is "yes" only for types whose contents the type does not show: a
//! closure (its environment is not part of its type), a temporal type, an
//! unresolved type parameter, and a record whose layout is unknown. Those keep
//! the older, slower in-place traversal as a conservative default, not because
//! any operation modifies them. All other types, including an `Array` of heap
//! values, have a promoter that returns old pointers immediately, and an
//! immutable binding of such a type is not a root.
//!
//! # Deferred compaction in loops
//!
//! A `while` loop whose roots are ordinary values (none can hold an updatable
//! pointer) does not copy surviving data at every pass. See
//! [`WasmCodeGen::emit_loop_iteration_end`] for the rule and for the state a
//! deferred pass leaves behind (live data and garbage mixed between the loop's
//! mark and the next pass's mark, which is safe because the loop's own exit and
//! every `break` compact to the loop's mark).
//!
//! **Anyone adding a runtime operation or generated code that writes a pointer
//! into an existing object must list it above, update the corresponding list in
//! `docs/SCOPE_LIFETIME_IMPLEMENTATION.md`, and make
//! `type_may_hold_updatable_pointers` answer "yes" for every type that can
//! reach such an object.** Skipping that silently lets a scope
//! exit reclaim storage that an older object still points to.
use super::*;

#[derive(Clone)]
pub(super) struct ScopeCheckpoint {
    /// `None` for a scope whose code provably allocates nothing: it needs no
    /// checkpoint and no exit code.
    mark: Option<String>,
    pub(super) roots: Vec<(String, Type)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ExitKind {
    /// The body of a function or callable; `return` leaves it.
    Function,
    /// One `while` loop; `continue` leaves the current iteration.
    Loop,
    /// A block that runs in the current Wasm function and that
    /// `return@label value` leaves with a value: a `match`, or a scope opened
    /// from values that carries an explicit label. The Wasm `block` that the
    /// return branches to ends just before the block's own scope exit, so that
    /// one exit reclaims whatever the skipped inner scopes allocated and
    /// promotes the carried value, exactly as it does for a value that reaches
    /// the end normally. A labelled return therefore emits no exit code of its
    /// own.
    Labelled,
}

/// A scope that an early exit (`return`, `break`, `continue`) can leave.
/// Scopes nested inside it need no entry of their own: their storage lies
/// above this checkpoint, so one exit reclaims it too.
pub(super) struct ExitScope {
    pub(super) kind: ExitKind,
    pub(super) checkpoint: ScopeCheckpoint,
    /// Source type of the value carried out of the scope, if any.
    pub(super) result: Option<Type>,
    /// For a loop: the checkpoint of the iteration body, once generated.
    pub(super) body: Option<ScopeCheckpoint>,
    /// For a loop that defers compaction: the frame local that holds the
    /// cursor after the loop's last compaction.
    pub(super) live_end: Option<String>,
    /// The labels that `return@label` can use to leave this scope. A callable
    /// body lists the labels of a block-form lambda (`return@map` leaves the
    /// closure like `return`); a `Labelled` scope lists its own.
    pub(super) labels: Vec<String>,
    /// For a `Labelled` scope: the name of the Wasm `block` that a labelled
    /// return branches to.
    pub(super) wasm_label: Option<String>,
    /// For a `Labelled` scope: set once a labelled return targets it, which is
    /// when its Wasm `block` is emitted.
    pub(super) label_used: bool,
}

impl ScopeCheckpoint {
    pub(super) fn mark_name(&self) -> Option<&str> {
        self.mark.as_deref()
    }
}

impl WasmCodeGen {
    /// Roots that need a promoter at an exit, with that promoter.
    fn root_helpers(
        &mut self,
        scope: &ScopeCheckpoint,
    ) -> Result<Vec<(String, String, Type)>, CodeGenError> {
        let mut helpers = Vec::new();
        for (local, ty) in &scope.roots {
            if let Some(helper) = self.scope_promoter(ty).map_err(|e| {
                CodeGenError::UnsupportedFeature(format!("scope root {local}: {ty}: {e}"))
            })? {
                helpers.push((local.clone(), helper, ty.clone()));
            }
        }
        Ok(helpers)
    }

    /// Whether a loop defers compaction: it has roots that need copying and
    /// none of them can hold an updatable pointer (see the module comment).
    pub(super) fn loop_defers_compaction(
        &mut self,
        scope: &ScopeCheckpoint,
    ) -> Result<bool, CodeGenError> {
        if scope.mark.is_none() {
            return Ok(false);
        }
        let helpers = self.root_helpers(scope)?;
        Ok(!helpers.is_empty()
            && helpers
                .iter()
                .all(|(_, _, ty)| !self.type_may_hold_updatable_pointers(ty)))
    }

    /// Moves the arena cursor back to `mark`.
    fn emit_cursor_reset(&mut self, mark: &str) {
        if self.instrument_memory {
            self.output.push_str(&format!(
                "    local.get ${mark}\n    call $__restrict_scope$release\n"
            ));
        } else {
            self.output.push_str(&format!(
                "    global.get $current_arena\n    local.get ${mark}\n    i32.store offset=4\n"
            ));
        }
    }

    /// The exit of one loop iteration (the end of the body, or `continue`).
    ///
    /// Whether the iteration must copy surviving data is decided here:
    ///
    /// 1. No root needs copying: the cursor goes back to the loop's mark.
    /// 2. Some root can hold an updatable pointer: the body's exit and the
    ///    loop's exit both run, as for any scope.
    /// 3. Otherwise every root is an ordinary value that this iteration either
    ///    replaced or left alone. At run time:
    ///    - if every root points below the iteration's mark, the iteration
    ///      replaced nothing that survives, so its storage is dropped by moving
    ///      the cursor back to that mark;
    ///    - if a root was replaced, the new value lies above the mark. Copying
    ///      it costs time proportional to the live data, so it is deferred until
    ///      the storage allocated since the last compaction is at least half of
    ///      what was free after it; the compaction then copies everything the
    ///      roots reach above the loop's mark down to that mark. Until then the
    ///      new value simply stays where it is, and the next iteration starts
    ///      above it, so it counts as older than that iteration's mark.
    ///
    /// A deferred iteration leaves live data and garbage mixed between the
    /// loop's mark and the next iteration's mark. That is safe because skipping
    /// an exit only delays reclamation; the loop's own exit after the loop (and
    /// every `break`) compacts to the loop's mark.
    pub(super) fn emit_loop_iteration_end(
        &mut self,
        at_body_end: bool,
    ) -> Result<(), CodeGenError> {
        let Some(target) = self
            .exit_scopes
            .iter()
            .rev()
            .find(|scope| scope.kind == ExitKind::Loop)
        else {
            return Ok(());
        };
        let lifetime = target.checkpoint.clone();
        let body = target.body.clone();
        let live_end = target.live_end.clone();
        let Some(loop_mark) = lifetime.mark.clone() else {
            return Ok(());
        };
        let helpers = self.root_helpers(&lifetime)?;
        if helpers.is_empty() {
            return self.end_scope_lifetime(&lifetime, None);
        }
        let deferred = live_end.is_some();
        let body_mark = body.as_ref().and_then(|body| body.mark.clone());
        let Some(body_mark) = body_mark.filter(|_| deferred) else {
            if let (Some(body), true, false) = (&body, at_body_end, deferred) {
                self.end_scope_lifetime(body, None)?;
            }
            self.end_scope_lifetime(&lifetime, None)?;
            if let Some(live_end) = live_end {
                // A compaction happened outside the deferral logic.
                self.output.push_str(&format!(
                    "    global.get $current_arena\n    i32.load offset=4\n    local.set ${live_end}\n"
                ));
            }
            return Ok(());
        };
        let live_end = live_end.expect("deferred loops have a live_end local");
        let mut all_old = String::new();
        for (index, (local, _, _)) in helpers.iter().enumerate() {
            all_old.push_str(&format!(
                "    local.get ${local}\n    local.get ${body_mark}\n    i32.lt_u\n"
            ));
            if index > 0 {
                all_old.push_str("    i32.and\n");
            }
        }
        self.output.push_str(&all_old);
        self.output.push_str("    (if\n      (then\n");
        self.emit_cursor_reset(&body_mark);
        self.output.push_str("      )\n      (else\n");
        self.output.push_str(&format!(
            "    global.get $current_arena\n    i32.load offset=4\n    local.get ${live_end}\n    i32.sub\n    i32.const 2\n    i32.mul\n    global.get $current_arena\n    i32.const {}\n    i32.add\n    local.get ${live_end}\n    i32.sub\n    i32.ge_u\n    (if\n      (then\n",
            self.arena_size_bytes
        ));
        self.output.push_str(&format!(
            "    local.get ${loop_mark}\n    call $__restrict_scope$prepare\n"
        ));
        for (local, helper, _) in &helpers {
            self.output.push_str(&format!(
                "    local.get ${local}\n    call ${helper}\n    local.set ${local}\n"
            ));
        }
        self.output.push_str(&format!(
            "    call $__restrict_scope$finish\n    global.get $current_arena\n    i32.load offset=4\n    local.set ${live_end}\n      )\n    )\n      )\n    )\n"
        ));
        Ok(())
    }

    /// Reclaims the innermost function scope before a `return`. The returned
    /// value is on the Wasm stack and survives; nothing else does.
    pub(super) fn emit_function_exit(&mut self, has_value: bool) -> Result<(), CodeGenError> {
        let Some(target) = self
            .exit_scopes
            .iter()
            .rev()
            .find(|scope| scope.kind == ExitKind::Function)
        else {
            return Ok(());
        };
        let (checkpoint, result) = (target.checkpoint.clone(), target.result.clone());
        if has_value && result.is_none() {
            return Err(CodeGenError::CannotInferType(
                "cannot determine the source type of the returned value, so its storage cannot be preserved"
                    .to_string(),
            ));
        }
        self.end_scope_lifetime(&checkpoint, result.as_ref())
    }

    /// True unless every operation in `block` is known to leave the arena
    /// untouched: literals, reads of local bindings, arithmetic and
    /// comparison on scalars, assignments, conditionals, loops, matches,
    /// calls of program functions that return scalars, and early exits made of
    /// those. Any other call, constructor, string, or collection operation
    /// counts as allocating. A scope that cannot allocate has no storage to
    /// reclaim, so it takes no checkpoint and emits no exit code. A wrong "may
    /// allocate" costs only code size; a scope that is skipped leaves its
    /// storage to the enclosing scope's exit.
    pub(super) fn block_may_allocate(&self, block: &BlockExpr) -> bool {
        self.block_may_allocate_in(block, &HashMap::new())
    }

    pub(super) fn then_may_allocate(&self, then: &ThenExpr) -> bool {
        self.then_may_allocate_in(then, &HashMap::new())
    }

    pub(super) fn match_may_allocate(&self, match_expr: &MatchExpr) -> bool {
        self.match_may_allocate_in(match_expr, &HashMap::new())
    }

    pub(super) fn expr_may_allocate(&self, expr: &Expr) -> bool {
        self.expr_may_allocate_in(expr, &HashMap::new())
    }

    /// Whether running the callback written at the call site can allocate. Only
    /// a lambda written in place (which includes a scoped verb clause) can be
    /// judged; a callable that arrives through a binding may do anything.
    pub(super) fn inline_callback_may_allocate(&self, callback: &Expr, params: &[Type]) -> bool {
        let ExprKind::Lambda(lambda) = &callback.kind else {
            return true;
        };
        if lambda.params.len() != params.len() {
            return true;
        }
        let bound = lambda
            .params
            .iter()
            .zip(params)
            .map(|(param, ty)| {
                let ty = param.type_annotation.as_ref().unwrap_or(ty);
                (param.name.clone(), Self::is_scalar_type(ty))
            })
            .collect();
        self.expr_may_allocate_in(&lambda.body, &bound)
    }

    // `bound` maps the names bound earlier in the code under analysis to
    // whether they hold a scalar. Such names have no source type yet. A name
    // that is neither bound nor an active local may be a function, and using
    // a function as a value builds a closure.
    fn block_may_allocate_in(&self, block: &BlockExpr, bound: &HashMap<String, bool>) -> bool {
        let mut bound = bound.clone();
        for stmt in &block.statements {
            let allocates = match stmt {
                Stmt::Binding(bind) => {
                    let allocates = self.expr_may_allocate_in(&bind.value, &bound);
                    let scalar = self.expr_is_scalar(&bind.value, &bound);
                    let mut names = HashSet::new();
                    Self::collect_pattern_binding_names(&bind.pattern, &mut names);
                    let single = matches!(bind.pattern, Pattern::Ident(_));
                    for name in names {
                        bound.insert(name, single && scalar);
                    }
                    allocates
                }
                Stmt::Assignment(assign) => self.expr_may_allocate_in(&assign.value, &bound),
                Stmt::Expr(expr) => self.expr_may_allocate_in(expr, &bound),
            };
            if allocates {
                return true;
            }
        }
        block
            .expr
            .as_deref()
            .is_some_and(|expr| self.expr_may_allocate_in(expr, &bound))
    }

    fn then_may_allocate_in(&self, then: &ThenExpr, bound: &HashMap<String, bool>) -> bool {
        self.expr_may_allocate_in(&then.condition, bound)
            || self.block_may_allocate_in(&then.then_block, bound)
            || then.else_ifs.iter().any(|(condition, block)| {
                self.expr_may_allocate_in(condition, bound)
                    || self.block_may_allocate_in(block, bound)
            })
            || then
                .else_block
                .as_ref()
                .is_some_and(|block| self.block_may_allocate_in(block, bound))
    }

    fn match_may_allocate_in(&self, match_expr: &MatchExpr, bound: &HashMap<String, bool>) -> bool {
        self.expr_may_allocate_in(&match_expr.expr, bound)
            || match_expr.arms.iter().any(|arm| {
                let mut arm_bound = bound.clone();
                let mut names = HashSet::new();
                Self::collect_pattern_binding_names(&arm.pattern, &mut names);
                for name in names {
                    arm_bound.insert(name, false);
                }
                self.block_may_allocate_in(&arm.body, &arm_bound)
            })
    }

    /// Whether `expr` is known to evaluate to an `Int32`, `Int64`, `Float64`,
    /// `Boolean`, or `Char`.
    fn expr_is_scalar(&self, expr: &Expr, bound: &HashMap<String, bool>) -> bool {
        let is_scalar_type = |ty: &Type| {
            matches!(
                ty,
                Type::Named(name)
                    if matches!(name.as_str(), "Int32" | "Int64" | "Float64" | "Boolean" | "Char")
            )
        };
        match &expr.kind {
            ExprKind::IntLit(_)
            | ExprKind::FloatLit(_)
            | ExprKind::BoolLit(_)
            | ExprKind::CharLit(_) => true,
            ExprKind::Ident(name) => match bound.get(name) {
                Some(scalar) => *scalar,
                None => self
                    .lookup_active_local_source_type(name)
                    .is_some_and(|ty| is_scalar_type(&ty)),
            },
            ExprKind::Unary(unary) => match unary.op {
                UnaryOp::Not => true,
                UnaryOp::Neg => self.expr_is_scalar(&unary.expr, bound),
            },
            ExprKind::Cast(cast) => is_scalar_type(&cast.target),
            ExprKind::Binary(binary) => match binary.op {
                BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
                | BinaryOp::And
                | BinaryOp::Or => true,
                _ => {
                    self.expr_is_scalar(&binary.left, bound)
                        && self.expr_is_scalar(&binary.right, bound)
                }
            },
            // `value.length` was lowered to a call of a runtime function; the
            // read is an `Int32` whatever the value is.
            ExprKind::Call(_) if self.scalar_fact_nodes.contains(&expr.id) => true,
            ExprKind::Call(call) => match &call.function.kind {
                ExprKind::Ident(name) => self.returns_scalar(name, bound),
                _ => false,
            },
            ExprKind::Pipe(pipe) => match &pipe.target {
                PipeTarget::Ident(name) => self.returns_scalar(name, bound),
                PipeTarget::Expr(_) => false,
            },
            _ => self
                .infer_expr_source_type(expr)
                .is_some_and(|ty| is_scalar_type(&ty)),
        }
    }

    /// A program function (not shadowed by a local) whose result is a scalar.
    fn returns_scalar(&self, name: &str, bound: &HashMap<String, bool>) -> bool {
        !bound.contains_key(name)
            && !self.has_active_local_binding(name)
            && self.user_function_names.contains(name)
            && self.function_source_sigs.get(name).is_some_and(|sig| {
                sig.type_params.is_empty()
                    && matches!(
                        &sig.result,
                        Some(Type::Named(result))
                            if matches!(result.as_str(), "Int32" | "Int64" | "Float64" | "Boolean" | "Char")
                    )
            })
    }

    fn expr_may_allocate_in(&self, expr: &Expr, bound: &HashMap<String, bool>) -> bool {
        match &expr.kind {
            ExprKind::IntLit(_)
            | ExprKind::FloatLit(_)
            | ExprKind::BoolLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::Unit
            | ExprKind::Break
            | ExprKind::Continue
            | ExprKind::Return(None)
            | ExprKind::LabelledReturn(LabelledReturnExpr { value: None, .. }) => false,
            ExprKind::Ident(name) => {
                !(bound.contains_key(name) || self.has_active_local_binding(name))
            }
            ExprKind::Unary(unary) => self.expr_may_allocate_in(&unary.expr, bound),
            ExprKind::Cast(cast) => self.expr_may_allocate_in(&cast.expr, bound),
            // String concatenation allocates; only scalar operands are safe.
            ExprKind::Binary(binary) => {
                !(self.expr_is_scalar(&binary.left, bound)
                    && self.expr_is_scalar(&binary.right, bound)
                    && !self.expr_may_allocate_in(&binary.left, bound)
                    && !self.expr_may_allocate_in(&binary.right, bound))
            }
            ExprKind::Return(Some(inner))
            | ExprKind::LabelledReturn(LabelledReturnExpr {
                value: Some(inner), ..
            }) => self.expr_may_allocate_in(inner, bound),
            ExprKind::FieldAccess(object, _) => self.expr_may_allocate_in(object, bound),
            // A program function with a scalar result leaves nothing in the
            // arena: the callee reclaims its own scope, and no heap value
            // comes back. The arguments are evaluated in the caller.
            // A fact read allocates nothing itself: the runtime function only
            // loads the length. Its argument is evaluated in the caller.
            ExprKind::Call(call) if self.scalar_fact_nodes.contains(&expr.id) => call
                .args
                .iter()
                .any(|arg| self.expr_may_allocate_in(arg, bound)),
            ExprKind::Call(call) => match &call.function.kind {
                ExprKind::Ident(name) => {
                    !self.returns_scalar(name, bound)
                        || call
                            .args
                            .iter()
                            .any(|arg| self.expr_may_allocate_in(arg, bound))
                }
                _ => true,
            },
            ExprKind::Pipe(pipe) => match &pipe.target {
                PipeTarget::Ident(name) => {
                    !self.returns_scalar(name, bound)
                        || self.expr_may_allocate_in(&pipe.expr, bound)
                }
                PipeTarget::Expr(_) => true,
            },
            ExprKind::Block(block) => self.block_may_allocate_in(block, bound),
            ExprKind::Then(then) => self.then_may_allocate_in(then, bound),
            ExprKind::Match(match_expr) => self.match_may_allocate_in(match_expr, bound),
            ExprKind::While(while_expr) => {
                self.expr_may_allocate_in(&while_expr.condition, bound)
                    || self.block_may_allocate_in(&while_expr.body, bound)
            }
            _ => true,
        }
    }

    /// Whether a value of type `ty` can reach an object into which a scope may
    /// store a pointer after the object was created (see the module comment).
    /// Types that cannot are never modified, so an old one never points into a
    /// newer scope. Anything whose contents are not visible in the type counts
    /// as reaching one.
    pub(super) fn type_may_hold_updatable_pointers(&self, ty: &Type) -> bool {
        self.reaches_updatable(ty, &mut HashSet::new())
    }

    fn reaches_updatable(&self, ty: &Type, visiting: &mut HashSet<String>) -> bool {
        match ty {
            Type::Named(name) if Self::is_scalar_type_name(name) || name == "String" => false,
            // The environment of a closure is not part of its type.
            Type::Function(_, _) | Type::Temporal(_, _) => true,
            Type::Generic(name, args) => match name.as_str() {
                // An array is never written after it is created, so it reaches
                // an updatable object only through its elements. An `Array`
                // without a visible element type counts as reaching one.
                "Array" => args
                    .first()
                    .is_none_or(|element| self.reaches_updatable(element, visiting)),
                "List" | "Option" | "Result" => {
                    args.iter().any(|arg| self.reaches_updatable(arg, visiting))
                }
                "Range" => false,
                _ => self.record_or_enum_reaches_updatable(ty, visiting),
            },
            Type::Named(_) => self.record_or_enum_reaches_updatable(ty, visiting),
        }
    }

    fn record_or_enum_reaches_updatable(&self, ty: &Type, visiting: &mut HashSet<String>) -> bool {
        // A type already being explored contributes nothing new: if it reaches
        // an updatable object, the exploration above it finds that object.
        if !visiting.insert(Self::source_type_identity(ty)) {
            return false;
        }
        if let Type::Named(name) = ty {
            if let Some(variants) = self.enums.get(name) {
                return variants.iter().any(|variant| {
                    variant
                        .payload
                        .as_ref()
                        .is_some_and(|payload| self.reaches_updatable(payload, visiting))
                });
            }
        }
        let Some(record) = self.source_record_name(ty).map(str::to_string) else {
            return true;
        };
        match self.instantiated_record_fields(&record, Some(ty)) {
            Some(fields) => fields
                .iter()
                .any(|(_, field)| self.reaches_updatable(field, visiting)),
            None => true,
        }
    }

    fn is_scalar_type_name(name: &str) -> bool {
        matches!(
            name,
            "Int32" | "Int64" | "Float64" | "Boolean" | "Char" | "()" | "Unit"
        )
    }

    fn is_scalar_type(ty: &Type) -> bool {
        matches!(ty, Type::Named(name) if Self::is_scalar_type_name(name))
    }

    pub(super) fn scope_local(&mut self, ty: WasmType) -> String {
        let name = format!("__restrict_scope$local${}", self.scope_local_counter);
        self.scope_local_counter += 1;
        self.scope_local_declarations
            .push_str(&format!("    (local ${name} {})\n", self.wasm_type_str(ty)));
        name
    }

    pub(super) fn begin_scope_lifetime(&mut self) -> ScopeCheckpoint {
        self.begin_scope_lifetime_if(true)
    }

    /// Starts a scope's lifetime. With `may_allocate` false the scope's code
    /// is known to allocate nothing, so no checkpoint is taken.
    pub(super) fn begin_scope_lifetime_if(&mut self, may_allocate: bool) -> ScopeCheckpoint {
        if !may_allocate {
            return ScopeCheckpoint {
                mark: None,
                roots: Vec::new(),
            };
        }
        let mark = self.scope_local(WasmType::I32);
        self.output.push_str(&format!("    ;; Scope lifetime checkpoint\n    global.get $current_arena\n    i32.load offset=4\n    local.set ${mark}\n"));
        let mut names = HashSet::new();
        let mut roots = Vec::new();
        for scope in self.active_local_bindings[self.scope_frame_base..]
            .iter()
            .rev()
        {
            for name in scope {
                if names.insert(name.clone()) {
                    if let Some(ty) = self.lookup_active_local_source_type(name) {
                        let captured =
                            self.in_lambda_with_captures && self.captured_vars.contains(name);
                        // An immutable binding cannot be reassigned in the
                        // scope and points at older storage. If its type also
                        // cannot reach an updatable object, nothing in the
                        // scope can change what it reaches, so it is not a root.
                        if !captured
                            && !self.mutable_bindings.contains(name)
                            && !self.type_may_hold_updatable_pointers(&ty)
                        {
                            continue;
                        }
                        let storage = if captured {
                            format!("{name}_captured")
                        } else {
                            self.lookup_local_alias(name).unwrap_or(name).to_string()
                        };
                        roots.push((storage, ty));
                    }
                }
            }
        }
        roots.sort_by(|a, b| a.0.cmp(&b.0));
        ScopeCheckpoint {
            mark: Some(mark),
            roots,
        }
    }

    pub(super) fn end_scope_lifetime(
        &mut self,
        scope: &ScopeCheckpoint,
        result: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        let Some(mark) = &scope.mark else {
            return Ok(());
        };
        let result_helper = match result {
            Some(ty) => self.scope_promoter(ty).map_err(|e| {
                CodeGenError::UnsupportedFeature(format!("scope result: {ty}: {e}"))
            })?,
            None => None,
        };
        let mut root_helpers = Vec::new();
        for (local, ty) in &scope.roots {
            if let Some(helper) = self.scope_promoter(ty).map_err(|e| {
                CodeGenError::UnsupportedFeature(format!("scope root {local}: {ty}: {e}"))
            })? {
                root_helpers.push((local.clone(), helper));
            }
        }
        if result_helper.is_none() && root_helpers.is_empty() {
            // Nothing that survives can point into the scope's storage, so
            // dropping it is just moving the cursor back. The result, if any,
            // stays on the Wasm stack untouched.
            if self.instrument_memory {
                self.output.push_str(&format!(
                    "    local.get ${mark}\n    call $__restrict_scope$release\n"
                ));
            } else {
                self.output.push_str(&format!(
                    "    global.get $current_arena\n    local.get ${mark}\n    i32.store offset=4\n"
                ));
            }
            return Ok(());
        }
        let result_local = if let Some(ty) = result {
            let local = self.scope_local(self.convert_type(ty)?);
            self.output.push_str(&format!("    local.set ${local}\n"));
            Some(local)
        } else {
            None
        };
        self.output.push_str(&format!(
            "    local.get ${mark}\n    call $__restrict_scope$prepare\n"
        ));
        if let (Some(helper), Some(local)) = (&result_helper, &result_local) {
            self.output.push_str(&format!(
                "    local.get ${local}\n    call ${helper}\n    local.set ${local}\n"
            ));
        }
        for (local, helper) in &root_helpers {
            self.output.push_str(&format!(
                "    local.get ${local}\n    call ${helper}\n    local.set ${local}\n"
            ));
        }
        self.output.push_str("    call $__restrict_scope$finish\n");
        if let Some(local) = result_local {
            self.output.push_str(&format!("    local.get ${local}\n"));
        }
        Ok(())
    }

    pub(super) fn generate_scope_runtime(&mut self) -> Result<(), CodeGenError> {
        let data = self.reserve_arena()?;
        let map = self.reserve_arena()?;
        // A smallest allocation occupies four bytes; forwarding entries need eight.
        self.reserve_arena()?;
        // Open-addressing index over the forwarding entries, so that finding
        // an object's forwarding entry does not scan all of them. Each slot is
        // four bytes and holds an entry number plus one (zero is empty). The
        // slot count is a power of two no larger than the number of arena
        // objects that can exist, so the table fits one arena-sized region.
        let table = self.reserve_arena()?;
        let slots: u32 = 1 << (31 - (self.arena_size_bytes / 4).max(2).leading_zeros());
        let mask = slots - 1;
        self.output.push_str(&format!(r#"
  ;; Shared bounded scratch; never an arena per lexical block.
  (global $__restrict_scope$mark (mut i32) (i32.const 0))
  (global $__restrict_scope$end (mut i32) (i32.const 0))
  (global $__restrict_scope$bytes (mut i32) (i32.const 0))
  (global $__restrict_scope$entries (mut i32) (i32.const 0))
  (global $__restrict_scope$existing (mut i32) (i32.const 0))
  (func $__restrict_scope$prepare (param $mark i32)
    (local $i i32) (local $slot i32)
    ;; Empty the index for the entries of the previous exit.
    (block $cleared
      (loop $clear
        local.get $i global.get $__restrict_scope$entries i32.ge_u br_if $cleared
        i32.const {map} local.get $i i32.const 8 i32.mul i32.add i32.load
        i32.const 2 i32.shr_u i32.const {mask} i32.and local.set $slot
        (block $found
          (loop $find
            i32.const {table} local.get $slot i32.const 4 i32.mul i32.add i32.load
            local.get $i i32.const 1 i32.add i32.eq br_if $found
            local.get $slot i32.const 1 i32.add i32.const {mask} i32.and local.set $slot
            br $find))
        i32.const {table} local.get $slot i32.const 4 i32.mul i32.add i32.const 0 i32.store
        local.get $i i32.const 1 i32.add local.set $i
        br $clear))
    local.get $mark global.set $__restrict_scope$mark
    global.get $current_arena i32.load offset=4 global.set $__restrict_scope$end
    i32.const 0 global.set $__restrict_scope$bytes
    i32.const 0 global.set $__restrict_scope$entries)
  (func $__restrict_scope$is_inner (param $p i32) (result i32)
    local.get $p global.get $__restrict_scope$mark i32.ge_u
    local.get $p global.get $__restrict_scope$end i32.lt_u i32.and)
  (func $__restrict_scope$scratch (param $p i32) (result i32)
    local.get $p call $__restrict_scope$is_inner i32.eqz
    (if (then local.get $p return))
    local.get $p global.get $__restrict_scope$mark i32.sub i32.const {data} i32.add)
  (func $__restrict_scope$copy (param $p i32) (param $size i32) (result i32)
    (local $slot i32) (local $index i32) (local $entry i32) (local $out i32) (local $aligned i32)
    i32.const 0 global.set $__restrict_scope$existing
    local.get $p i32.const 2 i32.shr_u i32.const {mask} i32.and local.set $slot
    (block $missing
      (loop $lookup
        i32.const {table} local.get $slot i32.const 4 i32.mul i32.add i32.load local.tee $index
        i32.eqz br_if $missing
        i32.const {map} local.get $index i32.const 1 i32.sub i32.const 8 i32.mul i32.add local.tee $entry
        i32.load local.get $p i32.eq
        (if (then i32.const 1 global.set $__restrict_scope$existing local.get $entry i32.load offset=4 return))
        local.get $slot i32.const 1 i32.add i32.const {mask} i32.and local.set $slot
        br $lookup))
    local.get $p call $__restrict_scope$is_inner
    (if (then
      local.get $size i32.const 3 i32.add i32.const -4 i32.and local.set $aligned
      global.get $__restrict_scope$bytes local.get $aligned i32.add i32.const {capacity} i32.gt_u
      (if (then i32.const 1 global.set $arena_error_code local.get $size global.set $arena_error_requested_bytes unreachable))
      global.get $__restrict_scope$mark global.get $__restrict_scope$bytes i32.add local.set $out
      i32.const {data} global.get $__restrict_scope$bytes i32.add local.get $p local.get $size memory.copy
    ) (else local.get $p local.set $out))
    global.get $__restrict_scope$entries i32.const {slots} i32.ge_u
    (if (then i32.const 1 global.set $arena_error_code unreachable))
    i32.const {map} global.get $__restrict_scope$entries i32.const 8 i32.mul i32.add local.tee $entry
    local.get $p i32.store
    local.get $entry local.get $out i32.store offset=4
    i32.const {table} local.get $slot i32.const 4 i32.mul i32.add global.get $__restrict_scope$entries i32.const 1 i32.add i32.store
    global.get $__restrict_scope$entries i32.const 1 i32.add global.set $__restrict_scope$entries
    global.get $__restrict_scope$bytes local.get $aligned i32.add global.set $__restrict_scope$bytes
    local.get $out)
  (func $__restrict_scope$finish
    global.get $__restrict_scope$mark i32.const {data} global.get $__restrict_scope$bytes memory.copy
    global.get $current_arena
    global.get $__restrict_scope$mark global.get $__restrict_scope$bytes i32.add i32.store offset=4
"#, capacity=self.arena_size_bytes));
        if self.instrument_memory {
            self.output.push_str("    global.get $__restrict_scope$mark global.get $__restrict_scope$bytes i32.add\n    global.get $current_arena i32.sub i32.const 8 i32.sub global.set $arena_live_bytes\n    global.get $__restrict_scope$exit_count i32.const 1 i32.add global.set $__restrict_scope$exit_count\n");
        }
        self.output.push_str("  )\n");
        // A scope with no surviving heap data only moves the cursor back.
        // Uninstrumented code does that inline; this helper keeps the metrics.
        if self.instrument_memory {
            self.output.push_str("  (func $__restrict_scope$release (param $mark i32)\n    global.get $current_arena local.get $mark i32.store offset=4\n    global.get $current_arena i32.load offset=4 global.get $current_arena i32.sub i32.const 8 i32.sub global.set $arena_live_bytes\n    global.get $__restrict_scope$exit_count i32.const 1 i32.add global.set $__restrict_scope$exit_count\n  )\n");
        }
        Ok(())
    }

    pub(super) fn scope_promoter(&mut self, ty: &Type) -> Result<Option<String>, CodeGenError> {
        if matches!(ty, Type::Named(n) if matches!(n.as_str(), "Int32"|"Int64"|"Float64"|"Boolean"|"Char"|"()"|"Unit"))
        {
            return Ok(None);
        }
        if matches!(ty, Type::Function(_, _)) {
            return Ok(Some("__restrict_scope$closure".into()));
        }
        let identity = Self::source_type_identity(ty);
        if let Some(helper) = self.scope_promoters.get(&identity) {
            return Ok(Some(helper.clone()));
        }
        let helper = format!("__restrict_scope$value${}", self.scope_promoters.len());
        self.scope_promoters.insert(identity, helper.clone());
        let mut code = format!("  (func ${helper} (param $p i32) (result i32)\n    (local $out i32) (local $dst i32) (local $i i32) (local $v i32) (local $src i32) (local $stop i32)\n");
        // An old object cannot point into the scope unless it can reach an
        // updatable object, so it is returned without visiting its children.
        if !matches!(ty, Type::Named(n) if n == "String")
            && !self.type_may_hold_updatable_pointers(ty)
        {
            code.push_str("    local.get $p call $__restrict_scope$is_inner i32.eqz\n    (if (then local.get $p return))\n");
        }
        match ty {
            Type::Named(n) if n == "String" => {
                code.push_str("    local.get $p call $__restrict_scope$is_inner i32.eqz\n    (if (then local.get $p return))\n");
                code.push_str("    local.get $p local.get $p i32.load i32.const 4 i32.add call $__restrict_scope$copy local.set $out\n");
            }
            Type::Generic(n, args) if n == "List" || n == "Array" => {
                let elem = args
                    .first()
                    .ok_or_else(|| CodeGenError::UnsupportedType(ty.to_string()))?;
                let size = self.type_size(elem);
                // Preserve full capacity: filter may return length < capacity.
                code.push_str(&format!("    local.get $p local.get $p i32.load offset=4 i32.const {size} i32.mul i32.const 8 i32.add call $__restrict_scope$copy local.set $out\n"));
                // Array's second header word is element width, not capacity.
                if n == "Array" {
                    code = code.replace("i32.load offset=4 i32.const", "i32.load i32.const");
                }
                if let Some(child) = self.scope_promoter(elem)? {
                    // The copy is already in place. Visit the children with
                    // the length read once and the addresses advanced by
                    // addition. A child that cannot reach an updatable object
                    // is touched only when it is new; other children are
                    // visited and written back whether old or new.
                    let visit = if self.type_may_hold_updatable_pointers(elem) {
                        format!("      local.get $dst local.get $src i32.load call ${child} i32.store\n")
                    } else {
                        format!("      local.get $src i32.load local.tee $v global.get $__restrict_scope$mark i32.ge_u local.get $v global.get $__restrict_scope$end i32.lt_u i32.and\n      (if (then local.get $dst local.get $v call ${child} i32.store))\n")
                    };
                    code.push_str(&format!("    local.get $out call $__restrict_scope$scratch i32.const 8 i32.add local.set $dst\n    local.get $p i32.const 8 i32.add local.set $src\n    local.get $src local.get $p i32.load i32.const {size} i32.mul i32.add local.set $stop\n    (block $done (loop $items\n      local.get $src local.get $stop i32.ge_u br_if $done\n{visit}      local.get $src i32.const {size} i32.add local.set $src\n      local.get $dst i32.const {size} i32.add local.set $dst\n      br $items))\n"));
                }
            }
            Type::Generic(n, _) if n == "Range" => {
                code.push_str(
                    "    local.get $p i32.const 8 call $__restrict_scope$copy local.set $out\n",
                );
            }
            Type::Generic(n, args) if n == "Option" || n == "Result" => {
                let variants = if n == "Option" {
                    vec![(0, None), (1, args.first().cloned())]
                } else {
                    vec![(0, args.get(1).cloned()), (1, args.first().cloned())]
                };
                self.scope_variant_code(&mut code, &variants)?;
            }
            Type::Named(n) if self.enums.contains_key(n) => {
                let variants = self.enums[n]
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (i, v.payload.clone()))
                    .collect::<Vec<_>>();
                self.scope_variant_code(&mut code, &variants)?;
            }
            _ => {
                let name = self
                    .source_record_name(ty)
                    .ok_or_else(|| {
                        CodeGenError::UnsupportedFeature(format!(
                            "scope preservation has no layout for {ty}"
                        ))
                    })?
                    .to_string();
                let fields = self
                    .instantiated_record_fields(&name, Some(ty))
                    .ok_or_else(|| CodeGenError::UnsupportedType(ty.to_string()))?;
                let size: usize = fields.iter().map(|(_, t)| self.type_size(t)).sum();
                code.push_str(&format!("    local.get $p i32.const {size} call $__restrict_scope$copy local.set $out\n    local.get $out call $__restrict_scope$scratch local.set $dst\n"));
                let mut offset = 0;
                for (_, field) in &fields {
                    self.scope_field_code(&mut code, field, offset)?;
                    offset += self.type_size(field);
                }
            }
        }
        code.push_str("    local.get $out\n  )\n");
        // A previously forwarded object was already traversed. This also
        // bounds traversal for shared subgraphs and recursive layouts.
        let code = code.replace(
            "local.set $out\n",
            "local.set $out\n    global.get $__restrict_scope$existing (if (then local.get $out return))\n",
        );
        self.scope_helper_code.push_str(&code);
        Ok(Some(helper))
    }

    fn scope_field_code(
        &mut self,
        code: &mut String,
        ty: &Type,
        offset: usize,
    ) -> Result<(), CodeGenError> {
        if let Some(child) = self.scope_promoter(ty)? {
            let call = self.child_call(ty, &child);
            code.push_str(&format!("    local.get $dst\n    local.get $p i32.load offset={offset} {call}\n    i32.store offset={offset}\n"));
        }
        Ok(())
    }

    /// Code that replaces the pointer on the stack by its promoted value. A
    /// child that cannot reach an updatable object and is older than the scope
    /// stays as it is, without a call.
    fn child_call(&self, ty: &Type, helper: &str) -> String {
        if self.type_may_hold_updatable_pointers(ty) {
            format!("call ${helper}")
        } else {
            format!(
                "local.tee $v global.get $__restrict_scope$mark i32.ge_u local.get $v global.get $__restrict_scope$end i32.lt_u i32.and (if (result i32) (then local.get $v call ${helper}) (else local.get $v))"
            )
        }
    }

    fn scope_variant_code(
        &mut self,
        code: &mut String,
        variants: &[(usize, Option<Type>)],
    ) -> Result<(), CodeGenError> {
        for (tag, payload) in variants {
            let size = payload.as_ref().map_or(8, |t| 4 + self.type_size(t));
            code.push_str(&format!("    local.get $p i32.load i32.const {tag} i32.eq\n    (if (then\n      local.get $p i32.const {size} call $__restrict_scope$copy local.set $out\n      local.get $out call $__restrict_scope$scratch local.set $dst\n"));
            if let Some(ty) = payload {
                self.scope_field_code(code, ty, 4)?;
            }
            code.push_str("    ))\n");
        }
        Ok(())
    }

    pub(super) fn generate_scope_helpers(&mut self) -> Result<(), CodeGenError> {
        let mut code = "  (func $__restrict_scope$closure (param $p i32) (result i32)\n    (local $out i32) (local $dst i32) (local $v i32)\n    local.get $p local.get $p i32.load offset=4 call $__restrict_scope$copy local.set $out\n    local.get $out call $__restrict_scope$scratch local.set $dst\n".to_string();
        for (index, captures) in self.scope_closures.clone() {
            code.push_str(&format!(
                "    local.get $p i32.load i32.const {index} i32.eq\n    (if (then\n"
            ));
            let mut offset = 8;
            for ty in captures {
                self.scope_field_code(&mut code, &ty, offset)?;
                offset += self.type_size(&ty);
            }
            code.push_str("    ))\n");
        }
        code.push_str("    local.get $out\n  )\n");
        let code = code.replace(
            "local.set $out\n",
            "local.set $out\n    global.get $__restrict_scope$existing (if (then local.get $out return))\n",
        );
        self.output.push_str(&self.scope_helper_code);
        self.output.push_str(&code);
        Ok(())
    }
}
