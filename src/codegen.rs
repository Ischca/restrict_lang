//! # Code Generation Module
//!
//! Generates WebAssembly (WASM) code from the typed AST. The code generator
//! produces WebAssembly Text Format (WAT) which can be compiled to binary WASM.
//!
//! ## Key Features
//!
//! - **Zero GC**: Direct memory management without garbage collection
//! - **Affine Types**: Compile-time guarantees translate to efficient runtime
//! - **Monomorphization**: Generic functions are specialized at compile time
//! - **Arena Allocation**: Efficient memory management for temporary values
//! - **Lambda Support**: First-class functions with closure capture
//!
//! ## Memory Layout
//!
//! The generated WASM uses a custom memory layout:
//! - String constants are stored in a dedicated section
//! - Arena allocation for temporary values
//! - Stack-based local variables
//!
//! ## Example
//!
//! ```rust
//! use restrict_lang::codegen::WasmCodeGen;
//! use restrict_lang::parser::parse_program;
//!
//! let source = "fun main: () -> Int32 = { 42 }";
//! let (remaining, program) = parse_program(source).unwrap();
//! assert!(remaining.trim().is_empty());
//!
//! let mut codegen = WasmCodeGen::new();
//! let wat = codegen.generate(&program).unwrap();
//! assert!(wat.contains("(module"));
//! ```

use crate::ast::*;
use crate::ir::builder::{CheckedFunctionIr, CheckedProgramIr};
use crate::ir::{FinalType, HostAbi, ScalarRepr, ValueRepr};
use crate::release_surface::HostAbiProfile;
use crate::type_checker::{ArrayLength, TypedType};
use crate::wasm_optimize::eliminate_unreachable;
pub use crate::wasm_optimize::ReleaseOptimizationReport;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use thiserror::Error;

/// Names of the unmangled WebAssembly functions that the runtime emits (built-in
/// functions, internal helpers and WASI imports). A program function with one
/// of these names shadows the runtime function and is emitted as
/// `$__restrict_user@name`, so the runtime keeps `$name` (see
/// `plan_builtin_shadow_renames`). `tests/builtin_name_collision.rs` keeps this
/// list in sync with the emitted WAT.
pub const RESERVED_WAT_FUNCTION_NAMES: &[&str] = &[
    "abs",
    "abs_f",
    "allocate",
    "and",
    "arena_alloc",
    "arena_init",
    "arena_reset",
    "args_get",
    "args_sizes_get",
    "array_bounds_check",
    "array_get",
    "array_get_f64",
    "array_get_i64",
    "array_length",
    "array_set",
    "array_set_f64",
    "array_set_i64",
    "assert",
    "ceil",
    "char_code",
    "char_from_code",
    "cleanup_database",
    "cleanup_file",
    "cleanup_resources",
    "cleanup_transaction",
    "environ_get",
    "environ_sizes_get",
    "eprint",
    "eprintln",
    "exit",
    "factorial",
    "fd_read",
    "fd_write",
    "floor",
    "list_append",
    "list_append_f64",
    "list_append_i64",
    "list_concat",
    "list_concat_f64",
    "list_concat_i64",
    "list_count",
    "list_get",
    "list_get_f64",
    "list_get_i64",
    "list_head",
    "list_head_f64",
    "list_head_i64",
    "list_is_empty",
    "list_length",
    "list_prepend",
    "list_prepend_f64",
    "list_prepend_i64",
    "list_reverse",
    "list_reverse_f64",
    "list_reverse_i64",
    "list_tail",
    "list_tail_f64",
    "list_tail_i64",
    "max",
    "max_f",
    "min",
    "min_f",
    "not",
    "option_is_none",
    "option_is_some",
    "option_unwrap_or",
    "option_unwrap_or_f64",
    "option_unwrap_or_i64",
    "or",
    "panic",
    "pow",
    "print_float",
    "print_int",
    "proc_exit",
    "range_end",
    "range_start",
    "range_to_list",
    "register_resource",
    "round",
    "sqrt",
    "string_byte_at",
    "string_byte_length",
    "string_concat",
    "string_contains",
    "string_ends_with",
    "string_eq",
    "string_index_of",
    "string_join",
    "string_length",
    "string_parse_float",
    "string_parse_int",
    "string_parse_int64",
    "string_slice",
    "string_split",
    "string_starts_with",
    "string_trim",
    "tail",
    "tail_f64",
    "tail_i64",
    "trunc",
];

mod scope_lifetime;

const RECORD_TMP_MIN_COUNT: usize = 8;
const DEFAULT_ARENA_SIZE_BYTES: u32 = 0x1000;
const ARENA_HEADER_BYTES: u32 = 8;
const ARENA_ERROR_EXHAUSTED: i32 = 1;
const ARENA_ERROR_NO_ACTIVE_ARENA: i32 = 2;
const FLAT_RECORD_V1_MAX_SLOTS: usize = 16;
const WASM_PAGE_SIZE_BYTES: u64 = 65_536;
const MEMORY_DECLARATION_PLACEHOLDER: &str = "  (memory __restrict_initial_memory_pages__)\n";

/// Host environment expected by a generated Core WebAssembly module.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WasmTargetProfile {
    /// Host-neutral Core Wasm. Programs using host I/O are rejected.
    WasmCore,
    /// Core Wasm with the v0.0.1 WASI Preview 1 program-I/O imports.
    #[default]
    WasiP1,
}

impl FromStr for WasmTargetProfile {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "wasm-core" => Ok(Self::WasmCore),
            "wasip1" => Ok(Self::WasiP1),
            _ => Err(format!(
                "Unknown target profile '{value}'; expected 'wasm-core' or 'wasip1'"
            )),
        }
    }
}

/// Optimization pipeline applied to generated Core WebAssembly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WasmOptimizationLevel {
    /// Preserve the complete compiler-generated module for debugging.
    #[default]
    None,
    /// Remove unreachable functions and the types and globals they leave unused.
    Release,
}

/// One Core scalar value in the Standard32 Canonical ABI.
///
/// This remains crate-private because external-WIT compilation is the only
/// supported producer of these descriptors. Keeping it separate from
/// `WasmType` prevents callers from treating Restrict's internal layouts as a
/// public Component contract.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CanonicalAbiScalarType {
    I32,
    I64,
    F64,
}

/// A generated Restrict binding whose body is supplied by a Standard32 Core
/// import while compiling an externally owned WIT world.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CanonicalAbiScalarImport {
    pub source_function: String,
    pub module: String,
    pub name: String,
    pub params: Vec<CanonicalAbiScalarType>,
    pub result: Option<CanonicalAbiScalarType>,
}

impl FromStr for WasmOptimizationLevel {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "none" => Ok(Self::None),
            "release" => Ok(Self::Release),
            _ => Err(format!(
                "Unknown optimization level '{value}'; expected 'none' or 'release'"
            )),
        }
    }
}

/// Code generation errors.
#[derive(Debug, Error)]
pub enum CodeGenError {
    /// Variable not found in current scope
    #[error("Undefined variable: {0}")]
    UndefinedVariable(String),

    /// Function not found
    #[error("Undefined function: {0}")]
    UndefinedFunction(String),

    /// Type cannot be represented in WASM
    #[error("Type not supported in WASM: {0}")]
    UnsupportedType(String),

    /// Internal marker for codegen paths that are intentionally outside the current release.
    #[error("Unsupported feature: {0}")]
    NotImplemented(String),

    /// Feature not supported
    #[error("Unsupported feature: {0}")]
    UnsupportedFeature(String),

    /// A type needed for code generation could not be determined.
    #[error("Cannot infer type: {0}")]
    CannotInferType(String),

    /// The checked compiler state does not match the AST being lowered.
    #[error("Invalid checked compiler state: {0}")]
    InvalidCheckedIr(String),
}

struct VariantPayloadBindContext<'a> {
    field_template: &'a Type,
    expected_source: &'a Type,
    type_params: &'a [String],
    substitution: &'a mut HashMap<String, Type>,
}

/// WebAssembly Text Format (WAT) code generator.
///
/// Transforms a typed AST into executable WebAssembly code.
/// The generator handles memory management, function calls,
/// and the unique OSV syntax of Restrict Language.
pub struct WasmCodeGen {
    /// Variable to local index mapping (scoped)
    locals: Vec<HashMap<String, u32>>,
    /// Variable to Wasm ABI type mapping (scoped)
    local_types: Vec<HashMap<String, WasmType>>,
    /// Variable to declared/source Restrict type mapping (scoped)
    local_source_types: Vec<HashMap<String, Type>>,
    /// Source locals whose declaration has been reached during emission.
    /// Locals are predeclared in Wasm, so this keeps later declarations from
    /// shadowing methods or outer bindings before their source position.
    active_local_bindings: Vec<HashSet<String>>,
    /// Source binding names to emitted Wasm local names (scoped).
    local_aliases: Vec<HashMap<String, String>>,
    /// Specific binding declarations that must use an emitted Wasm local alias.
    binding_local_aliases: HashMap<usize, String>,
    /// Context fields always have distinct storage, including same-ABI shadows.
    /// AST identity is only a lookup key; emitted aliases use a dense map index.
    context_local_aliases: HashMap<usize, String>,
    /// Per-function dense indices for match expressions that need
    /// conflict-renamed pattern locals. Keyed by in-run AST identity; only
    /// the dense index reaches the emitted WAT, so output stays
    /// deterministic across runs.
    match_local_ids: HashMap<usize, usize>,
    /// First observed Wasm type for a source local name during local collection.
    collected_local_types: HashMap<String, WasmType>,
    /// Counter for generated local aliases.
    local_alias_counter: usize,
    /// Local aliases to generic functions that must be instantiated from use-site ABI.
    generic_function_aliases: Vec<HashMap<String, String>>,
    /// Local aliases to deferred callable expressions whose ABI is learned from their use site.
    deferred_lambda_aliases: Vec<HashMap<String, Expr>>,
    /// Function signatures for type checking
    functions: HashMap<String, FunctionSig>,
    /// Function signatures in source-level Restrict types.
    function_source_sigs: HashMap<String, FunctionSourceSig>,
    /// Source declarations retained for on-demand generic specialization.
    function_decls: HashMap<String, FunDecl>,
    /// Specialized generic function names already emitted.
    specialized_functions: HashSet<String>,
    /// Functions declared through `export fun`.
    exported_functions: HashSet<String>,
    /// Every top-level function the program defines (exported or not). A
    /// definition named like a builtin shadows that builtin.
    user_function_names: HashSet<String>,
    /// Program functions that shadow an unmangled runtime function, by source
    /// name, with the WebAssembly name the function is emitted under.
    shadow_wat_names: HashMap<String, String>,
    /// The reverse of `shadow_wat_names`: the source name that host-visible
    /// names (exports) keep.
    shadow_source_names: HashMap<String, String>,
    /// Checked host ABI summaries for source-level functions.
    function_host_abis: HashMap<String, CheckedHostFunctionAbi>,
    /// Internal function identifiers reserved for generated host adapters.
    generated_host_adapter_functions: HashSet<String>,
    /// Internal global identifiers reserved for generated host adapters.
    generated_host_adapter_globals: HashSet<String>,
    /// Host ABI surface selected by the caller. v0.0.1 remains the default.
    host_abi_profile: HostAbiProfile,
    /// Explicit source functions retained as private Core implementation
    /// exports for Component adapters. When present, ordinary `pub` functions
    /// are not treated as direct host entries and no unselected Core ABI is
    /// published.
    component_internal_exports: Option<HashSet<String>>,
    /// Root-private support functions validated by the schema-v2 resource
    /// planner. These may be exposed only to the nested Component adapter and
    /// never become source-public Core exports.
    component_private_internal_exports: HashSet<String>,
    /// Schema-v2 free exports whose result is an affine callable resource.
    /// Their closure captures receive an additional ownership-safety check.
    component_callable_factory_functions: HashSet<String>,
    /// Source record identities represented as Component resources.
    component_resource_source_records: HashSet<String>,
    /// Finite, explicitly checked generic instances published only through a
    /// Component adapter. The source generic declaration is never itself a
    /// Core export; each instance receives the planner-owned stable symbol.
    component_generic_specializations:
        Vec<crate::component_specialization::ComponentFunctionSpecialization>,
    /// Stable Core export symbol paired with the actual monomorphized WAT
    /// function name produced during this generation run.
    component_specialization_core_exports: Vec<(String, String)>,
    /// Private source declarations replaced by Standard32 Core imports for an
    /// externally authoritative WIT contract.
    #[cfg(not(target_arch = "wasm32"))]
    canonical_abi_scalar_imports: Vec<CanonicalAbiScalarImport>,
    /// Compiler-reserved invocation arena used by Component adapters.
    component_adapter_arena_addr: Option<u32>,
    /// Compiler-reserved Canonical ABI result arena retained until post-return.
    component_boundary_arena_addr: Option<u32>,
    /// Monotonic instance-lifetime arena for exported resources and affine
    /// callable captures. It is never reset by ordinary invocation cleanup.
    component_resource_arena_addr: Option<u32>,
    /// Host environment selected for the generated Core Wasm module.
    target_profile: WasmTargetProfile,
    /// On-demand WASI Preview 1 import flags detected for the current module.
    needs_wasi_args: bool,
    needs_wasi_environ: bool,
    needs_wasi_stdin: bool,
    /// Bytes reserved for each compiler-managed arena.
    arena_size_bytes: u32,
    /// Deterministic optimization applied after WAT lowering.
    optimization_level: WasmOptimizationLevel,
    /// Statistics from the most recent release optimization.
    optimization_report: Option<ReleaseOptimizationReport>,
    /// Emit compiler-owned arena metrics for benchmark and diagnostic hosts.
    instrument_memory: bool,
    /// Top-level immutable globals and their Wasm ABI types.
    global_types: HashMap<String, WasmType>,
    /// Top-level immutable globals and their source-level Restrict types.
    global_source_types: HashMap<String, Type>,
    /// Method signatures: record_name -> method_name -> function_sig
    methods: HashMap<String, HashMap<String, FunctionSig>>,
    /// Source-level form signatures: form_name -> member_name -> signature.
    forms: HashMap<String, HashMap<String, FunctionSourceSig>>,
    /// Concrete form adoptions: target type -> member name -> adoption candidates.
    form_adoptions: HashMap<String, HashMap<String, Vec<FormAdoption>>>,
    /// String constants pool for deduplication
    strings: Vec<String>,
    /// String constant offsets in linear memory
    string_offsets: HashMap<String, u32>,
    /// Next available memory offset for allocation
    next_mem_offset: u32,
    /// Current function being generated
    current_function: Option<String>,
    /// Finalized checker expression types for the program being generated,
    /// keyed by AST `NodeId`. Present only while `generate_checked` runs;
    /// absent on the legacy `generate` path. `checked_expr_source_type` reads
    /// it, and the three `infer_expr_*` entry points ask that first.
    checked_expr_types: Option<Arc<BTreeMap<NodeId, FinalType>>>,
    /// Generic function bodies being generated for a specific specialization,
    /// innermost last. Each record lets a checked fact that mentions the
    /// function's type parameters be read as a concrete type, but only for
    /// nodes inside that function's body.
    generic_body_scopes: Vec<GenericBodyScope>,
    /// Generated WAT code output
    output: String,
    /// Next available arena address
    next_arena_addr: u32,
    /// Default arena for global allocations
    default_arena: Option<u32>,
    /// Counter for generating unique lambda names
    lambda_counter: u32,
    /// Generated lambda function definitions
    lambda_functions: Vec<String>,
    /// Function table entries for indirect calls
    function_table: Vec<String>,
    /// True once any `call_indirect` instruction has been emitted.
    has_indirect_closure_call: bool,
    /// Whether we're inside a lambda with captures
    in_lambda_with_captures: bool,
    /// List of captured variable names in current lambda
    captured_vars: Vec<String>,
    /// Record definitions: record_name -> fields
    records: HashMap<String, Vec<(String, Type)>>,
    /// Context names also represented in `records` for field layout lowering.
    contexts: HashSet<String>,
    /// Closed enum definitions in declaration order. The vector index is the
    /// compiler-internal runtime tag for a variant.
    enums: HashMap<String, Vec<EnumVariantDecl>>,
    /// Record generic type parameter names.
    record_type_params: HashMap<String, Vec<String>>,
    /// Record field offsets: record_name -> field_name -> offset
    record_field_offsets: HashMap<String, HashMap<String, u32>>,
    /// Variable types: var_name -> type_name (e.g., "Point", "Buffer")
    var_types: HashMap<String, String>,
    /// Temporal resource tracking: lifetime -> [(resource_ptr, cleanup_fn)]
    temporal_resources: HashMap<String, Vec<(String, String)>>,
    /// Stack of temporal scopes for nested lifetimes
    temporal_scope_stack: Vec<String>,
    /// Resource cleanup functions: type_name -> cleanup_function_name
    cleanup_functions: HashMap<String, String>,
    /// Current nesting depth for record literal temporaries.
    record_literal_depth: usize,
    /// Number of record scratch temporaries declared in the current function.
    record_tmp_count: usize,
    /// Current nesting depth for list/array/range literal temporaries.
    list_literal_depth: usize,
    /// Number of list scratch temporaries declared in the current function.
    list_tmp_count: usize,
    /// Expected ABI for the lambda currently being generated.
    lambda_abi_stack: Vec<LambdaAbiContext>,
    scope_local_counter: usize,
    scope_local_declarations: String,
    scope_frame_base: usize,
    scope_promoters: HashMap<String, String>,
    scope_helper_code: String,
    scope_closures: Vec<(usize, Vec<Type>)>,
    /// Scopes that `return`, `break`, and `continue` leave early. Each entry
    /// holds the checkpoint taken when that scope began, so an early exit can
    /// reclaim storage just as a normal exit would.
    exit_scopes: Vec<scope_lifetime::ExitScope>,
    /// Names bound with `mut val` in the function being generated. Immutable
    /// bindings of types that cannot reach updatable objects are not roots.
    mutable_bindings: HashSet<String>,
    /// Set by a function or callable generator immediately before it emits its
    /// body block; the block registers itself as the `return` target.
    pending_function_exit: Option<Option<Type>>,
}

#[derive(Debug, Clone)]
struct FunctionSig {
    _params: Vec<WasmType>,
    result: Option<WasmType>,
}

#[derive(Debug, Clone)]
struct FunctionSourceSig {
    type_params: Vec<String>,
    params: Vec<Type>,
    result: Option<Type>,
}

#[derive(Debug, Clone)]
struct FormAdoption {
    form_name: String,
    function_name: String,
}

#[derive(Debug, Clone)]
struct CheckedHostFunctionAbi {
    params: Vec<HostAbi>,
    result: HostAbi,
}

#[derive(Debug, Clone)]
struct LambdaAbiContext {
    params: Vec<WasmType>,
    result: WasmType,
    source_params: Vec<Type>,
    source_result: Type,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum IterationInputKind {
    List,
    Option,
    Range,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(dead_code)]
enum WasmType {
    I32,
    I64,
    F32,
    F64,
}

/// A generic function body under generation for one specialization.
struct GenericBodyScope {
    /// Smallest and largest `NodeId` of the declaration's body.
    node_range: (NodeId, NodeId),
    type_params: Vec<String>,
    substitution: HashMap<String, Type>,
}

/// Why `checked_expr_source_type_lookup` has no answer for an expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckedExprTypeMiss {
    /// The legacy `generate` path, which carries no checked facts.
    NoTable,
    /// A synthesized node: it has no stable identity and records nothing.
    DummyId,
    /// The checker recorded no finalized fact for this node.
    NoFact,
    /// The fact mentions a type parameter and no generic specialization being
    /// generated contains this node.
    NotMonomorphic,
    /// The node is inside a specialization being generated, but its fact
    /// cannot be turned into a concrete type with that substitution.
    SubstitutionFailed,
    /// The fact has no source-type form.
    ConversionFailed(&'static str),
}

impl Default for WasmCodeGen {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmCodeGen {
    pub fn new() -> Self {
        Self {
            locals: vec![HashMap::new()],
            local_types: vec![HashMap::new()],
            local_source_types: vec![HashMap::new()],
            active_local_bindings: vec![HashSet::new()],
            local_aliases: vec![HashMap::new()],
            binding_local_aliases: HashMap::new(),
            context_local_aliases: HashMap::new(),
            match_local_ids: HashMap::new(),
            collected_local_types: HashMap::new(),
            local_alias_counter: 0,
            generic_function_aliases: vec![HashMap::new()],
            deferred_lambda_aliases: vec![HashMap::new()],
            functions: HashMap::new(),
            function_source_sigs: HashMap::new(),
            function_decls: HashMap::new(),
            specialized_functions: HashSet::new(),
            exported_functions: HashSet::new(),
            user_function_names: HashSet::new(),
            shadow_wat_names: HashMap::new(),
            shadow_source_names: HashMap::new(),
            function_host_abis: HashMap::new(),
            generated_host_adapter_functions: HashSet::new(),
            generated_host_adapter_globals: HashSet::new(),
            host_abi_profile: HostAbiProfile::V001Scalar,
            component_internal_exports: None,
            component_private_internal_exports: HashSet::new(),
            component_callable_factory_functions: HashSet::new(),
            component_resource_source_records: HashSet::new(),
            component_generic_specializations: Vec::new(),
            component_specialization_core_exports: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            canonical_abi_scalar_imports: Vec::new(),
            component_adapter_arena_addr: None,
            component_boundary_arena_addr: None,
            component_resource_arena_addr: None,
            target_profile: WasmTargetProfile::WasiP1,
            needs_wasi_args: false,
            needs_wasi_environ: false,
            needs_wasi_stdin: false,
            arena_size_bytes: DEFAULT_ARENA_SIZE_BYTES,
            optimization_level: WasmOptimizationLevel::None,
            optimization_report: None,
            instrument_memory: false,
            global_types: HashMap::new(),
            global_source_types: HashMap::new(),
            methods: HashMap::new(),
            forms: HashMap::new(),
            form_adoptions: HashMap::new(),
            strings: Vec::new(),
            string_offsets: HashMap::new(),
            next_mem_offset: 1024, // Start at 1024 to leave room for other data
            current_function: None,
            checked_expr_types: None,
            generic_body_scopes: Vec::new(),
            output: String::new(),
            next_arena_addr: 0x8000, // Arena starts at 32KB
            default_arena: None,
            lambda_counter: 0,
            lambda_functions: Vec::new(),
            function_table: Vec::new(),
            has_indirect_closure_call: false,
            in_lambda_with_captures: false,
            captured_vars: Vec::new(),
            records: HashMap::new(),
            contexts: HashSet::new(),
            enums: HashMap::new(),
            record_type_params: HashMap::new(),
            record_field_offsets: HashMap::new(),
            var_types: HashMap::new(),
            temporal_resources: HashMap::new(),
            temporal_scope_stack: Vec::new(),
            cleanup_functions: HashMap::new(),
            record_literal_depth: 0,
            record_tmp_count: RECORD_TMP_MIN_COUNT,
            list_literal_depth: 0,
            list_tmp_count: 1,
            scope_local_counter: 0,
            scope_local_declarations: String::new(),
            scope_frame_base: 0,
            scope_promoters: HashMap::new(),
            scope_helper_code: String::new(),
            scope_closures: Vec::new(),
            exit_scopes: Vec::new(),
            mutable_bindings: HashSet::new(),
            pending_function_exit: None,
            lambda_abi_stack: Vec::new(),
        }
    }

    /// Construct a generator for an explicit host ABI surface.
    ///
    /// The default remains the released v0.0.1 scalar-only contract. Preview
    /// profiles must be selected explicitly by embedders or the CLI.
    pub fn with_host_abi_profile(profile: HostAbiProfile) -> Self {
        let mut codegen = Self::new();
        codegen.host_abi_profile = profile;
        codegen
    }

    /// Generate a Core implementation module for compiler-owned Component
    /// adapters.
    ///
    /// The selected functions remain Core exports only so the componentizer
    /// can bind generated Canonical ABI wrappers to them. They are nested
    /// implementation details of the final Component, not public Core ABI.
    /// Source-public functions omitted from `functions` are not exported.
    pub fn with_component_internal_exports<I, S>(mut self, functions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.component_internal_exports = Some(functions.into_iter().map(Into::into).collect());
        self
    }

    /// Retain planner-validated root-private resource support functions for
    /// the generated Component adapter. Calling this without Component mode
    /// has no effect on the ordinary Core ABI.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn with_component_private_internal_exports<I, S>(mut self, functions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.component_private_internal_exports = functions.into_iter().map(Into::into).collect();
        self
    }

    /// Install the checked callable-capture guard for schema-v2 Component
    /// factories. v0.1 supports value captures but deliberately rejects
    /// resource/callable transfer through a closure environment.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn with_component_callable_capture_guard<FI, FS, RI, RS>(
        mut self,
        factories: FI,
        resource_records: RI,
    ) -> Self
    where
        FI: IntoIterator<Item = FS>,
        FS: Into<String>,
        RI: IntoIterator<Item = RS>,
        RS: Into<String>,
    {
        self.component_callable_factory_functions = factories.into_iter().map(Into::into).collect();
        self.component_resource_source_records =
            resource_records.into_iter().map(Into::into).collect();
        self
    }

    /// Attach the finite set of checked generic Component instances selected
    /// by schema v2. This method does not infer instances from call sites.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn with_component_generic_specializations(
        mut self,
        mut specializations: Vec<crate::component_specialization::ComponentFunctionSpecialization>,
    ) -> Self {
        specializations.sort_by(|left, right| left.core_symbol.cmp(&right.core_symbol));
        self.component_generic_specializations = specializations;
        self
    }

    /// Replace generated private Restrict binding stubs with their exact
    /// Standard32 Core imports.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn with_canonical_abi_scalar_imports(
        mut self,
        imports: Vec<CanonicalAbiScalarImport>,
    ) -> Self {
        self.canonical_abi_scalar_imports = imports;
        self
    }

    /// Address of the invocation arena reserved for Component adapters after
    /// a successful generation in Component-internal mode.
    pub fn component_adapter_arena_addr(&self) -> Option<u32> {
        self.component_adapter_arena_addr
    }

    /// Address of the Canonical ABI result arena reserved in Component mode.
    pub fn component_boundary_arena_addr(&self) -> Option<u32> {
        self.component_boundary_arena_addr
    }

    /// Address of the instance-lifetime resource/callable arena reserved in
    /// Component-internal mode.
    pub fn component_resource_arena_addr(&self) -> Option<u32> {
        self.component_resource_arena_addr
    }

    /// Select the host environment for the generated Core Wasm module.
    pub fn with_target_profile(mut self, profile: WasmTargetProfile) -> Self {
        self.target_profile = profile;
        self
    }

    /// Configure the capacity of every compiler-managed arena.
    pub fn with_arena_size_bytes(mut self, bytes: u32) -> Result<Self, CodeGenError> {
        if bytes < ARENA_HEADER_BYTES || !bytes.is_multiple_of(4) {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "arena size must be at least {ARENA_HEADER_BYTES} bytes and a multiple of 4"
            )));
        }
        self.arena_size_bytes = bytes;
        Ok(self)
    }

    /// Select the deterministic post-lowering optimization pipeline.
    pub fn with_optimization_level(mut self, level: WasmOptimizationLevel) -> Self {
        self.optimization_level = level;
        self
    }

    /// Return statistics for the most recent release optimization, if enabled.
    pub fn optimization_report(&self) -> Option<ReleaseOptimizationReport> {
        self.optimization_report
    }

    /// Export compiler-owned arena high-water and reset metrics.
    ///
    /// This is intentionally separate from the normal benchmark artifact so
    /// metric bookkeeping does not affect execution timing.
    pub fn with_memory_instrumentation(mut self, enabled: bool) -> Self {
        self.instrument_memory = enabled;
        self
    }

    pub fn generate(&mut self, program: &Program) -> Result<String, CodeGenError> {
        self.checked_expr_types = None;
        self.generate_internal(program, None)
    }

    /// Generate WAT using Checked IR as the authority for top-level function
    /// parameter and return ABIs. Function bodies, builtins, and impl methods
    /// remain on the legacy AST lowering path during this migration stage.
    pub fn generate_checked(
        &mut self,
        program: &Program,
        checked_ir: &CheckedProgramIr,
    ) -> Result<String, CodeGenError> {
        let checked_functions = Self::validate_checked_codegen_handoff(program, checked_ir)?;
        // The table is keyed by `NodeId` and valid for the exact program the
        // handoff just matched. It is dropped again so a later legacy
        // `generate` call on this instance never sees stale facts.
        self.checked_expr_types = Some(checked_ir.checked_expr_types_handle());
        let result = self.generate_internal(program, Some(&checked_functions));
        self.checked_expr_types = None;
        result
    }

    fn generate_internal(
        &mut self,
        program: &Program,
        checked_functions: Option<&HashMap<String, &CheckedFunctionIr>>,
    ) -> Result<String, CodeGenError> {
        // A program function named like an unmangled runtime function shadows
        // it. Give such a function its own WebAssembly name before anything
        // else looks at names, so the runtime keeps the plain name.
        let shadow_renamed;
        let renamed_checked_functions;
        let (program, checked_functions) = match self.plan_builtin_shadow_renames(program)? {
            Some(rename_map) => {
                shadow_renamed = crate::module::rename_program_names(program, &rename_map)
                    .map_err(|error| {
                        CodeGenError::UnsupportedFeature(format!(
                            "cannot rename functions that shadow runtime builtins: {error}"
                        ))
                    })?;
                renamed_checked_functions = checked_functions.map(|functions| {
                    functions
                        .iter()
                        .map(|(name, checked)| {
                            (
                                rename_map
                                    .get(name)
                                    .cloned()
                                    .unwrap_or_else(|| name.clone()),
                                *checked,
                            )
                        })
                        .collect::<HashMap<_, _>>()
                });
                (&shadow_renamed, renamed_checked_functions.as_ref())
            }
            None => (program, checked_functions),
        };

        // A bare `Enum::Variant` in value position is `() Enum::Variant`;
        // lower it once so every later stage sees the constructor call. The
        // checked handoff has already compared the program as written.
        let lowered = lower_bare_variants(program);
        let program = &lowered;
        self.user_function_names = program
            .declarations
            .iter()
            .filter_map(|decl| match Self::decl_codegen_item(decl) {
                TopDecl::Function(func) => Some(func.name.clone()),
                _ => None,
            })
            .collect();
        Self::validate_explicit_host_abi_profile(
            program,
            checked_functions,
            self.host_abi_profile,
        )?;
        self.output.push_str("(module\n");

        // Process module imports first
        self.generate_imports(&program.imports)?;

        #[cfg(not(target_arch = "wasm32"))]
        self.generate_canonical_abi_scalar_imports(program)?;

        self.prepare_on_demand_wasi_imports(program)?;

        if self.target_profile == WasmTargetProfile::WasiP1 {
            self.output.push_str("  ;; WASI Preview 1 imports\n");
            self.output.push_str("  (import \"wasi_snapshot_preview1\" \"fd_write\" (func $fd_write (param i32 i32 i32 i32) (result i32)))\n");
            self.output.push_str(
                "  (import \"wasi_snapshot_preview1\" \"proc_exit\" (func $proc_exit (param i32)))\n",
            );
            if self.needs_wasi_args {
                self.output.push_str("  (import \"wasi_snapshot_preview1\" \"args_sizes_get\" (func $args_sizes_get (param i32 i32) (result i32)))\n");
                self.output.push_str("  (import \"wasi_snapshot_preview1\" \"args_get\" (func $args_get (param i32 i32) (result i32)))\n");
            }
            if self.needs_wasi_environ {
                self.output.push_str("  (import \"wasi_snapshot_preview1\" \"environ_sizes_get\" (func $environ_sizes_get (param i32 i32) (result i32)))\n");
                self.output.push_str("  (import \"wasi_snapshot_preview1\" \"environ_get\" (func $environ_get (param i32 i32) (result i32)))\n");
            }
            if self.needs_wasi_stdin {
                self.output.push_str("  (import \"wasi_snapshot_preview1\" \"fd_read\" (func $fd_read (param i32 i32 i32 i32) (result i32)))\n");
            }
        }

        // Memory
        self.output.push_str("\n  ;; Memory\n");
        self.output.push_str(MEMORY_DECLARATION_PLACEHOLDER);
        self.output.push_str("  (export \"memory\" (memory 0))\n");

        self.generate_indirect_call_types();

        // Note: Using direct function calls for cleanup instead of function table

        self.register_builtin_display_surface()?;

        // Collect string constants first
        self.collect_strings(program)?;
        self.collect_display_runtime_strings()?;
        self.place_arena_region_after_static_data()?;

        // Generate string data section
        if !self.strings.is_empty() {
            self.output.push_str("\n  ;; String constants\n");
            for s in &self.strings {
                let offset = self.string_offsets.get(s).ok_or_else(|| {
                    CodeGenError::InvalidCheckedIr(format!(
                        "string pool is missing an offset for {:?}",
                        s
                    ))
                })?;
                let bytes = s.as_bytes();
                let len = bytes.len() as u32;

                // Format: 4 bytes length + string data
                self.output
                    .push_str(&format!("  (data (i32.const {}) \"", offset));

                // Write length as little-endian
                self.output.push_str(&format!(
                    "\\{:02x}\\{:02x}\\{:02x}\\{:02x}",
                    len & 0xff,
                    (len >> 8) & 0xff,
                    (len >> 16) & 0xff,
                    (len >> 24) & 0xff
                ));

                // Write string data
                for byte in bytes {
                    if *byte == b'"' {
                        self.output.push_str("\\\"");
                    } else if *byte == b'\\' {
                        self.output.push_str("\\\\");
                    } else if *byte >= 32 && *byte <= 126 {
                        self.output.push(*byte as char);
                    } else {
                        self.output.push_str(&format!("\\{:02x}", byte));
                    }
                }

                self.output.push_str("\")\n");
            }
        }

        // Generate built-in functions
        self.generate_builtin_functions()?;

        // Generate arena allocator functions
        self.generate_arena_functions()?;

        self.generate_scope_runtime()?;

        // Generate list operation functions
        self.generate_list_functions()?;

        // Generate array operation functions
        self.generate_array_functions()?;

        // Generate temporal cleanup functions
        self.generate_temporal_cleanup_functions()?;

        // Collect type definitions first. Function signatures and expression
        // lowering both need to know that records and enums use the internal
        // pointer ABI.
        for decl in &program.declarations {
            match Self::decl_codegen_item(decl) {
                TopDecl::Record(record) => self.register_record_definition(record)?,
                TopDecl::Enum(enum_decl) => self.register_enum_definition(enum_decl)?,
                _ => {}
            }
        }
        for decl in &program.declarations {
            if let TopDecl::Context(context) = Self::decl_codegen_item(decl) {
                self.register_context_definition(context)?;
            }
        }

        for decl in &program.declarations {
            if let TopDecl::Form(form) = Self::decl_codegen_item(decl) {
                self.register_form_definition(form)?;
            }
        }

        for decl in &program.declarations {
            if let TopDecl::Takes(takes) = Self::decl_codegen_item(decl) {
                self.register_takes_methods(takes)?;
            }
        }

        for decl in &program.declarations {
            if let TopDecl::Binding(binding) = Self::decl_codegen_item(decl) {
                self.register_global_binding(binding)?;
            }
        }
        self.collect_exported_functions(program);

        // Collect all function signatures first
        for decl in &program.declarations {
            match Self::decl_codegen_item(decl) {
                TopDecl::Function(func) => {
                    if let Some(checked_functions) = checked_functions {
                        let checked = checked_functions.get(&func.name).ok_or_else(|| {
                            CodeGenError::InvalidCheckedIr(format!(
                                "missing top-level function '{}'",
                                func.name
                            ))
                        })?;
                        self.register_checked_function_signature(func, checked)?;
                    } else {
                        self.register_function_signature(func)?;
                    }
                }
                TopDecl::Binding(_) => {}
                TopDecl::Record(record) => {
                    self.register_record_methods(record)?;
                }
                TopDecl::Enum(_) => {}
                TopDecl::Impl(impl_block) => {
                    self.register_impl_methods(impl_block)?;
                }
                TopDecl::Form(_) => {}
                TopDecl::Takes(_) => {}
                TopDecl::Export(_) => {
                    // Not yet implemented
                }
                TopDecl::Context(_) => {
                    // Not yet implemented
                }
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        self.validate_canonical_abi_scalar_import_signatures()?;

        self.generate_global_bindings(program)?;

        // Generate functions
        self.output.push_str("\n  ;; Functions\n");
        for decl in &program.declarations {
            match Self::decl_codegen_item(decl) {
                TopDecl::Function(func) => {
                    #[cfg(not(target_arch = "wasm32"))]
                    if self.is_canonical_abi_scalar_import(&func.name) {
                        continue;
                    }
                    self.generate_function(func)?;
                }
                TopDecl::Binding(_) => {}
                TopDecl::Record(record) => {
                    self.generate_record_methods(record)?;
                }
                TopDecl::Enum(_) => {}
                TopDecl::Impl(impl_block) => {
                    self.generate_impl_methods(impl_block)?;
                }
                TopDecl::Form(_) => {}
                TopDecl::Takes(takes) => {
                    self.generate_takes_methods(takes)?;
                }
                TopDecl::Export(_) => {
                    // Not yet implemented
                }
                TopDecl::Context(_) => {
                    // Not yet implemented
                }
            }
        }

        // Component schema v2 declares a finite set of generic instances as
        // ABI surface. Emit those bodies before draining deferred functions;
        // the specialization routine appends each body to `lambda_functions`.
        self.generate_component_generic_specializations()?;

        // Generate lambda functions
        for lambda_func in &self.lambda_functions {
            self.output.push_str(lambda_func);
        }

        self.generate_scope_helpers()?;

        // Generate function table if we have indirect calls
        if self.has_indirect_closure_call || !self.function_table.is_empty() {
            self.output
                .push_str("\n  ;; Function table for indirect calls\n");
            let keep_component_callable_table = self.component_internal_exports.is_some()
                && !self.component_callable_factory_functions.is_empty();
            if keep_component_callable_table {
                self.output
                    .push_str("  (table $__restrict_component_callable_table ");
            } else {
                self.output.push_str("  (table ");
            }
            self.output
                .push_str(&self.function_table.len().max(1).to_string());
            self.output.push_str(" funcref)\n");

            // Initialize table elements
            for (i, func_name) in self.function_table.iter().enumerate() {
                self.output
                    .push_str(&format!("  (elem (i32.const {}) func ${})\n", i, func_name));
            }

            // The schema-v2 resource adapter is injected after release DCE,
            // so its `call_indirect` is not yet visible to that pass. Keep the
            // table, elements, and callable thunks rooted through a private
            // nested-Core export. It is emitted only for explicitly selected
            // Component callable factories and is not part of WIT or the
            // ordinary Core/WASI ABI.
            if keep_component_callable_table {
                self.output.push_str(
                    "  (export \"__restrict_component_callable_table\" (table $__restrict_component_callable_table))\n",
                );
            }
        }

        if self.component_internal_exports.is_some() {
            self.component_adapter_arena_addr = Some(self.reserve_arena()?);
            self.component_boundary_arena_addr = Some(self.reserve_arena()?);
            self.component_resource_arena_addr = Some(self.reserve_arena()?);
        }

        // Generate module exports
        self.generate_exports(program)?;

        // Export a no-result program entry wrapper only for zero-argument
        // `main`. A parameterized function named `main` remains an ordinary
        // Restrict function with its declared ABI.
        if self.component_internal_exports.is_none() && self.should_generate_start_wrapper() {
            self.generate_start_wrapper()?;
        }

        self.output.push_str(")\n");
        self.finalize_initial_memory_size()?;

        self.optimization_report = None;
        if self.optimization_level == WasmOptimizationLevel::Release {
            let (optimized, report) = eliminate_unreachable(&self.output).map_err(|error| {
                CodeGenError::InvalidCheckedIr(format!(
                    "release optimization failed for generated WAT: {error}"
                ))
            })?;
            self.output = optimized;
            self.optimization_report = Some(report);
        }

        Ok(self.output.clone())
    }

    /// WebAssembly name of a program function that shadows the unmangled
    /// runtime function `name`. It cannot clash with a runtime name, a source
    /// name (`@` cannot be written), or a mangled method name.
    fn user_wat_function_name(name: &str) -> String {
        format!("__restrict_user@{name}")
    }

    /// The renames that give shadowing program functions their own WebAssembly
    /// names, or `None` when no program function shadows a runtime function.
    ///
    /// The map renames each such function and every reference to it, and
    /// turns the builtin references that module resolution made for other
    /// modules back into the plain runtime names.
    fn plan_builtin_shadow_renames(
        &mut self,
        program: &Program,
    ) -> Result<Option<HashMap<String, String>>, CodeGenError> {
        self.shadow_wat_names.clear();
        self.shadow_source_names.clear();
        let shadowing = program
            .declarations
            .iter()
            .filter_map(|decl| match Self::decl_codegen_item(decl) {
                TopDecl::Function(func) => Some(func.name.as_str()),
                _ => None,
            })
            .filter(|name| RESERVED_WAT_FUNCTION_NAMES.contains(name))
            .collect::<Vec<_>>();
        if shadowing.is_empty() {
            return Ok(None);
        }

        // Component exports and the wrappers that adapt them are selected by
        // source name; a shadowing function would need its own name mapping
        // there.
        if let Some(selected) = &self.component_internal_exports {
            if let Some(name) = shadowing.iter().find(|name| {
                selected.contains(**name)
                    || self.component_private_internal_exports.contains(**name)
            }) {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "exported function '{name}' shadows a built-in runtime function, which is not supported for Component output yet; rename the function"
                )));
            }
        }

        let mut rename_map = HashMap::new();
        for name in RESERVED_WAT_FUNCTION_NAMES {
            rename_map.insert(
                crate::ast::builtin_reference_name(name),
                (*name).to_string(),
            );
        }
        for name in shadowing {
            let wat_name = Self::user_wat_function_name(name);
            rename_map.insert(name.to_string(), wat_name.clone());
            self.shadow_source_names
                .insert(wat_name.clone(), name.to_string());
            self.shadow_wat_names.insert(name.to_string(), wat_name);
        }
        Ok(Some(rename_map))
    }

    /// The name a function has in the source, which is the name a host sees.
    fn source_function_name<'a>(&'a self, wat_name: &'a str) -> &'a str {
        self.shadow_source_names
            .get(wat_name)
            .map(String::as_str)
            .unwrap_or(wat_name)
    }

    fn place_arena_region_after_static_data(&mut self) -> Result<(), CodeGenError> {
        let aligned_static_end = u64::from(self.next_mem_offset)
            .div_ceil(u64::from(self.arena_size_bytes))
            .checked_mul(u64::from(self.arena_size_bytes))
            .ok_or_else(|| {
                CodeGenError::UnsupportedFeature(
                    "static data exceeds the WebAssembly linear-memory address space".to_string(),
                )
            })?;
        let aligned_static_end = u32::try_from(aligned_static_end).map_err(|_| {
            CodeGenError::UnsupportedFeature(
                "static data exceeds the WebAssembly linear-memory address space".to_string(),
            )
        })?;
        self.next_arena_addr = self.next_arena_addr.max(aligned_static_end);
        Ok(())
    }

    fn reserve_arena(&mut self) -> Result<u32, CodeGenError> {
        let arena_addr = self.next_arena_addr;
        self.next_arena_addr = self
            .next_arena_addr
            .checked_add(self.arena_size_bytes)
            .ok_or_else(|| {
                CodeGenError::UnsupportedFeature(
                    "arena layout exceeds the WebAssembly linear-memory address space".to_string(),
                )
            })?;
        Ok(arena_addr)
    }

    fn finalize_initial_memory_size(&mut self) -> Result<(), CodeGenError> {
        let required_bytes = u64::from(self.next_mem_offset.max(self.next_arena_addr));
        let pages = required_bytes.div_ceil(WASM_PAGE_SIZE_BYTES).max(1);
        if pages > 65_536 {
            return Err(CodeGenError::UnsupportedFeature(
                "module requires more than the WebAssembly maximum of 65536 memory pages"
                    .to_string(),
            ));
        }

        let marker = self
            .output
            .find(MEMORY_DECLARATION_PLACEHOLDER)
            .ok_or_else(|| {
                CodeGenError::InvalidCheckedIr(
                    "generated module is missing its initial memory declaration".to_string(),
                )
            })?;
        self.output.replace_range(
            marker..marker + MEMORY_DECLARATION_PLACEHOLDER.len(),
            &format!("  (memory {})\n", pages),
        );
        Ok(())
    }

    fn validate_explicit_host_abi_profile(
        program: &Program,
        checked_functions: Option<&HashMap<String, &CheckedFunctionIr>>,
        profile: HostAbiProfile,
    ) -> Result<(), CodeGenError> {
        if profile == HostAbiProfile::V001Scalar {
            return Ok(());
        }

        let exported_functions = program
            .declarations
            .iter()
            .filter_map(|declaration| {
                let TopDecl::Export(export) = declaration else {
                    return None;
                };
                let TopDecl::Function(function) = export.item.as_ref() else {
                    return None;
                };
                Some(function)
            })
            .collect::<Vec<_>>();
        if exported_functions.is_empty() {
            return Ok(());
        }

        let checked_functions = checked_functions.ok_or_else(|| {
            CodeGenError::InvalidCheckedIr(
                "flat-record-v1 host ABI generation requires Checked IR".to_string(),
            )
        })?;

        let mut records = HashMap::new();
        for declaration in &program.declarations {
            let source_exported = matches!(declaration, TopDecl::Export(_));
            let TopDecl::Record(record) = Self::decl_codegen_item(declaration) else {
                continue;
            };
            records.insert(record.name.as_str(), (record, source_exported));
        }

        for function in exported_functions {
            let checked = checked_functions.get(&function.name).ok_or_else(|| {
                CodeGenError::InvalidCheckedIr(format!(
                    "missing top-level function '{}'",
                    function.name
                ))
            })?;
            if !checked.lowering.readiness.flat_record_v1_host_abi_eligible {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "Exported function '{}' is not eligible for the flat-record-v1 host ABI",
                    function.name
                )));
            }
            if checked.lowering.param_host_abis.len() != function.params.len() {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "function '{}' checked host ABI parameter count does not match the source",
                    function.name
                )));
            }

            let mut parameter_slots = 0usize;
            for (parameter, host_abi) in function
                .params
                .iter()
                .zip(&checked.lowering.param_host_abis)
            {
                let slots = Self::flat_record_v1_parameter_slots(host_abi).ok_or_else(|| {
                    CodeGenError::UnsupportedFeature(format!(
                        "Exported function '{}' parameter '{}' is not supported by the flat-record-v1 host ABI",
                        function.name, parameter.name
                    ))
                })?;
                parameter_slots = parameter_slots.checked_add(slots).ok_or_else(|| {
                    CodeGenError::UnsupportedFeature(format!(
                        "Exported function '{}' flattened parameter count exceeds platform limits",
                        function.name
                    ))
                })?;
                if let HostAbi::FlatRecord { fields } = host_abi {
                    Self::validate_flat_record_source_contract(
                        &function.name,
                        &format!("parameter '{}'", parameter.name),
                        &parameter.ty,
                        fields,
                        &records,
                    )?;
                }
            }
            if parameter_slots > FLAT_RECORD_V1_MAX_SLOTS {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "Exported function '{}' requires {} flattened parameter slots; flat-record-v1 supports at most {}",
                    function.name, parameter_slots, FLAT_RECORD_V1_MAX_SLOTS
                )));
            }

            let result_slots =
                Self::flat_record_v1_result_slots(&checked.lowering.return_host_abi).ok_or_else(
                    || {
                        CodeGenError::UnsupportedFeature(format!(
                            "Exported function '{}' return type is not supported by the flat-record-v1 host ABI",
                            function.name
                        ))
                    },
                )?;
            if result_slots > FLAT_RECORD_V1_MAX_SLOTS {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "Exported function '{}' requires {} flattened result slots; flat-record-v1 supports at most {}",
                    function.name, result_slots, FLAT_RECORD_V1_MAX_SLOTS
                )));
            }
            if let HostAbi::FlatRecord { fields } = &checked.lowering.return_host_abi {
                let return_type = match &function.return_type {
                    Some(return_type) => return_type.clone(),
                    None => Self::source_type_from_final(&checked.return_type, &function.name)?,
                };
                Self::validate_flat_record_source_contract(
                    &function.name,
                    "return",
                    &return_type,
                    fields,
                    &records,
                )?;
            }
        }

        Ok(())
    }

    fn flat_record_v1_parameter_slots(host_abi: &HostAbi) -> Option<usize> {
        match host_abi {
            // The current internal convention represents a Unit parameter as
            // one dummy i32, and the preview keeps that convention stable.
            HostAbi::Unit | HostAbi::Scalar(_) => Some(1),
            HostAbi::FlatRecord { fields }
                if (1..=FLAT_RECORD_V1_MAX_SLOTS).contains(&fields.len()) =>
            {
                Some(fields.len())
            }
            HostAbi::FlatRecord { .. } | HostAbi::InternalOnly(_) => None,
        }
    }

    fn flat_record_v1_result_slots(host_abi: &HostAbi) -> Option<usize> {
        match host_abi {
            HostAbi::Unit => Some(0),
            HostAbi::Scalar(_) => Some(1),
            HostAbi::FlatRecord { fields }
                if (1..=FLAT_RECORD_V1_MAX_SLOTS).contains(&fields.len()) =>
            {
                Some(fields.len())
            }
            HostAbi::FlatRecord { .. } | HostAbi::InternalOnly(_) => None,
        }
    }

    fn validate_flat_record_source_contract(
        export_name: &str,
        position: &str,
        source_type: &Type,
        flattened_fields: &[ScalarRepr],
        records: &HashMap<&str, (&RecordDecl, bool)>,
    ) -> Result<(), CodeGenError> {
        let Type::Named(record_name) = source_type else {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "function '{}' {} flat-record-v1 summary does not match source type {}",
                export_name, position, source_type
            )));
        };
        let (record, source_exported) = records.get(record_name.as_str()).ok_or_else(|| {
            CodeGenError::InvalidCheckedIr(format!(
                "function '{}' {} references record '{}' without source layout metadata",
                export_name, position, record_name
            ))
        })?;
        if !source_exported {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Exported function '{}' {} uses record '{}'; flat-record-v1 requires the record declaration to be source-exported",
                export_name, position, record_name
            )));
        }
        if !record.type_params.is_empty() || !record.temporal_constraints.is_empty() {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Exported function '{}' {} uses generic or temporal record '{}', which flat-record-v1 does not support",
                export_name, position, record_name
            )));
        }
        if record.fields.len() != flattened_fields.len() {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "function '{}' {} flat-record-v1 field count does not match record '{}'",
                export_name, position, record_name
            )));
        }
        for (field, flattened) in record.fields.iter().zip(flattened_fields) {
            let expected = Self::source_scalar_repr(&field.ty).ok_or_else(|| {
                CodeGenError::UnsupportedFeature(format!(
                    "Record '{}' field '{}' has type {}; flat-record-v1 fields must be Int32, Int64, Float64, Boolean, or Char",
                    record_name, field.name, field.ty
                ))
            })?;
            if expected != *flattened {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "function '{}' {} flat-record-v1 field representation does not match '{}.{}'",
                    export_name, position, record_name, field.name
                )));
            }
        }

        Ok(())
    }

    fn source_scalar_repr(ty: &Type) -> Option<ScalarRepr> {
        match ty {
            Type::Named(name) if matches!(name.as_str(), "Int32" | "Boolean" | "Char") => {
                Some(ScalarRepr::I32)
            }
            Type::Named(name) if name == "Int64" => Some(ScalarRepr::I64),
            Type::Named(name) if name == "Float64" => Some(ScalarRepr::F64),
            _ => None,
        }
    }

    fn validate_checked_codegen_handoff<'a>(
        program: &Program,
        checked_ir: &'a CheckedProgramIr,
    ) -> Result<HashMap<String, &'a CheckedFunctionIr>, CodeGenError> {
        if !checked_ir.is_unmodified() {
            return Err(CodeGenError::InvalidCheckedIr(
                "checked compiler state was modified after construction".to_string(),
            ));
        }

        if !checked_ir.matches_source_program(program) {
            return Err(CodeGenError::InvalidCheckedIr(
                "source program does not match the checked compiler state".to_string(),
            ));
        }

        checked_ir
            .validate_source_node_ids_unique()
            .map_err(|error| CodeGenError::InvalidCheckedIr(error.to_string()))?;

        checked_ir.validate_lowering_summaries().map_err(|_| {
            CodeGenError::InvalidCheckedIr(
                "lowering summaries failed internal validation".to_string(),
            )
        })?;

        let mut checked_functions = HashMap::new();
        for function in &checked_ir.functions {
            if checked_functions
                .insert(function.name.clone(), function)
                .is_some()
            {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "duplicate top-level function '{}'",
                    function.name
                )));
            }
        }

        let mut source_functions = HashSet::new();
        for declaration in &program.declarations {
            let source_exported = matches!(declaration, TopDecl::Export(_));
            let TopDecl::Function(function) = Self::decl_codegen_item(declaration) else {
                continue;
            };

            if !source_functions.insert(function.name.clone()) {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "duplicate source function '{}'",
                    function.name
                )));
            }

            let checked = checked_functions.get(&function.name).ok_or_else(|| {
                CodeGenError::InvalidCheckedIr(format!(
                    "missing top-level function '{}'",
                    function.name
                ))
            })?;
            Self::validate_checked_function_alignment(function, source_exported, checked)?;
        }

        if let Some(extra) = checked_functions
            .keys()
            .filter(|name| !source_functions.contains(*name))
            .min()
        {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "checked function '{}' has no source declaration",
                extra
            )));
        }

        Ok(checked_functions)
    }

    fn validate_checked_function_alignment(
        function: &FunDecl,
        source_exported: bool,
        checked: &CheckedFunctionIr,
    ) -> Result<(), CodeGenError> {
        if checked.lowering.source_exported != source_exported {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "function '{}' export status does not match the source",
                function.name
            )));
        }

        let source_type_params = function
            .type_params
            .iter()
            .map(|param| {
                if param.is_temporal {
                    format!("~{}", param.name)
                } else {
                    param.name.clone()
                }
            })
            .collect::<Vec<_>>();
        if checked.lowering.declared_type_params != source_type_params {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "function '{}' type parameters do not match the source",
                function.name
            )));
        }

        let source_temporal_constraints = function
            .temporal_constraints
            .iter()
            .map(|constraint| (&constraint.inner, &constraint.outer))
            .collect::<Vec<_>>();
        let checked_temporal_constraints = checked
            .lowering
            .temporal_constraints
            .iter()
            .map(|constraint| (&constraint.inner, &constraint.outer))
            .collect::<Vec<_>>();
        if checked_temporal_constraints != source_temporal_constraints {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "function '{}' temporal constraints do not match the source",
                function.name
            )));
        }

        if checked.params.len() != function.params.len() {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "function '{}' parameter count does not match the source",
                function.name
            )));
        }

        for (source_param, checked_param) in function.params.iter().zip(&checked.params) {
            if checked_param.name != source_param.name {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "function '{}' parameter names do not match the source",
                    function.name
                )));
            }
            if !Self::checked_repr_matches_type(
                checked_param.final_type.as_typed_type(),
                checked_param.repr,
            ) {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "function '{}' parameter '{}' representation does not match its checked type",
                    function.name, source_param.name
                )));
            }
            let checked_source_type =
                Self::source_type_from_final(&checked_param.final_type, &function.name)?;
            if checked_source_type != source_param.ty {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "function '{}' parameter '{}' type does not match the source",
                    function.name, source_param.name
                )));
            }
        }

        if let Some(source_return) = &function.return_type {
            let checked_return =
                Self::source_type_from_final(&checked.return_type, &function.name)?;
            if &checked_return != source_return {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "function '{}' return type does not match the source",
                    function.name
                )));
            }
        }

        if !Self::checked_repr_matches_type(
            checked.return_type.as_typed_type(),
            checked.return_repr,
        ) {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "function '{}' return representation does not match its checked type",
                function.name
            )));
        }

        Ok(())
    }

    fn checked_repr_matches_type(ty: &TypedType, repr: ValueRepr) -> bool {
        match ty {
            TypedType::Unit => repr == ValueRepr::Unit,
            TypedType::Int32 | TypedType::Boolean | TypedType::Char => {
                repr == ValueRepr::Scalar(ScalarRepr::I32)
            }
            TypedType::Int64 => repr == ValueRepr::Scalar(ScalarRepr::I64),
            TypedType::Float64 => repr == ValueRepr::Scalar(ScalarRepr::F64),
            TypedType::Function { .. } => matches!(repr, ValueRepr::Closure { .. }),
            TypedType::Temporal { base_type, .. } => {
                Self::checked_repr_matches_type(base_type, repr)
            }
            TypedType::String
            | TypedType::Record { .. }
            | TypedType::Enum { .. }
            | TypedType::Option(_)
            | TypedType::Result(_, _)
            | TypedType::List(_)
            | TypedType::Array(_, _)
            | TypedType::TypeParam(_) => matches!(repr, ValueRepr::Ref(_)),
            TypedType::InferVar(_) | TypedType::Projection { .. } => false,
        }
    }

    fn decl_codegen_item(decl: &TopDecl) -> &TopDecl {
        match decl {
            TopDecl::Export(export_decl) => export_decl.item.as_ref(),
            _ => decl,
        }
    }

    fn collect_exported_functions(&mut self, program: &Program) {
        for decl in &program.declarations {
            if let TopDecl::Export(export_decl) = decl {
                if let TopDecl::Function(func) = export_decl.item.as_ref() {
                    self.exported_functions.insert(func.name.clone());
                }
            }
        }
    }

    fn should_generate_start_wrapper(&self) -> bool {
        self.functions
            .get("main")
            .map(|sig| sig._params.is_empty())
            .unwrap_or(false)
    }

    fn prepare_on_demand_wasi_imports(&mut self, program: &Program) -> Result<(), CodeGenError> {
        self.needs_wasi_args = false;
        self.needs_wasi_environ = false;
        self.needs_wasi_stdin = false;

        let mut top_level_shadows = HashSet::new();
        for decl in &program.declarations {
            match Self::decl_codegen_item(decl) {
                TopDecl::Function(func) => {
                    top_level_shadows.insert(func.name.clone());
                }
                TopDecl::Binding(binding) => {
                    Self::collect_pattern_binding_names(&binding.pattern, &mut top_level_shadows);
                }
                _ => {}
            }
        }

        let mut first_wasi_only_in_core: Option<String> = None;
        for decl in &program.declarations {
            let mut scopes = vec![top_level_shadows.clone()];
            match Self::decl_codegen_item(decl) {
                TopDecl::Function(func) => {
                    let mut fn_scope = HashSet::new();
                    for param in &func.params {
                        fn_scope.insert(param.name.clone());
                    }
                    scopes.push(fn_scope);
                    self.scan_wasi_builtins_in_block(
                        &func.body,
                        &mut scopes,
                        &mut first_wasi_only_in_core,
                    );
                }
                TopDecl::Binding(binding) => {
                    self.scan_wasi_builtins_in_expr(
                        &binding.value,
                        &mut scopes,
                        &mut first_wasi_only_in_core,
                    );
                }
                TopDecl::Impl(impl_block) => {
                    for func in &impl_block.functions {
                        let mut fn_scope = HashSet::new();
                        for param in &func.params {
                            fn_scope.insert(param.name.clone());
                        }
                        scopes.push(fn_scope);
                        self.scan_wasi_builtins_in_block(
                            &func.body,
                            &mut scopes,
                            &mut first_wasi_only_in_core,
                        );
                        scopes.pop();
                    }
                }
                TopDecl::Takes(takes) => {
                    for func in &takes.functions {
                        let mut fn_scope = HashSet::new();
                        for param in &func.params {
                            fn_scope.insert(param.name.clone());
                        }
                        scopes.push(fn_scope);
                        self.scan_wasi_builtins_in_block(
                            &func.body,
                            &mut scopes,
                            &mut first_wasi_only_in_core,
                        );
                        scopes.pop();
                    }
                }
                _ => {}
            }
        }

        if self.target_profile == WasmTargetProfile::WasmCore {
            if let Some(name) = first_wasi_only_in_core {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "'{name}' requires the 'wasip1' target profile; 'wasm-core' does not import host I/O"
                )));
            }
            self.needs_wasi_args = false;
            self.needs_wasi_environ = false;
            self.needs_wasi_stdin = false;
        }

        Ok(())
    }

    fn collect_pattern_binding_names(pattern: &Pattern, names: &mut HashSet<String>) {
        match pattern {
            Pattern::Ident(name) => {
                names.insert(name.clone());
            }
            Pattern::Record(_, fields) => {
                for (_, field_pattern) in fields {
                    Self::collect_pattern_binding_names(field_pattern, names);
                }
            }
            Pattern::RecordDestruct { fields, rest, .. } => {
                for (_, field_pattern) in fields {
                    Self::collect_pattern_binding_names(field_pattern, names);
                }
                if let Some(rest_name) = rest {
                    names.insert(rest_name.clone());
                }
            }
            Pattern::Some(inner) | Pattern::Ok(inner) | Pattern::Err(inner) => {
                Self::collect_pattern_binding_names(inner, names);
            }
            Pattern::EnumVariant {
                payload: Some(inner),
                ..
            } => {
                Self::collect_pattern_binding_names(inner, names);
            }
            Pattern::ListCons(head, tail) => {
                Self::collect_pattern_binding_names(head, names);
                Self::collect_pattern_binding_names(tail, names);
            }
            Pattern::ListExact(patterns) => {
                for pat in patterns {
                    Self::collect_pattern_binding_names(pat, names);
                }
            }
            Pattern::Wildcard
            | Pattern::Literal(_)
            | Pattern::None
            | Pattern::EnumVariant { payload: None, .. }
            | Pattern::EmptyList => {}
        }
    }

    fn record_wasi_builtin_ref(
        &mut self,
        name: &str,
        scopes: &[HashSet<String>],
        first_wasi_only_in_core: &mut Option<String>,
    ) {
        if scopes.iter().any(|scope| scope.contains(name)) {
            return;
        }
        match name {
            "cli_args" => {
                self.needs_wasi_args = true;
                if first_wasi_only_in_core.is_none() {
                    *first_wasi_only_in_core = Some(name.to_string());
                }
            }
            "env_get" => {
                self.needs_wasi_environ = true;
                if first_wasi_only_in_core.is_none() {
                    *first_wasi_only_in_core = Some(name.to_string());
                }
            }
            "stdin_read_all" => {
                self.needs_wasi_stdin = true;
                if first_wasi_only_in_core.is_none() {
                    *first_wasi_only_in_core = Some(name.to_string());
                }
            }
            "exit" | "eprint" | "eprintln" | "print_int" | "print_float"
                if first_wasi_only_in_core.is_none() =>
            {
                *first_wasi_only_in_core = Some(name.to_string());
            }
            _ => {}
        }
    }

    fn scan_wasi_builtins_in_block(
        &mut self,
        block: &BlockExpr,
        scopes: &mut Vec<HashSet<String>>,
        first_wasi_only_in_core: &mut Option<String>,
    ) {
        scopes.push(HashSet::new());
        for stmt in &block.statements {
            match stmt {
                Stmt::Binding(binding) => {
                    self.scan_wasi_builtins_in_expr(
                        &binding.value,
                        scopes,
                        first_wasi_only_in_core,
                    );
                    if let Some(scope) = scopes.last_mut() {
                        Self::collect_pattern_binding_names(&binding.pattern, scope);
                    }
                }
                Stmt::Assignment(assign) => {
                    self.scan_wasi_builtins_in_expr(&assign.value, scopes, first_wasi_only_in_core);
                }
                Stmt::Expr(expr) => {
                    self.scan_wasi_builtins_in_expr(expr, scopes, first_wasi_only_in_core);
                }
            }
        }
        if let Some(expr) = &block.expr {
            self.scan_wasi_builtins_in_expr(expr, scopes, first_wasi_only_in_core);
        }
        scopes.pop();
    }

    fn scan_wasi_builtins_in_expr(
        &mut self,
        expr: &Expr,
        scopes: &mut Vec<HashSet<String>>,
        first_wasi_only_in_core: &mut Option<String>,
    ) {
        match &expr.kind {
            ExprKind::Ident(name) => {
                self.record_wasi_builtin_ref(name, scopes, first_wasi_only_in_core);
            }
            ExprKind::Call(call) => {
                self.scan_wasi_builtins_in_expr(&call.function, scopes, first_wasi_only_in_core);
                for arg in &call.args {
                    self.scan_wasi_builtins_in_expr(arg, scopes, first_wasi_only_in_core);
                }
            }
            ExprKind::Pipe(pipe) => {
                self.scan_wasi_builtins_in_expr(&pipe.expr, scopes, first_wasi_only_in_core);
                match &pipe.target {
                    PipeTarget::Ident(name) => {
                        self.record_wasi_builtin_ref(name, scopes, first_wasi_only_in_core);
                    }
                    PipeTarget::Expr(target) => {
                        self.scan_wasi_builtins_in_expr(target, scopes, first_wasi_only_in_core);
                    }
                }
            }
            ExprKind::Block(block) => {
                self.scan_wasi_builtins_in_block(block, scopes, first_wasi_only_in_core);
            }
            ExprKind::Binary(binary) => {
                self.scan_wasi_builtins_in_expr(&binary.left, scopes, first_wasi_only_in_core);
                self.scan_wasi_builtins_in_expr(&binary.right, scopes, first_wasi_only_in_core);
            }
            ExprKind::Unary(unary) => {
                self.scan_wasi_builtins_in_expr(&unary.expr, scopes, first_wasi_only_in_core);
            }
            ExprKind::Cast(cast) => {
                self.scan_wasi_builtins_in_expr(&cast.expr, scopes, first_wasi_only_in_core);
            }
            ExprKind::RecordLit(record) => {
                for field in &record.fields {
                    match field {
                        FieldInit::Field { value, .. } | FieldInit::Spread(value) => {
                            self.scan_wasi_builtins_in_expr(value, scopes, first_wasi_only_in_core);
                        }
                    }
                }
            }
            ExprKind::Clone(clone) => {
                self.scan_wasi_builtins_in_expr(&clone.base, scopes, first_wasi_only_in_core);
                for field in &clone.updates.fields {
                    match field {
                        FieldInit::Field { value, .. } | FieldInit::Spread(value) => {
                            self.scan_wasi_builtins_in_expr(value, scopes, first_wasi_only_in_core);
                        }
                    }
                }
            }
            ExprKind::Freeze(inner) | ExprKind::FieldAccess(inner, _) => {
                self.scan_wasi_builtins_in_expr(inner, scopes, first_wasi_only_in_core);
            }
            ExprKind::ListLit(items) | ExprKind::ArrayLit(items) => {
                for item in items {
                    self.scan_wasi_builtins_in_expr(item, scopes, first_wasi_only_in_core);
                }
            }
            ExprKind::RangeLit(range) => {
                self.scan_wasi_builtins_in_expr(&range.start, scopes, first_wasi_only_in_core);
                self.scan_wasi_builtins_in_expr(&range.end, scopes, first_wasi_only_in_core);
            }
            ExprKind::Then(then_expr) => {
                self.scan_wasi_builtins_in_expr(
                    &then_expr.condition,
                    scopes,
                    first_wasi_only_in_core,
                );
                self.scan_wasi_builtins_in_block(
                    &then_expr.then_block,
                    scopes,
                    first_wasi_only_in_core,
                );
                for (cond, block) in &then_expr.else_ifs {
                    self.scan_wasi_builtins_in_expr(cond, scopes, first_wasi_only_in_core);
                    self.scan_wasi_builtins_in_block(block, scopes, first_wasi_only_in_core);
                }
                if let Some(block) = &then_expr.else_block {
                    self.scan_wasi_builtins_in_block(block, scopes, first_wasi_only_in_core);
                }
            }
            ExprKind::While(while_expr) => {
                self.scan_wasi_builtins_in_expr(
                    &while_expr.condition,
                    scopes,
                    first_wasi_only_in_core,
                );
                self.scan_wasi_builtins_in_block(&while_expr.body, scopes, first_wasi_only_in_core);
            }
            ExprKind::Match(match_expr) => {
                self.scan_wasi_builtins_in_expr(&match_expr.expr, scopes, first_wasi_only_in_core);
                for arm in &match_expr.arms {
                    let mut arm_scope = HashSet::new();
                    Self::collect_pattern_binding_names(&arm.pattern, &mut arm_scope);
                    scopes.push(arm_scope);
                    self.scan_wasi_builtins_in_block(&arm.body, scopes, first_wasi_only_in_core);
                    scopes.pop();
                }
            }
            ExprKind::With(with_expr) => {
                for binding in &with_expr.bindings {
                    match binding {
                        FieldInit::Field { value, .. } | FieldInit::Spread(value) => {
                            self.scan_wasi_builtins_in_expr(value, scopes, first_wasi_only_in_core);
                        }
                    }
                }
                self.scan_wasi_builtins_in_block(&with_expr.body, scopes, first_wasi_only_in_core);
            }
            ExprKind::WithLifetime(with_lifetime) => {
                self.scan_wasi_builtins_in_block(
                    &with_lifetime.body,
                    scopes,
                    first_wasi_only_in_core,
                );
            }
            ExprKind::Lambda(lambda) => {
                let mut lambda_scope = HashSet::new();
                for param in &lambda.params {
                    lambda_scope.insert(param.name.clone());
                }
                scopes.push(lambda_scope);
                self.scan_wasi_builtins_in_expr(&lambda.body, scopes, first_wasi_only_in_core);
                scopes.pop();
            }
            ExprKind::Return(Some(inner)) => {
                self.scan_wasi_builtins_in_expr(inner, scopes, first_wasi_only_in_core);
            }
            _ => {}
        }
    }

    fn generate_builtin_functions(&mut self) -> Result<(), CodeGenError> {
        self.output.push_str("\n  ;; Built-in functions\n");
        if self.target_profile == WasmTargetProfile::WasiP1 {
            // Internal low-level writer. Source-level `println` dispatches through Display.
            self.output
                .push_str("  (func $__restrict_println_string (param $str i32)\n");
            self.output.push_str("    (local $len i32)\n");
            self.output.push_str("    (local $iov_base i32)\n");
            self.output.push_str("    (local $iov_len i32)\n");
            self.output.push_str("    (local $nwritten i32)\n");
            self.output.push_str("    \n");
            self.output
                .push_str("    ;; Read string length from memory (first 4 bytes)\n");
            self.output.push_str("    local.get $str\n");
            self.output.push_str("    i32.load\n");
            self.output.push_str("    local.set $len\n");
            self.output.push_str("    \n");
            self.output
                .push_str("    ;; Prepare iovec structure at memory address 0\n");
            self.output
                .push_str("    ;; iov_base = str + 4 (skip length prefix)\n");
            self.output.push_str("    i32.const 0\n");
            self.output.push_str("    local.get $str\n");
            self.output.push_str("    i32.const 4\n");
            self.output.push_str("    i32.add\n");
            self.output.push_str("    i32.store\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; iov_len = string length\n");
            self.output.push_str("    i32.const 4\n");
            self.output.push_str("    local.get $len\n");
            self.output.push_str("    i32.store\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Add newline to iovec\n");
            self.output.push_str("    ;; Store newline at address 16\n");
            self.output.push_str("    i32.const 16\n");
            self.output.push_str("    i32.const 10  ;; '\\n'\n");
            self.output.push_str("    i32.store8\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Second iovec for newline\n");
            self.output
                .push_str("    i32.const 8   ;; second iovec base\n");
            self.output
                .push_str("    i32.const 16  ;; address of newline\n");
            self.output.push_str("    i32.store\n");
            self.output.push_str("    \n");
            self.output
                .push_str("    i32.const 12  ;; second iovec len\n");
            self.output
                .push_str("    i32.const 1   ;; length of newline\n");
            self.output.push_str("    i32.store\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Call fd_write\n");
            self.output.push_str("    i32.const 1   ;; stdout\n");
            self.output.push_str("    i32.const 0   ;; iovs\n");
            self.output
                .push_str("    i32.const 2   ;; iovs_len (2 iovecs)\n");
            self.output
                .push_str("    i32.const 20  ;; nwritten (output param)\n");
            self.output.push_str("    call $fd_write\n");
            self.output.push_str("    drop\n");
            self.output.push_str("  )\n");

            // print_int function with proper integer to string conversion
            self.output
                .push_str("\n  (func $print_int (param $value i32)\n");
            self.output.push_str("    (local $num i32)\n");
            self.output.push_str("    (local $digit i32)\n");
            self.output.push_str("    (local $buffer_start i32)\n");
            self.output.push_str("    (local $buffer_end i32)\n");
            self.output.push_str("    (local $is_negative i32)\n");
            self.output.push_str("    (local $len i32)\n");
            self.output.push_str("    \n");
            self.output
                .push_str("    ;; Use memory starting at address 400 for the buffer\n");
            self.output.push_str(
                "    i32.const 420  ;; Start from the end of buffer and work backwards\n",
            );
            self.output.push_str("    local.set $buffer_end\n");
            self.output.push_str("    local.get $buffer_end\n");
            self.output.push_str("    local.set $buffer_start\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Check if negative\n");
            self.output.push_str("    local.get $value\n");
            self.output.push_str("    i32.const 0\n");
            self.output.push_str("    i32.lt_s\n");
            self.output.push_str("    local.set $is_negative\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Get absolute value\n");
            self.output.push_str("    local.get $is_negative\n");
            self.output.push_str("    (if (result i32)\n");
            self.output.push_str("      (then\n");
            self.output.push_str("        i32.const 0\n");
            self.output.push_str("        local.get $value\n");
            self.output.push_str("        i32.sub\n");
            self.output.push_str("      )\n");
            self.output.push_str("      (else\n");
            self.output.push_str("        local.get $value\n");
            self.output.push_str("      )\n");
            self.output.push_str("    )\n");
            self.output.push_str("    local.set $num\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Handle zero special case\n");
            self.output.push_str("    local.get $num\n");
            self.output.push_str("    i32.eqz\n");
            self.output.push_str("    (if\n");
            self.output.push_str("      (then\n");
            self.output.push_str("        local.get $buffer_start\n");
            self.output.push_str("        i32.const 1\n");
            self.output.push_str("        i32.sub\n");
            self.output.push_str("        local.set $buffer_start\n");
            self.output.push_str("        local.get $buffer_start\n");
            self.output.push_str("        i32.const 48  ;; '0'\n");
            self.output.push_str("        i32.store8\n");
            self.output.push_str("      )\n");
            self.output.push_str("      (else\n");
            self.output.push_str("        ;; Convert digits\n");
            self.output.push_str("        (block $break\n");
            self.output.push_str("          (loop $digit_loop\n");
            self.output.push_str("            local.get $num\n");
            self.output.push_str("            i32.eqz\n");
            self.output.push_str("            br_if $break\n");
            self.output.push_str("          \n");
            self.output.push_str("          ;; Get last digit\n");
            self.output.push_str("          local.get $num\n");
            self.output.push_str("          i32.const 10\n");
            self.output.push_str("          i32.rem_u\n");
            self.output.push_str("          local.set $digit\n");
            self.output.push_str("          \n");
            self.output.push_str("          ;; Store digit character\n");
            self.output.push_str("          local.get $buffer_start\n");
            self.output.push_str("          i32.const 1\n");
            self.output.push_str("          i32.sub\n");
            self.output.push_str("          local.set $buffer_start\n");
            self.output.push_str("          local.get $buffer_start\n");
            self.output.push_str("          local.get $digit\n");
            self.output.push_str("          i32.const 48  ;; '0'\n");
            self.output.push_str("          i32.add\n");
            self.output.push_str("          i32.store8\n");
            self.output.push_str("          \n");
            self.output.push_str("          ;; Divide by 10\n");
            self.output.push_str("          local.get $num\n");
            self.output.push_str("          i32.const 10\n");
            self.output.push_str("          i32.div_u\n");
            self.output.push_str("          local.set $num\n");
            self.output.push_str("          \n");
            self.output.push_str("            br $digit_loop\n");
            self.output.push_str("          )\n");
            self.output.push_str("        )\n");
            self.output.push_str("      )\n");
            self.output.push_str("    )\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Add negative sign if needed\n");
            self.output.push_str("    local.get $is_negative\n");
            self.output.push_str("    (if\n");
            self.output.push_str("      (then\n");
            self.output.push_str("        local.get $buffer_start\n");
            self.output.push_str("        i32.const 1\n");
            self.output.push_str("        i32.sub\n");
            self.output.push_str("        local.set $buffer_start\n");
            self.output.push_str("        local.get $buffer_start\n");
            self.output.push_str("        i32.const 45  ;; '-'\n");
            self.output.push_str("        i32.store8\n");
            self.output.push_str("      )\n");
            self.output.push_str("    )\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Add newline\n");
            self.output.push_str("    local.get $buffer_end\n");
            self.output.push_str("    i32.const 10  ;; '\\n'\n");
            self.output.push_str("    i32.store8\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Calculate length\n");
            self.output.push_str("    local.get $buffer_end\n");
            self.output.push_str("    local.get $buffer_start\n");
            self.output.push_str("    i32.sub\n");
            self.output.push_str("    i32.const 1\n");
            self.output.push_str("    i32.add  ;; +1 for newline\n");
            self.output.push_str("    local.set $len\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Setup iovec\n");
            self.output.push_str("    i32.const 200\n");
            self.output
                .push_str("    local.get $buffer_start  ;; iov_base\n");
            self.output.push_str("    i32.store\n");
            self.output.push_str("    i32.const 204\n");
            self.output
                .push_str("    local.get $len          ;; iov_len\n");
            self.output.push_str("    i32.store\n");
            self.output.push_str("    \n");
            self.output.push_str("    ;; Call fd_write\n");
            self.output.push_str("    i32.const 1   ;; stdout\n");
            self.output.push_str("    i32.const 200 ;; iovec\n");
            self.output.push_str("    i32.const 1   ;; iovec count\n");
            self.output.push_str("    i32.const 300 ;; nwritten\n");
            self.output.push_str("    call $fd_write\n");
            self.output.push_str("    drop\n");
            self.output.push_str("  )\n");

            // Add print_int to function signatures
            self.functions.insert(
                "print_int".to_string(),
                FunctionSig {
                    _params: vec![WasmType::I32],
                    result: None,
                },
            );

            self.generate_std_io_functions()?;
        }
        self.generate_display_functions()?;
        self.generate_std_math_functions()?;
        self.generate_std_prelude_functions()?;

        for (name, arity) in [("map", 2), ("filter", 2), ("fold", 3)] {
            self.functions.insert(
                name.to_string(),
                FunctionSig {
                    _params: vec![WasmType::I32; arity],
                    result: Some(WasmType::I32),
                },
            );
        }

        self.generate_std_option_functions();
        self.generate_std_string_functions()?;
        self.generate_std_char_functions()?;
        self.generate_std_range_functions()?;

        Ok(())
    }

    fn generate_std_io_functions(&mut self) -> Result<(), CodeGenError> {
        self.emit_string_write_function("__restrict_print_string", 1, false);
        self.emit_string_write_function("eprint", 2, false);
        self.emit_string_write_function("eprintln", 2, true);

        self.output
            .push_str("  (func $print_float (param $value f64)\n");
        self.output.push_str("    (local $num i32)\n");
        self.output.push_str("    (local $frac i32)\n");
        self.output.push_str("    (local $digit i32)\n");
        self.output.push_str("    (local $buffer_start i32)\n");
        self.output.push_str("    (local $buffer_end i32)\n");
        self.output.push_str("    (local $is_negative i32)\n");
        self.output.push_str("    (local $len i32)\n");
        self.output.push_str("    (local $abs_value f64)\n");
        self.output.push_str("    f64.const 0\n");
        self.output.push_str("    local.get $value\n");
        self.output.push_str("    f64.gt\n");
        self.output.push_str("    local.set $is_negative\n");
        self.output.push_str("    local.get $is_negative\n");
        self.output.push_str("    (if (result f64)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        local.get $value\n");
        self.output.push_str("        f64.neg\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        local.get $value\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.set $abs_value\n");
        self.output.push_str("    local.get $abs_value\n");
        self.output.push_str("    i32.trunc_f64_s\n");
        self.output.push_str("    local.set $num\n");
        self.output.push_str("    local.get $abs_value\n");
        self.output.push_str("    local.get $num\n");
        self.output.push_str("    f64.convert_i32_s\n");
        self.output.push_str("    f64.sub\n");
        self.output.push_str("    f64.const 100\n");
        self.output.push_str("    f64.mul\n");
        self.output.push_str("    i32.trunc_f64_s\n");
        self.output.push_str("    local.set $frac\n");
        self.output.push_str("    i32.const 700\n");
        self.output.push_str("    local.set $buffer_end\n");
        self.output.push_str("    local.get $buffer_end\n");
        self.output.push_str("    local.set $buffer_start\n");

        for _ in 0..2 {
            self.output.push_str("    local.get $frac\n");
            self.output.push_str("    i32.const 10\n");
            self.output.push_str("    i32.rem_u\n");
            self.output.push_str("    local.set $digit\n");
            self.output.push_str("    local.get $buffer_start\n");
            self.output.push_str("    i32.const 1\n");
            self.output.push_str("    i32.sub\n");
            self.output.push_str("    local.set $buffer_start\n");
            self.output.push_str("    local.get $buffer_start\n");
            self.output.push_str("    local.get $digit\n");
            self.output.push_str("    i32.const 48\n");
            self.output.push_str("    i32.add\n");
            self.output.push_str("    i32.store8\n");
            self.output.push_str("    local.get $frac\n");
            self.output.push_str("    i32.const 10\n");
            self.output.push_str("    i32.div_u\n");
            self.output.push_str("    local.set $frac\n");
        }

        self.output.push_str("    local.get $buffer_start\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.sub\n");
        self.output.push_str("    local.set $buffer_start\n");
        self.output.push_str("    local.get $buffer_start\n");
        self.output.push_str("    i32.const 46\n");
        self.output.push_str("    i32.store8\n");
        self.output.push_str("    local.get $num\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        local.get $buffer_start\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.sub\n");
        self.output.push_str("        local.set $buffer_start\n");
        self.output.push_str("        local.get $buffer_start\n");
        self.output.push_str("        i32.const 48\n");
        self.output.push_str("        i32.store8\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output
            .push_str("        (block $print_float_digits_done\n");
        self.output
            .push_str("          (loop $print_float_digits\n");
        self.output.push_str("            local.get $num\n");
        self.output.push_str("            i32.eqz\n");
        self.output
            .push_str("            br_if $print_float_digits_done\n");
        self.output.push_str("            local.get $num\n");
        self.output.push_str("            i32.const 10\n");
        self.output.push_str("            i32.rem_u\n");
        self.output.push_str("            local.set $digit\n");
        self.output
            .push_str("            local.get $buffer_start\n");
        self.output.push_str("            i32.const 1\n");
        self.output.push_str("            i32.sub\n");
        self.output
            .push_str("            local.set $buffer_start\n");
        self.output
            .push_str("            local.get $buffer_start\n");
        self.output.push_str("            local.get $digit\n");
        self.output.push_str("            i32.const 48\n");
        self.output.push_str("            i32.add\n");
        self.output.push_str("            i32.store8\n");
        self.output.push_str("            local.get $num\n");
        self.output.push_str("            i32.const 10\n");
        self.output.push_str("            i32.div_u\n");
        self.output.push_str("            local.set $num\n");
        self.output.push_str("            br $print_float_digits\n");
        self.output.push_str("          )\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $is_negative\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        local.get $buffer_start\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.sub\n");
        self.output.push_str("        local.set $buffer_start\n");
        self.output.push_str("        local.get $buffer_start\n");
        self.output.push_str("        i32.const 45\n");
        self.output.push_str("        i32.store8\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $buffer_end\n");
        self.output.push_str("    local.get $buffer_start\n");
        self.output.push_str("    i32.sub\n");
        self.output.push_str("    local.set $len\n");
        self.output.push_str("    i32.const 200\n");
        self.output.push_str("    local.get $buffer_start\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    i32.const 204\n");
        self.output.push_str("    local.get $len\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.const 200\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.const 300\n");
        self.output.push_str("    call $fd_write\n");
        self.output.push_str("    drop\n");
        self.output.push_str("  )\n");

        for (name, param_ty) in [
            ("print_int", Type::Named("Int32".to_string())),
            ("print_float", Type::Named("Float64".to_string())),
            ("eprint", Type::Named("String".to_string())),
            ("eprintln", Type::Named("String".to_string())),
            ("exit", Type::Named("Int32".to_string())),
        ] {
            let wasm_param = self.convert_type(&param_ty)?;
            self.functions.insert(
                name.to_string(),
                FunctionSig {
                    _params: vec![wasm_param],
                    result: None,
                },
            );
            self.function_source_sigs.insert(
                name.to_string(),
                FunctionSourceSig {
                    type_params: vec![],
                    params: vec![param_ty],
                    result: Some(Type::Named("Unit".to_string())),
                },
            );
        }

        self.output.push_str(
            r#"  (func $exit (param $code i32)
    local.get $code
    call $proc_exit
    unreachable
  )
"#,
        );

        if self.needs_wasi_args {
            self.output.push_str(
                r#"  (func $cli_args (result i32)
    (local $sizes i32)
    (local $argc i32)
    (local $buf_size i32)
    (local $argv i32)
    (local $buf i32)
    (local $list i32)
    (local $i i32)
    (local $cstr i32)
    (local $slen i32)
    (local $str_ptr i32)
    i32.const 8
    call $allocate
    local.set $sizes
    local.get $sizes
    local.get $sizes
    i32.const 4
    i32.add
    call $args_sizes_get
    i32.const 0
    i32.ne
    (if
      (then
        call $__restrict_empty_list
        return
      )
    )
    local.get $sizes
    i32.load
    local.set $argc
    local.get $sizes
    i32.const 4
    i32.add
    i32.load
    local.set $buf_size
    local.get $argc
    i32.const 0
    i32.le_s
    (if
      (then
        call $__restrict_empty_list
        return
      )
    )
    local.get $argc
    i32.const 4
    i32.mul
    call $allocate
    local.set $argv
    local.get $buf_size
    i32.const 1
    i32.lt_s
    (if (result i32)
      (then i32.const 1)
      (else local.get $buf_size)
    )
    call $allocate
    local.set $buf
    local.get $argv
    local.get $buf
    call $args_get
    i32.const 0
    i32.ne
    (if
      (then
        call $__restrict_empty_list
        return
      )
    )
    local.get $argc
    i32.const 4
    i32.mul
    i32.const 8
    i32.add
    call $allocate
    local.set $list
    local.get $list
    local.get $argc
    i32.store
    local.get $list
    i32.const 4
    i32.add
    local.get $argc
    i32.store
    i32.const 0
    local.set $i
    (block $cli_args_done
      (loop $cli_args_loop
        local.get $i
        local.get $argc
        i32.ge_s
        br_if $cli_args_done
        local.get $argv
        local.get $i
        i32.const 4
        i32.mul
        i32.add
        i32.load
        local.set $cstr
        i32.const 0
        local.set $slen
        (block $cli_strlen_done
          (loop $cli_strlen_loop
            local.get $cstr
            local.get $slen
            i32.add
            i32.load8_u
            i32.eqz
            br_if $cli_strlen_done
            local.get $slen
            i32.const 1
            i32.add
            local.set $slen
            br $cli_strlen_loop
          )
        )
        local.get $slen
        i32.const 4
        i32.add
        call $allocate
        local.set $str_ptr
        local.get $str_ptr
        local.get $slen
        i32.store
        local.get $slen
        i32.const 0
        i32.gt_s
        (if
          (then
            local.get $str_ptr
            i32.const 4
            i32.add
            local.get $cstr
            local.get $slen
            memory.copy
          )
        )
        local.get $list
        i32.const 8
        i32.add
        local.get $i
        i32.const 4
        i32.mul
        i32.add
        local.get $str_ptr
        i32.store
        local.get $i
        i32.const 1
        i32.add
        local.set $i
        br $cli_args_loop
      )
    )
    local.get $list
  )
"#,
            );
            self.register_builtin_sig(
                "cli_args",
                vec![],
                Type::Generic("List".to_string(), vec![Type::Named("String".to_string())]),
            )?;
        }

        if self.needs_wasi_environ {
            self.output.push_str(
                r#"  (func $env_get (param $key i32) (result i32)
    (local $sizes i32)
    (local $count i32)
    (local $buf_size i32)
    (local $envp i32)
    (local $buf i32)
    (local $key_len i32)
    (local $i i32)
    (local $entry i32)
    (local $j i32)
    (local $matched i32)
    (local $eb i32)
    (local $val_ptr i32)
    (local $val_len i32)
    (local $val_str i32)
    i32.const 8
    call $allocate
    local.set $sizes
    local.get $sizes
    local.get $sizes
    i32.const 4
    i32.add
    call $environ_sizes_get
    i32.const 0
    i32.ne
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $sizes
    i32.load
    local.set $count
    local.get $sizes
    i32.const 4
    i32.add
    i32.load
    local.set $buf_size
    local.get $count
    i32.const 0
    i32.le_s
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $count
    i32.const 4
    i32.mul
    call $allocate
    local.set $envp
    local.get $buf_size
    i32.const 1
    i32.lt_s
    (if (result i32)
      (then i32.const 1)
      (else local.get $buf_size)
    )
    call $allocate
    local.set $buf
    local.get $envp
    local.get $buf
    call $environ_get
    i32.const 0
    i32.ne
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $key
    i32.load
    local.set $key_len
    i32.const 0
    local.set $i
    (block $env_loop_done
      (loop $env_loop
        local.get $i
        local.get $count
        i32.ge_s
        br_if $env_loop_done
        local.get $envp
        local.get $i
        i32.const 4
        i32.mul
        i32.add
        i32.load
        local.set $entry
        i32.const 0
        local.set $j
        i32.const 1
        local.set $matched
        (block $env_cmp_done
          (loop $env_cmp_loop
            local.get $j
            local.get $key_len
            i32.ge_s
            br_if $env_cmp_done
            local.get $entry
            local.get $j
            i32.add
            i32.load8_u
            local.tee $eb
            i32.eqz
            local.get $eb
            local.get $key
            i32.const 4
            i32.add
            local.get $j
            i32.add
            i32.load8_u
            i32.ne
            i32.or
            (if
              (then
                i32.const 0
                local.set $matched
                br $env_cmp_done
              )
            )
            local.get $j
            i32.const 1
            i32.add
            local.set $j
            br $env_cmp_loop
          )
        )
        local.get $matched
        (if
          (then
            local.get $entry
            local.get $key_len
            i32.add
            i32.load8_u
            i32.const 61
            i32.eq
            (if
              (then
                local.get $entry
                local.get $key_len
                i32.add
                i32.const 1
                i32.add
                local.set $val_ptr
                i32.const 0
                local.set $val_len
                (block $env_vlen_done
                  (loop $env_vlen_loop
                    local.get $val_ptr
                    local.get $val_len
                    i32.add
                    i32.load8_u
                    i32.eqz
                    br_if $env_vlen_done
                    local.get $val_len
                    i32.const 1
                    i32.add
                    local.set $val_len
                    br $env_vlen_loop
                  )
                )
                local.get $val_len
                i32.const 4
                i32.add
                call $allocate
                local.set $val_str
                local.get $val_str
                local.get $val_len
                i32.store
                local.get $val_len
                i32.const 0
                i32.gt_s
                (if
                  (then
                    local.get $val_str
                    i32.const 4
                    i32.add
                    local.get $val_ptr
                    local.get $val_len
                    memory.copy
                  )
                )
                local.get $val_str
                call $__restrict_make_some_i32
                return
              )
            )
          )
        )
        local.get $i
        i32.const 1
        i32.add
        local.set $i
        br $env_loop
      )
    )
    call $__restrict_make_none
  )
"#,
            );
            self.register_builtin_sig(
                "env_get",
                vec![Type::Named("String".to_string())],
                Type::Generic(
                    "Option".to_string(),
                    vec![Type::Named("String".to_string())],
                ),
            )?;
        }

        if self.needs_wasi_stdin {
            self.output.push_str(
                r#"  (func $stdin_read_all (result i32)
    (local $iov i32)
    (local $nread_ptr i32)
    (local $cap i32)
    (local $total i32)
    (local $buf i32)
    (local $new_cap i32)
    (local $new_buf i32)
    (local $n i32)
    (local $out i32)
    i32.const 8
    call $allocate
    local.set $iov
    i32.const 4
    call $allocate
    local.set $nread_ptr
    i32.const 128
    local.set $cap
    i32.const 0
    local.set $total
    local.get $cap
    call $allocate
    local.set $buf
    (block $stdin_done
      (loop $stdin_loop
        local.get $total
        local.get $cap
        i32.ge_s
        (if
          (then
            local.get $cap
            i32.const 2
            i32.mul
            local.set $new_cap
            local.get $new_cap
            call $allocate
            local.set $new_buf
            local.get $total
            i32.const 0
            i32.gt_s
            (if
              (then
                local.get $new_buf
                local.get $buf
                local.get $total
                memory.copy
              )
            )
            local.get $new_buf
            local.set $buf
            local.get $new_cap
            local.set $cap
          )
        )
        local.get $iov
        local.get $buf
        local.get $total
        i32.add
        i32.store
        local.get $iov
        i32.const 4
        i32.add
        local.get $cap
        local.get $total
        i32.sub
        i32.store
        i32.const 0
        local.get $iov
        i32.const 1
        local.get $nread_ptr
        call $fd_read
        i32.const 0
        i32.ne
        br_if $stdin_done
        local.get $nread_ptr
        i32.load
        local.tee $n
        i32.eqz
        br_if $stdin_done
        local.get $total
        local.get $n
        i32.add
        local.set $total
        br $stdin_loop
      )
    )
    local.get $total
    i32.const 4
    i32.add
    call $allocate
    local.set $out
    local.get $out
    local.get $total
    i32.store
    local.get $total
    i32.const 0
    i32.gt_s
    (if
      (then
        local.get $out
        i32.const 4
        i32.add
        local.get $buf
        local.get $total
        memory.copy
      )
    )
    local.get $out
  )
"#,
            );
            self.register_builtin_sig("stdin_read_all", vec![], Type::Named("String".to_string()))?;
        }

        Ok(())
    }

    fn emit_string_write_function(&mut self, name: &str, fd: i32, newline: bool) {
        self.output
            .push_str(&format!("  (func ${} (param $str i32)\n", name));
        self.output.push_str("    (local $len i32)\n");
        self.output.push_str("    local.get $str\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $len\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.get $str\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    local.get $len\n");
        self.output.push_str("    i32.store\n");

        if newline {
            self.output.push_str("    i32.const 16\n");
            self.output.push_str("    i32.const 10\n");
            self.output.push_str("    i32.store8\n");
            self.output.push_str("    i32.const 8\n");
            self.output.push_str("    i32.const 16\n");
            self.output.push_str("    i32.store\n");
            self.output.push_str("    i32.const 12\n");
            self.output.push_str("    i32.const 1\n");
            self.output.push_str("    i32.store\n");
        }

        self.output.push_str(&format!("    i32.const {}\n", fd));
        self.output.push_str("    i32.const 0\n");
        self.output
            .push_str(&format!("    i32.const {}\n", if newline { 2 } else { 1 }));
        self.output.push_str("    i32.const 20\n");
        self.output.push_str("    call $fd_write\n");
        self.output.push_str("    drop\n");
        self.output.push_str("  )\n");
    }

    fn generate_display_functions(&mut self) -> Result<(), CodeGenError> {
        let true_offset = *self.string_offsets.get("true").ok_or_else(|| {
            CodeGenError::InvalidCheckedIr("missing Display runtime string 'true'".to_string())
        })?;
        let false_offset = *self.string_offsets.get("false").ok_or_else(|| {
            CodeGenError::InvalidCheckedIr("missing Display runtime string 'false'".to_string())
        })?;
        let unit_offset = *self.string_offsets.get("()").ok_or_else(|| {
            CodeGenError::InvalidCheckedIr("missing Display runtime string '()'".to_string())
        })?;
        let nan_offset = *self.string_offsets.get("NaN").ok_or_else(|| {
            CodeGenError::InvalidCheckedIr("missing Display runtime string 'NaN'".to_string())
        })?;
        let infinity_offset = *self.string_offsets.get("Infinity").ok_or_else(|| {
            CodeGenError::InvalidCheckedIr("missing Display runtime string 'Infinity'".to_string())
        })?;
        let negative_infinity_offset = *self.string_offsets.get("-Infinity").ok_or_else(|| {
            CodeGenError::InvalidCheckedIr("missing Display runtime string '-Infinity'".to_string())
        })?;
        let string_display_name = Self::form_method_function_name("Display", "String", "display");
        let int32_display_name = Self::form_method_function_name("Display", "Int32", "display");
        let int64_display_name = Self::form_method_function_name("Display", "Int64", "display");
        let boolean_display_name = Self::form_method_function_name("Display", "Boolean", "display");
        let unit_display_name = Self::form_method_function_name("Display", "Unit", "display");
        let char_display_name = Self::form_method_function_name("Display", "Char", "display");
        let float64_display_name = Self::form_method_function_name("Display", "Float64", "display");

        self.output
            .push_str("\n  ;; Display form runtime helpers\n");
        self.output.push_str(&format!(
            "  (func ${string_display_name} (param $value i32) (result i32)\n    local.get $value\n  )\n",
        ));

        self.output.push_str(&format!(
            r#"  (func ${int32_display_name} (param $value i32) (result i32)
    (local $out i32)
    (local $num i32)
    (local $remaining i32)
    (local $digits i32)
    (local $len i32)
    (local $index i32)
    (local $negative i32)
    i32.const 16
    call $allocate
    local.set $out
    local.get $value
    i32.const 0
    i32.lt_s
    local.set $negative
    local.get $negative
    (if (result i32)
      (then
        i32.const 0
        local.get $value
        i32.sub
      )
      (else
        local.get $value
      )
    )
    local.set $num
    local.get $num
    i32.eqz
    (if
      (then
        i32.const 1
        local.set $digits
      )
      (else
        local.get $num
        local.set $remaining
        (block $display_i32_count_done
          (loop $display_i32_count
            local.get $digits
            i32.const 1
            i32.add
            local.set $digits
            local.get $remaining
            i32.const 10
            i32.div_u
            local.tee $remaining
            br_if $display_i32_count
          )
        )
      )
    )
    local.get $digits
    local.get $negative
    i32.add
    local.set $len
    local.get $out
    local.get $len
    i32.store
    local.get $negative
    (if
      (then
        local.get $out
        i32.const 4
        i32.add
        i32.const 45
        i32.store8
      )
    )
    local.get $len
    i32.const 1
    i32.sub
    local.set $index
    local.get $num
    i32.eqz
    (if
      (then
        local.get $out
        i32.const 4
        i32.add
        local.get $index
        i32.add
        i32.const 48
        i32.store8
      )
      (else
        (block $display_i32_digits_done
          (loop $display_i32_digits
            local.get $out
            i32.const 4
            i32.add
            local.get $index
            i32.add
            local.get $num
            i32.const 10
            i32.rem_u
            i32.const 48
            i32.add
            i32.store8
            local.get $num
            i32.const 10
            i32.div_u
            local.tee $num
            i32.eqz
            br_if $display_i32_digits_done
            local.get $index
            i32.const 1
            i32.sub
            local.set $index
            br $display_i32_digits
          )
        )
      )
    )
    local.get $out
  )
"#
        ));

        self.output.push_str(&format!(
            r#"  (func ${int64_display_name} (param $value i64) (result i32)
    (local $out i32)
    (local $num i64)
    (local $remaining i64)
    (local $digits i32)
    (local $len i32)
    (local $index i32)
    (local $negative i32)
    i32.const 32
    call $allocate
    local.set $out
    local.get $value
    i64.const 0
    i64.lt_s
    local.set $negative
    local.get $negative
    (if (result i64)
      (then
        i64.const 0
        local.get $value
        i64.sub
      )
      (else
        local.get $value
      )
    )
    local.set $num
    local.get $num
    i64.eqz
    (if
      (then
        i32.const 1
        local.set $digits
      )
      (else
        local.get $num
        local.set $remaining
        (block $display_i64_count_done
          (loop $display_i64_count
            local.get $digits
            i32.const 1
            i32.add
            local.set $digits
            local.get $remaining
            i64.const 10
            i64.div_u
            local.tee $remaining
            i64.eqz
            i32.eqz
            br_if $display_i64_count
          )
        )
      )
    )
    local.get $digits
    local.get $negative
    i32.add
    local.set $len
    local.get $out
    local.get $len
    i32.store
    local.get $negative
    (if
      (then
        local.get $out
        i32.const 4
        i32.add
        i32.const 45
        i32.store8
      )
    )
    local.get $len
    i32.const 1
    i32.sub
    local.set $index
    local.get $num
    i64.eqz
    (if
      (then
        local.get $out
        i32.const 4
        i32.add
        local.get $index
        i32.add
        i32.const 48
        i32.store8
      )
      (else
        (block $display_i64_digits_done
          (loop $display_i64_digits
            local.get $out
            i32.const 4
            i32.add
            local.get $index
            i32.add
            local.get $num
            i64.const 10
            i64.rem_u
            i32.wrap_i64
            i32.const 48
            i32.add
            i32.store8
            local.get $num
            i64.const 10
            i64.div_u
            local.tee $num
            i64.eqz
            br_if $display_i64_digits_done
            local.get $index
            i32.const 1
            i32.sub
            local.set $index
            br $display_i64_digits
          )
        )
      )
    )
    local.get $out
  )
"#
        ));

        self.output.push_str(&format!(
            r#"  (func ${boolean_display_name} (param $value i32) (result i32)
    local.get $value
    (if (result i32)
      (then i32.const {true_offset})
      (else i32.const {false_offset})
    )
  )
  (func ${unit_display_name} (param $value i32) (result i32)
    i32.const {unit_offset}
  )
"#
        ));

        self.output.push_str(&format!(
            r#"  (func ${char_display_name} (param $value i32) (result i32)
    (local $out i32)
    i32.const 8
    call $allocate
    local.set $out
    local.get $value
    i32.const 127
    i32.le_u
    (if
      (then
        local.get $out
        i32.const 1
        i32.store
        local.get $out
        i32.const 4
        i32.add
        local.get $value
        i32.store8
      )
      (else
        local.get $value
        i32.const 2047
        i32.le_u
        (if
          (then
            local.get $out
            i32.const 2
            i32.store
            local.get $out
            i32.const 4
            i32.add
            local.get $value
            i32.const 6
            i32.shr_u
            i32.const 192
            i32.or
            i32.store8
            local.get $out
            i32.const 5
            i32.add
            local.get $value
            i32.const 63
            i32.and
            i32.const 128
            i32.or
            i32.store8
          )
          (else
            local.get $value
            i32.const 65535
            i32.le_u
            (if
              (then
                local.get $out
                i32.const 3
                i32.store
                local.get $out
                i32.const 4
                i32.add
                local.get $value
                i32.const 12
                i32.shr_u
                i32.const 224
                i32.or
                i32.store8
                local.get $out
                i32.const 5
                i32.add
                local.get $value
                i32.const 6
                i32.shr_u
                i32.const 63
                i32.and
                i32.const 128
                i32.or
                i32.store8
                local.get $out
                i32.const 6
                i32.add
                local.get $value
                i32.const 63
                i32.and
                i32.const 128
                i32.or
                i32.store8
              )
              (else
                local.get $out
                i32.const 4
                i32.store
                local.get $out
                i32.const 4
                i32.add
                local.get $value
                i32.const 18
                i32.shr_u
                i32.const 240
                i32.or
                i32.store8
                local.get $out
                i32.const 5
                i32.add
                local.get $value
                i32.const 12
                i32.shr_u
                i32.const 63
                i32.and
                i32.const 128
                i32.or
                i32.store8
                local.get $out
                i32.const 6
                i32.add
                local.get $value
                i32.const 6
                i32.shr_u
                i32.const 63
                i32.and
                i32.const 128
                i32.or
                i32.store8
                local.get $out
                i32.const 7
                i32.add
                local.get $value
                i32.const 63
                i32.and
                i32.const 128
                i32.or
                i32.store8
              )
            )
          )
        )
      )
    )
    local.get $out
  )
"#
        ));

        self.output.push_str(&format!(
            r#"  (func ${float64_display_name} (param $value f64) (result i32)
    (local $negative i32)
    (local $absolute f64)
    (local $whole i64)
    (local $fraction i32)
    (local $whole_string i32)
    (local $whole_len i32)
    (local $len i32)
    (local $out i32)
    (local $cursor i32)
    local.get $value
    local.get $value
    f64.ne
    (if
      (then
        i32.const {nan_offset}
        return
      )
    )
    local.get $value
    f64.const inf
    f64.eq
    (if
      (then
        i32.const {infinity_offset}
        return
      )
    )
    local.get $value
    f64.const -inf
    f64.eq
    (if
      (then
        i32.const {negative_infinity_offset}
        return
      )
    )
    f64.const 0
    local.get $value
    f64.gt
    local.set $negative
    local.get $negative
    (if (result f64)
      (then
        local.get $value
        f64.neg
      )
      (else
        local.get $value
      )
    )
    local.set $absolute
    local.get $absolute
    f64.const 9223372036854774784
    f64.ge
    (if
      (then
        local.get $negative
        (if (result i32)
          (then i32.const {negative_infinity_offset})
          (else i32.const {infinity_offset})
        )
        return
      )
    )
    local.get $absolute
    i64.trunc_f64_s
    local.set $whole
    local.get $absolute
    local.get $whole
    f64.convert_i64_s
    f64.sub
    f64.const 100
    f64.mul
    i32.trunc_f64_s
    local.set $fraction
    local.get $whole
    call ${int64_display_name}
    local.set $whole_string
    local.get $whole_string
    i32.load
    local.set $whole_len
    local.get $whole_len
    i32.const 3
    i32.add
    local.get $negative
    i32.add
    local.set $len
    local.get $len
    i32.const 4
    i32.add
    call $allocate
    local.set $out
    local.get $out
    local.get $len
    i32.store
    local.get $out
    i32.const 4
    i32.add
    local.set $cursor
    local.get $negative
    (if
      (then
        local.get $cursor
        i32.const 45
        i32.store8
        local.get $cursor
        i32.const 1
        i32.add
        local.set $cursor
      )
    )
    local.get $cursor
    local.get $whole_string
    i32.const 4
    i32.add
    local.get $whole_len
    memory.copy
    local.get $cursor
    local.get $whole_len
    i32.add
    local.set $cursor
    local.get $cursor
    i32.const 46
    i32.store8
    local.get $cursor
    i32.const 1
    i32.add
    local.get $fraction
    i32.const 10
    i32.div_u
    i32.const 48
    i32.add
    i32.store8
    local.get $cursor
    i32.const 2
    i32.add
    local.get $fraction
    i32.const 10
    i32.rem_u
    i32.const 48
    i32.add
    i32.store8
    local.get $out
  )
"#
        ));

        Ok(())
    }

    fn generate_std_math_functions(&mut self) -> Result<(), CodeGenError> {
        self.output.push_str("\n  ;; Math operation functions\n");

        self.output
            .push_str("  (func $abs (param $x i32) (result i32)\n");
        self.output.push_str("    local.get $x\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    i32.lt_s\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("        local.get $x\n");
        self.output.push_str("        i32.sub\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        local.get $x\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $max (param $a i32) (param $b i32) (result i32)\n");
        self.output.push_str("    local.get $a\n");
        self.output.push_str("    local.get $b\n");
        self.output.push_str("    i32.gt_s\n");
        self.output.push_str("    (if (result i32)\n");
        self.output
            .push_str("      (then local.get $a)\n      (else local.get $b)\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $min (param $a i32) (param $b i32) (result i32)\n");
        self.output.push_str("    local.get $a\n");
        self.output.push_str("    local.get $b\n");
        self.output.push_str("    i32.lt_s\n");
        self.output.push_str("    (if (result i32)\n");
        self.output
            .push_str("      (then local.get $a)\n      (else local.get $b)\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $pow (param $base i32) (param $exp i32) (result i32)\n");
        self.output.push_str("    (local $result i32)\n");
        self.output.push_str("    (local $i i32)\n");
        self.output.push_str("    local.get $exp\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    i32.lt_s\n");
        self.output.push_str("    (if (then unreachable))\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    local.set $result\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $i\n");
        self.output.push_str("    (block $pow_done\n");
        self.output.push_str("      (loop $pow_loop\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        local.get $exp\n");
        self.output.push_str("        i32.ge_s\n");
        self.output.push_str("        br_if $pow_done\n");
        self.output.push_str("        local.get $result\n");
        self.output.push_str("        local.get $base\n");
        self.output.push_str("        i32.mul\n");
        self.output.push_str("        local.set $result\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.set $i\n");
        self.output.push_str("        br $pow_loop\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $result\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $factorial (param $n i32) (result i32)\n");
        self.output.push_str("    (local $result i32)\n");
        self.output.push_str("    (local $i i32)\n");
        self.output.push_str("    local.get $n\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    i32.lt_s\n");
        self.output.push_str("    (if (then unreachable))\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    local.set $result\n");
        self.output.push_str("    i32.const 2\n");
        self.output.push_str("    local.set $i\n");
        self.output.push_str("    (block $factorial_done\n");
        self.output.push_str("      (loop $factorial_loop\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        local.get $n\n");
        self.output.push_str("        i32.gt_s\n");
        self.output.push_str("        br_if $factorial_done\n");
        self.output.push_str("        local.get $result\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.mul\n");
        self.output.push_str("        local.set $result\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.set $i\n");
        self.output.push_str("        br $factorial_loop\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $result\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $abs_f (param $x f64) (result f64)\n");
        self.output.push_str("    local.get $x\n");
        self.output.push_str("    f64.abs\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $max_f (param $a f64) (param $b f64) (result f64)\n");
        self.output.push_str("    local.get $a\n");
        self.output.push_str("    local.get $b\n");
        self.output.push_str("    f64.max\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $min_f (param $a f64) (param $b f64) (result f64)\n");
        self.output.push_str("    local.get $a\n");
        self.output.push_str("    local.get $b\n");
        self.output.push_str("    f64.min\n");
        self.output.push_str("  )\n");

        for (name, op) in [
            ("sqrt", "f64.sqrt"),
            ("floor", "f64.floor"),
            ("ceil", "f64.ceil"),
            ("round", "f64.nearest"),
            ("trunc", "f64.trunc"),
        ] {
            self.output.push_str(&format!(
                "  (func ${name} (param $x f64) (result f64)\n    local.get $x\n    {op}\n  )\n"
            ));
        }

        for (name, params, result) in [
            (
                "abs",
                vec![Type::Named("Int32".to_string())],
                Type::Named("Int32".to_string()),
            ),
            (
                "max",
                vec![
                    Type::Named("Int32".to_string()),
                    Type::Named("Int32".to_string()),
                ],
                Type::Named("Int32".to_string()),
            ),
            (
                "min",
                vec![
                    Type::Named("Int32".to_string()),
                    Type::Named("Int32".to_string()),
                ],
                Type::Named("Int32".to_string()),
            ),
            (
                "pow",
                vec![
                    Type::Named("Int32".to_string()),
                    Type::Named("Int32".to_string()),
                ],
                Type::Named("Int32".to_string()),
            ),
            (
                "factorial",
                vec![Type::Named("Int32".to_string())],
                Type::Named("Int32".to_string()),
            ),
            (
                "abs_f",
                vec![Type::Named("Float64".to_string())],
                Type::Named("Float64".to_string()),
            ),
            (
                "max_f",
                vec![
                    Type::Named("Float64".to_string()),
                    Type::Named("Float64".to_string()),
                ],
                Type::Named("Float64".to_string()),
            ),
            (
                "min_f",
                vec![
                    Type::Named("Float64".to_string()),
                    Type::Named("Float64".to_string()),
                ],
                Type::Named("Float64".to_string()),
            ),
            (
                "sqrt",
                vec![Type::Named("Float64".to_string())],
                Type::Named("Float64".to_string()),
            ),
            (
                "floor",
                vec![Type::Named("Float64".to_string())],
                Type::Named("Float64".to_string()),
            ),
            (
                "ceil",
                vec![Type::Named("Float64".to_string())],
                Type::Named("Float64".to_string()),
            ),
            (
                "round",
                vec![Type::Named("Float64".to_string())],
                Type::Named("Float64".to_string()),
            ),
            (
                "trunc",
                vec![Type::Named("Float64".to_string())],
                Type::Named("Float64".to_string()),
            ),
        ] {
            let wasm_params = params
                .iter()
                .map(|param| self.convert_type(param))
                .collect::<Result<Vec<_>, _>>()?;
            let wasm_result = self.convert_type(&result)?;
            self.functions.insert(
                name.to_string(),
                FunctionSig {
                    _params: wasm_params,
                    result: Some(wasm_result),
                },
            );
            self.function_source_sigs.insert(
                name.to_string(),
                FunctionSourceSig {
                    type_params: vec![],
                    params,
                    result: Some(result),
                },
            );
        }

        Ok(())
    }

    fn generate_std_prelude_functions(&mut self) -> Result<(), CodeGenError> {
        self.output.push_str("\n  ;; Prelude operation functions\n");
        self.output
            .push_str("  (func $not (param $value i32) (result i32)\n");
        self.output.push_str("    local.get $value\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $and (param $a i32) (param $b i32) (result i32)\n");
        self.output.push_str("    local.get $a\n");
        self.output.push_str("    local.get $b\n");
        self.output.push_str("    i32.and\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $or (param $a i32) (param $b i32) (result i32)\n");
        self.output.push_str("    local.get $a\n");
        self.output.push_str("    local.get $b\n");
        self.output.push_str("    i32.or\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $assert (param $condition i32) (param $message i32)\n");
        self.output.push_str("    local.get $condition\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        if self.target_profile == WasmTargetProfile::WasiP1 {
            self.output.push_str("        local.get $message\n");
            self.output.push_str("        call $eprintln\n");
        }
        self.output.push_str("        unreachable\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.output
            .push_str("  (func $panic (param $message i32)\n");
        if self.target_profile == WasmTargetProfile::WasiP1 {
            self.output.push_str("    local.get $message\n");
            self.output.push_str("    call $eprintln\n");
        }
        self.output.push_str("    unreachable\n");
        self.output.push_str("  )\n");

        for (name, params, result) in [
            (
                "not",
                vec![Type::Named("Boolean".to_string())],
                Some(Type::Named("Boolean".to_string())),
            ),
            (
                "and",
                vec![
                    Type::Named("Boolean".to_string()),
                    Type::Named("Boolean".to_string()),
                ],
                Some(Type::Named("Boolean".to_string())),
            ),
            (
                "or",
                vec![
                    Type::Named("Boolean".to_string()),
                    Type::Named("Boolean".to_string()),
                ],
                Some(Type::Named("Boolean".to_string())),
            ),
            (
                "assert",
                vec![
                    Type::Named("Boolean".to_string()),
                    Type::Named("String".to_string()),
                ],
                None,
            ),
            ("panic", vec![Type::Named("String".to_string())], None),
        ] {
            let wasm_params = params
                .iter()
                .map(|param| self.convert_type(param))
                .collect::<Result<Vec<_>, _>>()?;
            let wasm_result = result
                .as_ref()
                .map(|ty| self.convert_type(ty))
                .transpose()?;
            self.functions.insert(
                name.to_string(),
                FunctionSig {
                    _params: wasm_params,
                    result: wasm_result,
                },
            );
            self.function_source_sigs.insert(
                name.to_string(),
                FunctionSourceSig {
                    type_params: vec![],
                    params,
                    result: result.or_else(|| Some(Type::Named("Unit".to_string()))),
                },
            );
        }

        Ok(())
    }

    fn generate_std_option_functions(&mut self) {
        self.output.push_str("\n  ;; Option operation functions\n");
        self.output
            .push_str("  (func $option_is_some (param $option i32) (result i32)\n");
        self.output.push_str("    local.get $option\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.eq\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "option_is_some".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "option_is_some".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![Type::Generic(
                    "Option".to_string(),
                    vec![Type::Named("T".to_string())],
                )],
                result: Some(Type::Named("Boolean".to_string())),
            },
        );

        self.output
            .push_str("  (func $option_is_none (param $option i32) (result i32)\n");
        self.output.push_str("    local.get $option\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    i32.eq\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "option_is_none".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "option_is_none".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![Type::Generic(
                    "Option".to_string(),
                    vec![Type::Named("T".to_string())],
                )],
                result: Some(Type::Named("Boolean".to_string())),
            },
        );

        self.output.push_str(
            "  (func $option_unwrap_or (param $option i32) (param $default i32) (result i32)\n",
        );
        self.output.push_str("    local.get $option\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.eq\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        i32.load\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        local.get $default\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "option_unwrap_or".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "option_unwrap_or".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![
                    Type::Generic("Option".to_string(), vec![Type::Named("T".to_string())]),
                    Type::Named("T".to_string()),
                ],
                result: Some(Type::Named("T".to_string())),
            },
        );

        self.output.push_str(
            "  (func $option_unwrap_or_f64 (param $option i32) (param $default f64) (result f64)\n",
        );
        self.output.push_str("    local.get $option\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.eq\n");
        self.output.push_str("    (if (result f64)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        f64.load\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        local.get $default\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "option_unwrap_or_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::F64],
                result: Some(WasmType::F64),
            },
        );
        self.function_source_sigs.insert(
            "option_unwrap_or_f64".to_string(),
            FunctionSourceSig {
                type_params: vec![],
                params: vec![
                    Type::Generic(
                        "Option".to_string(),
                        vec![Type::Named("Float64".to_string())],
                    ),
                    Type::Named("Float64".to_string()),
                ],
                result: Some(Type::Named("Float64".to_string())),
            },
        );

        self.output.push_str(
            "  (func $option_unwrap_or_i64 (param $option i32) (param $default i64) (result i64)\n",
        );
        self.output.push_str("    local.get $option\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.eq\n");
        self.output.push_str("    (if (result i64)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        i64.load\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        local.get $default\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "option_unwrap_or_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I64],
                result: Some(WasmType::I64),
            },
        );
        self.function_source_sigs.insert(
            "option_unwrap_or_i64".to_string(),
            FunctionSourceSig {
                type_params: vec![],
                params: vec![
                    Type::Generic("Option".to_string(), vec![Type::Named("Int64".to_string())]),
                    Type::Named("Int64".to_string()),
                ],
                result: Some(Type::Named("Int64".to_string())),
            },
        );

        self.output.push_str(
            r#"  (func $__restrict_make_none (result i32)
    (local $opt i32)
    i32.const 4
    call $allocate
    local.tee $opt
    i32.const 0
    i32.store
    local.get $opt
  )
  (func $__restrict_make_some_i32 (param $val i32) (result i32)
    (local $opt i32)
    i32.const 8
    call $allocate
    local.tee $opt
    i32.const 1
    i32.store
    local.get $opt
    i32.const 4
    i32.add
    local.get $val
    i32.store
    local.get $opt
  )
  (func $__restrict_make_some_i64 (param $val i64) (result i32)
    (local $opt i32)
    i32.const 12
    call $allocate
    local.tee $opt
    i32.const 1
    i32.store
    local.get $opt
    i32.const 4
    i32.add
    local.get $val
    i64.store
    local.get $opt
  )
  (func $__restrict_make_some_f64 (param $val f64) (result i32)
    (local $opt i32)
    i32.const 12
    call $allocate
    local.tee $opt
    i32.const 1
    i32.store
    local.get $opt
    i32.const 4
    i32.add
    local.get $val
    f64.store
    local.get $opt
  )
  (func $__restrict_empty_list (result i32)
    (local $list i32)
    i32.const 8
    call $allocate
    local.tee $list
    i32.const 0
    i32.store
    local.get $list
    i32.const 4
    i32.add
    i32.const 0
    i32.store
    local.get $list
  )
  (func $__restrict_alloc_string_slice (param $src i32) (param $start i32) (param $len i32) (result i32)
    (local $out i32)
    local.get $len
    i32.const 4
    i32.add
    call $allocate
    local.tee $out
    local.get $len
    i32.store
    local.get $len
    i32.const 0
    i32.gt_s
    (if
      (then
        local.get $out
        i32.const 4
        i32.add
        local.get $src
        i32.const 4
        i32.add
        local.get $start
        i32.add
        local.get $len
        memory.copy
      )
    )
    local.get $out
  )
"#,
        );
    }

    fn register_builtin_sig(
        &mut self,
        name: &str,
        params: Vec<Type>,
        result: Type,
    ) -> Result<(), CodeGenError> {
        let wasm_params = params
            .iter()
            .map(|param| self.convert_type(param))
            .collect::<Result<Vec<_>, _>>()?;
        let wasm_result = self.convert_type(&result)?;
        self.functions.insert(
            name.to_string(),
            FunctionSig {
                _params: wasm_params,
                result: Some(wasm_result),
            },
        );
        self.function_source_sigs.insert(
            name.to_string(),
            FunctionSourceSig {
                type_params: vec![],
                params,
                result: Some(result),
            },
        );
        Ok(())
    }

    fn generate_std_string_functions(&mut self) -> Result<(), CodeGenError> {
        self.output.push_str("\n  ;; String runtime functions\n");
        self.output.push_str(
            r#"  (func $__restrict_is_ascii_ws (param $b i32) (result i32)
    local.get $b
    i32.const 32
    i32.eq
    local.get $b
    i32.const 9
    i32.eq
    i32.or
    local.get $b
    i32.const 10
    i32.eq
    i32.or
    local.get $b
    i32.const 13
    i32.eq
    i32.or
  )
  (func $__restrict_string_find_from (param $haystack i32) (param $needle i32) (param $from i32) (result i32)
    (local $hlen i32)
    (local $nlen i32)
    (local $limit i32)
    (local $i i32)
    (local $j i32)
    (local $matched i32)
    local.get $haystack
    i32.load
    local.set $hlen
    local.get $needle
    i32.load
    local.set $nlen
    local.get $from
    i32.const 0
    i32.lt_s
    (if
      (then
        i32.const 0
        local.set $from
      )
    )
    local.get $nlen
    i32.eqz
    (if
      (then
        local.get $from
        local.get $hlen
        i32.le_s
        (if (result i32)
          (then local.get $from)
          (else i32.const -1)
        )
        return
      )
    )
    local.get $hlen
    local.get $nlen
    i32.sub
    local.set $limit
    local.get $from
    local.get $limit
    i32.gt_s
    (if
      (then
        i32.const -1
        return
      )
    )
    local.get $from
    local.set $i
    (block $find_outer_done
      (loop $find_outer
        local.get $i
        local.get $limit
        i32.gt_s
        br_if $find_outer_done
        i32.const 0
        local.set $j
        i32.const 1
        local.set $matched
        (block $find_inner_done
          (loop $find_inner
            local.get $j
            local.get $nlen
            i32.ge_s
            br_if $find_inner_done
            local.get $haystack
            i32.const 4
            i32.add
            local.get $i
            i32.add
            local.get $j
            i32.add
            i32.load8_u
            local.get $needle
            i32.const 4
            i32.add
            local.get $j
            i32.add
            i32.load8_u
            i32.ne
            (if
              (then
                i32.const 0
                local.set $matched
                br $find_inner_done
              )
            )
            local.get $j
            i32.const 1
            i32.add
            local.set $j
            br $find_inner
          )
        )
        local.get $matched
        (if
          (then
            local.get $i
            return
          )
        )
        local.get $i
        i32.const 1
        i32.add
        local.set $i
        br $find_outer
      )
    )
    i32.const -1
  )
  (func $string_length (param $s i32) (result i32)
    local.get $s
    i32.load
  )
  (func $string_byte_length (param $s i32) (result i32)
    local.get $s
    i32.load
  )
  (func $string_byte_at (param $s i32) (param $idx i32) (result i32)
    (local $len i32)
    local.get $s
    i32.load
    local.set $len
    local.get $idx
    i32.const 0
    i32.lt_s
    local.get $idx
    local.get $len
    i32.ge_s
    i32.or
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $s
    i32.const 4
    i32.add
    local.get $idx
    i32.add
    i32.load8_u
    call $__restrict_make_some_i32
  )
  (func $string_slice (param $s i32) (param $start i32) (param $end i32) (result i32)
    (local $len i32)
    local.get $s
    i32.load
    local.set $len
    local.get $start
    i32.const 0
    i32.lt_s
    local.get $end
    local.get $start
    i32.lt_s
    i32.or
    local.get $end
    local.get $len
    i32.gt_s
    i32.or
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $start
    i32.const 0
    i32.gt_s
    local.get $start
    local.get $len
    i32.lt_s
    i32.and
    (if
      (then
        local.get $s
        i32.const 4
        i32.add
        local.get $start
        i32.add
        i32.load8_u
        i32.const 192
        i32.and
        i32.const 128
        i32.eq
        (if
          (then
            call $__restrict_make_none
            return
          )
        )
      )
    )
    local.get $end
    local.get $len
    i32.lt_s
    (if
      (then
        local.get $s
        i32.const 4
        i32.add
        local.get $end
        i32.add
        i32.load8_u
        i32.const 192
        i32.and
        i32.const 128
        i32.eq
        (if
          (then
            call $__restrict_make_none
            return
          )
        )
      )
    )
    local.get $s
    local.get $start
    local.get $end
    local.get $start
    i32.sub
    call $__restrict_alloc_string_slice
    call $__restrict_make_some_i32
  )
  (func $string_index_of (param $haystack i32) (param $needle i32) (result i32)
    (local $idx i32)
    local.get $haystack
    local.get $needle
    i32.const 0
    call $__restrict_string_find_from
    local.tee $idx
    i32.const 0
    i32.lt_s
    (if (result i32)
      (then call $__restrict_make_none)
      (else
        local.get $idx
        call $__restrict_make_some_i32
      )
    )
  )
  (func $string_contains (param $haystack i32) (param $needle i32) (result i32)
    local.get $haystack
    local.get $needle
    i32.const 0
    call $__restrict_string_find_from
    i32.const 0
    i32.ge_s
  )
  (func $string_starts_with (param $s i32) (param $prefix i32) (result i32)
    (local $slen i32)
    (local $plen i32)
    (local $i i32)
    local.get $s
    i32.load
    local.set $slen
    local.get $prefix
    i32.load
    local.set $plen
    local.get $plen
    local.get $slen
    i32.gt_s
    (if
      (then
        i32.const 0
        return
      )
    )
    i32.const 0
    local.set $i
    (block $sw_done
      (loop $sw_loop
        local.get $i
        local.get $plen
        i32.ge_s
        br_if $sw_done
        local.get $s
        i32.const 4
        i32.add
        local.get $i
        i32.add
        i32.load8_u
        local.get $prefix
        i32.const 4
        i32.add
        local.get $i
        i32.add
        i32.load8_u
        i32.ne
        (if
          (then
            i32.const 0
            return
          )
        )
        local.get $i
        i32.const 1
        i32.add
        local.set $i
        br $sw_loop
      )
    )
    i32.const 1
  )
  (func $string_ends_with (param $s i32) (param $suffix i32) (result i32)
    (local $slen i32)
    (local $suflen i32)
    (local $offset i32)
    (local $i i32)
    local.get $s
    i32.load
    local.set $slen
    local.get $suffix
    i32.load
    local.set $suflen
    local.get $suflen
    local.get $slen
    i32.gt_s
    (if
      (then
        i32.const 0
        return
      )
    )
    local.get $slen
    local.get $suflen
    i32.sub
    local.set $offset
    i32.const 0
    local.set $i
    (block $ew_done
      (loop $ew_loop
        local.get $i
        local.get $suflen
        i32.ge_s
        br_if $ew_done
        local.get $s
        i32.const 4
        i32.add
        local.get $offset
        i32.add
        local.get $i
        i32.add
        i32.load8_u
        local.get $suffix
        i32.const 4
        i32.add
        local.get $i
        i32.add
        i32.load8_u
        i32.ne
        (if
          (then
            i32.const 0
            return
          )
        )
        local.get $i
        i32.const 1
        i32.add
        local.set $i
        br $ew_loop
      )
    )
    i32.const 1
  )
  (func $string_trim (param $s i32) (result i32)
    (local $len i32)
    (local $start i32)
    (local $end i32)
    local.get $s
    i32.load
    local.set $len
    i32.const 0
    local.set $start
    local.get $len
    local.set $end
    (block $trim_start_done
      (loop $trim_start
        local.get $start
        local.get $end
        i32.ge_s
        br_if $trim_start_done
        local.get $s
        i32.const 4
        i32.add
        local.get $start
        i32.add
        i32.load8_u
        call $__restrict_is_ascii_ws
        i32.eqz
        br_if $trim_start_done
        local.get $start
        i32.const 1
        i32.add
        local.set $start
        br $trim_start
      )
    )
    (block $trim_end_done
      (loop $trim_end
        local.get $end
        local.get $start
        i32.le_s
        br_if $trim_end_done
        local.get $s
        i32.const 4
        i32.add
        local.get $end
        i32.add
        i32.const 1
        i32.sub
        i32.load8_u
        call $__restrict_is_ascii_ws
        i32.eqz
        br_if $trim_end_done
        local.get $end
        i32.const 1
        i32.sub
        local.set $end
        br $trim_end
      )
    )
    local.get $s
    local.get $start
    local.get $end
    local.get $start
    i32.sub
    call $__restrict_alloc_string_slice
  )
  (func $__restrict_utf8_char_len (param $b i32) (result i32)
    local.get $b
    i32.const 128
    i32.and
    i32.eqz
    (if (result i32)
      (then i32.const 1)
      (else
        local.get $b
        i32.const 224
        i32.and
        i32.const 192
        i32.eq
        (if (result i32)
          (then i32.const 2)
          (else
            local.get $b
            i32.const 240
            i32.and
            i32.const 224
            i32.eq
            (if (result i32)
              (then i32.const 3)
              (else
                local.get $b
                i32.const 248
                i32.and
                i32.const 240
                i32.eq
                (if (result i32)
                  (then i32.const 4)
                  (else i32.const 1)
                )
              )
            )
          )
        )
      )
    )
  )
  (func $string_split (param $text i32) (param $sep i32) (result i32)
    (local $tlen i32)
    (local $slen i32)
    (local $count i32)
    (local $pos i32)
    (local $found i32)
    (local $list i32)
    (local $idx i32)
    (local $seg_end i32)
    (local $clen i32)
    (local $rem i32)
    local.get $text
    i32.load
    local.set $tlen
    local.get $sep
    i32.load
    local.set $slen
    local.get $slen
    i32.eqz
    (if
      (then
        local.get $tlen
        i32.eqz
        (if
          (then
            call $__restrict_empty_list
            return
          )
        )
        i32.const 0
        local.set $pos
        i32.const 0
        local.set $count
        (block $split_cp_count_done
          (loop $split_cp_count
            local.get $pos
            local.get $tlen
            i32.ge_s
            br_if $split_cp_count_done
            local.get $text
            i32.const 4
            i32.add
            local.get $pos
            i32.add
            i32.load8_u
            call $__restrict_utf8_char_len
            local.set $clen
            local.get $tlen
            local.get $pos
            i32.sub
            local.set $rem
            local.get $clen
            local.get $rem
            i32.gt_s
            (if
              (then
                local.get $rem
                local.set $clen
              )
            )
            local.get $pos
            local.get $clen
            i32.add
            local.set $pos
            local.get $count
            i32.const 1
            i32.add
            local.set $count
            br $split_cp_count
          )
        )
        local.get $count
        i32.const 4
        i32.mul
        i32.const 8
        i32.add
        call $allocate
        local.set $list
        local.get $list
        local.get $count
        i32.store
        local.get $list
        i32.const 4
        i32.add
        local.get $count
        i32.store
        i32.const 0
        local.set $pos
        i32.const 0
        local.set $idx
        (block $split_cp_fill_done
          (loop $split_cp_fill
            local.get $idx
            local.get $count
            i32.ge_s
            br_if $split_cp_fill_done
            local.get $text
            i32.const 4
            i32.add
            local.get $pos
            i32.add
            i32.load8_u
            call $__restrict_utf8_char_len
            local.set $clen
            local.get $tlen
            local.get $pos
            i32.sub
            local.set $rem
            local.get $clen
            local.get $rem
            i32.gt_s
            (if
              (then
                local.get $rem
                local.set $clen
              )
            )
            local.get $list
            i32.const 8
            i32.add
            local.get $idx
            i32.const 4
            i32.mul
            i32.add
            local.get $text
            local.get $pos
            local.get $clen
            call $__restrict_alloc_string_slice
            i32.store
            local.get $pos
            local.get $clen
            i32.add
            local.set $pos
            local.get $idx
            i32.const 1
            i32.add
            local.set $idx
            br $split_cp_fill
          )
        )
        local.get $list
        return
      )
    )
    i32.const 0
    local.set $pos
    i32.const 1
    local.set $count
    (block $split_count_done
      (loop $split_count
        local.get $text
        local.get $sep
        local.get $pos
        call $__restrict_string_find_from
        local.tee $found
        i32.const 0
        i32.lt_s
        br_if $split_count_done
        local.get $count
        i32.const 1
        i32.add
        local.set $count
        local.get $found
        local.get $slen
        i32.add
        local.set $pos
        br $split_count
      )
    )
    local.get $count
    i32.const 4
    i32.mul
    i32.const 8
    i32.add
    call $allocate
    local.set $list
    local.get $list
    local.get $count
    i32.store
    local.get $list
    i32.const 4
    i32.add
    local.get $count
    i32.store
    i32.const 0
    local.set $pos
    i32.const 0
    local.set $idx
    (block $split_fill_done
      (loop $split_fill
        local.get $idx
        local.get $count
        i32.ge_s
        br_if $split_fill_done
        local.get $text
        local.get $sep
        local.get $pos
        call $__restrict_string_find_from
        local.tee $found
        i32.const 0
        i32.lt_s
        (if (result i32)
          (then local.get $tlen)
          (else local.get $found)
        )
        local.set $seg_end
        local.get $list
        i32.const 8
        i32.add
        local.get $idx
        i32.const 4
        i32.mul
        i32.add
        local.get $text
        local.get $pos
        local.get $seg_end
        local.get $pos
        i32.sub
        call $__restrict_alloc_string_slice
        i32.store
        local.get $seg_end
        local.get $slen
        i32.add
        local.set $pos
        local.get $idx
        i32.const 1
        i32.add
        local.set $idx
        br $split_fill
      )
    )
    local.get $list
  )
  (func $string_join (param $parts i32) (param $sep i32) (result i32)
    (local $count i32)
    (local $sep_len i32)
    (local $total_len i32)
    (local $i i32)
    (local $part i32)
    (local $plen i32)
    (local $out i32)
    (local $cursor i32)
    local.get $parts
    i32.load
    local.set $count
    local.get $count
    i32.const 0
    i32.le_s
    (if
      (then
        local.get $sep
        i32.const 0
        i32.const 0
        call $__restrict_alloc_string_slice
        return
      )
    )
    local.get $sep
    i32.load
    local.set $sep_len
    local.get $count
    i32.const 1
    i32.sub
    local.get $sep_len
    i32.mul
    local.set $total_len
    i32.const 0
    local.set $i
    (block $join_len_done
      (loop $join_len
        local.get $i
        local.get $count
        i32.ge_s
        br_if $join_len_done
        local.get $parts
        i32.const 8
        i32.add
        local.get $i
        i32.const 4
        i32.mul
        i32.add
        i32.load
        i32.load
        local.get $total_len
        i32.add
        local.set $total_len
        local.get $i
        i32.const 1
        i32.add
        local.set $i
        br $join_len
      )
    )
    local.get $total_len
    i32.const 4
    i32.add
    call $allocate
    local.set $out
    local.get $out
    local.get $total_len
    i32.store
    local.get $out
    i32.const 4
    i32.add
    local.set $cursor
    i32.const 0
    local.set $i
    (block $join_copy_done
      (loop $join_copy
        local.get $i
        local.get $count
        i32.ge_s
        br_if $join_copy_done
        local.get $i
        i32.const 0
        i32.gt_s
        local.get $sep_len
        i32.const 0
        i32.gt_s
        i32.and
        (if
          (then
            local.get $cursor
            local.get $sep
            i32.const 4
            i32.add
            local.get $sep_len
            memory.copy
            local.get $cursor
            local.get $sep_len
            i32.add
            local.set $cursor
          )
        )
        local.get $parts
        i32.const 8
        i32.add
        local.get $i
        i32.const 4
        i32.mul
        i32.add
        i32.load
        local.tee $part
        i32.load
        local.set $plen
        local.get $plen
        i32.const 0
        i32.gt_s
        (if
          (then
            local.get $cursor
            local.get $part
            i32.const 4
            i32.add
            local.get $plen
            memory.copy
            local.get $cursor
            local.get $plen
            i32.add
            local.set $cursor
          )
        )
        local.get $i
        i32.const 1
        i32.add
        local.set $i
        br $join_copy
      )
    )
    local.get $out
  )
  (func $string_parse_int (param $s i32) (result i32)
    (local $len i32)
    (local $start i32)
    (local $end i32)
    (local $b i32)
    (local $neg i32)
    (local $limit i64)
    (local $acc i64)
    local.get $s
    i32.load
    local.set $len
    i32.const 0
    local.set $start
    local.get $len
    local.set $end
    (block $pi_ts_done
      (loop $pi_ts
        local.get $start
        local.get $end
        i32.ge_s
        br_if $pi_ts_done
        local.get $s
        i32.const 4
        i32.add
        local.get $start
        i32.add
        i32.load8_u
        call $__restrict_is_ascii_ws
        i32.eqz
        br_if $pi_ts_done
        local.get $start
        i32.const 1
        i32.add
        local.set $start
        br $pi_ts
      )
    )
    (block $pi_te_done
      (loop $pi_te
        local.get $end
        local.get $start
        i32.le_s
        br_if $pi_te_done
        local.get $s
        i32.const 4
        i32.add
        local.get $end
        i32.add
        i32.const 1
        i32.sub
        i32.load8_u
        call $__restrict_is_ascii_ws
        i32.eqz
        br_if $pi_te_done
        local.get $end
        i32.const 1
        i32.sub
        local.set $end
        br $pi_te
      )
    )
    local.get $start
    local.get $end
    i32.ge_s
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $s
    i32.const 4
    i32.add
    local.get $start
    i32.add
    i32.load8_u
    local.set $b
    local.get $b
    i32.const 45
    i32.eq
    (if
      (then
        i32.const 1
        local.set $neg
        local.get $start
        i32.const 1
        i32.add
        local.set $start
      )
      (else
        local.get $b
        i32.const 43
        i32.eq
        (if
          (then
            local.get $start
            i32.const 1
            i32.add
            local.set $start
          )
        )
      )
    )
    local.get $start
    local.get $end
    i32.ge_s
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $neg
    (if (result i64)
      (then i64.const 2147483648)
      (else i64.const 2147483647)
    )
    local.set $limit
    i64.const 0
    local.set $acc
    (block $pi_loop_done
      (loop $pi_loop
        local.get $start
        local.get $end
        i32.ge_s
        br_if $pi_loop_done
        local.get $s
        i32.const 4
        i32.add
        local.get $start
        i32.add
        i32.load8_u
        local.set $b
        local.get $b
        i32.const 48
        i32.lt_s
        local.get $b
        i32.const 57
        i32.gt_s
        i32.or
        (if
          (then
            call $__restrict_make_none
            return
          )
        )
        local.get $acc
        i64.const 10
        i64.mul
        local.get $b
        i32.const 48
        i32.sub
        i64.extend_i32_s
        i64.add
        local.tee $acc
        local.get $limit
        i64.gt_s
        (if
          (then
            call $__restrict_make_none
            return
          )
        )
        local.get $start
        i32.const 1
        i32.add
        local.set $start
        br $pi_loop
      )
    )
    local.get $neg
    (if (result i64)
      (then
        i64.const 0
        local.get $acc
        i64.sub
      )
      (else local.get $acc)
    )
    i32.wrap_i64
    call $__restrict_make_some_i32
  )
  (func $string_parse_int64 (param $s i32) (result i32)
    (local $len i32)
    (local $start i32)
    (local $end i32)
    (local $b i32)
    (local $neg i32)
    (local $limit i64)
    (local $acc i64)
    (local $digit i64)
    local.get $s
    i32.load
    local.set $len
    i32.const 0
    local.set $start
    local.get $len
    local.set $end
    (block $pi64_ts_done
      (loop $pi64_ts
        local.get $start
        local.get $end
        i32.ge_s
        br_if $pi64_ts_done
        local.get $s
        i32.const 4
        i32.add
        local.get $start
        i32.add
        i32.load8_u
        call $__restrict_is_ascii_ws
        i32.eqz
        br_if $pi64_ts_done
        local.get $start
        i32.const 1
        i32.add
        local.set $start
        br $pi64_ts
      )
    )
    (block $pi64_te_done
      (loop $pi64_te
        local.get $end
        local.get $start
        i32.le_s
        br_if $pi64_te_done
        local.get $s
        i32.const 4
        i32.add
        local.get $end
        i32.add
        i32.const 1
        i32.sub
        i32.load8_u
        call $__restrict_is_ascii_ws
        i32.eqz
        br_if $pi64_te_done
        local.get $end
        i32.const 1
        i32.sub
        local.set $end
        br $pi64_te
      )
    )
    local.get $start
    local.get $end
    i32.ge_s
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $s
    i32.const 4
    i32.add
    local.get $start
    i32.add
    i32.load8_u
    local.set $b
    local.get $b
    i32.const 45
    i32.eq
    (if
      (then
        i32.const 1
        local.set $neg
        local.get $start
        i32.const 1
        i32.add
        local.set $start
      )
      (else
        local.get $b
        i32.const 43
        i32.eq
        (if
          (then
            local.get $start
            i32.const 1
            i32.add
            local.set $start
          )
        )
      )
    )
    local.get $start
    local.get $end
    i32.ge_s
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $neg
    (if (result i64)
      (then i64.const -9223372036854775808)
      (else i64.const 9223372036854775807)
    )
    local.set $limit
    i64.const 0
    local.set $acc
    (block $pi64_loop_done
      (loop $pi64_loop
        local.get $start
        local.get $end
        i32.ge_s
        br_if $pi64_loop_done
        local.get $s
        i32.const 4
        i32.add
        local.get $start
        i32.add
        i32.load8_u
        local.set $b
        local.get $b
        i32.const 48
        i32.lt_s
        local.get $b
        i32.const 57
        i32.gt_s
        i32.or
        (if
          (then
            call $__restrict_make_none
            return
          )
        )
        local.get $b
        i32.const 48
        i32.sub
        i64.extend_i32_s
        local.set $digit
        local.get $acc
        local.get $limit
        local.get $digit
        i64.sub
        i64.const 10
        i64.div_u
        i64.gt_u
        (if
          (then
            call $__restrict_make_none
            return
          )
        )
        local.get $acc
        i64.const 10
        i64.mul
        local.get $digit
        i64.add
        local.set $acc
        local.get $start
        i32.const 1
        i32.add
        local.set $start
        br $pi64_loop
      )
    )
    local.get $neg
    (if (result i64)
      (then
        i64.const 0
        local.get $acc
        i64.sub
      )
      (else local.get $acc)
    )
    call $__restrict_make_some_i64
  )
  (func $__restrict_pow10 (param $exp i32) (result f64)
    (local $scale f64)
    (local $base f64)
    f64.const 1.0
    local.set $scale
    f64.const 10.0
    local.set $base
    (block $pow10_done
      (loop $pow10_loop
        local.get $exp
        i32.const 0
        i32.le_s
        br_if $pow10_done
        local.get $exp
        i32.const 1
        i32.and
        (if
          (then
            local.get $scale
            local.get $base
            f64.mul
            local.set $scale
          )
        )
        local.get $exp
        i32.const 1
        i32.shr_u
        local.tee $exp
        i32.const 0
        i32.gt_s
        (if
          (then
            local.get $base
            local.get $base
            f64.mul
            local.set $base
          )
        )
        br $pow10_loop
      )
    )
    local.get $scale
  )
  (func $string_parse_float (param $s i32) (result i32)
    (local $len i32)
    (local $start i32)
    (local $end i32)
    (local $b i32)
    (local $neg i32)
    (local $mantissa i64)
    (local $sig_digits i32)
    (local $seen_digits i32)
    (local $dec_exp i32)
    (local $exp_neg i32)
    (local $exp_val i32)
    (local $exp_digits i32)
    (local $digit i32)
    (local $val f64)
    local.get $s
    i32.load
    local.set $len
    i32.const 0
    local.set $start
    local.get $len
    local.set $end
    (block $pf_ts_done
      (loop $pf_ts
        local.get $start
        local.get $end
        i32.ge_s
        br_if $pf_ts_done
        local.get $s
        i32.const 4
        i32.add
        local.get $start
        i32.add
        i32.load8_u
        call $__restrict_is_ascii_ws
        i32.eqz
        br_if $pf_ts_done
        local.get $start
        i32.const 1
        i32.add
        local.set $start
        br $pf_ts
      )
    )
    (block $pf_te_done
      (loop $pf_te
        local.get $end
        local.get $start
        i32.le_s
        br_if $pf_te_done
        local.get $s
        i32.const 4
        i32.add
        local.get $end
        i32.add
        i32.const 1
        i32.sub
        i32.load8_u
        call $__restrict_is_ascii_ws
        i32.eqz
        br_if $pf_te_done
        local.get $end
        i32.const 1
        i32.sub
        local.set $end
        br $pf_te
      )
    )
    local.get $start
    local.get $end
    i32.ge_s
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $s
    i32.const 4
    i32.add
    local.get $start
    i32.add
    i32.load8_u
    local.set $b
    local.get $b
    i32.const 45
    i32.eq
    (if
      (then
        i32.const 1
        local.set $neg
        local.get $start
        i32.const 1
        i32.add
        local.set $start
      )
      (else
        local.get $b
        i32.const 43
        i32.eq
        (if
          (then
            local.get $start
            i32.const 1
            i32.add
            local.set $start
          )
        )
      )
    )
    local.get $start
    local.get $end
    i32.ge_s
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    (block $pf_int_done
      (loop $pf_int_loop
        local.get $start
        local.get $end
        i32.ge_s
        br_if $pf_int_done
        local.get $s
        i32.const 4
        i32.add
        local.get $start
        i32.add
        i32.load8_u
        local.set $b
        local.get $b
        i32.const 48
        i32.lt_s
        local.get $b
        i32.const 57
        i32.gt_s
        i32.or
        br_if $pf_int_done
        local.get $seen_digits
        i32.const 1
        i32.add
        local.set $seen_digits
        local.get $b
        i32.const 48
        i32.sub
        local.set $digit
        local.get $mantissa
        i64.const 0
        i64.ne
        local.get $digit
        i32.const 0
        i32.ne
        i32.or
        (if
          (then
            local.get $sig_digits
            i32.const 18
            i32.lt_s
            (if
              (then
                local.get $mantissa
                i64.const 10
                i64.mul
                local.get $digit
                i64.extend_i32_s
                i64.add
                local.set $mantissa
                local.get $sig_digits
                i32.const 1
                i32.add
                local.set $sig_digits
              )
              (else
                local.get $dec_exp
                i32.const 1
                i32.add
                local.set $dec_exp
              )
            )
          )
        )
        local.get $start
        i32.const 1
        i32.add
        local.set $start
        br $pf_int_loop
      )
    )
    local.get $start
    local.get $end
    i32.lt_s
    (if
      (then
        local.get $s
        i32.const 4
        i32.add
        local.get $start
        i32.add
        i32.load8_u
        i32.const 46
        i32.eq
        (if
          (then
            local.get $start
            i32.const 1
            i32.add
            local.set $start
            (block $pf_frac_done
              (loop $pf_frac_loop
                local.get $start
                local.get $end
                i32.ge_s
                br_if $pf_frac_done
                local.get $s
                i32.const 4
                i32.add
                local.get $start
                i32.add
                i32.load8_u
                local.set $b
                local.get $b
                i32.const 48
                i32.lt_s
                local.get $b
                i32.const 57
                i32.gt_s
                i32.or
                br_if $pf_frac_done
                local.get $seen_digits
                i32.const 1
                i32.add
                local.set $seen_digits
                local.get $b
                i32.const 48
                i32.sub
                local.set $digit
                local.get $sig_digits
                i32.const 18
                i32.lt_s
                (if
                  (then
                    local.get $dec_exp
                    i32.const 1
                    i32.sub
                    local.set $dec_exp
                    local.get $mantissa
                    i64.const 0
                    i64.ne
                    local.get $digit
                    i32.const 0
                    i32.ne
                    i32.or
                    (if
                      (then
                        local.get $mantissa
                        i64.const 10
                        i64.mul
                        local.get $digit
                        i64.extend_i32_s
                        i64.add
                        local.set $mantissa
                        local.get $sig_digits
                        i32.const 1
                        i32.add
                        local.set $sig_digits
                      )
                    )
                  )
                )
                local.get $start
                i32.const 1
                i32.add
                local.set $start
                br $pf_frac_loop
              )
            )
          )
        )
      )
    )
    local.get $seen_digits
    i32.eqz
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $start
    local.get $end
    i32.lt_s
    (if
      (then
        local.get $s
        i32.const 4
        i32.add
        local.get $start
        i32.add
        i32.load8_u
        local.tee $b
        i32.const 101
        i32.eq
        local.get $b
        i32.const 69
        i32.eq
        i32.or
        (if
          (then
            local.get $start
            i32.const 1
            i32.add
            local.set $start
            local.get $start
            local.get $end
            i32.lt_s
            (if
              (then
                local.get $s
                i32.const 4
                i32.add
                local.get $start
                i32.add
                i32.load8_u
                local.set $b
                local.get $b
                i32.const 45
                i32.eq
                (if
                  (then
                    i32.const 1
                    local.set $exp_neg
                    local.get $start
                    i32.const 1
                    i32.add
                    local.set $start
                  )
                  (else
                    local.get $b
                    i32.const 43
                    i32.eq
                    (if
                      (then
                        local.get $start
                        i32.const 1
                        i32.add
                        local.set $start
                      )
                    )
                  )
                )
              )
            )
            (block $pf_exp_done
              (loop $pf_exp_loop
                local.get $start
                local.get $end
                i32.ge_s
                br_if $pf_exp_done
                local.get $s
                i32.const 4
                i32.add
                local.get $start
                i32.add
                i32.load8_u
                local.set $b
                local.get $b
                i32.const 48
                i32.lt_s
                local.get $b
                i32.const 57
                i32.gt_s
                i32.or
                (if
                  (then
                    call $__restrict_make_none
                    return
                  )
                )
                local.get $exp_digits
                i32.const 1
                i32.add
                local.set $exp_digits
                local.get $exp_val
                i32.const 10000
                i32.lt_s
                (if
                  (then
                    local.get $exp_val
                    i32.const 10
                    i32.mul
                    local.get $b
                    i32.const 48
                    i32.sub
                    i32.add
                    local.set $exp_val
                  )
                )
                local.get $start
                i32.const 1
                i32.add
                local.set $start
                br $pf_exp_loop
              )
            )
            local.get $exp_digits
            i32.eqz
            (if
              (then
                call $__restrict_make_none
                return
              )
            )
            local.get $exp_neg
            (if
              (then
                i32.const 0
                local.get $exp_val
                i32.sub
                local.set $exp_val
              )
            )
            local.get $dec_exp
            local.get $exp_val
            i32.add
            local.set $dec_exp
          )
        )
      )
    )
    local.get $start
    local.get $end
    i32.ne
    (if
      (then
        call $__restrict_make_none
        return
      )
    )
    local.get $mantissa
    f64.convert_i64_u
    local.set $val
    local.get $mantissa
    i64.const 0
    i64.ne
    (if
      (then
        local.get $dec_exp
        i32.const 308
        i32.gt_s
        (if
          (then
            call $__restrict_make_none
            return
          )
        )
        local.get $dec_exp
        i32.const -340
        i32.lt_s
        (if
          (then
            f64.const 0.0
            local.set $val
          )
          (else
            local.get $dec_exp
            i32.const 0
            i32.gt_s
            (if
              (then
                local.get $val
                local.get $dec_exp
                call $__restrict_pow10
                f64.mul
                local.tee $val
                local.get $val
                f64.sub
                f64.const 0.0
                f64.ne
                (if
                  (then
                    call $__restrict_make_none
                    return
                  )
                )
              )
              (else
                local.get $dec_exp
                i32.const 0
                i32.lt_s
                (if
                  (then
                    local.get $dec_exp
                    i32.const -308
                    i32.lt_s
                    (if
                      (then
                        local.get $val
                        i32.const 308
                        call $__restrict_pow10
                        f64.div
                        i32.const 0
                        local.get $dec_exp
                        i32.const 308
                        i32.add
                        i32.sub
                        call $__restrict_pow10
                        f64.div
                        local.set $val
                      )
                      (else
                        local.get $val
                        i32.const 0
                        local.get $dec_exp
                        i32.sub
                        call $__restrict_pow10
                        f64.div
                        local.set $val
                      )
                    )
                  )
                )
              )
            )
          )
        )
      )
    )
    local.get $neg
    (if
      (then
        local.get $val
        f64.neg
        local.set $val
      )
    )
    local.get $val
    call $__restrict_make_some_f64
  )
"#,
        );

        let str_ty = Type::Named("String".to_string());
        let i32_ty = Type::Named("Int32".to_string());
        let i64_ty = Type::Named("Int64".to_string());
        let f64_ty = Type::Named("Float64".to_string());
        let bool_ty = Type::Named("Boolean".to_string());
        let list_str_ty = Type::Generic("List".to_string(), vec![str_ty.clone()]);
        let opt_i32_ty = Type::Generic("Option".to_string(), vec![i32_ty.clone()]);
        let opt_i64_ty = Type::Generic("Option".to_string(), vec![i64_ty]);
        let opt_f64_ty = Type::Generic("Option".to_string(), vec![f64_ty]);
        let opt_str_ty = Type::Generic("Option".to_string(), vec![str_ty.clone()]);

        self.register_builtin_sig("string_length", vec![str_ty.clone()], i32_ty.clone())?;
        self.register_builtin_sig("string_byte_length", vec![str_ty.clone()], i32_ty)?;
        self.register_builtin_sig(
            "string_byte_at",
            vec![str_ty.clone(), Type::Named("Int32".to_string())],
            opt_i32_ty.clone(),
        )?;
        self.register_builtin_sig(
            "string_slice",
            vec![
                str_ty.clone(),
                Type::Named("Int32".to_string()),
                Type::Named("Int32".to_string()),
            ],
            opt_str_ty,
        )?;
        self.register_builtin_sig(
            "string_index_of",
            vec![str_ty.clone(), str_ty.clone()],
            opt_i32_ty.clone(),
        )?;
        self.register_builtin_sig(
            "string_contains",
            vec![str_ty.clone(), str_ty.clone()],
            bool_ty.clone(),
        )?;
        self.register_builtin_sig(
            "string_starts_with",
            vec![str_ty.clone(), str_ty.clone()],
            bool_ty.clone(),
        )?;
        self.register_builtin_sig(
            "string_ends_with",
            vec![str_ty.clone(), str_ty.clone()],
            bool_ty,
        )?;
        self.register_builtin_sig("string_trim", vec![str_ty.clone()], str_ty.clone())?;
        self.register_builtin_sig(
            "string_split",
            vec![str_ty.clone(), str_ty.clone()],
            list_str_ty.clone(),
        )?;
        self.register_builtin_sig(
            "string_join",
            vec![list_str_ty, str_ty.clone()],
            str_ty.clone(),
        )?;
        self.register_builtin_sig("string_parse_int", vec![str_ty.clone()], opt_i32_ty)?;
        self.register_builtin_sig("string_parse_int64", vec![str_ty.clone()], opt_i64_ty)?;
        self.register_builtin_sig("string_parse_float", vec![str_ty], opt_f64_ty)?;
        Ok(())
    }

    fn generate_std_char_functions(&mut self) -> Result<(), CodeGenError> {
        self.output.push_str("\n  ;; Char runtime functions\n");
        self.output.push_str(
            r#"  (func $char_code (param $c i32) (result i32)
    local.get $c
  )
  (func $char_from_code (param $code i32) (result i32)
    local.get $code
    i32.const 0
    i32.ge_s
    local.get $code
    i32.const 55295
    i32.le_s
    i32.and
    local.get $code
    i32.const 57344
    i32.ge_s
    local.get $code
    i32.const 1114111
    i32.le_s
    i32.and
    i32.or
    (if (result i32)
      (then
        local.get $code
        call $__restrict_make_some_i32
      )
      (else
        call $__restrict_make_none
      )
    )
  )
"#,
        );
        let char_ty = Type::Named("Char".to_string());
        let i32_ty = Type::Named("Int32".to_string());
        self.register_builtin_sig("char_code", vec![char_ty.clone()], i32_ty.clone())?;
        self.register_builtin_sig(
            "char_from_code",
            vec![i32_ty],
            Type::Generic("Option".to_string(), vec![char_ty]),
        )?;
        Ok(())
    }

    fn generate_std_range_functions(&mut self) -> Result<(), CodeGenError> {
        self.output.push_str("\n  ;; Range runtime functions\n");
        self.output.push_str(
            r#"  (func $range_start (param $range i32) (result i32)
    local.get $range
    i32.load
  )
  (func $range_end (param $range i32) (result i32)
    local.get $range
    i32.const 4
    i32.add
    i32.load
  )
  (func $range_to_list (param $range i32) (result i32)
    (local $start i32)
    (local $end i32)
    (local $len i32)
    (local $list i32)
    (local $i i32)
    local.get $range
    i32.load
    local.set $start
    local.get $range
    i32.const 4
    i32.add
    i32.load
    local.set $end
    local.get $end
    local.get $start
    i32.gt_s
    (if (result i32)
      (then
        local.get $end
        local.get $start
        i32.sub
      )
      (else i32.const 0)
    )
    local.set $len
    local.get $len
    i32.const 4
    i32.mul
    i32.const 8
    i32.add
    call $allocate
    local.set $list
    local.get $list
    local.get $len
    i32.store
    local.get $list
    i32.const 4
    i32.add
    local.get $len
    i32.store
    i32.const 0
    local.set $i
    (block $range_list_done
      (loop $range_list_loop
        local.get $i
        local.get $len
        i32.ge_s
        br_if $range_list_done
        local.get $list
        i32.const 8
        i32.add
        local.get $i
        i32.const 4
        i32.mul
        i32.add
        local.get $start
        local.get $i
        i32.add
        i32.store
        local.get $i
        i32.const 1
        i32.add
        local.set $i
        br $range_list_loop
      )
    )
    local.get $list
  )
"#,
        );
        let range_ty = Type::Generic("Range".to_string(), vec![Type::Named("Int32".to_string())]);
        let i32_ty = Type::Named("Int32".to_string());
        self.register_builtin_sig("range_start", vec![range_ty.clone()], i32_ty.clone())?;
        self.register_builtin_sig("range_end", vec![range_ty.clone()], i32_ty.clone())?;
        self.register_builtin_sig(
            "range_to_list",
            vec![range_ty],
            Type::Generic("List".to_string(), vec![i32_ty]),
        )?;
        Ok(())
    }

    fn generate_indirect_call_types(&mut self) {
        self.output
            .push_str("\n  ;; Indirect closure call signatures\n");
        for arg_count in 0..=4 {
            self.output
                .push_str(&format!("  (type $closure_call_{} (func", arg_count));
            for _ in 0..arg_count {
                self.output.push_str(" (param i32)");
            }
            self.output.push_str(" (param i32) (result i32)))\n");
        }

        for arg_count in 0..=4 {
            self.generate_typed_indirect_call_types(arg_count);
        }
    }

    fn generate_typed_indirect_call_types(&mut self, arg_count: usize) {
        let supported_types = [WasmType::I32, WasmType::F64, WasmType::I64];
        let combinations = supported_types.len().pow(arg_count as u32);
        for mut encoded in 0..combinations {
            let mut arg_types = Vec::with_capacity(arg_count);
            for _ in 0..arg_count {
                let idx = encoded % supported_types.len();
                arg_types.push(supported_types[idx]);
                encoded /= supported_types.len();
            }

            for result in supported_types {
                if arg_types.iter().all(|ty| *ty == WasmType::I32) && result == WasmType::I32 {
                    continue;
                }

                let type_name = self.closure_call_type_name(&arg_types, result);
                self.output
                    .push_str(&format!("  (type ${} (func", type_name));
                for arg_ty in &arg_types {
                    self.output
                        .push_str(&format!(" (param {})", self.wasm_type_str(*arg_ty)));
                }
                self.output.push_str(" (param i32)");
                self.output
                    .push_str(&format!(" (result {})))\n", self.wasm_type_str(result)));
            }
        }
    }

    fn generate_arena_functions(&mut self) -> Result<(), CodeGenError> {
        self.output.push_str("\n  ;; Arena allocator functions\n");

        // Global variable to track current arena
        self.output
            .push_str("  (global $current_arena (mut i32) (i32.const 0))\n\n");

        // Stable trap diagnostics are always available to a host. An
        // allocation failure still traps because source-level recovery is not
        // part of the current language surface, but it no longer traps without
        // a machine-readable cause.
        self.output
            .push_str("  (global $arena_error_code (mut i32) (i32.const 0))\n");
        self.output
            .push_str("  (global $arena_error_requested_bytes (mut i32) (i32.const 0))\n");
        self.output.push_str(&format!(
            "  (global $arena_capacity_bytes i32 (i32.const {}))\n",
            self.arena_size_bytes
        ));
        self.output
            .push_str("  (export \"__restrict_arena_error_code\" (global $arena_error_code))\n");
        self.output.push_str(
            "  (export \"__restrict_arena_error_requested_bytes\" (global $arena_error_requested_bytes))\n",
        );
        self.output.push_str(
            "  (export \"__restrict_arena_capacity_bytes\" (global $arena_capacity_bytes))\n",
        );

        if self.instrument_memory {
            self.generate_arena_metric_declarations();
        }
        self.output.push('\n');

        // Arena init function
        self.output
            .push_str("  (func $arena_init (param $start i32) (result i32)\n");
        self.output.push_str("    ;; Initialize arena header\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    global.set $arena_error_code\n");
        self.output.push_str("    i32.const 0\n");
        self.output
            .push_str("    global.set $arena_error_requested_bytes\n");
        self.output
            .push_str("    ;; Store start address at offset 0\n");
        self.output.push_str("    local.get $start\n");
        self.output.push_str("    local.get $start\n");
        self.output.push_str("    i32.store\n");
        self.output
            .push_str("    ;; Store current address at offset 4 (start + 8 for header)\n");
        self.output.push_str("    local.get $start\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $start\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    ;; Return arena header address\n");
        self.output.push_str("    local.get $start\n");
        self.output.push_str("  )\n");

        // Add function signatures
        self.functions.insert(
            "arena_init".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        // Arena alloc function
        self.output
            .push_str("  (func $arena_alloc (param $arena i32) (param $size i32) (result i32)\n");
        self.output.push_str("    (local $current i32)\n");
        self.output.push_str("    (local $aligned_size i32)\n");
        self.output.push_str("    (local $new_current i32)\n");
        self.output.push_str("    (local $arena_end i32)\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Load current pointer\n");
        self.output.push_str("    local.get $arena\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $current\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Align size to 4 bytes\n");
        self.output.push_str("    local.get $size\n");
        self.output.push_str("    i32.const 3\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.const -4\n");
        self.output.push_str("    i32.and\n");
        self.output.push_str("    local.set $aligned_size\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Calculate new current\n");
        self.output.push_str("    local.get $current\n");
        self.output.push_str("    local.get $aligned_size\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $new_current\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Arena bounds check\n");
        self.output.push_str("    local.get $arena\n");
        self.output
            .push_str(&format!("    i32.const {}\n", self.arena_size_bytes));
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $arena_end\n");
        self.output.push_str("    local.get $new_current\n");
        self.output.push_str("    local.get $current\n");
        self.output.push_str("    i32.lt_u\n");
        self.output.push_str("    local.get $new_current\n");
        self.output.push_str("    local.get $arena_end\n");
        self.output.push_str("    i32.gt_u\n");
        self.output.push_str("    i32.or\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str("        ;; Report arena exhaustion before the deliberate trap\n");
        self.output.push_str("        local.get $size\n");
        self.output
            .push_str("        global.set $arena_error_requested_bytes\n");
        self.output
            .push_str(&format!("        i32.const {ARENA_ERROR_EXHAUSTED}\n"));
        self.output
            .push_str("        global.set $arena_error_code\n");
        self.output.push_str("        unreachable\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Update current pointer\n");
        self.output.push_str("    local.get $arena\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_current\n");
        self.output.push_str("    i32.store\n");
        if self.instrument_memory {
            self.generate_arena_allocation_metrics();
        }
        self.output.push_str("    \n");
        self.output.push_str("    ;; Return allocated address\n");
        self.output.push_str("    local.get $current\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "arena_alloc".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        // Arena reset function
        self.output
            .push_str("  (func $arena_reset (param $arena i32)\n");
        self.output
            .push_str("    ;; Reset current to start + 8 (after header)\n");
        self.output.push_str("    local.get $arena\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $arena\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.store\n");
        if self.instrument_memory {
            self.output.push_str("    i32.const 0\n");
            self.output.push_str("    global.set $arena_live_bytes\n");
            self.output.push_str("    global.get $arena_reset_count\n");
            self.output.push_str("    i32.const 1\n");
            self.output.push_str("    i32.add\n");
            self.output.push_str("    global.set $arena_reset_count\n");
        }
        self.output.push_str("  )\n");

        self.functions.insert(
            "arena_reset".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: None,
            },
        );

        // Allocate function (uses current arena)
        self.output
            .push_str("  (func $allocate (param $size i32) (result i32)\n");
        self.output
            .push_str("    ;; Use current arena or fail if none\n");
        self.output.push_str("    global.get $current_arena\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        local.get $size\n");
        self.output
            .push_str("        global.set $arena_error_requested_bytes\n");
        self.output.push_str(&format!(
            "        i32.const {ARENA_ERROR_NO_ACTIVE_ARENA}\n"
        ));
        self.output
            .push_str("        global.set $arena_error_code\n");
        self.output.push_str("        unreachable\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    global.get $current_arena\n");
        self.output.push_str("    local.get $size\n");
        self.output.push_str("    call $arena_alloc\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "allocate".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        self.generate_string_concat_function();
        self.generate_string_eq_function();

        Ok(())
    }

    fn generate_arena_metric_declarations(&mut self) {
        self.output
            .push_str("  (global $__restrict_scope$exit_count (mut i32) (i32.const 0))\n");
        self.output.push_str(
            "  (export \"__restrict_scope_exit_count\" (global $__restrict_scope$exit_count))\n",
        );
        self.output
            .push_str("  (global $arena_peak_bytes (mut i32) (i32.const 0))\n");
        self.output
            .push_str("  (global $arena_live_bytes (mut i32) (i32.const 0))\n");
        self.output
            .push_str("  (global $arena_reset_count (mut i32) (i32.const 0))\n");
        self.output
            .push_str("  (global $arena_allocation_count (mut i32) (i32.const 0))\n");
        for (export_name, global_name) in [
            ("__restrict_arena_peak_bytes", "arena_peak_bytes"),
            ("__restrict_arena_live_bytes", "arena_live_bytes"),
            ("__restrict_arena_reset_count", "arena_reset_count"),
            (
                "__restrict_arena_allocation_count",
                "arena_allocation_count",
            ),
        ] {
            self.output.push_str(&format!(
                "  (export \"{export_name}\" (global ${global_name}))\n"
            ));
        }
        self.output
            .push_str("  (func $__restrict_memory_metrics_reset\n");
        for global_name in [
            "arena_error_code",
            "arena_error_requested_bytes",
            "arena_peak_bytes",
            "arena_live_bytes",
            "arena_reset_count",
            "arena_allocation_count",
            "__restrict_scope$exit_count",
        ] {
            self.output.push_str("    i32.const 0\n");
            self.output
                .push_str(&format!("    global.set ${global_name}\n"));
        }
        self.output.push_str("  )\n");
        self.output.push_str(
            "  (export \"__restrict_memory_metrics_reset\" (func $__restrict_memory_metrics_reset))\n",
        );
    }

    fn generate_arena_allocation_metrics(&mut self) {
        self.output.push_str("    local.get $new_current\n");
        self.output.push_str("    local.get $arena\n");
        self.output.push_str("    i32.sub\n");
        self.output
            .push_str(&format!("    i32.const {ARENA_HEADER_BYTES}\n"));
        self.output.push_str("    i32.sub\n");
        self.output.push_str("    global.set $arena_live_bytes\n");
        self.output.push_str("    global.get $arena_live_bytes\n");
        self.output.push_str("    global.get $arena_peak_bytes\n");
        self.output.push_str("    i32.gt_u\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str("        global.get $arena_live_bytes\n");
        self.output
            .push_str("        global.set $arena_peak_bytes\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output
            .push_str("    global.get $arena_allocation_count\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output
            .push_str("    global.set $arena_allocation_count\n");
    }

    fn generate_string_concat_function(&mut self) {
        self.output
            .push_str("\n  ;; String concatenation function\n");
        self.output
            .push_str("  (func $string_concat (param $left i32) (param $right i32) (result i32)\n");
        self.output.push_str("    (local $left_len i32)\n");
        self.output.push_str("    (local $right_len i32)\n");
        self.output.push_str("    (local $total_len i32)\n");
        self.output.push_str("    (local $out i32)\n");
        self.output.push_str("    (local $i i32)\n");
        self.output.push_str("    local.get $left\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $left_len\n");
        self.output.push_str("    local.get $right\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $right_len\n");
        self.output.push_str("    local.get $left_len\n");
        self.output.push_str("    local.get $right_len\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $total_len\n");
        self.output.push_str("    local.get $total_len\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $out\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("    local.get $total_len\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $i\n");
        self.output.push_str("    (block $copy_left_done\n");
        self.output.push_str("      (loop $copy_left\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        local.get $left_len\n");
        self.output.push_str("        i32.ge_u\n");
        self.output.push_str("        br_if $copy_left_done\n");
        self.output.push_str("        local.get $out\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $left\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        i32.load8_u\n");
        self.output.push_str("        i32.store8\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.set $i\n");
        self.output.push_str("        br $copy_left\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $i\n");
        self.output.push_str("    (block $copy_right_done\n");
        self.output.push_str("      (loop $copy_right\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        local.get $right_len\n");
        self.output.push_str("        i32.ge_u\n");
        self.output.push_str("        br_if $copy_right_done\n");
        self.output.push_str("        local.get $out\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $left_len\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $right\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        i32.load8_u\n");
        self.output.push_str("        i32.store8\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.set $i\n");
        self.output.push_str("        br $copy_right\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "string_concat".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "string_concat".to_string(),
            FunctionSourceSig {
                type_params: vec![],
                params: vec![
                    Type::Named("String".to_string()),
                    Type::Named("String".to_string()),
                ],
                result: Some(Type::Named("String".to_string())),
            },
        );
    }

    fn generate_string_eq_function(&mut self) {
        self.output.push_str("\n  ;; String equality function\n");
        self.output
            .push_str("  (func $string_eq (param $left i32) (param $right i32) (result i32)\n");
        self.output.push_str("    (local $left_len i32)\n");
        self.output.push_str("    (local $right_len i32)\n");
        self.output.push_str("    (local $i i32)\n");
        self.output.push_str("    (local $matched i32)\n");
        self.output.push_str("    local.get $left\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $left_len\n");
        self.output.push_str("    local.get $right\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $right_len\n");
        self.output.push_str("    local.get $left_len\n");
        self.output.push_str("    local.get $right_len\n");
        self.output.push_str("    i32.ne\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("        local.set $i\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        local.set $matched\n");
        self.output.push_str("        (block $string_eq_done\n");
        self.output.push_str("          (loop $string_eq_loop\n");
        self.output.push_str("            local.get $i\n");
        self.output.push_str("            local.get $left_len\n");
        self.output.push_str("            i32.ge_u\n");
        self.output.push_str("            br_if $string_eq_done\n");
        self.output.push_str("            local.get $left\n");
        self.output.push_str("            i32.const 4\n");
        self.output.push_str("            i32.add\n");
        self.output.push_str("            local.get $i\n");
        self.output.push_str("            i32.add\n");
        self.output.push_str("            i32.load8_u\n");
        self.output.push_str("            local.get $right\n");
        self.output.push_str("            i32.const 4\n");
        self.output.push_str("            i32.add\n");
        self.output.push_str("            local.get $i\n");
        self.output.push_str("            i32.add\n");
        self.output.push_str("            i32.load8_u\n");
        self.output.push_str("            i32.ne\n");
        self.output.push_str("            (if\n");
        self.output.push_str("              (then\n");
        self.output.push_str("                i32.const 0\n");
        self.output.push_str("                local.set $matched\n");
        self.output.push_str("                br $string_eq_done\n");
        self.output.push_str("              )\n");
        self.output.push_str("            )\n");
        self.output.push_str("            local.get $i\n");
        self.output.push_str("            i32.const 1\n");
        self.output.push_str("            i32.add\n");
        self.output.push_str("            local.set $i\n");
        self.output.push_str("            br $string_eq_loop\n");
        self.output.push_str("          )\n");
        self.output.push_str("        )\n");
        self.output.push_str("        local.get $matched\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "string_eq".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "string_eq".to_string(),
            FunctionSourceSig {
                type_params: vec![],
                params: vec![
                    Type::Named("String".to_string()),
                    Type::Named("String".to_string()),
                ],
                result: Some(Type::Named("Boolean".to_string())),
            },
        );
    }

    fn generate_list_functions(&mut self) -> Result<(), CodeGenError> {
        self.output.push_str("\n  ;; List operation functions\n");

        // List length function
        self.output
            .push_str("  (func $list_length (param $list i32) (result i32)\n");
        self.output
            .push_str("    ;; Load length from list header (offset 0)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_length".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_length".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )],
                result: Some(Type::Named("Int32".to_string())),
            },
        );

        // List get function
        self.output
            .push_str("  (func $list_get (param $list i32) (param $index i32) (result i32)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output
            .push_str("    ;; Load length for bounds check\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Bounds check\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.ge_u\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str("        ;; Index out of bounds - trap\n");
        self.output.push_str("        unreachable\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Calculate element address: list + 8 + (index * 4)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_get".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_get".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![
                    Type::Generic("List".to_string(), vec![Type::Named("T".to_string())]),
                    Type::Named("Int32".to_string()),
                ],
                result: Some(Type::Named("T".to_string())),
            },
        );

        // Float64-specialized list get. The public source function remains
        // `list_get`; codegen selects this ABI helper from the list element type.
        self.output
            .push_str("  (func $list_get_f64 (param $list i32) (param $index i32) (result f64)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output
            .push_str("    ;; Load length for bounds check\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Bounds check\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.ge_u\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str("        ;; Index out of bounds - trap\n");
        self.output.push_str("        unreachable\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Calculate element address: list + 8 + (index * 8)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    f64.load\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_get_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::F64),
            },
        );

        self.output
            .push_str("  (func $list_get_i64 (param $list i32) (param $index i32) (result i64)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output
            .push_str("    ;; Load length for bounds check\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Bounds check\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.ge_u\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str("        ;; Index out of bounds - trap\n");
        self.output.push_str("        unreachable\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Calculate element address: list + 8 + (index * 8)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i64.load\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_get_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I64),
            },
        );

        // list_count<T> is the public stdlib name for list length.
        self.output
            .push_str("  (func $list_count (param $list i32) (result i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    call $list_length\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_count".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_count".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )],
                result: Some(Type::Named("Int32".to_string())),
            },
        );

        // list_is_empty<T>
        self.output
            .push_str("  (func $list_is_empty (param $list i32) (result i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    call $list_length\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_is_empty".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_is_empty".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )],
                result: Some(Type::Named("Boolean".to_string())),
            },
        );

        // list_head<T> for 4-byte ABI values.
        self.output
            .push_str("  (func $list_head (param $list i32) (result i32)\n");
        self.output.push_str("    (local $option i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        i32.load\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_head".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_head".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )],
                result: Some(Type::Generic(
                    "Option".to_string(),
                    vec![Type::Named("T".to_string())],
                )),
            },
        );

        self.output
            .push_str("  (func $list_head_f64 (param $list i32) (result i32)\n");
        self.output.push_str("    (local $option i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        i32.const 12\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        f64.load\n");
        self.output.push_str("        f64.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_head_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        self.output
            .push_str("  (func $list_head_i64 (param $list i32) (result i32)\n");
        self.output.push_str("    (local $option i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        i32.const 12\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        i64.load\n");
        self.output.push_str("        i64.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_head_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        // list_tail<T> for 4-byte ABI values.
        self.output
            .push_str("  (func $list_tail (param $list i32) (result i32)\n");
        self.output.push_str("    (local $option i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        call $tail\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_tail".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_tail".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )],
                result: Some(Type::Generic(
                    "Option".to_string(),
                    vec![Type::Generic(
                        "List".to_string(),
                        vec![Type::Named("T".to_string())],
                    )],
                )),
            },
        );

        self.output
            .push_str("  (func $list_tail_f64 (param $list i32) (result i32)\n");
        self.output.push_str("    (local $option i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        call $tail_f64\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_tail_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        self.output
            .push_str("  (func $list_tail_i64 (param $list i32) (result i32)\n");
        self.output.push_str("    (local $option i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output.push_str("        local.set $option\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        call $tail_i64\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $option\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_tail_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        // list_reverse<T> for 4-byte ABI values.
        self.output
            .push_str("  (func $list_reverse (param $list i32) (result i32)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $out i32)\n");
        self.output.push_str("    (local $i i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $out\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $i\n");
        self.output.push_str("    (block $list_reverse_done\n");
        self.output.push_str("      (loop $list_reverse_loop\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        local.get $length\n");
        self.output.push_str("        i32.ge_u\n");
        self.output.push_str("        br_if $list_reverse_done\n");
        self.output.push_str("        local.get $out\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.mul\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $length\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.sub\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.sub\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.mul\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        i32.load\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.set $i\n");
        self.output.push_str("        br $list_reverse_loop\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_reverse".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_reverse".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )],
                result: Some(Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )),
            },
        );

        self.output
            .push_str("  (func $list_reverse_f64 (param $list i32) (result i32)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $out i32)\n");
        self.output.push_str("    (local $i i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $out\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $i\n");
        self.output.push_str("    (block $list_reverse_f64_done\n");
        self.output.push_str("      (loop $list_reverse_f64_loop\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        local.get $length\n");
        self.output.push_str("        i32.ge_u\n");
        self.output
            .push_str("        br_if $list_reverse_f64_done\n");
        self.output.push_str("        local.get $out\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.mul\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $length\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.sub\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.sub\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.mul\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        f64.load\n");
        self.output.push_str("        f64.store\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.set $i\n");
        self.output.push_str("        br $list_reverse_f64_loop\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_reverse_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        self.output
            .push_str("  (func $list_reverse_i64 (param $list i32) (result i32)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $out i32)\n");
        self.output.push_str("    (local $i i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $out\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $i\n");
        self.output.push_str("    (block $list_reverse_i64_done\n");
        self.output.push_str("      (loop $list_reverse_i64_loop\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        local.get $length\n");
        self.output.push_str("        i32.ge_u\n");
        self.output
            .push_str("        br_if $list_reverse_i64_done\n");
        self.output.push_str("        local.get $out\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.mul\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.get $length\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.sub\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.sub\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        i32.mul\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        i64.load\n");
        self.output.push_str("        i64.store\n");
        self.output.push_str("        local.get $i\n");
        self.output.push_str("        i32.const 1\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        local.set $i\n");
        self.output.push_str("        br $list_reverse_i64_loop\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $out\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_reverse_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        // list_append<T> for 4-byte ABI values (Int32, Boolean, Char, pointers).
        self.output
            .push_str("  (func $list_append (param $list i32) (param $item i32) (result i32)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $item\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_append".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_append".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![
                    Type::Generic("List".to_string(), vec![Type::Named("T".to_string())]),
                    Type::Named("T".to_string()),
                ],
                result: Some(Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )),
            },
        );

        // list_prepend<T> for 4-byte ABI values.
        self.output
            .push_str("  (func $list_prepend (param $item i32) (param $list i32) (result i32)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $item\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 12\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_prepend".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_prepend".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![
                    Type::Named("T".to_string()),
                    Type::Generic("List".to_string(), vec![Type::Named("T".to_string())]),
                ],
                result: Some(Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )),
            },
        );

        // list_concat<T> for 4-byte ABI values.
        self.output
            .push_str("  (func $list_concat (param $left i32) (param $right i32) (result i32)\n");
        self.output.push_str("    (local $left_length i32)\n");
        self.output.push_str("    (local $right_length i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    local.get $left\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $left_length\n");
        self.output.push_str("    local.get $right\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $right_length\n");
        self.output.push_str("    local.get $left_length\n");
        self.output.push_str("    local.get $right_length\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $left\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $left_length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $left_length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $right\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $right_length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_concat".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_concat".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![
                    Type::Generic("List".to_string(), vec![Type::Named("T".to_string())]),
                    Type::Generic("List".to_string(), vec![Type::Named("T".to_string())]),
                ],
                result: Some(Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )),
            },
        );

        // Float64-specialized list update helpers. Source calls still use the
        // generic stdlib names; codegen selects these ABI helpers from the list
        // element type.
        self.output.push_str(
            "  (func $list_append_f64 (param $list i32) (param $item f64) (result i32)\n",
        );
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $item\n");
        self.output.push_str("    f64.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_append_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::F64],
                result: Some(WasmType::I32),
            },
        );

        self.output.push_str(
            "  (func $list_append_i64 (param $list i32) (param $item i64) (result i32)\n",
        );
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $item\n");
        self.output.push_str("    i64.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_append_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I64],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_append_i64".to_string(),
            FunctionSourceSig {
                type_params: vec![],
                params: vec![
                    Type::Generic("List".to_string(), vec![Type::Named("Int64".to_string())]),
                    Type::Named("Int64".to_string()),
                ],
                result: Some(Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("Int64".to_string())],
                )),
            },
        );

        self.output.push_str(
            "  (func $list_prepend_f64 (param $item f64) (param $list i32) (result i32)\n",
        );
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $item\n");
        self.output.push_str("    f64.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 16\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_prepend_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::F64, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        self.output.push_str(
            "  (func $list_prepend_i64 (param $item i64) (param $list i32) (result i32)\n",
        );
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $item\n");
        self.output.push_str("    i64.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 16\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_prepend_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I64, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "list_prepend_i64".to_string(),
            FunctionSourceSig {
                type_params: vec![],
                params: vec![
                    Type::Named("Int64".to_string()),
                    Type::Generic("List".to_string(), vec![Type::Named("Int64".to_string())]),
                ],
                result: Some(Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("Int64".to_string())],
                )),
            },
        );

        self.output.push_str(
            "  (func $list_concat_f64 (param $left i32) (param $right i32) (result i32)\n",
        );
        self.output.push_str("    (local $left_length i32)\n");
        self.output.push_str("    (local $right_length i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    local.get $left\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $left_length\n");
        self.output.push_str("    local.get $right\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $right_length\n");
        self.output.push_str("    local.get $left_length\n");
        self.output.push_str("    local.get $right_length\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $left\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $left_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $left_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $right\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $right_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_concat_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        self.output.push_str(
            "  (func $list_concat_i64 (param $left i32) (param $right i32) (result i32)\n",
        );
        self.output.push_str("    (local $left_length i32)\n");
        self.output.push_str("    (local $right_length i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    local.get $left\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $left_length\n");
        self.output.push_str("    local.get $right\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $right_length\n");
        self.output.push_str("    local.get $left_length\n");
        self.output.push_str("    local.get $right_length\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $left\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $left_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $left_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $right\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $right_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_concat_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        // Tail function
        self.output
            .push_str("  (func $tail (param $list i32) (result i32)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Load original length\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Check if list is empty\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str("        ;; Return the same empty list\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        return\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Calculate new length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.sub\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Allocate new list: 8 bytes header + (new_length * 4) bytes data\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Write new length\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Write new capacity (same as length)\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Copy elements from original list (skip first element)\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    ;; destination\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 12\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    ;; source\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    ;; size\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    \n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "tail".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "tail".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )],
                result: Some(Type::Generic(
                    "List".to_string(),
                    vec![Type::Named("T".to_string())],
                )),
            },
        );

        self.output
            .push_str("  (func $tail_f64 (param $list i32) (result i32)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Load original length\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Check if list is empty\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str("        ;; Return the same empty list\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        return\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Calculate new length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.sub\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Allocate new list: 8 bytes header + (new_length * 8) bytes data\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Write new length\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Write new capacity (same as length)\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Copy elements from original Float64 list (skip first element)\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    ;; destination\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 16\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    ;; source\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    ;; size\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    \n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "tail_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        self.output
            .push_str("  (func $tail_i64 (param $list i32) (result i32)\n");
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    (local $new_length i32)\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Load original length\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Check if list is empty\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str("        ;; Return the same empty list\n");
        self.output.push_str("        local.get $list\n");
        self.output.push_str("        return\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Calculate new length\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.sub\n");
        self.output.push_str("    local.set $new_length\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Allocate new list: 8 bytes header + (new_length * 8) bytes data\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Write new length\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Write new capacity (same as length)\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Copy elements from original Int64 list (skip first element)\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    ;; destination\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 16\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    ;; source\n");
        self.output.push_str("    local.get $new_length\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    ;; size\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    \n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "tail_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        Ok(())
    }

    fn generate_array_functions(&mut self) -> Result<(), CodeGenError> {
        self.output.push_str("\n  ;; Array operation functions\n");

        self.output
            .push_str("  (func $array_bounds_check (param $array i32) (param $index i32)\n");
        self.output
            .push_str("    ;; Array bounds check: index >= length traps\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    i32.load ;; length\n");
        self.output.push_str("    i32.ge_u\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str("        ;; Array index out of bounds - trap\n");
        self.output.push_str("        unreachable\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("  )\n");

        // Array get function
        self.output
            .push_str("  (func $array_get (param $array i32) (param $index i32) (result i32)\n");
        self.output
            .push_str("    ;; Bounds check before reading an Int32-sized element\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    call $array_bounds_check\n");
        self.output
            .push_str("    ;; Calculate element address: array + 8 + (index * 4)\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "array_get".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "array_get".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![
                    Type::Generic("Array".to_string(), vec![Type::Named("T".to_string())]),
                    Type::Named("Int32".to_string()),
                ],
                result: Some(Type::Named("T".to_string())),
            },
        );

        // Float64-specialized array get. Public source calls still use `array_get`.
        self.output.push_str(
            "  (func $array_get_f64 (param $array i32) (param $index i32) (result f64)\n",
        );
        self.output
            .push_str("    ;; Bounds check before reading a Float64 element\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    call $array_bounds_check\n");
        self.output
            .push_str("    ;; Calculate element address: array + 8 + (index * 8)\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    f64.load\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "array_get_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::F64),
            },
        );

        // Int64-specialized array get. Public source calls still use `array_get`.
        self.output.push_str(
            "  (func $array_get_i64 (param $array i32) (param $index i32) (result i64)\n",
        );
        self.output
            .push_str("    ;; Bounds check before reading an Int64 element\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    call $array_bounds_check\n");
        self.output
            .push_str("    ;; Calculate element address: array + 8 + (index * 8)\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i64.load\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "array_get_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I64),
            },
        );

        // Array set function
        self.output.push_str(
            "  (func $array_set (param $array i32) (param $index i32) (param $value i32)\n",
        );
        self.output
            .push_str("    ;; Bounds check before writing an Int32-sized element\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    call $array_bounds_check\n");
        self.output
            .push_str("    ;; Calculate element address: array + 8 + (index * 4)\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $value\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "array_set".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32, WasmType::I32],
                result: None,
            },
        );
        self.function_source_sigs.insert(
            "array_set".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![
                    Type::Generic("Array".to_string(), vec![Type::Named("T".to_string())]),
                    Type::Named("Int32".to_string()),
                    Type::Named("T".to_string()),
                ],
                result: Some(Type::Named("Unit".to_string())),
            },
        );

        // Float64-specialized array set. Public source calls still use `array_set`.
        self.output.push_str(
            "  (func $array_set_f64 (param $array i32) (param $index i32) (param $value f64)\n",
        );
        self.output
            .push_str("    ;; Bounds check before writing a Float64 element\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    call $array_bounds_check\n");
        self.output
            .push_str("    ;; Calculate element address: array + 8 + (index * 8)\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $value\n");
        self.output.push_str("    f64.store\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "array_set_f64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32, WasmType::F64],
                result: None,
            },
        );
        self.function_source_sigs.insert(
            "array_set_f64".to_string(),
            FunctionSourceSig {
                type_params: vec![],
                params: vec![
                    Type::Generic(
                        "Array".to_string(),
                        vec![Type::Named("Float64".to_string())],
                    ),
                    Type::Named("Int32".to_string()),
                    Type::Named("Float64".to_string()),
                ],
                result: Some(Type::Named("Unit".to_string())),
            },
        );

        // Int64-specialized array set. Public source calls still use `array_set`.
        self.output.push_str(
            "  (func $array_set_i64 (param $array i32) (param $index i32) (param $value i64)\n",
        );
        self.output
            .push_str("    ;; Bounds check before writing an Int64 element\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    call $array_bounds_check\n");
        self.output
            .push_str("    ;; Calculate element address: array + 8 + (index * 8)\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $index\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $value\n");
        self.output.push_str("    i64.store\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "array_set_i64".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32, WasmType::I64],
                result: None,
            },
        );
        self.function_source_sigs.insert(
            "array_set_i64".to_string(),
            FunctionSourceSig {
                type_params: vec![],
                params: vec![
                    Type::Generic("Array".to_string(), vec![Type::Named("Int64".to_string())]),
                    Type::Named("Int32".to_string()),
                    Type::Named("Int64".to_string()),
                ],
                result: Some(Type::Named("Unit".to_string())),
            },
        );

        self.output
            .push_str("  (func $array_length (param $array i32) (result i32)\n");
        self.output.push_str("    local.get $array\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "array_length".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: Some(WasmType::I32),
            },
        );
        self.function_source_sigs.insert(
            "array_length".to_string(),
            FunctionSourceSig {
                type_params: vec!["T".to_string()],
                params: vec![Type::Generic(
                    "Array".to_string(),
                    vec![Type::Named("T".to_string())],
                )],
                result: Some(Type::Named("Int32".to_string())),
            },
        );

        Ok(())
    }

    /// Generate temporal cleanup functions for resource management
    fn generate_temporal_cleanup_functions(&mut self) -> Result<(), CodeGenError> {
        self.output
            .push_str("\n  ;; Temporal resource cleanup functions\n");

        // Resource tracking table: each entry is [resource_ptr, cleanup_fn_ptr, next_entry]
        self.output
            .push_str("  (global $resource_list_head (mut i32) (i32.const 0))\n");

        // Register resource for cleanup
        self.output.push_str(
            "  (func $register_resource (param $resource_ptr i32) (param $cleanup_fn i32)\n",
        );
        self.output.push_str("    (local $entry i32)\n");
        self.output
            .push_str("    ;; Allocate 12 bytes for entry: [resource_ptr, cleanup_fn, next]\n");
        self.output.push_str("    i32.const 12\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $entry\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Store resource pointer\n");
        self.output.push_str("    local.get $entry\n");
        self.output.push_str("    local.get $resource_ptr\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Store cleanup function pointer\n");
        self.output.push_str("    local.get $entry\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $cleanup_fn\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Link to existing list head\n");
        self.output.push_str("    local.get $entry\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    global.get $resource_list_head\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Update list head\n");
        self.output.push_str("    local.get $entry\n");
        self.output.push_str("    global.set $resource_list_head\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "register_resource".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: None,
            },
        );

        // Clean up all registered resources (simplified)
        self.output.push_str("  (func $cleanup_resources\n");
        self.output.push_str("    (local $current i32)\n");
        self.output.push_str("    (local $resource_ptr i32)\n");
        self.output.push_str("    (local $cleanup_type i32)\n");
        self.output.push_str("    (local $next i32)\n");
        self.output.push_str("    \n");
        self.output.push_str("    global.get $resource_list_head\n");
        self.output.push_str("    local.set $current\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Iterate through resource list\n");
        self.output.push_str("    (loop $cleanup_loop\n");
        self.output.push_str("      local.get $current\n");
        self.output.push_str("      i32.eqz\n");
        self.output.push_str("      (if\n");
        self.output.push_str("        (then br $cleanup_loop)\n");
        self.output.push_str("      )\n");
        self.output.push_str("      \n");
        self.output.push_str("      ;; Load resource pointer\n");
        self.output.push_str("      local.get $current\n");
        self.output.push_str("      i32.load\n");
        self.output.push_str("      local.set $resource_ptr\n");
        self.output.push_str("      \n");
        self.output
            .push_str("      ;; Load cleanup function type\n");
        self.output.push_str("      local.get $current\n");
        self.output.push_str("      i32.const 4\n");
        self.output.push_str("      i32.add\n");
        self.output.push_str("      i32.load\n");
        self.output.push_str("      local.set $cleanup_type\n");
        self.output.push_str("      \n");
        self.output.push_str("      ;; Load next pointer\n");
        self.output.push_str("      local.get $current\n");
        self.output.push_str("      i32.const 8\n");
        self.output.push_str("      i32.add\n");
        self.output.push_str("      i32.load\n");
        self.output.push_str("      local.set $next\n");
        self.output.push_str("      \n");
        self.output
            .push_str("      ;; Call appropriate cleanup function based on type\n");
        self.output.push_str("      local.get $cleanup_type\n");
        self.output.push_str("      i32.const 1\n");
        self.output.push_str("      i32.eq\n");
        self.output.push_str("      (if\n");
        self.output.push_str("        (then\n");
        self.output.push_str("          local.get $resource_ptr\n");
        self.output.push_str("          call $cleanup_file\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("      \n");
        self.output.push_str("      local.get $cleanup_type\n");
        self.output.push_str("      i32.const 2\n");
        self.output.push_str("      i32.eq\n");
        self.output.push_str("      (if\n");
        self.output.push_str("        (then\n");
        self.output.push_str("          local.get $resource_ptr\n");
        self.output.push_str("          call $cleanup_database\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("      \n");
        self.output.push_str("      local.get $cleanup_type\n");
        self.output.push_str("      i32.const 3\n");
        self.output.push_str("      i32.eq\n");
        self.output.push_str("      (if\n");
        self.output.push_str("        (then\n");
        self.output.push_str("          local.get $resource_ptr\n");
        self.output
            .push_str("          call $cleanup_transaction\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("      \n");
        self.output.push_str("      ;; Move to next entry\n");
        self.output.push_str("      local.get $next\n");
        self.output.push_str("      local.set $current\n");
        self.output.push_str("      br $cleanup_loop\n");
        self.output.push_str("    )\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Clear the resource list\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    global.set $resource_list_head\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "cleanup_resources".to_string(),
            FunctionSig {
                _params: vec![],
                result: None,
            },
        );

        // Generate common resource cleanup functions
        self.generate_common_cleanup_functions()?;
        Ok(())
    }

    /// Generate cleanup functions for common resource types
    fn generate_common_cleanup_functions(&mut self) -> Result<(), CodeGenError> {
        // File handle cleanup
        self.output.push_str("  ;; File handle cleanup function\n");
        self.output
            .push_str("  (func $cleanup_file (param $file_ptr i32)\n");
        self.output
            .push_str("    ;; Close file handle (simplified - would call WASI fd_close)\n");
        self.output.push_str("    local.get $file_ptr\n");
        self.output
            .push_str("    i32.load  ;; Load file handle from first field\n");
        self.output
            .push_str("    ;; call $wasi_close  ;; Would call actual WASI close\n");
        self.output
            .push_str("    drop      ;; For now, just drop the handle\n");
        self.output.push_str("  )\n");

        // Database connection cleanup
        self.output
            .push_str("  ;; Database connection cleanup function\n");
        self.output
            .push_str("  (func $cleanup_database (param $db_ptr i32)\n");
        self.output
            .push_str("    ;; Close database connection (simplified)\n");
        self.output.push_str("    local.get $db_ptr\n");
        self.output
            .push_str("    i32.load  ;; Load connection handle\n");
        self.output
            .push_str("    ;; call $db_close  ;; Would call actual database close\n");
        self.output
            .push_str("    drop      ;; For now, just drop the handle\n");
        self.output.push_str("  )\n");

        // Transaction cleanup
        self.output.push_str("  ;; Transaction cleanup function\n");
        self.output
            .push_str("  (func $cleanup_transaction (param $tx_ptr i32)\n");
        self.output
            .push_str("    ;; Rollback transaction if not committed\n");
        self.output.push_str("    local.get $tx_ptr\n");
        self.output
            .push_str("    i32.const 8  ;; Offset to txId field\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.load\n");
        self.output
            .push_str("    ;; call $tx_rollback  ;; Would call actual transaction rollback\n");
        self.output.push_str("    drop\n");
        self.output.push_str("  )\n");

        // Register cleanup functions in the mapping
        self.cleanup_functions
            .insert("File".to_string(), "cleanup_file".to_string());
        self.cleanup_functions
            .insert("Database".to_string(), "cleanup_database".to_string());
        self.cleanup_functions
            .insert("Transaction".to_string(), "cleanup_transaction".to_string());

        // Add function signatures for cleanup functions
        self.functions.insert(
            "cleanup_file".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: None,
            },
        );

        self.functions.insert(
            "cleanup_database".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: None,
            },
        );

        self.functions.insert(
            "cleanup_transaction".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32],
                result: None,
            },
        );

        Ok(())
    }

    fn collect_strings(&mut self, program: &Program) -> Result<(), CodeGenError> {
        for decl in &program.declarations {
            match Self::decl_codegen_item(decl) {
                TopDecl::Function(func) => {
                    self.collect_strings_from_block(&func.body)?;
                }
                TopDecl::Binding(val) => {
                    self.collect_strings_from_expr(&val.value)?;
                }
                TopDecl::Record(_record) => {
                    // Records don't have methods in the current AST
                }
                TopDecl::Enum(_) => {
                    // Enum declarations contain type metadata only.
                }
                TopDecl::Impl(impl_block) => {
                    for func in &impl_block.functions {
                        self.collect_strings_from_block(&func.body)?;
                    }
                }
                TopDecl::Takes(takes) => {
                    for func in &takes.functions {
                        self.collect_strings_from_block(&func.body)?;
                    }
                }
                TopDecl::Form(_) => {
                    // Forms contain signatures only.
                }
                TopDecl::Export(_) => {
                    // Not yet implemented
                }
                TopDecl::Context(_) => {
                    // Not yet implemented
                }
            }
        }
        Ok(())
    }

    fn next_string_memory_offset(offset: u32, byte_len: usize) -> Result<u32, CodeGenError> {
        let byte_len = u32::try_from(byte_len).map_err(|_| {
            CodeGenError::UnsupportedFeature(
                "string literal exceeds the WebAssembly linear-memory address space".to_string(),
            )
        })?;
        let end = offset
            .checked_add(4)
            .and_then(|value| value.checked_add(byte_len))
            .and_then(|value| value.checked_add(3))
            .ok_or_else(|| {
                CodeGenError::UnsupportedFeature(
                    "static string data exceeds the WebAssembly linear-memory address space"
                        .to_string(),
                )
            })?;
        Ok(end & !3)
    }

    fn intern_string_literal(&mut self, s: &str) -> Result<(), CodeGenError> {
        if !self.string_offsets.contains_key(s) {
            let offset = self.next_mem_offset;
            let next_mem_offset = Self::next_string_memory_offset(offset, s.len())?;
            self.string_offsets.insert(s.to_string(), offset);
            self.strings.push(s.to_string());
            self.next_mem_offset = next_mem_offset;
        }
        Ok(())
    }

    fn collect_display_runtime_strings(&mut self) -> Result<(), CodeGenError> {
        for value in ["true", "false", "()", "NaN", "Infinity", "-Infinity"] {
            self.intern_string_literal(value)?;
        }
        Ok(())
    }

    fn collect_strings_from_block(&mut self, block: &BlockExpr) -> Result<(), CodeGenError> {
        for stmt in &block.statements {
            match stmt {
                Stmt::Binding(bind) => {
                    self.collect_strings_from_expr(&bind.value)?;
                }
                Stmt::Assignment(assign) => {
                    self.collect_strings_from_expr(&assign.value)?;
                }
                Stmt::Expr(expr) => {
                    self.collect_strings_from_expr(expr)?;
                }
            }
        }

        if let Some(expr) = &block.expr {
            self.collect_strings_from_expr(expr)?;
        }

        Ok(())
    }

    fn collect_strings_from_expr(&mut self, expr: &Expr) -> Result<(), CodeGenError> {
        match &expr.kind {
            ExprKind::StringLit(s) => {
                self.intern_string_literal(s)?;
            }
            ExprKind::Block(block) => {
                self.collect_strings_from_block(block)?;
            }
            ExprKind::Call(call) => {
                self.collect_strings_from_expr(&call.function)?;
                for arg in &call.args {
                    self.collect_strings_from_expr(arg)?;
                }
            }
            ExprKind::Binary(binary) => {
                self.collect_strings_from_expr(&binary.left)?;
                self.collect_strings_from_expr(&binary.right)?;
            }
            ExprKind::Unary(unary) => {
                self.collect_strings_from_expr(&unary.expr)?;
            }
            ExprKind::Cast(cast) => {
                self.collect_strings_from_expr(&cast.expr)?;
            }
            ExprKind::Pipe(pipe) => {
                self.collect_strings_from_expr(&pipe.expr)?;
                if let PipeTarget::Expr(target) = &pipe.target {
                    self.collect_strings_from_expr(target)?;
                }
            }
            ExprKind::RecordLit(record) => {
                for field in &record.fields {
                    match field {
                        FieldInit::Field { value, .. } => {
                            self.collect_strings_from_expr(value)?;
                        }
                        FieldInit::Spread(expr) => {
                            self.collect_strings_from_expr(expr)?;
                        }
                    }
                }
            }
            ExprKind::FieldAccess(expr, _) => {
                self.collect_strings_from_expr(expr)?;
            }
            ExprKind::ListLit(items) => {
                for item in items {
                    self.collect_strings_from_expr(item)?;
                }
            }
            ExprKind::ArrayLit(items) => {
                for item in items {
                    self.collect_strings_from_expr(item)?;
                }
            }
            ExprKind::RangeLit(range) => {
                self.collect_strings_from_expr(&range.start)?;
                self.collect_strings_from_expr(&range.end)?;
            }
            ExprKind::Match(match_expr) => {
                self.collect_strings_from_expr(&match_expr.expr)?;
                for arm in &match_expr.arms {
                    self.collect_strings_from_pattern(&arm.pattern)?;
                    self.collect_strings_from_block(&arm.body)?;
                }
            }
            ExprKind::Then(then) => {
                self.collect_strings_from_expr(&then.condition)?;
                self.collect_strings_from_block(&then.then_block)?;
                for (cond, block) in &then.else_ifs {
                    self.collect_strings_from_expr(cond)?;
                    self.collect_strings_from_block(block)?;
                }
                if let Some(block) = &then.else_block {
                    self.collect_strings_from_block(block)?;
                }
            }
            ExprKind::While(while_expr) => {
                self.collect_strings_from_expr(&while_expr.condition)?;
                self.collect_strings_from_block(&while_expr.body)?;
            }
            ExprKind::With(with) => {
                for binding in &with.bindings {
                    match binding {
                        FieldInit::Field { value, .. } => {
                            self.collect_strings_from_expr(value)?;
                        }
                        FieldInit::Spread(expr) => {
                            self.collect_strings_from_expr(expr)?;
                        }
                    }
                }
                self.collect_strings_from_block(&with.body)?;
            }
            ExprKind::WithLifetime(with_lifetime) => {
                self.collect_strings_from_block(&with_lifetime.body)?;
            }
            ExprKind::Await(_) | ExprKind::Spawn(_) => {
                // No strings in await/spawn expressions themselves
            }
            ExprKind::Clone(clone) => {
                self.collect_strings_from_expr(&clone.base)?;
                for field in &clone.updates.fields {
                    match field {
                        FieldInit::Field { value, .. } => {
                            self.collect_strings_from_expr(value)?;
                        }
                        FieldInit::Spread(expr) => {
                            self.collect_strings_from_expr(expr)?;
                        }
                    }
                }
            }
            ExprKind::Freeze(expr) => {
                self.collect_strings_from_expr(expr)?;
            }
            ExprKind::Lambda(lambda) => {
                self.collect_strings_from_expr(&lambda.body)?;
            }
            ExprKind::Return(Some(inner)) => {
                self.collect_strings_from_expr(inner)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn collect_strings_from_pattern(&mut self, pattern: &Pattern) -> Result<(), CodeGenError> {
        match pattern {
            Pattern::Literal(Literal::String(s)) => {
                self.intern_string_literal(s)?;
            }
            Pattern::Record(_, fields) => {
                for (_, pattern) in fields {
                    self.collect_strings_from_pattern(pattern)?;
                }
            }
            Pattern::RecordDestruct { fields, .. } => {
                for (_, pattern) in fields {
                    self.collect_strings_from_pattern(pattern)?;
                }
            }
            Pattern::Some(inner) | Pattern::Ok(inner) | Pattern::Err(inner) => {
                self.collect_strings_from_pattern(inner)?;
            }
            Pattern::EnumVariant {
                payload: Some(inner),
                ..
            } => {
                self.collect_strings_from_pattern(inner)?;
            }
            Pattern::ListCons(head, tail) => {
                self.collect_strings_from_pattern(head)?;
                self.collect_strings_from_pattern(tail)?;
            }
            Pattern::ListExact(patterns) => {
                for pattern in patterns {
                    self.collect_strings_from_pattern(pattern)?;
                }
            }
            Pattern::Wildcard
            | Pattern::Ident(_)
            | Pattern::Literal(_)
            | Pattern::None
            | Pattern::EnumVariant { payload: None, .. }
            | Pattern::EmptyList => {}
        }

        Ok(())
    }

    fn register_checked_function_signature(
        &mut self,
        func: &FunDecl,
        checked: &CheckedFunctionIr,
    ) -> Result<(), CodeGenError> {
        let type_params = checked
            .lowering
            .declared_type_params
            .iter()
            .map(|name| name.strip_prefix('~').unwrap_or(name).to_string())
            .collect::<Vec<_>>();
        let params = checked
            .params
            .iter()
            .map(|param| Self::checked_param_wasm_type(param.repr, &func.name, &param.name))
            .collect::<Result<Vec<_>, _>>()?;
        let source_params = checked
            .params
            .iter()
            .map(|param| Self::source_type_from_final(&param.final_type, &func.name))
            .collect::<Result<Vec<_>, _>>()?;
        let source_result = Self::source_type_from_final(&checked.return_type, &func.name)?;
        let result = Self::checked_result_wasm_type(checked.return_repr, &func.name)?;

        self.functions.insert(
            func.name.clone(),
            FunctionSig {
                _params: params,
                result,
            },
        );
        self.function_source_sigs.insert(
            func.name.clone(),
            FunctionSourceSig {
                type_params,
                params: source_params,
                result: Some(source_result),
            },
        );
        self.function_host_abis.insert(
            func.name.clone(),
            CheckedHostFunctionAbi {
                params: checked.lowering.param_host_abis.clone(),
                result: checked.lowering.return_host_abi.clone(),
            },
        );
        self.function_decls.insert(func.name.clone(), func.clone());

        Ok(())
    }

    fn checked_param_wasm_type(
        repr: ValueRepr,
        _function: &str,
        _parameter: &str,
    ) -> Result<WasmType, CodeGenError> {
        let wasm_type = match repr {
            // The current call convention materializes Unit arguments as
            // `i32.const 0`; preserving that convention keeps body lowering
            // and call lowering unchanged during the signature migration.
            ValueRepr::Unit | ValueRepr::Scalar(ScalarRepr::I32) => WasmType::I32,
            ValueRepr::Scalar(ScalarRepr::I64) => WasmType::I64,
            ValueRepr::Scalar(ScalarRepr::F64) => WasmType::F64,
            ValueRepr::Ref(_) | ValueRepr::Closure { .. } => WasmType::I32,
        };
        Ok(wasm_type)
    }

    fn checked_result_wasm_type(
        repr: ValueRepr,
        _function: &str,
    ) -> Result<Option<WasmType>, CodeGenError> {
        let result = match repr {
            ValueRepr::Unit => None,
            ValueRepr::Scalar(ScalarRepr::I32) => Some(WasmType::I32),
            ValueRepr::Scalar(ScalarRepr::I64) => Some(WasmType::I64),
            ValueRepr::Scalar(ScalarRepr::F64) => Some(WasmType::F64),
            ValueRepr::Ref(_) | ValueRepr::Closure { .. } => Some(WasmType::I32),
        };
        Ok(result)
    }

    fn source_type_from_final(ty: &FinalType, function: &str) -> Result<Type, CodeGenError> {
        Self::source_type_from_checked(ty.as_typed_type()).map_err(|detail| {
            CodeGenError::InvalidCheckedIr(format!(
                "function '{}' checked type cannot be represented for code generation: {}",
                function, detail
            ))
        })
    }

    /// The checker's recorded type for `expr` as a source type, or the reason
    /// there is none. Nothing here guesses: every miss is reported, and the
    /// caller decides what a miss means.
    fn checked_expr_source_type_lookup(&self, expr: &Expr) -> Result<Type, CheckedExprTypeMiss> {
        let Some(table) = self.checked_expr_types.as_ref() else {
            return Err(CheckedExprTypeMiss::NoTable);
        };
        if expr.id == NodeId::DUMMY {
            return Err(CheckedExprTypeMiss::DummyId);
        }
        let Some(fact) = table.get(&expr.id) else {
            return Err(CheckedExprTypeMiss::NoFact);
        };
        if !fact.is_monomorphic() {
            return self.checked_expr_source_type_substituted(expr);
        }
        Self::source_type_from_checked(fact.as_typed_type())
            .map_err(CheckedExprTypeMiss::ConversionFailed)
    }

    /// The fact for a node of a generic function body, read through the
    /// substitution of the specialization being generated. The innermost
    /// scope whose body contains the node's id is the only one consulted, so a
    /// substitution is never applied to nodes of another function even when
    /// both use the same type parameter names. No scope, no fact, or an
    /// unresolved result is a miss.
    fn checked_expr_source_type_substituted(
        &self,
        expr: &Expr,
    ) -> Result<Type, CheckedExprTypeMiss> {
        let Some(table) = self.checked_expr_types.as_ref() else {
            return Err(CheckedExprTypeMiss::NoTable);
        };
        if expr.id == NodeId::DUMMY {
            return Err(CheckedExprTypeMiss::DummyId);
        }
        let Some(fact) = table.get(&expr.id) else {
            return Err(CheckedExprTypeMiss::NoFact);
        };
        let Some(scope) = self
            .generic_body_scopes
            .iter()
            .rev()
            .find(|scope| scope.node_range.0 <= expr.id && expr.id <= scope.node_range.1)
        else {
            return Err(CheckedExprTypeMiss::NotMonomorphic);
        };
        let generic = Self::source_type_from_checked(fact.as_typed_type())
            .map_err(CheckedExprTypeMiss::ConversionFailed)?;
        let concrete =
            Self::substitute_source_type_params(&generic, &scope.type_params, &scope.substitution)
                .ok_or(CheckedExprTypeMiss::SubstitutionFailed)?;
        if Self::source_type_mentions_any(&concrete, &scope.type_params) {
            return Err(CheckedExprTypeMiss::SubstitutionFailed);
        }
        Ok(concrete)
    }

    fn source_type_mentions_any(ty: &Type, names: &[String]) -> bool {
        match ty {
            Type::Named(name) | Type::Temporal(name, _) => names.iter().any(|n| n == name),
            Type::Generic(name, params) => {
                names.iter().any(|n| n == name)
                    || params
                        .iter()
                        .any(|p| Self::source_type_mentions_any(p, names))
            }
            Type::Function(params, ret) => {
                params
                    .iter()
                    .any(|p| Self::source_type_mentions_any(p, names))
                    || Self::source_type_mentions_any(ret, names)
            }
        }
    }

    /// `Some` only when a monomorphic checker fact exists for this exact node
    /// and converts to a source type. Returns `None` on the legacy path, for
    /// synthesized (dummy-id) nodes, for expressions without a recorded fact,
    /// and for generic types.
    fn checked_expr_source_type(&self, expr: &Expr) -> Option<Type> {
        self.checked_expr_source_type_lookup(expr).ok()
    }

    fn source_type_from_checked(ty: &TypedType) -> Result<Type, &'static str> {
        match ty {
            TypedType::Int32 => Ok(Type::Named("Int32".to_string())),
            TypedType::Int64 => Ok(Type::Named("Int64".to_string())),
            TypedType::Float64 => Ok(Type::Named("Float64".to_string())),
            TypedType::Boolean => Ok(Type::Named("Boolean".to_string())),
            TypedType::String => Ok(Type::Named("String".to_string())),
            TypedType::Char => Ok(Type::Named("Char".to_string())),
            TypedType::Unit => Ok(Type::Named("Unit".to_string())),
            TypedType::Record {
                name, type_args, ..
            } => {
                if type_args.is_empty() {
                    Ok(Type::Named(name.clone()))
                } else {
                    Ok(Type::Generic(
                        name.clone(),
                        type_args
                            .iter()
                            .map(Self::source_type_from_checked)
                            .collect::<Result<Vec<_>, _>>()?,
                    ))
                }
            }
            TypedType::Enum { name } => Ok(Type::Named(name.clone())),
            TypedType::Function {
                params,
                return_type,
            } => Ok(Type::Function(
                params
                    .iter()
                    .map(Self::source_type_from_checked)
                    .collect::<Result<Vec<_>, _>>()?,
                Box::new(Self::source_type_from_checked(return_type)?),
            )),
            TypedType::Option(inner) => Ok(Type::Generic(
                "Option".to_string(),
                vec![Self::source_type_from_checked(inner)?],
            )),
            TypedType::Result(ok, err) => Ok(Type::Generic(
                "Result".to_string(),
                vec![
                    Self::source_type_from_checked(ok)?,
                    Self::source_type_from_checked(err)?,
                ],
            )),
            TypedType::List(inner) => Ok(Type::Generic(
                "List".to_string(),
                vec![Self::source_type_from_checked(inner)?],
            )),
            TypedType::Array(inner, ArrayLength::Known(length)) => Ok(Type::Generic(
                "Array".to_string(),
                vec![
                    Self::source_type_from_checked(inner)?,
                    Type::Named(length.to_string()),
                ],
            )),
            TypedType::Array(_, ArrayLength::AnyInternal) => {
                Err("an array length is still internal-only")
            }
            TypedType::TypeParam(name) => Ok(Type::Named(name.clone())),
            TypedType::Temporal {
                base_type,
                temporals,
            } => {
                let Type::Named(name) = Self::source_type_from_checked(base_type)? else {
                    return Err("a temporal base type is not source-representable");
                };
                Ok(Type::Temporal(name, temporals.clone()))
            }
            TypedType::InferVar(_) | TypedType::Projection { .. } => {
                Err("an inference-only type reached code generation")
            }
        }
    }

    fn register_function_signature(&mut self, func: &FunDecl) -> Result<(), CodeGenError> {
        let type_params: Vec<String> = func
            .type_params
            .iter()
            .map(|param| param.name.clone())
            .collect();
        let params: Vec<WasmType> = func
            .params
            .iter()
            .map(|param| self.convert_signature_type(&param.ty, &type_params))
            .collect::<Result<Vec<_>, _>>()?;

        let source_result = if let Some(return_type) = &func.return_type {
            Some(return_type.clone())
        } else {
            self.infer_function_body_source_type(func)
        };

        let result = if let Some(return_type) = &func.return_type {
            self.convert_signature_result_type(return_type, &type_params)?
        } else if let Some(source_result) = &source_result {
            self.convert_signature_result_type(source_result, &type_params)?
        } else if func.body.expr.is_some() {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "function '{}' return ABI requires a return type annotation or inferable body source type",
                func.name
            )));
        } else {
            None
        };

        self.functions.insert(
            func.name.clone(),
            FunctionSig {
                _params: params,
                result,
            },
        );

        self.function_source_sigs.insert(
            func.name.clone(),
            FunctionSourceSig {
                type_params,
                params: func.params.iter().map(|param| param.ty.clone()).collect(),
                result: source_result,
            },
        );
        self.function_decls.insert(func.name.clone(), func.clone());

        Ok(())
    }

    fn infer_function_body_source_type(&mut self, func: &FunDecl) -> Option<Type> {
        let parameter_bindings = func
            .params
            .iter()
            .map(|param| (param.name.clone(), param.ty.clone()))
            .collect();
        self.push_signature_source_scope(parameter_bindings);

        let result = self
            .infer_block_source_type_for_signature(&func.body)
            .or_else(|| self.infer_return_source_type_in_block_for_signature(&func.body));
        self.pop_signature_source_scope();
        result
    }

    fn infer_return_source_type_in_block_for_signature(
        &mut self,
        block: &BlockExpr,
    ) -> Option<Type> {
        let mut ty = None;
        for stmt in &block.statements {
            match stmt {
                Stmt::Binding(bind) => {
                    let value_ty = bind
                        .type_annotation
                        .clone()
                        .or_else(|| self.infer_expr_source_type_for_signature(&bind.value));
                    ty = Self::merge_source_types(
                        ty,
                        self.infer_return_source_type_in_expr_for_signature(&bind.value),
                    );
                    self.bind_pattern_source_types_for_signature(&bind.pattern, value_ty.as_ref());
                    let mut names = HashSet::new();
                    self.collect_pattern_bindings_for_codegen(&bind.pattern, &mut names);
                    if let Some(active) = self.active_local_bindings.last_mut() {
                        active.extend(names);
                    }
                }
                Stmt::Assignment(assign) => {
                    ty = Self::merge_source_types(
                        ty,
                        self.infer_return_source_type_in_expr_for_signature(&assign.value),
                    );
                }
                Stmt::Expr(expr) => {
                    ty = Self::merge_source_types(
                        ty,
                        self.infer_return_source_type_in_expr_for_signature(expr),
                    );
                }
            }
        }
        if let Some(expr) = &block.expr {
            ty = Self::merge_source_types(
                ty,
                self.infer_return_source_type_in_expr_for_signature(expr),
            );
        }
        ty
    }

    fn infer_return_source_type_in_expr_for_signature(&mut self, expr: &Expr) -> Option<Type> {
        match &expr.kind {
            ExprKind::Return(Some(inner)) => self.infer_expr_source_type_for_signature(inner),
            ExprKind::Return(None) => Some(Type::Named("Unit".to_string())),
            ExprKind::Block(block) => {
                self.push_signature_source_scope(HashMap::new());
                let ty = self.infer_return_source_type_in_block_for_signature(block);
                self.pop_signature_source_scope();
                ty
            }
            ExprKind::Then(then) => {
                let mut ty = self.infer_return_source_type_in_expr_for_signature(&then.condition);
                self.push_signature_source_scope(HashMap::new());
                ty = Self::merge_source_types(
                    ty,
                    self.infer_return_source_type_in_block_for_signature(&then.then_block),
                );
                self.pop_signature_source_scope();
                for (cond, block) in &then.else_ifs {
                    ty = Self::merge_source_types(
                        ty,
                        self.infer_return_source_type_in_expr_for_signature(cond),
                    );
                    self.push_signature_source_scope(HashMap::new());
                    ty = Self::merge_source_types(
                        ty,
                        self.infer_return_source_type_in_block_for_signature(block),
                    );
                    self.pop_signature_source_scope();
                }
                if let Some(block) = &then.else_block {
                    self.push_signature_source_scope(HashMap::new());
                    ty = Self::merge_source_types(
                        ty,
                        self.infer_return_source_type_in_block_for_signature(block),
                    );
                    self.pop_signature_source_scope();
                }
                ty
            }
            ExprKind::Match(match_expr) => {
                let scrutinee_ty = self.infer_expr_source_type_for_signature(&match_expr.expr);
                let mut ty = self.infer_return_source_type_in_expr_for_signature(&match_expr.expr);
                for arm in &match_expr.arms {
                    self.push_signature_source_scope(HashMap::new());
                    self.bind_pattern_source_types_for_signature(
                        &arm.pattern,
                        scrutinee_ty.as_ref(),
                    );
                    let mut names = HashSet::new();
                    self.collect_pattern_bindings_for_codegen(&arm.pattern, &mut names);
                    if let Some(active) = self.active_local_bindings.last_mut() {
                        active.extend(names);
                    }
                    ty = Self::merge_source_types(
                        ty,
                        self.infer_return_source_type_in_block_for_signature(&arm.body),
                    );
                    self.pop_signature_source_scope();
                }
                ty
            }
            ExprKind::While(while_expr) => {
                let cond_ty =
                    self.infer_return_source_type_in_expr_for_signature(&while_expr.condition);
                self.push_signature_source_scope(HashMap::new());
                let body_ty =
                    self.infer_return_source_type_in_block_for_signature(&while_expr.body);
                self.pop_signature_source_scope();
                Self::merge_source_types(cond_ty, body_ty)
            }
            ExprKind::With(with) => {
                let bindings = self.context_source_bindings(with, &HashMap::new());
                self.push_signature_source_scope(bindings);
                let ty = self.infer_return_source_type_in_block_for_signature(&with.body);
                self.pop_signature_source_scope();
                ty
            }
            ExprKind::WithLifetime(wl) => {
                self.push_signature_source_scope(HashMap::new());
                let ty = self.infer_return_source_type_in_block_for_signature(&wl.body);
                self.pop_signature_source_scope();
                ty
            }
            _ => None,
        }
    }

    fn push_signature_source_scope(&mut self, bindings: HashMap<String, Type>) {
        let active = bindings.keys().cloned().collect();
        self.local_source_types.push(bindings);
        self.active_local_bindings.push(active);
    }

    fn pop_signature_source_scope(&mut self) {
        self.local_source_types.pop();
        self.active_local_bindings.pop();
    }

    fn infer_block_source_type_for_signature(&mut self, block: &BlockExpr) -> Option<Type> {
        if Self::block_diverges_codegen(block) {
            return None;
        }
        for stmt in &block.statements {
            if let Stmt::Binding(bind) = stmt {
                let value_ty = bind
                    .type_annotation
                    .clone()
                    .or_else(|| self.infer_expr_source_type_for_signature(&bind.value));
                self.bind_pattern_source_types_for_signature(&bind.pattern, value_ty.as_ref());
                let mut names = HashSet::new();
                self.collect_pattern_bindings_for_codegen(&bind.pattern, &mut names);
                if let Some(active) = self.active_local_bindings.last_mut() {
                    active.extend(names);
                }
            }
        }

        if let Some(expr) = &block.expr {
            return self.infer_expr_source_type_for_signature(expr);
        }

        match block.statements.last() {
            Some(Stmt::Expr(expr)) => self.infer_expr_source_type_for_signature(expr),
            _ => None,
        }
    }

    fn infer_expr_source_type_for_signature(&mut self, expr: &Expr) -> Option<Type> {
        match &expr.kind {
            ExprKind::Block(block) => {
                self.push_signature_source_scope(HashMap::new());
                let ty = self.infer_block_source_type_for_signature(block);
                self.pop_signature_source_scope();
                ty
            }
            ExprKind::Then(then) => {
                let mut ty = None;

                self.push_signature_source_scope(HashMap::new());
                ty = Self::merge_source_types(
                    ty,
                    self.infer_block_source_type_for_signature(&then.then_block),
                );
                self.pop_signature_source_scope();

                for (_, block) in &then.else_ifs {
                    self.push_signature_source_scope(HashMap::new());
                    ty = Self::merge_source_types(
                        ty,
                        self.infer_block_source_type_for_signature(block),
                    );
                    self.pop_signature_source_scope();
                }

                if let Some(block) = &then.else_block {
                    self.push_signature_source_scope(HashMap::new());
                    ty = Self::merge_source_types(
                        ty,
                        self.infer_block_source_type_for_signature(block),
                    );
                    self.pop_signature_source_scope();
                }

                ty
            }
            ExprKind::Match(match_expr) => {
                let scrutinee_ty = self.infer_expr_source_type_for_signature(&match_expr.expr);
                let mut ty = None;

                for arm in &match_expr.arms {
                    self.push_signature_source_scope(HashMap::new());
                    self.bind_pattern_source_types_for_signature(
                        &arm.pattern,
                        scrutinee_ty.as_ref(),
                    );
                    let mut names = HashSet::new();
                    self.collect_pattern_bindings_for_codegen(&arm.pattern, &mut names);
                    if let Some(active) = self.active_local_bindings.last_mut() {
                        active.extend(names);
                    }
                    ty = Self::merge_source_types(
                        ty,
                        self.infer_block_source_type_for_signature(&arm.body),
                    );
                    self.pop_signature_source_scope();
                }

                ty
            }
            ExprKind::With(with) => {
                let bindings = self.context_source_bindings(with, &HashMap::new());
                self.push_signature_source_scope(bindings);
                let ty = self.infer_block_source_type_for_signature(&with.body);
                self.pop_signature_source_scope();
                ty
            }
            _ => self.infer_expr_source_type(expr),
        }
    }

    fn bind_pattern_source_types_for_signature(
        &mut self,
        pattern: &Pattern,
        value_ty: Option<&Type>,
    ) {
        match pattern {
            Pattern::Ident(name) => {
                if let Some(ty) = value_ty {
                    self.set_local_source_type(name, ty.clone());
                }
            }
            Pattern::Record(record_name, fields) => {
                self.bind_record_pattern_source_types_for_signature(record_name, fields, None);
            }
            Pattern::RecordDestruct {
                type_name,
                fields,
                rest,
            } => {
                self.bind_record_pattern_source_types_for_signature(
                    type_name,
                    fields,
                    rest.as_ref(),
                );
            }
            Pattern::Some(inner) => {
                let payload_ty = self.variant_payload_type(value_ty, "Some").cloned();
                self.bind_pattern_source_types_for_signature(inner, payload_ty.as_ref());
            }
            Pattern::Ok(inner) => {
                let payload_ty = self.variant_payload_type(value_ty, "Ok").cloned();
                self.bind_pattern_source_types_for_signature(inner, payload_ty.as_ref());
            }
            Pattern::Err(inner) => {
                let payload_ty = self.variant_payload_type(value_ty, "Err").cloned();
                self.bind_pattern_source_types_for_signature(inner, payload_ty.as_ref());
            }
            Pattern::EnumVariant {
                enum_name,
                variant_name,
                payload: Some(inner),
            } => {
                let payload_ty = self
                    .enum_variant_payload_type(enum_name, variant_name)
                    .cloned();
                self.bind_pattern_source_types_for_signature(inner, payload_ty.as_ref());
            }
            Pattern::ListCons(head, tail) => {
                let element_ty = match value_ty {
                    Some(Type::Generic(name, params)) if name == "List" => params.first().cloned(),
                    _ => None,
                };
                self.bind_pattern_source_types_for_signature(head, element_ty.as_ref());
                self.bind_pattern_source_types_for_signature(tail, value_ty);
            }
            Pattern::ListExact(patterns) => {
                let element_ty = match value_ty {
                    Some(Type::Generic(name, params)) if name == "List" => params.first().cloned(),
                    _ => None,
                };
                for pattern in patterns {
                    self.bind_pattern_source_types_for_signature(pattern, element_ty.as_ref());
                }
            }
            Pattern::Wildcard
            | Pattern::Literal(_)
            | Pattern::None
            | Pattern::EnumVariant { payload: None, .. }
            | Pattern::EmptyList => {}
        }
    }

    fn bind_record_pattern_source_types_for_signature(
        &mut self,
        record_name: &str,
        fields: &[(String, Pattern)],
        rest: Option<&String>,
    ) {
        for (field_name, field_pattern) in fields {
            let field_ty = self.record_field_type(record_name, field_name).cloned();
            self.bind_pattern_source_types_for_signature(field_pattern, field_ty.as_ref());
        }

        if let Some(rest_name) = rest {
            if rest_name != "_" {
                if let Ok(residual_name) =
                    self.ensure_residual_record_definition(record_name, fields)
                {
                    self.set_local_source_type(rest_name, Type::Named(residual_name));
                }
            }
        }
    }

    fn register_record_methods(&mut self, _record: &RecordDecl) -> Result<(), CodeGenError> {
        // Records don't have methods in the current AST
        Ok(())
    }

    fn register_builtin_display_surface(&mut self) -> Result<(), CodeGenError> {
        let display_signature = FunctionSourceSig {
            type_params: vec![],
            params: vec![Type::Named("Self".to_string())],
            result: Some(Type::Named("String".to_string())),
        };
        self.forms
            .entry("Display".to_string())
            .or_default()
            .insert("display".to_string(), display_signature);

        for target in [
            "String", "Int32", "Int64", "Float64", "Boolean", "Char", "Unit",
        ] {
            let function_name = Self::form_method_function_name("Display", target, "display");
            let source_type = Type::Named(target.to_string());
            let wasm_type = self.convert_type(&source_type)?;
            self.functions.insert(
                function_name.clone(),
                FunctionSig {
                    _params: vec![wasm_type],
                    result: Some(WasmType::I32),
                },
            );
            self.function_source_sigs.insert(
                function_name.clone(),
                FunctionSourceSig {
                    type_params: vec![],
                    params: vec![source_type],
                    result: Some(Type::Named("String".to_string())),
                },
            );
            self.form_adoptions
                .entry(target.to_string())
                .or_default()
                .entry("display".to_string())
                .or_default()
                .push(FormAdoption {
                    form_name: "Display".to_string(),
                    function_name,
                });
        }

        Ok(())
    }

    fn register_form_definition(&mut self, form: &FormDecl) -> Result<(), CodeGenError> {
        if form.name == "Container" {
            return Err(CodeGenError::UnsupportedFeature(
                "Container is a compiler-internal form and cannot be declared by source programs"
                    .to_string(),
            ));
        }
        if self.forms.contains_key(&form.name) {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Duplicate or reserved form '{}'",
                form.name
            )));
        }

        let mut methods = HashMap::new();
        for method in &form.methods {
            if methods
                .insert(
                    method.name.clone(),
                    FunctionSourceSig {
                        type_params: vec![],
                        params: method.params.iter().map(|param| param.ty.clone()).collect(),
                        result: Some(method.return_type.clone()),
                    },
                )
                .is_some()
            {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "Duplicate member '{}' in form '{}'",
                    method.name, form.name
                )));
            }
        }
        self.forms.insert(form.name.clone(), methods);
        Ok(())
    }

    fn encode_symbol_component(component: &str) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";

        let mut encoded = String::with_capacity(component.len() * 2);
        for byte in component.as_bytes() {
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
        encoded
    }

    fn form_method_function_name(form_name: &str, target: &str, member: &str) -> String {
        // `@` cannot occur in source identifiers or module-qualified source
        // names. Each component is also encoded independently, so adoption
        // symbols are disjoint from source functions and injective across all
        // (form, target, member) component boundaries.
        format!(
            "__restrict_form@{}@{}@{}",
            Self::encode_symbol_component(form_name),
            Self::encode_symbol_component(target),
            Self::encode_symbol_component(member)
        )
    }

    fn takes_codegen_decl(&self, takes: &TakesDecl, func: &FunDecl) -> FunDecl {
        let mut method = func.clone();
        method.name = Self::form_method_function_name(&takes.form_name, &takes.target, &func.name);
        if let Some(first_param) = method.params.first_mut() {
            if first_param.name == "self" {
                first_param.ty = Type::Named(takes.target.clone());
            }
        }
        method
    }

    fn register_takes_method_signature(
        &mut self,
        takes: &TakesDecl,
        func: &FunDecl,
    ) -> Result<(), CodeGenError> {
        if !self
            .forms
            .get(&takes.form_name)
            .is_some_and(|methods| methods.contains_key(&func.name))
        {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Unknown member '{}.{}' in takes declaration",
                takes.form_name, func.name
            )));
        }

        let method = self.takes_codegen_decl(takes, func);
        if self.functions.contains_key(&method.name) {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Duplicate adoption of form '{}' for '{}'",
                takes.form_name, takes.target
            )));
        }
        self.register_function_signature(&method)?;
        self.form_adoptions
            .entry(takes.target.clone())
            .or_default()
            .entry(func.name.clone())
            .or_default()
            .push(FormAdoption {
                form_name: takes.form_name.clone(),
                function_name: method.name,
            });
        Ok(())
    }

    fn register_takes_methods(&mut self, takes: &TakesDecl) -> Result<(), CodeGenError> {
        if takes.form_name == "Container" {
            return Err(CodeGenError::UnsupportedFeature(
                "Container is a compiler-internal form and cannot be adopted by source types"
                    .to_string(),
            ));
        }
        if self.contexts.contains(&takes.target)
            || (!self.records.contains_key(&takes.target)
                && !self.enums.contains_key(&takes.target))
        {
            return Err(CodeGenError::UnsupportedType(format!(
                "takes target '{}' is not a concrete, non-generic record or enum",
                takes.target
            )));
        }
        if !self.forms.contains_key(&takes.form_name) {
            return Err(CodeGenError::UnsupportedType(format!(
                "Unknown form '{}'",
                takes.form_name
            )));
        }
        if self
            .form_adoptions
            .get(&takes.target)
            .is_some_and(|members| {
                members
                    .values()
                    .flatten()
                    .any(|adoption| adoption.form_name == takes.form_name)
            })
        {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Duplicate adoption of form '{}' for '{}'",
                takes.form_name, takes.target
            )));
        }

        for func in takes
            .functions
            .iter()
            .filter(|func| func.return_type.is_some())
        {
            self.register_takes_method_signature(takes, func)?;
        }
        for func in takes
            .functions
            .iter()
            .filter(|func| func.return_type.is_none())
        {
            self.register_takes_method_signature(takes, func)?;
        }
        Ok(())
    }

    fn source_type_adoption_target(ty: &Type) -> Option<&str> {
        match ty {
            Type::Named(name) | Type::Temporal(name, _) => Some(name),
            Type::Generic(_, _) | Type::Function(_, _) => None,
        }
    }

    fn resolve_form_method_for_source_type(
        &self,
        member: &str,
        source_type: &Type,
        required_form: Option<&str>,
    ) -> Result<Option<String>, CodeGenError> {
        let Some(target) = Self::source_type_adoption_target(source_type) else {
            return Ok(None);
        };
        let Some(candidates) = self
            .form_adoptions
            .get(target)
            .and_then(|members| members.get(member))
        else {
            return Ok(None);
        };
        let matching = candidates
            .iter()
            .filter(|candidate| required_form.is_none_or(|form| candidate.form_name == form))
            .collect::<Vec<_>>();
        match matching.as_slice() {
            [] => Ok(None),
            [adoption] => Ok(Some(adoption.function_name.clone())),
            _ => Err(CodeGenError::UnsupportedFeature(format!(
                "Form member '{}' is ambiguous for source type '{}'",
                member, source_type
            ))),
        }
    }

    fn resolve_form_method_call_target(
        &self,
        member: &str,
        args: &[Box<Expr>],
    ) -> Result<Option<String>, CodeGenError> {
        let Some(receiver) = args.first() else {
            return Ok(None);
        };
        let source_type = self
            .infer_expr_source_type(receiver)
            .or_else(|| self.get_expr_type(receiver).map(Type::Named));
        let Some(source_type) = source_type else {
            return Ok(None);
        };
        self.resolve_form_method_for_source_type(member, &source_type, None)
    }

    fn resolve_applicable_receiver_method_for_source_type(
        &self,
        member: &str,
        source_type: &Type,
    ) -> Result<Option<String>, CodeGenError> {
        if let Some(target_name) =
            self.resolve_form_method_for_source_type(member, source_type, None)?
        {
            return Ok(Some(target_name));
        }

        let Some(record_name) = self.source_record_name(source_type) else {
            return Ok(None);
        };
        Ok(self
            .methods
            .get(record_name)
            .is_some_and(|methods| methods.contains_key(member))
            .then(|| Self::method_function_name(record_name, member)))
    }

    fn resolve_applicable_receiver_method_for_expr(
        &self,
        member: &str,
        receiver: &Expr,
    ) -> Result<Option<String>, CodeGenError> {
        let source_type = self
            .infer_expr_source_type(receiver)
            .or_else(|| self.get_expr_type(receiver).map(Type::Named));
        let Some(source_type) = source_type else {
            return Ok(None);
        };
        self.resolve_applicable_receiver_method_for_source_type(member, &source_type)
    }

    fn resolve_applicable_receiver_method_call_target(
        &self,
        member: &str,
        args: &[Box<Expr>],
    ) -> Result<Option<String>, CodeGenError> {
        let Some(receiver) = args.first() else {
            return Ok(None);
        };
        self.resolve_applicable_receiver_method_for_expr(member, receiver)
    }

    fn method_function_name(record_name: &str, method_name: &str) -> String {
        // `@` cannot occur in source identifiers or module-qualified source
        // names. Encoding each component independently therefore keeps impl
        // symbols disjoint from source functions as well as injective across
        // record/method component boundaries.
        format!(
            "__restrict_impl@{}@{}",
            Self::encode_symbol_component(record_name),
            Self::encode_symbol_component(method_name)
        )
    }

    fn method_codegen_decl(&self, target: &str, func: &FunDecl) -> FunDecl {
        let mut method = func.clone();
        method.name = Self::method_function_name(target, &func.name);

        if let Some(first_param) = method.params.first_mut() {
            if first_param.name == "self" {
                first_param.ty = Type::Named(target.to_string());
            }
        }

        method
    }

    fn register_impl_method_signature(
        &mut self,
        target: &str,
        func: &FunDecl,
    ) -> Result<(), CodeGenError> {
        let method = self.method_codegen_decl(target, func);
        if self
            .methods
            .get(target)
            .and_then(|method_map| method_map.get(&func.name))
            .is_some()
        {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Duplicate method '{}' for record '{}'",
                func.name, target
            )));
        }

        self.register_function_signature(&method)?;

        let sig = self
            .functions
            .get(&method.name)
            .cloned()
            .ok_or_else(|| CodeGenError::UndefinedFunction(method.name.clone()))?;
        self.methods
            .entry(target.to_string())
            .or_default()
            .insert(func.name.clone(), sig);

        Ok(())
    }

    fn register_impl_methods(&mut self, impl_block: &ImplBlock) -> Result<(), CodeGenError> {
        if !self.records.contains_key(&impl_block.target) {
            return Err(CodeGenError::UnsupportedType(format!(
                "impl target '{}' is not a known record",
                impl_block.target
            )));
        }

        for func in &impl_block.functions {
            if func.return_type.is_some() {
                self.register_impl_method_signature(&impl_block.target, func)?;
            }
        }

        for func in &impl_block.functions {
            if func.return_type.is_none() {
                self.register_impl_method_signature(&impl_block.target, func)?;
            }
        }

        Ok(())
    }

    fn register_record_definition(&mut self, record: &RecordDecl) -> Result<(), CodeGenError> {
        let mut fields = Vec::new();
        let mut field_offsets = HashMap::new();
        let mut offset = 0u32;

        for field in &record.fields {
            fields.push((field.name.clone(), field.ty.clone()));
            field_offsets.insert(field.name.clone(), offset);

            // Calculate field size based on type
            let field_size = match &field.ty {
                Type::Named(name) => match name.as_str() {
                    "Int32" | "Boolean" | "Char" => 4,
                    "Int64" | "Float64" => 8,
                    _ => 4, // Pointers are 4 bytes
                },
                _ => 4, // Default to pointer size
            };

            offset += field_size;
        }

        self.record_type_params.insert(
            record.name.clone(),
            record
                .type_params
                .iter()
                .filter(|param| !param.is_temporal)
                .map(|param| param.name.clone())
                .collect(),
        );
        self.records.insert(record.name.clone(), fields);
        self.record_field_offsets
            .insert(record.name.clone(), field_offsets);

        Ok(())
    }

    fn register_enum_definition(&mut self, enum_decl: &EnumDecl) -> Result<(), CodeGenError> {
        if self.enums.contains_key(&enum_decl.name) {
            return Err(CodeGenError::UnsupportedType(format!(
                "duplicate enum definition '{}' reached code generation",
                enum_decl.name
            )));
        }

        self.enums
            .insert(enum_decl.name.clone(), enum_decl.variants.clone());
        Ok(())
    }

    fn enum_variant_definition(
        &self,
        path: &VariantPath,
    ) -> Result<(i32, Option<Type>), CodeGenError> {
        let variants = self.enums.get(&path.enum_name).ok_or_else(|| {
            CodeGenError::UnsupportedType(format!(
                "unknown enum type '{}' while lowering '{}::{}'",
                path.enum_name, path.enum_name, path.variant_name
            ))
        })?;
        let (tag, variant) = variants
            .iter()
            .enumerate()
            .find(|(_, variant)| variant.name == path.variant_name)
            .ok_or_else(|| {
                CodeGenError::UnsupportedType(format!(
                    "unknown variant '{}::{}'",
                    path.enum_name, path.variant_name
                ))
            })?;
        let tag = i32::try_from(tag).map_err(|_| {
            CodeGenError::UnsupportedFeature(format!(
                "enum '{}' has too many variants for the internal tag representation",
                path.enum_name
            ))
        })?;
        Ok((tag, variant.payload.clone()))
    }

    fn enum_variant_payload_type(&self, enum_name: &str, variant_name: &str) -> Option<&Type> {
        self.enums
            .get(enum_name)?
            .iter()
            .find(|variant| variant.name == variant_name)?
            .payload
            .as_ref()
    }

    fn size_of_type(&self, ty: &Type) -> u32 {
        match ty {
            Type::Named(name) => match name.as_str() {
                "Int32" | "Boolean" | "Char" => 4,
                "Int64" | "Float64" => 8,
                _ => 4,
            },
            _ => 4,
        }
    }

    fn register_context_definition(&mut self, context: &ContextDecl) -> Result<(), CodeGenError> {
        let mut fields = Vec::new();
        let mut field_offsets = HashMap::new();
        let mut offset = 0u32;

        for field in &context.fields {
            fields.push((field.name.clone(), field.ty.clone()));
            field_offsets.insert(field.name.clone(), offset);
            offset += self.size_of_type(&field.ty);
        }

        self.contexts.insert(context.name.clone());
        self.records.insert(context.name.clone(), fields);
        self.record_field_offsets
            .insert(context.name.clone(), field_offsets);

        Ok(())
    }

    fn global_binding_name<'a>(&self, binding: &'a BindDecl) -> Result<&'a str, CodeGenError> {
        match &binding.pattern {
            Pattern::Ident(name) => Ok(name),
            _ => Err(CodeGenError::UnsupportedFeature(
                "Complex top-level bindings are not supported by codegen yet".to_string(),
            )),
        }
    }

    fn global_binding_source_type(&self, binding: &BindDecl) -> Result<Type, CodeGenError> {
        binding
            .type_annotation
            .clone()
            .or_else(|| self.infer_expr_source_type(&binding.value))
            .ok_or_else(|| {
                CodeGenError::UnsupportedFeature(
                    "Top-level binding requires an inferable constant type".to_string(),
                )
            })
    }

    fn register_global_binding(&mut self, binding: &BindDecl) -> Result<(), CodeGenError> {
        if binding.mutable {
            return Err(CodeGenError::UnsupportedFeature(
                "Top-level mutable bindings are not supported by codegen yet".to_string(),
            ));
        }

        let name = self.global_binding_name(binding)?.to_string();
        let source_ty = self.global_binding_source_type(binding)?;
        let wasm_ty = self.convert_type(&source_ty)?;
        self.global_source_types.insert(name.clone(), source_ty);
        self.global_types.insert(name, wasm_ty);
        Ok(())
    }

    fn generate_global_bindings(&mut self, program: &Program) -> Result<(), CodeGenError> {
        let mut has_globals = false;

        for decl in &program.declarations {
            if let TopDecl::Binding(binding) = Self::decl_codegen_item(decl) {
                if !has_globals {
                    self.output.push_str("\n  ;; Top-level constants\n");
                    has_globals = true;
                }

                let name = self.global_binding_name(binding)?;
                let source_ty = self.global_binding_source_type(binding)?;
                let is_exported_binding = matches!(
                    decl,
                    TopDecl::Export(export_decl)
                        if matches!(export_decl.item.as_ref(), TopDecl::Binding(_))
                );
                if is_exported_binding {
                    Self::ensure_scalar_host_export_global(name, &source_ty)?;
                }
                let wasm_ty = self.convert_type(&source_ty)?;
                let init_expr = self.global_const_expr(&binding.value, &source_ty)?;
                self.output.push_str(&format!(
                    "  (global ${} {} ({}))\n",
                    name,
                    self.wasm_type_str(wasm_ty),
                    init_expr
                ));
            }
        }

        Ok(())
    }

    fn global_const_expr(&self, expr: &Expr, source_ty: &Type) -> Result<String, CodeGenError> {
        match (&expr.kind, source_ty) {
            (ExprKind::IntLit(value), Type::Named(name)) if name == "Int32" => {
                Ok(format!("i32.const {}", value))
            }
            (ExprKind::IntLit(value), Type::Named(name)) if name == "Int64" => {
                Ok(format!("i64.const {}", value))
            }
            (ExprKind::FloatLit(value), Type::Named(name)) if name == "Float64" => {
                Ok(format!("f64.const {}", value))
            }
            (ExprKind::BoolLit(value), Type::Named(name)) if name == "Boolean" => {
                Ok(format!("i32.const {}", if *value { 1 } else { 0 }))
            }
            (ExprKind::CharLit(value), Type::Named(name)) if name == "Char" => {
                Ok(format!("i32.const {}", *value as u32))
            }
            (ExprKind::StringLit(value), Type::Named(name)) if name == "String" => {
                let offset = self.string_offsets.get(value).ok_or_else(|| {
                    CodeGenError::NotImplemented("string literal not in pool".to_string())
                })?;
                Ok(format!("i32.const {}", offset))
            }
            (ExprKind::Unit, Type::Named(name)) if name == "Unit" => Ok("i32.const 0".to_string()),
            (ExprKind::Unary(unary), Type::Named(name)) if name == "Int32" => {
                if let (UnaryOp::Neg, ExprKind::IntLit(value)) = (&unary.op, &unary.expr.kind) {
                    Ok(format!("i32.const {}", -value))
                } else {
                    Err(CodeGenError::UnsupportedFeature(
                        "Top-level Int32 constants must be literals".to_string(),
                    ))
                }
            }
            (ExprKind::Unary(unary), Type::Named(name)) if name == "Int64" => {
                if let (UnaryOp::Neg, ExprKind::IntLit(value)) = (&unary.op, &unary.expr.kind) {
                    Ok(format!("i64.const {}", -value))
                } else {
                    Err(CodeGenError::UnsupportedFeature(
                        "Top-level Int64 constants must be literals".to_string(),
                    ))
                }
            }
            (ExprKind::Unary(unary), Type::Named(name)) if name == "Float64" => {
                if let (UnaryOp::Neg, ExprKind::FloatLit(value)) = (&unary.op, &unary.expr.kind) {
                    Ok(format!("f64.const {}", -value))
                } else {
                    Err(CodeGenError::UnsupportedFeature(
                        "Top-level Float64 constants must be literals".to_string(),
                    ))
                }
            }
            _ => Err(CodeGenError::UnsupportedFeature(format!(
                "Top-level binding of type {:?} requires runtime initialization and is not supported by codegen yet",
                source_ty
            ))),
        }
    }

    fn generate_record_methods(&mut self, _record: &RecordDecl) -> Result<(), CodeGenError> {
        // Records don't have methods in the current AST
        Ok(())
    }

    fn generate_impl_methods(&mut self, impl_block: &ImplBlock) -> Result<(), CodeGenError> {
        for func in &impl_block.functions {
            let method = self.method_codegen_decl(&impl_block.target, func);
            self.generate_function(&method)?;
        }

        Ok(())
    }

    fn generate_takes_methods(&mut self, takes: &TakesDecl) -> Result<(), CodeGenError> {
        for func in &takes.functions {
            let method = self.takes_codegen_decl(takes, func);
            self.generate_function(&method)?;
        }
        Ok(())
    }

    fn convert_type(&self, ty: &Type) -> Result<WasmType, CodeGenError> {
        match ty {
            Type::Named(name) => match name.as_str() {
                "Int32" | "Boolean" | "Char" | "Unit" => Ok(WasmType::I32),
                "Int64" => Ok(WasmType::I64),
                "Float64" => Ok(WasmType::F64),
                "String" => Ok(WasmType::I32), // String is a pointer
                _ if self.records.contains_key(name) => Ok(WasmType::I32),
                _ if self.enums.contains_key(name) => Ok(WasmType::I32),
                _ => Err(CodeGenError::UnsupportedType(format!(
                    "unknown source type '{}' has no Wasm ABI{}",
                    name,
                    self.current_function
                        .as_ref()
                        .map(|function| format!(" while generating '{}'", function))
                        .unwrap_or_default()
                ))),
            },
            Type::Generic(name, _params) => match name.as_str() {
                "List" | "Option" | "Result" | "Array" | "Range" => Ok(WasmType::I32), // All are pointers
                _ if self.records.contains_key(name) => Ok(WasmType::I32),
                _ => Err(CodeGenError::UnsupportedType(format!(
                    "generic source type '{}' has no Wasm ABI{}",
                    ty,
                    self.current_function
                        .as_ref()
                        .map(|function| format!(" while generating '{}'", function))
                        .unwrap_or_default()
                ))),
            },
            Type::Function(_, _) => Ok(WasmType::I32), // Function pointers
            Type::Temporal(name, _temporals) => {
                // Temporal types are treated like their base type
                self.convert_type(&Type::Named(name.clone()))
            }
        }
    }

    fn convert_signature_type(
        &self,
        ty: &Type,
        type_params: &[String],
    ) -> Result<WasmType, CodeGenError> {
        match ty {
            Type::Named(name) if type_params.iter().any(|param| param == name) => {
                // A generic declaration has no concrete Wasm ABI until a call
                // site specializes it. Keep an erased placeholder only for
                // name resolution; specialized functions use `convert_type`.
                Ok(WasmType::I32)
            }
            Type::Temporal(name, _) if type_params.iter().any(|param| param == name) => {
                Ok(WasmType::I32)
            }
            _ => self.convert_type(ty),
        }
    }

    fn convert_signature_result_type(
        &self,
        ty: &Type,
        type_params: &[String],
    ) -> Result<Option<WasmType>, CodeGenError> {
        if type_params.is_empty() {
            return self.convert_result_type(ty);
        }

        match ty {
            Type::Named(name) if name == "Unit" => Ok(None),
            _ => Ok(Some(self.convert_signature_type(ty, type_params)?)),
        }
    }

    fn type_size(&self, ty: &Type) -> usize {
        match ty {
            Type::Named(name) if name == "Int64" || name == "Float64" => 8,
            _ => 4,
        }
    }

    fn wasm_type_size(&self, ty: WasmType) -> usize {
        match ty {
            WasmType::I64 | WasmType::F64 => 8,
            WasmType::I32 | WasmType::F32 => 4,
        }
    }

    fn record_size(&self, record_name: &str, fallback_field_count: usize) -> usize {
        self.records
            .get(record_name)
            .map(|fields| fields.iter().map(|(_, ty)| self.type_size(ty)).sum())
            .unwrap_or(fallback_field_count * 4)
    }

    fn instantiated_record_fields(
        &self,
        record_name: &str,
        record_ty: Option<&Type>,
    ) -> Option<Vec<(String, Type)>> {
        let fields = self.records.get(record_name)?;
        let bindings = record_ty
            .map(|ty| self.record_type_arg_bindings(record_name, ty))
            .unwrap_or_default();

        Some(
            fields
                .iter()
                .map(|(name, ty)| (name.clone(), Self::apply_record_type_args(ty, &bindings)))
                .collect(),
        )
    }

    fn instantiated_record_size(
        &self,
        record_name: &str,
        record_ty: Option<&Type>,
        fallback_field_count: usize,
    ) -> usize {
        self.instantiated_record_fields(record_name, record_ty)
            .map(|fields| fields.iter().map(|(_, ty)| self.type_size(ty)).sum())
            .unwrap_or(fallback_field_count * 4)
    }

    fn instantiated_record_field_offset(
        &self,
        record_name: &str,
        record_ty: Option<&Type>,
        field_name: &str,
    ) -> Result<u32, CodeGenError> {
        let fields = self
            .instantiated_record_fields(record_name, record_ty)
            .ok_or_else(|| Self::invalid_record_layout_error(record_name, field_name))?;
        let mut offset = 0u32;

        for (name, ty) in fields {
            if name == field_name {
                return Ok(offset);
            }
            offset += self.type_size(&ty) as u32;
        }

        Err(Self::invalid_record_layout_error(record_name, field_name))
    }

    fn invalid_record_layout_error(record_name: &str, field_name: &str) -> CodeGenError {
        CodeGenError::UnsupportedFeature(format!(
            "invalid record layout: field '{}' in record '{}' has no registered codegen layout metadata",
            field_name, record_name
        ))
    }

    fn instantiated_record_field_type_by_name(
        &self,
        record_name: &str,
        record_ty: Option<&Type>,
        field_name: &str,
    ) -> Option<Type> {
        if let Some(record_ty) = record_ty {
            self.instantiated_record_field_type(record_ty, field_name)
        } else {
            self.record_field_type(record_name, field_name).cloned()
        }
    }

    fn residual_record_name(record_name: &str, remaining_fields: &[String]) -> String {
        let mut stable_fields = remaining_fields.to_vec();
        stable_fields.sort();
        if stable_fields.is_empty() {
            format!("__RestrictRest_{}_empty", record_name)
        } else {
            format!("__RestrictRest_{}_{}", record_name, stable_fields.join("_"))
        }
    }

    fn ensure_residual_record_definition(
        &mut self,
        record_name: &str,
        fields: &[(String, Pattern)],
    ) -> Result<String, CodeGenError> {
        let extracted: HashSet<String> = fields
            .iter()
            .map(|(field_name, _)| field_name.clone())
            .collect();
        let source_fields = self.records.get(record_name).cloned().ok_or_else(|| {
            CodeGenError::NotImplemented(format!("residual record for {}", record_name))
        })?;
        let residual_fields: Vec<(String, Type)> = source_fields
            .into_iter()
            .filter(|(field_name, _)| !extracted.contains(field_name))
            .collect();
        let remaining_names: Vec<String> = residual_fields
            .iter()
            .map(|(field_name, _)| field_name.clone())
            .collect();
        let residual_name = Self::residual_record_name(record_name, &remaining_names);

        if !self.records.contains_key(&residual_name) {
            let mut field_offsets = HashMap::new();
            let mut offset = 0u32;
            for (field_name, field_ty) in &residual_fields {
                field_offsets.insert(field_name.clone(), offset);
                offset += self.type_size(field_ty) as u32;
            }
            self.records.insert(residual_name.clone(), residual_fields);
            self.record_field_offsets
                .insert(residual_name.clone(), field_offsets);
        }

        Ok(residual_name)
    }

    fn wasm_load_op_for_type(&self, ty: Option<&Type>) -> &'static str {
        match ty {
            Some(Type::Named(name)) if name == "Int64" => "i64.load",
            Some(Type::Named(name)) if name == "Float64" => "f64.load",
            _ => "i32.load",
        }
    }

    fn wasm_store_op_for_type(&self, ty: Option<&Type>) -> &'static str {
        match ty {
            Some(Type::Named(name)) if name == "Int64" => "i64.store",
            Some(Type::Named(name)) if name == "Float64" => "f64.store",
            _ => "i32.store",
        }
    }

    fn wasm_load_op_for_wasm_type(&self, ty: WasmType) -> &'static str {
        match ty {
            WasmType::I32 => "i32.load",
            WasmType::I64 => "i64.load",
            WasmType::F32 => "f32.load",
            WasmType::F64 => "f64.load",
        }
    }

    fn wasm_store_op_for_wasm_type(&self, ty: WasmType) -> &'static str {
        match ty {
            WasmType::I32 => "i32.store",
            WasmType::I64 => "i64.store",
            WasmType::F32 => "f32.store",
            WasmType::F64 => "f64.store",
        }
    }

    fn source_record_name<'a>(&self, ty: &'a Type) -> Option<&'a str> {
        match ty {
            Type::Named(name) | Type::Generic(name, _) if self.records.contains_key(name) => {
                Some(name)
            }
            Type::Temporal(name, _) if self.records.contains_key(name) => Some(name),
            _ => None,
        }
    }

    fn record_type_arg_bindings(&self, record_name: &str, ty: &Type) -> HashMap<String, Type> {
        let Some(type_params) = self.record_type_params.get(record_name) else {
            return HashMap::new();
        };

        let args = match ty {
            Type::Generic(name, args) if name == record_name => args.as_slice(),
            _ => &[],
        };

        type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect()
    }

    fn apply_record_type_args(ty: &Type, bindings: &HashMap<String, Type>) -> Type {
        match ty {
            Type::Named(name) => bindings.get(name).cloned().unwrap_or_else(|| ty.clone()),
            Type::Generic(name, args) => Type::Generic(
                name.clone(),
                args.iter()
                    .map(|arg| Self::apply_record_type_args(arg, bindings))
                    .collect(),
            ),
            Type::Function(params, return_type) => Type::Function(
                params
                    .iter()
                    .map(|param| Self::apply_record_type_args(param, bindings))
                    .collect(),
                Box::new(Self::apply_record_type_args(return_type, bindings)),
            ),
            Type::Temporal(name, temporals) => Type::Temporal(name.clone(), temporals.clone()),
        }
    }

    fn instantiated_record_field_type(&self, record_ty: &Type, field: &str) -> Option<Type> {
        let record_name = self.source_record_name(record_ty)?;
        let field_ty = self.record_field_type(record_name, field)?;
        let bindings = self.record_type_arg_bindings(record_name, record_ty);
        Some(Self::apply_record_type_args(field_ty, &bindings))
    }

    fn infer_record_lit_source_type(&self, record: &RecordLit) -> Option<Type> {
        let type_params = self.record_type_params.get(&record.name).cloned()?;
        if type_params.is_empty() {
            return Some(Type::Named(record.name.clone()));
        }

        let mut substitution = HashMap::new();
        for field in &record.fields {
            let FieldInit::Field { name, value } = field else {
                continue;
            };
            let field_ty = self.record_field_type(&record.name, name)?;
            let Some(value_ty) = self.infer_expr_source_type(value) else {
                continue;
            };
            Self::bind_source_type_params(field_ty, &value_ty, &type_params, &mut substitution);
        }

        let args = type_params
            .iter()
            .map(|param| substitution.get(param).cloned())
            .collect::<Option<Vec<_>>>()?;
        Some(Type::Generic(record.name.clone(), args))
    }

    fn generate_record_literal_with_source_type(
        &mut self,
        record_lit: &RecordLit,
        record_source_ty: &Type,
    ) -> Result<(), CodeGenError> {
        if self.record_literal_depth >= self.record_tmp_count {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Record literal nesting deeper than {} levels",
                self.record_tmp_count
            )));
        }

        let record_tmp = format!("record_tmp_{}", self.record_literal_depth);
        self.record_literal_depth += 1;

        let result = (|| -> Result<(), CodeGenError> {
            let field_count = record_lit.fields.len();
            let record_size = self.instantiated_record_size(
                &record_lit.name,
                Some(record_source_ty),
                field_count,
            );

            self.output
                .push_str(&format!("    i32.const {}\n", record_size));
            self.output.push_str("    call $allocate\n");
            self.output
                .push_str(&format!("    local.set ${}\n", record_tmp));

            for field in &record_lit.fields {
                match field {
                    FieldInit::Field { name, value } => {
                        self.output
                            .push_str(&format!("    local.get ${}\n", record_tmp));

                        let offset = self.instantiated_record_field_offset(
                            &record_lit.name,
                            Some(record_source_ty),
                            name,
                        )?;

                        self.output.push_str(&format!("    i32.const {}\n", offset));
                        self.output.push_str("    i32.add\n");
                        let field_type =
                            self.instantiated_record_field_type(record_source_ty, name);
                        if let Some(Type::Function(param_types, return_type)) = field_type.as_ref()
                        {
                            let abi = self.source_function_abi(param_types, return_type)?;
                            self.generate_callable_value_with_abi(value, &abi)?;
                        } else {
                            match field_type.as_ref() {
                                Some(field_type) => {
                                    self.generate_expr_with_expected_source(value, field_type)?
                                }
                                None => self.generate_expr(value)?,
                            }
                        }
                        self.output.push_str(&format!(
                            "    {}\n",
                            self.wasm_store_op_for_type(field_type.as_ref())
                        ));
                    }
                    FieldInit::Spread(expr) => {
                        self.generate_record_spread_copy(&record_lit.name, expr, &record_tmp)?;
                    }
                }
            }

            self.output
                .push_str(&format!("    local.get ${}\n", record_tmp));

            if !self.temporal_scope_stack.is_empty()
                && self.cleanup_functions.contains_key(&record_lit.name)
            {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "experimental temporal resource cleanup for '{}' has no validated scope-storage contract; use the synchronous Component resource ABI",
                    record_lit.name
                )));
            }

            Ok(())
        })();

        self.record_literal_depth -= 1;
        result
    }

    fn variant_payload_type<'a>(&self, ty: Option<&'a Type>, variant: &str) -> Option<&'a Type> {
        match (ty, variant) {
            (Some(Type::Generic(name, params)), "Some") if name == "Option" => params.first(),
            (Some(Type::Generic(name, params)), "Ok") if name == "Result" => params.first(),
            (Some(Type::Generic(name, params)), "Err") if name == "Result" => params.get(1),
            _ => None,
        }
    }

    fn variant_payload_wasm_type(&self, ty: Option<&Type>) -> Result<WasmType, CodeGenError> {
        match ty {
            Some(ty) => self.convert_type(ty),
            None => Err(CodeGenError::CannotInferType(
                "the payload type of a variant pattern or constructor (Some, Ok, Err, or an enum payload) is unknown: the matched value has no known source type, so its Wasm layout cannot be chosen; add a type annotation to the value being matched"
                    .to_string(),
            )),
        }
    }

    fn payload_temp_local(&self, ty: WasmType) -> &'static str {
        match ty {
            WasmType::I32 => "option_value_tmp",
            WasmType::I64 => "option_value_i64_tmp",
            WasmType::F32 => "option_value_f32_tmp",
            WasmType::F64 => "option_value_f64_tmp",
        }
    }

    fn variant_payload_load_code(
        &self,
        source_local: &str,
        payload_ty: Option<&Type>,
        indent: &str,
    ) -> Result<String, CodeGenError> {
        let wasm_ty = self.variant_payload_wasm_type(payload_ty)?;
        Ok(format!(
            "{indent}local.get ${source_local}\n{indent}i32.const 4\n{indent}i32.add\n{indent}{} ;; load variant payload\n",
            self.wasm_load_op_for_wasm_type(wasm_ty)
        ))
    }

    fn emit_variant_payload_load(
        &mut self,
        source_local: &str,
        payload_ty: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        let load_code = self.variant_payload_load_code(source_local, payload_ty, "    ")?;
        self.output.push_str(&load_code);
        Ok(())
    }

    fn register_record_var_type(&mut self, name: &str, ty: &Type) {
        if let Some(type_name) = self.source_record_name(ty) {
            self.var_types
                .insert(name.to_string(), type_name.to_string());
        }
    }

    fn convert_result_type(&self, ty: &Type) -> Result<Option<WasmType>, CodeGenError> {
        match ty {
            Type::Named(name) if name == "Unit" => Ok(None),
            _ => Ok(Some(self.convert_type(ty)?)),
        }
    }

    // Generate specialized versions of generic functions
    fn generate_generic_function(&mut self, func: &FunDecl) -> Result<(), CodeGenError> {
        // Handle special generic functions
        match func.name.as_str() {
            "new_list" => self.generate_new_list_specializations(func),
            "list_add" => self.generate_list_add_specializations(func),
            _ => {
                // For other generic functions, we'll need to generate on demand
                // This is a placeholder for future monomorphization
                Ok(())
            }
        }
    }

    fn generate_start_wrapper(&mut self) -> Result<(), CodeGenError> {
        let main_sig = self
            .functions
            .get("main")
            .ok_or_else(|| CodeGenError::UndefinedFunction("main".to_string()))?;
        if !main_sig._params.is_empty() {
            return Ok(());
        }
        let main_returns_value = main_sig.result.is_some();
        let start_arena = self.reserve_arena()?;

        self.output.push_str("\n  ;; Program entry wrapper\n");
        self.output.push_str("  (func $__restrict_start\n");
        self.output.push_str("    (local $entry_prev_arena i32)\n");
        self.output.push_str("    ;; Save caller arena\n");
        self.output.push_str("    global.get $current_arena\n");
        self.output.push_str("    local.set $entry_prev_arena\n");
        self.output.push_str("    ;; Initialize default arena\n");
        self.output
            .push_str(&format!("    i32.const {}\n", start_arena));
        self.output.push_str("    call $arena_init\n");
        self.output.push_str("    global.set $current_arena\n\n");
        self.output.push_str("    call $main\n");
        if main_returns_value {
            self.output.push_str("    drop\n");
        }
        self.output.push_str("\n    ;; Reset default arena\n");
        self.output
            .push_str(&format!("    i32.const {}\n", start_arena));
        self.output.push_str("    call $arena_reset\n");
        self.output.push_str("    local.get $entry_prev_arena\n");
        self.output.push_str("    global.set $current_arena\n");
        self.output.push_str("  )\n");

        self.output.push_str("\n  ;; Export main\n");
        self.output
            .push_str("  (export \"_start\" (func $__restrict_start))\n");

        Ok(())
    }

    fn function_requires_flat_record_adapter(&self, function_name: &str) -> bool {
        self.host_abi_profile == HostAbiProfile::FlatRecordV1
            && self
                .function_host_abis
                .get(function_name)
                .is_some_and(|host_abi| {
                    host_abi
                        .params
                        .iter()
                        .any(|param| matches!(param, HostAbi::FlatRecord { .. }))
                        || matches!(&host_abi.result, HostAbi::FlatRecord { .. })
                })
    }

    fn generate_function(&mut self, func: &FunDecl) -> Result<(), CodeGenError> {
        if !func.type_params.is_empty() {
            if matches!(func.name.as_str(), "new_list" | "list_add") {
                return self.generate_generic_function(func);
            }

            // User-defined generics are emitted only after a call site supplies
            // concrete source types. Emitting the declaration directly would
            // silently collapse type parameters to the pointer/i32 ABI.
            return Ok(());
        }

        let parameter_wasm_types = self
            .functions
            .get(&func.name)
            .map(|signature| signature._params.clone())
            .ok_or_else(|| CodeGenError::UndefinedFunction(func.name.clone()))?;
        let parameter_source_types = self
            .function_source_sigs
            .get(&func.name)
            .map(|signature| signature.params.clone())
            .ok_or_else(|| CodeGenError::UndefinedFunction(func.name.clone()))?;
        if parameter_wasm_types.len() != func.params.len()
            || parameter_source_types.len() != func.params.len()
        {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "function '{}' registered parameter signature is inconsistent",
                func.name
            )));
        }

        let outer_scope_counter = std::mem::take(&mut self.scope_local_counter);
        let outer_scope_declarations = std::mem::take(&mut self.scope_local_declarations);
        let outer_scope_base = self.scope_frame_base;
        let outer_default_arena = self.default_arena;
        let outer_record_tmp_count = self.record_tmp_count;
        let outer_list_literal_depth = std::mem::replace(&mut self.list_literal_depth, 0);
        let outer_list_tmp_count = self.list_tmp_count;
        let outer_context_local_aliases = std::mem::take(&mut self.context_local_aliases);
        let outer_binding_local_aliases = std::mem::take(&mut self.binding_local_aliases);
        let outer_match_local_ids = std::mem::take(&mut self.match_local_ids);
        let outer_collected_local_types = std::mem::take(&mut self.collected_local_types);
        let outer_local_alias_counter = std::mem::replace(&mut self.local_alias_counter, 0);
        let outer_current_function = self.current_function.replace(func.name.clone());
        self.record_tmp_count =
            RECORD_TMP_MIN_COUNT.max(Self::max_record_tmp_depth_in_block(&func.body));
        self.list_tmp_count = 1.max(Self::max_list_tmp_depth_in_block(&func.body));
        let is_host_entry = self.component_internal_exports.is_none()
            && self.exported_functions.contains(&func.name)
            && !self.function_requires_flat_record_adapter(&func.name);
        self.push_scope();
        self.scope_frame_base = self.locals.len() - 1;

        for (idx, (param, (wasm_type, source_type))) in func
            .params
            .iter()
            .zip(
                parameter_wasm_types
                    .iter()
                    .zip(parameter_source_types.iter()),
            )
            .enumerate()
        {
            self.add_local(&param.name, idx as u32);
            self.set_local_type(&param.name, *wasm_type);
            self.set_local_source_type(&param.name, source_type.clone());
            self.activate_local_binding(&param.name);
            self.register_record_var_type(&param.name, source_type);
        }

        let body_expected_source = self
            .function_source_sigs
            .get(&func.name)
            .and_then(|sig| sig.result.clone())
            .or_else(|| func.return_type.clone());

        // First, collect all local variables by analyzing the function body
        let mut locals: Vec<(String, WasmType)> = Vec::new();
        let active_before_collection = self.active_local_bindings.last().cloned();
        let generic_aliases_before_collection = self.generic_function_aliases.last().cloned();
        let deferred_aliases_before_collection = self.deferred_lambda_aliases.last().cloned();
        let collection_result = self.collect_locals_from_block_with_expected(
            &func.body,
            &mut locals,
            body_expected_source.as_ref(),
        );
        if let (Some(scope), Some(previous)) = (
            self.active_local_bindings.last_mut(),
            active_before_collection,
        ) {
            *scope = previous;
        }
        if let (Some(scope), Some(previous)) = (
            self.generic_function_aliases.last_mut(),
            generic_aliases_before_collection,
        ) {
            *scope = previous;
        }
        if let (Some(scope), Some(previous)) = (
            self.deferred_lambda_aliases.last_mut(),
            deferred_aliases_before_collection,
        ) {
            *scope = previous;
        }
        collection_result?;
        let locals = Self::dedupe_locals(locals)?;

        // Function header
        self.output.push_str(&format!("  (func ${}", func.name));

        // Parameters
        let mut next_idx = 0u32;
        for (param, wasm_type) in func.params.iter().zip(&parameter_wasm_types) {
            self.output.push_str(&format!(
                " (param ${} {})",
                param.name,
                self.wasm_type_str(*wasm_type)
            ));
            next_idx += 1;
        }

        // Result type
        if let Some(sig) = self.functions.get(&func.name) {
            if let Some(result_type) = sig.result {
                self.output
                    .push_str(&format!(" (result {})", self.wasm_type_str(result_type)));
            }
        }

        self.output.push('\n');

        let scope_declaration_position = self.output.len();

        // Declare all local variables
        for (name, ty) in &locals {
            self.output.push_str(&format!(
                "    (local ${} {})\n",
                name,
                self.wasm_type_str(*ty)
            ));
            self.add_local(name, next_idx);
            self.set_local_type(name, *ty);
            next_idx += 1;
        }

        // Add temporary variable for match expressions
        // TODO: Only add when needed
        // Add temporary variables for list/array/range literals
        self.output.push_str("    (local $list_tmp i32)\n");
        self.add_local("list_tmp", next_idx);
        next_idx += 1;
        for depth in 1..self.list_tmp_count {
            let name = format!("list_tmp_{}", depth);
            self.output
                .push_str(&format!("    (local ${} i32)\n", name));
            self.add_local(&name, next_idx);
            self.set_local_type(&name, WasmType::I32);
            next_idx += 1;
        }

        // Add temporary variables for match expressions
        self.output.push_str("    (local $match_tmp i32)\n");
        self.add_local("match_tmp", next_idx);
        self.set_local_type("match_tmp", WasmType::I32);
        next_idx += 1;

        self.output.push_str("    (local $match_tmp_i64 i64)\n");
        self.add_local("match_tmp_i64", next_idx);
        self.set_local_type("match_tmp_i64", WasmType::I64);
        next_idx += 1;

        self.output.push_str("    (local $match_tmp_f32 f32)\n");
        self.add_local("match_tmp_f32", next_idx);
        self.set_local_type("match_tmp_f32", WasmType::F32);
        next_idx += 1;

        self.output.push_str("    (local $match_tmp_f64 f64)\n");
        self.add_local("match_tmp_f64", next_idx);
        self.set_local_type("match_tmp_f64", WasmType::F64);
        next_idx += 1;

        self.output.push_str("    (local $option_value_tmp i32)\n");
        self.add_local("option_value_tmp", next_idx);
        self.set_local_type("option_value_tmp", WasmType::I32);
        next_idx += 1;

        self.output
            .push_str("    (local $option_value_i64_tmp i64)\n");
        self.add_local("option_value_i64_tmp", next_idx);
        self.set_local_type("option_value_i64_tmp", WasmType::I64);
        next_idx += 1;

        self.output
            .push_str("    (local $option_value_f32_tmp f32)\n");
        self.add_local("option_value_f32_tmp", next_idx);
        self.set_local_type("option_value_f32_tmp", WasmType::F32);
        next_idx += 1;

        self.output
            .push_str("    (local $option_value_f64_tmp f64)\n");
        self.add_local("option_value_f64_tmp", next_idx);
        self.set_local_type("option_value_f64_tmp", WasmType::F64);
        next_idx += 1;

        self.output.push_str("    (local $f64_mod_left f64)\n");
        self.add_local("f64_mod_left", next_idx);
        self.set_local_type("f64_mod_left", WasmType::F64);
        next_idx += 1;

        self.output.push_str("    (local $f64_mod_right f64)\n");
        self.add_local("f64_mod_right", next_idx);
        self.set_local_type("f64_mod_right", WasmType::F64);
        next_idx += 1;

        self.output.push_str("    (local $tail_len i32)\n");
        self.add_local("tail_len", next_idx);
        next_idx += 1;

        self.output.push_str("    (local $tail_tmp i32)\n");
        self.add_local("tail_tmp", next_idx);
        next_idx += 1;

        // Add temporary variable for resource cleanup registration
        self.output.push_str("    (local $temp_resource i32)\n");
        self.add_local("temp_resource", next_idx);
        next_idx += 1;

        // Add temporary variable for closures
        self.output.push_str("    (local $closure_tmp i32)\n");
        self.add_local("closure_tmp", next_idx);
        next_idx += 1;

        for name in [
            "iter_list",
            "iter_func",
            "iter_len",
            "iter_index",
            "iter_out",
            "iter_out_index",
            "iter_value",
            "iter_result",
            "iter_acc",
        ] {
            self.output
                .push_str(&format!("    (local ${} i32)\n", name));
            self.add_local(name, next_idx);
            next_idx += 1;
        }

        for (name, ty) in [
            ("iter_value_i64", WasmType::I64),
            ("iter_acc_i64", WasmType::I64),
            ("iter_value_f64", WasmType::F64),
            ("iter_result_f64", WasmType::F64),
            ("iter_acc_f64", WasmType::F64),
        ] {
            self.output.push_str(&format!(
                "    (local ${} {})\n",
                name,
                self.wasm_type_str(ty)
            ));
            self.add_local(name, next_idx);
            self.set_local_type(name, ty);
            next_idx += 1;
        }

        // Add temporary variables for clone expressions
        self.output.push_str("    (local $clone_tmp i32)\n");
        self.add_local("clone_tmp", next_idx);
        next_idx += 1;

        self.output.push_str("    (local $base_tmp i32)\n");
        self.add_local("base_tmp", next_idx);
        next_idx += 1;

        // Add temporary variable for freeze expressions
        self.output.push_str("    (local $freeze_tmp i32)\n");
        self.add_local("freeze_tmp", next_idx);
        next_idx += 1;

        for depth in 0..self.record_tmp_count {
            let name = format!("record_tmp_{}", depth);
            self.output
                .push_str(&format!("    (local ${} i32)\n", name));
            self.add_local(&name, next_idx);
            next_idx += 1;
        }

        if is_host_entry {
            self.output
                .push_str("    (local $entry_prev_arena i32)\n    (local $entry_owns_arena i32)\n");
            self.add_local("entry_prev_arena", next_idx);
            next_idx += 1;
        }

        // Hack: Add common pattern variable names (only if not already declared)
        for var_name in ["n", "x", "y", "z", "a", "b", "c", "head", "tail", "rest"] {
            // Check if this variable is already declared as a parameter or local
            let already_parameter = func.params.iter().any(|p| p.name == var_name);
            let already_local = locals.iter().any(|(name, _)| name == var_name);
            if !already_parameter && !already_local {
                self.output
                    .push_str(&format!("    (local ${} i32)\n", var_name));
                self.add_local(var_name, next_idx);
                next_idx += 1;
            }
        }

        // Only a host call with no active invocation initializes storage.
        // Internal calls and synchronous re-entry inherit the caller's arena;
        // their frame-local checkpoints protect its data.
        let function_default_arena = if is_host_entry {
            let arena_addr = self.reserve_arena()?;
            self.default_arena = Some(arena_addr);
            Some(arena_addr)
        } else {
            // A function generated while another entry point is in progress
            // must not inherit that entry point's arena restore on `return`.
            self.default_arena = None;
            None
        };
        if let Some(default_arena) = function_default_arena {
            self.output.push_str("    ;; Save caller arena\n");
            self.output.push_str("    global.get $current_arena\n");
            self.output.push_str("    local.set $entry_prev_arena\n");
            self.output.push_str("    local.get $entry_prev_arena\n    i32.eqz\n    local.tee $entry_owns_arena\n    (if (then\n");
            self.output.push_str("    ;; Initialize default arena\n");
            self.output
                .push_str(&format!("    i32.const {}\n", default_arena));
            self.output.push_str("    call $arena_init\n");
            self.output
                .push_str("    global.set $current_arena\n    ))\n\n");
        }

        // Generate function body
        let outer_exit_scopes = std::mem::take(&mut self.exit_scopes);
        let outer_mutable_bindings = std::mem::take(&mut self.mutable_bindings);
        self.pending_function_exit = Some(
            self.functions
                .get(&func.name)
                .and_then(|sig| sig.result)
                .and(body_expected_source.clone()),
        );
        if let Some(return_type) = body_expected_source.as_ref() {
            self.generate_block_with_expected_source(&func.body, return_type)?;
        } else {
            self.generate_block(&func.body)?;
        }
        self.exit_scopes = outer_exit_scopes;
        self.mutable_bindings = outer_mutable_bindings;

        // Drop expression values for functions whose Wasm ABI has no result.
        let function_returns_value = self
            .functions
            .get(&func.name)
            .and_then(|sig| sig.result)
            .is_some();
        if !function_returns_value && func.body.expr.is_some() {
            if let Some(expr) = &func.body.expr {
                if self.expr_leaves_value(expr) {
                    self.output.push_str("    drop\n");
                }
            }
        }

        // Reset entry-point default arena before returning to the host.
        if let Some(default_arena) = function_default_arena {
            self.output
                .push_str("    local.get $entry_owns_arena\n    (if (then\n");
            self.output.push_str("\n    ;; Reset default arena\n");
            self.output
                .push_str(&format!("    i32.const {}\n", default_arena));
            self.output.push_str("    call $arena_reset\n");
            self.output.push_str("    local.get $entry_prev_arena\n");
            self.output
                .push_str("    global.set $current_arena\n    ))\n");
        }

        self.output.push_str("  )\n");

        self.pop_scope();
        self.default_arena = outer_default_arena;
        self.record_tmp_count = outer_record_tmp_count;
        self.list_literal_depth = outer_list_literal_depth;
        self.list_tmp_count = outer_list_tmp_count;
        self.binding_local_aliases = outer_binding_local_aliases;
        self.match_local_ids = outer_match_local_ids;
        self.collected_local_types = outer_collected_local_types;
        self.local_alias_counter = outer_local_alias_counter;
        self.current_function = outer_current_function;
        self.context_local_aliases = outer_context_local_aliases;
        self.output
            .insert_str(scope_declaration_position, &self.scope_local_declarations);
        self.scope_local_counter = outer_scope_counter;
        self.scope_local_declarations = outer_scope_declarations;
        self.scope_frame_base = outer_scope_base;
        Ok(())
    }

    fn generate_block(&mut self, block: &BlockExpr) -> Result<(), CodeGenError> {
        self.generate_block_internal(block, false, None)
    }

    fn dedupe_locals(
        locals: Vec<(String, WasmType)>,
    ) -> Result<Vec<(String, WasmType)>, CodeGenError> {
        let mut deduped = Vec::new();
        let mut seen = HashMap::new();

        for (name, ty) in locals {
            if let Some(existing_ty) = seen.get(&name) {
                if existing_ty != &ty {
                    return Err(CodeGenError::UnsupportedFeature(format!(
                        "local '{}' is bound with incompatible Wasm types",
                        name
                    )));
                }
                continue;
            }

            seen.insert(name.clone(), ty);
            deduped.push((name, ty));
        }

        Ok(deduped)
    }

    fn generate_block_as_expression(&mut self, block: &BlockExpr) -> Result<(), CodeGenError> {
        self.generate_block_internal(block, true, None)
    }

    fn generate_block_with_expected_source(
        &mut self,
        block: &BlockExpr,
        expected_source: &Type,
    ) -> Result<(), CodeGenError> {
        self.generate_block_internal(block, false, Some(expected_source))
    }

    fn generate_block_internal(
        &mut self,
        block: &BlockExpr,
        as_expression: bool,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        let function_exit = self.pending_function_exit.take();
        let registered_exit = function_exit.is_some();
        let scope = self.begin_scope_lifetime_if(self.block_may_allocate(block));
        if let Some(result) = function_exit {
            self.exit_scopes.push(scope_lifetime::ExitScope {
                kind: scope_lifetime::ExitKind::Function,
                checkpoint: scope.clone(),
                result,
                body: None,
                live_end: None,
            });
        }
        let inferred = expected_source
            .cloned()
            .or_else(|| self.infer_block_source_type(block));
        self.push_scope();
        let emitted = self.generate_block_contents(block, as_expression, expected_source);
        if registered_exit {
            self.exit_scopes.pop();
        }
        let final_expr = block
            .expr
            .as_deref()
            .or_else(|| match block.statements.last() {
                Some(Stmt::Expr(expr)) => Some(expr),
                _ => None,
            });
        let leaves_value = final_expr.is_some_and(|expr| self.expr_leaves_value(expr))
            || (final_expr.is_none() && (as_expression || block.statements.is_empty()));
        let diverges = Self::block_diverges_codegen(block);
        let result = emitted.and_then(|_| {
            let result_ty = if leaves_value {
                let inferred = inferred
                    .or_else(|| self.infer_block_source_type(block))
                    .or_else(|| final_expr.and_then(|expr| self.infer_expr_source_type(expr)))
                    .or_else(|| final_expr.is_none().then(|| Type::Named("Unit".into())));
                match inferred {
                    Some(ty) => Some(ty),
                    // Nothing runs after a block that always leaves early.
                    None if diverges => return Ok(()),
                    None => {
                        return Err(CodeGenError::UnsupportedFeature(
                            "scope result requires a known source layout (block expression)".into(),
                        ))
                    }
                }
            } else {
                None
            };
            self.end_scope_lifetime(&scope, result_ty.as_ref())
        });
        self.pop_scope();
        result
    }

    fn generate_block_contents(
        &mut self,
        block: &BlockExpr,
        as_expression: bool,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        // Generate statements
        for (i, stmt) in block.statements.iter().enumerate() {
            let is_last_stmt = i == block.statements.len() - 1;
            if let Stmt::Binding(bind) = stmt {
                if bind.mutable {
                    Self::collect_pattern_binding_names(&bind.pattern, &mut self.mutable_bindings);
                }
            }
            match stmt {
                Stmt::Binding(bind) => self.generate_binding_with_later_array_context(
                    bind,
                    &block.statements[i + 1..],
                    block.expr.as_deref(),
                    expected_source,
                )?,
                Stmt::Assignment(assign) => self.generate_assignment(assign)?,
                Stmt::Expr(expr) => {
                    if block.expr.is_none() && is_last_stmt {
                        if let Some(expected_source) = expected_source {
                            self.generate_expr_with_expected_source(expr, expected_source)?;
                        } else {
                            self.generate_expr(expr)?;
                        }
                    } else {
                        self.generate_expr(expr)?;
                    }
                    // Pop the result if it's not the last expression and the expression leaves a value
                    let should_drop = if as_expression {
                        // In expression context, only drop if not the final value
                        !is_last_stmt || block.expr.is_some()
                    } else {
                        // In statement context, drop unless it's the final expression
                        (block.expr.is_some() || !is_last_stmt) && self.expr_leaves_value(expr)
                    };
                    if should_drop && self.expr_leaves_value(expr) {
                        self.output.push_str("    drop\n");
                    }
                }
            }
        }

        // Generate return expression
        if let Some(expr) = &block.expr {
            if let Some(expected_source) = expected_source {
                self.generate_expr_with_expected_source(expr, expected_source)?;
            } else {
                self.generate_expr(expr)?;
            }
        } else if as_expression {
            let final_stmt_diverges = matches!(
                block.statements.last(),
                Some(Stmt::Expr(expr)) if Self::expr_diverges_codegen(expr)
            );
            let final_stmt_leaves_value = matches!(
                block.statements.last(),
                Some(Stmt::Expr(expr)) if self.expr_leaves_value(expr)
            );
            if !final_stmt_leaves_value && !final_stmt_diverges {
                self.output.push_str("    i32.const 0\n");
            }
        } else if block.statements.is_empty() && !as_expression {
            // Empty block returns 0 (Unit) only in statement context
            self.output.push_str("    i32.const 0\n");
        }

        Ok(())
    }

    fn generate_binding_with_later_array_context(
        &mut self,
        bind: &BindDecl,
        later_statements: &[Stmt],
        final_expr: Option<&Expr>,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        if bind.type_annotation.is_none() {
            if let Pattern::Ident(name) = &bind.pattern {
                if let Some(source_ty) = self
                    .infer_unannotated_binding_source_type_from_later_context(
                        name,
                        &bind.value,
                        later_statements,
                        final_expr,
                        expected_source,
                    )
                {
                    if let Some(local_name) = self
                        .binding_local_aliases
                        .get(&Self::binding_id(bind))
                        .cloned()
                    {
                        self.set_local_source_type(&local_name, source_ty.clone());
                    }
                    self.set_local_source_type(name, source_ty);
                }
            }
        }

        self.generate_binding(bind)
    }

    fn expected_source_for_returned_binding(
        &self,
        name: &str,
        final_expr: Option<&Expr>,
        expected_source: Option<&Type>,
    ) -> Option<Type> {
        match (final_expr.map(|e| &e.kind), expected_source) {
            (Some(ExprKind::Ident(returned_name)), Some(source_ty)) if returned_name == name => {
                Some(source_ty.clone())
            }
            _ => None,
        }
    }

    fn infer_unannotated_binding_source_type_from_later_context(
        &self,
        name: &str,
        value: &Expr,
        later_statements: &[Stmt],
        final_expr: Option<&Expr>,
        expected_source: Option<&Type>,
    ) -> Option<Type> {
        self.expected_source_for_returned_binding(name, final_expr, expected_source)
            .or_else(|| {
                self.infer_unannotated_record_binding_source_type_from_later_context(
                    name,
                    value,
                    later_statements,
                    final_expr,
                    expected_source,
                )
            })
            .or_else(|| {
                self.infer_unannotated_container_binding_source_type_from_later_iteration_use(
                    name,
                    value,
                    later_statements,
                    final_expr,
                )
            })
            .or_else(|| {
                self.infer_unannotated_list_binding_source_type_from_later_array_use(
                    name,
                    value,
                    later_statements,
                    final_expr,
                )
            })
            .or_else(|| self.infer_expr_source_type(value))
            .or_else(|| {
                if self.is_deferred_callable_expr(value) {
                    return None;
                }
                // Follow later constraints through aliases and branch results.
                // A variant's missing type argument may only become known when
                // its value is stored in a record or passed to a typed callable.
                for (index, stmt) in later_statements.iter().enumerate() {
                    let (expr, context) = match stmt {
                        Stmt::Binding(bind) => {
                            let context = bind
                                .type_annotation
                                .clone()
                                .or_else(|| self.infer_expr_source_type(&bind.value));
                            let context = context.or_else(|| {
                                let Pattern::Ident(later_name) = &bind.pattern else {
                                    return None;
                                };
                                self.expected_source_for_ident_in_expr(
                                    name,
                                    &bind.value,
                                    Some(&Type::Named("Unit".into())),
                                )?;
                                self.infer_unannotated_binding_source_type_from_later_context(
                                    later_name,
                                    &bind.value,
                                    &later_statements[index + 1..],
                                    final_expr,
                                    expected_source,
                                )
                            });
                            (&bind.value, context)
                        }
                        Stmt::Assignment(assign) => {
                            (&assign.value, self.lookup_local_source_type(&assign.name))
                        }
                        Stmt::Expr(expr) => (expr, None),
                    };
                    if let Some(ty) = self
                        .expected_source_for_ident_in_expr(name, expr, context.as_ref())
                        .or_else(|| self.infer_ident_source_type_from_expr_usage(name, expr))
                    {
                        return Some(ty);
                    }
                }
                final_expr.and_then(|expr| {
                    self.expected_source_for_ident_in_expr(name, expr, expected_source)
                        .or_else(|| self.infer_ident_source_type_from_expr_usage(name, expr))
                })
            })
    }

    fn infer_unannotated_container_binding_source_type_from_later_iteration_use(
        &self,
        name: &str,
        value: &Expr,
        later_statements: &[Stmt],
        final_expr: Option<&Expr>,
    ) -> Option<Type> {
        let container_name = match &value.kind {
            ExprKind::ListLit(_) => "List",
            _ if matches!(
                Self::builtin_variant_in_expr(value),
                Some(BuiltinVariant::OptionSome | BuiltinVariant::OptionNone)
            ) =>
            {
                "Option"
            }
            _ => return None,
        };

        for stmt in later_statements {
            if let Some(item_ty) =
                self.find_iteration_item_context_for_ident_in_stmt(name, container_name, stmt)
            {
                return Some(Type::Generic(container_name.to_string(), vec![item_ty]));
            }
        }

        if let Some(expr) = final_expr {
            if let Some(item_ty) =
                self.find_iteration_item_context_for_ident_in_expr(name, container_name, expr)
            {
                return Some(Type::Generic(container_name.to_string(), vec![item_ty]));
            }
        }

        None
    }

    fn builtin_variant_in_expr(expr: &Expr) -> Option<BuiltinVariant> {
        Self::builtin_constructor_in_expr(expr).map(|(variant, _)| variant)
    }

    fn builtin_constructor_in_expr(expr: &Expr) -> Option<(BuiltinVariant, Option<&Expr>)> {
        match &expr.kind {
            ExprKind::Call(call) => match &call.function.kind {
                ExprKind::VariantRef(path) => {
                    let payload = match call.args.as_slice() {
                        [] => None,
                        [payload] => Some(payload.as_ref()),
                        _ => None,
                    };
                    Some((path.builtin()?, payload))
                }
                _ => None,
            },
            ExprKind::Pipe(pipe) => match &pipe.target {
                PipeTarget::Expr(target) => match &target.kind {
                    ExprKind::VariantRef(path) => Some((path.builtin()?, Some(pipe.expr.as_ref()))),
                    _ => None,
                },
                PipeTarget::Ident(_) => None,
            },
            _ => None,
        }
    }

    fn find_iteration_item_context_for_ident_in_stmt(
        &self,
        name: &str,
        container_name: &str,
        stmt: &Stmt,
    ) -> Option<Type> {
        match stmt {
            Stmt::Binding(bind) => {
                let found = self.find_iteration_item_context_for_ident_in_expr(
                    name,
                    container_name,
                    &bind.value,
                );
                if Self::pattern_binds_name(&bind.pattern, name) {
                    None
                } else {
                    found
                }
            }
            Stmt::Expr(expr) => {
                self.find_iteration_item_context_for_ident_in_expr(name, container_name, expr)
            }
            Stmt::Assignment(assign) => self.find_iteration_item_context_for_ident_in_expr(
                name,
                container_name,
                &assign.value,
            ),
        }
    }

    fn find_iteration_item_context_for_ident_in_expr(
        &self,
        name: &str,
        container_name: &str,
        expr: &Expr,
    ) -> Option<Type> {
        match &expr.kind {
            ExprKind::Call(call) => {
                if self.call_first_arg_is_ident(call, name) {
                    if let ExprKind::Ident(function_name) = &call.function.kind {
                        if let Some(item_ty) = self.iteration_item_context_from_call(
                            function_name,
                            container_name,
                            &call.args,
                        ) {
                            return Some(item_ty);
                        }
                    }
                }

                call.args
                    .iter()
                    .find_map(|arg| {
                        self.find_iteration_item_context_for_ident_in_expr(
                            name,
                            container_name,
                            arg,
                        )
                    })
                    .or_else(|| {
                        self.find_iteration_item_context_for_ident_in_expr(
                            name,
                            container_name,
                            &call.function,
                        )
                    })
            }
            ExprKind::Pipe(pipe) => {
                if Self::expr_is_ident(&pipe.expr, name) {
                    if let Some(item_ty) =
                        self.iteration_item_context_from_pipe_target(container_name, &pipe.target)
                    {
                        return Some(item_ty);
                    }
                }

                self.find_iteration_item_context_for_ident_in_expr(name, container_name, &pipe.expr)
                    .or_else(|| match &pipe.target {
                        PipeTarget::Expr(target) => self
                            .find_iteration_item_context_for_ident_in_expr(
                                name,
                                container_name,
                                target,
                            ),
                        PipeTarget::Ident(_) => None,
                    })
            }
            ExprKind::Block(block) => {
                self.find_iteration_item_context_for_ident_in_block(name, container_name, block)
            }
            ExprKind::Then(then) => self
                .find_iteration_item_context_for_ident_in_block(
                    name,
                    container_name,
                    &then.then_block,
                )
                .or_else(|| {
                    then.else_ifs.iter().find_map(|(_, block)| {
                        self.find_iteration_item_context_for_ident_in_block(
                            name,
                            container_name,
                            block,
                        )
                    })
                })
                .or_else(|| {
                    then.else_block.as_ref().and_then(|block| {
                        self.find_iteration_item_context_for_ident_in_block(
                            name,
                            container_name,
                            block,
                        )
                    })
                }),
            ExprKind::Match(match_expr) => self
                .find_iteration_item_context_for_ident_in_expr(
                    name,
                    container_name,
                    &match_expr.expr,
                )
                .or_else(|| {
                    match_expr.arms.iter().find_map(|arm| {
                        self.find_iteration_item_context_for_ident_in_block(
                            name,
                            container_name,
                            &arm.body,
                        )
                    })
                }),
            ExprKind::FieldAccess(object, _) => {
                self.find_iteration_item_context_for_ident_in_expr(name, container_name, object)
            }
            ExprKind::Freeze(inner) => {
                self.find_iteration_item_context_for_ident_in_expr(name, container_name, inner)
            }
            ExprKind::Unary(unary) => self.find_iteration_item_context_for_ident_in_expr(
                name,
                container_name,
                &unary.expr,
            ),
            ExprKind::Binary(binary) => self
                .find_iteration_item_context_for_ident_in_expr(name, container_name, &binary.left)
                .or_else(|| {
                    self.find_iteration_item_context_for_ident_in_expr(
                        name,
                        container_name,
                        &binary.right,
                    )
                }),
            ExprKind::Cast(cast) => {
                self.find_iteration_item_context_for_ident_in_expr(name, container_name, &cast.expr)
            }
            ExprKind::ListLit(items) | ExprKind::ArrayLit(items) => items.iter().find_map(|item| {
                self.find_iteration_item_context_for_ident_in_expr(name, container_name, item)
            }),
            _ => None,
        }
    }

    fn find_iteration_item_context_for_ident_in_block(
        &self,
        name: &str,
        container_name: &str,
        block: &BlockExpr,
    ) -> Option<Type> {
        for stmt in &block.statements {
            if let Some(item_ty) =
                self.find_iteration_item_context_for_ident_in_stmt(name, container_name, stmt)
            {
                return Some(item_ty);
            }
        }

        block.expr.as_ref().and_then(|expr| {
            self.find_iteration_item_context_for_ident_in_expr(name, container_name, expr)
        })
    }

    fn call_first_arg_is_ident(&self, call: &CallExpr, name: &str) -> bool {
        call.args
            .first()
            .is_some_and(|arg| Self::expr_is_ident(arg, name))
    }

    fn iteration_item_context_from_pipe_target(
        &self,
        container_name: &str,
        target: &PipeTarget,
    ) -> Option<Type> {
        match target {
            PipeTarget::Ident(function_name) => {
                self.iteration_item_context_from_call(function_name, container_name, &[])
            }
            PipeTarget::Expr(expr) => match &expr.kind {
                ExprKind::Ident(function_name) => {
                    self.iteration_item_context_from_call(function_name, container_name, &[])
                }
                ExprKind::FieldAccess(_, _) => self
                    .infer_expr_source_type(expr)
                    .and_then(|source_ty| match source_ty {
                        Type::Function(params, _) => params.first().cloned(),
                        _ => None,
                    })
                    .and_then(|param_ty| {
                        Self::container_item_from_source_type(&param_ty, container_name)
                    }),
                _ => None,
            },
        }
    }

    fn iteration_item_context_from_call(
        &self,
        function_name: &str,
        container_name: &str,
        args: &[Box<Expr>],
    ) -> Option<Type> {
        match self.builtin_call_target(function_name) {
            Some("map" | "filter") if args.len() >= 2 => {
                self.callable_param_source_type(&args[1], 0)
            }
            Some("fold") if container_name == "List" && args.len() >= 3 => {
                self.callable_param_source_type(&args[2], 1)
            }
            _ => None,
        }
    }

    fn callable_param_source_type(&self, callable: &Expr, index: usize) -> Option<Type> {
        match &callable.kind {
            ExprKind::Ident(name) => {
                if let Some(Type::Function(params, _)) = self.lookup_active_local_source_type(name)
                {
                    return params.get(index).cloned();
                }

                if let Some(function_name) = self.lookup_generic_function_alias(name) {
                    return self
                        .function_source_sigs
                        .get(&function_name)
                        .and_then(|sig| {
                            if sig.type_params.is_empty() {
                                sig.params.get(index).cloned()
                            } else {
                                None
                            }
                        });
                }

                if let Some(callable) = self.lookup_deferred_lambda_alias(name) {
                    return match self.infer_expr_source_type(&callable) {
                        Some(Type::Function(params, _)) => params.get(index).cloned(),
                        _ => None,
                    };
                }

                if self.has_active_local_binding(name) {
                    return None;
                }

                self.function_source_sigs.get(name).and_then(|sig| {
                    if sig.type_params.is_empty() {
                        sig.params.get(index).cloned()
                    } else {
                        None
                    }
                })
            }
            ExprKind::Lambda(lambda) => lambda.params.get(index).and_then(|param| {
                param
                    .type_annotation
                    .clone()
                    .or_else(|| self.infer_lambda_param_source_type_from_body(lambda, index))
            }),
            _ => match self.infer_expr_source_type(callable) {
                Some(Type::Function(params, _)) => params.get(index).cloned(),
                _ => None,
            },
        }
    }

    fn infer_lambda_param_source_type_from_body(
        &self,
        lambda: &LambdaExpr,
        index: usize,
    ) -> Option<Type> {
        let param = lambda.params.get(index)?;
        self.expected_source_for_ident_in_expr(&param.name, &lambda.body, None)
            .or_else(|| self.infer_ident_source_type_from_expr_usage(&param.name, &lambda.body))
    }

    fn infer_ident_source_type_from_expr_usage(&self, name: &str, expr: &Expr) -> Option<Type> {
        match &expr.kind {
            ExprKind::Binary(binary) => {
                if Self::expr_is_ident(&binary.left, name) {
                    if let Some(other_ty) = self.infer_expr_source_type(&binary.right) {
                        if let Some(ty) =
                            Self::contextual_binary_operand_source_type(&binary.op, &other_ty)
                        {
                            return Some(ty);
                        }
                    }
                }
                if Self::expr_is_ident(&binary.right, name) {
                    if let Some(other_ty) = self.infer_expr_source_type(&binary.left) {
                        if let Some(ty) =
                            Self::contextual_binary_operand_source_type(&binary.op, &other_ty)
                        {
                            return Some(ty);
                        }
                    }
                }

                self.infer_ident_source_type_from_expr_usage(name, &binary.left)
                    .or_else(|| self.infer_ident_source_type_from_expr_usage(name, &binary.right))
            }
            ExprKind::Unary(unary) => {
                if Self::expr_is_ident(&unary.expr, name) {
                    return match unary.op {
                        UnaryOp::Not => Some(Type::Named("Boolean".to_string())),
                        UnaryOp::Neg => None,
                    };
                }
                self.infer_ident_source_type_from_expr_usage(name, &unary.expr)
            }
            // `x as T` says nothing about the type of `x`: the cast converts
            // from whatever `x` is to `T`.
            ExprKind::Cast(cast) => self.infer_ident_source_type_from_expr_usage(name, &cast.expr),
            ExprKind::Call(call) => self
                .expected_source_for_ident_in_expr(name, expr, None)
                .or_else(|| {
                    call.args
                        .iter()
                        .find_map(|arg| self.infer_ident_source_type_from_expr_usage(name, arg))
                })
                .or_else(|| self.infer_ident_source_type_from_expr_usage(name, &call.function)),
            ExprKind::Pipe(pipe) => self
                .expected_source_for_ident_in_expr(name, expr, None)
                .or_else(|| self.infer_ident_source_type_from_expr_usage(name, &pipe.expr))
                .or_else(|| match &pipe.target {
                    PipeTarget::Expr(target) => {
                        self.infer_ident_source_type_from_expr_usage(name, target)
                    }
                    PipeTarget::Ident(_) => None,
                }),
            ExprKind::Block(block) => self.infer_ident_source_type_from_block_usage(name, block),
            ExprKind::Then(then) => self
                .infer_ident_source_type_from_expr_usage(name, &then.condition)
                .or_else(|| self.infer_ident_source_type_from_block_usage(name, &then.then_block))
                .or_else(|| {
                    then.else_ifs.iter().find_map(|(condition, block)| {
                        self.infer_ident_source_type_from_expr_usage(name, condition)
                            .or_else(|| self.infer_ident_source_type_from_block_usage(name, block))
                    })
                })
                .or_else(|| {
                    then.else_block.as_ref().and_then(|block| {
                        self.infer_ident_source_type_from_block_usage(name, block)
                    })
                }),
            ExprKind::While(while_expr) => self
                .infer_ident_source_type_from_expr_usage(name, &while_expr.condition)
                .or_else(|| self.infer_ident_source_type_from_block_usage(name, &while_expr.body)),
            ExprKind::Match(match_expr) => self
                .infer_ident_source_type_from_expr_usage(name, &match_expr.expr)
                .or_else(|| {
                    match_expr.arms.iter().find_map(|arm| {
                        if Self::pattern_binds_name(&arm.pattern, name) {
                            None
                        } else {
                            self.infer_ident_source_type_from_block_usage(name, &arm.body)
                        }
                    })
                }),
            ExprKind::With(with_expr) => {
                for binding in &with_expr.bindings {
                    match binding {
                        FieldInit::Field {
                            name: field_name,
                            value,
                        } => {
                            if let Some(ty) =
                                self.infer_ident_source_type_from_expr_usage(name, value)
                            {
                                return Some(ty);
                            }
                            if field_name == name {
                                return None;
                            }
                        }
                        FieldInit::Spread(value) => {
                            if let Some(ty) =
                                self.infer_ident_source_type_from_expr_usage(name, value)
                            {
                                return Some(ty);
                            }
                        }
                    }
                }
                self.infer_ident_source_type_from_block_usage(name, &with_expr.body)
            }
            ExprKind::WithLifetime(with_lifetime) => {
                self.infer_ident_source_type_from_block_usage(name, &with_lifetime.body)
            }
            ExprKind::FieldAccess(object, _) => {
                self.infer_ident_source_type_from_expr_usage(name, object)
            }
            ExprKind::Freeze(inner) | ExprKind::Await(inner) | ExprKind::Spawn(inner) => {
                self.infer_ident_source_type_from_expr_usage(name, inner)
            }
            ExprKind::ListLit(items) | ExprKind::ArrayLit(items) => items
                .iter()
                .find_map(|item| self.infer_ident_source_type_from_expr_usage(name, item)),
            ExprKind::RangeLit(range) => self
                .infer_ident_source_type_from_expr_usage(name, &range.start)
                .or_else(|| self.infer_ident_source_type_from_expr_usage(name, &range.end)),
            ExprKind::RecordLit(record) => record.fields.iter().find_map(|field| {
                let value = match field {
                    FieldInit::Field { value, .. } | FieldInit::Spread(value) => value,
                };
                self.infer_ident_source_type_from_expr_usage(name, value)
            }),
            ExprKind::Clone(clone) => self
                .infer_ident_source_type_from_expr_usage(name, &clone.base)
                .or_else(|| {
                    clone.updates.fields.iter().find_map(|field| {
                        let value = match field {
                            FieldInit::Field { value, .. } | FieldInit::Spread(value) => value,
                        };
                        self.infer_ident_source_type_from_expr_usage(name, value)
                    })
                }),
            ExprKind::PrototypeClone(proto_clone) => {
                proto_clone.updates.fields.iter().find_map(|field| {
                    let value = match field {
                        FieldInit::Field { value, .. } | FieldInit::Spread(value) => value,
                    };
                    self.infer_ident_source_type_from_expr_usage(name, value)
                })
            }
            ExprKind::Lambda(lambda) => {
                if lambda.params.iter().any(|param| param.name == name) {
                    None
                } else {
                    self.infer_ident_source_type_from_expr_usage(name, &lambda.body)
                }
            }
            ExprKind::IntLit(_)
            | ExprKind::FloatLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::BoolLit(_)
            | ExprKind::Unit
            | ExprKind::Ident(_)
            | ExprKind::VariantRef(_)
            | ExprKind::Break
            | ExprKind::Continue
            | ExprKind::Return(None) => None,
            ExprKind::Return(Some(inner)) => {
                self.infer_ident_source_type_from_expr_usage(name, inner)
            }
        }
    }

    fn infer_ident_source_type_from_block_usage(
        &self,
        name: &str,
        block: &BlockExpr,
    ) -> Option<Type> {
        for stmt in &block.statements {
            match stmt {
                Stmt::Binding(bind) => {
                    if let Some(ty) =
                        self.infer_ident_source_type_from_expr_usage(name, &bind.value)
                    {
                        return Some(ty);
                    }
                    if Self::pattern_binds_name(&bind.pattern, name) {
                        return None;
                    }
                }
                Stmt::Assignment(assign) => {
                    if let Some(ty) =
                        self.infer_ident_source_type_from_expr_usage(name, &assign.value)
                    {
                        return Some(ty);
                    }
                }
                Stmt::Expr(expr) => {
                    if let Some(ty) = self.infer_ident_source_type_from_expr_usage(name, expr) {
                        return Some(ty);
                    }
                }
            }
        }

        block
            .expr
            .as_ref()
            .and_then(|expr| self.infer_ident_source_type_from_expr_usage(name, expr))
    }

    fn contextual_binary_operand_source_type(op: &BinaryOp, other: &Type) -> Option<Type> {
        let named = match other {
            Type::Named(name) => name.as_str(),
            _ => return None,
        };

        match op {
            BinaryOp::Add => match named {
                "Int32" | "Int64" | "Float64" | "String" => Some(other.clone()),
                _ => None,
            },
            BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => match named {
                "Int32" | "Int64" | "Float64" => Some(other.clone()),
                _ => None,
            },
            BinaryOp::Eq | BinaryOp::Ne => match named {
                "Int32" | "Int64" | "Float64" | "Boolean" | "Char" => Some(other.clone()),
                _ => None,
            },
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => match named {
                "Int32" | "Int64" | "Float64" => Some(other.clone()),
                _ => None,
            },
            BinaryOp::And | BinaryOp::Or => match named {
                "Boolean" => Some(other.clone()),
                _ => None,
            },
        }
    }

    fn infer_unannotated_record_binding_source_type_from_later_context(
        &self,
        name: &str,
        value: &Expr,
        later_statements: &[Stmt],
        final_expr: Option<&Expr>,
        expected_source: Option<&Type>,
    ) -> Option<Type> {
        let ExprKind::RecordLit(record_lit) = &value.kind else {
            return None;
        };

        let type_params = self.record_type_params.get(&record_lit.name)?;
        if type_params.is_empty() {
            return Some(Type::Named(record_lit.name.clone()));
        }

        let mut substitution = HashMap::new();
        for field in &record_lit.fields {
            let FieldInit::Field {
                name: field_name,
                value,
            } = field
            else {
                continue;
            };
            let Some(value_ty) = self.infer_expr_source_type(value) else {
                continue;
            };
            let Some(field_ty) = self.record_field_type(&record_lit.name, field_name) else {
                continue;
            };
            Self::bind_source_type_params(field_ty, &value_ty, type_params, &mut substitution);
        }

        for stmt in later_statements {
            if let Stmt::Expr(expr) = stmt {
                self.bind_record_binding_type_params_from_expr(
                    name,
                    &record_lit.name,
                    expr,
                    expected_source,
                    type_params,
                    &mut substitution,
                );
            }
        }

        if let Some(expr) = final_expr {
            self.bind_record_binding_type_params_from_expr(
                name,
                &record_lit.name,
                expr,
                expected_source,
                type_params,
                &mut substitution,
            );
        }

        let args = type_params
            .iter()
            .map(|param| substitution.get(param).cloned())
            .collect::<Option<Vec<_>>>()?;
        Some(Type::Generic(record_lit.name.clone(), args))
    }

    fn bind_record_binding_type_params_from_expr(
        &self,
        binding_name: &str,
        record_name: &str,
        expr: &Expr,
        expected_source: Option<&Type>,
        type_params: &[String],
        substitution: &mut HashMap<String, Type>,
    ) {
        match &expr.kind {
            ExprKind::FieldAccess(object, field) => {
                if Self::expr_is_ident(object, binding_name) {
                    if let Some(field_ty) = expected_source {
                        self.bind_record_binding_field_context(
                            record_name,
                            field,
                            field_ty,
                            type_params,
                            substitution,
                        );
                    }
                }
            }
            ExprKind::Match(match_expr) => {
                if let ExprKind::FieldAccess(object, field) = &match_expr.expr.kind {
                    if Self::expr_is_ident(object, binding_name) {
                        self.bind_record_binding_field_match_context(
                            record_name,
                            field,
                            match_expr,
                            expected_source,
                            type_params,
                            substitution,
                        );
                    }
                }
            }
            ExprKind::Call(call) => {
                if let ExprKind::FieldAccess(object, field) = &call.function.kind {
                    if Self::expr_is_ident(object, binding_name) {
                        self.bind_record_binding_field_callable_call_context(
                            record_name,
                            field,
                            &call.args,
                            expected_source,
                            type_params,
                            substitution,
                        );
                    }
                }

                for arg in &call.args {
                    self.bind_record_binding_type_params_from_expr(
                        binding_name,
                        record_name,
                        arg,
                        expected_source,
                        type_params,
                        substitution,
                    );
                }

                self.bind_record_binding_type_params_from_expr(
                    binding_name,
                    record_name,
                    &call.function,
                    expected_source,
                    type_params,
                    substitution,
                );
            }
            ExprKind::Then(then) => {
                self.bind_record_binding_type_params_from_block(
                    binding_name,
                    record_name,
                    &then.then_block,
                    expected_source,
                    type_params,
                    substitution,
                );
                for (_, block) in &then.else_ifs {
                    self.bind_record_binding_type_params_from_block(
                        binding_name,
                        record_name,
                        block,
                        expected_source,
                        type_params,
                        substitution,
                    );
                }
                if let Some(block) = &then.else_block {
                    self.bind_record_binding_type_params_from_block(
                        binding_name,
                        record_name,
                        block,
                        expected_source,
                        type_params,
                        substitution,
                    );
                }
            }
            ExprKind::Pipe(pipe) => {
                if let PipeTarget::Expr(target) = &pipe.target {
                    if let ExprKind::FieldAccess(object, field) = &target.kind {
                        if Self::expr_is_ident(object, binding_name) {
                            self.bind_record_binding_field_callable_pipe_context(
                                record_name,
                                field,
                                &pipe.expr,
                                expected_source,
                                type_params,
                                substitution,
                            );
                        }
                    }
                }

                self.bind_record_binding_type_params_from_expr(
                    binding_name,
                    record_name,
                    &pipe.expr,
                    expected_source,
                    type_params,
                    substitution,
                );

                if let PipeTarget::Expr(target) = &pipe.target {
                    self.bind_record_binding_type_params_from_expr(
                        binding_name,
                        record_name,
                        target,
                        expected_source,
                        type_params,
                        substitution,
                    );
                }
            }
            ExprKind::Block(block) => {
                self.bind_record_binding_type_params_from_block(
                    binding_name,
                    record_name,
                    block,
                    expected_source,
                    type_params,
                    substitution,
                );
            }
            _ => {}
        }
    }

    fn bind_record_binding_type_params_from_block(
        &self,
        binding_name: &str,
        record_name: &str,
        block: &BlockExpr,
        expected_source: Option<&Type>,
        type_params: &[String],
        substitution: &mut HashMap<String, Type>,
    ) {
        if let Some(expr) = &block.expr {
            self.bind_record_binding_type_params_from_expr(
                binding_name,
                record_name,
                expr,
                expected_source,
                type_params,
                substitution,
            );
        } else if let Some(Stmt::Expr(expr)) = block.statements.last() {
            self.bind_record_binding_type_params_from_expr(
                binding_name,
                record_name,
                expr,
                expected_source,
                type_params,
                substitution,
            );
        }
    }

    fn bind_record_binding_field_callable_call_context(
        &self,
        record_name: &str,
        field: &str,
        args: &[Box<Expr>],
        expected_result_source: Option<&Type>,
        type_params: &[String],
        substitution: &mut HashMap<String, Type>,
    ) {
        let Some(Type::Function(params, return_ty)) = self.record_field_type(record_name, field)
        else {
            return;
        };

        for (param_ty, arg) in params.iter().zip(args.iter()) {
            if let Some(arg_ty) = self.infer_expr_source_type(arg) {
                Self::bind_source_type_params(param_ty, &arg_ty, type_params, substitution);
            }
        }

        if let Some(expected_result_source) = expected_result_source {
            Self::bind_source_type_params(
                return_ty,
                expected_result_source,
                type_params,
                substitution,
            );
        }
    }

    fn bind_record_binding_field_context(
        &self,
        record_name: &str,
        field: &str,
        field_ty: &Type,
        type_params: &[String],
        substitution: &mut HashMap<String, Type>,
    ) {
        if let Some(field_template) = self.record_field_type(record_name, field) {
            Self::bind_source_type_params(field_template, field_ty, type_params, substitution);
        }
    }

    fn bind_record_binding_field_callable_pipe_context(
        &self,
        record_name: &str,
        field: &str,
        pipe_arg: &Expr,
        expected_result_source: Option<&Type>,
        type_params: &[String],
        substitution: &mut HashMap<String, Type>,
    ) {
        let Some(Type::Function(params, return_ty)) = self.record_field_type(record_name, field)
        else {
            return;
        };

        if let Some((param_ty, arg_ty)) = params
            .first()
            .zip(self.infer_expr_source_type(pipe_arg).as_ref())
        {
            Self::bind_source_type_params(param_ty, arg_ty, type_params, substitution);
        }

        if let Some(expected_result_source) = expected_result_source {
            Self::bind_source_type_params(
                return_ty,
                expected_result_source,
                type_params,
                substitution,
            );
        }
    }

    fn bind_record_binding_field_match_context(
        &self,
        record_name: &str,
        field: &str,
        match_expr: &MatchExpr,
        expected_source: Option<&Type>,
        type_params: &[String],
        substitution: &mut HashMap<String, Type>,
    ) {
        let Some(expected_source) = expected_source else {
            return;
        };
        let Some(field_template) = self.record_field_type(record_name, field) else {
            return;
        };
        let mut context = VariantPayloadBindContext {
            field_template,
            expected_source,
            type_params,
            substitution,
        };

        for arm in &match_expr.arms {
            match &arm.pattern {
                Pattern::Some(inner) => {
                    self.bind_variant_payload_from_match_arm(
                        &mut context,
                        "Option",
                        0,
                        inner,
                        &arm.body,
                    );
                }
                Pattern::Ok(inner) => {
                    self.bind_variant_payload_from_match_arm(
                        &mut context,
                        "Result",
                        0,
                        inner,
                        &arm.body,
                    );
                }
                Pattern::Err(inner) => {
                    self.bind_variant_payload_from_match_arm(
                        &mut context,
                        "Result",
                        1,
                        inner,
                        &arm.body,
                    );
                }
                _ => {}
            }
        }
    }

    fn bind_variant_payload_from_match_arm(
        &self,
        context: &mut VariantPayloadBindContext<'_>,
        variant_type_name: &str,
        payload_index: usize,
        payload_pattern: &Pattern,
        body: &BlockExpr,
    ) {
        let Pattern::Ident(name) = payload_pattern else {
            return;
        };
        let Some(payload_expected_source) =
            self.expected_source_for_ident_in_block(name, body, Some(context.expected_source))
        else {
            return;
        };
        let Type::Generic(name, args) = context.field_template else {
            return;
        };
        if name != variant_type_name {
            return;
        }
        let Some(payload_template) = args.get(payload_index) else {
            return;
        };
        Self::bind_source_type_params(
            payload_template,
            &payload_expected_source,
            context.type_params,
            context.substitution,
        );
    }

    fn expr_is_ident(expr: &Expr, name: &str) -> bool {
        matches!(&expr.kind, ExprKind::Ident(candidate) if candidate == name)
    }

    fn expected_source_for_ident_in_block(
        &self,
        name: &str,
        block: &BlockExpr,
        expected_source: Option<&Type>,
    ) -> Option<Type> {
        if let Some(expr) = block.expr.as_deref() {
            return self.expected_source_for_ident_in_expr(name, expr, expected_source);
        }

        match block.statements.last() {
            Some(Stmt::Expr(expr)) => {
                self.expected_source_for_ident_in_expr(name, expr, expected_source)
            }
            _ => None,
        }
    }

    fn expected_source_for_ident_in_expr(
        &self,
        name: &str,
        expr: &Expr,
        expected_source: Option<&Type>,
    ) -> Option<Type> {
        if Self::expr_is_ident(expr, name) {
            return expected_source.cloned();
        }

        match &expr.kind {
            ExprKind::Pipe(pipe) if Self::expr_is_ident(&pipe.expr, name) => {
                self.expected_source_for_pipe_target_first_arg(&pipe.target)
            }
            ExprKind::Pipe(pipe) => match &pipe.target {
                PipeTarget::Ident(target_name) if target_name == name => {
                    let arg_ty = self.infer_expr_source_type(&pipe.expr)?;
                    let return_ty = expected_source.cloned().or_else(|| {
                        self.infer_expr_source_type_with_bindings(expr, &HashMap::new())
                    })?;
                    Some(Type::Function(vec![arg_ty], Box::new(return_ty)))
                }
                PipeTarget::Expr(target) if Self::expr_is_ident(target, name) => {
                    let arg_ty = self.infer_expr_source_type(&pipe.expr)?;
                    let return_ty = expected_source.cloned().or_else(|| {
                        self.infer_expr_source_type_with_bindings(expr, &HashMap::new())
                    })?;
                    Some(Type::Function(vec![arg_ty], Box::new(return_ty)))
                }
                PipeTarget::Expr(target) => {
                    self.expected_source_for_ident_in_expr(name, target, expected_source)
                }
                PipeTarget::Ident(_) => None,
            },
            ExprKind::Call(call) => {
                if let ExprKind::Ident(func_name) = &call.function.kind {
                    if func_name == name {
                        let arg_tys = call
                            .args
                            .iter()
                            .map(|arg| self.infer_expr_source_type(arg))
                            .collect::<Option<Vec<_>>>()?;
                        let return_ty = expected_source.cloned().or_else(|| {
                            self.infer_expr_source_type_with_bindings(expr, &HashMap::new())
                        })?;
                        return Some(Type::Function(arg_tys, Box::new(return_ty)));
                    }

                    for (index, arg) in call.args.iter().enumerate() {
                        if Self::expr_is_ident(arg, name) {
                            return self.expected_function_param_source_type(func_name, index);
                        }
                    }
                }
                None
            }
            ExprKind::Block(block) => {
                self.expected_source_for_ident_in_block(name, block, expected_source)
            }
            ExprKind::RecordLit(record) => {
                let record_ty = expected_source
                    .cloned()
                    .or_else(|| self.infer_expr_source_type(expr))?;
                record.fields.iter().find_map(|field| {
                    let FieldInit::Field {
                        name: field_name,
                        value,
                    } = field
                    else {
                        return None;
                    };
                    let field_ty = self.instantiated_record_field_type(&record_ty, field_name)?;
                    self.expected_source_for_ident_in_expr(name, value, Some(&field_ty))
                })
            }
            ExprKind::Then(then) => self
                .expected_source_for_ident_in_block(name, &then.then_block, expected_source)
                .or_else(|| {
                    then.else_ifs.iter().find_map(|(_, block)| {
                        self.expected_source_for_ident_in_block(name, block, expected_source)
                    })
                })
                .or_else(|| {
                    then.else_block.as_ref().and_then(|block| {
                        self.expected_source_for_ident_in_block(name, block, expected_source)
                    })
                }),
            _ => None,
        }
    }

    fn expected_source_for_pipe_target_first_arg(&self, target: &PipeTarget) -> Option<Type> {
        match target {
            PipeTarget::Ident(func_name) => self.expected_function_param_source_type(func_name, 0),
            PipeTarget::Expr(expr) => match &expr.kind {
                ExprKind::Ident(func_name) => {
                    self.expected_function_param_source_type(func_name, 0)
                }
                _ => None,
            },
        }
    }

    fn expected_function_param_source_type(&self, func_name: &str, index: usize) -> Option<Type> {
        let sig = self.function_source_sigs.get(func_name)?;
        if !sig.type_params.is_empty() {
            return None;
        }
        sig.params.get(index).cloned()
    }

    fn generate_binding(&mut self, bind: &BindDecl) -> Result<(), CodeGenError> {
        // For now, only handle simple identifier patterns
        // Full pattern support (including destructuring) is TODO
        match &bind.pattern {
            Pattern::Ident(name) => {
                let local_name = self
                    .binding_local_aliases
                    .get(&Self::binding_id(bind))
                    .cloned();
                let storage_name = local_name.as_deref().unwrap_or(name);
                let binding_source_ty = bind
                    .type_annotation
                    .clone()
                    .or_else(|| self.lookup_local_source_type(storage_name))
                    .or_else(|| self.lookup_local_source_type(name))
                    .or_else(|| self.infer_expr_source_type(&bind.value));
                let generic_function_alias = if bind.type_annotation.is_none() {
                    self.generic_function_alias_target(&bind.value)
                } else {
                    None
                };
                let deferred_lambda_alias = if bind.type_annotation.is_none()
                    && binding_source_ty.is_none()
                    && generic_function_alias.is_none()
                    && self.is_deferred_callable_expr(&bind.value)
                {
                    Some((*bind.value).clone())
                } else {
                    None
                };

                // Infer type of the value for variable tracking
                if let Some(annotation) = &bind.type_annotation {
                    self.set_local_source_type(storage_name, annotation.clone());
                    self.set_local_source_type(name, annotation.clone());
                    self.register_record_var_type(name, annotation);
                } else if let Some(ty) = &binding_source_ty {
                    self.register_record_var_type(name, ty);
                    self.set_local_source_type(storage_name, ty.clone());
                    self.set_local_source_type(name, ty.clone());
                }

                // Generate the value expression. Function annotations provide
                // the runtime ABI for zero-argument function values, which are
                // otherwise parsed as shorthand calls.
                if let Some(annotation) = &bind.type_annotation {
                    self.clear_generic_function_alias(name);
                    self.clear_deferred_lambda_alias(name);
                    self.generate_expr_with_expected_source(&bind.value, annotation)?;
                } else if let Some(function_name) = generic_function_alias.as_ref() {
                    self.clear_deferred_lambda_alias(name);
                    self.set_generic_function_alias(name, function_name.clone());
                    self.output.push_str(&format!(
                        "    i32.const 0 ;; generic function alias for {}\n",
                        function_name
                    ));
                } else if let Some(callable) = deferred_lambda_alias {
                    self.clear_generic_function_alias(name);
                    self.set_deferred_lambda_alias(name, callable);
                    self.output
                        .push_str("    i32.const 0 ;; deferred callable alias\n");
                } else if let Some(source_ty) = binding_source_ty.as_ref() {
                    self.clear_generic_function_alias(name);
                    self.clear_deferred_lambda_alias(name);
                    if Self::is_unit_source_type(source_ty) {
                        self.generate_expr(&bind.value)?;
                    } else {
                        self.generate_expr_with_expected_source(&bind.value, source_ty)?;
                    }
                } else {
                    self.clear_generic_function_alias(name);
                    self.clear_deferred_lambda_alias(name);
                    self.generate_expr(&bind.value)?;
                }

                // Store in local (it should already be declared and registered)
                if self.lookup_local(name).is_none() {
                    return Err(CodeGenError::UndefinedVariable(name.clone()));
                }

                if binding_source_ty
                    .as_ref()
                    .is_some_and(Self::is_unit_source_type)
                    && !self.expr_leaves_value(&bind.value)
                    && !self.expr_synthesizes_unit_value(&bind.value)
                {
                    self.output.push_str("    i32.const 0\n");
                }
                self.output
                    .push_str(&format!("    local.set ${}\n", storage_name));
                self.set_local_alias(name, storage_name.to_string());
                self.activate_local_binding(name);
            }
            Pattern::Record(_, _)
            | Pattern::RecordDestruct { .. }
            | Pattern::Some(_)
            | Pattern::Ok(_)
            | Pattern::Err(_)
            | Pattern::EnumVariant { .. }
            | Pattern::None
            | Pattern::EmptyList
            | Pattern::ListCons(_, _)
            | Pattern::ListExact(_)
            | Pattern::Literal(_)
            | Pattern::Wildcard => {
                self.generate_pattern_binding(bind)?;
                let mut names = HashSet::new();
                self.collect_pattern_bindings_for_codegen(&bind.pattern, &mut names);
                for name in names {
                    self.activate_local_binding(&name);
                }
            }
        }

        Ok(())
    }

    fn generate_pattern_binding(&mut self, bind: &BindDecl) -> Result<(), CodeGenError> {
        let source_ty = bind
            .type_annotation
            .clone()
            .or_else(|| self.infer_expr_source_type(&bind.value));
        let wasm_ty = if let Some(source_ty) = &source_ty {
            self.convert_type(source_ty)?
        } else {
            self.infer_expr_type(&bind.value)?
        };
        // The prepass registers the types of the names this pattern binds in
        // the scope it ran in. A `with` body prepass scope is gone by the time
        // its statements are emitted, so register them again in the emission
        // scope: later uses (such as an index access) need the source types.
        self.collect_locals_from_pattern(
            &bind.pattern,
            &wasm_ty,
            source_ty.as_ref(),
            &mut Vec::new(),
        )?;
        let bind_id = self.alloc_node_id(Self::ast_node_key(bind.value.id, 3));
        let scrutinee_local = format!("__pat_bind_scrutinee_{}", bind_id);
        let prefix = format!("__pb{}", bind_id);

        if let Some(source_ty) = &source_ty {
            self.generate_expr_with_expected_source(&bind.value, source_ty)?;
        } else {
            self.generate_expr(&bind.value)?;
        }
        self.output
            .push_str(&format!("    local.set ${}\n", scrutinee_local));
        self.output
            .push_str(&format!("    local.get ${}\n", scrutinee_local));
        let mut step = 0usize;
        let bindings = self.generate_pattern_match(
            &bind.pattern,
            source_ty.as_ref(),
            &scrutinee_local,
            &prefix,
            &mut step,
        )?;

        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        for (name, load_code) in bindings {
            self.output.push_str(&load_code);
            self.output
                .push_str(&format!("        local.set ${}\n", name));
            self.set_local_alias(&name, name.clone());
        }
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        unreachable\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");

        Ok(())
    }

    #[allow(dead_code)]
    fn bind_record_fields(
        &mut self,
        record_name: &str,
        fields: &[(String, Pattern)],
        source_local: &str,
    ) -> Result<(), CodeGenError> {
        for (field_name, field_pattern) in fields {
            self.load_record_field_from_local(record_name, source_local, field_name)?;
            let field_type = self.record_field_type(record_name, field_name).cloned();
            self.bind_pattern_value(field_pattern, field_type.as_ref())?;
        }

        Ok(())
    }

    #[allow(dead_code)]
    fn bind_pattern_value(
        &mut self,
        pattern: &Pattern,
        value_type: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        match pattern {
            Pattern::Ident(name) => {
                if self.lookup_local(name).is_none() {
                    return Err(CodeGenError::UndefinedVariable(name.clone()));
                }

                self.output.push_str(&format!("    local.set ${}\n", name));
                if let Some(value_type) = value_type {
                    self.set_local_source_type(name, value_type.clone());
                    self.register_record_var_type(name, value_type);
                }
            }
            Pattern::Wildcard => {
                self.output.push_str("    drop\n");
            }
            Pattern::Record(record_name, fields) => {
                self.output.push_str("    local.set $base_tmp\n");
                self.bind_record_fields(record_name, fields, "base_tmp")?;
            }
            Pattern::RecordDestruct {
                type_name,
                fields,
                rest,
            } => {
                self.output.push_str("    local.set $base_tmp\n");
                self.bind_record_fields(type_name, fields, "base_tmp")?;
                self.bind_record_rest(type_name, fields, rest.as_ref(), "base_tmp")?;
            }
            _ => {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "Nested pattern {:?} in record bindings not yet supported",
                    pattern
                )));
            }
        }

        Ok(())
    }

    fn load_record_field_from_local(
        &mut self,
        record_name: &str,
        source_local: &str,
        field_name: &str,
    ) -> Result<(), CodeGenError> {
        let field_offset = self.record_field_offset(record_name, field_name)?;
        self.output
            .push_str(&format!("    local.get ${}\n", source_local));
        self.output
            .push_str(&format!("    i32.const {}\n", field_offset));
        self.output.push_str("    i32.add\n");
        let field_type = self.record_field_type(record_name, field_name);
        self.output
            .push_str(&format!("    {}\n", self.wasm_load_op_for_type(field_type)));
        Ok(())
    }

    fn record_field_offset(
        &self,
        record_name: &str,
        field_name: &str,
    ) -> Result<u32, CodeGenError> {
        self.record_field_offsets
            .get(record_name)
            .and_then(|fields| fields.get(field_name))
            .copied()
            .ok_or_else(|| Self::invalid_record_layout_error(record_name, field_name))
    }

    fn record_field_type(&self, record_name: &str, field_name: &str) -> Option<&Type> {
        self.records
            .get(record_name)?
            .iter()
            .find_map(|(name, ty)| (name == field_name).then_some(ty))
    }

    fn record_rest_load_code(
        &mut self,
        record_name: &str,
        source_ty: Option<&Type>,
        fields: &[(String, Pattern)],
        source_local: &str,
        clone_tmp_local: &str,
        indent: &str,
    ) -> Result<(String, String), CodeGenError> {
        let residual_name = self.ensure_residual_record_definition(record_name, fields)?;
        let residual_fields = self.records.get(&residual_name).cloned().ok_or_else(|| {
            CodeGenError::NotImplemented(format!("residual record {}", residual_name))
        })?;
        let residual_offsets = self
            .record_field_offsets
            .get(&residual_name)
            .cloned()
            .ok_or_else(|| {
                CodeGenError::NotImplemented(format!("field offsets for {}", residual_name))
            })?;
        let residual_size = self.record_size(&residual_name, residual_fields.len());
        let mut code = String::new();

        code.push_str(&format!(
            "{indent}i32.const {} ;; rest record size\n",
            residual_size
        ));
        code.push_str(&format!("{indent}call $allocate\n"));
        code.push_str(&format!("{indent}local.set ${clone_tmp_local}\n"));

        for (field_name, field_ty) in residual_fields {
            let source_offset =
                self.instantiated_record_field_offset(record_name, source_ty, &field_name)?;
            let residual_offset = residual_offsets.get(&field_name).copied().ok_or_else(|| {
                CodeGenError::NotImplemented(format!(
                    "residual field {} in residual record {}",
                    field_name, residual_name
                ))
            })?;
            code.push_str(&format!("{indent}local.get ${clone_tmp_local}\n"));
            code.push_str(&format!("{indent}i32.const {}\n", residual_offset));
            code.push_str(&format!("{indent}i32.add\n"));
            code.push_str(&format!("{indent}local.get ${}\n", source_local));
            code.push_str(&format!("{indent}i32.const {}\n", source_offset));
            code.push_str(&format!("{indent}i32.add\n"));
            code.push_str(&format!(
                "{indent}{} ;; load rest field {}\n",
                self.wasm_load_op_for_type(Some(&field_ty)),
                field_name
            ));
            code.push_str(&format!(
                "{indent}{} ;; store rest field {}\n",
                self.wasm_store_op_for_type(Some(&field_ty)),
                field_name
            ));
        }

        code.push_str(&format!("{indent}local.get ${clone_tmp_local}\n"));
        Ok((residual_name, code))
    }

    #[allow(dead_code)]
    fn bind_record_rest(
        &mut self,
        record_name: &str,
        fields: &[(String, Pattern)],
        rest: Option<&String>,
        source_local: &str,
    ) -> Result<(), CodeGenError> {
        let Some(rest_name) = rest else {
            return Ok(());
        };
        if rest_name == "_" {
            return Ok(());
        }

        if self.lookup_local(rest_name).is_none() {
            return Err(CodeGenError::UndefinedVariable(rest_name.clone()));
        }

        let (residual_name, load_code) = self.record_rest_load_code(
            record_name,
            None,
            fields,
            source_local,
            "clone_tmp",
            "    ",
        )?;
        self.output.push_str(&load_code);
        self.output
            .push_str(&format!("    local.set ${}\n", rest_name));
        self.set_local_source_type(rest_name, Type::Named(residual_name.clone()));
        self.var_types.insert(rest_name.clone(), residual_name);
        Ok(())
    }

    fn generate_assignment(&mut self, assign: &AssignStmt) -> Result<(), CodeGenError> {
        let storage_name = self
            .lookup_local_alias(&assign.name)
            .map(str::to_string)
            .unwrap_or_else(|| assign.name.clone());
        let source_ty = self
            .lookup_active_local_source_type(&assign.name)
            .or_else(|| self.infer_expr_source_type(&assign.value));

        if let Some(source_ty) = source_ty.as_ref() {
            self.set_local_source_type(&storage_name, source_ty.clone());
            self.set_local_source_type(&assign.name, source_ty.clone());
            self.generate_expr_with_expected_source(&assign.value, source_ty)?;
        } else {
            self.generate_expr(&assign.value)?;
        }

        // Store in local
        if self.has_active_local_binding(&assign.name) {
            self.output
                .push_str(&format!("    local.set ${}\n", storage_name));
        } else {
            return Err(CodeGenError::UndefinedVariable(assign.name.clone()));
        }
        // The RHS has been materialized into the runtime local. Any earlier
        // compile-time callable alias for this visible binding is now stale,
        // including when an inner block assigns an outer local.
        self.clear_visible_callable_aliases(&assign.name);

        Ok(())
    }

    fn generate_temporal_scope(
        &mut self,
        lifetime: &str,
        body: &BlockExpr,
    ) -> Result<(), CodeGenError> {
        // Experimental temporal constraints do not change ordinary value
        // storage. Host resource destruction needs a separate validated ABI.
        self.temporal_scope_stack.push(lifetime.to_string());
        let result = self.generate_block_as_expression(body);
        self.temporal_scope_stack.pop();
        result
    }

    #[allow(dead_code)]
    fn register_temporal_resource(
        &mut self,
        resource_var: &str,
        resource_type: &str,
    ) -> Result<(), CodeGenError> {
        if let Some(cleanup_fn) = self.cleanup_functions.get(resource_type) {
            if let Some(current_lifetime) = self.temporal_scope_stack.last() {
                // Register the resource for cleanup
                self.output.push_str(&format!(
                    "    ;; Register {} resource '{}' for cleanup\n",
                    resource_type, resource_var
                ));
                self.output
                    .push_str(&format!("    local.get ${}\n", resource_var));

                // Get function index for cleanup function (simplified - would need actual function table)
                let cleanup_index = match cleanup_fn.as_str() {
                    "cleanup_file" => 1,
                    "cleanup_database" => 2,
                    "cleanup_transaction" => 3,
                    _ => 0,
                };

                self.output
                    .push_str(&format!("    i32.const {}\n", cleanup_index));
                self.output.push_str("    call $register_resource\n");

                // Track in our internal structures
                if let Some(resources) = self.temporal_resources.get_mut(current_lifetime) {
                    resources.push((resource_var.to_string(), cleanup_fn.clone()));
                }
            }
        }
        Ok(())
    }

    fn generate_expr(&mut self, expr: &Expr) -> Result<(), CodeGenError> {
        match &expr.kind {
            ExprKind::IntLit(n) => {
                // The node leaves its own type on the stack: the checked type
                // when usable, else the literal's natural width (the legacy
                // answer from `infer_expr_type`). Any other type is an error,
                // never a silent default.
                let wasm_ty = match self.infer_expr_type(expr)? {
                    ty @ (WasmType::I32 | WasmType::I64) => ty,
                    other => {
                        return Err(CodeGenError::UnsupportedFeature(format!(
                            "integer literal {} has non-integer Wasm type {:?}",
                            n, other
                        )))
                    }
                };
                self.output.push_str(&format!(
                    "    {}.const {}\n",
                    self.wasm_type_str(wasm_ty),
                    n
                ));
            }
            ExprKind::FloatLit(f) => {
                self.output.push_str(&format!("    f64.const {}\n", f));
            }
            ExprKind::BoolLit(b) => {
                self.output
                    .push_str(&format!("    i32.const {}\n", if *b { 1 } else { 0 }));
            }
            ExprKind::Unit => {
                self.output.push_str("    i32.const 0\n");
            }
            ExprKind::Ident(name) => {
                // Captures and active lexical bindings both lower to Wasm locals.
                if (self.in_lambda_with_captures && self.captured_vars.contains(name))
                    || self.has_active_local_binding(name)
                {
                    self.emit_local_get(name);
                } else if self.global_types.contains_key(name) {
                    self.output.push_str(&format!("    global.get ${}\n", name));
                } else if self.functions.contains_key(name) {
                    let is_expected_function_value = self.lambda_abi_stack.last().is_some();
                    let has_runtime_params = self
                        .function_source_sigs
                        .get(name)
                        .is_some_and(|sig| !sig.params.is_empty());

                    if is_expected_function_value || has_runtime_params {
                        self.generate_named_function_reference(name)?;
                    } else {
                        // Existing shorthand for zero-argument functions.
                        self.output.push_str(&format!("    call ${}\n", name));
                    }
                } else {
                    return Err(CodeGenError::UndefinedVariable(name.clone()));
                }
            }
            ExprKind::VariantRef(path) => {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "enum constructor '{}::{}' is not a first-class value; invoke it with OSV call syntax",
                    path.enum_name, path.variant_name
                )));
            }
            ExprKind::Binary(binary) => {
                self.generate_binary_expr(binary)?;
            }
            ExprKind::Unary(unary) => {
                self.generate_unary_expr(unary)?;
            }
            ExprKind::Cast(cast) => {
                self.generate_cast_expr(cast)?;
            }
            ExprKind::Call(call) => {
                self.generate_call_expr(call)?;
            }
            ExprKind::Block(block) => {
                self.generate_block(block)?;
            }
            ExprKind::RecordLit(record_lit) => {
                let record_source_ty = self
                    .infer_record_lit_source_type(record_lit)
                    .unwrap_or_else(|| Type::Named(record_lit.name.clone()));
                self.generate_record_literal_with_source_type(record_lit, &record_source_ty)?;
            }
            ExprKind::FieldAccess(obj_expr, field) => {
                // Generate object expression
                self.generate_expr(obj_expr)?;

                // Get the type of the object expression
                let object_source_ty = self.infer_expr_source_type(obj_expr);
                let record_name = if let Some(source_ty) = &object_source_ty {
                    self.source_record_name(source_ty)
                        .map(str::to_string)
                        .ok_or_else(|| {
                            CodeGenError::NotImplemented(format!("field access for {}", field))
                        })?
                } else if let ExprKind::Ident(var_name) = &obj_expr.kind {
                    // For identifiers, look up the record type from variable tracking.
                    self.has_active_local_binding(var_name)
                        .then(|| self.var_types.get(var_name).cloned())
                        .flatten()
                        .ok_or_else(|| {
                            CodeGenError::NotImplemented(format!(
                                "field access on unknown variable: {}",
                                var_name
                            ))
                        })?
                } else if let ExprKind::RecordLit(record_lit) = &obj_expr.kind {
                    // Direct record literal
                    record_lit.name.clone()
                } else {
                    return Err(CodeGenError::NotImplemented(format!(
                        "field access for {}",
                        field
                    )));
                };

                // Look up the field offset
                let field_offset = self.instantiated_record_field_offset(
                    &record_name,
                    object_source_ty.as_ref(),
                    field,
                )?;

                self.output
                    .push_str(&format!("    i32.const {}\n", field_offset));
                self.output.push_str("    i32.add\n");
                let field_type = object_source_ty
                    .as_ref()
                    .and_then(|source_ty| self.instantiated_record_field_type(source_ty, field))
                    .or_else(|| self.record_field_type(&record_name, field).cloned());
                self.output.push_str(&format!(
                    "    {}\n",
                    self.wasm_load_op_for_type(field_type.as_ref())
                ));
            }
            ExprKind::StringLit(s) => {
                if let Some(offset) = self.string_offsets.get(s) {
                    self.output.push_str(&format!("    i32.const {}\n", offset));
                } else {
                    return Err(CodeGenError::NotImplemented(
                        "string literal not in pool".to_string(),
                    ));
                }
            }
            ExprKind::CharLit(c) => {
                self.output
                    .push_str(&format!("    i32.const {}\n", *c as u32));
            }
            ExprKind::Pipe(pipe) => {
                self.generate_pipe_expr(pipe)?;
            }
            ExprKind::ListLit(items) => {
                self.generate_list_literal(items)?;
            }
            ExprKind::RangeLit(range) => {
                self.generate_range_literal(range)?;
            }
            ExprKind::ArrayLit(items) => {
                self.generate_array_literal(items)?;
            }
            ExprKind::Match(match_expr) => {
                self.generate_match_expr(expr.id, match_expr)?;
            }
            ExprKind::Then(then) => {
                self.generate_then_expr(then)?;
            }
            ExprKind::While(while_expr) => {
                self.generate_while_expr(while_expr)?;
            }
            ExprKind::Break => {
                // The loop's own exit (after `$while_break`) reclaims the
                // iteration, so a plain branch is enough.
                self.output.push_str("    br $while_break\n");
            }
            ExprKind::Continue => {
                self.emit_loop_iteration_end(false)?;
                self.output.push_str("    br $while_loop\n");
            }
            ExprKind::Return(value) => {
                self.generate_return_expr(value.as_deref())?;
            }
            ExprKind::With(with_expr) => {
                self.generate_with_expr(with_expr)?;
            }
            ExprKind::WithLifetime(with_lifetime) => {
                self.generate_temporal_scope(&with_lifetime.lifetime, &with_lifetime.body)?;
            }
            ExprKind::Await(_) | ExprKind::Spawn(_) => {
                return Err(CodeGenError::UnsupportedFeature(
                    "async await/spawn operations are experimental and outside the v0.0.1 codegen surface"
                        .to_string(),
                ));
            }
            ExprKind::Clone(clone) => {
                self.generate_clone_expr(expr.id, clone)?;
            }
            ExprKind::Freeze(expr) => {
                self.generate_freeze_expr(expr)?;
            }
            ExprKind::Lambda(lambda) => {
                self.generate_lambda_expr(lambda)?;
            }
            ExprKind::PrototypeClone(proto_clone) => {
                self.generate_prototype_clone_expr(proto_clone)?;
            }
        }
        Ok(())
    }

    fn alloc_node_id(&mut self, key: usize) -> usize {
        let next = self.match_local_ids.len();
        *self.match_local_ids.entry(key).or_insert(next)
    }

    fn ast_node_key(id: NodeId, kind: usize) -> usize {
        ((id.0 as usize) << 2) | (kind & 0b11)
    }

    fn expr_diverges_codegen(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Break | ExprKind::Continue | ExprKind::Return(_) => true,
            ExprKind::Block(block) => Self::block_diverges_codegen(block),
            ExprKind::Then(then) => Self::then_all_branches_diverge_codegen(then),
            ExprKind::Match(match_expr) => {
                !match_expr.arms.is_empty()
                    && match_expr
                        .arms
                        .iter()
                        .all(|arm| Self::block_diverges_codegen(&arm.body))
            }
            ExprKind::With(with) => Self::block_diverges_codegen(&with.body),
            ExprKind::WithLifetime(wl) => Self::block_diverges_codegen(&wl.body),
            _ => false,
        }
    }

    fn block_ends_without_value(block: &BlockExpr) -> bool {
        block.expr.is_none() && !matches!(block.statements.last(), Some(Stmt::Expr(_)))
    }

    fn expr_diverges_codegen_match(match_expr: &MatchExpr) -> bool {
        !match_expr.arms.is_empty()
            && match_expr
                .arms
                .iter()
                .all(|arm| Self::block_diverges_codegen(&arm.body))
    }

    fn block_diverges_codegen(block: &BlockExpr) -> bool {
        if let Some(expr) = &block.expr {
            return Self::expr_diverges_codegen(expr);
        }
        block.statements.iter().any(|stmt| match stmt {
            Stmt::Binding(bind) => Self::expr_diverges_codegen(&bind.value),
            Stmt::Assignment(assign) => Self::expr_diverges_codegen(&assign.value),
            Stmt::Expr(expr) => Self::expr_diverges_codegen(expr),
        })
    }

    fn then_all_branches_diverge_codegen(then: &ThenExpr) -> bool {
        let Some(else_block) = &then.else_block else {
            return false;
        };
        Self::block_diverges_codegen(&then.then_block)
            && then
                .else_ifs
                .iter()
                .all(|(_, block)| Self::block_diverges_codegen(block))
            && Self::block_diverges_codegen(else_block)
    }

    fn generate_return_expr(&mut self, value: Option<&Expr>) -> Result<(), CodeGenError> {
        let expected_wasm_result = self
            .current_function
            .as_ref()
            .and_then(|name| self.functions.get(name))
            .and_then(|sig| sig.result);
        let expected_source_result = self
            .current_function
            .as_ref()
            .and_then(|name| self.function_source_sigs.get(name))
            .and_then(|sig| sig.result.clone());

        if let Some(expr) = value {
            if expected_wasm_result.is_some() {
                if let Some(expected_source) = expected_source_result.as_ref() {
                    self.generate_expr_with_expected_source(expr, expected_source)?;
                } else {
                    self.generate_expr(expr)?;
                }
            } else {
                self.generate_expr(expr)?;
                if self.expr_leaves_value(expr) {
                    self.output.push_str("    drop\n");
                }
            }
        } else if let Some(wasm_ty) = expected_wasm_result {
            self.emit_zero_value(wasm_ty, "    ");
        }

        self.emit_function_exit(expected_wasm_result.is_some())?;

        if let Some(default_arena) = self.default_arena {
            self.output
                .push_str("    ;; Reset default arena before return\n");
            self.output
                .push_str("    local.get $entry_owns_arena\n    (if (then\n");
            self.output
                .push_str(&format!("    i32.const {}\n", default_arena));
            self.output.push_str("    call $arena_reset\n");
            self.output.push_str("    local.get $entry_prev_arena\n");
            self.output
                .push_str("    global.set $current_arena\n    ))\n");
        }

        self.output.push_str("    return\n");
        Ok(())
    }

    fn generate_lambda_expr(&mut self, lambda: &LambdaExpr) -> Result<(), CodeGenError> {
        let abi = self.lambda_abi_for(lambda)?;
        // Generate a unique name for this lambda
        let lambda_name = format!("lambda_{}", self.lambda_counter);
        self.lambda_counter += 1;

        // Add to function table for indirect calls
        let table_index = self.function_table.len();
        self.function_table.push(lambda_name.clone());

        // Analyze free variables (variables captured from outer scope)
        let free_vars = self.analyze_free_variables(lambda)?;
        let free_var_sources: HashMap<String, Type> = free_vars
            .iter()
            .filter_map(|(name, _)| {
                self.lookup_active_local_source_type(name)
                    .map(|source_ty| (name.clone(), source_ty))
            })
            .collect();

        if let Some(factory) = self.current_function.as_ref().filter(|factory| {
            self.component_callable_factory_functions
                .contains(factory.as_str())
        }) {
            for (capture, _) in &free_vars {
                let source_ty = free_var_sources.get(capture).ok_or_else(|| {
                    CodeGenError::UnsupportedFeature(format!(
                        "Component callable factory '{}' capture '{}' has no checked source type",
                        factory, capture
                    ))
                })?;
                if self.component_capture_contains_handle(source_ty, &mut HashSet::new()) {
                    return Err(CodeGenError::UnsupportedFeature(format!(
                        "Component callable factory '{}' capture '{}' has handle-bearing type '{}'; v0.1 callable captures are value-only",
                        factory, capture, source_ty
                    )));
                }
            }
        }

        let capture_types = free_vars
            .iter()
            .map(|(name, _)| {
                free_var_sources.get(name).cloned().ok_or_else(|| {
                    CodeGenError::UnsupportedFeature(format!(
                        "scope preservation requires a capture layout for {name}"
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.scope_closures.push((table_index, capture_types));
        let lambda_locals = self.collect_lambda_locals(lambda)?;
        let lambda_record_tmp_count =
            RECORD_TMP_MIN_COUNT.max(Self::max_record_tmp_depth_in_expr(&lambda.body));
        let lambda_list_tmp_count = 1.max(Self::max_list_tmp_depth_in_expr(&lambda.body));

        // Closure layout: [function_index, byte_size, captured_var1, ...].
        // The size header lets a callable-resource destructor invalidate the
        // full affine capture environment without exposing its layout in WIT.
        let closure_size = 8 + free_vars
            .iter()
            .map(|(_, ty)| self.wasm_type_size(*ty))
            .sum::<usize>();

        self.output
            .push_str(&format!("    i32.const {} ;; closure size\n", closure_size));
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $closure_tmp\n");

        self.output.push_str("    local.get $closure_tmp\n");
        self.output.push_str(&format!(
            "    i32.const {} ;; function table index for {}\n",
            table_index, lambda_name
        ));
        self.output.push_str("    i32.store\n");

        self.output.push_str("    local.get $closure_tmp\n");
        self.output.push_str(&format!(
            "    i32.const {} ;; closure byte size\n",
            closure_size
        ));
        self.output.push_str("    i32.store offset=4\n");

        let mut offset = 8;
        for (i, (var_name, _)) in free_vars.iter().enumerate() {
            let captured_ty = free_vars[i].1;
            self.output.push_str("    local.get $closure_tmp\n");
            self.output.push_str(&format!(
                "    i32.const {} ;; offset for captured var {}\n",
                offset, i
            ));
            self.output.push_str("    i32.add\n");
            self.emit_local_get(var_name);
            self.output.push_str(&format!(
                "    {}\n",
                self.wasm_store_op_for_wasm_type(captured_ty)
            ));
            offset += self.wasm_type_size(captured_ty);
        }

        self.output.push_str("    local.get $closure_tmp\n");

        // Generate the lambda function separately
        let mut lambda_code = String::new();
        lambda_code.push_str(&format!("  (func ${}", lambda_name));

        // Parameters
        for (param, param_ty) in lambda.params.iter().zip(abi.params.iter()) {
            lambda_code.push_str(&format!(
                " (param ${} {})",
                param.name,
                self.wasm_type_str(*param_ty)
            ));
        }

        lambda_code.push_str(" (param $closure i32)");

        lambda_code.push_str(&format!(" (result {})\n", self.wasm_type_str(abi.result)));

        lambda_code.push_str("    (local $closure_tmp i32)\n");
        lambda_code.push_str("    (local $list_tmp i32)\n");
        for depth in 1..lambda_list_tmp_count {
            lambda_code.push_str(&format!("    (local $list_tmp_{} i32)\n", depth));
        }
        lambda_code.push_str("    (local $match_tmp i32)\n");
        lambda_code.push_str("    (local $match_tmp_i64 i64)\n");
        lambda_code.push_str("    (local $match_tmp_f32 f32)\n");
        lambda_code.push_str("    (local $match_tmp_f64 f64)\n");
        lambda_code.push_str("    (local $option_value_tmp i32)\n");
        lambda_code.push_str("    (local $option_value_i64_tmp i64)\n");
        lambda_code.push_str("    (local $option_value_f32_tmp f32)\n");
        lambda_code.push_str("    (local $option_value_f64_tmp f64)\n");
        lambda_code.push_str("    (local $f64_mod_left f64)\n");
        lambda_code.push_str("    (local $f64_mod_right f64)\n");
        lambda_code.push_str("    (local $tail_len i32)\n");
        lambda_code.push_str("    (local $tail_tmp i32)\n");
        for name in [
            "iter_list",
            "iter_func",
            "iter_len",
            "iter_index",
            "iter_out",
            "iter_out_index",
            "iter_value",
            "iter_result",
            "iter_acc",
        ] {
            lambda_code.push_str(&format!("    (local ${} i32)\n", name));
        }
        for (name, ty) in [
            ("iter_value_i64", WasmType::I64),
            ("iter_acc_i64", WasmType::I64),
            ("iter_value_f64", WasmType::F64),
            ("iter_result_f64", WasmType::F64),
            ("iter_acc_f64", WasmType::F64),
        ] {
            lambda_code.push_str(&format!(
                "    (local ${} {})\n",
                name,
                self.wasm_type_str(ty)
            ));
        }
        lambda_code.push_str("    (local $clone_tmp i32)\n");
        lambda_code.push_str("    (local $base_tmp i32)\n");
        lambda_code.push_str("    (local $freeze_tmp i32)\n");
        for depth in 0..lambda_record_tmp_count {
            lambda_code.push_str(&format!("    (local $record_tmp_{} i32)\n", depth));
        }
        for (name, ty) in &lambda_locals {
            lambda_code.push_str(&format!(
                "    (local ${} {})\n",
                name,
                self.wasm_type_str(*ty)
            ));
        }

        let scope_declaration_position = lambda_code.len();

        // Generate local declarations for captured variables
        if !free_vars.is_empty() {
            for (var_name, ty) in &free_vars {
                lambda_code.push_str(&format!(
                    "    (local ${}_captured {})\n",
                    var_name,
                    self.wasm_type_str(*ty)
                ));
            }

            // Load captured variables from closure
            let mut offset = 8;
            for (var_name, ty) in &free_vars {
                lambda_code.push_str("    local.get $closure\n");
                lambda_code.push_str(&format!("    i32.const {}\n", offset));
                lambda_code.push_str("    i32.add\n");
                lambda_code.push_str(&format!("    {}\n", self.wasm_load_op_for_wasm_type(*ty)));
                lambda_code.push_str(&format!("    local.set ${}_captured\n", var_name));
                offset += self.wasm_type_size(*ty);
            }
        }

        // Generate lambda body with captured variable context
        let old_in_lambda = self.in_lambda_with_captures;
        let old_captured_vars = self.captured_vars.clone();
        let old_current_function = self.current_function.clone();
        let old_default_arena = self.default_arena;

        self.in_lambda_with_captures = !free_vars.is_empty();
        self.captured_vars = free_vars.iter().map(|(name, _)| name.clone()).collect();
        self.current_function = Some(lambda_name.clone());
        self.default_arena = None;
        self.functions.insert(
            lambda_name.clone(),
            FunctionSig {
                _params: abi.params.clone(),
                result: Some(abi.result),
            },
        );
        self.function_source_sigs.insert(
            lambda_name.clone(),
            FunctionSourceSig {
                type_params: Vec::new(),
                params: abi.source_params.clone(),
                result: Some(abi.source_result.clone()),
            },
        );
        let old_record_literal_depth = self.record_literal_depth;
        let old_record_tmp_count = self.record_tmp_count;
        let old_list_literal_depth = self.list_literal_depth;
        let old_list_tmp_count = self.list_tmp_count;
        self.record_literal_depth = 0;
        self.record_tmp_count = lambda_record_tmp_count;
        self.list_literal_depth = 0;
        self.list_tmp_count = lambda_list_tmp_count;

        // Save current output and switch to lambda code
        let saved_output = std::mem::replace(&mut self.output, lambda_code);

        let old_scope_counter = std::mem::take(&mut self.scope_local_counter);
        let old_scope_declarations = std::mem::take(&mut self.scope_local_declarations);
        let old_scope_base = self.scope_frame_base;
        // Set up local scope for lambda
        self.push_scope();
        self.scope_frame_base = self.locals.len() - 1;
        for (i, (param, param_ty)) in lambda.params.iter().zip(abi.params.iter()).enumerate() {
            self.add_local(&param.name, i as u32);
            self.set_local_type(&param.name, *param_ty);
            if let Some(source_ty) = abi.source_params.get(i) {
                self.set_local_source_type(&param.name, source_ty.clone());
            }
            self.set_local_alias(&param.name, param.name.clone());
            self.activate_local_binding(&param.name);
        }
        self.add_local("closure", lambda.params.len() as u32);
        self.set_local_type("closure", WasmType::I32);
        for (name, ty) in &free_vars {
            self.set_local_type(name, *ty);
            if let Some(source_ty) = free_var_sources.get(name) {
                self.set_local_source_type(name, source_ty.clone());
            }
            self.set_local_alias(name, format!("{}_captured", name));
            self.activate_local_binding(name);
        }

        for (next_idx, (name, ty)) in (lambda.params.len() as u32 + 1..).zip(lambda_locals.iter()) {
            self.add_local(name, next_idx);
            self.set_local_type(name, *ty);
        }

        // Generate lambda body. Closure ABIs currently materialize source Unit
        // as an i32 zero so every indirect callable has a concrete result slot.
        // Direct Unit-producing operations such as `print` leave no Wasm value,
        // so complete the closure ABI explicitly in that case.
        let outer_exit_scopes = std::mem::take(&mut self.exit_scopes);
        let lifetime = self.begin_scope_lifetime_if(self.expr_may_allocate(&lambda.body));
        self.exit_scopes.push(scope_lifetime::ExitScope {
            kind: scope_lifetime::ExitKind::Function,
            checkpoint: lifetime.clone(),
            result: Some(abi.source_result.clone()),
            body: None,
            live_end: None,
        });
        let mut body_result =
            self.generate_expr_with_expected_source(&lambda.body, &abi.source_result);
        self.exit_scopes = outer_exit_scopes;
        if body_result.is_ok()
            && Self::is_unit_source_type(&abi.source_result)
            && !self.expr_leaves_value(&lambda.body)
            && !Self::expr_diverges_codegen(&lambda.body)
        {
            self.output.push_str("    i32.const 0\n");
        }

        if body_result.is_ok() {
            body_result = self.end_scope_lifetime(&lifetime, Some(&abi.source_result));
        }
        self.pop_scope();
        self.output
            .insert_str(scope_declaration_position, &self.scope_local_declarations);
        self.scope_local_counter = old_scope_counter;
        self.scope_local_declarations = old_scope_declarations;
        self.scope_frame_base = old_scope_base;

        // Restore output and save lambda code
        lambda_code = std::mem::replace(&mut self.output, saved_output);

        self.in_lambda_with_captures = old_in_lambda;
        self.captured_vars = old_captured_vars;
        self.current_function = old_current_function;
        self.default_arena = old_default_arena;
        self.record_literal_depth = old_record_literal_depth;
        self.record_tmp_count = old_record_tmp_count;
        self.list_literal_depth = old_list_literal_depth;
        self.list_tmp_count = old_list_tmp_count;

        body_result?;

        lambda_code.push_str("  )\n");

        // Add lambda function to the list
        self.lambda_functions.push(lambda_code);

        Ok(())
    }

    fn component_capture_contains_handle(
        &self,
        ty: &Type,
        seen_records: &mut HashSet<String>,
    ) -> bool {
        match ty {
            Type::Function(_, _) | Type::Temporal(_, _) => true,
            Type::Named(name) => {
                if self.component_resource_source_records.contains(name) {
                    return true;
                }
                if !seen_records.insert(name.clone()) {
                    return false;
                }
                self.records.get(name).is_some_and(|fields| {
                    fields.iter().any(|(_, field_ty)| {
                        self.component_capture_contains_handle(field_ty, seen_records)
                    })
                })
            }
            Type::Generic(name, arguments) => {
                self.component_resource_source_records.contains(name)
                    || arguments.iter().any(|argument| {
                        self.component_capture_contains_handle(argument, seen_records)
                    })
            }
        }
    }

    fn collect_lambda_locals(
        &mut self,
        lambda: &LambdaExpr,
    ) -> Result<Vec<(String, WasmType)>, CodeGenError> {
        let abi = self.lambda_abi_for(lambda)?;
        self.push_scope();
        for (idx, (param, param_ty)) in lambda.params.iter().zip(abi.params.iter()).enumerate() {
            self.add_local(&param.name, idx as u32);
            self.set_local_type(&param.name, *param_ty);
            if let Some(source_ty) = abi.source_params.get(idx) {
                self.set_local_source_type(&param.name, source_ty.clone());
            }
            self.set_local_alias(&param.name, param.name.clone());
            self.activate_local_binding(&param.name);
        }

        let mut locals = Vec::new();
        self.collect_locals_from_expr(&lambda.body, &mut locals)?;
        self.pop_scope();

        let params: HashSet<&str> = lambda
            .params
            .iter()
            .map(|param| param.name.as_str())
            .collect();
        let locals = locals
            .into_iter()
            .filter(|(name, _)| !params.contains(name.as_str()))
            .collect();

        Self::dedupe_locals(locals)
    }

    fn lambda_abi_for(&self, lambda: &LambdaExpr) -> Result<LambdaAbiContext, CodeGenError> {
        if let Some(context) = self.lambda_abi_stack.last() {
            if context.params.len() == lambda.params.len() {
                return Ok(context.clone());
            }
        }

        let source_params = lambda
            .params
            .iter()
            .map(|param| {
                param.type_annotation.clone().ok_or_else(|| {
                    CodeGenError::UnsupportedFeature(format!(
                        "lambda parameter '{}' requires an expected function type or an explicit annotation for code generation",
                        param.name
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let params = source_params
            .iter()
            .map(|param| self.convert_type(param))
            .collect::<Result<Vec<_>, _>>()?;
        let source_bindings = lambda
            .params
            .iter()
            .zip(source_params.iter())
            .map(|(param, source_ty)| (param.name.clone(), source_ty.clone()))
            .collect::<HashMap<_, _>>();
        let result_source =
            self.infer_expr_source_type_with_bindings(&lambda.body, &source_bindings).ok_or_else(
                || {
                    CodeGenError::UnsupportedFeature(
                        "lambda without an expected function result requires an inferable return type for code generation"
                            .to_string(),
                    )
                },
            )?;
        let result = self.convert_type(&result_source)?;

        Ok(LambdaAbiContext {
            params,
            result,
            source_params,
            source_result: result_source,
        })
    }

    fn analyze_free_variables(
        &self,
        lambda: &LambdaExpr,
    ) -> Result<Vec<(String, WasmType)>, CodeGenError> {
        let mut bound: HashSet<String> = lambda
            .params
            .iter()
            .map(|param| param.name.clone())
            .collect();
        let mut seen = HashSet::new();
        let mut free_vars = Vec::new();
        self.collect_free_variables_for_codegen(
            &lambda.body,
            &mut bound,
            &mut seen,
            &mut free_vars,
        )?;
        Ok(free_vars)
    }

    fn collect_free_variables_for_codegen(
        &self,
        expr: &Expr,
        bound: &mut HashSet<String>,
        seen: &mut HashSet<String>,
        free_vars: &mut Vec<(String, WasmType)>,
    ) -> Result<(), CodeGenError> {
        match &expr.kind {
            ExprKind::Ident(name) => self.capture_if_free(name, bound, seen, free_vars)?,
            ExprKind::Binary(binary) => {
                self.collect_free_variables_for_codegen(&binary.left, bound, seen, free_vars)?;
                self.collect_free_variables_for_codegen(&binary.right, bound, seen, free_vars)?;
            }
            ExprKind::Unary(unary) => {
                self.collect_free_variables_for_codegen(&unary.expr, bound, seen, free_vars)?;
            }
            ExprKind::Cast(cast) => {
                self.collect_free_variables_for_codegen(&cast.expr, bound, seen, free_vars)?;
            }
            ExprKind::Call(call) => {
                self.collect_free_variables_for_codegen(&call.function, bound, seen, free_vars)?;
                for arg in &call.args {
                    self.collect_free_variables_for_codegen(arg, bound, seen, free_vars)?;
                }
            }
            ExprKind::Pipe(pipe) => {
                self.collect_free_variables_for_codegen(&pipe.expr, bound, seen, free_vars)?;
                match &pipe.target {
                    PipeTarget::Ident(name) => {
                        self.capture_if_free(name, bound, seen, free_vars)?;
                    }
                    PipeTarget::Expr(target) => {
                        self.collect_free_variables_for_codegen(target, bound, seen, free_vars)?;
                    }
                }
            }
            ExprKind::FieldAccess(object, _) => {
                self.collect_free_variables_for_codegen(object, bound, seen, free_vars)?;
            }
            ExprKind::RecordLit(record) => {
                for field in &record.fields {
                    match field {
                        FieldInit::Field { value, .. } => {
                            self.collect_free_variables_for_codegen(value, bound, seen, free_vars)?;
                        }
                        FieldInit::Spread(value) => {
                            self.collect_free_variables_for_codegen(value, bound, seen, free_vars)?;
                        }
                    }
                }
            }
            ExprKind::Clone(clone) => {
                self.collect_free_variables_for_codegen(&clone.base, bound, seen, free_vars)?;
                for field in &clone.updates.fields {
                    match field {
                        FieldInit::Field { value, .. } => {
                            self.collect_free_variables_for_codegen(value, bound, seen, free_vars)?;
                        }
                        FieldInit::Spread(value) => {
                            self.collect_free_variables_for_codegen(value, bound, seen, free_vars)?;
                        }
                    }
                }
            }
            ExprKind::Freeze(value) | ExprKind::Await(value) | ExprKind::Spawn(value) => {
                self.collect_free_variables_for_codegen(value, bound, seen, free_vars)?;
            }
            ExprKind::PrototypeClone(proto) => {
                for field in &proto.updates.fields {
                    match field {
                        FieldInit::Field { value, .. } => {
                            self.collect_free_variables_for_codegen(value, bound, seen, free_vars)?;
                        }
                        FieldInit::Spread(value) => {
                            self.collect_free_variables_for_codegen(value, bound, seen, free_vars)?;
                        }
                    }
                }
            }
            ExprKind::Then(then) => {
                self.collect_free_variables_for_codegen(&then.condition, bound, seen, free_vars)?;
                self.collect_free_variables_in_block_for_codegen(
                    &then.then_block,
                    bound,
                    seen,
                    free_vars,
                )?;
                for (condition, block) in &then.else_ifs {
                    self.collect_free_variables_for_codegen(condition, bound, seen, free_vars)?;
                    self.collect_free_variables_in_block_for_codegen(
                        block, bound, seen, free_vars,
                    )?;
                }
                if let Some(block) = &then.else_block {
                    self.collect_free_variables_in_block_for_codegen(
                        block, bound, seen, free_vars,
                    )?;
                }
            }
            ExprKind::While(while_expr) => {
                self.collect_free_variables_for_codegen(
                    &while_expr.condition,
                    bound,
                    seen,
                    free_vars,
                )?;
                self.collect_free_variables_in_block_for_codegen(
                    &while_expr.body,
                    bound,
                    seen,
                    free_vars,
                )?;
            }
            ExprKind::Match(match_expr) => {
                self.collect_free_variables_for_codegen(&match_expr.expr, bound, seen, free_vars)?;
                for arm in &match_expr.arms {
                    let mut arm_bound = bound.clone();
                    self.collect_pattern_bindings_for_codegen(&arm.pattern, &mut arm_bound);
                    self.collect_free_variables_in_block_for_codegen(
                        &arm.body,
                        &mut arm_bound,
                        seen,
                        free_vars,
                    )?;
                }
            }
            ExprKind::With(with_expr) => {
                let mut body_bound = bound.clone();
                for binding in &with_expr.bindings {
                    match binding {
                        FieldInit::Field { name, value } => {
                            self.collect_free_variables_for_codegen(value, bound, seen, free_vars)?;
                            body_bound.insert(name.clone());
                        }
                        FieldInit::Spread(value) => {
                            self.collect_free_variables_for_codegen(value, bound, seen, free_vars)?;
                        }
                    }
                }
                self.collect_free_variables_in_block_for_codegen(
                    &with_expr.body,
                    &mut body_bound,
                    seen,
                    free_vars,
                )?;
            }
            ExprKind::WithLifetime(with_lifetime) => {
                self.collect_free_variables_in_block_for_codegen(
                    &with_lifetime.body,
                    bound,
                    seen,
                    free_vars,
                )?;
            }
            ExprKind::Block(block) => {
                self.collect_free_variables_in_block_for_codegen(block, bound, seen, free_vars)?;
            }
            ExprKind::ListLit(items) | ExprKind::ArrayLit(items) => {
                for item in items {
                    self.collect_free_variables_for_codegen(item, bound, seen, free_vars)?;
                }
            }
            ExprKind::RangeLit(range) => {
                self.collect_free_variables_for_codegen(&range.start, bound, seen, free_vars)?;
                self.collect_free_variables_for_codegen(&range.end, bound, seen, free_vars)?;
            }
            ExprKind::Lambda(lambda) => {
                let mut lambda_bound = bound.clone();
                for param in &lambda.params {
                    lambda_bound.insert(param.name.clone());
                }
                self.collect_free_variables_for_codegen(
                    &lambda.body,
                    &mut lambda_bound,
                    seen,
                    free_vars,
                )?;
            }
            ExprKind::Return(Some(inner)) => {
                self.collect_free_variables_for_codegen(inner, bound, seen, free_vars)?;
            }
            ExprKind::IntLit(_)
            | ExprKind::FloatLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::BoolLit(_)
            | ExprKind::Unit
            | ExprKind::Break
            | ExprKind::Continue
            | ExprKind::Return(None)
            | ExprKind::VariantRef(_) => {}
        }

        Ok(())
    }

    fn generate_record_spread_copy(
        &mut self,
        record_name: &str,
        source: &Expr,
        target_local: &str,
    ) -> Result<(), CodeGenError> {
        let fields = self.records.get(record_name).cloned().ok_or_else(|| {
            CodeGenError::NotImplemented(format!("spread for unknown record {}", record_name))
        })?;
        let offsets = self
            .record_field_offsets
            .get(record_name)
            .cloned()
            .ok_or_else(|| {
                CodeGenError::NotImplemented(format!("spread offsets for record {}", record_name))
            })?;

        self.generate_expr(source)?;
        self.output.push_str("    local.set $base_tmp\n");

        for (field_name, field_type) in fields {
            let offset = offsets.get(&field_name).copied().ok_or_else(|| {
                CodeGenError::NotImplemented(format!(
                    "spread field {} in record {}",
                    field_name, record_name
                ))
            })?;
            self.output
                .push_str(&format!("    local.get ${}\n", target_local));
            self.output.push_str(&format!("    i32.const {}\n", offset));
            self.output.push_str("    i32.add\n");
            self.output.push_str("    local.get $base_tmp\n");
            self.output.push_str(&format!("    i32.const {}\n", offset));
            self.output.push_str("    i32.add\n");
            self.output.push_str(&format!(
                "    {}\n",
                self.wasm_load_op_for_type(Some(&field_type))
            ));
            self.output.push_str(&format!(
                "    {}\n",
                self.wasm_store_op_for_type(Some(&field_type))
            ));
        }

        Ok(())
    }

    fn collect_free_variables_in_block_for_codegen(
        &self,
        block: &BlockExpr,
        bound: &mut HashSet<String>,
        seen: &mut HashSet<String>,
        free_vars: &mut Vec<(String, WasmType)>,
    ) -> Result<(), CodeGenError> {
        let mut block_bound = bound.clone();

        for stmt in &block.statements {
            match stmt {
                Stmt::Binding(binding) => {
                    self.collect_free_variables_for_codegen(
                        &binding.value,
                        &mut block_bound,
                        seen,
                        free_vars,
                    )?;
                    self.collect_pattern_bindings_for_codegen(&binding.pattern, &mut block_bound);
                }
                Stmt::Assignment(assign) => {
                    self.collect_free_variables_for_codegen(
                        &assign.value,
                        &mut block_bound,
                        seen,
                        free_vars,
                    )?;
                }
                Stmt::Expr(expr) => {
                    self.collect_free_variables_for_codegen(
                        expr,
                        &mut block_bound,
                        seen,
                        free_vars,
                    )?;
                }
            }
        }

        if let Some(expr) = &block.expr {
            self.collect_free_variables_for_codegen(expr, &mut block_bound, seen, free_vars)?;
        }

        Ok(())
    }

    fn collect_pattern_bindings_for_codegen(&self, pattern: &Pattern, bound: &mut HashSet<String>) {
        match pattern {
            Pattern::Ident(name) => {
                bound.insert(name.clone());
            }
            Pattern::Record(_, fields) => {
                for (_, pattern) in fields {
                    self.collect_pattern_bindings_for_codegen(pattern, bound);
                }
            }
            Pattern::RecordDestruct { fields, rest, .. } => {
                for (_, pattern) in fields {
                    self.collect_pattern_bindings_for_codegen(pattern, bound);
                }
                if let Some(rest) = rest {
                    if rest != "_" {
                        bound.insert(rest.clone());
                    }
                }
            }
            Pattern::Some(inner)
            | Pattern::Ok(inner)
            | Pattern::Err(inner)
            | Pattern::ListCons(inner, _) => {
                self.collect_pattern_bindings_for_codegen(inner, bound);
                if let Pattern::ListCons(_, tail) = pattern {
                    self.collect_pattern_bindings_for_codegen(tail, bound);
                }
            }
            Pattern::EnumVariant {
                payload: Some(inner),
                ..
            } => {
                self.collect_pattern_bindings_for_codegen(inner, bound);
            }
            Pattern::ListExact(patterns) => {
                for pattern in patterns {
                    self.collect_pattern_bindings_for_codegen(pattern, bound);
                }
            }
            Pattern::Wildcard
            | Pattern::Literal(_)
            | Pattern::None
            | Pattern::EnumVariant { payload: None, .. }
            | Pattern::EmptyList => {}
        }
    }

    fn capture_if_free(
        &self,
        name: &str,
        bound: &HashSet<String>,
        seen: &mut HashSet<String>,
        free_vars: &mut Vec<(String, WasmType)>,
    ) -> Result<(), CodeGenError> {
        if bound.contains(name) {
            return Ok(());
        }

        // Generic aliases are compile-time substitutions and therefore have no
        // runtime closure slot to capture.
        if self.lookup_generic_function_alias(name).is_some() {
            return Ok(());
        }

        // Deferred callable aliases are also compile-time substitutions, but
        // their stored expression can itself close over active runtime values.
        // Expand that expression transitively so those values become captures.
        if let Some(callable) = self.lookup_deferred_lambda_alias(name) {
            let expansion_marker = format!("@deferred-alias:{}", name);
            if !seen.insert(expansion_marker) {
                return Ok(());
            }
            let mut alias_bound = bound.clone();
            return self.collect_free_variables_for_codegen(
                &callable,
                &mut alias_bound,
                seen,
                free_vars,
            );
        }

        let Some(ty) = self.lookup_active_local_abi_type(name)? else {
            return Ok(());
        };
        if seen.insert(name.into()) {
            free_vars.push((name.to_string(), ty));
        }

        Ok(())
    }

    fn emit_local_get(&mut self, name: &str) {
        if let Some(local_name) = self.lookup_local_alias(name) {
            self.output
                .push_str(&format!("    local.get ${}\n", local_name));
        } else if self.in_lambda_with_captures && self.captured_vars.iter().any(|var| var == name) {
            self.output
                .push_str(&format!("    local.get ${}_captured\n", name));
        } else {
            self.output.push_str(&format!("    local.get ${}\n", name));
        }
    }

    fn is_payload_free_enum_binary(&self, binary: &BinaryExpr) -> bool {
        let enum_name = match self
            .infer_expr_source_type(&binary.left)
            .or_else(|| self.infer_expr_source_type(&binary.right))
        {
            Some(Type::Named(name)) => name,
            _ => return false,
        };
        self.enums
            .get(&enum_name)
            .is_some_and(|variants| variants.iter().all(|v| v.payload.is_none()))
    }

    fn is_char_binary(&self, binary: &BinaryExpr) -> bool {
        matches!(
            self.infer_expr_source_type(&binary.left)
                .or_else(|| self.infer_expr_source_type(&binary.right)),
            Some(Type::Named(ref name)) if name == "Char"
        )
    }

    fn generate_binary_expr(&mut self, binary: &BinaryExpr) -> Result<(), CodeGenError> {
        if binary.op == BinaryOp::Add && self.is_string_concat(binary) {
            self.generate_expr(&binary.left)?;
            self.generate_expr(&binary.right)?;
            self.output.push_str("    call $string_concat\n");
            return Ok(());
        }

        if matches!(binary.op, BinaryOp::Eq | BinaryOp::Ne) && self.is_string_binary(binary) {
            self.generate_expr(&binary.left)?;
            self.generate_expr(&binary.right)?;
            self.output.push_str("    call $string_eq\n");
            if binary.op == BinaryOp::Ne {
                self.output.push_str("    i32.eqz\n");
            }
            return Ok(());
        }

        if matches!(binary.op, BinaryOp::Eq | BinaryOp::Ne)
            && self.is_payload_free_enum_binary(binary)
        {
            self.generate_expr(&binary.left)?;
            self.output.push_str("    i32.load\n");
            self.generate_expr(&binary.right)?;
            self.output.push_str("    i32.load\n");
            self.output.push_str(if binary.op == BinaryOp::Eq {
                "    i32.eq\n"
            } else {
                "    i32.ne\n"
            });
            return Ok(());
        }

        // Logical operators short-circuit: the right operand is evaluated
        // only when the left operand does not already decide the result.
        // Branch targets are named labels, so wrapping the right operand in
        // an `if` does not shift any `br $while_break` / `br $while_loop`.
        if matches!(binary.op, BinaryOp::And | BinaryOp::Or) {
            // Keep the existing operand-type validation.
            self.infer_binary_operand_type(binary)?;
            self.generate_expr(&binary.left)?;
            self.output.push_str("    (if (result i32)\n");
            if binary.op == BinaryOp::And {
                self.output.push_str("      (then\n");
                self.generate_expr(&binary.right)?;
                self.output.push_str("      )\n");
                self.output.push_str("      (else\n");
                self.output
                    .push_str("        i32.const 0 ;; && short-circuit\n");
                self.output.push_str("      )\n");
            } else {
                self.output.push_str("      (then\n");
                self.output
                    .push_str("        i32.const 1 ;; || short-circuit\n");
                self.output.push_str("      )\n");
                self.output.push_str("      (else\n");
                self.generate_expr(&binary.right)?;
                self.output.push_str("      )\n");
            }
            self.output.push_str("    )\n");
            return Ok(());
        }

        let operand_type = self.infer_binary_operand_type(binary)?;

        if operand_type == WasmType::F64 && binary.op == BinaryOp::Mod {
            self.generate_f64_mod_expr(binary)?;
            return Ok(());
        }

        // Generate operands with the selected numeric ABI so integer literals
        // in Int64 expressions are emitted as i64 values.
        self.generate_expr_with_wasm_type(&binary.left, operand_type)?;
        self.generate_expr_with_wasm_type(&binary.right, operand_type)?;

        if operand_type == WasmType::I32
            && matches!(
                binary.op,
                BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
            )
            && self.is_char_binary(binary)
        {
            let op = match binary.op {
                BinaryOp::Lt => "i32.lt_u",
                BinaryOp::Le => "i32.le_u",
                BinaryOp::Gt => "i32.gt_u",
                BinaryOp::Ge => "i32.ge_u",
                _ => unreachable!(),
            };
            self.output.push_str(&format!("    {}\n", op));
            return Ok(());
        }

        // Generate operation
        let op = match (operand_type, &binary.op) {
            (WasmType::F64, BinaryOp::Add) => "f64.add",
            (WasmType::F64, BinaryOp::Sub) => "f64.sub",
            (WasmType::F64, BinaryOp::Mul) => "f64.mul",
            (WasmType::F64, BinaryOp::Div) => "f64.div",
            (WasmType::F64, BinaryOp::Mod) => unreachable!("handled before generic binary op"),
            (WasmType::F64, BinaryOp::Eq) => "f64.eq",
            (WasmType::F64, BinaryOp::Ne) => "f64.ne",
            (WasmType::F64, BinaryOp::Lt) => "f64.lt",
            (WasmType::F64, BinaryOp::Gt) => "f64.gt",
            (WasmType::F64, BinaryOp::Le) => "f64.le",
            (WasmType::F64, BinaryOp::Ge) => "f64.ge",
            (WasmType::I64, BinaryOp::Add) => "i64.add",
            (WasmType::I64, BinaryOp::Sub) => "i64.sub",
            (WasmType::I64, BinaryOp::Mul) => "i64.mul",
            (WasmType::I64, BinaryOp::Div) => "i64.div_s",
            (WasmType::I64, BinaryOp::Mod) => "i64.rem_s",
            (WasmType::I64, BinaryOp::Eq) => "i64.eq",
            (WasmType::I64, BinaryOp::Ne) => "i64.ne",
            (WasmType::I64, BinaryOp::Lt) => "i64.lt_s",
            (WasmType::I64, BinaryOp::Gt) => "i64.gt_s",
            (WasmType::I64, BinaryOp::Le) => "i64.le_s",
            (WasmType::I64, BinaryOp::Ge) => "i64.ge_s",
            (_, BinaryOp::Add) => "i32.add",
            (_, BinaryOp::Sub) => "i32.sub",
            (_, BinaryOp::Mul) => "i32.mul",
            (_, BinaryOp::Div) => "i32.div_s",
            (_, BinaryOp::Mod) => "i32.rem_s",
            (_, BinaryOp::Eq) => "i32.eq",
            (_, BinaryOp::Ne) => "i32.ne",
            (_, BinaryOp::Lt) => "i32.lt_s",
            (_, BinaryOp::Gt) => "i32.gt_s",
            (_, BinaryOp::Le) => "i32.le_s",
            (_, BinaryOp::Ge) => "i32.ge_s",
            (_, BinaryOp::And | BinaryOp::Or) => {
                unreachable!("logical operators are handled before generic binary op")
            }
        };

        self.output.push_str(&format!("    {}\n", op));

        Ok(())
    }

    fn generate_binary_expr_with_operand_type(
        &mut self,
        binary: &BinaryExpr,
        operand_type: WasmType,
    ) -> Result<(), CodeGenError> {
        if operand_type == WasmType::F64 && binary.op == BinaryOp::Mod {
            self.generate_f64_mod_expr(binary)?;
            return Ok(());
        }

        self.generate_expr_with_wasm_type(&binary.left, operand_type)?;
        self.generate_expr_with_wasm_type(&binary.right, operand_type)?;

        let op = match (operand_type, &binary.op) {
            (WasmType::F64, BinaryOp::Add) => "f64.add",
            (WasmType::F64, BinaryOp::Sub) => "f64.sub",
            (WasmType::F64, BinaryOp::Mul) => "f64.mul",
            (WasmType::F64, BinaryOp::Div) => "f64.div",
            (WasmType::F64, BinaryOp::Mod) => unreachable!("handled before generic binary op"),
            (WasmType::I64, BinaryOp::Add) => "i64.add",
            (WasmType::I64, BinaryOp::Sub) => "i64.sub",
            (WasmType::I64, BinaryOp::Mul) => "i64.mul",
            (WasmType::I64, BinaryOp::Div) => "i64.div_s",
            (WasmType::I64, BinaryOp::Mod) => "i64.rem_s",
            (_, BinaryOp::Add) => "i32.add",
            (_, BinaryOp::Sub) => "i32.sub",
            (_, BinaryOp::Mul) => "i32.mul",
            (_, BinaryOp::Div) => "i32.div_s",
            (_, BinaryOp::Mod) => "i32.rem_s",
            (_, op) => {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "expected-value codegen for binary operator '{}'",
                    op
                )))
            }
        };

        self.output.push_str(&format!("    {}\n", op));
        Ok(())
    }

    fn generate_expr_with_wasm_type(
        &mut self,
        expr: &Expr,
        expected_type: WasmType,
    ) -> Result<(), CodeGenError> {
        match (expected_type, &expr.kind) {
            (WasmType::I64, ExprKind::IntLit(value)) => {
                self.output.push_str(&format!("    i64.const {}\n", value));
                Ok(())
            }
            (WasmType::I32, ExprKind::IntLit(value)) => {
                self.output.push_str(&format!("    i32.const {}\n", value));
                Ok(())
            }
            (WasmType::I64, ExprKind::Unary(unary)) if unary.op == UnaryOp::Neg => {
                self.generate_expr_with_wasm_type(&unary.expr, WasmType::I64)?;
                self.output.push_str("    i64.const -1\n");
                self.output.push_str("    i64.mul\n");
                Ok(())
            }
            (WasmType::I32, ExprKind::Unary(unary)) if unary.op == UnaryOp::Neg => {
                self.generate_expr_with_wasm_type(&unary.expr, WasmType::I32)?;
                self.output.push_str("    i32.const -1\n");
                self.output.push_str("    i32.mul\n");
                Ok(())
            }
            (WasmType::I64, ExprKind::Binary(binary)) if Self::is_arithmetic_op(&binary.op) => {
                self.generate_binary_expr_with_operand_type(binary, WasmType::I64)
            }
            (WasmType::F64, ExprKind::Binary(binary)) if Self::is_arithmetic_op(&binary.op) => {
                self.generate_binary_expr_with_operand_type(binary, WasmType::F64)
            }
            (WasmType::I32, ExprKind::Binary(binary)) if Self::is_arithmetic_op(&binary.op) => {
                self.generate_binary_expr_with_operand_type(binary, WasmType::I32)
            }
            _ => self.generate_expr(expr),
        }
    }

    fn is_arithmetic_op(op: &BinaryOp) -> bool {
        matches!(
            op,
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod
        )
    }

    fn generate_f64_mod_expr(&mut self, binary: &BinaryExpr) -> Result<(), CodeGenError> {
        self.generate_expr(&binary.left)?;
        self.output.push_str("    local.set $f64_mod_left\n");

        self.generate_expr(&binary.right)?;
        self.output.push_str("    local.set $f64_mod_right\n");

        self.output.push_str("    local.get $f64_mod_left\n");
        self.output.push_str("    local.get $f64_mod_left\n");
        self.output.push_str("    local.get $f64_mod_right\n");
        self.output.push_str("    f64.div\n");
        self.output.push_str("    f64.trunc\n");
        self.output.push_str("    local.get $f64_mod_right\n");
        self.output.push_str("    f64.mul\n");
        self.output.push_str("    f64.sub\n");

        Ok(())
    }

    fn generate_unary_expr(&mut self, unary: &UnaryExpr) -> Result<(), CodeGenError> {
        let operand_type = self.infer_expr_type(&unary.expr)?;
        self.generate_expr(&unary.expr)?;

        match (&unary.op, operand_type) {
            (UnaryOp::Neg, WasmType::F64) => {
                self.output.push_str("    f64.neg\n");
            }
            (UnaryOp::Neg, WasmType::I64) => {
                self.output.push_str("    i64.const -1\n");
                self.output.push_str("    i64.mul\n");
            }
            (UnaryOp::Neg, _) => {
                self.output.push_str("    i32.const -1\n");
                self.output.push_str("    i32.mul\n");
            }
            (UnaryOp::Not, _) => {
                self.output.push_str("    i32.eqz\n");
            }
        }

        Ok(())
    }

    fn generate_cast_expr(&mut self, cast: &CastExpr) -> Result<(), CodeGenError> {
        let source_ty = self.infer_expr_type(&cast.expr)?;
        let target_ty = self.convert_type(&cast.target)?;

        self.generate_expr_with_wasm_type(&cast.expr, source_ty)?;

        match (source_ty, target_ty) {
            (source_ty, target_ty) if source_ty == target_ty => {}
            (WasmType::I32, WasmType::I64) => self.output.push_str("    i64.extend_i32_s\n"),
            (WasmType::I32, WasmType::F64) => self.output.push_str("    f64.convert_i32_s\n"),
            (WasmType::I64, WasmType::I32) => self.output.push_str("    i32.wrap_i64\n"),
            (WasmType::I64, WasmType::F64) => self.output.push_str("    f64.convert_i64_s\n"),
            (WasmType::F64, WasmType::I32) => self.output.push_str("    i32.trunc_f64_s\n"),
            (WasmType::F64, WasmType::I64) => self.output.push_str("    i64.trunc_f64_s\n"),
            _ => {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "cast from {} to {}",
                    self.wasm_type_str(source_ty),
                    self.wasm_type_str(target_ty)
                )));
            }
        }

        Ok(())
    }

    fn infer_binary_operand_type(&self, binary: &BinaryExpr) -> Result<WasmType, CodeGenError> {
        let left = self.infer_expr_type(&binary.left)?;
        let right = self.infer_expr_type(&binary.right)?;

        if matches!(left, WasmType::F64) || matches!(right, WasmType::F64) {
            Ok(WasmType::F64)
        } else if matches!(left, WasmType::I64) || matches!(right, WasmType::I64) {
            Ok(WasmType::I64)
        } else {
            Ok(WasmType::I32)
        }
    }

    fn generate_variant_constructor(
        &mut self,
        label: &str,
        tag: i32,
        inner: &Expr,
    ) -> Result<(), CodeGenError> {
        let payload_ty = self.infer_expr_type(inner)?;
        self.generate_expr(inner)?;
        self.generate_variant_from_stack(label, tag, payload_ty)
    }

    fn generate_variant_from_stack(
        &mut self,
        label: &str,
        tag: i32,
        payload_ty: WasmType,
    ) -> Result<(), CodeGenError> {
        let payload_tmp = self.payload_temp_local(payload_ty);
        self.output
            .push_str(&format!("    local.set ${}\n", payload_tmp));

        let allocation_size = 4 + self.wasm_type_size(payload_ty);
        self.output.push_str(&format!("    ;; {} literal\n", label));
        self.output
            .push_str(&format!("    i32.const {}\n", allocation_size));
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $match_tmp\n");

        self.output.push_str("    local.get $match_tmp\n");
        self.output
            .push_str(&format!("    i32.const {} ;; {} tag\n", tag, label));
        self.output.push_str("    i32.store\n");

        self.output.push_str("    local.get $match_tmp\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output
            .push_str(&format!("    local.get ${}\n", payload_tmp));
        self.output.push_str(&format!(
            "    {}\n",
            self.wasm_store_op_for_wasm_type(payload_ty)
        ));

        self.output.push_str("    local.get $match_tmp\n");
        Ok(())
    }

    fn generate_nullary_variant(&mut self, label: &str, tag: i32) -> Result<(), CodeGenError> {
        self.output.push_str(&format!("    ;; {} literal\n", label));
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $match_tmp\n");
        self.output.push_str("    local.get $match_tmp\n");
        self.output
            .push_str(&format!("    i32.const {} ;; {} tag\n", tag, label));
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $match_tmp\n");
        Ok(())
    }

    fn generate_enum_variant_constructor(
        &mut self,
        path: &VariantPath,
        argument: Option<&Expr>,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        if let Some(variant) = path.builtin() {
            return self.generate_builtin_variant_constructor(
                path,
                variant,
                argument,
                expected_source,
            );
        }

        if let Some(expected_source) = expected_source {
            let expected_enum =
                matches!(expected_source, Type::Named(name) if name == &path.enum_name);
            if !expected_enum {
                return Err(CodeGenError::UnsupportedType(format!(
                    "enum constructor '{}::{}' cannot produce expected type {}",
                    path.enum_name, path.variant_name, expected_source
                )));
            }
        }

        let (tag, payload_source) = self.enum_variant_definition(path)?;
        let label = format!("{}::{}", path.enum_name, path.variant_name);

        match (payload_source, argument) {
            (None, None) => self.generate_nullary_variant(&label, tag),
            (None, Some(_)) => Err(CodeGenError::UnsupportedFeature(format!(
                "enum constructor '{}' takes unit and no payload",
                label
            ))),
            (Some(_), None) => Err(CodeGenError::UnsupportedFeature(format!(
                "enum constructor '{}' requires one payload",
                label
            ))),
            (Some(payload_source), Some(argument)) => {
                let payload_ty = self.convert_type(&payload_source)?;
                self.generate_expr_with_expected_source(argument, &payload_source)?;
                self.generate_variant_from_stack(&label, tag, payload_ty)
            }
        }
    }

    fn generate_builtin_variant_constructor(
        &mut self,
        path: &VariantPath,
        variant: BuiltinVariant,
        argument: Option<&Expr>,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        let label = format!("{}::{}", path.enum_name, path.variant_name);
        let runtime_label = path.variant_name.as_str();
        let (tag, expected_name, payload_index) = match variant {
            BuiltinVariant::OptionSome => (1, "Option", Some(0)),
            BuiltinVariant::OptionNone => (0, "Option", None),
            BuiltinVariant::ResultOk => (1, "Result", Some(0)),
            BuiltinVariant::ResultErr => (0, "Result", Some(1)),
        };

        let expected_args = match expected_source {
            Some(Type::Generic(name, args)) if name == expected_name => Some(args),
            // Type checking has already validated the constructor's logical
            // result type. Some generic-call codegen paths carry a lowered
            // payload expectation here instead (for example `Int32` for an
            // `Option<Int32>` value), so only matching container context is
            // useful for payload generation.
            Some(_) | None => None,
        };

        match (payload_index, argument) {
            (None, None) => self.generate_nullary_variant(runtime_label, tag),
            (None, Some(_)) => Err(CodeGenError::UnsupportedFeature(format!(
                "enum constructor '{}' takes unit and no payload",
                label
            ))),
            (Some(_), None) => Err(CodeGenError::UnsupportedFeature(format!(
                "enum constructor '{}' requires one payload",
                label
            ))),
            (Some(payload_index), Some(argument)) => {
                if let Some(args) = expected_args {
                    let payload_source = args.get(payload_index).ok_or_else(|| {
                        CodeGenError::UnsupportedType(format!(
                            "{} requires {} type argument{}",
                            expected_name,
                            payload_index + 1,
                            if payload_index == 0 { "" } else { "s" }
                        ))
                    })?;
                    let payload_ty = self.convert_type(payload_source)?;
                    self.generate_expr_with_expected_source(argument, payload_source)?;
                    self.generate_variant_from_stack(runtime_label, tag, payload_ty)
                } else {
                    self.generate_variant_constructor(runtime_label, tag, argument)
                }
            }
        }
    }

    fn generate_call_expr(&mut self, call: &CallExpr) -> Result<(), CodeGenError> {
        if let Some(lowered) = self.lower_index_call(call, None)? {
            return self.generate_index_getter_call(&lowered, None);
        }

        if let ExprKind::VariantRef(path) = &call.function.kind {
            let argument = match call.args.as_slice() {
                [] => None,
                [argument] => Some(argument.as_ref()),
                _ => {
                    return Err(CodeGenError::UnsupportedFeature(format!(
                        "enum constructor '{}::{}' accepts at most one payload",
                        path.enum_name, path.variant_name
                    )));
                }
            };
            return self.generate_enum_variant_constructor(path, argument, None);
        }

        if let ExprKind::Ident(func_name) = &call.function.kind {
            if let Some(target_name) = self.lookup_generic_function_alias(func_name) {
                match self.builtin_call_target(&target_name) {
                    Some("map") => return self.generate_map_call(call),
                    Some("filter") => return self.generate_filter_call(call),
                    Some("fold") => return self.generate_fold_call(call),
                    Some("identity") => {
                        if call.args.len() != 1 {
                            return Err(CodeGenError::UnsupportedFeature(
                                "identity expects exactly one argument".to_string(),
                            ));
                        }
                        self.generate_expr(&call.args[0])?;
                        return Ok(());
                    }
                    _ => {}
                }
            }

            if self.has_local_callable_binding(func_name) {
                let abi = self.callable_abi_for_args(&call.function, &call.args)?;
                self.generate_call_args_with_source_params(&call.args, &abi.source_params)?;
                self.generate_callable_value_with_abi(&call.function, &abi)?;
                self.emit_typed_indirect_closure_call(&abi);
                return Ok(());
            }

            if let Some(target_name) =
                self.resolve_applicable_receiver_method_call_target(func_name, &call.args)?
            {
                return self.generate_resolved_receiver_method_call(target_name, &call.args, None);
            }
        }

        if let ExprKind::Ident(name) = &call.function.kind {
            if matches!(name.as_str(), "display" | "print" | "println")
                && !self.has_local_callable_binding(name)
            {
                if call.args.len() != 1 {
                    return Err(CodeGenError::UnsupportedFeature(format!(
                        "{} expects exactly one Display value",
                        name
                    )));
                }
                return self.generate_display_intrinsic(name, &call.args[0], false);
            }
        }

        if let ExprKind::Ident(func_name) = &call.function.kind {
            match self.builtin_call_target(func_name) {
                Some("map") => return self.generate_map_call(call),
                Some("filter") => return self.generate_filter_call(call),
                Some("fold") => return self.generate_fold_call(call),
                _ => {}
            }
        }

        if let ExprKind::Ident(func_name) = &call.function.kind {
            if self.functions.contains_key(func_name) {
                let target_name = self.resolve_named_function_call_target(func_name, &call.args)?;
                if let Some(source_params) =
                    self.concrete_source_params_for_call_target(&target_name, &call.args)
                {
                    let has_function_param = source_params
                        .iter()
                        .any(|param| matches!(param, Type::Function(_, _)));
                    self.generate_call_args_with_source_params(&call.args, &source_params)?;
                    self.output
                        .push_str(&format!("    call ${}\n", target_name));
                    if let Some(sig) = self.functions.get(&target_name) {
                        if sig.result.is_none()
                            && has_function_param
                            && self.current_function != Some("main".to_string())
                        {
                            self.output.push_str("    i32.const 0\n");
                        }
                    }
                    return Ok(());
                }
            }
        }

        if let ExprKind::Ident(func_name) = &call.function.kind {
            if !self.functions.contains_key(func_name) && !self.has_active_local_binding(func_name)
            {
                if let Some(target_name) =
                    self.resolve_form_method_call_target(func_name, &call.args)?
                {
                    self.generate_call_args_for_target(&call.args, &target_name)?;
                    self.output
                        .push_str(&format!("    call ${}\n", target_name));
                    if self
                        .functions
                        .get(&target_name)
                        .is_some_and(|sig| sig.result.is_none())
                        && self.current_function != Some("main".to_string())
                    {
                        self.output.push_str("    i32.const 0\n");
                    }
                    return Ok(());
                }
                if let Some(target_name) = self.resolve_method_call_target(func_name, &call.args)? {
                    let target_name =
                        self.specialize_method_call_target(target_name, &call.args)?;
                    self.generate_call_args_for_target(&call.args, &target_name)?;
                    self.output
                        .push_str(&format!("    call ${}\n", target_name));
                    if let Some(sig) = self.functions.get(&target_name) {
                        if sig.result.is_none() && self.current_function != Some("main".to_string())
                        {
                            self.output.push_str("    i32.const 0\n");
                        }
                    }
                    return Ok(());
                }
            }
        }

        // Handle function call
        if let ExprKind::Ident(func_name) = &call.function.kind {
            if self.builtin_call_target(func_name) == Some("identity") {
                if call.args.len() != 1 {
                    return Err(CodeGenError::UnsupportedFeature(
                        "identity expects exactly one argument".to_string(),
                    ));
                }
                self.generate_expr(&call.args[0])?;
                return Ok(());
            }

            if self.functions.contains_key(func_name) {
                let target_name = self.resolve_named_function_call_target(func_name, &call.args)?;
                self.generate_call_args_for_target(&call.args, &target_name)?;
                self.output
                    .push_str(&format!("    call ${}\n", target_name));
            } else if self.has_active_local_binding(func_name) {
                let abi = self.callable_abi_for_args(&call.function, &call.args)?;
                self.generate_call_args_with_source_params(&call.args, &abi.source_params)?;
                self.generate_callable_value_with_abi(&call.function, &abi)?;
                self.emit_typed_indirect_closure_call(&abi);
                return Ok(());
            } else {
                // Check if it's a method call
                if let Some(obj_expr) = call.args.first() {
                    // Try to determine the record type from the expression
                    if let Some(record_type) = self.get_expr_type(obj_expr) {
                        if let Some(methods) = self.methods.get(&record_type) {
                            if methods.contains_key(func_name) {
                                let mangled_name =
                                    Self::method_function_name(&record_type, func_name);
                                let mangled_name =
                                    self.specialize_method_call_target(mangled_name, &call.args)?;
                                self.generate_call_args_for_target(&call.args, &mangled_name)?;
                                self.output
                                    .push_str(&format!("    call ${}\n", mangled_name));
                                return Ok(());
                            } else {
                                return Err(CodeGenError::UndefinedFunction(format!(
                                    "Method '{}' not found in record '{}'",
                                    func_name, record_type
                                )));
                            }
                        } else {
                            return Err(CodeGenError::UndefinedFunction(format!(
                                "No methods defined for record '{}'",
                                record_type
                            )));
                        }
                    } else {
                        // No type information - fall back to checking uniqueness
                        let mut found_records = Vec::new();
                        for (record_name, method_map) in &self.methods {
                            if method_map.contains_key(func_name) {
                                found_records.push(record_name.clone());
                            }
                        }

                        if found_records.is_empty() {
                            return Err(CodeGenError::UndefinedFunction(func_name.clone()));
                        } else if found_records.len() > 1 {
                            // Method exists in multiple records - ambiguous without type info
                            return Err(CodeGenError::UnsupportedFeature(format!(
                                "Restrict OSV method call '{}' is ambiguous across records {:?}; receiver type could not be inferred",
                                func_name, found_records
                            )));
                        } else {
                            // Unique method - safe to call
                            let record_name = &found_records[0];
                            let mangled_name = Self::method_function_name(record_name, func_name);
                            let mangled_name =
                                self.specialize_method_call_target(mangled_name, &call.args)?;
                            self.generate_call_args_for_target(&call.args, &mangled_name)?;
                            self.output
                                .push_str(&format!("    call ${}\n", mangled_name));
                        }
                    }
                } else {
                    return Err(CodeGenError::UndefinedFunction(func_name.clone()));
                }
            }
        } else {
            // Non-identifier function expression (e.g., field access, or complex expression)
            // Generate the function expression to get the closure pointer
            let abi = self.callable_abi_for_args(&call.function, &call.args)?;
            self.generate_call_args_with_source_params(&call.args, &abi.source_params)?;
            self.generate_callable_value_with_abi(&call.function, &abi)?;
            self.emit_typed_indirect_closure_call(&abi);
        }

        Ok(())
    }

    fn resolve_form_method_for_expr(
        &self,
        member: &str,
        receiver: &Expr,
        required_form: Option<&str>,
    ) -> Result<Option<String>, CodeGenError> {
        let source_type = self
            .infer_expr_source_type(receiver)
            .or_else(|| self.get_expr_type(receiver).map(Type::Named));
        let Some(source_type) = source_type else {
            return Ok(None);
        };
        self.resolve_form_method_for_source_type(member, &source_type, required_form)
    }

    fn generate_display_intrinsic(
        &mut self,
        name: &str,
        value: &Expr,
        synthesize_pipe_unit: bool,
    ) -> Result<(), CodeGenError> {
        if self.target_profile == WasmTargetProfile::WasmCore && matches!(name, "print" | "println")
        {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "'{name}' requires the 'wasip1' target profile; 'wasm-core' does not import host I/O"
            )));
        }
        let source_type = self.infer_expr_source_type(value).ok_or_else(|| {
            CodeGenError::UnsupportedFeature(format!(
                "{} requires a statically known Display argument",
                name
            ))
        })?;
        let target_name = self
            .resolve_form_method_for_source_type("display", &source_type, Some("Display"))?
            .ok_or_else(|| {
                CodeGenError::UnsupportedFeature(format!(
                    "source type '{}' does not take Display",
                    source_type
                ))
            })?;
        let source_param = self
            .function_source_sigs
            .get(&target_name)
            .and_then(|sig| sig.params.first())
            .cloned()
            .unwrap_or_else(|| source_type.clone());
        self.generate_expr_with_expected_source(value, &source_param)?;
        self.output
            .push_str(&format!("    call ${}\n", target_name));

        match name {
            "display" => {}
            "print" => {
                self.output.push_str("    call $__restrict_print_string\n");
                if synthesize_pipe_unit && self.current_function != Some("main".to_string()) {
                    self.output.push_str("    i32.const 0\n");
                }
            }
            "println" => {
                self.output
                    .push_str("    call $__restrict_println_string\n");
                if synthesize_pipe_unit && self.current_function != Some("main".to_string()) {
                    self.output.push_str("    i32.const 0\n");
                }
            }
            _ => {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "unknown Display intrinsic '{}'",
                    name
                )));
            }
        }
        Ok(())
    }

    fn specialize_method_call_target(
        &mut self,
        target_name: String,
        args: &[Box<Expr>],
    ) -> Result<String, CodeGenError> {
        if self
            .function_source_sigs
            .get(&target_name)
            .is_some_and(|sig| !sig.type_params.is_empty())
            && self.function_decls.contains_key(&target_name)
        {
            self.ensure_generic_function_call_specialization(&target_name, args, None)
        } else {
            Ok(target_name)
        }
    }

    fn generate_resolved_receiver_method_call(
        &mut self,
        target_name: String,
        args: &[Box<Expr>],
        expected_result: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        let target_name = self.specialize_method_call_target(target_name, args)?;
        let source_params = match expected_result {
            Some(expected_result) => self.concrete_source_params_for_call_target_with_expected(
                &target_name,
                args,
                Some(expected_result),
            ),
            None => self.concrete_source_params_for_call_target(&target_name, args),
        };
        if let Some(source_params) = source_params {
            self.generate_call_args_with_source_params(args, &source_params)?;
        } else {
            self.generate_call_args_for_target(args, &target_name)?;
        }
        self.output
            .push_str(&format!("    call ${}\n", target_name));
        if self
            .functions
            .get(&target_name)
            .is_some_and(|sig| sig.result.is_none())
            && self.current_function != Some("main".to_string())
        {
            self.output.push_str("    i32.const 0\n");
        }
        Ok(())
    }

    fn generate_call_args_with_source_params(
        &mut self,
        args: &[Box<Expr>],
        source_params: &[Type],
    ) -> Result<(), CodeGenError> {
        for (arg, source_param) in args.iter().zip(source_params.iter()) {
            self.generate_expr_with_expected_source(arg, source_param)?;
        }
        Ok(())
    }

    fn method_receiver_record_name(&self, expr: &Expr) -> Option<String> {
        match self.infer_expr_source_type(expr) {
            Some(Type::Named(name)) if self.records.contains_key(&name) => return Some(name),
            Some(Type::Temporal(name, _)) if self.records.contains_key(&name) => return Some(name),
            _ => {}
        }

        self.get_expr_type(expr)
            .filter(|type_name| self.records.contains_key(type_name))
    }

    fn resolve_method_call_target(
        &self,
        method_name: &str,
        args: &[Box<Expr>],
    ) -> Result<Option<String>, CodeGenError> {
        let Some(receiver) = args.first() else {
            return Ok(None);
        };

        if let Some(record_name) = self.method_receiver_record_name(receiver) {
            if let Some(methods) = self.methods.get(&record_name) {
                if methods.contains_key(method_name) {
                    return Ok(Some(Self::method_function_name(&record_name, method_name)));
                }

                return Err(CodeGenError::UndefinedFunction(format!(
                    "Method '{}' not found in record '{}'",
                    method_name, record_name
                )));
            }

            return Err(CodeGenError::UndefinedFunction(format!(
                "No methods defined for record '{}'",
                record_name
            )));
        }

        let mut found_records = Vec::new();
        for (record_name, method_map) in &self.methods {
            if method_map.contains_key(method_name) {
                found_records.push(record_name.clone());
            }
        }

        match found_records.len() {
            0 => Ok(None),
            1 => Ok(Some(Self::method_function_name(
                &found_records[0],
                method_name,
            ))),
            _ => Err(CodeGenError::UnsupportedFeature(format!(
                "Restrict OSV method call '{}' is ambiguous across records {:?}; receiver type could not be inferred",
                method_name, found_records
            ))),
        }
    }

    fn generate_call_args_for_target(
        &mut self,
        args: &[Box<Expr>],
        target_name: &str,
    ) -> Result<(), CodeGenError> {
        if let Some(source_params) = self.concrete_source_params_for_call_target(target_name, args)
        {
            return self.generate_call_args_with_source_params(args, &source_params);
        }

        for arg in args {
            self.generate_expr(arg)?;
        }

        Ok(())
    }

    fn concrete_source_params_for_call_target(
        &self,
        target_name: &str,
        args: &[Box<Expr>],
    ) -> Option<Vec<Type>> {
        self.concrete_source_params_for_call_target_with_expected(target_name, args, None)
    }

    fn concrete_source_params_for_call_target_with_expected(
        &self,
        target_name: &str,
        args: &[Box<Expr>],
        expected_source: Option<&Type>,
    ) -> Option<Vec<Type>> {
        let sig = self.function_source_sigs.get(target_name)?;
        if sig.type_params.is_empty() {
            return Some(sig.params.clone());
        }

        if sig.params.len() != args.len() {
            return None;
        }

        let mut substitution = HashMap::new();
        for (param_ty, arg) in sig.params.iter().zip(args.iter()) {
            if let Some(arg_ty) = self.infer_expr_source_type(arg) {
                Self::bind_source_type_params(
                    param_ty,
                    &arg_ty,
                    &sig.type_params,
                    &mut substitution,
                );
            }
        }

        for (param_ty, arg) in sig.params.iter().zip(args.iter()) {
            if let Some(arg_ty) = self.infer_contextual_call_argument_source_type(
                param_ty,
                arg,
                &sig.type_params,
                &substitution,
            ) {
                Self::bind_source_type_params(
                    param_ty,
                    &arg_ty,
                    &sig.type_params,
                    &mut substitution,
                );
            }
        }

        if let (Some(result_template), Some(expected_source)) =
            (sig.result.as_ref(), expected_source)
        {
            Self::bind_source_type_params(
                result_template,
                expected_source,
                &sig.type_params,
                &mut substitution,
            );
        }

        sig.params
            .iter()
            .map(|param| {
                Self::substitute_source_type_params(param, &sig.type_params, &substitution)
            })
            .collect()
    }

    fn generate_expr_with_expected_source(
        &mut self,
        expr: &Expr,
        expected_source: &Type,
    ) -> Result<(), CodeGenError> {
        if let ExprKind::Call(call) = &expr.kind {
            if let Some(lowered) = self.lower_index_call(call, None)? {
                return self.generate_index_getter_call(&lowered, Some(expected_source));
            }
        }

        if let ExprKind::Call(call) = &expr.kind {
            if let ExprKind::VariantRef(path) = &call.function.kind {
                let argument = match call.args.as_slice() {
                    [] => None,
                    [argument] => Some(argument.as_ref()),
                    _ => {
                        return Err(CodeGenError::UnsupportedFeature(format!(
                            "enum constructor '{}::{}' accepts at most one payload",
                            path.enum_name, path.variant_name
                        )));
                    }
                };
                return self.generate_enum_variant_constructor(
                    path,
                    argument,
                    Some(expected_source),
                );
            }

            if let ExprKind::Ident(func_name) = &call.function.kind {
                if let Some(target_name) = self.lookup_generic_function_alias(func_name) {
                    match self.builtin_call_target(&target_name) {
                        Some("map") => return self.generate_map_call(call),
                        Some("filter") => return self.generate_filter_call(call),
                        Some("fold") => return self.generate_fold_call(call),
                        _ => {}
                    }
                }

                if self.has_local_callable_binding(func_name) {
                    let arg_source_tys = call
                        .args
                        .iter()
                        .map(|arg| self.infer_expr_source_type_for_abi(arg))
                        .collect::<Result<Vec<_>, _>>()?;
                    let abi = self.callable_abi_for_arg_sources_with_expected(
                        &call.function,
                        &arg_source_tys,
                        Some(expected_source),
                    )?;
                    self.generate_call_args_with_source_params(&call.args, &abi.source_params)?;
                    self.generate_callable_value_with_abi(&call.function, &abi)?;
                    self.emit_typed_indirect_closure_call(&abi);
                    return Ok(());
                }

                if let Some(target_name) =
                    self.resolve_applicable_receiver_method_call_target(func_name, &call.args)?
                {
                    return self.generate_resolved_receiver_method_call(
                        target_name,
                        &call.args,
                        Some(expected_source),
                    );
                }

                if matches!(func_name.as_str(), "display" | "print" | "println")
                    && !self.has_local_callable_binding(func_name)
                {
                    if call.args.len() != 1 {
                        return Err(CodeGenError::UnsupportedFeature(format!(
                            "{} expects exactly one Display value",
                            func_name
                        )));
                    }
                    return self.generate_display_intrinsic(func_name, &call.args[0], false);
                }

                if self.builtin_call_target(func_name) == Some("identity") {
                    if call.args.len() != 1 {
                        return Err(CodeGenError::UnsupportedFeature(
                            "identity expects exactly one argument".to_string(),
                        ));
                    }
                    return self.generate_expr_with_expected_source(&call.args[0], expected_source);
                }
            }
        }

        if let ExprKind::Pipe(pipe) = &expr.kind {
            if let PipeTarget::Expr(target) = &pipe.target {
                if let ExprKind::VariantRef(path) = &target.kind {
                    return self.generate_enum_variant_constructor(
                        path,
                        Some(pipe.expr.as_ref()),
                        Some(expected_source),
                    );
                }
            }

            let identity_name = match &pipe.target {
                PipeTarget::Ident(name) if self.builtin_call_target(name) == Some("identity") => {
                    Some(name)
                }
                PipeTarget::Expr(target) => match &target.kind {
                    ExprKind::Ident(name) if self.builtin_call_target(name) == Some("identity") => {
                        Some(name)
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(identity_name) = identity_name {
                let is_shadowed = self.has_local_callable_binding(identity_name)
                    || self
                        .resolve_form_method_for_expr(identity_name, &pipe.expr, None)?
                        .is_some();
                if !is_shadowed {
                    return self.generate_expr_with_expected_source(&pipe.expr, expected_source);
                }
            }
        }

        if let ExprKind::Call(call) = &expr.kind {
            if let ExprKind::Ident(func_name) = &call.function.kind {
                if !matches!(
                    self.builtin_call_target(func_name),
                    Some("map" | "filter" | "fold")
                ) && self.functions.contains_key(func_name)
                {
                    let target_name = self.resolve_named_function_call_target_with_expected(
                        func_name,
                        &call.args,
                        Some(expected_source),
                    )?;
                    let has_function_param = self
                        .function_source_sigs
                        .get(&target_name)
                        .is_some_and(|sig| {
                            sig.params
                                .iter()
                                .any(|param| matches!(param, Type::Function(_, _)))
                        });
                    if target_name != *func_name
                        || has_function_param
                        || self.function_source_sigs.contains_key(&target_name)
                    {
                        if let Some(source_params) = self
                            .concrete_source_params_for_call_target_with_expected(
                                &target_name,
                                &call.args,
                                Some(expected_source),
                            )
                        {
                            self.generate_call_args_with_source_params(&call.args, &source_params)?;
                        } else {
                            self.generate_call_args_for_target(&call.args, &target_name)?;
                        }
                        self.output
                            .push_str(&format!("    call ${}\n", target_name));
                        if let Some(sig) = self.functions.get(&target_name) {
                            if sig.result.is_none()
                                && (target_name != *func_name || has_function_param)
                                && self.current_function != Some("main".to_string())
                            {
                                self.output.push_str("    i32.const 0\n");
                            }
                        }
                        return Ok(());
                    }
                }

                if !self.functions.contains_key(func_name)
                    && !self.has_active_local_binding(func_name)
                {
                    if let Some(target_name) =
                        self.resolve_form_method_call_target(func_name, &call.args)?
                    {
                        if let Some(source_params) = self
                            .concrete_source_params_for_call_target_with_expected(
                                &target_name,
                                &call.args,
                                Some(expected_source),
                            )
                        {
                            self.generate_call_args_with_source_params(&call.args, &source_params)?;
                        } else {
                            self.generate_call_args_for_target(&call.args, &target_name)?;
                        }
                        self.output
                            .push_str(&format!("    call ${}\n", target_name));
                        if self
                            .functions
                            .get(&target_name)
                            .is_some_and(|sig| sig.result.is_none())
                            && self.current_function != Some("main".to_string())
                        {
                            self.output.push_str("    i32.const 0\n");
                        }
                        return Ok(());
                    }
                    if let Some(target_name) =
                        self.resolve_method_call_target(func_name, &call.args)?
                    {
                        let target_name =
                            self.specialize_method_call_target(target_name, &call.args)?;
                        if let Some(source_params) = self
                            .concrete_source_params_for_call_target_with_expected(
                                &target_name,
                                &call.args,
                                Some(expected_source),
                            )
                        {
                            self.generate_call_args_with_source_params(&call.args, &source_params)?;
                        } else {
                            self.generate_call_args_for_target(&call.args, &target_name)?;
                        }
                        self.output
                            .push_str(&format!("    call ${}\n", target_name));
                        if let Some(sig) = self.functions.get(&target_name) {
                            if sig.result.is_none()
                                && self.current_function != Some("main".to_string())
                            {
                                self.output.push_str("    i32.const 0\n");
                            }
                        }
                        return Ok(());
                    }
                }
            }

            if !matches!(
                &call.function.kind,
                ExprKind::Ident(func_name)
                    if matches!(
                        self.builtin_call_target(func_name),
                        Some("map" | "filter" | "fold")
                    ) || self.functions.contains_key(func_name)
            ) {
                if let Ok(arg_source_tys) = call
                    .args
                    .iter()
                    .map(|arg| self.infer_expr_source_type_for_abi(arg))
                    .collect::<Result<Vec<_>, _>>()
                {
                    let abi = self.callable_abi_for_arg_sources_with_expected(
                        &call.function,
                        &arg_source_tys,
                        Some(expected_source),
                    )?;
                    self.generate_call_args_with_source_params(&call.args, &abi.source_params)?;
                    self.generate_callable_value_with_abi(&call.function, &abi)?;
                    self.emit_typed_indirect_closure_call(&abi);
                    return Ok(());
                }
            }
        }

        match &expr.kind {
            ExprKind::Match(match_expr) => {
                return self.generate_match_expr_with_expected_source(
                    expr.id,
                    match_expr,
                    Some(expected_source),
                );
            }
            ExprKind::Then(then) => {
                return self.generate_then_expr_with_expected_source(then, Some(expected_source));
            }
            ExprKind::With(with_expr) => {
                return self
                    .generate_with_expr_with_expected_source(with_expr, Some(expected_source));
            }
            ExprKind::RecordLit(record_lit) => {
                if self.source_record_name(expected_source) == Some(record_lit.name.as_str()) {
                    return self
                        .generate_record_literal_with_source_type(record_lit, expected_source);
                }
            }
            ExprKind::ListLit(items) => {
                if let Type::Generic(name, args) = expected_source {
                    if name == "Array" {
                        return self.generate_array_literal_with_expected(items, args.first());
                    }
                    if name == "List" {
                        return self.generate_list_literal_with_expected(items, args.first());
                    }
                }
            }
            ExprKind::ArrayLit(items) => {
                if let Type::Generic(name, args) = expected_source {
                    if name == "Array" {
                        return self.generate_array_literal_with_expected(items, args.first());
                    }
                }
            }
            ExprKind::RangeLit(range) => {
                if let Type::Generic(name, args) = expected_source {
                    if name == "Range"
                        && matches!(args.first(), Some(Type::Named(elem)) if elem == "Int32")
                    {
                        return self.generate_range_literal(range);
                    }
                    if name == "Range" {
                        return Err(CodeGenError::UnsupportedFeature(
                            "range literals currently support Range<Int32> only".to_string(),
                        ));
                    }
                }
            }
            _ => {}
        };

        if let Type::Function(params, return_type) = expected_source {
            let abi = self.source_function_abi(params, return_type)?;
            self.generate_callable_value_with_abi(expr, &abi)
        } else if let ExprKind::Block(block) = &expr.kind {
            self.generate_block_internal(block, true, Some(expected_source))
        } else if let Type::Named(name) = expected_source {
            match name.as_str() {
                "Int64" => self.generate_expr_with_wasm_type(expr, WasmType::I64),
                "Int32" => self.generate_expr_with_wasm_type(expr, WasmType::I32),
                "Float64" => self.generate_expr_with_wasm_type(expr, WasmType::F64),
                _ => self.generate_expr(expr),
            }
        } else {
            self.generate_expr(expr)
        }
    }

    fn resolve_builtin_abi_function(&self, func_name: &str, args: &[Box<Expr>]) -> String {
        match func_name {
            "list_get" => match args
                .first()
                .and_then(|arg| self.indexed_collection_element_source_type(arg, "List"))
            {
                Some(Type::Named(name)) if name == "Float64" => "list_get_f64".to_string(),
                Some(Type::Named(name)) if name == "Int64" => "list_get_i64".to_string(),
                _ => func_name.to_string(),
            },
            "list_head" => match args
                .first()
                .and_then(|arg| self.indexed_collection_element_source_type(arg, "List"))
            {
                Some(Type::Named(name)) if name == "Float64" => "list_head_f64".to_string(),
                Some(Type::Named(name)) if name == "Int64" => "list_head_i64".to_string(),
                _ => func_name.to_string(),
            },
            "list_tail" => match args
                .first()
                .and_then(|arg| self.indexed_collection_element_source_type(arg, "List"))
            {
                Some(Type::Named(name)) if name == "Float64" => "list_tail_f64".to_string(),
                Some(Type::Named(name)) if name == "Int64" => "list_tail_i64".to_string(),
                _ => func_name.to_string(),
            },
            "tail" => match args
                .first()
                .and_then(|arg| self.indexed_collection_element_source_type(arg, "List"))
            {
                Some(Type::Named(name)) if name == "Float64" => "tail_f64".to_string(),
                Some(Type::Named(name)) if name == "Int64" => "tail_i64".to_string(),
                _ => func_name.to_string(),
            },
            "list_reverse" => match args
                .first()
                .and_then(|arg| self.indexed_collection_element_source_type(arg, "List"))
            {
                Some(Type::Named(name)) if name == "Float64" => "list_reverse_f64".to_string(),
                Some(Type::Named(name)) if name == "Int64" => "list_reverse_i64".to_string(),
                _ => func_name.to_string(),
            },
            "list_append" => match args
                .first()
                .and_then(|arg| self.indexed_collection_element_source_type(arg, "List"))
            {
                Some(Type::Named(name)) if name == "Float64" => "list_append_f64".to_string(),
                Some(Type::Named(name)) if name == "Int64" => "list_append_i64".to_string(),
                _ => func_name.to_string(),
            },
            "list_prepend" => match args
                .get(1)
                .and_then(|arg| self.indexed_collection_element_source_type(arg, "List"))
            {
                Some(Type::Named(name)) if name == "Float64" => "list_prepend_f64".to_string(),
                Some(Type::Named(name)) if name == "Int64" => "list_prepend_i64".to_string(),
                _ => func_name.to_string(),
            },
            "list_concat" => match args
                .first()
                .and_then(|arg| self.indexed_collection_element_source_type(arg, "List"))
            {
                Some(Type::Named(name)) if name == "Float64" => "list_concat_f64".to_string(),
                Some(Type::Named(name)) if name == "Int64" => "list_concat_i64".to_string(),
                _ => func_name.to_string(),
            },
            "array_get" => match args
                .first()
                .and_then(|arg| self.indexed_collection_element_source_type(arg, "Array"))
            {
                Some(Type::Named(name)) if name == "Float64" => "array_get_f64".to_string(),
                Some(Type::Named(name)) if name == "Int64" => "array_get_i64".to_string(),
                _ => func_name.to_string(),
            },
            "array_set" => match args
                .first()
                .and_then(|arg| self.indexed_collection_element_source_type(arg, "Array"))
                .or_else(|| args.get(2).and_then(|arg| self.infer_expr_source_type(arg)))
            {
                Some(Type::Named(name)) if name == "Float64" => "array_set_f64".to_string(),
                Some(Type::Named(name)) if name == "Int64" => "array_set_i64".to_string(),
                _ => func_name.to_string(),
            },
            "option_unwrap_or" => {
                let payload_ty = args
                    .first()
                    .and_then(|arg| self.option_payload_source_type(arg))
                    .or_else(|| args.get(1).and_then(|arg| self.infer_expr_source_type(arg)));
                match payload_ty {
                    Some(Type::Named(name)) if name == "Float64" => {
                        "option_unwrap_or_f64".to_string()
                    }
                    Some(Type::Named(name)) if name == "Int64" => {
                        "option_unwrap_or_i64".to_string()
                    }
                    _ => func_name.to_string(),
                }
            }
            _ => func_name.to_string(),
        }
    }

    fn resolve_named_function_call_target(
        &mut self,
        func_name: &str,
        args: &[Box<Expr>],
    ) -> Result<String, CodeGenError> {
        self.resolve_named_function_call_target_with_expected(func_name, args, None)
    }

    fn resolve_named_function_call_target_with_expected(
        &mut self,
        func_name: &str,
        args: &[Box<Expr>],
        expected_source: Option<&Type>,
    ) -> Result<String, CodeGenError> {
        let builtin_target = self.resolve_builtin_abi_function(func_name, args);
        if builtin_target != func_name {
            return Ok(builtin_target);
        }

        if self
            .function_source_sigs
            .get(func_name)
            .is_some_and(|sig| !sig.type_params.is_empty())
            && self.function_decls.contains_key(func_name)
        {
            return self.ensure_generic_function_call_specialization(
                func_name,
                args,
                expected_source,
            );
        }

        Ok(func_name.to_string())
    }

    fn ensure_generic_function_call_specialization(
        &mut self,
        function_name: &str,
        args: &[Box<Expr>],
        expected_source: Option<&Type>,
    ) -> Result<String, CodeGenError> {
        let source_sig = self
            .function_source_sigs
            .get(function_name)
            .ok_or_else(|| CodeGenError::UndefinedFunction(function_name.to_string()))?
            .clone();

        if source_sig.params.len() != args.len() {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "generic function '{}' specialization expected {} arguments, found {}",
                function_name,
                source_sig.params.len(),
                args.len()
            )));
        }

        let mut substitution = HashMap::new();
        for (param_ty, arg) in source_sig.params.iter().zip(args.iter()) {
            if let Some(arg_ty) = self.infer_expr_source_type(arg) {
                Self::bind_source_type_params(
                    param_ty,
                    &arg_ty,
                    &source_sig.type_params,
                    &mut substitution,
                );
            }
        }

        for (param_ty, arg) in source_sig.params.iter().zip(args.iter()) {
            if let Some(arg_ty) = self.infer_contextual_call_argument_source_type(
                param_ty,
                arg,
                &source_sig.type_params,
                &substitution,
            ) {
                Self::bind_source_type_params(
                    param_ty,
                    &arg_ty,
                    &source_sig.type_params,
                    &mut substitution,
                );
            }
        }

        if let (Some(result_template), Some(expected_source)) =
            (source_sig.result.as_ref(), expected_source)
        {
            Self::bind_source_type_params(
                result_template,
                expected_source,
                &source_sig.type_params,
                &mut substitution,
            );
        }

        self.ensure_generic_function_specialization_with_substitution(
            function_name,
            &source_sig,
            substitution,
        )
    }

    fn infer_contextual_call_argument_source_type(
        &self,
        template: &Type,
        arg: &Expr,
        type_params: &[String],
        substitution: &HashMap<String, Type>,
    ) -> Option<Type> {
        self.infer_contextual_call_argument_source_type_with_bindings(
            template,
            arg,
            type_params,
            substitution,
            &HashMap::new(),
        )
    }

    fn infer_contextual_call_argument_source_type_with_bindings(
        &self,
        template: &Type,
        arg: &Expr,
        type_params: &[String],
        substitution: &HashMap<String, Type>,
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        let contextual_template =
            Self::substitute_source_type_params_partial(template, type_params, substitution);
        match contextual_template {
            Type::Function(params, _) => {
                let return_ty =
                    self.infer_callable_return_source_type_with_bindings(arg, &params, bindings)?;
                Some(Type::Function(params, Box::new(return_ty)))
            }
            _ => self.infer_arg_source_type_with_bindings(arg, bindings),
        }
    }

    fn ensure_generic_function_specialization_for_abi(
        &mut self,
        function_name: &str,
        abi: &LambdaAbiContext,
    ) -> Result<String, CodeGenError> {
        let source_sig = self
            .function_source_sigs
            .get(function_name)
            .ok_or_else(|| CodeGenError::UndefinedFunction(function_name.to_string()))?
            .clone();

        if source_sig.type_params.is_empty() {
            return Ok(function_name.to_string());
        }

        if source_sig.params.len() != abi.source_params.len() {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "generic function '{}' specialization expected {} argument types, found {}",
                function_name,
                source_sig.params.len(),
                abi.source_params.len()
            )));
        }

        let mut substitution = HashMap::new();
        for (param_ty, arg_ty) in source_sig.params.iter().zip(abi.source_params.iter()) {
            Self::bind_source_type_params(
                param_ty,
                arg_ty,
                &source_sig.type_params,
                &mut substitution,
            );
        }
        if let Some(result_template) = source_sig.result.as_ref() {
            Self::bind_source_type_params(
                result_template,
                &abi.source_result,
                &source_sig.type_params,
                &mut substitution,
            );
        }

        self.ensure_generic_function_specialization_with_substitution(
            function_name,
            &source_sig,
            substitution,
        )
    }

    fn ensure_generic_function_specialization_with_substitution(
        &mut self,
        function_name: &str,
        source_sig: &FunctionSourceSig,
        substitution: HashMap<String, Type>,
    ) -> Result<String, CodeGenError> {
        for type_param in &source_sig.type_params {
            if !substitution.contains_key(type_param) {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "generic function '{}' requires an explicit argument type for '{}'",
                    function_name, type_param
                )));
            }
        }

        let func = self
            .function_decls
            .get(function_name)
            .cloned()
            .ok_or_else(|| {
                CodeGenError::UnsupportedFeature(format!(
                    "generic function '{}' cannot be specialized without a source declaration",
                    function_name
                ))
            })?;

        let specialized_name = Self::generic_specialization_name(
            function_name,
            &source_sig.type_params,
            &substitution,
        );
        if self.specialized_functions.contains(&specialized_name) {
            return Ok(specialized_name);
        }

        let specialized_params = func
            .params
            .iter()
            .map(|param| {
                Ok(Param {
                    name: param.name.clone(),
                    ty: Self::substitute_source_type_params(
                        &param.ty,
                        &source_sig.type_params,
                        &substitution,
                    )
                    .ok_or_else(|| {
                        CodeGenError::UnsupportedFeature(format!(
                            "generic function '{}' has unresolved parameter type '{}'",
                            function_name, param.name
                        ))
                    })?,
                    context_bound: param.context_bound.clone(),
                })
            })
            .collect::<Result<Vec<_>, CodeGenError>>()?;
        let specialized_return_type = source_sig
            .result
            .as_ref()
            .map(|return_type| {
                Self::substitute_source_type_params(
                    return_type,
                    &source_sig.type_params,
                    &substitution,
                )
                .ok_or_else(|| {
                    CodeGenError::UnsupportedFeature(format!(
                        "generic function '{}' has an unresolved return type",
                        function_name
                    ))
                })
            })
            .transpose()?;

        let specialized_func = FunDecl {
            name: specialized_name.clone(),
            is_async: func.is_async,
            type_params: vec![],
            temporal_constraints: func.temporal_constraints.clone(),
            params: specialized_params,
            return_type: specialized_return_type,
            body: Self::specialize_body_types(
                &func.body,
                function_name,
                &source_sig.type_params,
                &substitution,
            )?,
        };

        self.register_function_signature(&specialized_func)?;
        self.specialized_functions.insert(specialized_name.clone());

        let outer_output = std::mem::take(&mut self.output);
        let outer_current_function = self.current_function.clone();
        let scope = block_node_id_range(&func.body).map(|node_range| GenericBodyScope {
            node_range,
            type_params: source_sig.type_params.clone(),
            substitution: substitution.clone(),
        });
        let scope_pushed = scope.is_some();
        if let Some(scope) = scope {
            self.generic_body_scopes.push(scope);
        }
        let result = self.generate_function(&specialized_func);
        if scope_pushed {
            self.generic_body_scopes.pop();
        }
        let generated_function = std::mem::take(&mut self.output);
        self.output = outer_output;
        self.current_function = outer_current_function;
        result?;
        self.lambda_functions.push(generated_function);

        Ok(specialized_name)
    }

    /// A copy of a generic body in which every type written inside it has the
    /// function's type parameters replaced. Only `Type` fields change, so every
    /// `NodeId` (and with it the checked facts and the scope range) is kept.
    fn specialize_body_types(
        body: &BlockExpr,
        function_name: &str,
        type_params: &[String],
        substitution: &HashMap<String, Type>,
    ) -> Result<BlockExpr, CodeGenError> {
        let mut specialized = body.clone();
        try_map_block_types_mut(&mut specialized, &mut |ty| {
            *ty = Self::substitute_source_type_params(ty, type_params, substitution).ok_or_else(
                || {
                    CodeGenError::UnsupportedFeature(format!(
                        "generic function '{}' has an unresolved type '{}' in its body",
                        function_name, ty
                    ))
                },
            )?;
            Ok(())
        })?;
        Ok(specialized)
    }

    fn generate_component_generic_specializations(&mut self) -> Result<(), CodeGenError> {
        if self.component_generic_specializations.is_empty() {
            return Ok(());
        }
        if self.component_internal_exports.is_none() {
            return Err(CodeGenError::InvalidCheckedIr(
                "Component generic specializations require Component-internal generation mode"
                    .to_string(),
            ));
        }

        let specializations = self.component_generic_specializations.clone();
        let mut stable_symbols = HashSet::new();
        for specialization in specializations {
            if !stable_symbols.insert(specialization.core_symbol.clone()) {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "duplicate Component specialization Core symbol '{}'",
                    specialization.core_symbol
                )));
            }
            let source_sig = self
                .function_source_sigs
                .get(&specialization.source_function)
                .cloned()
                .ok_or_else(|| {
                    CodeGenError::InvalidCheckedIr(format!(
                        "Component generic specialization source '{}' has no registered signature",
                        specialization.source_function
                    ))
                })?;
            if source_sig.type_params.is_empty() {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "Component specialization source '{}' is not generic",
                    specialization.source_function
                )));
            }

            let substitution = specialization
                .type_arguments
                .iter()
                .map(|(parameter, ty)| {
                    Self::source_type_from_checked(ty)
                        .map(|ty| (parameter.clone(), ty))
                        .map_err(|reason| {
                            CodeGenError::UnsupportedFeature(format!(
                                "Component specialization '{}' type argument '{}' is not source-representable: {}",
                                specialization.source_function, parameter, reason
                            ))
                        })
                })
                .collect::<Result<HashMap<_, _>, _>>()?;
            let generated_name = self.ensure_generic_function_specialization_with_substitution(
                &specialization.source_function,
                &source_sig,
                substitution,
            )?;
            self.component_specialization_core_exports
                .push((specialization.core_symbol, generated_name));
        }
        self.component_specialization_core_exports
            .sort_by(|left, right| left.0.cmp(&right.0));
        Ok(())
    }

    fn generic_specialization_name(
        function_name: &str,
        type_params: &[String],
        substitution: &HashMap<String, Type>,
    ) -> String {
        let suffix = type_params
            .iter()
            .filter_map(|param| substitution.get(param))
            .map(Self::source_type_suffix)
            .collect::<Vec<_>>()
            .join("_");
        let readable_name = format!("{}__{}", Self::sanitize_wasm_name(function_name), suffix);
        let identity =
            Self::generic_specialization_identity(function_name, type_params, substitution);
        format!("{readable_name}$sid${identity}")
    }

    fn append_length_prefixed_identity(output: &mut String, identity: &str) {
        output.push_str(&identity.len().to_string());
        output.push('x');
        output.push_str(identity);
    }

    fn generic_specialization_identity(
        function_name: &str,
        type_params: &[String],
        substitution: &HashMap<String, Type>,
    ) -> String {
        let mut identity = String::from("f");
        Self::append_length_prefixed_identity(
            &mut identity,
            &Self::encode_symbol_component(function_name),
        );
        identity.push('s');
        identity.push_str(&type_params.len().to_string());
        identity.push('x');

        for param in type_params {
            let mut binding = String::from("b");
            Self::append_length_prefixed_identity(
                &mut binding,
                &Self::encode_symbol_component(param),
            );
            match substitution.get(param) {
                Some(ty) => {
                    binding.push('v');
                    Self::append_length_prefixed_identity(
                        &mut binding,
                        &Self::source_type_identity(ty),
                    );
                }
                None => binding.push('m'),
            }
            Self::append_length_prefixed_identity(&mut identity, &binding);
        }

        identity
    }

    fn source_type_identity(ty: &Type) -> String {
        match ty {
            Type::Named(name) => format!("n{}", Self::encode_symbol_component(name)),
            Type::Generic(name, params) => {
                let mut identity =
                    format!("g{}p{}x", Self::encode_symbol_component(name), params.len());
                for param in params {
                    Self::append_length_prefixed_identity(
                        &mut identity,
                        &Self::source_type_identity(param),
                    );
                }
                identity
            }
            Type::Function(params, return_type) => {
                let mut identity = format!("f{}x", params.len());
                for param in params {
                    Self::append_length_prefixed_identity(
                        &mut identity,
                        &Self::source_type_identity(param),
                    );
                }
                identity.push('r');
                Self::append_length_prefixed_identity(
                    &mut identity,
                    &Self::source_type_identity(return_type),
                );
                identity
            }
            Type::Temporal(name, temporals) => {
                let mut identity = format!(
                    "t{}l{}x",
                    Self::encode_symbol_component(name),
                    temporals.len()
                );
                for temporal in temporals {
                    Self::append_length_prefixed_identity(
                        &mut identity,
                        &Self::encode_symbol_component(temporal),
                    );
                }
                identity
            }
        }
    }

    fn source_type_suffix(ty: &Type) -> String {
        match ty {
            Type::Named(name) => Self::sanitize_wasm_name(name),
            Type::Generic(name, params) => {
                let mut parts = vec![Self::sanitize_wasm_name(name)];
                parts.extend(params.iter().map(Self::source_type_suffix));
                parts.join("_")
            }
            Type::Function(params, return_type) => {
                let mut parts = vec!["fn".to_string()];
                parts.extend(params.iter().map(Self::source_type_suffix));
                parts.push("to".to_string());
                parts.push(Self::source_type_suffix(return_type));
                parts.join("_")
            }
            Type::Temporal(name, temporals) => {
                let mut parts = vec![Self::sanitize_wasm_name(name)];
                parts.extend(
                    temporals
                        .iter()
                        .map(|temporal| Self::sanitize_wasm_name(temporal)),
                );
                parts.join("_")
            }
        }
    }

    fn substitute_source_type_params_partial(
        ty: &Type,
        type_params: &[String],
        substitution: &HashMap<String, Type>,
    ) -> Type {
        match ty {
            Type::Named(name) if type_params.iter().any(|param| param == name) => substitution
                .get(name)
                .cloned()
                .unwrap_or_else(|| ty.clone()),
            Type::Named(_) => ty.clone(),
            Type::Generic(name, params) => Type::Generic(
                name.clone(),
                params
                    .iter()
                    .map(|param| {
                        Self::substitute_source_type_params_partial(
                            param,
                            type_params,
                            substitution,
                        )
                    })
                    .collect(),
            ),
            Type::Function(params, return_type) => Type::Function(
                params
                    .iter()
                    .map(|param| {
                        Self::substitute_source_type_params_partial(
                            param,
                            type_params,
                            substitution,
                        )
                    })
                    .collect(),
                Box::new(Self::substitute_source_type_params_partial(
                    return_type,
                    type_params,
                    substitution,
                )),
            ),
            Type::Temporal(name, temporals) if type_params.iter().any(|param| param == name) => {
                substitution
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| Type::Temporal(name.clone(), temporals.clone()))
            }
            Type::Temporal(name, temporals) => Type::Temporal(name.clone(), temporals.clone()),
        }
    }

    fn sanitize_wasm_name(name: &str) -> String {
        name.chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .collect()
    }

    /// Generate the call of an index get function produced by
    /// [`Self::lower_index_call`].
    ///
    /// The get function is a declared function, resolved in the function
    /// namespace only. A local binding, parameter, lambda parameter, or pattern
    /// binder with the same name neither hides it nor is called in its place,
    /// so the call does not go through the general callee resolution.
    fn generate_index_getter_call(
        &mut self,
        call: &CallExpr,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        let ExprKind::Ident(getter) = &call.function.kind else {
            return Err(CodeGenError::InvalidCheckedIr(
                "an index get call must name its function".to_string(),
            ));
        };
        if !self.functions.contains_key(getter) {
            return Err(CodeGenError::UndefinedFunction(getter.clone()));
        }
        let target_name = match expected_source {
            Some(expected) => self.resolve_named_function_call_target_with_expected(
                getter,
                &call.args,
                Some(expected),
            )?,
            None => self.resolve_named_function_call_target(getter, &call.args)?,
        };
        let source_params = match expected_source {
            Some(expected) => self.concrete_source_params_for_call_target_with_expected(
                &target_name,
                &call.args,
                Some(expected),
            ),
            None => self.concrete_source_params_for_call_target(&target_name, &call.args),
        };
        match source_params {
            Some(source_params) => {
                self.generate_call_args_with_source_params(&call.args, &source_params)?
            }
            None => self.generate_call_args_for_target(&call.args, &target_name)?,
        }
        self.output
            .push_str(&format!("    call ${}\n", target_name));
        Ok(())
    }

    /// The result type of an index get call, from the declared function only.
    fn infer_index_getter_source_type(
        &self,
        call: &CallExpr,
        bindings: Option<&HashMap<String, Type>>,
    ) -> Option<Type> {
        let ExprKind::Ident(getter) = &call.function.kind else {
            return None;
        };
        let args = call.args.iter().map(|arg| arg.as_ref()).collect::<Vec<_>>();
        let empty = HashMap::new();
        self.infer_declared_function_call_source_type_with_bindings(
            getter,
            &args,
            bindings.unwrap_or(&empty),
        )
    }

    /// Lower `container[index]` to a call of the get function of the container
    /// type, or return `None` when `call` is not an index access.
    ///
    /// The container kind comes from the same [`IndexContainer`] table the type
    /// checker uses. A container whose type is unknown here is an error: no get
    /// function is chosen by default. `bindings` carries speculative local
    /// types while a callable body is analysed ahead of its generation.
    fn lower_index_call(
        &self,
        call: &CallExpr,
        bindings: Option<&HashMap<String, Type>>,
    ) -> Result<Option<CallExpr>, CodeGenError> {
        let ExprKind::Ident(callee) = &call.function.kind else {
            return Ok(None);
        };
        if !is_index_callee(callee) {
            return Ok(None);
        }
        let [container, _index] = call.args.as_slice() else {
            return Err(CodeGenError::UnsupportedFeature(
                "an index access needs exactly a container and an index".to_string(),
            ));
        };
        let container_ty = match bindings {
            Some(bindings) if !bindings.is_empty() => {
                self.infer_expr_source_type_with_bindings(container, bindings)
            }
            _ => self.infer_expr_source_type(container),
        }
        .ok_or_else(|| {
            CodeGenError::CannotInferType(
                "cannot determine the type of the value before `[`, so the index cannot select a get function"
                    .to_string(),
            )
        })?;
        let head = match &container_ty {
            Type::Generic(name, _) | Type::Named(name) => name.as_str(),
            _ => "",
        };
        let kind = IndexContainer::from_type_name(head).ok_or_else(|| {
            CodeGenError::CannotInferType(format!(
                "cannot index a value of type `{container_ty}`; indexing with `[...]` works on {}",
                IndexContainer::SUPPORTED
            ))
        })?;
        let getter = kind
            .getter_in_scope(index_callee_map_getters(callee).as_ref())
            .ok_or_else(|| {
                CodeGenError::UndefinedFunction(format!(
                    "{} (needed to index `{container_ty}`)",
                    kind.getter()
                ))
            })?;
        let getter = self.resolve_index_getter_name(getter);
        Ok(Some(CallExpr {
            function: Box::new(Expr {
                // A new node: a fact recorded for the original index callee
                // must never be read as the getter's type.
                id: NodeId::DUMMY,
                kind: ExprKind::Ident(getter),
                span: call.function.span,
            }),
            args: call.args.clone(),
        }))
    }

    /// The name the call of an index get function is emitted under.
    ///
    /// An index access spells no function, so the program-wide renames of
    /// shadowing functions (see `plan_builtin_shadow_renames`) did not reach
    /// it. A plain getter name means the program's own function when it
    /// defines one; a builtin reference means the runtime function.
    fn resolve_index_getter_name(&self, getter: String) -> String {
        if let Some(builtin) = crate::ast::builtin_reference_target(&getter) {
            if RESERVED_WAT_FUNCTION_NAMES.contains(&builtin) {
                return builtin.to_string();
            }
            return getter;
        }
        self.shadow_wat_names
            .get(&getter)
            .cloned()
            .unwrap_or(getter)
    }

    fn indexed_collection_element_source_type(
        &self,
        collection: &Expr,
        collection_name: &str,
    ) -> Option<Type> {
        match self.infer_expr_source_type(collection) {
            Some(Type::Generic(name, params)) if name == collection_name => params.first().cloned(),
            _ => None,
        }
    }

    fn option_payload_source_type(&self, option: &Expr) -> Option<Type> {
        match self.infer_expr_source_type(option) {
            Some(Type::Generic(name, params)) if name == "Option" => params.first().cloned(),
            _ => None,
        }
    }

    #[allow(dead_code)]
    fn emit_indirect_closure_call(&mut self, arg_count: usize) {
        self.has_indirect_closure_call = true;
        self.output.push_str("    local.set $closure_tmp\n");
        self.output.push_str("    local.get $closure_tmp\n");
        self.output.push_str("    local.get $closure_tmp\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str(&format!(
            "    call_indirect (type $closure_call_{})\n",
            arg_count
        ));
    }

    fn emit_typed_indirect_closure_call(&mut self, abi: &LambdaAbiContext) {
        self.has_indirect_closure_call = true;
        let type_name = self.closure_call_type_name(&abi.params, abi.result);
        self.output.push_str("    local.set $closure_tmp\n");
        self.output.push_str("    local.get $closure_tmp\n");
        self.output.push_str("    local.get $closure_tmp\n");
        self.output.push_str("    i32.load\n");
        self.output
            .push_str(&format!("    call_indirect (type ${})\n", type_name));
    }

    fn emit_iter_func_call(&mut self, arg_types: &[WasmType], result_type: WasmType, indent: &str) {
        self.has_indirect_closure_call = true;
        let type_name = self.closure_call_type_name(arg_types, result_type);
        self.output
            .push_str(&format!("{indent}local.get $iter_func\n"));
        self.output
            .push_str(&format!("{indent}local.get $iter_func\n"));
        self.output.push_str(&format!("{indent}i32.load\n"));
        self.output
            .push_str(&format!("{indent}call_indirect (type ${})\n", type_name));
    }

    fn source_function_abi(
        &self,
        params: &[Type],
        return_type: &Type,
    ) -> Result<LambdaAbiContext, CodeGenError> {
        Ok(LambdaAbiContext {
            params: params
                .iter()
                .map(|param| self.convert_type(param))
                .collect::<Result<Vec<_>, _>>()?,
            result: self.convert_type(return_type)?,
            source_params: params.to_vec(),
            source_result: return_type.clone(),
        })
    }

    fn callable_abi_for_arg_sources(
        &self,
        callable: &Expr,
        arg_source_tys: &[Type],
    ) -> Result<LambdaAbiContext, CodeGenError> {
        self.callable_abi_for_arg_sources_with_expected(callable, arg_source_tys, None)
    }

    fn callable_abi_for_arg_sources_with_expected(
        &self,
        callable: &Expr,
        arg_source_tys: &[Type],
        expected_result_source: Option<&Type>,
    ) -> Result<LambdaAbiContext, CodeGenError> {
        if let ExprKind::Ident(name) = &callable.kind {
            if let Some(function_name) = self.lookup_generic_function_alias(name) {
                if self.builtin_call_target(&function_name) == Some("identity")
                    && arg_source_tys.len() == 1
                {
                    return self.source_function_abi(arg_source_tys, &arg_source_tys[0]);
                }
                return self.named_function_abi_for_arg_sources_with_expected(
                    &function_name,
                    arg_source_tys,
                    expected_result_source,
                );
            }

            if let Some(callable) = self.lookup_deferred_lambda_alias(name) {
                let result_source = self
                    .infer_callable_return_source_type(&callable, arg_source_tys)
                    .ok_or_else(|| {
                        CodeGenError::UnsupportedFeature(format!(
                            "deferred callable '{}' requires a concrete return type for function value use",
                            name
                        ))
                    })?;
                return self.source_function_abi(arg_source_tys, &result_source);
            }

            if let Some(Type::Function(params, return_type)) =
                self.lookup_active_local_source_type(name)
            {
                if params.len() == arg_source_tys.len() {
                    return self.source_function_abi(&params, &return_type);
                }
            }

            if self.has_active_local_binding(name) {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "active callable '{}' lacks a compatible source signature",
                    name
                )));
            }

            if self.builtin_call_target(name) == Some("identity") && arg_source_tys.len() == 1 {
                return self.source_function_abi(arg_source_tys, &arg_source_tys[0]);
            }

            if self.functions.contains_key(name) {
                return if expected_result_source.is_some() {
                    self.named_function_abi_for_arg_sources_with_expected(
                        name,
                        arg_source_tys,
                        expected_result_source,
                    )
                } else {
                    self.named_function_abi_from_source_signature(name)
                };
            }
        }

        if let Some(Type::Function(params, return_type)) = self.infer_expr_source_type(callable) {
            if params.len() == arg_source_tys.len() {
                return self.source_function_abi(&params, &return_type);
            }
        }

        if matches!(
            &callable.kind,
            ExprKind::Lambda(_) | ExprKind::Then(_) | ExprKind::Match(_)
        ) {
            let result_source = self
                .infer_callable_return_source_type(callable, arg_source_tys)
                .or_else(|| expected_result_source.cloned())
                .ok_or_else(|| {
                    CodeGenError::UnsupportedFeature(
                        "typed callable call requires an inferable return type".to_string(),
                    )
                })?;
            return self.source_function_abi(arg_source_tys, &result_source);
        }

        Err(CodeGenError::UnsupportedFeature(
            "function value call requires a known function type".to_string(),
        ))
    }

    fn callable_abi_for_args(
        &self,
        callable: &Expr,
        args: &[Box<Expr>],
    ) -> Result<LambdaAbiContext, CodeGenError> {
        let arg_source_tys = args
            .iter()
            .map(|arg| self.infer_expr_source_type_for_abi(arg))
            .collect::<Result<Vec<_>, _>>()?;

        self.callable_abi_for_arg_sources(callable, &arg_source_tys)
    }

    fn generate_callable_value_with_abi(
        &mut self,
        callable: &Expr,
        abi: &LambdaAbiContext,
    ) -> Result<(), CodeGenError> {
        if let ExprKind::Ident(name) = &callable.kind {
            if let Some(function_name) = self.lookup_generic_function_alias(name) {
                if self.builtin_call_target(&function_name) == Some("identity") {
                    return self.generate_identity_function_reference_with_abi(abi);
                }
                return self.generate_named_function_reference_with_abi(&function_name, abi);
            }

            if let Some(lambda) = self.lookup_deferred_lambda_alias(name) {
                return self.generate_lambda_argument(
                    &lambda,
                    abi.params.clone(),
                    abi.result,
                    abi.source_params.clone(),
                    abi.source_result.clone(),
                );
            }

            if self.has_local_callable_binding(name) {
                self.emit_local_get(name);
                return Ok(());
            }

            if self.functions.contains_key(name) {
                return self.generate_named_function_reference_with_abi(name, abi);
            }
        }

        if matches!(&callable.kind, ExprKind::Ident(name) if self.builtin_call_target(name) == Some("identity"))
        {
            return self.generate_identity_function_reference_with_abi(abi);
        }

        if matches!(&callable.kind, ExprKind::Lambda(_)) {
            return self.generate_lambda_argument(
                callable,
                abi.params.clone(),
                abi.result,
                abi.source_params.clone(),
                abi.source_result.clone(),
            );
        }

        self.lambda_abi_stack.push(abi.clone());
        let expected_source = Type::Function(
            abi.source_params.clone(),
            Box::new(abi.source_result.clone()),
        );
        let result = if matches!(&callable.kind, ExprKind::Then(_) | ExprKind::Match(_)) {
            self.generate_expr_with_expected_source(callable, &expected_source)
        } else {
            self.generate_expr(callable)
        };
        self.lambda_abi_stack.pop();
        result
    }

    fn generate_named_function_reference(
        &mut self,
        function_name: &str,
    ) -> Result<(), CodeGenError> {
        let abi = if let Some(context) = self.lambda_abi_stack.last() {
            context.clone()
        } else {
            self.named_function_abi_from_source_signature(function_name)?
        };

        self.generate_named_function_reference_with_abi(function_name, &abi)
    }

    fn generate_identity_function_reference_with_abi(
        &mut self,
        abi: &LambdaAbiContext,
    ) -> Result<(), CodeGenError> {
        if abi.params.len() != 1 || abi.params[0] != abi.result {
            return Err(CodeGenError::UnsupportedFeature(
                "identity function values require matching single-argument input and output types"
                    .to_string(),
            ));
        }

        self.ensure_supported_closure_wasm_type(abi.result, "identity result")?;
        self.ensure_supported_closure_wasm_type(abi.params[0], "identity parameter")?;

        let thunk_name = format!("fnref_identity_{}", self.lambda_counter);
        self.lambda_counter += 1;
        let table_index = self.function_table.len();
        self.function_table.push(thunk_name.clone());

        self.output
            .push_str("    i32.const 8 ;; identity closure size\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $closure_tmp\n");
        self.output.push_str("    local.get $closure_tmp\n");
        self.output.push_str(&format!(
            "    i32.const {} ;; function table index for {}\n",
            table_index, thunk_name
        ));
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $closure_tmp\n");
        self.output
            .push_str("    i32.const 8 ;; closure byte size\n");
        self.output.push_str("    i32.store offset=4\n");
        self.output.push_str("    local.get $closure_tmp\n");

        let param_ty = abi.params[0];
        let mut thunk_code = String::new();
        thunk_code.push_str(&format!(
            "  (func ${} (param $arg0 {}) (param $closure i32) (result {})\n",
            thunk_name,
            self.wasm_type_str(param_ty),
            self.wasm_type_str(abi.result)
        ));
        thunk_code.push_str("    local.get $arg0\n");
        thunk_code.push_str("  )\n");
        self.lambda_functions.push(thunk_code);

        Ok(())
    }

    fn named_function_abi_from_source_signature(
        &self,
        function_name: &str,
    ) -> Result<LambdaAbiContext, CodeGenError> {
        let source_sig = self
            .function_source_sigs
            .get(function_name)
            .ok_or_else(|| CodeGenError::UndefinedFunction(function_name.to_string()))?;

        if !source_sig.type_params.is_empty() {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "generic function '{}' cannot be used as a runtime function value yet; use an explicit lambda to instantiate it",
                function_name
            )));
        }

        let result_source = source_sig
            .result
            .clone()
            .unwrap_or_else(|| Type::Named("Unit".to_string()));

        Ok(LambdaAbiContext {
            params: source_sig
                .params
                .iter()
                .map(|param| self.convert_type(param))
                .collect::<Result<Vec<_>, _>>()?,
            result: self.convert_type(&result_source)?,
            source_params: source_sig.params.clone(),
            source_result: result_source,
        })
    }

    fn named_function_abi_for_arg_sources_with_expected(
        &self,
        function_name: &str,
        arg_source_tys: &[Type],
        expected_result_source: Option<&Type>,
    ) -> Result<LambdaAbiContext, CodeGenError> {
        let source_sig = self
            .function_source_sigs
            .get(function_name)
            .ok_or_else(|| CodeGenError::UndefinedFunction(function_name.to_string()))?;

        if source_sig.params.len() != arg_source_tys.len() {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "function '{}' expected {} arguments, found {}",
                function_name,
                source_sig.params.len(),
                arg_source_tys.len()
            )));
        }

        let result_source = if source_sig.type_params.is_empty() {
            source_sig
                .result
                .clone()
                .unwrap_or_else(|| Type::Named("Unit".to_string()))
        } else {
            let mut substitution = HashMap::new();
            for (param_ty, arg_ty) in source_sig.params.iter().zip(arg_source_tys.iter()) {
                Self::bind_source_type_params(
                    param_ty,
                    arg_ty,
                    &source_sig.type_params,
                    &mut substitution,
                );
            }

            let result_template = source_sig
                .result
                .as_ref()
                .cloned()
                .unwrap_or_else(|| Type::Named("Unit".to_string()));
            if let Some(expected_result_source) = expected_result_source {
                Self::bind_source_type_params(
                    &result_template,
                    expected_result_source,
                    &source_sig.type_params,
                    &mut substitution,
                );
            }
            Self::substitute_source_type_params(
                &result_template,
                &source_sig.type_params,
                &substitution,
            )
            .ok_or_else(|| {
                CodeGenError::UnsupportedFeature(format!(
                    "generic function '{}' requires a concrete result type for function value use",
                    function_name
                ))
            })?
        };

        self.source_function_abi(arg_source_tys, &result_source)
    }

    fn generate_named_function_reference_with_abi(
        &mut self,
        function_name: &str,
        abi: &LambdaAbiContext,
    ) -> Result<(), CodeGenError> {
        let source_sig = self.function_source_sigs.get(function_name).cloned();
        let target_function_name = if source_sig
            .as_ref()
            .is_some_and(|sig| !sig.type_params.is_empty())
        {
            self.ensure_generic_function_specialization_for_abi(function_name, abi)?
        } else {
            function_name.to_string()
        };
        let target_returns_unit = self
            .functions
            .get(&target_function_name)
            .is_some_and(|sig| sig.result.is_none());

        self.ensure_supported_closure_wasm_type(abi.result, "named function result")?;
        for param_ty in &abi.params {
            self.ensure_supported_closure_wasm_type(*param_ty, "named function parameter")?;
        }

        let thunk_name = format!("fnref_{}_{}", target_function_name, self.lambda_counter);
        self.lambda_counter += 1;
        let table_index = self.function_table.len();
        self.function_table.push(thunk_name.clone());

        self.output
            .push_str("    i32.const 8 ;; named function closure size\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $closure_tmp\n");
        self.output.push_str("    local.get $closure_tmp\n");
        self.output.push_str(&format!(
            "    i32.const {} ;; function table index for {}\n",
            table_index, thunk_name
        ));
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $closure_tmp\n");
        self.output
            .push_str("    i32.const 8 ;; closure byte size\n");
        self.output.push_str("    i32.store offset=4\n");
        self.output.push_str("    local.get $closure_tmp\n");

        let mut thunk_code = String::new();
        thunk_code.push_str(&format!("  (func ${}", thunk_name));
        for (idx, param_ty) in abi.params.iter().enumerate() {
            thunk_code.push_str(&format!(
                " (param $arg{} {})",
                idx,
                self.wasm_type_str(*param_ty)
            ));
        }
        thunk_code.push_str(" (param $closure i32)");
        thunk_code.push_str(&format!(" (result {})\n", self.wasm_type_str(abi.result)));
        for idx in 0..abi.params.len() {
            thunk_code.push_str(&format!("    local.get $arg{}\n", idx));
        }
        thunk_code.push_str(&format!("    call ${}\n", target_function_name));
        if target_returns_unit {
            thunk_code.push_str("    i32.const 0\n");
        }
        thunk_code.push_str("  )\n");
        self.lambda_functions.push(thunk_code);

        Ok(())
    }

    fn generate_lambda_argument(
        &mut self,
        lambda_expr: &Expr,
        params: Vec<WasmType>,
        result: WasmType,
        source_params: Vec<Type>,
        source_result: Type,
    ) -> Result<(), CodeGenError> {
        if let ExprKind::Ident(name) = &lambda_expr.kind {
            if let Some(function_name) = self.lookup_generic_function_alias(name) {
                if self.builtin_call_target(&function_name) == Some("identity") {
                    let abi = LambdaAbiContext {
                        params,
                        result,
                        source_params,
                        source_result,
                    };
                    return self.generate_identity_function_reference_with_abi(&abi);
                }
                let abi = LambdaAbiContext {
                    params,
                    result,
                    source_params,
                    source_result,
                };
                return self.generate_named_function_reference_with_abi(&function_name, &abi);
            }

            if let Some(lambda_expr) = self.lookup_deferred_lambda_alias(name) {
                return self.generate_lambda_argument(
                    &lambda_expr,
                    params,
                    result,
                    source_params,
                    source_result,
                );
            }

            if self.has_local_callable_binding(name) {
                self.emit_local_get(name);
                return Ok(());
            }

            if self.functions.contains_key(name) {
                let abi = LambdaAbiContext {
                    params,
                    result,
                    source_params,
                    source_result,
                };
                return self.generate_named_function_reference_with_abi(name, &abi);
            }
        }

        if matches!(&lambda_expr.kind, ExprKind::Ident(name) if self.builtin_call_target(name) == Some("identity"))
        {
            let abi = LambdaAbiContext {
                params,
                result,
                source_params,
                source_result,
            };
            return self.generate_identity_function_reference_with_abi(&abi);
        }

        let expected_source =
            Type::Function(source_params.clone(), Box::new(source_result.clone()));
        self.lambda_abi_stack.push(LambdaAbiContext {
            params,
            result,
            source_params,
            source_result,
        });
        let result = if matches!(&lambda_expr.kind, ExprKind::Then(_) | ExprKind::Match(_)) {
            self.generate_expr_with_expected_source(lambda_expr, &expected_source)
        } else {
            self.generate_expr(lambda_expr)
        };
        self.lambda_abi_stack.pop();
        result
    }

    fn generate_map_call(&mut self, call: &CallExpr) -> Result<(), CodeGenError> {
        if call.args.len() != 2 {
            return Err(CodeGenError::UnsupportedFeature(
                "map expects container and mapper arguments".to_string(),
            ));
        }

        let item_source_ty = self.iteration_item_source_type(call, "map")?;
        let item_ty = self.convert_type(&item_source_ty)?;
        let result_source_ty = self
            .infer_map_result_source_type(call)
            .unwrap_or_else(|| item_source_ty.clone());
        let result_ty = self.convert_type(&result_source_ty)?;
        self.ensure_supported_closure_wasm_type(item_ty, "map input")?;
        self.ensure_supported_closure_wasm_type(result_ty, "map mapper result")?;

        match self.iteration_input_kind(call, "map")? {
            IterationInputKind::Option => self.generate_option_map_call(
                call,
                &item_source_ty,
                item_ty,
                result_source_ty,
                result_ty,
            ),
            IterationInputKind::Range => self.generate_range_map_call(
                call,
                &item_source_ty,
                item_ty,
                result_source_ty,
                result_ty,
            ),
            IterationInputKind::List | IterationInputKind::Unknown => self.generate_list_map_call(
                call,
                &item_source_ty,
                item_ty,
                result_source_ty,
                result_ty,
            ),
        }
    }

    fn generate_list_map_call(
        &mut self,
        call: &CallExpr,
        item_source_ty: &Type,
        item_ty: WasmType,
        result_source_ty: Type,
        result_ty: WasmType,
    ) -> Result<(), CodeGenError> {
        let result_size = self.wasm_type_size(result_ty);
        self.output.push_str("    ;; map(list, mapper)\n");
        self.generate_expr(&call.args[0])?;
        self.output.push_str("    local.set $iter_list\n");
        self.generate_lambda_argument(
            &call.args[1],
            vec![item_ty],
            result_ty,
            vec![item_source_ty.clone()],
            result_source_ty,
        )?;
        self.output.push_str("    local.set $iter_func\n");

        self.output.push_str("    local.get $iter_list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $iter_len\n");

        self.output.push_str("    local.get $iter_len\n");
        self.output
            .push_str(&format!("    i32.const {}\n", result_size));
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $iter_out\n");

        self.store_iter_out_header("iter_len")?;
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $iter_index\n");

        self.output.push_str("    (loop $map_loop\n");
        self.output.push_str("      local.get $iter_index\n");
        self.output.push_str("      local.get $iter_len\n");
        self.output.push_str("      i32.lt_u\n");
        self.output.push_str("      (if\n");
        self.output.push_str("        (then\n");
        self.store_current_iter_output_address("iter_index", result_ty)?;
        self.emit_current_iter_value(item_ty)?;
        self.emit_iter_func_call(&[item_ty], result_ty, "          ");
        self.output.push_str(&format!(
            "          {}\n",
            self.wasm_store_op_for_wasm_type(result_ty)
        ));
        self.increment_local("iter_index")?;
        self.output.push_str("          br $map_loop\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $iter_out\n");

        Ok(())
    }

    fn generate_option_map_call(
        &mut self,
        call: &CallExpr,
        item_source_ty: &Type,
        item_ty: WasmType,
        result_source_ty: Type,
        result_ty: WasmType,
    ) -> Result<(), CodeGenError> {
        self.output.push_str("    ;; map(option, mapper)\n");
        self.generate_expr(&call.args[0])?;
        self.output.push_str("    local.set $match_tmp\n");
        self.generate_lambda_argument(
            &call.args[1],
            vec![item_ty],
            result_ty,
            vec![item_source_ty.clone()],
            result_source_ty,
        )?;
        self.output.push_str("    local.set $iter_func\n");

        self.output.push_str("    local.get $match_tmp\n");
        self.output.push_str("    i32.load ;; load Option tag\n");
        self.output.push_str("    i32.const 1 ;; Some tag\n");
        self.output.push_str("    i32.eq\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        local.get $match_tmp\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str(&format!(
            "        {} ;; load Option payload\n",
            self.wasm_load_op_for_wasm_type(item_ty)
        ));
        self.emit_iter_func_call(&[item_ty], result_ty, "        ");
        self.generate_variant_from_stack("Some", 1, result_ty)?;
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.generate_none_value_with_temp("option_value_tmp");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");

        Ok(())
    }

    fn generate_filter_call(&mut self, call: &CallExpr) -> Result<(), CodeGenError> {
        if call.args.len() != 2 {
            return Err(CodeGenError::UnsupportedFeature(
                "filter expects container and predicate arguments".to_string(),
            ));
        }

        let item_source_ty = self.iteration_item_source_type(call, "filter")?;
        let item_ty = self.convert_type(&item_source_ty)?;
        self.ensure_supported_closure_wasm_type(item_ty, "filter input")?;

        match self.iteration_input_kind(call, "filter")? {
            IterationInputKind::Option => {
                self.generate_option_filter_call(call, &item_source_ty, item_ty)
            }
            IterationInputKind::Range => {
                self.generate_range_filter_call(call, &item_source_ty, item_ty)
            }
            IterationInputKind::List | IterationInputKind::Unknown => {
                self.generate_list_filter_call(call, &item_source_ty, item_ty)
            }
        }
    }

    fn generate_list_filter_call(
        &mut self,
        call: &CallExpr,
        item_source_ty: &Type,
        item_ty: WasmType,
    ) -> Result<(), CodeGenError> {
        let item_size = self.wasm_type_size(item_ty);
        let value_local = self.iter_value_local(item_ty);
        self.output.push_str("    ;; filter(list, predicate)\n");
        self.generate_expr(&call.args[0])?;
        self.output.push_str("    local.set $iter_list\n");
        self.generate_lambda_argument(
            &call.args[1],
            vec![item_ty],
            WasmType::I32,
            vec![item_source_ty.clone()],
            Type::Named("Boolean".to_string()),
        )?;
        self.output.push_str("    local.set $iter_func\n");

        self.output.push_str("    local.get $iter_list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $iter_len\n");

        self.output.push_str("    local.get $iter_len\n");
        self.output
            .push_str(&format!("    i32.const {}\n", item_size));
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $iter_out\n");

        self.output.push_str("    local.get $iter_out\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $iter_out\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $iter_len\n");
        self.output.push_str("    i32.store\n");

        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $iter_index\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $iter_out_index\n");

        self.output.push_str("    (loop $filter_loop\n");
        self.output.push_str("      local.get $iter_index\n");
        self.output.push_str("      local.get $iter_len\n");
        self.output.push_str("      i32.lt_u\n");
        self.output.push_str("      (if\n");
        self.output.push_str("        (then\n");
        self.load_current_iter_value(item_ty)?;
        self.output
            .push_str(&format!("          local.get ${}\n", value_local));
        self.emit_iter_func_call(&[item_ty], WasmType::I32, "          ");
        self.output.push_str("          local.set $iter_result\n");
        self.output.push_str("          local.get $iter_result\n");
        self.output.push_str("          (if\n");
        self.output.push_str("            (then\n");
        self.store_current_iter_output_address("iter_out_index", item_ty)?;
        self.output
            .push_str(&format!("              local.get ${}\n", value_local));
        self.output.push_str(&format!(
            "              {}\n",
            self.wasm_store_op_for_wasm_type(item_ty)
        ));
        self.increment_local("iter_out_index")?;
        self.output.push_str("            )\n");
        self.output.push_str("          )\n");
        self.increment_local("iter_index")?;
        self.output.push_str("          br $filter_loop\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");

        self.output.push_str("    local.get $iter_out\n");
        self.output.push_str("    local.get $iter_out_index\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $iter_out\n");

        Ok(())
    }

    fn generate_option_filter_call(
        &mut self,
        call: &CallExpr,
        item_source_ty: &Type,
        item_ty: WasmType,
    ) -> Result<(), CodeGenError> {
        self.output.push_str("    ;; filter(option, predicate)\n");
        self.generate_expr(&call.args[0])?;
        self.output.push_str("    local.set $match_tmp\n");
        self.generate_lambda_argument(
            &call.args[1],
            vec![item_ty],
            WasmType::I32,
            vec![item_source_ty.clone()],
            Type::Named("Boolean".to_string()),
        )?;
        self.output.push_str("    local.set $iter_func\n");

        self.output.push_str("    local.get $match_tmp\n");
        self.output.push_str("    i32.load ;; load Option tag\n");
        self.output.push_str("    i32.const 1 ;; Some tag\n");
        self.output.push_str("    i32.eq\n");
        self.output.push_str("    (if (result i32)\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        local.get $match_tmp\n");
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str(&format!(
            "        {} ;; load Option payload\n",
            self.wasm_load_op_for_wasm_type(item_ty)
        ));
        self.emit_iter_func_call(&[item_ty], WasmType::I32, "        ");
        self.output.push_str("        (if (result i32)\n");
        self.output.push_str("          (then\n");
        self.output.push_str("            local.get $match_tmp\n");
        self.output.push_str("          )\n");
        self.output.push_str("          (else\n");
        self.generate_none_value_with_temp("option_value_tmp");
        self.output.push_str("          )\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output.push_str("        local.get $match_tmp\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");

        Ok(())
    }

    fn generate_fold_call(&mut self, call: &CallExpr) -> Result<(), CodeGenError> {
        if call.args.len() != 3 {
            return Err(CodeGenError::UnsupportedFeature(
                "fold expects list, initial, and reducer arguments".to_string(),
            ));
        }
        let input_kind = self.iteration_input_kind(call, "fold")?;
        if matches!(input_kind, IterationInputKind::Option) {
            return Err(CodeGenError::UnsupportedFeature(
                "fold code generation currently supports List and Range inputs, found Option"
                    .to_string(),
            ));
        }
        let item_source_ty = self.iteration_item_source_type(call, "fold")?;
        let item_ty = self.convert_type(&item_source_ty)?;
        let acc_source_ty = self.infer_expr_source_type(&call.args[1]).ok_or_else(|| {
            CodeGenError::UnsupportedFeature(
                "fold accumulator requires an inferable source type; add an annotation or concrete initial value"
                    .to_string(),
            )
        })?;
        let acc_ty = self.convert_type(&acc_source_ty)?;
        self.ensure_supported_closure_wasm_type(item_ty, "fold input item")?;
        self.ensure_supported_closure_wasm_type(acc_ty, "fold accumulator")?;

        if matches!(input_kind, IterationInputKind::Range) {
            return self.generate_range_fold_call(
                call,
                &item_source_ty,
                item_ty,
                acc_source_ty,
                acc_ty,
            );
        }

        self.output
            .push_str("    ;; fold(list, initial, reducer)\n");
        self.generate_expr(&call.args[0])?;
        self.output.push_str("    local.set $iter_list\n");
        self.generate_expr(&call.args[1])?;
        self.output
            .push_str(&format!("    local.set ${}\n", self.iter_acc_local(acc_ty)));
        self.generate_lambda_argument(
            &call.args[2],
            vec![acc_ty, item_ty],
            acc_ty,
            vec![acc_source_ty.clone(), item_source_ty.clone()],
            acc_source_ty.clone(),
        )?;
        self.output.push_str("    local.set $iter_func\n");

        self.output.push_str("    local.get $iter_list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $iter_len\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $iter_index\n");

        // An in-place reducer that allocates nothing leaves nothing for an
        // iteration exit to reclaim.
        let mut lifetime = self.begin_scope_lifetime_if(self.inline_callback_may_allocate(
            &call.args[2],
            &[acc_source_ty.clone(), item_source_ty.clone()],
        ));
        // These values may exist only in compiler temporaries (an inline input
        // or reducer need not have a source binding). Their outer graphs can
        // acquire newly allocated children during a callback, so preserving
        // just the accumulator would reclaim still-reachable array elements or
        // captured state at the iteration checkpoint.
        lifetime.roots.extend([
            (
                "iter_list".into(),
                Type::Generic("List".into(), vec![item_source_ty.clone()]),
            ),
            (
                "iter_func".into(),
                Type::Function(
                    vec![acc_source_ty.clone(), item_source_ty],
                    Box::new(acc_source_ty.clone()),
                ),
            ),
            (self.iter_acc_local(acc_ty).into(), acc_source_ty.clone()),
        ]);
        self.output.push_str("    (loop $fold_loop\n");
        self.output.push_str("      local.get $iter_index\n");
        self.output.push_str("      local.get $iter_len\n");
        self.output.push_str("      i32.lt_u\n");
        self.output.push_str("      (if\n");
        self.output.push_str("        (then\n");
        self.output.push_str(&format!(
            "          local.get ${}\n",
            self.iter_acc_local(acc_ty)
        ));
        self.emit_current_iter_value(item_ty)?;
        self.emit_iter_func_call(&[acc_ty, item_ty], acc_ty, "          ");
        self.output.push_str(&format!(
            "          local.set ${}\n",
            self.iter_acc_local(acc_ty)
        ));
        self.end_scope_lifetime(&lifetime, None)?;
        self.increment_local("iter_index")?;
        self.output.push_str("          br $fold_loop\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output
            .push_str(&format!("    local.get ${}\n", self.iter_acc_local(acc_ty)));

        Ok(())
    }

    fn emit_range_loop_setup(&mut self) {
        self.output.push_str("    local.get $iter_list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $iter_value\n");
        self.output.push_str("    local.get $iter_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.get $iter_value\n");
        self.output.push_str("    i32.sub\n");
        self.output.push_str("    local.tee $iter_len\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    i32.lt_s\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("        local.set $iter_len\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $iter_index\n");
    }

    fn generate_range_map_call(
        &mut self,
        call: &CallExpr,
        item_source_ty: &Type,
        item_ty: WasmType,
        result_source_ty: Type,
        result_ty: WasmType,
    ) -> Result<(), CodeGenError> {
        let result_size = self.wasm_type_size(result_ty);
        self.output.push_str("    ;; map(range, mapper)\n");
        self.generate_expr(&call.args[0])?;
        self.output.push_str("    local.set $iter_list\n");
        self.generate_lambda_argument(
            &call.args[1],
            vec![item_ty],
            result_ty,
            vec![item_source_ty.clone()],
            result_source_ty,
        )?;
        self.output.push_str("    local.set $iter_func\n");

        self.emit_range_loop_setup();

        self.output.push_str("    local.get $iter_len\n");
        self.output
            .push_str(&format!("    i32.const {}\n", result_size));
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $iter_out\n");

        self.store_iter_out_header("iter_len")?;

        self.output.push_str("    (loop $map_loop\n");
        self.output.push_str("      local.get $iter_index\n");
        self.output.push_str("      local.get $iter_len\n");
        self.output.push_str("      i32.lt_u\n");
        self.output.push_str("      (if\n");
        self.output.push_str("        (then\n");
        self.store_current_iter_output_address("iter_index", result_ty)?;
        self.output.push_str("          local.get $iter_value\n");
        self.emit_iter_func_call(&[item_ty], result_ty, "          ");
        self.output.push_str(&format!(
            "          {}\n",
            self.wasm_store_op_for_wasm_type(result_ty)
        ));
        self.increment_local("iter_index")?;
        self.increment_local("iter_value")?;
        self.output.push_str("          br $map_loop\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $iter_out\n");

        Ok(())
    }

    fn generate_range_filter_call(
        &mut self,
        call: &CallExpr,
        item_source_ty: &Type,
        item_ty: WasmType,
    ) -> Result<(), CodeGenError> {
        let item_size = self.wasm_type_size(item_ty);
        self.output.push_str("    ;; filter(range, predicate)\n");
        self.generate_expr(&call.args[0])?;
        self.output.push_str("    local.set $iter_list\n");
        self.generate_lambda_argument(
            &call.args[1],
            vec![item_ty],
            WasmType::I32,
            vec![item_source_ty.clone()],
            Type::Named("Boolean".to_string()),
        )?;
        self.output.push_str("    local.set $iter_func\n");

        self.emit_range_loop_setup();

        self.output.push_str("    local.get $iter_len\n");
        self.output
            .push_str(&format!("    i32.const {}\n", item_size));
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $iter_out\n");

        self.output.push_str("    local.get $iter_out\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $iter_out\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $iter_len\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    local.set $iter_out_index\n");

        self.output.push_str("    (loop $filter_loop\n");
        self.output.push_str("      local.get $iter_index\n");
        self.output.push_str("      local.get $iter_len\n");
        self.output.push_str("      i32.lt_u\n");
        self.output.push_str("      (if\n");
        self.output.push_str("        (then\n");
        self.output.push_str("          local.get $iter_value\n");
        self.emit_iter_func_call(&[item_ty], WasmType::I32, "          ");
        self.output.push_str("          local.set $iter_result\n");
        self.output.push_str("          local.get $iter_result\n");
        self.output.push_str("          (if\n");
        self.output.push_str("            (then\n");
        self.store_current_iter_output_address("iter_out_index", item_ty)?;
        self.output
            .push_str("              local.get $iter_value\n");
        self.output.push_str(&format!(
            "              {}\n",
            self.wasm_store_op_for_wasm_type(item_ty)
        ));
        self.increment_local("iter_out_index")?;
        self.output.push_str("            )\n");
        self.output.push_str("          )\n");
        self.increment_local("iter_index")?;
        self.increment_local("iter_value")?;
        self.output.push_str("          br $filter_loop\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");

        self.output.push_str("    local.get $iter_out\n");
        self.output.push_str("    local.get $iter_out_index\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $iter_out\n");

        Ok(())
    }

    fn generate_range_fold_call(
        &mut self,
        call: &CallExpr,
        item_source_ty: &Type,
        item_ty: WasmType,
        acc_source_ty: Type,
        acc_ty: WasmType,
    ) -> Result<(), CodeGenError> {
        self.output
            .push_str("    ;; fold(range, initial, reducer)\n");
        self.generate_expr(&call.args[0])?;
        self.output.push_str("    local.set $iter_list\n");
        self.generate_expr(&call.args[1])?;
        self.output
            .push_str(&format!("    local.set ${}\n", self.iter_acc_local(acc_ty)));
        self.generate_lambda_argument(
            &call.args[2],
            vec![acc_ty, item_ty],
            acc_ty,
            vec![acc_source_ty.clone(), item_source_ty.clone()],
            acc_source_ty,
        )?;
        self.output.push_str("    local.set $iter_func\n");

        self.emit_range_loop_setup();

        self.output.push_str("    (loop $fold_loop\n");
        self.output.push_str("      local.get $iter_index\n");
        self.output.push_str("      local.get $iter_len\n");
        self.output.push_str("      i32.lt_u\n");
        self.output.push_str("      (if\n");
        self.output.push_str("        (then\n");
        self.output.push_str(&format!(
            "          local.get ${}\n",
            self.iter_acc_local(acc_ty)
        ));
        self.output.push_str("          local.get $iter_value\n");
        self.emit_iter_func_call(&[acc_ty, item_ty], acc_ty, "          ");
        self.output.push_str(&format!(
            "          local.set ${}\n",
            self.iter_acc_local(acc_ty)
        ));
        self.increment_local("iter_index")?;
        self.increment_local("iter_value")?;
        self.output.push_str("          br $fold_loop\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output
            .push_str(&format!("    local.get ${}\n", self.iter_acc_local(acc_ty)));

        Ok(())
    }

    fn iteration_input_kind(
        &self,
        call: &CallExpr,
        function_name: &str,
    ) -> Result<IterationInputKind, CodeGenError> {
        if let Some(source_ty) = self.infer_expr_source_type(&call.args[0]) {
            match source_ty {
                Type::Generic(ref name, _) if name == "List" => Ok(IterationInputKind::List),
                Type::Generic(ref name, _) if name == "Option" => Ok(IterationInputKind::Option),
                Type::Generic(ref name, _) if name == "Range" => Ok(IterationInputKind::Range),
                _ => Err(CodeGenError::UnsupportedFeature(format!(
                    "{} code generation currently supports List, Option, and Range inputs, found {}",
                    function_name, source_ty
                ))),
            }
        } else {
            Ok(IterationInputKind::Unknown)
        }
    }

    fn iteration_item_source_type(
        &self,
        call: &CallExpr,
        function_name: &str,
    ) -> Result<Type, CodeGenError> {
        self.container_item_source_type(&call.args[0], "List")
            .or_else(|| self.container_item_source_type(&call.args[0], "Option"))
            .or_else(|| self.container_item_source_type(&call.args[0], "Range"))
            .ok_or_else(|| {
                CodeGenError::UnsupportedFeature(format!(
                    "{} code generation requires a known List, Option, or Range item type",
                    function_name
                ))
            })
    }

    fn ensure_supported_closure_wasm_type(
        &self,
        ty: WasmType,
        context: &str,
    ) -> Result<(), CodeGenError> {
        if matches!(ty, WasmType::I32 | WasmType::I64 | WasmType::F64) {
            return Ok(());
        }

        Err(CodeGenError::UnsupportedFeature(format!(
            "{} code generation currently supports i32, i64, and f64 closure values, found {}",
            context,
            self.wasm_type_str(ty)
        )))
    }

    fn generate_none_value_with_temp(&mut self, temp_local: &str) {
        self.output.push_str("        ;; None literal\n");
        self.output.push_str("        i32.const 8\n");
        self.output.push_str("        call $allocate\n");
        self.output
            .push_str(&format!("        local.tee ${}\n", temp_local));
        self.output.push_str("        i32.const 0\n");
        self.output.push_str("        i32.store\n");
        self.output
            .push_str(&format!("        local.get ${}\n", temp_local));
    }

    fn store_iter_out_header(&mut self, len_local: &str) -> Result<(), CodeGenError> {
        self.output.push_str("    local.get $iter_out\n");
        self.output
            .push_str(&format!("    local.get ${}\n", len_local));
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $iter_out\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output
            .push_str(&format!("    local.get ${}\n", len_local));
        self.output.push_str("    i32.store\n");
        Ok(())
    }

    fn load_current_iter_value(&mut self, ty: WasmType) -> Result<(), CodeGenError> {
        self.emit_current_iter_value(ty)?;
        self.output.push_str(&format!(
            "          local.set ${}\n",
            self.iter_value_local(ty)
        ));
        Ok(())
    }

    fn emit_current_iter_value(&mut self, ty: WasmType) -> Result<(), CodeGenError> {
        let element_size = self.wasm_type_size(ty);
        self.output.push_str("          local.get $iter_list\n");
        self.output.push_str("          i32.const 8\n");
        self.output.push_str("          i32.add\n");
        self.output.push_str("          local.get $iter_index\n");
        self.output
            .push_str(&format!("          i32.const {}\n", element_size));
        self.output.push_str("          i32.mul\n");
        self.output.push_str("          i32.add\n");
        self.output.push_str(&format!(
            "          {}\n",
            self.wasm_load_op_for_wasm_type(ty)
        ));
        Ok(())
    }

    fn store_current_iter_output_address(
        &mut self,
        index_local: &str,
        ty: WasmType,
    ) -> Result<(), CodeGenError> {
        let element_size = self.wasm_type_size(ty);
        self.output.push_str("          local.get $iter_out\n");
        self.output.push_str("          i32.const 8\n");
        self.output.push_str("          i32.add\n");
        self.output
            .push_str(&format!("          local.get ${}\n", index_local));
        self.output
            .push_str(&format!("          i32.const {}\n", element_size));
        self.output.push_str("          i32.mul\n");
        self.output.push_str("          i32.add\n");
        Ok(())
    }

    fn int_literal_source_type(value: i64) -> Type {
        if i32::try_from(value).is_ok() {
            Type::Named("Int32".to_string())
        } else {
            Type::Named("Int64".to_string())
        }
    }

    fn int_literal_wasm_type(value: i64) -> WasmType {
        if i32::try_from(value).is_ok() {
            WasmType::I32
        } else {
            WasmType::I64
        }
    }

    fn iter_value_local(&self, ty: WasmType) -> &'static str {
        match ty {
            WasmType::I64 => "iter_value_i64",
            WasmType::F64 => "iter_value_f64",
            _ => "iter_value",
        }
    }

    fn iter_acc_local(&self, ty: WasmType) -> &'static str {
        match ty {
            WasmType::I64 => "iter_acc_i64",
            WasmType::F64 => "iter_acc_f64",
            _ => "iter_acc",
        }
    }

    fn increment_local(&mut self, name: &str) -> Result<(), CodeGenError> {
        self.output
            .push_str(&format!("          local.get ${}\n", name));
        self.output.push_str("          i32.const 1\n");
        self.output.push_str("          i32.add\n");
        self.output
            .push_str(&format!("          local.set ${}\n", name));
        Ok(())
    }

    fn infer_expr_type(&self, expr: &Expr) -> Result<WasmType, CodeGenError> {
        // The checker's recorded type for this exact node is the single source
        // of truth; a miss (no table, dummy id, no fact, generic, or no Wasm
        // ABI) falls through to the legacy inference below.
        if let Some(wasm) = self
            .checked_expr_source_type(expr)
            .and_then(|ty| self.convert_type(&ty).ok())
        {
            return Ok(wasm);
        }
        match &expr.kind {
            ExprKind::IntLit(value) => Ok(Self::int_literal_wasm_type(*value)),
            ExprKind::FloatLit(_) => Ok(WasmType::F64),
            ExprKind::BoolLit(_) => Ok(WasmType::I32),
            ExprKind::Unit => Ok(WasmType::I32),
            ExprKind::Ident(name) => {
                if let Some(ty) = self.lookup_local_abi_type(name)? {
                    Ok(ty)
                } else if self.has_active_local_binding(name) {
                    Err(CodeGenError::UnsupportedFeature(format!(
                        "missing Wasm ABI metadata for local '{}'",
                        name
                    )))
                } else if self.functions.contains_key(name)
                    || self.function_source_sigs.contains_key(name)
                    || self.lookup_generic_function_alias(name).is_some()
                    || self.lookup_deferred_lambda_alias(name).is_some()
                    || self.builtin_call_target(name).is_some()
                {
                    // A function used as a value is a table index. The
                    // generic prelude functions are not in `functions`.
                    Ok(WasmType::I32)
                } else {
                    Err(CodeGenError::CannotInferType(format!(
                        "cannot determine the type of '{}'",
                        name
                    )))
                }
            }
            ExprKind::FieldAccess(object, field) => self.infer_field_access_type(object, field),
            ExprKind::Binary(binary) => self.infer_binary_expr_type(binary),
            ExprKind::Unary(unary) => self.infer_unary_expr_type(unary),
            ExprKind::Cast(cast) => self.convert_type(&cast.target),
            ExprKind::Then(then) => self.infer_then_result_type(then),
            ExprKind::Match(match_expr) => self.infer_match_result_type(match_expr),
            ExprKind::Block(block) => self.infer_block_result_type(block),
            ExprKind::With(with) => {
                if let Some(source_ty) = self.infer_expr_source_type(expr) {
                    return self.convert_type(&source_ty);
                }
                self.infer_block_result_type(&with.body)
            }
            ExprKind::Call(call) => {
                if let Some(lowered) = self.lower_index_call(call, None)? {
                    if let Some(source_ty) = self.infer_index_getter_source_type(&lowered, None) {
                        return self.convert_type(&source_ty);
                    }
                    // The get function is known here, so its declared result
                    // decides the type. Never guess one for an index access.
                    let ExprKind::Ident(name) = &lowered.function.kind else {
                        return Err(CodeGenError::InvalidCheckedIr(
                            "an index get call must name its function".to_string(),
                        ));
                    };
                    let sig = self
                        .functions
                        .get(name)
                        .ok_or_else(|| CodeGenError::UndefinedFunction(name.clone()))?;
                    return sig.result.ok_or_else(|| {
                        CodeGenError::CannotInferType(format!(
                            "the index get function '{name}' has no result type"
                        ))
                    });
                }

                if let Some(source_ty) = self.infer_expr_source_type(expr) {
                    return self.convert_type(&source_ty);
                }

                if let ExprKind::Ident(name) = &call.function.kind {
                    if let Some(sig) = self.functions.get(name) {
                        return Ok(sig.result.unwrap_or(WasmType::I32));
                    }
                }
                if matches!(call.function.kind, ExprKind::VariantRef(_)) {
                    // A variant constructor yields a pointer to the variant.
                    return Ok(WasmType::I32);
                }
                Err(CodeGenError::CannotInferType(
                    "cannot determine the result type of this call".to_string(),
                ))
            }
            ExprKind::Pipe(pipe) => match &pipe.target {
                PipeTarget::Ident(name) => {
                    if let Some(source_ty) = self.infer_expr_source_type(expr) {
                        return self.convert_type(&source_ty);
                    }

                    if let Some(sig) = self.functions.get(name) {
                        Ok(sig.result.unwrap_or(WasmType::I32))
                    } else {
                        Err(CodeGenError::CannotInferType(format!(
                            "cannot determine the result type of piping into '{}'",
                            name
                        )))
                    }
                }
                PipeTarget::Expr(target) => {
                    if let Some(source_ty) = self.infer_expr_source_type(expr) {
                        return self.convert_type(&source_ty);
                    }

                    if let ExprKind::Ident(name) = &target.kind {
                        if let Some(sig) = self.functions.get(name) {
                            return Ok(sig.result.unwrap_or(WasmType::I32));
                        }
                    }
                    Err(CodeGenError::CannotInferType(
                        "cannot determine the result type of this pipe".to_string(),
                    ))
                }
            },
            ExprKind::WithLifetime(with_lifetime) => self.infer_block_result_type(&with_lifetime.body),
            ExprKind::Await(_) | ExprKind::Spawn(_) => Err(CodeGenError::UnsupportedFeature(
                "async await/spawn operations are experimental and outside the v0.0.1 codegen surface"
                    .to_string(),
            )),
            // Every remaining form is a pointer (strings, records, lists, ranges,
            // arrays, closures, variants), a character, a unit, or never
            // produces a value, so it uses the i32 ABI.
            ExprKind::StringLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::VariantRef(_)
            | ExprKind::RecordLit(_)
            | ExprKind::Clone(_)
            | ExprKind::Freeze(_)
            | ExprKind::PrototypeClone(_)
            | ExprKind::ListLit(_)
            | ExprKind::RangeLit(_)
            | ExprKind::ArrayLit(_)
            | ExprKind::Lambda(_)
            | ExprKind::While(_)
            | ExprKind::Break
            | ExprKind::Continue
            | ExprKind::Return(_) => Ok(WasmType::I32),
        }
    }

    fn infer_expr_source_type_for_abi(&self, expr: &Expr) -> Result<Type, CodeGenError> {
        if let Some(source_ty) = self.infer_expr_source_type(expr) {
            return Ok(source_ty);
        }

        match self.infer_expr_type(expr)? {
            WasmType::F64 => Ok(Type::Named("Float64".to_string())),
            WasmType::I64 => Ok(Type::Named("Int64".to_string())),
            WasmType::F32 => Ok(Type::Named("Float32".to_string())),
            WasmType::I32 => Ok(Type::Named("Int32".to_string())),
        }
    }

    fn infer_expr_source_type(&self, expr: &Expr) -> Option<Type> {
        if let Some(ty) = self.checked_expr_source_type(expr) {
            return Some(ty);
        }
        match &expr.kind {
            ExprKind::IntLit(value) => Some(Self::int_literal_source_type(*value)),
            ExprKind::FloatLit(_) => Some(Type::Named("Float64".to_string())),
            ExprKind::BoolLit(_) => Some(Type::Named("Boolean".to_string())),
            ExprKind::CharLit(_) => Some(Type::Named("Char".to_string())),
            ExprKind::StringLit(_) => Some(Type::Named("String".to_string())),
            ExprKind::Unit | ExprKind::While(_) => Some(Type::Named("Unit".to_string())),
            ExprKind::Ident(name) => self.lookup_visible_value_source_type(name).or_else(|| {
                if let Some(function_name) = self.lookup_generic_function_alias(name) {
                    return self.named_function_source_type(&function_name);
                }
                if let Some(callable) = self.lookup_deferred_lambda_alias(name) {
                    return self.infer_expr_source_type(&callable);
                }
                if self.has_active_local_binding(name) {
                    None
                } else {
                    self.named_function_source_type(name)
                }
            }),
            ExprKind::RecordLit(record) => self.infer_record_lit_source_type(record),
            ExprKind::Clone(clone) => self.infer_expr_source_type(&clone.base),
            ExprKind::Freeze(inner) => self.infer_expr_source_type(inner),
            ExprKind::Binary(binary) => match binary.op {
                BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
                | BinaryOp::And
                | BinaryOp::Or => Some(Type::Named("Boolean".to_string())),
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                    if binary.op == BinaryOp::Add && self.is_string_concat(binary) {
                        return Some(Type::Named("String".to_string()));
                    }

                    match self.infer_binary_expr_type(binary) {
                        Ok(WasmType::F64) => Some(Type::Named("Float64".to_string())),
                        Ok(WasmType::I64) => Some(Type::Named("Int64".to_string())),
                        Ok(_) => Some(Type::Named("Int32".to_string())),
                        Err(_) => None,
                    }
                }
            },
            ExprKind::Unary(unary) => match unary.op {
                UnaryOp::Not => Some(Type::Named("Boolean".to_string())),
                UnaryOp::Neg => self.infer_expr_source_type(&unary.expr),
            },
            ExprKind::Cast(cast) => Some(cast.target.clone()),
            ExprKind::FieldAccess(object, field) => {
                self.infer_field_access_source_type(object, field)
            }
            ExprKind::ListLit(items) => self
                .infer_collection_element_source_type(items)
                .map(|ty| Type::Generic("List".to_string(), vec![ty])),
            ExprKind::RangeLit(_) => Some(Type::Generic(
                "Range".to_string(),
                vec![Type::Named("Int32".to_string())],
            )),
            ExprKind::ArrayLit(items) => self
                .infer_collection_element_source_type(items)
                .map(|ty| Type::Generic("Array".to_string(), vec![ty])),
            ExprKind::Then(then) => self.infer_then_source_type(then),
            ExprKind::Match(match_expr) => {
                self.infer_match_source_type_with_bindings(match_expr, &HashMap::new())
            }
            ExprKind::Block(block) => self.infer_block_source_type(block),
            ExprKind::With(with) => {
                let bindings = self.context_source_bindings(with, &HashMap::new());
                self.infer_block_source_type_with_bindings(&with.body, &bindings)
            }
            ExprKind::Lambda(lambda) => {
                let params = lambda
                    .params
                    .iter()
                    .map(|param| param.type_annotation.clone())
                    .collect::<Option<Vec<_>>>()?;
                let bindings = lambda
                    .params
                    .iter()
                    .zip(params.iter())
                    .map(|(param, ty)| (param.name.clone(), ty.clone()))
                    .collect::<HashMap<_, _>>();
                let return_ty =
                    self.infer_expr_source_type_with_bindings(&lambda.body, &bindings)?;
                Some(Type::Function(params, Box::new(return_ty)))
            }
            ExprKind::Call(call) => {
                if let Ok(Some(lowered)) = self.lower_index_call(call, None) {
                    return self.infer_index_getter_source_type(&lowered, None);
                }

                if let ExprKind::Lambda(lambda) = &call.function.kind {
                    let arg_types = call
                        .args
                        .iter()
                        .map(|arg| self.infer_expr_source_type(arg))
                        .collect::<Option<Vec<_>>>()?;
                    if arg_types.len() != lambda.params.len() {
                        return None;
                    }
                    let bindings = lambda
                        .params
                        .iter()
                        .zip(arg_types)
                        .map(|(param, ty)| {
                            (
                                param.name.clone(),
                                param.type_annotation.clone().unwrap_or(ty),
                            )
                        })
                        .collect();
                    return self.infer_expr_source_type_with_bindings(&lambda.body, &bindings);
                }
                if let ExprKind::VariantRef(path) = &call.function.kind {
                    if path.builtin() == Some(BuiltinVariant::OptionSome) {
                        return match call.args.as_slice() {
                            [inner] => self
                                .infer_expr_source_type(inner)
                                .map(|ty| Type::Generic("Option".to_string(), vec![ty])),
                            _ => None,
                        };
                    }
                    if path.builtin().is_some() {
                        return None;
                    }
                    return self
                        .enums
                        .contains_key(&path.enum_name)
                        .then(|| Type::Named(path.enum_name.clone()));
                }

                if let ExprKind::Ident(name) = &call.function.kind {
                    if let Some(Type::Function(params, return_ty)) =
                        self.lookup_active_local_source_type(name)
                    {
                        if params.len() == call.args.len() {
                            return Some(*return_ty);
                        }
                    }
                    let arg_tys = call
                        .args
                        .iter()
                        .map(|arg| self.infer_expr_source_type(arg))
                        .collect::<Option<Vec<_>>>();
                    if let Some(arg_tys) = arg_tys.as_deref() {
                        if let Some(return_ty) =
                            self.infer_active_callable_alias_return_source_type(name, arg_tys)
                        {
                            return Some(return_ty);
                        }
                        if self.has_active_local_binding(name) {
                            return None;
                        }
                        if let Some(receiver_ty) = arg_tys.first() {
                            if let Some(return_ty) = self
                                .infer_applicable_receiver_method_return_source_type(
                                    name,
                                    receiver_ty,
                                    arg_tys,
                                )
                            {
                                return Some(return_ty);
                            }
                        }
                    }
                    if matches!(name.as_str(), "display" | "print" | "println") {
                        return match name.as_str() {
                            "display" => Some(Type::Named("String".to_string())),
                            "print" | "println" => Some(Type::Named("Unit".to_string())),
                            _ => unreachable!(),
                        };
                    }
                    let arg_exprs = call.args.iter().map(|arg| arg.as_ref()).collect::<Vec<_>>();
                    if self.can_infer_named_function_call_source_type(name, false) {
                        if let Some(return_ty) =
                            self.infer_function_call_source_type(name, &arg_exprs)
                        {
                            return Some(return_ty);
                        }
                    }

                    let arg_tys = call
                        .args
                        .iter()
                        .map(|arg| self.infer_expr_source_type(arg))
                        .collect::<Option<Vec<_>>>()?;
                    if let Some(return_ty) =
                        self.infer_named_callable_return_source_type(name, &arg_tys)
                    {
                        return Some(return_ty);
                    }

                    if let Some(receiver_ty) = arg_tys.first() {
                        if let Ok(Some(target_name)) =
                            self.resolve_form_method_for_source_type(name, receiver_ty, None)
                        {
                            return self.infer_function_return_source_type_for_args(
                                &target_name,
                                &arg_tys,
                            );
                        }
                    }

                    if let Ok(Some(target_name)) = self.resolve_method_call_target(name, &call.args)
                    {
                        return self
                            .infer_function_return_source_type_for_args(&target_name, &arg_tys);
                    }
                    return None;
                }

                // Immediate application of a callable expression, such as the
                // anonymous scope `value { |item| ... }`: the call has the
                // type of the callable's body for these argument types.
                let arg_tys = call
                    .args
                    .iter()
                    .map(|arg| self.infer_expr_source_type(arg))
                    .collect::<Option<Vec<_>>>()?;
                self.infer_callable_return_source_type(&call.function, &arg_tys)
            }
            ExprKind::Pipe(pipe) => match &pipe.target {
                PipeTarget::Ident(name) => {
                    let receiver_ty = self.infer_expr_source_type(&pipe.expr);
                    if let Some(Type::Function(params, return_ty)) =
                        self.lookup_active_local_source_type(name)
                    {
                        if params.len() == 1 {
                            Some(*return_ty)
                        } else {
                            None
                        }
                    } else if let Some(return_ty) = receiver_ty.as_ref().and_then(|receiver_ty| {
                        self.infer_active_callable_alias_return_source_type(
                            name,
                            std::slice::from_ref(receiver_ty),
                        )
                    }) {
                        Some(return_ty)
                    } else if self.has_active_local_binding(name) {
                        None
                    } else if let Some(return_ty) = receiver_ty.as_ref().and_then(|receiver_ty| {
                        self.infer_form_method_return_source_type(
                            name,
                            receiver_ty,
                            std::slice::from_ref(receiver_ty),
                        )
                    }) {
                        Some(return_ty)
                    } else if matches!(name.as_str(), "display" | "print" | "println") {
                        match name.as_str() {
                            "display" => Some(Type::Named("String".to_string())),
                            "print" | "println" => Some(Type::Named("Unit".to_string())),
                            _ => unreachable!(),
                        }
                    } else if self.functions.contains_key(name) {
                        let args = [pipe.expr.as_ref()];
                        self.infer_function_call_source_type(name, &args)
                    } else {
                        receiver_ty
                    }
                }
                PipeTarget::Expr(target) => {
                    if let ExprKind::VariantRef(path) = &target.kind {
                        if path.builtin() == Some(BuiltinVariant::OptionSome) {
                            return self
                                .infer_expr_source_type(&pipe.expr)
                                .map(|ty| Type::Generic("Option".to_string(), vec![ty]));
                        }
                        if path.builtin().is_some() {
                            return None;
                        }
                        return self
                            .enums
                            .contains_key(&path.enum_name)
                            .then(|| Type::Named(path.enum_name.clone()));
                    }

                    if let ExprKind::Ident(name) = &target.kind {
                        let receiver_ty = self.infer_expr_source_type(&pipe.expr);
                        if let Some(Type::Function(params, return_ty)) =
                            self.lookup_active_local_source_type(name)
                        {
                            if params.len() == 1 {
                                Some(*return_ty)
                            } else {
                                None
                            }
                        } else if let Some(return_ty) =
                            receiver_ty.as_ref().and_then(|receiver_ty| {
                                self.infer_active_callable_alias_return_source_type(
                                    name,
                                    std::slice::from_ref(receiver_ty),
                                )
                            })
                        {
                            Some(return_ty)
                        } else if self.has_active_local_binding(name) {
                            None
                        } else if let Some(return_ty) =
                            receiver_ty.as_ref().and_then(|receiver_ty| {
                                self.infer_form_method_return_source_type(
                                    name,
                                    receiver_ty,
                                    std::slice::from_ref(receiver_ty),
                                )
                            })
                        {
                            Some(return_ty)
                        } else if matches!(name.as_str(), "display" | "print" | "println") {
                            match name.as_str() {
                                "display" => Some(Type::Named("String".to_string())),
                                "print" | "println" => Some(Type::Named("Unit".to_string())),
                                _ => unreachable!(),
                            }
                        } else if self.functions.contains_key(name) {
                            let args = [pipe.expr.as_ref()];
                            self.infer_function_call_source_type(name, &args)
                        } else {
                            None
                        }
                    } else if let Some(arg_ty) = self.infer_expr_source_type(&pipe.expr) {
                        self.infer_callable_return_source_type(target, &[arg_ty])
                    } else {
                        None
                    }
                }
            },
            _ => None,
        }
    }

    fn infer_function_call_source_type(&self, name: &str, args: &[&Expr]) -> Option<Type> {
        self.infer_function_call_source_type_with_bindings(name, args, &HashMap::new())
    }

    /// Infer an argument's source type while a callable body is typed ahead of
    /// its code generation.
    ///
    /// Binders and earlier `val`s of that body are not active locals yet, so
    /// they resolve through `bindings`. Without speculative bindings this is
    /// plain `infer_expr_source_type`.
    fn infer_arg_source_type_with_bindings(
        &self,
        expr: &Expr,
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        if bindings.is_empty() {
            self.infer_expr_source_type(expr)
        } else {
            self.infer_expr_source_type_with_bindings(expr, bindings)
        }
    }

    fn infer_function_call_source_type_with_bindings(
        &self,
        name: &str,
        args: &[&Expr],
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        if let Some(function_name) = self.lookup_generic_function_alias(name) {
            return self.infer_function_call_source_type_with_bindings(
                &function_name,
                args,
                bindings,
            );
        }

        match self.builtin_call_target(name) {
            Some("map") if args.len() == 2 => {
                return self.infer_mapped_container_source_type(args[0], args[1], bindings)
            }
            Some("filter") if args.len() == 2 => {
                let container_ty = self.infer_arg_source_type_with_bindings(args[0], bindings)?;
                return match container_ty {
                    Type::Generic(name, params) if name == "Range" => {
                        Some(Type::Generic("List".to_string(), params))
                    }
                    other => Some(other),
                };
            }
            Some("fold") if args.len() == 3 => {
                return self.infer_arg_source_type_with_bindings(args[1], bindings)
            }
            _ => {}
        }

        self.infer_declared_function_call_source_type_with_bindings(name, args, bindings)
    }

    /// The result type of a call of the declared function `name`.
    ///
    /// `name` is looked up among declared functions only: local bindings and
    /// aliases are not consulted.
    fn infer_declared_function_call_source_type_with_bindings(
        &self,
        name: &str,
        args: &[&Expr],
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        let sig = self.function_source_sigs.get(name)?;
        let result = sig.result.as_ref()?;

        if sig.type_params.is_empty() {
            return Some(result.clone());
        }

        if sig.params.len() != args.len() {
            return None;
        }

        let mut substitution = HashMap::new();
        for (param_ty, arg_expr) in sig.params.iter().zip(args.iter()) {
            if let Some(arg_ty) = self.infer_arg_source_type_with_bindings(arg_expr, bindings) {
                Self::bind_source_type_params(
                    param_ty,
                    &arg_ty,
                    &sig.type_params,
                    &mut substitution,
                );
            }
        }
        for (param_ty, arg_expr) in sig.params.iter().zip(args.iter()) {
            if let Some(arg_ty) = self.infer_contextual_call_argument_source_type_with_bindings(
                param_ty,
                arg_expr,
                &sig.type_params,
                &substitution,
                bindings,
            ) {
                Self::bind_source_type_params(
                    param_ty,
                    &arg_ty,
                    &sig.type_params,
                    &mut substitution,
                );
            }
        }

        Self::substitute_source_type_params(result, &sig.type_params, &substitution)
    }

    fn can_infer_named_function_call_source_type(&self, name: &str, bound_in_expr: bool) -> bool {
        if bound_in_expr || self.lookup_active_local_source_type(name).is_some() {
            return false;
        }

        if self.has_active_local_binding(name)
            && self.lookup_generic_function_alias(name).is_none()
            && self.lookup_deferred_lambda_alias(name).is_none()
        {
            return false;
        }

        matches!(
            self.builtin_call_target(name),
            Some("map" | "filter" | "fold")
        ) || self.lookup_generic_function_alias(name).is_some()
            || self.function_source_sigs.contains_key(name)
    }

    fn named_function_source_type(&self, name: &str) -> Option<Type> {
        let sig = self.function_source_sigs.get(name)?;
        if !sig.type_params.is_empty() {
            return None;
        }

        let result = sig
            .result
            .clone()
            .unwrap_or_else(|| Type::Named("Unit".to_string()));
        Some(Type::Function(sig.params.clone(), Box::new(result)))
    }

    fn infer_mapped_container_source_type(
        &self,
        container_expr: &Expr,
        mapper_expr: &Expr,
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        match self.infer_arg_source_type_with_bindings(container_expr, bindings)? {
            Type::Generic(name, params)
                if name == "List" || name == "Option" || name == "Range" =>
            {
                let item_ty = params.first()?.clone();
                let mapped_ty = self.infer_callable_return_source_type_with_bindings(
                    mapper_expr,
                    std::slice::from_ref(&item_ty),
                    bindings,
                )?;
                let out_container = if name == "Range" {
                    "List".to_string()
                } else {
                    name
                };
                Some(Type::Generic(out_container, vec![mapped_ty]))
            }
            _ => None,
        }
    }

    fn infer_map_result_source_type(&self, call: &CallExpr) -> Option<Type> {
        let item_ty = self
            .container_item_source_type(&call.args[0], "List")
            .or_else(|| self.container_item_source_type(&call.args[0], "Option"))
            .or_else(|| self.container_item_source_type(&call.args[0], "Range"))?;
        self.infer_callable_return_source_type(&call.args[1], &[item_ty])
    }

    fn container_item_source_type(
        &self,
        container_expr: &Expr,
        container_name: &str,
    ) -> Option<Type> {
        match self.infer_expr_source_type(container_expr) {
            Some(source_ty) => Self::container_item_from_source_type(&source_ty, container_name),
            _ => None,
        }
    }

    fn container_item_from_source_type(source_ty: &Type, container_name: &str) -> Option<Type> {
        match source_ty {
            Type::Generic(name, params) if name == container_name => params.first().cloned(),
            _ => None,
        }
    }

    fn list_element_source_type(&self, source_ty: Option<&Type>) -> Option<Type> {
        match source_ty {
            Some(Type::Generic(name, params)) if name == "List" => params.first().cloned(),
            _ => None,
        }
    }

    fn list_get_function_for_element(&self, element_source_ty: Option<&Type>) -> &'static str {
        match element_source_ty {
            Some(Type::Named(name)) if name == "Float64" => "list_get_f64",
            Some(Type::Named(name)) if name == "Int64" => "list_get_i64",
            _ => "list_get",
        }
    }

    fn list_tail_function_for_element(&self, element_source_ty: Option<&Type>) -> &'static str {
        match element_source_ty {
            Some(Type::Named(name)) if name == "Float64" => "tail_f64",
            Some(Type::Named(name)) if name == "Int64" => "tail_i64",
            _ => "tail",
        }
    }

    fn infer_callable_return_source_type(&self, callable: &Expr, arg_tys: &[Type]) -> Option<Type> {
        self.infer_callable_return_source_type_with_bindings(callable, arg_tys, &HashMap::new())
    }

    fn infer_callable_return_source_type_with_bindings(
        &self,
        callable: &Expr,
        arg_tys: &[Type],
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        match &callable.kind {
            ExprKind::Lambda(lambda) => {
                if lambda.params.len() != arg_tys.len() {
                    return None;
                }

                let mut lambda_bindings = bindings.clone();
                lambda
                    .params
                    .iter()
                    .zip(arg_tys.iter())
                    .for_each(|(param, arg_ty)| {
                        lambda_bindings.insert(
                            param.name.clone(),
                            param
                                .type_annotation
                                .clone()
                                .unwrap_or_else(|| arg_ty.clone()),
                        );
                    });
                self.infer_expr_source_type_with_bindings(&lambda.body, &lambda_bindings)
            }
            ExprKind::Ident(name) => match bindings.get(name) {
                Some(Type::Function(params, return_ty)) if params.len() == arg_tys.len() => {
                    Some((**return_ty).clone())
                }
                Some(_) => None,
                None => self.infer_named_callable_return_source_type(name, arg_tys),
            },
            ExprKind::Then(then) => {
                self.infer_then_callable_return_source_type_with_bindings(then, arg_tys, bindings)
            }
            ExprKind::Match(match_expr) => self
                .infer_match_callable_return_source_type_with_bindings(
                    match_expr, arg_tys, bindings,
                ),
            _ => match self.infer_expr_source_type_with_bindings(callable, bindings) {
                Some(Type::Function(params, return_ty)) if params.len() == arg_tys.len() => {
                    Some(*return_ty)
                }
                _ => None,
            },
        }
    }

    fn infer_then_callable_return_source_type_with_bindings(
        &self,
        then: &ThenExpr,
        arg_tys: &[Type],
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        let mut result =
            self.infer_block_callable_return_source_type(&then.then_block, arg_tys, bindings);

        for (_, block) in &then.else_ifs {
            result = Self::merge_source_types(
                result,
                self.infer_block_callable_return_source_type(block, arg_tys, bindings),
            );
        }

        if let Some(block) = &then.else_block {
            result = Self::merge_source_types(
                result,
                self.infer_block_callable_return_source_type(block, arg_tys, bindings),
            );
        }

        result
    }

    fn infer_match_callable_return_source_type_with_bindings(
        &self,
        match_expr: &MatchExpr,
        arg_tys: &[Type],
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        let scrutinee_ty = self.infer_expr_source_type_with_bindings(&match_expr.expr, bindings);
        let mut result = None;

        for arm in &match_expr.arms {
            let mut arm_bindings = bindings.clone();
            Self::shadow_pattern_source_bindings(&arm.pattern, &mut arm_bindings);
            self.extend_pattern_source_bindings(
                &arm.pattern,
                scrutinee_ty.as_ref(),
                &mut arm_bindings,
            );
            result = Self::merge_source_types(
                result,
                self.infer_block_callable_return_source_type(&arm.body, arg_tys, &arm_bindings),
            );
        }

        result
    }

    fn infer_block_callable_return_source_type(
        &self,
        block: &BlockExpr,
        arg_tys: &[Type],
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        let mut block_bindings = bindings.clone();

        for stmt in &block.statements {
            if let Stmt::Binding(bind) = stmt {
                let value_ty = bind.type_annotation.clone().or_else(|| {
                    self.infer_expr_source_type_with_bindings(&bind.value, &block_bindings)
                });
                self.extend_pattern_source_bindings(
                    &bind.pattern,
                    value_ty.as_ref(),
                    &mut block_bindings,
                );
            }
        }

        let expr = block.expr.as_deref()?;
        self.infer_callable_return_source_type_with_bindings(expr, arg_tys, &block_bindings)
    }

    fn infer_active_callable_alias_return_source_type(
        &self,
        name: &str,
        arg_tys: &[Type],
    ) -> Option<Type> {
        if let Some(function_name) = self.lookup_generic_function_alias(name) {
            return self.infer_function_return_source_type_for_args(&function_name, arg_tys);
        }

        self.lookup_deferred_lambda_alias(name)
            .and_then(|callable| self.infer_callable_return_source_type(&callable, arg_tys))
    }

    fn infer_named_callable_return_source_type(
        &self,
        name: &str,
        arg_tys: &[Type],
    ) -> Option<Type> {
        if let Some(Type::Function(params, return_ty)) = self.lookup_active_local_source_type(name)
        {
            if params.len() == arg_tys.len() {
                return Some(*return_ty);
            }
        }

        if let Some(function_name) = self.lookup_generic_function_alias(name) {
            return self.infer_function_return_source_type_for_args(&function_name, arg_tys);
        }

        if let Some(callable) = self.lookup_deferred_lambda_alias(name) {
            return self.infer_callable_return_source_type(&callable, arg_tys);
        }

        if self.has_active_local_binding(name) {
            return None;
        }

        if let Some(return_ty) = self.infer_method_return_source_type_for_args(name, arg_tys) {
            return Some(return_ty);
        }

        self.infer_function_return_source_type_for_args(name, arg_tys)
    }

    fn infer_method_return_source_type_for_args(
        &self,
        method_name: &str,
        arg_tys: &[Type],
    ) -> Option<Type> {
        let receiver_ty = arg_tys.first()?;
        let record_name = self.source_record_name(receiver_ty)?;
        if !self
            .methods
            .get(record_name)
            .is_some_and(|methods| methods.contains_key(method_name))
        {
            return None;
        }

        let target_name = Self::method_function_name(record_name, method_name);
        self.infer_function_return_source_type_for_args(&target_name, arg_tys)
    }

    fn infer_applicable_receiver_method_return_source_type(
        &self,
        member: &str,
        receiver_ty: &Type,
        arg_tys: &[Type],
    ) -> Option<Type> {
        let target_name = self
            .resolve_applicable_receiver_method_for_source_type(member, receiver_ty)
            .ok()??;
        self.infer_function_return_source_type_for_args(&target_name, arg_tys)
    }

    fn infer_form_method_return_source_type(
        &self,
        member: &str,
        receiver_ty: &Type,
        arg_tys: &[Type],
    ) -> Option<Type> {
        let target_name = self
            .resolve_form_method_for_source_type(member, receiver_ty, None)
            .ok()??;
        self.infer_function_return_source_type_for_args(&target_name, arg_tys)
    }

    fn infer_function_return_source_type_for_args(
        &self,
        name: &str,
        arg_tys: &[Type],
    ) -> Option<Type> {
        let sig = self.function_source_sigs.get(name)?;
        let result = sig
            .result
            .clone()
            .unwrap_or_else(|| Type::Named("Unit".to_string()));
        if sig.params.len() != arg_tys.len() {
            return None;
        }

        let mut substitution = HashMap::new();
        for (param_ty, arg_ty) in sig.params.iter().zip(arg_tys.iter()) {
            Self::bind_source_type_params(param_ty, arg_ty, &sig.type_params, &mut substitution);
        }

        Self::substitute_source_type_params(&result, &sig.type_params, &substitution)
    }

    fn infer_expr_source_type_with_bindings(
        &self,
        expr: &Expr,
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        if let Some(ty) = self.checked_expr_source_type(expr) {
            return Some(ty);
        }
        match &expr.kind {
            ExprKind::Ident(name) => bindings
                .get(name)
                .cloned()
                .or_else(|| self.lookup_visible_value_source_type(name))
                .or_else(|| {
                    if let Some(function_name) = self.lookup_generic_function_alias(name) {
                        return self.named_function_source_type(&function_name);
                    }
                    if let Some(callable) = self.lookup_deferred_lambda_alias(name) {
                        return self.infer_expr_source_type_with_bindings(&callable, bindings);
                    }
                    if !self.has_active_local_binding(name) {
                        self.named_function_source_type(name)
                    } else {
                        None
                    }
                }),
            ExprKind::IntLit(value) => Some(Self::int_literal_source_type(*value)),
            ExprKind::FloatLit(_) => Some(Type::Named("Float64".to_string())),
            ExprKind::BoolLit(_) => Some(Type::Named("Boolean".to_string())),
            ExprKind::CharLit(_) => Some(Type::Named("Char".to_string())),
            ExprKind::StringLit(_) => Some(Type::Named("String".to_string())),
            ExprKind::Unit | ExprKind::While(_) => Some(Type::Named("Unit".to_string())),
            ExprKind::Unary(unary) => match unary.op {
                UnaryOp::Not => Some(Type::Named("Boolean".to_string())),
                UnaryOp::Neg => self.infer_expr_source_type_with_bindings(&unary.expr, bindings),
            },
            ExprKind::Cast(cast) => Some(cast.target.clone()),
            ExprKind::Binary(binary) => {
                self.infer_binary_source_type_with_bindings(binary, bindings)
            }
            ExprKind::Call(call) => {
                if let Ok(Some(lowered)) = self.lower_index_call(call, Some(bindings)) {
                    return self.infer_index_getter_source_type(&lowered, Some(bindings));
                }

                if let ExprKind::Lambda(lambda) = &call.function.kind {
                    let arg_types = call
                        .args
                        .iter()
                        .map(|arg| self.infer_expr_source_type_with_bindings(arg, bindings))
                        .collect::<Option<Vec<_>>>()?;
                    if arg_types.len() != lambda.params.len() {
                        return None;
                    }
                    let mut nested = bindings.clone();
                    for (param, ty) in lambda.params.iter().zip(arg_types) {
                        nested.insert(
                            param.name.clone(),
                            param.type_annotation.clone().unwrap_or(ty),
                        );
                    }
                    return self.infer_expr_source_type_with_bindings(&lambda.body, &nested);
                }
                if let ExprKind::VariantRef(path) = &call.function.kind {
                    if path.builtin() == Some(BuiltinVariant::OptionSome) {
                        return match call.args.as_slice() {
                            [inner] => self
                                .infer_expr_source_type_with_bindings(inner, bindings)
                                .map(|ty| Type::Generic("Option".to_string(), vec![ty])),
                            _ => None,
                        };
                    }
                    if path.builtin().is_some() {
                        return None;
                    }
                    return self
                        .enums
                        .contains_key(&path.enum_name)
                        .then(|| Type::Named(path.enum_name.clone()));
                }

                if let ExprKind::Ident(name) = &call.function.kind {
                    if let Some(Type::Function(params, return_ty)) = bindings
                        .get(name)
                        .cloned()
                        .or_else(|| self.lookup_active_local_source_type(name))
                    {
                        if params.len() == call.args.len() {
                            return Some(*return_ty);
                        }
                    }
                    let arg_tys = call
                        .args
                        .iter()
                        .map(|arg| self.infer_expr_source_type_with_bindings(arg, bindings))
                        .collect::<Option<Vec<_>>>();
                    if let Some(arg_tys) = arg_tys.as_deref() {
                        if !bindings.contains_key(name) {
                            if let Some(return_ty) =
                                self.infer_active_callable_alias_return_source_type(name, arg_tys)
                            {
                                return Some(return_ty);
                            }
                        }
                        if bindings.contains_key(name) || self.has_active_local_binding(name) {
                            return None;
                        }
                        if let Some(receiver_ty) = arg_tys.first() {
                            if let Some(return_ty) = self
                                .infer_applicable_receiver_method_return_source_type(
                                    name,
                                    receiver_ty,
                                    arg_tys,
                                )
                            {
                                return Some(return_ty);
                            }
                        }
                    }
                    if matches!(name.as_str(), "display" | "print" | "println") {
                        return match name.as_str() {
                            "display" => Some(Type::Named("String".to_string())),
                            "print" | "println" => Some(Type::Named("Unit".to_string())),
                            _ => unreachable!(),
                        };
                    }
                    let arg_exprs = call.args.iter().map(|arg| arg.as_ref()).collect::<Vec<_>>();
                    if self.can_infer_named_function_call_source_type(
                        name,
                        bindings.contains_key(name),
                    ) {
                        if let Some(return_ty) = self.infer_function_call_source_type_with_bindings(
                            name, &arg_exprs, bindings,
                        ) {
                            return Some(return_ty);
                        }
                    }

                    let arg_tys = call
                        .args
                        .iter()
                        .map(|arg| self.infer_expr_source_type_with_bindings(arg, bindings))
                        .collect::<Option<Vec<_>>>()?;
                    self.infer_named_callable_return_source_type(name, &arg_tys)
                        .or_else(|| {
                            let receiver_ty = arg_tys.first()?;
                            let target_name = self
                                .resolve_form_method_for_source_type(name, receiver_ty, None)
                                .ok()??;
                            self.function_source_sigs
                                .get(&target_name)
                                .and_then(|sig| sig.result.clone())
                        })
                } else {
                    // Immediate application of a callable expression, such as
                    // a nested anonymous scope `value { |item| ... }`.
                    let arg_tys = call
                        .args
                        .iter()
                        .map(|arg| self.infer_expr_source_type_with_bindings(arg, bindings))
                        .collect::<Option<Vec<_>>>()?;
                    self.infer_callable_return_source_type_with_bindings(
                        &call.function,
                        &arg_tys,
                        bindings,
                    )
                }
            }
            ExprKind::Pipe(pipe) => {
                let arg_ty = self.infer_expr_source_type_with_bindings(&pipe.expr, bindings)?;
                match &pipe.target {
                    PipeTarget::Ident(name) => {
                        if let Some(Type::Function(params, return_ty)) = bindings
                            .get(name)
                            .cloned()
                            .or_else(|| self.lookup_active_local_source_type(name))
                        {
                            if params.len() == 1 {
                                Some(*return_ty)
                            } else {
                                None
                            }
                        } else if let Some(return_ty) = (!bindings.contains_key(name))
                            .then(|| {
                                self.infer_active_callable_alias_return_source_type(
                                    name,
                                    std::slice::from_ref(&arg_ty),
                                )
                            })
                            .flatten()
                        {
                            Some(return_ty)
                        } else if bindings.contains_key(name) || self.has_active_local_binding(name)
                        {
                            None
                        } else if let Some(return_ty) = self.infer_form_method_return_source_type(
                            name,
                            &arg_ty,
                            std::slice::from_ref(&arg_ty),
                        ) {
                            Some(return_ty)
                        } else if matches!(name.as_str(), "display" | "print" | "println") {
                            match name.as_str() {
                                "display" => Some(Type::Named("String".to_string())),
                                "print" | "println" => Some(Type::Named("Unit".to_string())),
                                _ => unreachable!(),
                            }
                        } else {
                            self.infer_function_return_source_type_for_args(
                                name,
                                std::slice::from_ref(&arg_ty),
                            )
                            .or_else(|| {
                                let target_name = self
                                    .resolve_form_method_for_source_type(name, &arg_ty, None)
                                    .ok()??;
                                self.function_source_sigs
                                    .get(&target_name)
                                    .and_then(|sig| sig.result.clone())
                            })
                        }
                    }
                    PipeTarget::Expr(target) => {
                        if let ExprKind::VariantRef(path) = &target.kind {
                            if path.builtin() == Some(BuiltinVariant::OptionSome) {
                                Some(Type::Generic("Option".to_string(), vec![arg_ty]))
                            } else if path.builtin().is_some() {
                                None
                            } else {
                                self.enums
                                    .contains_key(&path.enum_name)
                                    .then(|| Type::Named(path.enum_name.clone()))
                            }
                        } else if let ExprKind::Ident(name) = &target.kind {
                            if let Some(Type::Function(params, return_ty)) = bindings
                                .get(name)
                                .cloned()
                                .or_else(|| self.lookup_active_local_source_type(name))
                            {
                                if params.len() == 1 {
                                    Some(*return_ty)
                                } else {
                                    None
                                }
                            } else if let Some(return_ty) = (!bindings.contains_key(name))
                                .then(|| {
                                    self.infer_active_callable_alias_return_source_type(
                                        name,
                                        std::slice::from_ref(&arg_ty),
                                    )
                                })
                                .flatten()
                            {
                                Some(return_ty)
                            } else if bindings.contains_key(name)
                                || self.has_active_local_binding(name)
                            {
                                None
                            } else if let Some(return_ty) = self
                                .infer_form_method_return_source_type(
                                    name,
                                    &arg_ty,
                                    std::slice::from_ref(&arg_ty),
                                )
                            {
                                Some(return_ty)
                            } else if matches!(name.as_str(), "display" | "print" | "println") {
                                match name.as_str() {
                                    "display" => Some(Type::Named("String".to_string())),
                                    "print" | "println" => Some(Type::Named("Unit".to_string())),
                                    _ => unreachable!(),
                                }
                            } else {
                                self.infer_function_return_source_type_for_args(
                                    name,
                                    std::slice::from_ref(&arg_ty),
                                )
                                .or_else(|| {
                                    let target_name = self
                                        .resolve_form_method_for_source_type(name, &arg_ty, None)
                                        .ok()??;
                                    self.function_source_sigs
                                        .get(&target_name)
                                        .and_then(|sig| sig.result.clone())
                                })
                            }
                        } else {
                            // Immediate application of a callable expression,
                            // such as `value |> (|item| ...)`.
                            self.infer_callable_return_source_type_with_bindings(
                                target,
                                std::slice::from_ref(&arg_ty),
                                bindings,
                            )
                        }
                    }
                }
            }
            ExprKind::FieldAccess(object, field) => {
                let object_ty = self.infer_expr_source_type_with_bindings(object, bindings)?;
                self.instantiated_record_field_type(&object_ty, field)
            }
            ExprKind::ListLit(items) => items
                .first()
                .and_then(|first| self.infer_expr_source_type_with_bindings(first, bindings))
                .map(|ty| Type::Generic("List".to_string(), vec![ty])),
            ExprKind::ArrayLit(items) => items
                .first()
                .and_then(|first| self.infer_expr_source_type_with_bindings(first, bindings))
                .map(|ty| Type::Generic("Array".to_string(), vec![ty])),
            ExprKind::Then(then) => self.infer_then_source_type_with_bindings(then, bindings),
            ExprKind::Match(match_expr) => {
                self.infer_match_source_type_with_bindings(match_expr, bindings)
            }
            ExprKind::Block(block) => self.infer_block_source_type_with_bindings(block, bindings),
            ExprKind::With(with) => {
                let nested_bindings = self.context_source_bindings(with, bindings);
                self.infer_block_source_type_with_bindings(&with.body, &nested_bindings)
            }
            _ => self.infer_expr_source_type(expr),
        }
    }

    fn context_source_bindings(
        &self,
        with: &WithExpr,
        outer: &HashMap<String, Type>,
    ) -> HashMap<String, Type> {
        let mut bindings = outer.clone();
        for binding in &with.bindings {
            if let FieldInit::Field { name, value } = binding {
                if let Some(field_ty) = self
                    .record_field_type(&with.context_name, name)
                    .cloned()
                    .or_else(|| self.infer_expr_source_type_with_bindings(value, outer))
                {
                    bindings.insert(name.clone(), field_ty);
                }
            }
        }
        bindings
    }

    fn infer_match_source_type_with_bindings(
        &self,
        match_expr: &MatchExpr,
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        let scrutinee_ty = self.infer_expr_source_type_with_bindings(&match_expr.expr, bindings);
        let mut result = None;

        for arm in &match_expr.arms {
            let mut arm_bindings = bindings.clone();
            Self::shadow_pattern_source_bindings(&arm.pattern, &mut arm_bindings);
            self.extend_pattern_source_bindings(
                &arm.pattern,
                scrutinee_ty.as_ref(),
                &mut arm_bindings,
            );
            if let Some(ty) = self.infer_block_source_type_with_bindings(&arm.body, &arm_bindings) {
                result = Self::merge_source_types(result, Some(ty));
            }
        }

        result
    }

    /// Pattern bindings hide same-named outer bindings inside their arm. Drop
    /// the outer types first so a binding whose type cannot be inferred is
    /// reported as unknown rather than silently typed as the outer variable.
    fn shadow_pattern_source_bindings(pattern: &Pattern, bindings: &mut HashMap<String, Type>) {
        let mut names = HashSet::new();
        Self::collect_pattern_binding_names(pattern, &mut names);
        for name in names {
            bindings.remove(&name);
        }
    }

    fn extend_pattern_source_bindings(
        &self,
        pattern: &Pattern,
        value_ty: Option<&Type>,
        bindings: &mut HashMap<String, Type>,
    ) {
        match pattern {
            Pattern::Ident(name) if name != "_" => {
                if let Some(ty) = value_ty {
                    bindings.insert(name.clone(), ty.clone());
                }
            }
            Pattern::Record(record_name, fields) => {
                self.extend_record_pattern_source_bindings(record_name, fields, bindings);
            }
            Pattern::RecordDestruct {
                type_name, fields, ..
            } => {
                self.extend_record_pattern_source_bindings(type_name, fields, bindings);
            }
            Pattern::Some(inner) => {
                self.extend_pattern_source_bindings(
                    inner,
                    self.variant_payload_type(value_ty, "Some"),
                    bindings,
                );
            }
            Pattern::Ok(inner) => {
                self.extend_pattern_source_bindings(
                    inner,
                    self.variant_payload_type(value_ty, "Ok"),
                    bindings,
                );
            }
            Pattern::Err(inner) => {
                self.extend_pattern_source_bindings(
                    inner,
                    self.variant_payload_type(value_ty, "Err"),
                    bindings,
                );
            }
            Pattern::EnumVariant {
                enum_name,
                variant_name,
                payload: Some(inner),
            } => {
                self.extend_pattern_source_bindings(
                    inner,
                    self.enum_variant_payload_type(enum_name, variant_name),
                    bindings,
                );
            }
            Pattern::ListCons(head, tail) => {
                let element_ty = self.list_element_source_type(value_ty);
                self.extend_pattern_source_bindings(head, element_ty.as_ref(), bindings);

                let tail_ty = element_ty
                    .clone()
                    .map(|ty| Type::Generic("List".to_string(), vec![ty]));
                self.extend_pattern_source_bindings(tail, tail_ty.as_ref(), bindings);
            }
            Pattern::ListExact(items) => {
                let element_ty = self.list_element_source_type(value_ty);
                for item in items {
                    self.extend_pattern_source_bindings(item, element_ty.as_ref(), bindings);
                }
            }
            Pattern::Wildcard
            | Pattern::Literal(_)
            | Pattern::None
            | Pattern::EnumVariant { payload: None, .. }
            | Pattern::EmptyList => {}
            Pattern::Ident(_) => {}
        }
    }

    fn extend_record_pattern_source_bindings(
        &self,
        record_name: &str,
        fields: &[(String, Pattern)],
        bindings: &mut HashMap<String, Type>,
    ) {
        for (field_name, field_pattern) in fields {
            if let Some(field_ty) = self.record_field_type(record_name, field_name) {
                self.extend_pattern_source_bindings(field_pattern, Some(field_ty), bindings);
            }
        }
    }

    fn infer_binary_source_type_with_bindings(
        &self,
        binary: &BinaryExpr,
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        match binary.op {
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::And
            | BinaryOp::Or => Some(Type::Named("Boolean".to_string())),
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                let left_ty = self.infer_expr_source_type_with_bindings(&binary.left, bindings)?;
                let right_ty =
                    self.infer_expr_source_type_with_bindings(&binary.right, bindings)?;

                if matches!(left_ty, Type::Named(ref name) if name == "String")
                    || matches!(right_ty, Type::Named(ref name) if name == "String")
                {
                    return Some(Type::Named("String".to_string()));
                }

                if matches!(left_ty, Type::Named(ref name) if name == "Float64")
                    || matches!(right_ty, Type::Named(ref name) if name == "Float64")
                {
                    Some(Type::Named("Float64".to_string()))
                } else if matches!(left_ty, Type::Named(ref name) if name == "Int64")
                    || matches!(right_ty, Type::Named(ref name) if name == "Int64")
                {
                    Some(Type::Named("Int64".to_string()))
                } else {
                    Some(Type::Named("Int32".to_string()))
                }
            }
        }
    }

    fn infer_block_source_type_with_bindings(
        &self,
        block: &BlockExpr,
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        if Self::block_diverges_codegen(block) {
            return None;
        }
        let mut block_bindings = bindings.clone();

        for stmt in &block.statements {
            if let Stmt::Binding(bind) = stmt {
                let value_ty = bind.type_annotation.clone().or_else(|| {
                    self.infer_expr_source_type_with_bindings(&bind.value, &block_bindings)
                });
                self.extend_pattern_source_bindings(
                    &bind.pattern,
                    value_ty.as_ref(),
                    &mut block_bindings,
                );
            }
        }

        if let Some(expr) = &block.expr {
            return self.infer_expr_source_type_with_bindings(expr, &block_bindings);
        }

        match block.statements.last() {
            Some(Stmt::Expr(expr)) => {
                self.infer_expr_source_type_with_bindings(expr, &block_bindings)
            }
            // A block that ends in a binding or an assignment, or is empty,
            // evaluates to Unit.
            _ => Some(Type::Named("Unit".to_string())),
        }
    }

    fn bind_source_type_params(
        template: &Type,
        actual: &Type,
        type_params: &[String],
        substitution: &mut HashMap<String, Type>,
    ) {
        match (template, actual) {
            (Type::Named(name), actual) if type_params.iter().any(|param| param == name) => {
                substitution
                    .entry(name.clone())
                    .or_insert_with(|| actual.clone());
            }
            (
                Type::Generic(template_name, template_args),
                Type::Generic(actual_name, actual_args),
            ) if template_name == actual_name => {
                for (template_arg, actual_arg) in template_args.iter().zip(actual_args.iter()) {
                    Self::bind_source_type_params(
                        template_arg,
                        actual_arg,
                        type_params,
                        substitution,
                    );
                }
            }
            (
                Type::Function(template_params, template_ret),
                Type::Function(actual_params, actual_ret),
            ) => {
                for (template_param, actual_param) in
                    template_params.iter().zip(actual_params.iter())
                {
                    Self::bind_source_type_params(
                        template_param,
                        actual_param,
                        type_params,
                        substitution,
                    );
                }
                Self::bind_source_type_params(template_ret, actual_ret, type_params, substitution);
            }
            (Type::Temporal(template_name, _), actual)
                if type_params.iter().any(|param| param == template_name) =>
            {
                substitution
                    .entry(template_name.clone())
                    .or_insert_with(|| actual.clone());
            }
            _ => {}
        }
    }

    fn substitute_source_type_params(
        ty: &Type,
        type_params: &[String],
        substitution: &HashMap<String, Type>,
    ) -> Option<Type> {
        match ty {
            Type::Named(name) if type_params.iter().any(|param| param == name) => {
                substitution.get(name).cloned()
            }
            Type::Named(_) => Some(ty.clone()),
            Type::Generic(name, params) => {
                let substituted_params = params
                    .iter()
                    .map(|param| {
                        Self::substitute_source_type_params(param, type_params, substitution)
                    })
                    .collect::<Option<Vec<_>>>()?;
                Some(Type::Generic(name.clone(), substituted_params))
            }
            Type::Function(params, ret) => {
                let substituted_params = params
                    .iter()
                    .map(|param| {
                        Self::substitute_source_type_params(param, type_params, substitution)
                    })
                    .collect::<Option<Vec<_>>>()?;
                let substituted_ret =
                    Self::substitute_source_type_params(ret, type_params, substitution)?;
                Some(Type::Function(
                    substituted_params,
                    Box::new(substituted_ret),
                ))
            }
            Type::Temporal(name, temporals) if type_params.iter().any(|param| param == name) => {
                substitution.get(name).cloned()
            }
            Type::Temporal(name, temporals) => {
                Some(Type::Temporal(name.clone(), temporals.clone()))
            }
        }
    }

    fn infer_block_source_type(&self, block: &BlockExpr) -> Option<Type> {
        self.infer_block_source_type_with_bindings(block, &HashMap::new())
    }

    fn infer_then_source_type(&self, then: &ThenExpr) -> Option<Type> {
        let mut result = self.infer_block_source_type(&then.then_block);

        for (_, block) in &then.else_ifs {
            result = Self::merge_source_types(result, self.infer_block_source_type(block));
        }

        if let Some(block) = &then.else_block {
            result = Self::merge_source_types(result, self.infer_block_source_type(block));
        }

        result.or_else(|| Self::unit_valued_then(then))
    }

    /// A conditional without `else`, or whose branches all run only
    /// statements or leave early, evaluates to Unit.
    fn unit_valued_then(then: &ThenExpr) -> Option<Type> {
        (then.else_block.is_none()
            || std::iter::once(&then.then_block)
                .chain(then.else_ifs.iter().map(|(_, block)| block))
                .chain(then.else_block.iter())
                .all(|block| {
                    Self::block_ends_without_value(block) || Self::block_diverges_codegen(block)
                }))
        .then(|| Type::Named("Unit".to_string()))
    }

    fn infer_then_source_type_with_bindings(
        &self,
        then: &ThenExpr,
        bindings: &HashMap<String, Type>,
    ) -> Option<Type> {
        let mut result = self.infer_block_source_type_with_bindings(&then.then_block, bindings);

        for (_, block) in &then.else_ifs {
            result = Self::merge_source_types(
                result,
                self.infer_block_source_type_with_bindings(block, bindings),
            );
        }

        if let Some(block) = &then.else_block {
            result = Self::merge_source_types(
                result,
                self.infer_block_source_type_with_bindings(block, bindings),
            );
        }

        result.or_else(|| Self::unit_valued_then(then))
    }

    fn merge_source_types(left: Option<Type>, right: Option<Type>) -> Option<Type> {
        match (left, right) {
            (Some(left), Some(right)) if left == right => Some(left),
            (Some(left), Some(right)) => match (&left, &right) {
                (Type::Generic(left_name, left_args), Type::Generic(right_name, right_args))
                    if left_name == right_name && left_args == right_args =>
                {
                    Some(left)
                }
                _ => Some(left),
            },
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (None, None) => None,
        }
    }

    fn infer_field_access_source_type(&self, object: &Expr, field: &str) -> Option<Type> {
        let object_ty = self.infer_expr_source_type(object)?;
        self.instantiated_record_field_type(&object_ty, field)
    }

    fn infer_block_result_type(&self, block: &BlockExpr) -> Result<WasmType, CodeGenError> {
        // The block's own `val` bindings are not in scope while only inferring,
        // so the Wasm-level inference below would not know their type. The
        // source-level inference adds them statement by statement, so it
        // decides first.
        if let Some(source_ty) = self.infer_block_source_type(block) {
            return self.convert_type(&source_ty);
        }

        if let Some(expr) = &block.expr {
            return self.infer_expr_type(expr);
        }

        if let Some(Stmt::Expr(expr)) = block.statements.last() {
            return self.infer_expr_type(expr);
        }

        Ok(WasmType::I32)
    }

    fn infer_then_result_type(&self, then: &ThenExpr) -> Result<WasmType, CodeGenError> {
        if !Self::block_diverges_codegen(&then.then_block) {
            return self.infer_block_result_type(&then.then_block);
        }
        for (_, block) in &then.else_ifs {
            if !Self::block_diverges_codegen(block) {
                return self.infer_block_result_type(block);
            }
        }
        if let Some(else_block) = &then.else_block {
            if !Self::block_diverges_codegen(else_block) {
                return self.infer_block_result_type(else_block);
            }
        }
        Ok(WasmType::I32)
    }

    fn infer_field_access_type(
        &self,
        object: &Expr,
        field: &str,
    ) -> Result<WasmType, CodeGenError> {
        if let Some(source_ty) = self.infer_field_access_source_type(object, field) {
            return self.convert_type(&source_ty);
        }

        let record_name = match &object.kind {
            ExprKind::Ident(name)
                if self.has_active_local_binding(name)
                    && self.lookup_active_local_source_type(name).is_none() =>
            {
                self.var_types.get(name)
            }
            ExprKind::RecordLit(record) => Some(&record.name),
            _ => None,
        };

        if let Some(record_name) = record_name {
            if let Some(field_ty) = self.record_field_type(record_name, field) {
                return self.convert_type(field_ty);
            }
        }

        Err(CodeGenError::CannotInferType(format!(
            "cannot determine the type of field '{}'",
            field
        )))
    }

    fn infer_binary_expr_type(&self, binary: &BinaryExpr) -> Result<WasmType, CodeGenError> {
        match binary.op {
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::And
            | BinaryOp::Or => Ok(WasmType::I32),
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                let left = self.infer_expr_type(&binary.left)?;
                let right = self.infer_expr_type(&binary.right)?;
                if matches!(left, WasmType::F64) || matches!(right, WasmType::F64) {
                    Ok(WasmType::F64)
                } else if matches!(left, WasmType::I64) || matches!(right, WasmType::I64) {
                    Ok(WasmType::I64)
                } else {
                    Ok(WasmType::I32)
                }
            }
        }
    }

    fn is_string_concat(&self, binary: &BinaryExpr) -> bool {
        binary.op == BinaryOp::Add && self.is_string_binary(binary)
    }

    fn is_string_binary(&self, binary: &BinaryExpr) -> bool {
        matches!(self.infer_expr_source_type(&binary.left), Some(Type::Named(name)) if name == "String")
            && matches!(self.infer_expr_source_type(&binary.right), Some(Type::Named(name)) if name == "String")
    }

    fn infer_unary_expr_type(&self, unary: &UnaryExpr) -> Result<WasmType, CodeGenError> {
        match unary.op {
            UnaryOp::Not => Ok(WasmType::I32),
            UnaryOp::Neg => self.infer_expr_type(&unary.expr),
        }
    }

    fn wasm_type_str(&self, ty: WasmType) -> &'static str {
        match ty {
            WasmType::I32 => "i32",
            WasmType::I64 => "i64",
            WasmType::F32 => "f32",
            WasmType::F64 => "f64",
        }
    }

    fn wasm_type_suffix(&self, ty: WasmType) -> &'static str {
        match ty {
            WasmType::I32 => "i32",
            WasmType::I64 => "i64",
            WasmType::F32 => "f32",
            WasmType::F64 => "f64",
        }
    }

    fn closure_call_type_name(&self, arg_types: &[WasmType], result: WasmType) -> String {
        if arg_types.iter().all(|ty| *ty == WasmType::I32) && result == WasmType::I32 {
            return format!("closure_call_{}", arg_types.len());
        }

        let args = arg_types
            .iter()
            .map(|ty| self.wasm_type_suffix(*ty))
            .collect::<Vec<_>>()
            .join("_");
        format!(
            "closure_call_{}_{}_to_{}",
            arg_types.len(),
            args,
            self.wasm_type_suffix(result)
        )
    }

    fn push_scope(&mut self) {
        self.locals.push(HashMap::new());
        self.local_types.push(HashMap::new());
        self.local_source_types.push(HashMap::new());
        self.active_local_bindings.push(HashSet::new());
        self.local_aliases.push(HashMap::new());
        self.generic_function_aliases.push(HashMap::new());
        self.deferred_lambda_aliases.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.locals.pop();
        self.local_types.pop();
        self.local_source_types.pop();
        self.active_local_bindings.pop();
        self.local_aliases.pop();
        self.generic_function_aliases.pop();
        self.deferred_lambda_aliases.pop();
    }

    fn add_local(&mut self, name: &str, idx: u32) {
        if let Some(scope) = self.locals.last_mut() {
            scope.insert(name.to_string(), idx);
        }
    }

    fn binding_id(binding: &BindDecl) -> usize {
        std::ptr::from_ref(binding) as usize
    }

    fn collect_binding_local_name(
        &mut self,
        binding: &BindDecl,
        source_name: &str,
        wasm_ty: WasmType,
    ) -> String {
        match self.collected_local_types.get(source_name).copied() {
            Some(existing_ty) if existing_ty != wasm_ty => {
                let alias = format!("__local_{}_{}", self.local_alias_counter, source_name);
                self.local_alias_counter += 1;
                self.binding_local_aliases
                    .insert(Self::binding_id(binding), alias.clone());
                alias
            }
            Some(_) => source_name.to_string(),
            None => {
                self.collected_local_types
                    .insert(source_name.to_string(), wasm_ty);
                source_name.to_string()
            }
        }
    }

    fn set_local_alias(&mut self, source_name: &str, local_name: String) {
        if let Some(scope) = self.local_aliases.last_mut() {
            scope.insert(source_name.to_string(), local_name);
        }
    }

    fn lookup_local_alias(&self, name: &str) -> Option<&str> {
        for scope in self.local_aliases.iter().rev() {
            if let Some(local_name) = scope.get(name) {
                return Some(local_name);
            }
        }
        None
    }

    fn lookup_local(&self, name: &str) -> Option<u32> {
        if let Some(local_name) = self.lookup_local_alias(name) {
            for scope in self.locals.iter().rev() {
                if let Some(idx) = scope.get(local_name) {
                    return Some(*idx);
                }
            }
        }

        for scope in self.locals.iter().rev() {
            if let Some(idx) = scope.get(name) {
                return Some(*idx);
            }
        }
        None
    }

    fn has_local_callable_binding(&self, name: &str) -> bool {
        matches!(
            self.lookup_active_local_source_type(name),
            Some(Type::Function(_, _))
        ) || self.lookup_generic_function_alias(name).is_some()
            || self.lookup_deferred_lambda_alias(name).is_some()
    }

    fn activate_local_binding(&mut self, name: &str) {
        if let Some(scope) = self.active_local_bindings.last_mut() {
            scope.insert(name.to_string());
        }
    }

    fn has_active_local_binding(&self, name: &str) -> bool {
        self.active_local_bindings
            .iter()
            .rev()
            .any(|scope| scope.contains(name))
    }

    fn lookup_active_local_source_type(&self, name: &str) -> Option<Type> {
        for index in (0..self.active_local_bindings.len()).rev() {
            if self.active_local_bindings[index].contains(name) {
                if let Some(source_ty) = self
                    .local_source_types
                    .get(index)
                    .and_then(|scope| scope.get(name))
                {
                    return Some(source_ty.clone());
                }

                if let Some(local_name) = self
                    .local_aliases
                    .get(index)
                    .and_then(|scope| scope.get(name))
                {
                    return self
                        .local_source_types
                        .get(index)
                        .and_then(|scope| scope.get(local_name))
                        .cloned();
                }

                // Wasm storage is predeclared in the frame even when source
                // activation occurs in a nested lexical block.
                let storage_name = self
                    .local_aliases
                    .get(index)
                    .and_then(|scope| scope.get(name))
                    .map(String::as_str)
                    .unwrap_or(name);
                return self.local_source_types[self.scope_frame_base..=index]
                    .iter()
                    .rev()
                    .find_map(|scope| scope.get(storage_name))
                    .cloned();
            }
        }
        None
    }

    fn lookup_visible_value_source_type(&self, name: &str) -> Option<Type> {
        if self.has_active_local_binding(name) {
            self.lookup_active_local_source_type(name)
        } else {
            self.global_source_types.get(name).cloned()
        }
    }

    fn lookup_active_local_abi_type(&self, name: &str) -> Result<Option<WasmType>, CodeGenError> {
        for index in (0..self.active_local_bindings.len()).rev() {
            if !self.active_local_bindings[index].contains(name) {
                continue;
            }

            if let Some(source_ty) = self
                .local_source_types
                .get(index)
                .and_then(|scope| scope.get(name))
            {
                return self.convert_type(source_ty).map(Some);
            }

            let storage_name = self
                .local_aliases
                .get(index)
                .and_then(|scope| scope.get(name))
                .map(String::as_str)
                .unwrap_or(name);

            // Source scopes are logical, but Wasm locals are predeclared in
            // the function scope. Once the nearest active source binding is
            // known, look up only that binding's physical storage name across
            // the local metadata stack. This preserves lexical shadowing while
            // allowing bindings introduced by `with` and branch scopes to use
            // their predeclared ABI type.
            return Ok(self
                .local_types
                .iter()
                .rev()
                .find_map(|scope| scope.get(storage_name))
                .copied());
        }

        Ok(None)
    }

    fn set_local_type(&mut self, name: &str, ty: WasmType) {
        if let Some(scope) = self.local_types.last_mut() {
            scope.insert(name.to_string(), ty);
        }
    }

    fn lookup_local_abi_type(&self, name: &str) -> Result<Option<WasmType>, CodeGenError> {
        if let Some(ty) = self.lookup_active_local_abi_type(name)? {
            return Ok(Some(ty));
        }
        if self.has_active_local_binding(name) {
            return Ok(None);
        }
        if let Some(source_ty) = self.global_source_types.get(name) {
            return self.convert_type(source_ty).map(Some);
        }

        Ok(self.global_types.get(name).copied())
    }

    fn set_local_source_type(&mut self, name: &str, ty: Type) {
        if let Some(scope) = self.local_source_types.last_mut() {
            scope.insert(name.to_string(), ty);
        }
    }

    fn lookup_local_source_type(&self, name: &str) -> Option<Type> {
        if let Some(local_name) = self.lookup_local_alias(name) {
            for scope in self.local_source_types.iter().rev() {
                if let Some(ty) = scope.get(local_name) {
                    return Some(ty.clone());
                }
            }
        }

        for scope in self.local_source_types.iter().rev() {
            if let Some(ty) = scope.get(name) {
                return Some(ty.clone());
            }
        }
        self.global_source_types.get(name).cloned()
    }

    fn set_generic_function_alias(&mut self, name: &str, function_name: String) {
        if let Some(scope) = self.generic_function_aliases.last_mut() {
            scope.insert(name.to_string(), function_name);
        }
    }

    fn clear_generic_function_alias(&mut self, name: &str) {
        if let Some(scope) = self.generic_function_aliases.last_mut() {
            scope.remove(name);
        }
    }

    /// The builtin that a call to `name` resolves to, or `None` when `name`
    /// is not a builtin call target.
    ///
    /// Every code generation site that treats `identity`, `map`, `filter` or
    /// `fold` as a builtin asks this one function. A top-level function that
    /// the program defines under one of these names shadows the builtin, so
    /// the name is then an ordinary user function. A reference that module
    /// resolution spelled with the builtin marker always names the builtin,
    /// because code of another module was written against it.
    fn builtin_call_target(&self, name: &str) -> Option<&'static str> {
        const BUILTIN_CALL_TARGETS: [&str; 4] = crate::ast::SHADOWABLE_BUILTIN_FUNCTIONS;
        if let Some(builtin) = crate::ast::builtin_reference_target(name) {
            return BUILTIN_CALL_TARGETS
                .into_iter()
                .find(|candidate| *candidate == builtin);
        }
        if self.user_function_names.contains(name) {
            return None;
        }
        BUILTIN_CALL_TARGETS
            .into_iter()
            .find(|candidate| *candidate == name)
    }

    fn lookup_generic_function_alias(&self, name: &str) -> Option<String> {
        for idx in (0..self.generic_function_aliases.len()).rev() {
            if let Some(function_name) = self.generic_function_aliases[idx].get(name) {
                return Some(function_name.clone());
            }

            if self
                .active_local_bindings
                .get(idx)
                .is_some_and(|scope| scope.contains(name))
            {
                return None;
            }
        }

        None
    }

    fn set_deferred_lambda_alias(&mut self, name: &str, callable: Expr) {
        if let Some(scope) = self.deferred_lambda_aliases.last_mut() {
            scope.insert(name.to_string(), callable);
        }
    }

    fn clear_deferred_lambda_alias(&mut self, name: &str) {
        if let Some(scope) = self.deferred_lambda_aliases.last_mut() {
            scope.remove(name);
        }
    }

    fn clear_visible_callable_aliases(&mut self, name: &str) {
        let Some(scope_idx) = (0..self.active_local_bindings.len())
            .rev()
            .find(|idx| self.active_local_bindings[*idx].contains(name))
        else {
            return;
        };

        if let Some(scope) = self.generic_function_aliases.get_mut(scope_idx) {
            scope.remove(name);
        }
        if let Some(scope) = self.deferred_lambda_aliases.get_mut(scope_idx) {
            scope.remove(name);
        }
    }

    fn lookup_deferred_lambda_alias(&self, name: &str) -> Option<Expr> {
        for idx in (0..self.deferred_lambda_aliases.len()).rev() {
            if let Some(callable) = self.deferred_lambda_aliases[idx].get(name) {
                return Some(callable.clone());
            }

            if self
                .active_local_bindings
                .get(idx)
                .is_some_and(|scope| scope.contains(name))
            {
                return None;
            }
        }

        None
    }

    fn is_deferred_callable_expr(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Lambda(_) => true,
            ExprKind::Then(then) => {
                self.expr_is_replay_safe_for_deferred_callable(&then.condition)
                    && then.else_ifs.iter().all(|(condition, block)| {
                        self.expr_is_replay_safe_for_deferred_callable(condition)
                            && self.block_result_is_deferred_callable_with_bindings(
                                block,
                                &HashMap::new(),
                            )
                    })
                    && self.block_result_is_deferred_callable_with_bindings(
                        &then.then_block,
                        &HashMap::new(),
                    )
                    && then.else_block.as_ref().is_some_and(|block| {
                        self.block_result_is_deferred_callable_with_bindings(block, &HashMap::new())
                    })
            }
            ExprKind::Match(match_expr) => {
                let scrutinee_ty = self.infer_expr_source_type(&match_expr.expr);
                self.expr_is_replay_safe_for_deferred_callable(&match_expr.expr)
                    && !match_expr.arms.is_empty()
                    && match_expr.arms.iter().all(|arm| {
                        let mut arm_bindings = HashMap::new();
                        self.extend_pattern_source_bindings(
                            &arm.pattern,
                            scrutinee_ty.as_ref(),
                            &mut arm_bindings,
                        );
                        self.block_result_is_deferred_callable_with_bindings(
                            &arm.body,
                            &arm_bindings,
                        )
                    })
            }
            _ => false,
        }
    }

    #[allow(dead_code)]
    fn block_result_is_deferred_callable(&self, block: &BlockExpr) -> bool {
        self.block_result_is_deferred_callable_with_bindings(block, &HashMap::new())
    }

    fn block_result_is_deferred_callable_with_bindings(
        &self,
        block: &BlockExpr,
        bindings: &HashMap<String, Type>,
    ) -> bool {
        let Some(terminal) = self.block_terminal_expr(block) else {
            return false;
        };
        let terminal_is_callable = match &terminal.kind {
            ExprKind::Lambda(_) => true,
            ExprKind::Ident(name) => {
                matches!(bindings.get(name), Some(Type::Function(_, _)))
                    || self.has_local_callable_binding(name)
                    || (!self.has_active_local_binding(name)
                        && self.named_function_source_type(name).is_some())
            }
            _ => matches!(
                self.infer_expr_source_type_with_bindings(terminal, bindings),
                Some(Type::Function(_, _))
            ),
        };
        if !terminal_is_callable {
            return false;
        }

        let mut block_bindings = bindings.clone();
        for stmt in self.deferred_callable_prefix_statements(block) {
            let Stmt::Binding(bind) = stmt else {
                return false;
            };

            if bind.mutable {
                return false;
            }

            let Pattern::Ident(name) = &bind.pattern else {
                return false;
            };

            if name == "_"
                || !self.expr_is_replay_safe_for_deferred_callable_with_bindings(
                    &bind.value,
                    &block_bindings,
                )
            {
                return false;
            }

            let Some(source_ty) = bind.type_annotation.clone().or_else(|| {
                self.infer_expr_source_type_with_bindings(&bind.value, &block_bindings)
            }) else {
                return false;
            };

            if !Self::is_copyable_source_type(&source_ty) {
                return false;
            }

            block_bindings.insert(name.clone(), source_ty);
        }

        true
    }

    fn block_terminal_expr<'a>(&self, block: &'a BlockExpr) -> Option<&'a Expr> {
        if let Some(expr) = block.expr.as_deref() {
            return Some(expr);
        }

        match block.statements.last() {
            Some(Stmt::Expr(expr)) => Some(expr),
            _ => None,
        }
    }

    fn deferred_callable_prefix_statements<'a>(&self, block: &'a BlockExpr) -> &'a [Stmt] {
        if block.expr.is_some() {
            &block.statements
        } else if matches!(block.statements.last(), Some(Stmt::Expr(_))) {
            &block.statements[..block.statements.len() - 1]
        } else {
            &block.statements
        }
    }

    fn expr_is_replay_safe_for_deferred_callable(&self, expr: &Expr) -> bool {
        self.expr_is_replay_safe_for_deferred_callable_with_bindings(expr, &HashMap::new())
    }

    fn expr_is_replay_safe_for_deferred_callable_with_bindings(
        &self,
        expr: &Expr,
        bindings: &HashMap<String, Type>,
    ) -> bool {
        if let Some((variant, payload)) = Self::builtin_constructor_in_expr(expr) {
            return match (variant, payload) {
                (BuiltinVariant::OptionNone, None) => true,
                (_, Some(payload)) => {
                    self.expr_is_replay_safe_for_deferred_callable_with_bindings(payload, bindings)
                }
                _ => false,
            };
        }

        match &expr.kind {
            ExprKind::IntLit(_)
            | ExprKind::FloatLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::BoolLit(_)
            | ExprKind::Unit => true,
            ExprKind::Ident(name) => bindings
                .get(name)
                .cloned()
                .or_else(|| self.lookup_visible_value_source_type(name))
                .as_ref()
                .is_some_and(Self::is_copyable_source_type),
            ExprKind::Binary(binary) => {
                self.expr_is_replay_safe_for_deferred_callable_with_bindings(&binary.left, bindings)
                    && self.expr_is_replay_safe_for_deferred_callable_with_bindings(
                        &binary.right,
                        bindings,
                    )
            }
            ExprKind::Unary(unary) => {
                self.expr_is_replay_safe_for_deferred_callable_with_bindings(&unary.expr, bindings)
            }
            ExprKind::Cast(cast) => {
                self.expr_is_replay_safe_for_deferred_callable_with_bindings(&cast.expr, bindings)
            }
            ExprKind::ListLit(elements) | ExprKind::ArrayLit(elements) => {
                elements.iter().all(|element| {
                    self.expr_is_replay_safe_for_deferred_callable_with_bindings(element, bindings)
                })
            }
            ExprKind::RangeLit(range) => {
                self.expr_is_replay_safe_for_deferred_callable_with_bindings(&range.start, bindings)
                    && self.expr_is_replay_safe_for_deferred_callable_with_bindings(
                        &range.end, bindings,
                    )
            }
            _ => false,
        }
    }

    fn is_copyable_source_type(ty: &Type) -> bool {
        match ty {
            Type::Named(name) => {
                matches!(
                    name.as_str(),
                    "Int32" | "Int64" | "Float64" | "Boolean" | "Char" | "Unit"
                )
            }
            Type::Generic(name, args) if name == "Option" => {
                args.first().is_some_and(Self::is_copyable_source_type)
            }
            Type::Generic(name, args) if name == "Result" && args.len() == 2 => {
                Self::is_copyable_source_type(&args[0]) && Self::is_copyable_source_type(&args[1])
            }
            Type::Generic(name, args) if name == "Array" => {
                args.first().is_some_and(Self::is_copyable_source_type)
            }
            _ => false,
        }
    }

    fn generic_function_alias_target(&self, expr: &Expr) -> Option<String> {
        let ExprKind::Ident(name) = &expr.kind else {
            return None;
        };

        if let Some(function_name) = self.lookup_generic_function_alias(name) {
            return Some(function_name);
        }

        if self.builtin_call_target(name).is_some() {
            return Some(name.clone());
        }

        let sig = self.function_source_sigs.get(name)?;
        if sig.type_params.is_empty() || !self.function_decls.contains_key(name) {
            return None;
        }

        Some(name.clone())
    }

    #[allow(dead_code)]
    fn bind_local(&mut self, name: &str, idx: u32) {
        self.add_local(name, idx);
    }

    #[allow(dead_code)]
    fn next_local_index(&self) -> u32 {
        let mut max_idx = 0;
        for scope in &self.locals {
            for idx in scope.values() {
                max_idx = max_idx.max(*idx);
            }
        }
        max_idx + 1
    }

    fn collect_locals_from_pattern(
        &mut self,
        pattern: &Pattern,
        ty: &WasmType,
        source_ty: Option<&Type>,
        locals: &mut Vec<(String, WasmType)>,
    ) -> Result<(), CodeGenError> {
        match pattern {
            Pattern::Ident(name) => {
                locals.push((name.clone(), *ty));
                self.set_local_type(name, *ty);
                if let Some(source_ty) = source_ty {
                    self.set_local_source_type(name, source_ty.clone());
                }
            }
            Pattern::RecordDestruct {
                type_name,
                fields,
                rest,
            } => {
                self.collect_record_pattern_locals(
                    type_name,
                    source_ty,
                    fields,
                    rest.as_ref(),
                    locals,
                )?;
            }
            Pattern::Record(record_name, fields) => {
                self.collect_record_pattern_locals(record_name, source_ty, fields, None, locals)?;
            }
            Pattern::ListCons(head, tail) => {
                let element_source_ty = self.list_element_source_type(source_ty);
                let element_wasm_ty = element_source_ty
                    .as_ref()
                    .map(|ty| self.convert_type(ty))
                    .transpose()?
                    .unwrap_or(*ty);
                self.collect_locals_from_pattern(
                    head,
                    &element_wasm_ty,
                    element_source_ty.as_ref(),
                    locals,
                )?;
                self.collect_locals_from_pattern(tail, ty, source_ty, locals)?;
            }
            Pattern::ListExact(patterns) => {
                let element_source_ty = self.list_element_source_type(source_ty);
                let element_wasm_ty = element_source_ty
                    .as_ref()
                    .map(|ty| self.convert_type(ty))
                    .transpose()?
                    .unwrap_or(*ty);
                for p in patterns {
                    self.collect_locals_from_pattern(
                        p,
                        &element_wasm_ty,
                        element_source_ty.as_ref(),
                        locals,
                    )?;
                }
            }
            Pattern::Some(inner) => {
                let inner_source_ty = self.variant_payload_type(source_ty, "Some");
                let inner_wasm_ty = self.variant_payload_wasm_type(inner_source_ty)?;
                self.collect_locals_from_pattern(inner, &inner_wasm_ty, inner_source_ty, locals)?;
            }
            Pattern::Ok(inner) => {
                let inner_source_ty = self.variant_payload_type(source_ty, "Ok");
                let inner_wasm_ty = self.variant_payload_wasm_type(inner_source_ty)?;
                self.collect_locals_from_pattern(inner, &inner_wasm_ty, inner_source_ty, locals)?;
            }
            Pattern::Err(inner) => {
                let inner_source_ty = self.variant_payload_type(source_ty, "Err");
                let inner_wasm_ty = self.variant_payload_wasm_type(inner_source_ty)?;
                self.collect_locals_from_pattern(inner, &inner_wasm_ty, inner_source_ty, locals)?;
            }
            Pattern::EnumVariant {
                enum_name,
                variant_name,
                payload: Some(inner),
            } => {
                let inner_source_ty = self
                    .enum_variant_payload_type(enum_name, variant_name)
                    .cloned();
                let inner_wasm_ty = self.variant_payload_wasm_type(inner_source_ty.as_ref())?;
                self.collect_locals_from_pattern(
                    inner,
                    &inner_wasm_ty,
                    inner_source_ty.as_ref(),
                    locals,
                )?;
            }
            Pattern::Wildcard
            | Pattern::None
            | Pattern::EnumVariant { payload: None, .. }
            | Pattern::EmptyList
            | Pattern::Literal(_) => {
                // These patterns don't bind variables
            }
        }
        Ok(())
    }

    fn collect_pattern_scratch_locals(
        &self,
        pattern: &Pattern,
        ty: &WasmType,
        source_ty: Option<&Type>,
        prefix: &str,
        step: &mut usize,
        locals: &mut Vec<(String, WasmType)>,
    ) -> Result<(), CodeGenError> {
        let my_step = *step;
        *step += 1;

        match pattern {
            Pattern::Wildcard
            | Pattern::Ident(_)
            | Pattern::Literal(_)
            | Pattern::EmptyList
            | Pattern::None
            | Pattern::EnumVariant { payload: None, .. } => {}
            Pattern::ListExact(patterns) => {
                if !patterns.is_empty() {
                    let element_source_ty = self.list_element_source_type(source_ty);
                    let element_wasm_ty = element_source_ty
                        .as_ref()
                        .map(|t| self.convert_type(t))
                        .transpose()?
                        .unwrap_or(*ty);
                    for (i, p) in patterns.iter().enumerate() {
                        let elem_local = format!("{}_elem_{}_{}", prefix, my_step, i);
                        locals.push((elem_local, element_wasm_ty));
                        self.collect_pattern_scratch_locals(
                            p,
                            &element_wasm_ty,
                            element_source_ty.as_ref(),
                            prefix,
                            step,
                            locals,
                        )?;
                    }
                }
            }
            Pattern::ListCons(head_pattern, tail_pattern) => {
                let element_source_ty = self.list_element_source_type(source_ty);
                let element_wasm_ty = element_source_ty
                    .as_ref()
                    .map(|t| self.convert_type(t))
                    .transpose()?
                    .unwrap_or(*ty);
                let elem_local = format!("{}_elem_{}", prefix, my_step);
                let tail_local = format!("{}_tail_{}", prefix, my_step);
                locals.push((elem_local, element_wasm_ty));
                locals.push((tail_local, *ty));
                self.collect_pattern_scratch_locals(
                    head_pattern,
                    &element_wasm_ty,
                    element_source_ty.as_ref(),
                    prefix,
                    step,
                    locals,
                )?;
                self.collect_pattern_scratch_locals(
                    tail_pattern,
                    ty,
                    source_ty,
                    prefix,
                    step,
                    locals,
                )?;
            }
            Pattern::Some(inner) => {
                let payload_ty = self.variant_payload_type(source_ty, "Some");
                self.collect_variant_pattern_scratch_locals(
                    inner, payload_ty, prefix, my_step, step, locals,
                )?;
            }
            Pattern::Ok(inner) => {
                let payload_ty = self.variant_payload_type(source_ty, "Ok");
                self.collect_variant_pattern_scratch_locals(
                    inner, payload_ty, prefix, my_step, step, locals,
                )?;
            }
            Pattern::Err(inner) => {
                let payload_ty = self.variant_payload_type(source_ty, "Err");
                self.collect_variant_pattern_scratch_locals(
                    inner, payload_ty, prefix, my_step, step, locals,
                )?;
            }
            Pattern::EnumVariant {
                enum_name,
                variant_name,
                payload: Some(inner),
            } => {
                let payload_ty = self.enum_variant_payload_type(enum_name, variant_name);
                self.collect_variant_pattern_scratch_locals(
                    inner, payload_ty, prefix, my_step, step, locals,
                )?;
            }
            Pattern::Record(record_name, fields) => {
                self.collect_record_pattern_scratch_locals(
                    record_name,
                    source_ty,
                    fields,
                    None,
                    prefix,
                    my_step,
                    step,
                    locals,
                )?;
            }
            Pattern::RecordDestruct {
                type_name,
                fields,
                rest,
            } => {
                self.collect_record_pattern_scratch_locals(
                    type_name,
                    source_ty,
                    fields,
                    rest.as_ref(),
                    prefix,
                    my_step,
                    step,
                    locals,
                )?;
            }
        }

        Ok(())
    }

    fn collect_variant_pattern_scratch_locals(
        &self,
        inner: &Pattern,
        payload_ty: Option<&Type>,
        prefix: &str,
        my_step: usize,
        step: &mut usize,
        locals: &mut Vec<(String, WasmType)>,
    ) -> Result<(), CodeGenError> {
        if !matches!(inner, Pattern::Ident(_) | Pattern::Wildcard) {
            let payload_wasm_ty = self.variant_payload_wasm_type(payload_ty)?;
            let payload_local = format!("{}_payload_{}", prefix, my_step);
            locals.push((payload_local, payload_wasm_ty));
            self.collect_pattern_scratch_locals(
                inner,
                &payload_wasm_ty,
                payload_ty,
                prefix,
                step,
                locals,
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_record_pattern_scratch_locals(
        &self,
        record_name: &str,
        source_ty: Option<&Type>,
        fields: &[(String, Pattern)],
        rest: Option<&String>,
        prefix: &str,
        my_step: usize,
        step: &mut usize,
        locals: &mut Vec<(String, WasmType)>,
    ) -> Result<(), CodeGenError> {
        if let Some(rest_name) = rest {
            if rest_name != "_" {
                locals.push((format!("{}_rest_tmp_{}", prefix, my_step), WasmType::I32));
            }
        }

        for (field_index, (field_name, field_pattern)) in fields.iter().enumerate() {
            if !matches!(
                field_pattern,
                Pattern::Ident(_) | Pattern::Wildcard | Pattern::Literal(_)
            ) {
                let field_type = self
                    .instantiated_record_field_type_by_name(record_name, source_ty, field_name)
                    .ok_or_else(|| {
                        CodeGenError::NotImplemented(format!(
                            "field destructuring for {} in record {}",
                            field_name, record_name
                        ))
                    })?;
                let field_wasm_ty = self.convert_type(&field_type)?;
                let field_local = format!("{}_field_{}_{}", prefix, my_step, field_index);
                locals.push((field_local, field_wasm_ty));
                self.collect_pattern_scratch_locals(
                    field_pattern,
                    &field_wasm_ty,
                    Some(&field_type),
                    prefix,
                    step,
                    locals,
                )?;
            }
        }

        Ok(())
    }

    fn collect_record_pattern_locals(
        &mut self,
        record_name: &str,
        source_ty: Option<&Type>,
        fields: &[(String, Pattern)],
        rest: Option<&String>,
        locals: &mut Vec<(String, WasmType)>,
    ) -> Result<(), CodeGenError> {
        if let Some(rest_name) = rest {
            if rest_name != "_" {
                let residual_name = self.ensure_residual_record_definition(record_name, fields)?;
                locals.push((rest_name.clone(), WasmType::I32));
                self.set_local_type(rest_name, WasmType::I32);
                self.set_local_source_type(rest_name, Type::Named(residual_name));
            }
        }

        for (field_name, field_pattern) in fields {
            let field_type = self
                .instantiated_record_field_type_by_name(record_name, source_ty, field_name)
                .ok_or_else(|| {
                    CodeGenError::NotImplemented(format!(
                        "field destructuring for {} in record {}",
                        field_name, record_name
                    ))
                })?;
            let wasm_type = self.convert_type(&field_type)?;
            self.collect_locals_from_pattern(field_pattern, &wasm_type, Some(&field_type), locals)?;
        }

        Ok(())
    }

    fn infer_unannotated_list_binding_source_type_from_later_array_use(
        &self,
        name: &str,
        value: &Expr,
        later_statements: &[Stmt],
        final_expr: Option<&Expr>,
    ) -> Option<Type> {
        let ExprKind::ListLit(items) = &value.kind else {
            return None;
        };

        let literal_elem_ty = self.infer_collection_element_source_type(items);
        let mut found_array_use = false;
        let mut contextual_elem_ty = None;

        for stmt in later_statements {
            Self::merge_array_use(
                &mut found_array_use,
                &mut contextual_elem_ty,
                self.find_array_use_for_ident_in_stmt(name, stmt),
            );
            if contextual_elem_ty.is_some() {
                break;
            }
        }

        if contextual_elem_ty.is_none() {
            if let Some(expr) = final_expr {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut contextual_elem_ty,
                    self.find_array_use_for_ident_in_expr(name, expr),
                );
            }
        }

        if !found_array_use {
            return None;
        }

        literal_elem_ty
            .or(contextual_elem_ty)
            .map(|elem| Type::Generic("Array".to_string(), vec![elem]))
    }

    fn merge_array_use(
        found: &mut bool,
        elem_ty: &mut Option<Type>,
        candidate: (bool, Option<Type>),
    ) {
        if candidate.0 {
            *found = true;
            if elem_ty.is_none() {
                *elem_ty = candidate.1;
            }
        }
    }

    fn find_array_use_for_ident_in_stmt(&self, name: &str, stmt: &Stmt) -> (bool, Option<Type>) {
        match stmt {
            Stmt::Binding(bind) => {
                let found = self.find_array_use_for_ident_in_expr(name, &bind.value);
                if Self::pattern_binds_name(&bind.pattern, name) {
                    return found;
                }
                found
            }
            Stmt::Assignment(assign) => self.find_array_use_for_ident_in_expr(name, &assign.value),
            Stmt::Expr(expr) => self.find_array_use_for_ident_in_expr(name, expr),
        }
    }

    fn find_array_use_for_ident_in_block(
        &self,
        name: &str,
        block: &BlockExpr,
    ) -> (bool, Option<Type>) {
        let mut found_array_use = false;
        let mut elem_ty = None;

        for stmt in &block.statements {
            Self::merge_array_use(
                &mut found_array_use,
                &mut elem_ty,
                self.find_array_use_for_ident_in_stmt(name, stmt),
            );
            if matches!(stmt, Stmt::Binding(bind) if Self::pattern_binds_name(&bind.pattern, name))
            {
                return (found_array_use, elem_ty);
            }
        }

        if let Some(expr) = &block.expr {
            Self::merge_array_use(
                &mut found_array_use,
                &mut elem_ty,
                self.find_array_use_for_ident_in_expr(name, expr),
            );
        }

        (found_array_use, elem_ty)
    }

    fn find_array_use_for_ident_in_expr(&self, name: &str, expr: &Expr) -> (bool, Option<Type>) {
        let mut found_array_use = false;
        let mut elem_ty = None;

        if let ExprKind::Call(call) = &expr.kind {
            Self::merge_array_use(
                &mut found_array_use,
                &mut elem_ty,
                self.direct_array_use_for_ident(name, call),
            );
        }

        match &expr.kind {
            ExprKind::Call(call) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &call.function),
                );
                for arg in &call.args {
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_expr(name, arg),
                    );
                }
            }
            ExprKind::Binary(binary) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &binary.left),
                );
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &binary.right),
                );
            }
            ExprKind::Unary(unary) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &unary.expr),
                );
            }
            ExprKind::Cast(cast) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &cast.expr),
                );
            }
            ExprKind::Pipe(pipe) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &pipe.expr),
                );
                if let PipeTarget::Expr(target) = &pipe.target {
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_expr(name, target),
                    );
                }
            }
            ExprKind::Block(block) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_block(name, block),
                );
            }
            ExprKind::Then(then) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &then.condition),
                );
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_block(name, &then.then_block),
                );
                for (condition, block) in &then.else_ifs {
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_expr(name, condition),
                    );
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_block(name, block),
                    );
                }
                if let Some(block) = &then.else_block {
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_block(name, block),
                    );
                }
            }
            ExprKind::While(while_expr) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &while_expr.condition),
                );
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_block(name, &while_expr.body),
                );
            }
            ExprKind::Match(match_expr) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &match_expr.expr),
                );
                for arm in &match_expr.arms {
                    if !Self::pattern_binds_name(&arm.pattern, name) {
                        Self::merge_array_use(
                            &mut found_array_use,
                            &mut elem_ty,
                            self.find_array_use_for_ident_in_block(name, &arm.body),
                        );
                    }
                }
            }
            ExprKind::With(with_expr) => {
                let mut shadows_body = false;
                for binding in &with_expr.bindings {
                    match binding {
                        FieldInit::Field {
                            name: field_name,
                            value,
                        } => {
                            Self::merge_array_use(
                                &mut found_array_use,
                                &mut elem_ty,
                                self.find_array_use_for_ident_in_expr(name, value),
                            );
                            shadows_body |= field_name == name;
                        }
                        FieldInit::Spread(value) => {
                            Self::merge_array_use(
                                &mut found_array_use,
                                &mut elem_ty,
                                self.find_array_use_for_ident_in_expr(name, value),
                            );
                        }
                    }
                }
                if !shadows_body {
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_block(name, &with_expr.body),
                    );
                }
            }
            ExprKind::WithLifetime(with_lifetime) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_block(name, &with_lifetime.body),
                );
            }
            ExprKind::Lambda(lambda) => {
                if !lambda.params.iter().any(|param| param.name == name) {
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_expr(name, &lambda.body),
                    );
                }
            }
            ExprKind::RecordLit(record) => {
                for field in &record.fields {
                    let value = match field {
                        FieldInit::Field { value, .. } | FieldInit::Spread(value) => value,
                    };
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_expr(name, value),
                    );
                }
            }
            ExprKind::Clone(clone) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &clone.base),
                );
                for field in &clone.updates.fields {
                    let value = match field {
                        FieldInit::Field { value, .. } | FieldInit::Spread(value) => value,
                    };
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_expr(name, value),
                    );
                }
            }
            ExprKind::PrototypeClone(prototype) => {
                for field in &prototype.updates.fields {
                    let value = match field {
                        FieldInit::Field { value, .. } | FieldInit::Spread(value) => value,
                    };
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_expr(name, value),
                    );
                }
            }
            ExprKind::Freeze(inner)
            | ExprKind::Await(inner)
            | ExprKind::Spawn(inner)
            | ExprKind::FieldAccess(inner, _)
            | ExprKind::Return(Some(inner)) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, inner),
                );
            }
            ExprKind::ListLit(elements) | ExprKind::ArrayLit(elements) => {
                for element in elements {
                    Self::merge_array_use(
                        &mut found_array_use,
                        &mut elem_ty,
                        self.find_array_use_for_ident_in_expr(name, element),
                    );
                }
            }
            ExprKind::RangeLit(range) => {
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &range.start),
                );
                Self::merge_array_use(
                    &mut found_array_use,
                    &mut elem_ty,
                    self.find_array_use_for_ident_in_expr(name, &range.end),
                );
            }
            ExprKind::IntLit(_)
            | ExprKind::FloatLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::BoolLit(_)
            | ExprKind::Unit
            | ExprKind::Ident(_)
            | ExprKind::VariantRef(_)
            | ExprKind::Break
            | ExprKind::Continue
            | ExprKind::Return(None) => {}
        }

        (found_array_use, elem_ty)
    }

    fn direct_array_use_for_ident(&self, name: &str, call: &CallExpr) -> (bool, Option<Type>) {
        let ExprKind::Ident(func_name) = &call.function.kind else {
            return (false, None);
        };
        if !matches!(func_name.as_str(), "array_get" | "array_set") {
            return (false, None);
        }
        let Some(ExprKind::Ident(arg_name)) = call.args.first().map(|arg| &arg.kind) else {
            return (false, None);
        };
        if arg_name != name {
            return (false, None);
        }

        let elem_ty = if func_name == "array_set" {
            call.args
                .get(2)
                .and_then(|arg| self.infer_expr_source_type(arg))
        } else {
            None
        };
        (true, elem_ty)
    }

    fn pattern_binds_name(pattern: &Pattern, name: &str) -> bool {
        match pattern {
            Pattern::Ident(binding) => binding == name,
            Pattern::Record(_, fields) => fields
                .iter()
                .any(|(_, field_pattern)| Self::pattern_binds_name(field_pattern, name)),
            Pattern::RecordDestruct { fields, rest, .. } => {
                rest.as_ref().is_some_and(|binding| binding == name)
                    || fields
                        .iter()
                        .any(|(_, field_pattern)| Self::pattern_binds_name(field_pattern, name))
            }
            Pattern::Some(inner) | Pattern::Ok(inner) | Pattern::Err(inner) => {
                Self::pattern_binds_name(inner, name)
            }
            Pattern::EnumVariant {
                payload: Some(inner),
                ..
            } => Self::pattern_binds_name(inner, name),
            Pattern::ListCons(head, tail) => {
                Self::pattern_binds_name(head, name) || Self::pattern_binds_name(tail, name)
            }
            Pattern::ListExact(patterns) => patterns
                .iter()
                .any(|pattern| Self::pattern_binds_name(pattern, name)),
            Pattern::Wildcard
            | Pattern::Literal(_)
            | Pattern::None
            | Pattern::EnumVariant { payload: None, .. }
            | Pattern::EmptyList => false,
        }
    }

    fn collect_locals_from_block(
        &mut self,
        block: &BlockExpr,
        locals: &mut Vec<(String, WasmType)>,
    ) -> Result<(), CodeGenError> {
        self.collect_locals_from_block_with_expected(block, locals, None)
    }

    fn collect_locals_from_block_with_expected(
        &mut self,
        block: &BlockExpr,
        locals: &mut Vec<(String, WasmType)>,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        for (stmt_index, stmt) in block.statements.iter().enumerate() {
            match stmt {
                Stmt::Binding(bind) => {
                    let source_ty = bind
                        .type_annotation
                        .clone()
                        .or_else(|| {
                            if let Pattern::Ident(name) = &bind.pattern {
                                self.infer_unannotated_binding_source_type_from_later_context(
                                    name,
                                    &bind.value,
                                    &block.statements[stmt_index + 1..],
                                    block.expr.as_deref(),
                                    expected_source,
                                )
                            } else {
                                None
                            }
                        })
                        .or_else(|| self.infer_expr_source_type(&bind.value));
                    let ty = if let Some(source_ty) = &source_ty {
                        self.convert_type(source_ty)?
                    } else {
                        self.infer_expr_type(&bind.value)?
                    };
                    // Extract variables from the pattern
                    if let Pattern::Ident(name) = &bind.pattern {
                        let local_name = self.collect_binding_local_name(bind, name, ty);
                        locals.push((local_name.clone(), ty));
                        self.set_local_type(&local_name, ty);
                        self.set_local_type(name, ty);
                        if let Some(source_ty) = &source_ty {
                            self.set_local_source_type(&local_name, source_ty.clone());
                            self.set_local_source_type(name, source_ty.clone());
                            self.register_record_var_type(name, source_ty);
                        }
                        if let Some(annotation) = &bind.type_annotation {
                            self.register_record_var_type(name, annotation);
                        }
                    } else {
                        let bind_id = self.alloc_node_id(Self::ast_node_key(bind.value.id, 3));
                        locals.push((format!("__pat_bind_scrutinee_{}", bind_id), ty));
                        let mut step = 0usize;
                        self.collect_pattern_scratch_locals(
                            &bind.pattern,
                            &ty,
                            source_ty.as_ref(),
                            &format!("__pb{}", bind_id),
                            &mut step,
                            locals,
                        )?;
                        self.collect_locals_from_pattern(
                            &bind.pattern,
                            &ty,
                            source_ty.as_ref(),
                            locals,
                        )?;
                    }
                    // Also collect locals from the value expression
                    self.collect_locals_from_expr(&bind.value, locals)?;

                    // Local declaration collection runs before body emission so
                    // Wasm locals can be declared in the function header. Mirror
                    // source-order callable visibility during that prepass, then
                    // generate_function restores the entry state before emission.
                    if let Pattern::Ident(name) = &bind.pattern {
                        let generic_function_alias = if bind.type_annotation.is_none() {
                            self.generic_function_alias_target(&bind.value)
                        } else {
                            None
                        };
                        let deferred_callable_alias = if bind.type_annotation.is_none()
                            && source_ty.is_none()
                            && generic_function_alias.is_none()
                            && self.is_deferred_callable_expr(&bind.value)
                        {
                            Some((*bind.value).clone())
                        } else {
                            None
                        };

                        match (generic_function_alias, deferred_callable_alias) {
                            (Some(function_name), _) => {
                                self.clear_deferred_lambda_alias(name);
                                self.set_generic_function_alias(name, function_name);
                            }
                            (None, Some(callable)) => {
                                self.clear_generic_function_alias(name);
                                self.set_deferred_lambda_alias(name, callable);
                            }
                            (None, None) => {
                                self.clear_generic_function_alias(name);
                                self.clear_deferred_lambda_alias(name);
                            }
                        }
                        self.activate_local_binding(name);
                    } else {
                        let mut names = HashSet::new();
                        self.collect_pattern_bindings_for_codegen(&bind.pattern, &mut names);
                        for name in names {
                            self.activate_local_binding(&name);
                        }
                    }
                }
                Stmt::Assignment(assign) => {
                    // Assignments don't create new locals, but they can finalize the source type
                    // of an ambiguous mutable binding such as `mut val items = []`.
                    if self.lookup_local_source_type(&assign.name).is_none() {
                        if let Some(source_ty) = self.infer_expr_source_type(&assign.value) {
                            let storage_name = self
                                .lookup_local_alias(&assign.name)
                                .map(str::to_string)
                                .unwrap_or_else(|| assign.name.clone());
                            self.set_local_source_type(&storage_name, source_ty.clone());
                            self.set_local_source_type(&assign.name, source_ty);
                        }
                    }
                    self.collect_locals_from_expr(&assign.value, locals)?;
                    // Mirror emission order: the RHS sees the previous value,
                    // then assignment invalidates aliases for the nearest
                    // visible target binding (which may live in an outer scope).
                    self.clear_visible_callable_aliases(&assign.name);
                }
                Stmt::Expr(expr) => {
                    // Check for nested blocks and match expressions
                    self.collect_locals_from_expr(expr, locals)?;
                }
            }
        }

        // Check the return expression for nested blocks
        if let Some(expr) = &block.expr {
            self.collect_locals_from_expr_with_expected(expr, locals, expected_source)?;
        }

        Ok(())
    }

    fn applicable_receiver_method_wasm_result(&self, name: &str, receiver: &Expr) -> Option<bool> {
        let target_name = self
            .resolve_applicable_receiver_method_for_expr(name, receiver)
            .ok()??;
        self.functions
            .get(&target_name)
            .map(|signature| signature.result.is_some())
    }

    fn form_method_wasm_result(&self, name: &str, receiver: &Expr) -> Option<bool> {
        let target_name = self
            .resolve_form_method_for_expr(name, receiver, None)
            .ok()??;
        self.functions
            .get(&target_name)
            .map(|signature| signature.result.is_some())
    }

    fn expr_leaves_value(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Pipe(pipe) => {
                match &pipe.target {
                    PipeTarget::Ident(name) => {
                        if self.has_local_callable_binding(name) {
                            true
                        } else if let Some(has_result) =
                            self.form_method_wasm_result(name, &pipe.expr)
                        {
                            has_result || self.current_function != Some("main".to_string())
                        } else if matches!(name.as_str(), "print" | "println") {
                            self.current_function != Some("main".to_string())
                        } else if let Some(sig) = self.functions.get(name) {
                            // Void pipe calls synthesize a Unit value outside main.
                            sig.result.is_some()
                                || self.current_function != Some("main".to_string())
                        } else {
                            // Builtin verbs such as `identity` pass the value
                            // through. An unknown verb never gets this far:
                            // generate_pipe_expr rejects it.
                            true
                        }
                    }
                    PipeTarget::Expr(target_expr) => {
                        if let ExprKind::Ident(func_name) = &target_expr.kind {
                            if self.has_local_callable_binding(func_name) {
                                true
                            } else if let Some(has_result) =
                                self.form_method_wasm_result(func_name, &pipe.expr)
                            {
                                has_result || self.current_function != Some("main".to_string())
                            } else if matches!(func_name.as_str(), "print" | "println") {
                                self.current_function != Some("main".to_string())
                            } else if let Some(sig) = self.functions.get(func_name) {
                                sig.result.is_some()
                                    || self.current_function != Some("main".to_string())
                            } else {
                                true
                            }
                        } else {
                            true
                        }
                    }
                }
            }
            ExprKind::Call(call) => {
                if let ExprKind::Ident(func_name) = &call.function.kind {
                    if self.has_local_callable_binding(func_name) {
                        true
                    } else if let Some(has_result) = call.args.first().and_then(|receiver| {
                        self.applicable_receiver_method_wasm_result(func_name, receiver)
                    }) {
                        has_result || self.current_function != Some("main".to_string())
                    } else if matches!(func_name.as_str(), "print" | "println") {
                        false
                    } else if let Some(sig) = self.functions.get(func_name) {
                        sig.result.is_some()
                            || (self.current_function != Some("main".to_string())
                                && self.function_source_sigs.get(func_name).is_some_and(
                                    |source_sig| {
                                        source_sig
                                            .params
                                            .iter()
                                            .any(|param| matches!(param, Type::Function(_, _)))
                                    },
                                ))
                    } else {
                        true
                    }
                } else {
                    true
                }
            }
            ExprKind::Block(block) => {
                if let Some(expr) = &block.expr {
                    self.expr_leaves_value(expr)
                } else {
                    match block.statements.last() {
                        Some(Stmt::Expr(expr)) => self.expr_leaves_value(expr),
                        Some(Stmt::Binding(_) | Stmt::Assignment(_)) => false,
                        None => true,
                    }
                }
            }
            ExprKind::Break | ExprKind::Continue | ExprKind::Return(_) => false,
            // Most other expressions leave values
            _ => true,
        }
    }

    fn is_unit_source_type(ty: &Type) -> bool {
        matches!(ty, Type::Named(name) if name == "Unit")
    }

    fn expr_synthesizes_unit_value(&self, expr: &Expr) -> bool {
        if self.current_function == Some("main".to_string()) {
            return false;
        }

        match &expr.kind {
            ExprKind::Call(call) => {
                if let ExprKind::Ident(func_name) = &call.function.kind {
                    if self.has_local_callable_binding(func_name) {
                        return self
                            .infer_expr_source_type(expr)
                            .is_some_and(|ty| Self::is_unit_source_type(&ty));
                    }
                    if let Some(has_result) = call.args.first().and_then(|receiver| {
                        self.applicable_receiver_method_wasm_result(func_name, receiver)
                    }) {
                        return !has_result && self.current_function != Some("main".to_string());
                    }
                    if self.functions.contains_key(func_name) {
                        let target_name = self.resolve_builtin_abi_function(func_name, &call.args);
                        return self.current_function != Some("main".to_string())
                            && self
                                .function_source_sigs
                                .get(&target_name)
                                .is_some_and(|sig| {
                                    sig.params
                                        .iter()
                                        .any(|param| matches!(param, Type::Function(_, _)))
                                });
                    }
                }
                false
            }
            ExprKind::Pipe(pipe) => match &pipe.target {
                PipeTarget::Ident(name) if self.has_local_callable_binding(name) => self
                    .infer_expr_source_type(expr)
                    .is_some_and(|ty| Self::is_unit_source_type(&ty)),
                PipeTarget::Ident(name)
                    if self.form_method_wasm_result(name, &pipe.expr).is_some() =>
                {
                    self.form_method_wasm_result(name, &pipe.expr) == Some(false)
                        && self.current_function != Some("main".to_string())
                }
                PipeTarget::Ident(name) if matches!(name.as_str(), "print" | "println") => {
                    self.current_function != Some("main".to_string())
                }
                PipeTarget::Ident(name) => self.functions.get(name).is_some_and(|sig| {
                    sig.result.is_none() && self.current_function != Some("main".to_string())
                }),
                PipeTarget::Expr(target) => {
                    if let ExprKind::Ident(name) = &target.kind {
                        if self.has_local_callable_binding(name) {
                            self.infer_expr_source_type(expr)
                                .is_some_and(|ty| Self::is_unit_source_type(&ty))
                        } else if let Some(has_result) =
                            self.form_method_wasm_result(name, &pipe.expr)
                        {
                            !has_result && self.current_function != Some("main".to_string())
                        } else {
                            (matches!(name.as_str(), "print" | "println")
                                || self
                                    .functions
                                    .get(name)
                                    .is_some_and(|sig| sig.result.is_none()))
                                && self.current_function != Some("main".to_string())
                        }
                    } else {
                        false
                    }
                }
            },
            _ => false,
        }
    }

    fn max_record_tmp_depth_in_block(block: &BlockExpr) -> usize {
        Self::max_tmp_depth_in_block(block, false)
    }

    fn max_record_tmp_depth_in_expr(expr: &Expr) -> usize {
        Self::max_tmp_depth_in_expr(expr, false)
    }

    fn max_list_tmp_depth_in_block(block: &BlockExpr) -> usize {
        Self::max_tmp_depth_in_block(block, true)
    }

    fn max_list_tmp_depth_in_expr(expr: &Expr) -> usize {
        Self::max_tmp_depth_in_expr(expr, true)
    }

    fn max_tmp_depth_in_block(block: &BlockExpr, count_lists: bool) -> usize {
        let stmt_depth = block
            .statements
            .iter()
            .map(|stmt| Self::max_tmp_depth_in_stmt(stmt, count_lists))
            .max()
            .unwrap_or(0);
        let expr_depth = block
            .expr
            .as_deref()
            .map(|expr| Self::max_tmp_depth_in_expr(expr, count_lists))
            .unwrap_or(0);
        stmt_depth.max(expr_depth)
    }

    fn max_tmp_depth_in_stmt(stmt: &Stmt, count_lists: bool) -> usize {
        match stmt {
            Stmt::Binding(bind) => {
                let expr_depth = Self::max_tmp_depth_in_expr(&bind.value, count_lists);
                if count_lists {
                    expr_depth
                } else {
                    expr_depth.max(Self::max_record_tmp_depth_in_pattern(&bind.pattern))
                }
            }
            Stmt::Assignment(assign) => Self::max_tmp_depth_in_expr(&assign.value, count_lists),
            Stmt::Expr(expr) => Self::max_tmp_depth_in_expr(expr, count_lists),
        }
    }

    fn max_tmp_depth_in_expr(expr: &Expr, count_lists: bool) -> usize {
        match &expr.kind {
            ExprKind::RecordLit(record) => {
                let child = Self::max_tmp_depth_in_record_lit_fields(record, count_lists);
                if count_lists {
                    child
                } else {
                    1 + child
                }
            }
            ExprKind::Clone(clone) => Self::max_tmp_depth_in_expr(&clone.base, count_lists).max(
                Self::max_tmp_depth_in_record_lit(&clone.updates, count_lists),
            ),
            ExprKind::Freeze(inner)
            | ExprKind::Await(inner)
            | ExprKind::Spawn(inner)
            | ExprKind::Return(Some(inner)) => Self::max_tmp_depth_in_expr(inner, count_lists),
            ExprKind::Then(then) => {
                let else_if_depth = then
                    .else_ifs
                    .iter()
                    .map(|(condition, block)| {
                        Self::max_tmp_depth_in_expr(condition, count_lists)
                            .max(Self::max_tmp_depth_in_block(block, count_lists))
                    })
                    .max()
                    .unwrap_or(0);
                Self::max_tmp_depth_in_expr(&then.condition, count_lists)
                    .max(Self::max_tmp_depth_in_block(&then.then_block, count_lists))
                    .max(else_if_depth)
                    .max(
                        then.else_block
                            .as_ref()
                            .map(|block| Self::max_tmp_depth_in_block(block, count_lists))
                            .unwrap_or(0),
                    )
            }
            ExprKind::While(while_expr) => {
                Self::max_tmp_depth_in_expr(&while_expr.condition, count_lists)
                    .max(Self::max_tmp_depth_in_block(&while_expr.body, count_lists))
            }
            ExprKind::Match(match_expr) => {
                let arm_depth = match_expr
                    .arms
                    .iter()
                    .map(|arm| {
                        let body_depth = Self::max_tmp_depth_in_block(&arm.body, count_lists);
                        if count_lists {
                            body_depth
                        } else {
                            body_depth.max(Self::max_record_tmp_depth_in_pattern(&arm.pattern))
                        }
                    })
                    .max()
                    .unwrap_or(0);
                Self::max_tmp_depth_in_expr(&match_expr.expr, count_lists).max(arm_depth)
            }
            ExprKind::Call(call) => {
                let arg_depth = call
                    .args
                    .iter()
                    .map(|arg| Self::max_tmp_depth_in_expr(arg, count_lists))
                    .max()
                    .unwrap_or(0);
                Self::max_tmp_depth_in_expr(&call.function, count_lists).max(arg_depth)
            }
            ExprKind::Binary(binary) => Self::max_tmp_depth_in_expr(&binary.left, count_lists)
                .max(Self::max_tmp_depth_in_expr(&binary.right, count_lists)),
            ExprKind::Unary(unary) => Self::max_tmp_depth_in_expr(&unary.expr, count_lists),
            ExprKind::Cast(cast) => Self::max_tmp_depth_in_expr(&cast.expr, count_lists),
            ExprKind::Pipe(pipe) => {
                let target_depth = match &pipe.target {
                    PipeTarget::Ident(_) => 0,
                    PipeTarget::Expr(target) => Self::max_tmp_depth_in_expr(target, count_lists),
                };
                Self::max_tmp_depth_in_expr(&pipe.expr, count_lists).max(target_depth)
            }
            ExprKind::With(with) => {
                let binding_depth = with
                    .bindings
                    .iter()
                    .map(|field| Self::max_tmp_depth_in_field_init(field, count_lists))
                    .max()
                    .unwrap_or(0);
                binding_depth.max(Self::max_tmp_depth_in_block(&with.body, count_lists))
            }
            ExprKind::WithLifetime(with_lifetime) => {
                Self::max_tmp_depth_in_block(&with_lifetime.body, count_lists)
            }
            ExprKind::Block(block) => Self::max_tmp_depth_in_block(block, count_lists),
            ExprKind::FieldAccess(object, _) => Self::max_tmp_depth_in_expr(object, count_lists),
            ExprKind::ListLit(items) | ExprKind::ArrayLit(items) => {
                let child = items
                    .iter()
                    .map(|item| Self::max_tmp_depth_in_expr(item, count_lists))
                    .max()
                    .unwrap_or(0);
                if count_lists {
                    1 + child
                } else {
                    child
                }
            }
            ExprKind::RangeLit(range) => {
                let child = Self::max_tmp_depth_in_expr(&range.start, count_lists)
                    .max(Self::max_tmp_depth_in_expr(&range.end, count_lists));
                if count_lists {
                    1 + child
                } else {
                    child
                }
            }
            ExprKind::Lambda(lambda) => {
                if count_lists {
                    // Lambdas are emitted as separate Wasm functions with their own list_tmp slots.
                    0
                } else {
                    Self::max_tmp_depth_in_expr(&lambda.body, count_lists)
                }
            }
            ExprKind::PrototypeClone(proto_clone) => {
                Self::max_tmp_depth_in_record_lit(&proto_clone.updates, count_lists)
            }
            ExprKind::IntLit(_)
            | ExprKind::FloatLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::BoolLit(_)
            | ExprKind::Unit
            | ExprKind::Ident(_)
            | ExprKind::VariantRef(_)
            | ExprKind::Break
            | ExprKind::Continue
            | ExprKind::Return(None) => 0,
        }
    }

    fn max_tmp_depth_in_record_lit_fields(record: &RecordLit, count_lists: bool) -> usize {
        record
            .fields
            .iter()
            .map(|field| Self::max_tmp_depth_in_field_init(field, count_lists))
            .max()
            .unwrap_or(0)
    }

    fn max_tmp_depth_in_record_lit(record: &RecordLit, count_lists: bool) -> usize {
        let child = Self::max_tmp_depth_in_record_lit_fields(record, count_lists);
        if count_lists {
            child
        } else {
            1 + child
        }
    }

    fn max_tmp_depth_in_field_init(field: &FieldInit, count_lists: bool) -> usize {
        match field {
            FieldInit::Field { value, .. } | FieldInit::Spread(value) => {
                Self::max_tmp_depth_in_expr(value, count_lists)
            }
        }
    }

    fn max_record_tmp_depth_in_pattern(pattern: &Pattern) -> usize {
        match pattern {
            Pattern::Record(_, fields) => 1 + Self::max_record_tmp_depth_in_pattern_fields(fields),
            Pattern::RecordDestruct { fields, .. } => {
                1 + Self::max_record_tmp_depth_in_pattern_fields(fields)
            }
            Pattern::Some(inner) | Pattern::Ok(inner) | Pattern::Err(inner) => {
                Self::max_record_tmp_depth_in_pattern(inner)
            }
            Pattern::EnumVariant {
                payload: Some(inner),
                ..
            } => Self::max_record_tmp_depth_in_pattern(inner),
            Pattern::ListCons(head, tail) => Self::max_record_tmp_depth_in_pattern(head)
                .max(Self::max_record_tmp_depth_in_pattern(tail)),
            Pattern::ListExact(patterns) => patterns
                .iter()
                .map(|pattern| Self::max_record_tmp_depth_in_pattern(pattern))
                .max()
                .unwrap_or(0),
            Pattern::Wildcard
            | Pattern::Ident(_)
            | Pattern::Literal(_)
            | Pattern::None
            | Pattern::EnumVariant { payload: None, .. }
            | Pattern::EmptyList => 0,
        }
    }

    fn max_record_tmp_depth_in_pattern_fields(fields: &[(String, Pattern)]) -> usize {
        fields
            .iter()
            .map(|(_, pattern)| Self::max_record_tmp_depth_in_pattern(pattern))
            .max()
            .unwrap_or(0)
    }

    fn match_pattern_local_name(
        match_id: usize,
        arm_index: usize,
        binding_index: usize,
        source_name: &str,
    ) -> String {
        format!(
            "__match_{}_{}_{}_{}",
            match_id, arm_index, binding_index, source_name
        )
    }

    fn collect_pattern_binding_types(
        &self,
        pattern: &Pattern,
        source_ty: Option<&Type>,
        fallback_wasm_ty: WasmType,
        bindings: &mut Vec<(String, WasmType, Option<Type>)>,
    ) -> Result<(), CodeGenError> {
        match pattern {
            Pattern::Ident(name) => {
                let wasm_ty = source_ty
                    .map(|ty| self.convert_type(ty))
                    .transpose()?
                    .unwrap_or(fallback_wasm_ty);
                bindings.push((name.clone(), wasm_ty, source_ty.cloned()));
            }
            Pattern::Record(record_name, fields) => {
                self.collect_record_pattern_binding_types(
                    record_name,
                    source_ty,
                    fields,
                    None,
                    bindings,
                )?;
            }
            Pattern::RecordDestruct {
                type_name,
                fields,
                rest,
            } => {
                self.collect_record_pattern_binding_types(
                    type_name,
                    source_ty,
                    fields,
                    rest.as_ref(),
                    bindings,
                )?;
            }
            Pattern::ListCons(head, tail) => {
                let element_source_ty = self.list_element_source_type(source_ty);
                let element_wasm_ty = match element_source_ty.as_ref() {
                    Some(ty) => self.convert_type(ty)?,
                    None => {
                        return Err(CodeGenError::CannotInferType(
                            "cannot determine the element type of this list pattern".to_string(),
                        ))
                    }
                };
                self.collect_pattern_binding_types(
                    head,
                    element_source_ty.as_ref(),
                    element_wasm_ty,
                    bindings,
                )?;
                self.collect_pattern_binding_types(tail, source_ty, fallback_wasm_ty, bindings)?;
            }
            Pattern::ListExact(patterns) => {
                let element_source_ty = self.list_element_source_type(source_ty);
                let element_wasm_ty = match element_source_ty.as_ref() {
                    Some(ty) => self.convert_type(ty)?,
                    None => {
                        return Err(CodeGenError::CannotInferType(
                            "cannot determine the element type of this list pattern".to_string(),
                        ))
                    }
                };
                for pattern in patterns {
                    self.collect_pattern_binding_types(
                        pattern,
                        element_source_ty.as_ref(),
                        element_wasm_ty,
                        bindings,
                    )?;
                }
            }
            Pattern::Some(inner) => {
                let payload_ty = self.variant_payload_type(source_ty, "Some");
                let payload_wasm_ty = self.variant_payload_wasm_type(payload_ty)?;
                self.collect_pattern_binding_types(inner, payload_ty, payload_wasm_ty, bindings)?;
            }
            Pattern::Ok(inner) => {
                let payload_ty = self.variant_payload_type(source_ty, "Ok");
                let payload_wasm_ty = self.variant_payload_wasm_type(payload_ty)?;
                self.collect_pattern_binding_types(inner, payload_ty, payload_wasm_ty, bindings)?;
            }
            Pattern::Err(inner) => {
                let payload_ty = self.variant_payload_type(source_ty, "Err");
                let payload_wasm_ty = self.variant_payload_wasm_type(payload_ty)?;
                self.collect_pattern_binding_types(inner, payload_ty, payload_wasm_ty, bindings)?;
            }
            Pattern::EnumVariant {
                enum_name,
                variant_name,
                payload: Some(inner),
            } => {
                let payload_ty = self.enum_variant_payload_type(enum_name, variant_name);
                let payload_wasm_ty = self.variant_payload_wasm_type(payload_ty)?;
                self.collect_pattern_binding_types(inner, payload_ty, payload_wasm_ty, bindings)?;
            }
            Pattern::Wildcard
            | Pattern::None
            | Pattern::EnumVariant { payload: None, .. }
            | Pattern::EmptyList
            | Pattern::Literal(_) => {}
        }

        Ok(())
    }

    fn collect_record_pattern_binding_types(
        &self,
        record_name: &str,
        source_ty: Option<&Type>,
        fields: &[(String, Pattern)],
        rest: Option<&String>,
        bindings: &mut Vec<(String, WasmType, Option<Type>)>,
    ) -> Result<(), CodeGenError> {
        if let Some(rest_name) = rest {
            if rest_name != "_" {
                bindings.push((rest_name.clone(), WasmType::I32, None));
            }
        }

        for (field_name, field_pattern) in fields {
            let field_type = self
                .instantiated_record_field_type_by_name(record_name, source_ty, field_name)
                .ok_or_else(|| {
                    CodeGenError::NotImplemented(format!(
                        "field destructuring for {} in record {}",
                        field_name, record_name
                    ))
                })?;
            let wasm_type = self.convert_type(&field_type)?;
            self.collect_pattern_binding_types(
                field_pattern,
                Some(&field_type),
                wasm_type,
                bindings,
            )?;
        }

        Ok(())
    }

    fn collect_locals_from_expr(
        &mut self,
        expr: &Expr,
        locals: &mut Vec<(String, WasmType)>,
    ) -> Result<(), CodeGenError> {
        self.collect_locals_from_expr_with_expected(expr, locals, None)
    }

    fn collect_locals_from_expr_with_expected(
        &mut self,
        expr: &Expr,
        locals: &mut Vec<(String, WasmType)>,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        match &expr.kind {
            ExprKind::Binary(binary) => {
                self.collect_locals_from_expr(&binary.left, locals)?;
                self.collect_locals_from_expr(&binary.right, locals)?;
            }
            ExprKind::Unary(unary) => self.collect_locals_from_expr(&unary.expr, locals)?,
            ExprKind::Cast(cast) => {
                self.collect_locals_from_expr_with_expected(&cast.expr, locals, Some(&cast.target))?
            }
            ExprKind::ListLit(items) | ExprKind::ArrayLit(items) => {
                for item in items {
                    self.collect_locals_from_expr(item, locals)?;
                }
            }
            ExprKind::RecordLit(record) => {
                for field in &record.fields {
                    match field {
                        FieldInit::Field { value, .. } | FieldInit::Spread(value) => {
                            self.collect_locals_from_expr(value, locals)?
                        }
                    }
                }
            }

            ExprKind::Block(block) => {
                self.collect_locals_from_block_with_expected(block, locals, expected_source)?;
            }
            ExprKind::Match(match_expr) => {
                self.collect_locals_from_expr(&match_expr.expr, locals)?;
                let match_id = self.alloc_node_id(Self::ast_node_key(expr.id, 1));
                let scrutinee_source_ty = self.infer_expr_source_type(&match_expr.expr);
                let scrutinee_wasm_ty = if let Some(source_ty) = &scrutinee_source_ty {
                    self.convert_type(source_ty)?
                } else {
                    self.infer_expr_type(&match_expr.expr)?
                };
                locals.push((format!("__match_scrutinee_{}", match_id), scrutinee_wasm_ty));
                // Collect locals from match arms
                for (arm_index, arm) in match_expr.arms.iter().enumerate() {
                    self.push_scope();
                    let prefix = format!("__pm{}_{}", match_id, arm_index);
                    let mut step = 0usize;
                    self.collect_pattern_scratch_locals(
                        &arm.pattern,
                        &scrutinee_wasm_ty,
                        scrutinee_source_ty.as_ref(),
                        &prefix,
                        &mut step,
                        locals,
                    )?;
                    let mut pattern_locals = Vec::new();
                    self.collect_locals_from_pattern(
                        &arm.pattern,
                        &scrutinee_wasm_ty,
                        scrutinee_source_ty.as_ref(),
                        &mut pattern_locals,
                    )?;

                    for (binding_index, (name, ty)) in pattern_locals.iter().enumerate() {
                        let local_name = Self::match_pattern_local_name(
                            match_id,
                            arm_index,
                            binding_index,
                            name,
                        );
                        self.set_local_alias(name, local_name.clone());
                        locals.push((local_name, *ty));
                        self.activate_local_binding(name);
                    }

                    self.collect_locals_from_block_with_expected(
                        &arm.body,
                        locals,
                        expected_source,
                    )?;
                    self.pop_scope();
                }
            }
            ExprKind::Then(then) => {
                self.collect_locals_from_expr(&then.condition, locals)?;
                self.push_scope();
                let then_result = self.collect_locals_from_block_with_expected(
                    &then.then_block,
                    locals,
                    expected_source,
                );
                self.pop_scope();
                then_result?;
                for (cond, block) in &then.else_ifs {
                    self.collect_locals_from_expr(cond, locals)?;
                    self.push_scope();
                    let else_if_result = self.collect_locals_from_block_with_expected(
                        block,
                        locals,
                        expected_source,
                    );
                    self.pop_scope();
                    else_if_result?;
                }
                if let Some(block) = &then.else_block {
                    self.push_scope();
                    let else_result = self.collect_locals_from_block_with_expected(
                        block,
                        locals,
                        expected_source,
                    );
                    self.pop_scope();
                    else_result?;
                }
            }
            ExprKind::While(while_expr) => {
                self.collect_locals_from_expr(&while_expr.condition, locals)?;
                self.collect_locals_from_block(&while_expr.body, locals)?;
            }
            ExprKind::With(with) => {
                let mut scoped_bindings = Vec::new();
                for binding in &with.bindings {
                    match binding {
                        FieldInit::Field { name, value } => {
                            self.collect_locals_from_expr(value, locals)?;
                            let source_ty = self
                                .record_field_type(&with.context_name, name)
                                .cloned()
                                .or_else(|| self.infer_expr_source_type(value));
                            let wasm_ty = if let Some(source_ty) = &source_ty {
                                self.convert_type(source_ty)?
                            } else {
                                self.infer_expr_type(value)?
                            };
                            let binding_id = std::ptr::from_ref(binding) as usize;
                            let storage_name =
                                if let Some(alias) = self.context_local_aliases.get(&binding_id) {
                                    alias.clone()
                                } else {
                                    // '$' cannot occur in a source identifier,
                                    // so user locals cannot collide with this storage.
                                    let alias = format!(
                                        "__restrict_context${}${}",
                                        self.context_local_aliases.len(),
                                        name
                                    );
                                    self.context_local_aliases.insert(binding_id, alias.clone());
                                    alias
                                };
                            locals.push((storage_name.clone(), wasm_ty));
                            scoped_bindings.push((name.clone(), storage_name, wasm_ty, source_ty));
                        }
                        FieldInit::Spread(expr) => {
                            self.collect_locals_from_expr(expr, locals)?;
                        }
                    }
                }

                self.push_scope();
                for (name, storage_name, wasm_ty, source_ty) in &scoped_bindings {
                    self.set_local_alias(name, storage_name.clone());
                    self.set_local_type(name, *wasm_ty);
                    self.set_local_type(storage_name, *wasm_ty);
                    if let Some(source_ty) = source_ty {
                        self.set_local_source_type(name, source_ty.clone());
                        self.set_local_source_type(storage_name, source_ty.clone());
                        self.register_record_var_type(name, source_ty);
                    }
                    self.activate_local_binding(name);
                }
                let result = self.collect_locals_from_block_with_expected(
                    &with.body,
                    locals,
                    expected_source,
                );
                self.pop_scope();
                result?;
            }
            ExprKind::WithLifetime(with_lifetime) => {
                self.collect_locals_from_block(&with_lifetime.body, locals)?;
            }
            ExprKind::Lambda(_) => {
                // Lambda bodies are emitted as separate functions, so their locals
                // must not leak into the enclosing function's declaration list.
            }
            ExprKind::Call(call) => {
                for arg in &call.args {
                    self.collect_locals_from_expr(arg, locals)?;
                }

                let expected_function_source = call
                    .args
                    .iter()
                    .map(|arg| self.infer_expr_source_type_for_abi(arg))
                    .collect::<Result<Vec<_>, _>>()
                    .ok()
                    .and_then(|arg_source_tys| {
                        self.callable_abi_for_arg_sources(&call.function, &arg_source_tys)
                            .ok()
                            .map(|abi| {
                                Type::Function(abi.source_params, Box::new(abi.source_result))
                            })
                    });

                self.collect_locals_from_expr_with_expected(
                    &call.function,
                    locals,
                    expected_function_source.as_ref(),
                )?;
            }
            ExprKind::Pipe(pipe) => match &pipe.target {
                PipeTarget::Ident(name) => {
                    let receiver_target = if self.has_local_callable_binding(name) {
                        None
                    } else {
                        self.resolve_form_method_for_expr(name, &pipe.expr, None)?
                    };
                    let source_param = if self.has_local_callable_binding(name) {
                        let target = Expr::new(ExprKind::Ident(name.clone()));
                        self.infer_expr_source_type_for_abi(&pipe.expr)
                            .ok()
                            .and_then(|arg_source_ty| {
                                self.callable_abi_for_arg_sources(&target, &[arg_source_ty])
                                    .ok()
                                    .and_then(|abi| abi.source_params.first().cloned())
                            })
                    } else if let Some(target_name) = receiver_target {
                        self.function_source_sigs
                            .get(&target_name)
                            .and_then(|sig| sig.params.first())
                            .cloned()
                    } else if self.builtin_call_target(name) == Some("identity") {
                        None
                    } else if self.functions.contains_key(name) {
                        self.resolve_named_function_call_target(
                            name,
                            std::slice::from_ref(&pipe.expr),
                        )
                        .ok()
                        .and_then(|target_name| {
                            self.function_source_sigs
                                .get(&target_name)
                                .and_then(|sig| sig.params.first())
                                .cloned()
                        })
                    } else {
                        None
                    };

                    self.collect_locals_from_expr_with_expected(
                        &pipe.expr,
                        locals,
                        source_param.as_ref(),
                    )?;
                }
                PipeTarget::Expr(target_expr) => {
                    let receiver_target = match &target_expr.kind {
                        ExprKind::Ident(name) if !self.has_local_callable_binding(name) => {
                            self.resolve_form_method_for_expr(name, &pipe.expr, None)?
                        }
                        _ => None,
                    };
                    let callable_context = if receiver_target.is_some() {
                        None
                    } else {
                        self.infer_expr_source_type_for_abi(&pipe.expr)
                            .ok()
                            .and_then(|arg_source_ty| {
                                self.callable_abi_for_arg_sources(
                                    target_expr,
                                    std::slice::from_ref(&arg_source_ty),
                                )
                                .ok()
                            })
                    };
                    let source_param = callable_context
                        .as_ref()
                        .and_then(|abi| abi.source_params.first())
                        .cloned()
                        .or_else(|| {
                            receiver_target.as_ref().and_then(|target_name| {
                                self.function_source_sigs
                                    .get(target_name)
                                    .and_then(|sig| sig.params.first())
                                    .cloned()
                            })
                        });
                    let expected_function_source = callable_context
                        .map(|abi| Type::Function(abi.source_params, Box::new(abi.source_result)));

                    self.collect_locals_from_expr_with_expected(
                        &pipe.expr,
                        locals,
                        source_param.as_ref(),
                    )?;
                    self.collect_locals_from_expr_with_expected(
                        target_expr,
                        locals,
                        expected_function_source.as_ref(),
                    )?;
                }
            },
            ExprKind::RangeLit(range) => {
                self.collect_locals_from_expr(&range.start, locals)?;
                self.collect_locals_from_expr(&range.end, locals)?;
            }
            ExprKind::Clone(clone) => {
                let clone_id = self.alloc_node_id(Self::ast_node_key(expr.id, 2));
                locals.push((format!("__clone_tmp_{}", clone_id), WasmType::I32));
                locals.push((format!("__clone_base_{}", clone_id), WasmType::I32));
                self.collect_locals_from_expr(&clone.base, locals)?;
                for field in &clone.updates.fields {
                    match field {
                        FieldInit::Field { value, .. } | FieldInit::Spread(value) => {
                            self.collect_locals_from_expr(value, locals)?;
                        }
                    }
                }
            }
            ExprKind::Freeze(inner) => {
                self.collect_locals_from_expr(inner, locals)?;
            }
            ExprKind::PrototypeClone(proto_clone) => {
                for field in &proto_clone.updates.fields {
                    match field {
                        FieldInit::Field { value, .. } | FieldInit::Spread(value) => {
                            self.collect_locals_from_expr(value, locals)?;
                        }
                    }
                }
            }
            ExprKind::FieldAccess(object, _) => {
                self.collect_locals_from_expr(object, locals)?;
            }
            ExprKind::Return(Some(inner)) => {
                self.collect_locals_from_expr(inner, locals)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn generate_pipe_expr(&mut self, pipe: &PipeExpr) -> Result<(), CodeGenError> {
        match &pipe.target {
            PipeTarget::Ident(name) => {
                if self.has_local_callable_binding(name) {
                    let target = Expr::new(ExprKind::Ident(name.clone()));
                    let arg_source_ty = self.infer_expr_source_type_for_abi(&pipe.expr)?;
                    let abi = self.callable_abi_for_arg_sources(&target, &[arg_source_ty])?;
                    let source_param = abi.source_params.first().ok_or_else(|| {
                        CodeGenError::UnsupportedFeature(
                            "function value pipe requires a single-argument function".to_string(),
                        )
                    })?;
                    self.generate_expr_with_expected_source(&pipe.expr, source_param)?;
                    self.generate_callable_value_with_abi(&target, &abi)?;
                    self.emit_typed_indirect_closure_call(&abi);
                    return Ok(());
                }

                if let Some(target_name) =
                    self.resolve_form_method_for_expr(name, &pipe.expr, None)?
                {
                    return self.generate_resolved_receiver_method_call(
                        target_name,
                        std::slice::from_ref(&pipe.expr),
                        None,
                    );
                }

                // Check if this is a function or a binding
                if self.builtin_call_target(name) == Some("identity") {
                    // identity is a no-op in the value pipeline.
                    self.generate_expr(&pipe.expr)?;
                } else if matches!(name.as_str(), "display" | "print" | "println")
                    && !self.has_local_callable_binding(name)
                {
                    self.generate_display_intrinsic(name, &pipe.expr, true)?;
                } else if self.functions.contains_key(name) {
                    // It's a function call: expr |> func
                    let target_name = self.resolve_named_function_call_target(
                        name,
                        std::slice::from_ref(&pipe.expr),
                    )?;
                    if let Some(source_param) = self
                        .function_source_sigs
                        .get(&target_name)
                        .and_then(|sig| sig.params.first())
                        .cloned()
                    {
                        self.generate_expr_with_expected_source(&pipe.expr, &source_param)?;
                    } else {
                        self.generate_expr(&pipe.expr)?;
                    }
                    self.output
                        .push_str(&format!("    call ${}\n", target_name));
                    // If function returns nothing, push unit value for pipe result
                    // But only if we're not in main function (which returns nothing)
                    if let Some(sig) = self.functions.get(name) {
                        if sig.result.is_none() && self.current_function != Some("main".to_string())
                        {
                            self.output.push_str("    i32.const 0\n");
                        }
                    }
                } else if self.has_active_local_binding(name) {
                    // Function value stored in a local: expr |> f
                    let target = Expr::new(ExprKind::Ident(name.clone()));
                    let arg_source_ty = self.infer_expr_source_type_for_abi(&pipe.expr)?;
                    let abi = self.callable_abi_for_arg_sources(&target, &[arg_source_ty])?;
                    let source_param = abi.source_params.first().ok_or_else(|| {
                        CodeGenError::UnsupportedFeature(
                            "function value pipe requires a single-argument function".to_string(),
                        )
                    })?;
                    self.generate_expr_with_expected_source(&pipe.expr, source_param)?;
                    self.generate_callable_value_with_abi(&target, &abi)?;
                    self.emit_typed_indirect_closure_call(&abi);
                } else if let Some(target_name) =
                    self.resolve_form_method_for_expr(name, &pipe.expr, None)?
                {
                    let source_param = self
                        .function_source_sigs
                        .get(&target_name)
                        .and_then(|sig| sig.params.first())
                        .cloned();
                    if let Some(source_param) = source_param {
                        self.generate_expr_with_expected_source(&pipe.expr, &source_param)?;
                    } else {
                        self.generate_expr(&pipe.expr)?;
                    }
                    self.output
                        .push_str(&format!("    call ${}\n", target_name));
                    if self
                        .functions
                        .get(&target_name)
                        .is_some_and(|sig| sig.result.is_none())
                        && self.current_function != Some("main".to_string())
                    {
                        self.output.push_str("    i32.const 0\n");
                    }
                } else {
                    // `|> name` is always a verb; a pipe never binds a name.
                    // The type checker rejects an unknown verb, so reaching
                    // here means it and codegen disagree about the name.
                    return Err(CodeGenError::UndefinedFunction(name.clone()));
                }
            }
            PipeTarget::Expr(target_expr) => {
                if let ExprKind::VariantRef(path) = &target_expr.kind {
                    return self.generate_enum_variant_constructor(path, Some(&pipe.expr), None);
                }

                // This is a complex expression
                match &target_expr.kind {
                    ExprKind::Ident(func_name) => {
                        if self.has_local_callable_binding(func_name) {
                            let target = Expr::new(ExprKind::Ident(func_name.clone()));
                            let arg_source_ty = self.infer_expr_source_type_for_abi(&pipe.expr)?;
                            let abi =
                                self.callable_abi_for_arg_sources(&target, &[arg_source_ty])?;
                            let source_param = abi.source_params.first().ok_or_else(|| {
                                CodeGenError::UnsupportedFeature(
                                    "function value pipe requires a single-argument function"
                                        .to_string(),
                                )
                            })?;
                            self.generate_expr_with_expected_source(&pipe.expr, source_param)?;
                            self.generate_callable_value_with_abi(&target, &abi)?;
                            self.emit_typed_indirect_closure_call(&abi);
                            return Ok(());
                        }

                        if let Some(target_name) =
                            self.resolve_form_method_for_expr(func_name, &pipe.expr, None)?
                        {
                            return self.generate_resolved_receiver_method_call(
                                target_name,
                                std::slice::from_ref(&pipe.expr),
                                None,
                            );
                        }

                        // Single argument function call
                        if self.builtin_call_target(func_name) == Some("identity") {
                            // identity is a no-op in the value pipeline.
                            self.generate_expr(&pipe.expr)?;
                        } else if matches!(func_name.as_str(), "display" | "print" | "println")
                            && !self.has_local_callable_binding(func_name)
                        {
                            self.generate_display_intrinsic(func_name, &pipe.expr, true)?;
                        } else if self.functions.contains_key(func_name) {
                            let target_name = self.resolve_named_function_call_target(
                                func_name,
                                std::slice::from_ref(&pipe.expr),
                            )?;
                            if let Some(source_param) = self
                                .function_source_sigs
                                .get(&target_name)
                                .and_then(|sig| sig.params.first())
                                .cloned()
                            {
                                self.generate_expr_with_expected_source(&pipe.expr, &source_param)?;
                            } else {
                                self.generate_expr(&pipe.expr)?;
                            }
                            self.output
                                .push_str(&format!("    call ${}\n", target_name));
                            // If function returns nothing, push unit value for pipe result
                            // But only if we're not in main function (which returns nothing)
                            if let Some(sig) = self.functions.get(func_name) {
                                if sig.result.is_none()
                                    && self.current_function != Some("main".to_string())
                                {
                                    self.output.push_str("    i32.const 0\n");
                                }
                            }
                        } else if self.has_active_local_binding(func_name) {
                            let target = Expr::new(ExprKind::Ident(func_name.clone()));
                            let arg_source_ty = self.infer_expr_source_type_for_abi(&pipe.expr)?;
                            let abi =
                                self.callable_abi_for_arg_sources(&target, &[arg_source_ty])?;
                            let source_param = abi.source_params.first().ok_or_else(|| {
                                CodeGenError::UnsupportedFeature(
                                    "function value pipe requires a single-argument function"
                                        .to_string(),
                                )
                            })?;
                            self.generate_expr_with_expected_source(&pipe.expr, source_param)?;
                            self.generate_callable_value_with_abi(&target, &abi)?;
                            self.emit_typed_indirect_closure_call(&abi);
                        } else if let Some(target_name) =
                            self.resolve_form_method_for_expr(func_name, &pipe.expr, None)?
                        {
                            let source_param = self
                                .function_source_sigs
                                .get(&target_name)
                                .and_then(|sig| sig.params.first())
                                .cloned();
                            if let Some(source_param) = source_param {
                                self.generate_expr_with_expected_source(&pipe.expr, &source_param)?;
                            } else {
                                self.generate_expr(&pipe.expr)?;
                            }
                            self.output
                                .push_str(&format!("    call ${}\n", target_name));
                            if self
                                .functions
                                .get(&target_name)
                                .is_some_and(|sig| sig.result.is_none())
                                && self.current_function != Some("main".to_string())
                            {
                                self.output.push_str("    i32.const 0\n");
                            }
                        } else {
                            return Err(CodeGenError::UndefinedFunction(func_name.clone()));
                        }
                    }
                    _ => {
                        let arg_source_ty = self.infer_expr_source_type_for_abi(&pipe.expr)?;
                        let abi =
                            self.callable_abi_for_arg_sources(target_expr, &[arg_source_ty])?;
                        let source_param = abi.source_params.first().ok_or_else(|| {
                            CodeGenError::UnsupportedFeature(
                                "function value pipe requires a single-argument function"
                                    .to_string(),
                            )
                        })?;
                        self.generate_expr_with_expected_source(&pipe.expr, source_param)?;
                        self.generate_callable_value_with_abi(target_expr, &abi)?;
                        self.emit_typed_indirect_closure_call(&abi);
                    }
                }
            }
        }

        Ok(())
    }

    fn generate_list_literal(&mut self, items: &[Box<Expr>]) -> Result<(), CodeGenError> {
        self.generate_list_literal_with_expected(items, None)
    }

    fn current_list_tmp_local(&self) -> String {
        if self.list_literal_depth == 0 {
            "list_tmp".to_string()
        } else {
            format!("list_tmp_{}", self.list_literal_depth)
        }
    }

    fn generate_range_literal(&mut self, range: &RangeLit) -> Result<(), CodeGenError> {
        if self.list_literal_depth >= self.list_tmp_count {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Collection literal nesting deeper than {} levels",
                self.list_tmp_count
            )));
        }
        let list_tmp = self.current_list_tmp_local();
        self.list_literal_depth += 1;
        let result = (|| -> Result<(), CodeGenError> {
            self.output.push_str("    i32.const 8 ;; range size\n");
            self.output.push_str("    call $allocate\n");
            self.output
                .push_str(&format!("    local.set ${}\n", list_tmp));

            self.output
                .push_str(&format!("    local.get ${}\n", list_tmp));
            self.generate_expr_with_expected_source(
                &range.start,
                &Type::Named("Int32".to_string()),
            )?;
            self.output.push_str("    i32.store\n");

            self.output
                .push_str(&format!("    local.get ${}\n", list_tmp));
            self.output
                .push_str("    i32.const 4 ;; range end offset\n");
            self.output.push_str("    i32.add\n");
            self.generate_expr_with_expected_source(&range.end, &Type::Named("Int32".to_string()))?;
            self.output.push_str("    i32.store\n");

            self.output
                .push_str(&format!("    local.get ${}\n", list_tmp));
            Ok(())
        })();
        self.list_literal_depth -= 1;
        result
    }

    fn generate_list_literal_with_expected(
        &mut self,
        items: &[Box<Expr>],
        element_source_ty: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        if self.list_literal_depth >= self.list_tmp_count {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Collection literal nesting deeper than {} levels",
                self.list_tmp_count
            )));
        }
        let list_tmp = self.current_list_tmp_local();
        self.list_literal_depth += 1;
        let result = (|| -> Result<(), CodeGenError> {
            let element_type = if let Some(source_ty) = element_source_ty {
                self.convert_type(source_ty)?
            } else {
                self.infer_collection_element_wasm_type(items)?
            };
            let element_size = self.wasm_type_size(element_type);
            let list_size = 8 + (items.len() * element_size); // Header (length + capacity) + elements

            // Allocate memory for the list
            self.output
                .push_str(&format!("    i32.const {} ;; list size\n", list_size));
            self.output.push_str("    call $allocate\n");
            self.output
                .push_str(&format!("    local.set ${}\n", list_tmp));

            // Write length
            self.output
                .push_str(&format!("    local.get ${}\n", list_tmp));
            self.output
                .push_str(&format!("    i32.const {} ;; length\n", items.len()));
            self.output.push_str("    i32.store\n");

            // Write capacity (same as length for literals)
            self.output
                .push_str(&format!("    local.get ${}\n", list_tmp));
            self.output.push_str("    i32.const 4\n");
            self.output.push_str("    i32.add\n");
            self.output
                .push_str(&format!("    i32.const {} ;; capacity\n", items.len()));
            self.output.push_str("    i32.store\n");

            // Write elements
            for (i, item) in items.iter().enumerate() {
                self.output
                    .push_str(&format!("    local.get ${}\n", list_tmp));
                self.output.push_str(&format!(
                    "    i32.const {} ;; offset to element {}\n",
                    8 + (i * element_size),
                    i
                ));
                self.output.push_str("    i32.add\n");
                if let Some(source_ty) = element_source_ty {
                    self.generate_expr_with_expected_source(item, source_ty)?;
                } else {
                    self.generate_expr(item)?;
                }
                self.output.push_str(&format!(
                    "    {}\n",
                    self.wasm_store_op_for_wasm_type(element_type)
                ));
            }

            // Return the list pointer
            self.output
                .push_str(&format!("    local.get ${}\n", list_tmp));

            Ok(())
        })();
        self.list_literal_depth -= 1;
        result
    }

    fn generate_array_literal(&mut self, items: &[Box<Expr>]) -> Result<(), CodeGenError> {
        self.generate_array_literal_with_expected(items, None)
    }

    fn generate_array_literal_with_expected(
        &mut self,
        items: &[Box<Expr>],
        element_source_ty: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        if self.list_literal_depth >= self.list_tmp_count {
            return Err(CodeGenError::UnsupportedFeature(format!(
                "Collection literal nesting deeper than {} levels",
                self.list_tmp_count
            )));
        }
        let list_tmp = self.current_list_tmp_local();
        self.list_literal_depth += 1;
        let result = (|| -> Result<(), CodeGenError> {
            let element_type = if let Some(source_ty) = element_source_ty {
                self.convert_type(source_ty)?
            } else {
                self.infer_collection_element_wasm_type(items)?
            };
            let element_size = self.wasm_type_size(element_type);
            let array_size = 8 + (items.len() * element_size);

            // Allocate memory for the array: length + element-size metadata + elements.
            self.output
                .push_str(&format!("    i32.const {} ;; array size\n", array_size));
            self.output.push_str("    call $allocate\n");
            self.output
                .push_str(&format!("    local.tee ${}\n", list_tmp)); // Save and leave on stack

            // Write length
            self.output
                .push_str(&format!("    local.get ${}\n", list_tmp));
            self.output
                .push_str(&format!("    i32.const {} ;; array length\n", items.len()));
            self.output.push_str("    i32.store\n");

            // Write element-size metadata. The current runtime only needs length,
            // but the second header word keeps the layout explicit and extensible.
            self.output
                .push_str(&format!("    local.get ${}\n", list_tmp));
            self.output.push_str("    i32.const 4\n");
            self.output.push_str("    i32.add\n");
            self.output.push_str(&format!(
                "    i32.const {} ;; array element size\n",
                element_size
            ));
            self.output.push_str("    i32.store\n");

            // Write elements
            for (i, item) in items.iter().enumerate() {
                self.output
                    .push_str(&format!("    local.get ${}\n", list_tmp));
                self.output.push_str(&format!(
                    "    i32.const {} ;; offset to element {}\n",
                    8 + (i * element_size),
                    i
                ));
                self.output.push_str("    i32.add\n");
                if let Some(source_ty) = element_source_ty {
                    self.generate_expr_with_expected_source(item, source_ty)?;
                } else {
                    self.generate_expr(item)?;
                }
                self.output.push_str(&format!(
                    "    {}\n",
                    self.wasm_store_op_for_wasm_type(element_type)
                ));
            }

            // Array pointer is already on stack from local.tee

            Ok(())
        })();
        self.list_literal_depth -= 1;
        result
    }

    fn infer_collection_element_wasm_type(
        &self,
        items: &[Box<Expr>],
    ) -> Result<WasmType, CodeGenError> {
        if let Some(source_ty) = self.infer_collection_element_source_type(items) {
            return self.convert_type(&source_ty);
        }

        let Some(first) = items.first() else {
            // An empty literal stores no elements, so its element ABI only
            // reaches the emitted code as the array header's element-size
            // word, which the runtime does not read.
            return Ok(WasmType::I32);
        };

        self.infer_expr_type(first)
    }

    fn infer_collection_element_source_type(&self, items: &[Box<Expr>]) -> Option<Type> {
        items
            .first()
            .and_then(|first| self.infer_expr_source_type(first))
    }

    fn generate_match_expr(
        &mut self,
        expr_id: NodeId,
        match_expr: &MatchExpr,
    ) -> Result<(), CodeGenError> {
        self.generate_match_expr_with_expected_source(expr_id, match_expr, None)
    }

    fn generate_match_expr_with_expected_source(
        &mut self,
        expr_id: NodeId,
        match_expr: &MatchExpr,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        let lifetime = self.begin_scope_lifetime_if(self.match_may_allocate(match_expr));
        let result = expected_source
            .cloned()
            .or_else(|| self.infer_match_source_type_with_bindings(match_expr, &HashMap::new()))
            .or_else(|| {
                // Every arm only runs statements or leaves early.
                (!match_expr.arms.is_empty()
                    && match_expr.arms.iter().all(|arm| {
                        Self::block_ends_without_value(&arm.body)
                            || Self::block_diverges_codegen(&arm.body)
                    }))
                .then(|| Type::Named("Unit".into()))
            });
        self.generate_match_contents_with_expected_source(expr_id, match_expr, expected_source)?;
        match result {
            Some(result) => self.end_scope_lifetime(&lifetime, Some(&result)),
            // Nothing runs after a match whose arms all leave early.
            None if Self::expr_diverges_codegen_match(match_expr) => Ok(()),
            None => Err(CodeGenError::UnsupportedFeature(
                "scope result requires a known source layout (match expression)".into(),
            )),
        }
    }

    fn generate_match_contents_with_expected_source(
        &mut self,
        expr_id: NodeId,
        match_expr: &MatchExpr,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        if match_expr.arms.is_empty() {
            self.output.push_str("    unreachable\n");
            return Ok(());
        }

        let result_type = if let Some(expected_source) = expected_source {
            self.convert_type(expected_source)?
        } else {
            self.infer_match_result_type(match_expr)?
        };
        let result_type_name = self.wasm_type_str(result_type);
        let match_id = self.alloc_node_id(Self::ast_node_key(expr_id, 1));
        let scrutinee_source_ty = self.infer_expr_source_type(&match_expr.expr);
        let scrutinee_wasm_ty = if let Some(source_ty) = &scrutinee_source_ty {
            self.convert_type(source_ty)?
        } else {
            self.infer_expr_type(&match_expr.expr)?
        };
        let match_local = format!("__match_scrutinee_{}", match_id);
        // First evaluate the expression being matched
        self.generate_expr(&match_expr.expr)?;
        self.output
            .push_str(&format!("    local.set ${}\n", match_local));

        // Generate a series of if-else blocks for each pattern
        for (i, arm) in match_expr.arms.iter().enumerate() {
            if i > 0 {
                self.output.push_str("      (else\n");
            }

            // Generate pattern matching code
            self.output
                .push_str(&format!("    local.get ${}\n", match_local));
            let prefix = format!("__pm{}_{}", match_id, i);
            let mut step = 0usize;
            let bindings = self.generate_pattern_match(
                &arm.pattern,
                scrutinee_source_ty.as_ref(),
                &match_local,
                &prefix,
                &mut step,
            )?;
            let mut binding_infos = Vec::new();
            self.collect_pattern_binding_types(
                &arm.pattern,
                scrutinee_source_ty.as_ref(),
                scrutinee_wasm_ty,
                &mut binding_infos,
            )?;

            self.output
                .push_str(&format!("    (if (result {})\n", result_type_name));
            self.output.push_str("      (then\n");

            self.push_scope();
            for (name, wasm_ty, source_ty) in &binding_infos {
                self.set_local_type(name, *wasm_ty);
                if let Some(source_ty) = source_ty {
                    self.set_local_source_type(name, source_ty.clone());
                }
                self.activate_local_binding(name);
            }

            // Apply bindings
            for (binding_index, (name, load_code)) in bindings.into_iter().enumerate() {
                let (_, wasm_ty, source_ty) =
                    binding_infos.get(binding_index).cloned().ok_or_else(|| {
                        CodeGenError::UnsupportedFeature(format!(
                            "missing pattern binding metadata for '{}'",
                            name
                        ))
                    })?;
                let local_name = Self::match_pattern_local_name(match_id, i, binding_index, &name);
                self.set_local_alias(&name, local_name.clone());
                self.output.push_str(&load_code);
                self.output
                    .push_str(&format!("        local.set ${}\n", local_name));
                self.set_local_type(&name, wasm_ty);
                if let Some(source_ty) = source_ty {
                    self.set_local_source_type(&name, source_ty.clone());
                    self.register_record_var_type(&name, &source_ty);
                }
                self.activate_local_binding(&name);
            }

            // Generate arm body as expression (match arms should produce values)
            self.generate_block_internal(&arm.body, true, expected_source)?;
            self.pop_scope();

            self.output.push_str("      )\n");
        }

        // Matches are expected to be exhaustive after type checking. If codegen
        // reaches this path at runtime, trap instead of manufacturing a value.
        self.output.push_str("      (else\n");
        self.output.push_str("        unreachable\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");

        // Close all containing else blocks and their if expressions.
        for _ in 1..match_expr.arms.len() {
            self.output.push_str("      )\n");
            self.output.push_str("    )\n");
        }

        Ok(())
    }

    fn infer_match_result_type(&self, match_expr: &MatchExpr) -> Result<WasmType, CodeGenError> {
        // Arm bodies can use the names their pattern binds (`Some(v) => { v }`).
        // Those names are not in scope while only inferring, so the Wasm-level
        // inference below would not know their type. The source-level inference
        // adds the pattern bindings arm by arm, so it decides first.
        if let Some(source_ty) =
            self.infer_match_source_type_with_bindings(match_expr, &HashMap::new())
        {
            return self.convert_type(&source_ty);
        }
        if let Some(arm) = match_expr
            .arms
            .iter()
            .find(|arm| !Self::block_diverges_codegen(&arm.body))
        {
            return self.infer_block_result_type(&arm.body);
        }
        match match_expr.arms.first() {
            Some(arm) => self.infer_block_result_type(&arm.body),
            None => Err(CodeGenError::CannotInferType(
                "cannot determine the result type of a match with no arms".to_string(),
            )),
        }
    }

    fn generate_pattern_match(
        &mut self,
        pattern: &Pattern,
        source_ty: Option<&Type>,
        match_local: &str,
        prefix: &str,
        step: &mut usize,
    ) -> Result<Vec<(String, String)>, CodeGenError> {
        let mut bindings = Vec::new();
        let my_step = *step;
        *step += 1;

        match pattern {
            Pattern::Wildcard => {
                // Always matches, no bindings
                self.output.push_str("    drop\n");
                self.output
                    .push_str("    i32.const 1 ;; wildcard always matches\n");
            }
            Pattern::Ident(name) => {
                // Always matches, bind the value
                bindings.push((name.clone(), format!("    local.get ${}\n", match_local)));
                self.output.push_str("    drop\n");
                self.output
                    .push_str("    i32.const 1 ;; var always matches\n");
            }
            Pattern::Literal(lit) => match lit {
                Literal::Int(n) => {
                    if matches!(source_ty, Some(Type::Named(name)) if name == "Int64") {
                        self.output.push_str(&format!("    i64.const {}\n", n));
                        self.output.push_str("    i64.eq\n");
                    } else {
                        self.output.push_str(&format!("    i32.const {}\n", n));
                        self.output.push_str("    i32.eq\n");
                    }
                }
                Literal::String(value) => {
                    let offset = self.string_offsets.get(value).ok_or_else(|| {
                        CodeGenError::NotImplemented("string literal not in pool".to_string())
                    })?;
                    self.output.push_str(&format!("    i32.const {}\n", offset));
                    self.output.push_str("    call $string_eq\n");
                }
                Literal::Float(value) => {
                    self.output.push_str(&format!("    f64.const {}\n", value));
                    self.output.push_str("    f64.eq\n");
                }
                Literal::Char(c) => {
                    self.output
                        .push_str(&format!("    i32.const {}\n", *c as u32));
                    self.output.push_str("    i32.eq\n");
                }
                Literal::Bool(b) => {
                    self.output
                        .push_str(&format!("    i32.const {}\n", if *b { 1 } else { 0 }));
                    self.output.push_str("    i32.eq\n");
                }
                Literal::Unit => {
                    self.output.push_str("    i32.const 0\n");
                    self.output.push_str("    i32.eq\n");
                }
            },
            Pattern::EmptyList => {
                // Check if list is empty
                self.output.push_str("    call $list_length\n");
                self.output.push_str("    i32.const 0\n");
                self.output.push_str("    i32.eq\n");
            }
            Pattern::ListExact(patterns) => {
                let element_source_ty = self.list_element_source_type(source_ty);
                let list_get_fn = self.list_get_function_for_element(element_source_ty.as_ref());

                // Check length first
                self.output.push_str("    call $list_length\n");
                self.output
                    .push_str(&format!("    i32.const {}\n", patterns.len()));
                self.output.push_str("    i32.eq\n");

                if !patterns.is_empty() {
                    for (i, pattern) in patterns.iter().enumerate() {
                        let elem_local = format!("{}_elem_{}_{}", prefix, my_step, i);
                        self.output.push_str("    (if (result i32)\n");
                        self.output.push_str("      (then\n");
                        self.output
                            .push_str(&format!("        local.get ${}\n", match_local));
                        self.output.push_str(&format!("        i32.const {}\n", i));
                        self.output
                            .push_str(&format!("        call ${}\n", list_get_fn));
                        self.output
                            .push_str(&format!("        local.set ${}\n", elem_local));
                        self.output
                            .push_str(&format!("        local.get ${}\n", elem_local));

                        let sub_bindings = self.generate_pattern_match(
                            pattern,
                            element_source_ty.as_ref(),
                            &elem_local,
                            prefix,
                            step,
                        )?;
                        bindings.extend(sub_bindings);

                        self.output.push_str("      )\n");
                        self.output.push_str("      (else\n");
                        self.output
                            .push_str("        i32.const 0 ;; pattern failed\n");
                        self.output.push_str("      )\n");
                        self.output.push_str("    )\n");
                    }
                }
            }
            Pattern::ListCons(head_pattern, tail_pattern) => {
                let element_source_ty = self.list_element_source_type(source_ty);
                let list_get_fn = self.list_get_function_for_element(element_source_ty.as_ref());
                let tail_fn = self.list_tail_function_for_element(element_source_ty.as_ref());
                let elem_local = format!("{}_elem_{}", prefix, my_step);
                let tail_local = format!("{}_tail_{}", prefix, my_step);

                // Check that list is not empty
                self.output.push_str("    call $list_length\n");
                self.output.push_str("    i32.const 0\n");
                self.output.push_str("    i32.gt_u ;; length > 0\n");

                // Match head then tail
                self.output.push_str("    (if (result i32)\n");
                self.output.push_str("      (then\n");
                self.output
                    .push_str(&format!("        local.get ${}\n", match_local));
                self.output.push_str("        i32.const 0\n");
                self.output
                    .push_str(&format!("        call ${}\n", list_get_fn));
                self.output
                    .push_str(&format!("        local.set ${}\n", elem_local));
                self.output
                    .push_str(&format!("        local.get ${}\n", elem_local));

                let head_bindings = self.generate_pattern_match(
                    head_pattern,
                    element_source_ty.as_ref(),
                    &elem_local,
                    prefix,
                    step,
                )?;
                bindings.extend(head_bindings);

                self.output.push_str("        (if (result i32)\n");
                self.output.push_str("          (then\n");
                self.output
                    .push_str(&format!("            local.get ${}\n", match_local));
                self.output
                    .push_str(&format!("            call ${}\n", tail_fn));
                self.output
                    .push_str(&format!("            local.set ${}\n", tail_local));
                self.output
                    .push_str(&format!("            local.get ${}\n", tail_local));

                let tail_bindings = self.generate_pattern_match(
                    tail_pattern,
                    source_ty,
                    &tail_local,
                    prefix,
                    step,
                )?;
                bindings.extend(tail_bindings);

                self.output.push_str("          )\n");
                self.output.push_str("          (else\n");
                self.output.push_str("            i32.const 0\n");
                self.output.push_str("          )\n");
                self.output.push_str("        )\n");
                self.output.push_str("      )\n");
                self.output.push_str("      (else\n");
                self.output.push_str("        i32.const 0 ;; empty list\n");
                self.output.push_str("      )\n");
                self.output.push_str("    )\n");
            }
            Pattern::Record(record_name, field_patterns) => {
                return self.generate_record_pattern_match(
                    record_name,
                    source_ty,
                    field_patterns,
                    None,
                    match_local,
                    prefix,
                    my_step,
                    step,
                );
            }
            Pattern::Some(inner_pattern) => {
                let payload_ty = self.variant_payload_type(source_ty, "Some");
                self.generate_variant_pattern_match(
                    match_local,
                    1,
                    "Some",
                    payload_ty,
                    inner_pattern,
                    prefix,
                    my_step,
                    step,
                    &mut bindings,
                )?;
            }
            Pattern::None => {
                // Check if tag is 0 (None)
                self.output.push_str("    i32.load ;; load tag\n");
                self.output.push_str("    i32.const 0 ;; None tag\n");
                self.output.push_str("    i32.eq\n");
            }
            Pattern::Ok(inner_pattern) => {
                let payload_ty = self.variant_payload_type(source_ty, "Ok");
                self.generate_variant_pattern_match(
                    match_local,
                    1,
                    "Ok",
                    payload_ty,
                    inner_pattern,
                    prefix,
                    my_step,
                    step,
                    &mut bindings,
                )?;
            }
            Pattern::Err(inner_pattern) => {
                let payload_ty = self.variant_payload_type(source_ty, "Err");
                self.generate_variant_pattern_match(
                    match_local,
                    0,
                    "Err",
                    payload_ty,
                    inner_pattern,
                    prefix,
                    my_step,
                    step,
                    &mut bindings,
                )?;
            }
            Pattern::EnumVariant {
                enum_name,
                variant_name,
                payload,
            } => {
                if !matches!(source_ty, Some(Type::Named(name)) if name == enum_name) {
                    return Err(CodeGenError::UnsupportedType(format!(
                        "enum pattern '{}::{}' requires scrutinee type '{}'",
                        enum_name, variant_name, enum_name
                    )));
                }

                let path = VariantPath {
                    enum_name: enum_name.clone(),
                    variant_name: variant_name.clone(),
                };
                let (tag, payload_ty) = self.enum_variant_definition(&path)?;
                let label = format!("{}::{}", enum_name, variant_name);

                match (payload.as_deref(), payload_ty.as_ref()) {
                    (None, None) => {
                        self.output.push_str("    i32.load ;; load enum tag\n");
                        self.output
                            .push_str(&format!("    i32.const {} ;; {} tag\n", tag, label));
                        self.output.push_str("    i32.eq\n");
                    }
                    (Some(_), None) => {
                        return Err(CodeGenError::UnsupportedFeature(format!(
                            "payload-free enum variant '{}' cannot bind a payload",
                            label
                        )));
                    }
                    (None, Some(_)) => {
                        return Err(CodeGenError::UnsupportedFeature(format!(
                            "payload enum variant '{}' requires a payload pattern",
                            label
                        )));
                    }
                    (Some(inner_pattern), Some(payload_ty)) => {
                        self.generate_variant_pattern_match(
                            match_local,
                            tag,
                            &label,
                            Some(payload_ty),
                            inner_pattern,
                            prefix,
                            my_step,
                            step,
                            &mut bindings,
                        )?;
                    }
                }
            }
            Pattern::RecordDestruct {
                type_name,
                fields,
                rest,
            } => {
                return self.generate_record_pattern_match(
                    type_name,
                    source_ty,
                    fields,
                    rest.as_ref(),
                    match_local,
                    prefix,
                    my_step,
                    step,
                );
            }
        }

        Ok(bindings)
    }

    #[allow(clippy::too_many_arguments)]
    fn generate_variant_pattern_match(
        &mut self,
        match_local: &str,
        tag: i32,
        label: &str,
        payload_ty: Option<&Type>,
        inner_pattern: &Pattern,
        prefix: &str,
        my_step: usize,
        step: &mut usize,
        bindings: &mut Vec<(String, String)>,
    ) -> Result<(), CodeGenError> {
        self.output.push_str("    i32.load ;; load tag\n");
        self.output
            .push_str(&format!("    i32.const {} ;; {} tag\n", tag, label));
        self.output.push_str("    i32.eq\n");

        match inner_pattern {
            Pattern::Ident(name) => {
                bindings.push((
                    name.clone(),
                    self.variant_payload_load_code(match_local, payload_ty, "        ")?,
                ));
            }
            Pattern::Wildcard => {}
            _ => {
                let payload_local = format!("{}_payload_{}", prefix, my_step);
                self.output.push_str("    (if (result i32)\n");
                self.output.push_str("      (then\n");
                self.emit_variant_payload_load(match_local, payload_ty)?;
                self.output
                    .push_str(&format!("        local.set ${}\n", payload_local));
                self.output
                    .push_str(&format!("        local.get ${}\n", payload_local));

                let inner_bindings = self.generate_pattern_match(
                    inner_pattern,
                    payload_ty,
                    &payload_local,
                    prefix,
                    step,
                )?;
                bindings.extend(inner_bindings);

                self.output.push_str("      )\n");
                self.output.push_str("      (else\n");
                self.output
                    .push_str("        i32.const 0 ;; tag mismatch\n");
                self.output.push_str("      )\n");
                self.output.push_str("    )\n");
            }
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn generate_record_pattern_match(
        &mut self,
        record_name: &str,
        source_ty: Option<&Type>,
        field_patterns: &[(String, Pattern)],
        rest: Option<&String>,
        match_local: &str,
        prefix: &str,
        my_step: usize,
        step: &mut usize,
    ) -> Result<Vec<(String, String)>, CodeGenError> {
        let mut bindings = Vec::new();

        // Type checking has already proven the scrutinee is this record type;
        // `match_local` already holds the record pointer.
        self.output.push_str("    drop\n");

        if let Some(rest_name) = rest {
            if rest_name != "_" {
                let rest_tmp = format!("{}_rest_tmp_{}", prefix, my_step);
                let (residual_name, load_code) = self.record_rest_load_code(
                    record_name,
                    source_ty,
                    field_patterns,
                    match_local,
                    &rest_tmp,
                    "        ",
                )?;
                bindings.push((rest_name.clone(), load_code));
                self.set_local_source_type(rest_name, Type::Named(residual_name.clone()));
                self.var_types.insert(rest_name.clone(), residual_name);
            }
        }

        if field_patterns.is_empty() {
            self.output
                .push_str("    i32.const 1 ;; empty record pattern always matches\n");
            return Ok(bindings);
        }

        for (field_index, (field_name, field_pattern)) in field_patterns.iter().enumerate() {
            self.generate_record_field_pattern_condition(
                record_name,
                source_ty,
                field_name,
                field_pattern,
                match_local,
                prefix,
                my_step,
                field_index,
                step,
                &mut bindings,
            )?;

            if field_index > 0 {
                self.output.push_str("    i32.and\n");
            }
        }

        Ok(bindings)
    }

    #[allow(clippy::too_many_arguments)]
    fn generate_record_field_pattern_condition(
        &mut self,
        record_name: &str,
        source_ty: Option<&Type>,
        field_name: &str,
        field_pattern: &Pattern,
        match_local: &str,
        prefix: &str,
        my_step: usize,
        field_index: usize,
        step: &mut usize,
        bindings: &mut Vec<(String, String)>,
    ) -> Result<(), CodeGenError> {
        match field_pattern {
            Pattern::Ident(name) => {
                let load_code = self.record_field_load_code(
                    record_name,
                    source_ty,
                    match_local,
                    field_name,
                    "        ",
                )?;
                bindings.push((name.clone(), load_code));
                self.output
                    .push_str("    i32.const 1 ;; field binding always matches\n");
            }
            Pattern::Wildcard => {
                self.output
                    .push_str("    i32.const 1 ;; wildcard field always matches\n");
            }
            Pattern::Literal(lit) => {
                let load_code = self.record_field_load_code(
                    record_name,
                    source_ty,
                    match_local,
                    field_name,
                    "    ",
                )?;
                self.output.push_str(&load_code);
                let field_type =
                    self.instantiated_record_field_type_by_name(record_name, source_ty, field_name);
                match lit {
                    Literal::Int(n) => {
                        if matches!(field_type, Some(Type::Named(ref name)) if name == "Int64") {
                            self.output.push_str(&format!("    i64.const {}\n", n));
                            self.output.push_str("    i64.eq\n");
                        } else {
                            self.output.push_str(&format!("    i32.const {}\n", n));
                            self.output.push_str("    i32.eq\n");
                        }
                    }
                    Literal::Bool(value) => {
                        self.output
                            .push_str(&format!("    i32.const {}\n", if *value { 1 } else { 0 }));
                        self.output.push_str("    i32.eq\n");
                    }
                    Literal::Float(value) => {
                        self.output.push_str(&format!("    f64.const {}\n", value));
                        self.output.push_str("    f64.eq\n");
                    }
                    Literal::Unit => {
                        self.output.push_str("    i32.const 0\n");
                        self.output.push_str("    i32.eq\n");
                    }
                    Literal::String(value) => {
                        let offset = self.string_offsets.get(value).ok_or_else(|| {
                            CodeGenError::NotImplemented("string literal not in pool".to_string())
                        })?;
                        self.output.push_str(&format!("    i32.const {}\n", offset));
                        self.output.push_str("    call $string_eq\n");
                    }
                    Literal::Char(c) => {
                        self.output
                            .push_str(&format!("    i32.const {}\n", *c as u32));
                        self.output.push_str("    i32.eq\n");
                    }
                }
            }
            nested_pattern => {
                let field_ty =
                    self.instantiated_record_field_type_by_name(record_name, source_ty, field_name);
                if field_ty.is_none() {
                    return Err(CodeGenError::NotImplemented(format!(
                        "field pattern type for {} in record {}",
                        field_name, record_name
                    )));
                }

                let field_local = format!("{}_field_{}_{}", prefix, my_step, field_index);
                let load_code = self.record_field_load_code(
                    record_name,
                    source_ty,
                    match_local,
                    field_name,
                    "    ",
                )?;
                self.output.push_str(&load_code);
                self.output
                    .push_str(&format!("    local.set ${}\n", field_local));
                self.output
                    .push_str(&format!("    local.get ${}\n", field_local));

                let nested_bindings = self.generate_pattern_match(
                    nested_pattern,
                    field_ty.as_ref(),
                    &field_local,
                    prefix,
                    step,
                )?;
                bindings.extend(nested_bindings);
            }
        }

        Ok(())
    }

    fn record_field_load_code(
        &self,
        record_name: &str,
        source_ty: Option<&Type>,
        source_local: &str,
        field_name: &str,
        indent: &str,
    ) -> Result<String, CodeGenError> {
        let field_offset =
            self.instantiated_record_field_offset(record_name, source_ty, field_name)?;
        let field_type =
            self.instantiated_record_field_type_by_name(record_name, source_ty, field_name);
        Ok(format!(
            "{indent}local.get ${source_local}\n{indent}i32.const {field_offset}\n{indent}i32.add\n{indent}{}\n",
            self.wasm_load_op_for_type(field_type.as_ref())
        ))
    }

    fn generate_then_expr(&mut self, then: &ThenExpr) -> Result<(), CodeGenError> {
        self.generate_then_expr_with_expected_source(then, None)
    }

    fn generate_then_expr_with_expected_source(
        &mut self,
        then: &ThenExpr,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        let lifetime = self.begin_scope_lifetime_if(self.then_may_allocate(then));
        let result = expected_source
            .cloned()
            .or_else(|| self.infer_then_source_type(then));
        self.generate_then_contents_with_expected_source(then, expected_source)?;
        match result {
            Some(result) => self.end_scope_lifetime(&lifetime, Some(&result)),
            // Nothing runs after a conditional whose branches all leave early.
            None if Self::then_all_branches_diverge_codegen(then) => Ok(()),
            None => Err(CodeGenError::UnsupportedFeature(
                "scope result requires a known source layout (conditional expression)".into(),
            )),
        }
    }

    fn generate_then_contents_with_expected_source(
        &mut self,
        then: &ThenExpr,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        let result_type = if let Some(expected_source) = expected_source {
            self.convert_type(expected_source)?
        } else {
            self.infer_then_result_type(then)?
        };

        // Generate condition
        self.generate_expr(&then.condition)?;

        self.output.push_str(&format!(
            "    (if (result {})\n",
            self.wasm_type_str(result_type)
        ));
        self.output.push_str("      (then\n");
        self.push_scope();
        let then_result = self.generate_block_internal(&then.then_block, true, expected_source);
        self.pop_scope();
        then_result?;
        self.output.push_str("      )\n");

        self.output.push_str("      (else\n");
        self.generate_then_else_chain(
            &then.else_ifs,
            then.else_block.as_ref(),
            0,
            result_type,
            expected_source,
        )?;
        self.output.push_str("      )\n");

        self.output.push_str("    )\n");

        Ok(())
    }

    fn generate_then_else_chain(
        &mut self,
        else_ifs: &[(Box<Expr>, BlockExpr)],
        else_block: Option<&BlockExpr>,
        index: usize,
        result_type: WasmType,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        if let Some((condition, block)) = else_ifs.get(index) {
            self.generate_expr(condition)?;
            self.output.push_str(&format!(
                "        (if (result {})\n",
                self.wasm_type_str(result_type)
            ));
            self.output.push_str("          (then\n");
            self.push_scope();
            let then_result = self.generate_block_internal(block, true, expected_source);
            self.pop_scope();
            then_result?;
            self.output.push_str("          )\n");
            self.output.push_str("          (else\n");
            self.generate_then_else_chain(
                else_ifs,
                else_block,
                index + 1,
                result_type,
                expected_source,
            )?;
            self.output.push_str("          )\n");
            self.output.push_str("        )\n");
        } else if let Some(block) = else_block {
            self.push_scope();
            let else_result = self.generate_block_internal(block, true, expected_source);
            self.pop_scope();
            else_result?;
        } else {
            self.emit_zero_value(result_type, "unit");
        }

        Ok(())
    }

    fn emit_zero_value(&mut self, ty: WasmType, comment: &str) {
        match ty {
            WasmType::I32 => self
                .output
                .push_str(&format!("        i32.const 0 ;; {}\n", comment)),
            WasmType::I64 => self
                .output
                .push_str(&format!("        i64.const 0 ;; {}\n", comment)),
            WasmType::F32 => self
                .output
                .push_str(&format!("        f32.const 0 ;; {}\n", comment)),
            WasmType::F64 => self
                .output
                .push_str(&format!("        f64.const 0 ;; {}\n", comment)),
        }
    }

    fn generate_while_expr(&mut self, while_expr: &WhileExpr) -> Result<(), CodeGenError> {
        let lifetime = self.begin_scope_lifetime_if(
            self.expr_may_allocate(&while_expr.condition)
                || self.block_may_allocate(&while_expr.body),
        );
        // Loops whose roots are ordinary values defer compaction (see
        // `emit_loop_iteration_end`) and track where the last one ended.
        let live_end = if self.loop_defers_compaction(&lifetime)? {
            let local = self.scope_local(WasmType::I32);
            let mark = lifetime.mark_name().expect("a deferring loop has a mark");
            self.output
                .push_str(&format!("    local.get ${mark}\n    local.set ${local}\n"));
            Some(local)
        } else {
            None
        };
        self.exit_scopes.push(scope_lifetime::ExitScope {
            kind: scope_lifetime::ExitKind::Loop,
            checkpoint: lifetime.clone(),
            result: None,
            body: None,
            live_end,
        });
        self.output.push_str("    (block $while_break\n");
        self.output.push_str("      (loop $while_loop\n");

        // Conditions have their own temporary lifetime on every evaluation.
        let condition_lifetime =
            self.begin_scope_lifetime_if(self.expr_may_allocate(&while_expr.condition));
        self.generate_expr(&while_expr.condition)?;
        self.end_scope_lifetime(&condition_lifetime, Some(&Type::Named("Boolean".into())))?;

        self.output.push_str("        (if\n");
        self.output.push_str("          (then\n");

        // Generate body. Its exit is the loop's iteration exit, so the body
        // block does not run an exit of its own.
        let body_scope = self.begin_scope_lifetime_if(self.block_may_allocate(&while_expr.body));
        if let Some(target) = self.exit_scopes.last_mut() {
            target.body = Some(body_scope);
        }
        self.push_scope();
        let emitted = self.generate_block_contents(&while_expr.body, false, None);
        self.pop_scope();
        emitted?;
        let final_expr =
            while_expr
                .body
                .expr
                .as_deref()
                .or_else(|| match while_expr.body.statements.last() {
                    Some(Stmt::Expr(expr)) => Some(expr),
                    _ => None,
                });
        if final_expr.is_some_and(|expr| self.expr_leaves_value(expr))
            || while_expr.body.statements.is_empty()
        {
            self.output.push_str("    drop\n");
        }
        self.emit_loop_iteration_end(true)?;

        // Loop back
        self.output.push_str("            br $while_loop\n");
        self.output.push_str("          )\n");
        self.output.push_str("        )\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");

        self.exit_scopes.pop();
        self.end_scope_lifetime(&lifetime, None)?;
        // While loops return unit
        self.output.push_str("    i32.const 0 ;; unit\n");

        Ok(())
    }

    fn generate_with_expr(&mut self, with_expr: &WithExpr) -> Result<(), CodeGenError> {
        self.generate_with_expr_with_expected_source(with_expr, None)
    }

    fn generate_with_expr_with_expected_source(
        &mut self,
        with_expr: &WithExpr,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        // Generate with context expression:
        // 1. Establish context scope
        // 2. Bind context field values to local variables (if provided)
        // 3. Generate body with context available
        // 4. Clean up context scope

        self.output.push_str(&format!(
            "    ;; With context: {}\n",
            with_expr.context_name
        ));

        let lifetime = self.begin_scope_lifetime();
        self.push_scope();
        let outer_captured_vars = self.captured_vars.clone();
        let result_type = expected_source
            .cloned()
            .or_else(|| {
                let bindings = self.context_source_bindings(with_expr, &HashMap::new());
                self.infer_block_source_type_with_bindings(&with_expr.body, &bindings)
            })
            .unwrap_or_else(|| Type::Named("Unit".into()));
        let result = self
            .generate_with_expr_inner(with_expr, expected_source)
            .and_then(|_| self.end_scope_lifetime(&lifetime, Some(&result_type)));
        self.captured_vars = outer_captured_vars;
        self.pop_scope();
        result
    }

    fn generate_with_expr_inner(
        &mut self,
        with_expr: &WithExpr,
        expected_source: Option<&Type>,
    ) -> Result<(), CodeGenError> {
        let mut scoped_bindings = Vec::new();
        if !with_expr.bindings.is_empty() {
            self.output.push_str("    ;; Context field bindings:\n");
            for binding in &with_expr.bindings {
                match binding {
                    FieldInit::Field { name, value } => {
                        self.output
                            .push_str(&format!("    ;; Bind context field '{}'\n", name));

                        let source_ty = self
                            .record_field_type(&with_expr.context_name, name)
                            .cloned()
                            .or_else(|| self.infer_expr_source_type(value));
                        let wasm_ty = if let Some(source_ty) = &source_ty {
                            self.generate_expr_with_expected_source(value, source_ty)?;
                            self.convert_type(source_ty)?
                        } else {
                            self.generate_expr(value)?;
                            self.infer_expr_type(value)?
                        };

                        let storage_name = self
                            .context_local_aliases
                            .get(&(std::ptr::from_ref(binding) as usize))
                            .cloned()
                            .ok_or_else(|| CodeGenError::UndefinedVariable(name.clone()))?;
                        self.output
                            .push_str(&format!("    local.set ${}\n", storage_name));
                        // Keep completed initializers live while subsequent
                        // initializers run, without exposing their source names.
                        self.set_local_type(&storage_name, wasm_ty);
                        if let Some(source_ty) = &source_ty {
                            self.set_local_source_type(&storage_name, source_ty.clone());
                        }
                        self.activate_local_binding(&storage_name);
                        scoped_bindings.push((name, storage_name, wasm_ty, source_ty));
                    }
                    FieldInit::Spread(_) => {
                        return Err(CodeGenError::NotImplemented(
                            "spread operations in context bindings".to_string(),
                        ));
                    }
                }
            }
        }

        // Context initializers share the enclosing lexical environment, just
        // as in the type checker. Introduce all field names only for the body.
        for (name, storage_name, wasm_ty, source_ty) in scoped_bindings {
            self.active_local_bindings
                .last_mut()
                .expect("context scope is active")
                .remove(&storage_name);
            self.set_local_alias(name, storage_name);
            self.set_local_type(name, wasm_ty);
            if let Some(source_ty) = source_ty {
                self.set_local_source_type(name, source_ty.clone());
                self.register_record_var_type(name, &source_ty);
            }
            self.captured_vars.retain(|captured| captured != name);
            self.activate_local_binding(name);
        }

        // Generate the body block
        self.output.push_str("    ;; Context body:\n");
        self.generate_block_internal(&with_expr.body, true, expected_source)?;
        if with_expr
            .body
            .expr
            .as_deref()
            .is_some_and(|expr| !self.expr_leaves_value(expr))
        {
            self.output.push_str("    i32.const 0\n");
        }

        self.output.push_str("    ;; End with context\n");

        Ok(())
    }

    fn generate_clone_expr(
        &mut self,
        expr_id: NodeId,
        clone: &CloneExpr,
    ) -> Result<(), CodeGenError> {
        // Clone expressions create a new record by copying the base record
        // and updating specified fields with new values

        let base_source_ty = self.infer_expr_source_type(&clone.base).ok_or_else(|| {
            CodeGenError::UnsupportedFeature(
                "record clone requires a base expression with a known record type".to_string(),
            )
        })?;
        let record_name = self
            .source_record_name(&base_source_ty)
            .ok_or_else(|| {
                CodeGenError::UnsupportedFeature(format!(
                    "record clone requires a record base, found {}",
                    base_source_ty
                ))
            })?
            .to_string();
        let record_size = self.instantiated_record_size(
            &record_name,
            Some(&base_source_ty),
            clone.updates.fields.len(),
        );

        let clone_id = self.alloc_node_id(Self::ast_node_key(expr_id, 2));
        let clone_tmp = format!("__clone_tmp_{}", clone_id);
        let base_tmp = format!("__clone_base_{}", clone_id);

        // Allocate memory for the new record
        self.output
            .push_str(&format!("    i32.const {} ;; record size\n", record_size));
        self.output.push_str("    call $allocate\n");
        self.output
            .push_str(&format!("    local.set ${}\n", clone_tmp));

        // Generate base expression to get the original record
        self.generate_expr(&clone.base)?;
        self.output
            .push_str(&format!("    local.set ${}\n", base_tmp));

        // Copy all fields from base record to new record
        // For simplicity, we'll copy the entire record memory
        self.output
            .push_str(&format!("    local.get ${} ;; destination\n", clone_tmp));
        self.output
            .push_str(&format!("    local.get ${} ;; source\n", base_tmp));
        self.output
            .push_str(&format!("    i32.const {} ;; size\n", record_size));
        self.output.push_str("    memory.copy\n");

        // Now update the specified fields with new values
        for field_init in &clone.updates.fields {
            match field_init {
                FieldInit::Field { name, value } => {
                    let field_offset = self.instantiated_record_field_offset(
                        &record_name,
                        Some(&base_source_ty),
                        name,
                    )?;
                    let field_type = self.instantiated_record_field_type(&base_source_ty, name);
                    let store_op = self.wasm_store_op_for_type(field_type.as_ref()).to_string();

                    // Store the target address first
                    self.output
                        .push_str(&format!("    local.get ${}\n", clone_tmp));
                    self.output.push_str(&format!(
                        "    i32.const {} ;; field offset for {}\n",
                        field_offset, name
                    ));
                    self.output.push_str("    i32.add\n");

                    // Generate the new value for this field
                    if let Some(Type::Function(param_types, return_type)) = field_type.as_ref() {
                        let abi = self.source_function_abi(param_types, return_type)?;
                        self.generate_callable_value_with_abi(value, &abi)?;
                    } else if let Some(field_type) = field_type.as_ref() {
                        self.generate_expr_with_expected_source(value, field_type)?;
                    } else {
                        self.generate_expr(value)?;
                    }

                    // Store the new value at the correct field offset
                    self.output.push_str(&format!("    {}\n", store_op));
                }
                FieldInit::Spread(expr) => {
                    self.generate_record_spread_copy(&record_name, expr, &clone_tmp)?;
                }
            }
        }

        // Return pointer to the new cloned record
        self.output
            .push_str(&format!("    local.get ${}\n", clone_tmp));

        Ok(())
    }

    fn generate_freeze_expr(&mut self, expr: &Expr) -> Result<(), CodeGenError> {
        // Freeze expressions create an immutable copy at the type level. Runtime
        // records currently have no metadata header, so codegen must preserve the
        // registered field layout exactly instead of inventing a frozen flag slot.
        let source_ty = self.infer_expr_source_type(expr).ok_or_else(|| {
            CodeGenError::UnsupportedFeature(
                "freeze requires an expression with a known record type".to_string(),
            )
        })?;
        let record_name = self
            .source_record_name(&source_ty)
            .ok_or_else(|| {
                CodeGenError::UnsupportedFeature(
                    "freeze requires an expression with a known record type".to_string(),
                )
            })?
            .to_string();
        let record_size = self.instantiated_record_size(&record_name, Some(&source_ty), 0);

        // Generate the expression to get the record to freeze
        self.generate_expr(expr)?;
        self.output.push_str("    local.set $freeze_tmp\n");

        self.output.push_str(&format!(
            "    ;; Freeze {} by copying record layout\n",
            record_name
        ));

        // Allocate new record
        self.output.push_str(&format!(
            "    i32.const {} ;; frozen record size\n",
            record_size
        ));
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $clone_tmp\n");

        // Copy the entire record
        self.output
            .push_str("    local.get $clone_tmp ;; destination\n");
        self.output
            .push_str("    local.get $freeze_tmp ;; source\n");
        self.output
            .push_str(&format!("    i32.const {} ;; size\n", record_size));
        self.output.push_str("    memory.copy\n");

        // Return the frozen record
        self.output.push_str("    local.get $clone_tmp\n");

        Ok(())
    }

    // Generate specialized versions for generic list functions
    fn generate_new_list_specializations(&mut self, _func: &FunDecl) -> Result<(), CodeGenError> {
        // Generate new_list_Int32 specialization
        self.output
            .push_str("  (func $new_list_Int32 (result i32)\n");
        self.output
            .push_str("    ;; Allocate empty list: 8 bytes header\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.tee $list_tmp\n");
        self.output.push_str("    ;; Set length to 0\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    ;; Set capacity to 0\n");
        self.output.push_str("    local.get $list_tmp\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.const 0\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    local.get $list_tmp\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "new_list_Int32".to_string(),
            FunctionSig {
                _params: vec![],
                result: Some(WasmType::I32),
            },
        );

        Ok(())
    }

    fn generate_list_add_specializations(&mut self, _func: &FunDecl) -> Result<(), CodeGenError> {
        // Generate list_add_Int32 specialization
        self.output.push_str(
            "  (func $list_add_Int32 (param $list i32) (param $value i32) (result i32)\n",
        );
        self.output.push_str("    (local $length i32)\n");
        self.output.push_str("    (local $capacity i32)\n");
        self.output.push_str("    (local $new_list i32)\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Load current length and capacity\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $length\n");
        self.output.push_str("    \n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.load\n");
        self.output.push_str("    local.set $capacity\n");
        self.output.push_str("    \n");
        self.output
            .push_str("    ;; Calculate new size: header + (length + 1) * 4\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    call $allocate\n");
        self.output.push_str("    local.set $new_list\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Set new length\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Set new capacity\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Copy existing elements\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    memory.copy\n");
        self.output.push_str("    \n");
        self.output.push_str("    ;; Add new element\n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("    i32.const 8\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $length\n");
        self.output.push_str("    i32.const 4\n");
        self.output.push_str("    i32.mul\n");
        self.output.push_str("    i32.add\n");
        self.output.push_str("    local.get $value\n");
        self.output.push_str("    i32.store\n");
        self.output.push_str("    \n");
        self.output.push_str("    local.get $new_list\n");
        self.output.push_str("  )\n");

        self.functions.insert(
            "list_add_Int32".to_string(),
            FunctionSig {
                _params: vec![WasmType::I32, WasmType::I32],
                result: Some(WasmType::I32),
            },
        );

        Ok(())
    }

    fn generate_imports(&mut self, imports: &[ImportDecl]) -> Result<(), CodeGenError> {
        if imports.is_empty() {
            return Ok(());
        }

        let import = &imports[0];
        Err(CodeGenError::UnsupportedFeature(format!(
            "source-level imports must be resolved before code generation; unresolved import {} remains",
            Self::format_import(import)
        )))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn generate_canonical_abi_scalar_imports(
        &mut self,
        program: &Program,
    ) -> Result<(), CodeGenError> {
        if self.canonical_abi_scalar_imports.is_empty() {
            return Ok(());
        }

        let mut source_names = HashSet::new();
        let mut core_names = HashSet::new();
        for import in &self.canonical_abi_scalar_imports {
            if !Self::is_safe_generated_wasm_identifier(&import.source_function) {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "generated Canonical ABI import has invalid source binding '{}'",
                    import.source_function
                )));
            }
            if import.module.is_empty() || import.name.is_empty() {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "generated Canonical ABI import '{}' has an empty Core import name",
                    import.source_function
                )));
            }
            if !source_names.insert(import.source_function.as_str()) {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "duplicate generated Canonical ABI source binding '{}'",
                    import.source_function
                )));
            }
            if !core_names.insert((import.module.as_str(), import.name.as_str())) {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "duplicate generated Canonical ABI Core import '{}::{}'",
                    import.module, import.name
                )));
            }

            let mut matching_declarations = 0usize;
            for declaration in &program.declarations {
                let source_public = matches!(declaration, TopDecl::Export(_));
                let TopDecl::Function(function) = Self::decl_codegen_item(declaration) else {
                    continue;
                };
                if function.name != import.source_function {
                    continue;
                }
                matching_declarations += 1;
                if source_public {
                    return Err(CodeGenError::InvalidCheckedIr(format!(
                        "generated Canonical ABI import binding '{}' must remain private",
                        import.source_function
                    )));
                }
                if function.is_async
                    || !function.type_params.is_empty()
                    || !function.temporal_constraints.is_empty()
                {
                    return Err(CodeGenError::InvalidCheckedIr(format!(
                        "generated Canonical ABI import binding '{}' must be synchronous and concrete",
                        import.source_function
                    )));
                }
            }
            if matching_declarations != 1 {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "generated Canonical ABI import binding '{}' has {} source declarations; expected exactly one",
                    import.source_function, matching_declarations
                )));
            }
        }

        self.output
            .push_str("  ;; External WIT Standard32 imports\n");
        for import in &self.canonical_abi_scalar_imports {
            self.output.push_str("  (import \"");
            Self::push_wat_string_contents(&mut self.output, &import.module);
            self.output.push_str("\" \"");
            Self::push_wat_string_contents(&mut self.output, &import.name);
            self.output
                .push_str(&format!("\" (func ${}", import.source_function));
            if !import.params.is_empty() {
                self.output.push_str(" (param");
                for ty in &import.params {
                    self.output.push(' ');
                    self.output
                        .push_str(Self::canonical_abi_scalar_type_name(*ty));
                }
                self.output.push(')');
            }
            if let Some(result) = import.result {
                self.output.push_str(" (result ");
                self.output
                    .push_str(Self::canonical_abi_scalar_type_name(result));
                self.output.push(')');
            }
            self.output.push_str("))\n");
        }
        self.output.push('\n');
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn validate_canonical_abi_scalar_import_signatures(&self) -> Result<(), CodeGenError> {
        for import in &self.canonical_abi_scalar_imports {
            let signature = self.functions.get(&import.source_function).ok_or_else(|| {
                CodeGenError::InvalidCheckedIr(format!(
                    "generated Canonical ABI import binding '{}' has no checked signature",
                    import.source_function
                ))
            })?;
            let expected_params = import
                .params
                .iter()
                .copied()
                .map(Self::canonical_abi_scalar_wasm_type)
                .collect::<Vec<_>>();
            let expected_result = import.result.map(Self::canonical_abi_scalar_wasm_type);
            if signature._params != expected_params || signature.result != expected_result {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "generated Canonical ABI import binding '{}' does not match its checked Restrict signature",
                    import.source_function
                )));
            }
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn is_canonical_abi_scalar_import(&self, function: &str) -> bool {
        self.canonical_abi_scalar_imports
            .iter()
            .any(|import| import.source_function == function)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn canonical_abi_scalar_wasm_type(ty: CanonicalAbiScalarType) -> WasmType {
        match ty {
            CanonicalAbiScalarType::I32 => WasmType::I32,
            CanonicalAbiScalarType::I64 => WasmType::I64,
            CanonicalAbiScalarType::F64 => WasmType::F64,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn canonical_abi_scalar_type_name(ty: CanonicalAbiScalarType) -> &'static str {
        match ty {
            CanonicalAbiScalarType::I32 => "i32",
            CanonicalAbiScalarType::I64 => "i64",
            CanonicalAbiScalarType::F64 => "f64",
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn is_safe_generated_wasm_identifier(value: &str) -> bool {
        let mut chars = value.chars();
        matches!(chars.next(), Some('a'..='z' | 'A'..='Z' | '_'))
            && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn push_wat_string_contents(output: &mut String, value: &str) {
        for byte in value.bytes() {
            match byte {
                b'"' => output.push_str("\\\""),
                b'\\' => output.push_str("\\\\"),
                0x20..=0x7e => output.push(char::from(byte)),
                _ => output.push_str(&format!("\\{byte:02x}")),
            }
        }
    }

    fn format_import(import: &ImportDecl) -> String {
        let module_name = import.module_path.join(".");

        match &import.items {
            ImportItems::All => format!("{}.*", module_name),
            ImportItems::Named(items) => format!("{}.{{{}}}", module_name, items.join(", ")),
        }
    }

    fn is_scalar_host_export_type(ty: &Type) -> bool {
        matches!(
            ty,
            Type::Named(name)
                if matches!(
                    name.as_str(),
                    "Int32" | "Int64" | "Float64" | "Boolean" | "Char" | "Unit"
                )
        )
    }

    fn ensure_scalar_host_export_type(
        export_name: &str,
        position: &str,
        ty: &Type,
    ) -> Result<(), CodeGenError> {
        if Self::is_scalar_host_export_type(ty) {
            return Ok(());
        }

        Err(CodeGenError::UnsupportedFeature(format!(
            "Exported function '{}' {} type {} requires a composite host ABI; v0.0.1 exports support only scalar Int32, Int64, Float64, Boolean, Char, and ()",
            export_name, position, ty
        )))
    }

    fn ensure_scalar_host_export_function(
        func: &FunDecl,
        source_sig: Option<&FunctionSourceSig>,
    ) -> Result<(), CodeGenError> {
        for param in &func.params {
            Self::ensure_scalar_host_export_type(
                &func.name,
                &format!("parameter '{}'", param.name),
                &param.ty,
            )?;
        }

        if let Some(return_type) = source_sig
            .and_then(|sig| sig.result.as_ref())
            .or(func.return_type.as_ref())
        {
            Self::ensure_scalar_host_export_type(&func.name, "return", return_type)?;
        }

        Ok(())
    }

    fn ensure_scalar_host_export_global(name: &str, ty: &Type) -> Result<(), CodeGenError> {
        if Self::is_scalar_host_export_type(ty) {
            return Ok(());
        }

        Err(CodeGenError::UnsupportedFeature(format!(
            "Exported top-level binding '{}' has type {} which requires a composite host ABI; v0.0.1 global exports support only scalar Int32, Int64, Float64, Boolean, Char, and ()",
            name, ty
        )))
    }

    fn scalar_repr_wasm_type(repr: ScalarRepr) -> WasmType {
        match repr {
            ScalarRepr::I32 => WasmType::I32,
            ScalarRepr::I64 => WasmType::I64,
            ScalarRepr::F64 => WasmType::F64,
        }
    }

    fn flat_record_codegen_layout(
        &self,
        function_name: &str,
        position: &str,
        source_type: &Type,
        flattened_fields: &[ScalarRepr],
    ) -> Result<(usize, Vec<(u32, WasmType)>), CodeGenError> {
        let record_name = self.source_record_name(source_type).ok_or_else(|| {
            CodeGenError::InvalidCheckedIr(format!(
                "function '{}' {} flat-record-v1 summary has no codegen record type",
                function_name, position
            ))
        })?;
        let source_fields = self
            .instantiated_record_fields(record_name, Some(source_type))
            .ok_or_else(|| {
                CodeGenError::InvalidCheckedIr(format!(
                    "function '{}' {} record '{}' has no codegen layout",
                    function_name, position, record_name
                ))
            })?;
        if source_fields.len() != flattened_fields.len() {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "function '{}' {} flat-record-v1 field count does not match record '{}'",
                function_name, position, record_name
            )));
        }

        let mut layout = Vec::with_capacity(source_fields.len());
        for ((field_name, source_field_type), flattened) in
            source_fields.iter().zip(flattened_fields)
        {
            let wasm_type = self.convert_type(source_field_type)?;
            if wasm_type != Self::scalar_repr_wasm_type(*flattened) {
                return Err(CodeGenError::InvalidCheckedIr(format!(
                    "function '{}' {} flat-record-v1 field representation does not match '{}.{}'",
                    function_name, position, record_name, field_name
                )));
            }
            let offset =
                self.instantiated_record_field_offset(record_name, Some(source_type), field_name)?;
            layout.push((offset, wasm_type));
        }

        Ok((
            self.instantiated_record_size(record_name, Some(source_type), source_fields.len()),
            layout,
        ))
    }

    fn generate_flat_record_export_adapter(
        &mut self,
        function: &FunDecl,
        source_signature: &FunctionSourceSig,
        host_abi: &CheckedHostFunctionAbi,
    ) -> Result<String, CodeGenError> {
        if source_signature.params.len() != host_abi.params.len()
            || function.params.len() != host_abi.params.len()
        {
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "function '{}' host adapter signature is inconsistent",
                function.name
            )));
        }

        let mut wrapper_name = format!("__restrict_flat_record_v1_{}", function.name);
        while self.functions.contains_key(&wrapper_name)
            || self
                .generated_host_adapter_functions
                .contains(&wrapper_name)
        {
            wrapper_name.push('_');
        }
        let mut depth_global_name = format!("{}_depth", wrapper_name);
        while self.global_types.contains_key(&depth_global_name)
            || self
                .generated_host_adapter_globals
                .contains(&depth_global_name)
            || matches!(
                depth_global_name.as_str(),
                "current_arena" | "resource_list_head"
            )
        {
            depth_global_name.push('_');
        }

        let mut external_parameters = Vec::<Vec<(String, WasmType)>>::new();
        let mut record_parameter_layouts =
            Vec::<Option<(String, usize, Vec<(u32, WasmType)>)>>::new();
        for (parameter_index, ((source_type, source_parameter), parameter_abi)) in source_signature
            .params
            .iter()
            .zip(&function.params)
            .zip(&host_abi.params)
            .enumerate()
        {
            match parameter_abi {
                HostAbi::Unit => {
                    external_parameters.push(vec![(
                        format!("host_arg_{}", parameter_index),
                        WasmType::I32,
                    )]);
                    record_parameter_layouts.push(None);
                }
                HostAbi::Scalar(repr) => {
                    external_parameters.push(vec![(
                        format!("host_arg_{}", parameter_index),
                        Self::scalar_repr_wasm_type(*repr),
                    )]);
                    record_parameter_layouts.push(None);
                }
                HostAbi::FlatRecord { fields } => {
                    let layout = self.flat_record_codegen_layout(
                        &function.name,
                        &format!("parameter '{}'", source_parameter.name),
                        source_type,
                        fields,
                    )?;
                    external_parameters.push(
                        fields
                            .iter()
                            .enumerate()
                            .map(|(field_index, repr)| {
                                (
                                    format!("host_arg_{}_{}", parameter_index, field_index),
                                    Self::scalar_repr_wasm_type(*repr),
                                )
                            })
                            .collect(),
                    );
                    record_parameter_layouts.push(Some((
                        format!("host_record_{}", parameter_index),
                        layout.0,
                        layout.1,
                    )));
                }
                HostAbi::InternalOnly(_) => {
                    return Err(CodeGenError::UnsupportedFeature(format!(
                        "Exported function '{}' parameter '{}' is not supported by flat-record-v1",
                        function.name, source_parameter.name
                    )));
                }
            }
        }

        let (result_types, result_record_layout) = match &host_abi.result {
            HostAbi::Unit => (Vec::new(), None),
            HostAbi::Scalar(repr) => (vec![Self::scalar_repr_wasm_type(*repr)], None),
            HostAbi::FlatRecord { fields } => {
                let source_result = source_signature.result.as_ref().ok_or_else(|| {
                    CodeGenError::InvalidCheckedIr(format!(
                        "function '{}' has no source result for its flat-record-v1 adapter",
                        function.name
                    ))
                })?;
                let layout = self.flat_record_codegen_layout(
                    &function.name,
                    "return",
                    source_result,
                    fields,
                )?;
                (
                    fields
                        .iter()
                        .map(|repr| Self::scalar_repr_wasm_type(*repr))
                        .collect(),
                    Some(layout.1),
                )
            }
            HostAbi::InternalOnly(_) => {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "Exported function '{}' return type is not supported by flat-record-v1",
                    function.name
                )));
            }
        };

        let arena_addr = self.reserve_arena()?;
        self.generated_host_adapter_functions
            .insert(wrapper_name.clone());
        self.generated_host_adapter_globals
            .insert(depth_global_name.clone());

        self.output.push_str("\n  ;; flat-record-v1 host adapter\n");
        self.output.push_str(&format!(
            "  (global ${} (mut i32) (i32.const 0))\n",
            depth_global_name
        ));
        self.output.push_str(&format!("  (func ${}", wrapper_name));
        for parameter_group in &external_parameters {
            for (name, wasm_type) in parameter_group {
                self.output.push_str(&format!(
                    " (param ${} {})",
                    name,
                    self.wasm_type_str(*wasm_type)
                ));
            }
        }
        if !result_types.is_empty() {
            self.output.push_str(" (result");
            for result_type in &result_types {
                self.output
                    .push_str(&format!(" {}", self.wasm_type_str(*result_type)));
            }
            self.output.push(')');
        }
        self.output.push('\n');
        self.output
            .push_str("    (local $host_entry_prev_arena i32)\n");
        self.output.push_str("    (local $host_entry_depth i32)\n");
        self.output
            .push_str("    (local $host_entry_arena_mark i32)\n");
        for record_layout in record_parameter_layouts.iter().flatten() {
            self.output
                .push_str(&format!("    (local ${} i32)\n", record_layout.0));
        }
        if result_record_layout.is_some() {
            self.output
                .push_str("    (local $host_result_record i32)\n");
        }
        for (index, result_type) in result_types.iter().enumerate() {
            self.output.push_str(&format!(
                "    (local $host_result_{} {})\n",
                index,
                self.wasm_type_str(*result_type)
            ));
        }

        self.output
            .push_str("    ;; Own all pointer-backed values until results are copied out\n");
        self.output.push_str("    global.get $current_arena\n");
        self.output
            .push_str("    local.set $host_entry_prev_arena\n");
        self.output
            .push_str(&format!("    global.get ${}\n", depth_global_name));
        self.output.push_str("    local.tee $host_entry_depth\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str(&format!("        i32.const {}\n", arena_addr));
        self.output.push_str("        call $arena_init\n");
        self.output.push_str("        drop\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output
            .push_str(&format!("        i32.const {}\n", arena_addr));
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output.push_str("        i32.load\n");
        self.output
            .push_str("        local.set $host_entry_arena_mark\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output.push_str("    local.get $host_entry_depth\n");
        self.output.push_str("    i32.const 1\n");
        self.output.push_str("    i32.add\n");
        self.output
            .push_str(&format!("    global.set ${}\n", depth_global_name));
        self.output
            .push_str(&format!("    i32.const {}\n", arena_addr));
        self.output.push_str("    global.set $current_arena\n");

        for (parameter_index, record_layout) in record_parameter_layouts.iter().enumerate() {
            let Some((pointer_local, record_size, fields)) = record_layout else {
                continue;
            };
            self.output
                .push_str(&format!("    i32.const {}\n", record_size));
            self.output.push_str("    call $allocate\n");
            self.output
                .push_str(&format!("    local.set ${}\n", pointer_local));
            for (field_index, (offset, wasm_type)) in fields.iter().enumerate() {
                self.output
                    .push_str(&format!("    local.get ${}\n", pointer_local));
                if *offset != 0 {
                    self.output.push_str(&format!("    i32.const {}\n", offset));
                    self.output.push_str("    i32.add\n");
                }
                self.output.push_str(&format!(
                    "    local.get ${}\n",
                    external_parameters[parameter_index][field_index].0
                ));
                self.output.push_str(&format!(
                    "    {}\n",
                    self.wasm_store_op_for_wasm_type(*wasm_type)
                ));
            }
        }

        for (parameter_index, parameter_abi) in host_abi.params.iter().enumerate() {
            match parameter_abi {
                HostAbi::Unit | HostAbi::Scalar(_) => self.output.push_str(&format!(
                    "    local.get ${}\n",
                    external_parameters[parameter_index][0].0
                )),
                HostAbi::FlatRecord { .. } => {
                    let (pointer_local, _, _) = record_parameter_layouts[parameter_index]
                        .as_ref()
                        .expect("validated flat-record parameter adapter");
                    self.output
                        .push_str(&format!("    local.get ${}\n", pointer_local));
                }
                HostAbi::InternalOnly(_) => unreachable!("validated before adapter emission"),
            }
        }
        self.output
            .push_str(&format!("    call ${}\n", function.name));

        match &host_abi.result {
            HostAbi::Unit => {}
            HostAbi::Scalar(_) => self.output.push_str("    local.set $host_result_0\n"),
            HostAbi::FlatRecord { .. } => {
                self.output.push_str("    local.set $host_result_record\n");
                for (index, (offset, wasm_type)) in result_record_layout
                    .as_ref()
                    .expect("validated flat-record result layout")
                    .iter()
                    .enumerate()
                {
                    self.output.push_str("    local.get $host_result_record\n");
                    if *offset != 0 {
                        self.output.push_str(&format!("    i32.const {}\n", offset));
                        self.output.push_str("    i32.add\n");
                    }
                    self.output.push_str(&format!(
                        "    {}\n",
                        self.wasm_load_op_for_wasm_type(*wasm_type)
                    ));
                    self.output
                        .push_str(&format!("    local.set $host_result_{}\n", index));
                }
            }
            HostAbi::InternalOnly(_) => unreachable!("validated before adapter emission"),
        }

        self.output
            .push_str("    ;; Pointer-backed values must not escape this arena reset\n");
        self.output.push_str("    local.get $host_entry_depth\n");
        self.output
            .push_str(&format!("    global.set ${}\n", depth_global_name));
        self.output.push_str("    local.get $host_entry_depth\n");
        self.output.push_str("    i32.eqz\n");
        self.output.push_str("    (if\n");
        self.output.push_str("      (then\n");
        self.output
            .push_str(&format!("        i32.const {}\n", arena_addr));
        self.output.push_str("        call $arena_reset\n");
        self.output.push_str("      )\n");
        self.output.push_str("      (else\n");
        self.output
            .push_str(&format!("        i32.const {}\n", arena_addr));
        self.output.push_str("        i32.const 4\n");
        self.output.push_str("        i32.add\n");
        self.output
            .push_str("        local.get $host_entry_arena_mark\n");
        self.output.push_str("        i32.store\n");
        self.output.push_str("      )\n");
        self.output.push_str("    )\n");
        self.output
            .push_str("    local.get $host_entry_prev_arena\n");
        self.output.push_str("    global.set $current_arena\n");
        for index in 0..result_types.len() {
            self.output
                .push_str(&format!("    local.get $host_result_{}\n", index));
        }
        self.output.push_str("  )\n");

        Ok(wrapper_name)
    }

    fn generate_exports(&mut self, program: &Program) -> Result<(), CodeGenError> {
        if let Some(selected) = self.component_internal_exports.clone() {
            let private_selected = self.component_private_internal_exports.clone();
            return self.generate_component_internal_exports(program, &selected, &private_selected);
        }

        let mut has_exports = false;

        for decl in &program.declarations {
            if let TopDecl::Export(export_decl) = decl {
                if !has_exports {
                    self.output.push_str("\n  ;; Module exports\n");
                    has_exports = true;
                }

                match &*export_decl.item {
                    TopDecl::Function(func) => {
                        if !func.type_params.is_empty() {
                            return Err(CodeGenError::UnsupportedFeature(format!(
                                "Exported generic function '{}' requires a concrete ABI and is not supported yet",
                                func.name
                            )));
                        }
                        if self.function_requires_flat_record_adapter(&func.name) {
                            let source_signature = self
                                .function_source_sigs
                                .get(&func.name)
                                .cloned()
                                .ok_or_else(|| {
                                    CodeGenError::InvalidCheckedIr(format!(
                                        "function '{}' has no source signature for its host adapter",
                                        func.name
                                    ))
                                })?;
                            let host_abi = self
                                .function_host_abis
                                .get(&func.name)
                                .cloned()
                                .ok_or_else(|| {
                                    CodeGenError::InvalidCheckedIr(format!(
                                        "function '{}' has no checked host ABI summary",
                                        func.name
                                    ))
                                })?;
                            let wrapper = self.generate_flat_record_export_adapter(
                                func,
                                &source_signature,
                                &host_abi,
                            )?;
                            self.output.push_str(&format!(
                                "  (export \"{}\" (func ${}))\n",
                                self.source_function_name(&func.name),
                                wrapper
                            ));
                        } else {
                            Self::ensure_scalar_host_export_function(
                                func,
                                self.function_source_sigs.get(&func.name),
                            )?;
                            self.output.push_str(&format!(
                                "  (export \"{}\" (func ${}))\n",
                                self.source_function_name(&func.name),
                                func.name
                            ));
                        }
                    }
                    TopDecl::Record(record) => {
                        self.output.push_str(&format!(
                            "  ;; source export record {} has no direct Wasm export\n",
                            record.name
                        ));
                    }
                    TopDecl::Enum(enum_decl) => {
                        self.output.push_str(&format!(
                            "  ;; source export enum {} has no direct Wasm export\n",
                            enum_decl.name
                        ));
                    }
                    TopDecl::Form(form) => {
                        self.output.push_str(&format!(
                            "  ;; source export form {} has no direct Wasm export\n",
                            form.name
                        ));
                    }
                    TopDecl::Binding(binding) => {
                        let export_name = match &binding.pattern {
                            Pattern::Ident(name) => name.clone(),
                            _ => {
                                return Err(CodeGenError::UnsupportedFeature(
                                    "Complex top-level binding exports are not supported yet"
                                        .to_string(),
                                ));
                            }
                        };
                        if !self.global_types.contains_key(&export_name) {
                            return Err(CodeGenError::UnsupportedFeature(format!(
                                "Exported top-level binding '{}' is not a supported constant global",
                                export_name
                            )));
                        }
                        if let Some(source_ty) = self.global_source_types.get(&export_name) {
                            Self::ensure_scalar_host_export_global(&export_name, source_ty)?;
                        }
                        self.output.push_str(&format!(
                            "  (export \"{}\" (global ${}))\n",
                            export_name, export_name
                        ));
                    }
                    _ => {
                        return Err(CodeGenError::UnsupportedFeature(
                            "Only concrete function exports, source-level record, enum, or form metadata exports, and constant global exports are supported by codegen".to_string(),
                        ));
                    }
                }
            }
        }

        Ok(())
    }

    fn generate_component_internal_exports(
        &mut self,
        program: &Program,
        selected: &HashSet<String>,
        private_selected: &HashSet<String>,
    ) -> Result<(), CodeGenError> {
        // Adapters are injected after the optional Core optimizer runs. Keep
        // their arena entry primitives as private nested-module exports so
        // reachability elimination cannot discard the named definitions that
        // the injected wrappers call.
        self.output
            .push_str("\n  ;; Private Core runtime for Component adapters\n");
        self.output.push_str(
            "  (export \"__restrict_component_current_arena\" (global $current_arena))\n",
        );
        self.output
            .push_str("  (export \"__restrict_component_arena_init\" (func $arena_init))\n");
        self.output
            .push_str("  (export \"__restrict_component_arena_reset\" (func $arena_reset))\n");
        self.output
            .push_str("  (export \"__restrict_component_allocate\" (func $allocate))\n");
        let mut found = HashSet::new();
        for declaration in &program.declarations {
            let TopDecl::Export(export) = declaration else {
                continue;
            };
            let TopDecl::Function(function) = export.item.as_ref() else {
                continue;
            };
            if !selected.contains(&function.name) {
                continue;
            }
            if !function.type_params.is_empty() {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "Component implementation export '{}' requires an explicit concrete specialization",
                    function.name
                )));
            }
            if found.insert(function.name.clone()) {
                if found.len() == 1 {
                    self.output
                        .push_str("\n  ;; Private Core exports for Component adapters\n");
                }
                self.output.push_str(&format!(
                    "  (export \"{}\" (func ${}))\n",
                    function.name, function.name
                ));
            }
        }

        if found != *selected {
            let mut missing = selected.difference(&found).cloned().collect::<Vec<_>>();
            missing.sort();
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "Component adapter selections are not source-public root functions: {}",
                missing.join(", ")
            )));
        }

        let mut found_private = HashSet::new();
        for declaration in &program.declarations {
            let TopDecl::Function(function) = declaration else {
                continue;
            };
            if !private_selected.contains(&function.name) {
                continue;
            }
            if !function.type_params.is_empty() {
                return Err(CodeGenError::UnsupportedFeature(format!(
                    "private Component support function '{}' must be concrete",
                    function.name
                )));
            }
            if found_private.insert(function.name.clone()) {
                self.output.push_str(&format!(
                    "  (export \"{}\" (func ${}))\n",
                    function.name, function.name
                ));
            }
        }

        if found_private != *private_selected {
            let mut missing = private_selected
                .difference(&found_private)
                .cloned()
                .collect::<Vec<_>>();
            missing.sort();
            return Err(CodeGenError::InvalidCheckedIr(format!(
                "Component private support selections are not root-private functions: {}",
                missing.join(", ")
            )));
        }

        if !self.component_specialization_core_exports.is_empty() {
            let root_generic_functions = program
                .declarations
                .iter()
                .filter_map(|declaration| {
                    let TopDecl::Export(export) = declaration else {
                        return None;
                    };
                    let TopDecl::Function(function) = export.item.as_ref() else {
                        return None;
                    };
                    (!function.type_params.is_empty()).then_some(function.name.as_str())
                })
                .collect::<HashSet<_>>();
            for specialization in &self.component_generic_specializations {
                if !root_generic_functions.contains(specialization.source_function.as_str()) {
                    return Err(CodeGenError::InvalidCheckedIr(format!(
                        "Component specialization source '{}' is not a source-public root generic function",
                        specialization.source_function
                    )));
                }
            }
            self.output
                .push_str("\n  ;; Private specialized Core exports for Component adapters\n");
            for (core_symbol, generated_name) in &self.component_specialization_core_exports {
                let signature = self.functions.get(generated_name).ok_or_else(|| {
                    CodeGenError::InvalidCheckedIr(format!(
                        "generated Component specialization '{}' has no Core signature",
                        generated_name
                    ))
                })?;
                self.output.push_str(&format!("  (func ${core_symbol}"));
                for (index, ty) in signature._params.iter().enumerate() {
                    self.output.push_str(&format!(
                        " (param $component_specialization_arg_{index} {})",
                        self.wasm_type_str(*ty)
                    ));
                }
                if let Some(result) = signature.result {
                    self.output
                        .push_str(&format!(" (result {})", self.wasm_type_str(result)));
                }
                self.output.push('\n');
                for index in 0..signature._params.len() {
                    self.output.push_str(&format!(
                        "    local.get $component_specialization_arg_{index}\n"
                    ));
                }
                self.output
                    .push_str(&format!("    call ${generated_name}\n  )\n"));
                self.output.push_str(&format!(
                    "  (export \"{}\" (func ${}))\n",
                    core_symbol, core_symbol
                ));
            }
        }
        Ok(())
    }

    fn generate_prototype_clone_expr(
        &mut self,
        proto_clone: &PrototypeCloneExpr,
    ) -> Result<(), CodeGenError> {
        Err(CodeGenError::UnsupportedFeature(format!(
            "prototype clone for '{}' requires real prototype identity metadata and is not supported by codegen yet",
            proto_clone.base
        )))
    }

    fn get_expr_type(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::RecordLit(record) => {
                // Try to infer from record name if available
                Some(record.name.clone())
            }
            ExprKind::Ident(name) => {
                if let Some(source_ty) = self.lookup_visible_value_source_type(name) {
                    if let Type::Named(type_name) = source_ty {
                        if self.records.contains_key(&type_name) {
                            return Some(type_name);
                        }
                    }
                    return None;
                }

                self.has_active_local_binding(name)
                    .then(|| self.var_types.get(name).cloned())
                    .flatten()
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod memory_layout_tests {
    use super::{WasmCodeGen, WasmOptimizationLevel};
    use crate::ast::Type;
    use crate::ir::builder::build_checked_ir;
    use crate::{parse_program, TypeChecker, WasmTargetProfile};
    use std::collections::HashMap;

    fn checked_program(
        source: &str,
    ) -> (crate::ast::Program, crate::ir::builder::CheckedProgramIr) {
        let (remaining, program) = parse_program(source).expect("source should parse");
        assert!(remaining.trim().is_empty());
        let mut checker = TypeChecker::new();
        checker
            .check_program(&program)
            .expect("source should type check");
        let checked = build_checked_ir(&program, &checker).expect("checked IR should build");
        (program, checked)
    }

    #[test]
    fn component_internal_mode_keeps_only_selected_composite_implementations() {
        let (program, checked) = checked_program(
            r#"
pub record Pair {
    left: Int32,
    right: Int64
}

pub fun keep_pair: (pair: Pair) -> Pair = { pair }
pub fun unselected: (value: Int32) -> Int32 = { value }
"#,
        );
        let mut codegen = WasmCodeGen::new()
            .with_target_profile(WasmTargetProfile::WasmCore)
            .with_component_internal_exports(["keep_pair"]);
        let wat = codegen
            .generate_checked(&program, &checked)
            .expect("Component mode should retain the internal pointer ABI without publishing it");

        assert!(wat.contains("(export \"keep_pair\" (func $keep_pair))"));
        assert!(!wat.contains("(export \"unselected\""));
        assert!(!wat.contains("(export \"_start\""));
        assert!(codegen.component_adapter_arena_addr().is_some());
        let wasm = wat::parse_str(&wat).expect("Component implementation WAT should assemble");
        wasmparser::Validator::new()
            .validate_all(&wasm)
            .expect("Component implementation Core Wasm should validate");
    }

    #[test]
    fn component_internal_mode_rejects_a_selected_function_that_shadows_a_runtime_name() {
        let (program, checked) = checked_program(
            r#"
pub fun max: (a: Int32, b: Int32) -> Int32 = { a * 10 + b }
"#,
        );
        let error = WasmCodeGen::new()
            .with_target_profile(WasmTargetProfile::WasmCore)
            .with_component_internal_exports(["max"])
            .generate_checked(&program, &checked)
            .expect_err("a selected shadowing function has no source-name mapping yet");
        assert!(
            error
                .to_string()
                .contains("shadows a built-in runtime function"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn component_internal_mode_accepts_an_unselected_function_that_shadows_a_runtime_name() {
        let (program, checked) = checked_program(
            r#"
fun max: (a: Int32, b: Int32) -> Int32 = { a * 10 + b }
pub fun uses_max: (a: Int32) -> Int32 = { (a, 1) max }
"#,
        );
        let wat = WasmCodeGen::new()
            .with_target_profile(WasmTargetProfile::WasmCore)
            .with_component_internal_exports(["uses_max"])
            .generate_checked(&program, &checked)
            .expect("a private shadowing function is renamed like any other");
        assert!(wat.contains("(func $__restrict_user@max"));
        assert!(wat.contains("(export \"uses_max\" (func $uses_max))"));
        let wasm = wat::parse_str(&wat).expect("WAT should assemble");
        wasmparser::Validator::new()
            .validate_all(&wasm)
            .expect("Core Wasm should validate");
    }

    #[test]
    fn component_internal_mode_rejects_non_public_or_missing_selections() {
        let (program, checked) = checked_program(
            r#"
fun private_value: () -> Int32 = { 1 }
pub fun public_value: () -> Int32 = { 2 }
"#,
        );
        let error = WasmCodeGen::new()
            .with_target_profile(WasmTargetProfile::WasmCore)
            .with_component_internal_exports(["private_value"])
            .generate_checked(&program, &checked)
            .expect_err("private Component implementation selection must fail closed");
        assert!(error
            .to_string()
            .contains("not source-public root functions: private_value"));
    }

    #[test]
    fn component_internal_mode_retains_explicit_private_resource_support() {
        let (program, checked) = checked_program(
            r#"
fun close_value: (value: Int32) -> () = { () }
pub fun public_value: () -> Int32 = { 2 }
"#,
        );
        let mut codegen = WasmCodeGen::new()
            .with_target_profile(WasmTargetProfile::WasmCore)
            .with_component_internal_exports(["public_value"])
            .with_component_private_internal_exports(["close_value"]);
        let wat = codegen
            .generate_checked(&program, &checked)
            .expect("validated private Component support should be retained");

        assert!(wat.contains("(export \"public_value\" (func $public_value))"));
        assert!(wat.contains("(export \"close_value\" (func $close_value))"));
    }

    #[test]
    fn component_callable_factory_rejects_resource_capture() {
        let (program, checked) = checked_program(
            r#"
pub record Counter {
    value: Int32
}

pub fun make_transform: (seed: Int32) -> Int32 -> Int32 = {
    val counter = Counter { value: seed };
    |value: Int32| value + counter.value
}
"#,
        );
        let error = WasmCodeGen::new()
            .with_target_profile(WasmTargetProfile::WasmCore)
            .with_component_internal_exports(["make_transform"])
            .with_component_callable_capture_guard(["make_transform"], ["Counter"])
            .generate_checked(&program, &checked)
            .expect_err("resource-bearing callable captures must fail closed in v0.1");

        let message = error.to_string();
        assert!(message.contains("make_transform"));
        assert!(message.contains("counter"));
        assert!(message.contains("value-only"));
    }

    #[test]
    fn component_callable_factory_accepts_value_capture() {
        let (program, checked) = checked_program(
            r#"
pub fun make_transform: (offset: Int32) -> Int32 -> Int32 = {
    |value: Int32| value + offset
}
"#,
        );
        let mut codegen = WasmCodeGen::new()
            .with_target_profile(WasmTargetProfile::WasmCore)
            .with_component_internal_exports(["make_transform"])
            .with_component_callable_capture_guard(["make_transform"], ["Counter"]);
        codegen
            .generate_checked(&program, &checked)
            .expect("ordinary value captures remain valid once-callable environments");
    }

    #[test]
    fn release_component_callable_factory_keeps_private_indirect_table() {
        let (program, checked) = checked_program(
            r#"
pub fun make_transform: (offset: Int32) -> Int32 -> Int32 = {
    |value: Int32| value + offset
}
"#,
        );
        let mut codegen = WasmCodeGen::new()
            .with_target_profile(WasmTargetProfile::WasmCore)
            .with_optimization_level(WasmOptimizationLevel::Release)
            .with_component_internal_exports(["make_transform"])
            .with_component_callable_capture_guard(["make_transform"], std::iter::empty::<&str>());
        let wat = codegen
            .generate_checked(&program, &checked)
            .expect("release Component callable factories must retain their indirect target");

        assert!(wat.contains("(table $__restrict_component_callable_table 1 funcref)"));
        assert!(wat.contains(
            "(export \"__restrict_component_callable_table\" (table $__restrict_component_callable_table))"
        ));
        assert!(wat.contains("(elem (i32.const 0) func $lambda_0)"));
        assert!(wat.contains("(func $lambda_0"));
        let wasm = wat::parse_str(&wat).expect("release callable Core WAT should assemble");
        wasmparser::Validator::new()
            .validate_all(&wasm)
            .expect("release callable Core Wasm should validate");
    }

    #[test]
    fn string_memory_offsets_align_and_reject_address_overflow() {
        assert_eq!(
            WasmCodeGen::next_string_memory_offset(1024, 5).expect("small strings should fit"),
            1036
        );
        assert!(WasmCodeGen::next_string_memory_offset(u32::MAX - 4, 1).is_err());
    }

    #[test]
    fn form_method_symbols_encode_each_identity_component_injectively() {
        let boundary_left = WasmCodeGen::form_method_function_name("A", "B", "c_d");
        let boundary_right = WasmCodeGen::form_method_function_name("A", "B_c", "d");
        assert_ne!(boundary_left, boundary_right);
        assert_eq!(boundary_left, "__restrict_form@41@42@635f64");
        assert_eq!(boundary_right, "__restrict_form@41@425f63@64");
        assert_ne!(boundary_left, "__restrict_form_41_for_42_635f64");

        let module_qualified =
            WasmCodeGen::form_method_function_name("pkg$forms", "Widget", "show");
        let underscore_spelling =
            WasmCodeGen::form_method_function_name("pkg_forms", "Widget", "show");
        assert_ne!(module_qualified, underscore_spelling);
        assert_eq!(
            module_qualified,
            "__restrict_form@706b6724666f726d73@576964676574@73686f77"
        );

        let unicode = WasmCodeGen::form_method_function_name("描画", "対象", "表示");
        let former_sanitized_shape = WasmCodeGen::form_method_function_name("__", "__", "__");
        assert_ne!(unicode, former_sanitized_shape);
        assert_eq!(
            unicode,
            "__restrict_form@e68f8fe794bb@e5afbee8b1a1@e8a1a8e7a4ba"
        );
    }

    #[test]
    fn impl_method_symbols_encode_each_identity_component_injectively() {
        let boundary_left = WasmCodeGen::method_function_name("B", "c_d");
        let boundary_right = WasmCodeGen::method_function_name("B_c", "d");

        assert_eq!(boundary_left, "__restrict_impl@42@635f64");
        assert_eq!(boundary_right, "__restrict_impl@425f63@64");
        assert_ne!(boundary_left, boundary_right);
        assert_ne!(boundary_left, "B_c_d");
    }

    #[test]
    fn generic_specialization_symbols_encode_canonical_types_injectively() {
        let named = Type::Named("List_Int32".to_string());
        let generic = Type::Generic("List".to_string(), vec![Type::Named("Int32".to_string())]);
        assert_eq!(
            WasmCodeGen::source_type_suffix(&named),
            WasmCodeGen::source_type_suffix(&generic)
        );
        assert_ne!(
            WasmCodeGen::source_type_identity(&named),
            WasmCodeGen::source_type_identity(&generic)
        );

        let generic_boundaries_left = Type::Generic(
            "Pair".to_string(),
            vec![Type::Named("A_B".to_string()), Type::Named("C".to_string())],
        );
        let generic_boundaries_right = Type::Generic(
            "Pair".to_string(),
            vec![Type::Named("A".to_string()), Type::Named("B_C".to_string())],
        );
        assert_ne!(
            WasmCodeGen::source_type_identity(&generic_boundaries_left),
            WasmCodeGen::source_type_identity(&generic_boundaries_right)
        );

        let function_boundaries_left = Type::Function(
            vec![Type::Named("A_to_B".to_string())],
            Box::new(Type::Named("C".to_string())),
        );
        let function_boundaries_right = Type::Function(
            vec![Type::Named("A".to_string())],
            Box::new(Type::Named("B_to_C".to_string())),
        );
        assert_eq!(
            WasmCodeGen::source_type_suffix(&function_boundaries_left),
            WasmCodeGen::source_type_suffix(&function_boundaries_right)
        );
        assert_ne!(
            WasmCodeGen::source_type_identity(&function_boundaries_left),
            WasmCodeGen::source_type_identity(&function_boundaries_right)
        );

        let temporal_boundaries_left = Type::Temporal(
            "Lease".to_string(),
            vec!["a_b".to_string(), "c".to_string()],
        );
        let temporal_boundaries_right = Type::Temporal(
            "Lease".to_string(),
            vec!["a".to_string(), "b_c".to_string()],
        );
        assert_ne!(
            WasmCodeGen::source_type_identity(&temporal_boundaries_left),
            WasmCodeGen::source_type_identity(&temporal_boundaries_right)
        );

        let type_params = vec!["T".to_string()];
        let mut module_substitution = HashMap::new();
        module_substitution.insert(
            "T".to_string(),
            Type::Named("__rl$mod_1_a_5_Thing".to_string()),
        );
        let mut root_substitution = HashMap::new();
        root_substitution.insert(
            "T".to_string(),
            Type::Named("__rl_mod_1_a_5_Thing".to_string()),
        );
        let module_specialization =
            WasmCodeGen::generic_specialization_name("render", &type_params, &module_substitution);
        let root_specialization =
            WasmCodeGen::generic_specialization_name("render", &type_params, &root_substitution);
        assert_ne!(module_specialization, root_specialization);
        assert!(module_specialization.contains("$sid$"));
        assert!(root_specialization.contains("$sid$"));

        let module_function = WasmCodeGen::generic_specialization_name(
            "__rl$mod_1_a_6_render",
            &type_params,
            &root_substitution,
        );
        let root_function = WasmCodeGen::generic_specialization_name(
            "__rl_mod_1_a_6_render",
            &type_params,
            &root_substitution,
        );
        assert_ne!(module_function, root_function);
    }
}

#[cfg(test)]
mod checked_expr_type_lookup_tests {
    use super::{CheckedExprTypeMiss, WasmCodeGen};
    use crate::ast::{collect_node_ids, BlockExpr, Expr, ExprKind, NodeId, Stmt, TopDecl, Type};
    use crate::ir::builder::build_checked_ir;
    use crate::{parse_program, TypeChecker};
    use std::collections::HashMap;

    // `identity` shadows a runtime builtin, so `generate_checked` renames it
    // through `rename_program_names` before generating bodies.
    const SOURCE: &str = r#"
fun identity: (x: Int32) -> Int32 = {
    x + 100
}

fun wrap: <T>(value: T) -> T = {
    value
}

fun answer: () -> Int32 = {
    41
}

export fun main: () -> Int32 = {
    (1) identity
}
"#;

    fn tail(block: &BlockExpr) -> &Expr {
        match (&block.expr, block.statements.last()) {
            (Some(expr), _) => expr,
            (None, Some(Stmt::Expr(expr))) => expr,
            _ => panic!("block has no tail expression"),
        }
    }

    fn function_tail<'a>(program: &'a crate::ast::Program, name: &str) -> &'a Expr {
        program
            .declarations
            .iter()
            .find_map(|decl| match WasmCodeGen::decl_codegen_item(decl) {
                TopDecl::Function(function) if function.name == name => Some(tail(&function.body)),
                _ => None,
            })
            .expect("function should exist")
    }

    #[test]
    fn lookup_answers_only_for_monomorphic_facts_with_a_table() {
        let (remaining, program) = parse_program(SOURCE).expect("source should parse");
        assert!(remaining.trim().is_empty());
        let mut checker = TypeChecker::new();
        checker.check_program(&program).expect("type check");
        let checked = build_checked_ir(&program, &checker).expect("checked IR");

        let literal = function_tail(&program, "answer");
        let generic = function_tail(&program, "wrap");
        assert!(matches!(literal.kind, ExprKind::IntLit(41)));

        // Legacy path: no table, no answer.
        let legacy = WasmCodeGen::new();
        assert_eq!(
            legacy.checked_expr_source_type_lookup(literal),
            Err(CheckedExprTypeMiss::NoTable)
        );
        assert_eq!(legacy.checked_expr_source_type(literal), None);

        let mut codegen = WasmCodeGen::new();
        codegen.checked_expr_types = Some(checked.checked_expr_types_handle());
        assert_eq!(
            codegen.checked_expr_source_type(literal),
            Some(Type::Named("Int32".to_string()))
        );
        assert_eq!(
            codegen.checked_expr_source_type_lookup(generic),
            Err(CheckedExprTypeMiss::NotMonomorphic)
        );
        assert_eq!(
            codegen.checked_expr_source_type_lookup(&Expr::new(ExprKind::IntLit(1))),
            Err(CheckedExprTypeMiss::DummyId)
        );
    }

    #[test]
    fn generate_checked_scopes_the_table_to_one_generation() {
        let (remaining, program) = parse_program(SOURCE).expect("source should parse");
        assert!(remaining.trim().is_empty());
        let mut checker = TypeChecker::new();
        checker.check_program(&program).expect("type check");
        let checked = build_checked_ir(&program, &checker).expect("checked IR");

        let mut codegen = WasmCodeGen::new();
        let wat = codegen
            .generate_checked(&program, &checked)
            .expect("checked generation");
        assert!(
            codegen.checked_expr_types.is_none(),
            "the table must not outlive generate_checked"
        );
        let legacy = WasmCodeGen::new().generate(&program).expect("legacy");
        // Both paths agree on every type in this program, so the output is
        // the same. Programs where they differ are pinned by
        // tests/checked_expr_types_runtime.rs.
        assert_eq!(wat, legacy);
    }

    const GENERIC_SOURCE: &str = r#"
fun first: <T>(value: T) -> T = {
    value
}

fun second: <T>(value: T) -> T = {
    value
}

export fun main: () -> Int32 = {
    1
}
"#;

    fn scope_for(program: &crate::ast::Program, name: &str, ty: &str) -> super::GenericBodyScope {
        let function = program
            .declarations
            .iter()
            .find_map(|decl| match WasmCodeGen::decl_codegen_item(decl) {
                TopDecl::Function(function) if function.name == name => Some(function),
                _ => None,
            })
            .expect("function should exist");
        super::GenericBodyScope {
            node_range: crate::ast::block_node_id_range(&function.body).expect("ids"),
            type_params: vec!["T".to_string()],
            substitution: HashMap::from([("T".to_string(), Type::Named(ty.to_string()))]),
        }
    }

    #[test]
    fn specializing_a_body_substitutes_every_written_type_and_keeps_node_ids() {
        // `as T` cannot type-check (casts are numeric), so this body is only
        // parsed: it exercises each syntactic position that can name a type.
        let source = r#"
fun body: <T>(value: T) -> T = {
    val kept: List<T> = [value]
    val inside = then_marker then {
        val nested: Option<T> = ()
    } else { () }
    val convert = |x: T| x as T
    val matched = value match {
        _ => {
            val deep: Result<T, String> = ()
        }
    }
    value
}
"#;
        let (remaining, program) = parse_program(source).expect("source should parse");
        assert!(remaining.trim().is_empty(), "unparsed: {remaining:?}");
        let function = program
            .declarations
            .iter()
            .find_map(|decl| match decl {
                TopDecl::Function(function) => Some(function),
                _ => None,
            })
            .expect("function");
        let substitution = HashMap::from([("T".to_string(), Type::Named("Int64".to_string()))]);
        let specialized = WasmCodeGen::specialize_body_types(
            &function.body,
            "body",
            &["T".to_string()],
            &substitution,
        )
        .expect("substitution succeeds");

        let mut renamed = program.clone();
        for decl in &mut renamed.declarations {
            if let TopDecl::Function(function) = decl {
                function.body = specialized.clone();
            }
        }
        assert_eq!(collect_node_ids(&renamed), collect_node_ids(&program));
        let rendered = format!("{specialized:?}");
        assert!(!rendered.contains("Named(\"T\")"), "T survived: {rendered}");
        for expected in ["Int64", "List", "Option", "Result"] {
            assert!(rendered.contains(expected), "missing {expected}");
        }
        // The rewrite touches only types: the annotations that did not
        // mention T stay as written.
        assert!(rendered.contains("\"String\""));

        // An unresolvable parameter is an error naming the function and type.
        let error = WasmCodeGen::specialize_body_types(
            &function.body,
            "body",
            &["T".to_string()],
            &HashMap::new(),
        )
        .expect_err("a missing substitution must fail");
        let message = error.to_string();
        assert!(
            message.contains("body") && message.contains('T'),
            "{message}"
        );
    }

    #[test]
    fn generic_scope_lookup_uses_the_innermost_scope_that_contains_the_node() {
        let (remaining, program) = parse_program(GENERIC_SOURCE).expect("source should parse");
        assert!(remaining.trim().is_empty());
        let mut checker = TypeChecker::new();
        checker.check_program(&program).expect("type check");
        let checked = build_checked_ir(&program, &checker).expect("checked IR");
        let first = function_tail(&program, "first");
        let second = function_tail(&program, "second");

        let mut codegen = WasmCodeGen::new();
        codegen.checked_expr_types = Some(checked.checked_expr_types_handle());
        let named = |name: &str| Some(Type::Named(name.to_string()));

        // Generic fact, no scope: a miss.
        assert_eq!(
            codegen.checked_expr_source_type_lookup(first),
            Err(CheckedExprTypeMiss::NotMonomorphic)
        );

        // The same type parameter name bound differently in two functions:
        // each substitution applies only to its own function's nodes, even
        // when the other scope is innermost.
        codegen
            .generic_body_scopes
            .push(scope_for(&program, "first", "Int64"));
        codegen
            .generic_body_scopes
            .push(scope_for(&program, "second", "String"));
        assert_eq!(codegen.checked_expr_source_type(first), named("Int64"));
        assert_eq!(codegen.checked_expr_source_type(second), named("String"));
        codegen.generic_body_scopes.clear();

        // A nested specialization of the same function: innermost wins.
        codegen
            .generic_body_scopes
            .push(scope_for(&program, "first", "Int64"));
        codegen
            .generic_body_scopes
            .push(scope_for(&program, "first", "String"));
        assert_eq!(codegen.checked_expr_source_type(first), named("String"));
        codegen.generic_body_scopes.pop();
        assert_eq!(codegen.checked_expr_source_type(first), named("Int64"));
        // A scope of another function never answers for this node.
        assert_eq!(codegen.checked_expr_source_type(second), None);

        // An incomplete substitution is a miss, never a guess.
        let mut incomplete = scope_for(&program, "first", "Int64");
        incomplete.substitution.clear();
        codegen.generic_body_scopes.clear();
        codegen.generic_body_scopes.push(incomplete);
        assert_eq!(
            codegen.checked_expr_source_type_lookup(first),
            Err(CheckedExprTypeMiss::SubstitutionFailed)
        );
    }

    #[test]
    fn builtin_shadow_rename_preserves_node_ids() {
        let (remaining, program) = parse_program(SOURCE).expect("source should parse");
        assert!(remaining.trim().is_empty());
        let mut checker = TypeChecker::new();
        checker.check_program(&program).expect("type check");
        let checked = build_checked_ir(&program, &checker).expect("checked IR");

        let rename_map = HashMap::from([("identity".to_string(), "identity_user".to_string())]);
        let renamed =
            crate::module::rename_program_names(&program, &rename_map).expect("rename succeeds");

        assert_eq!(
            collect_node_ids(&renamed),
            collect_node_ids(&program),
            "renaming must keep the dense pre-order numbering the checker saw"
        );
        assert!(!collect_node_ids(&renamed).contains(&NodeId::DUMMY));

        let mut codegen = WasmCodeGen::new();
        codegen.checked_expr_types = Some(checked.checked_expr_types_handle());
        // The call to the renamed function is the tail of `main`; the fact is
        // looked up by the id it had before the rename.
        let before = function_tail(&program, "main");
        let after = function_tail(&renamed, "main");
        assert_eq!(before.id, after.id);
        assert_eq!(
            codegen.checked_expr_source_type(after),
            codegen.checked_expr_source_type(before)
        );
        assert_eq!(
            codegen.checked_expr_source_type(after),
            Some(Type::Named("Int32".to_string()))
        );
    }
}
