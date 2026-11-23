//! # Abstract Syntax Tree (AST)
//!
//! This module defines the AST nodes for Restrict Language programs.
//! The AST represents the syntactic structure of parsed source code
//! and serves as the input for type checking and code generation.
//!
//! ## Design Principles
//!
//! - **Affine-aware**: The AST is designed with affine types in mind
//! - **OSV-friendly**: Structures support the Object-Subject-Verb syntax
//! - **Generic-ready**: Support for type parameters and constraints
//! - **Pattern-rich**: Comprehensive pattern matching support

use std::fmt;

/// The root node of a Restrict Language program.
///
/// A program consists of import declarations followed by top-level declarations.
///
/// # Example
///
/// ```restrict
/// import release.{println}
///
/// fun main: () -> () = {
///     "Hello, World!" |> println
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct Program {
    /// Import declarations at the beginning of the file
    pub imports: Vec<ImportDecl>,
    /// Top-level declarations (functions, types, etc.)
    pub declarations: Vec<TopDecl>,
}

/// An import declaration bringing external items into scope.
///
/// # Examples
///
/// ```restrict
/// import release.{public_score}
/// import release.*
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct ImportDecl {
    /// The module path as a sequence of identifiers
    pub module_path: Vec<String>,
    /// What to import from the module
    pub items: ImportItems,
}

/// Specifies which items to import from a module.
#[derive(Debug, Clone, PartialEq)]
pub enum ImportItems {
    /// Import all public items (`import module.*`)
    All,
    /// Import specific named items (`import module.{foo, bar}`)
    Named(Vec<String>),
}

/// Top-level declarations that can appear in a program.
///
/// These form the main structure of a Restrict Language module.
#[derive(Debug, Clone, PartialEq)]
pub enum TopDecl {
    /// Record type declaration (struct-like)
    Record(RecordDecl),
    /// Closed enum declaration (sum type)
    Enum(EnumDecl),
    /// Form declaration (a compile-time behavioral contract)
    Form(FormDecl),
    /// Adoption of a form by a concrete nominal type
    Takes(TakesDecl),
    /// Implementation block for a type
    Impl(ImplBlock),
    /// Context declaration (type class)
    Context(ContextDecl),
    /// Function declaration
    Function(FunDecl),
    /// Global binding declaration
    Binding(BindDecl),
    /// Export declaration (makes item public)
    Export(ExportDecl),
}

/// Closed enum declaration.
///
/// Enum variants are scoped by the enum name and carry either no payload or
/// one payload value. Generic enum parameters are intentionally not part of
/// the initial source syntax.
#[derive(Debug, Clone, PartialEq)]
pub struct EnumDecl {
    /// Name of the enum type
    pub name: String,
    /// Variants in declaration order
    pub variants: Vec<EnumVariantDecl>,
}

/// A single enum variant declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct EnumVariantDecl {
    /// Variant name, scoped within its containing enum
    pub name: String,
    /// Optional single payload type
    pub payload: Option<Type>,
}

/// A non-generic compile-time behavioral contract.
///
/// Forms only declare required, fully typed method signatures. They do not
/// carry default bodies or source-level associated types in the initial slice.
#[derive(Debug, Clone, PartialEq)]
pub struct FormDecl {
    /// Name used by `takes` declarations and `of` constraints
    pub name: String,
    /// Required methods in declaration order
    pub methods: Vec<FormMethodDecl>,
}

/// A required method signature declared by a form.
#[derive(Debug, Clone, PartialEq)]
pub struct FormMethodDecl {
    /// Method selector
    pub name: String,
    /// Fully typed parameters; the first parameter is conventionally `self`
    pub params: Vec<Param>,
    /// Required result type
    pub return_type: Type,
}

/// Adoption of a form by a concrete record or enum.
///
/// The type checker validates that `target` names an eligible nominal type and
/// that `functions` exactly implement the required form method signatures.
#[derive(Debug, Clone, PartialEq)]
pub struct TakesDecl {
    /// Concrete nominal type adopting the form
    pub target: String,
    /// Form being adopted
    pub form_name: String,
    /// Required method implementations
    pub functions: Vec<FunDecl>,
}

/// Export declaration that makes an item publicly available.
///
/// # Example
///
/// ```restrict
/// pub fun public_function: () -> Int32 = { 1 }
/// pub record PublicType { value: Int32 }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct ExportDecl {
    /// The declaration being exported
    pub item: Box<TopDecl>,
}

/// Record type declaration (similar to struct in other languages).
///
/// Records in Restrict Language support prototype-based inheritance
/// through `clone` and `freeze` operations.
///
/// # Example
///
/// ```restrict
/// record Point {
///     x: Float64,
///     y: Float64
/// }
///
/// record Config {
///     host: String,
///     port: Int32
/// }
///
/// // Record with temporal parameters
/// record File<~f> {
///     handle: FileHandle
/// }
///
/// // Record with temporal constraints
/// record Transaction<~tx, ~db> where ~tx within ~db {
///     db: Database<~db>
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct RecordDecl {
    /// Name of the record type
    pub name: String,
    /// Type parameters (including temporal parameters)
    pub type_params: Vec<TypeParam>,
    /// Temporal constraints (e.g., ~tx within ~db)
    pub temporal_constraints: Vec<TemporalConstraint>,
    /// Fields in the record
    pub fields: Vec<FieldDecl>,
    /// Whether this record is frozen (immutable prototype)
    pub frozen: bool,
    /// Whether this record is sealed (no further fields can be added)
    pub sealed: bool,
    /// Hash of parent prototype if this was created via clone
    pub parent_hash: Option<String>,
}

/// Field declaration within a record.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldDecl {
    /// Field name
    pub name: String,
    /// Field type
    pub ty: Type,
}

/// Implementation block that adds methods to a type.
///
/// # Example
///
/// ```restrict
/// impl Point {
///     fun distance: (self: Point, other: Point) -> Float64 = {
///         val dx = self.x - other.x
///         val dy = self.y - other.y
///         (dx * dx + dy * dy) |> sqrt
///     }
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct ImplBlock {
    /// The type being implemented for
    pub target: String,
    /// Methods in the implementation
    pub functions: Vec<FunDecl>,
}

/// Context declaration (similar to type classes or traits).
///
/// Contexts define interfaces that types can implement.
///
/// # Example
///
/// ```restrict
/// context Printable {
///     to_string: String
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct ContextDecl {
    /// Name of the context
    pub name: String,
    /// Required fields/methods
    pub fields: Vec<FieldDecl>,
}

/// Function declaration with support for generics and type bounds.
///
/// # Example
///
/// ```restrict
/// fun greet: (name: String) -> String = {
///     "Hello, " + name + "!"
/// }
///
/// // Generic function
/// fun identity: <T>(value: T) -> T = {
///     value
/// }
///
/// // With type bounds
/// fun display: <T: ToString>(value: T) -> String = {
///     value |> toString
/// }
///
/// // With temporal parameters
/// fun read_file: <~io>(file: File<~io>) -> String = {
///     file |> read
/// }
///
/// // With temporal constraints
/// fun begin_tx: <~db, ~tx>(db: Database<~db>) -> Transaction<~tx, ~db> where ~tx within ~db = {
///     db |> begin
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct FunDecl {
    /// Function name
    pub name: String,
    /// Whether this is an async function
    pub is_async: bool,
    /// Generic type parameters with bounds: `<T: Display, U: Clone>`
    pub type_params: Vec<TypeParam>,
    /// Temporal constraints (e.g., ~tx within ~db)
    pub temporal_constraints: Vec<TemporalConstraint>,
    /// Function parameters
    pub params: Vec<Param>,
    /// Optional explicit return type annotation
    pub return_type: Option<Type>,
    /// Function body
    pub body: BlockExpr,
}

