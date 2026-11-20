//! Tests for the Checked IR builder.

use super::*;
use crate::ir::layout::LayoutId;
use crate::ir::{HostAbi, InternalOnlyReason, ScalarRepr};
use crate::parser::parse_program;
use crate::type_checker::TypedType;

const FLAT_RECORD_V1_SOURCE: &str = r#"
export record FlatScore {
    int32_value: Int32,
    int64_value: Int64,
    float64_value: Float64,
    boolean_value: Boolean,
    char_value: Char,
    int32_2: Int32,
    int64_2: Int64,
    float64_2: Float64,
    boolean_2: Boolean,
    char_2: Char,
    int32_3: Int32,
    int64_3: Int64,
    float64_3: Float64,
    boolean_3: Boolean,
    char_3: Char,
    int32_4: Int32
}

export fun keep_flat_score: (score: FlatScore) -> FlatScore = {
    score
}
"#;

fn checked_ir(source: &str) -> CheckedProgramIr {
    let (remaining, program) = parse_program(source).expect("source should parse");
    assert!(remaining.trim().is_empty(), "unparsed input: {remaining:?}");
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .expect("source should type-check");
    build_checked_ir(&program, &checker).expect("checked IR should build")
}

fn scalar_test_lowering_summary() -> CheckedFunctionLoweringSummary {
    CheckedFunctionLoweringSummary {
        source_exported: false,
        declared_type_params: Vec::new(),
        temporal_constraints: Vec::new(),
        param_host_abis: Vec::new(),
        return_host_abi: HostAbi::Scalar(ScalarRepr::I32),
        body_result: None,
        required_layouts: Vec::new(),
        readiness: LoweringReadiness {
            v001_host_abi_eligible: true,
            flat_record_v1_host_abi_eligible: true,
            internal_layout_ready: false,
            host_abi_blockers: Vec::new(),
            internal_lowering_blockers: vec![InternalLoweringBlocker::MissingBodyResult],
        },
    }
}

#[test]
fn builder_collects_checked_function_signature() {
    let ir = checked_ir(
        r#"
fun add_one: (value: Int32) -> Int32 = {
    value + 1
}
"#,
    );

    assert_eq!(ir.functions.len(), 1);
    let function = &ir.functions[0];
    assert_eq!(function.name, "add_one");
    assert_eq!(function.params.len(), 1);
    assert_eq!(function.params[0].name, "value");
    assert_eq!(function.return_type.as_typed_type(), &TypedType::Int32);
    assert!(!function.typed_exprs.is_empty());
    assert!(function.monomorphic);
}

#[test]
fn builder_records_payload_free_enum_constructor_and_sum_layout() {
    let ir = checked_ir(
        r#"
enum ParseState {
    Empty
    Message(String)
}

fun empty: () -> ParseState = {
    () ParseState::Empty
}
"#,
    );

    let function = ir
        .functions
        .iter()
        .find(|function| function.name == "empty")
        .expect("empty IR should be present");
    let site = function
        .apply_sites
        .first()
        .expect("enum constructor Apply should be present");
    assert_eq!(site.apply.flavor, ApplyFlavor::EnumConstructor);
    assert_eq!(site.callee_hint.as_deref(), Some("ParseState::Empty"));
    assert!(matches!(
        &site.apply.callee_provenance,
        CalleeProvenance::EnumVariant(variant)
            if variant.enum_name == "ParseState" && variant.variant_name == "Empty"
    ));

    let ValueRepr::Ref(layout_id) = function.return_repr else {
        panic!("ParseState should use a typed sum ref");
    };
    let LayoutKind::Sum(layout) = &ir
        .layout_table
        .get(layout_id)
        .expect("enum layout should be present")
        .kind
    else {
        panic!("expected Sum layout");
    };
    assert_eq!(layout.type_name, "ParseState");
    assert_eq!(
        layout
            .variants
            .iter()
            .map(|variant| (variant.tag, variant.name.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "Empty"), (1, "Message")]
    );
    assert!(layout.variants[0].payload.is_none());
    assert!(layout.variants[1].payload.is_some());
}

#[test]
fn builder_records_piped_enum_payload_constructor_provenance() {
    let ir = checked_ir(
        r#"
enum ParseState {
    Empty
    Message(String)
}

fun message: (text: String) -> ParseState = {
    text |> ParseState::Message
}
"#,
    );

    let function = ir
        .functions
        .iter()
        .find(|function| function.name == "message")
        .expect("message IR should be present");
    let site = function
        .apply_sites
        .first()
        .expect("piped enum constructor Apply should be present");
    assert_eq!(site.apply.flavor, ApplyFlavor::Pipe);
    assert_eq!(site.callee_hint.as_deref(), Some("ParseState::Message"));
    assert!(matches!(
        &site.apply.callee_provenance,
        CalleeProvenance::EnumVariant(variant)
            if variant.enum_name == "ParseState" && variant.variant_name == "Message"
    ));
    assert_eq!(site.apply.args.len(), 1);
    assert!(function.lowering.readiness.internal_layout_ready);
    assert!(!function.lowering.readiness.v001_host_abi_eligible);
    assert!(!function.lowering.readiness.flat_record_v1_host_abi_eligible);
}

#[test]
fn builder_keeps_generic_signature_non_monomorphic() {
    let ir = checked_ir(
        r#"
fun identity: <T>(value: T) -> T = {
    value
}
"#,
    );

    let function = &ir.functions[0];
    assert_eq!(
        function.return_type.as_typed_type(),
        &TypedType::TypeParam("T".to_string())
    );
    assert!(!function.monomorphic);
}

#[test]
fn builder_keeps_open_generic_record_fields_opaque() {
    let ir = checked_ir(
        r#"
record Box<T> {
    value: T
}

fun keep_box: <T>(item: Box<T>) -> Box<T> = {
    item
}
"#,
    );

    let function = &ir.functions[0];
    let ValueRepr::Ref(layout_id) = function.return_repr else {
        panic!("Box<T> should use a typed ref representation");
    };
    let descriptor = ir
        .layout_table
        .get(layout_id)
        .expect("record layout should be present");
    let LayoutKind::Record(layout) = &descriptor.kind else {
        panic!("expected Record layout descriptor");
    };

    assert_eq!(layout.name, "Box");
    assert_eq!(layout.type_args, vec!["T"]);
    assert!(layout.fields.is_empty());
    assert!(!function.monomorphic);
    assert!(function.lowering.required_layouts.contains(&layout_id));
    assert!(!function.lowering.readiness.v001_host_abi_eligible);
    assert!(!function.lowering.readiness.flat_record_v1_host_abi_eligible);

    let named = ir
        .named_types
        .find(&function.return_type)
        .expect("open Box<T> metadata should remain available");
    assert_eq!(
        named.resolution,
        CheckedNamedTypeResolution::OpenGeneric {
            type_params: vec!["T".to_string()]
        }
    );
    let CheckedNamedTypeKind::Record { fields } = &named.kind else {
        panic!("Box<T> should retain checked record metadata");
    };
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].source_name, "value");
    assert_eq!(
        fields[0].final_type.as_typed_type(),
        &TypedType::TypeParam("T".to_string())
    );
    assert!(fields[0].internal_repr.is_none());
    ir.named_types
        .validate(&ir.layout_table)
        .expect("open generic metadata should be valid checked IR");
}

