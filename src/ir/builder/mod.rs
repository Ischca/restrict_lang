//! Read-only Checked IR builder.
//!
//! This builder does not re-run inference or inspect or mutate affine checker
//! state. Its finalized top-level function signatures are authoritative for the
//! production codegen handoff; bodies and Apply lowering remain a read-only
//! shadow of the existing AST-driven pipeline.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use thiserror::Error;

const FLAT_RECORD_V1_MAX_SLOTS: usize = 16;

use crate::ast::*;
use crate::type_checker::{format_typed_type, CheckedFunctionSignature, TypeChecker, TypedType};

use super::layout::{LayoutId, LayoutKind, LayoutTable};
use super::{
    ApplyFlavor, ApplyIr, BindingId, CalleeProvenance, EnumVariantCalleeIr, ExprId, FinalType,
    FlowSummary, FunctionCalleeIr, HostAbi, InternalOnlyReason, TypedExpr, TypedExprKind, UseEvent,
    UseKind, ValueId, ValueRepr,
};

mod construct;
pub use construct::build_checked_ir;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedProgramIr {
    pub functions: Vec<CheckedFunctionIr>,
    pub layout_table: LayoutTable,
    /// Final logical metadata for named types reachable from checked function
    /// signatures. `LayoutId` remains an internal representation detail and is
    /// intentionally insufficient as a source-language or component ABI type.
    pub named_types: CheckedNamedTypeGraph,
    source_program: Program,
    source_node_ids: Vec<NodeId>,
    /// Finalized expression types recorded by the type checker, keyed only by
    /// the AST `NodeId` of the program this IR was built from. Facts that
    /// still contain `InferVar` or `Projection` are absent, and so is every
    /// synthesized node (`NodeId::DUMMY`). Private so it cannot be rewritten
    /// after construction; read it through `checked_expr_type`.
    checked_expr_types: Arc<BTreeMap<NodeId, FinalType>>,
    sealed_functions: Vec<CheckedFunctionIr>,
    sealed_layout_table: LayoutTable,
    sealed_named_types: CheckedNamedTypeGraph,
    sealed_checked_expr_types: BTreeMap<NodeId, FinalType>,
}

impl CheckedProgramIr {
    /// Checked facts are valid only for the exact resolved AST (or an equal
    /// clone) that produced them. Node numbering alone cannot distinguish two
    /// separately parsed programs with the same shape but different bodies.
    pub(crate) fn matches_source_program(&self, program: &Program) -> bool {
        &self.source_program == program && self.source_node_ids == collect_node_ids(program)
    }

    pub(crate) fn is_unmodified(&self) -> bool {
        self.functions == self.sealed_functions
            && self.layout_table == self.sealed_layout_table
            && self.named_types == self.sealed_named_types
            && *self.checked_expr_types == self.sealed_checked_expr_types
    }

    /// Finalized checker type for the expression with this `NodeId`, if one
    /// was recorded. Valid only for the program this IR matches
    /// (`matches_source_program`).
    pub fn checked_expr_type(&self, id: NodeId) -> Option<&FinalType> {
        self.checked_expr_types.get(&id)
    }

    pub fn checked_expr_type_count(&self) -> usize {
        self.checked_expr_types.len()
    }

    /// Shared handle for code generation. The table is immutable once built.
    pub(crate) fn checked_expr_types_handle(&self) -> Arc<BTreeMap<NodeId, FinalType>> {
        Arc::clone(&self.checked_expr_types)
    }

    /// The table must only describe real nodes of the source program: no
    /// dummy ids and no ids that the program does not contain.
    pub(crate) fn validate_checked_expr_types(&self) -> Result<(), IrBuildError> {
        let source_ids: HashSet<NodeId> = self.source_node_ids.iter().copied().collect();
        for id in self.checked_expr_types.keys() {
            if *id == NodeId::DUMMY || !source_ids.contains(id) {
                return Err(shadow_invariant_violation(format!(
                    "checked expression type is keyed by {:?}, which is not a node of the source program",
                    id
                )));
            }
        }
        Ok(())
    }

    /// Facts are keyed by `NodeId`, so two nodes sharing an id would silently
    /// share (and overwrite) one fact. Dummy ids mark synthesized nodes and
    /// are exempt.
    pub(crate) fn validate_source_node_ids_unique(&self) -> Result<(), IrBuildError> {
        let mut seen = HashSet::new();
        for id in &self.source_node_ids {
            if *id != NodeId::DUMMY && !seen.insert(*id) {
                return Err(IrBuildError::DuplicateNodeId(*id));
            }
        }
        Ok(())
    }

    pub fn validate_lowering_summaries(&self) -> Result<(), IrBuildError> {
        self.validate_source_node_ids_unique()?;
        self.named_types.validate(&self.layout_table)?;
        for function in &self.functions {
            for param in &function.params {
                self.named_types
                    .validate_references_from(&param.final_type)?;
            }
            self.named_types
                .validate_references_from(&function.return_type)?;
            function.validate_lowering_summary(&self.layout_table)?;
        }
        self.validate_checked_expr_types()
    }
}

/// A deterministic, checked graph of the concrete and open named types that
/// function signatures can reach. Graph-local ids are dense build artifacts;
/// stable external identities must be derived from `final_type` instead.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CheckedNamedTypeGraph {
    pub declarations: Vec<CheckedNamedTypeIr>,
}

impl CheckedNamedTypeGraph {
    pub fn get(&self, id: CheckedNamedTypeId) -> Option<&CheckedNamedTypeIr> {
        self.declarations.get(id.0 as usize)
    }

    pub fn find(&self, final_type: &FinalType) -> Option<&CheckedNamedTypeIr> {
        self.declarations
            .iter()
            .find(|declaration| declaration.final_type == *final_type)
    }