/// Generic type parameter with optional bounds.
///
/// Supports both trait bounds and derivation bounds.
///
/// # Examples
///
/// ```restrict
/// <T>              // Simple type parameter
/// <T: Clone>       // With trait bound
/// <T: Clone + Display>  // Multiple bounds
/// <T from Animal>  // Derivation bound
/// <T of Showable>  // Compile-time form constraint
/// <~t>             // Temporal type parameter
/// <~tx, ~db> where ~tx within ~db  // Temporal with constraints
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct TypeParam {
    /// Parameter name (e.g., "T")
    pub name: String,
    /// Type constraints (e.g., `T: Display + Clone`)
    pub bounds: Vec<TypeBound>,
    /// Derivation bound (e.g., `T from ParentType`)
    pub derivation_bound: Option<String>,
    /// Form constraints (e.g., `T of Showable + Comparable`)
    pub of_forms: Vec<String>,
    /// Whether this is a temporal type parameter (starts with ~)
    pub is_temporal: bool,
}

/// Type bound constraint for generic parameters.
///
/// # Example
///
/// ```restrict
/// fun process: <T: Display + Clone>(value: T) -> T = { value }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct TypeBound {
    /// Trait name (e.g., "Display", "Clone", "Debug")
    pub trait_name: String,
}

/// Function parameter with optional context binding.
///
/// # Examples
///
/// ```restrict
/// fun add: (x: Int32, y: Int32) -> Int32 = { x + y }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    /// Parameter name
    pub name: String,
    /// Parameter type
    pub ty: Type,
    /// Context bound for `@Context` parameters
    pub context_bound: Option<String>,
}

/// Binding declaration (val statement).
///
/// # Examples
///
/// ```restrict
/// val x = 42              // Immutable binding
/// val pi: Float64 = 3.14  // Explicit type annotation
/// mut val count = 0       // Mutable binding
/// val Point { x, y } = point
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct BindDecl {
    /// Whether the binding is mutable
    pub mutable: bool,
    /// Binding pattern (can be simple name or complex pattern)
    pub pattern: Pattern,
    /// Optional explicit type annotation for the binding
    pub type_annotation: Option<Type>,
    /// Initial value
    pub value: Box<Expr>,
}

/// Callee name of the call a `container[index]` expression expands to.
///
/// `$` is not an identifier character, so no source program can write this
/// name. The parser expands `c[k]` to `Call(Ident(INDEX_GET_CALLEE), [c, k])`,
/// and the type checker and code generator replace the callee with the get
/// function of the container type (see [`IndexContainer`]) before treating the
/// node as an ordinary call.
pub const INDEX_GET_CALLEE: &str = "index$get";

/// Prefix of a name that refers to a compiler-registered builtin even though
/// the program defines a top-level function with the same name.
///
/// A top-level function shadows the builtin of the same name, so after module
/// resolution flattens every module into one program, plain `fold` names the
/// program's own function. Code of another module that was written against
/// the builtin must still reach the builtin; module resolution rewrites those
/// references to `builtin$fold`. `$` is not an identifier character, so no
/// source program can write such a name.
const BUILTIN_REFERENCE_PREFIX: &str = "builtin$";

/// Builtins that a top-level function of the same name shadows all the way
/// through code generation.
pub const SHADOWABLE_BUILTIN_FUNCTIONS: [&str; 5] =
    ["identity", "map", "filter", "fold", "first_some"];

/// The reference that always names the builtin `name`, even when the program
/// defines a function called `name`.
pub fn builtin_reference_name(name: &str) -> String {
    format!("{BUILTIN_REFERENCE_PREFIX}{name}")
}

/// The builtin that `name` refers to, when `name` was made by
/// [`builtin_reference_name`].
pub fn builtin_reference_target(name: &str) -> Option<&str> {
    name.strip_prefix(BUILTIN_REFERENCE_PREFIX)
}

/// Marker that follows [`INDEX_GET_CALLEE`] for the `StringMap` get function.
const INDEX_SMAP_MARKER: &str = "$smap=";
/// Marker that follows [`INDEX_GET_CALLEE`] for the `IntMap` get function.
const INDEX_IMAP_MARKER: &str = "$imap=";
/// Marker that follows [`INDEX_GET_CALLEE`] for the `List` get function.
const INDEX_LIST_MARKER: &str = "$list=";
/// Marker that follows [`INDEX_GET_CALLEE`] for the `Array` get function.
const INDEX_ARRAY_MARKER: &str = "$array=";

/// Get functions, as they are named where an index access sits.
///
/// Module resolution renames imported declarations. An index access spells no
/// function, so the module renamer records here which functions `smap_get` and
/// `imap_get` denote in the module that contains the access; `None` means the
/// module has no such function in scope.
///
/// `list_get` and `array_get` are builtins. They are recorded only when the
/// module's reference to them is not the plain name, which happens when the
/// program defines a function of the same name (see
/// [`builtin_reference_name`]); `None` means the plain name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexMapGetters {
    pub smap_get: Option<String>,
    pub imap_get: Option<String>,
    pub list_get: Option<String>,
    pub array_get: Option<String>,
}

/// Whether `name` is the reserved callee of an index access, with or without
/// the map get functions recorded by module resolution.
pub fn is_index_callee(name: &str) -> bool {
    name == INDEX_GET_CALLEE
        || name
            .strip_prefix(INDEX_GET_CALLEE)
            .is_some_and(|rest| rest.starts_with(INDEX_SMAP_MARKER))
}

/// The reserved callee that records the map get functions of a module.
pub fn index_callee_with_map_getters(getters: &IndexMapGetters) -> String {
    format!(
        "{INDEX_GET_CALLEE}{INDEX_SMAP_MARKER}{}{INDEX_IMAP_MARKER}{}{INDEX_LIST_MARKER}{}{INDEX_ARRAY_MARKER}{}",
        getters.smap_get.as_deref().unwrap_or(""),
        getters.imap_get.as_deref().unwrap_or(""),
        getters.list_get.as_deref().unwrap_or(""),
        getters.array_get.as_deref().unwrap_or("")
    )
}

/// Map get functions recorded in an index callee, or `None` for the plain
/// callee written by the parser (where the plain names `smap_get` and
/// `imap_get` apply).
pub fn index_callee_map_getters(name: &str) -> Option<IndexMapGetters> {
    let rest = name
        .strip_prefix(INDEX_GET_CALLEE)?
        .strip_prefix(INDEX_SMAP_MARKER)?;
    let (smap, rest) = rest.split_once(INDEX_IMAP_MARKER)?;
    let (imap, rest) = rest.split_once(INDEX_LIST_MARKER)?;
    let (list, array) = rest.split_once(INDEX_ARRAY_MARKER)?;
    let non_empty = |text: &str| (!text.is_empty()).then(|| text.to_string());
    Some(IndexMapGetters {
        smap_get: non_empty(smap),
        imap_get: non_empty(imap),
        list_get: non_empty(list),
        array_get: non_empty(array),
    })
}

/// Container types that support `container[index]`.
///
/// This is the single resolution table shared by the type checker and the
/// code generator: the same container always selects the same get function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexContainer {
    List,
    Array,
    StringMap,
    IntMap,
}

impl IndexContainer {
    /// Types written in diagnostics that list what can be indexed.
    pub const SUPPORTED: &'static str = "`List<T>`, `Array<T, N>`, `StringMap<V>`, `IntMap<V>`";