#[test]
fn builder_preserves_logical_record_field_types_beyond_i32_repr() {
    let ir = checked_ir(
        r#"
record BoundaryRecord {
    count: Int32,
    ready: Boolean,
    marker: Char
}

fun keep: (value: BoundaryRecord) -> BoundaryRecord = { value }
"#,
    );

    let function = &ir.functions[0];
    let named = ir
        .named_types
        .find(&function.return_type)
        .expect("BoundaryRecord metadata should be present");
    assert_eq!(named.resolution, CheckedNamedTypeResolution::Concrete);
    let CheckedNamedTypeKind::Record { fields } = &named.kind else {
        panic!("BoundaryRecord should be a checked record");
    };
    assert_eq!(
        fields
            .iter()
            .map(|field| (field.source_index, field.source_name.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "count"), (1, "ready"), (2, "marker")]
    );
    assert_eq!(
        fields
            .iter()
            .map(|field| field.final_type.as_typed_type())
            .collect::<Vec<_>>(),
        vec![&TypedType::Int32, &TypedType::Boolean, &TypedType::Char]
    );
    assert!(fields
        .iter()
        .all(|field| { field.internal_repr == Some(ValueRepr::Scalar(ScalarRepr::I32)) }));
}

#[test]
fn builder_seals_distinct_concrete_generic_record_instantiations() {
    let ir = checked_ir(
        r#"
record Box<T> {
    value: T
}

fun keep_number: (item: Box<Int64>) -> Box<Int64> = { item }
fun keep_label: (item: Box<String>) -> Box<String> = { item }
"#,
    );

    assert_eq!(ir.named_types.declarations.len(), 2);
    let number = &ir.named_types.declarations[0];
    let label = &ir.named_types.declarations[1];
    assert_ne!(number.final_type, label.final_type);
    assert_eq!(number.resolution, CheckedNamedTypeResolution::Concrete);
    assert_eq!(label.resolution, CheckedNamedTypeResolution::Concrete);

    let CheckedNamedTypeKind::Record {
        fields: number_fields,
    } = &number.kind
    else {
        panic!("Box<Int64> should be a checked record");
    };
    let CheckedNamedTypeKind::Record {
        fields: label_fields,
    } = &label.kind
    else {
        panic!("Box<String> should be a checked record");
    };
    assert_eq!(
        number_fields[0].final_type.as_typed_type(),
        &TypedType::Int64
    );
    assert_eq!(
        label_fields[0].final_type.as_typed_type(),
        &TypedType::String
    );
    assert_eq!(
        number_fields[0].internal_repr,
        Some(ValueRepr::Scalar(ScalarRepr::I64))
    );
    assert!(matches!(
        label_fields[0].internal_repr,
        Some(ValueRepr::Ref(_))
    ));
}

#[test]
fn builder_preserves_enum_case_order_and_payload_final_types() {
    let ir = checked_ir(
        r#"
enum ParseState {
    Empty
    Message(String)
    Code(Int32)
}

fun keep: (state: ParseState) -> ParseState = { state }
"#,
    );

    let function = &ir.functions[0];
    let named = ir
        .named_types
        .find(&function.return_type)
        .expect("ParseState metadata should be present");
    assert_eq!(named.resolution, CheckedNamedTypeResolution::Concrete);
    let CheckedNamedTypeKind::Enum { variants } = &named.kind else {
        panic!("ParseState should be checked enum metadata");
    };
    assert_eq!(
        variants
            .iter()
            .map(|variant| (variant.source_index, variant.source_name.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "Empty"), (1, "Message"), (2, "Code")]
    );
    assert!(variants[0].payload_type.is_none());
    assert!(variants[0].payload_repr.is_none());
    assert_eq!(
        variants[1]
            .payload_type
            .as_ref()
            .map(FinalType::as_typed_type),
        Some(&TypedType::String)
    );
    assert!(matches!(variants[1].payload_repr, Some(ValueRepr::Ref(_))));
    assert_eq!(
        variants[2]
            .payload_type
            .as_ref()
            .map(FinalType::as_typed_type),
        Some(&TypedType::Int32)
    );
    assert_eq!(
        variants[2].payload_repr,
        Some(ValueRepr::Scalar(ScalarRepr::I32))
    );
}

#[test]
fn named_type_graph_validates_recursive_dependencies_cycle_safely() {
    fn record_type(name: &str) -> FinalType {
        FinalType::new(TypedType::Record {
            name: name.to_string(),
            type_args: Vec::new(),
            frozen: false,
            hash: None,
            parent_hash: None,
        })
        .unwrap()
    }

    let left = record_type("Left");
    let right = record_type("Right");
    let graph = CheckedNamedTypeGraph {
        declarations: vec![
            CheckedNamedTypeIr {
                id: CheckedNamedTypeId(0),
                final_type: left.clone(),
                internal_repr: None,
                resolution: CheckedNamedTypeResolution::Concrete,
                kind: CheckedNamedTypeKind::Record {
                    fields: vec![CheckedRecordFieldIr {
                        source_index: 0,
                        source_name: "right".to_string(),
                        final_type: right.clone(),
                        internal_repr: None,
                    }],
                },
            },
            CheckedNamedTypeIr {
                id: CheckedNamedTypeId(1),
                final_type: right,
                internal_repr: None,
                resolution: CheckedNamedTypeResolution::Concrete,
                kind: CheckedNamedTypeKind::Record {
                    fields: vec![CheckedRecordFieldIr {
                        source_index: 0,
                        source_name: "left".to_string(),
                        final_type: left,
                        internal_repr: None,
                    }],
                },
            },
        ],
    };

    graph
        .validate(&LayoutTable::new())
        .expect("recursive graph validation should terminate");
}

#[test]
fn builder_named_type_mutation_breaks_seal_and_validation() {
    let mut ir = checked_ir(
        r#"
record Score { value: Int32 }
fun keep: (score: Score) -> Score = { score }
"#,
    );
    assert!(ir.is_unmodified());

    let CheckedNamedTypeKind::Record { fields } = &mut ir.named_types.declarations[0].kind else {
        panic!("Score should be record metadata");
    };
    fields[0].source_index = 1;

    assert!(!ir.is_unmodified());
    assert!(matches!(
        ir.validate_lowering_summaries(),
        Err(IrBuildError::NamedTypeInvariantViolation(_))
    ));
}