    pub fn validate(&self, layout_table: &LayoutTable) -> Result<(), IrBuildError> {
        let mut seen_types = Vec::<&FinalType>::new();

        for (index, declaration) in self.declarations.iter().enumerate() {
            if declaration.id != CheckedNamedTypeId(index as u32) {
                return Err(named_type_invariant_violation(format!(
                    "named type id {:?} is not dense at declaration index {}",
                    declaration.id, index
                )));
            }
            if seen_types
                .iter()
                .any(|seen| **seen == declaration.final_type)
            {
                return Err(named_type_invariant_violation(format!(
                    "duplicate named type metadata for {}",
                    format_typed_type(declaration.final_type.as_typed_type())
                )));
            }
            seen_types.push(&declaration.final_type);

            let expected_resolution = named_type_resolution_for(&declaration.final_type);
            if declaration.resolution != expected_resolution {
                return Err(named_type_invariant_violation(format!(
                    "named type {} has stale generic resolution metadata",
                    format_typed_type(declaration.final_type.as_typed_type())
                )));
            }

            if let Some(repr) = declaration.internal_repr {
                validate_repr_for_type(&declaration.final_type, repr, layout_table)?;
            }

            match (declaration.final_type.as_typed_type(), &declaration.kind) {
                (
                    TypedType::Record {
                        name, type_args, ..
                    },
                    CheckedNamedTypeKind::Record { fields },
                ) => validate_checked_record(declaration, name, type_args, fields, layout_table)?,
                (TypedType::Enum { name }, CheckedNamedTypeKind::Enum { variants }) => {
                    validate_checked_enum(declaration, name, variants, layout_table)?
                }
                (ty, _) => {
                    return Err(named_type_invariant_violation(format!(
                        "{} is not paired with matching named type metadata",
                        format_typed_type(ty)
                    )));
                }
            }
        }

        for declaration in &self.declarations {
            match &declaration.kind {
                CheckedNamedTypeKind::Record { fields } => {
                    for field in fields {
                        self.validate_references_from(&field.final_type)?;
                    }
                }
                CheckedNamedTypeKind::Enum { variants } => {
                    for variant in variants {
                        if let Some(payload) = &variant.payload_type {
                            self.validate_references_from(payload)?;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn validate_references_from(&self, final_type: &FinalType) -> Result<(), IrBuildError> {
        validate_named_type_references(self, final_type.as_typed_type())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CheckedNamedTypeId(pub u32);

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedNamedTypeIr {
    pub id: CheckedNamedTypeId,
    /// Exact finalized source type, including concrete generic arguments.
    pub final_type: FinalType,
    /// Internal representation when it was available from a checked signature
    /// or enclosing finalized layout. Open generic paths may leave this absent.
    pub internal_repr: Option<ValueRepr>,
    pub resolution: CheckedNamedTypeResolution,
    pub kind: CheckedNamedTypeKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckedNamedTypeResolution {
    Concrete,
    OpenGeneric { type_params: Vec<String> },
}

impl CheckedNamedTypeResolution {
    pub fn is_concrete(&self) -> bool {
        matches!(self, Self::Concrete)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CheckedNamedTypeKind {
    Record { fields: Vec<CheckedRecordFieldIr> },
    Enum { variants: Vec<CheckedEnumVariantIr> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedRecordFieldIr {
    pub source_index: usize,
    pub source_name: String,
    pub final_type: FinalType,
    pub internal_repr: Option<ValueRepr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedEnumVariantIr {
    pub source_index: usize,
    pub source_name: String,
    pub payload_type: Option<FinalType>,
    pub payload_repr: Option<ValueRepr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedFunctionIr {
    pub name: String,
    pub params: Vec<CheckedParamIr>,
    pub return_type: FinalType,
    pub return_repr: ValueRepr,
    pub bindings: Vec<CheckedBindingIr>,
    pub apply_sites: Vec<NormalizedApplySite>,
    pub typed_exprs: Vec<TypedExpr>,
    pub monomorphic: bool,
    pub lowering: CheckedFunctionLoweringSummary,
}

impl CheckedFunctionIr {
    pub fn validate_shadow_invariants(&self) -> Result<(), IrBuildError> {
        let mut exprs_by_id = HashMap::new();
        let mut expr_positions = HashMap::new();
        let mut value_producers = HashMap::new();

        for (index, expr) in self.typed_exprs.iter().enumerate() {
            if exprs_by_id.insert(expr.id, expr).is_some() {
                return Err(shadow_invariant_violation(format!(
                    "duplicate typed expression id {:?} in {}",
                    expr.id, self.name
                )));
            }
            expr_positions.insert(expr.id, index);
            for value in expr.flow.produced() {
                if value_producers.insert(*value, (index, expr.repr)).is_some() {
                    return Err(shadow_invariant_violation(format!(
                        "value {:?} in {} is produced more than once",
                        value, self.name
                    )));
                }
            }
        }

        let mut bindings_by_id = HashMap::new();
        for binding in &self.bindings {
            if bindings_by_id.insert(binding.id, binding).is_some() {
                return Err(shadow_invariant_violation(format!(
                    "duplicate binding id {:?} in {}",
                    binding.id, self.name
                )));
            }
            if let Some(value) = binding.value {
                if !value_producers.contains_key(&value) {
                    return Err(shadow_invariant_violation(format!(
                        "binding {:?} in {} points at unproduced value {:?}",
                        binding.id, self.name, value
                    )));
                }
            }
        }

        for (index, param) in self.params.iter().enumerate() {
            let binding = bindings_by_id.get(&param.binding).ok_or_else(|| {
                shadow_invariant_violation(format!(
                    "parameter '{}' in {} points at missing binding {:?}",
                    param.name, self.name, param.binding
                ))
            })?;
            if binding.name != param.name
                || binding.source != (CheckedBindingSource::Param { index })
                || binding.value.is_some()
                || binding.final_type != param.final_type
                || binding.repr != param.repr
            {
                return Err(shadow_invariant_violation(format!(
                    "parameter '{}' in {} has stale binding provenance",
                    param.name, self.name
                )));
            }
        }

        // Every binding-read expression must resolve to a binding that this
        // function actually declares. Builder-local BindingIds are not yet stable
        // symbol identities, so the shadow graph at least guarantees that no read
        // dangles past the bindings it was resolved against.
        for expr in &self.typed_exprs {
            if let TypedExprKind::Binding(binding) = &expr.kind {
                if !bindings_by_id.contains_key(binding) {
                    return Err(shadow_invariant_violation(format!(
                        "binding expression {:?} in {} references missing binding {:?}",
                        expr.id, self.name, binding
                    )));
                }
            }
        }

        let apply_expr_count = self
            .typed_exprs
            .iter()
            .filter(|expr| matches!(expr.kind, TypedExprKind::Apply(_)))
            .count();
        if self.apply_sites.len() != apply_expr_count {
            return Err(shadow_invariant_violation(format!(
                "{} has {} apply sites but {} typed apply expressions",
                self.name,
                self.apply_sites.len(),
                apply_expr_count
            )));
        }

        let mut apply_expr_ids = HashSet::new();
        let mut moved_values = HashSet::new();
        for (expected_source_index, site) in self.apply_sites.iter().enumerate() {
            if site.source_index != expected_source_index {
                return Err(shadow_invariant_violation(format!(
                    "apply site in {} has source index {}, expected {}",
                    self.name, site.source_index, expected_source_index
                )));
            }
            let expr = exprs_by_id.get(&site.expr_id).ok_or_else(|| {
                shadow_invariant_violation(format!(
                    "apply site {} in {} points at missing expr {:?}",
                    site.source_index, self.name, site.expr_id
                ))
            })?;
            let TypedExprKind::Apply(apply) = &expr.kind else {
                return Err(shadow_invariant_violation(format!(
                    "apply site {} in {} points at non-apply expr {:?}",
                    site.source_index, self.name, site.expr_id
                )));
            };

            if apply != &site.apply {
                return Err(shadow_invariant_violation(format!(
                    "apply site {} in {} does not match typed expr {:?}",
                    site.source_index, self.name, site.expr_id
                )));
            }
            validate_apply_callee_provenance(&site.apply, site.callee_hint.as_deref(), &self.name)?;
            if expr.value != Some(site.apply.result) {
                return Err(shadow_invariant_violation(format!(
                    "apply site {} in {} result does not match typed expr value",
                    site.source_index, self.name
                )));
            }
            if expr.flow.produced() != [site.apply.result] {
                return Err(shadow_invariant_violation(format!(
                    "apply site {} in {} has invalid produced flow",
                    site.source_index, self.name
                )));
            }
            let expr_index = *expr_positions.get(&expr.id).ok_or_else(|| {
                shadow_invariant_violation(format!(
                    "apply site {} in {} has no expression position",
                    site.source_index, self.name
                ))
            })?;
            let used_values = expr
                .flow
                .uses()
                .iter()
                .map(|event| event.value)
                .collect::<Vec<_>>();
            if used_values != site.apply.args {
                return Err(shadow_invariant_violation(format!(
                    "apply site {} in {} has invalid argument use flow",
                    site.source_index, self.name
                )));
            }
            for event in expr.flow.uses() {
                if event.at != expr.id {
                    return Err(shadow_invariant_violation(format!(
                        "apply site {} in {} has use events at the wrong expr",
                        site.source_index, self.name
                    )));
                }
                let (producer_index, producer_repr) =
                    value_producers.get(&event.value).ok_or_else(|| {
                        shadow_invariant_violation(format!(
                            "apply site {} in {} uses unproduced value {:?}",
                            site.source_index, self.name, event.value
                        ))
                    })?;
                if *producer_index >= expr_index {
                    return Err(shadow_invariant_violation(format!(
                        "apply site {} in {} uses value {:?} before it is produced",
                        site.source_index, self.name, event.value
                    )));
                }
                let expected_kind = use_kind_for_repr(*producer_repr);
                if event.kind != expected_kind {
                    return Err(shadow_invariant_violation(format!(
                        "apply site {} in {} uses value {:?} as {:?}, expected {:?}",
                        site.source_index, self.name, event.value, event.kind, expected_kind
                    )));
                }
                if matches!(event.kind, UseKind::Move | UseKind::Drop)
                    && !moved_values.insert(event.value)
                {
                    return Err(shadow_invariant_violation(format!(
                        "value {:?} in {} is moved more than once",
                        event.value, self.name
                    )));
                }
            }

            apply_expr_ids.insert(site.expr_id);
        }

        for expr in &self.typed_exprs {
            if matches!(expr.kind, TypedExprKind::Apply(_)) && !apply_expr_ids.contains(&expr.id) {
                return Err(shadow_invariant_violation(format!(
                    "typed apply expr {:?} in {} has no apply site",
                    expr.id, self.name
                )));
            }
        }

        Ok(())
    }

    pub fn validate_lowering_summary(
        &self,
        layout_table: &LayoutTable,
    ) -> Result<(), IrBuildError> {
        self.validate_shadow_invariants()?;

        if self.lowering.param_host_abis.len() != self.params.len() {
            return Err(lowering_invariant_violation(format!(
                "{} has {} parameter host ABIs for {} parameters",
                self.name,
                self.lowering.param_host_abis.len(),
                self.params.len()
            )));
        }

        for (index, param) in self.params.iter().enumerate() {
            let expected = param
                .final_type
                .flat_record_v1_host_abi(param.repr, layout_table);
            if self.lowering.param_host_abis[index] != expected {
                return Err(lowering_invariant_violation(format!(
                    "{} parameter '{}' host ABI summary is stale",
                    self.name, param.name
                )));
            }
        }

        let expected_return_host_abi = self
            .return_type
            .flat_record_v1_host_abi(self.return_repr, layout_table);
        if self.lowering.return_host_abi != expected_return_host_abi {
            return Err(lowering_invariant_violation(format!(
                "{} return host ABI summary is stale",
                self.name
            )));
        }

        let required_layouts = collect_required_layouts(
            &self.params,
            self.return_repr,
            &self.typed_exprs,
            layout_table,
        );
        if self.lowering.required_layouts != required_layouts {
            return Err(lowering_invariant_violation(format!(
                "{} required layout summary is stale",
                self.name
            )));
        }

        for layout in &self.lowering.required_layouts {
            if layout_table.get(*layout).is_none() {
                return Err(lowering_invariant_violation(format!(
                    "{} references missing layout {:?}",
                    self.name, layout
                )));
            }
        }

        let signature_surface_ready = self.monomorphic
            && self.lowering.declared_type_params.is_empty()
            && self.lowering.temporal_constraints.is_empty();
        let expected_v001_host_abi_eligible = signature_surface_ready
            && self
                .lowering
                .param_host_abis
                .iter()
                .all(HostAbi::is_v001_exportable)
            && self.lowering.return_host_abi.is_v001_exportable();
        if self.lowering.readiness.v001_host_abi_eligible != expected_v001_host_abi_eligible {
            return Err(lowering_invariant_violation(format!(
                "{} v0.0.1 host ABI readiness summary is stale",
                self.name
            )));
        }

        let expected_flat_record_v1_host_abi_eligible = signature_surface_ready
            && flat_record_v1_signature_is_eligible(
                &self.lowering.param_host_abis,
                &self.lowering.return_host_abi,
            );
        if self.lowering.readiness.flat_record_v1_host_abi_eligible
            != expected_flat_record_v1_host_abi_eligible
        {
            return Err(lowering_invariant_violation(format!(
                "{} flat-record-v1 host ABI readiness summary is stale",
                self.name
            )));
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedParamIr {
    pub name: String,
    pub binding: BindingId,
    pub final_type: FinalType,
    pub repr: ValueRepr,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedBindingIr {
    pub id: BindingId,
    pub name: String,
    pub mutable: bool,
    pub source: CheckedBindingSource,
    pub value: Option<ValueId>,
    pub final_type: FinalType,
    pub repr: ValueRepr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckedBindingSource {
    Param { index: usize },
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedFunctionLoweringSummary {
    pub source_exported: bool,
    pub declared_type_params: Vec<String>,
    pub temporal_constraints: Vec<CheckedTemporalConstraintIr>,
    pub param_host_abis: Vec<HostAbi>,
    pub return_host_abi: HostAbi,
    pub body_result: Option<ValueId>,
    pub required_layouts: Vec<LayoutId>,
    pub readiness: LoweringReadiness,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedTemporalConstraintIr {
    pub inner: String,
    pub outer: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoweringReadiness {
    pub v001_host_abi_eligible: bool,
    pub flat_record_v1_host_abi_eligible: bool,
    pub internal_layout_ready: bool,
    pub host_abi_blockers: Vec<HostAbiBlocker>,
    pub internal_lowering_blockers: Vec<InternalLoweringBlocker>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostAbiBlocker {
    DeclaredTypeParam(String),
    TemporalConstraint(CheckedTemporalConstraintIr),
    NonMonomorphicSignature,
    ParamInternalOnly {
        name: String,
        reason: InternalOnlyReason,
    },
    ReturnInternalOnly {
        reason: InternalOnlyReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InternalLoweringBlocker {
    MissingBodyResult,
    MissingBodyProducer(ValueId),
    BodyResultTypeMismatch {
        value: ValueId,
        expected: String,
        actual: String,
    },
    MissingRequiredLayout(LayoutId),
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedApplySite {
    pub source_index: usize,
    pub expr_id: ExprId,
    pub callee_hint: Option<String>,
    pub apply: ApplyIr,
}

#[derive(Debug, Clone, PartialEq)]
struct PendingApply {
    callee_hint: Option<String>,
    apply: ApplyIr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingScopeEntry {
    Known(BindingId),
    ShadowOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IrBuildError {
    #[error("checked return type is missing for function '{0}'")]
    MissingCheckedReturn(String),
    #[error("a checked expression type is missing")]
    MissingCheckedExprType(String),
    #[error("a checked Apply value is missing")]
    MissingApplyValue(String),
    #[error("a checked value representation is missing")]
    MissingValueRepr(ValueId),
    #[error("checked IR shadow invariants are inconsistent")]
    ShadowInvariantViolation(String),
    #[error("checked IR lowering summaries are inconsistent")]
    LoweringInvariantViolation(String),
    #[error("checked IR named type metadata is inconsistent")]
    NamedTypeInvariantViolation(String),
    #[error("checked IR contains an unfinalized type")]
    UnfinalizedType(String),
    #[error("the source program numbers two expressions with the same node id {0:?}")]
    DuplicateNodeId(NodeId),
}

impl From<super::IrError> for IrBuildError {
    fn from(value: super::IrError) -> Self {
        match value {
            super::IrError::UnfinalizedType(ty) => IrBuildError::UnfinalizedType(ty),
            super::IrError::AffineDoubleUse(value) => {
                shadow_invariant_violation(format!("unexpected affine double-use for {:?}", value))
            }
        }
    }
}

fn missing_apply_value(value: &str) -> IrBuildError {
    IrBuildError::MissingApplyValue(value.to_string())
}

fn named_type_invariant_violation(message: String) -> IrBuildError {
    IrBuildError::NamedTypeInvariantViolation(message)
}

// Gathers every finalized fact needed for one function's lowering summary in a
// single pass; the parameters are cohesive inputs rather than separable concerns,
// so they stay positional instead of being grouped into a one-off struct.
#[allow(clippy::too_many_arguments)]
fn build_lowering_summary(
    source_exported: bool,
    signature: &CheckedFunctionSignature,
    params: &[CheckedParamIr],
    return_type: &FinalType,
    return_repr: ValueRepr,
    body_result: Option<ValueId>,
    typed_exprs: &[TypedExpr],
    layout_table: &LayoutTable,
    monomorphic: bool,
) -> CheckedFunctionLoweringSummary {
    let declared_type_params = signature
        .type_params
        .iter()
        .map(format_type_param_name)
        .collect::<Vec<_>>();
    let temporal_constraints = signature
        .temporal_constraints
        .iter()
        .map(|constraint| CheckedTemporalConstraintIr {
            inner: constraint.inner.clone(),
            outer: constraint.outer.clone(),
        })
        .collect::<Vec<_>>();
    let param_host_abis = params
        .iter()
        .map(|param| {
            param
                .final_type
                .flat_record_v1_host_abi(param.repr, layout_table)
        })
        .collect::<Vec<_>>();
    let return_host_abi = return_type.flat_record_v1_host_abi(return_repr, layout_table);
    let required_layouts = collect_required_layouts(params, return_repr, typed_exprs, layout_table);

    let mut host_abi_blockers = Vec::new();
    for type_param in &declared_type_params {
        host_abi_blockers.push(HostAbiBlocker::DeclaredTypeParam(type_param.clone()));
    }
    for constraint in &temporal_constraints {
        host_abi_blockers.push(HostAbiBlocker::TemporalConstraint(constraint.clone()));
    }
    if !monomorphic {
        host_abi_blockers.push(HostAbiBlocker::NonMonomorphicSignature);
    }
    for (param, abi) in params.iter().zip(&param_host_abis) {
        if let HostAbi::InternalOnly(reason) = abi {
            host_abi_blockers.push(HostAbiBlocker::ParamInternalOnly {
                name: param.name.clone(),
                reason: reason.clone(),
            });
        }
    }
    if let HostAbi::InternalOnly(reason) = &return_host_abi {
        host_abi_blockers.push(HostAbiBlocker::ReturnInternalOnly {
            reason: reason.clone(),
        });
    }

    let mut internal_lowering_blockers = Vec::new();
    if !matches!(
        return_type.as_typed_type(),
        crate::type_checker::TypedType::Unit
    ) {
        match body_result {
            Some(value) => match producer_for_value(typed_exprs, value) {
                Some(producer) if producer.final_type != *return_type => {
                    internal_lowering_blockers.push(
                        InternalLoweringBlocker::BodyResultTypeMismatch {
                            value,
                            expected: crate::type_checker::format_typed_type(
                                return_type.as_typed_type(),
                            ),
                            actual: crate::type_checker::format_typed_type(
                                producer.final_type.as_typed_type(),
                            ),
                        },
                    );
                }
                Some(_) => {}
                None => internal_lowering_blockers
                    .push(InternalLoweringBlocker::MissingBodyProducer(value)),
            },
            None => internal_lowering_blockers.push(InternalLoweringBlocker::MissingBodyResult),
        }
    }
    for layout in &required_layouts {
        if layout_table.get(*layout).is_none() {
            internal_lowering_blockers
                .push(InternalLoweringBlocker::MissingRequiredLayout(*layout));
        }
    }

    let v001_host_abi_eligible = host_abi_blockers.is_empty()
        && monomorphic
        && param_host_abis.iter().all(HostAbi::is_v001_exportable)
        && return_host_abi.is_v001_exportable();
    let flat_record_v1_host_abi_eligible = host_abi_blockers.is_empty()
        && monomorphic
        && flat_record_v1_signature_is_eligible(&param_host_abis, &return_host_abi);

    CheckedFunctionLoweringSummary {
        source_exported,
        declared_type_params,
        temporal_constraints,
        param_host_abis,
        return_host_abi,
        body_result,
        required_layouts,
        readiness: LoweringReadiness {
            v001_host_abi_eligible,
            flat_record_v1_host_abi_eligible,
            internal_layout_ready: internal_lowering_blockers.is_empty(),
            host_abi_blockers,
            internal_lowering_blockers,
        },
    }
}

fn flat_record_v1_signature_is_eligible(params: &[HostAbi], result: &HostAbi) -> bool {
    let parameter_slots = params.iter().try_fold(0usize, |total, abi| {
        total.checked_add(match abi {
            // Preserve the existing dummy-i32 Unit parameter convention.
            HostAbi::Unit | HostAbi::Scalar(_) => 1,
            HostAbi::FlatRecord { fields }
                if (1..=FLAT_RECORD_V1_MAX_SLOTS).contains(&fields.len()) =>
            {
                fields.len()
            }
            HostAbi::FlatRecord { .. } | HostAbi::InternalOnly(_) => return None,
        })
    });
    let Some(parameter_slots) = parameter_slots else {
        return false;
    };
    if parameter_slots > FLAT_RECORD_V1_MAX_SLOTS {
        return false;
    }

    let result_slots = match result {
        HostAbi::Unit => 0,
        HostAbi::Scalar(_) => 1,
        HostAbi::FlatRecord { fields }
            if (1..=FLAT_RECORD_V1_MAX_SLOTS).contains(&fields.len()) =>
        {
            fields.len()
        }
        HostAbi::FlatRecord { .. } | HostAbi::InternalOnly(_) => return false,
    };
    result_slots <= FLAT_RECORD_V1_MAX_SLOTS
}

fn format_type_param_name(param: &TypeParam) -> String {
    if param.is_temporal {
        format!("~{}", param.name)
    } else {
        param.name.clone()
    }
}

fn contains_record_layout_type_param(ty: &TypedType) -> bool {
    match ty {
        TypedType::TypeParam(_) | TypedType::InferVar(_) | TypedType::Projection { .. } => true,
        TypedType::Record { type_args, .. } => {
            type_args.iter().any(contains_record_layout_type_param)
        }
        TypedType::Function {
            params,
            return_type,
        } => {
            params.iter().any(contains_record_layout_type_param)
                || contains_record_layout_type_param(return_type)
        }
        TypedType::Option(inner)
        | TypedType::List(inner)
        | TypedType::Array(inner, _)
        | TypedType::Temporal {
            base_type: inner, ..
        } => contains_record_layout_type_param(inner),
        TypedType::Result(ok, err) => {
            contains_record_layout_type_param(ok) || contains_record_layout_type_param(err)
        }
        TypedType::Int32
        | TypedType::Int64
        | TypedType::Float64
        | TypedType::Boolean
        | TypedType::String
        | TypedType::Char
        | TypedType::Enum { .. }
        | TypedType::Unit => false,
    }
}

fn named_type_resolution_for(final_type: &FinalType) -> CheckedNamedTypeResolution {
    let mut type_params = Vec::new();
    collect_type_param_names(final_type.as_typed_type(), &mut type_params);
    if type_params.is_empty() {
        CheckedNamedTypeResolution::Concrete
    } else {
        CheckedNamedTypeResolution::OpenGeneric { type_params }
    }
}

fn collect_type_param_names(ty: &TypedType, names: &mut Vec<String>) {
    match ty {
        TypedType::TypeParam(name) => {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        TypedType::Record { type_args, .. } => {
            for type_arg in type_args {
                collect_type_param_names(type_arg, names);
            }
        }
        TypedType::Function {
            params,
            return_type,
        } => {
            for param in params {
                collect_type_param_names(param, names);
            }
            collect_type_param_names(return_type, names);
        }
        TypedType::Option(inner)
        | TypedType::List(inner)
        | TypedType::Array(inner, _)
        | TypedType::Temporal {
            base_type: inner, ..
        } => collect_type_param_names(inner, names),
        TypedType::Result(ok, err) => {
            collect_type_param_names(ok, names);
            collect_type_param_names(err, names);
        }
        TypedType::Int32
        | TypedType::Int64
        | TypedType::Float64
        | TypedType::Boolean
        | TypedType::String
        | TypedType::Char
        | TypedType::Unit
        | TypedType::Enum { .. }
        | TypedType::InferVar(_)
        | TypedType::Projection { .. } => {}
    }
}

fn validate_checked_record(
    declaration: &CheckedNamedTypeIr,
    name: &str,
    type_args: &[TypedType],
    fields: &[CheckedRecordFieldIr],
    layout_table: &LayoutTable,
) -> Result<(), IrBuildError> {
    let mut names = HashSet::new();
    for (index, field) in fields.iter().enumerate() {
        if field.source_index != index {
            return Err(named_type_invariant_violation(format!(
                "record {name} field '{}' has stale source index {}",
                field.source_name, field.source_index
            )));
        }
        if !names.insert(field.source_name.as_str()) {
            return Err(named_type_invariant_violation(format!(
                "record {name} repeats field '{}'",
                field.source_name
            )));
        }
        if let Some(repr) = field.internal_repr {
            validate_repr_for_type(&field.final_type, repr, layout_table)?;
        }
    }

    let Some(root_repr) = declaration.internal_repr else {
        return Ok(());
    };
    let ValueRepr::Ref(layout_id) = root_repr else {
        return Err(named_type_invariant_violation(format!(
            "record {name} does not use an internal reference representation"
        )));
    };
    let descriptor = layout_table.get(layout_id).ok_or_else(|| {
        named_type_invariant_violation(format!(
            "record {name} references missing layout {:?}",
            layout_id
        ))
    })?;

    match &descriptor.kind {
        LayoutKind::Record(layout) => {
            let expected_type_args = type_args.iter().map(format_typed_type).collect::<Vec<_>>();
            if layout.name != name || layout.type_args != expected_type_args {
                return Err(named_type_invariant_violation(format!(
                    "record {name} points at a different nominal layout"
                )));
            }
            if declaration.resolution.is_concrete() {
                if layout.fields.len() != fields.len() {
                    return Err(named_type_invariant_violation(format!(
                        "concrete record {name} has incomplete internal field metadata"
                    )));
                }
                for (field, layout_field) in fields.iter().zip(&layout.fields) {
                    if field.source_name != layout_field.name
                        || field.internal_repr != Some(layout_field.element.repr)
                    {
                        return Err(named_type_invariant_violation(format!(
                            "record {name} field '{}' disagrees with its internal layout",
                            field.source_name
                        )));
                    }
                }
            }
        }
        LayoutKind::Range(layout) if name == "Range" => {
            if declaration.resolution.is_concrete()
                && fields
                    .iter()
                    .any(|field| field.internal_repr != Some(layout.endpoint.repr))
            {
                return Err(named_type_invariant_violation(
                    "Range field metadata disagrees with its internal layout".to_string(),
                ));
            }
        }
        _ => {
            return Err(named_type_invariant_violation(format!(
                "record {name} references a non-record layout"
            )));
        }
    }

    Ok(())
}

fn validate_checked_enum(
    declaration: &CheckedNamedTypeIr,
    name: &str,
    variants: &[CheckedEnumVariantIr],
    layout_table: &LayoutTable,
) -> Result<(), IrBuildError> {
    let mut names = HashSet::new();
    for (index, variant) in variants.iter().enumerate() {
        if variant.source_index != index {
            return Err(named_type_invariant_violation(format!(
                "enum {name} variant '{}' has stale source index {}",
                variant.source_name, variant.source_index
            )));
        }
        if !names.insert(variant.source_name.as_str()) {
            return Err(named_type_invariant_violation(format!(
                "enum {name} repeats variant '{}'",
                variant.source_name
            )));
        }
        match (&variant.payload_type, variant.payload_repr) {
            (Some(payload_type), Some(payload_repr)) => {
                validate_repr_for_type(payload_type, payload_repr, layout_table)?;
            }
            (None, None) => {}
            (Some(_), None) if declaration.internal_repr.is_none() => {}
            _ => {
                return Err(named_type_invariant_violation(format!(
                    "enum {name} variant '{}' has stale payload representation metadata",
                    variant.source_name
                )));
            }
        }
    }

    let Some(ValueRepr::Ref(layout_id)) = declaration.internal_repr else {
        if declaration.internal_repr.is_some() {
            return Err(named_type_invariant_violation(format!(
                "enum {name} does not use an internal reference representation"
            )));
        }
        return Ok(());
    };
    let descriptor = layout_table.get(layout_id).ok_or_else(|| {
        named_type_invariant_violation(format!(
            "enum {name} references missing layout {:?}",
            layout_id
        ))
    })?;
    let LayoutKind::Sum(layout) = &descriptor.kind else {
        return Err(named_type_invariant_violation(format!(
            "enum {name} references a non-sum layout"
        )));
    };
    if layout.type_name != name || layout.variants.len() != variants.len() {
        return Err(named_type_invariant_violation(format!(
            "enum {name} disagrees with its internal variant layout"
        )));
    }
    for (variant, layout_variant) in variants.iter().zip(&layout.variants) {
        let layout_payload = layout_variant.payload.as_ref().map(|payload| payload.repr);
        if variant.source_index as u32 != layout_variant.tag
            || variant.source_name != layout_variant.name
            || variant.payload_repr != layout_payload
        {
            return Err(named_type_invariant_violation(format!(
                "enum {name} variant '{}' disagrees with its internal layout",
                variant.source_name
            )));
        }
    }

    Ok(())
}

fn validate_repr_for_type(
    final_type: &FinalType,
    repr: ValueRepr,
    layout_table: &LayoutTable,
) -> Result<(), IrBuildError> {
    if repr_matches_type(final_type.as_typed_type(), repr, layout_table) {
        return Ok(());
    }
    Err(named_type_invariant_violation(format!(
        "{} has an incompatible internal representation {:?}",
        format_typed_type(final_type.as_typed_type()),
        repr
    )))
}

fn repr_matches_type(ty: &TypedType, repr: ValueRepr, layout_table: &LayoutTable) -> bool {
    match ty {
        TypedType::Unit => repr == ValueRepr::Unit,
        TypedType::Int32 | TypedType::Boolean | TypedType::Char => {
            repr == ValueRepr::Scalar(super::ScalarRepr::I32)
        }
        TypedType::Int64 => repr == ValueRepr::Scalar(super::ScalarRepr::I64),
        TypedType::Float64 => repr == ValueRepr::Scalar(super::ScalarRepr::F64),
        TypedType::String => repr_has_layout(repr, layout_table, |kind| {
            matches!(kind, LayoutKind::String(_))
        }),
        TypedType::List(_) => repr_has_layout(repr, layout_table, |kind| {
            matches!(kind, LayoutKind::List(_))
        }),
        TypedType::Array(_, _) => repr_has_layout(repr, layout_table, |kind| {
            matches!(kind, LayoutKind::Array(_))
        }),
        TypedType::Option(_) | TypedType::Result(_, _) | TypedType::Enum { .. } => {
            repr_has_layout(repr, layout_table, |kind| {
                matches!(kind, LayoutKind::Sum(_))
            })
        }
        TypedType::Record { name, .. } => repr_has_layout(repr, layout_table, |kind| {
            matches!(kind, LayoutKind::Record(_))
                || (name == "Range" && matches!(kind, LayoutKind::Range(_)))
        }),
        TypedType::Function { .. } => match repr {
            ValueRepr::Closure { layout, .. } => layout_table
                .get(layout)
                .is_some_and(|descriptor| matches!(descriptor.kind, LayoutKind::Closure(_))),
            _ => false,
        },
        TypedType::Temporal { base_type, .. } => repr_matches_type(base_type, repr, layout_table),
        TypedType::TypeParam(_) => repr_has_layout(repr, layout_table, |kind| {
            matches!(kind, LayoutKind::Opaque(_))
        }),
        TypedType::InferVar(_) | TypedType::Projection { .. } => false,
    }
}

fn repr_has_layout(
    repr: ValueRepr,
    layout_table: &LayoutTable,
    expected: impl FnOnce(&LayoutKind) -> bool,
) -> bool {
    let ValueRepr::Ref(layout) = repr else {
        return false;
    };
    layout_table
        .get(layout)
        .is_some_and(|descriptor| expected(&descriptor.kind))
}

fn validate_named_type_references(
    graph: &CheckedNamedTypeGraph,
    ty: &TypedType,
) -> Result<(), IrBuildError> {
    match ty {
        TypedType::Record {
            name, type_args, ..
        } if name == "Range" => {
            for type_arg in type_args {
                validate_named_type_references(graph, type_arg)?;
            }
        }
        TypedType::Record { type_args, .. } => {
            let final_type = FinalType::new(ty.clone())?;
            if graph.find(&final_type).is_none() {
                return Err(named_type_invariant_violation(format!(
                    "named type graph is missing {}",
                    format_typed_type(ty)
                )));
            }
            for type_arg in type_args {
                validate_named_type_references(graph, type_arg)?;
            }
        }
        TypedType::Enum { .. } => {
            let final_type = FinalType::new(ty.clone())?;
            if graph.find(&final_type).is_none() {
                return Err(named_type_invariant_violation(format!(
                    "named type graph is missing {}",
                    format_typed_type(ty)
                )));
            }
        }
        TypedType::Function {
            params,
            return_type,
        } => {
            for param in params {
                validate_named_type_references(graph, param)?;
            }
            validate_named_type_references(graph, return_type)?;
        }
        TypedType::Option(inner)
        | TypedType::List(inner)
        | TypedType::Array(inner, _)
        | TypedType::Temporal {
            base_type: inner, ..
        } => validate_named_type_references(graph, inner)?,
        TypedType::Result(ok, err) => {
            validate_named_type_references(graph, ok)?;
            validate_named_type_references(graph, err)?;
        }
        TypedType::Int32
        | TypedType::Int64
        | TypedType::Float64
        | TypedType::Boolean
        | TypedType::String
        | TypedType::Char
        | TypedType::Unit
        | TypedType::TypeParam(_) => {}
        TypedType::InferVar(_) | TypedType::Projection { .. } => {
            return Err(named_type_invariant_violation(format!(
                "named type graph contains unfinalized reference {}",
                format_typed_type(ty)
            )));
        }
    }
    Ok(())
}

fn producer_for_value(typed_exprs: &[TypedExpr], value: ValueId) -> Option<&TypedExpr> {
    typed_exprs
        .iter()
        .find(|expr| expr.flow.produced().contains(&value))
}

fn collect_required_layouts(
    params: &[CheckedParamIr],
    return_repr: ValueRepr,
    typed_exprs: &[TypedExpr],
    layout_table: &LayoutTable,
) -> Vec<LayoutId> {
    let mut layouts = HashSet::new();
    for param in params {
        collect_layouts_from_repr(param.repr, layout_table, &mut layouts);
    }
    collect_layouts_from_repr(return_repr, layout_table, &mut layouts);
    for expr in typed_exprs {
        collect_layouts_from_repr(expr.repr, layout_table, &mut layouts);
    }

    let mut layouts = layouts.into_iter().collect::<Vec<_>>();
    layouts.sort_by_key(|layout| layout.0);
    layouts
}

fn collect_layouts_from_repr(
    repr: ValueRepr,
    layout_table: &LayoutTable,
    layouts: &mut HashSet<LayoutId>,
) {
    match repr {
        ValueRepr::Ref(layout) | ValueRepr::Closure { layout, .. } => {
            collect_layout(layout, layout_table, layouts);
        }
        ValueRepr::Unit | ValueRepr::Scalar(_) => {}
    }
}

fn collect_layout(layout: LayoutId, layout_table: &LayoutTable, layouts: &mut HashSet<LayoutId>) {
    if !layouts.insert(layout) {
        return;
    }

    let Some(descriptor) = layout_table.get(layout) else {
        return;
    };

    match &descriptor.kind {
        LayoutKind::String(_) | LayoutKind::Opaque(_) => {}
        LayoutKind::List(list) => {
            collect_layouts_from_repr(list.element.repr, layout_table, layouts);
        }
        LayoutKind::Array(array) => {
            collect_layouts_from_repr(array.element.repr, layout_table, layouts);
        }
        LayoutKind::Range(range) => {
            collect_layouts_from_repr(range.endpoint.repr, layout_table, layouts);
        }
        LayoutKind::Record(record) => {
            for field in &record.fields {
                collect_layouts_from_repr(field.element.repr, layout_table, layouts);
            }
        }
        LayoutKind::Sum(sum) => {
            for variant in &sum.variants {
                if let Some(payload) = &variant.payload {
                    collect_layouts_from_repr(payload.repr, layout_table, layouts);
                }
            }
        }
        LayoutKind::Closure(closure) => {
            for param in &closure.params {
                collect_layouts_from_repr(param.repr, layout_table, layouts);
            }
            collect_layouts_from_repr(closure.result.repr, layout_table, layouts);
            for capture in &closure.captures {
                collect_layouts_from_repr(capture.repr, layout_table, layouts);
            }
        }
    }
}

fn use_kind_for_repr(repr: ValueRepr) -> UseKind {
    match repr {
        ValueRepr::Unit | ValueRepr::Scalar(_) => UseKind::ReadCopy,
        ValueRepr::Ref(_) | ValueRepr::Closure { .. } => UseKind::Move,
    }
}

fn validate_apply_callee_provenance(
    apply: &ApplyIr,
    callee_hint: Option<&str>,
    function_name: &str,
) -> Result<(), IrBuildError> {
    let CalleeProvenance::TopLevelFunction(callee) = &apply.callee_provenance else {
        if let CalleeProvenance::EnumVariant(variant) = &apply.callee_provenance {
            if variant.enum_name.is_empty() || variant.variant_name.is_empty() {
                return Err(shadow_invariant_violation(format!(
                    "apply in {} has incomplete enum constructor provenance",
                    function_name
                )));
            }
            if let Some(hint) = callee_hint {
                let qualified = format!("{}::{}", variant.enum_name, variant.variant_name);
                if hint != qualified {
                    return Err(shadow_invariant_violation(format!(
                        "apply in {} has callee hint '{}' but enum constructor '{}'",
                        function_name, hint, qualified
                    )));
                }
            }
        }
        return Ok(());
    };
    if callee.name.is_empty() {
        return Err(shadow_invariant_violation(format!(
            "apply in {} has empty top-level callee name",
            function_name
        )));
    }
    if let Some(hint) = callee_hint {
        if hint != callee.name {
            return Err(shadow_invariant_violation(format!(
                "apply in {} has callee hint '{}' but top-level callee '{}'",
                function_name, hint, callee.name
            )));
        }
    }
    let expected_monomorphic =
        callee.return_type.is_monomorphic() && callee.params.iter().all(FinalType::is_monomorphic);
    if callee.monomorphic != expected_monomorphic {
        return Err(shadow_invariant_violation(format!(
            "apply in {} has stale monomorphic callee provenance for '{}'",
            function_name, callee.name
        )));
    }
    Ok(())
}

fn shadow_invariant_violation(message: String) -> IrBuildError {
    IrBuildError::ShadowInvariantViolation(message)
}

fn lowering_invariant_violation(message: String) -> IrBuildError {
    IrBuildError::LoweringInvariantViolation(message)
}

fn is_literal_expr(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::IntLit(_)
            | ExprKind::FloatLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::BoolLit(_)
            | ExprKind::Unit
            | ExprKind::ListLit(_)
            | ExprKind::ArrayLit(_)
    )
}

fn callee_hint(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Ident(name) => Some(name.clone()),
        ExprKind::FieldAccess(_, field) => Some(field.clone()),
        ExprKind::VariantRef(path) => Some(format!("{}::{}", path.enum_name, path.variant_name)),
        _ => None,
    }
}

fn pattern_bound_names(pattern: &Pattern) -> Vec<String> {
    let mut names = Vec::new();
    collect_pattern_bound_names(pattern, &mut names);
    names
}

fn collect_pattern_bound_names(pattern: &Pattern, names: &mut Vec<String>) {
    match pattern {
        Pattern::Ident(name) if name != "_" => names.push(name.clone()),
        Pattern::Record(_, fields) => {
            for (_, field_pattern) in fields {
                collect_pattern_bound_names(field_pattern, names);
            }
        }
        Pattern::RecordDestruct { fields, rest, .. } => {
            for (_, field_pattern) in fields {
                collect_pattern_bound_names(field_pattern, names);
            }
            if let Some(rest) = rest {
                if rest != "_" {
                    names.push(rest.clone());
                }
            }
        }
        Pattern::Some(inner) | Pattern::Ok(inner) | Pattern::Err(inner) => {
            collect_pattern_bound_names(inner, names);
        }
        Pattern::EnumVariant { payload, .. } => {
            if let Some(payload) = payload {
                collect_pattern_bound_names(payload, names);
            }
        }
        Pattern::ListCons(head, tail) => {
            collect_pattern_bound_names(head, names);
            collect_pattern_bound_names(tail, names);
        }
        Pattern::ListExact(patterns) => {
            for pattern in patterns {
                collect_pattern_bound_names(pattern, names);
            }
        }
        Pattern::Wildcard
        | Pattern::Literal(_)
        | Pattern::None
        | Pattern::EmptyList
        | Pattern::Ident(_) => {}
    }
}