    /// Select the container from the head name of its type.
    ///
    /// The maps are `std.map` records, recognized by their name: `StringMap`
    /// and `IntMap` as written, or as module resolution renames the records of
    /// `std.map` when the importing module does not use their plain names.
    pub fn from_type_name(name: &str) -> Option<Self> {
        match name {
            "List" => Some(Self::List),
            "Array" => Some(Self::Array),
            "StringMap" => Some(Self::StringMap),
            "IntMap" => Some(Self::IntMap),
            _ if name
                == crate::module::mangle_module_name(
                    &["std".into(), "map".into()],
                    "StringMap",
                ) =>
            {
                Some(Self::StringMap)
            }
            _ if name
                == crate::module::mangle_module_name(&["std".into(), "map".into()], "IntMap") =>
            {
                Some(Self::IntMap)
            }
            _ => None,
        }
    }

    /// The get function for this container where `getters` describe the module
    /// of the access (`None`: the plain names apply). `None` is returned when
    /// a map get function is not in scope.
    pub fn getter_in_scope(self, getters: Option<&IndexMapGetters>) -> Option<String> {
        match (self, getters) {
            (Self::StringMap, Some(getters)) => getters.smap_get.clone(),
            (Self::IntMap, Some(getters)) => getters.imap_get.clone(),
            (Self::List, Some(getters)) => Some(
                getters
                    .list_get
                    .clone()
                    .unwrap_or_else(|| self.getter().to_string()),
            ),
            (Self::Array, Some(getters)) => Some(
                getters
                    .array_get
                    .clone()
                    .unwrap_or_else(|| self.getter().to_string()),
            ),
            _ => Some(self.getter().to_string()),
        }
    }

    /// The get function that `container[index]` expands to.
    pub fn getter(self) -> &'static str {
        match self {
            Self::List => "list_get",
            Self::Array => "array_get",
            Self::StringMap => "smap_get",
            Self::IntMap => "imap_get",
        }
    }

    /// Name of the type the index must have.
    pub fn index_type_name(self) -> &'static str {
        match self {
            Self::StringMap => "String",
            Self::List | Self::Array | Self::IntMap => "Int32",
        }
    }

    /// Whether the get function lives in `std.map` and must be imported.
    pub fn getter_is_in_std_map(self) -> bool {
        matches!(self, Self::StringMap | Self::IntMap)
    }
}

/// Stable identity of an expression node within one `Program`.
///
/// Ids are assigned as a dense pre-order numbering over the program
/// structure, so they do not depend on allocation addresses. Cloning an
/// expression keeps its id: facts recorded for a node therefore stay
/// valid for clones of the same numbered program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u32);

impl NodeId {
    /// Placeholder for nodes that have not been numbered yet: parser
    /// output before numbering and nodes synthesized during desugaring.
    pub const DUMMY: NodeId = NodeId(u32::MAX);
}

/// Expression node: a stable id plus the expression variant.
///
/// Node ids are identity metadata, not structure. `PartialEq` therefore
/// compares only `kind`, so structural AST comparisons (e.g. parser
/// tests) are independent of numbering state.
#[derive(Clone)]
pub struct Expr {
    /// Stable node id (`NodeId::DUMMY` until numbering)
    pub id: NodeId,
    /// The expression variant
    pub kind: ExprKind,
    /// Source range of the expression in the root source, when the parser
    /// recorded one. Diagnostics only: it is neither compared nor printed.
    pub span: Option<Span>,
}

impl std::fmt::Debug for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Expr")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .finish()
    }
}

/// Source range of an expression, stored as distances from the *end* of the
/// source.
///
/// The parser only holds the unconsumed rest of its input, so it cannot know
/// absolute offsets. It records how many bytes were left when the expression
/// began (`start_rest`, after leading whitespace and comments) and when it
/// ended (`end_rest`, right after its last token). A diagnostic that has the
/// full source turns them into byte offsets with [`Span::offsets`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start_rest: usize,
    pub end_rest: usize,
}

impl Span {
    /// Byte offsets `(start, end)` of the range in `source`, or `None` when the
    /// span does not fit the source (it belongs to a different source text).
    pub fn offsets(&self, source: &str) -> Option<(usize, usize)> {
        if self.start_rest > source.len() || self.end_rest > self.start_rest {
            return None;
        }
        let start = source.len() - self.start_rest;
        let end = source.len() - self.end_rest;
        (source.is_char_boundary(start) && source.is_char_boundary(end)).then_some((start, end))
    }
}

impl Expr {
    /// Construct an unnumbered expression node without a source range.
    pub fn new(kind: ExprKind) -> Self {
        Expr {
            id: NodeId::DUMMY,
            kind,
            span: None,
        }
    }

    /// Give this expression `span` unless it already has one.
    pub fn with_span_if_missing(mut self, span: Span) -> Self {
        if self.span.is_none() {
            self.span = Some(span);
        }
        self
    }
}

impl PartialEq for Expr {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
    }
}

/// Expression variants in the AST.
///
/// Expressions are the core computational elements of Restrict Language.
/// They follow the affine type system where each value can be used at most once.
#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    // Literals
    /// Integer literal (e.g., `42`, `0xFF`, `0b1010`)
    IntLit(i64),
    /// Floating-point literal (e.g., `3.14`, `2.5e-10`)
    FloatLit(f64),
    /// String literal (e.g., `"hello"`, `r"raw string"`)
    StringLit(String),
    /// Character literal (e.g., `'a'`, `'\n'`)
    CharLit(char),
    /// Boolean literal (`true` or `false`)
    BoolLit(bool),
    /// Unit value `()`
    Unit,

    // Identifiers
    /// Variable or function reference
    Ident(String),
    /// Qualified enum variant reference (e.g., `ResultState::Ready`)
    VariantRef(VariantPath),

    // Record operations
    /// Record literal construction
    RecordLit(RecordLit),
    /// Clone expression (`clone expr`)
    Clone(CloneExpr),
    /// Freeze expression (`freeze expr`)
    Freeze(Box<Expr>),
    /// Prototype cloning with modifications
    PrototypeClone(PrototypeCloneExpr),

    // Control flow
    /// If-then-else expression
    Then(ThenExpr),
    /// While loop
    While(WhileExpr),
    /// Break out of enclosing while loop
    Break,
    /// Continue to next iteration of enclosing while loop
    Continue,
    /// Return early from enclosing function
    Return(Option<Box<Expr>>),
    /// Leave one labelled block with a value (`return@label value`)
    LabelledReturn(LabelledReturnExpr),
    /// Pattern matching
    Match(MatchExpr),

    // Function call
    /// Function application
    Call(CallExpr),

    // Binary operations
    /// Binary operators (+, -, *, /, etc.)
    Binary(BinaryExpr),
    /// Unary operators (`-`, `!`)
    Unary(UnaryExpr),
    /// Explicit cast (`expr as Type`)
    Cast(CastExpr),

    // Pipe operations
    /// Pipe operator (`|>`)
    Pipe(PipeExpr),

    // Context operations
    /// With expression for resource management
    With(WithExpr),

    // Lifetime scope
    /// With lifetime expression for temporal scope management
    WithLifetime(WithLifetimeExpr),

    // Block
    /// Block expression containing multiple statements
    Block(BlockExpr),

    // Field access
    /// Field access (e.g., `point.x`)
    FieldAccess(Box<Expr>, String),

    // List literal
    /// List literal (e.g., `[1, 2, 3]`)
    ListLit(Vec<Box<Expr>>),

    /// Range literal (e.g., `[1..10]`)
    RangeLit(RangeLit),

    // Array literal
    /// Array literal with fixed size
    ArrayLit(Vec<Box<Expr>>),

    // Lambda expression
    /// Anonymous function (e.g., `|x| x + 1`)
    Lambda(LambdaExpr),

    // Async operations
    /// Await expression (e.g., `future await`)
    Await(Box<Expr>),
    /// Spawn expression for planned async support
    Spawn(Box<Expr>),
}