#[test]
fn builder_records_param_binding_provenance() {
    let ir = checked_ir(
        r#"
fun main: (items: List<Int32>) -> List<Int32> = {
    items
}
"#,
    );

    let function = &ir.functions[0];
    let param_binding = function.params[0].binding;

    assert_eq!(function.bindings.len(), 1);
    assert_eq!(function.bindings[0].id, param_binding);
    assert_eq!(function.bindings[0].name, "items");
    assert_eq!(
        function.bindings[0].source,
        CheckedBindingSource::Param { index: 0 }
    );
    assert!(function.bindings[0].value.is_none());
    assert!(function.typed_exprs.iter().any(|expr| {
        matches!(expr.kind, TypedExprKind::Binding(binding) if binding == param_binding)
    }));
}

#[test]
fn builder_records_local_identifier_binding_provenance() {
    let ir = checked_ir(
        r#"
fun keep: (items: List<Int32>) -> List<Int32> = {
    items
}

fun main: (items: List<Int32>) -> List<Int32> = {
    val alias = items;
    alias |> keep
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let alias = main
        .bindings
        .iter()
        .find(|binding| binding.name == "alias")
        .expect("local alias binding should be present");

    assert_eq!(alias.source, CheckedBindingSource::Local);
    assert!(!alias.mutable);
    assert!(alias.value.is_some());

    let pipe_site = main
        .apply_sites
        .iter()
        .find(|site| site.apply.flavor == ApplyFlavor::Pipe)
        .expect("pipe apply should be present");
    let moved_binding_expr = main
        .typed_exprs
        .iter()
        .find(|expr| expr.value == Some(pipe_site.apply.args[0]))
        .expect("pipe argument producer should be present");

    assert!(matches!(
        moved_binding_expr.kind,
        TypedExprKind::Binding(binding) if binding == alias.id
    ));
}

#[test]
fn builder_records_exported_scalar_lowering_readiness() {
    let ir = checked_ir(
        r#"
export fun public_score: (value: Int32) -> Int32 = {
    value + 1
}
"#,
    );

    let function = &ir.functions[0];
    let summary = &function.lowering;

    assert!(summary.source_exported);
    assert!(summary.declared_type_params.is_empty());
    assert_eq!(
        summary.param_host_abis,
        vec![HostAbi::Scalar(ScalarRepr::I32)]
    );
    assert_eq!(summary.return_host_abi, HostAbi::Scalar(ScalarRepr::I32));
    assert!(summary.body_result.is_some());
    assert!(summary.readiness.v001_host_abi_eligible);
    assert!(summary.readiness.flat_record_v1_host_abi_eligible);
    assert!(summary.readiness.internal_layout_ready);
    assert!(summary.readiness.host_abi_blockers.is_empty());
    assert!(summary.readiness.internal_lowering_blockers.is_empty());
}

#[test]
fn builder_blocks_declared_generic_signature_from_v001_host_abi() {
    let ir = checked_ir(
        r#"
fun tagged: <T>(value: Int32) -> Int32 = {
    value
}
"#,
    );

    let function = &ir.functions[0];

    assert!(function.monomorphic);
    assert_eq!(function.lowering.declared_type_params, vec!["T"]);
    assert!(!function.lowering.readiness.v001_host_abi_eligible);
    assert!(!function.lowering.readiness.flat_record_v1_host_abi_eligible);
    assert!(function
        .lowering
        .readiness
        .host_abi_blockers
        .contains(&HostAbiBlocker::DeclaredTypeParam("T".to_string())));
}

#[test]
fn builder_keeps_composite_layout_internal_only() {
    let ir = checked_ir(
        r#"
fun keep_scores: (items: List<Int32>) -> List<Int32> = {
    items
}
"#,
    );

    let function = &ir.functions[0];
    let composite = InternalOnlyReason::CompositeHostAbiUnstable;

    assert!(!function.lowering.readiness.v001_host_abi_eligible);
    assert!(!function.lowering.readiness.flat_record_v1_host_abi_eligible);
    assert!(function.lowering.readiness.internal_layout_ready);
    assert!(!function.lowering.required_layouts.is_empty());
    assert_eq!(function.params[0].repr, function.return_repr);
    let body_result = function
        .lowering
        .body_result
        .expect("composite function should record a body result");
    let body_producer = function
        .typed_exprs
        .iter()
        .find(|expr| expr.flow.produced().contains(&body_result))
        .expect("body result should have a typed producer");
    assert_eq!(body_producer.repr, function.return_repr);
    assert_eq!(
        function.lowering.param_host_abis,
        vec![HostAbi::InternalOnly(composite.clone())]
    );
    assert_eq!(
        function.lowering.return_host_abi,
        HostAbi::InternalOnly(composite.clone())
    );
    assert!(function.lowering.readiness.host_abi_blockers.contains(
        &HostAbiBlocker::ParamInternalOnly {
            name: "items".to_string(),
            reason: composite.clone(),
        }
    ));
    assert!(function
        .lowering
        .readiness
        .host_abi_blockers
        .contains(&HostAbiBlocker::ReturnInternalOnly { reason: composite }));
}

#[test]
fn builder_records_range_layout_for_lowering_readiness() {
    let ir = checked_ir(
        r#"
fun main: () -> Range<Int32> = {
    [1..10]
}
"#,
    );

    let function = &ir.functions[0];
    let ValueRepr::Ref(layout_id) = function.return_repr else {
        panic!("Range<Int32> should use a typed ref representation");
    };
    let descriptor = ir
        .layout_table
        .get(layout_id)
        .expect("range layout should be present");
    let LayoutKind::Range(layout) = &descriptor.kind else {
        panic!("expected Range layout descriptor");
    };

    assert_eq!(layout.start_offset, 0);
    assert_eq!(layout.end_offset, 4);
    assert_eq!(layout.size, 8);
    assert_eq!(layout.align, 4);
    assert!(function.lowering.required_layouts.contains(&layout_id));
    assert!(!function.lowering.readiness.v001_host_abi_eligible);
    assert!(!function.lowering.readiness.flat_record_v1_host_abi_eligible);
    assert!(function.lowering.readiness.internal_layout_ready);
}

#[test]
fn builder_records_source_record_field_layouts_without_host_abi() {
    let ir = checked_ir(
        r#"
record ReleaseScore {
    value: Int32,
    label: String
}

export fun keep_score: (score: ReleaseScore) -> ReleaseScore = {
    score
}
"#,
    );

    let function = &ir.functions[0];
    let ValueRepr::Ref(layout_id) = function.return_repr else {
        panic!("ReleaseScore should use a typed ref representation");
    };
    assert_eq!(function.params[0].repr, function.return_repr);
    let descriptor = ir
        .layout_table
        .get(layout_id)
        .expect("record layout should be present");
    let LayoutKind::Record(layout) = &descriptor.kind else {
        panic!("expected Record layout descriptor");
    };
    assert_eq!(layout.name, "ReleaseScore");
    assert_eq!(layout.fields.len(), 2);
    assert_eq!(layout.fields[0].name, "value");
    assert_eq!(layout.fields[0].offset, 0);
    assert_eq!(
        layout.fields[0].element.repr,
        ValueRepr::Scalar(ScalarRepr::I32)
    );
    assert_eq!(layout.fields[1].name, "label");
    assert_eq!(layout.fields[1].offset, 4);
    let ValueRepr::Ref(string_layout) = layout.fields[1].element.repr else {
        panic!("String field should require a nested layout");
    };

    let composite = InternalOnlyReason::CompositeHostAbiUnstable;
    assert!(function.lowering.required_layouts.contains(&layout_id));
    assert!(function.lowering.required_layouts.contains(&string_layout));
    assert!(function.lowering.source_exported);
    assert!(!function.lowering.readiness.v001_host_abi_eligible);
    assert!(!function.lowering.readiness.flat_record_v1_host_abi_eligible);
    assert!(function.lowering.readiness.internal_layout_ready);
    assert_eq!(
        function.lowering.param_host_abis,
        vec![HostAbi::InternalOnly(composite.clone())]
    );
    assert_eq!(
        function.lowering.return_host_abi,
        HostAbi::InternalOnly(composite.clone())
    );
    assert!(function.lowering.readiness.host_abi_blockers.contains(
        &HostAbiBlocker::ParamInternalOnly {
            name: "score".to_string(),
            reason: composite.clone(),
        }
    ));
    assert!(function
        .lowering
        .readiness
        .host_abi_blockers
        .contains(&HostAbiBlocker::ReturnInternalOnly { reason: composite }));
}

#[test]
fn builder_resolves_opt_in_flat_record_v1_host_abi_from_layout() {
    let ir = checked_ir(FLAT_RECORD_V1_SOURCE);
    let function = &ir.functions[0];
    let expected_fields = vec![
        ScalarRepr::I32,
        ScalarRepr::I64,
        ScalarRepr::F64,
        ScalarRepr::I32,
        ScalarRepr::I32,
        ScalarRepr::I32,
        ScalarRepr::I64,
        ScalarRepr::F64,
        ScalarRepr::I32,
        ScalarRepr::I32,
        ScalarRepr::I32,
        ScalarRepr::I64,
        ScalarRepr::F64,
        ScalarRepr::I32,
        ScalarRepr::I32,
        ScalarRepr::I32,
    ];
    let expected_abi = HostAbi::FlatRecord {
        fields: expected_fields,
    };

    assert!(function.lowering.source_exported);
    assert_eq!(
        function.params[0].final_type.host_abi(),
        HostAbi::InternalOnly(InternalOnlyReason::CompositeHostAbiUnstable)
    );
    assert_eq!(
        function.lowering.param_host_abis,
        vec![expected_abi.clone()]
    );
    assert_eq!(function.lowering.return_host_abi, expected_abi);
    assert!(!function.lowering.return_host_abi.is_v001_exportable());
    assert!(!function.lowering.readiness.v001_host_abi_eligible);
    assert!(function.lowering.readiness.flat_record_v1_host_abi_eligible);
    assert!(function.lowering.readiness.host_abi_blockers.is_empty());
    assert!(function.lowering.readiness.internal_layout_ready);
}

#[test]
fn builder_applies_flat_record_v1_aggregate_slot_limit_to_readiness() {
    let mut ir = checked_ir(
        r#"
pub fun too_many: (
    p01: Int32, p02: Int32, p03: Int32, p04: Int32,
    p05: Int32, p06: Int32, p07: Int32, p08: Int32,
    p09: Int32, p10: Int32, p11: Int32, p12: Int32,
    p13: Int32, p14: Int32, p15: Int32, p16: Int32,
    p17: Int32
) -> Int32 = {
    1
}
"#,
    );

    let function = &ir.functions[0];
    assert!(function.lowering.readiness.v001_host_abi_eligible);
    assert!(!function.lowering.readiness.flat_record_v1_host_abi_eligible);

    ir.functions[0]
        .lowering
        .readiness
        .flat_record_v1_host_abi_eligible = true;
    assert!(matches!(
        ir.validate_lowering_summaries(),
        Err(IrBuildError::LoweringInvariantViolation(_))
    ));
}

#[test]
fn builder_keeps_ineligible_record_shapes_internal_only_for_flat_record_v1() {
    let ir = checked_ir(
        r#"
record Empty {
}

record UnitField {
    value: ()
}

record Inner {
    value: Int32
}

record Nested {
    value: Inner
}

record Composite {
    value: String
}

record Generic<T> {
    value: T
}

record TooWide {
    value_01: Int32,
    value_02: Int32,
    value_03: Int32,
    value_04: Int32,
    value_05: Int32,
    value_06: Int32,
    value_07: Int32,
    value_08: Int32,
    value_09: Int32,
    value_10: Int32,
    value_11: Int32,
    value_12: Int32,
    value_13: Int32,
    value_14: Int32,
    value_15: Int32,
    value_16: Int32,
    value_17: Int32
}

fun keep_empty: (value: Empty) -> Empty = { value }
fun keep_unit_field: (value: UnitField) -> UnitField = { value }
fun keep_nested: (value: Nested) -> Nested = { value }
fun keep_composite: (value: Composite) -> Composite = { value }
fun keep_closed_generic: (value: Generic<Int32>) -> Generic<Int32> = { value }
fun keep_too_wide: (value: TooWide) -> TooWide = { value }
"#,
    );

    let expected_names = [
        "keep_empty",
        "keep_unit_field",
        "keep_nested",
        "keep_composite",
        "keep_closed_generic",
        "keep_too_wide",
    ];
    let internal_only = HostAbi::InternalOnly(InternalOnlyReason::CompositeHostAbiUnstable);

    assert_eq!(ir.functions.len(), expected_names.len());
    for (function, expected_name) in ir.functions.iter().zip(expected_names) {
        assert_eq!(function.name, expected_name);
        assert_eq!(
            function.lowering.param_host_abis,
            vec![internal_only.clone()]
        );
        assert_eq!(function.lowering.return_host_abi, internal_only);
        assert!(!function.lowering.readiness.v001_host_abi_eligible);
        assert!(!function.lowering.readiness.flat_record_v1_host_abi_eligible);
    }
}

#[test]
fn builder_keeps_scalar_sum_layouts_internal_only_for_host_abi() {
    let ir = checked_ir(
        r#"
fun keep_option: (value: Option<Int32>) -> Option<Int32> = {
    value
}

fun keep_result: (value: Result<Int32, Int32>) -> Result<Int32, Int32> = {
    value
}
"#,
    );

    let composite = InternalOnlyReason::CompositeHostAbiUnstable;
    for function in &ir.functions {
        assert!(
            !function.lowering.readiness.v001_host_abi_eligible,
            "{} should not become host ABI eligible from scalar sum candidates",
            function.name
        );
        assert!(
            !function.lowering.readiness.flat_record_v1_host_abi_eligible,
            "{} should not become flat-record-v1 eligible from scalar sum candidates",
            function.name
        );
        assert!(function.lowering.readiness.internal_layout_ready);
        assert_eq!(
            function.lowering.param_host_abis,
            vec![HostAbi::InternalOnly(composite.clone())]
        );
        assert_eq!(
            function.lowering.return_host_abi,
            HostAbi::InternalOnly(composite.clone())
        );
    }
}

#[test]
fn builder_records_body_result_producer_for_lowering() {
    let ir = checked_ir(
        r#"
fun add_one: (value: Int32) -> Int32 = {
    value + 1
}
"#,
    );

    let function = &ir.functions[0];
    let body_result = function
        .lowering
        .body_result
        .expect("non-unit function should record a body result");
    let producer = function
        .typed_exprs
        .iter()
        .find(|expr| expr.flow.produced().contains(&body_result))
        .expect("body result should have a typed producer");

    assert_eq!(
        producer.final_type.as_typed_type(),
        function.return_type.as_typed_type()
    );
    assert_eq!(producer.repr, function.return_repr);
}

#[test]
fn builder_rejects_stale_lowering_layout_summary() {
    let mut ir = checked_ir(
        r#"
fun keep_scores: (items: List<Int32>) -> List<Int32> = {
    items
}
"#,
    );

    ir.functions[0]
        .lowering
        .required_layouts
        .push(LayoutId(999));

    assert!(matches!(
        ir.validate_lowering_summaries(),
        Err(IrBuildError::LoweringInvariantViolation(_))
    ));
}

#[test]
fn builder_rejects_stale_flat_record_v1_host_abi_summary_and_breaks_seal() {
    let mut ir = checked_ir(FLAT_RECORD_V1_SOURCE);
    assert!(ir.is_unmodified());

    ir.functions[0].lowering.param_host_abis[0] =
        HostAbi::InternalOnly(InternalOnlyReason::CompositeHostAbiUnstable);

    assert!(!ir.is_unmodified());
    assert!(matches!(
        ir.validate_lowering_summaries(),
        Err(IrBuildError::LoweringInvariantViolation(_))
    ));
}

#[test]
fn builder_rejects_stale_flat_record_v1_readiness_summary() {
    let mut ir = checked_ir(FLAT_RECORD_V1_SOURCE);
    ir.functions[0]
        .lowering
        .readiness
        .flat_record_v1_host_abi_eligible = false;

    assert!(!ir.is_unmodified());
    assert!(matches!(
        ir.validate_lowering_summaries(),
        Err(IrBuildError::LoweringInvariantViolation(_))
    ));
}

#[test]
fn builder_normalizes_tuple_and_pipe_applies() {
    let ir = checked_ir(
        r#"
fun add: (left: Int32, right: Int32) -> Int32 = {
    left + right
}

fun inc: (value: Int32) -> Int32 = {
    value + 1
}

fun main: () -> Int32 = {
    val value = (1, 2) add;
    value |> inc
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let flavors = main
        .apply_sites
        .iter()
        .map(|site| site.apply.flavor)
        .collect::<Vec<_>>();

    assert_eq!(flavors, vec![ApplyFlavor::TupleCall, ApplyFlavor::Pipe]);
    assert_eq!(main.apply_sites[0].callee_hint.as_deref(), Some("add"));
    assert_eq!(main.apply_sites[1].callee_hint.as_deref(), Some("inc"));
    let callee_names = main
        .apply_sites
        .iter()
        .map(|site| match &site.apply.callee_provenance {
            CalleeProvenance::TopLevelFunction(callee) => callee.name.as_str(),
            CalleeProvenance::EnumVariant(_) => "<enum-variant>",
            CalleeProvenance::Value => "<value>",
        })
        .collect::<Vec<_>>();
    assert_eq!(callee_names, vec!["add", "inc"]);
    assert_eq!(main.apply_sites[0].source_index, 0);
    assert_eq!(main.apply_sites[1].source_index, 1);
}

#[test]
fn builder_records_top_level_callee_signature_provenance() {
    let ir = checked_ir(
        r#"
fun keep: (items: List<Int32>) -> List<Int32> = {
    items
}

fun main: () -> List<Int32> = {
    [] |> keep
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let site = main
        .apply_sites
        .iter()
        .find(|site| site.apply.flavor == ApplyFlavor::Pipe)
        .expect("pipe apply should be present");
    let CalleeProvenance::TopLevelFunction(callee) = &site.apply.callee_provenance else {
        panic!("top-level pipe target should record function callee provenance");
    };

    assert_eq!(callee.name, "keep");
    assert!(callee.declared_type_params.is_empty());
    assert_eq!(callee.params.len(), 1);
    assert_eq!(
        callee.params[0].as_typed_type(),
        &TypedType::List(Box::new(TypedType::Int32))
    );
    assert_eq!(
        callee.return_type.as_typed_type(),
        &TypedType::List(Box::new(TypedType::Int32))
    );
    let keep = ir
        .functions
        .iter()
        .find(|function| function.name == "keep")
        .expect("keep IR should be present");
    assert_eq!(callee.return_repr, keep.return_repr);
    assert!(callee.return_repr.is_runtime_reference());
    assert!(callee.monomorphic);
}

#[test]
fn builder_keeps_projection_builtins_outside_final_type_provenance() {
    let ir = checked_ir(
        r#"
fun main: () -> List<Float64> = {
    val numbers = [1, 2];
    (numbers, |value| 1.5) map
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let site = main
        .apply_sites
        .iter()
        .find(|site| site.callee_hint.as_deref() == Some("map"))
        .expect("map Apply should be present");

    assert!(matches!(
        site.apply.callee_provenance,
        CalleeProvenance::Value
    ));
    let apply_expr = main
        .typed_exprs
        .iter()
        .find(|expr| expr.id == site.expr_id)
        .expect("map Apply should retain its concrete checked result");
    assert_eq!(
        apply_expr.final_type.as_typed_type(),
        &TypedType::List(Box::new(TypedType::Float64))
    );
}

#[test]
fn builder_treats_a_source_shadow_of_a_builtin_as_source_provenance() {
    let ir = checked_ir(
        r#"
fun map: (value: Int32) -> Int32 = {
    value + 1
}

fun main: () -> Int32 = {
    41 |> map
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let site = main
        .apply_sites
        .iter()
        .find(|site| site.callee_hint.as_deref() == Some("map"))
        .expect("source map Apply should be present");

    let CalleeProvenance::TopLevelFunction(callee) = &site.apply.callee_provenance else {
        panic!("a source declaration named map should retain source provenance");
    };
    assert_eq!(callee.name, "map");
    assert!(callee.monomorphic);
}

#[test]
fn builder_keeps_first_class_container_builtin_results_concrete() {
    let ir = checked_ir(
        r#"
fun main: () -> Option<String> = {
    val maybe: Option<Int32> = (7) Option::Some;
    val apply_map = map;
    (maybe, |value| "ok") apply_map
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let site = main
        .apply_sites
        .iter()
        .find(|site| site.callee_hint.as_deref() == Some("apply_map"))
        .expect("first-class map Apply should be present");
    let apply_expr = main
        .typed_exprs
        .iter()
        .find(|expr| expr.id == site.expr_id)
        .expect("first-class map Apply should retain a checked result");

    assert!(matches!(
        site.apply.callee_provenance,
        CalleeProvenance::Value
    ));
    assert_eq!(
        apply_expr.final_type.as_typed_type(),
        &TypedType::Option(Box::new(TypedType::String))
    );
}

#[test]
fn builder_keeps_immediate_lambda_callee_as_value_provenance() {
    let ir = checked_ir(
        r#"
fun main: () -> Int32 = {
    41 |> (|value| value + 1)
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let site = main
        .apply_sites
        .iter()
        .find(|site| site.apply.flavor == ApplyFlavor::Pipe)
        .expect("pipe apply should be present");

    assert!(site.callee_hint.is_none());
    assert!(matches!(
        site.apply.callee_provenance,
        CalleeProvenance::Value
    ));
}

#[test]
fn builder_normalizes_unit_call() {
    let ir = checked_ir(
        r#"
fun seed: () -> Int32 = {
    41
}

fun main: () -> Int32 = {
    () seed
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    assert_eq!(main.apply_sites[0].apply.flavor, ApplyFlavor::UnitCall);
    assert_eq!(main.apply_sites[0].apply.args.len(), 0);
}

#[test]
fn builder_normalizes_grouped_single_direct_call_as_tuple_call() {
    let ir = checked_ir(
        r#"
fun inc: (value: Int32) -> Int32 = {
    value + 1
}

fun main: () -> Int32 = {
    (41) inc
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    assert_eq!(main.apply_sites[0].apply.flavor, ApplyFlavor::TupleCall);
    assert_eq!(main.apply_sites[0].apply.args.len(), 1);
    assert_eq!(main.apply_sites[0].callee_hint.as_deref(), Some("inc"));
}

#[test]
fn builder_collects_checked_typed_expr_skeleton() {
    let ir = checked_ir(
        r#"
fun add: (left: Int32, right: Int32) -> Int32 = {
    left + right
}

fun inc: (value: Int32) -> Int32 = {
    value + 1
}

fun main: () -> Int32 = {
    val value = (1, 2) add;
    value |> inc
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let apply_exprs = main
        .typed_exprs
        .iter()
        .filter(|expr| matches!(expr.kind, TypedExprKind::Apply(_)))
        .collect::<Vec<_>>();

    assert_eq!(apply_exprs.len(), 2);
    assert_eq!(main.apply_sites.len(), apply_exprs.len());
    for site in &main.apply_sites {
        let expr = main
            .typed_exprs
            .iter()
            .find(|expr| expr.id == site.expr_id)
            .expect("apply site should point at a typed expression");
        let TypedExprKind::Apply(apply) = &expr.kind else {
            panic!("apply site should point at a typed apply expression");
        };
        assert_eq!(&site.apply, apply);
        assert_eq!(expr.value, Some(site.apply.result));
    }
    assert!(apply_exprs
        .iter()
        .all(|expr| expr.final_type.as_typed_type() == &TypedType::Int32));
    assert!(main
        .typed_exprs
        .iter()
        .all(|expr| expr.validate_for_codegen().is_ok()));
}

#[test]
fn builder_rejects_apply_site_without_typed_apply_expr() {
    let apply = ApplyIr {
        flavor: ApplyFlavor::TupleCall,
        callee: ValueId(0),
        callee_provenance: CalleeProvenance::Value,
        args: vec![ValueId(1)],
        result: ValueId(2),
    };
    let function = CheckedFunctionIr {
        name: "main".to_string(),
        params: Vec::new(),
        return_type: FinalType::new(TypedType::Int32).unwrap(),
        return_repr: ValueRepr::Scalar(ScalarRepr::I32),
        bindings: Vec::new(),
        apply_sites: vec![NormalizedApplySite {
            source_index: 0,
            expr_id: ExprId(9),
            callee_hint: Some("add".to_string()),
            apply,
        }],
        typed_exprs: Vec::new(),
        monomorphic: true,
        lowering: scalar_test_lowering_summary(),
    };

    assert!(matches!(
        function.validate_shadow_invariants(),
        Err(IrBuildError::ShadowInvariantViolation(_))
    ));
}

#[test]
fn builder_rejects_binding_expr_referencing_missing_binding() {
    let ir = checked_ir(
        r#"
fun keep: (items: List<Int32>) -> List<Int32> = {
    items
}
"#,
    );

    let mut function = ir
        .functions
        .iter()
        .find(|function| function.name == "keep")
        .expect("keep IR should be present")
        .clone();
    let binding_expr = function
        .typed_exprs
        .iter_mut()
        .find(|expr| matches!(expr.kind, TypedExprKind::Binding(_)))
        .expect("keep should read its parameter binding");
    binding_expr.kind = TypedExprKind::Binding(BindingId(999));

    assert!(matches!(
        function.validate_shadow_invariants(),
        Err(IrBuildError::ShadowInvariantViolation(_))
    ));
}

#[test]
fn builder_rejects_apply_site_source_index_mismatch() {
    let ir = checked_ir(
        r#"
fun add: (left: Int32, right: Int32) -> Int32 = {
    left + right
}

fun main: () -> Int32 = {
    (1, 2) add
}
"#,
    );

    let mut function = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present")
        .clone();
    function.apply_sites[0].source_index = 3;

    assert!(matches!(
        function.validate_shadow_invariants(),
        Err(IrBuildError::ShadowInvariantViolation(_))
    ));
}

#[test]
fn builder_reuses_argument_values_in_apply_ir() {
    let ir = checked_ir(
        r#"
fun add: (left: Int32, right: Int32) -> Int32 = {
    left + right
}

fun inc: (value: Int32) -> Int32 = {
    value + 1
}

fun main: () -> Int32 = {
    val value = (1, 2) add;
    value |> inc
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let literal_values = main
        .typed_exprs
        .iter()
        .filter(|expr| matches!(expr.kind, TypedExprKind::Literal))
        .map(|expr| expr.value.expect("literal should produce a value"))
        .collect::<Vec<_>>();

    assert_eq!(literal_values.len(), 2);
    assert_eq!(main.apply_sites[0].apply.flavor, ApplyFlavor::TupleCall);
    assert_eq!(main.apply_sites[0].apply.args, literal_values);
    let tuple_expr = main
        .typed_exprs
        .iter()
        .find(|expr| expr.id == main.apply_sites[0].expr_id)
        .expect("tuple apply expression should be present");
    assert_eq!(
        tuple_expr.flow.produced(),
        &[main.apply_sites[0].apply.result]
    );
    assert_eq!(
        tuple_expr
            .flow
            .uses()
            .iter()
            .map(|event| (event.value, event.kind, event.at))
            .collect::<Vec<_>>(),
        literal_values
            .iter()
            .copied()
            .map(|value| (value, UseKind::ReadCopy, tuple_expr.id))
            .collect::<Vec<_>>()
    );

    let pipe_site = main
        .apply_sites
        .iter()
        .find(|site| site.apply.flavor == ApplyFlavor::Pipe)
        .expect("pipe apply should be present");
    let pipe_expr_index = main
        .typed_exprs
        .iter()
        .position(|expr| expr.id == pipe_site.expr_id)
        .expect("pipe apply expression should be present");
    let pipe_object_value = main.typed_exprs[..pipe_expr_index]
        .iter()
        .rev()
        .find(|expr| expr.value == Some(pipe_site.apply.args[0]))
        .and_then(|expr| expr.value)
        .expect("pipe object should produce a value before the pipe apply");

    assert_eq!(pipe_site.apply.args, vec![pipe_object_value]);
    let pipe_expr = &main.typed_exprs[pipe_expr_index];
    assert_eq!(pipe_expr.flow.produced(), &[pipe_site.apply.result]);
    assert_eq!(
        pipe_expr
            .flow
            .uses()
            .iter()
            .map(|event| (event.value, event.kind, event.at))
            .collect::<Vec<_>>(),
        vec![(pipe_object_value, UseKind::ReadCopy, pipe_expr.id)]
    );
}

#[test]
fn builder_marks_composite_apply_arguments_as_moves() {
    let ir = checked_ir(
        r#"
fun keep: (items: List<Int32>) -> List<Int32> = {
    items
}

fun main: () -> List<Int32> = {
    [] |> keep
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let site = main
        .apply_sites
        .iter()
        .find(|site| site.apply.flavor == ApplyFlavor::Pipe)
        .expect("pipe apply should be present");
    let expr = main
        .typed_exprs
        .iter()
        .find(|expr| expr.id == site.expr_id)
        .expect("pipe apply expression should be present");

    assert_eq!(site.apply.args.len(), 1);
    assert_eq!(
        expr.flow
            .uses()
            .iter()
            .map(|event| (event.value, event.kind, event.at))
            .collect::<Vec<_>>(),
        vec![(site.apply.args[0], UseKind::Move, expr.id)]
    );
}

#[test]
fn builder_uses_contextual_checked_fact_for_collection_literal() {
    let ir = checked_ir(
        r#"
fun main: () -> List<Int32> = {
    []
}
"#,
    );

    let main = ir
        .functions
        .iter()
        .find(|function| function.name == "main")
        .expect("main IR should be present");
    let list_expr = main
        .typed_exprs
        .iter()
        .find(|expr| matches!(expr.kind, TypedExprKind::Literal))
        .expect("contextual list literal should produce a typed expr");

    assert_eq!(
        list_expr.final_type.as_typed_type(),
        &TypedType::List(Box::new(TypedType::Int32))
    );
    assert!(matches!(list_expr.repr, ValueRepr::Ref(_)));
    assert!(list_expr.validate_for_codegen().is_ok());
}

#[test]
fn checked_ir_identity_is_address_stable() {
    // Step 3 property. Finalized type facts are keyed by stable NodeId, and
    // the Checked IR must be a deterministic function of program *structure*,
    // never of memory addresses. Parsing the same source twice allocates two
    // disjoint ASTs with identical numbering: the built IR - every
    // ExprId/BindingId/ValueId, layout, and flow fact - must be identical.
    let source = r#"
fun keep: (items: List<Int32>) -> List<Int32> = {
    items
}

fun main: (items: List<Int32>) -> List<Int32> = {
    val alias = items;
    alias |> keep
}
"#;

    let (_, program_a) = parse_program(source).expect("source should parse");
    let (_, program_b) = parse_program(source).expect("source should parse");

    let mut checker_a = TypeChecker::new();
    checker_a
        .check_program(&program_a)
        .expect("source should type-check");
    let mut checker_b = TypeChecker::new();
    checker_b
        .check_program(&program_b)
        .expect("source should type-check");

    // Two independently parsed, distinct AST allocations record the same
    // number of facts under identical NodeId keys.
    assert!(!std::ptr::eq(&program_a, &program_b));
    let fact_count_a = checker_a.checked_expr_type_count();
    let fact_count_b = checker_b.checked_expr_type_count();
    assert!(fact_count_a > 0);
    assert_eq!(fact_count_a, fact_count_b);

    let ir_a = build_checked_ir(&program_a, &checker_a).expect("checked IR should build");
    let ir_b = build_checked_ir(&program_b, &checker_b).expect("checked IR should build");

    // ...and the structural IR is identical: no address leaks into identity.
    assert_eq!(ir_a, ir_b);

    // Identity spaces are densely and deterministically assigned: ExprIds and
    // BindingIds each cover [0, N) exactly once across the whole program.
    assert_dense_identity_space(&ir_a);
}

#[test]
fn checked_facts_survive_program_clones() {
    // The step 3 deliverable: facts are keyed by stable NodeId, not by AST
    // pointer identity. Building IR from a clone of the checked program must
    // therefore succeed and produce the identical IR. Under pointer keys this
    // fails, because every lookup for the clone's reallocated nodes misses.
    let source = r#"
fun bump: (value: Int32) -> Int32 = {
    value + 1
}

fun main: () -> Int32 = {
    val seed = 41;
    seed |> bump
}
"#;

    let (_, program) = parse_program(source).expect("source should parse");
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .expect("source should type-check");

    let ir_original = build_checked_ir(&program, &checker).expect("checked IR should build");
    let ir_clone =
        build_checked_ir(&program.clone(), &checker).expect("checked IR should build from clone");

    assert_eq!(ir_original, ir_clone);
}

fn assert_dense_identity_space(ir: &CheckedProgramIr) {
    let mut expr_ids = ir
        .functions
        .iter()
        .flat_map(|function| function.typed_exprs.iter().map(|expr| expr.id.0))
        .collect::<Vec<_>>();
    expr_ids.sort_unstable();
    assert_eq!(
        expr_ids,
        (0..expr_ids.len() as u32).collect::<Vec<_>>(),
        "ExprIds must densely cover [0, N) with no gaps or duplicates"
    );

    let mut binding_ids = ir
        .functions
        .iter()
        .flat_map(|function| function.bindings.iter().map(|binding| binding.id.0))
        .collect::<Vec<_>>();
    binding_ids.sort_unstable();
    assert_eq!(
        binding_ids,
        (0..binding_ids.len() as u32).collect::<Vec<_>>(),
        "BindingIds must densely cover [0, N) with no gaps or duplicates"
    );
}

const CHECKED_EXPR_TABLE_SOURCE: &str = r#"
record Counter {
    value: Int32
}

impl Counter {
    fun bump: (self: Counter) -> Int32 = {
        self.value + 1
    }
}

val limit = 10

fun apply_one: (x: Int32) -> Int32 = {
    val add = |y| y + 1
    (x) add
}

export fun main: () -> Int32 = {
    (limit) apply_one
}
"#;

fn checked_ir_with_program(source: &str) -> (Program, CheckedProgramIr) {
    let (remaining, program) = parse_program(source).expect("source should parse");
    assert!(remaining.trim().is_empty(), "unparsed input: {remaining:?}");
    let mut checker = TypeChecker::new();
    checker
        .check_program(&program)
        .expect("source should type-check");
    let ir = build_checked_ir(&program, &checker).expect("checked IR should build");
    (program, ir)
}

fn tail_expr(block: &BlockExpr) -> &Expr {
    match (&block.expr, block.statements.last()) {
        (Some(expr), _) => expr,
        (None, Some(Stmt::Expr(expr))) => expr,
        _ => panic!("block has no tail expression"),
    }
}

#[test]
fn checked_expr_types_cover_impl_methods_lambdas_and_top_level_bindings() {
    let (program, ir) = checked_ir_with_program(CHECKED_EXPR_TABLE_SOURCE);

    let mut impl_tail = None;
    let mut binding_value = None;
    let mut apply_one_body = None;
    for decl in &program.declarations {
        match decl {
            TopDecl::Impl(block) => impl_tail = Some(tail_expr(&block.functions[0].body)),
            TopDecl::Binding(binding) => binding_value = Some(binding.value.as_ref()),
            TopDecl::Function(function) if function.name == "apply_one" => {
                apply_one_body = Some(&function.body)
            }
            _ => {}
        }
    }

    // `impl` methods are skipped by the shadow `typed_exprs`, but their
    // expressions keep a checked type here.
    let impl_tail = impl_tail.expect("impl method");
    assert_eq!(
        ir.checked_expr_type(impl_tail.id)
            .map(FinalType::as_typed_type),
        Some(&TypedType::Int32)
    );
    let binding_value = binding_value.expect("top-level binding");
    assert_eq!(
        ir.checked_expr_type(binding_value.id)
            .map(FinalType::as_typed_type),
        Some(&TypedType::Int32)
    );
    let lambda = match &apply_one_body.expect("apply_one").statements[0] {
        Stmt::Binding(binding) => binding.value.as_ref(),
        other => panic!("expected the lambda binding, got {other:?}"),
    };
    assert!(
        matches!(lambda.kind, ExprKind::Lambda(_)),
        "expected a lambda, got {:?}",
        lambda.kind
    );
    let ExprKind::Lambda(lambda_expr) = &lambda.kind else {
        unreachable!()
    };
    assert_eq!(
        ir.checked_expr_type(lambda_expr.body.id)
            .map(FinalType::as_typed_type),
        Some(&TypedType::Int32),
        "an expression inside a lambda body keeps its checked type"
    );
}

#[test]
fn checked_expr_types_are_node_id_keyed_final_and_never_dummy() {
    let (program, ir) = checked_ir_with_program(CHECKED_EXPR_TABLE_SOURCE);
    assert!(ir.checked_expr_type_count() > 0);

    let source_ids: HashSet<NodeId> = collect_node_ids(&program).into_iter().collect();
    for (id, final_type) in ir.checked_expr_types.iter() {
        assert_ne!(*id, NodeId::DUMMY);
        assert!(source_ids.contains(id), "{id:?} is not a source node");
        FinalType::new(final_type.as_typed_type().clone())
            .expect("table entries must be finalized");
    }
    ir.validate_checked_expr_types()
        .expect("a freshly built table is valid");
}

#[test]
fn checked_expr_types_are_part_of_the_construction_seal() {
    let (_, mut ir) = checked_ir_with_program(CHECKED_EXPR_TABLE_SOURCE);
    assert!(ir.is_unmodified());

    let first = *ir
        .checked_expr_types
        .keys()
        .next()
        .expect("table should not be empty");
    Arc::make_mut(&mut ir.checked_expr_types).remove(&first);
    assert!(
        !ir.is_unmodified(),
        "removing a fact must break the construction seal"
    );

    let (_, mut ir) = checked_ir_with_program(CHECKED_EXPR_TABLE_SOURCE);
    Arc::make_mut(&mut ir.checked_expr_types).insert(
        NodeId::DUMMY,
        FinalType::new(TypedType::Int32).expect("final type"),
    );
    assert!(!ir.is_unmodified());
    assert!(
        ir.validate_checked_expr_types().is_err(),
        "a dummy-keyed fact must be rejected"
    );
}

#[test]
fn checked_expr_types_are_identical_for_a_clone_of_the_checked_program() {
    let (remaining, program) = parse_program(CHECKED_EXPR_TABLE_SOURCE).expect("parse");
    assert!(remaining.trim().is_empty());
    let mut checker = TypeChecker::new();
    checker.check_program(&program).expect("type-check");
    let original = build_checked_ir(&program, &checker).expect("original");
    let cloned = build_checked_ir(&program.clone(), &checker).expect("clone");
    assert_eq!(original.checked_expr_types, cloned.checked_expr_types);
}

#[test]
fn checked_ir_rejects_a_program_whose_node_ids_are_not_unique() {
    // Two separately numbered programs spliced together reuse ids 0..N.
    let (_, mut root) = parse_program("pub fun a: (v: Int32) -> Int32 = { v + 1 }").expect("root");
    let (_, other) = parse_program("fun b: (v: Int32) -> Int32 = { v }").expect("other");
    root.declarations.extend(other.declarations);

    let mut checker = TypeChecker::new();
    checker
        .check_program(&root)
        .expect("source should type-check");
    let error = build_checked_ir(&root, &checker).expect_err("duplicate ids must be rejected");
    assert!(
        matches!(error, IrBuildError::DuplicateNodeId(_)),
        "unexpected error: {error:?}"
    );

    let mut renumbered = root.clone();
    assign_node_ids(&mut renumbered);
    let mut checker = TypeChecker::new();
    checker.check_program(&renumbered).expect("type-check");
    build_checked_ir(&renumbered, &checker).expect("renumbering fixes the program");
}