/// A qualified reference to an enum variant.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VariantPath {
    /// Enum type name
    pub enum_name: String,
    /// Variant name scoped within the enum
    pub variant_name: String,
}

/// Compiler-provided variants that use the same qualified constructor syntax
/// as user-defined enums.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinVariant {
    OptionSome,
    OptionNone,
    ResultOk,
    ResultErr,
}

impl VariantPath {
    /// Resolve a qualified path in the compiler-provided `Option` or `Result`
    /// namespaces. Unqualified pattern syntax is represented separately by
    /// [`Pattern`] and intentionally does not use this helper.
    pub fn builtin(&self) -> Option<BuiltinVariant> {
        match (self.enum_name.as_str(), self.variant_name.as_str()) {
            ("Option", "Some") => Some(BuiltinVariant::OptionSome),
            ("Option", "None") => Some(BuiltinVariant::OptionNone),
            ("Result", "Ok") => Some(BuiltinVariant::ResultOk),
            ("Result", "Err") => Some(BuiltinVariant::ResultErr),
            _ => None,
        }
    }
}

/// Record literal for creating record instances.
///
/// # Example
///
/// ```restrict
/// Point { x: 10.0, y: 20.0 }
/// User { name: "Alice", age: 30 }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct RecordLit {
    /// Record type name
    pub name: String,
    /// Field initializers
    pub fields: Vec<FieldInit>,
}

/// Field initialization in a record literal.
///
/// Can be either a regular field assignment (`field: value`) or a spread expression (`...expr`).
#[derive(Debug, Clone, PartialEq)]
pub enum FieldInit {
    /// Regular field assignment: `field: value`
    Field {
        /// Field name
        name: String,
        /// Field value expression
        value: Box<Expr>,
    },
    /// Spread expression: `...expr`
    Spread(Box<Expr>),
}

/// Range literal with integer endpoints.
#[derive(Debug, Clone, PartialEq)]
pub struct RangeLit {
    /// Start endpoint expression
    pub start: Box<Expr>,
    /// End endpoint expression
    pub end: Box<Expr>,
}

/// Clone expression with field updates.
///
/// # Example
///
/// ```restrict
/// val moved = point.clone { x: 30.0 }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct CloneExpr {
    /// Base expression to clone from
    pub base: Box<Expr>,
    /// Field updates to apply
    pub updates: RecordLit,
}

/// Prototype-based cloning with derivation.
///
/// Creates a new instance derived from a prototype.
///
/// # Example
///
/// ```restrict
/// val dog = animal_proto.clone { species: "dog", sound: "woof" }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct PrototypeCloneExpr {
    /// Name of the prototype to clone
    pub base: String,
    /// Differential updates to apply
    pub updates: RecordLit,
    /// Whether to freeze the result immediately
    pub freeze_immediately: bool,
    /// Whether to seal (prevent further derivation)
    pub sealed: bool,
}

/// Then/else expression.
///
/// # Example
///
/// ```restrict
/// x > 0 then {
///     "positive"
/// } else x < 0 then {
///     "negative"
/// } else {
///     "zero"
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct ThenExpr {
    /// Condition to test
    pub condition: Box<Expr>,
    /// Block to execute if condition is true
    pub then_block: BlockExpr,
    /// Optional else-if clauses
    pub else_ifs: Vec<(Box<Expr>, BlockExpr)>,
    /// Optional else block
    pub else_block: Option<BlockExpr>,
}

/// While loop expression.
///
/// # Example
///
/// ```restrict
/// count > 0 while {
///     count |> println
///     count = count - 1
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct WhileExpr {
    /// Loop condition
    pub condition: Box<Expr>,
    /// Loop body
    pub body: BlockExpr,
}

/// Pattern matching expression.
///
/// # Example
///
/// ```restrict
/// result match {
///     Ok(value) => { value |> process }
///     Err(error) => { error |> handle_error }
/// }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct MatchExpr {
    /// Expression to match against
    pub expr: Box<Expr>,
    /// Match arms with patterns and bodies
    pub arms: Vec<MatchArm>,
    /// Where the match came from, so diagnostics can use the source spelling
    pub origin: MatchOrigin,
}

/// Source spelling a `match` expression was written (or expanded) from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOrigin {
    /// Written as `value match { ... }`.
    Source,
    /// Expanded by the parser from `value ?? fallback`.
    Fallback,
}

/// A single arm in a match expression.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchArm {
    /// Pattern to match
    pub pattern: Pattern,
    /// Expression to evaluate if pattern matches
    pub body: BlockExpr,
}

/// Pattern for pattern matching.
///
/// Supports literals, destructuring, and list patterns.
#[derive(Debug, Clone, PartialEq)]
pub enum Pattern {
    /// Wildcard pattern `_`
    Wildcard,
    /// Literal pattern
    Literal(Literal),
    /// Variable binding pattern
    Ident(String),
    /// Record destructuring pattern
    Record(String, Vec<(String, Pattern)>),
    /// Record destructuring with spread `{ field1, field2, ...rest }`
    RecordDestruct {
        /// Record type name
        type_name: String,
        /// Fields to extract
        fields: Vec<(String, Pattern)>,
        /// Optional residual binding (the ...rest part)
        rest: Option<String>,
    },
    /// Some variant pattern
    Some(Box<Pattern>),
    /// None variant pattern
    None,
    /// Ok variant pattern
    Ok(Box<Pattern>),
    /// Err variant pattern
    Err(Box<Pattern>),
    /// Qualified user-defined enum variant pattern
    EnumVariant {
        /// Enum type name
        enum_name: String,
        /// Variant name scoped within the enum
        variant_name: String,
        /// Optional payload pattern
        payload: Option<Box<Pattern>>,
    },
    /// Empty list pattern `[]`
    EmptyList,
    /// List cons pattern `[head | tail]`
    ListCons(Box<Pattern>, Box<Pattern>),
    /// Exact list pattern `[a, b, c]`
    ListExact(Vec<Box<Pattern>>),
}

/// Literal values that can appear in patterns and expressions.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    /// Integer literal
    Int(i64),
    /// Floating-point literal
    Float(f64),
    /// String literal
    String(String),
    /// Character literal
    Char(char),
    /// Boolean literal
    Bool(bool),
    /// Unit literal `()`
    Unit,
}

/// Function call expression.
///
/// # Example
///
/// ```restrict
/// (1, 2) add
/// (list, |x| x * 2) map
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct CallExpr {
    /// Function to call
    pub function: Box<Expr>,
    /// Arguments to pass
    pub args: Vec<Box<Expr>>,
}

/// Binary operation expression.
///
/// # Example
///
/// ```restrict
/// x + y
/// a * b
/// name == "Alice"
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct BinaryExpr {
    /// Left operand
    pub left: Box<Expr>,
    /// Binary operator
    pub op: BinaryOp,
    /// Right operand
    pub right: Box<Expr>,
}

/// Unary operation expression.
#[derive(Debug, Clone, PartialEq)]
pub struct UnaryExpr {
    /// Unary operator
    pub op: UnaryOp,
    /// Operand
    pub expr: Box<Expr>,
}

/// Explicit cast expression.
#[derive(Debug, Clone, PartialEq)]
pub struct CastExpr {
    /// Expression being cast
    pub expr: Box<Expr>,
    /// Target type
    pub target: Type,
}

/// Unary operators.
#[derive(Debug, Clone, PartialEq)]
pub enum UnaryOp {
    /// Numeric negation `-`
    Neg,
    /// Logical negation `!`
    Not,
}

/// Binary operators.
#[derive(Debug, Clone, PartialEq)]
pub enum BinaryOp {
    /// Addition `+`
    Add,
    /// Subtraction `-`
    Sub,
    /// Multiplication `*`
    Mul,
    /// Division `/`
    Div,
    /// Modulo `%`
    Mod,
    /// Equality `==`
    Eq,
    /// Inequality `!=`
    Ne,
    /// Less than `<`
    Lt,
    /// Less than or equal `<=`
    Le,
    Gt,
    Ge,
    /// Logical and `&&`
    And,
    /// Logical or `||`
    Or,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PipeExpr {
    pub expr: Box<Expr>,
    pub op: PipeOp,
    pub target: PipeTarget,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PipeOp {
    Pipe, // |>
    Bar,  // |
}

#[derive(Debug, Clone, PartialEq)]
pub enum PipeTarget {
    Ident(String),   // For binding
    Expr(Box<Expr>), // For function application
}

#[derive(Debug, Clone, PartialEq)]
pub struct WithExpr {
    /// Context name (e.g., "Database" in "with Database { ... }")
    pub context_name: String,
    /// Field bindings for the context (e.g., "connection: conn")
    pub bindings: Vec<FieldInit>,
    /// Body of the with expression
    pub body: BlockExpr,
}

/// With lifetime expression for temporal scope management.
///
/// # Example
///
/// ```restrict
/// with lifetime<~f> {
///     val file = File { path: "data.txt" }
///     file |> read
/// }  // file automatically cleaned up
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct WithLifetimeExpr {
    /// Lifetime parameter (e.g., "f" for ~f)
    pub lifetime: String,
    /// Anonymous lifetime if no name provided
    pub anonymous: bool,
    /// Temporal constraints for this lifetime
    pub constraints: Vec<TemporalConstraint>,
    /// Body of the lifetime scope
    pub body: BlockExpr,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BlockExpr {
    pub statements: Vec<Stmt>,
    pub expr: Option<Box<Expr>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    Binding(BindDecl),
    Assignment(AssignStmt),
    Expr(Box<Expr>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssignStmt {
    pub name: String,
    pub value: Box<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LambdaExpr {
    pub params: Vec<LambdaParam>,
    pub body: Box<Expr>,
    /// True when the lambda came from an implicit scoped-clause focus block.
    ///
    /// The marker preserves the surface distinction between `map { it + 1 }`
    /// and an explicitly bound lambda such as `map { |value| value + 1 }`.
    /// Type checking uses it to reject ambiguous nested implicit focus scopes.
    pub implicit_focus: bool,
    /// True when the lambda was written in block form: `{ ... }` or
    /// `{ |a, b| ... }`.
    ///
    /// A block receives its parameters, so the type checker lets a received
    /// name be read any number of times inside the block. A lambda written as
    /// an expression (`|x| x + 1`) leaves this false and its parameters follow
    /// the function-parameter rule.
    pub block_form: bool,
    /// The explicit label written directly before the brace: `name@{ ... }`.
    ///
    /// Only a block-form lambda can carry one. `return@name` leaves that block.
    pub label: Option<String>,
    /// The implicit label of a block given to a verb: the name of the verb.
    ///
    /// The parser sets it when it builds a scoped verb clause, for a verb
    /// written as a name (`xs map { ... }`) or a field (`obj.method { ... }`,
    /// which uses the field name). A scope opened from values has none. A block
    /// with an explicit label keeps its implicit one as well.
    pub verb_label: Option<String>,
}

/// `return@label` with an optional value.
///
/// Leaves the nearest enclosing block that carries `label`, with the value as
/// the block's result. Without a value it carries `()`.
#[derive(Debug, Clone, PartialEq)]
pub struct LabelledReturnExpr {
    pub label: String,
    pub value: Option<Box<Expr>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LambdaParam {
    pub name: String,
    pub type_annotation: Option<Type>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Type {
    Named(String),
    Generic(String, Vec<Type>),
    Function(Vec<Type>, Box<Type>), // (param_types, return_type)
    Temporal(String, Vec<String>),  // Type with temporal parameters (e.g., File<~f>)
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Named(name) => write!(f, "{}", name),
            Type::Generic(name, params) => {
                write!(f, "{}<", name)?;
                for (i, param) in params.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", param)?;
                }
                write!(f, ">")
            }
            Type::Function(params, ret) => {
                write!(f, "(")?;
                for (i, param) in params.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", param)?;
                }
                write!(f, ") -> {}", ret)
            }
            Type::Temporal(name, temporals) => {
                write!(f, "{}<", name)?;
                for (i, temporal) in temporals.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "~{}", temporal)?;
                }
                write!(f, ">")
            }
        }
    }
}

impl fmt::Display for BinaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BinaryOp::Add => write!(f, "+"),
            BinaryOp::Sub => write!(f, "-"),
            BinaryOp::Mul => write!(f, "*"),
            BinaryOp::Div => write!(f, "/"),
            BinaryOp::Mod => write!(f, "%"),
            BinaryOp::Eq => write!(f, "=="),
            BinaryOp::Ne => write!(f, "!="),
            BinaryOp::Lt => write!(f, "<"),
            BinaryOp::Le => write!(f, "<="),
            BinaryOp::Gt => write!(f, ">"),
            BinaryOp::Ge => write!(f, ">="),
            BinaryOp::And => write!(f, "&&"),
            BinaryOp::Or => write!(f, "||"),
        }
    }
}

impl fmt::Display for UnaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnaryOp::Neg => write!(f, "-"),
            UnaryOp::Not => write!(f, "!"),
        }
    }
}

/// Temporal constraint expressing relationships between temporal variables.
///
/// # Example
///
/// ```restrict
/// where ~tx within ~db    // Transaction lifetime within database lifetime
/// where ~a within ~b      // General containment relationship
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct TemporalConstraint {
    /// The inner temporal variable (e.g., ~tx)
    pub inner: String,
    /// The outer temporal variable (e.g., ~db)
    pub outer: String,
}

/// Assign dense pre-order node ids to every expression in the program.
///
/// The numbering is a deterministic function of program structure: it
/// visits declarations in order and expression children in AST
/// struct-field order, covering `[0, N)` with no gaps. Two structurally
/// identical programs therefore receive identical ids, which is what
/// lets recorded per-node facts outlive the AST instance they were
/// recorded against.
///
/// Returns the number of expression nodes numbered.
pub fn assign_node_ids(program: &mut Program) -> u32 {
    let mut next = 0u32;
    for decl in &mut program.declarations {
        visit_top_decl_exprs_mut(decl, &mut |expr, _| {
            assert!(
                next < u32::MAX,
                "node id space exhausted while numbering program"
            );
            expr.id = NodeId(next);
            next += 1;
        });
    }
    next
}

/// Reset every id in this expression subtree to `NodeId::DUMMY`.
///
/// Use this when storing a clone whose later re-checks must not record
/// facts under the source node ids: deferred lambda bodies, for example,
/// are re-checked per use site under use-site expected types, and those
/// instantiation-specific facts do not describe the source nodes.
pub fn strip_expr_ids(expr: &mut Expr) {
    visit_expr_subtree_mut(expr, false, &mut |expr, _| expr.id = NodeId::DUMMY);
}

/// Drop the source ranges of every expression in `decl`.
///
/// Ranges describe the source text the parser read. A declaration spliced in
/// from another module belongs to a different text, so its ranges would point
/// at unrelated places of the root source.
pub fn strip_top_decl_spans(decl: &mut TopDecl) {
    visit_top_decl_exprs_mut(decl, &mut |expr, _| expr.span = None);
}

/// Rewrite every bare qualified variant in value position into the
/// payload-free constructor call `() Enum::Variant`.
///
/// `Level::Info` means the same value as `() Level::Info`, so the compiler
/// stages after parsing handle one shape only. The parser cannot tell a
/// payload-free variant from one with a payload because it does not see enum
/// declarations; the type checker rejects a payload variant written this way
/// (the call has no payload). Callee positions (the function of a call and the
/// target of a pipe) are left alone: there the variant is the constructor being
/// applied.
///
/// The rewritten call keeps the id of the bare expression, so facts recorded
/// for that node stay valid. The synthesized callee has no id.
pub fn lower_bare_variants(program: &Program) -> Program {
    let mut lowered = program.clone();
    for decl in &mut lowered.declarations {
        visit_top_decl_exprs_mut(decl, &mut |expr, is_callee| {
            if is_callee {
                return;
            }
            if let ExprKind::VariantRef(path) = &expr.kind {
                let callee = Expr::new(ExprKind::VariantRef(path.clone()));
                expr.kind = ExprKind::Call(CallExpr {
                    function: Box::new(callee),
                    args: Vec::new(),
                });
            }
        });
    }
    lowered
}

/// Rewrite selected field accesses `object.field` into the one-argument call
/// `(object) function`, keeping the id and span of the access.
///
/// `choose` receives the id of the access, the object and the field name and returns the name of the
/// function that replaces the access, or `None` to leave it as a field access.
/// The object keeps its own id, so facts recorded for it stay valid, and the
/// synthesized callee has no id. The first error stops the rewrite.
pub fn try_lower_field_accesses<E>(
    program: &Program,
    choose: &mut impl FnMut(NodeId, &Expr, &str) -> Result<Option<String>, E>,
) -> Result<Program, E> {
    let mut lowered = program.clone();
    let mut result: Result<(), E> = Ok(());
    for decl in &mut lowered.declarations {
        visit_top_decl_exprs_mut(decl, &mut |expr, _| {
            if result.is_err() {
                return;
            }
            let ExprKind::FieldAccess(object, field) = &expr.kind else {
                return;
            };
            match choose(expr.id, object, field) {
                Ok(Some(function)) => {
                    let ExprKind::FieldAccess(object, _) =
                        std::mem::replace(&mut expr.kind, ExprKind::Unit)
                    else {
                        unreachable!("the node was matched as a field access above");
                    };
                    expr.kind = ExprKind::Call(CallExpr {
                        function: Box::new(Expr::new(ExprKind::Ident(function))),
                        args: vec![object],
                    });
                }
                Ok(None) => {}
                Err(error) => result = Err(error),
            }
        });
    }
    result.map(|()| lowered)
}

fn visit_top_decl_exprs_mut(decl: &mut TopDecl, f: &mut impl FnMut(&mut Expr, bool)) {
    match decl {
        TopDecl::Function(func) => visit_block_exprs_mut(&mut func.body, f),
        TopDecl::Binding(binding) => visit_expr_subtree_mut(&mut binding.value, false, f),
        TopDecl::Impl(impl_block) => {
            for func in &mut impl_block.functions {
                visit_block_exprs_mut(&mut func.body, f);
            }
        }
        TopDecl::Takes(takes) => {
            for func in &mut takes.functions {
                visit_block_exprs_mut(&mut func.body, f);
            }
        }
        TopDecl::Export(export) => visit_top_decl_exprs_mut(&mut export.item, f),
        TopDecl::Record(_) | TopDecl::Enum(_) | TopDecl::Form(_) | TopDecl::Context(_) => {}
    }
}

fn visit_block_exprs_mut(block: &mut BlockExpr, f: &mut impl FnMut(&mut Expr, bool)) {
    for stmt in &mut block.statements {
        match stmt {
            Stmt::Binding(binding) => visit_expr_subtree_mut(&mut binding.value, false, f),
            Stmt::Assignment(assign) => visit_expr_subtree_mut(&mut assign.value, false, f),
            Stmt::Expr(expr) => visit_expr_subtree_mut(expr, false, f),
        }
    }
    if let Some(expr) = &mut block.expr {
        visit_expr_subtree_mut(expr, false, f);
    }
}

fn visit_field_init_exprs_mut(fields: &mut [FieldInit], f: &mut impl FnMut(&mut Expr, bool)) {
    for field in fields {
        match field {
            FieldInit::Field { value, .. } => visit_expr_subtree_mut(value, false, f),
            FieldInit::Spread(expr) => visit_expr_subtree_mut(expr, false, f),
        }
    }
}

/// Pre-order mutable walk. The callback also receives whether the node is a
/// callee position (the function of a call, or the target of a pipe), where a
/// qualified variant is a constructor being applied and not a value.
fn visit_expr_subtree_mut(expr: &mut Expr, is_callee: bool, f: &mut impl FnMut(&mut Expr, bool)) {
    f(expr, is_callee);
    match &mut expr.kind {
        ExprKind::RecordLit(record) => visit_field_init_exprs_mut(&mut record.fields, f),
        ExprKind::Clone(clone) => {
            visit_expr_subtree_mut(&mut clone.base, false, f);
            visit_field_init_exprs_mut(&mut clone.updates.fields, f);
        }
        ExprKind::PrototypeClone(clone) => visit_field_init_exprs_mut(&mut clone.updates.fields, f),
        ExprKind::Then(then) => {
            visit_expr_subtree_mut(&mut then.condition, false, f);
            visit_block_exprs_mut(&mut then.then_block, f);
            for (condition, block) in &mut then.else_ifs {
                visit_expr_subtree_mut(condition, false, f);
                visit_block_exprs_mut(block, f);
            }
            if let Some(block) = &mut then.else_block {
                visit_block_exprs_mut(block, f);
            }
        }
        ExprKind::While(while_expr) => {
            visit_expr_subtree_mut(&mut while_expr.condition, false, f);
            visit_block_exprs_mut(&mut while_expr.body, f);
        }
        ExprKind::Match(match_expr) => {
            visit_expr_subtree_mut(&mut match_expr.expr, false, f);
            for arm in &mut match_expr.arms {
                visit_block_exprs_mut(&mut arm.body, f);
            }
        }
        ExprKind::Call(call) => {
            visit_expr_subtree_mut(&mut call.function, true, f);
            for arg in &mut call.args {
                visit_expr_subtree_mut(arg, false, f);
            }
        }
        ExprKind::Binary(binary) => {
            visit_expr_subtree_mut(&mut binary.left, false, f);
            visit_expr_subtree_mut(&mut binary.right, false, f);
        }
        ExprKind::Unary(unary) => visit_expr_subtree_mut(&mut unary.expr, false, f),
        ExprKind::Cast(cast) => visit_expr_subtree_mut(&mut cast.expr, false, f),
        ExprKind::Pipe(pipe) => {
            visit_expr_subtree_mut(&mut pipe.expr, false, f);
            if let PipeTarget::Expr(target) = &mut pipe.target {
                visit_expr_subtree_mut(target, true, f);
            }
        }
        ExprKind::With(with) => {
            visit_field_init_exprs_mut(&mut with.bindings, f);
            visit_block_exprs_mut(&mut with.body, f);
        }
        ExprKind::WithLifetime(with) => visit_block_exprs_mut(&mut with.body, f),
        ExprKind::Block(block) => visit_block_exprs_mut(block, f),
        ExprKind::FieldAccess(inner, _) => visit_expr_subtree_mut(inner, false, f),
        ExprKind::ListLit(items) | ExprKind::ArrayLit(items) => {
            for item in items {
                visit_expr_subtree_mut(item, false, f);
            }
        }
        ExprKind::RangeLit(range) => {
            visit_expr_subtree_mut(&mut range.start, false, f);
            visit_expr_subtree_mut(&mut range.end, false, f);
        }
        ExprKind::Freeze(inner) | ExprKind::Await(inner) | ExprKind::Spawn(inner) => {
            visit_expr_subtree_mut(inner, false, f)
        }
        ExprKind::Return(Some(inner)) => visit_expr_subtree_mut(inner, false, f),
        ExprKind::LabelledReturn(LabelledReturnExpr {
            value: Some(inner), ..
        }) => visit_expr_subtree_mut(inner, false, f),
        ExprKind::Lambda(lambda) => visit_expr_subtree_mut(&mut lambda.body, false, f),
        ExprKind::IntLit(_)
        | ExprKind::FloatLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::CharLit(_)
        | ExprKind::BoolLit(_)
        | ExprKind::Unit
        | ExprKind::Break
        | ExprKind::Continue
        | ExprKind::Return(None)
        | ExprKind::LabelledReturn(LabelledReturnExpr { value: None, .. })
        | ExprKind::Ident(_)
        | ExprKind::VariantRef(_) => {}
    }
}

/// Apply `f` to every `Type` written inside a function body: binding
/// annotations, lambda parameter annotations and cast targets. Only `Type`
/// fields change; the expression structure and every `NodeId` are untouched.
/// The first error stops the walk and is returned.
///
/// These are all the positions in the AST where an expression body can name a
/// type. Record literals, calls, patterns and variant paths carry names but no
/// type arguments, lambdas have no return annotation or type parameters, and a
/// body cannot declare a nested function, so no body can introduce a type
/// parameter of its own.
pub fn try_map_block_types_mut<E>(
    block: &mut BlockExpr,
    f: &mut impl FnMut(&mut Type) -> Result<(), E>,
) -> Result<(), E> {
    let mut result: Result<(), E> = Ok(());
    map_binding_types(block, f, &mut result);
    visit_block_exprs_mut(block, &mut |expr, _| {
        if result.is_err() {
            return;
        }
        match &mut expr.kind {
            ExprKind::Cast(cast) => result = f(&mut cast.target),
            ExprKind::Lambda(lambda) => {
                for param in &mut lambda.params {
                    if let Some(ty) = &mut param.type_annotation {
                        if result.is_ok() {
                            result = f(ty);
                        }
                    }
                }
            }
            ExprKind::Block(block) => map_binding_types(block, f, &mut result),
            ExprKind::Then(then) => {
                map_binding_types(&mut then.then_block, f, &mut result);
                for (_, block) in &mut then.else_ifs {
                    map_binding_types(block, f, &mut result);
                }
                if let Some(block) = &mut then.else_block {
                    map_binding_types(block, f, &mut result);
                }
            }
            ExprKind::While(while_expr) => map_binding_types(&mut while_expr.body, f, &mut result),
            ExprKind::Match(match_expr) => {
                for arm in &mut match_expr.arms {
                    map_binding_types(&mut arm.body, f, &mut result);
                }
            }
            ExprKind::With(with) => map_binding_types(&mut with.body, f, &mut result),
            ExprKind::WithLifetime(with) => map_binding_types(&mut with.body, f, &mut result),
            ExprKind::IntLit(_)
            | ExprKind::FloatLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CharLit(_)
            | ExprKind::BoolLit(_)
            | ExprKind::Unit
            | ExprKind::Ident(_)
            | ExprKind::VariantRef(_)
            | ExprKind::RecordLit(_)
            | ExprKind::Clone(_)
            | ExprKind::Freeze(_)
            | ExprKind::PrototypeClone(_)
            | ExprKind::Break
            | ExprKind::Continue
            | ExprKind::Return(_)
            | ExprKind::LabelledReturn(_)
            | ExprKind::Call(_)
            | ExprKind::Binary(_)
            | ExprKind::Unary(_)
            | ExprKind::Pipe(_)
            | ExprKind::FieldAccess(..)
            | ExprKind::ListLit(_)
            | ExprKind::RangeLit(_)
            | ExprKind::ArrayLit(_)
            | ExprKind::Await(_)
            | ExprKind::Spawn(_) => {}
        }
    });
    result
}

fn map_binding_types<E>(
    block: &mut BlockExpr,
    f: &mut impl FnMut(&mut Type) -> Result<(), E>,
    result: &mut Result<(), E>,
) {
    for stmt in &mut block.statements {
        if let Stmt::Binding(binding) = stmt {
            if let Some(ty) = &mut binding.type_annotation {
                if result.is_ok() {
                    *result = f(ty);
                }
            }
        }
    }
}

/// Collect every node id in the same deterministic order used by
/// `assign_node_ids`. Intended for tests and validators.
pub fn collect_node_ids(program: &Program) -> Vec<NodeId> {
    let mut ids = Vec::new();
    for decl in &program.declarations {
        collect_top_decl_ids(decl, &mut ids);
    }
    ids
}

fn collect_top_decl_ids(decl: &TopDecl, ids: &mut Vec<NodeId>) {
    match decl {
        TopDecl::Function(func) => collect_block_ids(&func.body, ids),
        TopDecl::Binding(binding) => collect_expr_ids(&binding.value, ids),
        TopDecl::Impl(impl_block) => {
            for func in &impl_block.functions {
                collect_block_ids(&func.body, ids);
            }
        }
        TopDecl::Takes(takes) => {
            for func in &takes.functions {
                collect_block_ids(&func.body, ids);
            }
        }
        TopDecl::Export(export) => collect_top_decl_ids(&export.item, ids),
        TopDecl::Record(_) | TopDecl::Enum(_) | TopDecl::Form(_) | TopDecl::Context(_) => {}
    }
}

/// Smallest and largest non-dummy `NodeId` among the expressions of a block,
/// or `None` when it has none. Numbering is pre-order and dense per program,
/// so the range of one function body contains no id of another declaration.
pub fn block_node_id_range(block: &BlockExpr) -> Option<(NodeId, NodeId)> {
    let mut ids = Vec::new();
    collect_block_ids(block, &mut ids);
    ids.retain(|id| *id != NodeId::DUMMY);
    let min = ids.iter().copied().min()?;
    let max = ids.iter().copied().max()?;
    Some((min, max))
}

fn collect_block_ids(block: &BlockExpr, ids: &mut Vec<NodeId>) {
    for stmt in &block.statements {
        match stmt {
            Stmt::Binding(binding) => collect_expr_ids(&binding.value, ids),
            Stmt::Assignment(assign) => collect_expr_ids(&assign.value, ids),
            Stmt::Expr(expr) => collect_expr_ids(expr, ids),
        }
    }
    if let Some(expr) = &block.expr {
        collect_expr_ids(expr, ids);
    }
}

fn collect_field_init_ids(fields: &[FieldInit], ids: &mut Vec<NodeId>) {
    for field in fields {
        match field {
            FieldInit::Field { value, .. } => collect_expr_ids(value, ids),
            FieldInit::Spread(expr) => collect_expr_ids(expr, ids),
        }
    }
}

fn collect_expr_ids(expr: &Expr, ids: &mut Vec<NodeId>) {
    ids.push(expr.id);
    match &expr.kind {
        ExprKind::RecordLit(record) => collect_field_init_ids(&record.fields, ids),
        ExprKind::Clone(clone) => {
            collect_expr_ids(&clone.base, ids);
            collect_field_init_ids(&clone.updates.fields, ids);
        }
        ExprKind::PrototypeClone(clone) => collect_field_init_ids(&clone.updates.fields, ids),
        ExprKind::Then(then) => {
            collect_expr_ids(&then.condition, ids);
            collect_block_ids(&then.then_block, ids);
            for (condition, block) in &then.else_ifs {
                collect_expr_ids(condition, ids);
                collect_block_ids(block, ids);
            }
            if let Some(block) = &then.else_block {
                collect_block_ids(block, ids);
            }
        }
        ExprKind::While(while_expr) => {
            collect_expr_ids(&while_expr.condition, ids);
            collect_block_ids(&while_expr.body, ids);
        }
        ExprKind::Match(match_expr) => {
            collect_expr_ids(&match_expr.expr, ids);
            for arm in &match_expr.arms {
                collect_block_ids(&arm.body, ids);
            }
        }
        ExprKind::Call(call) => {
            collect_expr_ids(&call.function, ids);
            for arg in &call.args {
                collect_expr_ids(arg, ids);
            }
        }
        ExprKind::Binary(binary) => {
            collect_expr_ids(&binary.left, ids);
            collect_expr_ids(&binary.right, ids);
        }
        ExprKind::Unary(unary) => collect_expr_ids(&unary.expr, ids),
        ExprKind::Cast(cast) => collect_expr_ids(&cast.expr, ids),
        ExprKind::Pipe(pipe) => {
            collect_expr_ids(&pipe.expr, ids);
            if let PipeTarget::Expr(target) = &pipe.target {
                collect_expr_ids(target, ids);
            }
        }
        ExprKind::With(with) => {
            collect_field_init_ids(&with.bindings, ids);
            collect_block_ids(&with.body, ids);
        }
        ExprKind::WithLifetime(with) => collect_block_ids(&with.body, ids),
        ExprKind::Block(block) => collect_block_ids(block, ids),
        ExprKind::FieldAccess(inner, _) => collect_expr_ids(inner, ids),
        ExprKind::ListLit(items) | ExprKind::ArrayLit(items) => {
            for item in items {
                collect_expr_ids(item, ids);
            }
        }
        ExprKind::RangeLit(range) => {
            collect_expr_ids(&range.start, ids);
            collect_expr_ids(&range.end, ids);
        }
        ExprKind::Freeze(inner) | ExprKind::Await(inner) | ExprKind::Spawn(inner) => {
            collect_expr_ids(inner, ids)
        }
        ExprKind::Return(Some(inner)) => collect_expr_ids(inner, ids),
        ExprKind::LabelledReturn(LabelledReturnExpr {
            value: Some(inner), ..
        }) => collect_expr_ids(inner, ids),
        ExprKind::Lambda(lambda) => collect_expr_ids(&lambda.body, ids),
        ExprKind::IntLit(_)
        | ExprKind::FloatLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::CharLit(_)
        | ExprKind::BoolLit(_)
        | ExprKind::Unit
        | ExprKind::Break
        | ExprKind::Continue
        | ExprKind::Return(None)
        | ExprKind::LabelledReturn(LabelledReturnExpr { value: None, .. })
        | ExprKind::Ident(_)
        | ExprKind::VariantRef(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_program;

    // Exercises bindings, records, field access, pipes, match, then/else,
    // while, ranges, lists, lambdas, casts, unary and binary operators,
    // and qualified enum constructors so the dual numbering/collection walks are pinned
    // across expression families.
    const NUMBERING_SOURCE: &str = r#"
record Point { x: Int32, y: Int32 }

fun pick: (flag: Boolean) -> Int32 = {
    flag then {
        1
    } else {
        2
    }
}

fun classify: (value: Int32) -> Int32 = {
    value match {
        0 => { 10 }
        _ => { 20 }
    }
}

fun countdown: (start: Int32) -> Int32 = {
    mut val count = start
    count > 0 while {
        count = count - 1
    }
    count
}

fun main: () -> Int32 = {
    val p = Point { x: 3, y: 4 }
    val px = p.x
    val xs = [1, 2, 3]
    val r = [1..5]
    val f = |x| x + 1
    val casted = 7 as Int64
    val negated = -1
    val opt = (5) Option::Some
    mut val count = 0;
    count = count + 1;
    true |> pick |> classify |> countdown
}
"#;

    fn parsed_program() -> Program {
        let (rest, program) = parse_program(NUMBERING_SOURCE).expect("source should parse");
        assert!(rest.trim().is_empty(), "parser left input: {rest:?}");
        program
    }

    #[test]
    fn parse_assigns_dense_preorder_node_ids() {
        let program = parsed_program();
        let ids = collect_node_ids(&program);

        assert!(!ids.is_empty());
        let expected = (0..ids.len() as u32).map(NodeId).collect::<Vec<_>>();
        assert_eq!(
            ids, expected,
            "pre-order collection must see exactly 0..N in order"
        );
    }

    #[test]
    fn reparse_assigns_identical_node_ids() {
        let first = collect_node_ids(&parsed_program());
        let second = collect_node_ids(&parsed_program());
        assert_eq!(
            first, second,
            "ids must be a function of structure, not of the AST instance"
        );
    }

    #[test]
    fn clone_preserves_node_ids() {
        let program = parsed_program();
        let clone = program.clone();
        assert_eq!(collect_node_ids(&program), collect_node_ids(&clone));
    }

    #[test]
    fn renumbering_is_idempotent() {
        let mut program = parsed_program();
        let before = collect_node_ids(&program);
        let count = assign_node_ids(&mut program);
        assert_eq!(count as usize, before.len());
        assert_eq!(before, collect_node_ids(&program));
    }

    #[test]
    fn index_callee_round_trips_the_map_getters_of_a_module() {
        assert!(is_index_callee(INDEX_GET_CALLEE));
        assert_eq!(index_callee_map_getters(INDEX_GET_CALLEE), None);
        assert!(!is_index_callee("index"));
        assert!(!is_index_callee("index$getter"));

        let getters = IndexMapGetters {
            smap_get: Some("__rl$mod_3_std_3_map_8_smap_get".to_string()),
            imap_get: None,
            list_get: Some(builtin_reference_name("list_get")),
            array_get: None,
        };
        let callee = index_callee_with_map_getters(&getters);
        assert!(is_index_callee(&callee));
        assert_eq!(index_callee_map_getters(&callee), Some(getters.clone()));

        assert_eq!(
            IndexContainer::StringMap.getter_in_scope(Some(&getters)),
            Some("__rl$mod_3_std_3_map_8_smap_get".to_string())
        );
        assert_eq!(IndexContainer::IntMap.getter_in_scope(Some(&getters)), None);
        assert_eq!(
            IndexContainer::IntMap.getter_in_scope(None),
            Some("imap_get".to_string())
        );
        assert_eq!(
            IndexContainer::List.getter_in_scope(Some(&getters)),
            Some("builtin$list_get".to_string())
        );
        assert_eq!(
            IndexContainer::Array.getter_in_scope(Some(&getters)),
            Some("array_get".to_string())
        );
        assert_eq!(
            IndexContainer::List.getter_in_scope(None),
            Some("list_get".to_string())
        );
    }

    #[test]
    fn builtin_references_round_trip() {
        let reference = builtin_reference_name("fold");
        assert_eq!(builtin_reference_target(&reference), Some("fold"));
        assert_eq!(builtin_reference_target("fold"), None);
    }

    #[test]
    fn index_containers_are_selected_by_type_name_including_renamed_maps() {
        assert_eq!(
            IndexContainer::from_type_name("List"),
            Some(IndexContainer::List)
        );
        assert_eq!(
            IndexContainer::from_type_name("Array"),
            Some(IndexContainer::Array)
        );
        assert_eq!(
            IndexContainer::from_type_name("StringMap"),
            Some(IndexContainer::StringMap)
        );
        assert_eq!(
            IndexContainer::from_type_name("__rl$mod_3_std_3_map_6_IntMap"),
            Some(IndexContainer::IntMap)
        );
        assert_eq!(IndexContainer::from_type_name("String"), None);
        assert_eq!(
            IndexContainer::from_type_name("__rl$mod_1_a_9_StringMap"),
            None
        );
    }
}
